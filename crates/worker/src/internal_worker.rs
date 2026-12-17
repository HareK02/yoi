//! Reusable execution substrate for Worker-backed internal jobs.
//!
//! Internal jobs are intentionally not Runtime-catalogued Workers. Each run still owns a
//! distinct Worker identity and executes through [`Worker`], including feature installation,
//! Workspace authority, session history, lifecycle records, usage accounting, cancellation,
//! and error handling. Reusable sessions use a caller-injected store; the caller owns persistence
//! policy. Service helpers explicitly choose in-memory storage. Session storage does not replace
//! domain authority for durable audit (for example Memory audit).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use agen::timeline::event::UsageEvent;
use futures_util::FutureExt;

mod lifecycle;
use agen::{Engine, EngineError, llm_client::LlmClient};
use lifecycle::LifecyclePublisher;
pub(crate) use lifecycle::latest_terminal_id;
#[cfg(test)]
pub(crate) use lifecycle::terminal_sources;
pub(crate) use lifecycle::{
    InternalWorkerLifecycleCallback, InternalWorkerLifecycleEvent, InternalWorkerLifecycleFact,
    input_identity, recovered_sources,
};
use manifest::{Scope, WorkerManifest};
pub(crate) use protocol::WorkerStatus;
use protocol::{Event, InFlightSnapshot};
use session_store::{
    LogEntry, SegmentId, SessionId, Store, StoreError, TraceEntry, WorkerMetadataStore,
};
use tokio::sync::broadcast;
use uuid::Uuid;

use crate::feature::FeatureRegistryBuilder;
use crate::in_flight::{InFlightEvents, snapshot_from_guard};
use crate::segment_log_sink::SegmentLogSink;
use crate::spawn::registry::SpawnedWorkerRegistry;
use crate::worker::{
    Worker, WorkerError, WorkerFilesystemAuthority, WorkerRunResult, WorkerWorkspaceContext,
};

/// Parent-bound capability for observable service Workers only. It cannot list,
/// launch or control public/direct SubWorkers, nor expose their registry authority.
#[derive(Clone)]
pub(crate) struct InternalServiceHost {
    registry: Arc<SpawnedWorkerRegistry>,
}

impl InternalServiceHost {
    pub(crate) fn new(registry: Arc<SpawnedWorkerRegistry>) -> Self {
        Self { registry }
    }

    pub(crate) fn attach_service(
        &self,
        record: crate::spawn::registry::InternalServiceWorkerRecord,
    ) -> std::io::Result<protocol::InternalWorkerRef> {
        self.registry.attach_service(record)
    }

    /// Absence is not a stop witness. Retain the caller cleanup authority when
    /// the registry cannot confirm that this exact registered service stopped.
    pub(crate) async fn stop_service(&self, session_id: &str) -> std::io::Result<()> {
        if self.registry.stop_service(session_id).await? {
            Ok(())
        } else {
            Err(std::io::Error::other(
                "service registration missing without a confirmed stop",
            ))
        }
    }
}

/// Per-run identity for an internal Worker that is not registered in the public Runtime catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InternalWorkerIdentity {
    pub kind: &'static str,
    pub run_id: Uuid,
}

/// Explicit authority granted to one internal Worker run.
///
/// Extraction currently receives Workspace authority but no filesystem authority. Workdir
/// capabilities for Flow verifiers are deliberately left to the downstream Flow ticket.
pub(crate) struct InternalWorkerAuthority {
    pub workspace: WorkerWorkspaceContext,
    pub filesystem: WorkerFilesystemAuthority,
    pub scope: Scope,
    /// Provider-bound session inherited in an attenuated form from the owner.
    pub workdir_session: Option<workdir::WorkdirSessionHandle>,
}

pub(crate) struct InternalWorkerSpec {
    pub identity: InternalWorkerIdentity,
    pub manifest: WorkerManifest,
    pub client: Box<dyn LlmClient>,
    pub system_prompt: String,
    pub input: String,
    pub cache_key: Option<String>,
    pub max_turns: Option<u32>,
    pub engine_configurator: Option<EngineConfigurator>,
    pub features: FeatureRegistryBuilder,
    pub required_tools: &'static [&'static str],
    pub authority: InternalWorkerAuthority,
}

type InternalEngine =
    Engine<Box<dyn LlmClient>, agen::state::Mutable, crate::SessionHistoryMetadata>;
type EngineConfigurator = Box<dyn FnOnce(&mut InternalEngine) + Send>;

fn configure_internal_engine(
    engine: &mut InternalEngine,
    configure: Option<EngineConfigurator>,
    model: &manifest::ModelManifest,
) {
    if let Some(configure) = configure {
        configure(engine);
    }
    // Internal tasks may customize engine policy or use the default. The
    // selected model owns reasoning independently of that choice.
    let mut config = engine.request_config().clone();
    config.reasoning = model.reasoning.clone();
    engine.set_request_config(config);
}

pub(crate) struct InternalWorkerResult {
    pub usage: Option<UsageEvent>,
    pub identity: InternalWorkerIdentity,
    pub lifecycle: WorkerRunResult,
    pub history_entries: usize,
}

pub(crate) struct InternalWorkerError {
    pub source: WorkerError,
    pub usage: Option<UsageEvent>,
    pub identity: InternalWorkerIdentity,
    pub history_entries: usize,
}

/// Execute an internal job through the normal Worker substrate.
///
/// The caller supplies the effective model client, an explicitly restricted feature set, and
/// explicit authority. No tools are registered directly on `Engine`, and no ambient filesystem
/// authority is inferred.
pub(crate) async fn run_internal_worker(
    spec: InternalWorkerSpec,
) -> Result<InternalWorkerResult, InternalWorkerError> {
    run_internal_worker_with_cancel_sender(spec, |_| {}).await
}

/// Execute an internal job while exposing only its cancellation capability to the caller.
///
/// This keeps the Internal Worker instance and its ephemeral session private while allowing an
/// owning caller to route a real cancellation through the normal Engine lifecycle.
pub(crate) async fn run_internal_worker_with_cancel_sender<F>(
    spec: InternalWorkerSpec,
    on_cancel_sender: F,
) -> Result<InternalWorkerResult, InternalWorkerError>
where
    F: FnOnce(tokio::sync::mpsc::Sender<()>),
{
    run_internal_worker_with_cancel_sender_impl(spec, on_cancel_sender, &mut None).await
}

pub(crate) struct InternalWorkerExecution {
    pub result: Result<InternalWorkerResult, InternalWorkerError>,
    // None means construction did not return a Worker whose Feature runtime could be joined.
    pub feature_shutdown: Option<Result<(), Vec<crate::hook::HookError>>>,
}

pub(crate) async fn run_internal_worker_owned<F>(
    spec: InternalWorkerSpec,
    on_cancel_sender: F,
) -> InternalWorkerExecution
where
    F: FnOnce(tokio::sync::mpsc::Sender<()>),
{
    let mut feature_shutdown = None;
    let result =
        run_internal_worker_with_cancel_sender_impl(spec, on_cancel_sender, &mut feature_shutdown)
            .await;
    InternalWorkerExecution {
        result,
        feature_shutdown,
    }
}

