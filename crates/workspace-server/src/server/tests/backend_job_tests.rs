//! Server Job/Runtime integration; the execution backend is fixture-owned.
//! Persistent Job state and production dispatch/reconciliation/Host admission remain real.
use super::*;

#[tokio::test]
async fn backend_job_storage_lock_exhausts_budget_then_same_owner_probes_and_saves_result() {
    let temp = tempfile::tempdir().unwrap();
    let config = test_server_config(temp.path());
    let store = Arc::new(SqliteWorkspaceStore::open_api_fixture(&config.database_path).unwrap());
    seed_test_registered_workspace(store.as_ref(), &config)
        .await
        .unwrap();
    let execution = Arc::new(DeterministicExecutionBackend::default());
    let preparation = WorkspaceDatabasePreparation::PreparedFixture(
        crate::store::FixtureCatalog::new(&config.database_path).unwrap(),
    );
    let api = WorkspaceApi::new_with_database_preparation(
        config,
        store.clone(),
        execution.clone(),
        BackendResourceBroker::default(),
        HostExecutors::default(),
        None,
        preparation,
    )
    .await
    .unwrap();
    let request = recovery_request("storage-recovered");
    let reservation = api.dispatch_backend_job(&request).unwrap();
    let worker = reservation.attempt.worker.clone().unwrap();
    store
        .with_conn(|conn| {
            conn.busy_timeout(std::time::Duration::ZERO)?;
            Ok(())
        })
        .unwrap();
    let mut blocker = rusqlite::Connection::open(&api.config.database_path).unwrap();
    let lock = blocker
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    let submission = BackendJobResultSubmission {
        job_id: request.job_id.clone(),
        attempt_id: reservation.attempt.attempt_id.clone(),
        input_digest: reservation.attempt.input_digest.clone(),
        result: serde_json::json!({"saved":true}),
    };
    assert!(api.accept_backend_job_result(&worker, &submission).is_err());
    // Observe the actual owner transition after its finite settlement window;
    // busy callbacks on another connection or unrelated writers are not evidence.
    tokio::time::timeout(
        std::time::Duration::from_secs(30),
        api.backend_job_recovery.storage_probe_started.notified(),
    )
    .await
    .expect("accepted owner never entered storage probe after finite budget");
    assert_eq!(
        api.store
            .get_backend_job(api.workspace_id(), &request.job_id)
            .unwrap()
            .unwrap()
            .state,
        BackendJobState::Pending
    );
    lock.rollback().unwrap();
    let completed = wait_for_attempt(
        &api,
        &request.job_id,
        &reservation.attempt.attempt_id,
        |attempt| attempt.state == BackendJobAttemptState::Completed,
    )
    .await;
    assert_eq!(completed.result, Some(submission.result));
    assert_eq!(completed.attempt, 1);
    let probes: i64 = api.config_store.with_conn(|conn| {
        conn.query_row("SELECT successful_writes FROM backend_job_recovery_probes WHERE workspace_id=?1 AND job_id=?2 AND attempt_id=?3",
            rusqlite::params![api.workspace_id(), request.job_id, reservation.attempt.attempt_id], |row| row.get(0)).map_err(Error::from)
    }).unwrap();
    assert!(
        probes > 0,
        "only an actual exact-owner probe commit may refill the settlement budget"
    );
    assert_eq!(
        execution.take_inputs().len(),
        1,
        "result persistence recovery did not rerun the model"
    );
    api.stop_backend_job_recovery().await;
}

fn recovery_request(id: &str) -> BackendJobRequest {
    BackendJobRequest {
        job_id: id.into(),
        purpose: "receipt_recovery_contract".into(),
        input_ref: format!("test://saved/{id}"),
        input: serde_json::json!({"body":"frozen"}),
        instruction: "Return the bounded structured result".into(),
        profile: "builtin:backend-job".into(),
        grants: Default::default(),
        serialization_key: None,
        source_worker: None,
        notification_target: None,
        limits: crate::backend_job::BackendJobLimits {
            timeout_seconds: 30,
            ..Default::default()
        },
    }
}

async fn wait_for_attempt(
    api: &WorkspaceApi,
    job: &str,
    attempt: &str,
    condition: impl Fn(&BackendJobAttemptRecord) -> bool,
) -> BackendJobAttemptRecord {
    tokio::time::timeout(std::time::Duration::from_secs(15), async {
        loop {
            let current = api
                .store
                .get_backend_job_attempt(api.workspace_id(), job, attempt)
                .unwrap()
                .unwrap();
            if condition(&current) {
                return current;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|error| {
        panic!(
            "same accepted attempt did not reach its expected durable state: {error}; current={:?}; recovery_owners={:?}",
            api.store
                .get_backend_job_attempt(api.workspace_id(), job, attempt),
            api.backend_job_recovery.recovery_owner_ids()
        )
    })
}

#[tokio::test]
async fn backend_job_lost_allocation_response_binds_original_receipt_without_host_admission() {
    let temp = tempfile::tempdir().unwrap();
    let (api, execution) = test_api_with_recording_backend(temp.path()).await;
    let request = recovery_request("lost-allocation-response");
    let now = Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true);
    let reserved = api
        .store
        .reserve_backend_job(api.workspace_id(), &request, &now)
        .unwrap();
    let (claimed, acquired) = api
        .store
        .claim_backend_job_attempt_dispatch(
            api.workspace_id(),
            &request.job_id,
            &reserved.attempt.attempt_id,
            &now,
        )
        .unwrap();
    assert!(acquired);
    // Fault boundary: the real Host/Runtime creation committed, but its caller
    // never saved the binding or acquired the initial producer's Host admission.
    let spawn = api
        .backend_job_spawn_request(&claimed.job, &claimed.attempt)
        .unwrap();
    let created = api
        .spawn_workspace_worker(EMBEDDED_WORKER_RUNTIME_ID, spawn)
        .unwrap();
    let original = created.worker.unwrap().worker;
    assert!(execution.take_inputs().is_empty());
    // Fault injection: live configuration/registry Profile resolution is no
    // longer available. Accepted allocation evidence must not depend on it.
    api.config_store
        .with_conn_mut(|conn| {
            conn.execute(
                "DELETE FROM workspace_config_trees WHERE workspace_id=?1",
                [api.workspace_id()],
            )?;
            Ok(())
        })
        .unwrap();
    assert!(api.resolve_backend_job_profile(&request).is_err());
    api.own_backend_job_recovery(&claimed.attempt);
    let recovered = wait_for_attempt(
        &api,
        &request.job_id,
        &claimed.attempt.attempt_id,
        |attempt| attempt.state == BackendJobAttemptState::Dispatched,
    )
    .await;
    assert_eq!(recovered.worker, Some(original.clone()));
    assert_eq!(recovered.attempt, 1);
    let owner = crate::backend_job_host_effects::JobHostOwner::try_from(&recovered).unwrap();
    assert!(
        api.backend_job_recovery.effects(&owner).is_err(),
        "a creation receipt must not synthesize a historical Host drain owner"
    );
    let replay = api.dispatch_backend_job(&request).unwrap();
    assert!(replay.replayed);
    assert_eq!(replay.attempt.worker, Some(original));
    assert!(
        execution.take_inputs().is_empty(),
        "restored receipt evidence cannot authorize a new non-idempotent Submit"
    );
    api.stop_backend_job_recovery().await;
}

#[tokio::test]
async fn backend_job_executing_cleanup_restart_fences_original_writers_at_each_cut() {
    for cut in [
        "claimed",
        "fenced",
        "removed",
        "missing-resource",
        "wrong-resource",
    ] {
        let temp = tempfile::tempdir().unwrap();
        let (api, execution) = test_api_with_recording_backend(temp.path()).await;
        let request = recovery_request(&format!("executing-cleanup-{cut}"));
        let dispatched = api.dispatch_backend_job(&request).unwrap();
        let worker = dispatched.attempt.worker.clone().unwrap();
        assert_eq!(execution.take_inputs().len(), 1);
        seed_worker_session_for_cleanup(temp.path(), &worker);
        // Quiesce only fixture recovery tasks. The substituted execution boundary
        // and real Host admission resource remain; this is not a process-exit test.
        api.stop_backend_job_recovery().await;
        let current = api
            .store
            .finish_backend_job_attempt(
                api.workspace_id(),
                &request.job_id,
                &dispatched.attempt.attempt_id,
                BackendJobAttemptState::Failed,
                "fixture_failure",
                "retained original failure",
                &Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true),
            )
            .unwrap();
        let history = api
            .store
            .list_backend_job_attempts(api.workspace_id(), &request.job_id)
            .unwrap();
        let (claimed, acquired) = api
            .store
            .claim_backend_job_worker_cleanup_owned(
                api.workspace_id(),
                &history,
                &current,
                &Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true),
            )
            .unwrap();
        assert!(acquired);
        assert!(
            api.require_backend_job_attempt_effects_ended(&claimed)
                .is_err()
        );
        assert!(
            api.config_store
                .recover_worker_removal_execution(api.workspace_id(), &worker)
                .unwrap()
                .is_none()
        );
        // A claimed marker cannot fabricate a missing canonical child.
        assert!(
            WorkerRemovalService::new(&api)
                .execute_target_removal_on_host_checked(
                    api.runtime.as_ref(),
                    &worker,
                    "must not replace missing child",
                    None,
                    Some(&Mutex::new(Some((
                        "missing-operation".into(),
                        "missing-fingerprint".into()
                    )))),
                    None,
                    false,
                )
                .await
                .is_err()
        );
        if matches!(cut, "missing-resource" | "wrong-resource") {
            let mut path = api.config.database_path.as_os_str().to_owned();
            path.push(".job-host-admission");
            let path = std::path::PathBuf::from(path);
            if cut == "missing-resource" {
                std::fs::remove_dir_all(&path).unwrap();
            } else {
                let file = std::fs::read_dir(&path)
                    .unwrap()
                    .next()
                    .unwrap()
                    .unwrap()
                    .path();
                let mut owner = serde_json::to_value(
                    crate::backend_job_host_effects::JobHostOwner::try_from(&claimed).unwrap(),
                )
                .unwrap();
                owner["runtime_run_id"] = "successor-run".into();
                std::fs::write(file, serde_json::to_vec(&owner).unwrap()).unwrap();
            }
            let mut restarted = api.clone();
            restarted.backend_job_recovery = Arc::default();
            let error = restarted
                .run_backend_job_cleanup(claimed.clone())
                .await
                .unwrap_err();
            let Error::BackendJobFailure {
                primary,
                failure_cause,
                recording,
            } = &error
            else {
                panic!("{cut}: missing operation/recording separation: {error:?}");
            };
            assert!(
                primary.to_string().contains("Original Job Host admission"),
                "{cut}: {primary}"
            );
            assert!(recording.is_empty(), "{cut}: {recording:?}");
            assert!(
                failure_cause.is_some(),
                "cleanup preflight cause must be retained"
            );
            assert!(
                api.require_backend_job_attempt_effects_ended(&claimed)
                    .is_err()
            );
            assert!(
                api.config_store
                    .recover_worker_removal_execution(api.workspace_id(), &worker)
                    .unwrap()
                    .is_none()
            );
            assert!(execution.take_inputs().is_empty());
            if cut == "missing-resource" {
                assert!(!path.exists());
            }
            continue;
        }
        let original = if cut != "claimed" {
            let drain = crate::backend_job_host_effects::JobHostEffects::fence_retained(
                &api.config.database_path,
                &claimed,
            )
            .unwrap();
            api.runtime
                .stop_worker(
                    &worker,
                    WorkerLifecycleRequest {
                        stop_intent: None,
                        reason: Some("fixture exact execution termination".into()),
                    },
                )
                .unwrap();
            api.fence_backend_job_effects(&claimed, &drain)
                .await
                .unwrap();
            assert!(
                api.require_backend_job_attempt_effects_ended(&claimed)
                    .is_ok()
            );
            if cut == "removed" {
                let response = WorkerRemovalService::new(&api)
                    .execute_target_removal_on_host(
                        api.runtime.as_ref(),
                        &worker,
                        &format!("Terminal Backend Job attempt {}", claimed.attempt_id),
                        None,
                    )
                    .await
                    .unwrap();
                assert_eq!(response.status, StatusCode::OK.as_u16());
            }
            api.config_store
                .recover_worker_removal_execution(api.workspace_id(), &worker)
                .unwrap()
        } else {
            None
        };
        let mut restarted = api.clone();
        restarted.backend_job_recovery = Arc::default();
        let owner = crate::backend_job_host_effects::JobHostOwner::try_from(&claimed).unwrap();
        assert!(restarted.backend_job_recovery.effects(&owner).is_err());
        restarted.recover_backend_job_worker_cleanups().unwrap();
        let cleaned = wait_for_backend_job_worker_cleanup(
            &restarted,
            &request.job_id,
            &claimed.attempt_id,
            BackendJobWorkerCleanupState::Completed,
        )
        .await;
        assert_eq!(
            cleaned.failure_category.as_deref(),
            Some("fixture_failure"),
            "{cut}"
        );
        assert_eq!(
            cleaned.failure_detail.as_deref(),
            Some("retained original failure")
        );
        assert_eq!(cleaned.worker, claimed.worker);
        assert_eq!(cleaned.runtime_run_id, claimed.runtime_run_id);
        assert_eq!(cleaned.input_digest, claimed.input_digest);
        restarted
            .require_backend_job_attempt_effects_ended(&cleaned)
            .unwrap();
        let retained = api
            .config_store
            .recover_worker_removal_execution(api.workspace_id(), &worker)
            .unwrap()
            .unwrap();
        assert_eq!(
            retained.plan.state,
            crate::retention::WorkerRemovalPlanState::Succeeded
        );
        if let Some(original) = original {
            assert_eq!(retained.plan.operation_id, original.plan.operation_id);
            assert_eq!(
                retained.plan.input_fingerprint,
                original.plan.input_fingerprint
            );
        }
        assert_eq!(
            api.store
                .list_backend_job_attempts(api.workspace_id(), &request.job_id)
                .unwrap()
                .len(),
            1
        );
        assert!(execution.take_inputs().is_empty());
        assert!(api.runtime.worker(&worker).is_err());
        restarted.stop_backend_job_recovery().await;
    }
}

