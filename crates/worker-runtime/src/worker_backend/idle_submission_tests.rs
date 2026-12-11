// These exercise the actual Runtime -> backend -> typed Controller input path.
// They intentionally do not use the connected protocol or Workspace broker.

#[test]
#[serial_test::serial(worker_allocation)]
fn runtime_idle_input_ack_timeout_keeps_uncertainty_and_durable_receipt() {
    let runtime_base = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let store = tempfile::tempdir().unwrap();
    let client = MockClient::sequential(vec![MockResponse::Hang(vec![])]);
    let calls = client.call_count.clone();
    let factory = MockFactory {
        client,
        runtime_base: runtime_base.path().to_path_buf(),
        cwd: cwd.path().to_path_buf(),
        store_dir: store.path().join("sessions"),
        worker_metadata_dir: store.path().join("workers"),
        observed_cwds: Arc::default(),
        observed_workspace_clients: Arc::default(),
    };
    let backend = Arc::new(WorkerRuntimeExecutionBackend::new(factory).unwrap());
    let runtime =
        EmbeddedRuntime::with_execution_backend(RuntimeOptions::default(), backend.clone())
            .unwrap();
    runtime.store_config_bundle(test_bundle()).unwrap();
    let detail = runtime
        .create_worker(create_request("idle-ack-timeout"))
        .unwrap();
    let execution = backend.workers.lock().unwrap()[&detail.worker_ref].clone();
    let mut input = WorkerInput::user("accepted, not a completed run");
    input.kind = WorkerInputKind::UserIfIdle;
    input.submission_request_id = Some("idle-ack-timeout".into());
    let (segments, source) = runtime_submission_payload(&input, "idle-ack-timeout");
    let loss = submission_acceptance::LostSubmissionAck::new(
        "idle-ack-timeout",
        Duration::from_millis(10),
    );
    *backend.lost_submission_ack.lock().unwrap() = Some(loss.clone());
    let error = runtime.send_input(&detail.worker_ref, input).unwrap_err();
    let observations = loss.evidence.lock().unwrap();
    assert!(matches!(
        observations.as_slice(),
        [
            submission_acceptance::LostAckObservation::Dropped { .. },
            submission_acceptance::LostAckObservation::Elapsed { .. },
        ]
    ));
    drop(observations);
    let result = error.execution_result().expect("typed Runtime failure");
    assert_eq!(
        result.outcome,
        crate::execution::WorkerExecutionOutcome::Errored
    );
    assert_eq!(
        result.control_cause,
        Some(protocol::control_failure::RuntimeControlCause::ResultUnavailable)
    );
    assert_eq!(result.execution_id, Some(execution.tasks.execution_id));
    let ack = result
        .submission
        .as_ref()
        .expect("Runtime reconciled exact receipt");
    assert_eq!(ack.submission_request_id, "idle-ack-timeout");
    let saved = execution
        .handle
        .reconcile_submission("idle-ack-timeout", &segments, &source)
        .unwrap()
        .unwrap();
    assert_eq!(ack.submission_id, saved.submission_id);
    assert_eq!(ack.disposition, saved.disposition);
    assert!(
        calls.load(Ordering::SeqCst) <= 1,
        "receipt lookup never redispatches"
    );
    runtime.stop_worker(&detail.worker_ref, None).unwrap();
}

