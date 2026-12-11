//! Component coverage of the real Controller inbox, command ledger, Worker and
//! Session store. The model provider and Prompt dependency are controlled at their
//! boundaries; notification durability is reread from the real filesystem store.
//! Unpublished endpoints allow deterministic delivery/admission fault injection;
//! published endpoints exercise public APIs through state validation and effects.
use super::*;
use crate::feature::FeatureRegistryBuilder;
use futures_util::poll;
use session_store::{CombinedStore, FsStore, FsWorkerStore};
use tempfile::TempDir;

#[derive(Clone)]
struct HeldProvider {
    starts: mpsc::UnboundedSender<()>,
    finish: Arc<tokio::sync::Notify>,
}

#[async_trait::async_trait]
impl LlmClient for HeldProvider {
    fn clone_boxed(&self) -> Box<dyn LlmClient> {
        Box::new(self.clone())
    }
    async fn stream(
        &self,
        _: agen::llm_client::Request,
    ) -> Result<
        std::pin::Pin<
            Box<
                dyn futures_util::Stream<
                        Item = Result<
                            agen::llm_client::event::Event,
                            agen::llm_client::ClientError,
                        >,
                    > + Send,
            >,
        >,
        agen::llm_client::ClientError,
    > {
        self.starts.send(()).unwrap();
        self.finish.notified().await;
        Ok(Box::pin(futures_util::stream::iter([Ok(
            agen::llm_client::event::Event::Status(agen::llm_client::event::StatusEvent {
                status: agen::llm_client::event::ResponseStatus::Completed,
            }),
        )])))
    }
}

type Initialized = InitializedWorkerController<HeldProvider, CombinedStore<FsStore, FsWorkerStore>>;

async fn initialized(
    temp: &TempDir,
) -> (
    Initialized,
    mpsc::UnboundedReceiver<()>,
    Arc<tokio::sync::Notify>,
) {
    initialized_with_rewrite(temp, None).await
}

async fn initialized_with_rewrite(
    temp: &TempDir,
    rewrite: Option<HeldRewrite>,
) -> (
    Initialized,
    mpsc::UnboundedReceiver<()>,
    Arc<tokio::sync::Notify>,
) {
    initialized_with_options(temp, rewrite, false).await
}

async fn initialized_with_options(
    temp: &TempDir,
    rewrite: Option<HeldRewrite>,
    flow_enabled: bool,
) -> (
    Initialized,
    mpsc::UnboundedReceiver<()>,
    Arc<tokio::sync::Notify>,
) {
    initialized_with_workspace(
        temp,
        rewrite,
        flow_enabled,
        crate::WorkerWorkspaceContext::no_workspace(),
    )
    .await
}

async fn initialized_with_workspace(
    temp: &TempDir,
    rewrite: Option<HeldRewrite>,
    flow_enabled: bool,
    workspace: crate::WorkerWorkspaceContext,
) -> (
    Initialized,
    mpsc::UnboundedReceiver<()>,
    Arc<tokio::sync::Notify>,
) {
    let (starts, started) = mpsc::unbounded_channel();
    let finish = Arc::new(tokio::sync::Notify::new());
    let client = HeldProvider {
        starts,
        finish: finish.clone(),
    };
    let mut manifest = manifest::WorkerManifest::from_toml(
        "[worker]\nname='command-test'\n[model]\nscheme='anthropic'\nmodel_id='scripted'\n[engine]\n[scope]\nallow=[]",
    ).unwrap();
    manifest.feature.flow.enabled = flow_enabled;
    manifest.compaction = Some(manifest::CompactionConfig {
        retained_tokens: 0,
        ..Default::default()
    });
    let engine =
        agen::Engine::<_, agen::state::Mutable, crate::SessionHistoryMetadata>::new_annotated(
            client,
        );
    let store = CombinedStore::new(
        FsStore::new(temp.path().join("sessions")).unwrap(),
        FsWorkerStore::new(temp.path().join("workers")).unwrap(),
    );
    let mut worker = Worker::new(
        manifest,
        engine,
        store,
        workspace,
        crate::WorkerFilesystemAuthority::None,
        manifest::Scope::empty(),
    )
    .await
    .unwrap();
    worker.set_system_prompt_template(
        crate::SystemPromptTemplate::parse("default", crate::PromptCatalogSource::builtins_only())
            .unwrap(),
    );
    if let Some(rewrite) = rewrite {
        let mut registry = FeatureRegistryBuilder::new();
        registry.add_module(rewrite);
        assert!(!worker.install_features(registry).has_errors());
    }
    (
        WorkerController::initialize(worker, temp.path(), None)
            .await
            .unwrap(),
        started,
        finish,
    )
}

async fn bounded<T>(future: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(5), future)
        .await
        .expect("command test deadline")
}

async fn wait_idle(events: &mut broadcast::Receiver<Event>, newer_than: u64) {
    bounded(async {
        loop {
            if matches!(events.recv().await.unwrap(), Event::WorkerState { snapshot } if snapshot.state == WorkerState::Idle && snapshot.state_sequence > newer_than) { break; }
        }
    }).await;
}

async fn shutdown(
    handle: WorkerHandle,
    report: ShutdownReceiver,
    task: tokio::task::JoinHandle<()>,
) {
    let ack = bounded(handle.send_host_command(WorkerCommandKind::Shutdown))
        .await
        .unwrap();
    assert_eq!(ack.disposition, WorkerCommandDisposition::Accepted);
    bounded(report).await.unwrap();
    bounded(task).await.unwrap();
}

#[derive(Debug, Default)]
struct PromptDependency {
    unavailable: std::sync::atomic::AtomicBool,
    attempts: std::sync::atomic::AtomicUsize,
}

