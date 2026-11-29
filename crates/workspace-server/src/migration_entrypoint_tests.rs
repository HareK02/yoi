// These use the real store preflight/open boundary and independent file DBs.
#[test]
fn unsupported_server_versions_are_refused_without_rewriting_receipts() {
    for version in [1, 50, 144, 145, LATEST_SCHEMA_VERSION + 1] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("unsupported.db");
        let conn = Connection::open(&path).unwrap();
        configure_sqlite(&conn).unwrap();
        conn.execute("INSERT INTO __yoi_schema_migrations(version,name,applied_at) VALUES(?1,?2,'original-time')", params![version, SCHEMA_BASELINE_NAME]).unwrap();
        conn.execute_batch(
            "CREATE TABLE preserved(value TEXT); INSERT INTO preserved VALUES('original');",
        )
        .unwrap();
        drop(conn);
        assert!(SqliteWorkspaceStore::migration_plan(&path).is_err());
        assert!(SqliteWorkspaceStore::open_for_test(&path).is_err());
        let conn = Connection::open(&path).unwrap();
        assert_eq!(
            workspace_schema_migration_history(&conn).unwrap(),
            vec![(version, SCHEMA_BASELINE_NAME.into())]
        );
        assert_eq!(
            conn.query_row("SELECT value FROM preserved", [], |row| row
                .get::<_, String>(0))
                .unwrap(),
            "original"
        );
        assert_eq!(
            conn.query_row(
                "SELECT applied_at FROM __yoi_schema_migrations",
                [],
                |row| row.get::<_, String>(0)
            )
            .unwrap(),
            "original-time"
        );
    }
}

#[test]
fn retained_server_inputs_apply_only_the_missing_tail_and_reopen_without_new_receipts() {
    for version in OLDEST_SCHEMA_VERSION..=LATEST_SCHEMA_VERSION {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("retained.db");
        prepare_retained_schema(&path, version);
        let original =
            workspace_schema_migration_history(&Connection::open(&path).unwrap()).unwrap();
        let plan = SqliteWorkspaceStore::migration_plan(&path).unwrap();
        assert_eq!(plan.current_schema_version, version);
        assert_eq!(
            plan.migrations
                .iter()
                .map(|s| s.version)
                .collect::<Vec<_>>(),
            ((version + 1)..=LATEST_SCHEMA_VERSION).collect::<Vec<_>>()
        );
        drop(SqliteWorkspaceStore::open_for_test(&path).unwrap());
        let conn = Connection::open(&path).unwrap();
        let history = workspace_schema_migration_history(&conn).unwrap();
        assert_eq!(&history[..original.len()], original.as_slice());
        assert_eq!(
            history.len(),
            original.len() + (LATEST_SCHEMA_VERSION - version) as usize
        );
        drop(conn);
        drop(SqliteWorkspaceStore::open_for_test(&path).unwrap());
        assert_eq!(
            workspace_schema_migration_history(&Connection::open(&path).unwrap()).unwrap(),
            history
        );
    }
}

#[test]
fn corrupt_current_receipt_is_not_reinitialized() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("corrupt.db");
    drop(SqliteWorkspaceStore::open_for_test(&path).unwrap());
    let conn = Connection::open(&path).unwrap();
    conn.execute(
        "UPDATE __yoi_schema_migrations SET name='corrupt-receipt'",
        [],
    )
    .unwrap();
    let before = workspace_schema_migration_history(&conn).unwrap();
    drop(conn);
    assert!(SqliteWorkspaceStore::open_for_test(&path).is_err());
    assert_eq!(
        workspace_schema_migration_history(&Connection::open(path).unwrap()).unwrap(),
        before
    );
}

