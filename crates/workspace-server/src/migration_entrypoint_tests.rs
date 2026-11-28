// These use the real store preflight/open boundary and independent file DBs.
#[test]
fn unsupported_server_versions_are_refused_without_rewriting_receipts() {
    for version in [1, 50, 144, LATEST_SCHEMA_VERSION + 1] {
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
        assert_eq!(
            history.first().unwrap(),
            &(version, SCHEMA_BASELINE_NAME.into())
        );
        assert_eq!(
            history.len(),
            (LATEST_SCHEMA_VERSION - version + 1) as usize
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
