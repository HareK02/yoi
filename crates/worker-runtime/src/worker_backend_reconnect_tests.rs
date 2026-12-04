// Same retained Controller -> cold Runtime destination -> original paired bridge.
// The model alone is fixed; the backend, lifecycle, filesystem store and Stop are real.

fn reconnect_fixture(
    root: &Path,
) -> (
    Arc<WorkerRuntimeExecutionBackend<MockFactory>>,
    EmbeddedRuntime,
    CreateWorkerRequest,
) {
    let backend = Arc::new(
        WorkerRuntimeExecutionBackend::new(MockFactory {
            client: MockClient::new(vec![]),
            runtime_base: root.join("controllers"),
            cwd: fs::canonicalize(root).unwrap(),
            store_dir: root.join("sessions"),
            worker_metadata_dir: root.join("metadata"),
            observed_cwds: Arc::default(),
            observed_workspace_clients: Arc::default(),
        })
        .unwrap(),
    );
    let runtime = EmbeddedRuntime::with_fs_store_and_execution_backend(
        crate::fs_store::FsRuntimeStoreOptions::new(root.join("runtime")),
        backend.clone(),
    )
    .unwrap();
    runtime.store_config_bundle(test_bundle()).unwrap();
    let request = create_request("retained child");
    runtime.create_worker(request.clone()).unwrap();
    (backend, runtime, request)
}

fn reconnect_binding(execution: &RuntimeWorkerExecution) -> Arc<RuntimeObservationBinding> {
    execution
        .tasks
        .observation_binding
        .lock()
        .unwrap()
        .clone()
        .unwrap()
}

fn wait_for_expired_destination(context: &WorkerExecutionContext) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while context.runtime_lease().is_some() {
        assert!(
            std::time::Instant::now() < deadline,
            "old Runtime still owns execution destination"
        );
        std::thread::yield_now();
    }
}

#[test]
fn cold_reconnect_preserves_original_execution_and_fences_old_context_across_reopen() {
    require_restore_test_environment();
    let root = tempfile::tempdir().unwrap();
    let (backend, runtime, request) = reconnect_fixture(root.path());
    let worker = WorkerRef::new(request.worker_id);
    let original = backend.workers.lock().unwrap()[&worker].clone();
    let old_context = reconnect_binding(&original)
        .state
        .lock()
        .unwrap()
        .context
        .clone();
    let owner = old_context.runtime_owner();
    drop(runtime);
    wait_for_expired_destination(&old_context);
    for _ in 0..2 {
        let reopened = EmbeddedRuntime::with_fs_store_and_execution_backend(
            crate::fs_store::FsRuntimeStoreOptions::new(root.path().join("runtime")),
            backend.clone(),
        )
        .unwrap();
        assert_eq!(
            reopened.worker_detail(&worker).unwrap().lifecycle,
            crate::catalog::WorkerLifecycleState::Active
        );
        let current = backend.workers.lock().unwrap()[&worker].clone();
        assert!(original.handle.same_controller(&current.handle));
        assert_eq!(original.tasks.execution_id, current.tasks.execution_id);
        assert!(Arc::ptr_eq(&original.tasks.tasks, &current.tasks.tasks));
        assert!(Arc::ptr_eq(&original.shutdown, &current.shutdown));
        assert_eq!(
            reconnect_binding(&current)
                .state
                .lock()
                .unwrap()
                .context
                .runtime_owner(),
            owner
        );
        assert!(old_context.publish_protocol_event(Event::Shutdown).is_err());
        assert!(
            old_context
                .invalidate_observation("stale invalidator")
                .is_err()
        );
        let context = reconnect_binding(&current)
            .state
            .lock()
            .unwrap()
            .context
            .clone();
        drop(reopened);
        wait_for_expired_destination(&context);
    }
    let result = backend.stop_worker_operation(crate::execution::WorkerExecutionStopRequest {
        worker_ref: worker.clone(),
        operation_id: crate::execution::WorkerLifecycleOperationId::new(),
    });
    assert!(result.is_accepted(), "{result:?}");
    assert_eq!(
        result.termination.unwrap().execution_id,
        original.tasks.execution_id
    );
    assert!(original.handle.protocol_is_closed());
    assert!(original.tasks.tasks.lock().unwrap().is_empty());
}

