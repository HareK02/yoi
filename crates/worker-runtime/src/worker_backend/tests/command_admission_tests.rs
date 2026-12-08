//! Real Runtime backend + Controller admission and MockClient outside the tested
//! boundary. Runtime observation is deliberately stale; no live services are used.
//! Owner-cause cases also drive the adapter with isolated acknowledgement futures
//! and round-trip execution results without creating Controllers or durable ledgers.

use super::*;
use protocol::control_failure::RuntimeControlCause as C;
use protocol::{WorkerCommandDisposition as D, WorkerCommandKind as K, WorkerCommandResult as R};

fn execution_error(result: WorkerExecutionResult) -> crate::error::RuntimeError {
    crate::error::RuntimeError::WorkerExecutionRejected {
        worker_id: protocol::WorkerId::now_v7(),
        operation: result.operation,
        outcome: result.outcome,
        message: result.message_or_default(),
        result,
    }
}

#[test]
fn cancel_without_live_execution_retains_owner_cause_without_command() {
    let root = tempfile::tempdir().unwrap();
    let backend =
        WorkerRuntimeExecutionBackend::new(ProfileRuntimeWorkerFactory::new(root.path())).unwrap();
    let worker = WorkerRef::new(protocol::WorkerId::now_v7());
    let result = backend.cancel_worker(&worker);
    assert_eq!(
        result.outcome,
        crate::execution::WorkerExecutionOutcome::Rejected
    );
    assert_eq!(result.control_cause, Some(C::ExecutionUnavailable));
    assert!(result.command.is_none());
    assert!(result.execution_id.is_none());
    let wire = serde_json::to_value(&result).unwrap();
    assert_eq!(wire["control_cause"], "execution_unavailable");
    assert!(wire.get("command").is_none());
    let restored = serde_json::from_value::<WorkerExecutionResult>(wire).unwrap();
    assert_eq!(
        execution_error(restored).control_cause(),
        C::ExecutionUnavailable
    );
}

#[test]
fn command_admission_causes_survive_owner_and_error_boundaries() {
    let root = tempfile::tempdir().unwrap();
    let backend =
        WorkerRuntimeExecutionBackend::new(ProfileRuntimeWorkerFactory::new(root.path())).unwrap();
    for (disposition, cause) in [
        (D::Accepted, None),
        (D::InvalidState, Some(C::CommandInvalidState)),
        (D::StaleCommandId, Some(C::CommandIdStale)),
        (D::Conflict, Some(C::CommandConflict)),
    ] {
        let acknowledgement = protocol::WorkerCommandAcknowledgement {
            command_id: 17,
            command: K::Cancel,
            disposition,
            state: protocol::WorkerStateSnapshot::initial(),
        };
        let expected = R::Acknowledged {
            acknowledgement: acknowledgement.clone(),
        };
        let result = backend.wait_for_command(
            WorkerExecutionOperation::Cancel,
            K::Cancel,
            Some(17),
            async move { Ok(acknowledgement) },
        );
        assert_eq!(result.control_cause, cause);
        assert_eq!(result.command, Some(expected.clone()));
        assert_eq!(result.is_accepted(), disposition == D::Accepted);
        if let Some(cause) = cause {
            let restored = serde_json::from_value::<WorkerExecutionResult>(
                serde_json::to_value(&result).unwrap(),
            )
            .unwrap();
            let error = execution_error(restored);
            assert_eq!(error.control_cause(), cause);
            assert_eq!(error.command_result(), Some(&expected));
            let mut without_owner_cause = result;
            without_owner_cause.control_cause = None;
            assert_eq!(execution_error(without_owner_cause).control_cause(), cause);
        }
    }
}

#[test]
fn unconfirmed_command_causes_preserve_unknown_and_original_evidence() {
    use error_contract::FailureCause;
    use protocol::{WorkerCommandDelivery as Delivery, WorkerCommandObservationFailure as F};
    for (reason, cause) in [
        (F::TimedOut, C::CommandAcknowledgementTimedOut),
        (F::SendFailed, C::CommandSendFailed),
        (F::Closed, C::ResultUnavailable),
        (F::Lagged, C::ResultUnavailable),
    ] {
        for command_id in [None, Some(42)] {
            let evidence = R::Unconfirmed {
                command: K::Cancel,
                command_id,
                delivery: Delivery::Unknown,
                reason,
            };
            let result =
                command_execution_result(WorkerExecutionOperation::Cancel, evidence.clone());
            assert_eq!(
                result.outcome,
                crate::execution::WorkerExecutionOutcome::Errored
            );
            let error = execution_error(result);
            assert_eq!(error.control_cause(), cause);
            assert_eq!(
                error.control_cause().identity().category,
                error_contract::Category::Unknown
            );
            assert_eq!(error.command_result(), Some(&evidence));
        }
    }
}

