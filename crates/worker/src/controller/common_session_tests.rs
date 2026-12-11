//! Same model, Store and input conditions through ordinary and parent-owned
//! Internal entry points. Only the external model is scripted; these tests run
//! the real Worker, Engine, receipt ledger and Controller loop.
//!
//! Wire as `#[cfg(test)] mod common_session_tests;` in controller.rs.
use super::*;
use crate::internal_worker::{
    EphemeralSessionStore, InternalSessionRecovery, InternalWorkerSessionError,
    InternalWorkerSessionHandle, InternalWorkerVisibility,
    prepare_internal_worker_session_with_recovery,
};
use agen::Engine;
use agen::llm_client::event::{Event as LlmEvent, ResponseStatus, StatusEvent};
use agen::llm_client::{ClientError, Request};
use std::pin::Pin;
use std::sync::atomic::AtomicUsize;
use tempfile::TempDir;

#[derive(Clone, Copy, Debug)]
enum Route {
    Standard,
    Internal,
}
const ROUTES: [Route; 2] = [Route::Standard, Route::Internal];

#[derive(Clone)]
struct Model {
    calls: Arc<AtomicUsize>,
    fail_first: bool,
    hold: bool,
    entered: Arc<tokio::sync::Notify>,
}
impl Model {
    fn new(fail_first: bool, hold: bool) -> Self {
        Self {
            calls: Arc::default(),
            fail_first,
            hold,
            entered: Arc::default(),
        }
    }
}
#[async_trait::async_trait]
impl LlmClient for Model {
    fn clone_boxed(&self) -> Box<dyn LlmClient> {
        Box::new(self.clone())
    }
    async fn stream(
        &self,
        _: Request,
    ) -> Result<
        Pin<Box<dyn futures::Stream<Item = Result<LlmEvent, ClientError>> + Send>>,
        ClientError,
    > {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        self.entered.notify_one();
        if self.fail_first && call == 0 {
            return Err(ClientError::Config("scripted model failure".into()));
        }
        if self.hold {
            return Ok(Box::pin(futures::stream::pending()));
        }
        Ok(Box::pin(futures::stream::iter([
            Ok(LlmEvent::text_block_start(0)),
            Ok(LlmEvent::text_delta(0, "done")),
            Ok(LlmEvent::text_block_stop(0, None)),
            Ok(LlmEvent::Status(StatusEvent {
                status: ResponseStatus::Completed,
            })),
        ])))
    }
}

fn manifest() -> manifest::WorkerManifest {
    let mut manifest = manifest::WorkerManifest::from_toml(
        "[worker]\nname = 'common-session'\n[model]\nscheme = 'anthropic'\nmodel_id = 'test'\n[engine]\n[scope]\n",
    ).unwrap();
    manifest.model.auth = Some(manifest::AuthRef::None);
    manifest.feature.sub_worker.enabled = false;
    manifest.feature.workdir_catalog.enabled = false;
    manifest
}

async fn worker(
    model: Model,
    store: EphemeralSessionStore,
) -> Worker<Box<dyn LlmClient>, EphemeralSessionStore> {
    let engine = Engine::<_, agen::state::Mutable, crate::SessionHistoryMetadata>::new_annotated(
        Box::new(model) as Box<dyn LlmClient>,
    );
    let mut worker = Worker::new(
        manifest(),
        engine,
        store,
        crate::worker::WorkerWorkspaceContext::no_workspace(),
        crate::worker::WorkerFilesystemAuthority::None,
        manifest::Scope::empty(),
    )
    .await
    .unwrap();
    worker.disable_manifest_lifecycle_features();
    worker.set_system_prompt_template(
        crate::SystemPromptTemplate::parse("default", crate::PromptCatalogSource::builtins_only())
            .unwrap(),
    );
    worker
}