#[test]
fn reconnect_rejects_live_destination_and_changed_identity_without_installing() {
    require_restore_test_environment();
    let root = tempfile::tempdir().unwrap();
    let (backend, runtime, request) = reconnect_fixture(root.path());
    let worker = WorkerRef::new(request.worker_id);
    let original = backend.workers.lock().unwrap()[&worker].clone();
    let binding = reconnect_binding(&original);
    let old_context = binding.state.lock().unwrap().context.clone();
    let destination: Arc<dyn Send + Sync> = Arc::new(());
    let request = crate::execution::WorkerExecutionReconnectRequest {
        runtime_lifetime: Arc::downgrade(&destination),
        worker_ref: worker.clone(),
        request,
        workspace_scope: None,
        workdir_attachments: vec![],
        logical_workdir_attachments: vec![],
    };
    let mut forbidden = |_, _| panic!("rejected reconnect must not install a destination");
    assert!(
        backend
            .reconnect_worker(&request, &mut forbidden)
            .unwrap_err()
            .contains("still live")
    );
    drop(runtime);
    wait_for_expired_destination(&old_context);
    let mut changed = request.clone();
    changed.request.create_fingerprint.push_str("-stale");
    assert!(backend.reconnect_worker(&changed, &mut forbidden).is_err());
    changed = request.clone();
    changed.workspace_scope = Some(crate::runtime::RuntimeWorkspaceScope::new(
        "wrong-workspace",
        "wrong-server",
    ));
    assert!(backend.reconnect_worker(&changed, &mut forbidden).is_err());
    changed = request.clone();
    changed
        .logical_workdir_attachments
        .push(crate::catalog::LogicalWorkdirAttachment {
            alias: workdir::WorkdirAttachmentAlias::new("main").unwrap(),
            working_directory_id: "unbound-workdir".into(),
            capabilities: workdir::WorkdirSessionCapabilities::READ_ONLY,
        });
    assert!(backend.reconnect_worker(&changed, &mut forbidden).is_err());
    assert_eq!(
        binding.state.lock().unwrap().context.runtime_owner(),
        old_context.runtime_owner()
    );
    assert!(
        original
            .handle
            .same_controller(&backend.workers.lock().unwrap()[&worker].handle)
    );
    assert!(
        backend
            .reconnect_worker(&request, &mut |_, _| Err("injected install failure".into()))
            .is_err()
    );
    assert!(!original.shutdown_requested.load(Ordering::Acquire));
    let owner = old_context.runtime_owner().unwrap();
    for wrong_owner in [true, false] {
        assert!(
            backend
                .reconnect_worker(&request, &mut |owner, _| {
                    let target = if wrong_owner {
                        worker.clone()
                    } else {
                        WorkerRef::new(WorkerId::now_v7())
                    };
                    let owner = if wrong_owner {
                        crate::execution::WorkerLifecycleOperationId::new()
                    } else {
                        owner
                    };
                    Ok(test_execution_context(target)
                        .with_runtime_owner(owner, Arc::downgrade(&destination)))
                })
                .is_err()
        );
    }
    original.shutdown_requested.store(true, Ordering::Release);
    assert!(backend.reconnect_worker(&request, &mut forbidden).is_err());
    original.shutdown_requested.store(false, Ordering::Release);
    assert!(
        backend
            .reconnect_worker(&request, &mut |actual_owner, _| {
                assert_eq!(actual_owner, owner);
                Ok(test_execution_context(worker.clone())
                    .with_runtime_owner(owner, Arc::downgrade(&destination)))
            })
            .unwrap()
    );
    assert!(
        backend.reconnect_worker(&request, &mut forbidden).unwrap(),
        "same destination retry is read-only"
    );
    assert!(backend.stop_worker(&worker).is_accepted());
}

