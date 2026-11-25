//! Component coverage: neutral Service -> Backend admission port -> real SQLite grants.
//! The owning Feature's admission is replaced by a Workspace-owner check; these
//! tests do not claim signed Subject creation, Runtime execution or Journal release.
use super::*;
use crate::store::{
    ControlPlaneStore, SqliteWorkspaceStore, WorkerControlGrantRecord, WorkerRegistryRecord,
    WorkspaceRecord,
};
use rusqlite::params;
use server_api::authorization::{
    CoreWorkerExecutionGrant, CoreWorkerGrantParent, CoreWorkerGrantSource,
    PermissionReferenceEncoding,
};
use worker_runtime::identity::RuntimeWorkerRef;

#[path = "worker_management_boundary_tests.rs"]
mod boundary;

struct OwnerAdmission {
    account: String,
}
impl CurrentManagementOwner for OwnerAdmission {
    fn authorize_owner(
        &self,
        conn: &Connection,
        workspace: &str,
        _: &WorkerManagementOwnerConnection,
    ) -> Result<()> {
        crate::launch_policy::require_owner(conn, workspace, &self.account)
    }
    fn authorize(
        &self,
        conn: &Connection,
        workspace: &str,
        _: &WorkerManagementConnection,
    ) -> Result<()> {
        crate::launch_policy::require_owner(conn, workspace, &self.account)
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    path: std::path::PathBuf,
    store: Arc<SqliteWorkspaceStore>,
    parent: RuntimeWorkerRef,
    child: RuntimeWorkerRef,
    request: WorkerManagementConnection,
    original: WorkerControlGrantRecord,
    execution: CoreWorkerExecutionGrant,
}
impl Fixture {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("management.sqlite");
        let store = Arc::new(SqliteWorkspaceStore::open_api_fixture(&path).unwrap());
        store
            .upsert_workspace(&WorkspaceRecord {
                workspace_id: "workspace".into(),
                owner_account_id: "owner-account".into(),
                display_name: "Management".into(),
                state: "active".into(),
                created_at: "1".into(),
                updated_at: "1".into(),
            })
            .await
            .unwrap();
        let memory = store.get_workspace_memory_settings("workspace").unwrap();
        let reserved = store
            .reserve_worker_create(
                "workspace",
                "runtime",
                "parent-create",
                "parent-intent",
                Some("management:owner"),
                &memory,
            )
            .unwrap();
        let lease = reserved.singleton.unwrap();
        let parent = lease.worker.clone();
        let child_reserved = store
            .reserve_worker_create(
                "workspace",
                "runtime",
                "child-create",
                "child-intent",
                None,
                &memory,
            )
            .unwrap();
        let child = RuntimeWorkerRef::new("runtime", child_reserved.worker_id.to_string());
        Self::register(&store, &parent);
        Self::register(&store, &child);
        let execution = CoreWorkerExecutionGrant {
            grant_id: "execution".into(),
            workspace_id: "workspace".into(),
            creation_operation_id: "child-create".into(),
            runtime_id: child.runtime_id.clone(),
            worker_id: child.worker_id.clone(),
            profile: "builtin:coder".into(),
            profile_digest: "frozen-profile".into(),
            assignment: Default::default(),
            reference_encoding: PermissionReferenceEncoding::FeatureSetsV2,
            issuance_ceiling: Some(vec![]),
            source: CoreWorkerGrantSource::Delegation {
                parent: CoreWorkerGrantParent::SubjectBody {
                    subject_id: "fixture-origin".into(),
                    source_change_id: "issued-policy".into(),
                    runtime_id: parent.runtime_id.clone(),
                    worker_id: parent.worker_id.clone(),
                },
            },
        };
        store.bind_core_worker_execution_grant(&execution).unwrap();
        let original = WorkerControlGrantRecord {
            workspace_id: "workspace".into(),
            grant_id: "spawn".into(),
            controller: parent.clone(),
            subject: child.clone(),
            relation: "spawned".into(),
            origin: "worker_spawn".into(),
            permissions: vec!["observe".into(), "send_input".into()],
            operation_id: "spawn-operation".into(),
            created_at: "1".into(),
            revoked_at: None,
        };
        store.create_worker_control_grant(&original).unwrap();
        store
            .create_worker_control_grant(&WorkerControlGrantRecord {
                grant_id: "reply".into(),
                controller: child.clone(),
                subject: parent.clone(),
                relation: "reply".into(),
                origin: "execution_grant".into(),
                permissions: vec!["notify".into()],
                operation_id: "reply-operation".into(),
                ..original.clone()
            })
            .unwrap();
        let request = WorkerManagementConnection {
            allocation_key: "parent-create".into(),
            owner_key: lease.key,
            owner_generation: lease.generation,
            controller: parent.clone(),
            spawn_grant_id: "spawn".into(),
        };
        Self {
            _dir: dir,
            path,
            store,
            parent,
            child,
            request,
            original,
            execution,
        }
    }
    fn register(store: &SqliteWorkspaceStore, worker: &RuntimeWorkerRef) {
        store
            .upsert_worker_registry(&WorkerRegistryRecord {
                workspace_id: "workspace".into(),
                worker: worker.clone(),
                display_name: "Worker".into(),
                profile: None,
                retention_state: "normal".into(),
                transcript_ref: None,
                session_ref: None,
                summary_ref: None,
                diagnostics_ref: None,
                created_at: "1".into(),
                updated_at: "1".into(),
            })
            .unwrap();
    }
    fn service(&self, account: &str) -> BackendWorkerManagementService<OwnerAdmission> {
        BackendWorkerManagementService::new(
            self.store.clone(),
            "workspace".into(),
            OwnerAdmission {
                account: account.into(),
            },
        )
    }
    fn successor(&self) -> RuntimeWorkerRef {
        // Store component only: real allocation/removal APIs, not a full Subject release.
        self.store
            .delete_worker_registry("workspace", &self.parent)
            .unwrap();
        let memory = self
            .store
            .get_workspace_memory_settings("workspace")
            .unwrap();
        let next = self
            .store
            .reserve_worker_create(
                "workspace",
                "runtime",
                "successor-create",
                "successor-intent",
                Some("management:owner"),
                &memory,
            )
            .unwrap()
            .singleton
            .unwrap()
            .worker;
        Self::register(&self.store, &next);
        next
    }
}

