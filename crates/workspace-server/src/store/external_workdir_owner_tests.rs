// Included in store::tests so the production-schema fixture remains shared.
#[test]
fn external_workdir_owner_fences_attach_after_revocation_in_the_write_transaction() {
    let fixture = CleanupStoreFixture::new();
    let mut link = fixture.link.clone();
    link.workdir_id = "external-b".into();
    link.alias = "second".into();
    // A caller's preflight observation can become stale before attachment write.
    assert_eq!(fixture.store.get_external_workdir_grant("cleanup-ws", "grant-b").unwrap().unwrap().status, "pending");
    assert!(fixture.store.update_external_workdir_grant_state("cleanup-ws", "grant-b", "provider-a", 1, "revoked", "4").unwrap());
    assert!(matches!(fixture.store.attach_worker_workdir(&link), Err(Error::WorkdirAttachmentConflict(_))));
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
    fixture.store.confirm_external_workdir_cleanup_release(&owner, "5").unwrap();
}

#[test]
fn external_workdir_owner_migration_preserves_known_and_unknown_ownership_atomically() {
    let fixture = CleanupStoreFixture::new();
    fixture.store.with_conn(|conn| {
        // Reconstruct schema 148 and its fresh baseline receipt, not just owner columns.
        conn.execute_batch("DROP TABLE runtime_enrollments; DROP TABLE runtime_enrollment_clock;")?;
        conn.execute_batch("DROP TRIGGER external_workdir_attach_fence_insert; DROP TRIGGER external_workdir_attach_fence_update; DROP TRIGGER external_workdir_owner_insert; DROP TRIGGER external_workdir_owner_update; ALTER TABLE external_workdir_grants DROP COLUMN resource_owner; UPDATE __yoi_schema_migrations SET version=148 WHERE version=150;")?;
        storage_formats::verify_history(conn, 148)?;
        conn.execute_batch("CREATE TEMP TRIGGER fail_owner_migration BEFORE INSERT ON __yoi_schema_migrations WHEN NEW.version=149 BEGIN SELECT RAISE(ABORT,'migration failure'); END;")?;
        assert!(external_workdir_owner::migrate(conn).is_err());
        storage_formats::verify_history(conn, 148)?;
        assert!(!conn.query_row("SELECT EXISTS(SELECT 1 FROM pragma_table_info('external_workdir_grants') WHERE name='resource_owner')", [], |r| r.get::<_,bool>(0))?);
        conn.execute_batch("DROP TRIGGER fail_owner_migration;")?;
        external_workdir_owner::migrate(conn)?;
        storage_formats::verify_history(conn, 149)?;
        let target = external_workdir_owner::read(conn, "cleanup-ws", "grant-a")?.unwrap().unwrap();
        assert_eq!(target.worker, fixture.link.worker);
        assert_eq!(target.connection_id, fixture.link.connection_id);
        assert!(external_workdir_owner::read(conn, "cleanup-ws", "grant-b")?.is_none(), "missing old history stays unknown, not never-attached");
        Ok(())
    }).unwrap();
}