enum Endpoint {
    Standard {
        handle: WorkerHandle,
        shutdown: Option<ShutdownReceiver>,
        task: Option<tokio::task::JoinHandle<()>>,
    },
    Internal(InternalWorkerSessionHandle),
}
struct Session {
    endpoint: Endpoint,
    session: session_store::SessionId,
    segment: session_store::SegmentId,
    // Ordinary run artifacts remain owned until joined shutdown.
    _root: TempDir,
}
impl Session {
    async fn spawn(
        route: Route,
        worker: Worker<Box<dyn LlmClient>, EphemeralSessionStore>,
        store: EphemeralSessionStore,
    ) -> Self {
        let root = TempDir::new().unwrap();
        let session = worker.session_id();
        let segment = worker.segment_id();
        let endpoint = match route {
            Route::Standard => {
                let (handle, shutdown, task) = WorkerController::spawn_owned(worker, root.path())
                    .await
                    .unwrap();
                Endpoint::Standard {
                    handle,
                    shutdown: Some(shutdown),
                    task: Some(task),
                }
            }
            Route::Internal => Endpoint::Internal(
                prepare_internal_worker_session_with_recovery(
                    worker,
                    store,
                    InternalWorkerVisibility::ParentClient,
                    None,
                    None,
                    None,
                    InternalSessionRecovery::Idle,
                )
                .await
                .unwrap(),
            ),
        };
        Self {
            endpoint,
            session,
            segment,
            _root: root,
        }
    }
    async fn submit(&self, id: &str, text: &str) -> Result<SubmissionReceipt, SubmissionError> {
        match &self.endpoint {
            Endpoint::Standard { handle, .. } => {
                handle
                    .submit_if_idle(
                        id.into(),
                        text,
                        protocol::AuthenticatedInputSource::UntrustedWire,
                    )
                    .await
            }
            Endpoint::Internal(handle) => match handle.send_with_id(id.into(), text.into()).await {
                Ok(receipt) => Ok(receipt),
                Err(InternalWorkerSessionError::Input(error)) => Err(error),
                Err(other) => {
                    panic!("live Internal endpoint lost the common typed result: {other}")
                }
            },
        }
    }
    fn entries(&self) -> Vec<LogEntry> {
        match &self.endpoint {
            Endpoint::Standard { handle, .. } => handle.committed_entries(),
            Endpoint::Internal(handle) => handle.entries(),
        }
    }
    fn state(&self) -> protocol::WorkerStateSnapshot {
        match &self.endpoint {
            Endpoint::Standard { handle, .. } => handle.shared_state.snapshot(),
            Endpoint::Internal(handle) => handle
                .protocol_snapshot()
                .state
                .expect("live Controller state"),
        }
    }
    fn events(&self) -> broadcast::Receiver<Event> {
        match &self.endpoint {
            Endpoint::Standard { handle, .. } => handle.protocol_sender().subscribe(),
            Endpoint::Internal(handle) => handle.protocol_sender().subscribe(),
        }
    }
    async fn settled(&self, id: &str) {
        // Acceptance can race the initial Idle snapshot. Wait for the Controller's
        // post-run fence, not a guessed idle state or a model notification.
        let mut events = self.events();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let snapshot = self.state();
                if snapshot.last_finished_submission_request_id.as_deref() == Some(id) {
                    assert_eq!(snapshot.state, WorkerState::Idle);
                    break;
                }
                match events.recv().await {
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(error) => panic!("Controller closed before turn teardown: {error}"),
                }
            }
        })
        .await
        .expect("turn teardown fence");
    }
    async fn stop(mut self) -> Self {
        match &mut self.endpoint {
            Endpoint::Standard {
                handle,
                shutdown,
                task,
            } => {
                handle
                    .send_host_command(WorkerCommandKind::Shutdown)
                    .await
                    .unwrap();
                let report = tokio::time::timeout(Duration::from_secs(5), shutdown.take().unwrap())
                    .await
                    .unwrap()
                    .unwrap();
                assert!(report.feature_failures.is_empty());
                tokio::time::timeout(Duration::from_secs(5), task.take().unwrap())
                    .await
                    .unwrap()
                    .unwrap();
                assert!(handle.protocol_is_closed());
            }
            Endpoint::Internal(handle) => {
                tokio::time::timeout(Duration::from_secs(5), handle.stop())
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(handle.status(), WorkerStatus::Stopped);
            }
        }
        self
    }
}

