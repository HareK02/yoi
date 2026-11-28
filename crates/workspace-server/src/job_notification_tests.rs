// Real SQLite finalization transactions, migration, reopen and concurrent recovery.
// Store-only fixtures supply execution-end evidence at the storage boundary;
// real Runtime cleanup is covered by the Server integration suite.
fn release_notice_execution(
    store: &SqliteWorkspaceStore,
    acceptance: &BackendJobResultAcceptance,
) -> BackendJobAttemptRecord {
    let attempt = &acceptance.attempt;
    let (executing, _) = store
        .claim_backend_job_worker_cleanup(
            "w",
            &attempt.job_id,
            &attempt.attempt_id,
            RESOURCE_JOB_NOW,
        )
        .unwrap();
    backend_job_finalizing::record_fixture_fence(store, "w", &executing);
    store
        .finish_backend_job_worker_cleanup(
            "w",
            &attempt.job_id,
            &attempt.attempt_id,
            BackendJobWorkerCleanupState::Completed,
            None,
            None,
            RESOURCE_JOB_NOW,
        )
        .unwrap()
}
fn job_notice_fixture(
    store: &SqliteWorkspaceStore,
    id: &str,
    target: bool,
) -> (BackendJobResultAcceptance, JobNotificationSource) {
    let mut request = resource_job_request(id, id, id);
    request.purpose = "notification_test".into();
    request.grants = Default::default();
    request.profile = "builtin:backend-job".into();
    request.notification_target = target.then(|| RuntimeWorkerRef::new("r", "replacement"));
    let worker = RuntimeWorkerRef::new("r", uuid::Uuid::now_v7().to_string());
    let mut registration = store
        .get_worker_registry("w", &RuntimeWorkerRef::new("r", "replacement"))
        .unwrap()
        .unwrap();
    registration.worker = worker.clone();
    store.upsert_worker_registry(&registration).unwrap();
    let reservation = store
        .reserve_backend_job("w", &request, RESOURCE_JOB_NOW)
        .unwrap();
    store
        .claim_backend_job_attempt_dispatch(
            "w",
            id,
            &reservation.attempt.attempt_id,
            RESOURCE_JOB_NOW,
        )
        .unwrap();
    store
        .bind_backend_job_attempt_worker(
            "w",
            id,
            &reservation.attempt.attempt_id,
            &worker,
            Some("run"),
            RESOURCE_JOB_NOW,
        )
        .unwrap();
    let mut acceptance = store
        .accept_backend_job_result(
            "w",
            &worker,
            &BackendJobResultSubmission {
                job_id: id.into(),
                attempt_id: reservation.attempt.attempt_id.clone(),
                input_digest: request.input_digest().unwrap(),
                result: serde_json::json!({"valid":true}),
            },
            RESOURCE_JOB_NOW,
        )
        .unwrap();
    assert_eq!(acceptance.job.state, BackendJobState::Finalizing);
    acceptance.attempt = release_notice_execution(store, &acceptance);
    acceptance.job = store
        .finalize_backend_job("w", id, RESOURCE_JOB_NOW)
        .unwrap();
    let source = JobNotificationSource {
        job_id: id.into(),
        attempt_id: acceptance.attempt.attempt_id.clone(),
        delivery_id: crate::backend_job::delivery_id(id, &acceptance.attempt.attempt_id),
    };
    (acceptance, source)
}

fn job_notice_evidence(
    store: &SqliteWorkspaceStore,
    source: &JobNotificationSource,
) -> (String, String, bool, Option<String>) {
    store.with_conn(|conn|Ok(conn.query_row("SELECT disposition,reason,EXISTS(SELECT 1 FROM notification_acknowledgements WHERE workspace_id='w' AND delivery_id=?1),(SELECT code FROM notification_failures WHERE workspace_id='w' AND delivery_id=?1 ORDER BY sequence DESC LIMIT 1) FROM notification_decisions WHERE workspace_id='w' AND delivery_id=?1",[&source.delivery_id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)))?)).unwrap()
}

