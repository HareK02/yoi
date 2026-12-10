//! Real SQLite component coverage through backend and Host transaction entry points.
//! No Runtime/registry is installed. Host authorization/router integration is owned
//! by the server; these tests prove storage, replay, isolation and migration only.
use super::*;
use rusqlite::types::Value;
use tempfile::tempdir;

fn source() -> serde_json::Value {
    serde_json::json!({"runtime_id":"caller-runtime","worker_id":"caller-worker"})
}
fn request(key: &str) -> TicketRelatedWorkerAddRequest {
    TicketRelatedWorkerAddRequest {
        runtime_id: "removed-runtime".into(),
        worker_id: "removed-worker".into(),
        operation_key: key.into(),
    }
}
fn page(
    backend: &SqliteTicketBackend,
    ticket: &str,
    cursor: Option<String>,
    limit: usize,
) -> Result<TicketRelatedWorkersPage> {
    backend.related_workers(
        ticket.to_owned().into(),
        TicketRelatedWorkersQuery {
            cursor,
            limit: Some(limit),
        },
    )
}
fn rows(conn: &Connection, table: &str) -> Vec<Vec<Value>> {
    let mut statement = conn
        .prepare(&format!("SELECT * FROM {table} ORDER BY rowid"))
        .unwrap();
    let count = statement.column_count();
    statement
        .query_map([], |r| (0..count).map(|i| r.get(i)).collect())
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

#[test]
fn additions_are_multiple_immutable_evidence_and_exact_replay_survives_reopen() {
    let dir = tempdir().unwrap();
    let backend = SqliteTicketBackend::open(dir.path().join("relations.db"), "w").unwrap();
    let ticket = backend.create(NewTicket::new("Evidence")).unwrap().id;
    let before = backend.show(ticket.clone().into()).unwrap();
    let before_side_effects = {
        let conn = backend.open_connection().unwrap();
        [
            "ticket_worker_assignments",
            "ticket_current_worker_assignments",
            "ticket_assignment_operations",
            "typed_ticket_service_outbox",
        ]
        .map(|table| (table, rows(&conn, table)))
    };
    let first = backend
        .add_related_worker(ticket.clone().into(), request("one"), &source(), "actor")
        .unwrap();
    let second = backend
        .add_related_worker(ticket.clone().into(), request("two"), &source(), "actor")
        .unwrap();
    let mut other_worker = request("three");
    other_worker.worker_id = "another-worker".into();
    let third = backend
        .add_related_worker(ticket.clone().into(), other_worker, &source(), "actor")
        .unwrap();
    assert_ne!(first.record_id, second.record_id);
    assert_ne!(first.worker_id, third.worker_id);
    assert_eq!(first.runtime_id, "removed-runtime");
    assert_eq!(first.worker_id, "removed-worker");
    assert_eq!(first.actor, "actor");
    assert!(!first.at.is_empty());
    let reopened = SqliteTicketBackend::open_verified(backend.db_path(), "w").unwrap();
    assert_eq!(
        reopened
            .add_related_worker(ticket.clone().into(), request("one"), &source(), "actor")
            .unwrap(),
        first
    );
    let records = page(&reopened, &ticket, None, 100).unwrap().items;
    assert_eq!(records.len(), 3);
    for record in [&first, &second, &third] {
        assert!(records.contains(record));
    }
    let after = reopened.show(ticket.clone().into()).unwrap();
    assert_eq!(before.document, after.document);
    assert_eq!(before.meta, after.meta);
    assert_eq!(before.events, after.events);
    let conn = reopened.open_connection().unwrap();
    for (table, original_rows) in before_side_effects {
        assert_eq!(rows(&conn, table), original_rows, "{table}");
    }
    for sql in [
        "UPDATE typed_ticket_related_workers SET actor='replacement'",
        "DELETE FROM typed_ticket_related_workers",
        "INSERT OR REPLACE INTO typed_ticket_related_workers SELECT * FROM typed_ticket_related_workers",
    ] {
        assert!(conn.execute(sql, []).is_err(), "{sql}");
    }
    assert_eq!(page(&reopened, &ticket, None, 100).unwrap().items, records);
}

#[test]
fn same_worker_can_be_related_to_two_tickets_without_moving_either_record() {
    let dir = tempdir().unwrap();
    let backend = SqliteTicketBackend::open(dir.path().join("relations.db"), "w").unwrap();
    let first_ticket = backend.create(NewTicket::new("First")).unwrap().id;
    let second_ticket = backend.create(NewTicket::new("Second")).unwrap().id;
    let first = backend
        .add_related_worker(
            first_ticket.clone().into(),
            request("first"),
            &source(),
            "actor",
        )
        .unwrap();
    let second = backend
        .add_related_worker(
            second_ticket.clone().into(),
            request("second"),
            &source(),
            "actor",
        )
        .unwrap();
    assert_eq!(first.runtime_id, second.runtime_id);
    assert_eq!(first.worker_id, second.worker_id);
    assert_eq!(first.ticket_id, first_ticket);
    assert_eq!(second.ticket_id, second_ticket);
    assert_ne!(first.record_id, second.record_id);

    let reopened = SqliteTicketBackend::open_verified(backend.db_path(), "w").unwrap();
    assert_eq!(
        page(&reopened, &first_ticket, None, 100).unwrap().items,
        vec![first]
    );
    assert_eq!(
        page(&reopened, &second_ticket, None, 100).unwrap().items,
        vec![second]
    );
    let conn = reopened.open_connection().unwrap();
    assert!(rows(&conn, "ticket_worker_assignments").is_empty());
    assert!(rows(&conn, "ticket_current_worker_assignments").is_empty());
}

#[test]
fn replay_is_bound_to_complete_input_ticket_and_authenticated_source() {
    let dir = tempdir().unwrap();
    let backend = SqliteTicketBackend::open(dir.path().join("relations.db"), "w").unwrap();
    let ticket = backend.create(NewTicket::new("Evidence")).unwrap().id;
    let other = backend.create(NewTicket::new("Other")).unwrap().id;
    backend
        .add_related_worker(ticket.clone().into(), request("key"), &source(), "actor")
        .unwrap();
    let mut changed = request("key");
    changed.worker_id = "different".into();
    for (target, input, caller, actor) in [
        (&other, request("key"), source(), "actor"),
        (&ticket, changed, source(), "actor"),
        (
            &ticket,
            request("key"),
            serde_json::json!({"runtime_id":"other","worker_id":"caller-worker"}),
            "actor",
        ),
        (&ticket, request("key"), source(), "other-actor"),
    ] {
        assert!(matches!(
            backend.add_related_worker(target.clone().into(), input, &caller, actor),
            Err(TicketError::OperationFingerprintMismatch { .. })
        ));
    }
    assert_eq!(page(&backend, &ticket, None, 100).unwrap().items.len(), 1);
    assert!(page(&backend, &other, None, 100).unwrap().items.is_empty());
}

#[test]
fn keyset_pages_reject_foreign_scopes_invalid_limits_and_malformed_cursors() {
    let dir = tempdir().unwrap();
    let backend = SqliteTicketBackend::open(dir.path().join("relations.db"), "w").unwrap();
    let ticket = backend.create(NewTicket::new("Evidence")).unwrap().id;
    let other = backend.create(NewTicket::new("Other")).unwrap().id;
    for key in ["one", "two", "three"] {
        backend
            .add_related_worker(ticket.clone().into(), request(key), &source(), "actor")
            .unwrap();
    }
    let first = page(&backend, &ticket, None, 2).unwrap();
    let cursor = first.next_cursor.unwrap();
    let second = page(&backend, &ticket, Some(cursor.clone()), 2).unwrap();
    assert_eq!(first.items.len(), 2);
    assert_eq!(second.items.len(), 1);
    assert!(second.next_cursor.is_none());
    assert!(
        !first
            .items
            .iter()
            .any(|a| a.record_id == second.items[0].record_id)
    );
    assert!(
        page(&backend, &ticket, None, 3)
            .unwrap()
            .next_cursor
            .is_none()
    );
    assert!(page(&backend, &other, Some(cursor.clone()), 2).is_err());
    let conn = backend.open_connection().unwrap();
    assert!(
        sqlite_ticket_related_workers(
            &conn,
            "foreign",
            &ticket,
            TicketRelatedWorkersQuery {
                cursor: Some(cursor),
                limit: Some(2)
            }
        )
        .is_err()
    );
    for limit in [0, 101, usize::MAX] {
        assert!(page(&backend, &ticket, None, limit).is_err());
    }
    for cursor in ["not-json".into(), "x".repeat(16385)] {
        assert!(page(&backend, &ticket, Some(cursor), 1).is_err());
    }
    assert!(matches!(
        page(&backend, "missing", None, 1),
        Err(TicketError::NotFound(_))
    ));
    assert!(
        backend
            .add_related_worker("missing".into(), request("missing"), &source(), "actor")
            .is_err()
    );
    for value in ["".into(), "\ninvalid".into(), "x".repeat(1025)] {
        let mut input = request("invalid");
        input.worker_id = value;
        assert!(
            backend
                .add_related_worker(ticket.clone().into(), input, &source(), "actor")
                .is_err()
        );
    }
    assert!(
        backend
            .add_related_worker(
                ticket.into(),
                request("no-source"),
                &serde_json::json!({}),
                "actor"
            )
            .is_err()
    );
}

#[test]
fn host_transaction_keeps_commit_ownership_and_failed_insert_leaves_no_receipt() {
    let dir = tempdir().unwrap();
    let backend = SqliteTicketBackend::open(dir.path().join("relations.db"), "w").unwrap();
    let ticket = backend.create(NewTicket::new("Evidence")).unwrap().id;
    let conn = backend.open_connection().unwrap();
    let add = || {
        sqlite_ticket_add_related_worker_in_transaction(
            &conn,
            "w",
            &ticket,
            &request("key"),
            &source(),
            "actor",
        )
    };
    assert!(add().is_err());
    conn.execute_batch("CREATE TABLE host_work(value TEXT); BEGIN IMMEDIATE; INSERT INTO host_work VALUES('pending');
      CREATE TRIGGER reject_relation BEFORE INSERT ON typed_ticket_related_workers BEGIN SELECT RAISE(ABORT,'injected insert failure'); END;").unwrap();
    assert!(
        add()
            .unwrap_err()
            .to_string()
            .contains("injected insert failure")
    );
    assert!(!conn.is_autocommit());
    assert!(rows(&conn, "typed_ticket_related_workers").is_empty());
    assert_eq!(rows(&conn, "host_work").len(), 1);
    conn.execute_batch("DROP TRIGGER reject_relation").unwrap();
    let first = add().unwrap();
    assert_eq!(add().unwrap(), first);
    assert!(
        page(&backend, &ticket, None, 100).unwrap().items.is_empty(),
        "uncommitted to other connection"
    );
    conn.execute_batch("ROLLBACK").unwrap();
    assert!(rows(&conn, "typed_ticket_related_workers").is_empty());
    assert!(rows(&conn, "host_work").is_empty());
    conn.execute_batch("BEGIN IMMEDIATE").unwrap();
    let saved = add().unwrap();
    conn.execute_batch("COMMIT").unwrap();
    assert_eq!(
        page(&backend, &ticket, None, 100).unwrap().items,
        vec![saved]
    );
}

fn historical(conn: &Connection) {
    conn.execute_batch(include_str!("../tests/fixtures/schema16.sql"))
        .unwrap();
    conn.execute_batch("PRAGMA foreign_keys=ON;
      INSERT INTO typed_tickets(workspace_id,ticket_id,slug,title,status,kind,priority,workflow_state,workflow_state_explicit)
        VALUES('w','t','t','Evidence','open','task','P2','open',1),('other','t','t','Other','open','task','P2','open',1);
      INSERT INTO ticket_worker_assignments(workspace_id,ticket_id,assignment_id,role,principal_kind,runtime_id,worker_id,assigned_by,assigned_at)
        VALUES('w','t','a','worker','worker','removed-runtime','removed-worker','original-actor','original-time'),
              ('w','t','b','contributor','worker','removed-runtime','removed-worker','second-actor','second-time'),
              ('other','t','a','contributor','worker','other-runtime','other-worker','other-actor','other-time');
      INSERT INTO ticket_worker_assignments(workspace_id,ticket_id,assignment_id,role,principal_kind,principal_id,assigned_by,assigned_at)
        VALUES('w','t','subject','orchestrator','subject','s','actor','time');
      INSERT INTO ticket_assignment_operations(workspace_id,operation_id,action,ticket_id,role,principal_kind,runtime_id,worker_id,created_at,claim_state)
        VALUES('w','pending','assign','t','worker','worker','pending-runtime','pending-worker','pending-time','pending');
      INSERT INTO ticket_assignment_operations(workspace_id,operation_id,action,ticket_id,role,principal_kind,runtime_id,worker_id,created_at,claim_state,failure_reason)
        VALUES('w','failed','assign','t','worker','worker','failed-runtime','failed-worker','failed-time','failed','original failure');
    ").unwrap();
    conn.execute_batch("BEGIN IMMEDIATE").unwrap();
    crate::migrate_historical_sqlite_ticket_schema_in_transaction(
        conn,
        crate::HistoricalTicketSchemaTarget::PlanRetired17,
    )
    .unwrap();
    conn.execute_batch("COMMIT").unwrap();
    // Historical non-Subject orchestrators predate the guard. Restore the canonical
    // guard after seeding evidence, without weakening the migration input contract.
    let trigger: String = conn.query_row("SELECT sql FROM sqlite_schema WHERE name='typed_ticket_assignment_orchestrator_principal_insert'",[],|r|r.get(0)).unwrap();
    let tracking_guard: String = conn.query_row("SELECT sql FROM sqlite_schema WHERE name='ticket_legacy_orchestrator_tracking_no_update'",[],|r|r.get(0)).unwrap();
    conn.execute_batch("DROP TRIGGER typed_ticket_assignment_orchestrator_principal_insert;
      DROP TRIGGER ticket_legacy_orchestrator_tracking_no_update;
      INSERT INTO ticket_worker_assignments(workspace_id,ticket_id,assignment_id,role,principal_kind,runtime_id,worker_id,assigned_by,assigned_at)
        VALUES('w','t','old-orchestrator','orchestrator','worker','old-runtime','old-worker','old-actor','old-time');").unwrap();
    conn.execute_batch(&trigger).unwrap();
    conn.execute_batch(&tracking_guard).unwrap();
}

#[test]
fn migration_preserves_each_legacy_identity_role_actor_time_and_ignores_operation_claims() {
    let conn = Connection::open_in_memory().unwrap();
    historical(&conn);
    let assignments = rows(&conn, "ticket_worker_assignments");
    let operations = rows(&conn, "ticket_assignment_operations");
    migrate_sqlite_ticket_schema(&conn).unwrap();
    verify_sqlite_ticket_schema(&conn).unwrap();
    let page = sqlite_ticket_related_workers(&conn, "w", "t", TicketRelatedWorkersQuery::default())
        .unwrap();
    assert_eq!(page.items.len(), 3);
    for (record, (id, role, actor, at)) in page.items.iter().zip([
        ("a", "worker", "original-actor", "original-time"),
        ("b", "contributor", "second-actor", "second-time"),
        ("old-orchestrator", "orchestrator", "old-actor", "old-time"),
    ]) {
        assert_eq!(
            record.provenance,
            TicketRelatedWorkerProvenance::LegacyAssignment {
                assignment_id: id.into(),
                role: role.into()
            }
        );
        assert_eq!(record.actor, actor);
        assert_eq!(record.at, at);
    }
    assert_eq!(page.items[0].runtime_id, "removed-runtime");
    assert_eq!(page.items[0].worker_id, page.items[1].worker_id);
    assert_eq!(
        sqlite_ticket_related_workers(&conn, "other", "t", TicketRelatedWorkersQuery::default())
            .unwrap()
            .items
            .len(),
        1
    );
    assert_eq!(rows(&conn, "ticket_worker_assignments"), assignments);
    assert_eq!(rows(&conn, "ticket_assignment_operations"), operations);
    assert!(rows(&conn, "ticket_current_worker_assignments").is_empty());
    let records = rows(&conn, "typed_ticket_related_workers");
    migrate_sqlite_ticket_schema(&conn).unwrap();
    assert_eq!(rows(&conn, "typed_ticket_related_workers"), records);
    // A pending operation key is not a related-worker receipt. An explicit new
    // authorized addition with that key records only its own relation evidence.
    conn.execute_batch("BEGIN IMMEDIATE").unwrap();
    let added = sqlite_ticket_add_related_worker_in_transaction(
        &conn,
        "w",
        "t",
        &request("pending"),
        &source(),
        "actor",
    )
    .unwrap();
    conn.execute_batch("COMMIT").unwrap();
    assert!(matches!(
        added.provenance,
        TicketRelatedWorkerProvenance::Added { .. }
    ));
    assert_eq!(rows(&conn, "ticket_assignment_operations"), operations);
}

#[test]
fn migration_receipt_failure_rolls_back_backfill_and_does_not_commit_host_work() {
    let conn = Connection::open_in_memory().unwrap();
    historical(&conn);
    let before = rows(&conn, "ticket_schema_migrations");
    conn.execute_batch("CREATE TABLE host_work(value TEXT);
      CREATE TRIGGER reject_receipt BEFORE INSERT ON ticket_schema_migrations WHEN NEW.version=18 BEGIN SELECT RAISE(ABORT,'injected receipt failure'); END;
      BEGIN IMMEDIATE; INSERT INTO host_work VALUES('pending');").unwrap();
    assert!(
        migrate_sqlite_ticket_schema_in_transaction(&conn)
            .unwrap_err()
            .to_string()
            .contains("injected receipt failure")
    );
    assert!(!conn.is_autocommit());
    assert_eq!(rows(&conn, "ticket_schema_migrations"), before);
    assert!(
        conn.prepare("SELECT * FROM typed_ticket_related_workers")
            .is_err()
    );
    assert_eq!(rows(&conn, "host_work").len(), 1);
    conn.execute_batch("DROP TRIGGER reject_receipt").unwrap();
    migrate_sqlite_ticket_schema_in_transaction(&conn).unwrap();
    assert_eq!(rows(&conn, "typed_ticket_related_workers").len(), 4);
    conn.execute_batch("ROLLBACK").unwrap();
    assert_eq!(rows(&conn, "ticket_schema_migrations"), before);
    assert!(rows(&conn, "host_work").is_empty());
    assert!(
        conn.prepare("SELECT * FROM typed_ticket_related_workers")
            .is_err()
    );
}

fn post_migration_database() -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch("PRAGMA foreign_keys=ON").unwrap();
    conn.execute_batch(include_str!("../tests/fixtures/schema16.sql"))
        .unwrap();
    conn.execute_batch(
        "INSERT INTO typed_tickets(workspace_id,ticket_id,slug,title,status,kind,priority,workflow_state,workflow_state_explicit)
         VALUES('w','t','t','Evidence','open','task','P2','open',1);",
    ).unwrap();
    conn.execute_batch("BEGIN IMMEDIATE").unwrap();
    migrate_historical_sqlite_ticket_schema_in_transaction(
        &conn,
        HistoricalTicketSchemaTarget::PlanRetired17,
    )
    .unwrap();
    conn.execute_batch("COMMIT").unwrap();
    migrate_sqlite_ticket_schema(&conn).unwrap();
    conn
}

fn insert_worker_assignment(
    conn: &Connection,
    id: &str,
    role: &str,
    actor: &str,
    at: &str,
) -> rusqlite::Result<usize> {
    conn.execute(
        "INSERT INTO ticket_worker_assignments(workspace_id,ticket_id,assignment_id,role,principal_kind,runtime_id,worker_id,assigned_by,assigned_at)
         VALUES('w','t',?1,?2,'worker','removed-runtime','removed-worker',?3,?4)",
        params![id,role,actor,at],
    )
}

#[test]
fn post_migration_assignments_capture_each_worker_identity_but_not_other_principals_or_pending_operations()
 {
    let conn = post_migration_database();
    insert_worker_assignment(&conn, "first", "worker", "first-actor", "first-time").unwrap();
    insert_worker_assignment(
        &conn,
        "second",
        "contributor",
        "second-actor",
        "second-time",
    )
    .unwrap();
    conn.execute_batch(
        "INSERT INTO ticket_worker_assignments(workspace_id,ticket_id,assignment_id,role,principal_kind,principal_id,assigned_by,assigned_at)
           VALUES('w','t','subject','orchestrator','subject','subject-id','subject-actor','subject-time'),
                 ('w','t','owner','owner','user','user-id','user-actor','user-time');
         INSERT INTO ticket_assignment_operations(workspace_id,operation_id,action,ticket_id,role,principal_kind,runtime_id,worker_id,created_at,claim_state)
           VALUES('w','pending','assign','t','worker','worker','pending-runtime','pending-worker','pending-time','pending');",
    ).unwrap();
    let related =
        sqlite_ticket_related_workers(&conn, "w", "t", TicketRelatedWorkersQuery::default())
            .unwrap();
    assert_eq!(related.items.len(), 2);
    for (record, (id, role, actor, at)) in related.items.iter().zip([
        ("first", "worker", "first-actor", "first-time"),
        ("second", "contributor", "second-actor", "second-time"),
    ]) {
        assert_eq!(
            record,
            &TicketRelatedWorkerRecord {
                workspace_id: "w".into(),
                ticket_id: "t".into(),
                record_id: format!("legacy-assignment:{id}"),
                runtime_id: "removed-runtime".into(),
                worker_id: "removed-worker".into(),
                actor: actor.into(),
                at: at.into(),
                provenance: TicketRelatedWorkerProvenance::LegacyAssignment {
                    assignment_id: id.into(),
                    role: role.into()
                },
            }
        );
    }
    assert!(rows(&conn, "ticket_current_worker_assignments").is_empty());
    assert_eq!(rows(&conn, "ticket_assignment_operations").len(), 1);
    for sql in [
        "UPDATE typed_ticket_related_workers SET actor='changed'",
        "DELETE FROM typed_ticket_related_workers",
        "UPDATE ticket_worker_assignments SET assigned_by='changed' WHERE assignment_id='first'",
    ] {
        assert!(conn.execute(sql, []).is_err(), "{sql}");
    }
    migrate_sqlite_ticket_schema(&conn).unwrap();
    verify_sqlite_ticket_schema(&conn).unwrap();
    assert_eq!(
        sqlite_ticket_related_workers(&conn, "w", "t", TicketRelatedWorkersQuery::default())
            .unwrap(),
        related
    );
}

#[test]
fn post_migration_assignment_capture_rolls_back_with_assignment_and_rejects_partial_inserts() {
    let conn = post_migration_database();
    conn.execute_batch("BEGIN IMMEDIATE").unwrap();
    insert_worker_assignment(&conn, "rolled-back", "worker", "actor", "time").unwrap();
    assert_eq!(rows(&conn, "ticket_worker_assignments").len(), 1);
    assert_eq!(
        sqlite_ticket_related_workers(&conn, "w", "t", TicketRelatedWorkersQuery::default())
            .unwrap()
            .items
            .len(),
        1
    );
    conn.execute_batch("ROLLBACK").unwrap();
    assert!(rows(&conn, "ticket_worker_assignments").is_empty());
    assert!(
        sqlite_ticket_related_workers(&conn, "w", "t", TicketRelatedWorkersQuery::default())
            .unwrap()
            .items
            .is_empty()
    );

    conn.execute_batch(
        "CREATE TABLE host_work(value TEXT);
         CREATE TRIGGER reject_captured_relation BEFORE INSERT ON typed_ticket_related_workers
         WHEN NEW.record_id='legacy-assignment:rejected'
         BEGIN SELECT RAISE(ABORT,'injected assignment capture failure'); END;
         BEGIN IMMEDIATE; INSERT INTO host_work VALUES('pending');",
    )
    .unwrap();
    let error = insert_worker_assignment(&conn, "rejected", "worker", "actor", "time").unwrap_err();
    assert!(
        error
            .to_string()
            .contains("injected assignment capture failure")
    );
    assert!(!conn.is_autocommit());
    assert!(rows(&conn, "ticket_worker_assignments").is_empty());
    assert!(rows(&conn, "typed_ticket_related_workers").is_empty());
    assert_eq!(rows(&conn, "host_work").len(), 1);
    conn.execute_batch("DROP TRIGGER reject_captured_relation")
        .unwrap();
    insert_worker_assignment(&conn, "rejected", "worker", "actor", "time").unwrap();
    assert_eq!(rows(&conn, "ticket_worker_assignments").len(), 1);
    assert_eq!(rows(&conn, "typed_ticket_related_workers").len(), 1);
    conn.execute_batch("COMMIT").unwrap();
    assert_eq!(
        sqlite_ticket_related_workers(&conn, "w", "t", TicketRelatedWorkersQuery::default())
            .unwrap()
            .items
            .len(),
        1
    );
    verify_sqlite_ticket_schema(&conn).unwrap();
}

#[test]
fn verification_rejects_weakened_owned_guards_receipt_uniqueness_and_foreign_keys() {
    for (from, to) in [
        ("UNIQUE(workspace_id, operation_key),", ""),
        (
            "REFERENCES typed_tickets(workspace_id, ticket_id)",
            "REFERENCES typed_tickets(ticket_id, workspace_id)",
        ),
        (
            "SELECT RAISE(ABORT,'Ticket related Worker evidence is immutable')",
            "SELECT 1",
        ),
        (
            "SELECT RAISE(ABORT,'Ticket related Worker evidence cannot be replaced')",
            "SELECT 1",
        ),
        ("WHEN NEW.principal_kind='worker'", "WHEN 0"),
    ] {
        let conn = Connection::open_in_memory().unwrap();
        migrate_sqlite_ticket_schema(&conn).unwrap();
        conn.execute_batch("DROP TRIGGER typed_ticket_related_workers_capture_assignment; DROP TABLE typed_ticket_related_workers")
            .unwrap();
        conn.execute_batch(&SCHEMA_SQL.replace(from, to)).unwrap();
        let error = verify_sqlite_ticket_schema(&conn).unwrap_err();
        assert!(
            error.to_string().contains("invalid Ticket related Worker"),
            "{from}: {error}"
        );
        assert!(migrate_sqlite_ticket_schema(&conn).is_err());
    }
}