fn input_count(entries: &[LogEntry], text: &str) -> usize {
    entries
        .iter()
        .filter(|entry| {
            matches!(entry,
                LogEntry::AnnotatedUserInput { segments, .. }
                if segments.iter().any(|segment| matches!(segment,
                    protocol::Segment::Text { content } if content == text))
            )
        })
        .count()
}

#[tokio::test]
async fn model_failure_is_saved_then_explicit_same_session_input_succeeds() {
    for route in ROUTES {
        let store = EphemeralSessionStore::default();
        let model = Model::new(true, false);
        let session =
            Session::spawn(route, worker(model.clone(), store.clone()).await, store).await;
        let identity = (session.session, session.segment);
        let first = session.submit("failed", "first input").await.unwrap();
        session.settled("failed").await;
        let failed = session.entries();
        assert_eq!(input_count(&failed, "first input"), 1, "{route:?}");
        assert!(
            failed
                .iter()
                .any(|entry| matches!(entry, LogEntry::RunErrored { .. })),
            "{route:?}: failure must be saved"
        );
        let replay = session.submit("failed", "first input").await.unwrap();
        assert_eq!(replay.submission_id, first.submission_id);
        assert_eq!(replay.outcome, protocol::SubmissionOutcome::InputCommitted);
        assert_eq!(session.entries().len(), failed.len());
        assert_eq!(model.calls.load(Ordering::SeqCst), 1);

        let second = session.submit("continued", "second input").await.unwrap();
        assert_ne!(first.submission_id, second.submission_id);
        session.settled("continued").await;
        assert_eq!((session.session, session.segment), identity, "{route:?}");
        assert_eq!(model.calls.load(Ordering::SeqCst), 2);
        let entries = session.entries();
        assert_eq!(input_count(&entries, "first input"), 1);
        assert_eq!(input_count(&entries, "second input"), 1);
        assert!(
            entries[failed.len()..]
                .iter()
                .any(|entry| matches!(entry, LogEntry::RunCompleted { .. })),
            "{route:?}: continuation must succeed"
        );
        session.stop().await;
    }
}