async fn run_internal_worker_with_cancel_sender_impl<F>(
    spec: InternalWorkerSpec,
    on_cancel_sender: F,
    feature_shutdown: &mut Option<Result<(), Vec<crate::hook::HookError>>>,
) -> Result<InternalWorkerResult, InternalWorkerError>
where
    F: FnOnce(tokio::sync::mpsc::Sender<()>),
{
    let InternalWorkerSpec {
        identity,
        mut manifest,
        client,
        system_prompt,
        input,
        cache_key,
        max_turns,
        engine_configurator,
        features,
        required_tools,
        authority,
    } = spec;

    // Feature-owned private Internal Workers use their explicitly supplied tool
    // composition. They are not model-facing direct SubWorkers and must not
    // inherit a parent's WIP surface (which is finalized only by the normal
    // controller path); keeping Tool mode also preserves manifest permission
    // hooks for these private jobs.
    manifest.worker.mode = manifest::WorkerMode::Tools;
    // Internal identities are run-scoped and never enter the public Runtime Worker catalog.
    manifest.worker.name = format!("internal-{}-{}", identity.kind, identity.run_id);
    // Internal jobs only receive the explicitly supplied Feature set below. A
    // parent manifest cannot accidentally grant its normal public tool surface
    // or recursively schedule Feature-owned background work.
    manifest.feature = Default::default();
    manifest.mcp = Default::default();
    manifest.skills = None;
    manifest.compaction = None;

    let last_usage = Arc::new(Mutex::new(None::<UsageEvent>));
    let usage_slot = last_usage.clone();
    let mut engine =
        Engine::<_, agen::state::Mutable, crate::SessionHistoryMetadata>::new_annotated(client)
            .system_prompt(system_prompt);
    engine.on_usage(move |usage| {
        if let Ok(mut slot) = usage_slot.lock() {
            *slot = Some(usage.clone());
        }
    });
    engine.set_cache_key(cache_key);
    engine.set_max_turns(max_turns);
    configure_internal_engine(&mut engine, engine_configurator, &manifest.model);
    let store = EphemeralSessionStore::default();
    let inherited_workdir_session = authority.workdir_session.clone();
    let mut worker = Worker::new(
        manifest,
        engine,
        store.clone(),
        authority.workspace,
        authority.filesystem,
        authority.scope,
    )
    .await
    .map_err(|source| InternalWorkerError {
        source,
        usage: last_usage.lock().ok().and_then(|slot| slot.clone()),
        identity: identity.clone(),
        history_entries: 0,
    })?;
    worker.disable_manifest_lifecycle_features();
    if let Some(session) = inherited_workdir_session {
        worker.bind_single_workdir_session(Some(session));
    }

    let install_report = worker.install_features(features);
    let installed_tools = install_report.installed_tool_names();
    let required_tools_missing = required_tools.iter().any(|required| {
        !installed_tools
            .iter()
            .any(|installed| installed == required)
    });
    let install_failed = install_report
        .reports
        .iter()
        .any(|report| !report.installed);
    if install_failed || required_tools_missing {
        let diagnostics = install_report
            .reports
            .iter()
            .flat_map(|report| report.diagnostics.iter())
            .map(|diagnostic| diagnostic.message.as_str())
            .collect::<Vec<_>>()
            .join("; ");
        let missing = required_tools
            .iter()
            .filter(|required| {
                !installed_tools
                    .iter()
                    .any(|installed| installed == **required)
            })
            .copied()
            .collect::<Vec<_>>()
            .join(", ");
        *feature_shutdown = Some(
            worker
                .stop_feature_runtime_report("internal Worker feature installation failed")
                .await,
        );
        return Err(InternalWorkerError {
            source: WorkerError::FeatureInstall(format!(
                "internal Worker feature installation failed: {diagnostics}; missing tools: {missing}"
            )),
            usage: last_usage.lock().ok().and_then(|slot| slot.clone()),
            identity,
            history_entries: 0,
        });
    }
    let session_id = worker.session_id();
    let segment_id = worker.segment_id();
    on_cancel_sender(worker.engine_mut().cancel_sender());

    let outcome = match worker.run_text(&input).await {
        Ok(lifecycle @ WorkerRunResult::Finished)
        | Ok(lifecycle @ WorkerRunResult::Paused)
        | Ok(lifecycle @ WorkerRunResult::Cancelled)
        | Ok(lifecycle @ WorkerRunResult::RolledBack) => Ok(InternalWorkerResult {
            usage: last_usage.lock().ok().and_then(|slot| slot.clone()),
            identity,
            lifecycle,
            history_entries: store.entries_count(session_id, segment_id),
        }),
        Ok(WorkerRunResult::LimitReached) => Err(InternalWorkerError {
            source: WorkerError::Engine(EngineError::Aborted(
                "internal Worker reached its turn limit".to_string(),
            )),
            usage: last_usage.lock().ok().and_then(|slot| slot.clone()),
            identity,
            history_entries: store.entries_count(session_id, segment_id),
        }),
        Ok(WorkerRunResult::Interrupted { message, .. }) => Err(InternalWorkerError {
            source: WorkerError::Engine(EngineError::Aborted(message)),
            usage: last_usage.lock().ok().and_then(|slot| slot.clone()),
            identity,
            history_entries: store.entries_count(session_id, segment_id),
        }),
        Err(source) => Err(InternalWorkerError {
            source,
            usage: last_usage.lock().ok().and_then(|slot| slot.clone()),
            identity,
            history_entries: store.entries_count(session_id, segment_id),
        }),
    };
    *feature_shutdown = Some(
        worker
            .stop_feature_runtime_report("internal Worker terminal outcome")
            .await,
    );
    outcome
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InternalWorkerVisibility {
    /// Output may be projected only through the owning parent's protocol stream.
    ParentClient,
    /// Backend-owned helper output remains private to the service authority.
    ServicePrivate,
}

impl Default for InternalWorkerVisibility {
    fn default() -> Self {
        Self::ServicePrivate
    }
}

/// Typed result of the most recent reusable Internal Worker turn.
///
/// Session status intentionally remains a compact presentation state. Owners that
/// make domain decisions (such as Compaction) must use this result instead of
/// guessing a stop cause from `Stopped` or parsing the presentation error string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum InternalWorkerTurnOutcome {
    Completed(WorkerRunResult),
    Failed { message: String },
}