#[test]
fn reconnect_commit_and_stop_serialize_on_the_original_scope() {
    require_restore_test_environment();
    let root = tempfile::tempdir().unwrap();
    let (backend, runtime, request) = reconnect_fixture(root.path());
    let worker = WorkerRef::new(request.worker_id);
    let original = backend.workers.lock().unwrap()[&worker].clone();
    let context = reconnect_binding(&original)
        .state
        .lock()
        .unwrap()
        .context
        .clone();
    drop(runtime);
    wait_for_expired_destination(&context);
    let destination: Arc<dyn Send + Sync> = Arc::new(());
    let request = crate::execution::WorkerExecutionReconnectRequest {
        runtime_lifetime: Arc::downgrade(&destination),
        worker_ref: worker.clone(),
        request,
        workspace_scope: None,
        workdir_attachments: vec![],
        logical_workdir_attachments: vec![],
    };
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let release_rx = Mutex::new(release_rx);
    std::thread::scope(|threads| {
        let reconnect = threads.spawn(|| {
            backend.reconnect_worker(&request, &mut |owner, _| {
                entered_tx.send(()).unwrap();
                release_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap();
                Ok(test_execution_context(worker.clone())
                    .with_runtime_owner(owner, Arc::downgrade(&destination)))
            })
        });
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let stop = threads.spawn(|| {
            backend.stop_worker_operation(crate::execution::WorkerExecutionStopRequest {
                worker_ref: worker.clone(),
                operation_id: crate::execution::WorkerLifecycleOperationId::new(),
            })
        });
        release_tx.send(()).unwrap();
        assert!(reconnect.join().unwrap().unwrap());
        let result = stop.join().unwrap();
        assert!(result.is_accepted(), "{result:?}");
        assert_eq!(
            result.termination.unwrap().execution_id,
            original.tasks.execution_id
        );
    });
    assert!(original.handle.protocol_is_closed());
    assert!(original.tasks.tasks.lock().unwrap().is_empty());
}

#[test]
fn reconnect_snapshot_preserves_held_history_old_log_and_paired_tail_order() {
    let worker = WorkerRef::new(WorkerId::now_v7());
    let published = Arc::new(Mutex::new(Vec::new()));
    let output = published.clone();
    let binding = RuntimeObservationBinding::new(WorkerExecutionContext::new(
        worker,
        Arc::new(move |worker, event| {
            output
                .lock()
                .unwrap()
                .push(serde_json::to_value(&event).unwrap());
            Ok(crate::observation::WorkerObservationEvent::new(
                1, worker, event,
            ))
        }),
    ));
    binding.state.lock().unwrap().ready = false;
    let initial = protocol::WorkerStateSnapshot::initial();
    let (mut streams, _events, logs) = bridge_test_streams(16, initial.clone());
    logs.send(session_store::LogEntry::RunCancelled {
        ts: 10,
        entry_id: Some(LoggedSessionHistoryEntryId("old-segment-fact".into())),
    })
    .unwrap();
    let (replacement, _new_events, new_logs) = bridge_test_streams(16, initial.clone());
    let mut replacement = Some(replacement);
    let mut held = Some(Event::Shutdown);
    binding
        .synchronize(
            &mut streams,
            &Arc::new(RwLock::new(initial)),
            &mut || replacement.take().unwrap(),
            &mut held,
        )
        .unwrap();
    assert!(held.is_none());
    assert!(binding.state.lock().unwrap().ready);
    let output = published.lock().unwrap();
    assert_eq!(output.len(), 3);
    assert_eq!(output[1], serde_json::to_value(Event::Shutdown).unwrap());
    assert!(output[2].to_string().contains("old-segment-fact"));
    drop(output);
    new_logs
        .send(session_store::LogEntry::RunCancelled {
            ts: 11,
            entry_id: Some(LoggedSessionHistoryEntryId("paired-tail-fact".into())),
        })
        .unwrap();
    let entry = streams.log_entries.try_recv().unwrap();
    let event = live_log_entry_event(entry).unwrap();
    assert!(
        serde_json::to_value(&event)
            .unwrap()
            .to_string()
            .contains("paired-tail-fact")
    );
}