#[tokio::test]
async fn busy_and_stopped_rejections_preserve_typed_results_and_saved_replay() {
    for route in ROUTES {
        let store = EphemeralSessionStore::default();
        let model = Model::new(false, true);
        let session =
            Session::spawn(route, worker(model.clone(), store.clone()).await, store).await;
        let accepted = session.submit("held", "hold input").await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), model.entered.notified())
            .await
            .unwrap();
        let before = session.entries().len();
        assert!(
            matches!(
                session.submit("busy", "must not queue").await,
                Err(SubmissionError::Busy {
                    state: WorkerState::Busy(_),
                    ..
                })
            ),
            "{route:?}"
        );
        let replay = session.submit("held", "hold input").await.unwrap();
        assert_eq!(accepted.submission_id, replay.submission_id);
        assert_eq!(session.entries().len(), before);
        assert_eq!(model.calls.load(Ordering::SeqCst), 1);
        let session = session.stop().await;
        let before = session.entries().len();
        assert!(
            matches!(
                session.submit("stopped", "must not run").await,
                Err(SubmissionError::Stopped { .. })
            ),
            "{route:?}"
        );
        let replay = session.submit("held", "hold input").await.unwrap();
        assert_eq!(accepted.submission_id, replay.submission_id);
        assert_eq!(session.entries().len(), before);
        assert_eq!(input_count(&session.entries(), "must not queue"), 0);
        assert_eq!(input_count(&session.entries(), "must not run"), 0);
        assert_eq!(model.calls.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn acceptance_save_failure_does_not_start_model_or_poison_same_request_retry() {
    for route in ROUTES {
        let store = EphemeralSessionStore::default();
        let model = Model::new(false, false);
        let session = Session::spawn(
            route,
            worker(model.clone(), store.clone()).await,
            store.clone(),
        )
        .await;
        let before = session.entries().len();
        store.fail_next_append_matching(|entry| {
            matches!(entry,
            LogEntry::Extension { domain, .. } if domain == "worker.pending_activations.v1")
        });
        assert!(
            matches!(
                session.submit("save-failure", "not yet accepted").await,
                Err(SubmissionError::AcceptancePersistenceFailure { .. })
            ),
            "{route:?}"
        );
        assert_eq!(session.state().state, WorkerState::Idle);
        assert_eq!(session.entries().len(), before);
        assert_eq!(model.calls.load(Ordering::SeqCst), 0);
        session
            .submit("save-failure", "not yet accepted")
            .await
            .unwrap();
        session.settled("save-failure").await;
        assert_eq!(model.calls.load(Ordering::SeqCst), 1);
        assert_eq!(input_count(&session.entries(), "not yet accepted"), 1);
        session.stop().await;
    }
}

#[tokio::test]
async fn restored_committed_receipt_never_reexecutes_and_new_input_keeps_session() {
    for route in ROUTES {
        let store = EphemeralSessionStore::default();
        let model = Model::new(false, false);
        // Restore requires a manifest-backed durable seed, not an ad-hoc Engine.
        let mut original = Worker::from_internal_manifest_with_context(
            manifest(),
            store.clone(),
            crate::PromptCatalogSource::builtins_only(),
            crate::worker::WorkerWorkspaceContext::no_workspace(),
            crate::worker::WorkerFilesystemAuthority::None,
            Some(Box::new(model.clone()) as Box<dyn LlmClient>),
        )
        .await
        .unwrap();
        original.disable_manifest_lifecycle_features();
        let session = Session::spawn(route, original, store.clone()).await;
        let accepted = session.submit("saved", "saved input").await.unwrap();
        session.settled("saved").await;
        let id = session.session;
        let segment = session.segment;
        drop(session.stop().await);
        let mut restored =
            Worker::<Box<dyn LlmClient>, _>::restore_from_manifest_with_context_and_model_client(
                id,
                segment,
                manifest(),
                store.clone(),
                crate::PromptCatalogSource::builtins_only(),
                crate::worker::WorkerWorkspaceContext::no_workspace(),
                crate::worker::WorkerFilesystemAuthority::None,
                Some(Box::new(model.clone())),
            )
            .await
            .unwrap();
        restored.disable_manifest_lifecycle_features();
        let session = Session::spawn(route, restored, store).await;
        let before = session.entries().len();
        let replay = session.submit("saved", "saved input").await.unwrap();
        if let Endpoint::Internal(handle) = &session.endpoint {
            tokio::time::timeout(Duration::from_secs(2), handle.wait_until_idle())
                .await
                .expect("committed replay does not wait for a nonexistent run");
        }
        assert_eq!(replay.submission_id, accepted.submission_id);
        assert_eq!(replay.outcome, protocol::SubmissionOutcome::InputCommitted);
        assert_eq!(session.entries().len(), before);
        assert_eq!(model.calls.load(Ordering::SeqCst), 1);
        assert!(matches!(
            session.submit("saved", "changed input").await,
            Err(SubmissionError::Rejected {
                reason: submission::SubmissionRejection::IdempotencyConflict,
                ..
            })
        ));
        session
            .submit("new", "fresh input after restore")
            .await
            .unwrap();
        session.settled("new").await;
        assert_eq!(session.session, id);
        assert_eq!(input_count(&session.entries(), "saved input"), 1);
        assert_eq!(model.calls.load(Ordering::SeqCst), 2);
        session.stop().await;
    }
}

#[tokio::test]
async fn accepted_but_lost_private_reply_is_unknown_not_rejection_or_execution() {
    // Owned-boundary component test: real initialized Controller inbox, real
    // durable acceptance, then loss of its private reply before any loop starts.
    // This does not claim live Internal wrapper/actor-loss coverage.
    for route in ROUTES {
        let root = TempDir::new().unwrap();
        let store = EphemeralSessionStore::default();
        let model = Model::new(false, false);
        let worker = worker(model.clone(), store).await;
        let pending = worker.pending_submission_handle();
        let config = matches!(route, Route::Internal).then(|| InternalControllerConfig {
            registry: SpawnedWorkerRegistry::new_for_internal_services(),
            observer: ControllerObserver {
                sink: worker.sink(),
                turn: Arc::new(|_, _, _| {}),
                shutdown: Arc::new(|_| {}),
            },
            interrupted: false,
            command_event_broker: None,
        });
        let mut initialized =
            WorkerController::initialize_inner(worker, root.path(), None, true, config)
                .await
                .unwrap();
        let handle = initialized.handle.clone();
        let (result, accepted) = tokio::join!(
            handle.submit_if_idle(
                "lost-reply".into(),
                "accepted input",
                protocol::AuthenticatedInputSource::UntrustedWire
            ),
            async {
                let input = initialized.method_rx.recv().await.unwrap();
                let Method::SubmitIfIdle {
                    submission_request_id,
                    input: segments,
                    source,
                } = &input.method
                else {
                    panic!("expected Controller submission envelope");
                };
                let (namespace, provenance) = resolved_input_source(&pending, source);
                let accepted = pending
                    .accept_from_source(
                        submission_request_id.clone(),
                        segments.clone(),
                        namespace,
                        provenance,
                        true,
                    )
                    .unwrap();
                drop(input); // Saved acceptance survives losing its reply.
                accepted
            },
        );
        let receipt = match result {
            Err(SubmissionError::AcceptedDeliveryUnknown { receipt }) => receipt,
            other => panic!("{route:?}: expected accepted-delivery-unknown, got {other:?}"),
        };
        assert_eq!(receipt.submission_id, accepted.submission_id);
        assert_eq!(model.calls.load(Ordering::SeqCst), 0);
        let before = handle.committed_entries().len();
        let replay = handle
            .submit_if_idle(
                "lost-reply".into(),
                "accepted input",
                protocol::AuthenticatedInputSource::UntrustedWire,
            )
            .await
            .unwrap();
        assert_eq!(replay, receipt);
        assert_eq!(handle.committed_entries().len(), before);
        assert_eq!(
            input_count(&handle.committed_entries(), "accepted input"),
            0
        );
        // No publication/loop occurred: explicitly clean up initialized Features.
        initialized
            .worker
            .stop_feature_runtime_report("lost reply test cleanup")
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn lost_reply_after_live_acceptance_preserves_receipt_through_internal_wrapper() {
    tokio::time::timeout(Duration::from_secs(15), async {
        for route in ROUTES {
            let store = EphemeralSessionStore::default();
            let model = Model::new(false, false);
            let session =
                Session::spawn(route, worker(model.clone(), store.clone()).await, store).await;
            match &session.endpoint {
                Endpoint::Standard { handle, .. } => handle.drop_next_submission_reply_for_test(),
                Endpoint::Internal(handle) => handle.drop_next_submission_reply_for_test(),
            }
            let result = session.submit("lost-live-reply", "accepted once").await;
            let Err(SubmissionError::AcceptedDeliveryUnknown { receipt }) = result else {
                panic!("expected accepted unknown for {route:?}: {result:?}");
            };
            assert_eq!(receipt.submission_request_id, "lost-live-reply");
            session.settled("lost-live-reply").await;
            let replay = session
                .submit("lost-live-reply", "accepted once")
                .await
                .unwrap();
            assert_eq!(replay.submission_id, receipt.submission_id);
            assert_eq!(input_count(&session.entries(), "accepted once"), 1);
            assert_eq!(model.calls.load(Ordering::SeqCst), 1);
            session.stop().await;
        }
    })
    .await
    .expect("live receipt loss bounded");
}
