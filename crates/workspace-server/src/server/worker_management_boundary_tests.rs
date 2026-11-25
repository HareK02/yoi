//! Real SQLite/neutral Service component races. Workspace-owner admission replaces
//! Subject Host authentication; registry deletion is not public Remove/retention.
//! A transaction-local admission gate fixes binding before the competing Store
//! call. Thread rendezvous proves overlapping callers, not SQLite busy-handler entry.
use super::*;
use std::sync::{Mutex, mpsc};
use std::time::Duration;
use worker::feature::contracts::WorkerManagementContinuityService;

fn owner(f: &Fixture) -> WorkerManagementOwnerConnection {
    WorkerManagementOwnerConnection {
        allocation_key: f.request.allocation_key.clone(),
        owner_key: f.request.owner_key.clone(),
        owner_generation: f.request.owner_generation,
        controller: f.parent.clone(),
    }
}

fn add_child(
    f: &Fixture,
    suffix: &str,
) -> (
    RuntimeWorkerRef,
    WorkerControlGrantRecord,
    CoreWorkerExecutionGrant,
) {
    let child = RuntimeWorkerRef::new("runtime", format!("child-{suffix}"));
    Fixture::register(&f.store, &child);
    let execution = CoreWorkerExecutionGrant {
        grant_id: format!("execution-{suffix}"),
        worker_id: child.worker_id.clone(),
        creation_operation_id: format!("create-{suffix}"),
        ..f.execution.clone()
    };
    f.store
        .bind_core_worker_execution_grant(&execution)
        .unwrap();
    let grant = WorkerControlGrantRecord {
        grant_id: format!("spawn-{suffix}"),
        subject: child.clone(),
        operation_id: format!("spawn-{suffix}"),
        ..f.original.clone()
    };
    f.store.create_worker_control_grant(&grant).unwrap();
    f.store
        .create_worker_control_grant(&WorkerControlGrantRecord {
            grant_id: format!("reply-{suffix}"),
            controller: child.clone(),
            subject: f.parent.clone(),
            relation: "reply".into(),
            origin: "execution_grant".into(),
            permissions: vec!["notify".into()],
            operation_id: format!("reply-{suffix}"),
            ..grant.clone()
        })
        .unwrap();
    (child, grant, execution)
}

#[tokio::test]
async fn management_owner_batch_adopts_every_unbound_child_beyond_a_discovery_bound() {
    let f = Fixture::new().await;
    let mut children = vec![(f.child.clone(), f.original.clone(), f.execution.clone())];
    for i in 1..5 {
        children.push(add_child(&f, &i.to_string()));
    }
    let receipts = || {
        f.store.with_conn(|conn| {
        let mut stmt = conn.prepare("SELECT grant_id,continuation_connection_json FROM worker_control_grants ORDER BY grant_id")?;
        stmt.query_map([], |r| Ok((r.get::<_,String>(0)?, r.get::<_,Option<String>>(1)?)))?.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
    }).unwrap()
    };
    assert!(receipts().iter().all(|(_, receipt)| receipt.is_none()));
    f.service("owner-account")
        .connect_owner(&owner(&f))
        .unwrap();
    let saved = receipts();
    assert_eq!(saved.len(), 10);
    assert!(saved.iter().all(|(_, receipt)| receipt.is_some()));
    f.service("owner-account")
        .connect_owner(&owner(&f))
        .unwrap();
    assert_eq!(receipts(), saved);
    let next = f.successor();
    let successor = f
        .store
        .management_owner_connection("workspace", &f.request.owner_key)
        .unwrap()
        .unwrap();
    f.service("owner-account")
        .connect_owner(&successor)
        .unwrap();
    assert_eq!(receipts(), saved);
    let reopened = SqliteWorkspaceStore::open_for_test(&f.path).unwrap();
    assert_eq!(
        reopened
            .list_active_worker_control_grants("workspace", &next, 2)
            .unwrap()
            .len(),
        2
    );
    let all = reopened
        .list_active_worker_control_grants("workspace", &next, 10)
        .unwrap();
    assert_eq!(all.len(), 5);
    let ids: std::collections::BTreeSet<_> = all.iter().map(|grant| &grant.grant_id).collect();
    assert_eq!(ids.len(), 5);
    for (child, original, execution) in children {
        assert_eq!(
            reopened
                .get_worker_control_grant("workspace", &original.grant_id)
                .unwrap(),
            Some(original.clone())
        );
        assert_eq!(
            reopened
                .get_active_worker_control_grant("workspace", &next, &child)
                .unwrap()
                .unwrap()
                .grant_id,
            original.grant_id
        );
        assert!(
            reopened
                .get_active_worker_control_grant("workspace", &child, &next)
                .unwrap()
                .is_some()
        );
        assert!(
            reopened
                .get_active_worker_control_grant("workspace", &f.parent, &child)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            reopened
                .core_worker_execution_grant("workspace", &child.runtime_id, &child.worker_id)
                .unwrap(),
            Some(execution)
        );
    }
    eprintln!(
        "MANAGEMENT_BATCH_FACTS initially unbound forward/reverse=10; one owner batch binds all5 beyond discovery bound2; exact replay/successor/reopen preserve original receipts/issuance/execution; unique5"
    );
}

