//! Real SQLite migration and backend comment-edit coverage. Raw retained rows model
//! the retired post kinds without reintroducing their public writers. The production
//! schema composer, savepoint, verifier and edit path are used; Host authorization
//! and notification routing remain outside this storage suite.

use rusqlite::{Connection, params, types::Value};
use tempfile::tempdir;

use crate::{
    HistoricalTicketSchemaTarget, NewTicket, NewTicketEvent, SqliteTicketBackend, TicketBackend,
    TicketEventKind, TicketPostEdit, migrate_historical_sqlite_ticket_schema_in_transaction,
    migrate_sqlite_ticket_schema, verify_sqlite_ticket_schema,
};

use super::SCHEMA_SQL;

const INPUTS: &str = "typed_ticket_assignment_comment_inputs";
const RECEIPTS: &str = "typed_ticket_assignment_tracking_operations";

fn query_rows(conn: &Connection, sql: &str) -> Vec<Vec<Value>> {
    let mut statement = conn.prepare(sql).unwrap();
    let count = statement.column_count();
    statement
        .query_map([], |row| (0..count).map(|i| row.get(i)).collect())
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

fn rows(conn: &Connection, table: &str) -> Vec<Vec<Value>> {
    query_rows(conn, &format!("SELECT * FROM {table} ORDER BY rowid"))
}

fn schema(conn: &Connection) -> Vec<Vec<Value>> {
    query_rows(
        conn,
        "SELECT type,name,sql FROM sqlite_master WHERE sql IS NOT NULL ORDER BY type,name",
    )
}

fn preserved_event_fields(conn: &Connection) -> Vec<Vec<Value>> {
    query_rows(
        conn,
        "SELECT workspace_id,ticket_id,event_index,event_ref,author,at,status,from_state,
                to_state,reason,state_field,body,edited_at,edited_by,archived
         FROM typed_ticket_events ORDER BY workspace_id,ticket_id,event_index",
    )
}

fn retained_schema(conn: &Connection, version: i64) {
    conn.execute_batch("PRAGMA foreign_keys=ON; BEGIN IMMEDIATE")
        .unwrap();
    migrate_historical_sqlite_ticket_schema_in_transaction(
        conn,
        HistoricalTicketSchemaTarget::PlanRetired17,
    )
    .unwrap();
    if version == 18 {
        crate::related_workers::migrate(conn).unwrap();
        conn.execute(
            "INSERT INTO ticket_schema_migrations VALUES(18,'Ticket related Worker evidence','retained receipt time')",
            [],
        )
        .unwrap();
    } else {
        assert_eq!(version, 17);
    }
    conn.execute_batch("COMMIT").unwrap();
}

fn insert_receipt(conn: &Connection, workspace: &str, ticket: &str, key: &str, input: &str) {
    conn.execute(
        "INSERT INTO typed_ticket_assignment_tracking_operations
            (workspace_id,operation_key,ticket_id,input_json,source_context_json,result_json)
         VALUES(?1,?2,?3,?4,'{\"actor\":\"original sender\"}','{\"input_event_id\":\"ticket-event:1\"}')",
        params![workspace, key, ticket, input],
    )
    .unwrap();
}

fn retained_posts(conn: &Connection) {
    conn.execute_batch(
        "INSERT INTO typed_tickets(workspace_id,ticket_id,slug,title,status,kind,priority,
            workflow_state,workflow_state_explicit,created_at,updated_at,created_by)
         VALUES('w','ticket','ticket','Retained','open','task','P2','open',1,'created','updated','creator'),
               ('w','other','other','Other Ticket','open','task','P2','open',1,'created','updated','creator'),
               ('other','ticket','ticket','Other workspace','open','task','P2','open',1,'created','updated','creator');
         INSERT INTO typed_ticket_events(workspace_id,ticket_id,event_index,event_ref,kind,heading,body,
            author,at,edited_at,edited_by,archived,status,from_state,to_state,reason,state_field)
         VALUES('w','ticket',-1,'initial','comment','Initial','Requirements','creator','initial time',NULL,NULL,0,NULL,NULL,NULL,NULL,NULL),
               ('w','ticket',0,'decision-ref','decision','Decision','Decision body','decision author','decision time','decision edited','decision editor',1,'status','from','to','reason','field'),
               ('w','ticket',1,'answer-ref','assignment_answer','Assignment answer','Presentation body','answer author','answer time','answer edited','answer editor',0,NULL,NULL,NULL,NULL,NULL),
               ('w','ticket',2,'fallback-ref','assignment_answer','Assignment answer','Uneditable fallback','fallback author','fallback time',NULL,NULL,0,NULL,NULL,NULL,NULL,NULL),
               ('w','ticket',3,'unbound-ref','assignment_answer','Assignment answer','No assignment attribute','unbound author','unbound time',NULL,NULL,0,NULL,NULL,NULL,NULL,NULL),
               ('w','ticket',4,'ordinary-ref','comment','Custom comment heading','Ordinary comment','comment author','comment time',NULL,NULL,0,NULL,NULL,NULL,NULL,NULL),
               ('w','ticket',5,'system-ref','state_changed','State changed','System evidence','system author','system time',NULL,NULL,0,'status','from','to','reason','field'),
               ('w','ticket',6,'wrong-ticket-ref','assignment_answer','Assignment answer','Wrong Ticket fallback','author','time',NULL,NULL,0,NULL,NULL,NULL,NULL,NULL),
               ('w','ticket',7,'wrong-workspace-ref','assignment_answer','Assignment answer','Wrong Workspace fallback','author','time',NULL,NULL,0,NULL,NULL,NULL,NULL,NULL),
               ('w','ticket',8,'invalid-json-ref','assignment_answer','Assignment answer','Invalid receipt fallback','author','time',NULL,NULL,0,NULL,NULL,NULL,NULL,NULL);
         INSERT INTO typed_ticket_event_attributes VALUES
               ('w','ticket',0,'retained','decision attribute'),
               ('w','ticket',1,'orchestrator_assignment_id','retained-assignment'),
               ('w','ticket',1,'operation_key','sent-operation'),
               ('w','ticket',1,'authenticated_source','original authenticated source'),
               ('w','ticket',2,'orchestrator_assignment_id','fallback-assignment'),
               ('w','ticket',4,'orchestrator_assignment_id','ordinary-comment-context'),
               ('w','ticket',4,'operation_key','sent-operation'),
               ('w','ticket',6,'orchestrator_assignment_id','wrong-ticket-assignment'),
               ('w','ticket',6,'operation_key','wrong-ticket-operation'),
               ('w','ticket',7,'orchestrator_assignment_id','wrong-workspace-assignment'),
               ('w','ticket',7,'operation_key','wrong-workspace-operation'),
               ('w','ticket',8,'orchestrator_assignment_id','invalid-json-assignment'),
               ('w','ticket',8,'operation_key','invalid-json-operation');
         INSERT INTO typed_ticket_event_references VALUES
               ('w','ticket',0,0,'ticket','T-retained'),
               ('w','ticket',1,0,'commit','original-source'),
               ('w','ticket',5,0,'system','original-evidence');
         INSERT INTO typed_ticket_service_outbox(event_id,workspace_id,ticket_id,event_type,
            occurred_at,domain_event_ref,content_digest,correlation_id,causation_id)
         VALUES('aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa','w','ticket','changed','original time','answer-ref',
            'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb','original correlation','original cause');",
    )
    .unwrap();
    insert_receipt(
        conn,
        "w",
        "ticket",
        "sent-operation",
        "{ \"kind\": \"assignment_answer\", \"answer\": {\"body\":\"Original sent body\\nwith Unicode: 日本語\",\"assignment_id\":\"retained-assignment\"} }",
    );
    for (workspace, ticket, key) in [
        ("w", "other", "wrong-ticket-operation"),
        ("other", "ticket", "wrong-workspace-operation"),
    ] {
        insert_receipt(
            conn,
            workspace,
            ticket,
            key,
            "{\"answer\":{\"body\":\"Must not cross the receipt scope\"}}",
        );
    }
    insert_receipt(
        conn,
        "w",
        "ticket",
        "invalid-json-operation",
        "old opaque input",
    );
}