#[test]
#[serial_test::serial(worker_allocation)]
fn runtime_idle_input_preserves_typed_acceptance_persistence_failure() {
    let runtime_base = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let store = tempfile::tempdir().unwrap();
    let sessions = store.path().join("sessions");
    let saved_sessions = store.path().join("saved-sessions");
    let client = MockClient::new(simple_text_events());
    let calls = client.call_count.clone();
    let factory = MockFactory {
        client,
        runtime_base: runtime_base.path().to_path_buf(),
        cwd: cwd.path().to_path_buf(),
        store_dir: sessions.clone(),
        worker_metadata_dir: store.path().join("workers"),
        observed_cwds: Arc::default(),
        observed_workspace_clients: Arc::default(),
    };
    let backend = Arc::new(WorkerRuntimeExecutionBackend::new(factory).unwrap());
    let runtime =
        EmbeddedRuntime::with_execution_backend(RuntimeOptions::default(), backend.clone())
            .unwrap();
    runtime.store_config_bundle(test_bundle()).unwrap();
    let detail = runtime
        .create_worker(create_request("idle-persistence-failure"))
        .unwrap();
    let execution = backend.workers.lock().unwrap()[&detail.worker_ref].clone();
    let before = serde_json::to_value(execution.handle.committed_entries()).unwrap();
    let mut input = WorkerInput::user("must not be accepted on a failed write");
    input.kind = WorkerInputKind::UserIfIdle;
    input.submission_request_id = Some("idle-persistence-failure".into());

    // Fail the real Session append without permission/platform assumptions.
    // Restore storage before assertions/cleanup so failure cannot strand it.
    fs::rename(&sessions, &saved_sessions).unwrap();
    fs::write(&sessions, b"not a directory").unwrap();
    let error = runtime.send_input(&detail.worker_ref, input).unwrap_err();
    fs::remove_file(&sessions).unwrap();
    fs::rename(&saved_sessions, &sessions).unwrap();

    let result = error.execution_result().expect("typed Runtime failure");
    assert_eq!(
        result.outcome,
        crate::execution::WorkerExecutionOutcome::Errored
    );
    assert_eq!(
        result.control_cause,
        Some(protocol::control_failure::RuntimeControlCause::PersistenceFailed)
    );
    assert!(result.submission.is_none());
    assert_eq!(result.execution_id, Some(execution.tasks.execution_id));
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        serde_json::to_value(execution.handle.committed_entries()).unwrap(),
        before,
    );
    runtime.stop_worker(&detail.worker_ref, None).unwrap();
}

#[test]
#[serial_test::serial(worker_allocation)]
fn runtime_idle_input_keeps_receipt_when_local_acceptance_tracking_fails() {
    let runtime_base = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let store = tempfile::tempdir().unwrap();
    let factory = MockFactory {
        client: MockClient::sequential(vec![MockResponse::Hang(vec![])]),
        runtime_base: runtime_base.path().to_path_buf(),
        cwd: cwd.path().to_path_buf(),
        store_dir: store.path().join("sessions"),
        worker_metadata_dir: store.path().join("workers"),
        observed_cwds: Arc::default(),
        observed_workspace_clients: Arc::default(),
    };
    let backend = Arc::new(WorkerRuntimeExecutionBackend::new(factory).unwrap());
    let runtime =
        EmbeddedRuntime::with_execution_backend(RuntimeOptions::default(), backend.clone())
            .unwrap();
    runtime.store_config_bundle(test_bundle()).unwrap();
    let detail = runtime
        .create_worker(create_request("idle-receipt-tracking-failure"))
        .unwrap();
    let execution = backend.workers.lock().unwrap()[&detail.worker_ref].clone();
    let submissions = execution.tasks.submissions.clone();
    assert!(
        std::thread::spawn(move || {
            let _guard = submissions.lock().unwrap();
            panic!("inject local receipt tracking failure");
        })
        .join()
        .is_err()
    );
    let mut input = WorkerInput::user("durably accepted despite local tracking failure");
    input.kind = WorkerInputKind::UserIfIdle;
    input.submission_request_id = Some("idle-receipt-tracking-failure".into());
    let (segments, source) = runtime_submission_payload(&input, "idle-receipt-tracking-failure");
    let error = runtime.send_input(&detail.worker_ref, input).unwrap_err();
    execution.tasks.submissions.clear_poison();

    let result = error.execution_result().expect("typed Runtime failure");
    assert_eq!(
        result.outcome,
        crate::execution::WorkerExecutionOutcome::Errored
    );
    assert_eq!(
        result.control_cause,
        Some(protocol::control_failure::RuntimeControlCause::StateUnavailable)
    );
    assert_eq!(result.execution_id, Some(execution.tasks.execution_id));
    let ack = result
        .submission
        .as_ref()
        .expect("durable receipt is retained");
    assert_eq!(ack.submission_request_id, "idle-receipt-tracking-failure");
    let receipt = execution
        .handle
        .reconcile_submission("idle-receipt-tracking-failure", &segments, &source)
        .unwrap()
        .unwrap();
    assert_eq!(ack.submission_id, receipt.submission_id);
    assert_eq!(ack.disposition, receipt.disposition);
    // Input may commit after admission; the returned receipt remains exact
    // evidence of the acceptance point rather than fabricated completion.
    assert_eq!(ack.outcome, protocol::SubmissionOutcome::Accepted);
    runtime.stop_worker(&detail.worker_ref, None).unwrap();
}