#[test]
fn missing_or_mismatched_acknowledgement_is_unknown_not_rejection() {
    for command in [
        None,
        Some(R::Acknowledged {
            acknowledgement: protocol::WorkerCommandAcknowledgement {
                command_id: 17,
                command: K::Pause,
                disposition: D::InvalidState,
                state: protocol::WorkerStateSnapshot::initial(),
            },
        }),
    ] {
        let mut result = WorkerExecutionResult::accepted(WorkerExecutionOperation::Cancel);
        result.command = command.clone();
        result.require_command_acknowledgement(K::Cancel);
        assert_eq!(
            result.outcome,
            crate::execution::WorkerExecutionOutcome::Errored
        );
        let error = execution_error(result);
        assert_eq!(error.control_cause(), C::ResultUnavailable);
        assert_eq!(error.command_result(), command.as_ref());
    }
}

#[test]
fn undelivered_command_retains_known_delivery_failure() {
    let root = tempfile::tempdir().unwrap();
    let backend =
        WorkerRuntimeExecutionBackend::new(ProfileRuntimeWorkerFactory::new(root.path())).unwrap();
    let result =
        backend.wait_for_command(WorkerExecutionOperation::Cancel, K::Cancel, None, async {
            Err(worker::WorkerCommandSendError::NotDelivered {
                command: K::Cancel,
                command_id: None,
                reason: worker::WorkerCommandNotDeliveredReason::ControllerClosed,
            })
        });
    assert_eq!(
        result.outcome,
        crate::execution::WorkerExecutionOutcome::Rejected
    );
    assert_eq!(result.control_cause, Some(C::CommandControllerClosed));
    let error = execution_error(result);
    assert_eq!(error.control_cause(), C::CommandControllerClosed);
    assert!(matches!(
        error.command_result(),
        Some(R::NotDelivered {
            command_id: None,
            ..
        })
    ));
}

#[test]
fn optional_owner_cause_is_omitted_by_default_and_never_inferred_from_messages() {
    let result = WorkerExecutionResult::rejected(
        WorkerExecutionOperation::Cancel,
        "invalid state; stale command; timeout; no live execution",
    );
    let wire = serde_json::to_value(&result).unwrap();
    assert!(wire.get("control_cause").is_none());
    let restored = serde_json::from_value::<WorkerExecutionResult>(wire).unwrap();
    assert_eq!(restored.control_cause, None);
    assert_eq!(
        execution_error(restored).control_cause(),
        C::ExecutionRejected
    );

    let mut result = result.with_control_cause(C::ExecutionUnavailable);
    result.command = Some(R::Acknowledged {
        acknowledgement: protocol::WorkerCommandAcknowledgement {
            command_id: 17,
            command: K::Cancel,
            disposition: D::InvalidState,
            state: protocol::WorkerStateSnapshot::initial(),
        },
    });
    assert_eq!(
        execution_error(result).control_cause(),
        C::ExecutionUnavailable
    );
}

#[test]
#[serial_test::serial(worker_allocation)]
fn host_commands_allocate_after_external_admission_despite_stale_observation() {
    let runtime_base = tempfile::tempdir().unwrap();
    let repo = create_clean_repo();
    let store = tempfile::tempdir().unwrap();
    let factory = MockFactory {
        client: MockClient::new(simple_text_events()),
        runtime_base: runtime_base.path().to_path_buf(),
        cwd: repo.path().to_path_buf(),
        store_dir: store.path().join("sessions"),
        worker_metadata_dir: store.path().join("workers"),
        observed_cwds: Arc::new(Mutex::new(Vec::new())),
        observed_workspace_clients: Arc::new(Mutex::new(Vec::new())),
    };
    let backend = Arc::new(WorkerRuntimeExecutionBackend::new(factory).unwrap());
    let runtime =
        EmbeddedRuntime::with_execution_backend(RuntimeOptions::default(), backend.clone())
            .unwrap();
    runtime.store_config_bundle(test_bundle()).unwrap();
    let detail = runtime
        .create_worker(create_request("host-command-admission"))
        .unwrap();
    let execution = backend
        .workers
        .lock()
        .unwrap()
        .get(&detail.worker_ref)
        .unwrap()
        .clone();
    let external_id = 9_000_000;
    let external = backend.dispatch_method(
        &detail.worker_ref,
        Method::Cancel {
            command: WorkerCommandEnvelope::new(external_id),
        },
    );
    assert!(
        matches!(external.command, Some(R::Acknowledged { acknowledgement })
        if acknowledgement.command_id == external_id && acknowledgement.disposition == D::InvalidState)
    );
    // This is the precise old failure condition: a real admitted external ID
    // ahead of the Runtime bridge's observed floor.
    *execution.worker_state.write().unwrap() = protocol::WorkerStateSnapshot::initial();
    let cancel = backend.cancel_worker(&detail.worker_ref);
    assert_eq!(cancel.control_cause, Some(C::CommandInvalidState));
    assert_eq!(
        execution_error(cancel.clone()).control_cause(),
        C::CommandInvalidState
    );
    assert!(
        matches!(cancel.command, Some(R::Acknowledged { acknowledgement })
        if acknowledgement.command_id > external_id && acknowledgement.command == K::Cancel
            && acknowledgement.disposition == D::InvalidState)
    );
    let compact = runtime
        .send_input(
            &detail.worker_ref,
            WorkerInput {
                kind: WorkerInputKind::Compact,
                ..WorkerInput::user("")
            },
        )
        .unwrap();
    assert!(
        matches!(compact.command, Some(R::Acknowledged { acknowledgement })
        if acknowledgement.command_id > external_id && acknowledgement.command == K::Compact
            && acknowledgement.disposition == D::Accepted)
    );
    assert!(backend.stop_worker(&detail.worker_ref).is_accepted());
}