fn expected_inputs() -> Vec<Vec<Value>> {
    [
        (
            1,
            "retained-assignment",
            "Original sent body\nwith Unicode: 日本語",
        ),
        (2, "fallback-assignment", "Uneditable fallback"),
        (6, "wrong-ticket-assignment", "Wrong Ticket fallback"),
        (7, "wrong-workspace-assignment", "Wrong Workspace fallback"),
        (8, "invalid-json-assignment", "Invalid receipt fallback"),
    ]
    .into_iter()
    .map(|(index, assignment, body)| {
        vec![
            Value::Text("w".into()),
            Value::Text("ticket".into()),
            Value::Integer(index),
            Value::Text(assignment.into()),
            Value::Text(body.into()),
        ]
    })
    .collect()
}

#[test]
fn retained_posts_normalize_only_user_kinds_preserve_evidence_and_reopen_once() {
    let fresh = Connection::open_in_memory().unwrap();
    migrate_sqlite_ticket_schema(&fresh).unwrap();
    assert!(rows(&fresh, INPUTS).is_empty());
    for version in [17, 18] {
        let dir = tempdir().unwrap();
        let path = dir.path().join("ticket.db");
        let conn = Connection::open(&path).unwrap();
        retained_schema(&conn, version);
        retained_posts(&conn);
        let evidence = preserved_event_fields(&conn);
        let migration_history = rows(&conn, "ticket_schema_migrations");
        let unchanged = [
            "typed_tickets",
            "typed_ticket_event_attributes",
            "typed_ticket_event_references",
            RECEIPTS,
            "ticket_worker_assignments",
            "ticket_current_worker_assignments",
            "ticket_worker_assignment_events",
            "typed_ticket_assignment_tracking_history",
            "typed_ticket_service_outbox",
            "typed_ticket_content_changes",
        ]
        .map(|table| (table, rows(&conn, table)));

        migrate_sqlite_ticket_schema(&conn).unwrap();
        verify_sqlite_ticket_schema(&conn).unwrap();
        assert_eq!(schema(&conn), schema(&fresh), "preimage {version}");
        assert_eq!(preserved_event_fields(&conn), evidence);
        for (table, before) in &unchanged {
            assert_eq!(rows(&conn, table), *before, "{table}");
        }
        assert_eq!(rows(&conn, INPUTS), expected_inputs());
        let kinds = query_rows(
            &conn,
            "SELECT event_index,kind,heading FROM typed_ticket_events ORDER BY event_index",
        );
        for event in kinds {
            let index = match event[0] {
                Value::Integer(index) => index,
                _ => panic!("event index must remain an integer"),
            };
            let (kind, heading) = match index {
                -1 => ("comment", "Initial"),
                4 => ("comment", "Custom comment heading"),
                5 => ("state_changed", "State changed"),
                _ => ("comment", "Comment"),
            };
            assert_eq!(event[1], Value::Text(kind.into()));
            assert_eq!(event[2], Value::Text(heading.into()));
        }
        let applied = rows(&conn, "ticket_schema_migrations");
        assert_eq!(&applied[..migration_history.len()], migration_history);
        assert_eq!(
            applied.len(),
            migration_history.len() + (19 - version) as usize
        );
        drop(conn);

        let reopened = SqliteTicketBackend::open(&path, "w").unwrap();
        let ticket = reopened.show("ticket".to_owned().into()).unwrap();
        let answer = ticket
            .events
            .iter()
            .find(|event| event.event_ref == "answer-ref")
            .unwrap();
        assert_eq!(answer.kind, TicketEventKind::Comment);
        assert_eq!(answer.body.as_str(), "Presentation body");
        assert_eq!(
            answer.sent_input.as_ref().unwrap().body,
            "Original sent body\nwith Unicode: 日本語"
        );
        for event_ref in ["ordinary-ref", "unbound-ref"] {
            assert!(
                ticket
                    .events
                    .iter()
                    .find(|event| event.event_ref == event_ref)
                    .unwrap()
                    .sent_input
                    .is_none()
            );
        }
        let conn = reopened.open_connection().unwrap();
        assert_eq!(rows(&conn, "ticket_schema_migrations"), applied);
        assert_eq!(rows(&conn, INPUTS), expected_inputs());
        assert_eq!(preserved_event_fields(&conn), evidence);
        for (table, before) in unchanged {
            assert_eq!(rows(&conn, table), before, "after reopen: {table}");
        }
    }
}