#[tokio::test]
async fn job_notification_routing_common_policy_distinguishes_suppression_failures_and_acceptance()
{
    let (_directory, store) = tracking_store_fixture().await;
    for (name, target, facts, disposition, reason, failure) in [
        (
            "normal",
            true,
            JobNotificationFacts::Result("result notice".into()),
            "deliver",
            "result",
            None,
        ),
        (
            "no-target",
            false,
            JobNotificationFacts::Result("unused".into()),
            "suppress",
            "no_recipient",
            None,
        ),
        (
            "no-target-lookup-failure",
            false,
            JobNotificationFacts::Failed(NotificationFailureCode::SourceLookupFailed),
            "suppress",
            "no_recipient",
            Some("source_lookup_failed"),
        ),
        (
            "clean",
            true,
            JobNotificationFacts::NoFindings,
            "suppress",
            "no_findings",
            None,
        ),
        (
            "stale",
            true,
            JobNotificationFacts::StaleContent,
            "suppress",
            "stale_content",
            None,
        ),
        (
            "invalid",
            true,
            JobNotificationFacts::Failed(NotificationFailureCode::InvalidResult),
            "defer",
            "source_unavailable",
            Some("invalid_result"),
        ),
        (
            "oversize",
            true,
            JobNotificationFacts::Result(
                "x".repeat(crate::backend_job::MAX_JOB_DELIVERY_BYTES + 1),
            ),
            "defer",
            "source_unavailable",
            Some("content_too_large"),
        ),
        (
            "render",
            true,
            JobNotificationFacts::Result(String::new()),
            "defer",
            "source_unavailable",
            Some("rendering_failed"),
        ),
    ] {
        let (acceptance, source) = job_notice_fixture(&store, name, target);
        assert_eq!(
            store.route_job_notification("w", &source, &facts).unwrap(),
            disposition == "deliver"
        );
        let diagnostics = store
            .notification_diagnostics(
                "w",
                &server_api::NotificationDiagnosticsQuery {
                    job_id: Some(name.into()),
                    ..Default::default()
                },
            )
            .unwrap();
        let item = &diagnostics.items[0];
        assert_eq!(item.disposition.as_deref(), Some(disposition));
        assert_eq!(item.reason.as_deref(), Some(reason));
        assert_eq!(item.job_id.as_deref(), Some(name));
        assert!(diagnostics.source_checks[0].captured);
        assert_eq!(diagnostics.source_checks[0].origin_present, Some(true));
        assert!(!item.model_processing_confirmed);
        if disposition == "deliver" {
            assert_eq!(
                item.stage,
                server_api::NotificationDiagnosticStage::RequestPersisted
            );
            assert_eq!(item.target_worker_id.as_deref(), Some("replacement"));
        } else {
            assert!(!item.retry_candidate);
            assert_eq!(
                item.stage,
                if disposition == "suppress" {
                    server_api::NotificationDiagnosticStage::Suppressed
                } else {
                    server_api::NotificationDiagnosticStage::Deferred
                }
            );
        }
        assert_eq!(
            job_notice_evidence(&store, &source),
            (
                disposition.into(),
                reason.into(),
                false,
                failure.map(String::from)
            )
        );
        assert_eq!(
            store.get_backend_job("w", name).unwrap().unwrap().result,
            acceptance.job.result
        );
        assert_eq!(
            store.get_backend_job("w", name).unwrap().unwrap().state,
            BackendJobState::Completed
        );
        if disposition != "deliver" {
            assert!(
                store
                    .job_notification_request("w", &source.delivery_id)
                    .unwrap()
                    .is_none()
            );
            assert!(
                !store
                    .route_job_notification(
                        "w",
                        &source,
                        &JobNotificationFacts::Result("new rendering".into())
                    )
                    .unwrap()
            );
        }
    }
    assert_eq!(
        store
            .list_pending_job_notifications("w", 100)
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn job_notification_preparation_failures_remain_pending_and_append_only() {
    let (_directory, store) = tracking_store_fixture().await;
    for target in [true, false] {
        let (_, source) = job_notice_fixture(
            &store,
            if target { "retry" } else { "retry-no-target" },
            target,
        );
        for _ in 0..2 {
            assert!(
                !store
                    .route_job_notification(
                        "w",
                        &source,
                        &JobNotificationFacts::Failed(NotificationFailureCode::SourceLookupFailed)
                    )
                    .unwrap()
            );
        }
        if !target {
            assert_eq!(
                job_notice_evidence(&store, &source),
                (
                    "suppress".into(),
                    "no_recipient".into(),
                    false,
                    Some("source_lookup_failed".into())
                )
            );
            assert!(
                !store
                    .list_pending_job_notifications("w", 100)
                    .unwrap()
                    .iter()
                    .any(|s| s.delivery_id == source.delivery_id)
            );
            continue;
        }
        store.with_conn(|conn| {
            let sequence: i64 = conn.query_row("SELECT sequence FROM notification_sources WHERE input_event_id=?1", [&source.delivery_id], |r| r.get(0))?;
            assert_eq!(conn.query_row("SELECT COUNT(*) FROM notification_source_preparation_failures WHERE source_sequence=?1 AND code='source_lookup_failed'", [sequence], |r| r.get::<_, i64>(0))?, 2);
            assert_eq!(conn.query_row("SELECT COUNT(*) FROM notification_decisions WHERE source_sequence=?1", [sequence], |r| r.get::<_, i64>(0))?, 0);
            assert!(conn.execute("UPDATE notification_source_preparation_failures SET code='invalid_result' WHERE source_sequence=?1", [sequence]).is_err());
            assert!(conn.execute("DELETE FROM notification_source_preparation_failures WHERE source_sequence=?1", [sequence]).is_err());
            assert!(conn.execute("INSERT INTO notification_source_preparation_failures(source_sequence,code) VALUES(-1,'source_lookup_failed')", []).is_err());
            Ok(())
        }).unwrap();
        assert!(
            store
                .list_pending_job_notifications("w", 100)
                .unwrap()
                .iter()
                .any(|s| s.delivery_id == source.delivery_id)
        );
        assert_eq!(
            store
                .route_job_notification(
                    "w",
                    &source,
                    &JobNotificationFacts::Result("recovered body".into())
                )
                .unwrap(),
            target
        );
        let pinned = store
            .job_notification_request("w", &source.delivery_id)
            .unwrap();
        // Later failed reads cannot overwrite the pinned decision/body/recipient
        // or fabricate a new pre-decision observation after routing has finished.
        assert_eq!(
            store
                .route_job_notification(
                    "w",
                    &source,
                    &JobNotificationFacts::Failed(NotificationFailureCode::SourceLookupFailed)
                )
                .unwrap(),
            target
        );
        assert_eq!(
            store
                .job_notification_request("w", &source.delivery_id)
                .unwrap(),
            pinned
        );
        store.with_conn(|conn| {
            assert_eq!(conn.query_row("SELECT COUNT(*) FROM notification_source_preparation_failures f JOIN notification_sources s ON s.sequence=f.source_sequence WHERE s.input_event_id=?1", [&source.delivery_id], |r| r.get::<_, i64>(0))?, 2);
            Ok(())
        }).unwrap();
    }
}

#[tokio::test]
async fn job_notification_fair_offers_survive_reopen_and_bound_preparation_and_ack_retries() {
    let (directory, mut store) = tracking_store_fixture().await;
    let mut failing = Vec::new();
    for i in 0..25 {
        let (_, source) = job_notice_fixture(&store, &format!("failing-{i}"), true);
        assert!(
            !store
                .route_job_notification(
                    "w",
                    &source,
                    &JobNotificationFacts::Failed(NotificationFailureCode::SourceLookupFailed),
                )
                .unwrap()
        );
        failing.push(source);
    }
    let (_, healthy) = job_notice_fixture(&store, "later-healthy", true);
    let (_, retry) = job_notice_fixture(&store, "later-pinned-retry", true);
    let target = TicketWorkerNotificationTarget {
        worker: RuntimeWorkerRef::new("r", "replacement"),
        authentication_binding_id: "tracking-binding".into(),
    };
    assert!(
        store
            .route_job_notification(
                "w",
                &retry,
                &JobNotificationFacts::Result("original pinned bytes".into()),
            )
            .unwrap()
    );
    assert_eq!(
        store
            .authorize_job_notification("w", &retry.delivery_id, &target)
            .unwrap(),
        None
    );
    let retry_key = NotificationDeliveryKey::WorkerNotification {
        delivery_id: retry.delivery_id.clone(),
    };
    store
        .record_notification_delivery_failure(
            "w",
            &retry_key,
            NotificationFailureCode::AcceptanceUnknown,
        )
        .unwrap();
    let pinned = store
        .job_notification_request("w", &retry.delivery_id)
        .unwrap();
    // Start with an already-offered pinned retry, not only a never-offered result.
    // All sources share the same offer clock; 25 failure observations are not ticks.
    assert_eq!(
        store
            .list_pending_job_notifications("w", 100)
            .unwrap()
            .len(),
        27
    );
    let snapshot = |store: &SqliteWorkspaceStore, table: &str| {
        store
            .with_conn(|conn| Ok(stored_fixture_rows(conn, table)))
            .unwrap()
    };
    let original_sources = snapshot(&store, "notification_sources");
    let original_decisions = snapshot(&store, "notification_decisions");
    let original_preparation_failures =
        snapshot(&store, "notification_source_preparation_failures");
    let original_delivery_failures = snapshot(&store, "notification_failures");
    let original_jobs = snapshot(&store, "backend_jobs");
    let mut failure_offers = vec![0; failing.len()];
    let mut healthy_round = None;
    let mut retry_rounds = Vec::new();

    for round in 1..=4 {
        // Reopen before every production-sized round, including the first retry.
        let saved_offers = snapshot(&store, "notification_source_offers");
        drop(store);
        store = SqliteWorkspaceStore::open_for_test(directory.path().join("workspace.db")).unwrap();
        assert_eq!(snapshot(&store, "notification_source_offers"), saved_offers);
        let pending = store.list_pending_job_notifications("w", 20).unwrap();
        assert_eq!(pending.len(), 20);
        if round == 1 {
            assert!(pending.iter().all(|s| s.job_id.starts_with("failing-")));
        }
        for source in pending {
            if let Some(index) = failing
                .iter()
                .position(|s| s.delivery_id == source.delivery_id)
            {
                failure_offers[index] += 1;
                assert!(
                    !store
                        .route_job_notification(
                            "w",
                            &source,
                            &JobNotificationFacts::Failed(
                                NotificationFailureCode::SourceLookupFailed
                            ),
                        )
                        .unwrap()
                );
            } else if source.delivery_id == healthy.delivery_id {
                assert!(healthy_round.replace(round).is_none());
                assert!(
                    store
                        .route_job_notification(
                            "w",
                            &source,
                            &JobNotificationFacts::Result("healthy body".into()),
                        )
                        .unwrap()
                );
                assert_eq!(
                    store
                        .authorize_job_notification("w", &source.delivery_id, &target)
                        .unwrap(),
                    None
                );
                store
                    .ack_job_notification("w", &source.delivery_id, &target.worker)
                    .unwrap();
            } else {
                assert_eq!(source.delivery_id, retry.delivery_id);
                retry_rounds.push(round);
                // Neither scheduling nor a new rendering may replace the request.
                assert!(
                    store
                        .route_job_notification(
                            "w",
                            &source,
                            &JobNotificationFacts::Result("must not replace pinned bytes".into()),
                        )
                        .unwrap()
                );
                assert_eq!(
                    store
                        .job_notification_request("w", &source.delivery_id)
                        .unwrap(),
                    pinned
                );
                if retry_rounds.len() == 1 {
                    store
                        .record_notification_delivery_failure(
                            "w",
                            &retry_key,
                            NotificationFailureCode::AcceptanceUnknown,
                        )
                        .unwrap();
                } else {
                    store
                        .ack_job_notification("w", &source.delivery_id, &target.worker)
                        .unwrap();
                }
            }
        }
        if round == 2 {
            assert!(failure_offers.iter().all(|count| *count >= 1));
            assert_eq!(healthy_round, Some(2));
            assert_eq!(retry_rounds, vec![2]);
        }
    }
    // With 26 sources still pending after the healthy ACK, even the last source
    // in an offer-time tie returns within ceil(26 / 20) = 2 further rounds.
    assert_eq!(
        retry_rounds,
        vec![2, 4],
        "a pinned retry must not starve behind undecided sources"
    );
    assert!(job_notice_evidence(&store, &healthy).2);
    assert!(job_notice_evidence(&store, &retry).2);
    assert_eq!(snapshot(&store, "notification_sources"), original_sources);
    assert_eq!(snapshot(&store, "backend_jobs"), original_jobs);
    let decisions = snapshot(&store, "notification_decisions");
    assert!(original_decisions.iter().all(|row| decisions.contains(row)));
    let preparation_failures = snapshot(&store, "notification_source_preparation_failures");
    assert!(preparation_failures.starts_with(&original_preparation_failures));
    assert_eq!(
        preparation_failures.len(),
        25 + failure_offers.iter().sum::<usize>()
    );
    assert!(snapshot(&store, "notification_failures").starts_with(&original_delivery_failures));
    assert_eq!(
        store
            .job_notification_request("w", &retry.delivery_id)
            .unwrap(),
        pinned
    );
    assert!(
        store
            .list_pending_job_notifications("w", 20)
            .unwrap()
            .iter()
            .all(|s| s.job_id.starts_with("failing-"))
    );
    store.with_conn(|conn| {
        assert!(conn.execute("INSERT INTO notification_source_offers VALUES(-1,1)", []).is_err());
        assert!(conn.execute("UPDATE notification_source_offers SET last_offered=0", []).is_err());
        assert_eq!(conn.query_row("SELECT COUNT(*) FROM notification_sources s JOIN notification_decisions d ON d.source_sequence=s.sequence WHERE s.role='backend_job'", [], |r| r.get::<_, i64>(0))?, 2);
        assert_eq!(conn.query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |r| r.get::<_, i64>(0))?, 0);
        Ok(())
    }).unwrap();
}

#[tokio::test]
async fn job_notification_result_commit_reopen_parallel_recovery_and_fixed_target_receipt() {
    let (directory, store) = tracking_store_fixture().await;
    let (accepted, source) = job_notice_fixture(&store, "commit-gap", true);
    // No delivery reservation or routing callback has run. The result transaction
    // alone leaves one recoverable source, including after reopening SQLite.
    assert!(
        store
            .job_notification_request("w", &source.delivery_id)
            .unwrap()
            .is_none()
    );
    let submission = BackendJobResultSubmission {
        job_id: source.job_id.clone(),
        attempt_id: source.attempt_id.clone(),
        input_digest: accepted.attempt.input_digest.clone(),
        result: accepted.job.result.clone().unwrap(),
    };
    assert!(
        store
            .accept_backend_job_result(
                "w",
                accepted.attempt.worker.as_ref().unwrap(),
                &submission,
                RESOURCE_JOB_NOW
            )
            .unwrap()
            .replayed
    );
    assert!(
        store
            .accept_backend_job_result(
                "other",
                accepted.attempt.worker.as_ref().unwrap(),
                &submission,
                RESOURCE_JOB_NOW
            )
            .is_err()
    );
    let mut stale = submission.clone();
    stale.attempt_id = "old-attempt".into();
    assert!(
        store
            .accept_backend_job_result(
                "w",
                accepted.attempt.worker.as_ref().unwrap(),
                &stale,
                RESOURCE_JOB_NOW
            )
            .is_err()
    );
    drop(store);
    let path = directory.path().join("workspace.db");
    let store = SqliteWorkspaceStore::open_for_test(&path).unwrap();
    assert_eq!(
        store
            .list_pending_job_notifications("w", 100)
            .unwrap()
            .len(),
        1
    );
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
    let threads = (0..2)
        .map(|i| {
            let path = path.clone();
            let source = source.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                let store = SqliteWorkspaceStore::open_for_test(path).unwrap();
                barrier.wait();
                store
                    .route_job_notification(
                        "w",
                        &source,
                        &JobNotificationFacts::Result(format!("immutable rendering {i}")),
                    )
                    .unwrap();
                store
                    .job_notification_request("w", &source.delivery_id)
                    .unwrap()
                    .unwrap()
            })
        })
        .collect::<Vec<_>>();
    let results = threads
        .into_iter()
        .map(|thread| thread.join().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(results[0], results[1]);
    assert!(
        store
            .route_job_notification("w", &source, &JobNotificationFacts::StaleContent)
            .unwrap()
    );
    assert_eq!(
        store
            .job_notification_request("w", &source.delivery_id)
            .unwrap()
            .unwrap(),
        results[0]
    );
    let target = TicketWorkerNotificationTarget {
        worker: RuntimeWorkerRef::new("r", "replacement"),
        authentication_binding_id: "tracking-binding".into(),
    };
    assert_eq!(
        store
            .authorize_job_notification("w", &source.delivery_id, &target)
            .unwrap(),
        None
    );
    let mut replacement = target.clone();
    replacement.worker.worker_id = "another-worker".into();
    assert!(
        store
            .authorize_job_notification("w", &source.delivery_id, &replacement)
            .unwrap()
            .is_some()
    );
    replacement = target.clone();
    replacement.authentication_binding_id = "replacement-binding".into();
    assert!(
        store
            .authorize_job_notification("w", &source.delivery_id, &replacement)
            .unwrap()
            .is_some()
    );
    store
        .record_notification_delivery_failure(
            "w",
            &NotificationDeliveryKey::WorkerNotification {
                delivery_id: source.delivery_id.clone(),
            },
            NotificationFailureCode::AcceptanceUnknown,
        )
        .unwrap();
    assert!(!job_notice_evidence(&store, &source).2);
    assert_eq!(
        store
            .job_notification_request("w", &source.delivery_id)
            .unwrap()
            .unwrap(),
        results[0]
    );
    store.with_conn(|conn| {conn.execute("UPDATE workspace_runtime_bindings SET revoked_at=?1 WHERE workspace_id='w' AND runtime_id='r'",[RESOURCE_JOB_NOW])?;Ok(())}).unwrap();
    assert_eq!(
        store
            .authorize_job_notification("w", &source.delivery_id, &target)
            .unwrap(),
        Some(NotificationFailureCode::BindingRevoked)
    );
    // A receipt about the already authorized send remains valid after revocation.
    store
        .ack_job_notification("w", &source.delivery_id, &target.worker)
        .unwrap();
    store
        .ack_job_notification("w", &source.delivery_id, &target.worker)
        .unwrap();
    assert!(job_notice_evidence(&store, &source).2);
    assert!(
        store
            .list_pending_job_notifications("w", 100)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store
            .get_backend_job("w", &source.job_id)
            .unwrap()
            .unwrap()
            .current_attempt,
        1
    );
    store
        .with_conn(|conn| {
            assert_eq!(
                conn.query_row(
                    "SELECT COUNT(*) FROM notification_sources WHERE role='backend_job'",
                    [],
                    |r| r.get::<_, i64>(0)
                )?,
                1
            );
            assert_eq!(
                conn.query_row("SELECT COUNT(*) FROM notification_requests", [], |r| r
                    .get::<_, i64>(0))?,
                1
            );
            assert_eq!(
                conn.query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |r| r
                    .get::<_, i64>(
                    0
                ))?,
                0
            );
            Ok(())
        })
        .unwrap();
}