struct GatedAdmission {
    gate: Mutex<Option<(mpsc::SyncSender<()>, mpsc::Receiver<()>)>>,
}
impl CurrentManagementOwner for GatedAdmission {
    fn authorize_owner(
        &self,
        conn: &Connection,
        workspace: &str,
        _: &WorkerManagementOwnerConnection,
    ) -> Result<()> {
        crate::launch_policy::require_owner(conn, workspace, "owner-account")
    }
    fn authorize(
        &self,
        conn: &Connection,
        workspace: &str,
        _: &WorkerManagementConnection,
    ) -> Result<()> {
        crate::launch_policy::require_owner(conn, workspace, "owner-account")?;
        if let Some((entered, release)) = self.gate.lock().unwrap().take() {
            entered.send(()).unwrap();
            release
                .recv_timeout(Duration::from_secs(10))
                .expect("bounded transaction admission gate");
        }
        Ok(())
    }
}
struct ReleaseAdmission(mpsc::SyncSender<()>);
impl Drop for ReleaseAdmission {
    fn drop(&mut self) {
        let _ = self.0.try_send(());
    }
}

// The competitor uses a separately opened connection to the same database. The
// binding transaction is already IMMEDIATE before its admission callback signals.
fn overlap_owner_binding(f: &Fixture, competing: impl FnOnce(&SqliteWorkspaceStore) + Send) {
    let other = SqliteWorkspaceStore::open_for_test(&f.path).unwrap();
    let (entered_tx, entered_rx) = mpsc::sync_channel(1);
    let (release_tx, release_rx) = mpsc::sync_channel(1);
    let _release = ReleaseAdmission(release_tx.clone());
    let service = BackendWorkerManagementService::new(
        f.store.clone(),
        "workspace".into(),
        GatedAdmission {
            gate: Mutex::new(Some((entered_tx, release_rx))),
        },
    );
    let owner = owner(f);
    std::thread::scope(|scope| {
        let binding = scope.spawn(move || service.connect_owner(&owner));
        entered_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("binding transaction entered");
        let (started_tx, started_rx) = mpsc::sync_channel(1);
        let (done_tx, done_rx) = mpsc::sync_channel(1);
        let mutation = scope.spawn(move || {
            started_tx.send(()).unwrap();
            competing(&other);
            done_tx.send(()).unwrap();
        });
        started_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(
            matches!(done_rx.try_recv(), Err(mpsc::TryRecvError::Empty)),
            "competing mutation must not finish while binding transaction is held"
        );
        release_tx.send(()).unwrap();
        binding.join().unwrap().unwrap();
        done_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("competing mutation settles after binding");
        mutation.join().unwrap();
    });
}