#[test]
fn editable_comment_preserves_immutable_sent_input_without_assignment_dependency() {
    let dir = tempdir().unwrap();
    let backend = SqliteTicketBackend::open(dir.path().join("ticket.db"), "w").unwrap();
    let ticket = backend.create(NewTicket::new("Editable input")).unwrap().id;
    let mut input = NewTicketEvent::new(TicketEventKind::Comment, "Original sent body");
    input.author = Some("original author".into());
    backend.add_event(ticket.clone().into(), input).unwrap();
    let before = backend.show(ticket.clone().into()).unwrap();
    let post = before.events.last().unwrap().clone();
    let conn = backend.open_connection().unwrap();
    assert!(
        rows(&conn, INPUTS).is_empty(),
        "normal comments do not create sent input"
    );
    assert!(rows(&conn, "ticket_worker_assignments").is_empty());
    let index: i64 = conn
        .query_row(
            "SELECT event_index FROM typed_ticket_events WHERE workspace_id='w' AND ticket_id=?1 AND event_ref=?2",
            params![ticket, post.event_ref],
            |row| row.get(0),
        )
        .unwrap();
    conn.execute(
        "INSERT INTO typed_ticket_assignment_comment_inputs VALUES('w',?1,?2,'retained-assignment',?3)",
        params![ticket, index, post.body.as_str()],
    )
    .unwrap();
    let sent = rows(&conn, INPUTS);
    drop(conn);

    let edited = backend
        .edit_post(
            ticket.clone().into(),
            TicketPostEdit {
                event_ref: post.event_ref.clone(),
                expected_body: post.body.clone(),
                body: "Edited presentation only".into(),
                author: "editor".into(),
            },
        )
        .unwrap();
    let edited_post = edited
        .events
        .iter()
        .find(|event| event.event_ref == post.event_ref)
        .unwrap();
    assert_eq!(edited_post.body.as_str(), "Edited presentation only");
    let sent_input = edited_post.sent_input.as_ref().unwrap();
    assert_eq!(sent_input.assignment_id, "retained-assignment");
    assert_eq!(sent_input.body, "Original sent body");
    assert_eq!(edited_post.author, post.author);
    assert_eq!(edited_post.at, post.at);
    assert_eq!(edited_post.edited_by.as_deref(), Some("editor"));
    assert!(edited_post.edited_at.is_some());
    backend
        .add_event(
            ticket.clone().into(),
            NewTicketEvent::new(TicketEventKind::Comment, "Independent comment"),
        )
        .unwrap();
    let conn = backend.open_connection().unwrap();
    for sql in [
        "UPDATE typed_ticket_assignment_comment_inputs SET body='rewritten'",
        "DELETE FROM typed_ticket_assignment_comment_inputs",
        "INSERT OR REPLACE INTO typed_ticket_assignment_comment_inputs SELECT * FROM typed_ticket_assignment_comment_inputs",
    ] {
        let error = conn.execute(sql, []).unwrap_err();
        assert_eq!(
            error.sqlite_error_code(),
            Some(rusqlite::ErrorCode::ConstraintViolation),
            "{sql}: {error}"
        );
    }
    assert_eq!(rows(&conn, INPUTS), sent);
    assert!(rows(&conn, "ticket_worker_assignments").is_empty());
    assert!(conn.execute(
        "INSERT INTO typed_ticket_assignment_comment_inputs VALUES('other',?1,?2,'assignment','body')",
        params![ticket, index],
    ).is_err(), "sent input cannot reference another Workspace's event");
    assert!(conn.execute(
        "INSERT INTO typed_ticket_assignment_comment_inputs VALUES('w',?1,9999,'assignment','body')",
        params![ticket],
    ).is_err(), "sent input requires an existing event");
    drop(conn);
    let reopened = SqliteTicketBackend::open_verified(backend.db_path(), "w").unwrap();
    assert_eq!(rows(&reopened.open_connection().unwrap(), INPUTS), sent);
}