impl crate::WorkspaceClient for PromptDependency {
    fn workspace_id(&self) -> Option<&str> {
        None
    }
    fn kind(&self) -> &str {
        "controlled-prompt-dependency"
    }
    fn is_available(&self) -> bool {
        true
    }
    fn execute(
        &self,
        _: crate::WorkspaceRequest,
    ) -> Result<crate::WorkspaceResponse, crate::WorkspaceClientError> {
        panic!("unexpected Workspace request");
    }
    fn current_prompt_projection(
        &self,
    ) -> Result<Option<crate::worker::WorkspacePromptCatalogResolution>, crate::WorkspaceClientError>
    {
        self.attempts.fetch_add(1, Ordering::SeqCst);
        if self.unavailable.load(Ordering::SeqCst) {
            Err(crate::WorkspaceClientError::Unavailable(
                "Server is offline".into(),
            ))
        } else {
            Ok(None)
        }
    }
}

async fn dependency_paused(
    temp: &TempDir,
) -> (
    WorkerHandle,
    ShutdownReceiver,
    tokio::task::JoinHandle<()>,
    mpsc::UnboundedReceiver<()>,
    Arc<tokio::sync::Notify>,
    Arc<PromptDependency>,
    broadcast::Receiver<Event>,
) {
    let dependency = Arc::new(PromptDependency::default());
    let workspace = crate::WorkerWorkspaceContext::with_client(None, dependency.clone());
    let (mut endpoint, starts, finish) =
        initialized_with_workspace(temp, None, false, workspace).await;
    endpoint.worker = endpoint
        .worker
        .with_notification_coalesce_delay(Duration::ZERO);
    let (handle, report, task) = endpoint.publish().await.unwrap();
    let mut events = handle.subscribe();
    dependency.attempts.store(0, Ordering::SeqCst);
    dependency.unavailable.store(true, Ordering::SeqCst);
    handle
        .send(Method::Notify {
            notification_request_id: protocol::new_submission_request_id(),
            message: "original notification".into(),
        })
        .await
        .unwrap();
    wait_dependency_pause(&mut events).await;
    assert_eq!(dependency.attempts.load(Ordering::SeqCst), 1);
    (handle, report, task, starts, finish, dependency, events)
}

async fn wait_dependency_pause(events: &mut broadcast::Receiver<Event>) {
    bounded(async {
        loop {
            if matches!(events.recv().await.unwrap(), Event::WorkerState { snapshot } if snapshot.catalog_status() == WorkerStatus::Paused) {
                break;
            }
        }
    }).await;
}

async fn inbox_barrier(handle: &WorkerHandle, events: &mut broadcast::Receiver<Event>) {
    handle.send(Method::ListPendingSubmissions).await.unwrap();
    bounded(async {
        loop {
            if matches!(
                events.recv().await.unwrap(),
                Event::PendingSubmissionsChanged { .. }
            ) {
                break;
            }
        }
    })
    .await;
}

fn saved_entries(handle: &WorkerHandle) -> Vec<LogEntry> {
    handle
        .artifact_store
        .list_segments(handle.session_id)
        .unwrap()
        .into_iter()
        .flat_map(|segment| {
            handle
                .artifact_store
                .read_all(handle.session_id, segment)
                .unwrap()
        })
        .collect()
}

#[tokio::test]
async fn prompt_projection_failure_holds_notifications_until_explicit_resume() {
    let temp = TempDir::new().unwrap();
    let _sandbox =
        crate::runtime::worker_allocation::test_util::RuntimeDirSandbox::new(temp.path());
    let (handle, report, task, mut starts, finish, dependency, mut events) =
        dependency_paused(&temp).await;
    assert!(starts.try_recv().is_err());
    assert!(
        !saved_entries(&handle)
            .iter()
            .any(|entry| matches!(entry, LogEntry::Invoke { .. }))
    );

    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(60)).await;
    tokio::time::resume();
    handle
        .send(Method::Notify {
            notification_request_id: protocol::new_submission_request_id(),
            message: "additional notification".into(),
        })
        .await
        .unwrap();
    handle
        .send(Method::NotifyTracked {
            receipt_scope: protocol::NotificationReceiptScope::Source,
            notification_request_id: protocol::new_submission_request_id(),
            message: "tracked notification".into(),
            source: protocol::AuthenticatedInputSource::UntrustedWire,
        })
        .await
        .unwrap();
    handle
        .send(Method::WorkerEvent(protocol::WorkerEvent::TurnEnded {
            worker_name: "child".into(),
        }))
        .await
        .unwrap();
    inbox_barrier(&handle, &mut events).await;
    assert_eq!(
        handle.shared_state.snapshot().catalog_status(),
        WorkerStatus::Paused
    );
    assert_eq!(dependency.attempts.load(Ordering::SeqCst), 1);
    let entries = saved_entries(&handle);
    let checkpoint = entries
        .iter()
        .rev()
        .find_map(|entry| match entry {
            LogEntry::Extension {
                domain, payload, ..
            } if domain == "worker.pending_activations.v1" => Some(payload),
            _ => None,
        })
        .unwrap();
    let pending: Vec<_> = ["pending_notifications", "activating_notification"]
        .into_iter()
        .flat_map(|key| checkpoint[key].as_array().into_iter().flatten())
        .map(|notification| notification["message"].as_str().unwrap())
        .collect();
    for message in [
        "original notification",
        "additional notification",
        "tracked notification",
    ] {
        assert!(pending.contains(&message), "notification lost: {message}");
    }

    let retry = bounded(handle.send_host_command(WorkerCommandKind::Resume))
        .await
        .unwrap();
    assert_eq!(retry.disposition, WorkerCommandDisposition::Accepted);
    wait_dependency_pause(&mut events).await;
    assert_eq!(dependency.attempts.load(Ordering::SeqCst), 2);
    assert_eq!(
        bounded(handle.send_command(Method::Resume {
            command: WorkerCommandEnvelope::new(retry.command_id)
        }))
        .await
        .unwrap(),
        retry
    );
    inbox_barrier(&handle, &mut events).await;
    assert_eq!(dependency.attempts.load(Ordering::SeqCst), 2);

    dependency.unavailable.store(false, Ordering::SeqCst);
    bounded(handle.send_host_command(WorkerCommandKind::Resume))
        .await
        .unwrap();
    bounded(starts.recv()).await.unwrap();
    assert_eq!(dependency.attempts.load(Ordering::SeqCst), 3);
    let entries = saved_entries(&handle);
    assert_eq!(
        entries
            .iter()
            .filter(|entry| matches!(
                entry,
                LogEntry::Invoke {
                    trigger: protocol::InvokeKind::Notify,
                    ..
                }
            ))
            .count(),
        1
    );
    assert!(
        !entries
            .iter()
            .any(|entry| matches!(entry, LogEntry::RunResumed { .. }))
    );
    for message in [
        "original notification",
        "additional notification",
        "tracked notification",
    ] {
        assert_eq!(entries.iter().filter(|entry| matches!(entry,
            LogEntry::AnnotatedSystemItem { entry, .. } if matches!(&entry.item, session_store::SystemItem::Notification { message: saved, .. } if saved == message)
        )).count(), 1, "notification must be committed exactly once: {message}");
    }
    finish.notify_one();
    wait_idle(&mut events, retry.state.state_sequence).await;
    shutdown(handle, report, task).await;
}

