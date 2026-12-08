// Runtime entrypoints, the production FsRuntimeStore and reopen are connected here.
// Only the execution backend is substituted; no live Worker or environment is used.
use super::*;
use crate::execution::WorkerExecutionOutcome;
use runtime_api::{WorkerCancelOutcome as O, WorkerCancelRequest, WorkerCancelStage as S};

fn fixture() -> (
    tempfile::TempDir,
    crate::fs_store::FsRuntimeStoreOptions,
    Runtime,
    Arc<TestExecutionBackend>,
    WorkerRef,
) {
    let temp = tempfile::tempdir().unwrap();
    let options = crate::fs_store::FsRuntimeStoreOptions::new(temp.path().join("runtime"))
        .with_runtime_id("cancel-test");
    let backend = Arc::new(TestExecutionBackend::default());
    let runtime =
        Runtime::with_fs_store_and_execution_backend(options.clone(), backend.clone()).unwrap();
    runtime.store_config_bundle(test_bundle()).unwrap();
    let worker = runtime
        .create_worker_scoped(
            &scope("workspace-a", "server-a"),
            scoped_task_request("cancel", "workspace-a"),
        )
        .unwrap();
    (temp, options, runtime, backend, worker.worker_ref)
}

fn request(runtime: &Runtime, worker: &WorkerRef, id: &str) -> WorkerCancelRequest {
    WorkerCancelRequest {
        request_id: id.into(),
        expected_observation_token: runtime
            .lock()
            .unwrap()
            .worker(worker)
            .unwrap()
            .restore_guard
            .observation_token
            .clone(),
        reason: Some("cancel this run".into()),
    }
}

fn persisted_result(
    options: &crate::fs_store::FsRuntimeStoreOptions,
    worker: &WorkerRef,
    id: &str,
) -> serde_json::Value {
    let path = options
        .root
        .join("workers")
        .join(worker.worker_id.to_string())
        .join("worker.json");
    let document: serde_json::Value =
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    document["cancel_results"][id].clone()
}

#[test]
fn cancel_result_survives_restart_and_exact_replay_precedes_current_observation() {
    let (_temp, options, runtime, backend, worker) = fixture();
    let request = request(&runtime, &worker, "accepted");
    let unknown = runtime
        .worker_cancel_outcome(&worker, request.clone())
        .unwrap();
    assert_eq!(unknown.outcome, O::NotFound);
    assert_eq!(backend.cancel_count.load(Ordering::SeqCst), 0);
    let result = runtime
        .cancel_worker_operation(&worker, request.clone())
        .unwrap();
    assert!(matches!(&result.outcome, O::Accepted { command: Some(_) }));
    assert!(!result.replayed);
    assert_eq!(backend.cancel_count.load(Ordering::SeqCst), 1);
    assert_eq!(
        persisted_result(&options, &worker, "accepted")["request"],
        serde_json::to_value(&request).unwrap()
    );
    let replay = runtime
        .cancel_worker_operation(&worker, request.clone())
        .unwrap();
    assert!(replay.replayed);
    assert_eq!(replay.outcome, result.outcome);
    assert_eq!(backend.cancel_count.load(Ordering::SeqCst), 1);
    runtime.stop_worker(&worker, None).unwrap();
    assert_ne!(
        runtime
            .lock()
            .unwrap()
            .worker(&worker)
            .unwrap()
            .restore_guard
            .observation_token,
        request.expected_observation_token
    );
    assert_eq!(
        runtime
            .cancel_worker_operation(&worker, request.clone())
            .unwrap()
            .outcome,
        result.outcome
    );
    drop(runtime);

    let backend = Arc::new(TestExecutionBackend::default());
    let reopened = Runtime::with_fs_store_and_execution_backend(options, backend.clone()).unwrap();
    // Startup may restore execution and rotate the observation. The historical
    // request still replays and is not a cancellation of that restored execution.
    let replay = reopened
        .cancel_worker_operation_scoped(&scope("workspace-a", "server-a"), &worker, request.clone())
        .unwrap();
    assert!(replay.replayed);
    assert_eq!(replay.outcome, result.outcome);
    assert_eq!(
        reopened.worker_cancel_outcome(&worker, request).unwrap(),
        replay
    );
    assert_eq!(backend.cancel_count.load(Ordering::SeqCst), 0);
}

