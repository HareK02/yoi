//! Real SQLite component integration: only the next schema definition is test-only.
//! The owning migration engine, history recognition, verification and host savepoint
//! remain production code. Run with `cargo test -p ticket --lib sqlite_schema`.

use rusqlite::types::Value;
use tempfile::tempdir;

use super::*;

pub(super) const EXTENSION_NAME: &str = "Test-only Ticket title projection";
const EXTENSION_SCHEMA: &str = "CREATE TABLE test_ticket_title_projection (
    workspace_id TEXT NOT NULL,
    ticket_id TEXT NOT NULL,
    title TEXT NOT NULL CHECK(length(title) > 0),
    PRIMARY KEY(workspace_id, ticket_id),
    FOREIGN KEY(workspace_id, ticket_id)
        REFERENCES typed_tickets(workspace_id, ticket_id) ON DELETE CASCADE
);";

pub(super) fn apply_extension(connection: &Connection) -> Result<()> {
    // Deliberately non-idempotent: replaying either DDL or backfill must fail.
    connection
        .execute_batch(EXTENSION_SCHEMA)
        .map_err(sqlite_err)?;
    connection
        .execute_batch(
            "INSERT INTO test_ticket_title_projection
             SELECT workspace_id, ticket_id, upper(title) FROM typed_tickets;",
        )
        .map_err(sqlite_err)
}

