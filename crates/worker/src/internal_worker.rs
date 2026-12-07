//! Reusable execution substrate for Worker-backed internal jobs.
//!
//! Internal jobs are intentionally not Runtime-catalogued Workers. Each run still owns a
//! distinct Worker identity and executes through [`Worker`], including feature installation,
//! Workspace authority, session history, lifecycle records, usage accounting, cancellation,
//! and error handling. Reusable sessions use a caller-injected store; the caller owns persistence
//! policy. Service helpers explicitly choose in-memory storage. Session storage does not replace
//! domain authority for durable audit (for example Memory audit).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};

use agen::timeline::event::UsageEvent;
use futures_util::FutureExt;

mod lifecycle;
use agen::{Engine, EngineError, llm_client::LlmClient};
pub(crate) use lifecycle::{
    InternalWorkerLifecycleCallback, InternalWorkerLifecycleEvent, InternalWorkerLifecycleFact,
    recovered_sources, terminal_sources,
};
use lifecycle::{LifecyclePublisher, latest_terminal_id};
use manifest::{Scope, WorkerManifest};
use protocol::{Event, InFlightSnapshot, WorkerStatus};
use session_store::{
    LogEntry, SegmentId, SessionId, Store, StoreError, TraceEntry, WorkerMetadataStore,
};
use tokio::sync::broadcast;
use uuid::Uuid;