#[test]
fn reconnect_cannot_acknowledge_ready_after_old_log_loss_or_lane_closure() {
    for fault in ["overflow", "log_closed", "event_closed", "publish_failed"] {
        let worker = WorkerRef::new(WorkerId::now_v7());
        let published = Arc::new(AtomicUsize::new(0));
        let output = published.clone();
        let binding = RuntimeObservationBinding::new(WorkerExecutionContext::new(
            worker,
            Arc::new(move |worker, event| {
                if fault == "publish_failed" {
                    return Err(crate::error::RuntimeError::RuntimeStopped);
                }
                output.fetch_add(1, Ordering::SeqCst);
                Ok(crate::observation::WorkerObservationEvent::new(
                    1, worker, event,
                ))
            }),
        ));
        binding.state.lock().unwrap().ready = false;
        let initial = protocol::WorkerStateSnapshot::initial();
        let (mut streams, events, logs) = bridge_test_streams(1, initial.clone());
        if fault == "overflow" {
            for ts in 0..3 {
                logs.send(session_store::LogEntry::RunCancelled { ts, entry_id: None })
                    .unwrap();
            }
        }
        let mut events = Some(events);
        let mut logs = Some(logs);
        if fault == "event_closed" {
            events.take();
        }
        if fault == "log_closed" {
            logs.take();
        }
        let (replacement, _new_events, _new_logs) = bridge_test_streams(1, initial.clone());
        let (retry, _retry_events, _retry_logs) = bridge_test_streams(1, initial.clone());
        let mut replacements = vec![retry, replacement];
        assert!(
            binding
                .synchronize(
                    &mut streams,
                    &Arc::new(RwLock::new(initial)),
                    &mut || replacements
                        .pop()
                        .expect("one sync plus one-shot publication recovery"),
                    &mut None
                )
                .is_err(),
            "{fault}"
        );
        assert!(!binding.state.lock().unwrap().ready, "{fault}");
        assert_eq!(published.load(Ordering::SeqCst), 0, "{fault}");
    }
}

#[tokio::test]
async fn expired_reconnect_destination_retains_streams_until_same_bridge_resumes() {
    let worker = WorkerRef::new(WorkerId::now_v7());
    let owner = crate::execution::WorkerLifecycleOperationId::new();
    let old_lifetime: Arc<dyn Send + Sync> = Arc::new(());
    let old_context = test_execution_context(worker.clone())
        .with_runtime_owner(owner, Arc::downgrade(&old_lifetime));
    let binding = Arc::new(RuntimeObservationBinding::new(old_context));
    drop(old_lifetime);
    let initial = protocol::WorkerStateSnapshot::initial();
    let (streams, events, logs) = bridge_test_streams(16, initial.clone());
    let (replacement, new_events, new_logs) = bridge_test_streams(16, initial.clone());
    let mut replacement = Some(replacement);
    let publications = Arc::new(Mutex::new(Vec::new()));
    let published = publications.clone();
    let run_binding = binding.clone();
    let mut task = Box::pin(run_protocol_bridge_with_binding(
        streams,
        Arc::new(RwLock::new(initial)),
        Ok,
        || replacement.take().unwrap(),
        |event| run_binding.publish(event),
        |message| run_binding.invalidate(message),
        Some(binding.clone()),
    ));
    assert!(
        futures::poll!(&mut task).is_pending(),
        "expired destination must suspend, not discard its lanes"
    );
    logs.send(session_store::LogEntry::RunCancelled {
        ts: 10,
        entry_id: Some(LoggedSessionHistoryEntryId("while-disconnected".into())),
    })
    .unwrap();
    let lifetime: Arc<dyn Send + Sync> = Arc::new(());
    {
        let mut state = binding.state.lock().unwrap();
        state.context = WorkerExecutionContext::new(
            worker,
            Arc::new(move |worker, event| {
                published
                    .lock()
                    .unwrap()
                    .push(serde_json::to_value(&event).unwrap());
                Ok(crate::observation::WorkerObservationEvent::new(
                    1, worker, event,
                ))
            }),
        )
        .with_runtime_owner(owner, Arc::downgrade(&lifetime));
        state.ready = false;
    }
    binding.changed.notify_one();
    assert!(futures::poll!(&mut task).is_pending());
    assert!(binding.state.lock().unwrap().ready);
    assert!(
        publications
            .lock()
            .unwrap()
            .iter()
            .any(|event| event.to_string().contains("while-disconnected"))
    );
    drop(new_events);
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap();
    assert!(
        binding
            .state
            .lock()
            .unwrap()
            .failure
            .as_ref()
            .unwrap()
            .contains("event stream closed")
    );
    drop((events, logs, new_logs));
}
