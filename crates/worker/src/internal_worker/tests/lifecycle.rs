//! Real Worker/Engine/actor/Store connections with a scripted model. File-store
//! cases reopen committed history; they do not establish Host restart, child
//! discovery, or parent model processing. Part of the normal worker lib suite.
use super::*;
use InternalWorkerLifecycleFact as Fact;
use std::time::Duration;
use tokio::sync::mpsc;

async fn actor(
    client: Box<dyn LlmClient>,
    limit: Option<u32>,
) -> (
    InternalWorkerSessionHandle,
    mpsc::UnboundedReceiver<InternalWorkerLifecycleEvent>,
    mpsc::Sender<()>,
) {
    configured_actor(client, limit, |_| {}).await
}

async fn configured_actor(
    client: Box<dyn LlmClient>,
    limit: Option<u32>,
    configure: impl FnOnce(&mut Worker<Box<dyn LlmClient>, EphemeralSessionStore>),
) -> (
    InternalWorkerSessionHandle,
    mpsc::UnboundedReceiver<InternalWorkerLifecycleEvent>,
    mpsc::Sender<()>,
) {
    configured_actor_with_store(EphemeralSessionStore::default(), client, limit, configure).await
}

async fn configured_actor_with_store<St>(
    store: St,
    client: Box<dyn LlmClient>,
    limit: Option<u32>,
    configure: impl FnOnce(&mut Worker<Box<dyn LlmClient>, St>),
) -> (
    InternalWorkerSessionHandle,
    mpsc::UnboundedReceiver<InternalWorkerLifecycleEvent>,
    mpsc::Sender<()>,
)
where
    St: Store + session_store::WorkerMetadataStore + Clone + 'static,
{
    configured_actor_with_recovery(
        store,
        client,
        limit,
        InternalSessionRecovery::Idle,
        configure,
    )
    .await
}

async fn configured_actor_with_recovery<St>(
    store: St,
    client: Box<dyn LlmClient>,
    limit: Option<u32>,
    recovery: InternalSessionRecovery,
    configure: impl FnOnce(&mut Worker<Box<dyn LlmClient>, St>),
) -> (
    InternalWorkerSessionHandle,
    mpsc::UnboundedReceiver<InternalWorkerLifecycleEvent>,
    mpsc::Sender<()>,
)
where
    St: Store + session_store::WorkerMetadataStore + Clone + 'static,
{
    let mut engine =
        Engine::<_, agen::state::Mutable, crate::SessionHistoryMetadata>::new_annotated(client);
    engine.set_max_turns(limit);
    let cancel = engine.cancel_sender();
    let mut worker = Worker::new(
        manifest(),
        engine,
        store.clone(),
        WorkerWorkspaceContext::no_workspace(),
        WorkerFilesystemAuthority::None,
        Scope::empty(),
    )
    .await
    .unwrap();
    worker.disable_manifest_lifecycle_features();
    configure(&mut worker);
    let (tx, rx) = mpsc::unbounded_channel();
    let handle = prepare_internal_worker_session_with_recovery(
        worker,
        store,
        InternalWorkerVisibility::ParentClient,
        None,
        Some(Arc::new(move |event| {
            let _ = tx.send(event);
        })),
        None,
        recovery,
    )
    .await
    .unwrap();
    (handle, rx, cancel)
}

async fn next(
    rx: &mut mpsc::UnboundedReceiver<InternalWorkerLifecycleEvent>,
) -> InternalWorkerLifecycleEvent {
    tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap()
}

fn finished() -> Box<dyn LlmClient> {
    Box::new(OneTurnClient {
        calls: Arc::default(),
    })
}

fn held() -> (Box<dyn LlmClient>, Arc<tokio::sync::Notify>) {
    let entered = Arc::new(tokio::sync::Notify::new());
    (
        Box::new(PendingClient {
            calls: Arc::default(),
            entered: entered.clone(),
        }),
        entered,
    )
}