use crate::controller::{
    build_greeting, input_committed_hook, wire_event_bridges_on_engine, wire_workdir_command_events,
};
use crate::feature::FeatureRegistryBuilder;
use crate::in_flight::{InFlightEvents, snapshot_from_guard};
use crate::ipc::alerter::Alerter;
use crate::ipc::protocol_session::live_log_entry_event;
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
    pub engine_configurator: Option<
        Box<
            dyn FnOnce(
                    &mut Engine<
                        Box<dyn LlmClient>,
                        agen::state::Mutable,
                        crate::SessionHistoryMetadata,
                    >,
                ) + Send,
        >,
    >,
    pub features: FeatureRegistryBuilder,
    pub required_tools: &'static [&'static str],
    pub authority: InternalWorkerAuthority,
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
    if let Some(configure) = engine_configurator {
        configure(&mut engine);
    }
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InternalWorkerSessionStatus {
    Idle,
    Running,
    Paused,
    Stopping,
    Stopped,
    Failed,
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

// The session owner updates admission and its protocol snapshot under one lock.
// Publishing under that lock preserves source order even when send races a fast
// turn completion or Stop.
struct InternalWorkerSessionState {
    status: InternalWorkerSessionStatus,
    snapshot: protocol::WorkerStateSnapshot,
    // Only a reconstructed interruption permits fresh input from Paused. A live
    // Engine pause still belongs to its unfinished logical run.
    interrupted: bool,
}

impl InternalWorkerSessionState {
    fn new() -> Self {
        Self {
            status: InternalWorkerSessionStatus::Idle,
            snapshot: protocol::WorkerStateSnapshot::initial(),
            interrupted: false,
        }
    }

    fn snapshot(&self) -> Option<protocol::WorkerStateSnapshot> {
        (!matches!(
            self.status,
            InternalWorkerSessionStatus::Stopped | InternalWorkerSessionStatus::Failed
        ))
        .then(|| self.snapshot.clone())
    }

    fn transition(
        &mut self,
        status: InternalWorkerSessionStatus,
        events: &broadcast::Sender<Event>,
    ) {
        if self.status == status {
            return;
        }
        let state_sequence = self
            .snapshot
            .state_sequence
            .checked_add(1)
            .expect("internal Worker source sequence exhausted");
        self.status = status;
        self.snapshot.state_sequence = state_sequence;
        self.snapshot.state = match status {
            InternalWorkerSessionStatus::Idle => protocol::WorkerState::Idle,
            InternalWorkerSessionStatus::Paused => protocol::WorkerState::Busy(
                protocol::WorkerBusyState::Run(protocol::WorkerRunState::Paused),
            ),
            InternalWorkerSessionStatus::Running => protocol::WorkerState::Busy(
                protocol::WorkerBusyState::Run(protocol::WorkerRunState::Running),
            ),
            InternalWorkerSessionStatus::Stopping => protocol::WorkerState::Busy(
                protocol::WorkerBusyState::Run(protocol::WorkerRunState::Cancelling),
            ),
            InternalWorkerSessionStatus::Stopped | InternalWorkerSessionStatus::Failed => {
                // No live execution snapshot exists after actor termination.
                let _ = events.send(Event::Shutdown);
                return;
            }
        };
        let _ = events.send(Event::WorkerState {
            snapshot: self.snapshot.clone(),
        });
    }
}

fn classify_internal_turn_result(
    result: Result<WorkerRunResult, WorkerError>,
) -> (
    InternalWorkerSessionStatus,
    Option<String>,
    InternalWorkerTurnOutcome,
) {
    match result {
        Ok(result @ WorkerRunResult::Finished) => (
            InternalWorkerSessionStatus::Idle,
            None,
            InternalWorkerTurnOutcome::Completed(result),
        ),
        Ok(result @ WorkerRunResult::Paused) => (
            InternalWorkerSessionStatus::Paused,
            None,
            InternalWorkerTurnOutcome::Completed(result),
        ),
        Ok(result @ WorkerRunResult::LimitReached) => {
            let message = "internal Worker reached its turn limit".to_string();
            (
                InternalWorkerSessionStatus::Stopped,
                Some(message),
                InternalWorkerTurnOutcome::Completed(result),
            )
        }
        Ok(WorkerRunResult::Interrupted { code, message }) => (
            InternalWorkerSessionStatus::Stopped,
            Some(message.clone()),
            InternalWorkerTurnOutcome::Completed(WorkerRunResult::Interrupted { code, message }),
        ),
        Ok(result @ WorkerRunResult::Cancelled) => (
            InternalWorkerSessionStatus::Stopped,
            Some("internal Worker run was cancelled".to_string()),
            InternalWorkerTurnOutcome::Completed(result),
        ),
        Ok(result @ WorkerRunResult::RolledBack) => (
            InternalWorkerSessionStatus::Stopped,
            Some("internal Worker run was cancelled before AI output".to_string()),
            InternalWorkerTurnOutcome::Completed(result),
        ),
        Err(error) => {
            let message = error.to_string();
            (
                InternalWorkerSessionStatus::Failed,
                Some(message.clone()),
                InternalWorkerTurnOutcome::Failed { message },
            )
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum InternalWorkerSessionError {
    #[error("failed to build internal Worker session: {message}")]
    Build { message: String },
    #[error("internal Worker session is busy")]
    Busy,
    #[error("internal Worker session is stopped")]
    Stopped,
    #[error("internal Worker session actor is unavailable")]
    Unavailable,
    #[error("internal Worker input acceptance failed: {message}")]
    Acceptance { message: String },
    #[error(
        "internal Worker input {submission_id} was durably accepted, but actor delivery is unconfirmed"
    )]
    AcceptedActorUnavailable { submission_id: String },
}

// Type erasure preserves the caller's Store while admission still uses the
// Worker's own PendingSubmissionHandle and durable receipt state.
type InternalInputAcceptance = Arc<
    dyn Fn(
            String,
            String,
            bool,
        ) -> Result<crate::controller::SubmissionReceipt, InternalWorkerSessionError>
        + Send
        + Sync,
>;

enum InternalWorkerSessionCommand {
    RunPending,
    RunNotification,
    #[cfg(test)]
    FailCompaction {
        message: String,
        done: tokio::sync::oneshot::Sender<Result<(), InternalWorkerSessionError>>,
    },
    Stop(tokio::sync::oneshot::Sender<Result<(), InternalWorkerSessionError>>),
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
    command_tx: tokio::sync::mpsc::Sender<InternalWorkerSessionCommand>,
    // A stop receipt precedes destruction of Store-owning callbacks. Shared join
    // preserves the termination witness if a caller cancels its stop future.
    termination:
        Option<futures_util::future::Shared<futures_util::future::BoxFuture<'static, bool>>>,
    accept_input: Option<InternalInputAcceptance>,
    // Only a constructor-owned history reader confirms absence of a live actor.
    // Failed live execution must not turn into confirmed Stop.
    retained_only: bool,
    stop_lock: Arc<tokio::sync::Mutex<()>>,
    state: Arc<Mutex<InternalWorkerSessionState>>,
    store: Arc<dyn Store>,
    session_id: SessionId,
    #[cfg(test)]
    segment_id: SegmentId,
    state_changed: Arc<tokio::sync::Notify>,
    in_flight: InFlightEvents,
    event_tx: broadcast::Sender<Event>,
    visibility: InternalWorkerVisibility,
    last_error: Arc<Mutex<Option<String>>>,
    last_outcome: Arc<Mutex<Option<InternalWorkerTurnOutcome>>>,
    greeting: Option<Arc<RwLock<protocol::Greeting>>>,
    child_registry: Option<Arc<SpawnedWorkerRegistry>>,
    sink: SegmentLogSink,
    #[cfg(test)]
    fail_stop: Arc<std::sync::atomic::AtomicBool>,
    #[cfg(test)]
    fail_source_append: lifecycle::SourceAppendFault,
}

impl InternalWorkerSessionHandle {
    // Invoke the terminal-persistence/lifecycle boundary inside the real actor;
    // never write a synthetic terminal through the test-side Store handle.
    #[cfg(test)]
    pub(crate) async fn fail_compaction_for_test(
        &self,
        message: &str,
    ) -> Result<(), InternalWorkerSessionError> {
        let _guard = self.stop_lock.lock().await;
        if self.retained_only {
            return Err(InternalWorkerSessionError::Stopped);
        }
        {
            let mut state = self.state.lock().unwrap();
            if state.status != InternalWorkerSessionStatus::Idle {
                return Err(InternalWorkerSessionError::Busy);
            }
            state.transition(InternalWorkerSessionStatus::Running, &self.event_tx);
        }
        let (done, result) = tokio::sync::oneshot::channel();
        self.command_tx
            .send(InternalWorkerSessionCommand::FailCompaction {
                message: message.into(),
                done,
            })
            .await
            .map_err(|_| InternalWorkerSessionError::Unavailable)?;
        result
            .await
            .map_err(|_| InternalWorkerSessionError::Unavailable)??;
        if let Some(termination) = &self.termination {
            if !termination.clone().await {
                return Err(InternalWorkerSessionError::Unavailable);
            }
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn fail_next_lifecycle_source_append(
        &self,
        hook: impl FnOnce() -> Box<dyn Send> + Send + 'static,
    ) {
        *self.fail_source_append.lock().unwrap() = Some(Box::new(hook));
    }

    /// Construct an observation-only snapshot when authority cannot be restored.
    /// No Worker, Feature runtime, or open command receiver is created.
    pub(crate) fn retained<St: Store + 'static>(
        store: St,
        session_id: SessionId,
        segment_id: SegmentId,
        entries: Vec<LogEntry>,
        error: Option<String>,
        status: InternalWorkerSessionStatus,
        visibility: InternalWorkerVisibility,
    ) -> Self {
        let (command_tx, command_rx) = tokio::sync::mpsc::channel(1);
        drop(command_rx);
        let (event_tx, _) = broadcast::channel(256);
        let mut state = InternalWorkerSessionState::new();
        let status = match status {
            InternalWorkerSessionStatus::Stopped
            | InternalWorkerSessionStatus::Failed
            | InternalWorkerSessionStatus::Paused => status,
            _ => InternalWorkerSessionStatus::Failed,
        };
        state.transition(status, &event_tx);
        // Segment identity is also supplied in non-test builds to make the
        // retained constructor independent of any live Worker allocation.
        let _ = segment_id;
        Self {
            command_tx,
            termination: None,
            accept_input: None,
            retained_only: true,
            stop_lock: Arc::new(tokio::sync::Mutex::new(())),
            state: Arc::new(Mutex::new(state)),
            store: Arc::new(store),
            session_id,
            #[cfg(test)]
            segment_id,
            state_changed: Arc::new(tokio::sync::Notify::new()),
            in_flight: InFlightEvents::new(event_tx.clone()),
            event_tx,
            visibility,
            last_error: Arc::new(Mutex::new(error)),
            last_outcome: Arc::new(Mutex::new(None)),
            greeting: None,
            child_registry: None,
            sink: SegmentLogSink::with_initial(entries),
            #[cfg(test)]
            fail_stop: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            #[cfg(test)]
            fail_source_append: Arc::default(),
        }
    }

    /// Attach only reconstructed observation readers to a retained handle.
    /// Its closed receiver and absent admission callback remain unchanged.
    pub(crate) fn with_retained_descendants(
        mut self,
        children: Arc<SpawnedWorkerRegistry>,
    ) -> Self {
        assert!(self.retained_only);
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

    pub(crate) fn status(&self) -> InternalWorkerSessionStatus {
        self.state
            .lock()
            .expect("internal Worker state lock poisoned")
            .status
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
        self.sink.publish(entry);
    }

    #[cfg(test)]
    pub(crate) fn emit_test_text_delta(&self, text: &str) {
        let block_id = self.in_flight.start_text_block();
        self.in_flight.text_delta(block_id, text.to_owned());
    }

    pub(crate) fn subscribe_protocol(
        &self,
    ) -> (InternalWorkerSessionSnapshot, broadcast::Receiver<Event>) {
        let state = self
            .state
            .lock()
            .expect("internal Worker state lock poisoned");
        let events = self.event_tx.subscribe();
        (self.protocol_snapshot_locked(&state), events)
    }

    pub(crate) fn protocol_snapshot(&self) -> InternalWorkerSessionSnapshot {
        let state = self
            .state
            .lock()
            .expect("internal Worker state lock poisoned");
        self.protocol_snapshot_locked(&state)
    }

    fn protocol_snapshot_locked(
        &self,
        state: &InternalWorkerSessionState,
    ) -> InternalWorkerSessionSnapshot {
        let (entries, in_flight) = {
            let guard = self.in_flight.snapshot_guard();
            let (entries, _) = self.sink.subscribe_with_snapshot();
            (entries, snapshot_from_guard(&guard))
        };
        InternalWorkerSessionSnapshot {
            state: state.snapshot(),
            session:
                session_store::public_snapshot::project_current_session_snapshot_with_accounting(
                    self.store.as_ref(),
                    &entries,
                ),
            greeting: self.greeting.as_ref().map(|greeting| {
                greeting
                    .read()
                    .expect("internal Worker greeting lock poisoned")
                    .clone()
            }),
            status: match state.status {
                InternalWorkerSessionStatus::Running => WorkerStatus::Running,
                InternalWorkerSessionStatus::Paused => WorkerStatus::Paused,
                InternalWorkerSessionStatus::Idle => WorkerStatus::Idle,
                InternalWorkerSessionStatus::Stopping
                | InternalWorkerSessionStatus::Stopped
                | InternalWorkerSessionStatus::Failed => WorkerStatus::Stopped,
            },
            error: self.last_error.lock().unwrap().clone(),
            in_flight,
            sub_worker_restore_diagnostics: self
                .child_registry
                .as_ref()
                .map(|registry| registry.sub_worker_restore_diagnostics())
                .unwrap_or_default(),
            internal_workers: self
                .child_registry
                .as_ref()
                .map(|registry| registry.internal_worker_snapshots())
                .unwrap_or_default(),
        }
    }

    pub(crate) fn entries(&self) -> Vec<LogEntry> {
        // The sink follows active-segment rotation and contains only committed entries.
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

    /// The receipt proves durable admission, not model execution. Exact replay
    /// uses the Worker's bounded receipt retention, including after restoration.
    pub(crate) async fn send_with_id(
        &self,
        request_id: String,
        input: String,
    ) -> Result<crate::controller::SubmissionReceipt, InternalWorkerSessionError> {
        let _command_guard = self.stop_lock.lock().await;
        if self.retained_only {
            return Err(InternalWorkerSessionError::Stopped);
        }
        let receipt = {
            let mut state = self
                .state
                .lock()
                .expect("internal Worker state lock poisoned");
            let can_start = state.status == InternalWorkerSessionStatus::Idle
                || (state.status == InternalWorkerSessionStatus::Paused && state.interrupted);
            let accept = self
                .accept_input
                .as_ref()
                .ok_or_else(|| match state.status {
                    InternalWorkerSessionStatus::Stopped | InternalWorkerSessionStatus::Failed => {
                        InternalWorkerSessionError::Stopped
                    }
                    _ if !can_start => InternalWorkerSessionError::Busy,
                    _ => InternalWorkerSessionError::Unavailable,
                })?;
            // Persist the queued acceptance before publishing Running or sending
            // an actor command. Busy/terminal states permit receipt lookup only.
            let receipt = match accept(request_id, input, can_start) {
                Err(InternalWorkerSessionError::Busy)
                    if matches!(
                        state.status,
                        InternalWorkerSessionStatus::Stopped | InternalWorkerSessionStatus::Failed
                    ) =>
                {
                    return Err(InternalWorkerSessionError::Stopped);
                }
                result => result?,
            };
            if receipt.outcome != protocol::SubmissionOutcome::Accepted
                || receipt.disposition == protocol::SubmissionDisposition::Started
                || !can_start
            {
                return Ok(receipt);
            }
            state.interrupted = false;
            state.transition(InternalWorkerSessionStatus::Running, &self.event_tx);
            receipt
        };
        *self.last_error.lock().unwrap() = None;
        *self.last_outcome.lock().unwrap() = None;
        if self
            .command_tx
            .send(InternalWorkerSessionCommand::RunPending)
            .await
            .is_err()
        {
            let message = "internal Worker session actor is unavailable".to_owned();
            *self.last_error.lock().unwrap() = Some(message.clone());
            // Admission is saved, but command delivery is not execution proof.
            // Leave the turn outcome unknown and retain the exact receipt ID.
            *self.last_outcome.lock().unwrap() = None;
            let _ = self.event_tx.send(Event::Error {
                code: protocol::ErrorCode::Internal,
                message,
            });
            self.state
                .lock()
                .expect("internal Worker state lock poisoned")
                .transition(InternalWorkerSessionStatus::Failed, &self.event_tx);
            self.state_changed.notify_waiters();
            return Err(InternalWorkerSessionError::AcceptedActorUnavailable {
                submission_id: receipt.submission_id,
            });
        }
        Ok(receipt)
    }

    pub(crate) async fn wait_until_idle(&self) -> InternalWorkerSessionStatus {
        loop {
            let notified = self.state_changed.notified();
            let status = self.status();
            if status != InternalWorkerSessionStatus::Running
                && status != InternalWorkerSessionStatus::Stopping
            {
                return status;
            }
            notified.await;
        }
    }

    /// Wait for the active turn and return its typed outcome.
    ///
    /// `None` means the actor stopped without publishing a turn result; callers
    /// must treat that as unknown rather than manufacturing a cancellation.
    pub(crate) async fn wait_for_turn_outcome(&self) -> Option<InternalWorkerTurnOutcome> {
        self.wait_until_idle().await;
        self.last_outcome.lock().unwrap().clone()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn force_status(&self, status: InternalWorkerSessionStatus) {
        self.state
            .lock()
            .expect("internal Worker state lock poisoned")
            .transition(status, &broadcast::channel(1).0);
    }

    #[cfg(test)]
    pub(crate) fn force_stop_failure(&self) {
        self.fail_stop
            .store(true, std::sync::atomic::Ordering::Release);
    }

    pub(crate) async fn stop(&self) -> Result<(), InternalWorkerSessionError> {
        let _guard = self.stop_lock.lock().await;
        self.request_stop().await?;
        if let Some(termination) = &self.termination {
            if !termination.clone().await {
                return Err(InternalWorkerSessionError::Unavailable);
            }
        }
        Ok(())
    }

    async fn request_stop(&self) -> Result<(), InternalWorkerSessionError> {
        #[cfg(test)]
        if self.fail_stop.load(std::sync::atomic::Ordering::Acquire) {
            return Err(InternalWorkerSessionError::Unavailable);
        }
        if self.retained_only {
            // Confirm only absence of a live actor, not historical execution or
            // Feature cleanup. Do not overwrite the saved failure/status.
            return Ok(());
        }
        {
            let mut state = self
                .state
                .lock()
                .expect("internal Worker state lock poisoned");
            match state.status {
                InternalWorkerSessionStatus::Stopped => return Ok(()),
                InternalWorkerSessionStatus::Failed => {
                    return Err(InternalWorkerSessionError::Unavailable);
                }
                _ => state.transition(InternalWorkerSessionStatus::Stopping, &self.event_tx),
            }
        }
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        if self
            .command_tx
            .send(InternalWorkerSessionCommand::Stop(done_tx))
            .await
            .is_err()
        {
            return if self.status() == InternalWorkerSessionStatus::Stopped {
                Ok(())
            } else {
                Err(InternalWorkerSessionError::Unavailable)
            };
        }
        match done_rx.await {
            Ok(result) => result,
            Err(_) if self.status() == InternalWorkerSessionStatus::Stopped => Ok(()),
            Err(_) => Err(InternalWorkerSessionError::Unavailable),
        }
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
    if let Some(configure) = engine_configurator {
        configure(&mut engine);
    }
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
        if let Some(configure) = engine_configurator {
            configure(&mut engine);
        }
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

fn spawn_internal_log_event_bridge(sink: SegmentLogSink, event_tx: broadcast::Sender<Event>) {
    let (_, mut log_rx) = sink.subscribe_with_snapshot();
    tokio::spawn(async move {
        loop {
            match log_rx.recv().await {
                Ok(entry) => {
                    if let Some(event) = live_log_entry_event(entry) {
                        let _ = event_tx.send(event);
                    }
                }
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    let _ = event_tx.send(Event::Error {
                        code: protocol::ErrorCode::Internal,
                        message: format!(
                            "internal Worker session-log output lagged by {skipped} entries; reconnect to resynchronize"
                        ),
                    });
                    break;
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    });
}

fn publish_internal_context_usage(
    greeting: &RwLock<protocol::Greeting>,
    event_tx: &broadcast::Sender<Event>,
    tokens: Option<u64>,
    source: protocol::ContextTokenSource,
) {
    let usage = tokens.map(|tokens| protocol::ContextUsage { tokens, source });
    {
        let mut greeting = greeting
            .write()
            .expect("internal Worker greeting lock poisoned");
        greeting.context_tokens = tokens.unwrap_or_default();
        greeting.context_usage = usage;
    }
    let _ = event_tx.send(Event::ContextUsage { usage });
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
    worker
        .materialize_durable_session_head()
        .await
        .map_err(|error| InternalWorkerSessionError::Build {
            message: error.to_string(),
        })?;
    if matches!(
        &recovery,
        InternalSessionRecovery::Stopped | InternalSessionRecovery::Failed(_)
    ) {
        let cleanup = worker
            .stop_feature_runtime_report("internal Worker restored terminal session")
            .await;
        let (status, error) = match (recovery, cleanup) {
            (_, Err(_)) => (
                InternalWorkerSessionStatus::Failed,
                Some("internal Worker restored Feature cleanup was not confirmed".to_owned()),
            ),
            (InternalSessionRecovery::Failed(message), _) => {
                (InternalWorkerSessionStatus::Failed, Some(message))
            }
            _ => (InternalWorkerSessionStatus::Stopped, None),
        };
        return Ok(InternalWorkerSessionHandle::retained(
            store,
            worker.session_id(),
            worker.segment_id(),
            worker.sink().subscribe_with_snapshot().0,
            error,
            status,
            visibility,
        ));
    }
    let pending_submissions = worker.pending_submission_handle();
    let admission = pending_submissions.clone();
    let pending_state = worker.pending_activation_state();
    let accept_input: InternalInputAcceptance = Arc::new(move |request_id, input, allow_new| {
        let input = vec![protocol::Segment::text(input)];
        let namespace = admission.direct_client_namespace();
        if let Some(receipt) = pending_state
            .lock()
            .expect("pending activation state poisoned")
            .reconcile_submission(&request_id, &input, &namespace)
            .map_err(|message| InternalWorkerSessionError::Acceptance { message })?
        {
            return Ok(receipt);
        }
        if !allow_new {
            return Err(InternalWorkerSessionError::Busy);
        }
        let receipt = admission
            .accept_from_source(
                request_id,
                input,
                namespace,
                crate::session_history::WorkerHistoryProvenance::LegacyUnknown,
                false,
            )
            .map_err(|error| InternalWorkerSessionError::Acceptance {
                message: error.to_string(),
            })?;
        Ok(crate::controller::SubmissionReceipt {
            submission_request_id: receipt.submission_request_id,
            submission_id: receipt.submission_id,
            disposition: receipt.disposition,
            outcome: receipt.outcome,
        })
    });
    let (event_tx, _event_rx) = broadcast::channel(256);
    let sink = worker.sink();
    spawn_internal_log_event_bridge(sink.clone(), event_tx.clone());
    let alerter = Alerter::new(event_tx.clone());
    let in_flight = InFlightEvents::new(event_tx.clone());
    if let Some(broker) = command_event_broker.as_ref() {
        let sessions = broker.sessions();
        for alias in sessions.aliases() {
            if let Ok(selected) = sessions.resolve(Some(alias.as_str())) {
                wire_workdir_command_events(&selected.session, &in_flight);
            }
        }
    } else if let Some(session) = worker.workdir_session() {
        wire_workdir_command_events(&session, &in_flight);
    }
    let actor_in_flight = in_flight.clone();
    worker.attach_alerter(alerter.clone());
    worker.attach_working_event_tx(event_tx.clone());
    worker.attach_in_flight_events(in_flight.clone());
    // Internal parents accept durable child-completion notifications without a
    // Controller. Bind their own store and pending state before the first run
    // installs the interceptor; event forwarding alone cannot commit that input.
    worker.attach_log_writer(Arc::new(worker.log_writer_handle()));
    worker.wire_history_persistence();
    let greeting = Arc::new(RwLock::new(build_greeting(&worker)));
    wire_event_bridges_on_engine(&mut worker, &event_tx, &alerter, &in_flight);
    let usage_greeting = greeting.clone();
    let usage_events = event_tx.clone();
    worker.engine_mut().on_usage(move |event| {
        publish_internal_context_usage(
            &usage_greeting,
            &usage_events,
            event.input_tokens,
            protocol::ContextTokenSource::Measured,
        );
    });

    let actor_greeting = greeting.clone();
    let session_id = worker.session_id();
    #[cfg(test)]
    let segment_id = worker.segment_id();
    let (command_tx, mut command_rx) = tokio::sync::mpsc::channel(8);
    let mut initial_state = InternalWorkerSessionState::new();
    if recovery == InternalSessionRecovery::Interrupted {
        initial_state.interrupted = true;
        initial_state.transition(InternalWorkerSessionStatus::Paused, &event_tx);
    }
    let state = Arc::new(Mutex::new(initial_state));
    let state_changed = Arc::new(tokio::sync::Notify::new());
    let last_error = Arc::new(Mutex::new(None));
    let last_outcome = Arc::new(Mutex::new(None));
    let mut handle = InternalWorkerSessionHandle {
        command_tx,
        termination: None,
        accept_input: Some(accept_input),
        retained_only: false,
        stop_lock: Arc::new(tokio::sync::Mutex::new(())),
        state: state.clone(),
        store: Arc::new(store),
        session_id,
        #[cfg(test)]
        segment_id,
        state_changed: state_changed.clone(),
        in_flight,
        event_tx: event_tx.clone(),
        visibility,
        last_error: last_error.clone(),
        last_outcome: last_outcome.clone(),
        greeting: Some(greeting),
        child_registry,
        sink,
        #[cfg(test)]
        fail_stop: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        #[cfg(test)]
        fail_source_append: Arc::default(),
    };

    #[cfg(test)]
    let fail_source_append = handle.fail_source_append.clone();
    let actor_task = tokio::spawn(async move {
        let lifecycle = LifecyclePublisher {
            session_id: session_id.to_string(),
            writer: worker.log_writer_handle(),
            sink: worker.sink(),
            callback: on_lifecycle,
            #[cfg(test)]
            fail_source_append,
        };
        let mut stop_done = None;
        let mut active_input_id = None;
        // Panic is lost execution, not a successful Run or confirmed Stop. Do not
        // expose payloads or leave waiters with a permanently Running projection.
        let execution = std::panic::AssertUnwindSafe(async {
            let mut stop_reason = "command_channel_closed";
            let notifications = worker.notify_buffer_handle();
            loop {
                let command = tokio::select! {
                    biased;
                    command = command_rx.recv() => match command {
                        Some(command) => command,
                        None => break,
                    },
                    _ = std::future::ready(()), if state.lock().expect("internal Worker state lock poisoned").status == InternalWorkerSessionStatus::Idle
                        && pending_submissions.snapshot().head_id.is_some() => {
                        let mut current = state.lock().expect("internal Worker state lock poisoned");
                        if current.status != InternalWorkerSessionStatus::Idle { continue; }
                        let pending = pending_submissions.snapshot();
                        if pending.submissions.is_empty() && pending.notification_count == 0 { continue; }
                        current.transition(InternalWorkerSessionStatus::Running, &event_tx);
                        if pending.submissions.is_empty() {
                            InternalWorkerSessionCommand::RunNotification
                        } else {
                            InternalWorkerSessionCommand::RunPending
                        }
                    }
                    _ = notifications.notified(), if state.lock().expect("internal Worker state lock poisoned").status == InternalWorkerSessionStatus::Idle => {
                        {
                            let mut current = state.lock().expect("internal Worker state lock poisoned");
                            if notifications.is_empty() || current.status != InternalWorkerSessionStatus::Idle { continue; }
                            current.transition(InternalWorkerSessionStatus::Running, &event_tx);
                        }
                        InternalWorkerSessionCommand::RunNotification
                    }
                };
                match command {
                    InternalWorkerSessionCommand::RunPending | InternalWorkerSessionCommand::RunNotification => {
                        let submission = if matches!(command, InternalWorkerSessionCommand::RunPending) {
                            match pending_submissions.prepare_next_activation(None) {
                                Ok(Some(crate::worker::PendingActivation::Submission(submission))) => Some(submission),
                                Ok(None) => {
                                    // A stale wakeup is not a fresh invocation.
                                    let mut current = state.lock().expect("internal Worker state lock poisoned");
                                    if current.status == InternalWorkerSessionStatus::Running {
                                        current.transition(InternalWorkerSessionStatus::Idle, &event_tx);
                                    }
                                    state_changed.notify_waiters();
                                    continue;
                                }
                                Err(error) => {
                                    *last_error.lock().unwrap() = Some(error.to_string());
                                    stop_reason = "activation_preparation_failed";
                                    break;
                                }
                            }
                        } else {
                            None
                        };
                        let input_id = submission.as_ref()
                            .map(|submission| submission.submission_request_id.clone())
                            .unwrap_or_else(protocol::new_submission_request_id);
                        {
                            let mut current = state.lock().expect("internal Worker state lock poisoned");
                            // Stop can race an automatic pending wakeup. Preserve
                            // Stopping while still processing its command below.
                            if current.status == InternalWorkerSessionStatus::Idle {
                                current.transition(InternalWorkerSessionStatus::Running, &event_tx);
                            }
                        }
                        // Reuse the same notification commit identities as the
                        // Controller; Interrupted never reaches this on its own.
                        for (notification, identity) in pending_submissions.prepare_notification_batch() {
                            notifications.push_durable_notify(notification.message, notification.provenance, identity);
                        }
                        active_input_id = Some(input_id.clone());
                        *last_outcome.lock().unwrap() = None;
                        *last_error.lock().unwrap() = None;
                        actor_in_flight.clear();
                        let prior_terminal = latest_terminal_id(&worker.sink());
                        let mut stop_requested = false;
                        let (input_commit_tx, mut input_commit_rx) = tokio::sync::oneshot::channel();
                        let prepared_submission = submission.clone();
                        let (turn_status, error, outcome) = {
                            let cancel_sender = worker.engine_mut().cancel_sender();
                            let mut run = std::pin::pin!(async {
                                match submission {
                                    Some(submission) => {
                                        let extension = pending_submissions.activation_extension();
                                        worker.run_with_input_extensions_and_commit_hook(
                                            submission.input,
                                            vec![extension, lifecycle::input_identity(&input_id)],
                                            submission.provenance,
                                            input_committed_hook(
                                                pending_submissions.clone(),
                                                submission.submission_id,
                                                input_commit_tx,
                                            ),
                                        ).await
                                    }
                                    None => worker.run_for_notification(protocol::InvokeKind::Notify).await,
                                }
                            });
                            loop {
                                tokio::select! {
                                    result = &mut run => break classify_internal_turn_result(result),
                                    command = command_rx.recv() => {
                                        match command {
                                            Some(InternalWorkerSessionCommand::Stop(done)) => {
                                                stop_done = Some(done);
                                                stop_reason = "stop_requested";
                                            }
                                            Some(InternalWorkerSessionCommand::RunPending | InternalWorkerSessionCommand::RunNotification) => continue,
                                            #[cfg(test)]
                                            Some(InternalWorkerSessionCommand::FailCompaction { done, .. }) => {
                                                let _ = done.send(Err(InternalWorkerSessionError::Busy));
                                                continue;
                                            }
                                            None => { stop_reason = "command_channel_closed"; }
                                        }
                                        stop_requested = true;
                                        let _ = cancel_sender.send(()).await;
                                        break classify_internal_turn_result((&mut run).await);
                                    }
                                }
                            }
                        };
                        if let Some(submission) = prepared_submission
                            && input_commit_rx.try_recv().is_err()
                        {
                            // A precommit failure is terminal for the accepted identity,
                            // not permission to silently activate the same input again.
                            if let Err(error) = pending_submissions.fail_activation(
                                &submission,
                                protocol::SubmissionFailureReason::InputPreparation,
                            ) {
                                *last_error.lock().unwrap() = Some(format!("Submission outcome persistence failed: {error}"));
                                stop_reason = "submission_outcome_persistence_failed";
                                break;
                            }
                            let _ = event_tx.send(Event::PendingSubmissionsChanged { pending: pending_submissions.snapshot() });
                        }
                        publish_internal_context_usage(
                            &actor_greeting,
                            &event_tx,
                            Some(worker.total_tokens().tokens),
                            protocol::ContextTokenSource::Estimated,
                        );
                        actor_in_flight.clear();
                        *last_outcome.lock().unwrap() = Some(outcome.clone());
                        if let Some(message) = error {
                            *last_error.lock().unwrap() = Some(message.clone());
                            let _ = event_tx.send(Event::Error {
                                code: protocol::ErrorCode::Internal,
                                message,
                            });
                        }
                        let terminal = latest_terminal_id(&worker.sink())
                            .filter(|id| Some(id) != prior_terminal.as_ref());
                        lifecycle.run_ended(&input_id, &outcome, terminal);
                        if !matches!(outcome, InternalWorkerTurnOutcome::Completed(WorkerRunResult::Paused)) {
                            active_input_id = None;
                        }
                        if stop_requested || matches!(turn_status, InternalWorkerSessionStatus::Stopped | InternalWorkerSessionStatus::Failed) {
                            if !stop_requested { stop_reason = "run_terminal"; }
                            break;
                        }
                        {
                            let mut current = state.lock().expect("internal Worker state lock poisoned");
                            if current.status == InternalWorkerSessionStatus::Running {
                                current.transition(turn_status, &event_tx);
                            }
                        }
                        state_changed.notify_waiters();
                    }
                    #[cfg(test)]
                    InternalWorkerSessionCommand::FailCompaction { message, done } => {
                        let prior_terminal = latest_terminal_id(&worker.sink());
                        let persisted = worker.persist_test_compaction_run_failure(message.clone());
                        let diagnostic = persisted.as_ref().err()
                            .map(ToString::to_string).unwrap_or(message);
                        let outcome = InternalWorkerTurnOutcome::Failed { message: diagnostic.clone() };
                        *last_error.lock().unwrap() = Some(diagnostic.clone());
                        *last_outcome.lock().unwrap() = Some(outcome);
                        let _ = event_tx.send(Event::Error {
                            code: protocol::ErrorCode::Internal,
                            message: diagnostic,
                        });
                        state.lock().unwrap().transition(InternalWorkerSessionStatus::Failed, &event_tx);
                        let terminal = latest_terminal_id(&worker.sink())
                            .filter(|id| Some(id) != prior_terminal.as_ref());
                        lifecycle.publish(None, InternalWorkerLifecycleFact::RunFailed, terminal);
                        let _ = done.send(persisted.map_err(|error| InternalWorkerSessionError::Acceptance {
                            message: error.to_string(),
                        }));
                        stop_reason = "run_terminal";
                        break;
                    }
                    InternalWorkerSessionCommand::Stop(done) => {
                        stop_done = Some(done);
                        stop_reason = "stop_requested";
                        break;
                    }
                }
            }
            state.lock().expect("internal Worker state lock poisoned").transition(InternalWorkerSessionStatus::Stopping, &event_tx);
            // Pause is not terminal. Stopping it supplies no completed result for
            // the still-open logical Run.
            if let Some(input_id) = active_input_id.take() {
                lifecycle.publish(Some(&input_id), InternalWorkerLifecycleFact::ExecutionUnknown, None);
            }
            let stopped = worker.stop_feature_runtime_report("internal Worker session stopped").await.is_ok();
            actor_in_flight.clear();
            if stopped {
                lifecycle.publish(None, InternalWorkerLifecycleFact::Stopped { reason: stop_reason }, None);
                state.lock().expect("internal Worker state lock poisoned").transition(InternalWorkerSessionStatus::Stopped, &event_tx);
            } else {
                lifecycle.publish(None, InternalWorkerLifecycleFact::StopUnconfirmed, None);
                let message = "internal Worker cleanup was not confirmed".to_owned();
                *last_error.lock().unwrap() = Some(message.clone());
                let _ = event_tx.send(Event::Error { code: protocol::ErrorCode::Internal, message });
                state.lock().expect("internal Worker state lock poisoned").transition(InternalWorkerSessionStatus::Failed, &event_tx);
            }
            if let Some(done) = stop_done.take() {
                let _ = done.send(if stopped { Ok(()) } else { Err(InternalWorkerSessionError::Unavailable) });
            }
        }).catch_unwind().await;
        if execution.is_err() {
            lifecycle.publish(
                active_input_id.as_deref(),
                InternalWorkerLifecycleFact::ExecutionUnknown,
                None,
            );
            let message =
                "internal Worker actor panicked; execution and cleanup are unconfirmed".to_owned();
            *last_error.lock().unwrap() = Some(message.clone());
            let _ = event_tx.send(Event::Error {
                code: protocol::ErrorCode::Internal,
                message,
            });
            state
                .lock()
                .expect("internal Worker state lock poisoned")
                .transition(InternalWorkerSessionStatus::Failed, &event_tx);
            if let Some(done) = stop_done {
                let _ = done.send(Err(InternalWorkerSessionError::Unavailable));
            }
        }
        state_changed.notify_waiters();
    });
    handle.termination = Some(async move { actor_task.await.is_ok() }.boxed().shared());

    Ok(handle)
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
    #[cfg(test)]
    let segment_id = session_store::new_segment_id();
    let (command_tx, mut command_rx) = tokio::sync::mpsc::channel(1);
    let (event_tx, _) = broadcast::channel(256);
    let command_event_tx = event_tx.clone();
    tokio::spawn(async move {
        while let Some(command) = command_rx.recv().await {
            if let InternalWorkerSessionCommand::Stop(done_tx) = command {
                let _ = command_event_tx.send(Event::Shutdown);
                let _ = done_tx.send(Ok(()));
                break;
            }
        }
    });
    let sink = SegmentLogSink::new();
    spawn_internal_log_event_bridge(sink.clone(), event_tx.clone());
    let handle = InternalWorkerSessionHandle {
        command_tx,
        termination: None,
        accept_input: None,
        retained_only: false,
        stop_lock: Arc::new(tokio::sync::Mutex::new(())),
        state: Arc::new(Mutex::new(InternalWorkerSessionState::new())),
        store: Arc::new(store),
        session_id,
        #[cfg(test)]
        segment_id,
        state_changed: Arc::new(tokio::sync::Notify::new()),
        in_flight: InFlightEvents::new(event_tx.clone()),
        event_tx: event_tx.clone(),
        visibility,
        last_error: Arc::new(Mutex::new(None)),
        last_outcome: Arc::new(Mutex::new(None)),
        greeting: greeting.map(|greeting| Arc::new(RwLock::new(greeting))),
        child_registry: None,
        sink,
        #[cfg(test)]
        fail_stop: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        #[cfg(test)]
        fail_source_append: Arc::default(),
    };
    (handle, event_tx)
}

#[cfg(test)]
mod tests {
    mod lifecycle;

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
                assert_eq!(source.wait_until_idle().await, InternalWorkerSessionStatus::Idle);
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
            assert_eq!(state.state_sequence, 4);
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

    #[test]
    fn internal_turn_result_mapping_is_exhaustive() {
        let cases = [
            (
                WorkerRunResult::Finished,
                InternalWorkerSessionStatus::Idle,
                false,
            ),
            (
                WorkerRunResult::Paused,
                InternalWorkerSessionStatus::Paused,
                false,
            ),
            (
                WorkerRunResult::LimitReached,
                InternalWorkerSessionStatus::Stopped,
                true,
            ),
            (
                WorkerRunResult::Interrupted {
                    code: protocol::ErrorCode::Internal,
                    message: "cancelled".to_string(),
                },
                InternalWorkerSessionStatus::Stopped,
                true,
            ),
            (
                WorkerRunResult::Cancelled,
                InternalWorkerSessionStatus::Stopped,
                true,
            ),
            (
                WorkerRunResult::RolledBack,
                InternalWorkerSessionStatus::Stopped,
                true,
            ),
        ];

        for (result, expected_status, expects_error) in cases {
            let expected_outcome = InternalWorkerTurnOutcome::Completed(result.clone());
            let (status, error, outcome) = classify_internal_turn_result(Ok(result));
            assert_eq!(status, expected_status);
            assert_eq!(error.is_some(), expects_error);
            assert_eq!(outcome, expected_outcome);
        }

        let (status, error, outcome) = classify_internal_turn_result(Err(WorkerError::Engine(
            EngineError::Aborted("fatal".to_string()),
        )));
        assert_eq!(status, InternalWorkerSessionStatus::Failed);
        assert!(error.is_some_and(|message| message.contains("fatal")));
        assert!(matches!(
            outcome,
            InternalWorkerTurnOutcome::Failed { message } if message.contains("fatal")
        ));
    }

    #[tokio::test]
    async fn fatal_internal_run_transitions_to_stopped_protocol_status() {
        let calls = Arc::new(AtomicUsize::new(0));
        let mut internal_spec = spec(calls, &[]);
        internal_spec.client = Box::new(FailingClient);

        let handle = spawn_internal_worker_session(internal_spec)
            .await
            .expect("spawn failing Internal Worker session");
        assert_eq!(
            handle.wait_until_idle().await,
            InternalWorkerSessionStatus::Stopped
        );
        assert_eq!(handle.status(), InternalWorkerSessionStatus::Stopped);
        assert_eq!(handle.protocol_snapshot().status, WorkerStatus::Stopped);
        assert!(handle.protocol_snapshot().state.is_none());
        assert!(
            handle
                .last_error
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|message| message.contains("intentional internal failure"))
        );
    }

    #[tokio::test]
    async fn session_accepts_follow_up_turns_and_stops_without_runtime_registration() {
        let calls = Arc::new(AtomicUsize::new(0));
        let handle = spawn_internal_worker_session(spec(calls.clone(), &[]))
            .await
            .expect("spawn Internal Worker session");

        assert_eq!(
            handle.wait_until_idle().await,
            InternalWorkerSessionStatus::Idle
        );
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
        assert_eq!(
            handle.wait_until_idle().await,
            InternalWorkerSessionStatus::Idle
        );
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
        assert_eq!(handle.status(), InternalWorkerSessionStatus::Stopped);
        assert!(matches!(
            handle.send("too late").await,
            Err(InternalWorkerSessionError::Stopped)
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

        assert_eq!(handle.status(), InternalWorkerSessionStatus::Running);
        assert!(matches!(
            handle.send("parallel").await,
            Err(InternalWorkerSessionError::Busy)
        ));
        entered.notified().await;
        handle.stop().await.expect("cancel and stop session");
        assert_eq!(handle.status(), InternalWorkerSessionStatus::Stopped);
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