#[tokio::test]
async fn prompt_projection_failure_cancel_keeps_notification_gate_until_fresh_input() {
    let temp = TempDir::new().unwrap();
    let _sandbox =
        crate::runtime::worker_allocation::test_util::RuntimeDirSandbox::new(temp.path());
    let (handle, report, task, mut starts, finish, dependency, mut events) =
        dependency_paused(&temp).await;
    let cancel = bounded(handle.send_host_command(WorkerCommandKind::Cancel))
        .await
        .unwrap();
    assert_eq!(cancel.disposition, WorkerCommandDisposition::Accepted);
    wait_idle(&mut events, cancel.state.state_sequence).await;
    handle
        .send(Method::Notify {
            notification_request_id: protocol::new_submission_request_id(),
            message: "notification after cancel".into(),
        })
        .await
        .unwrap();
    handle
        .send(Method::WorkerEvent(protocol::WorkerEvent::TurnEnded {
            worker_name: "child".into(),
        }))
        .await
        .unwrap();
    inbox_barrier(&handle, &mut events).await;
    assert_eq!(
        handle.shared_state.snapshot().catalog_status(),
        WorkerStatus::Idle
    );
    assert_eq!(dependency.attempts.load(Ordering::SeqCst), 1);
    assert!(starts.try_recv().is_err());
    let before_failed_input = handle.shared_state.snapshot().state_sequence;
    handle
        .send(Method::submit_text(
            "still-offline",
            "try while Server is offline",
        ))
        .await
        .unwrap();
    wait_idle(&mut events, before_failed_input).await;
    assert_eq!(dependency.attempts.load(Ordering::SeqCst), 2);
    handle
        .send(Method::Notify {
            notification_request_id: protocol::new_submission_request_id(),
            message: "notification after failed input".into(),
        })
        .await
        .unwrap();
    inbox_barrier(&handle, &mut events).await;
    assert_eq!(dependency.attempts.load(Ordering::SeqCst), 2);
    assert!(starts.try_recv().is_err());
    dependency.unavailable.store(false, Ordering::SeqCst);
    handle
        .send(Method::submit_text("fresh-input", "retry after recovery"))
        .await
        .unwrap();
    bounded(starts.recv()).await.unwrap();
    assert_eq!(dependency.attempts.load(Ordering::SeqCst), 3);
    let entries = saved_entries(&handle);
    for message in ["original notification", "notification after cancel"] {
        assert_eq!(entries.iter().filter(|entry| matches!(entry,
            LogEntry::AnnotatedSystemItem { entry, .. } if matches!(&entry.item, session_store::SystemItem::Notification { message: saved, .. } if saved == message)
        )).count(), 1);
    }
    finish.notify_one();
    wait_idle(&mut events, cancel.state.state_sequence).await;
    shutdown(handle, report, task).await;
}

#[tokio::test]
async fn prompt_projection_failure_during_resume_preserves_existing_run() {
    let temp = TempDir::new().unwrap();
    let _sandbox =
        crate::runtime::worker_allocation::test_util::RuntimeDirSandbox::new(temp.path());
    let (handle, report, task, mut starts, finish, dependency, mut events) =
        dependency_paused(&temp).await;
    dependency.unavailable.store(false, Ordering::SeqCst);
    bounded(handle.send_host_command(WorkerCommandKind::Resume))
        .await
        .unwrap();
    bounded(starts.recv()).await.unwrap();
    let pause = bounded(handle.send_host_command(WorkerCommandKind::Pause))
        .await
        .unwrap();
    assert_eq!(pause.disposition, WorkerCommandDisposition::Accepted);
    finish.notify_one();
    wait_dependency_pause(&mut events).await;

    dependency.unavailable.store(true, Ordering::SeqCst);
    bounded(handle.send_host_command(WorkerCommandKind::Resume))
        .await
        .unwrap();
    wait_dependency_pause(&mut events).await;
    assert_eq!(dependency.attempts.load(Ordering::SeqCst), 3);
    handle
        .send(Method::Notify {
            notification_request_id: protocol::new_submission_request_id(),
            message: "notification during blocked resume".into(),
        })
        .await
        .unwrap();
    inbox_barrier(&handle, &mut events).await;
    assert_eq!(dependency.attempts.load(Ordering::SeqCst), 3);
    dependency.unavailable.store(false, Ordering::SeqCst);
    bounded(handle.send_host_command(WorkerCommandKind::Resume))
        .await
        .unwrap();
    bounded(starts.recv()).await.unwrap();
    assert_eq!(dependency.attempts.load(Ordering::SeqCst), 4);
    let entries = saved_entries(&handle);
    assert_eq!(
        entries
            .iter()
            .filter(|entry| matches!(entry, LogEntry::RunResumed { .. }))
            .count(),
        1
    );
    assert_eq!(
        entries
            .iter()
            .filter(|entry| matches!(entry, LogEntry::Invoke { .. }))
            .count(),
        1
    );
    finish.notify_one();
    wait_idle(&mut events, pause.state.state_sequence).await;
    shutdown(handle, report, task).await;
}