#[test]
fn cancel_retains_typed_rejection_and_unknown_command_evidence_without_raw_diagnostics() {
    let mut invalid_state = WorkerExecutionResult::accepted(WorkerExecutionOperation::Cancel);
    invalid_state.command = Some(protocol::WorkerCommandResult::Acknowledged {
        acknowledgement: protocol::WorkerCommandAcknowledgement {
            command_id: 41,
            command: protocol::WorkerCommandKind::Cancel,
            disposition: protocol::WorkerCommandDisposition::InvalidState,
            state: protocol::WorkerStateSnapshot::initial(),
        },
    });
    let mut rejected_after_backend_error = invalid_state.clone();
    rejected_after_backend_error.outcome = WorkerExecutionOutcome::Errored;
    rejected_after_backend_error.control_cause = Some(RuntimeControlCause::TransportFailed);
    let mut unrelated_ack = invalid_state.clone();
    if let Some(protocol::WorkerCommandResult::Acknowledged { acknowledgement }) =
        &mut unrelated_ack.command
    {
        acknowledgement.command = protocol::WorkerCommandKind::Compact;
    }
    let mut timeout = WorkerExecutionResult::errored(
        WorkerExecutionOperation::Cancel,
        "private-runtime-diagnostic",
    );
    timeout.command = Some(protocol::WorkerCommandResult::Unconfirmed {
        command: protocol::WorkerCommandKind::Cancel,
        command_id: Some(42),
        delivery: protocol::WorkerCommandDelivery::Enqueued,
        reason: protocol::WorkerCommandObservationFailure::TimedOut,
    });
    let no_live = WorkerExecutionResult::rejected(
        WorkerExecutionOperation::Cancel,
        "private-runtime-diagnostic",
    )
    .with_control_cause(RuntimeControlCause::ExecutionUnavailable);
    for (configured, unconfirmed, cause, stage) in [
        (
            invalid_state,
            false,
            RuntimeControlCause::CommandInvalidState,
            S::ControllerAdmission,
        ),
        (
            rejected_after_backend_error,
            false,
            RuntimeControlCause::CommandInvalidState,
            S::ControllerAdmission,
        ),
        (
            unrelated_ack,
            true,
            RuntimeControlCause::ResultUnavailable,
            S::CommandObservation,
        ),
        (
            timeout,
            true,
            RuntimeControlCause::CommandAcknowledgementTimedOut,
            S::CommandObservation,
        ),
        (
            no_live,
            false,
            RuntimeControlCause::ExecutionUnavailable,
            S::ExecutionLookup,
        ),
        (
            WorkerExecutionResult::accepted(WorkerExecutionOperation::Cancel),
            true,
            RuntimeControlCause::ResultUnavailable,
            S::CommandObservation,
        ),
    ] {
        let (_temp, options, runtime, backend, worker) = fixture();
        *backend.cancel_result.lock().unwrap() = Some(configured);
        let request = request(&runtime, &worker, "classified");
        let result = runtime
            .cancel_worker_operation(&worker, request.clone())
            .unwrap();
        match &result.outcome {
            O::Rejected {
                cause: actual,
                stage: actual_stage,
                ..
            } if !unconfirmed => {
                assert_eq!((*actual, *actual_stage), (cause, stage));
            }
            O::Unconfirmed {
                cause: actual,
                stage: actual_stage,
                ..
            } if unconfirmed => {
                assert_eq!((*actual, *actual_stage), (cause, stage));
            }
            other => panic!("unexpected Cancel settlement: {other:?}"),
        }
        let saved = persisted_result(&options, &worker, "classified");
        assert_eq!(
            saved["outcome"],
            serde_json::to_value(&result.outcome).unwrap()
        );
        assert!(!saved.to_string().contains("private-runtime-diagnostic"));
        drop(runtime);
        let backend = Arc::new(TestExecutionBackend::default());
        let reopened =
            Runtime::with_fs_store_and_execution_backend(options, backend.clone()).unwrap();
        assert_eq!(
            reopened
                .worker_cancel_outcome(&worker, request.clone())
                .unwrap()
                .outcome,
            result.outcome
        );
        assert_eq!(
            reopened
                .cancel_worker_operation(&worker, request)
                .unwrap()
                .outcome,
            result.outcome
        );
        assert_eq!(backend.cancel_count.load(Ordering::SeqCst), 0);
    }
}