#[test]
fn failed_comment_consolidation_receipt_rolls_back_normalization_and_sent_input() {
    let conn = Connection::open_in_memory().unwrap();
    retained_schema(&conn, 18);
    retained_posts(&conn);
    conn.execute_batch(
        "CREATE TRIGGER reject_comment_receipt BEFORE INSERT ON ticket_schema_migrations
         WHEN NEW.version=19 BEGIN SELECT RAISE(ABORT,'injected comment receipt failure'); END;",
    )
    .unwrap();
    let before_schema = schema(&conn);
    let events = rows(&conn, "typed_ticket_events");
    let receipts = rows(&conn, RECEIPTS);
    let history = rows(&conn, "ticket_schema_migrations");
    let error = migrate_sqlite_ticket_schema(&conn).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("injected comment receipt failure")
    );
    assert_eq!(schema(&conn), before_schema);
    assert_eq!(rows(&conn, "typed_ticket_events"), events);
    assert_eq!(rows(&conn, RECEIPTS), receipts);
    assert_eq!(rows(&conn, "ticket_schema_migrations"), history);
    conn.execute_batch("DROP TRIGGER reject_comment_receipt")
        .unwrap();
    migrate_sqlite_ticket_schema(&conn).unwrap();
    assert_eq!(rows(&conn, INPUTS), expected_inputs());
}