/// Saved execution state supplied by the owner after reconstructing authority.
/// Interrupted history is observable but never resumed or notification-driven.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum InternalSessionRecovery {
    Idle,
    Interrupted,
    Stopped,
    Failed(String),
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum InternalWorkerSessionError {
    #[error(transparent)]
    Input(#[from] crate::controller::SubmissionError),
    #[error(transparent)]
    ReviewContinuation(#[from] crate::worker::ReviewerContinuationRefusal),
    #[error("failed to build internal Worker session: {message}")]
    Build { message: String },
    #[error("internal Worker session is stopped")]
    Stopped,
    #[error("internal Worker session actor is unavailable")]
    Unavailable,
}

/// Parent-owned handle for a long-lived Internal Worker session.
///
/// The handle exposes typed turn, history, status, presentation snapshot, event subscription, and
/// stop operations. The underlying Worker, Engine, and cancellation sender remain inside the actor
/// task; protocol access is consumed only by the owning parent registry.
#[derive(Debug, Clone)]
pub(crate) struct InternalWorkerSessionSnapshot {
    pub session: protocol::SessionSnapshot,
    pub greeting: Option<protocol::Greeting>,
    pub status: WorkerStatus,
    pub state: Option<protocol::WorkerStateSnapshot>,
    pub error: Option<String>,
    pub in_flight: InFlightSnapshot,
    pub internal_workers: Vec<protocol::InternalWorkerSnapshot>,
    pub sub_worker_restore_diagnostics: Vec<protocol::SubWorkerRestoreDiagnostic>,
}

#[derive(Clone)]
pub(crate) struct InternalWorkerSessionHandle {
    controller: Option<crate::controller::WorkerHandle>,
    input_guard: Arc<
        Mutex<
            Option<
                Arc<
                    dyn Fn() -> Result<(), crate::worker::ReviewerContinuationRefusal>
                        + Send
                        + Sync,
                >,
            >,
        >,
    >,
    #[cfg(any(test, feature = "test-support"))]
    fixture_state: Arc<Mutex<Option<crate::shared_state::WorkerStateOwner>>>,
    #[cfg(any(test, feature = "test-support"))]
    fixture_greeting_known: bool,
    termination:
        Option<futures_util::future::Shared<futures_util::future::BoxFuture<'static, bool>>>,
    retained_status: WorkerStatus,
    stop_lock: Arc<tokio::sync::Mutex<()>>,
    store: Arc<dyn Store>,
    session_id: SessionId,
    #[cfg(test)]
    segment_id: SegmentId,
    in_flight: InFlightEvents,
    event_tx: broadcast::Sender<Event>,
    visibility: InternalWorkerVisibility,
    last_error: Arc<Mutex<Option<String>>>,
    last_outcome: Arc<Mutex<Option<InternalWorkerTurnOutcome>>>,
    // Correlation only: command admission/state belongs exclusively to Controller.
    last_request: Arc<Mutex<Option<String>>>,
    child_registry: Option<Arc<SpawnedWorkerRegistry>>,
    sink: SegmentLogSink,
    #[cfg(test)]
    fail_stop: Arc<std::sync::atomic::AtomicBool>,
    #[cfg(test)]
    fail_source_append: lifecycle::SourceAppendFault,
}

impl InternalWorkerSessionHandle {
    #[cfg(test)]
    pub(crate) fn drop_next_submission_reply_for_test(&self) {
        self.controller
            .as_ref()
            .unwrap()
            .drop_next_submission_reply_for_test();
    }
    #[cfg(test)]
    pub(crate) async fn fail_compaction_for_test(
        &self,
        message: &str,
    ) -> Result<(), InternalWorkerSessionError> {
        let controller = self
            .controller
            .as_ref()
            .ok_or(InternalWorkerSessionError::Stopped)?;
        controller
            .fail_compaction_for_test(message.to_owned())
            .await
            .map_err(|message| InternalWorkerSessionError::Build { message })?;
        Ok(())
    }
    #[cfg(test)]
    pub(crate) fn fail_next_lifecycle_source_append(
        &self,
        hook: impl FnOnce() -> Box<dyn Send> + Send + 'static,
    ) {
        *self.fail_source_append.lock().unwrap() = Some(Box::new(hook));
    }

    pub(crate) fn retained<St: Store + 'static>(
        store: St,
        session_id: SessionId,
        segment_id: SegmentId,
        entries: Vec<LogEntry>,
        error: Option<String>,
        status: WorkerStatus,
        visibility: InternalWorkerVisibility,
    ) -> Self {
        let (event_tx, _) = broadcast::channel(256);
        let _ = segment_id;
        Self {
            controller: None,
            input_guard: Arc::default(),
            termination: None,
            retained_status: status,
            #[cfg(any(test, feature = "test-support"))]
            fixture_state: Arc::default(),
            #[cfg(any(test, feature = "test-support"))]
            fixture_greeting_known: false,
            stop_lock: Arc::new(tokio::sync::Mutex::new(())),
            store: Arc::new(store),
            session_id,
            #[cfg(test)]
            segment_id,
            in_flight: InFlightEvents::new(event_tx.clone()),
            event_tx,
            visibility,
            last_error: Arc::new(Mutex::new(error)),
            last_outcome: Arc::new(Mutex::new(None)),
            last_request: Arc::new(Mutex::new(None)),
            child_registry: None,
            sink: SegmentLogSink::with_initial(entries),
            #[cfg(test)]
            fail_stop: Arc::default(),
            #[cfg(test)]
            fail_source_append: Arc::default(),
        }
    }
    pub(crate) fn with_retained_descendants(
        mut self,
        children: Arc<SpawnedWorkerRegistry>,
    ) -> Self {
        assert!(self.controller.is_none());
        assert!(children.list_internal().is_empty());
        self.child_registry = Some(children);
        self
    }
    #[cfg(test)]
    pub(crate) fn store_drop_witness(&self) -> std::sync::Weak<dyn Store> {
        Arc::downgrade(&self.store)
    }
    pub(crate) fn session_id_string(&self) -> String {
        self.session_id.to_string()
    }
    pub(crate) fn status(&self) -> WorkerStatus {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(owner) = &*self.fixture_state.lock().unwrap() {
            return owner.catalog_status();
        }
        match &self.controller {
            Some(controller) if !controller.protocol_is_closed() => {
                controller.shared_state.catalog_status()
            }
            Some(_) => WorkerStatus::Stopped,
            None => self.retained_status,
        }
    }
    pub(crate) fn visibility(&self) -> InternalWorkerVisibility {
        self.visibility
    }
    #[cfg(test)]
    pub(crate) fn subscribe_events(&self) -> broadcast::Receiver<Event> {
        self.event_tx.subscribe()
    }
    pub(crate) fn protocol_sender(&self) -> broadcast::Sender<Event> {
        self.event_tx.clone()
    }
    #[cfg(test)]
    pub(crate) fn publish_test_entry(&self, entry: LogEntry) {
        self.store
            .append(self.session_id, self.segment_id, &entry)
            .expect("append test Internal Worker entry");
        self.sink.publish(entry.clone());
        if let Some(event) = crate::ipc::protocol_session::live_log_entry_event(entry) {
            let _ = self.event_tx.send(event);
        }
    }
    #[cfg(test)]
    pub(crate) fn emit_test_text_delta(&self, text: &str) {
        let block_id = self.in_flight.start_text_block();
        self.in_flight.text_delta(block_id, text.to_owned());
    }
    pub(crate) fn subscribe_protocol(
        &self,
    ) -> (InternalWorkerSessionSnapshot, broadcast::Receiver<Event>) {
        let events = self.event_tx.subscribe();
        (self.protocol_snapshot(), events)
    }
    pub(crate) fn protocol_snapshot(&self) -> InternalWorkerSessionSnapshot {
        if let Some(controller) = &self.controller {
            if let Event::Snapshot {
                session,
                greeting,
                state,
                in_flight,
                internal_workers,
                sub_worker_restore_diagnostics,
            } = controller.snapshot_event()
            {
                return InternalWorkerSessionSnapshot {
                    session,
                    greeting: Some(greeting),
                    state: (!controller.protocol_is_closed()).then_some(state),
                    status: self.status(),
                    error: self.last_error.lock().unwrap().clone(),
                    in_flight,
                    internal_workers,
                    sub_worker_restore_diagnostics,
                };
            }
            unreachable!("Controller snapshot event")
        }
        #[cfg(any(test, feature = "test-support"))]
        let fixture = self.fixture_state.lock().unwrap();
        let guard = self.in_flight.snapshot_guard();
        let entries = self.sink.subscribe_with_snapshot().0;
        InternalWorkerSessionSnapshot {
            session:
                session_store::public_snapshot::project_current_session_snapshot_with_accounting(
                    self.store.as_ref(),
                    &entries,
                ),
            greeting: {
                #[cfg(any(test, feature = "test-support"))]
                {
                    fixture
                        .as_ref()
                        .filter(|_| self.fixture_greeting_known)
                        .map(|owner| owner.greeting())
                }
                #[cfg(not(any(test, feature = "test-support")))]
                {
                    None
                }
            },
            state: {
                #[cfg(any(test, feature = "test-support"))]
                {
                    fixture.as_ref().map(|owner| owner.snapshot())
                }
                #[cfg(not(any(test, feature = "test-support")))]
                {
                    None
                }
            },
            status: {
                #[cfg(any(test, feature = "test-support"))]
                {
                    fixture
                        .as_ref()
                        .map(|owner| owner.catalog_status())
                        .unwrap_or(self.retained_status)
                }
                #[cfg(not(any(test, feature = "test-support")))]
                {
                    self.retained_status
                }
            },
            error: self.last_error.lock().unwrap().clone(),
            in_flight: snapshot_from_guard(&guard),
            internal_workers: self
                .child_registry
                .as_ref()
                .map(|registry| registry.internal_worker_snapshots())
                .unwrap_or_default(),
            sub_worker_restore_diagnostics: self
                .child_registry
                .as_ref()
                .map(|registry| registry.sub_worker_restore_diagnostics())
                .unwrap_or_default(),
        }
    }
    pub(crate) fn entries(&self) -> Vec<LogEntry> {
        self.sink.subscribe_with_snapshot().0
    }
    pub(crate) fn session_attachment(
        &self,
        attachment_id: &str,
        max_attachment_bytes: u64,
    ) -> Result<session_store::RetainedSessionAttachment, session_store::RetainedAttachmentReadError>
    {
        session_store::read_session_attachment_from_entries(
            &self.entries(),
            attachment_id,
            max_attachment_bytes,
        )
    }
    pub(crate) async fn send(
        &self,
        input: impl Into<String>,
    ) -> Result<(), InternalWorkerSessionError> {
        self.send_with_id(protocol::new_submission_request_id(), input.into())
            .await
            .map(|_| ())
    }
    pub(crate) fn bind_reviewer_continuation(
        &self,
        binding: crate::worker::ReviewerContinuationBinding,
        client: Arc<dyn crate::worker::WorkspaceClient>,
        context: crate::worker::ReviewerContext,
    ) {
        let session_id = self.session_id_string();
        *self.input_guard.lock().unwrap() = Some(Arc::new(move || {
            binding.check_continuation(client.as_ref(), &context, &session_id)
        }));
    }
    pub(crate) async fn send_with_id(
        &self,
        request_id: String,
        input: String,
    ) -> Result<crate::controller::SubmissionReceipt, InternalWorkerSessionError> {
        let _guard = self.stop_lock.lock().await;
        let controller = self
            .controller
            .as_ref()
            .ok_or(InternalWorkerSessionError::Stopped)?;
        if let Some(guard) = self.input_guard.lock().unwrap().clone() {
            guard().map_err(InternalWorkerSessionError::ReviewContinuation)?;
        }
        let result = controller
            .submit_if_idle(
                request_id.clone(),
                vec![protocol::Segment::text(input)],
                protocol::AuthenticatedInputSource::UntrustedWire,
            )
            .await;
        match result {
            Ok(receipt) => {
                *self.last_request.lock().unwrap() = (receipt.outcome
                    == protocol::SubmissionOutcome::Accepted)
                    .then_some(request_id);
                Ok(receipt)
            }
            Err(error) => {
                if matches!(
                    &error,
                    crate::controller::SubmissionError::AcceptedDeliveryUnknown { .. }
                ) {
                    *self.last_request.lock().unwrap() = Some(request_id);
                }
                Err(InternalWorkerSessionError::Input(error))
            }
        }
    }
    pub(crate) async fn wait_until_idle(&self) -> WorkerStatus {
        let mut events = self.event_tx.subscribe();
        loop {
            let status = self.status();
            let awaiting_result = self
                .last_request
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|id| {
                    self.controller.as_ref().is_some_and(|controller| {
                        controller
                            .shared_state
                            .snapshot()
                            .last_finished_submission_request_id
                            .as_ref()
                            != Some(id)
                    })
                });
            if status == WorkerStatus::Stopped
                || status == WorkerStatus::Paused
                || (status == WorkerStatus::Idle && !awaiting_result)
            {
                return status;
            }
            let received = if let Some(controller) = &self.controller {
                tokio::select! { event = events.recv() => event, _ = controller.protocol_closed() => return WorkerStatus::Stopped }
            } else {
                events.recv().await
            };
            match received {
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => return self.status(),
            }
        }
    }
    pub(crate) async fn wait_for_turn_outcome(&self) -> Option<InternalWorkerTurnOutcome> {
        self.wait_until_idle().await;
        self.last_outcome.lock().unwrap().clone()
    }
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn force_status(&self, status: WorkerStatus) {
        let fixture = self.fixture_state.lock().unwrap();
        let owner = fixture
            .as_ref()
            .expect("only observation fixtures can force state");
        let state = match status {
            WorkerStatus::Idle | WorkerStatus::Stopped => protocol::WorkerState::Idle,
            WorkerStatus::Running => protocol::WorkerState::Busy(protocol::WorkerBusyState::Run(
                protocol::WorkerRunState::Running,
            )),
            WorkerStatus::Paused => protocol::WorkerState::Busy(protocol::WorkerBusyState::Run(
                protocol::WorkerRunState::Paused,
            )),
        };
        owner.transition(state);
    }
    #[cfg(test)]
    pub(crate) fn force_stop_failure(&self) {
        self.fail_stop
            .store(true, std::sync::atomic::Ordering::Release);
    }
    pub(crate) async fn stop(&self) -> Result<(), InternalWorkerSessionError> {
        let _guard = self.stop_lock.lock().await;
        #[cfg(test)]
        if self.fail_stop.load(std::sync::atomic::Ordering::Acquire) {
            return Err(InternalWorkerSessionError::Unavailable);
        }
        #[cfg(any(test, feature = "test-support"))]
        if self.fixture_state.lock().unwrap().take().is_some() {
            let _ = self.event_tx.send(Event::Shutdown);
        }
        if let Some(controller) = &self.controller {
            if !controller.protocol_is_closed() {
                controller
                    .send_host_command(protocol::WorkerCommandKind::Shutdown)
                    .await
                    .map_err(|_| InternalWorkerSessionError::Unavailable)?;
            }
        }
        if let Some(termination) = &self.termination {
            if !termination.clone().await {
                return Err(InternalWorkerSessionError::Unavailable);
            }
        }
        Ok(())
    }
}