#[test]
fn cancel_initial_write_failure_does_not_dispatch_and_uncertain_admission_only_replays_unknown() {
    for fault in [
        crate::fs_store::AtomicWriteFault::BeforeRename,
        crate::fs_store::AtomicWriteFault::AfterRename,
    ] {
        let (_temp, options, runtime, backend, worker) = fixture();
        let request = request(&runtime, &worker, "admission-write");
        runtime_store(&runtime).fail_next_worker_write(fault);
        assert!(
            runtime
                .cancel_worker_operation(&worker, request.clone())
                .is_err()
        );
        assert_eq!(backend.cancel_count.load(Ordering::SeqCst), 0);
        let outcome = runtime
            .worker_cancel_outcome(&worker, request.clone())
            .unwrap();
        if fault == crate::fs_store::AtomicWriteFault::BeforeRename {
            assert_eq!(outcome.outcome, O::NotFound);
        } else {
            assert!(matches!(
                outcome.outcome,
                O::Unconfirmed {
                    cause: RuntimeControlCause::ResultUnavailable,
                    stage: S::Admission,
                    command: None
                }
            ));
            let replay = runtime
                .cancel_worker_operation(&worker, request.clone())
                .unwrap();
            assert!(replay.replayed);
            assert_eq!(backend.cancel_count.load(Ordering::SeqCst), 0);
        }
        drop(runtime);
        let reopened = Runtime::with_fs_store(options).unwrap();
        assert_eq!(
            reopened
                .worker_cancel_outcome(&worker, request)
                .unwrap()
                .outcome,
            outcome.outcome
        );
    }
}

#[test]
fn cancel_failed_final_recording_returns_observed_ack_separately_from_durable_unknown() {
    for disposition in [
        protocol::WorkerCommandDisposition::Accepted,
        protocol::WorkerCommandDisposition::InvalidState,
    ] {
        let (_temp, options, runtime, backend, worker) = fixture();
        let request = request(&runtime, &worker, "result-write");
        let command = protocol::WorkerCommandResult::Acknowledged {
            acknowledgement: protocol::WorkerCommandAcknowledgement {
                command_id: 42,
                command: protocol::WorkerCommandKind::Cancel,
                disposition,
                state: protocol::WorkerStateSnapshot::initial(),
            },
        };
        let mut configured = WorkerExecutionResult::accepted(WorkerExecutionOperation::Cancel);
        configured.command = Some(command.clone());
        *backend.cancel_result.lock().unwrap() = Some(configured);
        let store = runtime_store(&runtime);
        *backend.before_cancel_result.lock().unwrap() = Some(Box::new(move || {
            store.fail_next_worker_write(crate::fs_store::AtomicWriteFault::BeforeRename);
        }));
        let observed = runtime
            .cancel_worker_operation(&worker, request.clone())
            .unwrap();
        assert_eq!(
            observed.recording_failure,
            Some(RuntimeControlCause::PersistenceFailed)
        );
        match &observed.outcome {
            O::Accepted { command: actual }
                if disposition == protocol::WorkerCommandDisposition::Accepted =>
            {
                assert_eq!(actual.as_ref(), Some(&command))
            }
            O::Rejected {
                command: actual,
                cause: RuntimeControlCause::CommandInvalidState,
                ..
            } if disposition == protocol::WorkerCommandDisposition::InvalidState => {
                assert_eq!(actual.as_ref(), Some(&command))
            }
            other => panic!("observed acknowledgement was erased: {other:?}"),
        }
        assert_eq!(
            serde_json::from_value::<runtime_api::WorkerCancelResult>(
                serde_json::to_value(&observed).unwrap()
            )
            .unwrap(),
            observed
        );
        let replay = runtime
            .cancel_worker_operation(&worker, request.clone())
            .unwrap();
        assert!(matches!(
            replay.outcome,
            O::Unconfirmed {
                command: None,
                stage: S::Admission,
                ..
            }
        ));
        assert!(replay.replayed);
        assert_eq!(replay.recording_failure, None);
        assert_eq!(backend.cancel_count.load(Ordering::SeqCst), 1);
        let mut later = request.clone();
        later.request_id = "explicit-later-operation".into();
        assert!(
            !runtime
                .cancel_worker_operation(&worker, later)
                .unwrap()
                .replayed
        );
        assert_eq!(
            runtime
                .worker_cancel_outcome(&worker, request.clone())
                .unwrap(),
            replay
        );
        assert_eq!(backend.cancel_count.load(Ordering::SeqCst), 2);
        drop(runtime);
        let backend = Arc::new(TestExecutionBackend::default());
        let reopened =
            Runtime::with_fs_store_and_execution_backend(options, backend.clone()).unwrap();
        assert_eq!(
            reopened
                .worker_cancel_outcome(&worker, request.clone())
                .unwrap(),
            replay
        );
        assert_eq!(
            reopened.cancel_worker_operation(&worker, request).unwrap(),
            replay
        );
        assert_eq!(backend.cancel_count.load(Ordering::SeqCst), 0);
    }
}

