// Real isolated SQLite exercises the removal transaction, FK retention, replay,
// restart and ABA. No provider/Runtime or public authorization is replaced or claimed.
use super::*;

fn fixture() -> (tempfile::TempDir, SqliteWorkspaceStore, RepositoryRecord) {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteWorkspaceStore::open_api_fixture(dir.path().join("server.db")).unwrap();
    store.with_conn(|conn| {
        conn.execute_batch("INSERT INTO accounts(account_id,kind,handle,display_name,created_at,updated_at) VALUES('owner','user','owner','Owner','1','1'); INSERT INTO workspaces(workspace_id,owner_account_id,display_name,state,created_at,updated_at) VALUES('ws','owner','Workspace','active','1','1');")?;
        Ok(())
    }).unwrap();
    let source = RepositorySource {
        kind: server_api::RepositorySourceKind::LocalPath,
        uri: dir.path().join("source").display().to_string(),
    };
    std::fs::create_dir(dir.path().join("source")).unwrap();
    std::fs::write(dir.path().join("source/keep"), "untouched").unwrap();
    let record = RepositoryRecord {
        workspace_id: "ws".into(),
        repository_id: "registration-one".into(),
        repository_key: "project".into(),
        kind: "git".into(),
        provider: Some("git".into()),
        source_fingerprint: crate::repository_source::repository_source_fingerprint(&source),
        source,
        default_ref: Some("develop".into()),
        observed_status: RepositoryObservedStatus::Unverified,
        observed_at: None,
        created_at: "1".into(),
        updated_at: "1".into(),
    };
    store.insert_repository(&record).unwrap();
    (dir, store, record)
}
fn request() -> UnregisterWorkspaceRepositoryRequest {
    UnregisterWorkspaceRepositoryRequest {
        expected_registration_id: "registration-one".into(),
        operation_key: "remove-one".into(),
    }
}
fn remove(
    store: &SqliteWorkspaceStore,
    request: &UnregisterWorkspaceRepositoryRequest,
) -> UnregisterWorkspaceRepositoryResponse {
    store
        .unregister_repository("ws", "project", "owner", request, "2")
        .unwrap()
}

#[test]
fn repository_unregister_restart_unknown_resend_and_same_key_aba_preserve_source() {
    let (dir, store, record) = fixture();
    let req = request();
    // Ignore the first returned receipt to model a committed but lost response.
    let first = remove(&store, &req);
    assert_eq!(first.outcome, Outcome::Unregistered);
    assert!(store.list_repositories("ws").unwrap().is_empty());
    assert!(store.repository_was_unregistered("ws", "project").unwrap());
    assert_eq!(
        std::fs::read_to_string(dir.path().join("source/keep")).unwrap(),
        "untouched"
    );
    drop(store);
    let store = SqliteWorkspaceStore::open_api_fixture(dir.path().join("server.db")).unwrap();
    assert_eq!(remove(&store, &req), first);
    let mut replacement = record.clone();
    replacement.repository_id = "registration-two".into();
    assert_eq!(
        store.insert_repository(&replacement).unwrap(),
        RepositoryInsertOutcome::Created
    );
    assert_eq!(remove(&store, &req), first);
    assert_eq!(
        remove(
            &store,
            &UnregisterWorkspaceRepositoryRequest {
                operation_key: "old-screen-new-request".into(),
                ..req.clone()
            }
        )
        .outcome,
        Outcome::Conflict
    );
    assert_eq!(
        remove(
            &store,
            &UnregisterWorkspaceRepositoryRequest {
                expected_registration_id: replacement.repository_id.clone(),
                ..req.clone()
            }
        )
        .outcome,
        Outcome::Conflict
    );
    assert_eq!(
        store.get_repository_by_key("ws", "project").unwrap(),
        Some(replacement)
    );
    assert!(
        store
            .with_conn(|conn| {
                conn.execute("DELETE FROM repositories WHERE workspace_id='ws'", [])?;
                Ok(())
            })
            .is_ok()
    );
    assert!(
        store.insert_repository(&record).is_err(),
        "retired immutable ID cannot be resurrected"
    );
}

