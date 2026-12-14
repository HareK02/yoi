fn implementation_result_input() -> server_api::TicketImplementationResultRequest {
    server_api::TicketImplementationResultRequest {
        operation_key: "result-operation".into(),
        kind: server_api::TicketImplementationResultKind::Result,
        body: "Research complete; no repository was required".into(),
        merge_request: None,
    }
}

fn implementation_result_business_state(
    conn: &Connection,
) -> Vec<Vec<Vec<rusqlite::types::Value>>> {
    [
        "typed_tickets",
        "typed_ticket_events",
        "typed_ticket_event_attributes",
        "worker_control_grants",
    ]
    .map(|table| fixture_query_rows(conn, &format!("SELECT * FROM {table} ORDER BY rowid")))
    .into_iter()
    .collect()
}

#[tokio::test]
async fn implementation_result_is_authenticated_without_implicit_recipients() {
    let (dir, store) = tracking_store_fixture().await;
    let worker = RuntimeWorkerRef::new("r", "replacement");
    let input = implementation_result_input();
    let before = store.with_conn(|conn| {
        // Retention holds are not reporting permissions.
        conn.execute("UPDATE worker_registry SET retention_state='pinned' WHERE workspace_id='w' AND worker_id='replacement'", [])?;
        assert_eq!(current_schema_version(conn)?, LATEST_SCHEMA_VERSION);
        assert_eq!(conn.query_row("SELECT count(*) FROM pragma_table_info('ticket_implementation_results') WHERE name IN ('assignment_id','orchestrator_assignment_id')", [], |r| r.get::<_, i64>(0))?, 0);
        assert_eq!(conn.query_row("SELECT count(*) FROM sqlite_master WHERE type='trigger' AND name='implementation_delegation_capture'", [], |r| r.get::<_, i64>(0))?, 0);
        Ok(implementation_result_business_state(conn))
    }).unwrap();
    let receipt = store
        .record_implementation_result("w", "tracking", &input, &worker, "tracking-binding")
        .unwrap();
    assert_eq!(
        store
            .with_conn(|conn| Ok(implementation_result_business_state(conn)))
            .unwrap(),
        before
    );
    assert_eq!(
        store
            .implementation_result("w", "tracking", &receipt.result_id)
            .unwrap(),
        receipt
    );
    // A second, independently authenticated Worker cannot reuse this Workspace operation key.
    let other = RuntimeWorkerRef::new("r", "worker");
    assert!(
        store
            .record_implementation_result("w", "tracking", &input, &other, "tracking-binding")
            .is_err()
    );
    let mut other_input = input.clone();
    other_input.operation_key = "other-worker-result".into();
    store
        .record_implementation_result("w", "tracking", &other_input, &other, "tracking-binding")
        .unwrap();
    seed_notification_ticket(&store, "other-ticket");
    assert!(
        store
            .record_implementation_result("w", "other-ticket", &input, &worker, "tracking-binding")
            .is_err()
    );
    let mut missing = input.clone();
    missing.operation_key = "missing-ticket-result".into();
    assert!(
        store
            .record_implementation_result("w", "missing", &missing, &worker, "tracking-binding")
            .is_err()
    );
    assert!(
        !store
            .list_pending_ticket_worker_notifications("w", 100)
            .unwrap()
            .iter()
            .any(|p| p.input_event_id.starts_with("implementation-result:"))
    );
    let evidence = store.with_conn(|conn| {
        let source: (String, String, String) = conn.query_row(
            "SELECT s.mr_owner_operation_id,d.disposition,d.reason FROM notification_sources s JOIN notification_decisions d ON d.source_sequence=s.sequence WHERE s.input_event_id=?1",
            [format!("implementation-result:{}", receipt.result_id)], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        assert_eq!(source, ("".into(), "suppress".into(), "no_recipient".into()));
        Ok((
            fixture_query_rows(conn, "SELECT * FROM notification_sources WHERE kind='implementation_result' ORDER BY sequence"),
            fixture_query_rows(conn, "SELECT d.* FROM notification_decisions d JOIN notification_sources s ON s.sequence=d.source_sequence WHERE s.kind='implementation_result' ORDER BY s.sequence"),
        ))
    }).unwrap();
    assert_eq!(
        store
            .record_implementation_result("w", "tracking", &input, &worker, "tracking-binding")
            .unwrap(),
        receipt
    );
    assert!(
        !store
            .list_pending_ticket_worker_notifications("w", 100)
            .unwrap()
            .iter()
            .any(|p| p.input_event_id.starts_with("implementation-result:"))
    );
    store.with_conn(|conn| {
        assert_eq!(conn.query_row("SELECT count(*) FROM notification_sources WHERE kind='implementation_result'", [], |r| r.get::<_, i64>(0))?, 2);
        assert_eq!(fixture_query_rows(conn, "SELECT * FROM notification_sources WHERE kind='implementation_result' ORDER BY sequence"), evidence.0);
        assert_eq!(fixture_query_rows(conn, "SELECT d.* FROM notification_decisions d JOIN notification_sources s ON s.sequence=d.source_sequence WHERE s.kind='implementation_result' ORDER BY s.sequence"), evidence.1);
        Ok(())
    }).unwrap();
    let reopened = SqliteWorkspaceStore::open_for_test(dir.path().join("workspace.db")).unwrap();
    assert_eq!(
        reopened
            .record_implementation_result("w", "tracking", &input, &worker, "tracking-binding")
            .unwrap(),
        receipt
    );
    assert_eq!(
        reopened
            .implementation_result("w", "tracking", &receipt.result_id)
            .unwrap(),
        receipt
    );
}

#[tokio::test]
async fn implementation_result_requires_live_binding_and_registered_worker_even_for_replay() {
    for change in [
        "revoked",
        "binding-changed",
        "unregistered",
        "foreign-worker",
        "foreign-binding",
    ] {
        let (_dir, store) = tracking_store_fixture().await;
        store
            .upsert_workspace(&WorkspaceRecord {
                workspace_id: "other".into(),
                owner_account_id: "owner-account".into(),
                display_name: "Other".into(),
                state: "active".into(),
                created_at: "1".into(),
                updated_at: "1".into(),
            })
            .await
            .unwrap();
        let worker = RuntimeWorkerRef::new("r", "replacement");
        let input = implementation_result_input();
        store
            .record_implementation_result("w", "tracking", &input, &worker, "tracking-binding")
            .unwrap();
        store.with_conn(|conn| {
            match change {
                "revoked" => { conn.execute("UPDATE workspace_runtime_bindings SET revoked_at='2' WHERE workspace_id='w'", [])?; }
                "binding-changed" => { conn.execute("UPDATE workspace_runtime_bindings SET binding_id='new-binding' WHERE workspace_id='w'", [])?; }
                "unregistered" => { conn.execute("DELETE FROM worker_registry WHERE workspace_id='w' AND worker_id='replacement'", [])?; }
                "foreign-worker" => { conn.execute("UPDATE worker_registry SET workspace_id='other' WHERE workspace_id='w' AND worker_id='replacement'", [])?; }
                "foreign-binding" => { conn.execute("UPDATE workspace_runtime_bindings SET workspace_id='other' WHERE workspace_id='w'", [])?; }
                _ => unreachable!(),
            }
            Ok(())
        }).unwrap();
        let mut fresh = input.clone();
        fresh.operation_key = "fresh-after-auth-change".into();
        for request in [&input, &fresh] {
            assert!(
                matches!(
                    store.record_implementation_result(
                        "w",
                        "tracking",
                        request,
                        &worker,
                        "tracking-binding"
                    ),
                    Err(Error::WorkspacePermissionDenied(_))
                ),
                "{change}: {request:?}"
            );
        }
        store.with_conn(|conn| {
            assert_eq!(conn.query_row("SELECT count(*) FROM ticket_implementation_results", [], |r| r.get::<_, i64>(0))?, 1);
            assert_eq!(conn.query_row("SELECT count(*) FROM notification_sources WHERE kind='implementation_result'", [], |r| r.get::<_, i64>(0))?, 1);
            Ok(())
        }).unwrap();
    }
}

#[tokio::test]
async fn implementation_result_replay_is_atomic_and_cannot_be_retargeted() {
    let (_dir, store) = tracking_store_fixture().await;
    let worker = RuntimeWorkerRef::new("r", "replacement");
    let input = implementation_result_input();
    let receipt = store
        .record_implementation_result("w", "tracking", &input, &worker, "tracking-binding")
        .unwrap();
    assert_eq!(
        store
            .record_implementation_result("w", "tracking", &input, &worker, "tracking-binding")
            .unwrap(),
        receipt
    );
    assert_eq!(
        store
            .implementation_result("w", "tracking", &receipt.result_id)
            .unwrap(),
        receipt
    );
    assert!(
        store
            .implementation_result("w", "other", &receipt.result_id)
            .is_err()
    );
    let mut changed = input.clone();
    changed.body.push('!');
    assert!(
        store
            .record_implementation_result("w", "tracking", &changed, &worker, "tracking-binding")
            .is_err()
    );
    let mut changed_kind = input.clone();
    changed_kind.kind = server_api::TicketImplementationResultKind::Blocker;
    assert!(
        store
            .record_implementation_result(
                "w",
                "tracking",
                &changed_kind,
                &worker,
                "tracking-binding"
            )
            .is_err()
    );
    for (workspace, ticket, source, binding) in [
        ("other", "tracking", worker.clone(), "tracking-binding"),
        ("w", "other", worker.clone(), "tracking-binding"),
        (
            "w",
            "tracking",
            RuntimeWorkerRef::new("r", "worker"),
            "tracking-binding",
        ),
        ("w", "tracking", worker.clone(), "wrong-binding"),
    ] {
        assert!(
            store
                .record_implementation_result(workspace, ticket, &input, &source, binding)
                .is_err()
        );
    }
    store
        .with_conn(|conn| {
            assert_eq!(
                conn.query_row(
                    "SELECT count(*) FROM ticket_implementation_results",
                    [],
                    |r| r.get::<_, i64>(0)
                )?,
                1
            );
            assert_eq!(
                conn.query_row(
                    "SELECT count(*) FROM notification_sources WHERE kind='implementation_result'",
                    [],
                    |r| r.get::<_, i64>(0)
                )?,
                1
            );
            Ok(())
        })
        .unwrap();
}

#[tokio::test]
async fn implementation_result_rejects_forged_evidence_and_rolls_back_without_notification() {
    let (_dir, store) = tracking_store_fixture().await;
    let worker = RuntimeWorkerRef::new("r", "replacement");
    let mut input = implementation_result_input();
    input.merge_request = Some(server_api::MergeRequestReviewSubject {
        merge_request_id: "fake".into(),
        subject_ref: "fake".into(),
    });
    assert!(
        store
            .record_implementation_result("w", "tracking", &input, &worker, "tracking-binding")
            .is_err()
    );
    store
        .with_conn(|conn| {
            assert_eq!(
                conn.query_row(
                    "SELECT count(*) FROM ticket_implementation_results",
                    [],
                    |r| r.get::<_, i64>(0)
                )?,
                0
            );
            assert_eq!(
                conn.query_row(
                    "SELECT count(*) FROM notification_sources WHERE kind='implementation_result'",
                    [],
                    |r| r.get::<_, i64>(0)
                )?,
                0
            );
            Ok(())
        })
        .unwrap();
}
#[tokio::test]
async fn implementation_result_notification_failure_rolls_back_and_concurrent_retries_share_receipt()
 {
    let (dir, store) = tracking_store_fixture().await;
    let worker = RuntimeWorkerRef::new("r", "replacement");
    let input = implementation_result_input();
    let before = store
        .with_conn(|conn| Ok(implementation_result_business_state(conn)))
        .unwrap();
    store.with_conn(|conn| {
        conn.execute_batch("CREATE TRIGGER reject_result_notification BEFORE INSERT ON notification_sources WHEN NEW.kind='implementation_result' BEGIN SELECT RAISE(ABORT,'injected capture failure'); END;")?;
        Ok(())
    }).unwrap();
    assert!(
        store
            .record_implementation_result("w", "tracking", &input, &worker, "tracking-binding")
            .is_err()
    );
    store
        .with_conn(|conn| {
            assert_eq!(
                conn.query_row(
                    "SELECT count(*) FROM ticket_implementation_results",
                    [],
                    |r| r.get::<_, i64>(0)
                )?,
                0
            );
            assert_eq!(implementation_result_business_state(conn), before);
            assert_eq!(
                conn.query_row(
                    "SELECT count(*) FROM notification_sources WHERE kind='implementation_result'",
                    [],
                    |r| r.get::<_, i64>(0)
                )?,
                0
            );
            conn.execute_batch("DROP TRIGGER reject_result_notification;")?;
            Ok(())
        })
        .unwrap();
    let barrier = std::sync::Barrier::new(4);
    let path = dir.path().join("workspace.db");
    let receipts = std::thread::scope(|scope| {
        let handles = (0..4)
            .map(|_| {
                let worker = &worker;
                let input = &input;
                let path = &path;
                let barrier = &barrier;
                scope.spawn(move || {
                    let store = SqliteWorkspaceStore::open_for_test(path).unwrap();
                    barrier.wait();
                    store
                        .record_implementation_result(
                            "w",
                            "tracking",
                            input,
                            worker,
                            "tracking-binding",
                        )
                        .unwrap()
                })
            })
            .collect::<Vec<_>>();
        handles
            .into_iter()
            .map(|h| h.join().unwrap())
            .collect::<Vec<_>>()
    });
    assert!(receipts.iter().all(|r| r == &receipts[0]));
    store
        .with_conn(|conn| {
            assert_eq!(
                conn.query_row(
                    "SELECT count(*) FROM ticket_implementation_results",
                    [],
                    |r| r.get::<_, i64>(0)
                )?,
                1
            );
            assert_eq!(
                conn.query_row(
                    "SELECT count(*) FROM notification_sources WHERE kind='implementation_result'",
                    [],
                    |r| r.get::<_, i64>(0)
                )?,
                1
            );
            Ok(())
        })
        .unwrap();
}

#[tokio::test]
async fn implementation_result_accepts_only_observations_with_matching_mr_ticket_workspace() {
    let (_dir, store) = tracking_store_fixture().await;
    let worker = RuntimeWorkerRef::new("r", "replacement");
    seed_notification_ticket(&store, "unrelated");
    store.with_conn(|conn| {
        conn.execute_batch("INSERT INTO merge_requests(workspace_id,merge_request_id,repository_id,state,selector_from,selector_to,created_at,updated_at) VALUES('w','observed-mr','main',json_object('kind','implementation'),'work','main','3','3');
            INSERT INTO merge_request_ticket_relations VALUES('w','observed-mr','tracking','implements','3');
            INSERT INTO merge_requests(workspace_id,merge_request_id,repository_id,state,selector_from,selector_to,created_at,updated_at) VALUES('w','other-mr','main',json_object('kind','implementation'),'other','main','3','3');
            INSERT INTO merge_request_ticket_relations VALUES('w','other-mr','unrelated','implements','3');")?;
        Ok(())
    }).unwrap();
    store
        .observe_merge_request_source("w", "main", "work", "source-b")
        .unwrap();
    store
        .observe_merge_request_source("w", "main", "other", "other-source")
        .unwrap();
    for (workspace, mr, subject, accepted) in [
        ("w", "observed-mr", "forged", false),
        ("w", "observed-mr", "other-source", false),
        ("w", "other-mr", "other-source", false),
        ("other", "observed-mr", "source-b", false),
        ("w", "observed-mr", "source-b", true),
    ] {
        let mut input = implementation_result_input();
        input.merge_request = Some(server_api::MergeRequestReviewSubject {
            merge_request_id: mr.into(),
            subject_ref: subject.into(),
        });
        let result = store.record_implementation_result(
            workspace,
            "tracking",
            &input,
            &worker,
            "tracking-binding",
        );
        assert_eq!(
            result.is_ok(),
            accepted,
            "{workspace}/{mr}/{subject}: {result:?}"
        );
    }
    store
        .with_conn(|conn| {
            assert_eq!(
                conn.query_row(
                    "SELECT count(*) FROM merge_request_thread_events",
                    [],
                    |r| r.get::<_, i64>(0)
                )?,
                0
            );
            assert_eq!(
                conn.query_row(
                    "SELECT count(*) FROM ticket_implementation_results",
                    [],
                    |r| r.get::<_, i64>(0)
                )?,
                1
            );
            Ok(())
        })
        .unwrap();
}

#[test]
fn retirement_preserves_result_replay_and_unrelated_notification_receipts() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("result-upgrade.db");
    prepare_retained_schema(&path, 152);
    let conn = Connection::open(&path).unwrap();
    configure_sqlite(&conn).unwrap();
    conn.execute_batch(r#"
        INSERT INTO accounts(account_id,kind,handle,display_name,created_at,updated_at)
        VALUES('owner','user','owner','Owner','1','1');
        INSERT INTO workspaces(workspace_id,owner_account_id,display_name,state,created_at,updated_at)
        VALUES('w','owner','Workspace','active','1','1');
        INSERT INTO typed_tickets(workspace_id,ticket_id,slug,title,status,kind,priority,workflow_state,workflow_state_explicit,updated_at)
        VALUES('w','t','t','Ticket','open','task','normal','open',1,'1');
        INSERT INTO typed_ticket_events(workspace_id,ticket_id,event_index,event_ref,kind,heading,body,author,at)
        VALUES('w','t',-1,'initial','comment','Initial','Initial body','owner','1');
        INSERT INTO workspace_runtime_bindings(workspace_id,runtime_id,display_name,base_url,public_key,public_key_fingerprint,binding_id,authentication_mode,created_at,updated_at)
        VALUES('w','r','Runtime','https://runtime.invalid','verified-fixture-key','verified-fixture-fingerprint','binding','workspace_identity','1','1');
        INSERT INTO worker_registry(workspace_id,runtime_id,worker_id,display_name,retention_state,created_at,updated_at)
        VALUES('w','r','worker','Worker','normal','1','1');
        INSERT INTO notification_sources(workspace_id,ticket_id,input_event_id,role,assignment_id,kind,facts_json)
        VALUES('w','t','post','conversation_subject','','comment','{}'),
              ('w','t','old','worker','retired','comment','{}');
        INSERT INTO notification_decisions(source_sequence,workspace_id,delivery_id,disposition,reason,purpose)
        SELECT sequence,workspace_id,input_event_id,'deliver','attention','attention' FROM notification_sources
        WHERE input_event_id IN ('post','old');
        INSERT INTO notification_requests VALUES('w','post','preserved','{}'),('w','old','discard','{}');
        INSERT INTO notification_acknowledgements VALUES('w','post','{}'),('w','old','{}');
    "#).unwrap();
    let input = implementation_result_input();
    let mut payload = serde_json::to_value(&input).unwrap();
    payload["assignment_id"] = "retired".into();
    payload["orchestrator_assignment_id"] = "retired-parent".into();
    conn.execute("INSERT INTO ticket_implementation_results(workspace_id,ticket_id,operation_key,result_id,runtime_id,worker_id,request_json,created_at) VALUES('w','t',?1,'saved','r','worker',?2,'2')",params![input.operation_key,payload.to_string()]).unwrap();
    drop(conn);
    let store = SqliteWorkspaceStore::open_for_test(&path).unwrap();
    let saved = store.implementation_result("w", "t", "saved").unwrap();
    assert_eq!(saved.request, input);
    assert_eq!(
        store
            .record_implementation_result(
                "w",
                "t",
                &input,
                &RuntimeWorkerRef::new("r", "worker"),
                "binding"
            )
            .unwrap(),
        saved
    );
    assert!(
        store
            .list_pending_ticket_worker_notifications("w", 100)
            .unwrap()
            .is_empty()
    );
    store.with_conn(|conn| {
        assert_eq!(conn.query_row("SELECT count(*) FROM notification_sources WHERE role IN ('worker','orchestrator')",[],|r|r.get::<_,i64>(0))?,0);
        assert_eq!(conn.query_row("SELECT count(*) FROM notification_acknowledgements",[],|r|r.get::<_,i64>(0))?,1);
        assert_eq!(conn.query_row("SELECT content FROM notification_requests JOIN notification_acknowledgements USING(workspace_id,delivery_id) WHERE delivery_id='post'",[],|r|r.get::<_,String>(0))?,"preserved");
        assert!(conn.execute("DELETE FROM notification_requests",[]).is_err());
        assert!(conn.execute("UPDATE ticket_implementation_results SET request_json='{}'",[]).is_err());
        Ok(())
    }).unwrap();
}