#[tokio::test]
async fn management_revocation_overlapping_binding_is_monotonic_in_both_orders() {
    let f = Fixture::new().await;
    overlap_owner_binding(&f, |other| {
        assert!(
            other
                .revoke_worker_control_grant("workspace", "spawn", "explicit-revoke")
                .unwrap()
        );
        assert!(
            !other
                .revoke_worker_control_grant("workspace", "spawn", "explicit-revoke")
                .unwrap()
        );
    });
    let revoked = f
        .store
        .get_worker_control_grant("workspace", "spawn")
        .unwrap()
        .unwrap();
    assert_eq!(revoked.revoked_at.as_deref(), Some("explicit-revoke"));
    assert_eq!(revoked.controller, f.parent);
    assert_eq!(revoked.permissions, f.original.permissions);
    assert!(
        f.store
            .get_active_worker_control_grant("workspace", &f.parent, &f.child)
            .unwrap()
            .is_none()
    );
    assert!(matches!(
        f.service("owner-account").connect_spawned(&f.request),
        Err(worker::WorkspaceClientError::AuthorizationRejected { status: 403 })
    ));
    f.service("owner-account")
        .connect_owner(&owner(&f))
        .unwrap();
    let next = f.successor();
    let successor = f
        .store
        .management_owner_connection("workspace", &f.request.owner_key)
        .unwrap()
        .unwrap();
    f.service("owner-account")
        .connect_owner(&successor)
        .unwrap();
    assert!(
        f.store
            .get_active_worker_control_grant("workspace", &next, &f.child)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        f.store
            .core_worker_execution_grant("workspace", &f.child.runtime_id, &f.child.worker_id)
            .unwrap(),
        Some(f.execution.clone())
    );
    let first = Fixture::new().await;
    first
        .store
        .revoke_worker_control_grant("workspace", "spawn", "revoke-first")
        .unwrap();
    first
        .store
        .revoke_worker_control_grant("workspace", "reply", "revoke-first")
        .unwrap();
    assert!(matches!(
        first
            .service("owner-account")
            .connect_spawned(&first.request),
        Err(worker::WorkspaceClientError::AuthorizationRejected { status: 403 })
    ));
    first
        .service("owner-account")
        .connect_owner(&owner(&first))
        .unwrap();
    first
        .store
        .with_conn(|conn| {
            assert_eq!(
                conn.query_row(
                    "SELECT count(*) FROM worker_control_grants WHERE continuation_key IS NOT NULL",
                    [],
                    |r| r.get::<_, i64>(0)
                )?,
                0
            );
            Ok(())
        })
        .unwrap();
    eprintln!(
        "MANAGEMENT_RACE_FACTS binding IMMEDIATE/admission held while revoke caller overlaps; exact revoke repeat noop; revoked control never reappears after owner replay/successor; revoke-first forward/reply not bound; child execution unchanged"
    );
}

#[tokio::test]
async fn management_child_deletion_overlapping_owner_batch_does_not_resurrect_endpoints() {
    let f = Fixture::new().await;
    let (sibling, sibling_grant, sibling_execution) = add_child(&f, "sibling");
    let child = f.child.clone();
    overlap_owner_binding(&f, move |other| {
        other.delete_worker_registry("workspace", &child).unwrap();
    });
    f.service("owner-account")
        .connect_owner(&owner(&f))
        .unwrap();
    let reopened = SqliteWorkspaceStore::open_for_test(&f.path).unwrap();
    assert!(
        reopened
            .get_worker_registry("workspace", &f.child)
            .unwrap()
            .is_none()
    );
    for id in ["spawn", "reply"] {
        assert!(
            reopened
                .get_worker_control_grant("workspace", id)
                .unwrap()
                .is_none()
        );
    }
    assert!(
        reopened
            .get_active_worker_control_grant("workspace", &f.parent, &f.child)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        reopened
            .get_worker_control_grant("workspace", &sibling_grant.grant_id)
            .unwrap(),
        Some(sibling_grant.clone())
    );
    assert_eq!(
        reopened
            .core_worker_execution_grant("workspace", &sibling.runtime_id, &sibling.worker_id)
            .unwrap(),
        Some(sibling_execution)
    );
    assert!(
        reopened
            .get_active_worker_control_grant("workspace", &sibling, &f.parent)
            .unwrap()
            .is_some()
    );
    assert!(
        f.service("owner-account")
            .connect_spawned(&f.request)
            .is_err(),
        "missing issuance is an error, not an empty successful connection"
    );
    let first = Fixture::new().await;
    first
        .store
        .delete_worker_registry("workspace", &first.child)
        .unwrap();
    first
        .service("owner-account")
        .connect_owner(&owner(&first))
        .unwrap();
    assert!(
        first
            .store
            .list_active_worker_control_grants("workspace", &first.parent, 10)
            .unwrap()
            .is_empty()
    );
    eprintln!(
        "MANAGEMENT_RACE_FACTS owner batch IDs selected/admission held before competing fixture registry deletion; both live grant directions gone on replay/reopen; sibling issuance/execution/reply unchanged; delete-first batch does not recreate endpoints; component deletion, not public retention Remove"
    );
}
