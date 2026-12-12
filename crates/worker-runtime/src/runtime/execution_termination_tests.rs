// These catalog tests substitute the execution response. The real Controller
// join and fs-store reopen connection is covered in worker_backend tests.
#[test]
fn current_stopped_execution_preserves_incomplete_provenance_without_requiring_it() {
    for unrelated_submission in [false, true] {
        let (runtime, backend) = runtime_and_backend();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let mut request = task_request("accepted original input");
        let mut input = WorkerInput::user("original Job input");
        input.submission_request_id = Some("original-input".into());
        request.initial_input = Some(input);
        let worker = runtime.create_worker(request).unwrap();
        let operation_id = WorkerLifecycleOperationId::new();
        runtime
            .begin_stop_operation(&worker.worker_ref, operation_id)
            .unwrap();
        let mut result = backend.stop_worker_operation(WorkerExecutionStopRequest {
            worker_ref: worker.worker_ref.clone(),
            operation_id,
        });
        let receipt = result.termination.as_mut().unwrap();
        receipt.submissions.clear();
        if unrelated_submission {
            receipt
                .submissions
                .push(crate::execution::WorkerSubmissionAck {
                    outcome: protocol::SubmissionOutcome::Accepted,
                    submission_request_id: "not-the-original-input".into(),
                    submission_id: "other-submission".into(),
                    disposition: protocol::SubmissionDisposition::Started,
                });
        }
        let original = receipt.clone();
        runtime
            .commit_stopped_worker(&worker.worker_ref, operation_id, result)
            .unwrap();
        let token = runtime
            .worker_detail(&worker.worker_ref)
            .unwrap()
            .restore_observation_token
            .unwrap();
        assert_eq!(
            runtime
                .current_stopped_execution(&worker.worker_ref, &token)
                .unwrap(),
            Some(original.clone())
        );
        assert_eq!(
            runtime
                .lock()
                .unwrap()
                .worker(&worker.worker_ref)
                .unwrap()
                .restore_guard
                .execution_termination,
            Some(original)
        );
        // Legacy canonical Stopped may have no retained receipt at all. Do not
        // manufacture a receipt or turn missing provenance into active execution.
        runtime
            .lock()
            .unwrap()
            .worker_mut(&worker.worker_ref)
            .unwrap()
            .restore_guard
            .execution_termination = None;
        assert_eq!(
            runtime
                .current_stopped_execution(&worker.worker_ref, &token)
                .unwrap(),
            None
        );
        assert_eq!(*backend.stop_count.lock().unwrap(), 1);
        assert_eq!(*backend.restore_count.lock().unwrap(), 0);
    }
}

#[test]
fn current_stopped_execution_rejects_active_pending_stop_and_restore() {
    let (runtime, _) = runtime_and_backend();
    runtime.store_config_bundle(test_bundle()).unwrap();
    let worker = runtime
        .create_worker(task_request("lifecycle boundary"))
        .unwrap();
    let token = runtime
        .worker_detail(&worker.worker_ref)
        .unwrap()
        .restore_observation_token
        .unwrap();
    assert!(
        runtime
            .current_stopped_execution(&worker.worker_ref, &token)
            .is_err()
    );
    let request = test_stop_request(&runtime, &worker.worker_ref, "stop-for-current-read");
    runtime
        .coordinate_worker_stop(&worker.worker_ref, request.clone())
        .unwrap();
    let token = runtime
        .worker_detail(&worker.worker_ref)
        .unwrap()
        .restore_observation_token
        .unwrap();
    assert!(
        runtime
            .current_stopped_execution(&worker.worker_ref, &token)
            .is_err()
    );
    runtime
        .stop_worker_request(&worker.worker_ref, request)
        .unwrap();
    let request = runtime.test_restore_request(&worker.worker_ref);
    runtime
        .coordinate_worker_restore_operation(
            &worker.worker_ref,
            runtime_api::WorkerRestoreCoordinationRequest {
                expected_observation_token: request.expected_observation_token,
                request_id: request.request_id,
                preparation: Some(runtime_api::WorkerRestorePreparation::default()),
            },
            None,
        )
        .unwrap();
    let token = runtime
        .worker_detail(&worker.worker_ref)
        .unwrap()
        .restore_observation_token
        .unwrap();
    assert!(
        runtime
            .current_stopped_execution(&worker.worker_ref, &token)
            .is_err()
    );
}