#[test]
fn cancel_uncertain_final_write_is_reconciled_from_the_saved_result_without_dispatch() {
    let (_temp, options, runtime, backend, worker) = fixture();
    let request = request(&runtime, &worker, "uncertain-result-write");
    let store = runtime_store(&runtime);
    *backend.before_cancel_result.lock().unwrap() = Some(Box::new(move || {
        store.fail_next_worker_write(crate::fs_store::AtomicWriteFault::AfterRename);
    }));
    let observed = runtime
        .cancel_worker_operation(&worker, request.clone())
        .unwrap();
    assert_eq!(
        observed.recording_failure,
        Some(RuntimeControlCause::PersistenceOutcomeUnknown)
    );
    assert!(matches!(
        &observed.outcome,
        O::Accepted { command: Some(_) }
    ));
    assert_eq!(backend.cancel_count.load(Ordering::SeqCst), 1);
    let saved = runtime
        .worker_cancel_outcome(&worker, request.clone())
        .unwrap();
    assert!(saved.replayed);
    assert!(matches!(&saved.outcome, O::Accepted { command: Some(_) }));
    assert_eq!(
        runtime
            .cancel_worker_operation(&worker, request.clone())
            .unwrap(),
        saved
    );
    assert_eq!(backend.cancel_count.load(Ordering::SeqCst), 1);
    drop(runtime);
    let reopened = Runtime::with_fs_store(options).unwrap();
    assert_eq!(
        reopened.worker_cancel_outcome(&worker, request).unwrap(),
        saved
    );
}

#[test]
fn cancel_scope_identity_and_observation_rejections_do_not_leak_or_dispatch() {
    let (_temp, _options, runtime, backend, worker) = fixture();
    let request = request(&runtime, &worker, "namespaced");
    for wrong in [
        scope("workspace-b", "server-a"),
        scope("workspace-a", "server-b"),
    ] {
        assert!(
            runtime
                .worker_cancel_outcome_scoped(&wrong, &worker, request.clone())
                .is_err()
        );
        assert!(
            runtime
                .cancel_worker_operation_scoped(&wrong, &worker, request.clone())
                .is_err()
        );
    }
    let mut stale = request.clone();
    stale.expected_observation_token = "not-the-observation".into();
    assert!(matches!(
        runtime.cancel_worker_operation(&worker, stale),
        Err(RuntimeError::CancelObservationStale { .. })
    ));
    assert_eq!(backend.cancel_count.load(Ordering::SeqCst), 0);
    let result = runtime
        .cancel_worker_operation(&worker, request.clone())
        .unwrap();
    for wrong in [
        scope("workspace-b", "server-a"),
        scope("workspace-a", "server-b"),
    ] {
        assert!(
            runtime
                .worker_cancel_outcome_scoped(&wrong, &worker, request.clone())
                .is_err()
        );
        assert!(
            runtime
                .cancel_worker_operation_scoped(&wrong, &worker, request.clone())
                .is_err()
        );
    }
    for field in ["reason", "observation"] {
        let mut changed = request.clone();
        if field == "reason" {
            changed.reason = None;
        } else {
            changed.expected_observation_token = "different".into();
        }
        assert!(matches!(
            runtime.cancel_worker_operation(&worker, changed.clone()),
            Err(RuntimeError::CancelRequestConflict { .. })
        ));
        assert!(matches!(
            runtime.worker_cancel_outcome(&worker, changed),
            Err(RuntimeError::CancelRequestConflict { .. })
        ));
    }
    let second = runtime
        .create_worker_scoped(
            &scope("workspace-a", "server-a"),
            scoped_task_request("second", "workspace-a"),
        )
        .unwrap();
    // A key is namespaced by Worker identity, not by a Runtime-global ledger.
    assert_eq!(
        runtime
            .worker_cancel_outcome(&second.worker_ref, request.clone())
            .unwrap()
            .outcome,
        O::NotFound
    );
    assert_eq!(
        runtime
            .worker_cancel_outcome(&worker, request)
            .unwrap()
            .outcome,
        result.outcome
    );
    assert_eq!(backend.cancel_count.load(Ordering::SeqCst), 1);
}