#[tokio::test]
async fn injected_file_store_reopens_actor_history_and_lifecycle_sources() {
    use session_store::{CombinedStore, WorkerAggregateStore, WorkerSessionStore};

    let temp = tempfile::tempdir().unwrap();
    let session_root = temp.path().join("session");
    let store = CombinedStore::new(
        WorkerSessionStore::new(&session_root).unwrap(),
        WorkerAggregateStore::new(temp.path(), "parent").unwrap(),
    );
    let (handle, mut events, _) =
        configured_actor_with_store(store, finished(), None, |_| {}).await;
    handle.send("retain this input").await.unwrap();
    let run = next(&mut events).await;
    assert_eq!(run.fact, Fact::RunFinished);
    assert!(run.source_recorded);
    assert_eq!(
        handle.wait_until_idle().await,
        InternalWorkerSessionStatus::Idle
    );
    handle.stop().await.unwrap();
    let stop = next(&mut events).await;
    assert!(matches!(stop.fact, Fact::Stopped { .. }));
    assert!(stop.source_recorded);
    let session: SessionId = handle.session_id_string().parse().unwrap();
    let snapshot = handle.entries();
    drop(handle);

    let reopened = WorkerSessionStore::open_read_only(&session_root).unwrap();
    assert_eq!(reopened.list_sessions().unwrap(), vec![session]);
    let segments = reopened.list_segments(session).unwrap();
    assert_eq!(segments.len(), 1);
    let saved = reopened.read_all(session, segments[0]).unwrap();
    assert_eq!(
        serde_json::to_value(&saved).unwrap(),
        serde_json::to_value(&snapshot).unwrap()
    );
    assert!(saved.iter().any(|entry| matches!(entry,
        LogEntry::AnnotatedUserInput { segments, .. }
        if segments.iter().any(|segment| matches!(segment,
            protocol::Segment::Text { content } if content == "retain this input")))));
    for source in [&run, &stop] {
        assert_eq!(source.session_id, session.to_string());
        assert_eq!(
            saved
                .iter()
                .filter(|entry| matches!(entry,
            LogEntry::Extension { domain, payload, .. }
            if domain == "internal_worker_lifecycle" && payload["source_id"] == source.source_id))
                .count(),
            1
        );
    }
    let terminal = run.terminal_entry_id.unwrap();
    assert!(saved.iter().any(|entry| matches!(entry,
        LogEntry::RunCompleted { entry_id: Some(id), .. } if id.0 == terminal)));
}

#[tokio::test]
async fn continued_runs_and_concurrent_idle_stops_keep_separate_source_facts() {
    let (handle, mut events, _) = actor(finished(), None).await;
    let mut runs = Vec::new();
    for _ in 0..2 {
        handle.send("same input").await.unwrap();
        runs.push(next(&mut events).await);
        assert_eq!(
            handle.wait_until_idle().await,
            InternalWorkerSessionStatus::Idle
        );
    }
    let (left, right) = tokio::join!(handle.stop(), handle.stop());
    left.unwrap();
    right.unwrap();
    let stop = next(&mut events).await;
    handle.stop().await.unwrap();
    assert!(events.try_recv().is_err());
    assert_eq!(runs[0].fact, Fact::RunFinished);
    assert_eq!(runs[1].fact, Fact::RunFinished);
    assert_ne!(runs[0].source_id, runs[1].source_id);
    assert_ne!(runs[0].input_id, runs[1].input_id);
    assert_eq!(
        stop.fact,
        Fact::Stopped {
            reason: "stop_requested"
        }
    );
    assert_ne!(runs[1].source_id, stop.source_id);
    for event in runs.iter().chain([&stop]) {
        assert_eq!(event.session_id, handle.session_id_string());
        assert!(event.source_recorded);
        assert!(handle.entries().iter().any(|entry| matches!(entry,
            LogEntry::Extension { domain, payload, .. }
            if domain == "internal_worker_lifecycle" && payload["source_id"] == event.source_id)));
    }
    for run in runs {
        let id = run
            .terminal_entry_id
            .expect("only actual committed terminal references");
        assert!(handle.entries().iter().any(|entry| matches!(entry,
            LogEntry::RunCompleted { entry_id: Some(entry_id), .. } if entry_id.0 == id)));
    }
}

#[tokio::test]
async fn running_stop_and_cancel_preserve_the_run_result_before_separate_stop() {
    for manual_stop in [true, false] {
        let (client, entered) = held();
        let (handle, mut events, cancel) = actor(client, None).await;
        handle.send("hold").await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), entered.notified())
            .await
            .unwrap();
        if manual_stop {
            handle.stop().await.unwrap();
        } else {
            cancel.send(()).await.unwrap();
        }
        let run = next(&mut events).await;
        assert_eq!(run.fact, Fact::RunRolledBack);
        let terminal = run
            .terminal_entry_id
            .as_ref()
            .expect("rolled-back cancellation must reference its committed terminal");
        assert_eq!(
            handle
                .entries()
                .iter()
                .filter(|entry| matches!(entry,
                    LogEntry::RunCancelled { entry_id: Some(id), .. } if &id.0 == terminal
                ))
                .count(),
            1
        );
        assert!(
            !handle
                .entries()
                .iter()
                .any(|entry| matches!(entry, LogEntry::AnnotatedUserInput { .. }))
        );
        let stopped = next(&mut events).await;
        assert_eq!(
            stopped.fact,
            Fact::Stopped {
                reason: if manual_stop {
                    "stop_requested"
                } else {
                    "run_terminal"
                }
            }
        );
        assert_ne!(run.source_id, stopped.source_id);
        assert!(matches!(
            handle.wait_for_turn_outcome().await,
            Some(InternalWorkerTurnOutcome::Completed(
                WorkerRunResult::Cancelled | WorkerRunResult::RolledBack
            ))
        ));
        assert_eq!(handle.status(), InternalWorkerSessionStatus::Stopped);
        handle.stop().await.unwrap();
    }
}