/// Start a reusable Internal Worker session and accept its first turn.
#[cfg(test)]
pub(crate) async fn spawn_internal_worker_session(
    spec: InternalWorkerSpec,
) -> Result<InternalWorkerSessionHandle, InternalWorkerSessionError> {
    let InternalWorkerSpec {
        identity,
        mut manifest,
        client,
        system_prompt,
        input,
        cache_key,
        max_turns,
        engine_configurator,
        features,
        required_tools,
        authority,
    } = spec;
    manifest.worker.name = format!("internal-{}-{}", identity.kind, identity.run_id);

    let last_usage = Arc::new(Mutex::new(None::<UsageEvent>));
    let usage_slot = last_usage.clone();
    let mut engine =
        Engine::<_, agen::state::Mutable, crate::SessionHistoryMetadata>::new_annotated(client)
            .system_prompt(system_prompt);
    engine.on_usage(move |usage| {
        if let Ok(mut slot) = usage_slot.lock() {
            *slot = Some(usage.clone());
        }
    });
    engine.set_cache_key(cache_key);
    engine.set_max_turns(max_turns);
    configure_internal_engine(&mut engine, engine_configurator, &manifest.model);
    let store = EphemeralSessionStore::default();
    let inherited_workdir_session = authority.workdir_session.clone();
    let mut worker = Worker::new(
        manifest,
        engine,
        store.clone(),
        authority.workspace,
        authority.filesystem,
        authority.scope,
    )
    .await
    .map_err(|source| InternalWorkerSessionError::Build {
        message: source.to_string(),
    })?;
    worker.disable_manifest_lifecycle_features();
    if let Some(session) = inherited_workdir_session {
        worker.bind_single_workdir_session(Some(session));
    }
    let install_report = worker.install_features(features);
    let installed_tools = install_report.installed_tool_names();
    let install_failed = install_report
        .reports
        .iter()
        .any(|report| !report.installed);
    let missing = required_tools
        .iter()
        .filter(|required| {
            !installed_tools
                .iter()
                .any(|installed| installed == **required)
        })
        .copied()
        .collect::<Vec<_>>();
    if install_failed || !missing.is_empty() {
        let diagnostics = install_report
            .reports
            .iter()
            .flat_map(|report| report.diagnostics.iter())
            .map(|diagnostic| diagnostic.message.as_str())
            .collect::<Vec<_>>()
            .join("; ");
        return Err(InternalWorkerSessionError::Build {
            message: format!(
                "internal Worker feature installation failed: {diagnostics}; missing tools: {}",
                missing.join(", ")
            ),
        });
    }

    spawn_prepared_internal_worker_session(worker, store, input, None).await
}

/// Prepare an observable Internal Worker from the same bounded spec as one-shot
/// helpers, but do not start its first turn. The owner must register the returned
/// handle before calling `send`, preserving the snapshot/live boundary.
pub(crate) fn prepare_internal_worker_from_spec(
    spec: InternalWorkerSpec,
    visibility: InternalWorkerVisibility,
) -> std::pin::Pin<
    Box<
        dyn std::future::Future<
                Output = Result<InternalWorkerSessionHandle, InternalWorkerSessionError>,
            > + Send,
    >,