#[tokio::test]
async fn queued_host_commands_allocate_only_after_external_dequeue_admission() {
    let temp = TempDir::new().unwrap();
    let _sandbox =
        crate::runtime::worker_allocation::test_util::RuntimeDirSandbox::new(temp.path());
    let (mut endpoint, _, _) = initialized(&temp).await;
    let handle = endpoint.handle.clone();
    let stale_observation = handle.shared_state.snapshot();
    handle
        .send(Method::Pause {
            command: WorkerCommandEnvelope::new(50_000),
        })
        .await
        .unwrap();
    let cancel = handle.send_host_command(WorkerCommandKind::Cancel);
    let compact = handle.send_host_command(WorkerCommandKind::Compact);
    let shutdown = handle.send_host_command(WorkerCommandKind::Shutdown);
    tokio::pin!(cancel, compact, shutdown);
    assert!(poll!(&mut cancel).is_pending());
    assert!(poll!(&mut compact).is_pending());
    assert!(poll!(&mut shutdown).is_pending());
    // Even shared state still has the old ID: enqueue did not issue IDs.
    assert_eq!(handle.shared_state.snapshot(), stale_observation);
    let external = bounded(endpoint.method_rx.recv())
        .await
        .map(|input| input.method)
        .unwrap();
    assert!(matches!(external, Method::Pause { command } if command.command_id == 50_000));
    for (kind, expected_id) in [
        (WorkerCommandKind::Cancel, 50_001),
        (WorkerCommandKind::Compact, 50_002),
        (WorkerCommandKind::Shutdown, 50_003),
    ] {
        let method = bounded(endpoint.method_rx.recv())
            .await
            .map(|input| input.method)
            .unwrap();
        assert_eq!(
            commands::command_identity(&method),
            Some((WorkerCommandEnvelope::new(expected_id), kind))
        );
        acknowledge_command(
            &handle.working_event_tx,
            &endpoint.shared_state,
            expected_id,
            kind,
            WorkerCommandDisposition::Accepted,
        );
    }
    assert_eq!(bounded(cancel).await.unwrap().command_id, 50_001);
    assert_eq!(bounded(compact).await.unwrap().command_id, 50_002);
    assert_eq!(bounded(shutdown).await.unwrap().command_id, 50_003);
}

#[tokio::test]
async fn pending_exact_retry_joins_original_reply_and_completed_retry_has_no_second_dispatch() {
    let temp = TempDir::new().unwrap();
    let _sandbox =
        crate::runtime::worker_allocation::test_util::RuntimeDirSandbox::new(temp.path());
    let (mut endpoint, _, _) = initialized(&temp).await;
    let handle = endpoint.handle.clone();
    let method = Method::Cancel {
        command: WorkerCommandEnvelope::new(7),
    };
    let first = handle.send_command(method.clone());
    let retry = handle.send_command(method.clone());
    tokio::pin!(first, retry);
    assert!(poll!(&mut first).is_pending());
    assert!(poll!(&mut retry).is_pending());
    assert!(matches!(
        bounded(endpoint.method_rx.recv())
            .await
            .map(|input| input.method),
        Some(Method::Cancel { .. })
    ));
    handle.send(Method::ListWorkers).await.unwrap();
    // The retry is consumed into the existing ledger, not returned to a handler.
    assert!(matches!(
        bounded(endpoint.method_rx.recv())
            .await
            .map(|input| input.method),
        Some(Method::ListWorkers)
    ));
    assert!(poll!(&mut retry).is_pending());
    acknowledge_command(
        &handle.working_event_tx,
        &endpoint.shared_state,
        7,
        WorkerCommandKind::Cancel,
        WorkerCommandDisposition::Accepted,
    );
    let original = bounded(first).await.unwrap();
    assert_eq!(bounded(retry).await.unwrap(), original);
    endpoint.shared_state.transition(WorkerState::Idle);
    let replay = handle.send_command(method);
    tokio::pin!(replay);
    assert!(poll!(&mut replay).is_pending());
    handle.send(Method::ListWorkers).await.unwrap();
    assert!(matches!(
        bounded(endpoint.method_rx.recv())
            .await
            .map(|input| input.method),
        Some(Method::ListWorkers)
    ));
    assert_eq!(bounded(replay).await.unwrap(), original);
}

#[tokio::test]
async fn public_commands_preserve_invalid_retry_conflict_stale_and_host_admission() {
    let temp = TempDir::new().unwrap();
    let _sandbox =
        crate::runtime::worker_allocation::test_util::RuntimeDirSandbox::new(temp.path());
    let (endpoint, mut starts, finish) = initialized(&temp).await;
    let (handle, report, task) = endpoint.publish().await.unwrap();
    let mut events = handle.subscribe();
    let pause = Method::Pause {
        command: WorkerCommandEnvelope::new(900),
    };
    let invalid = bounded(handle.send_command(pause.clone())).await.unwrap();
    assert_eq!(invalid.disposition, WorkerCommandDisposition::InvalidState);
    handle
        .send(Method::submit_text("run-for-retry", "held run"))
        .await
        .unwrap();
    bounded(starts.recv()).await.unwrap();
    assert_eq!(bounded(handle.send_command(pause)).await.unwrap(), invalid);
    assert!(matches!(
        handle.shared_state.snapshot().state,
        WorkerState::Busy(WorkerBusyState::Run(WorkerRunState::Running))
    ));
    for (method, expected) in [
        (
            Method::Cancel {
                command: WorkerCommandEnvelope::new(900),
            },
            WorkerCommandDisposition::Conflict,
        ),
        (
            Method::Cancel {
                command: WorkerCommandEnvelope::new(899),
            },
            WorkerCommandDisposition::StaleCommandId,
        ),
    ] {
        assert_eq!(
            bounded(handle.send_command(method))
                .await
                .unwrap()
                .disposition,
            expected
        );
    }
    let compact = bounded(handle.send_host_command(WorkerCommandKind::Compact))
        .await
        .unwrap();
    assert_eq!(compact.command_id, 901);
    assert_eq!(compact.disposition, WorkerCommandDisposition::InvalidState);
    // Allow normal completion, then verify Cancel's invalid state is correlated,
    // not mistaken for enqueue success or compact's disposition.
    finish.notify_one();
    wait_idle(&mut events, invalid.state.state_sequence).await;
    let cancel = bounded(handle.send_host_command(WorkerCommandKind::Cancel))
        .await
        .unwrap();
    assert_eq!(cancel.command_id, 902);
    assert_eq!(cancel.command, WorkerCommandKind::Cancel);
    assert_eq!(cancel.disposition, WorkerCommandDisposition::InvalidState);
    shutdown(handle, report, task).await;
}