#[test]
#[cfg(feature = "http-server")]
#[serial_test::serial(worker_allocation)]
fn external_command_retry_and_collision_return_controller_disposition() {
    let root = tempfile::tempdir().unwrap();
    let (backend, request) = profile_stop_fixture(root.path());
    let method = Method::Cancel {
        command: WorkerCommandEnvelope::new(510),
    };
    let first = backend.dispatch_method(&request.worker_ref, method.clone());
    let retry = backend.dispatch_method(&request.worker_ref, method);
    assert_eq!(first.command, retry.command);
    assert_eq!(retry.control_cause, Some(C::CommandInvalidState));
    assert!(
        matches!(retry.command, Some(R::Acknowledged { acknowledgement }) if acknowledgement.disposition == D::InvalidState)
    );
    let conflict = backend.dispatch_method(
        &request.worker_ref,
        Method::Pause {
            command: WorkerCommandEnvelope::new(510),
        },
    );
    assert_eq!(conflict.control_cause, Some(C::CommandConflict));
    assert!(
        matches!(conflict.command, Some(R::Acknowledged { acknowledgement }) if acknowledgement.disposition == D::Conflict)
    );
    let stale = backend.dispatch_method(
        &request.worker_ref,
        Method::Resume {
            command: WorkerCommandEnvelope::new(509),
        },
    );
    assert_eq!(stale.control_cause, Some(C::CommandIdStale));
    assert!(
        matches!(stale.command, Some(R::Acknowledged { acknowledgement }) if acknowledgement.disposition == D::StaleCommandId)
    );
    assert!(backend.stop_worker(&request.worker_ref).is_accepted());
}