#[tokio::test]
async fn rolled_back_cancel_terminal_save_failure_is_not_reported_as_saved_cancellation() {
    let (client, entered) = held();
    let store = EphemeralSessionStore::default();
    let (handle, mut events, cancel) =
        configured_actor_with_store(store.clone(), client, None, |_| {}).await;
    store.fail_next_append_matching(|entry| matches!(entry, LogEntry::RunCancelled { .. }));
    handle.send("cancel before model output").await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .unwrap();
    cancel.send(()).await.unwrap();
    let run = next(&mut events).await;
    assert_eq!(run.fact, Fact::RunFailed);
    assert!(run.terminal_entry_id.is_none());
    assert!(matches!(next(&mut events).await.fact, Fact::Stopped { .. }));
    assert!(matches!(
        handle.wait_for_turn_outcome().await,
        Some(InternalWorkerTurnOutcome::Failed { .. })
    ));
    assert!(
        !handle.entries().iter().any(|entry| matches!(
            entry,
            LogEntry::AnnotatedUserInput { .. } | LogEntry::RunCancelled { .. }
        )),
        "failed terminal save must not undo input rollback or fabricate committed cancellation"
    );
    handle.stop().await.unwrap();
}

#[derive(Clone)]
struct ReleasedClient {
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Semaphore>,
}

