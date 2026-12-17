//! Real SQLite migration dispatch and transactions, with a test-only next schema.
//! Parent repository/Ticket tables are fixtures; no Git provider or notification runs.
use super::*;

fn rows(c: &Connection, table: &str) -> Vec<Vec<rusqlite::types::Value>> {
    let mut statement = c
        .prepare(&format!("SELECT * FROM {table} ORDER BY rowid"))
        .unwrap();
    let count = statement.column_count();
    statement
        .query_map([], |r| (0..count).map(|i| r.get(i)).collect())
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn schema(c: &Connection) -> Vec<(String, String)> {
    c.prepare("SELECT name,sql FROM sqlite_schema WHERE sql IS NOT NULL ORDER BY name")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn next_step(c: &Connection, version: i64) -> Result<(), MergeRequestError> {
    assert_eq!(version, SCHEMA_VERSION);
    let tx = c.unchecked_transaction()?;
    verify(&tx)?;
    verify_lifecycle_schema(&tx)?;
    publication::verify(&tx)?;
    // Non-idempotent DDL/data makes a repeated application observable. Existing
    // publication receipts remain immutable, not repurposed as migration markers.
    tx.execute_batch("CREATE TABLE merge_request_test_extension(
        merge_request_id TEXT PRIMARY KEY,source TEXT NOT NULL,applications INTEGER NOT NULL);
        INSERT INTO merge_request_test_extension SELECT merge_request_id,selector_from,1 FROM merge_requests;")?;
    tx.execute(
        "UPDATE merge_request_schema SET version=?1",
        [SCHEMA_VERSION + 1],
    )?;
    tx.commit()?;
    Ok(())
}

#[test]
fn future_step_adds_data_once_preserves_receipts_and_rolls_back_before_retry_on_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mr.sqlite3");
    let c = Connection::open(&path).unwrap();
    c.execute_batch("PRAGMA foreign_keys=ON;
        CREATE TABLE repositories(workspace_id TEXT,repository_id TEXT,PRIMARY KEY(workspace_id,repository_id));
        CREATE TABLE typed_tickets(workspace_id TEXT,ticket_id TEXT,PRIMARY KEY(workspace_id,ticket_id));
        INSERT INTO repositories VALUES('W','R');").unwrap();
    migrate(&c).unwrap();
    c.execute_batch("INSERT INTO merge_requests(workspace_id,merge_request_id,repository_id,selector_from,selector_to,created_at,updated_at)
        VALUES('W','MR','R','preserved-source','main','created','updated');").unwrap();
    // Model a retained receipt without changing its historical bytes via serde.
    let guard: String = c.query_row("SELECT sql FROM sqlite_schema WHERE name='merge_request_publication_history_no_insert'", [], |r| r.get(0)).unwrap();
    c.execute_batch("DROP TRIGGER merge_request_publication_history_no_insert;
        INSERT INTO merge_request_publications VALUES('W','receipt','MR','R','main','approval',1,' { \"outcome\": {\"kind\":\"published\"} } ');").unwrap();
    c.execute_batch(&guard).unwrap();
    let data = rows(&c, "merge_requests");
    let receipts = rows(&c, "merge_request_publications");
    c.execute_batch("CREATE TRIGGER fail_next_schema BEFORE UPDATE ON merge_request_schema WHEN NEW.version=18 BEGIN SELECT RAISE(ABORT,'injected next-step failure'); END;").unwrap();
    let before_schema = schema(&c);
    assert!(migrate_with(&c, SCHEMA_VERSION + 1, next_step).is_err());
    assert_eq!(schema(&c), before_schema);
    assert_eq!(
        schema_state(&c).unwrap(),
        SchemaState::Current(SCHEMA_VERSION)
    );
    assert_eq!(rows(&c, "merge_requests"), data);
    assert_eq!(rows(&c, "merge_request_publications"), receipts);
    c.execute_batch("DROP TRIGGER fail_next_schema").unwrap();
    drop(c);

    let c = Connection::open(&path).unwrap();
    c.execute_batch("PRAGMA foreign_keys=ON").unwrap();
    migrate_with(&c, SCHEMA_VERSION + 1, next_step).unwrap();
    assert_eq!(
        schema_state(&c).unwrap(),
        SchemaState::Current(SCHEMA_VERSION + 1)
    );
    let added: (String, String, i64) = c
        .query_row("SELECT * FROM merge_request_test_extension", [], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .unwrap();
    assert_eq!(added, ("MR".into(), "preserved-source".into(), 1));
    assert_eq!(rows(&c, "merge_requests"), data);
    assert_eq!(rows(&c, "merge_request_publications"), receipts);
    let after_schema = schema(&c);
    let extension = rows(&c, "merge_request_test_extension");
    drop(c);

    let c = Connection::open(&path).unwrap();
    migrate_with(&c, SCHEMA_VERSION + 1, |_, _| {
        panic!("step already applied")
    })
    .unwrap();
    assert_eq!(schema(&c), after_schema);
    assert_eq!(rows(&c, "merge_request_test_extension"), extension);
    assert_eq!(rows(&c, "merge_requests"), data);
    assert_eq!(rows(&c, "merge_request_publications"), receipts);
    assert!(
        c.execute_batch("DELETE FROM merge_request_publications")
            .is_err()
    );
}