pub(super) fn collect_extension_diagnostics(
    connection: &Connection,
    diagnostics: &mut Vec<String>,
) -> Result<()> {
    let actual: Option<String> = connection
        .query_row(
            "SELECT sql FROM sqlite_schema WHERE type='table' AND name='test_ticket_title_projection'",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(sqlite_err)?;
    let normalize = |sql: &str| {
        sql.trim_end_matches(';')
            .split_whitespace()
            .collect::<String>()
    };
    if actual.as_deref().map(normalize) != Some(normalize(EXTENSION_SCHEMA)) {
        push_diagnostic(diagnostics, "invalid test-only Ticket projection".into());
    }
    collect_foreign_key_check_diagnostics(connection, "test_ticket_title_projection", diagnostics);
    Ok(())
}

fn preimage(connection: &Connection, version: i64) {
    connection.execute_batch("PRAGMA foreign_keys=ON").unwrap();
    match version {
        17 => {
            connection.execute_batch("BEGIN IMMEDIATE").unwrap();
            migrate_historical_sqlite_ticket_schema_in_transaction(
                connection,
                HistoricalTicketSchemaTarget::PlanRetired17,
            )
            .unwrap();
            connection.execute_batch("COMMIT").unwrap();
        }
        18 => {
            connection.execute_batch("BEGIN IMMEDIATE").unwrap();
            migrate_ticket_schema_to_in_transaction(
                connection,
                TicketSchemaShape::RelatedWorkers18,
            )
            .unwrap();
            connection.execute_batch("COMMIT").unwrap();
        }
        19 => migrate_sqlite_ticket_schema(connection).unwrap(),
        _ => unreachable!(),
    }
    connection.execute_batch(
        "INSERT INTO typed_tickets(workspace_id,ticket_id,slug,title,status,kind,priority,workflow_state,workflow_state_explicit)
         VALUES ('one','ticket','ticket','Retained title','open','task','P2','open',1),
                ('two','ticket','ticket','Other workspace','open','task','P2','open',1);
         INSERT INTO typed_ticket_events(workspace_id,ticket_id,event_index,event_ref,kind,body)
         VALUES ('one','ticket',-1,'ticket:-1','comment','Original requirements');
         CREATE TABLE host_work(value TEXT);"
    ).unwrap();
}

fn rows(connection: &Connection, table: &str) -> Vec<Vec<Value>> {
    let mut statement = connection
        .prepare(&format!("SELECT * FROM {table} ORDER BY rowid"))
        .unwrap();
    let count = statement.column_count();
    statement
        .query_map([], |row| (0..count).map(|i| row.get(i)).collect())
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

fn schema(connection: &Connection) -> Vec<(String, String, String)> {
    connection
        .prepare("SELECT type,name,sql FROM sqlite_schema WHERE sql IS NOT NULL ORDER BY type,name")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

fn extend(connection: &Connection) -> Result<()> {
    migrate_ticket_schema_to_in_transaction(connection, TicketSchemaShape::TestNext20)
}

fn assert_projection(connection: &Connection) {
    assert_eq!(
        rows(connection, "test_ticket_title_projection"),
        vec![
            vec![
                Value::Text("one".into()),
                Value::Text("ticket".into()),
                Value::Text("RETAINED TITLE".into()),
            ],
            vec![
                Value::Text("two".into()),
                Value::Text("ticket".into()),
                Value::Text("OTHER WORKSPACE".into()),
            ],
        ]
    );
    for sql in [
        "INSERT INTO test_ticket_title_projection VALUES('one','ticket','duplicate')",
        "INSERT INTO test_ticket_title_projection VALUES('other','ticket','cross-workspace')",
        "UPDATE test_ticket_title_projection SET title='' WHERE workspace_id='one'",
    ] {
        let error = connection.execute(sql, []).unwrap_err();
        assert_eq!(
            error.sqlite_error_code(),
            Some(rusqlite::ErrorCode::ConstraintViolation),
            "{sql}: {error}"
        );
    }
    verify_ticket_schema_shape(connection, TicketSchemaShape::TestNext20).unwrap();
}

#[test]
fn next_step_appends_once_preserves_data_constraints_and_host_commit_ownership() {
    for version in [17, 18, 19] {
        let temp = tempdir().unwrap();
        let path = temp.path().join("ticket.db");
        let connection = Connection::open(&path).unwrap();
        preimage(&connection, version);
        let tickets = rows(&connection, "typed_tickets");
        let events = rows(&connection, "typed_ticket_events");
        let history = rows(&connection, MIGRATION_TABLE);
        assert!(extend(&connection).is_err(), "host transaction required");
        assert!(!table_exists(&connection, "test_ticket_title_projection").unwrap());

        connection
            .execute_batch("BEGIN IMMEDIATE; INSERT INTO host_work VALUES('pending');")
            .unwrap();
        extend(&connection).unwrap();
        assert!(!connection.is_autocommit());
        assert_projection(&connection);
        assert_eq!(rows(&connection, "typed_tickets"), tickets);
        assert_eq!(rows(&connection, "typed_ticket_events"), events);
        let applied = rows(&connection, MIGRATION_TABLE);
        assert_eq!(&applied[..history.len()], history);
        let appended: Vec<_> = applied[history.len()..]
            .iter()
            .map(|row| (row[0].clone(), row[1].clone()))
            .collect();
        let expected: Vec<_> = [
            (18, "Ticket related Worker evidence"),
            (19, "Consolidate Ticket user posts into comments"),
            (20, EXTENSION_NAME),
        ]
        .into_iter()
        .filter(|(next, _)| *next > version)
        .map(|(next, name)| (Value::Integer(next), Value::Text(name.into())))
        .collect();
        assert_eq!(appended, expected);
        extend(&connection).unwrap();
        assert_eq!(rows(&connection, MIGRATION_TABLE), applied);
        let observer = Connection::open(&path).unwrap();
        assert_eq!(rows(&observer, MIGRATION_TABLE), history);
        assert!(!table_exists(&observer, "test_ticket_title_projection").unwrap());
        assert!(rows(&observer, "host_work").is_empty());
        drop(observer);
        connection.execute_batch("COMMIT").unwrap();
        drop(connection);

        let connection = Connection::open(&path).unwrap();
        connection.execute_batch("PRAGMA foreign_keys=ON").unwrap();
        connection.execute_batch("BEGIN IMMEDIATE").unwrap();
        extend(&connection).unwrap();
        assert!(!connection.is_autocommit());
        connection.execute_batch("COMMIT").unwrap();
        assert_projection(&connection);
        assert_eq!(rows(&connection, MIGRATION_TABLE), applied);
        assert_eq!(rows(&connection, "typed_tickets"), tickets);
        assert_eq!(rows(&connection, "typed_ticket_events"), events);
        assert_eq!(rows(&connection, "host_work").len(), 1);
        // The extension is not accepted by production startup, even in test builds.
        assert!(migrate_sqlite_ticket_schema(&connection).is_err());
        assert!(verify_sqlite_ticket_schema(&connection).is_err());
        assert_eq!(rows(&connection, MIGRATION_TABLE), applied);
        assert_projection(&connection);
    }
}

#[test]
fn next_step_receipt_failure_rolls_back_all_steps_and_allows_host_retry_or_rollback() {
    let temp = tempdir().unwrap();
    let path = temp.path().join("ticket.db");
    let connection = Connection::open(&path).unwrap();
    preimage(&connection, 17);
    connection
        .execute_batch(
            "CREATE TRIGGER reject_next_receipt BEFORE INSERT ON ticket_schema_migrations
         WHEN NEW.version=20 BEGIN SELECT RAISE(ABORT,'injected next receipt failure'); END;",
        )
        .unwrap();
    let before = schema(&connection);
    let history = rows(&connection, MIGRATION_TABLE);
    let tickets = rows(&connection, "typed_tickets");
    let events = rows(&connection, "typed_ticket_events");
    connection
        .execute_batch("BEGIN IMMEDIATE; INSERT INTO host_work VALUES('pending');")
        .unwrap();
    let error = extend(&connection).unwrap_err();
    assert!(error.to_string().contains("injected next receipt failure"));
    assert!(!connection.is_autocommit());
    assert_eq!(schema(&connection), before);
    assert_eq!(rows(&connection, MIGRATION_TABLE), history);
    assert_eq!(rows(&connection, "typed_tickets"), tickets);
    assert_eq!(rows(&connection, "typed_ticket_events"), events);
    assert_eq!(rows(&connection, "host_work").len(), 1);
    connection
        .execute_batch("DROP TRIGGER reject_next_receipt")
        .unwrap();
    extend(&connection).unwrap();
    assert_projection(&connection);
    assert!(!connection.is_autocommit());
    connection.execute_batch("ROLLBACK").unwrap();
    assert_eq!(schema(&connection), before);
    assert_eq!(rows(&connection, MIGRATION_TABLE), history);
    assert!(rows(&connection, "host_work").is_empty());
    connection
        .execute_batch("DROP TRIGGER reject_next_receipt; BEGIN IMMEDIATE;")
        .unwrap();
    extend(&connection).unwrap();
    let applied = rows(&connection, MIGRATION_TABLE);
    assert_eq!(applied.len(), history.len() + 3);
    assert_eq!(&applied[..history.len()], history);
    connection.execute_batch("COMMIT").unwrap();
    drop(connection);
    let connection = Connection::open(&path).unwrap();
    connection
        .execute_batch("PRAGMA foreign_keys=ON; BEGIN IMMEDIATE")
        .unwrap();
    extend(&connection).unwrap();
    connection.execute_batch("COMMIT").unwrap();
    assert_eq!(rows(&connection, MIGRATION_TABLE), applied);
    assert_eq!(rows(&connection, "typed_tickets"), tickets);
    assert_eq!(rows(&connection, "typed_ticket_events"), events);
    assert_projection(&connection);
}

#[test]
fn next_step_fresh_install_uses_direct_baseline_and_verification_rejects_weakened_constraints() {
    let connection = Connection::open_in_memory().unwrap();
    connection
        .execute_batch("PRAGMA foreign_keys=ON; BEGIN IMMEDIATE")
        .unwrap();
    extend(&connection).unwrap();
    let history = rows(&connection, MIGRATION_TABLE);
    assert_eq!(history.len(), 1);
    assert_eq!(history[0][0], Value::Integer(20));
    assert_eq!(history[0][1], Value::Text(BASELINE_MIGRATION_NAME.into()));
    connection.execute_batch("COMMIT").unwrap();
    connection
        .execute_batch(
            "DROP TABLE test_ticket_title_projection;
         CREATE TABLE test_ticket_title_projection (
             workspace_id TEXT NOT NULL, ticket_id TEXT NOT NULL, title TEXT NOT NULL,
             PRIMARY KEY(workspace_id,ticket_id)
         ); BEGIN IMMEDIATE;",
        )
        .unwrap();
    let before = schema(&connection);
    let error = extend(&connection).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("invalid test-only Ticket projection")
    );
    assert!(!connection.is_autocommit());
    assert_eq!(schema(&connection), before);
    assert_eq!(rows(&connection, MIGRATION_TABLE), history);
    connection.execute_batch("ROLLBACK").unwrap();
}