#[tokio::test]
async fn job_notification_current_result_replay_and_delivery_need_no_legacy_tables() {
    let (_directory, store) = tracking_store_fixture().await;
    store
        .with_conn(|conn| {
            // Explicitly remove the retired representation even if a fixture still
            // installs the historical prefix. Current processing must never query it.
            conn.execute_batch(
                "DROP TABLE IF EXISTS notification_job_legacy_receipts;
            DROP TABLE IF EXISTS backend_job_deliveries;",
            )?;
            notification_routing::jobs::verify(conn)?;
            Ok(())
        })
        .unwrap();
    let (accepted, source) = job_notice_fixture(&store, "current-only", true);
    let (_, no_target) = job_notice_fixture(&store, "current-only-no-target", false);
    let saved = store
        .job_notification_source("w", &source.job_id, &source.attempt_id)
        .unwrap();
    assert_eq!(saved.delivery_id, source.delivery_id);
    assert_eq!(
        store
            .list_pending_job_notifications("w", 100)
            .unwrap()
            .len(),
        2
    );
    let submission = BackendJobResultSubmission {
        job_id: source.job_id.clone(),
        attempt_id: source.attempt_id.clone(),
        input_digest: accepted.attempt.input_digest.clone(),
        result: accepted.job.result.clone().unwrap(),
    };
    assert!(
        store
            .accept_backend_job_result(
                "w",
                accepted.attempt.worker.as_ref().unwrap(),
                &submission,
                RESOURCE_JOB_NOW,
            )
            .unwrap()
            .replayed
    );
    let mut wrong_identity = source.clone();
    wrong_identity.delivery_id = "old-nonderived-delivery".into();
    assert!(
        store
            .route_job_notification(
                "w",
                &wrong_identity,
                &JobNotificationFacts::Result("wrong identity".into()),
            )
            .is_err()
    );
    assert!(
        !store
            .route_job_notification("w", &no_target, &JobNotificationFacts::NoFindings)
            .unwrap()
    );
    assert!(
        !store
            .route_job_notification(
                "w",
                &source,
                &JobNotificationFacts::Failed(NotificationFailureCode::SourceLookupFailed),
            )
            .unwrap()
    );
    assert!(
        store
            .route_job_notification(
                "w",
                &source,
                &JobNotificationFacts::Result("current pinned bytes".into()),
            )
            .unwrap()
    );
    let pinned = store
        .job_notification_request("w", &source.delivery_id)
        .unwrap();
    let target = TicketWorkerNotificationTarget {
        worker: RuntimeWorkerRef::new("r", "replacement"),
        authentication_binding_id: "tracking-binding".into(),
    };
    assert_eq!(
        pinned,
        Some(("current pinned bytes".into(), target.worker.clone()))
    );
    assert_eq!(
        store
            .authorize_job_notification("w", &source.delivery_id, &target)
            .unwrap(),
        None
    );
    store
        .record_notification_delivery_failure(
            "w",
            &NotificationDeliveryKey::WorkerNotification {
                delivery_id: source.delivery_id.clone(),
            },
            NotificationFailureCode::AcceptanceUnknown,
        )
        .unwrap();
    assert!(
        store
            .route_job_notification("w", &source, &JobNotificationFacts::StaleContent)
            .unwrap()
    );
    assert_eq!(
        store
            .job_notification_request("w", &source.delivery_id)
            .unwrap(),
        pinned
    );
    let pending = store.list_pending_job_notifications("w", 100).unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].delivery_id, source.delivery_id);
    for _ in 0..2 {
        store
            .ack_job_notification("w", &source.delivery_id, &target.worker)
            .unwrap();
    }
    assert!(
        !store
            .route_job_notification(
                "w",
                &source,
                &JobNotificationFacts::Result("must not resend".into()),
            )
            .unwrap()
    );
    assert!(
        store
            .list_pending_job_notifications("w", 100)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store
            .job_notification_request("w", &source.delivery_id)
            .unwrap(),
        pinned
    );
    assert!(job_notice_evidence(&store, &source).2);
    store.with_conn(|conn| {
        assert_eq!(conn.query_row("SELECT COUNT(*) FROM notification_sources WHERE role='backend_job'", [], |r| r.get::<_, i64>(0))?, 2);
        assert_eq!(conn.query_row("SELECT COUNT(*) FROM notification_requests", [], |r| r.get::<_, i64>(0))?, 1);
        assert_eq!(conn.query_row("SELECT COUNT(*) FROM notification_acknowledgements", [], |r| r.get::<_, i64>(0))?, 1);
        assert_eq!(conn.query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |r| r.get::<_, i64>(0))?, 0);
        assert_eq!(conn.query_row("SELECT COUNT(*) FROM sqlite_schema WHERE name IN ('backend_job_deliveries','notification_job_legacy_receipts')", [], |r| r.get::<_, i64>(0))?, 0);
        Ok(())
    }).unwrap();
}