#[tokio::test]
async fn accepted_cancel_retry_after_run_exit_replays_without_new_history_or_state_effect() {
    let temp = TempDir::new().unwrap();
    let _sandbox =
        crate::runtime::worker_allocation::test_util::RuntimeDirSandbox::new(temp.path());
    let (endpoint, mut starts, _) = initialized(&temp).await;
    let (handle, report, task) = endpoint.publish().await.unwrap();
    let mut events = handle.subscribe();
    handle
        .send(Method::submit_text("cancel-run", "held run"))
        .await
        .unwrap();
    bounded(starts.recv()).await.unwrap();
    let accepted = bounded(handle.send_host_command(WorkerCommandKind::Cancel))
        .await
        .unwrap();
    assert_eq!(accepted.disposition, WorkerCommandDisposition::Accepted);
    assert!(matches!(
        accepted.state.state,
        WorkerState::Busy(WorkerBusyState::Run(WorkerRunState::Cancelling))
    ));
    wait_idle(&mut events, accepted.state.state_sequence).await;
    let entries = handle.committed_entries();
    assert!(entries.iter().any(|entry| matches!(entry, LogEntry::Extension { domain, .. } if domain == "worker.pending_activations.v1")));
    let state = handle.shared_state.snapshot();
    let replay = bounded(handle.send_command(Method::Cancel {
        command: WorkerCommandEnvelope::new(accepted.command_id),
    }))
    .await
    .unwrap();
    assert_eq!(replay, accepted);
    assert_eq!(handle.shared_state.snapshot(), state);
    assert_eq!(
        serde_json::to_value(handle.committed_entries()).unwrap(),
        serde_json::to_value(entries).unwrap()
    );
    shutdown(handle, report, task).await;
}

#[tokio::test]
async fn response_loss_distinguishes_not_delivered_unissued_and_issued_unknown() {
    for dequeued in [false, true] {
        let temp = TempDir::new().unwrap();
        let _sandbox =
            crate::runtime::worker_allocation::test_util::RuntimeDirSandbox::new(temp.path());
        let (mut endpoint, _, _) = initialized(&temp).await;
        let handle = endpoint.handle.clone();
        let response = handle.send_host_command(WorkerCommandKind::Cancel);
        tokio::pin!(response);
        assert!(poll!(&mut response).is_pending());
        if dequeued {
            assert!(matches!(
                bounded(endpoint.method_rx.recv())
                    .await
                    .map(|input| input.method),
                Some(Method::Cancel { .. })
            ));
        }
        drop(endpoint);
        assert_eq!(
            bounded(response).await,
            Err(WorkerCommandSendError::AdmissionUnknown {
                command_id: dequeued.then_some(1),
                command: WorkerCommandKind::Cancel,
            })
        );
        assert_eq!(
            bounded(handle.send_host_command(WorkerCommandKind::Cancel)).await,
            Err(WorkerCommandSendError::NotDelivered {
                command_id: None,
                command: WorkerCommandKind::Cancel,
                reason: WorkerCommandNotDeliveredReason::ControllerClosed,
            })
        );
        assert_eq!(
            bounded(handle.send_command(Method::Pause {
                command: WorkerCommandEnvelope::new(42)
            }))
            .await,
            Err(WorkerCommandSendError::NotDelivered {
                command_id: Some(42),
                command: WorkerCommandKind::Pause,
                reason: WorkerCommandNotDeliveredReason::ControllerClosed,
            })
        );
    }
}

#[tokio::test]
async fn unrelated_broadcast_acknowledgements_cannot_satisfy_direct_command_reply() {
    let temp = TempDir::new().unwrap();
    let _sandbox =
        crate::runtime::worker_allocation::test_util::RuntimeDirSandbox::new(temp.path());
    let (mut endpoint, _, _) = initialized(&temp).await;
    let handle = endpoint.handle.clone();
    let response = handle.send_command(Method::Pause {
        command: WorkerCommandEnvelope::new(42),
    });
    tokio::pin!(response);
    assert!(poll!(&mut response).is_pending());
    for _ in 0..1024 {
        // Internal fault injection stays behind the private Controller boundary.
        let _ = handle.working_event_tx.send(Event::CommandAcknowledged {
            acknowledgement: WorkerCommandAcknowledgement {
                command_id: 42,
                command: WorkerCommandKind::Pause,
                disposition: WorkerCommandDisposition::Accepted,
                state: handle.shared_state.snapshot(),
            },
        });
    }
    assert!(poll!(&mut response).is_pending());
    assert!(matches!(
        bounded(endpoint.method_rx.recv())
            .await
            .map(|input| input.method),
        Some(Method::Pause { .. })
    ));
    acknowledge_command(
        &handle.working_event_tx,
        &endpoint.shared_state,
        42,
        WorkerCommandKind::Pause,
        WorkerCommandDisposition::InvalidState,
    );
    assert_eq!(
        bounded(response).await.unwrap().disposition,
        WorkerCommandDisposition::InvalidState
    );
}

#[tokio::test]
async fn shutdown_exact_retry_reaches_handler_and_replays_recorded_admission() {
    let temp = TempDir::new().unwrap();
    let _sandbox =
        crate::runtime::worker_allocation::test_util::RuntimeDirSandbox::new(temp.path());
    let (mut endpoint, _, _) = initialized(&temp).await;
    let handle = endpoint.handle.clone();
    for _ in 0..2 {
        let response = handle.send_command(Method::Shutdown {
            command: WorkerCommandEnvelope::new(9),
        });
        tokio::pin!(response);
        assert!(poll!(&mut response).is_pending());
        assert!(matches!(
            bounded(endpoint.method_rx.recv())
                .await
                .map(|input| input.method),
            Some(Method::Shutdown { .. })
        ));
        acknowledge_command(
            &handle.working_event_tx,
            &endpoint.shared_state,
            9,
            WorkerCommandKind::Shutdown,
            WorkerCommandDisposition::Accepted,
        );
        assert_eq!(
            bounded(response).await.unwrap().disposition,
            WorkerCommandDisposition::Accepted
        );
    }
}