#[tokio::test]
async fn job_cleanup_policy_staleness_retains_the_first_child_across_retry_and_new_owner() {
    use crate::retention::{WorkerRemovalPlanRequest, WorkerRetentionPolicyUpdate};
    let temp = tempfile::tempdir().unwrap();
    let (api, execution) = test_api_with_recording_backend(temp.path()).await;
    let request = recovery_request("stale-cleanup-child");
    let dispatched = api.dispatch_backend_job(&request).unwrap();
    let worker = dispatched.attempt.worker.clone().unwrap();
    execution.take_inputs();
    seed_worker_session_for_cleanup(temp.path(), &worker);
    api.stop_backend_job_recovery().await;
    let failed = api
        .store
        .finish_backend_job_attempt(
            api.workspace_id(),
            &request.job_id,
            &dispatched.attempt.attempt_id,
            BackendJobAttemptState::Failed,
            "fixture_failure",
            "retained original failure",
            &Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true),
        )
        .unwrap();
    let drain = crate::backend_job_host_effects::JobHostEffects::fence_retained(
        &api.config.database_path,
        &failed,
    )
    .unwrap();
    api.runtime
        .stop_worker(
            &worker,
            WorkerLifecycleRequest {
                stop_intent: None,
                reason: Some("fixture original scope join".into()),
            },
        )
        .unwrap();
    api.fence_backend_job_effects(&failed, &drain)
        .await
        .unwrap();
    let reason = format!("Terminal Backend Job attempt {}", failed.attempt_id);
    let plan = api
        .config_store
        .plan_job_cleanup_worker_removal(
            &WorkerRemovalPlanRequest {
                workspace_id: api.workspace_id().into(),
                worker: worker.clone(),
                reason: reason.clone(),
                journal_erasure: None,
            },
            &api.runtime.worker_retention_inventory(&worker).unwrap(),
        )
        .unwrap();
    api.config_store
        .prepare_worker_removal_execution(
            api.workspace_id(),
            &plan.plan_id,
            &plan.input_fingerprint,
        )
        .unwrap();
    // Seed an uncertain canonical child, not a successful provider response.
    api.config_store
        .fail_worker_removal(
            api.workspace_id(),
            &plan.operation_id,
            &plan.input_fingerprint,
            "fixture_runtime_outcome_unconfirmed",
        )
        .unwrap();
    let policy = api
        .config_store
        .worker_retention_policy(api.workspace_id())
        .unwrap()
        .unwrap();
    api.config_store
        .update_worker_retention_policy(
            api.workspace_id(),
            &policy.policy_digest,
            &WorkerRetentionPolicyUpdate {
                policy_id: "changed-after-uncertain-job-child".into(),
                session_disposition: policy.session_disposition,
                metadata_disposition: policy.metadata_disposition,
                archive_retention: policy.archive_retention,
                diagnostics_disposition: policy.diagnostics_disposition,
                diagnostics_retention_seconds: policy.diagnostics_retention_seconds,
            },
        )
        .unwrap();
    let child = Mutex::new(None);
    let service = WorkerRemovalService::new(&api);
    let response = service
        .execute_target_removal_on_host_checked(
            api.runtime.as_ref(),
            &worker,
            &reason,
            None,
            Some(&child),
            None,
            false,
        )
        .await
        .unwrap();
    assert_ne!(response.status, StatusCode::OK.as_u16());
    assert_eq!(
        *child.lock().unwrap(),
        Some((plan.operation_id.clone(), plan.input_fingerprint.clone()))
    );
    assert!(
        service
            .execute_target_removal_on_host_checked(
                api.runtime.as_ref(),
                &worker,
                &reason,
                None,
                Some(&child),
                None,
                false,
            )
            .await
            .is_err()
    );
    // A fresh recovery owner's empty memory still cannot treat filtered Stale as
    // proof that no canonical child was ever created.
    let cold = Mutex::new(None);
    let response = service
        .execute_target_removal_on_host_checked(
            api.runtime.as_ref(),
            &worker,
            &reason,
            None,
            Some(&cold),
            None,
            false,
        )
        .await
        .unwrap();
    assert_ne!(response.status, StatusCode::OK.as_u16());
    assert!(cold.lock().unwrap().is_none());
    api.config_store.with_conn(|connection| {
        let count: i64 = connection.query_row("SELECT COUNT(*) FROM worker_removal_operations WHERE workspace_id=?1 AND runtime_id=?2 AND worker_id=?3", rusqlite::params![api.workspace_id(), worker.runtime_id, worker.worker_id], |row| row.get(0))?;
        assert_eq!(count, 1);
        Ok(())
    }).unwrap();
    assert!(api.runtime.worker(&worker).is_ok());
    assert!(execution.take_inputs().is_empty());
    assert_eq!(
        api.store
            .get_backend_job(api.workspace_id(), &request.job_id)
            .unwrap()
            .unwrap()
            .failure_category
            .as_deref(),
        Some("fixture_failure")
    );
}

#[tokio::test]
async fn cancelled_cleanup_waiter_keeps_its_actual_writer_exclusive_across_recovery_owners() {
    let temp = tempfile::tempdir().unwrap();
    let (api, execution) = test_api_with_recording_backend(temp.path()).await;
    let request = recovery_request("cancelled-cleanup-writer");
    let dispatched = api.dispatch_backend_job(&request).unwrap();
    let worker = dispatched.attempt.worker.clone().unwrap();
    assert_eq!(execution.take_inputs().len(), 1);
    seed_worker_session_for_cleanup(temp.path(), &worker);
    api.stop_backend_job_recovery().await;
    let failed = api
        .store
        .finish_backend_job_attempt(
            api.workspace_id(),
            &request.job_id,
            &dispatched.attempt.attempt_id,
            BackendJobAttemptState::Failed,
            "fixture_failure",
            "retain original failure",
            &Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true),
        )
        .unwrap();
    let mut original = api.clone();
    original.backend_job_recovery = Arc::default();
    let hold = Arc::new(tokio::sync::Semaphore::new(0));
    *original
        .backend_job_recovery
        .cleanup_after_claim
        .lock()
        .unwrap() = Some(hold.clone());
    let original_api = original.clone();
    let expected = failed.clone();
    let waiter = tokio::spawn(async move { original_api.run_backend_job_cleanup(expected).await });
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        original
            .backend_job_recovery
            .cleanup_claimed_writer
            .notified(),
    )
    .await
    .unwrap();
    waiter.abort();
    assert!(waiter.await.unwrap_err().is_cancelled());
    // The real cleanup-lane closure is still gated after claim. Its exclusive
    // resource must survive the cancelled async response waiter independently.
    let mut directory = api.config.database_path.as_os_str().to_owned();
    directory.push(".job-host-admission");
    let path = std::fs::read_dir(std::path::PathBuf::from(directory))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let competing_writer = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap();
    assert!(
        competing_writer.try_lock().is_err(),
        "actual predecessor cleanup lost its writer lease"
    );
    let mut recovered = api.clone();
    recovered.backend_job_recovery = Arc::default();
    recovered.recover_backend_job_worker_cleanups().unwrap();
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        recovered
            .backend_job_recovery
            .cleanup_before_writer_fence
            .notified(),
    )
    .await
    .unwrap();
    let pending = api
        .store
        .get_backend_job_attempt(api.workspace_id(), &request.job_id, &failed.attempt_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        pending.worker_cleanup_state,
        Some(BackendJobWorkerCleanupState::Executing)
    );
    assert!(
        api.require_backend_job_attempt_effects_ended(&pending)
            .is_err()
    );
    assert!(
        api.config_store
            .recover_worker_removal_execution(api.workspace_id(), &worker)
            .unwrap()
            .is_none()
    );
    hold.add_permits(1);
    let cleaned = wait_for_backend_job_worker_cleanup(
        &recovered,
        &request.job_id,
        &failed.attempt_id,
        BackendJobWorkerCleanupState::Completed,
    )
    .await;
    assert_eq!(cleaned.worker, failed.worker);
    assert_eq!(cleaned.runtime_run_id, failed.runtime_run_id);
    assert_eq!(cleaned.failure_category, failed.failure_category);
    recovered
        .require_backend_job_attempt_effects_ended(&cleaned)
        .unwrap();
    api.config_store.with_conn(|connection| {
        let count: i64 = connection.query_row("SELECT COUNT(*) FROM worker_removal_operations WHERE workspace_id=?1 AND runtime_id=?2 AND worker_id=?3", rusqlite::params![api.workspace_id(), worker.runtime_id, worker.worker_id], |row| row.get(0))?;
        assert_eq!(count, 1, "both admitted cleanup callers must converge on one canonical child");
        Ok(())
    }).unwrap();
    assert!(execution.take_inputs().is_empty());
    assert!(api.runtime.worker(&worker).is_err());
    recovered.stop_backend_job_recovery().await;
}

#[tokio::test]
async fn backend_job_lost_input_ack_uses_exact_receipt_without_second_submit() {
    let temp = tempfile::tempdir().unwrap();
    let (api, execution) = test_api_with_recording_backend(temp.path()).await;
    execution.lose_input_ack.store(true, Ordering::Release);
    let request = recovery_request("lost-ack");
    let reservation = api.dispatch_backend_job(&request).unwrap();
    assert_eq!(
        reservation.attempt.state,
        BackendJobAttemptState::Dispatched
    );
    let worker = reservation.attempt.worker.clone().unwrap();
    assert_eq!(execution.take_inputs().len(), 1);
    api.recover_backend_jobs().unwrap();
    let accepted = api
        .accept_backend_job_result(
            &worker,
            &BackendJobResultSubmission {
                job_id: request.job_id.clone(),
                attempt_id: reservation.attempt.attempt_id.clone(),
                input_digest: reservation.attempt.input_digest.clone(),
                result: serde_json::json!({"saved":true}),
            },
        )
        .unwrap();
    assert_eq!(accepted.attempt.attempt, 1);
    assert_eq!(accepted.job.state, BackendJobState::Finalizing);
    assert!(execution.take_inputs().is_empty());
    api.stop_backend_job_recovery().await;
}

#[tokio::test]
async fn backend_job_definitive_input_rejection_is_not_receipt_ambiguity() {
    let temp = tempfile::tempdir().unwrap();
    let (api, execution) = test_api_with_recording_backend(temp.path()).await;
    execution
        .reject_input_definitively
        .store(true, Ordering::Release);
    let request = recovery_request("rejected-input");
    assert!(api.dispatch_backend_job(&request).is_err());
    let attempt = api
        .store
        .get_backend_job_attempt(
            api.workspace_id(),
            &request.job_id,
            &crate::backend_job::attempt_id(&request.job_id, 1),
        )
        .unwrap()
        .unwrap();
    assert_eq!(attempt.state, BackendJobAttemptState::Failed);
    assert_eq!(attempt.failure_category.as_deref(), Some("input_rejected"));
    assert!(execution.receipts.lock().unwrap().is_empty());
    assert_eq!(execution.take_inputs().len(), 1);
    api.stop_backend_job_recovery().await;
}

#[tokio::test]
async fn backend_job_cancelled_callback_keeps_actual_host_db_effect_owned_until_drain() {
    let temp = tempfile::tempdir().unwrap();
    let (api, _execution) = test_api_with_recording_backend(temp.path()).await;
    let request = recovery_request("host-drain");
    let reservation = api.dispatch_backend_job(&request).unwrap();
    let owner =
        crate::backend_job_host_effects::JobHostOwner::try_from(&reservation.attempt).unwrap();
    let effects = api.backend_job_recovery.effects(&owner).unwrap();
    let worker = reservation.attempt.worker.clone().unwrap();
    let (entered, started) = tokio::sync::oneshot::channel();
    let (release, permit) = std::sync::mpsc::channel();
    let gate = Arc::new(Mutex::new(Some((entered, permit))));
    let executor = api.store.db_executor();
    let router = Router::new()
        .route(
            "/callback",
            get(move || {
                let executor = executor.clone();
                let gate = gate.lock().unwrap().take().unwrap();
                async move {
                    let result: Result<()> = executor
                        .run(move || {
                            let _ = gate.0.send(());
                            gate.1
                                .recv_timeout(std::time::Duration::from_secs(10))
                                .unwrap();
                            Ok(())
                        })
                        .await;
                    result
                        .map(|_| StatusCode::NO_CONTENT)
                        .map_err(ApiError::from)
                }
            }),
        )
        .layer(middleware::from_fn_with_state(
            api.clone(),
            backend_job_recovery::admit_host_request,
        ));
    let mut callback = Request::builder()
        .uri("/callback")
        .body(Body::empty())
        .unwrap();
    // Authentication is the substituted outer boundary in this test. The real
    // Job Host middleware consumes only the verified extension, not hint headers.
    callback
        .extensions_mut()
        .insert(crate::worker_source::VerifiedRuntimeRequestSource {
            runtime_id: worker.runtime_id.clone(),
            worker_id: Some(worker.worker_id.clone()),
            authentication_binding_id: "fixture-verified-binding".into(),
            token_id_hash: None,
        });
    let waiter = tokio::spawn(async move { router.oneshot(callback).await });
    tokio::time::timeout(std::time::Duration::from_secs(5), started)
        .await
        .unwrap()
        .unwrap();
    waiter.abort();
    assert!(waiter.await.unwrap_err().is_cancelled());
    api.accept_backend_job_result(
        &worker,
        &BackendJobResultSubmission {
            job_id: request.job_id.clone(),
            attempt_id: reservation.attempt.attempt_id.clone(),
            input_digest: reservation.attempt.input_digest.clone(),
            result: serde_json::json!({"saved":true}),
        },
    )
    .unwrap();
    // The fake execution boundary is independently stopped; the accepted Host/DB
    // closure is real and still blocked despite its cancelled async waiter.
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if effects.admit(&owner).is_err() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let pending = api
        .store
        .get_backend_job_attempt(
            api.workspace_id(),
            &request.job_id,
            &reservation.attempt.attempt_id,
        )
        .unwrap()
        .unwrap();
    assert_ne!(
        pending.worker_cleanup_state,
        Some(BackendJobWorkerCleanupState::Completed)
    );
    assert!(
        api.require_backend_job_attempt_effects_ended(&pending)
            .is_err()
    );
    assert!(api.runtime.worker(&worker).is_ok());
    release.send(()).unwrap();
    api.stop_backend_job_recovery().await;
    let drained = api
        .store
        .get_backend_job_attempt(
            api.workspace_id(),
            &request.job_id,
            &reservation.attempt.attempt_id,
        )
        .unwrap()
        .unwrap();
    assert!(
        api.require_backend_job_attempt_effects_ended(&drained)
            .is_ok()
    );
}

#[tokio::test]
async fn backend_job_runner_uses_registered_embedded_worker_and_structured_result_authority() {
    let temp = tempfile::tempdir().unwrap();
    let (api, execution) = test_api_with_recording_backend(temp.path()).await;
    let request = BackendJobRequest {
        job_id: "runner-check-1".to_string(),
        purpose: "runner_contract_check".to_string(),
        input_ref: "test://runner/input/1".to_string(),
        input: serde_json::json!({"value": "immutable"}),
        instruction: "Return a structured check result.".to_string(),
        profile: "builtin:backend-job".to_string(),
        grants: Default::default(),
        serialization_key: None,
        source_worker: None,
        notification_target: None,
        limits: crate::backend_job::BackendJobLimits::default(),
    };

    let stale_reservation = api
        .store
        .reserve_backend_job(
            TEST_WORKSPACE_ID,
            &request,
            &Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true),
        )
        .unwrap();
    let dispatched = api
        .dispatch_backend_job_reservation(stale_reservation.clone())
        .unwrap();
    let concurrent_replay = api
        .dispatch_backend_job_reservation(stale_reservation)
        .unwrap();
    assert!(concurrent_replay.replayed);
    assert_eq!(
        execution.take_inputs().len(),
        1,
        "a stale concurrent dispatch replay must not submit the attempt twice"
    );
    assert_eq!(dispatched.attempt.state, BackendJobAttemptState::Dispatched);
    assert!(
        dispatched.attempt.runtime_run_id.is_some(),
        "accepted Job input must be fenced to durable Runtime run evidence"
    );
    let worker = dispatched.attempt.worker.clone().expect("bound Job Worker");
    assert_eq!(worker.runtime_id, EMBEDDED_WORKER_RUNTIME_ID);
    assert!(
        api.store
            .get_worker_registry(TEST_WORKSPACE_ID, &worker)
            .unwrap()
            .is_some(),
        "Job dispatch must use the ordinary Workspace Worker registry"
    );
    assert_eq!(
        api.store
            .worker_registry_projection(TEST_WORKSPACE_ID, &worker)
            .unwrap()
            .unwrap()
            .job,
        Some(crate::backend_job::BackendJobWorkerBinding {
            job_id: request.job_id.clone(),
            attempt_id: dispatched.attempt.attempt_id.clone(),
            purpose: request.purpose.clone(),
        })
    );
    let input_error = send_runtime_worker_input(
        State(api.clone()),
        AxumPath((worker.runtime_id.clone(), worker.worker_id.clone())),
        Json(server_api::RuntimeWorkerInputRequest {
            submission_request_id: None,
            kind: Some("user".to_string()),
            content: "attempt to rerun immutable Job input".to_string(),
            segments: None,
        }),
    )
    .await
    .unwrap_err();
    assert_eq!(
        input_error.into_response().status(),
        StatusCode::BAD_REQUEST
    );
    assert!(
        execution.take_inputs().is_empty(),
        "Job-owned Workers must reject interactive reruns"
    );
    let replay = api.dispatch_backend_job(&request).unwrap();
    assert!(replay.replayed);
    assert_eq!(replay.attempt.worker, Some(worker.clone()));

    let accepted = api
        .accept_backend_job_result(
            &worker,
            &BackendJobResultSubmission {
                job_id: request.job_id.clone(),
                attempt_id: dispatched.attempt.attempt_id,
                input_digest: request.input_digest().unwrap(),
                result: serde_json::json!({"valid": true}),
            },
        )
        .unwrap();
    assert_eq!(accepted.job.state, BackendJobState::Finalizing);
}