#[async_trait]
impl LlmClient for ReleasedClient {
    fn clone_boxed(&self) -> Box<dyn LlmClient> {
        Box::new(self.clone())
    }
    async fn stream(
        &self,
        request: Request,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<LlmEvent, ClientError>> + Send>>, ClientError>
    {
        self.entered.notify_one();
        self.release.acquire().await.unwrap().forget();
        finished().stream(request).await
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn completion_competing_with_stop_emits_one_run_fact_and_one_stop_fact() {
    let client = ReleasedClient {
        entered: Arc::default(),
        release: Arc::new(tokio::sync::Semaphore::new(0)),
    };
    let (handle, mut events, _) = actor(Box::new(client.clone()), None).await;
    handle.send("finish or stop").await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), client.entered.notified())
        .await
        .unwrap();
    client.release.add_permits(1);
    tokio::time::timeout(Duration::from_secs(5), async {
        let (first, second) = tokio::join!(handle.stop(), handle.stop());
        first.unwrap();
        second.unwrap();
    })
    .await
    .unwrap();
    let run = next(&mut events).await;
    let stop = next(&mut events).await;
    assert!(matches!(
        run.fact,
        Fact::RunFinished | Fact::RunCancelled | Fact::RunRolledBack
    ));
    assert_eq!(
        stop.fact,
        Fact::Stopped {
            reason: "stop_requested"
        }
    );
    assert_ne!(run.source_id, stop.source_id);
    assert_eq!(handle.status(), InternalWorkerSessionStatus::Stopped);
    assert!(events.recv().await.is_none());
    assert_eq!(
        handle
            .entries()
            .iter()
            .filter(|entry| matches!(entry,
                LogEntry::Extension { domain, .. } if domain == "internal_worker_lifecycle"
            ))
            .count(),
        2,
        "one saved source per fact despite competing stops"
    );
}

#[tokio::test]
async fn command_channel_closure_reports_idle_and_running_actor_shutdown() {
    for running in [false, true] {
        let (client, entered) = held();
        let (handle, mut events, _) = actor(client, None).await;
        if running {
            handle.send("hold").await.unwrap();
            tokio::time::timeout(Duration::from_secs(5), entered.notified())
                .await
                .unwrap();
        }
        drop(handle);
        if running {
            assert!(matches!(
                next(&mut events).await.fact,
                Fact::RunCancelled | Fact::RunRolledBack
            ));
        }
        assert_eq!(
            next(&mut events).await.fact,
            Fact::Stopped {
                reason: "command_channel_closed"
            }
        );
        assert!(events.recv().await.is_none());
    }
}

#[tokio::test]
async fn limit_and_provider_failure_are_not_reported_as_success() {
    for (client, limit, expected) in [
        (finished(), Some(0), Fact::RunLimitReached),
        (
            Box::new(FailingClient) as Box<dyn LlmClient>,
            None,
            Fact::RunInterrupted,
        ),
    ] {
        let (handle, mut events, _) = actor(client, limit).await;
        handle.send("run").await.unwrap();
        let event = next(&mut events).await;
        assert_eq!(event.fact, expected);
        assert!(event.terminal_entry_id.is_some());
        assert_eq!(
            next(&mut events).await.fact,
            Fact::Stopped {
                reason: "run_terminal"
            }
        );
        assert_eq!(
            handle.wait_until_idle().await,
            InternalWorkerSessionStatus::Stopped
        );
    }
}

#[derive(Clone)]
struct PanickingClient;
#[async_trait]
impl LlmClient for PanickingClient {
    fn clone_boxed(&self) -> Box<dyn LlmClient> {
        Box::new(self.clone())
    }
    async fn stream(
        &self,
        _: Request,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<LlmEvent, ClientError>> + Send>>, ClientError>
    {
        panic!("private-provider-payload");
    }
}

#[tokio::test]
async fn actor_panic_notifies_unknown_without_fabricating_terminal_or_stop() {
    let (handle, mut events, _) = actor(Box::new(PanickingClient), None).await;
    handle.send("panic").await.unwrap();
    let event = next(&mut events).await;
    assert_eq!(event.fact, Fact::ExecutionUnknown);
    assert!(event.input_id.is_some());
    assert!(event.terminal_entry_id.is_none());
    assert!(!format!("{event:?}").contains("private-provider-payload"));
    assert_eq!(
        handle.wait_until_idle().await,
        InternalWorkerSessionStatus::Failed
    );
    assert!(handle.wait_for_turn_outcome().await.is_none());
    assert!(handle.stop().await.is_err());
    assert!(events.recv().await.is_none());
}

#[tokio::test]
async fn failed_terminal_and_source_appends_do_not_claim_saved_success() {
    let store = EphemeralSessionStore::default();
    let (handle, mut events, _) =
        configured_actor_with_store(store.clone(), finished(), None, |_| {}).await;
    handle.send("successful prior run").await.unwrap();
    let prior = next(&mut events).await;
    assert!(prior.terminal_entry_id.is_some());
    assert_eq!(
        handle.wait_until_idle().await,
        InternalWorkerSessionStatus::Idle
    );
    store.fail_next_append_matching(|entry| matches!(entry, LogEntry::RunCompleted { .. }));
    handle.send("fail terminal save").await.unwrap();
    let event = next(&mut events).await;
    assert_eq!(event.fact, Fact::RunFailed);
    assert_ne!(event.source_id, prior.source_id);
    assert!(
        event.terminal_entry_id.is_none(),
        "failed continuation must not borrow the prior run's terminal"
    );
    assert!(event.source_recorded);
    assert!(matches!(next(&mut events).await.fact, Fact::Stopped { .. }));
    handle.stop().await.unwrap();

    let store = EphemeralSessionStore::default();
    let (handle, mut events, _) =
        configured_actor_with_store(store.clone(), finished(), None, |_| {}).await;
    store.fail_next_append_matching(|entry| matches!(entry, LogEntry::Extension { domain, .. } if domain == "internal_worker_lifecycle"));
    handle.send("fail source save").await.unwrap();
    let event = next(&mut events).await;
    assert_eq!(event.fact, Fact::RunFinished);
    assert!(event.terminal_entry_id.is_some());
    assert!(
        event.source_recorded,
        "the committed terminal is recoverable source evidence even without its optional projection"
    );
    assert!(!handle.entries().iter().any(|entry| matches!(entry, LogEntry::Extension { domain, .. } if domain == "internal_worker_lifecycle")));
    handle.stop().await.unwrap();
}

#[derive(Clone)]
struct OutputThenHold(Arc<tokio::sync::Notify>);

#[async_trait]
impl LlmClient for OutputThenHold {
    fn clone_boxed(&self) -> Box<dyn LlmClient> {
        Box::new(self.clone())
    }
    async fn stream(
        &self,
        _: Request,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<LlmEvent, ClientError>> + Send>>, ClientError>
    {
        use futures_util::StreamExt;
        let entered = self.0.clone();
        Ok(Box::pin(
            futures::stream::iter([
                Ok(LlmEvent::text_block_start(0)),
                Ok(LlmEvent::text_delta(0, "partial output")),
                Ok(LlmEvent::text_block_stop(0, None)),
            ])
            .chain(futures::stream::poll_fn(move |_| {
                entered.notify_one();
                std::task::Poll::Pending
            })),
        ))
    }
}

#[tokio::test]
async fn paused_run_is_not_completed_and_stop_reports_its_unfinished_execution() {
    // A pause before any AI output is intentionally rolled back by Worker; hold
    // after output so this exercises a real resumable pause instead.
    let entered = Arc::new(tokio::sync::Notify::new());
    let client = Box::new(OutputThenHold(entered.clone()));
    let mut pause = None;
    let (handle, mut events, _) = configured_actor(client, None, |worker| {
        pause = Some(worker.engine_mut().pause_sender());
    })
    .await;
    handle.send("pause").await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .unwrap();
    pause.unwrap().send(()).await.unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), handle.wait_until_idle())
            .await
            .unwrap(),
        InternalWorkerSessionStatus::Paused
    );
    assert!(
        events.try_recv().is_err(),
        "paused run is not a terminal source"
    );
    handle.stop().await.unwrap();
    assert_eq!(next(&mut events).await.fact, Fact::ExecutionUnknown);
    assert_eq!(
        next(&mut events).await.fact,
        Fact::Stopped {
            reason: "stop_requested"
        }
    );
}