> {
    Box::pin(async move {
        let InternalWorkerSpec {
            identity,
            mut manifest,
            client,
            system_prompt,
            input: _,
            cache_key,
            max_turns,
            engine_configurator,
            features,
            required_tools,
            authority,
        } = spec;
        manifest.worker.name = format!("internal-{}-{}", identity.kind, identity.run_id);
        manifest.feature = Default::default();
        manifest.mcp = Default::default();
        manifest.skills = None;
        manifest.compaction = None;

        let mut engine =
            Engine::<_, agen::state::Mutable, crate::SessionHistoryMetadata>::new_annotated(client)
                .system_prompt(system_prompt);
        engine.set_cache_key(cache_key);
        engine.set_max_turns(max_turns);
        configure_internal_engine(&mut engine, engine_configurator, &manifest.model);
        let store = EphemeralSessionStore::default();
        let inherited_workdir_session = authority.workdir_session.clone();
        let mut worker = Worker::new(
            manifest,
            engine,
            store.clone(),
            authority.workspace,
            authority.filesystem,
            authority.scope,
        )
        .await
        .map_err(|source| InternalWorkerSessionError::Build {
            message: source.to_string(),
        })?;
        worker.disable_manifest_lifecycle_features();
        if let Some(session) = inherited_workdir_session {
            worker.bind_single_workdir_session(Some(session));
        }
        let install_report = worker.install_features(features);
        let installed_tools = install_report.installed_tool_names();
        let install_failed = install_report
            .reports
            .iter()
            .any(|report| !report.installed);
        let missing = required_tools
            .iter()
            .filter(|required| {
                !installed_tools
                    .iter()
                    .any(|installed| installed == **required)
            })
            .copied()
            .collect::<Vec<_>>();
        if install_failed || !missing.is_empty() {
            let diagnostics = install_report
                .reports
                .iter()
                .flat_map(|report| report.diagnostics.iter())
                .map(|diagnostic| diagnostic.message.as_str())
                .collect::<Vec<_>>()
                .join("; ");
            return Err(InternalWorkerSessionError::Build {
                message: format!(
                    "internal Worker feature installation failed: {diagnostics}; missing tools: {}",
                    missing.join(", ")
                ),
            });
        }

        Box::pin(prepare_internal_worker_session(
            worker, store, visibility, None, None, None,
        ))
        .await
    })
}

/// Prepare a reusable session without selecting its persistence policy.
///
/// `store` must share the Worker's backing storage; the handle uses it for retained accounting.
/// The caller constructs or restores the Worker and owns the store's lifetime and durability.
pub(crate) async fn prepare_internal_worker_session<St>(
    worker: Worker<Box<dyn LlmClient>, St>,
    store: St,
    visibility: InternalWorkerVisibility,
    child_registry: Option<Arc<SpawnedWorkerRegistry>>,
    on_lifecycle: Option<InternalWorkerLifecycleCallback>,
    command_event_broker: Option<workdir::WorkdirToolBrokerRouter>,
) -> Result<InternalWorkerSessionHandle, InternalWorkerSessionError>
where
    St: Store + WorkerMetadataStore + Clone + Send + Sync + 'static,
{
    Box::pin(prepare_internal_worker_session_with_recovery(
        worker,
        store,
        visibility,
        child_registry,
        on_lifecycle,
        command_event_broker,
        InternalSessionRecovery::Idle,
    ))
    .await
}

/// Reconstruct presentation/admission from saved execution evidence. This does
/// not restore authority: the caller must already have installed Features and
/// reconstructed the Worker with current grants. No path calls Worker::resume.
pub(crate) async fn prepare_internal_worker_session_with_recovery<St>(
    mut worker: Worker<Box<dyn LlmClient>, St>,
    store: St,
    visibility: InternalWorkerVisibility,
    child_registry: Option<Arc<SpawnedWorkerRegistry>>,
    on_lifecycle: Option<InternalWorkerLifecycleCallback>,
    command_event_broker: Option<workdir::WorkdirToolBrokerRouter>,
    recovery: InternalSessionRecovery,
) -> Result<InternalWorkerSessionHandle, InternalWorkerSessionError>
where
    St: Store + WorkerMetadataStore + Clone + Send + Sync + 'static,
{
    if matches!(
        &recovery,
        InternalSessionRecovery::Stopped | InternalSessionRecovery::Failed(_)
    ) {
        worker
            .materialize_durable_session_head()
            .await
            .map_err(|error| InternalWorkerSessionError::Build {
                message: error.to_string(),
            })?;
        let cleanup = worker
            .stop_feature_runtime_report("internal Worker restored terminal session")
            .await;
        let error = match (recovery, cleanup) {
            (_, Err(_)) => {
                Some("internal Worker restored Feature cleanup was not confirmed".to_owned())
            }
            (InternalSessionRecovery::Failed(message), _) => Some(message),
            _ => None,
        };
        return Ok(InternalWorkerSessionHandle::retained(
            store,
            worker.session_id(),
            worker.segment_id(),
            worker.sink().subscribe_with_snapshot().0,
            error,
            WorkerStatus::Stopped,
            visibility,
        ));
    }
    let session_id = worker.session_id();
    #[cfg(test)]
    let segment_id = worker.segment_id();
    let last_error = Arc::new(Mutex::new(None));
    let last_outcome = Arc::new(Mutex::new(None));
    #[cfg(test)]
    let fail_source_append: lifecycle::SourceAppendFault = Arc::default();
    let publisher = Arc::new(LifecyclePublisher {
        session_id: session_id.to_string(),
        writer: worker.log_writer_handle(),
        sink: worker.sink(),
        callback: on_lifecycle,
        #[cfg(test)]
        fail_source_append: fail_source_append.clone(),
    });
    let turn_publisher = publisher.clone();
    let error_slot = last_error.clone();
    let result_slot = last_outcome.clone();
    let shutdown_result = last_outcome.clone();
    let observer = crate::controller::ControllerObserver {
        sink: worker.sink(),
        turn: Arc::new(move |input_id, result, terminal| {
            let outcome = match result {
                Ok(result) => InternalWorkerTurnOutcome::Completed(result.clone()),
                Err(error) => InternalWorkerTurnOutcome::Failed {
                    message: error.to_string(),
                },
            };
            *error_slot.lock().unwrap() = match &outcome {
                InternalWorkerTurnOutcome::Failed { message }
                | InternalWorkerTurnOutcome::Completed(WorkerRunResult::Interrupted {
                    message,
                    ..
                }) => Some(message.clone()),
                _ => None,
            };
            *result_slot.lock().unwrap() = Some(outcome.clone());
            turn_publisher.run_ended(input_id.unwrap_or("notification"), &outcome, terminal);
        }),
        shutdown: Arc::new(move |confirmed| {
            let reason = if matches!(
                *shutdown_result.lock().unwrap(),
                Some(InternalWorkerTurnOutcome::Failed { .. })
            ) {
                "run_terminal"
            } else {
                "stop_requested"
            };
            publisher.publish(
                None,
                if confirmed {
                    InternalWorkerLifecycleFact::Stopped { reason }
                } else {
                    InternalWorkerLifecycleFact::StopUnconfirmed
                },
                None,
            );
        }),
    };
    let registry = child_registry
        .clone()
        .unwrap_or_else(SpawnedWorkerRegistry::new_for_internal_services);
    // Command brokers stay injected by the owner; no new scope is materialized.

    let (controller, shutdown, task) =
        Box::pin(crate::controller::WorkerController::spawn_internal(
            worker,
            crate::controller::InternalControllerConfig {
                registry,
                observer,
                interrupted: recovery == InternalSessionRecovery::Interrupted,
                command_event_broker,
            },
        ))
        .await
        .map_err(|error| InternalWorkerSessionError::Build {
            message: error.to_string(),
        })?;
    let event_tx = controller.protocol_sender();
    let in_flight = controller.in_flight.clone();
    let sink = controller.sink.clone();
    let termination = Some(
        async move {
            let report = shutdown.await;
            let joined = task.await;
            joined.is_ok() && report.is_ok_and(|report| report.feature_failures.is_empty())
        }
        .boxed()
        .shared(),
    );
    Ok(InternalWorkerSessionHandle {
        controller: Some(controller),
        input_guard: Arc::default(),
        termination,
        retained_status: WorkerStatus::Stopped,
        #[cfg(any(test, feature = "test-support"))]
        fixture_state: Arc::default(),
        #[cfg(any(test, feature = "test-support"))]
        fixture_greeting_known: false,
        stop_lock: Arc::new(tokio::sync::Mutex::new(())),
        store: Arc::new(store),
        session_id,
        #[cfg(test)]
        segment_id,
        in_flight,
        event_tx,
        visibility,
        last_error,
        last_outcome,
        last_request: Arc::new(Mutex::new(None)),
        child_registry,
        sink,
        #[cfg(test)]
        fail_stop: Arc::default(),
        #[cfg(test)]
        fail_source_append,
    })
}