#[test]
fn current_stopped_execution_rejects_a_previous_stopped_generation_and_busy_lifecycle() {
    let (runtime, _) = runtime_and_backend();
    runtime.store_config_bundle(test_bundle()).unwrap();
    let worker = runtime
        .create_worker(task_request("stopped generation"))
        .unwrap();
    runtime.stop_worker(&worker.worker_ref, None).unwrap();
    let old_token = runtime
        .worker_detail(&worker.worker_ref)
        .unwrap()
        .restore_observation_token
        .unwrap();
    runtime
        .restore_worker(
            &worker.worker_ref,
            runtime.test_restore_request(&worker.worker_ref),
        )
        .unwrap();
    runtime.stop_worker(&worker.worker_ref, None).unwrap();
    assert!(
        runtime
            .current_stopped_execution(&worker.worker_ref, &old_token)
            .is_err()
    );
    let token = runtime
        .worker_detail(&worker.worker_ref)
        .unwrap()
        .restore_observation_token
        .unwrap();
    assert!(
        runtime
            .current_stopped_execution(&worker.worker_ref, &token)
            .is_ok()
    );
    let operation_lock = runtime.worker_operation_lock(worker.worker_id).unwrap();
    let guard = operation_lock.lock().unwrap();
    assert!(
        runtime
            .current_stopped_execution(&worker.worker_ref, &token)
            .is_err()
    );
    drop(guard);
    assert!(
        runtime
            .current_stopped_execution(&worker.worker_ref, &token)
            .is_ok()
    );
}

#[test]
fn stopped_execution_action_holds_lifecycle_exclusion_without_holding_runtime_state() {
    let (runtime, _) = runtime_and_backend();
    runtime.store_config_bundle(test_bundle()).unwrap();
    let worker = runtime
        .create_worker(task_request("stopped action"))
        .unwrap();
    runtime.stop_worker(&worker.worker_ref, None).unwrap();
    let token = runtime
        .worker_detail(&worker.worker_ref)
        .unwrap()
        .restore_observation_token
        .unwrap();
    let expected = runtime
        .current_stopped_execution(&worker.worker_ref, &token)
        .unwrap();
    let operation_lock = runtime.worker_operation_lock(worker.worker_id).unwrap();
    let returned = runtime
        .with_current_stopped_execution(&worker.worker_ref, &token, |receipt| {
            assert!(matches!(
                operation_lock.try_lock(),
                Err(std::sync::TryLockError::WouldBlock)
            ));
            let state = runtime
                .inner
                .try_lock()
                .expect("Runtime state must be unlocked during the action");
            assert!(matches!(
                state.worker(&worker.worker_ref).unwrap().execution,
                WorkerExecutionState::Stopped
            ));
            receipt
        })
        .unwrap();
    assert_eq!(returned, expected);
    assert!(
        operation_lock.try_lock().is_ok(),
        "lifecycle exclusion ends with the action"
    );
}

#[test]
fn stop_termination_unknown_save_reconciles_result_without_resuming_stop_before_or_after_reopen() {
    for reconcile_in_process in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let options = crate::fs_store::FsRuntimeStoreOptions::new(dir.path())
            .with_runtime_id("termination-unknown-save");
        let backend = Arc::new(TestExecutionBackend::default());
        let runtime =
            Runtime::with_fs_store_and_execution_backend(options.clone(), backend.clone()).unwrap();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let worker = runtime
            .create_worker(task_request("original receipt"))
            .unwrap();
        let operation_id = WorkerLifecycleOperationId::new();
        runtime
            .begin_stop_operation(&worker.worker_ref, operation_id)
            .unwrap();
        let result = backend.stop_worker_operation(WorkerExecutionStopRequest {
            worker_ref: worker.worker_ref.clone(),
            operation_id,
        });
        let original = result.termination.clone().unwrap();
        runtime_store(&runtime)
            .fail_next_worker_write(crate::fs_store::AtomicWriteFault::AfterRename);
        assert!(matches!(
            runtime.commit_stopped_worker(&worker.worker_ref, operation_id, result),
            Err(RuntimeError::WorkerStopPersistenceFailed { .. })
        ));
        if reconcile_in_process {
            runtime_store(&runtime).fail_next_worker_reconcile_sync();
            assert!(
                runtime.execution_termination(&worker.worker_ref).is_err(),
                "unknown durability must not fall back to the backend's in-memory receipt"
            );
            assert_eq!(
                runtime.execution_termination(&worker.worker_ref).unwrap(),
                Some(original.clone())
            );
            assert_eq!(
                runtime.worker_detail(&worker.worker_ref).unwrap().status,
                WorkerStatus::Stopped
            );
        }
        assert_eq!(
            backend.stop_operation_ids.lock().unwrap().as_slice(),
            &[operation_id]
        );
        drop(runtime);
        drop(backend);
        let backend = Arc::new(
            crate::worker_backend::WorkerRuntimeExecutionBackend::new(
                crate::worker_backend::ProfileRuntimeWorkerFactory::new(
                    dir.path().join("no-launch"),
                ),
            )
            .unwrap(),
        );
        let reopened = Runtime::with_fs_store_and_execution_backend(options, backend).unwrap();
        assert_eq!(
            reopened.execution_termination(&worker.worker_ref).unwrap(),
            Some(original)
        );
        assert!(!dir.path().join("no-launch").exists());
    }
}