#[tokio::test]
async fn terminal_backend_job_cleanup_removes_only_bound_worker_and_retains_result_delivery() {
    let temp = tempfile::tempdir().unwrap();
    let (api, execution) = test_api_with_recording_backend(temp.path()).await;
    let notification_target = spawn_ticket_check_source(&api, "job-cleanup-target");
    let request = BackendJobRequest {
        job_id: "runner-cleanup-success-1".to_string(),
        purpose: "cleanup_contract_check".to_string(),
        input_ref: "test://runner/cleanup/1".to_string(),
        input: serde_json::json!({"value": "immutable"}),
        instruction: "Return a structured check result.".to_string(),
        profile: "builtin:backend-job".to_string(),
        grants: Default::default(),
        serialization_key: None,
        source_worker: Some(notification_target.clone()),
        notification_target: Some(notification_target.clone()),
        limits: crate::backend_job::BackendJobLimits::default(),
    };
    let dispatched = api.dispatch_backend_job(&request).unwrap();
    execution.take_inputs();
    execution.reject_inputs("notification unavailable");
    let worker = dispatched.attempt.worker.clone().unwrap();
    seed_worker_session_for_cleanup(temp.path(), &worker);
    let mut subscriber = api.worker_projection.subscribe_ordered(10).unwrap();
    let _ = subscriber.take_snapshot();
    let submission = BackendJobResultSubmission {
        job_id: request.job_id.clone(),
        attempt_id: dispatched.attempt.attempt_id.clone(),
        input_digest: request.input_digest().unwrap(),
        result: serde_json::json!({"valid": true}),
    };

    let accepted = api.accept_backend_job_result(&worker, &submission).unwrap();
    assert_eq!(accepted.job.state, BackendJobState::Finalizing);
    let cleaned = wait_for_backend_job_worker_cleanup(
        &api,
        &request.job_id,
        &dispatched.attempt.attempt_id,
        BackendJobWorkerCleanupState::Completed,
    )
    .await;
    assert_eq!(cleaned.result, Some(serde_json::json!({"valid": true})));
    assert!(matches!(
        api.runtime.worker(&worker),
        Err(RuntimeRegistryError::UnknownWorker { .. })
    ));
    assert!(
        !temp
            .path()
            .join(".test-embedded-runtime-store/workers")
            .join(&worker.worker_id)
            .exists(),
        "Runtime Worker and Session storage must be removed"
    );
    assert!(
        api.store
            .get_worker_registry(TEST_WORKSPACE_ID, &worker)
            .unwrap()
            .is_none(),
        "canonical removal must delete the Backend catalog projection"
    );
    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        loop {
            let event = subscriber.recv().await.expect("projection event");
            if event.changes.iter().any(|change| {
                matches!(change, crate::store::WorkerCatalogChange::Removed(removed) if removed == &worker)
            }) {
                return;
            }
        }
    })
    .await
    .expect("Backend Job cleanup must publish canonical Worker removal");
    assert!(
        api.runtime.worker(&notification_target).is_ok(),
        "origin/notification Workers are not cleanup targets"
    );
    assert!(
        api.store
            .get_worker_registry(TEST_WORKSPACE_ID, &notification_target)
            .unwrap()
            .is_some()
    );
    let replay = api.accept_backend_job_result(&worker, &submission).unwrap();
    assert!(
        replay.replayed,
        "duplicate result remains idempotent after cleanup"
    );
    let delivery_id =
        crate::backend_job::delivery_id(&request.job_id, &dispatched.attempt.attempt_id);
    // The cleanup row and removal event precede finalization and delivery.
    // Even a replay can return while the job is still Finalizing. Join the
    // attempt owner first; its return alone is not evidence of delivery.
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while api
            .backend_job_recovery
            .cleanup_owner_ids()
            .contains(&dispatched.attempt.attempt_id)
        {
            api.backend_job_recovery
                .pause(std::time::Duration::from_millis(10))
                .await;
        }
    })
    .await
    .expect("cleanup owner must finish the notification attempt");
    let evidence = job_notification_evidence(&api, &delivery_id);
    assert_eq!(evidence.0, "deliver");
    assert!(!evidence.2);
    assert_eq!(evidence.3.as_deref(), Some("acceptance_unknown"));
    assert!(
        api.store
            .job_notification_request(TEST_WORKSPACE_ID, &delivery_id)
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn backend_job_cleanup_commit_failure_retries_old_attempt_without_touching_new_worker() {
    let temp = tempfile::tempdir().unwrap();
    let (api, _execution) = test_api_with_recording_backend(temp.path()).await;
    let request = BackendJobRequest {
        job_id: "runner-cleanup-retry-1".to_string(),
        purpose: "cleanup_retry_contract_check".to_string(),
        input_ref: "test://runner/cleanup-retry/1".to_string(),
        input: serde_json::json!({"value": "immutable"}),
        instruction: "Return a structured check result.".to_string(),
        profile: "builtin:backend-job".to_string(),
        grants: Default::default(),
        serialization_key: None,
        source_worker: None,
        notification_target: None,
        limits: crate::backend_job::BackendJobLimits::default(),
    };
    let first = api.dispatch_backend_job(&request).unwrap();
    let first_worker = first.attempt.worker.clone().unwrap();
    seed_worker_session_for_cleanup(temp.path(), &first_worker);
    // Fail the canonical catalog commit after Runtime retention, without changing
    // Worker/policy authority and thereby invalidating the original removal child.
    api.config_store
        .with_conn(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER fail_job_cleanup_catalog_commit
                 BEFORE INSERT ON worker_registry_projection_removals
                 BEGIN SELECT RAISE(ABORT, 'injected cleanup catalog failure'); END;",
            )?;
            Ok(())
        })
        .unwrap();
    api.finish_backend_job_attempt(
        &request.job_id,
        &first.attempt.attempt_id,
        BackendJobAttemptState::Failed,
        "model_failure",
        "model rejected the request",
    )
    .unwrap();
    let blocked = wait_for_backend_job_worker_cleanup(
        &api,
        &request.job_id,
        &first.attempt.attempt_id,
        BackendJobWorkerCleanupState::Failed,
    )
    .await;
    assert_eq!(blocked.failure_category.as_deref(), Some("model_failure"));
    assert_eq!(
        blocked.worker_cleanup_failure_category.as_deref(),
        Some("backend_job_cleanup_removal_failed")
    );
    assert!(
        blocked
            .worker_cleanup_failure_detail
            .as_deref()
            .unwrap()
            .contains("injected cleanup catalog failure"),
        "cleanup must retain the original catalog cause, not a flattened HTTP rejection: {blocked:?}"
    );
    let blocked_removal = api
        .config_store
        .recover_worker_removal_execution(TEST_WORKSPACE_ID, &first_worker)
        .unwrap()
        .unwrap();
    assert_eq!(
        blocked_removal.prior_failure_category.as_deref(),
        Some("metadata_commit_failed")
    );
    let first_removal_children = || {
        api.config_store
            .with_conn(|conn| {
                let mut statement = conn.prepare(
                    "SELECT operation_id, input_fingerprint FROM worker_removal_operations
                     WHERE workspace_id=?1 AND runtime_id=?2 AND worker_id=?3
                     ORDER BY operation_id",
                )?;
                let children = statement
                    .query_map(
                        rusqlite::params![
                            api.workspace_id(),
                            first_worker.runtime_id,
                            first_worker.worker_id
                        ],
                        |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                    )?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(children)
            })
            .unwrap()
    };
    let original_children = first_removal_children();
    assert_eq!(original_children.len(), 1);
    assert_eq!(blocked.worker, Some(first_worker.clone()));
    assert_eq!(blocked.runtime_run_id, first.attempt.runtime_run_id);

    let second = api.retry_backend_job(&request.job_id).unwrap();
    let second_worker = second.attempt.worker.clone().unwrap();
    seed_worker_session_for_cleanup(temp.path(), &second_worker);
    assert_ne!(first_worker, second_worker);
    assert!(api.runtime.worker(&second_worker).is_ok());
    // This is a permanent SQL constraint, not a transient-storage recovery test.
    // Wait for the failed owner's admission lease to leave before explicitly
    // sweeping; otherwise that request can coalesce with the still-ending owner.
    // Map absence here is only admission ordering, never execution/cleanup proof.
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while api
            .backend_job_recovery
            .cleanup_owner_ids()
            .contains(&first.attempt.attempt_id)
        {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("permanent-failure cleanup owner must return before explicit sweep");
    api.config_store
        .with_conn(|conn| {
            conn.execute_batch("DROP TRIGGER fail_job_cleanup_catalog_commit;")?;
            Ok(())
        })
        .unwrap();
    api.recover_backend_jobs().unwrap();
    let cleaned = wait_for_backend_job_worker_cleanup(
        &api,
        &request.job_id,
        &first.attempt.attempt_id,
        BackendJobWorkerCleanupState::Completed,
    )
    .await;
    assert_eq!(first_removal_children(), original_children);
    assert_eq!(cleaned.worker, blocked.worker);
    assert_eq!(cleaned.runtime_run_id, blocked.runtime_run_id);
    api.require_backend_job_attempt_effects_ended(&cleaned)
        .unwrap();
    assert!(api.runtime.worker(&first_worker).is_err());
    assert!(
        api.store
            .get_worker_registry(TEST_WORKSPACE_ID, &first_worker)
            .unwrap()
            .is_none()
    );
    api.recover_backend_jobs().unwrap();
    assert!(api.runtime.worker(&second_worker).is_ok());
    assert_eq!(first_removal_children(), original_children);

    api.accept_backend_job_result(
        &second_worker,
        &BackendJobResultSubmission {
            job_id: request.job_id.clone(),
            attempt_id: second.attempt.attempt_id.clone(),
            input_digest: request.input_digest().unwrap(),
            result: serde_json::json!({"retried": true}),
        },
    )
    .unwrap();
    wait_for_backend_job_worker_cleanup(
        &api,
        &request.job_id,
        &second.attempt.attempt_id,
        BackendJobWorkerCleanupState::Completed,
    )
    .await;
    assert_eq!(
        api.store
            .get_backend_job_attempt(
                TEST_WORKSPACE_ID,
                &request.job_id,
                &first.attempt.attempt_id,
            )
            .unwrap()
            .unwrap()
            .failure_detail
            .as_deref(),
        Some("model rejected the request")
    );
}