#[tokio::test]
async fn management_continuity_projects_successor_without_rewriting_grants_or_execution() {
    let f = Fixture::new().await;
    f.service("owner-account")
        .connect_spawned(&f.request)
        .unwrap();
    f.service("owner-account")
        .connect_spawned(&f.request)
        .unwrap();
    assert_eq!(
        f.store
            .get_active_worker_control_grant("workspace", &f.parent, &f.child)
            .unwrap()
            .unwrap()
            .grant_id,
        "spawn"
    );
    let next = f.successor();
    assert!(
        f.store
            .get_active_worker_control_grant("workspace", &f.parent, &f.child)
            .unwrap()
            .is_none()
    );
    let active = f
        .store
        .get_active_worker_control_grant("workspace", &next, &f.child)
        .unwrap()
        .unwrap();
    assert_eq!(active.grant_id, "spawn");
    assert_eq!(active.permissions, f.original.permissions);
    assert_eq!(
        f.store
            .get_worker_control_grant("workspace", "spawn")
            .unwrap(),
        Some(f.original.clone())
    );
    assert_eq!(
        f.store
            .core_worker_execution_grant("workspace", &f.child.runtime_id, &f.child.worker_id)
            .unwrap(),
        Some(f.execution.clone())
    );
    assert!(
        f.store
            .get_active_worker_control_grant("workspace", &f.child, &f.parent)
            .unwrap()
            .is_none(),
        "fixed old target is not forwarded"
    );
    let reply = f
        .store
        .get_active_worker_control_grant("workspace", &f.child, &next)
        .unwrap()
        .unwrap();
    assert_eq!(reply.grant_id, "reply");
    assert_eq!(reply.permissions, vec!["notify"]);
    let reopened = SqliteWorkspaceStore::open_for_test(&f.path).unwrap();
    assert_eq!(
        reopened
            .list_active_worker_control_grants("workspace", &next, 1)
            .unwrap(),
        vec![active]
    );
    assert!(
        f.service("owner-account")
            .connect_spawned(&f.request)
            .is_err(),
        "old lease cannot connect after succession"
    );
    reopened
        .revoke_worker_control_grant("workspace", "spawn", "revoked")
        .unwrap();
    assert!(
        f.store
            .get_active_worker_control_grant("workspace", &next, &f.child)
            .unwrap()
            .is_none()
    );
    assert!(
        f.store
            .get_worker_control_grant("workspace", "spawn")
            .unwrap()
            .unwrap()
            .revoked_at
            .is_some()
    );
    reopened
        .delete_worker_registry("workspace", &f.child)
        .unwrap();
    assert!(
        f.store
            .get_worker_control_grant("workspace", "spawn")
            .unwrap()
            .is_none()
    );
    assert!(
        f.store
            .get_worker_control_grant("workspace", "reply")
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn management_continuity_denies_unbound_owner_and_preserves_explicit_revocation() {
    let f = Fixture::new().await;
    assert!(
        f.service("other-account")
            .connect_spawned(&f.request)
            .unwrap_err()
            .is_authorization_denial()
    );
    assert_eq!(
        f.store
            .get_worker_control_grant("workspace", "spawn")
            .unwrap(),
        Some(f.original.clone())
    );
    let mut request = f.request.clone();
    request.owner_generation += 1;
    assert!(
        f.service("owner-account")
            .connect_spawned(&request)
            .is_err()
    );
    request = f.request.clone();
    request.allocation_key = "foreign-allocation".into();
    assert!(
        f.service("owner-account")
            .connect_spawned(&request)
            .is_err()
    );
    request = f.request.clone();
    request.owner_key = "management:another-owner".into();
    assert!(
        f.service("owner-account")
            .connect_spawned(&request)
            .is_err()
    );
    f.store
        .revoke_worker_control_grant("workspace", "reply", "revoked")
        .unwrap();
    f.service("owner-account")
        .connect_spawned(&f.request)
        .unwrap();
    assert!(
        f.store
            .get_active_worker_control_grant("workspace", &f.child, &f.parent)
            .unwrap()
            .is_none()
    );
    f.store
        .revoke_worker_control_grant("workspace", "spawn", "revoked")
        .unwrap();
    assert!(
        f.service("owner-account")
            .connect_spawned(&f.request)
            .is_err()
    );
}

#[tokio::test]
async fn management_continuity_excludes_peer_and_mismatched_direct_provenance() {
    let f = Fixture::new().await;
    let peer = WorkerControlGrantRecord {
        grant_id: "peer".into(),
        relation: "peer".into(),
        origin: "peer_link".into(),
        operation_id: "peer".into(),
        ..f.original.clone()
    };
    f.store.create_worker_control_grant(&peer).unwrap();
    let mut request = f.request.clone();
    request.spawn_grant_id = "peer".into();
    assert!(
        f.service("owner-account")
            .connect_spawned(&request)
            .is_err()
    );
    let foreign = RuntimeWorkerRef::new("runtime", "unrelated");
    Fixture::register(&f.store, &foreign);
    let forged = WorkerControlGrantRecord {
        grant_id: "unproven".into(),
        subject: foreign,
        operation_id: "unproven".into(),
        ..f.original.clone()
    };
    f.store.create_worker_control_grant(&forged).unwrap();
    request.spawn_grant_id = "unproven".into();
    assert!(
        f.service("owner-account")
            .connect_spawned(&request)
            .is_err()
    );
    assert!(
        f.store
            .get_active_worker_control_grant("workspace", &f.parent, &f.child)
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn management_continuity_keeps_lifecycle_source_identity_after_succession() {
    use crate::store::{WorkerLifecycleEvent, WorkerLifecycleOutcome};
    let f = Fixture::new().await;
    f.service("owner-account")
        .connect_spawned(&f.request)
        .unwrap();
    let event = WorkerLifecycleEvent {
        event_id: "run:session:entry".into(),
        occurred_at: "2026-11-24T18:00:00Z".into(),
        outcome: WorkerLifecycleOutcome::Completed,
        session_entry_ref: Some("entry".into()),
        run_id: None,
    };
    f.store
        .capture_worker_lifecycle("workspace", "spawn", &event)
        .unwrap();
    let before = f.store.pending_worker_lifecycle("workspace", 10).unwrap();
    assert_eq!(before.len(), 1);
    let next = f.successor();
    f.store
        .capture_worker_lifecycle("workspace", "spawn", &event)
        .unwrap();
    let after = f.store.pending_worker_lifecycle("workspace", 10).unwrap();
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].delivery_id, before[0].delivery_id);
    assert_eq!(after[0].parent, f.parent);
    assert!(
        f.store
            .get_active_worker_control_grant("workspace", &next, &f.child)
            .unwrap()
            .is_some()
    );
}

fn assert_endpoint_integrity(conn: &Connection, grant: &WorkerControlGrantRecord) {
    for column in ["workspace_id", "runtime_id", "worker_id"] {
        let error = conn
            .execute(
                &format!("UPDATE worker_registry SET {column}='missing' WHERE workspace_id=?1 AND runtime_id=?2 AND worker_id=?3"),
                params![grant.workspace_id, grant.controller.runtime_id, grant.controller.worker_id],
            )
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Referenced Worker identity cannot change"),
            "{column}: {error}"
        );
    }
    for column in [
        "controller_runtime_id",
        "controller_worker_id",
        "subject_runtime_id",
        "subject_worker_id",
    ] {
        let error = conn
            .execute(
                &format!("UPDATE worker_control_grants SET {column}='missing' WHERE workspace_id=?1 AND grant_id=?2"),
                params![grant.workspace_id, grant.grant_id],
            )
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Worker control endpoints must exist"),
            "{column}: {error}"
        );
    }
    assert_eq!(conn.execute(
        "UPDATE worker_registry SET display_name='Renamed',runtime_id=runtime_id,worker_id=worker_id WHERE workspace_id=?1 AND runtime_id=?2 AND worker_id=?3",
        params![grant.workspace_id, grant.controller.runtime_id, grant.controller.worker_id],
    ).unwrap(), 1);
}