#[test]
fn stop_termination_rejects_missing_wrong_operation_run_worker_and_feature_failure() {
    for invalid in ["missing", "operation", "execution", "worker", "feature"] {
        let (runtime, backend) = runtime_and_backend();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let worker = runtime.create_worker(task_request(invalid)).unwrap();
        let operation_id = WorkerLifecycleOperationId::new();
        runtime
            .begin_stop_operation(&worker.worker_ref, operation_id)
            .unwrap();
        let mut result = backend.stop_worker_operation(WorkerExecutionStopRequest {
            worker_ref: worker.worker_ref.clone(),
            operation_id,
        });
        match invalid {
            "missing" => result.termination = None,
            "operation" => {
                result.termination.as_mut().unwrap().stop_operation_id =
                    WorkerLifecycleOperationId::new()
            }
            "execution" => result.execution_id = Some(uuid::Uuid::now_v7()),
            "worker" => {
                result.termination.as_mut().unwrap().worker_ref = WorkerRef::new(WorkerId::now_v7())
            }
            "feature" => result.termination.as_mut().unwrap().feature_failures.push(
                crate::execution::WorkerFeatureShutdownFailure {
                    category: worker::hook::HookErrorCategory::Timeout,
                    diagnostic: "Feature did not terminate".into(),
                },
            ),
            _ => unreachable!(),
        }
        assert!(
            runtime
                .commit_stopped_worker(&worker.worker_ref, operation_id, result)
                .is_err(),
            "{invalid}"
        );
        assert!(
            runtime
                .execution_termination(&worker.worker_ref)
                .unwrap()
                .is_none(),
            "{invalid}"
        );
        assert!(
            runtime
                .lock()
                .unwrap()
                .worker(&worker.worker_ref)
                .unwrap()
                .pending_stop()
                .is_none(),
            "{invalid}"
        );
    }
}

#[test]
fn stop_termination_cleanup_error_settles_execution_without_resuming_stop_or_overwriting_receipt() {
    let dir = tempfile::tempdir().unwrap();
    let options = crate::fs_store::FsRuntimeStoreOptions::new(dir.path())
        .with_runtime_id("termination-cleanup");
    let backend = Arc::new(TestExecutionBackend::default());
    let runtime =
        Runtime::with_fs_store_and_execution_backend(options.clone(), backend.clone()).unwrap();
    runtime.store_config_bundle(test_bundle()).unwrap();
    let worker = runtime
        .create_worker(task_request("cleanup failed"))
        .unwrap();
    let operation_id = WorkerLifecycleOperationId::new();
    runtime
        .begin_stop_operation(&worker.worker_ref, operation_id)
        .unwrap();
    let mut result = backend.stop_worker_operation(WorkerExecutionStopRequest {
        worker_ref: worker.worker_ref.clone(),
        operation_id,
    });
    result.outcome = crate::execution::WorkerExecutionOutcome::Errored;
    result.message = Some("artifact cleanup failed after scope join".into());
    let original = result.termination.clone().unwrap();
    assert!(
        matches!(runtime.commit_stopped_worker(&worker.worker_ref, operation_id, result.clone()),
        Err(RuntimeError::WorkerExecutionRejected { result: rejected, .. }) if rejected == result)
    );
    assert_eq!(
        runtime.execution_termination(&worker.worker_ref).unwrap(),
        Some(original.clone())
    );
    let mut changed = result.clone();
    changed
        .termination
        .as_mut()
        .unwrap()
        .submissions
        .push(crate::execution::WorkerSubmissionAck {
            outcome: protocol::SubmissionOutcome::Accepted,
            submission_request_id: "not-original".into(),
            submission_id: "other".into(),
            disposition: protocol::SubmissionDisposition::Started,
        });
    assert!(matches!(
        runtime.commit_stopped_worker(&worker.worker_ref, operation_id, changed),
        Err(RuntimeError::InvalidRequest(_))
    ));
    assert_eq!(
        runtime.execution_termination(&worker.worker_ref).unwrap(),
        Some(original.clone())
    );
    drop(runtime);
    let backend = Arc::new(
        crate::worker_backend::WorkerRuntimeExecutionBackend::new(
            crate::worker_backend::ProfileRuntimeWorkerFactory::new(dir.path().join("no-launch")),
        )
        .unwrap(),
    );
    let reopened = Runtime::with_fs_store_and_execution_backend(options, backend).unwrap();
    assert_eq!(
        reopened.execution_termination(&worker.worker_ref).unwrap(),
        Some(original)
    );
    assert!(
        reopened
            .lock()
            .unwrap()
            .worker(&worker.worker_ref)
            .unwrap()
            .pending_stop()
            .is_none()
    );
    assert_eq!(
        reopened.worker_detail(&worker.worker_ref).unwrap().status,
        WorkerStatus::Stopped
    );
}