#[test]
#[cfg(feature = "ws-server")]
#[serial_test::serial(worker_allocation)]
fn accepted_command_replay_preserves_idle_and_new_run_through_bridge_and_runtime() {
    let runtime_base = tempfile::tempdir().unwrap();
    let repo = create_clean_repo();
    let store = tempfile::tempdir().unwrap();
    let factory = MockFactory {
        client: MockClient::sequential(vec![
            MockResponse::Hang(simple_text_events().into_iter().take(2).collect()),
            MockResponse::Hang(simple_text_events().into_iter().take(2).collect()),
        ]),
        runtime_base: runtime_base.path().to_path_buf(),
        cwd: repo.path().to_path_buf(),
        store_dir: store.path().join("sessions"),
        worker_metadata_dir: store.path().join("workers"),
        observed_cwds: Arc::new(Mutex::new(Vec::new())),
        observed_workspace_clients: Arc::new(Mutex::new(Vec::new())),
    };
    let backend = Arc::new(WorkerRuntimeExecutionBackend::new(factory).unwrap());
    let runtime =
        EmbeddedRuntime::with_execution_backend(RuntimeOptions::default(), backend.clone())
            .unwrap();
    runtime.store_config_bundle(test_bundle()).unwrap();
    let mut request = create_request("replayed-observation");
    request.worker_observation_enabled = true;
    let detail = runtime.create_worker(request).unwrap();
    let compact = runtime
        .send_input(
            &detail.worker_ref,
            WorkerInput {
                kind: WorkerInputKind::Compact,
                ..WorkerInput::user("")
            },
        )
        .unwrap();
    let Some(R::Acknowledged {
        acknowledgement: compact,
    }) = compact.command
    else {
        panic!("missing Compact admission")
    };
    wait_for_adapter_state(&backend, &detail.worker_ref, WorkerStatus::Idle);
    let assert_replay = |command: &protocol::WorkerCommandAcknowledgement,
                         repeats: usize,
                         expected: WorkerStatus| {
        let method = match command.command {
            K::Compact => Method::Compact {
                command: WorkerCommandEnvelope::new(command.command_id),
            },
            K::Cancel => Method::Cancel {
                command: WorkerCommandEnvelope::new(command.command_id),
            },
            _ => unreachable!(),
        };
        let result = backend.dispatch_method(&detail.worker_ref, method);
        assert_eq!(
            result.command,
            Some(R::Acknowledged {
                acknowledgement: command.clone()
            })
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let events = runtime
                .read_worker_observation_events(&detail.worker_ref, WorkerObservationCursor::zero())
                .unwrap();
            let count = events.iter().filter(|event| matches!(&event.payload,
                Event::CommandAcknowledged { acknowledgement } if acknowledgement.command_id == command.command_id)).count();
            if count >= repeats {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "bridge did not retain command evidence"
            );
            std::thread::yield_now();
        }
        wait_for_adapter_state(&backend, &detail.worker_ref, expected);
        assert_eq!(
            runtime
                .worker_detail(&detail.worker_ref)
                .unwrap()
                .worker_state
                .unwrap()
                .catalog_status(),
            expected
        );
    };
    assert_replay(&compact, 2, WorkerStatus::Idle);
    runtime
        .send_input(&detail.worker_ref, WorkerInput::user("first run"))
        .unwrap();
    wait_for_adapter_state(&backend, &detail.worker_ref, WorkerStatus::Running);
    assert_replay(&compact, 3, WorkerStatus::Running);
    let cancel = runtime.cancel_worker(&detail.worker_ref, None).unwrap();
    let Some(R::Acknowledged {
        acknowledgement: cancel,
    }) = cancel.command
    else {
        panic!("missing Cancel admission")
    };
    wait_for_adapter_state(&backend, &detail.worker_ref, WorkerStatus::Idle);
    assert_replay(&cancel, 2, WorkerStatus::Idle);
    runtime
        .send_input(&detail.worker_ref, WorkerInput::user("newer run"))
        .unwrap();
    wait_for_adapter_state(&backend, &detail.worker_ref, WorkerStatus::Running);
    assert_replay(&cancel, 3, WorkerStatus::Running);
    assert!(backend.stop_worker(&detail.worker_ref).is_accepted());
}