#[tokio::test]
async fn management_continuity_preserves_ordinary_endpoint_constraints_and_deletion() {
    let f = Fixture::new().await;
    let mut missing = f.original.clone();
    missing.grant_id = "missing-endpoint".into();
    missing.operation_id = "missing-endpoint".into();
    missing.subject.worker_id = "missing".into();
    assert!(f.store.create_worker_control_grant(&missing).is_err());
    f.store
        .with_conn(|conn| {
            assert_endpoint_integrity(conn, &f.original);
            Ok(())
        })
        .unwrap();
    f.store
        .delete_worker_registry("workspace", &f.parent)
        .unwrap();
    for id in ["spawn", "reply"] {
        assert!(
            f.store
                .get_worker_control_grant("workspace", id)
                .unwrap()
                .is_none()
        );
    }
}

#[tokio::test]
async fn management_continuity_preserves_connected_endpoint_constraints_and_rejects_schema_drift() {
    let f = Fixture::new().await;
    f.service("owner-account")
        .connect_spawned(&f.request)
        .unwrap();
    f.store
        .with_conn(|conn| {
            assert_endpoint_integrity(conn, &f.original);
            Ok(())
        })
        .unwrap();
    f.store
        .revoke_worker_control_grant("workspace", "spawn", "revoked")
        .unwrap();
    f.store
        .with_conn(|conn| {
            assert_endpoint_integrity(conn, &f.original);
            conn.execute_batch("DROP TRIGGER worker_control_grant_registry_identity_changed;")?;
            Ok(())
        })
        .unwrap();
    let error = SqliteWorkspaceStore::open_for_test(&f.path)
        .err()
        .expect("missing constraint must reject open");
    assert!(
        error
            .to_string()
            .contains("Worker management receipt/shape mismatch"),
        "{error}"
    );
    assert_eq!(
        f.store
            .get_worker_control_grant("workspace", "spawn")
            .unwrap()
            .unwrap()
            .revoked_at
            .as_deref(),
        Some("revoked")
    );
}

