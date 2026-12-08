// Same retained Controller -> cold Runtime destination -> original paired bridge.
// The model alone is fixed; the backend, lifecycle, filesystem store and Stop are real.

fn reconnect_fixture(
    root: &Path,
) -> (
    Arc<WorkerRuntimeExecutionBackend<MockFactory>>,
    EmbeddedRuntime,
    CreateWorkerRequest,
) {
    reconnect_fixture_with_workdir(root, None)
}

fn reconnect_fixture_with_workdir(
    root: &Path,
    repo: Option<&Path>,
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
        .unwrap()
        .with_working_directory_materializer(RuntimeGitMaterializer::new(root.join("workdirs"))),
    );
    let runtime = EmbeddedRuntime::with_fs_store_and_execution_backend(
        crate::fs_store::FsRuntimeStoreOptions::new(root.join("runtime")),
        backend.clone(),
    )
    .unwrap();
    runtime.store_config_bundle(test_bundle()).unwrap();
    let mut request = create_request("retained child");
    if let Some(repo) = repo {
        request.workdir_attachment_requests = vec![WorkingDirectoryAttachmentRequest {
            alias: workdir::WorkdirAttachmentAlias::new("checkout").unwrap(),
            working_directory: working_directory_request(repo),
        }];
    }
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

#[test]
fn cold_reconnect_keeps_materialized_workdir_authority_and_original_input_controller() {
    require_restore_test_environment();
    let root = tempfile::tempdir().unwrap();
    let repo = create_clean_repo();
    let (backend, runtime, request) =
        reconnect_fixture_with_workdir(root.path(), Some(repo.path()));
    let worker = WorkerRef::new(request.worker_id);
    let original = backend.workers.lock().unwrap()[&worker].clone();
    let context = reconnect_binding(&original)
        .state
        .lock()
        .unwrap()
        .context
        .clone();
    let before = runtime.worker_detail(&worker).unwrap();
    let logical = crate::runtime::logical_workdir_attachments_from_statuses(
        &before.workdir_attachments,
        &request.workdir_attachments,
    );
    assert_eq!(logical.len(), 1);
    assert_eq!(
        logical[0].capabilities,
        workdir::WorkdirSessionCapabilities::ALL
    );
    let cwd = backend.factory.observed_cwds.lock().unwrap()[0].clone();
    assert!(cwd.starts_with(root.path().join("workdirs")));
    assert!(cwd.join("README.md").is_file());
    drop(runtime);
    wait_for_expired_destination(&context);
    let reopened = EmbeddedRuntime::with_fs_store_and_execution_backend(
        crate::fs_store::FsRuntimeStoreOptions::new(root.path().join("runtime")),
        backend.clone(),
    )
    .unwrap();
    let after = reopened.worker_detail(&worker).unwrap();
    assert_eq!(
        crate::runtime::logical_workdir_attachments_from_statuses(
            &after.workdir_attachments,
            &request.workdir_attachments
        ),
        logical
    );
    assert_eq!(after.workdir_attachments, before.workdir_attachments);
    assert!(
        original
            .handle
            .same_controller(&backend.workers.lock().unwrap()[&worker].handle)
    );
    assert_eq!(
        backend.factory.observed_cwds.lock().unwrap().as_slice(),
        &[cwd]
    );
    let mut events = original.handle.subscribe();
    reopened
        .send_input(&worker, WorkerInput::user("retained-workdir-input"))
        .unwrap();
    backend
        .run_on_adapter_runtime(async move {
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if matches!(
                        events.recv().await.map_err(|e| e.to_string())?,
                        Event::RunEnd { .. }
                    ) {
                        return Ok::<(), String>(());
                    }
                }
            })
            .await
            .map_err(|e| e.to_string())?
        })
        .unwrap();
    let Event::Snapshot { session, .. } = original.handle.snapshot_event() else {
        unreachable!()
    };
    assert_eq!(session.entries.iter().filter(|entry| matches!(&entry.data,
        protocol::SessionSnapshotEntryData::UserInput { segments } if segments == &vec![Segment::text("retained-workdir-input")])).count(), 1);
    reopened.stop_worker(&worker, None).unwrap();
    assert_eq!(
        reopened
            .execution_termination(&worker)
            .unwrap()
            .unwrap()
            .execution_id,
        original.tasks.execution_id
    );
    assert!(original.tasks.tasks.lock().unwrap().is_empty());
}