// The real Controller is stalled only by the external model's finite poll gate.
// Runtime, observe_command, the endpoint queue, late ack stream and aggregate
// persistence stay connected; no acknowledgement or cancellation is fabricated.
#[test]
#[cfg(all(feature = "ws-server", feature = "fs-store"))]
#[serial_test::serial(worker_allocation)]
fn cancel_timeout_then_controller_ack_preserves_request_without_recancelling_new_run() {
    use protocol::{WorkerCommandDelivery, WorkerCommandObservationFailure};
    use runtime_api::{WorkerCancelOutcome as O, WorkerCancelRequest, WorkerCancelStage as S};

    struct ReleaseOnDrop(Option<std::sync::mpsc::SyncSender<()>>);
    impl ReleaseOnDrop {
        fn release(&mut self) {
            if let Some(sender) = self.0.take() {
                let _ = sender.send(());
            }
        }
    }
    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            self.release();
        }
    }

    let root = tempfile::tempdir().unwrap();
    let repo = create_clean_repo();
    let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
    let client = MockClient::sequential(vec![
        MockResponse::BlockedPoll {
            entered: entered_tx,
            release: Arc::new(Mutex::new(release_rx)),
        },
        MockResponse::Hang(simple_text_events().into_iter().take(2).collect()),
    ]);
    let backend = Arc::new(
        WorkerRuntimeExecutionBackend::new(MockFactory {
            client: client.clone(),
            runtime_base: root.path().join("controllers"),
            cwd: repo.path().to_path_buf(),
            store_dir: root.path().join("sessions"),
            worker_metadata_dir: root.path().join("metadata"),
            observed_cwds: Arc::default(),
            observed_workspace_clients: Arc::default(),
        })
        .unwrap(),
    );
    let options = crate::fs_store::FsRuntimeStoreOptions::new(root.path().join("runtime"))
        .with_runtime_id("late-admission");
    let runtime =
        EmbeddedRuntime::with_fs_store_and_execution_backend(options.clone(), backend.clone())
            .unwrap();
    // Release before Runtime/adapter teardown even if any assertion fails.
    let mut gate = ReleaseOnDrop(Some(release_tx));
    runtime.store_config_bundle(test_bundle()).unwrap();
    let mut create = create_request("delayed-cancel-admission");
    create.worker_observation_enabled = true;
    let detail = runtime.create_worker(create).unwrap();
    let worker = &detail.worker_ref;
    runtime
        .send_input(worker, WorkerInput::user("first run"))
        .unwrap();
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("provider poll reached its gate");
    wait_for_adapter_state(&backend, worker, WorkerStatus::Running);
    let request = WorkerCancelRequest {
        request_id: "cancel-delayed-admission".into(),
        expected_observation_token: runtime
            .worker_detail(worker)
            .unwrap()
            .restore_observation_token
            .unwrap(),
        reason: Some("cancel first run only".into()),
    };
    let first = runtime
        .cancel_worker_operation(worker, request.clone())
        .unwrap();
    assert_eq!(first.request_id, request.request_id);
    assert!(!first.replayed);
    assert_eq!(first.recording_failure, None);
    assert_eq!(
        first.outcome,
        O::Unconfirmed {
            cause: C::CommandAcknowledgementTimedOut,
            stage: S::CommandObservation,
            command: Some(R::Unconfirmed {
                command: K::Cancel,
                command_id: None, // A Host ID does not exist before Controller dequeue.
                delivery: WorkerCommandDelivery::Unknown,
                reason: WorkerCommandObservationFailure::TimedOut,
            }),
        }
    );
    let events = || {
        runtime
            .read_worker_observation_events(worker, WorkerObservationCursor::zero())
            .unwrap()
    };
    assert!(!events().iter().any(|event| matches!(&event.payload,
        Event::CommandAcknowledged { acknowledgement } if acknowledgement.command == K::Cancel)));
    let saved_path = options
        .root
        .join("workers")
        .join(worker.worker_id.to_string())
        .join("worker.json");
    let saved: serde_json::Value = serde_json::from_slice(&fs::read(&saved_path).unwrap()).unwrap();
    assert_eq!(
        saved["cancel_results"][&request.request_id]["request"],
        serde_json::to_value(&request).unwrap()
    );
    assert_eq!(
        saved["cancel_results"][&request.request_id]["outcome"],
        serde_json::to_value(&first.outcome).unwrap()
    );

    gate.release();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let late_ack = loop {
        let acknowledgements: Vec<_> = events()
            .into_iter()
            .filter_map(|event| match event.payload {
                Event::CommandAcknowledged { acknowledgement }
                    if acknowledgement.command == K::Cancel =>
                {
                    Some(acknowledgement)
                }
                _ => None,
            })
            .collect();
        assert!(
            acknowledgements.len() <= 1,
            "one operation must not issue duplicate commands"
        );
        if let Some(ack) = acknowledgements.into_iter().next() {
            break ack;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "late Controller ack was not delivered"
        );
        std::thread::yield_now();
    };
    assert_eq!(late_ack.disposition, D::Accepted);
    assert!(late_ack.command_id > 0);
    wait_for_adapter_state(&backend, worker, WorkerStatus::Idle);
    runtime
        .send_input(worker, WorkerInput::user("newer run must survive replay"))
        .unwrap();
    wait_for_adapter_state(&backend, worker, WorkerStatus::Running);
    for replay in [
        runtime
            .worker_cancel_outcome(worker, request.clone())
            .unwrap(),
        runtime
            .cancel_worker_operation(worker, request.clone())
            .unwrap(),
    ] {
        assert_eq!(replay.request_id, request.request_id);
        assert!(replay.replayed);
        assert_eq!(
            replay.outcome, first.outcome,
            "late independent evidence must not rewrite the receipt"
        );
    }
    assert_eq!(client.call_count.load(Ordering::SeqCst), 2);
    let current = runtime.worker_detail(worker).unwrap().worker_state.unwrap();
    assert_eq!(current.catalog_status(), WorkerStatus::Running);
    assert_eq!(current.last_command_id, late_ack.command_id);
    assert_eq!(
        events()
            .iter()
            .filter(|event| matches!(&event.payload,
        Event::CommandAcknowledged { acknowledgement } if acknowledgement.command == K::Cancel))
            .count(),
        1
    );
    let reread: serde_json::Value = serde_json::from_slice(&fs::read(saved_path).unwrap()).unwrap();
    assert_eq!(
        reread["cancel_results"][&request.request_id],
        saved["cancel_results"][&request.request_id]
    );
    assert!(backend.stop_worker(worker).is_accepted());
}