#[test]
fn comment_input_verification_rejects_weakened_table_and_all_immutable_guards_without_repair() {
    let missing_fk = SCHEMA_SQL.replace(
        ",\n    FOREIGN KEY(workspace_id, ticket_id, event_index)\n        REFERENCES typed_ticket_events(workspace_id, ticket_id, event_index)",
        "",
    );
    let mut drifts = vec![(
        format!("DROP TABLE {INPUTS}; {missing_fk}"),
        INPUTS.to_owned(),
    )];
    for suffix in ["no_replace", "no_update", "no_delete"] {
        let name = format!("{INPUTS}_{suffix}");
        let operation = match suffix {
            "no_replace" => "INSERT",
            "no_update" => "UPDATE",
            _ => "DELETE",
        };
        drifts.push((
            format!("DROP TRIGGER {name}; CREATE TRIGGER {name} BEFORE {operation} ON {INPUTS} BEGIN SELECT 1; END;"),
            name,
        ));
    }
    for (drift, expected) in drifts {
        let conn = Connection::open_in_memory().unwrap();
        migrate_sqlite_ticket_schema(&conn).unwrap();
        conn.execute_batch(&drift).unwrap();
        let before = schema(&conn);
        let error = verify_sqlite_ticket_schema(&conn).unwrap_err();
        assert!(error.to_string().contains(&expected), "{drift}: {error}");
        assert!(migrate_sqlite_ticket_schema(&conn).is_err());
        assert_eq!(
            schema(&conn),
            before,
            "verification must not repair {expected}"
        );
    }
}
