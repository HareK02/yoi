//! Retained upgrades use frozen preimages and real SQLite transactions.
use rusqlite::{Connection, params, types::Value};
use tempfile::TempDir;
use ticket::*;

fn preimage(conn: &Connection, version: i64) {
    conn.execute_batch("PRAGMA foreign_keys=ON").unwrap();
    match version {
        17 => {
            conn.execute_batch("BEGIN IMMEDIATE").unwrap();
            migrate_historical_sqlite_ticket_schema_in_transaction(
                conn,
                HistoricalTicketSchemaTarget::PlanRetired17,
            )
            .unwrap();
            conn.execute_batch("COMMIT").unwrap();
        }
        16 => conn
            .execute_batch(include_str!("fixtures/schema16.sql"))
            .unwrap(),
        18 => {
            conn.execute_batch("BEGIN IMMEDIATE").unwrap();
            migrate_historical_sqlite_ticket_schema_in_transaction(
                conn,
                HistoricalTicketSchemaTarget::RelatedWorkers18,
            )
            .unwrap();
            conn.execute_batch("COMMIT").unwrap();
        }
        19 => {
            conn.execute_batch("BEGIN IMMEDIATE").unwrap();
            migrate_historical_sqlite_ticket_schema_in_transaction(
                conn,
                HistoricalTicketSchemaTarget::Comments19,
            )
            .unwrap();
            conn.execute_batch("COMMIT").unwrap();
        }
        _ => unreachable!(),
    }
}