#[tokio::test]
async fn release_reservation_fences_both_command_apis_but_not_shutdown() {
    let temp = TempDir::new().unwrap();
    let _sandbox =
        crate::runtime::worker_allocation::test_util::RuntimeDirSandbox::new(temp.path());
    let (endpoint, _, _) = initialized(&temp).await;
    let (handle, report, task) = endpoint.publish().await.unwrap();
    let guard = bounded(handle.reserve_subject_release()).await.unwrap();
    assert_eq!(
        bounded(handle.send_host_command(WorkerCommandKind::Cancel)).await,
        Err(WorkerCommandSendError::NotDelivered {
            command_id: None,
            command: WorkerCommandKind::Cancel,
            reason: WorkerCommandNotDeliveredReason::SubjectReleaseReserved,
        })
    );
    assert_eq!(
        bounded(handle.send_command(Method::Compact {
            command: WorkerCommandEnvelope::new(5)
        }))
        .await,
        Err(WorkerCommandSendError::NotDelivered {
            command_id: Some(5),
            command: WorkerCommandKind::Compact,
            reason: WorkerCommandNotDeliveredReason::SubjectReleaseReserved,
        })
    );
    assert_eq!(handle.shared_state.snapshot().last_command_id, 0);
    shutdown(handle, report, task).await;
    drop(guard);
}

#[derive(Clone)]
struct HeldRewrite {
    started: mpsc::UnboundedSender<()>,
    finish: Arc<tokio::sync::Notify>,
}
impl crate::feature::FeatureModule for HeldRewrite {
    fn descriptor(&self) -> crate::feature::FeatureDescriptor {
        crate::feature::FeatureDescriptor::builtin("command-held-rewrite", "Held rewrite")
            .with_hook(crate::feature::HookDeclaration::new(
                "hold",
                crate::feature::FeatureHookPoint::BeforeSessionRewrite,
            ))
    }
    fn install(
        &self,
        context: &mut crate::feature::FeatureInstallContext<'_>,
    ) -> Result<(), crate::feature::FeatureInstallError> {
        context.hooks().add_before_session_rewrite(
            "hold",
            crate::hook::HookExecutionPolicy::fail_closed(),
            self.clone(),
        )?;
        Ok(())
    }
}
#[async_trait::async_trait]
impl crate::hook::Hook<crate::hook::BeforeSessionRewrite> for HeldRewrite {
    async fn call(
        &self,
        context: &crate::hook::BeforeSessionRewriteContext,
    ) -> Result<crate::hook::BeforeSessionRewriteAction, crate::hook::HookError> {
        if context.kind == crate::hook::SessionRewriteKind::Compact {
            self.started.send(()).unwrap();
            self.finish.notified().await;
            return Ok(crate::hook::BeforeSessionRewriteAction::Deny(
                "end isolated compaction".into(),
            ));
        }
        Ok(crate::hook::BeforeSessionRewriteAction::Continue)
    }
}

#[tokio::test]
async fn compact_admission_precedes_completion_and_deferred_ids_do_not_stale_host_cancel() {
    let temp = TempDir::new().unwrap();
    let _sandbox =
        crate::runtime::worker_allocation::test_util::RuntimeDirSandbox::new(temp.path());
    let (rewrite_started, mut rewrites) = mpsc::unbounded_channel();
    let rewrite_finish = Arc::new(tokio::sync::Notify::new());
    let (endpoint, mut starts, finish) = initialized_with_rewrite(
        &temp,
        Some(HeldRewrite {
            started: rewrite_started,
            finish: rewrite_finish.clone(),
        }),
    )
    .await;
    let (handle, report, task) = endpoint.publish().await.unwrap();
    let mut events = handle.subscribe();
    handle
        .send(Method::submit_text(
            "compact-history",
            "history to compact ".repeat(128),
        ))
        .await
        .unwrap();
    bounded(starts.recv()).await.unwrap();
    finish.notify_one();
    wait_idle(&mut events, 0).await;
    let compact = bounded(handle.send_host_command(WorkerCommandKind::Compact))
        .await
        .unwrap();
    assert_eq!(compact.disposition, WorkerCommandDisposition::Accepted);
    bounded(rewrites.recv()).await.unwrap();
    assert!(matches!(
        compact.state.state,
        WorkerState::Busy(WorkerBusyState::Maintenance(
            WorkerMaintenanceState::Compacting
        ))
    ));
    assert_eq!(handle.shared_state.snapshot().state, compact.state.state);
    let replay = bounded(handle.send_command(Method::Compact {
        command: WorkerCommandEnvelope::new(compact.command_id),
    }))
    .await
    .unwrap();
    assert_eq!(replay, compact);
    let deferred = handle.send_command(Method::Resume {
        command: WorkerCommandEnvelope::new(5_000),
    });
    tokio::pin!(deferred);
    assert!(poll!(&mut deferred).is_pending());
    let cancel = bounded(handle.send_host_command(WorkerCommandKind::Cancel))
        .await
        .unwrap();
    assert_eq!(cancel.command_id, 5_001);
    assert_eq!(cancel.disposition, WorkerCommandDisposition::Accepted);
    // Cancellation admission is not proof the held maintenance has exited.
    assert!(matches!(
        handle.shared_state.snapshot().state,
        WorkerState::Busy(WorkerBusyState::Maintenance(_))
    ));
    assert!(poll!(&mut deferred).is_pending());
    rewrite_finish.notify_one();
    wait_idle(&mut events, compact.state.state_sequence).await;
    let deferred = bounded(deferred).await.unwrap();
    assert_eq!(deferred.command_id, 5_000);
    assert_eq!(deferred.disposition, WorkerCommandDisposition::InvalidState);
    assert_eq!(
        bounded(handle.send_command(Method::Compact {
            command: WorkerCommandEnvelope::new(compact.command_id)
        }))
        .await
        .unwrap(),
        compact
    );
    assert!(
        rewrites.try_recv().is_err(),
        "retry must not invoke the rewrite twice"
    );
    shutdown(handle.clone(), report, task).await;
}