// The ordered tail dispatcher is the production mechanism. Append a test-only
// step to it rather than pretending that rejecting a future schema tests upgrades.
#[test]
fn appended_tail_executes_and_commits_ddl_data_and_receipt_once() {
    fn append(conn: &Connection) -> Result<()> {
        let tx = conn.unchecked_transaction()?;
        tx.execute_batch("CREATE TABLE future_probe(value TEXT NOT NULL CHECK(value='preserved')); INSERT INTO future_probe VALUES('preserved');")?;
        tx.execute(
            "INSERT INTO __yoi_schema_migrations(version,name) VALUES(?1,'test-only appended tail')",
            [LATEST_SCHEMA_VERSION + 1],
        )?;
        tx.commit()?;
        Ok(())
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("append.db");
    drop(SqliteWorkspaceStore::open_for_test(&path).unwrap());
    let conn = Connection::open(&path).unwrap();
    configure_sqlite(&conn).unwrap();
    let mut implementations = MIGRATIONS.to_vec();
    implementations.push(Migration {
        version: LATEST_SCHEMA_VERSION + 1,
        name: "test-only appended tail",
        apply: append,
    });
    let steps =
        pending_workspace_migration_steps(current_schema_version(&conn).unwrap(), &implementations);
    assert_eq!(steps.len(), 1);
    conn.execute_batch(&format!("CREATE TRIGGER fail_append BEFORE INSERT ON __yoi_schema_migrations WHEN NEW.version={} BEGIN SELECT RAISE(ABORT,'append fault'); END;", LATEST_SCHEMA_VERSION + 1)).unwrap();
    let before = workspace_schema_migration_history(&conn).unwrap();
    assert!(apply_workspace_migration_steps(&conn, &steps, &implementations).is_err());
    assert!(!table_exists(&conn, "future_probe").unwrap());
    assert_eq!(workspace_schema_migration_history(&conn).unwrap(), before);
    conn.execute_batch("DROP TRIGGER fail_append").unwrap();
    apply_workspace_migration_steps(&conn, &steps, &implementations).unwrap();
    assert!(
        conn.execute("INSERT INTO future_probe VALUES('wrong')", [])
            .is_err()
    );
    drop(conn);
    let conn = Connection::open(&path).unwrap();
    assert_eq!(
        conn.query_row("SELECT value FROM future_probe", [], |r| r
            .get::<_, String>(0))
            .unwrap(),
        "preserved"
    );
    let steps =
        pending_workspace_migration_steps(current_schema_version(&conn).unwrap(), &implementations);
    assert!(steps.is_empty());
    apply_workspace_migration_steps(&conn, &steps, &implementations).unwrap();
    assert_eq!(
        workspace_schema_migration_history(&conn).unwrap().last(),
        Some(&(LATEST_SCHEMA_VERSION + 1, "test-only appended tail".into()))
    );
}

#[test]
fn retained_and_current_open_refuse_weakened_guards_without_repair() {
    for version in 146..=148 {
        for corruption in [
            "DROP INDEX worker_control_grants_subject;",
            "DROP TRIGGER plugin_plan_snapshot_immutable;",
            "DROP TRIGGER ticket_legacy_orchestrator_delivery_no_insert;",
            "DROP TRIGGER ticket_legacy_orchestrator_start_no_insert;",
            "DROP VIEW ticket_active_worker_assignments; CREATE VIEW ticket_active_worker_assignments AS SELECT * FROM ticket_worker_assignments WHERE role='orchestrator';",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("drift.db");
            prepare_retained_schema(&path, version);
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(corruption).unwrap();
            let schema = |c: &Connection| {
                c.prepare("SELECT type,name,sql FROM sqlite_schema WHERE sql IS NOT NULL ORDER BY type,name").unwrap().query_map([], |r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?))).unwrap().collect::<rusqlite::Result<Vec<_>>>().unwrap()
            };
            let before = schema(&conn);
            let receipts = workspace_schema_migration_history(&conn).unwrap();
            assert!(
                SqliteWorkspaceStore::migration_plan(&path).is_err(),
                "{version}: {corruption}"
            );
            assert!(
                SqliteWorkspaceStore::open_for_test(&path).is_err(),
                "{version}: {corruption}"
            );
            assert_eq!(schema(&conn), before);
            assert_eq!(workspace_schema_migration_history(&conn).unwrap(), receipts);
        }
    }
}