#[test]
fn repository_unregister_references_are_typed_blockers_not_cascades() {
    for (blocker, setup) in [
        (
            Blocker::Artifact,
            "INSERT INTO artifacts(workspace_id,artifact_id,kind,uri,created_at,created_by_kind,created_by_key,created_by_display,repository_id) VALUES('ws','artifact','file','fixture','1','user','owner','Owner','registration-one')",
        ),
        (
            Blocker::MergeRequest,
            "INSERT INTO merge_requests(workspace_id,merge_request_id,repository_id,state,selector_from,selector_to,created_at,updated_at) VALUES('ws','mr','registration-one','{\"kind\":\"canceled\",\"from\":{\"kind\":\"implementation\"}}','source','develop','1','1')",
        ),
        (
            Blocker::Workdir,
            "INSERT INTO workdir_registry(workspace_id,workdir_id,source_kind,runtime_id,repository_id,materialization_status,cleanliness,created_at,updated_at) VALUES('ws','workdir','repository','runtime','registration-one','present','clean','1','1')",
        ),
        (
            Blocker::TicketTarget,
            "INSERT INTO typed_tickets(workspace_id,ticket_id,slug,title,status,kind,priority,workflow_state,workflow_state_explicit) VALUES('ws','ticket','ticket','Ticket','open','ticket','P2','open',1); INSERT INTO typed_ticket_targets(workspace_id,ticket_id,ordinal,repository_key,access) VALUES('ws','ticket',0,'project','read_write')",
        ),
        (
            Blocker::InProgressOperation,
            "INSERT INTO workdir_create_operations(workspace_id,operation_id,request_fingerprint,repository_id,resolved_runtime_id,config_projection_digest,working_directory_id,state,created_at,updated_at) VALUES('ws','create','input','registration-one','runtime','config','workdir','pending','1','1')",
        ),
    ] {
        let (_dir, store, record) = fixture();
        store
            .with_conn(|conn| {
                conn.execute_batch(setup)?;
                Ok(())
            })
            .unwrap();
        let result = remove(&store, &request());
        assert_eq!(result.outcome, Outcome::Blocked, "{blocker:?}");
        assert_eq!(result.blockers, vec![blocker]);
        assert_eq!(
            store.get_repository("ws", "registration-one").unwrap(),
            Some(record)
        );
        assert!(!store.repository_was_unregistered("ws", "project").unwrap());
        let (_removed_dir, removed_store, _) = fixture();
        assert_eq!(
            remove(&removed_store, &request()).outcome,
            Outcome::Unregistered
        );
        assert!(
            removed_store
                .with_conn(|conn| {
                    conn.execute_batch(setup)?;
                    Ok(())
                })
                .is_err(),
            "new reference after removal must fail: {blocker:?}"
        );
    }
}

#[test]
fn repository_unregister_terminal_operation_history_survives_but_stale_retry_cannot_start() {
    let (_dir, store, _) = fixture();
    store.with_conn(|conn| {
        conn.execute_batch("INSERT INTO workdir_create_operations(workspace_id,operation_id,request_fingerprint,repository_id,resolved_runtime_id,config_projection_digest,working_directory_id,state,created_at,updated_at) VALUES('ws','create','input','registration-one','runtime','config','workdir','failed','1','1')")?;
        Ok(())
    }).unwrap();
    assert_eq!(remove(&store, &request()).outcome, Outcome::Unregistered);
    store.with_conn(|conn| {
        assert!(conn.execute("UPDATE workdir_create_operations SET state='pending' WHERE operation_id='create'", []).is_err());
        assert_eq!(conn.query_row("SELECT state FROM workdir_create_operations WHERE operation_id='create'", [], |row| row.get::<_,String>(0))?, "failed");
        Ok(())
    }).unwrap();
}

#[test]
fn repository_unregister_migration_preserves_rows_and_rolls_back_on_failure() {
    let (dir, current_store, record) = fixture();
    drop(current_store);
    let path = dir.path().join("retained153.db");
    super::super::tests::prepare_retained_schema(&path, 153);
    let conn = Connection::open(&path).unwrap();
    configure_sqlite(&conn).unwrap();
    conn.execute_batch("INSERT INTO accounts(account_id,kind,handle,display_name,created_at,updated_at) VALUES('owner','user','owner','Owner','1','1'); INSERT INTO workspaces(workspace_id,owner_account_id,display_name,state,created_at,updated_at) VALUES('ws','owner','Workspace','active','1','1');").unwrap();
    conn.execute("INSERT INTO repositories(workspace_id,repository_id,repository_key,kind,provider,uri,source_kind,source_uri,default_ref,source_fingerprint,observed_status,created_at,updated_at) VALUES('ws','registration-one','project','git','git',?1,?2,?1,'develop',?3,'unverified','1','1')", params![record.source.uri,record.source.kind.as_str(),record.source_fingerprint]).unwrap();
    (|conn: &Connection| -> Result<()> {
        storage_formats::verify_history(conn, 153)?;
        // Force failure after the receipt table DDL, not in preflight validation.
        // This unrelated migration-table trigger collides with the new trigger name.
        conn.execute_batch("CREATE TRIGGER repository_retired_identity BEFORE INSERT ON __yoi_schema_migrations BEGIN SELECT 1; END;")?;
        storage_formats::verify_history(conn, 153)?;
        assert!(migrate(conn).is_err());
        assert!(!table_exists(conn, "repository_unregistration_receipts")?);
        assert_eq!(current_schema_version(conn)?,153);
        conn.execute_batch("DROP TRIGGER repository_retired_identity;")?;
        migrate(conn)?;
        storage_formats::verify_history(conn,154)?;
        Ok(())
    })(&conn).unwrap();
    let store = SqliteWorkspaceStore::from_connection_for_test(conn).unwrap();
    assert_eq!(
        store.get_repository("ws", "registration-one").unwrap(),
        Some(record)
    );
    assert_eq!(remove(&store, &request()).outcome, Outcome::Unregistered);
}