#[derive(Clone)]
struct FailedCleanup;
#[async_trait]
impl crate::hook::Hook<crate::hook::WorkerStopping> for FailedCleanup {
    async fn call(
        &self,
        _: &crate::hook::WorkerStoppingContext,
    ) -> Result<(), crate::hook::HookError> {
        Err(crate::hook::HookError::new(
            crate::hook::HookErrorCategory::Dependency,
            "cleanup failed",
        ))
    }
}
impl crate::feature::FeatureModule for FailedCleanup {
    fn descriptor(&self) -> crate::feature::FeatureDescriptor {
        crate::feature::FeatureDescriptor::builtin("failed-cleanup", "Failed cleanup").with_hook(
            crate::feature::HookDeclaration::new(
                "cleanup",
                crate::feature::FeatureHookPoint::WorkerStopping,
            ),
        )
    }
    fn install(
        &self,
        context: &mut crate::feature::FeatureInstallContext<'_>,
    ) -> Result<(), crate::feature::FeatureInstallError> {
        context.hooks().add_worker_stopping(
            "cleanup",
            crate::hook::HookExecutionPolicy::fail_closed(),
            self.clone(),
        )?;
        Ok(())
    }
}

#[tokio::test]
async fn cleanup_failure_is_not_a_confirmed_stop_or_successful_stop_ack() {
    let (handle, mut events, _) = configured_actor(finished(), None, |worker| {
        let mut features = FeatureRegistryBuilder::new();
        features.add_module(FailedCleanup);
        let report = worker.install_features(features);
        assert!(report.reports.iter().all(|report| report.installed));
    })
    .await;
    handle.send("run").await.unwrap();
    assert_eq!(next(&mut events).await.fact, Fact::RunFinished);
    handle.wait_until_idle().await;
    assert!(handle.stop().await.is_err());
    assert_eq!(next(&mut events).await.fact, Fact::StopUnconfirmed);
    assert_eq!(handle.status(), InternalWorkerSessionStatus::Failed);
    assert!(handle.stop().await.is_err());
    assert!(events.recv().await.is_none());
}

#[tokio::test]
async fn acceptance_failure_does_not_send_or_publish_running() {
    let store = EphemeralSessionStore::default();
    let calls = Arc::new(AtomicUsize::new(0));
    let (handle, mut events, _) = configured_actor_with_store(
        store.clone(),
        Box::new(OneTurnClient {
            calls: calls.clone(),
        }),
        None,
        |_| {},
    )
    .await;
    assert!(
        !handle.entries().is_empty(),
        "prepare materializes a zero-input head"
    );
    store.fail_next_append_matching(|entry| {
        matches!(entry,
        LogEntry::Extension { domain, .. } if domain == "worker.pending_activations.v1")
    });
    let result = handle
        .send_with_id("not-accepted".into(), "input".into())
        .await;
    assert!(matches!(
        result,
        Err(InternalWorkerSessionError::Acceptance { .. })
    ));
    assert_eq!(handle.status(), InternalWorkerSessionStatus::Idle);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(events.try_recv().is_err());
    handle.stop().await.unwrap();
}