#[tokio::test]
async fn backend_job_restart_without_live_host_owner_keeps_cleanup_unconfirmed() {
    let temp = tempfile::tempdir().unwrap();
    let config = test_server_config(temp.path());
    let request = BackendJobRequest {
        job_id: "runner-cleanup-pre-marker-restart-1".to_string(),
        purpose: "cleanup_pre_marker_restart_contract_check".to_string(),
        input_ref: "test://runner/cleanup-pre-marker-restart/1".to_string(),
        input: serde_json::json!({"value": "immutable"}),
        instruction: "Return a structured check result.".to_string(),
        profile: "builtin:backend-job".to_string(),
        grants: Default::default(),
        serialization_key: None,
        source_worker: None,
        notification_target: None,
        limits: crate::backend_job::BackendJobLimits::default(),
    };
    let store =
        Arc::new(SqliteWorkspaceStore::open_for_test(config.database_path.clone()).unwrap());
    seed_test_registered_workspace(store.as_ref(), &config)
        .await
        .unwrap();
    let execution = Arc::new(DeterministicExecutionBackend::default());
    let embedded = EmbeddedWorkerRuntime::new_fs_store_with_execution_backend(
        TEST_WORKSPACE_ID,
        config.embedded_runtime_store_root.clone(),
        execution.clone(),
    )
    .unwrap();
    let binding = test_create_binding();
    let runtime = embedded.subscription_runtime();
    let runtime_worker_ref = worker_runtime::identity::WorkerRef::new(binding.worker_id);
    let detail = runtime
        .create_worker_scoped(
            &worker_runtime::RuntimeWorkspaceScope::new(TEST_WORKSPACE_ID, "embedded-backend"),
            worker_runtime::catalog::CreateWorkerRequest {
                plugin_execution: None,
                worker_id: binding.worker_id,
                create_fingerprint: binding.create_fingerprint,
                profile: ProfileSelector::Builtin(request.profile.clone()),
                display_name: Some("job:cleanup_pre_marker_restart_contract_check".to_string()),
                config_bundle: None,
                profile_source: worker_runtime::catalog::ProfileSourceArchiveSource::Embedded {
                    archive: crate::profile_settings::builtin_profile_source_archive(
                        &ProfileSelector::Builtin(request.profile.clone()),
                    )
                    .unwrap(),
                },
                initial_input: None,
                workdir_attachment_requests: Vec::new(),
                workdir_attachments: Vec::new(),
                worker_observation_enabled: false,
                worker_observation_grants: Vec::new(),
                workspace_api: Some(test_worker_workspace_api(EMBEDDED_WORKER_RUNTIME_ID)),
                memory_settings: None,
                feature_initialization: Default::default(),
                backend_job: None,
            },
        )
        .unwrap();
    let worker = RuntimeWorkerRef::new(EMBEDDED_WORKER_RUNTIME_ID, detail.worker_id.to_string());
    runtime
        .observe_worker_event(
            &runtime_worker_ref,
            protocol::Event::WorkerState {
                snapshot: protocol::WorkerStateSnapshot {
                    flow: protocol::WorkerFlowObservation::Unavailable,
                    state_sequence: 1,
                    last_command_id: 0,
                    last_finished_submission_request_id: None,
                    state: protocol::WorkerState::Busy(protocol::WorkerBusyState::Run(
                        protocol::WorkerRunState::Running,
                    )),
                },
            },
        )
        .unwrap();
    let now = Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true);
    let reservation = store
        .reserve_backend_job(TEST_WORKSPACE_ID, &request, &now)
        .unwrap();
    let (_, claimed) = store
        .claim_backend_job_attempt_dispatch(
            TEST_WORKSPACE_ID,
            &request.job_id,
            &reservation.attempt.attempt_id,
            &now,
        )
        .unwrap();
    assert!(claimed);
    let runtime_run_id = crate::backend_job::runtime_run_id(&reservation.attempt.attempt_id);
    store
        .upsert_worker_registry(&WorkerRegistryRecord {
            workspace_id: TEST_WORKSPACE_ID.to_string(),
            worker: worker.clone(),
            display_name: "job:cleanup_pre_marker_restart_contract_check".to_string(),
            profile: Some(request.profile.clone()),
            retention_state: "normal".to_string(),
            transcript_ref: None,
            session_ref: None,
            summary_ref: None,
            diagnostics_ref: None,
            created_at: now.clone(),
            updated_at: now.clone(),
        })
        .unwrap();
    store
        .bind_backend_job_attempt_worker(
            TEST_WORKSPACE_ID,
            &request.job_id,
            &reservation.attempt.attempt_id,
            &worker,
            Some(&runtime_run_id),
            &now,
        )
        .unwrap();
    seed_worker_session_for_cleanup(temp.path(), &worker);
    let before_restart = runtime.worker_detail(&runtime_worker_ref).unwrap();
    assert!(!before_restart.execution_reconstructed);
    assert!(before_restart.worker_state.is_some_and(|snapshot| {
        snapshot.last_command_id == 0
            && snapshot.last_finished_submission_request_id.is_none()
            && snapshot.state
                == protocol::WorkerState::Busy(protocol::WorkerBusyState::Run(
                    protocol::WorkerRunState::Running,
                ))
    }));
    store
        .accept_backend_job_result(
            TEST_WORKSPACE_ID,
            &worker,
            &BackendJobResultSubmission {
                job_id: request.job_id.clone(),
                attempt_id: reservation.attempt.attempt_id.clone(),
                input_digest: request.input_digest().unwrap(),
                result: serde_json::json!({"persisted": true}),
            },
            &now,
        )
        .unwrap();
    assert_eq!(
        store
            .get_backend_job_attempt(
                TEST_WORKSPACE_ID,
                &request.job_id,
                &reservation.attempt.attempt_id,
            )
            .unwrap()
            .unwrap()
            .worker_cleanup_state,
        Some(BackendJobWorkerCleanupState::Pending)
    );
    // This fixture deliberately bypasses producer Host admission. Missing the
    // original durable resource is not merely losing the live owner map.
    let mut admission_root = config.database_path.as_os_str().to_owned();
    admission_root.push(".job-host-admission");
    let admission_root = std::path::PathBuf::from(admission_root);
    assert!(!admission_root.exists());
    let attempt_id = reservation.attempt.attempt_id;
    drop(runtime);
    drop(embedded);
    drop(store);
    drop(execution);

    let restarted_store =
        SqliteWorkspaceStore::open_for_test(config.database_path.clone()).unwrap();
    let restarted_execution = Arc::new(DeterministicExecutionBackend::default());
    restarted_execution.accept_restores();
    let restarted = WorkspaceApi::new_with_execution_backend(
        config,
        Arc::new(restarted_store),
        restarted_execution.clone(),
    )
    .await
    .unwrap();
    let cleaned = wait_for_backend_job_worker_cleanup(
        &restarted,
        &request.job_id,
        &attempt_id,
        BackendJobWorkerCleanupState::Failed,
    )
    .await;
    assert_eq!(cleaned.result, Some(serde_json::json!({"persisted": true})));
    assert_eq!(cleaned.state, BackendJobAttemptState::Completed);
    assert_eq!(cleaned.worker.as_ref(), Some(&worker));
    assert_eq!(
        cleaned.runtime_run_id.as_deref(),
        Some(runtime_run_id.as_str())
    );
    assert_eq!(
        cleaned.worker_cleanup_failure_category.as_deref(),
        Some("backend_job_cleanup_host_admission_unconfirmed")
    );
    let cause = cleaned.worker_cleanup_failure_detail.as_deref().unwrap();
    assert!(cause.contains("Original Job Host admission resource unavailable"));
    assert!(cause.contains("termination remain unconfirmed"));
    assert!(cleaned.worker_cleanup_completed_at.is_none());
    assert!(cleaned.allocation_precluded_at.is_none());
    assert!(
        !admission_root.exists(),
        "recovery must not create Host evidence"
    );
    let saved = restarted
        .store
        .get_backend_job(TEST_WORKSPACE_ID, &request.job_id)
        .unwrap()
        .unwrap();
    assert_eq!(saved.state, BackendJobState::Finalizing);
    assert_eq!(saved.result, Some(serde_json::json!({"persisted": true})));
    assert_eq!(saved.request, request);
    assert_eq!(
        saved.input_disposition,
        crate::backend_job::JobInputDisposition::Available
    );
    assert!(
        !restarted
            .store
            .has_backend_job_execution_fence(TEST_WORKSPACE_ID, &cleaned)
            .unwrap()
    );
    restarted.config_store.with_conn(|connection| {
        let fences: i64 = connection.query_row("SELECT COUNT(*) FROM backend_job_execution_fences WHERE workspace_id=?1 AND job_id=?2 AND attempt_id=?3", rusqlite::params![TEST_WORKSPACE_ID, request.job_id, attempt_id], |row| row.get(0))?;
        assert_eq!(fences, 0, "preflight failure must not fabricate execution evidence");
        let removals: i64 = connection.query_row("SELECT COUNT(*) FROM worker_removal_operations WHERE workspace_id=?1 AND runtime_id=?2 AND worker_id=?3", rusqlite::params![TEST_WORKSPACE_ID, worker.runtime_id, worker.worker_id], |row| row.get(0))?;
        assert_eq!(removals, 0, "preflight failure must not call canonical removal");
        Ok(())
    }).unwrap();
    assert!(restarted_execution.stops.lock().unwrap().is_empty());
    assert!(restarted_execution.terminations.lock().unwrap().is_empty());
    assert!(restarted_execution.take_inputs().is_empty());
    assert!(
        restarted
            .require_backend_job_attempt_effects_ended(&cleaned)
            .is_err()
    );
    assert!(
        restarted.runtime.worker(&worker).is_ok(),
        "missing Host drain is not removal authority"
    );
    restarted.stop_backend_job_recovery().await;
}

#[tokio::test]
async fn backend_job_fast_result_is_accepted_after_prebound_tracked_run() {
    let temp = tempfile::tempdir().unwrap();
    let (api, execution) = test_api_with_recording_backend(temp.path()).await;
    let request = BackendJobRequest {
        job_id: "r".repeat(256),
        purpose: "fast_result_contract_check".to_string(),
        input_ref: "test://runner/fast-result/1".to_string(),
        input: serde_json::json!({"value": "immutable"}),
        instruction: "Return a structured check result.".to_string(),
        profile: "builtin:backend-job".to_string(),
        grants: Default::default(),
        serialization_key: None,
        source_worker: None,
        notification_target: None,
        limits: crate::backend_job::BackendJobLimits::default(),
    };
    let acceptance_observed = Arc::new(std::sync::Mutex::new(None));
    let hook_api = api.clone();
    let hook_request = request.clone();
    let hook_observed = acceptance_observed.clone();
    let hook_root = temp.path().to_path_buf();
    execution.before_input_returns(move |worker| {
        let source =
            RuntimeWorkerRef::new(EMBEDDED_WORKER_RUNTIME_ID, worker.worker_id.to_string());
        seed_worker_session_for_cleanup(&hook_root, &source);
        let accepted = hook_api
            .accept_backend_job_result(
                &source,
                &BackendJobResultSubmission {
                    job_id: hook_request.job_id.clone(),
                    attempt_id: crate::backend_job::attempt_id(&hook_request.job_id, 1),
                    input_digest: hook_request.input_digest().unwrap(),
                    result: serde_json::json!({"valid": true}),
                },
            )
            .is_ok();
        *hook_observed.lock().unwrap() = Some(accepted);
    });

    let dispatched = api.dispatch_backend_job(&request).unwrap();
    assert_eq!(*acceptance_observed.lock().unwrap(), Some(true));
    assert_eq!(dispatched.job.state, BackendJobState::Finalizing);
    let expected_run_id =
        crate::backend_job::runtime_run_id(&crate::backend_job::attempt_id(&request.job_id, 1));
    assert_eq!(
        dispatched.attempt.runtime_run_id.as_deref(),
        Some(expected_run_id.as_str())
    );
    let worker = dispatched.attempt.worker.clone().unwrap();
    wait_for_backend_job_worker_cleanup(
        &api,
        &request.job_id,
        &dispatched.attempt.attempt_id,
        BackendJobWorkerCleanupState::Completed,
    )
    .await;
    assert!(matches!(
        api.runtime.worker(&worker),
        Err(RuntimeRegistryError::UnknownWorker { .. })
    ));
}

#[tokio::test]
async fn backend_job_result_http_response_precedes_cleanup_until_tracked_run_finishes() {
    let temp = tempfile::tempdir().unwrap();
    let (mut api, execution) = test_api_with_recording_backend(temp.path()).await;
    let request = BackendJobRequest {
        job_id: "runner-result-response-fence-1".to_string(),
        purpose: "result_response_fence_check".to_string(),
        input_ref: "test://runner/result-response-fence/1".to_string(),
        input: serde_json::json!({"value": "immutable"}),
        instruction: "Return a structured check result.".to_string(),
        profile: "builtin:backend-job".to_string(),
        grants: Default::default(),
        serialization_key: None,
        source_worker: None,
        notification_target: None,
        limits: crate::backend_job::BackendJobLimits::default(),
    };
    // The default fixture acknowledges input with an already-finished id. A
    // later Busy event cannot retract that durable finish marker during lookup.
    execution
        .hold_submission_open
        .store(true, std::sync::atomic::Ordering::Release);
    let dispatched = api.dispatch_backend_job(&request).unwrap();
    let worker = dispatched.attempt.worker.clone().unwrap();
    let runtime_run_id = dispatched.attempt.runtime_run_id.clone().unwrap();
    seed_worker_session_for_cleanup(temp.path(), &worker);
    let observed = api.runtime.worker(&worker).unwrap();
    assert!(observed.last_finished_submission_request_id.is_none());
    assert!(observed.worker_state.is_some_and(|snapshot| snapshot.state
        == protocol::WorkerState::Busy(protocol::WorkerBusyState::Run(
            protocol::WorkerRunState::Running,
        ))));

    assert!(
        api.runtime
            .worker(&worker)
            .unwrap()
            .worker_state
            .is_some_and(|snapshot| snapshot.state
                == protocol::WorkerState::Busy(protocol::WorkerBusyState::Run(
                    protocol::WorkerRunState::Running
                )))
    );

    use job::receipt::{ResultIdentity, ResultReceipt, SubmitResult};
    // Sign every call, including lookups after the authority has gone away.
    let signer =
        worker_runtime::auth::RuntimeIdentityMaterial::generate(&worker.runtime_id).unwrap();
    configure_runtime_request_auth(&mut api, &signer, &worker.runtime_id);
    let app = build_router(api.clone());
    let uri = format!("/api/w/{TEST_WORKSPACE_ID}/workers/self/backend-job-result");
    let send = |method: &str, payload: Vec<u8>| {
        let req = runtime_source_request(&signer, Some(&worker.worker_id), method, &uri, payload);
        let router = app.clone();
        async move {
            let response = router.oneshot(req).await.unwrap();
            let status = response.status();
            let media = response.headers().get(CONTENT_TYPE).cloned();
            let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
            assert!(!String::from_utf8_lossy(&bytes).contains("immutable"));
            let receipt = serde_json::from_slice::<ResultReceipt>(&bytes).ok();
            if receipt.is_some() {
                assert_eq!(media.unwrap(), "application/json");
            }
            (status, receipt)
        }
    };
    let submission = |result: serde_json::Value| SubmitResult {
        dispatch_id: "dispatch".into(),
        expected: ResultIdentity {
            workspace_id: TEST_WORKSPACE_ID.into(),
            job_id: request.job_id.clone(),
            attempt_id: dispatched.attempt.attempt_id.clone(),
            input_digest: dispatched.attempt.input_digest.clone(),
            submission_digest: job::result_digest(&result, job::ABSOLUTE_MAX_RESULT_BYTES)
                .unwrap()
                .0,
        },
        result,
    };
    let submit = |body: SubmitResult| send("POST", serde_json::to_vec(&body).unwrap());
    let lookup = || send("GET", Vec::new());
    assert_eq!(lookup().await.1, None);
    let mut wrong = submission(serde_json::json!(true));
    wrong.expected.attempt_id.push('x');
    assert_eq!(submit(wrong).await.1, None);
    let oversized = submission(serde_json::json!(
        "x".repeat(request.limits.max_result_bytes as usize)
    ));
    let expected = oversized.expected.clone();
    let (status, rejected) = submit(oversized).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        rejected.unwrap(),
        ResultReceipt::Correctable {
            identity: expected,
            dispatch_id: "dispatch".into(),
            rebuild_surface: false
        }
    );
    // Let the HTTP result and the cleanup claim complete independently of the
    // run wait. Keep admission to the wait closed until the contender holds
    // the Runtime observation lock. Dropping the permit also releases on panic.
    let claim = Arc::new(tokio::sync::Semaphore::new(1));
    let hold_claim = claim.clone().try_acquire_owned().unwrap();
    *api.backend_job_recovery.cleanup_after_claim.lock().unwrap() = Some(claim);
    let body = submission(serde_json::json!({"valid": true}));
    let expected = ResultReceipt::Accepted {
        identity: body.expected.clone(),
    };
    let (status, accepted) = submit(body).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(accepted.as_ref(), Some(&expected));
    assert_eq!(
        api.store
            .get_backend_job(TEST_WORKSPACE_ID, &request.job_id)
            .unwrap()
            .unwrap()
            .state,
        BackendJobState::Finalizing
    );
    assert_eq!(lookup().await, (StatusCode::OK, Some(expected)));
    let mut unbound = runtime_source_request(&signer, None, "GET", &uri, Vec::new());
    unbound.headers_mut().extend(ticket_check_headers(&worker));
    assert!(
        !app.clone()
            .oneshot(unbound)
            .await
            .unwrap()
            .status()
            .is_success()
    );
    // The observation route must not reopen closed Job execution admission.
    let closed = runtime_source_request(
        &signer,
        Some(&worker.worker_id),
        "POST",
        &uri,
        b"{}".to_vec(),
    );
    assert_eq!(
        app.clone().oneshot(closed).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
    let bound = std::time::Duration::from_secs(5);
    tokio::select! {
        _ = api.backend_job_recovery.cleanup_stopped.notified() => {
            let attempt = api.store.get_backend_job_attempt(
                TEST_WORKSPACE_ID, &request.job_id, &dispatched.attempt.attempt_id,
            ).unwrap();
            panic!("cleanup stopped before the run wait: {attempt:?}");
        }
        claimed = tokio::time::timeout(bound, api.backend_job_recovery.cleanup_claimed_writer.notified()) => {
            claimed.expect("cleanup must claim the attempt");
        }
    }
    let (entered, observing) = tokio::sync::oneshot::channel();
    let (release, held) = std::sync::mpsc::channel();
    *execution.before_snapshot.lock().unwrap() = Some(Box::new(move || {
        let _ = entered.send(());
        // The controlling test drops the sender on failure as well as on success.
        let _ = held.recv();
    }));
    let (observations, mut waiting) = tokio::sync::mpsc::channel(4);
    *api.backend_job_recovery
        .cleanup_run_observations
        .lock()
        .unwrap() = Some(observations);
    let (entry, mut stop_entry) = tokio::sync::oneshot::channel();
    *execution.stop_entry.lock().unwrap() = Some(entry);
    let observer_api = api.clone();
    let observer_worker = worker.clone();
    let read = tokio::task::spawn_blocking(move || observer_api.runtime.worker(&observer_worker));
    tokio::time::timeout(bound, observing)
        .await
        .unwrap()
        .unwrap();
    *api.backend_job_recovery.cleanup_after_claim.lock().unwrap() = None;
    drop(hold_claim);

    // The independent read owns the actual operation lock. Only the production
    // run-wait branch emits these observations; Stop's preflight cannot emit one.
    for read_number in 1..=2 {
        tokio::select! {
            biased;
            stopped = &mut stop_entry => panic!("Stop entered before the tracked finish: {stopped:?}"),
            observation = tokio::time::timeout(bound, waiting.recv()) => {
                assert_eq!(
                    observation.unwrap_or_else(|_| panic!("missing cleanup wait observation {read_number}")),
                    Some(false),
                    "cleanup wait observation {read_number} must lack a projection"
                );
            }
        }
    }
    let worker_ref = worker_runtime::identity::WorkerRef::try_from(&worker).unwrap();
    let snapshot = execution
        .contexts
        .lock()
        .unwrap()
        .get(&worker_ref)
        .unwrap()
        .snapshot();
    let protocol::Event::Snapshot { state, .. } = snapshot else {
        panic!("expected the execution owner snapshot");
    };
    assert_eq!(
        state.state,
        protocol::WorkerState::Busy(protocol::WorkerBusyState::Run(
            protocol::WorkerRunState::Running
        ))
    );
    assert!(state.last_finished_submission_request_id.is_none());
    assert!(execution.stops.lock().unwrap().is_empty());
    assert!(matches!(
        api.store
            .get_backend_job_attempt(
                TEST_WORKSPACE_ID,
                &request.job_id,
                &dispatched.attempt.attempt_id,
            )
            .unwrap()
            .unwrap()
            .worker_cleanup_state,
        Some(BackendJobWorkerCleanupState::Executing)
    ));

    execution.publish_worker_state(
        &worker,
        protocol::WorkerStateSnapshot {
            flow: protocol::WorkerFlowObservation::Unavailable,
            state_sequence: 0,
            last_command_id: 0,
            last_finished_submission_request_id: Some(runtime_run_id.clone()),
            state: protocol::WorkerState::Idle,
        },
    );
    release.send(()).unwrap();
    read.await.unwrap().unwrap();
    assert_eq!(
        tokio::time::timeout(bound, stop_entry)
            .await
            .unwrap()
            .unwrap(),
        Some(runtime_run_id)
    );
    wait_for_backend_job_worker_cleanup(
        &api,
        &request.job_id,
        &dispatched.attempt.attempt_id,
        BackendJobWorkerCleanupState::Completed,
    )
    .await;
    assert!(
        lookup().await.1.is_none(),
        "retained evidence is not a live Worker grant"
    );
    assert!(matches!(
        api.runtime.worker(&worker),
        Err(RuntimeRegistryError::UnknownWorker { .. })
    ));
}