#[tokio::test]
async fn command_id_exhaustion_and_non_command_methods_do_not_dispatch_fresh_effects() {
    let temp = TempDir::new().unwrap();
    let _sandbox =
        crate::runtime::worker_allocation::test_util::RuntimeDirSandbox::new(temp.path());
    let (mut endpoint, _, _) = initialized(&temp).await;
    let handle = endpoint.handle.clone();
    assert_eq!(
        bounded(handle.send_command(Method::ListWorkers)).await,
        Err(WorkerCommandSendError::NotACommand)
    );
    assert!(endpoint.method_rx.is_empty());
    handle
        .send(Method::Pause {
            command: WorkerCommandEnvelope::new(u64::MAX),
        })
        .await
        .unwrap();
    assert!(matches!(
        bounded(endpoint.method_rx.recv())
            .await
            .map(|input| input.method),
        Some(Method::Pause { .. })
    ));
    let host = handle.send_host_command(WorkerCommandKind::Cancel);
    tokio::pin!(host);
    assert!(poll!(&mut host).is_pending());
    handle.send(Method::ListWorkers).await.unwrap();
    assert!(matches!(
        bounded(endpoint.method_rx.recv())
            .await
            .map(|input| input.method),
        Some(Method::ListWorkers)
    ));
    assert_eq!(
        bounded(host).await,
        Err(WorkerCommandSendError::NotDelivered {
            command_id: None,
            command: WorkerCommandKind::Cancel,
            reason: WorkerCommandNotDeliveredReason::CommandIdExhausted,
        })
    );
    assert_eq!(handle.shared_state.snapshot().last_command_id, u64::MAX);
}

#[tokio::test(start_paused = true)]
async fn bounded_wait_timeout_does_not_reissue_and_original_request_can_still_receive_admission() {
    let temp = TempDir::new().unwrap();
    let _sandbox =
        crate::runtime::worker_allocation::test_util::RuntimeDirSandbox::new(temp.path());
    let (mut endpoint, _, _) = initialized(&temp).await;
    let handle = endpoint.handle.clone();
    let response = handle.send_host_command(WorkerCommandKind::Cancel);
    tokio::pin!(response);
    assert!(poll!(&mut response).is_pending());
    assert!(
        tokio::time::timeout(Duration::from_millis(10), &mut response)
            .await
            .is_err()
    );
    assert_eq!(handle.shared_state.snapshot().last_command_id, 0);
    let method = bounded(endpoint.method_rx.recv())
        .await
        .map(|input| input.method)
        .unwrap();
    let (envelope, kind) = commands::command_identity(&method).unwrap();
    assert_eq!(envelope.command_id, 1);
    assert!(
        endpoint.method_rx.is_empty(),
        "no automatic reissue on timeout"
    );
    reject_invalid_command_state(
        &handle.working_event_tx,
        &endpoint.shared_state,
        envelope,
        kind,
    );
    let acknowledgement = bounded(response).await.unwrap();
    assert_eq!(acknowledgement.command_id, 1);
    assert_eq!(
        acknowledgement.disposition,
        WorkerCommandDisposition::InvalidState
    );
}

#[tokio::test]
async fn protocol_snapshot_and_live_submit_completion_share_source_sequence() {
    let temp = TempDir::new().unwrap();
    let _sandbox =
        crate::runtime::worker_allocation::test_util::RuntimeDirSandbox::new(temp.path());
    let (endpoint, mut started, finish) = initialized(&temp).await;
    let (handle, report, task) = endpoint.publish().await.unwrap();
    let mut streams = crate::ipc::protocol_session::subscribe_worker_protocol_session(&handle);
    let Event::Snapshot { state: initial, .. } = streams.snapshot_event else {
        panic!("expected protocol snapshot");
    };
    assert_eq!(
        initial,
        protocol::WorkerStateSnapshot {
            state_sequence: 1,
            flow: protocol::WorkerFlowObservation::None,
            ..protocol::WorkerStateSnapshot::initial()
        }
    );
    let request_id = "sequence-submit";
    handle
        .send(Method::submit_text(request_id, "held run"))
        .await
        .unwrap();
    bounded(started.recv()).await.unwrap();
    let running = bounded(async {
        loop {
            if let Event::WorkerState { snapshot } = streams.events.recv().await.unwrap()
                && matches!(
                    snapshot.state,
                    WorkerState::Busy(WorkerBusyState::Run(WorkerRunState::Running))
                )
            {
                break snapshot;
            }
        }
    })
    .await;
    assert_eq!(running.state_sequence, initial.state_sequence + 1);
    assert_eq!(
        running.last_command_id, 0,
        "Submit does not issue lifecycle command IDs"
    );
    let reconnect = crate::ipc::protocol_session::subscribe_worker_protocol_session(&handle);
    assert!(matches!(reconnect.snapshot_event, Event::Snapshot { state, .. } if state == running));
    assert_eq!(handle.shared_state.snapshot(), running);

    finish.notify_one();
    let finished = bounded(async {
        loop {
            if let Event::WorkerState { snapshot } = streams.events.recv().await.unwrap()
                && snapshot.last_finished_submission_request_id.as_deref() == Some(request_id)
            {
                break snapshot;
            }
        }
    })
    .await;
    assert_eq!(finished.state_sequence, running.state_sequence + 1);
    assert_eq!(finished.state, WorkerState::Idle);
    assert_eq!(finished.last_command_id, 0);
    assert_eq!(handle.shared_state.snapshot(), finished);
    assert!(matches!(handle.snapshot_event(), Event::Snapshot { state, .. } if state == finished));
    shutdown(handle, report, task).await;
}