#[test]
fn repository_unregister_configuration_binding_is_current_not_historical() {
    use crate::config_source::WorkspaceConfigSchemaProvider;
    use config_source::{
        ConfigContentType, ConfigEntry, ConfigTreeSnapshot, DEFAULT_IMPORT_POLICY_VERSION,
        DEFAULT_SCHEMA_VERSION, SnapshotEnvironment, ToolchainContract, VirtualPath,
        WorkspaceConfigSchemaBundle,
    };
    let (_dir, store, _) = fixture();
    let path = VirtualPath::parse("main.dcdl").unwrap();
    let source = "{ repository_access = { project = { ssh = { credential = \"deploy\"; host_trust = \"host\"; access = \"read_only\"; }; }; }; } as WorkspaceConfigSchema";
    let snapshot = ConfigTreeSnapshot::from_entries(vec![
        ConfigEntry::new(path.clone(), ConfigContentType::Decodal, source).unwrap(),
    ])
    .unwrap();
    let schema = WorkspaceConfigSchemaBundle::compose(vec![
        crate::repository_access::RepositoryAccessConfigSchemaProvider
            .contribution()
            .unwrap(),
    ])
    .unwrap();
    let contract = ToolchainContract::with_schema_bundle(
        DEFAULT_SCHEMA_VERSION,
        vec![path],
        DEFAULT_IMPORT_POLICY_VERSION,
        schema,
    );
    let evaluation = SnapshotEnvironment::new(snapshot.clone())
        .evaluate_contract(&contract)
        .unwrap();
    let state = crate::config_source::WorkspaceConfigState {
        snapshot,
        contract,
        projection_digest: evaluation.projection_digest,
    };
    // This component fixture supplies a stored evaluated tree, not credential
    // adoption/lease authority. Removal must not ignore its current key binding.
    store
        .with_immediate_transaction(|tx| {
            crate::config_source::insert_materialized_state(tx, "ws", &state, "1")
        })
        .unwrap();
    assert_eq!(
        remove(&store, &request()).blockers,
        vec![Blocker::ConfigurationBinding]
    );
    store
        .with_conn(|conn| {
            conn.execute(
                "DELETE FROM workspace_config_trees WHERE workspace_id='ws'",
                [],
            )?;
            Ok(())
        })
        .unwrap();
    assert_eq!(remove(&store, &request()).outcome, Outcome::Unregistered);
    store.with_conn(|conn| {
        assert!(conn.query_row("SELECT EXISTS(SELECT 1 FROM workspace_config_tree_history WHERE workspace_id='ws')", [], |row| row.get::<_,bool>(0))?);
        Ok(())
    }).unwrap();
}

#[test]
fn repository_unregister_failed_delete_rolls_back_success_receipt_and_registration() {
    let (dir, store, record) = fixture();
    store.with_conn(|conn| {
        conn.execute_batch("CREATE TRIGGER fail_repository_delete BEFORE DELETE ON repositories BEGIN SELECT RAISE(ABORT, 'injected delete failure after receipt insert'); END;")?;
        Ok(())
    }).unwrap();
    let error = store
        .unregister_repository("ws", "project", "owner", &request(), "2")
        .unwrap_err();
    assert!(
        error.to_string().contains("injected delete failure"),
        "{error}"
    );
    assert_eq!(
        store.get_repository_by_key("ws", "project").unwrap(),
        Some(record)
    );
    assert!(!store.repository_was_unregistered("ws", "project").unwrap());
    assert_eq!(
        std::fs::read_to_string(dir.path().join("source/keep")).unwrap(),
        "untouched"
    );
    store
        .with_conn(|conn| {
            assert_eq!(
                conn.query_row(
                    "SELECT count(*) FROM repository_unregistration_receipts",
                    [],
                    |row| row.get::<_, i64>(0)
                )?,
                0
            );
            conn.execute_batch("DROP TRIGGER fail_repository_delete;")?;
            Ok(())
        })
        .unwrap();
    // Rolled-back receipt cannot poison an exact retry or falsely report success.
    assert_eq!(remove(&store, &request()).outcome, Outcome::Unregistered);
}

#[test]
fn repository_unregister_revalidates_owner_even_for_committed_replay() {
    let (_dir, store, _) = fixture();
    assert!(matches!(
        store.unregister_repository("ws", "project", "not-owner", &request(), "2"),
        Err(Error::WorkspacePermissionDenied(_))
    ));
    assert!(
        store
            .get_repository_by_key("ws", "project")
            .unwrap()
            .is_some()
    );
    let receipt = remove(&store, &request());
    store.with_conn(|conn| {
        conn.execute_batch("INSERT INTO accounts(account_id,kind,handle,display_name,created_at,updated_at) VALUES('new-owner','user','new-owner','New Owner','1','1'); UPDATE workspaces SET owner_account_id='new-owner' WHERE workspace_id='ws';")?;
        Ok(())
    }).unwrap();
    assert!(matches!(
        store.unregister_repository("ws", "project", "owner", &request(), "3"),
        Err(Error::WorkspacePermissionDenied(_))
    ));
    assert_eq!(
        store
            .unregister_repository("ws", "project", "new-owner", &request(), "3")
            .unwrap(),
        receipt
    );
}