#[tokio::test]
async fn backend_job_delivery_recovery_replays_same_tracked_notification_id() {
    let temp = tempfile::tempdir().unwrap();
    let config = test_server_config(temp.path());
    let store = SqliteWorkspaceStore::open_for_test(config.database_path.clone()).unwrap();
    let execution = Arc::new(DeterministicExecutionBackend::with_job_session_root(
        &config.embedded_runtime_store_root,
    ));
    let api = WorkspaceApi::new_with_execution_backend(
        config.clone(),
        Arc::new(store),
        execution.clone(),
    )
    .await
    .unwrap();
    seed_test_delivery_binding(&api);
    let target = spawn_ticket_check_source(&api, "job-notification-target");
    let request = BackendJobRequest {
        job_id: "n".repeat(256),
        purpose: "delivery_recovery_contract_check".to_string(),
        input_ref: "test://runner/delivery-recovery/1".to_string(),
        input: serde_json::json!({"value": "immutable"}),
        instruction: "Return a structured check result.".to_string(),
        profile: "builtin:backend-job".to_string(),
        grants: Default::default(),
        serialization_key: None,
        source_worker: None,
        notification_target: Some(target.clone()),
        limits: crate::backend_job::BackendJobLimits {
            timeout_seconds: 1,
            ..Default::default()
        },
    };
    let dispatched = api.dispatch_backend_job(&request).unwrap();
    let worker = dispatched.attempt.worker.clone().unwrap();
    seed_worker_session_for_cleanup(temp.path(), &worker);
    api.stop_backend_job_recovery().await;
    let acceptance = api
        .store
        .accept_backend_job_result(
            TEST_WORKSPACE_ID,
            &worker,
            &BackendJobResultSubmission {
                job_id: request.job_id.clone(),
                attempt_id: dispatched.attempt.attempt_id.clone(),
                input_digest: request.input_digest().unwrap(),
                result: serde_json::json!({"valid": true}),
            },
            &Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true),
        )
        .unwrap();
    let delivery_id =
        crate::backend_job::delivery_id(&request.job_id, &acceptance.attempt.attempt_id);
    execution.reject_inputs("interrupted notification transport");
    api.backend_job_recovery.resume_after_test_pause();
    api.run_backend_job_cleanup(acceptance.attempt.clone())
        .await
        .unwrap();
    *execution.input_failure.lock().unwrap() = None;
    let pinned = api
        .store
        .job_notification_request(TEST_WORKSPACE_ID, &delivery_id)
        .unwrap()
        .unwrap();
    let recoverable = api
        .store
        .list_pending_job_notifications(TEST_WORKSPACE_ID, 100)
        .unwrap();
    assert_eq!(recoverable.len(), 1);
    assert_eq!(recoverable[0].delivery_id, delivery_id);
    execution.take_input_request_ids();
    notification_delivery::recover_job_notifications(&api);
    assert_eq!(
        api.store
            .job_notification_request(TEST_WORKSPACE_ID, &delivery_id)
            .unwrap()
            .unwrap(),
        pinned
    );
    let request_ids = execution.take_input_request_ids();
    assert!(
        request_ids
            .iter()
            .any(|request_id| request_id.as_deref() == Some(delivery_id.as_str())),
        "recovery must replay the durable delivery id as the tracked notification id: {request_ids:?}"
    );
    assert_eq!(job_notification_evidence(&api, &delivery_id).2, true);
    assert!(
        api.store
            .list_pending_job_notifications(TEST_WORKSPACE_ID, 100)
            .unwrap()
            .is_empty()
    );
    notification_delivery::recover_job_notifications(&api);
    assert!(execution.take_input_request_ids().is_empty());
}

#[tokio::test]
async fn backend_job_missing_runtime_is_a_definitive_dispatch_rejection() {
    let temp = tempfile::tempdir().unwrap();
    let api = test_api(temp.path()).await;
    api.runtime
        .unregister_if_idle(EMBEDDED_WORKER_RUNTIME_ID, 10)
        .unwrap();
    let request = BackendJobRequest {
        job_id: "runner-spawn-error-1".to_string(),
        purpose: "spawn_error_contract_check".to_string(),
        input_ref: "test://runner/spawn-error/1".to_string(),
        input: serde_json::json!({"value": "immutable"}),
        instruction: "Return a structured check result.".to_string(),
        profile: "builtin:backend-job".to_string(),
        grants: Default::default(),
        serialization_key: None,
        source_worker: None,
        notification_target: None,
        limits: crate::backend_job::BackendJobLimits::default(),
    };

    assert!(api.dispatch_backend_job(&request).is_err());
    let attempt = api
        .store
        .get_backend_job_attempt(
            TEST_WORKSPACE_ID,
            &request.job_id,
            &crate::backend_job::attempt_id(&request.job_id, 1),
        )
        .unwrap()
        .unwrap();
    assert_eq!(attempt.state, BackendJobAttemptState::Failed);
    assert_eq!(
        attempt.failure_category.as_deref(),
        Some("dispatch_rejected")
    );
}

#[tokio::test]
async fn backend_job_input_response_loss_is_owned_until_deadline_without_resubmission() {
    let temp = tempfile::tempdir().unwrap();
    let (api, execution) = test_api_with_recording_backend(temp.path()).await;
    let cleanup_root = temp.path().to_path_buf();
    execution.before_input_returns(move |worker| {
        let worker =
            RuntimeWorkerRef::new(EMBEDDED_WORKER_RUNTIME_ID, worker.worker_id.to_string());
        seed_worker_session_for_cleanup(&cleanup_root, &worker);
    });
    execution.reject_inputs("model transport unavailable");
    let request = BackendJobRequest {
        job_id: "runner-input-failure-1".to_string(),
        purpose: "failure_contract_check".to_string(),
        input_ref: "test://runner/failure/1".to_string(),
        input: serde_json::json!({"value": "immutable"}),
        instruction: "Return a structured check result.".to_string(),
        profile: "builtin:backend-job".to_string(),
        grants: Default::default(),
        serialization_key: None,
        source_worker: None,
        notification_target: None,
        limits: crate::backend_job::BackendJobLimits {
            timeout_seconds: 1,
            ..Default::default()
        },
    };

    assert!(api.dispatch_backend_job(&request).is_err());
    let failed = api
        .store
        .get_backend_job_attempt(
            TEST_WORKSPACE_ID,
            &request.job_id,
            &crate::backend_job::attempt_id(&request.job_id, 1),
        )
        .unwrap()
        .unwrap();
    assert_eq!(failed.state, BackendJobAttemptState::Dispatched);
    assert_eq!(
        failed.failure_category.as_deref(),
        Some("submission_receipt_unconfirmed")
    );
    let worker = failed.worker.clone().unwrap();
    // The substituted callee returned Errored before saving an acceptance receipt.
    // Missing input provenance remains diagnostic: normal Stopped plus the exact
    // Worker binding and Host drain still prove execution termination.
    let cleaned = wait_for_backend_job_worker_cleanup(
        &api,
        &request.job_id,
        &failed.attempt_id,
        BackendJobWorkerCleanupState::Completed,
    )
    .await;
    assert_eq!(cleaned.state, BackendJobAttemptState::Failed);
    assert_eq!(cleaned.failure_category.as_deref(), Some("timeout"));
    assert!(
        cleaned
            .failure_detail
            .as_deref()
            .unwrap()
            .contains("Attempt deadline exceeded")
    );
    assert_eq!(cleaned.worker, failed.worker);
    assert_eq!(cleaned.runtime_run_id, failed.runtime_run_id);
    assert_eq!(cleaned.deadline_at, failed.deadline_at);
    assert!(cleaned.worker_cleanup_failure_category.is_none());
    assert!(cleaned.worker_cleanup_failure_detail.is_none());
    assert!(cleaned.worker_cleanup_completed_at.is_some());
    api.require_backend_job_attempt_effects_ended(&cleaned)
        .unwrap();
    job_result_consumers::consume(&api, &request.job_id, &failed.attempt_id).unwrap();
    assert_eq!(
        api.config_store
            .job_result_handling(TEST_WORKSPACE_ID, &request.job_id, &failed.attempt_id)
            .unwrap()
            .unwrap()
            .state,
        "completed"
    );
    let retained = api
        .store
        .get_backend_job(TEST_WORKSPACE_ID, &request.job_id)
        .unwrap()
        .unwrap();
    assert_eq!(retained.state, BackendJobState::Failed);
    assert!(retained.completed_at.is_some());
    assert_eq!(retained.failure_category.as_deref(), Some("timeout"));
    assert_eq!(retained.request, request);
    assert_eq!(
        retained.input_disposition,
        crate::backend_job::JobInputDisposition::Available
    );
    assert!(matches!(
        api.runtime.worker(&worker),
        Err(RuntimeRegistryError::UnknownWorker { .. })
    ));
    assert!(
        api.store
            .get_worker_registry(TEST_WORKSPACE_ID, &worker)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        api.config_store
            .recover_worker_removal_plan(TEST_WORKSPACE_ID, &worker)
            .unwrap()
            .unwrap()
            .state,
        crate::retention::WorkerRemovalPlanState::Succeeded,
        "canonical removal must retain its own administrative completion receipt"
    );
    assert_eq!(
        execution.take_inputs().len(),
        1,
        "ambiguous input was never blindly resubmitted"
    );
    assert_eq!(
        execution.take_input_request_ids(),
        vec![failed.runtime_run_id.clone()],
        "only the original tracked Submit may reach the execution callee"
    );
    assert!(
        api.store
            .get_backend_job_attempt(
                TEST_WORKSPACE_ID,
                &request.job_id,
                &crate::backend_job::attempt_id(&request.job_id, 2),
            )
            .unwrap()
            .is_none()
    );
    api.stop_backend_job_recovery().await;
}