#[tokio::test]
async fn command_only_snapshot_mutation_is_published_before_effects_and_retries_do_not_advance() {
    let temp = TempDir::new().unwrap();
    let _sandbox =
        crate::runtime::worker_allocation::test_util::RuntimeDirSandbox::new(temp.path());
    let (mut endpoint, _, _) = initialized(&temp).await;
    let handle = endpoint.handle.clone();
    let mut events = handle.subscribe();
    let method = Method::Pause {
        command: WorkerCommandEnvelope::new(80),
    };
    handle.send(method.clone()).await.unwrap();
    assert!(matches!(
        bounded(endpoint.method_rx.recv())
            .await
            .map(|input| input.method),
        Some(Method::Pause { .. })
    ));
    let Event::WorkerState { snapshot: admitted } = events.try_recv().unwrap() else {
        panic!("command admission must publish its snapshot mutation");
    };
    assert_eq!(admitted.state_sequence, 2);
    assert_eq!(admitted.last_command_id, 80);
    assert_eq!(admitted.state, WorkerState::Idle);
    assert!(matches!(handle.snapshot_event(), Event::Snapshot { state, .. } if state == admitted));
    acknowledge_command(
        &handle.working_event_tx,
        &endpoint.shared_state,
        80,
        WorkerCommandKind::Pause,
        WorkerCommandDisposition::InvalidState,
    );
    assert!(
        matches!(events.try_recv().unwrap(), Event::CommandAcknowledged { acknowledgement } if acknowledgement.state == admitted)
    );

    handle.send(method).await.unwrap();
    handle.send(Method::ListWorkers).await.unwrap();
    assert!(matches!(
        bounded(endpoint.method_rx.recv())
            .await
            .map(|input| input.method),
        Some(Method::ListWorkers)
    ));
    assert!(
        matches!(events.try_recv().unwrap(), Event::CommandAcknowledged { acknowledgement } if acknowledgement.state == admitted)
    );
    assert!(matches!(
        events.try_recv(),
        Err(broadcast::error::TryRecvError::Empty)
    ));
    assert_eq!(handle.shared_state.snapshot(), admitted);
}

#[tokio::test]
async fn controller_initialization_owns_flow_transition_configuration() {
    for enabled in [false, true] {
        let temp = TempDir::new().unwrap();
        let _sandbox =
            crate::runtime::worker_allocation::test_util::RuntimeDirSandbox::new(temp.path());
        let (endpoint, _, _) = initialized_with_options(&temp, None, enabled).await;
        assert_eq!(
            endpoint.handle.shared_state.flow_transition_enabled(),
            enabled
        );
        let (handle, report, task) = endpoint.publish().await.unwrap();
        shutdown(handle, report, task).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn selected_protocol_pair_contains_each_published_event_in_snapshot_or_live_not_both() {
    use crate::internal_worker::{InternalWorkerVisibility, test_internal_worker_session};
    use crate::ipc::protocol_session::{
        project_worker_protocol_event, project_worker_protocol_snapshot,
        subscribe_worker_protocol_session,
    };
    use crate::spawn::registry::InternalServiceWorkerRecord;

    let temp = TempDir::new().unwrap();
    let _sandbox =
        crate::runtime::worker_allocation::test_util::RuntimeDirSandbox::new(temp.path());
    let (endpoint, _, _) = initialized(&temp).await;
    let handle = endpoint.handle.clone();
    handle.spawned_registry.attach_parent_protocol(
        handle.working_event_tx.clone(),
        handle.session_id.to_string(),
    );
    let (source, child_tx) = test_internal_worker_session(InternalWorkerVisibility::ParentClient);
    let id = source.session_id_string();
    handle
        .spawned_registry
        .attach_service(InternalServiceWorkerRecord::new(
            "visible-test",
            "same-name",
            source,
        ))
        .unwrap();
    let (private, _private_tx) =
        test_internal_worker_session(InternalWorkerVisibility::ServicePrivate);
    let private_id = private.session_id_string();
    handle
        .spawned_registry
        .attach_service(InternalServiceWorkerRecord::new(
            "private-test",
            "same-name",
            private,
        ))
        .unwrap();
    assert!(project_worker_protocol_snapshot(handle.snapshot_event(), Some(&private_id)).is_err());
    assert!(project_worker_protocol_snapshot(handle.snapshot_event(), Some("same-name")).is_err());

    // Both actual forwarding and selection compete at the publication guard.
    // Whichever wins, the text must be in exactly one side of the returned pair.
    let guard = handle.protocol_snapshot_publish_guard();
    child_tx
        .send(Event::TextDelta {
            text: "boundary text".into(),
        })
        .unwrap();
    let selector = handle.clone();
    let selected_id = id.clone();
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let select = std::thread::spawn(move || {
        started_tx.send(()).unwrap();
        let _guard = selector.protocol_snapshot_publish_guard();
        let streams = subscribe_worker_protocol_session(&selector);
        let snapshot =
            project_worker_protocol_snapshot(streams.snapshot_event, Some(&selected_id)).unwrap();
        (snapshot, streams.events)
    });
    started_rx.recv_timeout(Duration::from_secs(1)).unwrap();
    drop(guard);
    let (snapshot, mut events) = select.join().unwrap();
    let Event::InternalWorkerSnapshot { snapshot } = snapshot else {
        panic!("expected selected published snapshot");
    };
    assert!(snapshot.session.is_some());
    assert!(
        snapshot.greeting.is_none(),
        "selection does not manufacture metadata"
    );
    let in_snapshot = snapshot.in_flight.blocks.iter().any(|block| {
        matches!(block, protocol::InFlightBlock::Text { text, .. } if text == "boundary text")
    });
    if in_snapshot {
        assert!(matches!(
            events.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
    } else {
        let event = bounded(events.recv()).await.unwrap();
        assert!(
            matches!(project_worker_protocol_event(event, Some(&id)), Some(Event::TextDelta { text }) if text == "boundary text")
        );
    }
    let Event::Snapshot {
        internal_workers, ..
    } = handle.snapshot_event()
    else {
        panic!("expected raw full root snapshot");
    };
    assert_eq!(
        internal_workers.len(),
        1,
        "ServicePrivate must not enter the published tree"
    );
    assert!(
        internal_workers[0].session.is_some(),
        "raw cache/restore snapshots retain bodies"
    );
    handle.spawned_registry.stop_service(&id).await.unwrap();
    handle
        .spawned_registry
        .stop_service(&private_id)
        .await
        .unwrap();
}