#[test]
fn cancel_capacity_refuses_new_admission_without_evicting_replay_evidence() {
    let (_temp, _options, runtime, backend, worker) = fixture();
    let first = request(&runtime, &worker, "retained-0");
    let accepted = runtime
        .cancel_worker_operation(&worker, first.clone())
        .unwrap();
    {
        let mut state = runtime.lock().unwrap();
        let mut candidate = state.worker(&worker).unwrap().clone();
        for index in 1..cancel::CANCEL_RESULT_CAPACITY {
            let mut request = first.clone();
            request.request_id = format!("retained-{index}");
            candidate.cancel_results.insert(
                request.request_id.clone(),
                CancelRequestResult {
                    request,
                    outcome: accepted.outcome.clone(),
                },
            );
        }
        state.persist_worker_record_with_fence(&candidate).unwrap();
        state.workers.insert(worker.worker_id, candidate);
    }
    let mut extra = first.clone();
    extra.request_id = "beyond-capacity".into();
    assert!(matches!(
        runtime.cancel_worker_operation(&worker, extra),
        Err(RuntimeError::CancelResultCapacity { .. })
    ));
    assert_eq!(
        runtime
            .cancel_worker_operation(&worker, first)
            .unwrap()
            .outcome,
        accepted.outcome
    );
    assert_eq!(backend.cancel_count.load(Ordering::SeqCst), 1);
}

#[test]
fn cancel_stopped_worker_records_noop_without_claiming_controller_admission() {
    let (_temp, options, runtime, backend, worker) = fixture();
    runtime.stop_worker(&worker, None).unwrap();
    let request = request(&runtime, &worker, "already-stopped");
    let result = runtime
        .cancel_worker_operation(&worker, request.clone())
        .unwrap();
    assert_eq!(result.outcome, O::AlreadyStopped);
    assert!(!result.replayed);
    assert_eq!(backend.cancel_count.load(Ordering::SeqCst), 0);
    assert_eq!(
        runtime
            .cancel_worker_operation(&worker, request.clone())
            .unwrap()
            .outcome,
        O::AlreadyStopped
    );
    drop(runtime);
    let backend = Arc::new(TestExecutionBackend::default());
    let reopened = Runtime::with_fs_store_and_execution_backend(options, backend.clone()).unwrap();
    let replay = reopened
        .worker_cancel_outcome(&worker, request.clone())
        .unwrap();
    assert!(replay.replayed);
    assert_eq!(replay.outcome, O::AlreadyStopped);
    assert_eq!(
        reopened.cancel_worker_operation(&worker, request).unwrap(),
        replay
    );
    assert_eq!(backend.cancel_count.load(Ordering::SeqCst), 0);
}

#[test]
fn cancel_direct_call_bounds_and_controls_fail_before_dispatch() {
    let (_temp, _options, runtime, backend, worker) = fixture();
    let valid = request(&runtime, &worker, "bounded");
    for field in ["request_id", "observation", "reason"] {
        for invalid in [
            "x".repeat(513),
            "contains\ncontrol".into(),
            "nul\0control".into(),
            "unicode\u{85}control".into(),
        ] {
            let mut request = valid.clone();
            match field {
                "request_id" => request.request_id = invalid,
                "observation" => request.expected_observation_token = invalid,
                _ => request.reason = Some(invalid),
            }
            assert!(matches!(
                runtime.cancel_worker_operation(&worker, request.clone()),
                Err(RuntimeError::InvalidRequest(_))
            ));
            assert!(matches!(
                runtime.worker_cancel_outcome(&worker, request),
                Err(RuntimeError::InvalidRequest(_))
            ));
        }
    }
    assert_eq!(backend.cancel_count.load(Ordering::SeqCst), 0);
}