#[tokio::test]
async fn cleanup_recovery_owns_later_pages_while_first_page_is_held_before_claim() {
    let temp = tempfile::tempdir().unwrap();
    let (api, execution) = test_api_with_recording_backend(temp.path()).await;
    // Seed accepted/terminal Jobs without automatic owner tasks. Keep the actual
    // original Host owners: this fixture pause is not a reconstructed restart fence.
    api.stop_backend_job_recovery().await;
    // Exercise the production pager with two full pages and a partial tail.
    // The default entry point still uses ABSOLUTE_MAX_CONCURRENT_JOBS (64);
    // that batch size is not the number of real Workers this contract needs.
    let page_limit = 2;
    let count = 2 * page_limit + 1;
    let mut attempts = Vec::new();
    for index in 0..count {
        let request = recovery_request(&format!("cleanup-page-{index:03}"));
        let dispatched = api.dispatch_backend_job(&request).unwrap();
        seed_worker_session_for_cleanup(temp.path(), dispatched.attempt.worker.as_ref().unwrap());
        let terminal = api
            .store
            .finish_backend_job_attempt(
                TEST_WORKSPACE_ID,
                &request.job_id,
                &dispatched.attempt.attempt_id,
                BackendJobAttemptState::Failed,
                "fixture_failure",
                "Original result retained",
                &Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true),
            )
            .unwrap();
        attempts.push(terminal);
    }
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    *api.backend_job_recovery
        .cleanup_before_claim
        .lock()
        .unwrap() = Some(gate.clone());
    api.backend_job_recovery.resume_after_test_pause();
    api.recover_backend_job_worker_cleanups_with_page_limit(page_limit)
        .unwrap();
    let owners = api.backend_job_recovery.cleanup_owner_ids();
    assert_eq!(
        owners.len(),
        count,
        "later pages must be owned before any prior cleanup claim progresses"
    );
    assert!(
        attempts
            .iter()
            .all(|attempt| owners.contains(&attempt.attempt_id))
    );
    for attempt in &attempts {
        assert_eq!(
            api.store
                .get_backend_job_attempt(TEST_WORKSPACE_ID, &attempt.job_id, &attempt.attempt_id)
                .unwrap()
                .unwrap()
                .worker_cleanup_state,
            Some(BackendJobWorkerCleanupState::Pending)
        );
    }
    // A concurrent sweep sees the same admitted owners and must advance past
    // them too, without creating another owner or needing a later user request.
    api.recover_backend_job_worker_cleanups_with_page_limit(page_limit)
        .unwrap();
    assert_eq!(api.backend_job_recovery.cleanup_owner_ids(), owners);
    gate.add_permits(count);
    // The two finite cleanup workers perform real canonical removal/retention
    // writes for every fixture Worker; allow bounded per-Worker drain time.
    tokio::time::timeout(std::time::Duration::from_secs(3 * count as u64), async {
        loop {
            let mut complete = true;
            for attempt in &attempts {
                let saved = api
                    .store
                    .get_backend_job_attempt(
                        TEST_WORKSPACE_ID,
                        &attempt.job_id,
                        &attempt.attempt_id,
                    )
                    .unwrap()
                    .unwrap();
                assert_eq!(saved.worker, attempt.worker);
                assert_eq!(saved.runtime_run_id, attempt.runtime_run_id);
                assert_eq!(saved.failure_category, attempt.failure_category);
                assert_eq!(saved.failure_detail, attempt.failure_detail);
                assert_eq!(saved.input_digest, attempt.input_digest);
                if saved.worker_cleanup_state != Some(BackendJobWorkerCleanupState::Completed)
                    && !api.backend_job_recovery.cleanup_owner_ids().contains(&saved.attempt_id)
                {
                    panic!("cleanup owner exited before completion: job={} state={:?} cause={:?}: {:?}",
                        saved.job_id, saved.worker_cleanup_state,
                        saved.worker_cleanup_failure_category, saved.worker_cleanup_failure_detail);
                }
                complete &=
                    saved.worker_cleanup_state == Some(BackendJobWorkerCleanupState::Completed);
            }
            if complete {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        let pending: Vec<_> = attempts.iter().filter_map(|attempt| {
            let saved = api.store.get_backend_job_attempt(TEST_WORKSPACE_ID, &attempt.job_id, &attempt.attempt_id)
                .unwrap().unwrap();
            (saved.worker_cleanup_state != Some(BackendJobWorkerCleanupState::Completed)).then_some((
                saved.job_id, saved.worker_cleanup_state,
                saved.worker_cleanup_failure_category, saved.worker_cleanup_failure_detail))
        }).collect();
        panic!("cleanup page did not finish: live_owners={}, pending={pending:?}",
            api.backend_job_recovery.cleanup_owner_ids().len());
    });
    for attempt in &attempts {
        let worker = attempt.worker.as_ref().unwrap();
        let retained = api
            .config_store
            .recover_worker_removal_execution(api.workspace_id(), worker)
            .unwrap()
            .unwrap();
        assert_eq!(
            retained.plan.state,
            crate::retention::WorkerRemovalPlanState::Succeeded
        );
        assert!(api.runtime.worker(worker).is_err());
    }
    assert_eq!(
        execution.take_input_request_ids(),
        attempts
            .iter()
            .map(|attempt| attempt.runtime_run_id.clone())
            .collect::<Vec<_>>(),
        "only the original tracked Submits may reach the execution callee"
    );
    assert_eq!(
        execution.take_inputs().len(),
        count,
        "cleanup never repeats model input"
    );
    api.stop_backend_job_recovery().await;
}

#[tokio::test]
async fn backend_job_recovery_drains_more_than_one_reserved_page() {
    let temp = tempfile::tempdir().unwrap();
    let api = test_api(temp.path()).await;
    api.runtime
        .unregister_if_idle(EMBEDDED_WORKER_RUNTIME_ID, 10)
        .unwrap();
    let mut jobs = Vec::new();
    for index in 0..(usize::from(ABSOLUTE_MAX_CONCURRENT_JOBS) + 6) {
        let request = BackendJobRequest {
            job_id: format!("restart-page-{index:03}"),
            purpose: "restart_page_contract_check".to_string(),
            input_ref: format!("fixture://restart-page/{index}"),
            input: serde_json::json!({"index": index}),
            instruction: "Return a structured fixture result.".to_string(),
            profile: "builtin:backend-job".to_string(),
            grants: Default::default(),
            serialization_key: None,
            source_worker: None,
            notification_target: None,
            limits: crate::backend_job::BackendJobLimits {
                max_concurrent_jobs: ABSOLUTE_MAX_CONCURRENT_JOBS,
                ..Default::default()
            },
        };
        api.store
            .reserve_backend_job(
                TEST_WORKSPACE_ID,
                &request,
                &format!("2026-09-01T00:{:02}:{:02}Z", index / 60, index % 60),
            )
            .unwrap();
        jobs.push(request.job_id);
    }

    api.recover_backend_jobs().unwrap();
    assert!(
        api.store
            .list_reserved_backend_job_attempts(TEST_WORKSPACE_ID, jobs.len())
            .unwrap()
            .is_empty(),
        "restart recovery must continue beyond its first bounded page when dispatches terminalize"
    );
    assert!(jobs.iter().all(|job_id| {
        api.store
            .get_backend_job(TEST_WORKSPACE_ID, job_id)
            .unwrap()
            .is_some_and(|job| job.state == BackendJobState::Finalizing)
    }));
}

#[tokio::test]
async fn backend_job_recovery_dispatches_reserved_attempt_without_duplicate_worker() {
    let temp = tempfile::tempdir().unwrap();
    let api = test_api(temp.path()).await;
    let request = BackendJobRequest {
        job_id: "runner-restart-1".to_string(),
        purpose: "restart_contract_check".to_string(),
        input_ref: "test://runner/restart/1".to_string(),
        input: serde_json::json!({"value": "immutable"}),
        instruction: "Return a structured check result.".to_string(),
        profile: "builtin:backend-job".to_string(),
        grants: Default::default(),
        serialization_key: None,
        source_worker: None,
        notification_target: None,
        limits: crate::backend_job::BackendJobLimits::default(),
    };
    let reserved = api
        .store
        .reserve_backend_job(
            TEST_WORKSPACE_ID,
            &request,
            &Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true),
        )
        .unwrap();
    assert_eq!(reserved.attempt.state, BackendJobAttemptState::Reserved);
    api.recover_backend_jobs().unwrap();

    let recovered = api
        .store
        .get_backend_job_attempt(
            TEST_WORKSPACE_ID,
            &request.job_id,
            &reserved.attempt.attempt_id,
        )
        .unwrap()
        .unwrap();
    assert_eq!(recovered.state, BackendJobAttemptState::Dispatched);
    let recovered_worker = recovered.worker.clone().expect("recovered Job Worker");
    let replay = api.dispatch_backend_job(&request).unwrap();
    assert!(replay.replayed);
    assert_eq!(replay.attempt.worker, Some(recovered_worker));
}

#[tokio::test]
async fn backend_job_missing_worker_reaches_failure_without_fabricated_cleanup() {
    let temp = tempfile::tempdir().unwrap();
    let api = test_api(temp.path()).await;
    let request = BackendJobRequest {
        job_id: "runner-unknown-1".to_string(),
        purpose: "unknown_contract_check".to_string(),
        input_ref: "test://runner/unknown/1".to_string(),
        input: serde_json::json!({"value": "immutable"}),
        instruction: "Return a structured check result.".to_string(),
        profile: "builtin:backend-job".to_string(),
        grants: Default::default(),
        serialization_key: None,
        source_worker: None,
        notification_target: None,
        limits: crate::backend_job::BackendJobLimits {
            timeout_seconds: 1,
            ..Default::default()
        },
    };
    let reserved = api
        .store
        .reserve_backend_job(
            TEST_WORKSPACE_ID,
            &request,
            &Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true),
        )
        .unwrap();
    let missing_worker = RuntimeWorkerRef::new(
        EMBEDDED_WORKER_RUNTIME_ID,
        "0199a3ae-ecdf-7eb2-883e-a5b7b5f04a0d",
    );
    api.store
        .upsert_worker_registry(&WorkerRegistryRecord {
            workspace_id: TEST_WORKSPACE_ID.to_string(),
            worker: missing_worker.clone(),
            display_name: "Missing Job Worker".to_string(),
            profile: Some("builtin:backend-job".to_string()),
            retention_state: "normal".to_string(),
            transcript_ref: None,
            session_ref: None,
            summary_ref: None,
            diagnostics_ref: None,
            created_at: "2026-09-01T00:00:00Z".to_string(),
            updated_at: "2026-09-01T00:00:00Z".to_string(),
        })
        .unwrap();
    let (_, claimed) = api
        .store
        .claim_backend_job_attempt_dispatch(
            TEST_WORKSPACE_ID,
            &request.job_id,
            &reserved.attempt.attempt_id,
            "2026-09-01T00:00:00Z",
        )
        .unwrap();
    assert!(claimed);
    api.store
        .bind_backend_job_attempt_worker(
            TEST_WORKSPACE_ID,
            &request.job_id,
            &reserved.attempt.attempt_id,
            &missing_worker,
            Some("missing-runtime-run"),
            &Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true),
        )
        .unwrap();

    api.recover_backend_jobs().unwrap();
    let attempt = wait_for_attempt(
        &api,
        &request.job_id,
        &reserved.attempt.attempt_id,
        |attempt| attempt.state == BackendJobAttemptState::Failed,
    )
    .await;
    assert_eq!(attempt.failure_category.as_deref(), Some("timeout"));
    assert_eq!(attempt.deadline_at, reserved.attempt.deadline_at);
    assert_eq!(attempt.worker, Some(missing_worker));
    assert_eq!(
        attempt.runtime_run_id.as_deref(),
        Some("missing-runtime-run")
    );
    assert_ne!(
        attempt.worker_cleanup_state,
        Some(BackendJobWorkerCleanupState::Completed)
    );
    assert!(
        api.require_backend_job_attempt_effects_ended(&attempt)
            .is_err()
    );
    assert!(api.retry_backend_job(&request.job_id).is_err());
    api.stop_backend_job_recovery().await;
}

#[tokio::test]
async fn backend_job_timeout_fences_late_structured_result() {
    let temp = tempfile::tempdir().unwrap();
    let api = test_api(temp.path()).await;
    api.stop_backend_job_recovery().await;
    let request = BackendJobRequest {
        job_id: "runner-timeout-1".to_string(),
        purpose: "timeout_contract_check".to_string(),
        input_ref: "test://runner/timeout/1".to_string(),
        input: serde_json::json!({"value": "immutable"}),
        instruction: "Wait for a structured result.".to_string(),
        profile: "builtin:backend-job".to_string(),
        grants: Default::default(),
        serialization_key: None,
        source_worker: None,
        notification_target: None,
        limits: crate::backend_job::BackendJobLimits {
            max_attempts: 1,
            ..Default::default()
        },
    };
    let dispatched = api.dispatch_backend_job(&request).unwrap();
    let worker = dispatched.attempt.worker.clone().unwrap();
    seed_worker_session_for_cleanup(temp.path(), &worker);
    // Supply an already-expired persisted deadline, not a guessed delay for
    // recovery completion. Production reconciliation still owns failure/cleanup.
    api.config_store
        .with_conn(|conn| {
            let changed = conn.execute(
                "UPDATE backend_job_attempts SET deadline_at=?1 WHERE workspace_id=?2 AND job_id=?3 AND attempt_id=?4",
                rusqlite::params![
                    (Utc::now() - chrono::Duration::seconds(1)).to_rfc3339_opts(SecondsFormat::Nanos, true),
                    TEST_WORKSPACE_ID,
                    request.job_id,
                    dispatched.attempt.attempt_id,
                ],
            )?;
            assert_eq!(changed, 1);
            Ok(())
        })
        .unwrap();
    api.backend_job_recovery.resume_after_test_pause();
    api.recover_backend_jobs().unwrap();
    let attempt = wait_for_attempt(
        &api,
        &request.job_id,
        &dispatched.attempt.attempt_id,
        |attempt| attempt.state == BackendJobAttemptState::Failed,
    )
    .await;
    assert_eq!(attempt.state, BackendJobAttemptState::Failed);
    assert_eq!(attempt.failure_category.as_deref(), Some("timeout"));
    wait_for_backend_job_worker_cleanup(
        &api,
        &request.job_id,
        &dispatched.attempt.attempt_id,
        BackendJobWorkerCleanupState::Completed,
    )
    .await;
    assert!(matches!(
        api.runtime.worker(&worker),
        Err(RuntimeRegistryError::UnknownWorker { .. })
    ));
    assert!(
        api.accept_backend_job_result(
            &worker,
            &BackendJobResultSubmission {
                job_id: request.job_id.clone(),
                attempt_id: dispatched.attempt.attempt_id,
                input_digest: request.input_digest().unwrap(),
                result: serde_json::json!({"late": true}),
            },
        )
        .is_err()
    );
}
#[tokio::test]
async fn backend_job_reopen_owns_later_nonjournal_attempt_behind_queued_reservations() {
    let temp = tempfile::tempdir().unwrap();
    let (api, execution) = test_api_with_recording_backend(temp.path()).await;
    let config = api.config.clone();
    // Pause only automatic recovery while creating the reachable accepted state.
    // Dispatch, capacity checks, Runtime acceptance and persistence remain real.
    api.stop_backend_job_recovery().await;
    let mut first_request = recovery_request("a-startup-active");
    first_request.limits.max_concurrent_jobs = 1;
    first_request.limits.timeout_seconds = crate::backend_job::MAX_JOB_TIMEOUT_SECONDS;
    let first = api.dispatch_backend_job(&first_request).unwrap();
    assert_eq!(first.attempt.state, BackendJobAttemptState::Dispatched);

    let mut queued = Vec::new();
    for index in 0..usize::from(ABSOLUTE_MAX_CONCURRENT_JOBS) {
        let mut request = recovery_request(&format!("b-startup-queued-{index:03}"));
        request.limits.max_concurrent_jobs = 1;
        request.limits.timeout_seconds = crate::backend_job::MAX_JOB_TIMEOUT_SECONDS;
        let reservation = api.dispatch_backend_job(&request).unwrap();
        assert_eq!(reservation.attempt.state, BackendJobAttemptState::Reserved);
        assert!(reservation.attempt.worker.is_none());
        queued.push(reservation.attempt);
    }
    let mut later_request = recovery_request("z-startup-later-active");
    later_request.limits.max_concurrent_jobs = ABSOLUTE_MAX_CONCURRENT_JOBS;
    // This attempt's own original deadline supplies the autonomous observation;
    // older work stays pending. No fixed sleep or production timeout change.
    later_request.limits.timeout_seconds = 1;
    let later = api.dispatch_backend_job(&later_request).unwrap();
    assert_eq!(later.attempt.state, BackendJobAttemptState::Dispatched);
    assert!(later.job.request.grants.subjektiv_journal.is_none());
    let original_worker = later.attempt.worker.clone().unwrap();
    assert_eq!(execution.take_inputs().len(), 2);
    assert!(
        execution
            .take_input_request_ids()
            .contains(&later.attempt.runtime_run_id)
    );

    let first_page = api
        .store
        .list_recoverable_backend_job_attempts(
            api.workspace_id(),
            usize::from(ABSOLUTE_MAX_CONCURRENT_JOBS),
        )
        .unwrap();
    assert_eq!(first_page.len(), usize::from(ABSOLUTE_MAX_CONCURRENT_JOBS));
    assert!(
        first_page
            .iter()
            .all(|attempt| attempt.job_id != later_request.job_id)
    );
    assert!(
        api.store
            .list_reserved_backend_job_attempts(api.workspace_id(), queued.len() + 1)
            .unwrap()
            .iter()
            .all(|attempt| attempt.job_id != later_request.job_id)
    );

    // Reopen the actual workspace DB and construct a fresh API/Runtime. Do not
    // substitute an empty owner map on a live API or call full recovery manually.
    shutdown_workspace_feature_storage(&api).await.unwrap();
    drop(api);
    drop(execution);
    let reopened_store =
        Arc::new(SqliteWorkspaceStore::open_for_test(config.database_path.clone()).unwrap());
    let reopened_execution = Arc::new(DeterministicExecutionBackend::default());
    reopened_execution.accept_restores();
    let reopened = WorkspaceApi::new_with_execution_backend(
        config,
        reopened_store,
        reopened_execution.clone(),
    )
    .await
    .unwrap();
    assert!(
        reopened
            .backend_job_recovery
            .recovery_owner_ids()
            .contains(&later.attempt.attempt_id)
            || reopened
                .store
                .get_backend_job_attempt(
                    reopened.workspace_id(),
                    &later_request.job_id,
                    &later.attempt.attempt_id
                )
                .unwrap()
                .unwrap()
                .state
                .terminal(),
        "startup must own later active attempt; owners={:?}; candidate={:?}; job={:?}",
        reopened.backend_job_recovery.recovery_owner_ids(),
        reopened.store.list_recoverable_backend_job_attempts_page(
            reopened.workspace_id(),
            Some(&crate::store::BackendJobRecoveryCursor {
                job_id: "b-startup-queued-063".into(),
                attempt_id: "".into()
            }),
            64
        ),
        reopened
            .store
            .get_backend_job(reopened.workspace_id(), &later_request.job_id)
    );
    let recovered = wait_for_attempt(
        &reopened,
        &later_request.job_id,
        &later.attempt.attempt_id,
        |attempt| attempt.state == BackendJobAttemptState::Failed,
    )
    .await;
    assert_eq!(recovered.failure_category.as_deref(), Some("timeout"));
    assert_eq!(recovered.worker, Some(original_worker));
    assert_eq!(recovered.attempt, later.attempt.attempt);
    assert_eq!(recovered.runtime_run_id, later.attempt.runtime_run_id);
    assert_eq!(recovered.input_digest, later.attempt.input_digest);
    assert_eq!(recovered.deadline_at, later.attempt.deadline_at);
    assert_eq!(
        reopened
            .store
            .list_backend_job_attempts(reopened.workspace_id(), &later_request.job_id)
            .unwrap()
            .len(),
        1,
        "startup recovery must retain the original accepted attempt"
    );
    for attempt in &queued {
        let saved = reopened
            .store
            .get_backend_job_attempt(
                reopened.workspace_id(),
                &attempt.job_id,
                &attempt.attempt_id,
            )
            .unwrap()
            .unwrap();
        assert_eq!(saved.state, BackendJobAttemptState::Reserved);
        assert!(saved.worker.is_none());
    }
    assert!(
        reopened_execution.take_inputs().is_empty(),
        "restored active non-Journal work must not be submitted again"
    );
    shutdown_workspace_feature_storage(&reopened).await.unwrap();
}

