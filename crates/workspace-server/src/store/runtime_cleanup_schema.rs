use super::*;

pub(super) const MIGRATION_NAME: &str = "Runtime cleanup batch receipts";
pub(super) const SCHEMA: &str = "
CREATE TABLE runtime_cleanup_receipts (
    workspace_id TEXT NOT NULL,
    batch_id TEXT NOT NULL,
    fingerprint TEXT NOT NULL,
    receipt_json TEXT NOT NULL CHECK(json_valid(receipt_json)),
    PRIMARY KEY (workspace_id, batch_id)
);";

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Exclusive)?;
    if current_schema_version(&tx)? != 157 {
        return Err(Error::Store(
            "Runtime cleanup receipts require Workspace schema 157".into(),
        ));
    }
    storage_formats::verify_history(&tx, 157)?;
    tx.execute_batch(SCHEMA)?;
    tx.execute(
        "INSERT INTO __yoi_schema_migrations(version,name) VALUES(158,?1)",
        [MIGRATION_NAME],
    )?;
    storage_formats::verify_history(&tx, 158)?;
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fresh_and_upgraded_receipts_enforce_workspace_batch_identity_and_valid_json_on_reopen() {
        for version in [OLDEST_SCHEMA_VERSION, LATEST_SCHEMA_VERSION] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("workspace.db");
            prepare_retained_test_schema(&path, version);
            drop(SqliteWorkspaceStore::open_for_test(&path).unwrap());
            let conn = Connection::open(&path).unwrap();
            let insert = "INSERT INTO runtime_cleanup_receipts
                          (workspace_id,batch_id,fingerprint,receipt_json) VALUES(?1,?2,?3,?4)";
            let receipt = r#"{"operation_ids":["op"]}"#;
            conn.execute(insert, ["w", "b", "original", receipt])
                .unwrap();
            conn.execute(insert, ["other", "b", "other", "{}"]).unwrap();
            conn.execute(insert, ["w", "next", "next", "{}"]).unwrap();
            for values in [
                [Some("w"), Some("b"), Some("changed"), Some("{}")],
                [Some("w"), Some("bad"), Some("f"), Some("{")],
                [None, Some("new"), Some("f"), Some("{}")],
                [Some("w"), None, Some("f"), Some("{}")],
                [Some("w"), Some("new"), None, Some("{}")],
                [Some("w"), Some("new"), Some("f"), None],
            ] {
                let error = conn.execute(insert, values).unwrap_err();
                assert_eq!(
                    error.sqlite_error_code(),
                    Some(rusqlite::ErrorCode::ConstraintViolation),
                    "schema {version}: {values:?}"
                );
            }
            drop(conn);
            let store = SqliteWorkspaceStore::open_for_test(&path).unwrap();
            store
                .with_conn(|conn| {
                    let saved: (String, String) = conn.query_row(
                        "SELECT fingerprint,receipt_json FROM runtime_cleanup_receipts
                         WHERE workspace_id='w' AND batch_id='b'",
                        [],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )?;
                    assert_eq!(saved, ("original".into(), receipt.into()));
                    Ok(())
                })
                .unwrap();
        }
    }

    #[test]
    fn failed_migration_receipt_rolls_back_table_and_allows_retry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workspace.db");
        prepare_retained_test_schema(&path, 157);
        let conn = Connection::open(&path).unwrap();
        configure_sqlite(&conn).unwrap();
        let before = workspace_schema_migration_history(&conn).unwrap();
        conn.execute_batch(
            "CREATE TEMP TRIGGER fail_receipt BEFORE INSERT ON main.__yoi_schema_migrations
             WHEN NEW.version=158 BEGIN SELECT RAISE(ABORT,'receipt fault'); END;",
        )
        .unwrap();
        let error = migrate(&conn).unwrap_err();
        assert!(error.to_string().contains("receipt fault"), "{error}");
        drop(conn);
        let conn = Connection::open(&path).unwrap();
        assert!(!table_exists(&conn, "runtime_cleanup_receipts").unwrap());
        assert_eq!(workspace_schema_migration_history(&conn).unwrap(), before);
        drop(conn);
        drop(SqliteWorkspaceStore::open_for_test(&path).unwrap());
        let conn = Connection::open(&path).unwrap();
        assert!(table_exists(&conn, "runtime_cleanup_receipts").unwrap());
        assert_eq!(
            workspace_schema_migration_history(&conn).unwrap().last(),
            Some(&(158, MIGRATION_NAME.into()))
        );
    }
}