#[cfg(test)]
pub(crate) async fn spawn_prepared_internal_worker_session<St>(
    worker: Worker<Box<dyn LlmClient>, St>,
    store: St,
    input: String,
    on_lifecycle: Option<InternalWorkerLifecycleCallback>,
) -> Result<InternalWorkerSessionHandle, InternalWorkerSessionError>
where
    St: Store + WorkerMetadataStore + Clone + Send + Sync + 'static,
{
    let handle = prepare_internal_worker_session(
        worker,
        store,
        InternalWorkerVisibility::ServicePrivate,
        None,
        on_lifecycle,
        None,
    )
    .await?;
    handle.send(input).await?;
    Ok(handle)
}

/// Session history for an ephemeral internal Worker.
///
/// Keeping the normal Store contract makes history/lifecycle/error records identical to a normal
/// Worker while avoiding a second public persistence/catalog policy for helper executions.
#[derive(Clone, Default)]
pub(crate) struct EphemeralSessionStore {
    #[cfg(test)]
    fail_next_append: Arc<Mutex<Option<fn(&LogEntry) -> bool>>>,
    entries: Arc<Mutex<HashMap<(SessionId, SegmentId), Vec<LogEntry>>>>,
    traces: Arc<Mutex<HashMap<(SessionId, SegmentId), Vec<TraceEntry>>>>,
    worker_metadata: Arc<Mutex<HashMap<String, session_store::WorkerMetadata>>>,
}

impl EphemeralSessionStore {
    #[cfg(test)]
    pub(crate) fn fail_next_append_matching(&self, predicate: fn(&LogEntry) -> bool) {
        *self.fail_next_append.lock().unwrap() = Some(predicate);
    }

    fn entries_count(&self, session_id: SessionId, segment_id: SegmentId) -> usize {
        self.entries
            .lock()
            .ok()
            .and_then(|entries| entries.get(&(session_id, segment_id)).map(Vec::len))
            .unwrap_or_default()
    }
}

impl Store for EphemeralSessionStore {
    fn append(
        &self,
        session_id: SessionId,
        segment_id: SegmentId,
        entry: &LogEntry,
    ) -> Result<(), StoreError> {
        #[cfg(test)]
        {
            let mut failure = self.fail_next_append.lock().unwrap();
            if failure.is_some_and(|predicate| predicate(entry)) {
                *failure = None;
                return Err(StoreError::Io(std::io::Error::other(
                    "injected ephemeral append failure",
                )));
            }
        }
        self.entries
            .lock()
            .expect("ephemeral session store mutex poisoned")
            .entry((session_id, segment_id))
            .or_default()
            .push(entry.clone());
        Ok(())
    }

    fn read_all(
        &self,
        session_id: SessionId,
        segment_id: SegmentId,
    ) -> Result<Vec<LogEntry>, StoreError> {
        Ok(self
            .entries
            .lock()
            .expect("ephemeral session store mutex poisoned")
            .get(&(session_id, segment_id))
            .cloned()
            .unwrap_or_default())
    }

    fn list_sessions(&self) -> Result<Vec<SessionId>, StoreError> {
        let mut sessions = self
            .entries
            .lock()
            .expect("ephemeral session store mutex poisoned")
            .keys()
            .map(|(session_id, _)| *session_id)
            .collect::<Vec<_>>();
        sessions.sort_unstable();
        sessions.dedup();
        sessions.reverse();
        Ok(sessions)
    }

    fn list_segments(&self, session_id: SessionId) -> Result<Vec<SegmentId>, StoreError> {
        let mut segments = self
            .entries
            .lock()
            .expect("ephemeral session store mutex poisoned")
            .keys()
            .filter_map(|(entry_session_id, segment_id)| {
                (*entry_session_id == session_id).then_some(*segment_id)
            })
            .collect::<Vec<_>>();
        segments.sort_unstable();
        segments.reverse();
        Ok(segments)
    }

    fn lookup_session_of(&self, segment_id: SegmentId) -> Result<Option<SessionId>, StoreError> {
        Ok(self
            .entries
            .lock()
            .expect("ephemeral session store mutex poisoned")
            .keys()
            .find_map(|(session_id, entry_segment_id)| {
                (*entry_segment_id == segment_id).then_some(*session_id)
            }))
    }

    fn create_segment(
        &self,
        session_id: SessionId,
        segment_id: SegmentId,
        entries: &[LogEntry],
    ) -> Result<(), StoreError> {
        self.entries
            .lock()
            .expect("ephemeral session store mutex poisoned")
            .insert((session_id, segment_id), entries.to_vec());
        Ok(())
    }

    fn exists(&self, session_id: SessionId, segment_id: SegmentId) -> Result<bool, StoreError> {
        Ok(self
            .entries
            .lock()
            .expect("ephemeral session store mutex poisoned")
            .contains_key(&(session_id, segment_id)))
    }

    fn read_entry_count(
        &self,
        session_id: SessionId,
        segment_id: SegmentId,
    ) -> Result<usize, StoreError> {
        Ok(self.entries_count(session_id, segment_id))
    }

    fn append_trace(
        &self,
        session_id: SessionId,
        segment_id: SegmentId,
        entry: &TraceEntry,
    ) -> Result<(), StoreError> {
        self.traces
            .lock()
            .expect("ephemeral session trace store mutex poisoned")
            .entry((session_id, segment_id))
            .or_default()
            .push(entry.clone());
        Ok(())
    }
}

impl session_store::WorkerMetadataStore for EphemeralSessionStore {
    fn write(
        &self,
        metadata: &session_store::WorkerMetadata,
    ) -> Result<(), session_store::WorkerStoreError> {
        self.worker_metadata
            .lock()
            .map_err(|_| {
                session_store::WorkerStoreError::Io(std::io::Error::other(
                    "ephemeral metadata lock poisoned",
                ))
            })?
            .insert(metadata.worker_name.clone(), metadata.clone());
        Ok(())
    }

    fn read_by_name(
        &self,
        worker_name: &str,
    ) -> Result<Option<session_store::WorkerMetadata>, session_store::WorkerStoreError> {
        Ok(self
            .worker_metadata
            .lock()
            .map_err(|_| {
                session_store::WorkerStoreError::Io(std::io::Error::other(
                    "ephemeral metadata lock poisoned",
                ))
            })?
            .get(worker_name)
            .cloned())
    }

    fn list_names(&self) -> Result<Vec<String>, session_store::WorkerStoreError> {
        Ok(self
            .worker_metadata
            .lock()
            .map_err(|_| {
                session_store::WorkerStoreError::Io(std::io::Error::other(
                    "ephemeral metadata lock poisoned",
                ))
            })?
            .keys()
            .cloned()
            .collect())
    }

    fn delete_by_name(&self, worker_name: &str) -> Result<(), session_store::WorkerStoreError> {
        self.worker_metadata
            .lock()
            .map_err(|_| {
                session_store::WorkerStoreError::Io(std::io::Error::other(
                    "ephemeral metadata lock poisoned",
                ))
            })?
            .remove(worker_name);
        Ok(())
    }
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) fn test_internal_worker_session(
    visibility: InternalWorkerVisibility,
) -> (InternalWorkerSessionHandle, broadcast::Sender<Event>) {
    test_internal_worker_session_with_greeting(visibility, None)
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) fn test_internal_worker_session_with_greeting(
    visibility: InternalWorkerVisibility,
    greeting: Option<protocol::Greeting>,
) -> (InternalWorkerSessionHandle, broadcast::Sender<Event>) {
    let store = EphemeralSessionStore::default();
    let session_id = session_store::new_session_id();
    let segment_id = session_store::new_segment_id();
    let mut handle = InternalWorkerSessionHandle::retained(
        store,
        session_id,
        segment_id,
        vec![],
        None,
        WorkerStatus::Stopped,
        visibility,
    );
    handle.fixture_greeting_known = greeting.is_some();
    let greeting = greeting.unwrap_or(protocol::Greeting {
        worker_name: "observation-fixture".into(),
        cwd: String::new(),
        provider: String::new(),
        model: String::new(),
        reasoning: None,
        scope_summary: String::new(),
        tools: vec![],
        context_window: 0,
        context_tokens: 0,
        context_usage: None,
    });
    *handle.fixture_state.lock().unwrap() = Some(crate::shared_state::WorkerStateOwner::new(
        "observation-fixture".into(),
        segment_id,
        String::new(),
        greeting,
    ));
    let event_tx = handle.event_tx.clone();
    (handle, event_tx)
}