fn job_notice_legacy_seed(
    conn: &Connection,
    name: &str,
    state: Option<&str>,
    category: Option<&str>,
    target: bool,
) -> String {
    let mut request = resource_job_request(name, name, name);
    request.purpose = "legacy_notice".into();
    request.grants = Default::default();
    request.notification_target =
        target.then(|| RuntimeWorkerRef::new("old-runtime", "old-worker"));
    let attempt = attempt_id(name, 1);
    let id = crate::backend_job::delivery_id(name, &attempt);
    conn.execute("INSERT INTO backend_jobs(workspace_id,job_id,purpose,input_digest,input_ref,request_json,intent_fingerprint,state,current_attempt,result_json,result_digest,created_at,updated_at,completed_at) VALUES('w',?1,'legacy_notice',?2,'test://input',?3,'fingerprint','completed',1,'{}','digest',?4,?4,?4)",params![name,request.input_digest().unwrap(),serde_json::to_string(&request).unwrap(),RESOURCE_JOB_NOW]).unwrap();
    conn.execute("INSERT INTO backend_job_attempts(workspace_id,job_id,attempt_id,attempt,input_digest,state,deadline_at,result_json,result_digest,created_at,updated_at,completed_at) VALUES('w',?1,?2,1,?3,'completed',?4,'{}','digest',?4,?4,?4)",params![name,attempt,request.input_digest().unwrap(),RESOURCE_JOB_NOW]).unwrap();
    if let Some(state) = state {
        conn.execute("INSERT INTO backend_job_deliveries(workspace_id,delivery_id,job_id,attempt_id,target_runtime_id,target_worker_id,state,failure_category,created_at,updated_at,delivered_at) VALUES('w',?1,?2,?3,'old-runtime','old-worker',?4,?5,?6,?6,CASE WHEN ?4='completed' THEN ?6 ELSE NULL END)",params![id,name,attempt,state,category,RESOURCE_JOB_NOW]).unwrap();
    }
    id
}