#[tokio::test]
async fn exact_replay_while_running_or_finished_never_repeats_a_committed_input() {
    let (client, entered) = held();
    let (handle, mut events, cancel) = actor(client, None).await;
    let accepted = handle
        .send_with_id("stable".into(), "hold".into())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .unwrap();
    let replay = handle
        .send_with_id("stable".into(), "hold".into())
        .await
        .unwrap();
    assert_eq!(accepted.submission_id, replay.submission_id);
    assert!(matches!(
        handle.send_with_id("stable".into(), "changed".into()).await,
        Err(InternalWorkerSessionError::Acceptance { .. })
    ));
    assert!(matches!(
        handle.send("other").await,
        Err(InternalWorkerSessionError::Busy)
    ));
    cancel.send(()).await.unwrap();
    next(&mut events).await;
    next(&mut events).await;
    handle.stop().await.unwrap();

    let calls = Arc::new(AtomicUsize::new(0));
    let (handle, mut events, _) = actor(
        Box::new(OneTurnClient {
            calls: calls.clone(),
        }),
        None,
    )
    .await;
    let accepted = handle
        .send_with_id("finished".into(), "once".into())
        .await
        .unwrap();
    next(&mut events).await;
    handle.wait_until_idle().await;
    let count = handle.entries().len();
    let replay = handle
        .send_with_id("finished".into(), "once".into())
        .await
        .unwrap();
    assert_eq!(accepted.submission_id, replay.submission_id);
    assert_eq!(
        accepted.disposition,
        protocol::SubmissionDisposition::Queued
    );
    assert_eq!(replay.disposition, accepted.disposition);
    assert_eq!(replay.outcome, protocol::SubmissionOutcome::InputCommitted);
    assert_eq!(handle.entries().len(), count);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(handle.status(), InternalWorkerSessionStatus::Idle);
    assert!(events.try_recv().is_err());
    handle.stop().await.unwrap();
}

async fn materialized_worker<St>(
    store: St,
    client: Box<dyn LlmClient>,
) -> Worker<Box<dyn LlmClient>, St>
where
    St: Store + session_store::WorkerMetadataStore + Clone + 'static,
{
    let mut resolved_manifest = manifest();
    resolved_manifest.model.auth = Some(manifest::AuthRef::None);
    let mut worker = Worker::from_internal_manifest_with_context(
        resolved_manifest,
        store,
        crate::PromptCatalogSource::builtins_only(),
        WorkerWorkspaceContext::no_workspace(),
        WorkerFilesystemAuthority::None,
        Some(client),
    )
    .await
    .unwrap();
    worker.disable_manifest_lifecycle_features();
    worker.materialize_durable_session_head().await.unwrap();
    worker
}