#[test]
fn management_continuity_migration_preserves_issuance_and_rolls_back_as_one_change() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("upgrade.sqlite");
    crate::store::prepare_retained_test_schema(&path, 143);
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch("PRAGMA foreign_keys=ON;
        INSERT INTO accounts(account_id,kind,handle,display_name,created_at,updated_at) VALUES('owner','user','owner','Owner','1','1');
        INSERT INTO workspaces(workspace_id,owner_account_id,display_name,state,created_at,updated_at) VALUES('workspace','owner','Workspace','active','1','1');
        INSERT INTO worker_registry(workspace_id,runtime_id,worker_id,display_name,retention_state,created_at,updated_at) VALUES('workspace','runtime','parent','Parent','normal','1','1'),('workspace','runtime','child','Child','normal','1','1');
        INSERT INTO worker_control_grants VALUES('preserved','workspace','runtime','parent','runtime','child','spawned','worker_spawn','[\"observe\"]','original-operation','original-time','revoked-time');
        INSERT INTO worker_lifecycle_scan_offers(workspace_id,grant_id,last_offered) VALUES('workspace','preserved',7);
        CREATE TRIGGER refuse_management_marker BEFORE INSERT ON __yoi_schema_migrations WHEN NEW.version=144 BEGIN SELECT RAISE(ABORT,'injected marker failure'); END;").unwrap();
    drop(conn);
    assert!(SqliteWorkspaceStore::open_for_test(&path).is_err());
    let conn = Connection::open(&path).unwrap();
    assert_eq!(
        conn.query_row(
            "SELECT max(version) FROM __yoi_schema_migrations",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        143
    );
    assert_eq!(conn.query_row("SELECT count(*) FROM pragma_table_info('worker_control_grants') WHERE name='continuation_key'",[],|r|r.get::<_,i64>(0)).unwrap(),0);
    conn.execute_batch("DROP TRIGGER refuse_management_marker;")
        .unwrap();
    drop(conn);
    let upgraded = SqliteWorkspaceStore::open_for_test(&path).unwrap();
    let saved = upgraded
        .get_worker_control_grant("workspace", "preserved")
        .unwrap()
        .unwrap();
    assert_eq!(saved.controller, RuntimeWorkerRef::new("runtime", "parent"));
    assert_eq!(saved.subject, RuntimeWorkerRef::new("runtime", "child"));
    assert_eq!(saved.operation_id, "original-operation");
    assert_eq!(saved.revoked_at.as_deref(), Some("revoked-time"));
    upgraded.with_conn(|conn| {
        assert_endpoint_integrity(conn, &saved);
        assert_eq!(conn.query_row("SELECT last_offered FROM worker_lifecycle_scan_offers WHERE grant_id='preserved'",[],|r|r.get::<_,i64>(0))?,7);
        assert_eq!(conn.query_row("SELECT count(*) FROM pragma_foreign_key_check",[],|r|r.get::<_,i64>(0))?,0);
        assert!(conn.execute("UPDATE worker_control_grants SET continuation_key='unbound' WHERE grant_id='preserved'",[]).is_err());
        Ok(())
    }).unwrap();
    let fresh = SqliteWorkspaceStore::in_memory_for_test().unwrap();
    let signature = |store: &SqliteWorkspaceStore| {
        store.with_conn(|conn| {
        let mut stmt=conn.prepare("SELECT name,type,\"notnull\",pk FROM pragma_table_info('worker_control_grants') ORDER BY cid")?;
        let rows=stmt.query_map([],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,i64>(2)?,r.get::<_,i64>(3)?)))?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
    }).unwrap()
    };
    assert_eq!(signature(&upgraded), signature(&fresh));
}