#[tokio::test]
async fn job_notification_source_is_atomic_with_finalization_and_schema_guards_are_verified() {
    let (directory, store) = tracking_store_fixture().await;
    let mut request = resource_job_request("atomic-source", "atomic-source", "atomic-source");
    request.purpose = "notification_test".into();
    request.grants = Default::default();
    let worker = RuntimeWorkerRef::new("r", uuid::Uuid::now_v7().to_string());
    let mut registration = store
        .get_worker_registry("w", &RuntimeWorkerRef::new("r", "replacement"))
        .unwrap()
        .unwrap();
    registration.worker = worker.clone();
    store.upsert_worker_registry(&registration).unwrap();
    let reservation = store
        .reserve_backend_job("w", &request, RESOURCE_JOB_NOW)
        .unwrap();
    store
        .claim_backend_job_attempt_dispatch(
            "w",
            &request.job_id,
            &reservation.attempt.attempt_id,
            RESOURCE_JOB_NOW,
        )
        .unwrap();
    store
        .bind_backend_job_attempt_worker(
            "w",
            &request.job_id,
            &reservation.attempt.attempt_id,
            &worker,
            Some("run"),
            RESOURCE_JOB_NOW,
        )
        .unwrap();
    let submission = BackendJobResultSubmission {
        job_id: request.job_id.clone(),
        attempt_id: reservation.attempt.attempt_id.clone(),
        input_digest: request.input_digest().unwrap(),
        result: serde_json::json!({"saved":true}),
    };
    store.with_conn(|conn| {conn.execute_batch("CREATE TRIGGER reject_job_source BEFORE INSERT ON notification_sources WHEN NEW.role='backend_job' BEGIN SELECT RAISE(ABORT,'injected source commit failure'); END;")?;Ok(())}).unwrap();
    let accepted = store
        .accept_backend_job_result("w", &worker, &submission, RESOURCE_JOB_NOW)
        .unwrap();
    assert_eq!(accepted.job.state, BackendJobState::Finalizing);
    assert!(
        store
            .list_pending_job_notifications("w", 100)
            .unwrap()
            .is_empty()
    );
    release_notice_execution(&store, &accepted);
    assert!(
        store
            .finalize_backend_job("w", &request.job_id, RESOURCE_JOB_NOW)
            .is_err()
    );
    let retained = store
        .get_backend_job("w", &request.job_id)
        .unwrap()
        .unwrap();
    assert_eq!(retained.state, BackendJobState::Finalizing);
    assert_eq!(retained.result, accepted.job.result);
    assert!(
        store
            .list_pending_job_notifications("w", 100)
            .unwrap()
            .is_empty()
    );
    store
        .with_conn(|conn| {
            conn.execute_batch("DROP TRIGGER reject_job_source")?;
            Ok(())
        })
        .unwrap();
    store
        .finalize_backend_job("w", &request.job_id, RESOURCE_JOB_NOW)
        .unwrap();
    assert_eq!(
        store
            .list_pending_job_notifications("w", 100)
            .unwrap()
            .len(),
        1
    );
    store
        .with_conn(|conn| {
            conn.execute_batch("DROP TRIGGER notification_job_targets_no_update")?;
            Ok(())
        })
        .unwrap();
    store
        .with_conn(|conn| {
            let error = notification_routing::jobs::verify(conn).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("notification_job_targets_no_update"),
                "{error}"
            );
            Ok(())
        })
        .unwrap();
    drop(store);
    // Exact current schema validation can reject before the component validator.
    assert!(SqliteWorkspaceStore::open_for_test(directory.path().join("workspace.db")).is_err());
}