fn rows(conn: &Connection, table: &str) -> Vec<Vec<Value>> {
    let mut stmt = conn
        .prepare(&format!("SELECT * FROM {table} ORDER BY rowid"))
        .unwrap();
    let count = stmt.column_count();
    stmt.query_map([], |r| (0..count).map(|i| r.get(i)).collect())
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

fn schema(conn: &Connection) -> Vec<(String, String, String)> {
    conn.prepare("SELECT type,name,sql FROM sqlite_schema WHERE sql IS NOT NULL ORDER BY type,name")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

fn seed(conn: &Connection) {
    conn.execute_batch(r#"
        INSERT INTO typed_tickets(workspace_id,ticket_id,slug,title,status,kind,priority,workflow_state,workflow_state_explicit,created_by)
          VALUES ('w','t','t','Retained','open','task','P2','open',1,'author');
        INSERT INTO typed_ticket_events(workspace_id,ticket_id,event_index,event_ref,kind,body,author,at)
          VALUES ('w','t',-1,'t:-1','comment','Retained requirements','author','original-time');
        INSERT INTO typed_ticket_event_attributes VALUES ('w','t',-1,'context','original');
        INSERT INTO typed_ticket_event_references VALUES ('w','t',-1,0,'commit','original-evidence');
        INSERT INTO typed_ticket_targets VALUES ('w','t',0,'repo','main','read_write');
        INSERT INTO typed_ticket_artifacts VALUES ('w','t','note',X'00FF');
        INSERT INTO typed_ticket_labels VALUES ('w','t',0,'retained-label');
        INSERT INTO typed_ticket_risk_flags VALUES ('w','t',0,'retained-risk');
        INSERT INTO typed_ticket_raw_frontmatter VALUES ('w','t','context','original');
        INSERT INTO typed_ticket_case_metadata VALUES ('w','t',NULL);
        INSERT INTO typed_ticket_legacy_workflow_snapshot VALUES ('w','t','{"workflow_state":"queued","workflow_state_explicit":true,"status":"open","queued_by":null,"queued_at":null,"resolution":null}');
        INSERT INTO workspace_tags VALUES ('w','tag','Kept','kept','tag-op',0),('w','deleted','Gone','gone','delete-op',1);
        INSERT INTO typed_ticket_tags VALUES ('w','t','tag');
        INSERT INTO workspace_tag_operations VALUES ('w','tag-op','create','tag','{}','{"actor":"original"}','[]','{}','original-time');
        INSERT INTO ticket_worker_assignments(workspace_id,ticket_id,assignment_id,role,principal_kind,principal_id,assigned_by,assigned_at)
          VALUES ('w','t','assignment','orchestrator','subject','subject-a','actor','original-time');
        INSERT INTO ticket_current_worker_assignments(workspace_id,ticket_id,role,assignment_id,principal_kind,principal_id,updated_at)
          VALUES ('w','t','orchestrator','assignment','subject','subject-a','original-time');
        INSERT INTO ticket_worker_assignment_events(workspace_id,ticket_id,role,event_id,action,assignment_id,actor,created_at,operation_id)
          VALUES ('w','t','orchestrator','assign-event','assigned','assignment','actor','original-time','assign-op');
        INSERT INTO ticket_assignment_operations(workspace_id,operation_id,action,ticket_id,role,principal_kind,principal_id,assignment_id,created_at,request_fingerprint)
          VALUES ('w','assign-op','assign','t','orchestrator','subject','subject-a','assignment','original-time','original-fingerprint');
        INSERT INTO typed_ticket_assignment_tracking_operations VALUES ('w','tracking-op','t','{}','{"subject_id":"subject-a"}','{"historical":"receipt"}');
        INSERT INTO typed_ticket_content_changes VALUES ('original-change','w','t','content_edit','author','original-time',1,0,0,NULL);
        INSERT INTO typed_ticket_service_outbox(event_id,workspace_id,ticket_id,event_type,occurred_at,domain_event_ref,content_digest,correlation_id,causation_id)
          VALUES ('0123456789abcdef0123456789abcdef','w','t','changed','original-time','t:-1',
            '0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef','original-correlation','original-causation');
    "#).unwrap();
    let judgment = TicketCaseHistoryEntry {
        operation_key: "original-reopen".into(),
        previous_closure_operation_key: None,
        action: TicketCaseAction::Reopen,
        explanation: "Original decision".into(),
        references: vec![],
        author: "original-actor".into(),
        at: "original-time".into(),
    };
    conn.execute("INSERT INTO typed_ticket_case_history VALUES('w','t',0,'original-reopen','original-fingerprint',?1)", [serde_json::to_string(&judgment).unwrap()]).unwrap();
}

#[test]
fn retained_upgrades_preserve_rows_constraints_receipts_retry_and_reopen() {
    for version in [17, 18, 19] {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("ticket.db");
        let conn = Connection::open(&path).unwrap();
        preimage(&conn, version);
        seed(&conn);
        if version >= 16 {
            conn.execute_batch("INSERT INTO typed_ticket_parent_links VALUES('w','t',NULL,'original-unlink'); INSERT INTO typed_ticket_parent_operations VALUES('w','original-unlink','t','{}','{}','{}','{}','original-time');").unwrap();
        }
        let before: Vec<_> = schema(&conn)
            .into_iter()
            .filter(|(kind, name, _)| {
                kind == "table"
                    && !name.contains("assignment")
                    && !matches!(
                        name.as_str(),
                        "ticket_schema_migrations" | "typed_ticket_orchestration_plans"
                    )
            })
            .map(|(_, name, _)| {
                let mut data = rows(&conn, &name);
                if name == "typed_tickets" {
                    for row in &mut data {
                        row.remove(9);
                    } // retired assignee
                }
                (name, data)
            })
            .collect();
        let history = rows(&conn, "ticket_schema_migrations");
        migrate_sqlite_ticket_schema(&conn).unwrap();
        verify_sqlite_ticket_schema(&conn).unwrap();
        for (table, data) in before {
            assert_eq!(rows(&conn, &table), data, "v{version}: {table}");
        }
        assert_eq!(
            &rows(&conn, "ticket_schema_migrations")[..history.len()],
            history
        );
        let fresh = Connection::open_in_memory().unwrap();
        migrate_sqlite_ticket_schema(&fresh).unwrap();
        let normalize = |objects: Vec<(String, String, String)>| {
            objects
                .into_iter()
                .map(|(kind, name, sql)| (kind, name, sql.split_whitespace().collect::<String>()))
                .collect::<Vec<_>>()
        };
        for (old, new) in normalize(schema(&conn))
            .iter()
            .zip(normalize(schema(&fresh)))
        {
            assert_eq!(*old, new, "v{version}");
        }
        assert_eq!(schema(&conn).len(), schema(&fresh).len());
        for sql in [
            "DELETE FROM workspace_tags WHERE tag_id='tag'",
            "UPDATE typed_ticket_legacy_workflow_snapshot SET snapshot_json='{}'",
        ] {
            assert!(conn.execute(sql, []).is_err(), "v{version}: {sql}");
        }
        drop(conn);
        let backend = SqliteTicketBackend::open_verified(&path, "w").unwrap();
        let ticket = backend.show("t".into()).unwrap();
        assert_eq!(ticket.document.body.as_str(), "Retained requirements");
        let request = TicketCaseUpdate {
            expected_content_digest: ticket_content_digest(&ticket),
            expected_state: TicketState::Open,
            expected_closure_operation_key: None,
            operation_key: "close-after-upgrade".into(),
            action: TicketCaseAction::Close {
                reason: TicketClosureReason::Completed,
            },
            explanation: "Verified retained outcome".into(),
            references: vec![],
            author: Some("actor".into()),
        };
        let closed = backend.update_case("t", request.clone()).unwrap();
        drop(backend);
        let backend = SqliteTicketBackend::open(&path, "w").unwrap();
        assert_eq!(backend.update_case("t", request).unwrap(), closed);
        let reopened = backend
            .update_case(
                "t",
                TicketCaseUpdate {
                    expected_content_digest: ticket_content_digest(&closed),
                    expected_state: TicketState::Closed,
                    expected_closure_operation_key: closed.closure_operation_key.clone(),
                    operation_key: "reopen-after-upgrade".into(),
                    action: TicketCaseAction::Reopen,
                    explanation: "Follow-up".into(),
                    references: vec![],
                    author: Some("actor".into()),
                },
            )
            .unwrap();
        assert_eq!(reopened.meta.workflow_state, TicketState::Open);
    }
}

#[test]
fn rejected_versions_and_corrupt_histories_leave_schema_and_receipts_unchanged() {
    for version in [0, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 21, 999] {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE ticket_schema_migrations(version INTEGER PRIMARY KEY,name TEXT NOT NULL,applied_at TEXT NOT NULL); CREATE TABLE host_data(value TEXT); INSERT INTO host_data VALUES('kept');").unwrap();
        conn.execute(
            "INSERT INTO ticket_schema_migrations VALUES (?1,'ticket schema baseline','original')",
            [version],
        )
        .unwrap();
        let before = schema(&conn);
        let history = rows(&conn, "ticket_schema_migrations");
        assert!(migrate_sqlite_ticket_schema(&conn).is_err(), "{version}");
        assert!(verify_sqlite_ticket_schema(&conn).is_err());
        assert_eq!(schema(&conn), before);
        assert_eq!(rows(&conn, "ticket_schema_migrations"), history);
        assert_eq!(
            rows(&conn, "host_data"),
            vec![vec![Value::Text("kept".into())]]
        );
    }
    for corrupt in [
        "UPDATE ticket_schema_migrations SET name='unknown'",
        "INSERT INTO ticket_schema_migrations VALUES(19,'Consolidate Ticket user posts into comments','gap')",
        "DROP TRIGGER ticket_subject_current_insert; CREATE TRIGGER ticket_subject_current_insert BEFORE INSERT ON ticket_current_worker_assignments BEGIN SELECT 1; END;",
        "DROP INDEX workspace_tags_active_name",
    ] {
        let conn = Connection::open_in_memory().unwrap();
        preimage(&conn, 17);
        conn.execute_batch(corrupt).unwrap();
        let before = schema(&conn);
        let history = rows(&conn, "ticket_schema_migrations");
        assert!(migrate_sqlite_ticket_schema(&conn).is_err(), "{corrupt}");
        assert_eq!(schema(&conn), before);
        assert_eq!(rows(&conn, "ticket_schema_migrations"), history);
    }
}

#[test]
fn failed_upgrade_rolls_back_all_steps_and_host_transaction_can_retry_or_rollback() {
    let conn = Connection::open_in_memory().unwrap();
    preimage(&conn, 17);
    seed(&conn);
    conn.execute_batch("CREATE TABLE host_work(value TEXT); CREATE TRIGGER reject_final_receipt BEFORE INSERT ON ticket_schema_migrations WHEN NEW.version=20 BEGIN SELECT RAISE(ABORT,'injected final receipt failure'); END;").unwrap();
    let before = schema(&conn);
    let history = rows(&conn, "ticket_schema_migrations");
    conn.execute_batch("BEGIN IMMEDIATE; INSERT INTO host_work VALUES('pending');")
        .unwrap();
    assert!(migrate_sqlite_ticket_schema_in_transaction(&conn).is_err());
    assert!(!conn.is_autocommit());
    assert_eq!(schema(&conn), before);
    assert_eq!(rows(&conn, "ticket_schema_migrations"), history);
    assert_eq!(rows(&conn, "host_work").len(), 1);
    conn.execute_batch("DROP TRIGGER reject_final_receipt")
        .unwrap();
    migrate_sqlite_ticket_schema_in_transaction(&conn).unwrap();
    assert!(!conn.is_autocommit());
    conn.execute_batch("ROLLBACK").unwrap();
    assert_eq!(schema(&conn), before);
    assert_eq!(rows(&conn, "ticket_schema_migrations"), history);
    assert!(rows(&conn, "host_work").is_empty());
    conn.execute_batch("DROP TRIGGER reject_final_receipt")
        .unwrap();
    migrate_sqlite_ticket_schema(&conn).unwrap();
    let applied = rows(&conn, "ticket_schema_migrations");
    migrate_sqlite_ticket_schema(&conn).unwrap();
    assert_eq!(rows(&conn, "ticket_schema_migrations"), applied);
}

#[test]
fn historical_boundaries_verify_actual_current_shape_without_downgrade_or_repair() {
    for (target, version) in [
        (HistoricalTicketSchemaTarget::ParentLinks16, 16),
        (HistoricalTicketSchemaTarget::PlanRetired17, 17),
        (HistoricalTicketSchemaTarget::RelatedWorkers18, 18),
        (HistoricalTicketSchemaTarget::Comments19, 19),
    ] {
        let conn = Connection::open_in_memory().unwrap();
        assert!(migrate_historical_sqlite_ticket_schema_in_transaction(&conn, target).is_err());
        conn.execute_batch("BEGIN IMMEDIATE").unwrap();
        migrate_historical_sqlite_ticket_schema_in_transaction(&conn, target).unwrap();
        assert_eq!(
            conn.query_row(
                "SELECT MAX(version) FROM ticket_schema_migrations",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            version
        );
        verify_historical_sqlite_ticket_schema(&conn, target).unwrap();
        conn.execute_batch("COMMIT").unwrap();
        if version == 16 {
            conn.execute_batch("BEGIN IMMEDIATE").unwrap();
            migrate_historical_sqlite_ticket_schema_in_transaction(
                &conn,
                HistoricalTicketSchemaTarget::PlanRetired17,
            )
            .unwrap();
            conn.execute_batch("COMMIT").unwrap();
        }
        migrate_sqlite_ticket_schema(&conn).unwrap();
        let history = rows(&conn, "ticket_schema_migrations");
        conn.execute_batch("BEGIN IMMEDIATE").unwrap();
        migrate_historical_sqlite_ticket_schema_in_transaction(&conn, target).unwrap();
        assert_eq!(rows(&conn, "ticket_schema_migrations"), history);
        conn.execute_batch("COMMIT; DROP TRIGGER typed_ticket_case_history_no_update")
            .unwrap();
        assert!(verify_historical_sqlite_ticket_schema(&conn, target).is_err());
    }
}

#[test]
fn supported_stores_with_old_receipt_prefixes_keep_every_original_receipt() {
    for baseline in 6..=16 {
        let conn = Connection::open_in_memory().unwrap();
        preimage(&conn, 17);
        conn.execute("DELETE FROM ticket_schema_migrations", [])
            .unwrap();
        conn.execute("INSERT INTO ticket_schema_migrations VALUES(?1,'ticket schema baseline','original-baseline')", [baseline]).unwrap();
        for (version, name) in [
            (7, "Ordered Ticket targets"),
            (10, "Ticket case and tag composition"),
            (11, "Ticket-owned assignment tracking"),
            (12, "Canonical Ticket posts"),
            (13, "Ticket content change facts"),
            (14, "Subject Ticket responsibility"),
            (15, "Ticket Service transactional outbox"),
            (16, "Ticket work-decomposition parent links"),
            (
                17,
                "Retire Ticket orchestration plans into historical comments",
            ),
        ] {
            if version > baseline && (version != 7 || baseline == 6) {
                conn.execute(
                    "INSERT INTO ticket_schema_migrations VALUES(?1,?2,'original-step')",
                    params![version, name],
                )
                .unwrap();
            }
        }
        let before = rows(&conn, "ticket_schema_migrations");
        migrate_sqlite_ticket_schema(&conn).unwrap();
        assert_eq!(
            &rows(&conn, "ticket_schema_migrations")[..before.len()],
            before
        );
    }
}

#[test]
fn retirement_detaches_host_parent_without_modifying_host_rows() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch("PRAGMA foreign_keys=ON; CREATE TABLE workspaces(workspace_id TEXT PRIMARY KEY); INSERT INTO workspaces VALUES('w'); BEGIN IMMEDIATE;").unwrap();
    migrate_historical_sqlite_ticket_schema_in_transaction(
        &conn,
        HistoricalTicketSchemaTarget::PlanRetired17,
    )
    .unwrap();
    conn.execute_batch("COMMIT").unwrap();
    seed(&conn);
    conn.execute_batch("CREATE TABLE host_child(workspace_id TEXT REFERENCES workspaces(workspace_id)); INSERT INTO host_child VALUES ('w');").unwrap();
    let before = rows(&conn, "workspaces");
    migrate_sqlite_ticket_schema(&conn).unwrap();
    assert_eq!(rows(&conn, "workspaces"), before);
    assert_eq!(rows(&conn, "host_child"), before);
    assert!(
        conn.execute("DELETE FROM workspaces WHERE workspace_id='w'", [])
            .is_err()
    );
    verify_sqlite_ticket_schema(&conn).unwrap();
}

fn assert_assignment_storage_absent(conn: &Connection) {
    for (_, name, sql) in schema(conn) {
        assert!(!name.contains("assignment"), "{name}");
        assert!(!sql.contains("assignment"), "{name}");
    }
    assert!(conn.prepare("SELECT assignee FROM typed_tickets").is_err());
    assert_eq!(
        conn.query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| r
            .get::<_, i64>(
            0
        ))
        .unwrap(),
        0
    );
}

#[test]
fn fresh_store_has_no_retired_storage_and_rejects_schema_drift() {
    for drift in [
        "ALTER TABLE typed_tickets ADD COLUMN assignee TEXT",
        "CREATE TABLE ticket_worker_assignments(assignment_id TEXT)",
        "CREATE TABLE typed_ticket_assignment_comment_inputs(body TEXT)",
    ] {
        let conn = Connection::open_in_memory().unwrap();
        migrate_sqlite_ticket_schema(&conn).unwrap();
        assert_assignment_storage_absent(&conn);
        conn.execute_batch(drift).unwrap();
        assert!(verify_sqlite_ticket_schema(&conn).is_err());
        assert!(migrate_sqlite_ticket_schema(&conn).is_err());
    }
}

#[test]
fn upgrade_discards_handling_and_sent_inputs_but_keeps_posts_replies_and_worker_receipts() {
    for version in [17, 18, 19] {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("ticket.db");
        let conn = Connection::open(&path).unwrap();
        preimage(&conn, version);
        seed(&conn);
        let comment = TicketConversationComment {
            author: Some(TicketConversationPrincipal::User {
                account_id: "alice".into(),
            }),
            operation_key: "ordinary-comment".into(),
            body: "original comment".into(),
            mentions: vec![TicketConversationPrincipal::Subject {
                subject_id: "helper".into(),
            }],
            reply_to: Some("answer-ref".into()),
        };
        conn.execute_batch(r#"
            UPDATE typed_tickets SET assignee='retired';
            UPDATE workspace_tag_operations SET source_context_json='{"source_worker_id":"worker","source_assignment_id":"assignment"}';
            INSERT INTO typed_ticket_parent_operations VALUES ('w','unlink','t','{}','{}','{}','{"source_worker_id":"worker","source_assignment_id":"assignment"}','at');
            INSERT INTO typed_ticket_raw_frontmatter VALUES ('w','t','assignee','retired');
            INSERT INTO typed_ticket_events(workspace_id,ticket_id,event_index,event_ref,kind,body,author,at)
              VALUES ('w','t',0,'answer-ref','comment','edited answer','user:bob','original-answer-time'),
                     ('w','t',1,'reply-ref','comment','edited comment','user:alice','original-reply-time');
            INSERT INTO typed_ticket_event_attributes VALUES
              ('w','t',0,'orchestrator_assignment_id','assignment'),
              ('w','t',0,'operation_key','answer-key'),
              ('w','t',1,'source_assignment_id','assignment'),
              ('w','t',1,'source_worker_id','worker'),
              ('w','t',1,'operation_key','ordinary-comment'),
              ('w','t',1,'conversation_author','{"kind":"user","account_id":"alice"}');
            INSERT INTO typed_ticket_event_references VALUES
              ('w','t',1,0,'mention_subject','helper'),('w','t',1,1,'reply_to','answer-ref');
            INSERT INTO typed_ticket_assignment_tracking_operations VALUES
              ('w','answer-key','t','{"kind":"assignment_answer","answer":{"body":"sent copy"}}','{}','{}');
        "#).unwrap();
        conn.execute("INSERT INTO typed_ticket_event_attributes VALUES ('w','t',1,'conversation_comment_input',?1)", [serde_json::to_string(&comment).unwrap()]).unwrap();
        if version == 19 {
            conn.execute_batch("INSERT INTO typed_ticket_assignment_comment_inputs VALUES ('w','t',0,'assignment','sent copy');").unwrap();
        } else {
            conn.execute_batch(
                "UPDATE typed_ticket_events SET kind='assignment_answer' WHERE event_index=0;",
            )
            .unwrap();
        }
        assert_eq!(
            rows(&conn, "typed_ticket_assignment_tracking_history").len(),
            1
        );
        let request = TicketRelatedWorkerAddRequest {
            runtime_id: "runtime".into(),
            worker_id: "worker".into(),
            operation_key: "add".into(),
        };
        let source = serde_json::json!({"account_id":"alice"});
        let added = if version >= 18 {
            conn.execute_batch("BEGIN IMMEDIATE").unwrap();
            let record = sqlite_ticket_add_related_worker_in_transaction(
                &conn,
                "w",
                "t",
                &request,
                &source,
                "user:alice",
            )
            .unwrap();
            conn.execute_batch("COMMIT").unwrap();
            Some(record)
        } else {
            None
        };
        let outbox = rows(&conn, "typed_ticket_service_outbox");
        migrate_sqlite_ticket_schema(&conn).unwrap();
        assert_assignment_storage_absent(&conn);
        for table in ["workspace_tag_operations", "typed_ticket_parent_operations"] {
            let context = conn
                .query_row(
                    &format!("SELECT source_context_json FROM {table}"),
                    [],
                    |r| r.get::<_, String>(0),
                )
                .unwrap();
            assert_eq!(context, r#"{"source_worker_id":"worker"}"#);
        }
        let backend = SqliteTicketBackend::open_verified(&path, "w").unwrap();
        let ticket = backend.show("t".into()).unwrap();
        assert_eq!(ticket.events.len(), 3);
        assert!(!ticket.meta.raw.contains_key("assignee"));
        let answer = &ticket.events[1];
        assert_eq!(answer.kind, TicketEventKind::Comment);
        assert_eq!(answer.body.as_str(), "edited answer");
        assert_eq!(answer.event_ref, "answer-ref");
        assert_eq!(answer.author.as_deref(), Some("user:bob"));
        assert!(!answer.attributes.contains_key("operation_key"));
        let reply = &ticket.events[2];
        assert_eq!(ticket_comment_reply_to(reply), Some("answer-ref"));
        assert_eq!(ticket_comment_author(reply), comment.author);
        assert_eq!(ticket_comment_mentions(reply), comment.mentions);
        assert_eq!(reply.attributes["source_worker_id"], "worker");
        let json = serde_json::to_string(&ticket).unwrap();
        for removed in ["sent_input", "sent copy", "assignment_id", "assignee"] {
            assert!(!json.contains(removed), "{removed}");
        }
        let replay = backend
            .conversation_comment("t".into(), comment.clone())
            .unwrap();
        assert_eq!(replay.event_ref, "reply-ref");
        assert_eq!(replay.body, comment.body);
        if let Some(record) = added {
            assert_eq!(
                backend
                    .add_related_worker("t".into(), request, &source, "user:alice")
                    .unwrap(),
                record
            );
        }
        assert_eq!(backend.show("t".into()).unwrap(), ticket);
        assert_eq!(rows(&conn, "typed_ticket_service_outbox"), outbox);
    }
}