#[cfg(test)]
mod tests {
    mod lifecycle;
    mod review_continuation;

    use std::pin::Pin;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use agen::llm_client::event::{Event as LlmEvent, ResponseStatus, StatusEvent};
    use agen::llm_client::{ClientError, Request};
    use async_trait::async_trait;
    use futures::Stream;

    use super::*;

    #[derive(Clone)]
    struct OneTurnClient {
        calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl LlmClient for OneTurnClient {
        fn clone_boxed(&self) -> Box<dyn LlmClient> {
            Box::new(self.clone())
        }

        async fn stream(
            &self,
            _request: Request,
        ) -> Result<Pin<Box<dyn Stream<Item = Result<LlmEvent, ClientError>> + Send>>, ClientError>
        {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(Box::pin(futures::stream::iter(vec![
                Ok(LlmEvent::text_block_start(0)),
                Ok(LlmEvent::text_delta(0, "done")),
                Ok(LlmEvent::text_block_stop(0, None)),
                Ok(LlmEvent::Status(StatusEvent {
                    status: ResponseStatus::Completed,
                })),
            ])))
        }
    }

    #[derive(Clone)]
    struct FailingClient;

    #[async_trait]
    impl LlmClient for FailingClient {
        fn clone_boxed(&self) -> Box<dyn LlmClient> {
            Box::new(self.clone())
        }

        async fn stream(
            &self,
            _request: Request,
        ) -> Result<Pin<Box<dyn Stream<Item = Result<LlmEvent, ClientError>> + Send>>, ClientError>
        {
            Err(ClientError::Config(
                "intentional internal failure".to_string(),
            ))
        }
    }

    #[derive(Clone)]
    struct CancelBeforeAiClient {
        calls: Arc<AtomicUsize>,
        cancel_sender: Arc<Mutex<Option<tokio::sync::mpsc::Sender<()>>>>,
    }

    #[async_trait]
    impl LlmClient for CancelBeforeAiClient {
        fn clone_boxed(&self) -> Box<dyn LlmClient> {
            Box::new(self.clone())
        }

        async fn stream(
            &self,
            _request: Request,
        ) -> Result<Pin<Box<dyn Stream<Item = Result<LlmEvent, ClientError>> + Send>>, ClientError>
        {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let sender = self
                .cancel_sender
                .lock()
                .expect("cancel sender lock")
                .clone()
                .expect("cancel sender installed before run");
            sender.send(()).await.expect("internal engine is live");
            Ok(Box::pin(futures::stream::pending()))
        }
    }

    #[derive(Clone)]
    struct PendingClient {
        calls: Arc<AtomicUsize>,
        entered: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl LlmClient for PendingClient {
        fn clone_boxed(&self) -> Box<dyn LlmClient> {
            Box::new(self.clone())
        }

        async fn stream(
            &self,
            _request: Request,
        ) -> Result<Pin<Box<dyn Stream<Item = Result<LlmEvent, ClientError>> + Send>>, ClientError>
        {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.entered.notify_one();
            Ok(Box::pin(futures::stream::pending()))
        }
    }

    fn manifest() -> WorkerManifest {
        WorkerManifest::from_toml(
            r#"
[worker]
name = "parent"

[model]
scheme = "anthropic"
model_id = "test-model"

[engine]

[[scope.allow]]
target = "/abs/scope"
permission = "write"
"#,
        )
        .unwrap()
    }

    fn spec(
        calls: Arc<AtomicUsize>,
        required_tools: &'static [&'static str],
    ) -> InternalWorkerSpec {
        InternalWorkerSpec {
            identity: InternalWorkerIdentity {
                kind: "test",
                run_id: Uuid::from_u128(1),
            },
            manifest: manifest(),
            client: Box::new(OneTurnClient { calls }),
            system_prompt: "system".to_string(),
            input: "input".to_string(),
            cache_key: Some("internal-test".to_string()),
            max_turns: Some(1),
            engine_configurator: None,
            features: FeatureRegistryBuilder::new(),
            required_tools,
            authority: InternalWorkerAuthority {
                workspace: WorkerWorkspaceContext::no_workspace(),
                filesystem: WorkerFilesystemAuthority::None,
                scope: Scope::empty(),
                workdir_session: None,
            },
        }
    }

    // Integration: real InternalWorkerSession actor -> production service registry
    // -> initial/reconnect snapshot and live parent stream. Only the model is scripted.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn internal_session_registry_reconnect_preserves_source_sequences() {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            use crate::spawn::registry::InternalServiceWorkerRecord;
            let calls = Arc::new(AtomicUsize::new(0));
            let source = prepare_internal_worker_from_spec(
                spec(calls.clone(), &[]), InternalWorkerVisibility::ParentClient,
            ).await.unwrap();
            let registry = SpawnedWorkerRegistry::new_internal(
                "parent".into(), manifest::SharedScope::new(Scope::empty()),
            );
            let (parent_tx, mut events) = broadcast::channel(256);
            registry.attach_parent_protocol(parent_tx, "parent-session".into());
            registry.attach_service(InternalServiceWorkerRecord::new("test", "child", source.clone())).unwrap();
            let Event::InternalWorker { event, .. } = events.recv().await.unwrap() else { panic!("child snapshot"); };
            let Event::Snapshot { state, .. } = *event else { panic!("initial snapshot"); };
            assert_eq!(Some(state), source.protocol_snapshot().state);

            for turn in 0..2 {
                let published_before = registry.internal_worker_snapshots().pop().unwrap().state.unwrap();
                let gate = registry.protocol_snapshot_publish_guard();
                source.send(format!("turn {turn}")).await.unwrap();
                assert_eq!(source.wait_until_idle().await, WorkerStatus::Idle);
                let current = source.protocol_snapshot().state.unwrap();
                assert_eq!(current.state_sequence, published_before.state_sequence + 2);
                assert_eq!(current.last_command_id, published_before.last_command_id);
                // A reconnect while the forwarder is blocked sees only the
                // published prefix, not the source's newer Idle projection.
                assert_eq!(registry.internal_worker_snapshots()[0].state.as_ref(), Some(&published_before));
                drop(gate);
                let mut observed = Vec::new();
                loop {
                    if let Event::InternalWorker { event, .. } = events.recv().await.unwrap() {
                        if let Event::WorkerState { snapshot } = *event {
                            observed.push(snapshot.clone());
                            if snapshot == current { break; }
                        }
                    }
                }
                assert_eq!(observed.len(), 2);
                assert_eq!(observed[0].state_sequence, published_before.state_sequence + 1);
                assert_eq!(observed[0].state, protocol::WorkerState::Busy(protocol::WorkerBusyState::Run(protocol::WorkerRunState::Running)));
                assert_eq!(observed[1], current);
                assert_eq!(registry.internal_worker_snapshots()[0].state.as_ref(), Some(&current));
            }
            assert_eq!(calls.load(Ordering::SeqCst), 2);