#[test]
fn management_continuity_migration_from_oldest_supported_retained_schema_reopens() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("oldest.sqlite");
    crate::store::prepare_retained_test_schema(&path, 52);
    let store = SqliteWorkspaceStore::open_for_test(&path).unwrap();
    store
        .with_conn(|conn| {
            assert_eq!(
                conn.query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| r
                    .get::<_, i64>(
                    0
                ))?,
                0
            );
            Ok(())
        })
        .unwrap();
    drop(store);
    SqliteWorkspaceStore::open_for_test(&path).unwrap();
}

#[tokio::test]
async fn management_continuity_owner_batch_replays_successor_without_replacing_receipt() {
    let f = Fixture::new().await;
    let owner = WorkerManagementOwnerConnection {
        allocation_key: f.request.allocation_key.clone(),
        owner_key: f.request.owner_key.clone(),
        owner_generation: f.request.owner_generation,
        controller: f.parent.clone(),
    };
    f.service("owner-account").connect_owner(&owner).unwrap();
    let receipt=f.store.with_conn(|conn| Ok(conn.query_row("SELECT continuation_connection_json FROM worker_control_grants WHERE grant_id='spawn'",[],|r|r.get::<_,String>(0))?)).unwrap();
    let next = f.successor();
    let successor = f
        .store
        .management_owner_connection("workspace", &owner.owner_key)
        .unwrap()
        .unwrap();
    assert_eq!(successor.controller, next);
    f.service("owner-account")
        .connect_owner(&successor)
        .unwrap();
    f.service("owner-account")
        .connect_owner(&successor)
        .unwrap();
    assert!(f.service("owner-account").connect_owner(&owner).is_err());
    let mut forged = successor.clone();
    forged.owner_generation += 1;
    assert!(f.service("owner-account").connect_owner(&forged).is_err());
    forged = successor.clone();
    forged.allocation_key = "forged".into();
    assert!(f.service("owner-account").connect_owner(&forged).is_err());
    f.store.with_conn(|conn| {
        assert_eq!(conn.query_row("SELECT continuation_connection_json FROM worker_control_grants WHERE grant_id='spawn'",[],|r|r.get::<_,String>(0))?,receipt);
        Ok(())
    }).unwrap();
    assert_eq!(
        f.store
            .get_active_worker_control_grant("workspace", &next, &f.child)
            .unwrap()
            .unwrap()
            .grant_id,
        "spawn"
    );
}