#[test]
fn stopped_execution_does_not_roll_back_after_failed_or_unknown_result_save() {
    for fault in [
        crate::fs_store::AtomicWriteFault::BeforeRename,
        crate::fs_store::AtomicWriteFault::AfterRename,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let options = FsRuntimeStoreOptions::new(dir.path()).with_runtime_id("stopped-save-fault");
        let backend = Arc::new(TestExecutionBackend::default());
        let runtime =
            Runtime::with_fs_store_and_execution_backend(options.clone(), backend.clone()).unwrap();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let worker = runtime
            .create_worker(task_request("joined before save fault"))
            .unwrap();
        let request = test_stop_request(&runtime, &worker.worker_ref, "result-save-fault");
        runtime
            .coordinate_worker_stop(&worker.worker_ref, request.clone())
            .unwrap();
        let operation_id = runtime
            .lock()
            .unwrap()
            .worker(&worker.worker_ref)
            .unwrap()
            .pending_stop()
            .unwrap()
            .operation_id;
        let result = backend.stop_worker_operation(WorkerExecutionStopRequest {
            worker_ref: worker.worker_ref.clone(),
            operation_id,
        });
        let termination = result.termination.clone().unwrap();
        runtime_store(&runtime).fail_next_worker_write(fault);
        let error = runtime
            .commit_stopped_worker(&worker.worker_ref, operation_id, result)
            .unwrap_err();
        let RuntimeError::WorkerStopPersistenceFailed { result, source, .. } = &error else {
            panic!("termination and persistence must both be returned")
        };
        assert_eq!(result.termination, Some(termination));
        assert!(matches!(
            source.as_ref(),
            RuntimeError::StoreIo { .. } | RuntimeError::StoreCommitOutcomeUnknown { .. }
        ));
        assert_eq!(
            runtime.worker_detail(&worker.worker_ref).unwrap().status,
            WorkerStatus::Stopped
        );
        assert!(
            runtime
                .lock()
                .unwrap()
                .worker(&worker.worker_ref)
                .unwrap()
                .pending_stop()
                .is_none()
        );
        assert_eq!(*backend.stop_count.lock().unwrap(), 1);
        let outcome = runtime
            .worker_stop_outcome(&worker.worker_ref, request.clone())
            .unwrap();
        if matches!(fault, crate::fs_store::AtomicWriteFault::BeforeRename) {
            assert!(matches!(
                outcome,
                crate::catalog::WorkerStopOutcome::Failed {
                    cause: RuntimeControlCause::StopTerminatedPersistenceFailed
                }
            ));
            assert!(matches!(
                runtime.stop_worker_request(&worker.worker_ref, request),
                Err(RuntimeError::StopRequestFailed {
                    cause: RuntimeControlCause::StopTerminatedPersistenceFailed,
                    ..
                })
            ));
        } else {
            assert!(matches!(
                outcome,
                crate::catalog::WorkerStopOutcome::Stopped { .. }
            ));
            assert!(
                runtime
                    .stop_worker_request(&worker.worker_ref, request)
                    .unwrap()
                    .replayed
            );
        }
        assert_eq!(*backend.stop_count.lock().unwrap(), 1);
        drop(runtime);
        let restarted_backend = Arc::new(TestExecutionBackend::default());
        let reopened =
            Runtime::with_fs_store_and_execution_backend(options, restarted_backend.clone())
                .unwrap();
        assert!(
            reopened
                .lock()
                .unwrap()
                .worker(&worker.worker_ref)
                .unwrap()
                .pending_stop()
                .is_none()
        );
        assert_eq!(*restarted_backend.stop_count.lock().unwrap(), 0);
        assert_eq!(*restarted_backend.restore_count.lock().unwrap(), 0);
    }
}