            // Capture a fresh subscription to the same execution after multiple
            // turns. Its live Snapshot must retain source sequence 4, not status.into().
            let reconnect = SpawnedWorkerRegistry::new_internal(
                "parent".into(), manifest::SharedScope::new(Scope::empty()),
            );
            let (tx, mut reconnect_events) = broadcast::channel(32);
            reconnect.attach_parent_protocol(tx, "parent-session".into());
            reconnect.attach_service(InternalServiceWorkerRecord::new("test", "child", source.clone())).unwrap();
            let Event::InternalWorker { event, .. } = reconnect_events.recv().await.unwrap() else { panic!("reconnect child"); };
            let Event::Snapshot { state, .. } = *event else { panic!("reconnect snapshot"); };
            assert_eq!(Some(state.state_sequence), source.protocol_snapshot().state.as_ref().map(|state| state.state_sequence));
            assert_eq!(Some(state), source.protocol_snapshot().state);
            source.stop().await.unwrap();
            loop {
                if matches!(reconnect_events.recv().await.unwrap(), Event::InternalWorker { event, .. } if matches!(*event, Event::Shutdown)) { break; }
            }
            assert!(source.protocol_snapshot().state.is_none());
            assert!(reconnect.internal_worker_snapshots()[0].state.is_none());
        }).await.expect("internal protocol integration deadline");
    }

    #[tokio::test]
    async fn executes_through_worker_and_records_ephemeral_history() {
        let calls = Arc::new(AtomicUsize::new(0));
        let result = match run_internal_worker(spec(calls.clone(), &[])).await {
            Ok(result) => result,
            Err(error) => panic!("internal Worker should complete: {}", error.source),
        };

        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(matches!(result.lifecycle, WorkerRunResult::Finished));
        assert!(result.history_entries >= 4);
        assert_eq!(result.identity.kind, "test");
    }

    #[tokio::test]
    async fn visible_internal_session_resolves_its_projected_image_attachment() {
        let (handle, _events) =
            test_internal_worker_session(InternalWorkerVisibility::ParentClient);
        let image = vec![1, 3, 5, 7];
        let entry_id = "internal-image-entry";
        let attachment_id =
            session_store::session_tool_attachment_id(entry_id, 0, "image/png", &image);
        handle.publish_test_entry(LogEntry::AnnotatedToolResult {
            ts: 1,
            entry: session_store::LoggedHistoryEntry {
                item: session_store::LoggedItem::ToolResult {
                    call_id: "internal-image-call".into(),
                    summary: "internal screenshot".into(),
                    content: None,
                    attachments: vec![session_store::logged_item::LoggedAttachment::Image {
                        mime_type: "image/png".into(),
                        data: image.clone(),
                    }],
                    disposition: agen::tool::ToolResultDisposition::Success,
                    is_error: false,
                },
                metadata: session_store::LoggedSessionHistoryMetadata {
                    input_metadata: None,
                    entry_id: session_store::LoggedSessionHistoryEntryId(entry_id.into()),
                    origin: session_store::LoggedSessionHistoryOrigin::LegacyUnknown,
                    derivation: None,
                },
            },
        });

        let projected = handle.protocol_snapshot();
        let protocol::SessionSnapshotEntryData::ToolResult { attachments, .. } =
            &projected.session.entries[0].data
        else {
            panic!("expected projected tool result");
        };
        assert_eq!(attachments[0].attachment_id, attachment_id);
        let attachment = handle
            .session_attachment(&attachment_id, 1024)
            .expect("internal image body");
        assert_eq!(attachment.media_type, "image/png");
        assert_eq!(attachment.data, image);
    }

    #[tokio::test]
    async fn model_failure_is_saved_without_terminating_controller() {
        let calls = Arc::new(AtomicUsize::new(0));
        let mut internal_spec = spec(calls, &[]);
        internal_spec.client = Box::new(FailingClient);

        let handle = spawn_internal_worker_session(internal_spec)
            .await
            .expect("spawn failing Internal Worker session");
        assert_eq!(handle.wait_until_idle().await, WorkerStatus::Idle);
        assert_eq!(handle.status(), WorkerStatus::Idle);
        assert_eq!(handle.protocol_snapshot().status, WorkerStatus::Idle);
        assert!(handle.protocol_snapshot().state.is_some());
        assert!(
            handle
                .entries()
                .iter()
                .any(|entry| matches!(entry, LogEntry::RunErrored { .. }))
        );
        assert!(
            handle
                .last_error
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|message| !message.is_empty())
        );
        handle.stop().await.unwrap();
    }

    #[tokio::test]
    async fn session_accepts_follow_up_turns_and_stops_without_runtime_registration() {
        let calls = Arc::new(AtomicUsize::new(0));
        let handle = spawn_internal_worker_session(spec(calls.clone(), &[]))
            .await
            .expect("spawn Internal Worker session");

        assert_eq!(handle.wait_until_idle().await, WorkerStatus::Idle);
        handle
            .in_flight
            .tool_call_start("stale-call".to_string(), "Read".to_string());
        assert_eq!(handle.protocol_snapshot().in_flight.blocks.len(), 1);
        let entries_after_first = handle.entries().len();
        assert!(entries_after_first >= 4);
        assert!(matches!(
            handle
                .protocol_snapshot()
                .greeting
                .and_then(|greeting| greeting.context_usage),
            Some(protocol::ContextUsage {
                source: protocol::ContextTokenSource::Estimated,
                ..
            })
        ));
        let mut events = handle.subscribe_events();
        handle.send("follow-up").await.expect("send follow-up turn");
        assert_eq!(handle.wait_until_idle().await, WorkerStatus::Idle);
        let mut saw_estimated_context = false;
        while let Ok(event) = events.try_recv() {
            if matches!(
                event,
                Event::ContextUsage {
                    usage: Some(protocol::ContextUsage {
                        source: protocol::ContextTokenSource::Estimated,
                        ..
                    })
                }
            ) {
                saw_estimated_context = true;
            }
        }
        assert!(saw_estimated_context);
        assert!(handle.protocol_snapshot().in_flight.blocks.is_empty());
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(handle.entries().len() > entries_after_first);

        handle.stop().await.expect("stop Internal Worker session");
        assert_eq!(handle.status(), WorkerStatus::Stopped);
        assert!(matches!(
            handle.send("too late").await,
            Err(InternalWorkerSessionError::Input(
                crate::controller::SubmissionError::Stopped { .. }
            ))
        ));
    }

    #[tokio::test]
    async fn session_rejects_parallel_turns_and_cancels_running_turn_on_stop() {
        let calls = Arc::new(AtomicUsize::new(0));
        let entered = Arc::new(tokio::sync::Notify::new());
        let mut internal_spec = spec(calls.clone(), &[]);
        internal_spec.client = Box::new(PendingClient {
            calls: calls.clone(),
            entered: entered.clone(),
        });
        let handle = spawn_internal_worker_session(internal_spec)
            .await
            .expect("spawn running Internal Worker session");

        assert_eq!(handle.status(), WorkerStatus::Running);
        assert!(matches!(
            handle.send("parallel").await,
            Err(InternalWorkerSessionError::Input(
                crate::controller::SubmissionError::Busy { .. }
            ))
        ));
        entered.notified().await;
        handle.stop().await.expect("cancel and stop session");
        assert_eq!(handle.status(), WorkerStatus::Stopped);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn cancellation_before_ai_item_returns_rolled_back_lifecycle() {
        let calls = Arc::new(AtomicUsize::new(0));
        let cancel_sender = Arc::new(Mutex::new(None));
        let mut internal_spec = spec(calls.clone(), &[]);
        internal_spec.client = Box::new(CancelBeforeAiClient {
            calls: calls.clone(),
            cancel_sender: cancel_sender.clone(),
        });
        let prepare_sender = cancel_sender.clone();

        let result =
            match run_internal_worker_with_cancel_sender(internal_spec, move |cancel_sender| {
                *prepare_sender.lock().expect("cancel sender lock") = Some(cancel_sender);
            })
            .await
            {
                Ok(result) => result,
                Err(error) => panic!(
                    "Worker rollback should remain a lifecycle result: {:?}",
                    error.source
                ),
            };

        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(matches!(result.lifecycle, WorkerRunResult::RolledBack));
    }

    #[tokio::test]
    async fn rejects_missing_explicit_tools_before_model_execution() {
        let calls = Arc::new(AtomicUsize::new(0));
        let error = match run_internal_worker(spec(calls.clone(), &["missing_tool"])).await {
            Err(error) => error,
            Ok(_) => panic!("required tool must be installed through the Worker registry"),
        };

        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(matches!(error.source, WorkerError::FeatureInstall(_)));
    }
}
