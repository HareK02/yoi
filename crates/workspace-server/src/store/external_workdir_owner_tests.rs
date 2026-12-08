// Included in store::tests so the production-schema fixture remains shared.
#[test]
fn external_workdir_owner_fences_attach_after_revocation_in_the_write_transaction() {
    let fixture = CleanupStoreFixture::new();
    let mut link = fixture.link.clone();
    link.workdir_id = "external-b".into();
    link.alias = "second".into();
    // A caller's preflight observation can become stale before attachment write.
    assert_eq!(
        fixture
            .store
            .get_external_workdir_grant("cleanup-ws", "grant-b")
            .unwrap()
            .unwrap()
            .status,
        "pending"
    );
    assert!(
        fixture
            .store
            .update_external_workdir_grant_state(
                "cleanup-ws",
                "grant-b",
                "provider-a",
                1,
                "revoked",
                "4"
            )
            .unwrap()
    );
    assert!(matches!(
        fixture.store.attach_worker_workdir(&link),
        Err(Error::WorkdirAttachmentConflict(_))
    ));
    fixture.store.with_conn(|conn| {
        // The same guard protects reserved/other SQL attachment writers.
        assert!(conn.execute("INSERT INTO worker_workdir_links(workspace_id,runtime_id,worker_id,workdir_id,alias,capabilities,linked_at,connection_id) SELECT workspace_id,runtime_id,worker_id,'external-b','second',capabilities,'5','new-connection' FROM worker_workdir_links WHERE workdir_id='external-a'", []).is_err());
        assert!(conn.query_row("SELECT NOT EXISTS(SELECT 1 FROM worker_workdir_links WHERE workdir_id='external-b')", [], |r| r.get::<_,bool>(0))?);
        Ok(())
    }).unwrap();
    fixture.detach();
    fixture.store.with_conn(|conn| {
        assert!(conn.execute("UPDATE worker_workdir_links SET unlinked_at=NULL,connection_id='new-connection' WHERE workdir_id='external-a'", []).is_err());
        Ok(())
    }).unwrap();
}

#[test]
fn external_workdir_owner_current_locator_supersedes_empty_fence_snapshot() {
    let fixture = CleanupStoreFixture::new();
    fixture.store.with_conn(|conn| {
        // A historical empty snapshot cannot veto a later source observation.
        conn.execute("UPDATE external_workdir_grants SET cleanup_error=json_set(cleanup_error,'$.resource_snapshot.target',json('null')) WHERE grant_id='grant-a'", [])?;
        Ok(())
    }).unwrap();
    let owner = fixture.admit();
    assert_eq!(owner.operation().request, fixture.request);
    fixture
        .store
        .confirm_external_workdir_cleanup_release(&owner, "5")
        .unwrap();
}

#[test]
fn external_workdir_owner_migration_preserves_known_and_unknown_ownership_atomically() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("external-owner.db");
    prepare_retained_schema(&path, 148);
    let conn = Connection::open(&path).unwrap();
    configure_sqlite(&conn).unwrap();
    let worker = RuntimeWorkerRef::new("runtime-a", "00000000-0000-7000-8000-000000000001");
    let connection_id = "historical-connection";
    {
        let tx = conn.unchecked_transaction().unwrap();
        // Seed retained ownership evidence, not a current DB relabeled as historical.
        tx.execute_batch("INSERT INTO accounts(account_id,kind,handle,display_name,created_at,updated_at)
            VALUES('cleanup-owner','user','cleanup-owner','Owner','1','1');
            INSERT INTO workspaces(workspace_id,owner_account_id,display_name,state,created_at,updated_at)
            VALUES('cleanup-ws','cleanup-owner','Cleanup','active','1','1');
            INSERT INTO worker_registry(workspace_id,runtime_id,worker_id,display_name,retention_state,created_at,updated_at)
            VALUES('cleanup-ws','runtime-a','00000000-0000-7000-8000-000000000001','Worker','normal','1','1');
            INSERT INTO external_workdir_grants(grant_id,workspace_id,workdir_id,provider_instance_id,display_name,permissions,created_by,created_at,generation,status,updated_at)
            VALUES('grant-a','cleanup-ws','external-a','provider-a','External','read_write','cleanup-owner','1',1,'revoked','3'),
                  ('grant-b','cleanup-ws','external-b','provider-a','External','read_write','cleanup-owner','1',1,'pending','1');
            INSERT INTO workdir_registry(workspace_id,workdir_id,source_kind,external_grant_id,materialization_status,cleanliness,created_at,updated_at)
            VALUES('cleanup-ws','external-a','external_grant','grant-a','pending','unknown','1','1'),
                  ('cleanup-ws','external-b','external_grant','grant-b','pending','unknown','1','1');").unwrap();
        tx.execute("INSERT INTO worker_workdir_links(workspace_id,runtime_id,worker_id,workdir_id,alias,capabilities,linked_at,connection_id)
            VALUES('cleanup-ws',?1,?2,'external-a','external','read_write','2',?3)",
            params![worker.runtime_id, worker.worker_id, connection_id]).unwrap();
        tx.commit().unwrap();
    }
    storage_formats::verify_history(&conn, 148).unwrap();
    conn.execute_batch("CREATE TEMP TRIGGER fail_owner_migration BEFORE INSERT ON __yoi_schema_migrations WHEN NEW.version=149 BEGIN SELECT RAISE(ABORT,'migration failure'); END;").unwrap();
    assert!(external_workdir_owner::migrate(&conn).is_err());
    storage_formats::verify_history(&conn, 148).unwrap();
    assert!(!conn.query_row("SELECT EXISTS(SELECT 1 FROM pragma_table_info('external_workdir_grants') WHERE name='resource_owner')", [], |r| r.get::<_,bool>(0)).unwrap());
    conn.execute_batch("DROP TRIGGER fail_owner_migration;")
        .unwrap();
    external_workdir_owner::migrate(&conn).unwrap();
    storage_formats::verify_history(&conn, 149).unwrap();
    let target = external_workdir_owner::read(&conn, "cleanup-ws", "grant-a")
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(target.worker, worker);
    assert_eq!(target.connection_id, connection_id);
    assert!(
        external_workdir_owner::read(&conn, "cleanup-ws", "grant-b")
            .unwrap()
            .is_none(),
        "missing old history stays unknown, not never-attached"
    );
}