#[tokio::test]
async fn backend_job_recovery_pages_remain_read_only_when_earlier_attempts_terminalize() {
    let temp = tempfile::tempdir().unwrap();
    let api = test_api(temp.path()).await;
    api.stop_backend_job_recovery().await;
    let page_limit = usize::from(ABSOLUTE_MAX_CONCURRENT_JOBS);
    let now = Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true);
    let mut seeded = Vec::new();
    for index in 0..(page_limit + 2) {
        let request = recovery_request(&format!("startup-keyset-{index:03}"));
        seeded.push(
            api.store
                .reserve_backend_job(api.workspace_id(), &request, &now)
                .unwrap()
                .attempt,
        );
    }
    let first = api
        .store
        .list_recoverable_backend_job_attempts_page(api.workspace_id(), None, usize::MAX)
        .unwrap();
    assert_eq!(first, seeded[..page_limit]);
    for attempt in &seeded {
        assert_eq!(
            api.store
                .get_backend_job_attempt(api.workspace_id(), &attempt.job_id, &attempt.attempt_id)
                .unwrap()
                .unwrap(),
            *attempt,
            "enumeration must not claim, rewrite timestamps, or reset dispatch"
        );
    }
    let last = first.last().unwrap();
    let cursor = crate::store::BackendJobRecoveryCursor {
        job_id: last.job_id.clone(),
        attempt_id: last.attempt_id.clone(),
    };
    // An OFFSET or mutable-state cursor would skip the later accepted work after
    // the first page's owners progress. All creation times are deliberately equal.
    for attempt in &first {
        api.store
            .finish_backend_job_attempt(
                api.workspace_id(),
                &attempt.job_id,
                &attempt.attempt_id,
                BackendJobAttemptState::Failed,
                "fixture_preallocation_failure",
                "First page settled before the next bounded read",
                &Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true),
            )
            .unwrap();
    }
    let second = api
        .store
        .list_recoverable_backend_job_attempts_page(api.workspace_id(), Some(&cursor), page_limit)
        .unwrap();
    assert_eq!(second, seeded[page_limit..]);
    for attempt in &second {
        assert_eq!(
            api.store
                .get_backend_job_attempt(api.workspace_id(), &attempt.job_id, &attempt.attempt_id)
                .unwrap()
                .unwrap(),
            *attempt
        );
    }
    let last = second.last().unwrap();
    let cursor = crate::store::BackendJobRecoveryCursor {
        job_id: last.job_id.clone(),
        attempt_id: last.attempt_id.clone(),
    };
    assert!(
        api.store
            .list_recoverable_backend_job_attempts_page(
                api.workspace_id(),
                Some(&cursor),
                page_limit
            )
            .unwrap()
            .is_empty()
    );
    shutdown_workspace_feature_storage(&api).await.unwrap();
}

#[tokio::test]
async fn finalizing_journal_mixed_history_retires_input_without_refencing_completed_cleanup() {
    use crate::backend_job::{
        JobInputDisposition, SubjektivJournalGrant, journal_serialization_key,
    };
    use subjektiv::journal::{
        JournalByteRange, JournalSource, JournalSourcePointer, JournalSourceRange,
    };

    let temp = tempfile::tempdir().unwrap();
    let (api, execution) = test_api_with_recording_backend(temp.path()).await;
    api.stop_backend_job_recovery().await;
    let domain = open_subjektiv_store(&api).unwrap();
    let subject = domain
        .create_subject(crate::subjektiv::SubjectRole::new("mixed-history").unwrap())
        .unwrap();
    let source = spawn_ticket_check_source(&api, "mixed-history-source");
    let attr = domain
        .record_session_attribution(
            crate::subjektiv::SubjectSessionAttribution::new(
                &subject.id,
                &source.runtime_id,
                &source.worker_id,
                Uuid::new_v4().to_string(),
            )
            .unwrap(),
        )
        .unwrap();
    let writer = domain
        .claim_journal_writer(&subject.id, &source.runtime_id, &source.worker_id)
        .unwrap();
    let host = domain.bind_journal_session(&writer, attr.clone()).unwrap();
    let range = JournalSourceRange {
        source: JournalSource {
            session_id: attr.session_id.clone(),
            pointer: JournalSourcePointer {
                segment_id: Uuid::new_v4(),
                entry_ref: "E1".into(),
            },
            order: 0,
            content_sha256: "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
                .into(),
            total_bytes: 5,
        },
        bytes: JournalByteRange { start: 0, end: 5 },
    };
    let journal = domain
        .accept_journal_sources(&host, "mixed history", &[range.clone()])
        .unwrap();
    let mut request = recovery_request("finalizing-journal-mixed-history");
    request.grants.subjektiv_journal = Some(SubjektivJournalGrant {
        binding_id: writer.binding_id,
        subject_id: subject.id,
        session_id: attr.session_id,
        journal_id: journal.clone(),
        selected_ranges: vec![range],
    });
    request.serialization_key = Some(journal_serialization_key(&journal));
    request.source_worker = Some(source);
    let now = Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true);
    let reserved = api
        .store
        .reserve_backend_job(api.workspace_id(), &request, &now)
        .unwrap();
    let prior_id = reserved.attempt.attempt_id;
    let current_id = crate::backend_job::attempt_id(&request.job_id, 2);
    let current_worker = Uuid::now_v7().to_string();
    // Model the schema-134 mixed-history boundary: an old released attempt has
    // no retained fence; the latest accepted success still owns its cleanup.
    // Execution/result production is fixture data, not part of this regression.
    api.config_store.with_conn(|conn| {
        conn.execute(
            "UPDATE backend_job_attempts SET state='failed',runtime_id='old-runtime',worker_id=?4,runtime_run_id='old-run',worker_cleanup_state='completed',worker_cleanup_completed_at=?5,completed_at=?5 WHERE workspace_id=?1 AND job_id=?2 AND attempt_id=?3",
            rusqlite::params![api.workspace_id(), request.job_id, prior_id, Uuid::new_v4().to_string(), now],
        )?;
        conn.execute(
            "INSERT INTO backend_job_attempts(workspace_id,job_id,attempt_id,attempt,input_digest,state,deadline_at,runtime_id,worker_id,runtime_run_id,result_json,result_digest,worker_cleanup_state,created_at,updated_at,completed_at) VALUES(?1,?2,?3,2,?4,'completed',?5,'fixture-runtime',?6,'current-run','{\"saved\":true}','result-digest','pending',?5,?5,?5)",
            rusqlite::params![api.workspace_id(), request.job_id, current_id, reserved.attempt.input_digest, now, current_worker],
        )?;
        conn.execute(
            "UPDATE backend_jobs SET state='finalizing',current_attempt=2,result_json='{\"saved\":true}',result_digest='result-digest',completed_at=NULL WHERE workspace_id=?1 AND job_id=?2",
            rusqlite::params![api.workspace_id(), request.job_id],
        )?;
        Ok(())
    }).unwrap();
    let reopened =
        Arc::new(SqliteWorkspaceStore::open_for_test(&api.config.database_path).unwrap());
    let mut restarted = api.clone();
    restarted.store = reopened.clone();
    restarted.config_store = reopened;
    restarted.backend_job_recovery = Arc::default();
    let read_job = || {
        restarted
            .store
            .get_backend_job(api.workspace_id(), &request.job_id)
            .unwrap()
            .unwrap()
    };
    let read_prior = || {
        restarted
            .store
            .get_backend_job_attempt(api.workspace_id(), &request.job_id, &prior_id)
            .unwrap()
            .unwrap()
    };
    let prior = read_prior();
    assert!(
        restarted
            .require_backend_job_attempt_effects_ended(&prior)
            .is_err()
    );
    let before = read_job();
    assert_eq!(before.state, BackendJobState::Finalizing);
    assert_eq!(before.input_disposition, JobInputDisposition::Available);
    let (current, acquired) = restarted
        .store
        .claim_backend_job_worker_cleanup(api.workspace_id(), &request.job_id, &current_id, &now)
        .unwrap();
    assert!(acquired);
    let finish_cleanup = || {
        restarted.store.finish_backend_job_worker_cleanup(
            api.workspace_id(),
            &request.job_id,
            &current_id,
            BackendJobWorkerCleanupState::Completed,
            None,
            None,
            &now,
        )
    };
    assert!(
        matches!(finish_cleanup(), Err(Error::RepositoryConflict(_))),
        "a new cleanup commit still requires its exact execution fence"
    );
    assert!(
        restarted
            .finish_backend_job_cleanup_retirement(&request.job_id, &current_id)
            .is_err()
    );
    assert_eq!(read_job(), before);

    // Substitute only external termination evidence; persist/validate the fence
    // and new cleanup completion through the production Store transactions.
    let owner = crate::backend_job_host_effects::JobHostOwner::try_from(&current).unwrap();
    let controller = serde_json::json!({
        "scope":"controller", "worker_ref":{"worker_id":current_worker},
        "stop_operation_id":Uuid::now_v7(), "execution_id":Uuid::new_v4(),
        "shutdown_command_id":1,
        "submissions":[{"submission_request_id":"current-run","submission_id":"fixture-submission","disposition":"started"}],
        "feature_failures":[]
    });
    restarted
        .store
        .record_backend_job_execution_fence(
            api.workspace_id(),
            &current,
            &controller.to_string(),
            &serde_json::to_string(&owner).unwrap(),
            &now,
        )
        .unwrap();
    let cleaned = finish_cleanup().unwrap();
    restarted
        .require_backend_job_attempt_effects_ended(&cleaned)
        .unwrap();
    assert_eq!(read_job().state, BackendJobState::Finalizing);
    // Contrast with unfinished historical cleanup. Restore the same retained
    // fixture checkpoint afterwards; do not create a new cleanup completion.
    for state in ["pending", "executing", "failed", "completed"] {
        restarted.config_store.with_conn(|conn| {
            conn.execute(
                "UPDATE backend_job_attempts SET worker_cleanup_state=?4,worker_cleanup_completed_at=CASE WHEN ?4='completed' THEN ?5 ELSE NULL END WHERE workspace_id=?1 AND job_id=?2 AND attempt_id=?3",
                rusqlite::params![api.workspace_id(), request.job_id, prior_id, state, now],
            )?;
            Ok(())
        }).unwrap();
        if state != "completed" {
            assert!(
                restarted
                    .finish_backend_job_cleanup_retirement(&request.job_id, &current_id)
                    .is_err()
            );
            assert_eq!(read_job(), before);
        }
    }
    execution.take_inputs();
    restarted
        .run_backend_job_cleanup(cleaned.clone())
        .await
        .unwrap();
    restarted.stop_backend_job_recovery().await;
    let outcome = read_job();
    assert_eq!(outcome.state, BackendJobState::Completed);
    assert_eq!(outcome.result, before.result);
    assert_eq!(outcome.input_digest, before.input_digest);
    assert!(outcome.completed_at.is_some());
    // Common cleanup only schedules domain delivery. Drain that scheduler and
    // replay the durable receiver explicitly before asserting Journal retirement.
    job_result_consumers::consume(&restarted, &request.job_id, &current_id).unwrap();
    assert_eq!(
        restarted
            .config_store
            .job_result_handling(api.workspace_id(), &request.job_id, &current_id)
            .unwrap()
            .unwrap()
            .state,
        "completed"
    );
    let settled = read_job();
    assert_eq!(settled.state, outcome.state);
    assert_eq!(settled.completed_at, outcome.completed_at);
    assert_eq!(settled.input_disposition, JobInputDisposition::Reclaimed);
    assert_eq!(settled.result, before.result);
    assert_eq!(settled.input_digest, before.input_digest);
    assert!(settled.completed_at.is_some());
    assert_eq!(read_prior(), prior);
    assert!(
        restarted
            .require_backend_job_attempt_effects_ended(&prior)
            .is_err(),
        "retirement must not synthesize a historical fence"
    );
    assert!(
        restarted
            .store
            .list_backend_job_worker_cleanups(api.workspace_id(), None, 100)
            .unwrap()
            .is_empty()
    );
    restarted.backend_job_recovery.resume_after_test_pause();
    restarted.run_backend_job_cleanup(cleaned).await.unwrap();
    restarted.stop_backend_job_recovery().await;
    job_result_consumers::consume(&restarted, &request.job_id, &current_id).unwrap();
    assert_eq!(read_job(), settled);
    assert!(
        execution.take_inputs().is_empty(),
        "finalization must not resubmit input"
    );
    restarted.stop_backend_job_recovery().await;
}

