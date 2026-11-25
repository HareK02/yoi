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
    let grandchild = RuntimeWorkerRef::new("runtime", "grandchild");
    Fixture::register(&f.store, &grandchild);
    let grandchild_execution = CoreWorkerExecutionGrant {
        grant_id: "grandchild-execution".into(),
        worker_id: grandchild.worker_id.clone(),
        creation_operation_id: "grandchild-create".into(),
        source: CoreWorkerGrantSource::Delegation {
            parent: CoreWorkerGrantParent::WorkerGrant {
                grant_id: f.execution.grant_id.clone(),
                runtime_id: f.child.runtime_id.clone(),
                worker_id: f.child.worker_id.clone(),
            },
        },
        ..f.execution.clone()
    };
    f.store
        .bind_core_worker_execution_grant(&grandchild_execution)
        .unwrap();
    let grandchild_relation = WorkerControlGrantRecord {
        grant_id: "grandchild-spawn".into(),
        controller: f.child.clone(),
        subject: grandchild.clone(),
        operation_id: "grandchild-spawn".into(),
        ..f.original.clone()
    };
    f.store
        .create_worker_control_grant(&grandchild_relation)
        .unwrap();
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
    assert_eq!(saved.len(), 11);
    assert_eq!(
        saved
            .iter()
            .filter(|(_, receipt)| receipt.is_some())
            .count(),
        10
    );
    assert_eq!(
        saved
            .iter()
            .find(|(grant, _)| grant == "grandchild-spawn")
            .unwrap()
            .1,
        None
    );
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
    assert!(
        reopened
            .get_active_worker_control_grant("workspace", &next, &grandchild)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        reopened
            .get_active_worker_control_grant("workspace", &f.child, &grandchild)
            .unwrap(),
        Some(grandchild_relation.clone())
    );
    assert_eq!(
        reopened
            .get_worker_control_grant("workspace", &grandchild_relation.grant_id)
            .unwrap(),
        Some(grandchild_relation)
    );
    assert_eq!(
        reopened
            .core_worker_execution_grant("workspace", &grandchild.runtime_id, &grandchild.worker_id)
            .unwrap(),
        Some(grandchild_execution)
    );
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
        "MANAGEMENT_BATCH_FACTS initially unbound forward/reverse=10; one owner batch binds all5 beyond discovery bound2; exact replay/successor/reopen preserve original receipts/issuance/execution; unique5; proven WorkerGrant grandchild stays with immediate parent/unbound/unexpanded"
    );
}

struct FailSecondChildAdmission {
    calls: std::sync::atomic::AtomicUsize,
}
impl CurrentManagementOwner for FailSecondChildAdmission {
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
        if self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 1 {
            return Err(Error::WorkspacePermissionDenied(
                "injected second-child admission failure".into(),
            ));
        }
        Ok(())
    }
}

#[tokio::test]
async fn management_owner_connection_failure_rolls_back_receipts_then_reopens_and_replays() {
    let f = Fixture::new().await;
    let (sibling, sibling_grant, sibling_execution) = add_child(&f, "repair-sibling");
    let receipts = |store: &SqliteWorkspaceStore| {
        store.with_conn(|conn| {
            let mut stmt = conn.prepare("SELECT grant_id,continuation_key,continuation_side,continuation_connection_json FROM worker_control_grants WHERE workspace_id='workspace' ORDER BY grant_id")?;
            stmt.query_map([], |r| Ok((r.get::<_,String>(0)?,r.get::<_,Option<String>>(1)?,r.get::<_,Option<String>>(2)?,r.get::<_,Option<String>>(3)?)))?.collect::<rusqlite::Result<Vec<_>>>().map_err(crate::Error::from)
        }).unwrap()
    };
    let unbound = receipts(&f.store);
    assert_eq!(unbound.len(), 4);
    assert!(
        unbound
            .iter()
            .all(|(_, key, side, receipt)| key.is_none() && side.is_none() && receipt.is_none())
    );
    let service = BackendWorkerManagementService::new(
        f.store.clone(),
        "workspace".into(),
        FailSecondChildAdmission {
            calls: std::sync::atomic::AtomicUsize::new(0),
        },
    );
    let error = service.connect_owner(&owner(&f)).unwrap_err();
    assert!(
        matches!(
            error,
            worker::WorkspaceClientError::AuthorizationRejected { status: 403 }
        ),
        "{error:?}"
    );
    assert_eq!(
        service
            .authority
            .calls
            .load(std::sync::atomic::Ordering::SeqCst),
        2,
        "first child bound before second admission fails"
    );
    assert_eq!(
        receipts(&f.store),
        unbound,
        "real transaction rolls back first child and reply, not just failed row"
    );
    let reopened = Arc::new(SqliteWorkspaceStore::open_for_test(&f.path).unwrap());
    assert_eq!(receipts(&reopened), unbound);
    assert_eq!(
        reopened
            .management_owner_connection("workspace", &f.request.owner_key)
            .unwrap(),
        Some(owner(&f))
    );
    let repair = BackendWorkerManagementService::new(
        reopened.clone(),
        "workspace".into(),
        OwnerAdmission {
            account: "owner-account".into(),
        },
    );
    repair.connect_owner(&owner(&f)).unwrap();
    let committed = receipts(&reopened);
    assert_eq!(committed.len(), 4);
    assert!(
        committed
            .iter()
            .all(
                |(_, key, side, receipt)| key.as_deref() == Some(f.request.owner_key.as_str())
                    && side.is_some()
                    && receipt.is_some()
            )
    );
    repair.connect_owner(&owner(&f)).unwrap();
    repair.connect_spawned(&f.request).unwrap();
    assert_eq!(
        receipts(&reopened),
        committed,
        "both exact connection replays preserve original receipts"
    );
    for (child, grant, execution) in [
        (&f.child, &f.original, &f.execution),
        (&sibling, &sibling_grant, &sibling_execution),
    ] {
        assert_eq!(
            reopened
                .get_worker_control_grant("workspace", &grant.grant_id)
                .unwrap(),
            Some(grant.clone())
        );
        assert_eq!(
            reopened
                .get_active_worker_control_grant("workspace", &f.parent, child)
                .unwrap()
                .unwrap()
                .grant_id,
            grant.grant_id
        );
        assert!(
            reopened
                .get_active_worker_control_grant("workspace", child, &f.parent)
                .unwrap()
                .is_some()
        );
        assert_eq!(
            reopened
                .core_worker_execution_grant("workspace", &child.runtime_id, &child.worker_id)
                .unwrap(),
            Some(execution.clone())
        );
    }
    eprintln!(
        "MANAGEMENT_REPAIR_FACTS component second-child admission403 after first bind; canonical four receipts fully rolled back; owner/grants/execution unchanged; reopened real owner/connect_spawned exact replay commits four stable receipts with same issuance; Subject Host/initialization and Runtime not claimed"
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
