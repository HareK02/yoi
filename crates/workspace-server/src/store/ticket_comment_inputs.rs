//! Workspace owns the atomic Ticket comment-input cutover, not notification replay.
//! Existing source facts, pinned requests and Runtime acceptance remain historical
//! evidence; converting a post must not enqueue it as a new comment notification.
use super::*;

pub(super) const MIGRATION_NAME: &str =
    "Ticket comments and immutable assignment comment input snapshots";

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    if !conn.is_autocommit() || current_schema_version(conn)? != 152 {
        return Err(Error::Store(
            "Ticket comment input migration requires schema 152".into(),
        ));
    }
    let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Exclusive)?;
    storage_formats::verify_history(&tx, 152)?;
    // Ticket owns the post conversion and immutable input snapshot. This does
    // not reinstall Host capture or route any historical post/source again.
    ticket::migrate_sqlite_ticket_schema_in_transaction(&tx)
        .map_err(|error| Error::Store(format!("Ticket comment input migration failed: {error}")))?;
    tx.execute(
        "INSERT INTO __yoi_schema_migrations(version,name) VALUES(153,?1)",
        [MIGRATION_NAME],
    )?;
    storage_formats::verify_history(&tx, 153)?;
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    // Real retained SQLite through production preflight/open/reopen connects the
    // owning Workspace transaction to Ticket conversion and Host notification
    // evidence. No Runtime send or routing is performed by this migration test.
    use super::*;
    use rusqlite::types::Value;
    use std::collections::BTreeMap;

    fn rows(conn: &Connection, sql: &str) -> Vec<Vec<Value>> {
        let mut statement = conn.prepare(sql).unwrap();
        let columns = statement.column_count();
        statement
            .query_map([], |row| {
                (0..columns)
                    .map(|column| row.get(column))
                    .collect::<rusqlite::Result<Vec<Value>>>()
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    }

    fn table_rows(conn: &Connection, table: &str) -> Vec<Vec<Value>> {
        let columns = conn
            .prepare(&format!("SELECT * FROM \"{table}\" LIMIT 0"))
            .unwrap()
            .column_count();
        let order = (1..=columns)
            .map(|column| column.to_string())
            .collect::<Vec<_>>()
            .join(",");
        rows(conn, &format!("SELECT * FROM \"{table}\" ORDER BY {order}"))
    }

    fn snapshot(conn: &Connection) -> BTreeMap<String, Vec<Vec<Value>>> {
        let mut statement = conn.prepare("SELECT name FROM sqlite_schema WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name").unwrap();
        let tables = statement
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        let mut result = BTreeMap::new();
        result.insert("!schema".into(), rows(conn, "SELECT type,name,tbl_name,sql FROM sqlite_schema WHERE sql IS NOT NULL ORDER BY type,name"));
        for table in tables {
            result.insert(table.clone(), table_rows(conn, &table));
        }
        result
    }

    fn seed_legacy_posts_and_delivery_evidence(conn: &Connection) {
        conn.execute_batch(r#"
INSERT INTO accounts(account_id,kind,handle,display_name,created_at,updated_at)
VALUES('owner','user','owner','Owner','1','1');
INSERT INTO workspaces(workspace_id,owner_account_id,display_name,state,created_at,updated_at)
VALUES('w','owner','Workspace','active','1','1');
INSERT INTO typed_tickets(workspace_id,ticket_id,slug,title,status,kind,priority,workflow_state,workflow_state_explicit,updated_at)
VALUES('w','t','t','Ticket','open','task','normal','open',1,'1');
INSERT INTO typed_ticket_events(workspace_id,ticket_id,event_index,event_ref,kind,heading,body,author,at)
VALUES('w','t',-1,'initial','comment','Initial','Initial body','owner','1');
INSERT INTO ticket_worker_assignments(workspace_id,ticket_id,assignment_id,role,principal_kind,principal_id,assigned_by,assigned_at,tracking_json)
VALUES('w','t','assignment','orchestrator','subject','subject','owner','1','{"status":"waiting"}');
INSERT INTO ticket_current_worker_assignments(workspace_id,ticket_id,role,assignment_id,principal_kind,principal_id,updated_at)
VALUES('w','t','orchestrator','assignment','subject','subject','1');
INSERT INTO typed_ticket_events(workspace_id,ticket_id,event_index,event_ref,kind,heading,body,author,at,edited_at,edited_by)
VALUES('w','t',0,'decision-ref','decision','Decision','Retained decision','owner','2','3','editor'),
      ('w','t',1,'accepted-ref','assignment_answer','Assignment answer','Accepted answer','owner','4',NULL,NULL),
      ('w','t',2,'pending-ref','assignment_answer','Assignment answer','Pending answer','owner','5',NULL,NULL),
      ('w','t',3,'comment-ref','comment','Comment','An old ordinary comment','owner','6',NULL,NULL);
INSERT INTO typed_ticket_event_attributes(workspace_id,ticket_id,event_index,key,value)
VALUES('w','t',1,'orchestrator_assignment_id','assignment'),
      ('w','t',1,'operation_key','accepted-operation'),
      ('w','t',2,'orchestrator_assignment_id','assignment'),
      ('w','t',2,'operation_key','pending-operation'),
      ('w','t',0,'retained-attribute','unchanged');
INSERT INTO typed_ticket_event_references(workspace_id,ticket_id,event_index,ordinal,kind,target)
VALUES('w','t',0,0,'ticket','T-retained');
INSERT INTO typed_ticket_assignment_tracking_operations(workspace_id,operation_key,ticket_id,input_json,source_context_json,result_json)
VALUES('w','accepted-operation','t','{"kind":"assignment_answer","answer":{"body":"Accepted answer"}}','{"actor":"original actor"}','{"event_ref":"accepted-ref","kind":"assignment_answer"}'),
      ('w','pending-operation','t','{"kind":"assignment_answer","answer":{"body":"Pending answer"}}','{"actor":"original actor"}','{"event_ref":"pending-ref","kind":"assignment_answer"}');
INSERT INTO notification_decisions(source_sequence,workspace_id,delivery_id,disposition,reason,purpose,last_offered)
SELECT sequence,workspace_id,'delivery-' || event_index,'deliver','requested','continuing_request',7
FROM notification_sources WHERE workspace_id='w' AND ticket_id='t' AND role='orchestrator' AND event_index IN (1,2);
INSERT INTO notification_requests(workspace_id,delivery_id,content,target_json)
VALUES('w','delivery-1','Pinned accepted request','{"worker_id":"old-body"}'),
      ('w','delivery-2','Pinned pending request','{"worker_id":"old-body"}');
INSERT INTO notification_acknowledgements(workspace_id,delivery_id,target_json)
VALUES('w','delivery-1','{"worker_id":"old-body"}');
INSERT INTO ticket_assignment_delivery_origins(workspace_id,ticket_id,assignment_id,input_event_id,after_ticket_event_index)
VALUES('w','t','assignment','assignment-event:original',-1);
INSERT INTO ticket_assignment_deliveries(workspace_id,assignment_id,input_event_id,delivery_id,payload_json,reserved_source_json)
VALUES('w','assignment','ticket-event:1','delivery-1','{"ticket_id":"t","assignment_id":"assignment","input_event_id":"ticket-event:1","delivery_id":"delivery-1","request_id":"delivery-1"}','{"worker_id":"old-body"}'),
      ('w','assignment','ticket-event:2','delivery-2','{"ticket_id":"t","assignment_id":"assignment","input_event_id":"ticket-event:2","delivery_id":"delivery-2","request_id":"delivery-2"}','{"worker_id":"old-body"}');
INSERT INTO ticket_assignment_delivery_requests(workspace_id,delivery_id,content)
VALUES('w','delivery-1','Original accepted payload'),('w','delivery-2','Original pending payload');
INSERT INTO ticket_assignment_delivery_acknowledgements(workspace_id,delivery_id,source_json)
VALUES('w','delivery-1','{"worker_id":"old-body"}');
"#).unwrap();
    }

    fn assert_migrated_without_rewriting_evidence(
        conn: &Connection,
        before: &BTreeMap<String, Vec<Vec<Value>>>,
    ) {
        storage_formats::verify_history(conn, 153).unwrap();
        for (table, saved) in before {
            if [
                "!schema",
                "__yoi_schema_migrations",
                "ticket_schema_migrations",
                "typed_ticket_events",
            ]
            .contains(&table.as_str())
            {
                continue;
            }
            assert_eq!(&table_rows(conn, table), saved, "changed retained {table}");
        }
        let mut expected_posts = before["typed_ticket_events"].clone();
        for post in &mut expected_posts {
            if matches!(&post[3], Value::Text(kind) if kind == "decision" || kind == "assignment_answer")
            {
                post[3] = Value::Text("comment".into());
                post[11] = Value::Text("Comment".into());
            }
        }
        assert_eq!(table_rows(conn, "typed_ticket_events"), expected_posts);
        assert_eq!(
            rows(
                conn,
                "SELECT * FROM __yoi_schema_migrations WHERE version<=152 ORDER BY version"
            ),
            before["__yoi_schema_migrations"]
        );
        assert_eq!(
            rows(
                conn,
                "SELECT * FROM ticket_schema_migrations WHERE version<=18 ORDER BY version"
            ),
            before["ticket_schema_migrations"]
        );
        assert_eq!(
            rows(
                conn,
                "SELECT event_index,assignment_id,body FROM typed_ticket_assignment_comment_inputs ORDER BY event_index"
            ),
            vec![
                vec![
                    Value::Integer(1),
                    Value::Text("assignment".into()),
                    Value::Text("Accepted answer".into())
                ],
                vec![
                    Value::Integer(2),
                    Value::Text("assignment".into()),
                    Value::Text("Pending answer".into())
                ],
            ]
        );
        let mut actual = storage_formats::convergence_schema_signature(conn).unwrap();
        let mut fresh = storage_formats::convergence_schema_signature(
            &storage_formats::current_reference().unwrap(),
        )
        .unwrap();
        actual.remove("__yoi_storage_identity");
        fresh.remove("__yoi_storage_identity");
        assert_eq!(actual, fresh);
    }

    #[test]
    fn schema152_to153_preserves_post_metadata_notification_evidence_and_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("comments.db");
        super::super::tests::prepare_retained_schema(&path, 152);
        let conn = Connection::open(&path).unwrap();
        configure_sqlite(&conn).unwrap();
        seed_legacy_posts_and_delivery_evidence(&conn);
        let before = snapshot(&conn);
        let plan = SqliteWorkspaceStore::migration_plan(&path).unwrap();
        assert_eq!(plan.current_schema_version, 152);
        assert_eq!(
            plan.migrations,
            vec![WorkspaceSchemaMigrationStep {
                version: 153,
                name: MIGRATION_NAME.into(),
            }]
        );
        assert_eq!(snapshot(&conn), before, "preflight must be read-only");
        drop(conn);
        let store = SqliteWorkspaceStore::open_for_test(&path).unwrap();
        store.with_conn(|conn| {
            assert_migrated_without_rewriting_evidence(conn, &before);
            let tx = conn.unchecked_transaction()?;
            tx.execute("UPDATE typed_ticket_events SET body='Edited presentation' WHERE workspace_id='w' AND ticket_id='t' AND event_index=1", [])?;
            assert_eq!(rows(&tx, "SELECT body FROM typed_ticket_assignment_comment_inputs WHERE event_index=1"), vec![vec![Value::Text("Accepted answer".into())]]);
            assert!(tx.execute("UPDATE typed_ticket_assignment_comment_inputs SET body='Rewritten input'", []).is_err());
            assert!(tx.execute("DELETE FROM typed_ticket_assignment_comment_inputs", []).is_err());
            tx.rollback()?;
            Ok(())
        }).unwrap();
        drop(store);
        let reopened = SqliteWorkspaceStore::open_for_test(&path).unwrap();
        reopened
            .with_conn(|conn| {
                assert_migrated_without_rewriting_evidence(conn, &before);
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn schema153_receipt_failure_rolls_back_ticket_comments_and_input_snapshots() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollback.db");
        super::super::tests::prepare_retained_schema(&path, 152);
        let conn = Connection::open(&path).unwrap();
        configure_sqlite(&conn).unwrap();
        seed_legacy_posts_and_delivery_evidence(&conn);
        conn.execute_batch("CREATE TRIGGER fail_workspace153 BEFORE INSERT ON __yoi_schema_migrations WHEN NEW.version=153 BEGIN SELECT RAISE(ABORT,'injected153'); END;").unwrap();
        let before = snapshot(&conn);
        let error = migrate(&conn).unwrap_err();
        assert!(error.to_string().contains("injected153"), "{error}");
        assert!(conn.is_autocommit());
        assert_eq!(snapshot(&conn), before);
        storage_formats::verify_history(&conn, 152).unwrap();
    }

    #[test]
    fn retained151_and152_require_ticket18_until_workspace153() {
        for version in [151, 152] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("boundary.db");
            super::super::tests::prepare_retained_schema(&path, version);
            let conn = Connection::open(&path).unwrap();
            configure_sqlite(&conn).unwrap();
            storage_formats::verify_history(&conn, version).unwrap();
            assert_eq!(
                rows(&conn, "SELECT MAX(version) FROM ticket_schema_migrations"),
                vec![vec![Value::Integer(18)]]
            );
            // A component-only startup upgrade is not a Workspace migration.
            ticket::migrate_sqlite_ticket_schema(&conn).unwrap();
            let before = snapshot(&conn);
            assert!(storage_formats::verify_history(&conn, version).is_err());
            assert_eq!(snapshot(&conn), before);
        }
    }
}