#[tokio::test]
async fn interrupted_pending_input_and_notifications_require_explicit_send() {
    let store = EphemeralSessionStore::default();
    let calls = Arc::new(AtomicUsize::new(0));
    let worker = materialized_worker(
        store.clone(),
        Box::new(OneTurnClient {
            calls: calls.clone(),
        }),
    )
    .await;
    worker
        .pending_submission_handle()
        .accept(
            "accepted-before-loss".into(),
            vec![protocol::Segment::text("old pending input")],
            false,
        )
        .unwrap();
    worker
        .pending_submission_handle()
        .accept_notification(
            "notification-before-loss".into(),
            "pending notification".into(),
        )
        .unwrap();
    worker
        .notify_buffer_handle()
        .push_notify("buffered notification".into());
    let handle = prepare_internal_worker_session_with_recovery(
        worker,
        store,
        InternalWorkerVisibility::ParentClient,
        None,
        None,
        None,
        InternalSessionRecovery::Interrupted,
    )
    .await
    .unwrap();
    assert_eq!(handle.status(), InternalWorkerSessionStatus::Paused);
    assert_eq!(handle.protocol_snapshot().status, WorkerStatus::Paused);
    assert!(
        tokio::time::timeout(Duration::from_millis(30), async {
            while calls.load(Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .is_err()
    );
    assert!(
        !handle
            .entries()
            .iter()
            .any(|entry| matches!(entry, LogEntry::AnnotatedUserInput { .. }))
    );
    // An explicit replay may activate the saved, not-yet-committed input.
    handle
        .send_with_id("accepted-before-loss".into(), "old pending input".into())
        .await
        .unwrap();
    handle.wait_until_idle().await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(
        handle
            .entries()
            .iter()
            .any(|entry| matches!(entry, LogEntry::AnnotatedUserInput { .. }))
    );
    handle.stop().await.unwrap();
}

#[tokio::test]
async fn stopped_and_failed_recovery_never_execute_pending_work() {
    for recovery in [
        InternalSessionRecovery::Stopped,
        InternalSessionRecovery::Failed("saved failure".into()),
    ] {
        let store = EphemeralSessionStore::default();
        let calls = Arc::new(AtomicUsize::new(0));
        let worker = materialized_worker(
            store.clone(),
            Box::new(OneTurnClient {
                calls: calls.clone(),
            }),
        )
        .await;
        worker
            .pending_submission_handle()
            .accept(
                "old".into(),
                vec![protocol::Segment::text("pending")],
                false,
            )
            .unwrap();
        worker
            .pending_submission_handle()
            .accept_notification("note".into(), "pending".into())
            .unwrap();
        let handle = prepare_internal_worker_session_with_recovery(
            worker,
            store,
            InternalWorkerVisibility::ParentClient,
            None,
            None,
            None,
            recovery.clone(),
        )
        .await
        .unwrap();
        let expected = if recovery == InternalSessionRecovery::Stopped {
            InternalWorkerSessionStatus::Stopped
        } else {
            InternalWorkerSessionStatus::Failed
        };
        assert_eq!(handle.status(), expected);
        assert_eq!(handle.protocol_snapshot().status, WorkerStatus::Stopped);
        assert!(handle.protocol_snapshot().state.is_none());
        assert!(matches!(
            handle.send("never").await,
            Err(InternalWorkerSessionError::Stopped)
        ));
        handle.stop().await.unwrap();
        assert_eq!(
            handle.status(),
            expected,
            "no-live stop preserves historical status"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn retained_handle_is_observation_only_and_stop_confirms_only_no_live_actor() {
    let session = session_store::new_session_id();
    let segment = session_store::new_segment_id();
    let handle = InternalWorkerSessionHandle::retained(
        EphemeralSessionStore::default(),
        session,
        segment,
        vec![],
        Some("authority unavailable".into()),
        InternalWorkerSessionStatus::Idle,
        InternalWorkerVisibility::ParentClient,
    );
    assert!(handle.command_tx.is_closed());
    assert_eq!(handle.status(), InternalWorkerSessionStatus::Failed);
    assert_eq!(
        handle.protocol_snapshot().error.as_deref(),
        Some("authority unavailable")
    );
    assert!(matches!(
        handle.send("no authority").await,
        Err(InternalWorkerSessionError::Stopped)
    ));
    handle.stop().await.unwrap();
    assert_eq!(handle.status(), InternalWorkerSessionStatus::Failed);
    assert!(handle.wait_for_turn_outcome().await.is_none());
}

#[tokio::test]
async fn accepted_but_closed_command_channel_keeps_receipt_and_unknown_execution() {
    let (handle, _, _) = configured_actor_with_recovery(
        EphemeralSessionStore::default(),
        finished(),
        None,
        InternalSessionRecovery::Interrupted,
        |_| {},
    )
    .await;
    let mut undeliverable = handle.clone();
    let (closed_tx, closed_rx) = mpsc::channel(1);
    drop(closed_rx);
    undeliverable.command_tx = closed_tx;
    let error = undeliverable
        .send_with_id("saved-before-send".into(), "input".into())
        .await
        .unwrap_err();
    let submission_id = match error {
        InternalWorkerSessionError::AcceptedActorUnavailable { submission_id } => submission_id,
        other => panic!("expected saved acceptance with unknown delivery: {other}"),
    };
    assert!(handle.entries().iter().any(|entry| matches!(entry,
        LogEntry::Extension { domain, payload, .. }
        if domain == "worker.pending_activations.v1"
            && payload["receipts"].as_array().is_some_and(|receipts| receipts.iter().any(|receipt|
                receipt["submission_request_id"] == "saved-before-send"
                    && receipt["submission_id"] == submission_id)))));
    let count = handle.entries().len();
    let replay = undeliverable
        .send_with_id("saved-before-send".into(), "input".into())
        .await
        .unwrap();
    assert_eq!(replay.submission_id, submission_id);
    assert_eq!(replay.disposition, protocol::SubmissionDisposition::Queued);
    assert_eq!(handle.entries().len(), count);
    assert!(handle.wait_for_turn_outcome().await.is_none());
    assert!(
        !handle
            .entries()
            .iter()
            .any(|entry| matches!(entry, LogEntry::AnnotatedUserInput { .. }))
    );
    assert!(
        handle.stop().await.is_err(),
        "failed live actor is not a retained no-live handle"
    );
    // Test-only cleanup through the still-live original sender, without changing
    // the failed handle into a retained observation or claiming a run occurred.
    let (done, stopped) = tokio::sync::oneshot::channel();
    assert!(
        handle
            .command_tx
            .send(InternalWorkerSessionCommand::Stop(done))
            .await
            .is_ok()
    );
    stopped.await.unwrap().unwrap();
}

#[tokio::test]
async fn file_store_reopen_preserves_pending_ids_and_committed_replay_fences() {
    use session_store::{CombinedStore, WorkerAggregateStore, WorkerSessionStore};

    let temp = tempfile::tempdir().unwrap();
    let session_root = temp.path().join("sessions");
    let open = || {
        CombinedStore::new(
            WorkerSessionStore::new(&session_root).unwrap(),
            WorkerAggregateStore::new(temp.path(), "parent").unwrap(),
        )
    };
    let store = open();
    let worker = materialized_worker(store.clone(), finished()).await;
    let session = worker.session_id();
    let segment = worker.segment_id();
    // Simulate loss after admission but before an actor has received a command.
    let accepted = worker
        .pending_submission_handle()
        .accept_from_source(
            "durable-id".into(),
            vec![protocol::Segment::text("durable payload")],
            worker.pending_submission_handle().direct_client_namespace(),
            crate::session_history::WorkerHistoryProvenance::LegacyUnknown,
            false,
        )
        .unwrap();
    drop(worker);
    drop(store);

    let calls = Arc::new(AtomicUsize::new(0));
    for recovery in [
        InternalSessionRecovery::Stopped,
        InternalSessionRecovery::Interrupted,
    ] {
        let store = open();
        let mut restored =
            Worker::<Box<dyn LlmClient>, _>::restore_from_manifest_with_context_and_model_client(
                session,
                segment,
                manifest(),
                store.clone(),
                crate::PromptCatalogSource::builtins_only(),
                WorkerWorkspaceContext::no_workspace(),
                WorkerFilesystemAuthority::None,
                Some(Box::new(OneTurnClient {
                    calls: calls.clone(),
                })),
            )
            .await
            .unwrap();
        restored.disable_manifest_lifecycle_features();
        assert_eq!(
            restored.pending_submissions().submissions[0].submission_id,
            accepted.submission_id
        );
        let handle = prepare_internal_worker_session_with_recovery(
            restored,
            store,
            InternalWorkerVisibility::ParentClient,
            None,
            None,
            None,
            recovery.clone(),
        )
        .await
        .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        if recovery == InternalSessionRecovery::Stopped {
            assert!(
                handle
                    .send_with_id("durable-id".into(), "durable payload".into())
                    .await
                    .is_err()
            );
        } else {
            assert_eq!(handle.protocol_snapshot().status, WorkerStatus::Paused);
            let replay = handle
                .send_with_id("durable-id".into(), "durable payload".into())
                .await
                .unwrap();
            assert_eq!(replay.submission_id, accepted.submission_id);
            assert_eq!(
                handle.wait_until_idle().await,
                InternalWorkerSessionStatus::Idle
            );
            assert_eq!(calls.load(Ordering::SeqCst), 1);
        }
        handle.stop().await.unwrap();
        // Drop the handle before reopening the same files. stop()'s acknowledgement
        // confirms Feature cleanup, not scheduling of the actor's final Drop.
        drop(handle);
        tokio::task::yield_now().await;
    }

    let store = open();
    let mut restored =
        Worker::<Box<dyn LlmClient>, _>::restore_from_manifest_with_context_and_model_client(
            session,
            segment,
            manifest(),
            store.clone(),
            crate::PromptCatalogSource::builtins_only(),
            WorkerWorkspaceContext::no_workspace(),
            WorkerFilesystemAuthority::None,
            Some(Box::new(OneTurnClient {
                calls: calls.clone(),
            })),
        )
        .await
        .unwrap();
    restored.disable_manifest_lifecycle_features();
    assert!(restored.pending_submissions().submissions.is_empty());
    let handle = prepare_internal_worker_session_with_recovery(
        restored,
        store,
        InternalWorkerVisibility::ParentClient,
        None,
        None,
        None,
        InternalSessionRecovery::Interrupted,
    )
    .await
    .unwrap();
    let before = handle.entries().len();
    let replay = handle
        .send_with_id("durable-id".into(), "durable payload".into())
        .await
        .unwrap();
    assert_eq!(replay.submission_id, accepted.submission_id);
    assert_eq!(
        accepted.disposition,
        protocol::SubmissionDisposition::Queued
    );
    assert_eq!(replay.disposition, accepted.disposition);
    assert_eq!(replay.outcome, protocol::SubmissionOutcome::InputCommitted);
    assert_eq!(handle.status(), InternalWorkerSessionStatus::Paused);
    assert_eq!(handle.entries().len(), before);
    assert!(
        handle
            .send_with_id("durable-id".into(), "changed payload".into())
            .await
            .is_err()
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        handle
            .entries()
            .iter()
            .filter(|entry| matches!(entry,
        LogEntry::AnnotatedUserInput { segments, .. }
        if segments.iter().any(|segment| matches!(segment,
            protocol::Segment::Text { content } if content == "durable payload"))))
            .count(),
        1
    );
    // Fresh input is an explicit new run, not orphan-tool resume.
    handle.send("fresh user run").await.unwrap();
    handle.wait_until_idle().await;
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    handle.stop().await.unwrap();
}