#[tokio::test]
async fn management_owner_batch_leaves_unproven_history_local_without_weakening_admission() {
    let f = Fixture::new().await;
    let unknown = RuntimeWorkerRef::new("runtime", "historical-no-core");
    Fixture::register(&f.store, &unknown);
    let mut historical = f.original.clone();
    historical.grant_id = "historical-no-core-grant".into();
    historical.operation_id = "historical-no-core-operation".into();
    historical.subject = unknown.clone();
    f.store.create_worker_control_grant(&historical).unwrap();
    let owner = WorkerManagementOwnerConnection {
        allocation_key: f.request.allocation_key.clone(),
        owner_key: f.request.owner_key.clone(),
        owner_generation: f.request.owner_generation,
        controller: f.parent.clone(),
    };
    assert!(
        f.service("not-owner")
            .connect_owner(&owner)
            .unwrap_err()
            .is_authorization_denial()
    );
    f.service("owner-account").connect_owner(&owner).unwrap();
    assert_eq!(
        f.store
            .get_worker_control_grant("workspace", &historical.grant_id)
            .unwrap(),
        Some(historical.clone())
    );
    assert!(
        f.store
            .core_worker_execution_grant("workspace", "runtime", &unknown.worker_id)
            .unwrap()
            .is_none()
    );
    let saved: Option<String> = f.store.with_conn(|conn| Ok(conn.query_row(
        "SELECT continuation_connection_json FROM worker_control_grants WHERE workspace_id=?1 AND grant_id=?2",
        params!["workspace", historical.grant_id], |row| row.get(0))?)).unwrap();
    assert!(
        saved.is_none(),
        "unproven history must not become a continuation"
    );
    let next = f.successor();
    let next_owner = f
        .store
        .management_owner_connection("workspace", &owner.owner_key)
        .unwrap()
        .unwrap();
    f.service("owner-account")
        .connect_owner(&next_owner)
        .unwrap();
    assert!(
        f.store
            .get_active_worker_control_grant("workspace", &next, &f.child)
            .unwrap()
            .is_some()
    );
    assert!(
        f.store
            .get_active_worker_control_grant("workspace", &next, &unknown)
            .unwrap()
            .is_none()
    );
    let before_grant = f
        .store
        .get_worker_control_grant("workspace", &f.original.grant_id)
        .unwrap();
    let continuations = || {
        f.store.with_conn(|conn| {
        let mut statement = conn.prepare("SELECT grant_id,continuation_connection_json FROM worker_control_grants WHERE workspace_id=?1 ORDER BY grant_id")?;
        Ok(statement.query_map(["workspace"], |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()?)
    }).unwrap()
    };
    let before_continuations = continuations();
    let mut stale = next_owner.clone();
    stale.owner_generation -= 1;
    let error = f
        .service("owner-account")
        .connect_owner(&stale)
        .unwrap_err();
    let worker::WorkspaceClientError::Request(message) = error else {
        panic!("stale owner must retain the singleton conflict classification, got {error:?}");
    };
    assert!(
        message.starts_with("Repository conflict: worker_singleton_fenced: "),
        "{message}"
    );
    eprintln!("OWNER_STALE_FACTS class=Request reason={message}");
    assert_eq!(
        f.store
            .management_owner_connection("workspace", &owner.owner_key)
            .unwrap(),
        Some(next_owner)
    );
    assert_eq!(
        f.store
            .get_worker_control_grant("workspace", &f.original.grant_id)
            .unwrap(),
        before_grant
    );
    assert_eq!(continuations(), before_continuations);
    assert_eq!(
        f.store
            .core_worker_execution_grant("workspace", &f.child.runtime_id, &f.child.worker_id)
            .unwrap(),
        Some(f.execution.clone())
    );
    eprintln!(
        "OWNER_HISTORY_FACTS missing-core history not adopted; proven child survives successor; foreign denied and stale owner fenced without lease/grant/continuation/execution changes"
    );
}

#[tokio::test]
async fn management_owner_admission_is_required_even_when_no_children_are_adoptable() {
    let f = Fixture::new().await;
    f.store
        .revoke_worker_control_grant("workspace", &f.original.grant_id, "revoked")
        .unwrap();
    let owner = f
        .store
        .management_owner_connection("workspace", &f.request.owner_key)
        .unwrap()
        .unwrap();
    assert!(
        f.service("not-owner")
            .connect_owner(&owner)
            .unwrap_err()
            .is_authorization_denial()
    );
    f.service("owner-account").connect_owner(&owner).unwrap();
    assert!(
        f.store
            .get_worker_control_grant("workspace", &f.original.grant_id)
            .unwrap()
            .unwrap()
            .revoked_at
            .is_some()
    );
}