#[tokio::test]
async fn finalizing_cleanup_commit_survives_terminal_save_failure_and_reopen_without_host_resource()
{
    for success in [true, false] {
        let temp = tempfile::tempdir().unwrap();
        let (api, execution) = test_api_with_recording_backend(temp.path()).await;
        let mut request = recovery_request(if success {
            "finalizing-success"
        } else {
            "finalizing-failure"
        });
        request.serialization_key = Some("finalizing-resource".into());
        let dispatched = api.dispatch_backend_job(&request).unwrap();
        let worker = dispatched.attempt.worker.clone().unwrap();
        assert_eq!(execution.take_inputs().len(), 1);
        seed_worker_session_for_cleanup(temp.path(), &worker);
        api.stop_backend_job_recovery().await;
        let now = Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true);
        let attempt = if success {
            api.store
                .accept_backend_job_result(
                    api.workspace_id(),
                    &worker,
                    &BackendJobResultSubmission {
                        job_id: request.job_id.clone(),
                        attempt_id: dispatched.attempt.attempt_id.clone(),
                        input_digest: dispatched.attempt.input_digest.clone(),
                        result: serde_json::json!({"saved":true}),
                    },
                    &now,
                )
                .unwrap()
                .attempt
        } else {
            api.store
                .finish_backend_job_attempt(
                    api.workspace_id(),
                    &request.job_id,
                    &dispatched.attempt.attempt_id,
                    BackendJobAttemptState::Failed,
                    "deadline",
                    "retained timeout cause",
                    &now,
                )
                .unwrap()
        };
        let accepted = api
            .store
            .get_backend_job(api.workspace_id(), &request.job_id)
            .unwrap()
            .unwrap();
        assert_eq!(accepted.state, BackendJobState::Finalizing);
        assert!(accepted.completed_at.is_none());
        assert!(
            api.store
                .finalize_backend_job(api.workspace_id(), &request.job_id, &now)
                .is_err()
        );
        assert!(
            api.store
                .reserve_backend_job_retry(api.workspace_id(), &request.job_id, &now)
                .is_err()
        );
        api.config_store.with_conn(|conn| {
            conn.execute_batch("CREATE TRIGGER reject_terminal_save BEFORE UPDATE ON backend_jobs WHEN OLD.state='finalizing' AND NEW.state IN ('completed','failed') BEGIN SELECT RAISE(ABORT,'injected terminal save failure'); END;")?;
            Ok(())
        }).unwrap();
        api.backend_job_recovery.resume_after_test_pause();
        assert!(api.schedule_backend_job_worker_cleanup(&attempt));
        // Terminal persistence now precedes administrative deletion. Its injected
        // failure retains the execution fence, but must not claim cleanup success.
        let blocked = wait_for_backend_job_worker_cleanup(
            &api,
            &request.job_id,
            &attempt.attempt_id,
            BackendJobWorkerCleanupState::Failed,
        )
        .await;
        api.stop_backend_job_recovery().await;
        assert!(
            api.require_backend_job_attempt_effects_ended(&blocked)
                .is_ok()
        );
        assert_eq!(
            blocked.worker_cleanup_failure_category.as_deref(),
            Some("backend_job_cleanup_effects_unconfirmed")
        );
        assert!(
            blocked
                .worker_cleanup_failure_detail
                .as_deref()
                .unwrap()
                .contains("injected terminal save failure")
        );
        assert!(blocked.worker_cleanup_completed_at.is_none());
        assert!(api.runtime.worker(&worker).is_ok());
        let unsettled = api
            .store
            .get_backend_job(api.workspace_id(), &request.job_id)
            .unwrap()
            .unwrap();
        assert_eq!(unsettled.state, BackendJobState::Finalizing);
        assert_eq!(unsettled.result, accepted.result);
        assert_eq!(unsettled.failure_detail, accepted.failure_detail);
        assert!(
            api.store
                .find_active_backend_job_for_resource(api.workspace_id(), "finalizing-resource")
                .unwrap()
                .is_some()
        );
        api.config_store
            .with_conn(|conn| {
                conn.execute_batch("DROP TRIGGER reject_terminal_save;")?;
                Ok(())
            })
            .unwrap();
        // Resume the same fenced attempt after the outcome-save fault clears.
        // Only this successful administrative pass may release the Host resource.
        api.backend_job_recovery.resume_after_test_pause();
        api.run_backend_job_cleanup(blocked).await.unwrap();
        api.stop_backend_job_recovery().await;
        let cleaned = api
            .store
            .get_backend_job_attempt(api.workspace_id(), &request.job_id, &attempt.attempt_id)
            .unwrap()
            .unwrap();
        assert_eq!(
            cleaned.worker_cleanup_state,
            Some(BackendJobWorkerCleanupState::Completed)
        );
        assert!(cleaned.worker_cleanup_completed_at.is_some());
        api.require_backend_job_attempt_effects_ended(&cleaned)
            .unwrap();
        job_result_consumers::consume(&api, &request.job_id, &attempt.attempt_id).unwrap();
        let receipt = api
            .config_store
            .job_result_handling(api.workspace_id(), &request.job_id, &attempt.attempt_id)
            .unwrap()
            .unwrap();
        assert_eq!(receipt.state, "completed");
        let committed = api
            .store
            .get_backend_job(api.workspace_id(), &request.job_id)
            .unwrap()
            .unwrap();
        assert_eq!(
            committed.state,
            if success {
                BackendJobState::Completed
            } else {
                BackendJobState::Failed
            }
        );
        assert!(committed.completed_at.is_some());
        assert_eq!(committed.result, accepted.result);
        assert_eq!(committed.failure_detail, accepted.failure_detail);
        // Private fixture interruption after saved cleanup. Runtime storage and the
        // original admission file may now be absent; saved exact fences remain.
        let mut admission = api.config.database_path.as_os_str().to_owned();
        admission.push(".job-host-admission");
        std::fs::remove_dir_all(std::path::PathBuf::from(admission)).unwrap();
        let reopened =
            Arc::new(SqliteWorkspaceStore::open_for_test(&api.config.database_path).unwrap());
        let mut restarted = api.clone();
        restarted.store = reopened.clone();
        restarted.config_store = reopened;
        restarted.backend_job_recovery = Arc::default();
        assert_eq!(
            restarted
                .store
                .list_backend_job_worker_cleanups(api.workspace_id(), None, 100)
                .unwrap()
                .len(),
            0,
            "execution and administrative cleanup settled before reopen"
        );
        restarted
            .run_backend_job_cleanup(cleaned.clone())
            .await
            .unwrap();
        let settled = restarted
            .store
            .get_backend_job(api.workspace_id(), &request.job_id)
            .unwrap()
            .unwrap();
        assert_eq!(
            settled.state,
            if success {
                BackendJobState::Completed
            } else {
                BackendJobState::Failed
            }
        );
        assert!(settled.completed_at.is_some());
        assert_eq!(settled, committed);
        job_result_consumers::consume(&restarted, &request.job_id, &attempt.attempt_id).unwrap();
        assert_eq!(
            restarted
                .config_store
                .job_result_handling(api.workspace_id(), &request.job_id, &attempt.attempt_id,)
                .unwrap()
                .unwrap(),
            receipt
        );
        assert_eq!(settled.result, accepted.result);
        assert_eq!(settled.failure_detail, accepted.failure_detail);
        assert_eq!(settled.request.input, request.input);
        assert!(
            restarted
                .store
                .find_active_backend_job_for_resource(api.workspace_id(), "finalizing-resource")
                .unwrap()
                .is_none()
        );
        assert!(
            restarted
                .store
                .list_backend_job_worker_cleanups(api.workspace_id(), None, 100)
                .unwrap()
                .is_empty()
        );
        let removal_before = cleaned.worker.as_ref().map(|worker| {
            restarted
                .config_store
                .recover_worker_removal_execution(api.workspace_id(), worker)
                .unwrap()
                .map(|saved| {
                    (
                        saved.plan.operation_id,
                        saved.plan.input_fingerprint,
                        saved.plan.state,
                    )
                })
        });
        assert!(restarted.schedule_backend_job_worker_cleanup(&cleaned));
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while restarted
                .backend_job_recovery
                .cleanup_owner_ids()
                .contains(&cleaned.attempt_id)
            {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect(
            "admitted completed-history owner actually returns without its removed Host resource",
        );
        restarted
            .run_backend_job_cleanup(cleaned.clone())
            .await
            .unwrap();
        assert_eq!(
            restarted
                .store
                .get_backend_job(api.workspace_id(), &request.job_id)
                .unwrap()
                .unwrap(),
            committed
        );
        assert_eq!(
            restarted
                .config_store
                .job_result_handling(api.workspace_id(), &request.job_id, &attempt.attempt_id)
                .unwrap()
                .unwrap(),
            receipt
        );
        let removal_after = cleaned.worker.as_ref().map(|worker| {
            restarted
                .config_store
                .recover_worker_removal_execution(api.workspace_id(), worker)
                .unwrap()
                .map(|saved| {
                    (
                        saved.plan.operation_id,
                        saved.plan.input_fingerprint,
                        saved.plan.state,
                    )
                })
        });
        assert_eq!(
            removal_after, removal_before,
            "duplicate admission cannot mint or repeat a removal operation"
        );
        assert!(
            execution.take_inputs().is_empty(),
            "finalization must not rerun saved input"
        );
        restarted.stop_backend_job_recovery().await;
    }
}

// The real Runtime retains the original input acceptance while the substituted
// Controller loses only its provenance list. Common Host drain, fence, outcome,
// receiver receipt and the next same-key reservation remain production code.
#[tokio::test]
async fn normal_stopped_empty_provenance_delivers_timeout_before_failed_management_removal() {
    let temp = tempfile::tempdir().unwrap();
    let (api, execution) = test_api_with_recording_backend(temp.path()).await;
    let mut request = recovery_request("stopped-empty-provenance");
    request.serialization_key = Some("stopped-empty-key".into());
    let dispatched = api.dispatch_backend_job(&request).unwrap();
    let worker = dispatched.attempt.worker.clone().unwrap();
    assert_eq!(execution.take_inputs().len(), 1);
    seed_worker_session_for_cleanup(temp.path(), &worker);
    api.stop_backend_job_recovery().await;
    let failed = api
        .store
        .finish_backend_job_attempt(
            api.workspace_id(),
            &request.job_id,
            &dispatched.attempt.attempt_id,
            BackendJobAttemptState::Failed,
            "deadline_exceeded",
            "Original execution timed out",
            &Utc::now().to_rfc3339(),
        )
        .unwrap();
    // Backend acknowledgement is already retained by Runtime. Losing only the
    // Controller-local list must not undo canonical normal Stopped.
    execution.receipts.lock().unwrap().clear();
    assert_eq!(
        api.runtime
            .stop_worker(&worker, WorkerLifecycleRequest::default())
            .unwrap()
            .state,
        InternalWorkerOperationState::Accepted
    );
    let ended = api
        .runtime
        .backend_job_termination(&worker)
        .unwrap()
        .unwrap();
    assert!(ended.submissions.is_empty());
    api.config_store.with_conn(|conn| {
        conn.execute_batch("CREATE TRIGGER injected_removal_commit_failure BEFORE UPDATE OF state ON worker_removal_operations WHEN NEW.state='succeeded' BEGIN SELECT RAISE(ABORT,'injected administrative receipt failure'); END;")?;
        Ok(())
    }).unwrap();
    api.backend_job_recovery
        .stopping
        .store(false, Ordering::Release);
    // No retry loop in this test: invoke the real cleanup body with its original
    // Host drain and claimed management owner so the injected failure is visible.
    let host_owner = crate::backend_job_host_effects::JobHostOwner::try_from(&failed).unwrap();
    api.backend_job_recovery
        .effects(&host_owner)
        .unwrap()
        .close_admission(&host_owner)
        .unwrap();
    let drain = crate::backend_job_host_effects::JobHostEffects::fence_retained(
        &api.config.database_path,
        &failed,
    )
    .unwrap();
    let history = api
        .store
        .list_backend_job_attempts(api.workspace_id(), &request.job_id)
        .unwrap();
    let (claimed, _) = api
        .store
        .claim_backend_job_worker_cleanup_owned(
            api.workspace_id(),
            &history,
            &failed,
            &Utc::now().to_rfc3339(),
        )
        .unwrap();
    let owner = Mutex::new(None);
    assert!(
        api.cleanup_backend_job_attempt_worker(claimed, &owner, &drain)
            .await
            .is_err()
    );
    drop(drain);
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        api.stop_backend_job_recovery(),
    )
    .await
    .expect("result receiver completion must wake recovery shutdown");
    let settled = api
        .store
        .get_backend_job(api.workspace_id(), &request.job_id)
        .unwrap()
        .unwrap();
    assert_eq!(settled.state, BackendJobState::Failed);
    assert_eq!(
        settled.failure_category.as_deref(),
        Some("deadline_exceeded")
    );
    job_result_consumers::consume(&api, &request.job_id, &failed.attempt_id).unwrap();
    let receipt = api
        .config_store
        .job_result_handling(api.workspace_id(), &request.job_id, &failed.attempt_id)
        .unwrap()
        .unwrap();
    assert_eq!(receipt.state, "completed");
    let removal = api
        .config_store
        .recover_worker_removal_plan(api.workspace_id(), &worker)
        .unwrap()
        .unwrap();
    let mut next = request.clone();
    next.job_id = "next-after-empty-provenance".into();
    assert!(
        !api.store
            .reserve_backend_job(api.workspace_id(), &next, &Utc::now().to_rfc3339())
            .unwrap()
            .resource_reused
    );
    api.config_store
        .with_conn(|conn| {
            conn.execute_batch("DROP TRIGGER injected_removal_commit_failure")?;
            Ok(())
        })
        .unwrap();
    // Reopen Backend storage and resume only the saved administrative operation.
    let reopened =
        Arc::new(SqliteWorkspaceStore::open_for_test(&api.config.database_path).unwrap());
    let mut api = api.clone();
    api.store = reopened.clone();
    api.config_store = reopened;
    api.backend_job_recovery
        .stopping
        .store(false, Ordering::Release);
    let current = api
        .store
        .get_backend_job_attempt(api.workspace_id(), &request.job_id, &failed.attempt_id)
        .unwrap()
        .unwrap();
    api.run_backend_job_cleanup(current).await.unwrap();
    api.stop_backend_job_recovery().await;
    let done = api
        .config_store
        .recover_worker_removal_plan(api.workspace_id(), &worker)
        .unwrap()
        .unwrap();
    assert_eq!(done.operation_id, removal.operation_id);
    assert_eq!(
        done.state,
        crate::retention::WorkerRemovalPlanState::Succeeded
    );
    assert_eq!(
        api.config_store
            .job_result_handling(api.workspace_id(), &request.job_id, &failed.attempt_id)
            .unwrap()
            .unwrap(),
        receipt
    );
    assert!(
        execution.take_inputs().is_empty(),
        "neither outcome delivery nor deletion replayed input"
    );
}