#[test]
fn unconfirmed_reconnect_retains_original_scope_until_destination_expiry_and_reopen() {
    require_restore_test_environment();
    let root = tempfile::tempdir().unwrap();
    let (backend, runtime, request) = reconnect_fixture(root.path());
    let worker = WorkerRef::new(request.worker_id);
    let original = backend.workers.lock().unwrap()[&worker].clone();
    let finish_run = |mut events: tokio::sync::broadcast::Receiver<Event>| {
        backend
            .run_on_adapter_runtime(async move {
                tokio::time::timeout(Duration::from_secs(5), async {
                    loop {
                        if matches!(
                            events.recv().await.map_err(|e| e.to_string())?,
                            Event::RunEnd { .. }
                        ) {
                            return Ok::<(), String>(());
                        }
                    }
                })
                .await
                .map_err(|e| e.to_string())?
            })
            .unwrap();
    };
    let markers = |session: &protocol::SessionSnapshot| {
        session
            .entries
            .iter()
            .filter_map(|entry| {
                let protocol::SessionSnapshotEntryData::UserInput { segments } = &entry.data else {
                    return None;
                };
                Some((entry.entry_id.clone(), segments.clone()))
            })
            .collect::<Vec<_>>()
    };
    let before = original.handle.subscribe();
    runtime
        .send_input(&worker, WorkerInput::user("before-unconfirmed-reconnect"))
        .unwrap();
    finish_run(before);
    let binding = reconnect_binding(&original);
    let old = binding.state.lock().unwrap().context.clone();
    drop(runtime);
    wait_for_expired_destination(&old);
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    *binding.sync_gate.lock().unwrap() = Some(crate::execution::RestoreTestGate {
        entered: entered_tx,
        release: release_rx,
    });
    // This real constructor installs the new Runtime projection/context, but it
    // cannot return a controllable Runtime before the bridge confirms readiness.
    let outcome = EmbeddedRuntime::with_fs_store_and_execution_backend(
        crate::fs_store::FsRuntimeStoreOptions::new(root.path().join("runtime")),
        backend.clone(),
    );
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(
        outcome.is_err(),
        "unconfirmed synchronization must not expose a ready Runtime"
    );
    assert!(!binding.state.lock().unwrap().ready);
    assert!(!original.shutdown_requested.load(Ordering::Acquire));
    assert!(!original.handle.protocol_is_closed());
    assert!(
        original
            .handle
            .same_controller(&backend.workers.lock().unwrap()[&worker].handle)
    );
    let uncertain_context = binding.state.lock().unwrap().context.clone();
    // The real original Controller keeps committing durable input while its
    // Runtime destination is unavailable. No new Controller or synthetic event.
    let during = original.handle.subscribe();
    let handle = original.handle.clone();
    backend
        .run_on_adapter_runtime(async move {
            handle
                .send(Method::submit_text(
                    "during-unconfirmed-request",
                    "during-unconfirmed-reconnect",
                ))
                .await
                .map_err(|error| error.to_string())
        })
        .unwrap();
    finish_run(during);
    release_tx.send(()).unwrap();
    wait_for_expired_destination(&uncertain_context);
    let recovered = EmbeddedRuntime::with_fs_store_and_execution_backend(
        crate::fs_store::FsRuntimeStoreOptions::new(root.path().join("runtime")),
        backend.clone(),
    )
    .unwrap();
    assert!(binding.state.lock().unwrap().ready);
    let current = backend.workers.lock().unwrap()[&worker].clone();
    assert_eq!(current.tasks.execution_id, original.tasks.execution_id);
    assert!(Arc::ptr_eq(&current.tasks.tasks, &original.tasks.tasks));
    assert!(current.handle.same_controller(&original.handle));
    assert!(old.publish_protocol_event(Event::Shutdown).is_err());
    // Read the bridge-published Snapshot from the NEW Runtime, not directly
    // from the retained Controller: an identity-only assertion misses lost facts.
    let observations = recovered
        .read_worker_observation_events(&worker, WorkerObservationCursor::zero())
        .unwrap();
    let replayed = observations
        .iter()
        .find_map(|event| match &event.payload {
            Event::Snapshot { session, .. } => Some(markers(session)),
            _ => None,
        })
        .expect("recovered Runtime must observe the synchronized durable history");
    assert_eq!(
        replayed
            .iter()
            .map(|(_, segments)| segments.clone())
            .collect::<Vec<_>>(),
        vec![
            vec![Segment::text("before-unconfirmed-reconnect")],
            vec![Segment::text("during-unconfirmed-reconnect")]
        ]
    );
    assert_ne!(replayed[0].0, replayed[1].0);
    let mut events = recovered.subscribe_worker_observation().unwrap();
    recovered
        .send_input(&worker, WorkerInput::user("after-unconfirmed-reconnect"))
        .unwrap();
    let observed_worker = worker.clone();
    backend
        .run_on_adapter_runtime(async move {
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let event = events.recv().await.map_err(|error| error.to_string())?;
                    if event.worker_ref == observed_worker
                        && matches!(event.payload, Event::RunEnd { .. })
                    {
                        return Ok::<(), String>(());
                    }
                }
            })
            .await
            .map_err(|error| error.to_string())?
        })
        .unwrap();
    let observations = recovered
        .read_worker_observation_events(&worker, WorkerObservationCursor::zero())
        .unwrap();
    let post: Vec<_> = observations
        .iter()
        .filter_map(|event| match &event.payload {
            Event::UserMessage { entry_id, segments }
                if segments == &vec![Segment::text("after-unconfirmed-reconnect")] =>
            {
                Some((
                    event.sequence,
                    entry_id.clone().expect("durable input identity"),
                ))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        post.len(),
        1,
        "recovered Runtime must see the actual input exactly once"
    );
    let snapshot_sequence = observations
        .iter()
        .find(|event| matches!(event.payload, Event::Snapshot { .. }))
        .unwrap()
        .sequence;
    assert!(snapshot_sequence < post[0].0);
    let Event::Snapshot { session, .. } = recovered.worker_observation_snapshot(&worker).unwrap()
    else {
        unreachable!()
    };
    let all = markers(&session);
    assert_eq!(&all[..2], replayed.as_slice());
    assert_eq!(all.len(), 3);
    assert_eq!(
        all[2],
        (
            post[0].1.clone(),
            vec![Segment::text("after-unconfirmed-reconnect")]
        )
    );
    assert_eq!(
        all.iter()
            .map(|(id, _)| id)
            .collect::<std::collections::BTreeSet<_>>()
            .len(),
        3
    );
    recovered.stop_worker(&worker, None).unwrap();
    assert!(original.tasks.tasks.lock().unwrap().is_empty());
    assert_eq!(
        recovered
            .execution_termination(&worker)
            .unwrap()
            .unwrap()
            .execution_id,
        original.tasks.execution_id
    );
}
