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
    ticket::migrate_historical_sqlite_ticket_schema_in_transaction(
        &tx,
        ticket::HistoricalTicketSchemaTarget::Comments19,
    )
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

    fn changed_by_retirement(table: &str) -> bool {
        table.contains("assignment")
            || table.starts_with("notification_")
            || matches!(
                table,
                "typed_tickets"
                    | "ticket_schema_migrations"
                    | "ticket_implementation_delegations"
                    | "typed_ticket_event_attributes"
                    | "typed_ticket_related_workers"
            )
    }
    fn assert_migrated_without_rewriting_evidence(
        conn: &Connection,
        before: &BTreeMap<String, Vec<Vec<Value>>>,
    ) {
        storage_formats::verify_history(conn, LATEST_SCHEMA_VERSION).unwrap();
        for (table, saved) in before {
            if changed_by_retirement(table)
                || [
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
                "SELECT * FROM __yoi_schema_migrations ORDER BY version"
            )[..before["__yoi_schema_migrations"].len()],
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
                "SELECT name FROM sqlite_schema WHERE name LIKE '%assignment%' AND name NOT LIKE 'merge_request%'"
            ),
            Vec::<Vec<Value>>::new()
        );
        assert!(
            rows(
                conn,
                "SELECT * FROM notification_sources WHERE role IN ('worker','orchestrator')"
            )
            .is_empty()
        );
        assert!(rows(conn,"SELECT * FROM notification_requests WHERE delivery_id IN ('delivery-1','delivery-2')").is_empty());
        assert!(!column_exists(conn, "typed_tickets", "assignee").unwrap());
        assert!(!column_exists(conn, "notification_sources", "assignment_id").unwrap());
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
    fn retirement_discards_pending_and_acked_assignment_inputs_preserving_posts_and_reopen() {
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
            vec![
                WorkspaceSchemaMigrationStep {
                    version: 153,
                    name: MIGRATION_NAME.into(),
                },
                WorkspaceSchemaMigrationStep {
                    version: 154,
                    name: backend_job_result_handling::CONVERGENCE_NAME.into(),
                },
                WorkspaceSchemaMigrationStep {
                    version: 155,
                    name: super::super::job_repository_convergence::MIGRATION_NAME.into(),
                },
                WorkspaceSchemaMigrationStep {
                    version: 156,
                    name: crate::user_notifications::MIGRATION_NAME.into()
                },
                WorkspaceSchemaMigrationStep {
                    version: 157,
                    name: retire_ticket_assignments::MIGRATION_NAME.into()
                },
                WorkspaceSchemaMigrationStep {
                    version: 158,
                    name: runtime_cleanup_schema::MIGRATION_NAME.into(),
                },
            ]
        );
        assert_eq!(snapshot(&conn), before, "preflight must be read-only");
        drop(conn);
        let store = SqliteWorkspaceStore::open_for_test(&path).unwrap();
        store
            .with_conn(|conn| {
                assert_migrated_without_rewriting_evidence(conn, &before);

                Ok(())
            })
            .unwrap();
        drop(store);
        let reopened = SqliteWorkspaceStore::open_for_test(&path).unwrap();
        reopened
            .with_conn(|conn| {
                assert_migrated_without_rewriting_evidence(conn, &before);
                Ok(())
            })
            .unwrap();
    }

    fn seed_terminal_jobs(conn: &Connection) {
        for id in ["pending-receipt", "failed-receipt", "completed-receipt"] {
            conn.execute("INSERT INTO backend_jobs(workspace_id,job_id,purpose,input_digest,input_ref,request_json,intent_fingerprint,state,current_attempt,failure_category,failure_detail,created_at,updated_at,completed_at) VALUES('w',?1,'storage-fixture','digest','retained-input','{}','intent','failed',1,'timeout','saved execution failure','1','2','2')", [id]).unwrap();
            conn.execute("INSERT INTO backend_job_attempts(workspace_id,job_id,attempt_id,attempt,input_digest,state,deadline_at,created_at,updated_at) VALUES('w',?1,?1,1,'digest','reserved','2','1','1')", [id]).unwrap();
            conn.execute("UPDATE backend_job_attempts SET state='failed',failure_category='execution_rejected',failure_detail='saved admission refusal',worker_cleanup_state='completed',completed_at='2',allocation_precluded_at='2',updated_at='2' WHERE workspace_id='w' AND attempt_id=?1", [id]).unwrap();
        }
    }

    #[test]
    fn both_published_schema153_histories_converge_without_rewriting_receipts_and_reopen() {
        for results_first in [false, true] {
            for baseline in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("convergence.db");
                super::super::tests::prepare_retained_schema(&path, 152);
                let conn = Connection::open(&path).unwrap();
                configure_sqlite(&conn).unwrap();
                seed_legacy_posts_and_delivery_evidence(&conn);
                seed_terminal_jobs(&conn);
                if results_first {
                    backend_job_result_handling::migrate(&conn).unwrap();
                    conn.execute("UPDATE backend_job_result_handling SET state='failed',detail='retirement remains',updated_at='3' WHERE job_id='failed-receipt'", []).unwrap();
                    conn.execute("UPDATE backend_job_result_handling SET state='completed',updated_at='4' WHERE job_id='completed-receipt'", []).unwrap();
                } else {
                    migrate(&conn).unwrap();
                }
                if baseline {
                    conn.execute("DELETE FROM __yoi_schema_migrations", [])
                        .unwrap();
                    conn.execute("INSERT INTO __yoi_schema_migrations(version,name,applied_at) VALUES(153,?1,'original-baseline')", [SCHEMA_BASELINE_NAME]).unwrap();
                }
                storage_formats::verify_history(&conn, 153).unwrap();
                let before = snapshot(&conn);
                let plan = SqliteWorkspaceStore::migration_plan(&path).unwrap();
                assert_eq!(plan.current_schema_version, 153);
                assert_eq!(
                    plan.migrations,
                    vec![
                        WorkspaceSchemaMigrationStep {
                            version: 154,
                            name: backend_job_result_handling::CONVERGENCE_NAME.into(),
                        },
                        WorkspaceSchemaMigrationStep {
                            version: 155,
                            name: super::super::job_repository_convergence::MIGRATION_NAME.into(),
                        },
                        WorkspaceSchemaMigrationStep {
                            version: 156,
                            name: crate::user_notifications::MIGRATION_NAME.into()
                        },
                        WorkspaceSchemaMigrationStep {
                            version: 157,
                            name: retire_ticket_assignments::MIGRATION_NAME.into()
                        },
                        WorkspaceSchemaMigrationStep {
                            version: 158,
                            name: runtime_cleanup_schema::MIGRATION_NAME.into(),
                        },
                    ]
                );
                assert_eq!(snapshot(&conn), before, "preflight changed source");
                drop(conn);
                let store = SqliteWorkspaceStore::open_for_test(&path).unwrap();
                let receipts = store.with_conn(|conn| {
                    if results_first {
                        assert_migrated_without_rewriting_evidence(conn, &before);
                    } else {
                        storage_formats::verify_history(conn, LATEST_SCHEMA_VERSION)?;
                        assert!(!table_exists(conn,"typed_ticket_assignment_comment_inputs")?);
                        assert_eq!(table_rows(conn, "backend_jobs"), before["backend_jobs"]);
                        assert_eq!(table_rows(conn, "backend_job_attempts"), before["backend_job_attempts"]);
                        assert_eq!(rows(conn, "SELECT * FROM __yoi_schema_migrations WHERE version<=153 ORDER BY version"), before["__yoi_schema_migrations"]);
                        assert_eq!(rows(conn, "SELECT state FROM backend_job_result_handling ORDER BY job_id"), vec![vec![Value::Text("pending".into())];3]);
                    }
                    Ok(table_rows(conn, "backend_job_result_handling"))
                }).unwrap();
                drop(store);
                let reopened = SqliteWorkspaceStore::open_for_test(&path).unwrap();
                reopened.with_conn(|conn| {
                    storage_formats::verify_history(conn, LATEST_SCHEMA_VERSION)?;
                    assert_eq!(table_rows(conn, "backend_job_result_handling"), receipts);
                    assert_eq!(rows(conn, "SELECT * FROM __yoi_schema_migrations WHERE version<=153 ORDER BY version"), before["__yoi_schema_migrations"]);
                    let mut actual = storage_formats::convergence_schema_signature(conn)?;
                    let mut fresh = storage_formats::convergence_schema_signature(&storage_formats::current_reference()?)?;
                    actual.remove("__yoi_storage_identity");
                    fresh.remove("__yoi_storage_identity");
                    assert_eq!(actual, fresh);
                    Ok(())
                }).unwrap();
            }
        }
    }

    #[test]
    fn retained_workspace_generations_reopen_with_both_comment_input_and_result_receipt_shapes() {
        for version in [OLDEST_SCHEMA_VERSION, 151, 152] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("retained.db");
            super::super::tests::prepare_retained_schema(&path, version);
            let conn = Connection::open(&path).unwrap();
            let before = table_rows(&conn, "__yoi_schema_migrations");
            drop(conn);
            let store = SqliteWorkspaceStore::open_for_test(&path).unwrap();
            drop(store);
            let reopened = SqliteWorkspaceStore::open_for_test(&path).unwrap();
            reopened.with_conn(|conn| {
                storage_formats::verify_history(conn, LATEST_SCHEMA_VERSION)?;
                assert_eq!(rows(conn, &format!("SELECT * FROM __yoi_schema_migrations WHERE version<={version} ORDER BY version")), before);
                assert!(table_exists(conn, "backend_job_result_handling")?);
                assert!(!table_exists(conn, "typed_ticket_assignment_comment_inputs")?);
                Ok(())
            }).unwrap();
        }
    }

    fn prepare_published154(conn: &Connection, repository_first: bool, baseline: bool) {
        seed_legacy_posts_and_delivery_evidence(conn);
        seed_terminal_jobs(conn);
        // Successful result bytes and execution failures are independent of handling.
        conn.execute("INSERT INTO backend_jobs(workspace_id,job_id,purpose,input_digest,input_ref,request_json,intent_fingerprint,state,current_attempt,result_json,result_digest,created_at,updated_at,completed_at) VALUES('w','saved-result','storage-fixture','digest','retained-input','{}','intent','completed',1,'{\"saved\":true}','original-result','1','2','2')", []).unwrap();
        conn.execute("INSERT INTO backend_job_attempts(workspace_id,job_id,attempt_id,attempt,input_digest,state,deadline_at,result_json,result_digest,worker_cleanup_state,created_at,updated_at,completed_at) VALUES('w','saved-result','saved-result',1,'digest','completed','2','{\"saved\":true}','original-result','completed','1','2','2')", []).unwrap();
        migrate(conn).unwrap();
        if repository_first {
            repository_unregistration::migrate(conn).unwrap();
            let source = RepositorySource {
                kind: server_api::RepositorySourceKind::LocalPath,
                uri: "/isolated/retained-source".into(),
            };
            let record = RepositoryRecord {
                workspace_id: "w".into(),
                repository_id: "removed-registration".into(),
                repository_key: "removed-project".into(),
                kind: "git".into(),
                provider: Some("git".into()),
                source_fingerprint: crate::repository_source::repository_source_fingerprint(
                    &source,
                ),
                source,
                default_ref: Some("develop".into()),
                observed_status: RepositoryObservedStatus::Unverified,
                observed_at: None,
                created_at: "1".into(),
                updated_at: "1".into(),
            };
            conn.execute("INSERT INTO repository_unregistration_receipts(workspace_id,operation_key,repository_key,registration_id,registration_json,unregistered_by_account_id,unregistered_at) VALUES('w','original-removal','removed-project','removed-registration',?1,'owner','original-removal-time')", [serde_json::to_string(&record).unwrap()]).unwrap();
        } else {
            backend_job_result_handling::converge(conn).unwrap();
            conn.execute("UPDATE backend_job_result_handling SET state='failed',detail='original delivery refusal',updated_at='original-failed-time' WHERE job_id='failed-receipt'", []).unwrap();
            conn.execute("UPDATE backend_job_result_handling SET state='completed',updated_at='original-completed-time' WHERE job_id='completed-receipt'", []).unwrap();
        }
        conn.execute(
            "UPDATE __yoi_schema_migrations SET applied_at='original154-time' WHERE version=154",
            [],
        )
        .unwrap();
        if baseline {
            conn.execute("DELETE FROM __yoi_schema_migrations", [])
                .unwrap();
            conn.execute("INSERT INTO __yoi_schema_migrations(version,name,applied_at) VALUES(154,?1,'original154-baseline-time')", [SCHEMA_BASELINE_NAME]).unwrap();
        }
        storage_formats::verify_history(conn, 154).unwrap();
    }

    fn assert_union155_preserves_snapshot(
        conn: &Connection,
        before: &BTreeMap<String, Vec<Vec<Value>>>,
    ) {
        let version = current_schema_version(conn).unwrap();
        storage_formats::verify_history(conn, version).unwrap();
        assert!(version == 155 || version == LATEST_SCHEMA_VERSION);
        for (table, saved) in before {
            if table != "!schema"
                && table != "__yoi_schema_migrations"
                && (version == 155 || !changed_by_retirement(table))
            {
                assert_eq!(&table_rows(conn, table), saved, "rewrote retained {table}");
            }
        }
        // Full receipt rows include the original name and applied_at.
        assert_eq!(
            rows(
                conn,
                "SELECT * FROM __yoi_schema_migrations WHERE version<=154 ORDER BY version"
            ),
            before["__yoi_schema_migrations"]
        );
        assert!(table_exists(conn, "backend_job_result_handling").unwrap());
        assert!(table_exists(conn, "repository_unregistration_receipts").unwrap());
        if version == 155 {
            return;
        }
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
    fn both_published154_histories_and_fresh_baselines_preserve_evidence_at155_and_reopen() {
        for repository_first in [false, true] {
            for baseline in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("union155.db");
                super::super::tests::prepare_retained_schema(&path, 152);
                let conn = Connection::open(&path).unwrap();
                configure_sqlite(&conn).unwrap();
                prepare_published154(&conn, repository_first, baseline);
                let before = snapshot(&conn);
                let plan = SqliteWorkspaceStore::migration_plan(&path).unwrap();
                assert_eq!(plan.current_schema_version, 154);
                assert_eq!(
                    plan.migrations,
                    vec![
                        WorkspaceSchemaMigrationStep {
                            version: 155,
                            name: super::super::job_repository_convergence::MIGRATION_NAME.into(),
                        },
                        WorkspaceSchemaMigrationStep {
                            version: 156,
                            name: crate::user_notifications::MIGRATION_NAME.into()
                        },
                        WorkspaceSchemaMigrationStep {
                            version: 157,
                            name: retire_ticket_assignments::MIGRATION_NAME.into()
                        },
                        WorkspaceSchemaMigrationStep {
                            version: 158,
                            name: runtime_cleanup_schema::MIGRATION_NAME.into(),
                        },
                    ]
                );
                assert_eq!(snapshot(&conn), before, "preflight must be read-only");
                drop(conn);
                let store = SqliteWorkspaceStore::open_for_test(&path).unwrap();
                let after = store
                    .with_conn(|conn| {
                        assert_union155_preserves_snapshot(conn, &before);
                        if repository_first {
                            assert_eq!(
                                rows(
                                    conn,
                                    "SELECT state FROM backend_job_result_handling ORDER BY job_id"
                                ),
                                vec![vec![Value::Text("pending".into())]; 4]
                            );
                        }
                        Ok(snapshot(conn))
                    })
                    .unwrap();
                drop(store);
                let reopened = SqliteWorkspaceStore::open_for_test(&path).unwrap();
                if repository_first {
                    let replay = reopened
                        .unregister_repository(
                            "w",
                            "removed-project",
                            "owner",
                            &server_api::UnregisterWorkspaceRepositoryRequest {
                                expected_registration_id: "removed-registration".into(),
                                operation_key: "original-removal".into(),
                            },
                            "later-replay-time",
                        )
                        .unwrap();
                    assert_eq!(
                        replay.outcome,
                        server_api::RepositoryUnregisterOutcome::Unregistered
                    );
                    assert!(
                        reopened
                            .repository_was_unregistered("w", "removed-project")
                            .unwrap()
                    );
                }
                reopened
                    .with_conn(|conn| {
                        assert_eq!(snapshot(conn), after, "reopen/replay must be idempotent");
                        assert_union155_preserves_snapshot(conn, &before);
                        assert!(super::super::job_repository_convergence::migrate(conn).is_err());
                        assert_eq!(
                            snapshot(conn),
                            after,
                            "duplicate migration changed evidence"
                        );
                        Ok(())
                    })
                    .unwrap();
            }
        }
    }

    #[test]
    fn schema155_receipt_failure_rolls_back_each154_shape_then_retry_preserves_evidence() {
        for repository_first in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("rollback155.db");
            super::super::tests::prepare_retained_schema(&path, 152);
            let conn = Connection::open(&path).unwrap();
            configure_sqlite(&conn).unwrap();
            prepare_published154(&conn, repository_first, false);
            conn.execute_batch("CREATE TRIGGER fail_workspace155 BEFORE INSERT ON __yoi_schema_migrations WHEN NEW.version=155 BEGIN SELECT RAISE(ABORT,'injected155'); END;").unwrap();
            let before = snapshot(&conn);
            let error = super::super::job_repository_convergence::migrate(&conn).unwrap_err();
            assert!(error.to_string().contains("injected155"), "{error}");
            assert!(conn.is_autocommit());
            assert_eq!(
                snapshot(&conn),
                before,
                "failed155 must roll back DDL and all data"
            );
            storage_formats::verify_history(&conn, 154).unwrap();
            conn.execute_batch("DROP TRIGGER fail_workspace155")
                .unwrap();
            let before_retry = snapshot(&conn);
            super::super::job_repository_convergence::migrate(&conn).unwrap();
            assert_union155_preserves_snapshot(&conn, &before_retry);
        }
    }

    #[test]
    fn schema154_unknown_or_mismatched_receipt_and_shape_are_rejected_without_mutation() {
        for repository_first in [false, true] {
            for invalid in [
                "unknown-name",
                "other-published-name",
                "missing-table",
                "baseline-missing-table",
                "baseline-both-tables",
            ] {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("invalid154.db");
                super::super::tests::prepare_retained_schema(&path, 152);
                let conn = Connection::open(&path).unwrap();
                configure_sqlite(&conn).unwrap();
                prepare_published154(&conn, repository_first, invalid.starts_with("baseline-"));
                match invalid {
                    "baseline-both-tables" => {
                        if repository_first {
                            backend_job_result_handling::install(&conn).unwrap();
                        } else {
                            conn.execute_batch(repository_unregistration::SCHEMA)
                                .unwrap();
                        }
                    }
                    "unknown-name" => {
                        conn.execute("UPDATE __yoi_schema_migrations SET name='unknown154' WHERE version=154", []).unwrap();
                    }
                    "other-published-name" => {
                        let wrong_name = if repository_first {
                            backend_job_result_handling::CONVERGENCE_NAME
                        } else {
                            repository_unregistration::MIGRATION_NAME
                        };
                        conn.execute(
                            "UPDATE __yoi_schema_migrations SET name=?1 WHERE version=154",
                            [wrong_name],
                        )
                        .unwrap();
                    }
                    _ => {
                        let table = if repository_first {
                            "repository_unregistration_receipts"
                        } else {
                            "backend_job_result_handling"
                        };
                        conn.execute_batch(&format!("DROP TABLE {table}")).unwrap();
                    }
                }
                let before = snapshot(&conn);
                assert!(
                    storage_formats::verify_history(&conn, 154).is_err(),
                    "{repository_first}/{invalid}"
                );
                assert!(SqliteWorkspaceStore::migration_plan(&path).is_err());
                assert_eq!(snapshot(&conn), before);
                assert!(super::super::job_repository_convergence::migrate(&conn).is_err());
                assert!(conn.is_autocommit());
                assert_eq!(snapshot(&conn), before);
                drop(conn);
                assert!(SqliteWorkspaceStore::open_for_test(&path).is_err());
                let conn = Connection::open(&path).unwrap();
                assert_eq!(snapshot(&conn), before);
            }
        }
    }

    #[test]
    fn schema154_receipt_failure_rolls_back_both_published_branches() {
        for results_first in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("rollback154.db");
            super::super::tests::prepare_retained_schema(&path, 152);
            let conn = Connection::open(&path).unwrap();
            configure_sqlite(&conn).unwrap();
            seed_legacy_posts_and_delivery_evidence(&conn);
            seed_terminal_jobs(&conn);
            if results_first {
                backend_job_result_handling::migrate(&conn).unwrap();
            } else {
                migrate(&conn).unwrap();
            }
            conn.execute_batch("CREATE TRIGGER fail_workspace154 BEFORE INSERT ON __yoi_schema_migrations WHEN NEW.version=154 BEGIN SELECT RAISE(ABORT,'injected154'); END;").unwrap();
            let before = snapshot(&conn);
            assert!(
                backend_job_result_handling::converge(&conn)
                    .unwrap_err()
                    .to_string()
                    .contains("injected154")
            );
            assert_eq!(snapshot(&conn), before);
            storage_formats::verify_history(&conn, 153).unwrap();
            conn.execute_batch("DROP TRIGGER fail_workspace154")
                .unwrap();
            backend_job_result_handling::converge(&conn).unwrap();
            storage_formats::verify_history(&conn, 154).unwrap();
        }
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
