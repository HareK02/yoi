//! Adapter connecting Runtime execution contracts to the existing Worker controller.
//!
//! Separates durable Worker/Session identity from a single controller launch. Fresh runs use unique
//! IDs; Restore runs use lifecycle operation IDs. Reuses registered controllers for the same Restore
//! operation. Even after restart, exclusive creation of operation-bound run directories prevents
//! overwriting existing runs. Run artifacts alone prove neither controller liveness nor cleanup.
//!
//! Opens Session and metadata stores within the aggregate through trusted WorkerRef, with no
//! process-global root fallback. Restore preserves identity while rebuilding Workspace connections
//! and deferred Workdir references. Candidate controller observation registration waits for activation after
//! catalog commit. Cleanup checks the actual controller and session resources, deleting only
//! operation-owned disposable run artifacts. It implies neither Session/metadata deletion nor
//! retention of all past runs.
//!
//! WorkerHandle is owned internally; external operations take WorkerRef. Socket/session paths,
//! Manifests, credentials, and handles are not passed to browser/API projections.

mod command_admission;
use command_admission::{command_execution_result, controller_command_identity, observe_command};

mod deferred_workdir;
mod idle_submission;
mod restore_recovery;
mod submission_acceptance;

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, mpsc};
use std::time::Duration;

#[cfg(feature = "http-server")]
use crate::auth::BACKEND_RESOURCE_FETCH_PERMISSION;
use crate::auth::RuntimeIdentityMaterial;
use crate::catalog::{
    CreateWorkerRequest, ProfileSourceArchiveSource, RepositoryRefObservation,
    RepositoryRefObservationRequest, WorkingDirectoryAttachmentStatus,
    WorkingDirectoryRepositoryAccessRequest, WorkingDirectoryRequest, WorkingDirectoryStatus,
};
use crate::config_bundle::ConfigBundle;
#[cfg(feature = "http-server")]
use crate::config_bundle::workspace_config_etag;
#[cfg(feature = "ws-server")]
use crate::execution::WorkerProtocolTransport;
use crate::execution::{
    WorkerExecutionBackend, WorkerExecutionOperation, WorkerExecutionRestoreRequest,
    WorkerExecutionResult, WorkerExecutionSpawnRequest, WorkerExecutionSpawnResult,
    WorkerExecutionStopRequest, WorkerSessionObservationRequest, WorkspaceConfigFetchRequest,
    WorkspaceConfigFetchResult,
};
use crate::identity::WorkerRef;
use crate::interaction::{WorkerInput, WorkerInputKind};
use crate::resource::BackendResourceClient;
use crate::worker_source::EmbeddedWorkerMutationDispatcher;
#[cfg(feature = "http-server")]
use crate::worker_source::{RuntimeOwnedWorkspaceClient, RuntimeWorkerMutationForwarder};
use crate::working_directory::{
    WorkingDirectoryBinding, WorkingDirectoryDiagnostic, WorkingDirectoryMaterializer,
};
#[cfg(feature = "http-server")]
use crate::workspace_request::{RuntimeWorkspaceRequest, RuntimeWorkspaceRequestClient};
use async_trait::async_trait;
#[cfg(test)]
use protocol::WorkerStatus;
use protocol::{Event, Method, Segment, WorkerCommandEnvelope};

static NEXT_INTERNAL_COMMAND_ID: AtomicU64 = AtomicU64::new(1);

enum NotificationAcceptance {
    Accepted,
    Rejected(String),
}

// Submit and read-only receipt reconciliation must use identical payload and
// authenticated namespace inputs. Neither the catalog nor a receipt cache owns them.
fn runtime_submission_payload(
    input: &WorkerInput,
    submission_request_id: &str,
) -> (Vec<Segment>, protocol::AuthenticatedInputSource) {
    let segments = input
        .segments
        .clone()
        .unwrap_or_else(|| vec![Segment::text(input.content.trim().to_string())]);
    let source = protocol::AuthenticatedInputSource::Backend {
        operation_id: submission_request_id.to_string(),
    };
    (segments, source)
}

fn rollback_materialized_spawn_workdirs(
    materializer: &dyn WorkingDirectoryMaterializer,
    bindings: &BTreeMap<WorkdirAttachmentAlias, WorkingDirectoryBinding>,
    workdir_ids: &[String],
    failure_context: &WorkerExecutionResult,
) -> Result<(), WorkerExecutionSpawnResult> {
    let mut cleanup_failures = Vec::new();
    let mut uncertain_attachments = Vec::new();
    for workdir_id in workdir_ids.iter().rev() {
        if let Err(error) = materializer.cleanup_working_directory(workdir_id) {
            cleanup_failures.push(format!("{workdir_id}: {error}"));
            if let Some((alias, binding)) = bindings
                .iter()
                .find(|(_, binding)| binding.working_directory.id == *workdir_id)
            {
                uncertain_attachments.push(WorkingDirectoryAttachmentStatus {
                    alias: alias.clone(),
                    working_directory: binding.status(),
                });
            }
        }
    }
    if cleanup_failures.is_empty() {
        return Ok(());
    }
    Err(WorkerExecutionSpawnResult::ReconciliationRequired {
        result: {
            let mut result = failure_context.clone();
            result.push_secondary_failure(
                protocol::startup_failure::StartupSecondaryFailure::Cleanup {
                    failure: protocol::startup_failure::StartupCleanupFailure::Workdir,
                },
            );
            result
        },
        worker_state: None,
        workdir_attachments: uncertain_attachments,
    })
}

#[cfg(test)]
fn next_internal_command(
    state: &RwLock<protocol::WorkerStateSnapshot>,
) -> Result<WorkerCommandEnvelope, String> {
    let snapshot = state
        .read()
        .map_err(|_| "worker state lock is poisoned".to_string())?
        .clone();
    Ok(next_internal_command_for_snapshot(&snapshot))
}

fn next_internal_command_for_snapshot(
    snapshot: &protocol::WorkerStateSnapshot,
) -> WorkerCommandEnvelope {
    let floor = snapshot.last_command_id.saturating_add(1);
    let command_id = NEXT_INTERNAL_COMMAND_ID
        .fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
            Some(current.max(floor).saturating_add(1))
        })
        .unwrap_or(floor)
        .max(floor);
    WorkerCommandEnvelope::new(command_id)
}
use session_store::{
    CombinedStore, Store, WorkerAggregateStore, WorkerMetadataStore, WorkerSessionStore,
};
#[cfg(test)]
use session_store::{FsStore, FsWorkerStore};
use tokio::runtime::Runtime;
#[cfg(feature = "ws-server")]
use tokio::sync::broadcast;
use workdir::{
    LocalWorkdirSession, Workdir, WorkdirAttachmentAlias, WorkdirSessionCapabilities,
    WorkdirSessionHandle, WorkdirSessionRouter,
};

use crate::attached_workdir::WorkspaceAttachmentOpener;
use worker::Worker;
use worker::feature::contracts::{
    WorkerObservationError, WorkerObservationProvider, WorkerObservationSubject,
    WorkerObservationSubjectRef, WorkerSessionCapture,
};
#[cfg(feature = "ws-server")]
use worker::ipc::protocol_session::{WorkerProtocolSessionStreams, live_log_entry_event};
use worker::{
    PromptCatalogSource, SegmentLogSink, WorkerBootstrap, WorkerBootstrapError,
    WorkerBootstrapLayout, WorkerError, WorkerFilesystemAuthority, WorkerHandle, WorkerSharedState,
    WorkerWorkspaceContext, WorkspaceClient, WorkspaceId,
};

#[cfg(feature = "ws-server")]
fn subscribe_worker_protocol_session(handle: &WorkerHandle) -> WorkerProtocolSessionStreams {
    // Child state changes and their live events share this publication gate.
    // Acquire it before subscribing, and retain it through the parent snapshot
    // capture, so a pre-snapshot child event cannot replay after newer state.
    let _publish_guard = handle.protocol_snapshot_publish_guard();
    worker::ipc::protocol_session::subscribe_worker_protocol_session(handle)
}

mod startup_failure;

const DEFAULT_BACKEND_ID: &str = "worker-crate";
const RUNTIME_TASK_TIMEOUT: Duration = Duration::from_secs(10);
const SPAWN_RESTORE_TASK_TIMEOUT: Duration = Duration::from_secs(60);
const USER_INPUT_TASK_TIMEOUT: Duration = Duration::from_secs(10);
#[cfg(feature = "http-server")]
const WORKSPACE_CONFIG_HTTP_TIMEOUT: Duration = Duration::from_secs(8);
#[cfg(feature = "http-server")]
const MAX_WORKSPACE_CONFIG_RESPONSE_BYTES: usize = 72 * 1024 * 1024;
#[cfg(not(feature = "http-server"))]
const WORKSPACE_HTTP_TRANSPORT_UNAVAILABLE: &str =
    "Workspace API HTTP transport is unavailable: worker-runtime requires the http-server feature";
// Leave adapter cancellation margin after the durable submission deadline.
const USER_INPUT_COMMIT_TIMEOUT: Duration = Duration::from_secs(9);

/// Captured from the actual prepared Worker, not from Host/model fields. The
/// SharedScope remains live so subsequent delegation narrowing/deny rules apply.
#[derive(Clone)]
pub enum RuntimeWorkdirSourcePolicy {
    Local {
        scope: manifest::SharedScope,
        cwds: BTreeMap<String, String>,
    },
    /// Only top-level Host-created Workspace routers have this source authority.
    /// Internal delegated routers retain supplied narrower handles, not an opener.
    Workspace { runtime_id: String },
}

impl RuntimeWorkdirSourcePolicy {
    fn capture(
        scope: manifest::SharedScope,
        attachments: &BTreeMap<WorkdirAttachmentAlias, WorkingDirectoryBinding>,
        claims: &[crate::catalog::WorkingDirectoryAttachmentClaim],
    ) -> Result<Self, String> {
        let mut cwds = BTreeMap::new();
        for binding in attachments.values() {
            let cwd = binding
                .cwd()
                .strip_prefix(binding.root())
                .map_err(|_| "Worker cwd is outside its Workdir")?
                .to_str()
                .ok_or("Worker cwd is not UTF-8")?;
            cwds.insert(binding.working_directory.id.clone(), cwd.to_string());
        }
        for claim in claims {
            cwds.entry(claim.working_directory_id.clone())
                .or_insert_with(|| claim.relative_cwd.clone().unwrap_or_default());
        }
        Ok(Self::Local { scope, cwds })
    }
}

pub struct RuntimeWorkerController {
    pub handle: WorkerHandle,
    pub shutdown: Arc<tokio::sync::Mutex<Option<worker::ShutdownReceiver>>>,
    pub controller_task: tokio::task::JoinHandle<()>,
    pub workspace_client: Arc<dyn WorkspaceClient>,
    pub restore_streams: Option<worker::ipc::protocol_session::WorkerProtocolSessionStreams>,
    pub workdir_source_policy: Option<RuntimeWorkdirSourcePolicy>,
}

/// An unpublished restore resource owner. No protocol endpoint is available
/// until activation succeeds; discard settles the actual candidate resources
/// directly, without sending Shutdown to an ordinary Controller.
#[async_trait]
pub trait RuntimeRestoreCandidate: Send {
    fn initial_state(&self) -> protocol::WorkerStateSnapshot;

    fn has_durable_effects(&self) -> bool {
        false
    }

    fn can_retry_publication(&self) -> bool {
        false
    }

    async fn activate(&mut self) -> Result<RuntimeWorkerController, RuntimeRestoreFailure>;

    async fn discard(&mut self) -> Result<(), RuntimeRestoreCleanupFailure>;
}

/// Failure facts supplied by the resource owner, never inferred from error text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeRestoreStage {
    Preflight,
    Metadata,
    Reconstruction,
    Recovery,
    Binding,
    Feature,
    ActivationEffects,
    Controller,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeRestoreResources {
    None,
    WorkerStartup,
    Unproven,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RuntimeRestoreCleanupFailure {
    #[error("restore resource ownership unavailable")]
    Ownership,
    #[error("restore Workdir close failed")]
    Workdir,
    #[error("restore run artifact cleanup failed")]
    Artifacts,
    #[error("restore allocation release unconfirmed")]
    Allocation,
    #[error("restore Feature task settlement unconfirmed")]
    Feature,
    #[error("factory cannot confirm restore cleanup")]
    Unsupported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RuntimeRestoreCleanup {
    NotNeeded,
    Required,
    Confirmed,
    Failed(RuntimeRestoreCleanupFailure),
}

/// Diagnostics are fixed owner-selected causes, not arbitrary provider messages,
/// paths, configuration, or credentials. Cleanup cannot overwrite the first cause.
/// The original in-process source is privately shared across clones; it is neither
/// formatted into diagnostics nor included in the wire/storage projection.
#[derive(Clone)]
pub struct RuntimeRestoreFailure {
    pub stage: RuntimeRestoreStage,
    pub resources: RuntimeRestoreResources,
    cause: &'static str,
    cleanup: RuntimeRestoreCleanup,
    io_kind: Option<std::io::ErrorKind>,
    cleanup_failure: Option<RuntimeRestoreCleanupFailure>,
    durable_effects_possible: bool,
    primary: protocol::startup_failure::StartupFailureAttachment,
    secondary: Vec<protocol::startup_failure::StartupSecondaryFailure>,
    legacy_diagnostic: Option<String>,
    metadata_save: Option<protocol::startup_failure::StartupPersistenceOutcome>,
    source: Option<Arc<dyn std::error::Error + Send + Sync>>,
}

impl RuntimeRestoreFailure {
    fn fallback_primary(
        stage: RuntimeRestoreStage,
    ) -> protocol::startup_failure::StartupFailureAttachment {
        worker::startup_failure::runtime_startup_attachment(
            protocol::startup_failure::RuntimeStartupCause {
                stage: stage.into(),
                reason: protocol::startup_failure::RuntimeStartupReason::StartupFailed,
            },
        )
        .expect("fixed Runtime startup projection fits the error-contract budget")
    }

    pub fn with_startup_failure(
        mut self,
        primary: protocol::startup_failure::StartupFailureAttachment,
    ) -> Self {
        self.primary = primary;
        self
    }

    pub fn startup_failure(&self) -> &protocol::startup_failure::StartupFailureAttachment {
        &self.primary
    }

    pub fn io_kind(&self) -> Option<std::io::ErrorKind> {
        self.io_kind
    }

    fn from_worker(stage: RuntimeRestoreStage, error: WorkerError) -> Self {
        let mut failure = Self::from_worker_ref(stage, &error);
        failure.source = Some(Arc::new(error));
        failure
    }

    fn from_worker_ref(stage: RuntimeRestoreStage, error: &WorkerError) -> Self {
        let mut failure = Self::started(stage, restore_worker_cause(error));
        failure.primary = error
            .startup_failure_at(stage.into())
            .expect("fixed Worker startup projection fits the error-contract budget");
        failure.secondary = error.startup_secondary_failures().to_vec();
        failure.metadata_save = error.startup_metadata_save();
        failure
    }

    pub fn execution_result(&self, operation: WorkerExecutionOperation) -> WorkerExecutionResult {
        use protocol::startup_failure::*;
        let mut result = WorkerExecutionResult::errored(operation, self.to_string())
            .with_startup_failure(self.primary.clone());
        result.secondary_failures = self.secondary.clone();
        result.startup_failure_persistence = self.metadata_save;
        result.startup_io_kind = self.io_kind.map(Into::into);
        // Retain the first cleanup failure even if a later retry completed cleanup.
        if let Some(failure) = self.cleanup_failure {
            result.push_secondary_failure(StartupSecondaryFailure::Cleanup {
                failure: failure.into(),
            });
        }
        result.startup_resources = Some(StartupResourceFacts {
            resources: match self.resources {
                RuntimeRestoreResources::None => StartupResources::None,
                RuntimeRestoreResources::WorkerStartup => StartupResources::WorkerStartup,
                RuntimeRestoreResources::Unproven => StartupResources::Unproven,
            },
            cleanup: match self.cleanup {
                RuntimeRestoreCleanup::NotNeeded => StartupCleanup::NotNeeded,
                RuntimeRestoreCleanup::Required => StartupCleanup::Required,
                RuntimeRestoreCleanup::Confirmed => StartupCleanup::Confirmed,
                RuntimeRestoreCleanup::Failed(failure) => StartupCleanup::Failed(failure.into()),
            },
            durable_effects_possible: self.durable_effects_possible,
        });
        result
    }

    pub fn refused(stage: RuntimeRestoreStage, cause: &'static str) -> Self {
        Self {
            stage,
            resources: RuntimeRestoreResources::None,
            cause,
            cleanup: RuntimeRestoreCleanup::NotNeeded,
            io_kind: None,
            cleanup_failure: None,
            durable_effects_possible: false,
            primary: Self::fallback_primary(stage),
            secondary: Vec::new(),
            legacy_diagnostic: None,
            metadata_save: None,
            source: None,
        }
    }

    pub fn unproven(stage: RuntimeRestoreStage, cause: &'static str) -> Self {
        Self {
            stage,
            resources: RuntimeRestoreResources::Unproven,
            cause,
            cleanup: RuntimeRestoreCleanup::Required,
            io_kind: None,
            cleanup_failure: None,
            durable_effects_possible: false,
            primary: Self::fallback_primary(stage),
            secondary: Vec::new(),
            legacy_diagnostic: None,
            metadata_save: None,
            source: None,
        }
    }

    fn started(stage: RuntimeRestoreStage, cause: &'static str) -> Self {
        Self {
            stage,
            resources: RuntimeRestoreResources::WorkerStartup,
            cause,
            cleanup: RuntimeRestoreCleanup::Required,
            io_kind: None,
            cleanup_failure: None,
            durable_effects_possible: false,
            primary: Self::fallback_primary(stage),
            secondary: Vec::new(),
            legacy_diagnostic: None,
            metadata_save: None,
            source: None,
        }
    }

    fn needs_cleanup(&self) -> bool {
        matches!(
            self.cleanup,
            RuntimeRestoreCleanup::Required | RuntimeRestoreCleanup::Failed(_)
        )
    }
}

impl std::fmt::Debug for RuntimeRestoreFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RuntimeRestoreFailure")
            .field("stage", &self.stage)
            .field("resources", &self.resources)
            .field("cause", &self.cause)
            .field("cleanup", &self.cleanup)
            .field("io_kind", &self.io_kind)
            .field("cleanup_failure", &self.cleanup_failure)
            .finish_non_exhaustive()
    }
}

impl std::error::Error for RuntimeRestoreFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source.as_deref().map(|source| source as _)
    }
}

impl std::fmt::Display for RuntimeRestoreFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "restore {:?}: {}; io={:?}; resources={:?}; cleanup={:?}; prior_cleanup={:?}",
            self.stage,
            self.cause,
            self.io_kind,
            self.resources,
            self.cleanup,
            self.cleanup_failure
        )
    }
}

fn restore_worker_cause(error: &WorkerError) -> &'static str {
    match error {
        WorkerError::ConstructionCleanup { source, .. }
        | WorkerError::StartupFailure { source, .. }
        | WorkerError::RestoreActivationEffects { source } => restore_worker_cause(source),
        WorkerError::SegmentEmpty { .. } => "saved segment empty",
        WorkerError::SegmentSystemPromptMissing { .. } => "saved segment system prompt missing",
        WorkerError::WorkerMetadataPending { .. } => "saved Worker metadata pending",
        WorkerError::WorkerMetadataMissing { .. } => "saved Worker metadata missing",
        WorkerError::WorkerMetadataInactive { .. } => "saved Worker metadata inactive",
        WorkerError::WorkerMetadataManifestSnapshotMissing { .. } => {
            "saved manifest snapshot missing"
        }
        WorkerError::ScopeLock(_) => "Worker allocation acquisition failed",
        WorkerError::Store(_) => "saved segment read failed",
        WorkerError::WorkerStore(_) => "Worker metadata read failed",
        WorkerError::Provider(_) => "saved model provider initialization failed",
        WorkerError::SessionRegistration { source } => {
            use protocol::session_failure::SessionRegistrationReason;
            match source.session_registration_cause().reason {
                SessionRegistrationReason::PermissionDenied => {
                    "restored Session registration permission denied"
                }
                SessionRegistrationReason::AttributionMissing => {
                    "restored Session attribution missing"
                }
                SessionRegistrationReason::BindingMismatch => "restored Session binding mismatch",
                SessionRegistrationReason::Transport => {
                    "restored Session registration transport failed"
                }
                SessionRegistrationReason::OutcomeUnknown => {
                    "restored Session registration outcome unknown"
                }
                SessionRegistrationReason::InvalidResponse => {
                    "restored Session registration invalid response"
                }
            }
        }
        WorkerError::WorkspacePromptProjection { .. } => {
            "restored Workspace Prompt projection failed"
        }
        WorkerError::WorkerMetadataManifestSnapshot { .. } => "saved manifest snapshot invalid",
        WorkerError::ManifestParse(_) => "saved manifest parse failed",
        WorkerError::ManifestResolve(_) => "saved manifest resolution failed",
        WorkerError::Engine(_) => "restored engine initialization failed",
        WorkerError::Scope(_) => "restored scope validation failed",
        WorkerError::InvalidState(_) => "saved Worker state invalid",
        WorkerError::SubjektivSessionAttribution { .. } => "restored attribution failed",
        WorkerError::FeatureInstall(_) | WorkerError::FeatureLifecycle(_) => {
            "restored Feature installation failed"
        }
        _ => "saved Worker reconstruction failed",
    }
}

async fn finish_restore_failure<F: RuntimeWorkerFactory>(
    factory: &F,
    request: &WorkerExecutionRestoreRequest,
    mut failure: RuntimeRestoreFailure,
) -> RuntimeRestoreFailure {
    if failure.needs_cleanup() {
        let cleanup = factory.cleanup_failed_restore(request).await;
        failure.cleanup = match cleanup {
            Ok(()) => RuntimeRestoreCleanup::Confirmed,
            Err(error) => {
                failure.cleanup_failure.get_or_insert(error);
                RuntimeRestoreCleanup::Failed(error)
            }
        };
    }
    tracing::warn!(failure = %failure, "Worker restore failed; operation-owned cleanup evidence retained");
    failure
}

async fn prepare_restore_operation<F: RuntimeWorkerFactory + ?Sized>(
    factory: &F,
    request: WorkerExecutionRestoreRequest,
) -> Result<Box<dyn RuntimeRestoreCandidate>, RuntimeRestoreFailure> {
    let prior_effects = request.source_repair_possible;
    factory
        .preflight_restore(&request)
        .await
        .map_err(|mut failure| {
            failure.durable_effects_possible = prior_effects;
            failure
        })?;
    let repaired = factory
        .recover_restore_source(&request)
        .await
        .map_err(|mut failure| {
            failure.durable_effects_possible |= prior_effects;
            failure
        })?
        || prior_effects;
    let candidate = factory
        .prepare_restore(request)
        .await
        .map_err(|mut failure| {
            failure.durable_effects_possible |= repaired;
            failure
        })?;
    if repaired {
        Ok(Box::new(EffectRetainingRestoreCandidate { candidate }))
    } else {
        Ok(candidate)
    }
}

// Completed repair or an earlier activation may have changed canonical state.
// Keep that operation-owned evidence through reconstruction and even an
// activation failure before the replacement candidate's own mutation boundary.
struct EffectRetainingRestoreCandidate {
    candidate: Box<dyn RuntimeRestoreCandidate>,
}

#[async_trait]
impl RuntimeRestoreCandidate for EffectRetainingRestoreCandidate {
    fn initial_state(&self) -> protocol::WorkerStateSnapshot {
        self.candidate.initial_state()
    }

    fn has_durable_effects(&self) -> bool {
        true
    }

    fn can_retry_publication(&self) -> bool {
        self.candidate.can_retry_publication()
    }

    async fn activate(&mut self) -> Result<RuntimeWorkerController, RuntimeRestoreFailure> {
        self.candidate.activate().await.map_err(|mut failure| {
            failure.durable_effects_possible = true;
            failure
        })
    }

    async fn discard(&mut self) -> Result<(), RuntimeRestoreCleanupFailure> {
        self.candidate.discard().await
    }
}

/// Factory seam used by [`WorkerRuntimeExecutionBackend`] to construct a real
/// controller-backed Worker for a Runtime catalog entry.
#[async_trait]
pub trait RuntimeWorkerFactory: Send + Sync + 'static {
    fn observe_workspace_prompt_projection(
        &self,
        _projection: worker::WorkspacePromptProjection,
    ) -> Result<(), String> {
        Ok(())
    }

    async fn fetch_workspace_config(
        &self,
        _request: WorkspaceConfigFetchRequest,
    ) -> Result<WorkspaceConfigFetchResult, String> {
        Err("Runtime Worker factory does not support Workspace Config fetching".to_string())
    }

    fn retained_session_snapshot(
        &self,
        _worker_ref: &WorkerRef,
    ) -> Result<session_store::RetainedSessionSnapshot, session_store::RetainedSnapshotReadError>
    {
        Err(session_store::RetainedSnapshotReadError::RetentionMissing)
    }

    fn retained_session_history_page(
        &self,
        _worker_ref: &WorkerRef,
        _cursor: Option<&str>,
        _limit: Option<usize>,
    ) -> Result<protocol::SessionHistoryPage, session_store::RetainedHistoryReadError> {
        Err(session_store::RetainedHistoryReadError::RetentionMissing)
    }

    fn retained_session_attachment(
        &self,
        _worker_ref: &WorkerRef,
        _session_id: &str,
        _attachment_id: &str,
    ) -> Result<session_store::RetainedSessionAttachment, session_store::RetainedAttachmentReadError>
    {
        Err(session_store::RetainedAttachmentReadError::RetentionMissing)
    }

    async fn cleanup_failed_spawn(
        &self,
        _worker_ref: &WorkerRef,
    ) -> Result<(), RuntimeRestoreCleanupFailure> {
        Err(RuntimeRestoreCleanupFailure::Unsupported)
    }

    async fn spawn_controller(
        &self,
        request: WorkerExecutionSpawnRequest,
    ) -> Result<RuntimeWorkerController, RuntimeRestoreFailure>;

    async fn preflight_restore(
        &self,
        _request: &WorkerExecutionRestoreRequest,
    ) -> Result<(), RuntimeRestoreFailure> {
        Ok(())
    }

    /// Separate idempotent recovery, bound to the accepted operation and its
    /// canonical Session. A true result records that preparation's no-mutation
    /// guarantee cannot be used to describe this operation as a whole.
    async fn recover_restore_source(
        &self,
        _request: &WorkerExecutionRestoreRequest,
    ) -> Result<bool, RuntimeRestoreFailure> {
        Ok(false)
    }

    async fn prepare_restore(
        &self,
        request: WorkerExecutionRestoreRequest,
    ) -> Result<Box<dyn RuntimeRestoreCandidate>, RuntimeRestoreFailure>;

    async fn restore_controller(
        &self,
        request: WorkerExecutionRestoreRequest,
    ) -> Result<RuntimeWorkerController, RuntimeRestoreFailure> {
        let mut candidate = prepare_restore_operation(self, request).await?;
        candidate.activate().await
    }

    /// Prove cleanup of a restore future that completed without returning a
    /// controller. An error is not absence evidence; unsupported factories keep
    /// the operation-owned resource record for retry.
    async fn cleanup_failed_restore(
        &self,
        _request: &WorkerExecutionRestoreRequest,
    ) -> Result<(), RuntimeRestoreCleanupFailure> {
        Err(RuntimeRestoreCleanupFailure::Unsupported)
    }

    /// Verify/release factory-owned resources when the backend registry has no
    /// Controller. Factories retaining resources outside returned controllers
    /// must override this; it must never start a new Controller.
    async fn reconcile_stopped_worker(&self, _worker_ref: &WorkerRef) -> Result<(), String> {
        Ok(())
    }

    fn activate_restored_controller(
        &self,
        _worker_ref: &WorkerRef,
        _workspace_id: Option<&str>,
        _handle: &WorkerHandle,
    ) -> Result<(), String> {
        Ok(())
    }

    /// Retire observation of this exact Controller after confirmed cleanup.
    /// Called under the same per-Worker lock as publication and replacement.
    fn deactivate_stopped_controller(
        &self,
        _worker_ref: &WorkerRef,
        _handle: &WorkerHandle,
    ) -> Result<(), String> {
        Ok(())
    }
}

/// Production factory that resolves a normal Worker profile and spawns it under
/// `WorkerController`.
#[derive(Default)]
struct RuntimeWorkerObservationHub {
    #[cfg(test)]
    registration_gate: Mutex<Option<RestoreHubRegistrationGate>>,
    workers: Mutex<HashMap<WorkerRef, RuntimeObservedWorker>>,
}

#[cfg(test)]
struct RestoreHubRegistrationGate {
    gate: crate::execution::RestoreTestGate<WorkerHandle>,
    fail: bool,
}

#[derive(Clone)]
struct RuntimeObservedWorker {
    workspace_id: Option<String>,
    shared_state: std::sync::Weak<WorkerSharedState>,
    sink: SegmentLogSink,
}

impl RuntimeWorkerObservationHub {
    fn register(
        &self,
        worker_ref: WorkerRef,
        workspace_id: Option<String>,
        handle: &WorkerHandle,
    ) -> Result<(), String> {
        let mut workers = self
            .workers
            .lock()
            .map_err(|_| "Worker observation registry lock is poisoned".to_string())?;
        workers.insert(
            worker_ref,
            RuntimeObservedWorker {
                workspace_id,
                shared_state: Arc::downgrade(&handle.shared_state),
                sink: handle.sink.clone(),
            },
        );
        drop(workers);
        #[cfg(test)]
        {
            let gate = self.registration_gate.lock().unwrap().take();
            if let Some(gate) = gate {
                gate.gate.wait(handle.clone());
                if gate.fail {
                    return Err("injected post-insert hub registration failure".into());
                }
            }
        }
        Ok(())
    }

    fn unregister(&self, worker_ref: &WorkerRef, handle: &WorkerHandle) -> Result<(), String> {
        let mut workers = self
            .workers
            .lock()
            .map_err(|_| "Worker observation registry lock is poisoned".to_string())?;
        if workers.get(worker_ref).is_some_and(|entry| {
            entry
                .shared_state
                .ptr_eq(&Arc::downgrade(&handle.shared_state))
        }) {
            workers.remove(worker_ref);
        }
        Ok(())
    }

    fn get(
        &self,
        worker_ref: &WorkerRef,
    ) -> Option<(Option<String>, Arc<WorkerSharedState>, SegmentLogSink)> {
        let mut workers = self.workers.lock().ok()?;
        let entry = workers.get(worker_ref)?.clone();
        let Some(shared_state) = entry.shared_state.upgrade() else {
            workers.remove(worker_ref);
            return None;
        };
        Some((entry.workspace_id, shared_state, entry.sink))
    }
}

struct RuntimeGrantedWorkerObservationProvider {
    runtime_id: String,
    workspace_id: String,
    grants: std::collections::HashSet<crate::identity::RuntimeWorkerRef>,
    hub: Arc<RuntimeWorkerObservationHub>,
}

#[async_trait]
impl WorkerObservationProvider for RuntimeGrantedWorkerObservationProvider {
    async fn list_worker_sessions(
        &self,
    ) -> Result<Vec<WorkerObservationSubject>, WorkerObservationError> {
        let mut subjects = Vec::new();
        for grant in &self.grants {
            if grant.runtime_id != self.runtime_id {
                continue;
            }
            let Ok(worker_ref) = WorkerRef::try_from(grant) else {
                continue;
            };
            let Some((workspace_id, state, _)) = self.hub.get(&worker_ref) else {
                continue;
            };
            if workspace_id.as_deref() != Some(self.workspace_id.as_str()) {
                continue;
            }
            subjects.push(WorkerObservationSubject {
                subject: WorkerObservationSubjectRef::RuntimeWorker {
                    runtime_id: grant.runtime_id.clone(),
                    worker_id: grant.worker_id.clone(),
                },
                display_name: grant.worker_id.clone(),
                relation: "granted_peer".to_string(),
                status: format!("{:?}", state.catalog_status()).to_lowercase(),
            });
        }
        subjects.sort_by(|left, right| left.subject.cmp(&right.subject));
        Ok(subjects)
    }

    async fn capture_worker_session(
        &self,
        subject: &WorkerObservationSubjectRef,
    ) -> Result<WorkerSessionCapture, WorkerObservationError> {
        let WorkerObservationSubjectRef::RuntimeWorker {
            runtime_id,
            worker_id,
        } = subject
        else {
            return Err(WorkerObservationError::NotFound);
        };
        let grant = crate::identity::RuntimeWorkerRef::new(runtime_id.clone(), worker_id.clone());
        if !self.grants.contains(&grant) || runtime_id != &self.runtime_id {
            return Err(WorkerObservationError::NotFound);
        }
        let worker_ref =
            WorkerRef::try_from(&grant).map_err(|_| WorkerObservationError::NotFound)?;
        let (workspace_id, _, sink) = self
            .hub
            .get(&worker_ref)
            .ok_or(WorkerObservationError::NotFound)?;
        if workspace_id.as_deref() != Some(self.workspace_id.as_str()) {
            return Err(WorkerObservationError::NotFound);
        }
        let entries = sink.subscribe_with_snapshot().0;
        WorkerSessionCapture::from_log_entries(
            format!("runtime:{runtime_id}:worker:{worker_id}"),
            &entries,
        )
        .map_err(WorkerObservationError::Unavailable)
    }
}

#[derive(Debug, Default)]
pub(crate) struct WorkspacePromptProjectionCache {
    active: Mutex<HashMap<String, Arc<worker::WorkspacePromptCatalogResolution>>>,
    fetch_gates: Mutex<HashMap<String, Arc<Mutex<()>>>>,
}

impl WorkspacePromptProjectionCache {
    pub(crate) fn fetch_gate(&self, workspace_id: &str) -> Result<Arc<Mutex<()>>, String> {
        let mut gates = self
            .fetch_gates
            .lock()
            .map_err(|_| "Workspace Prompt projection fetch gates lock was poisoned".to_string())?;
        Ok(gates
            .entry(workspace_id.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone())
    }

    pub(crate) fn active(
        &self,
        workspace_id: &str,
    ) -> Result<Option<Arc<worker::WorkspacePromptCatalogResolution>>, String> {
        self.active
            .lock()
            .map(|active| active.get(workspace_id).cloned())
            .map_err(|_| "Workspace Prompt projection cache lock was poisoned".to_string())
    }

    pub(crate) fn observe(
        &self,
        projection: worker::WorkspacePromptProjection,
    ) -> Result<Arc<worker::WorkspacePromptCatalogResolution>, String> {
        projection.validate().map_err(|error| error.to_string())?;
        let workspace_id = projection.workspace_id.clone();
        let resolution = Arc::new(
            worker::WorkspacePromptCatalogResolution::new(projection)
                .map_err(|error| error.to_string())?,
        );
        let mut active = self
            .active
            .lock()
            .map_err(|_| "Workspace Prompt projection cache lock was poisoned".to_string())?;
        // Runtime receives authoritative projections in operation/arrival order.
        // Equal content reuses the compiled catalog; counters are not authority.
        if let Some(current) = active.get(&workspace_id)
            && current.projection == resolution.projection
        {
            return Ok(current.clone());
        }
        active.insert(workspace_id, resolution.clone());
        Ok(resolution)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SessionMaterialSourceError {
    #[error("{0}")]
    Source(String),
    #[error(transparent)]
    Material(#[from] session_store::public_material::PublicMaterialError),
}

impl From<String> for SessionMaterialSourceError {
    fn from(message: String) -> Self {
        Self::Source(message)
    }
}
impl From<&str> for SessionMaterialSourceError {
    fn from(message: &str) -> Self {
        Self::Source(message.into())
    }
}

/// An owned additional Session keeps its physical store kind. External slots
/// are Worker aggregates, not FsStore retained-session directories.
pub(crate) enum AdditionalSessionMaterialBinding {
    Retained {
        root: PathBuf,
        segment: session_store::SegmentId,
    },
    External {
        aggregate: PathBuf,
        segment: Option<session_store::SegmentId>,
    },
}

impl AdditionalSessionMaterialBinding {
    pub(crate) fn source_path(&self, session: session_store::SessionId) -> PathBuf {
        match self {
            Self::Retained { root, .. } => root.join(session.to_string()),
            Self::External { aggregate, .. } => aggregate.clone(),
        }
    }

    pub(crate) fn verify(
        &self,
        session: session_store::SessionId,
    ) -> Result<bool, session_store::StoreError> {
        match self {
            Self::Retained { root, segment } => {
                session_store::FsStore::read_retained_segment(root, session, *segment, u64::MAX)?;
                Ok(true)
            }
            Self::External { aggregate, segment } => {
                let Some(segment) = segment else {
                    return Ok(false);
                };
                let store =
                    session_store::WorkerSessionStore::open_read_only(aggregate.join("session"))?;
                if store.session_id()? != Some(session) {
                    return Ok(false);
                }
                store.read_all_read_only_bounded(session, *segment, u64::MAX)?;
                Ok(true)
            }
        }
    }

    pub(crate) fn open_reader(
        &self,
        session: session_store::SessionId,
        retention: session_store::retention::SessionRetentionStore,
    ) -> Result<
        session_store::public_material::SessionPublicMaterialReader,
        SessionMaterialSourceError,
    > {
        use session_store::public_material::{PublicMaterialLimits, SessionPublicMaterialReader};
        let reader = match self {
            Self::Retained { root, segment } => {
                SessionPublicMaterialReader::open_fs_with_retention(
                    root,
                    session,
                    *segment,
                    PublicMaterialLimits::default(),
                    retention,
                )?
            }
            Self::External { aggregate, segment } => {
                SessionPublicMaterialReader::open_worker_with_retention(
                    &aggregate.join("session"),
                    segment.ok_or("External Session active Segment missing")?,
                    PublicMaterialLimits::default(),
                    retention,
                )?
            }
        };
        if reader.session_id() != session {
            return Err("Session storage identity does not match its owned binding".into());
        }
        Ok(reader)
    }
}

#[cfg(feature = "fs-store")]
fn select_additional_session_material_binding(
    workspace: &str,
    worker: crate::identity::WorkerId,
    primary: session_store::SessionId,
    retained_root: PathBuf,
    retained: Vec<session_store::worker_sources::RetainedSessionBinding>,
    external_owner: &Path,
    external: Vec<crate::retention::ExternalSessionBinding>,
    session: session_store::SessionId,
) -> Result<Option<AdditionalSessionMaterialBinding>, SessionMaterialSourceError> {
    let mut identities = std::collections::HashSet::from([primary]);
    for binding in &retained {
        if binding.owner.workspace_id != workspace
            || binding.owner.worker_id != worker.to_string()
            || !identities.insert(binding.session_id)
        {
            return Err("Retained Session ownership or location is ambiguous".into());
        }
    }
    for binding in &external {
        if binding.session_id.is_some_and(|id| !identities.insert(id)) {
            return Err("Session maps to multiple producer locations".into());
        }
    }
    if let Some(binding) = retained
        .into_iter()
        .find(|binding| binding.session_id == session)
    {
        return Ok(Some(AdditionalSessionMaterialBinding::Retained {
            root: retained_root,
            segment: binding.active_segment_id,
        }));
    }
    Ok(external
        .into_iter()
        .find(|binding| binding.session_id == Some(session))
        .map(|binding| AdditionalSessionMaterialBinding::External {
            aggregate: binding.aggregate(external_owner),
            segment: binding.active_segment_id,
        }))
}

pub(crate) fn live_additional_session_material_binding(
    runtime_root: &Path,
    workspace: &str,
    worker: &WorkerRef,
    session: session_store::SessionId,
) -> Result<Option<AdditionalSessionMaterialBinding>, SessionMaterialSourceError> {
    let owner = session_store::worker_sources::WorkerSessionSources::new(
        runtime_root,
        session_store::worker_sources::WorkerSessionOwner {
            workspace_id: workspace.into(),
            worker_id: worker.worker_id.to_string(),
        },
    )
    .map_err(|error| error.to_string())?;
    let metadata = WorkerAggregateStore::open_read_only(
        owner.worker_root(),
        ProfileRuntimeWorkerFactory::runtime_worker_name_for_ref(worker),
    )
    .and_then(|store| store.read_read_only())
    .map_err(|error| error.to_string())?
    .ok_or("Session metadata missing")?;
    if metadata.workspace_id.as_deref() != Some(workspace) {
        return Err("Session Workspace does not match the authorized source".into());
    }
    let active = metadata.active.ok_or("Session active pointer missing")?;
    // External publishers serialize slot discovery under the parent, before
    // taking any child retention guard. Never infer a route from a Worker name.
    let _parent = crate::session_retention::runtime_session_retention(runtime_root)
        .lock_live(active.session_id)
        .map_err(|error| error.to_string())?;
    let retained = owner
        .retained_bindings()
        .map_err(|error| error.to_string())?;
    #[cfg(feature = "fs-store")]
    {
        select_additional_session_material_binding(
            workspace,
            worker.worker_id,
            active.session_id,
            owner.retained_root(),
            retained,
            &owner.worker_root(),
            crate::retention::external_session_bindings(&owner.worker_root(), workspace)
                .map_err(|error| error.to_string())?,
            session,
        )
    }
    #[cfg(not(feature = "fs-store"))]
    {
        Ok(retained
            .into_iter()
            .find(|binding| binding.session_id == session)
            .map(|binding| AdditionalSessionMaterialBinding::Retained {
                root: owner.retained_root(),
                segment: binding.active_segment_id,
            }))
    }
}

#[cfg(feature = "fs-store")]
pub(crate) fn archived_additional_session_material_binding(
    session_root: &Path,
    manifest: &crate::retention::WorkerSessionArchiveManifest,
    session: session_store::SessionId,
) -> Result<Option<AdditionalSessionMaterialBinding>, SessionMaterialSourceError> {
    select_additional_session_material_binding(
        &manifest.workspace_id,
        manifest.source_worker_id,
        manifest
            .source_session_id
            .parse()
            .map_err(|_| "Invalid archive Session identity")?,
        session_root.join("retained-sessions"),
        manifest.retained_sessions.clone(),
        session_root,
        crate::retention::archive_external_bindings(
            session_root.parent().ok_or("Archive root unavailable")?,
            manifest,
        )
        .map_err(|error| error.to_string())?,
        session,
    )
}

pub(crate) fn open_session_public_material_reader(
    aggregate: &Path,
    workspace_id: &str,
    worker_ref: &WorkerRef,
    expected_session_id: &str,
) -> Result<session_store::public_material::SessionPublicMaterialReader, SessionMaterialSourceError>
{
    use session_store::public_material::{PublicMaterialLimits, SessionPublicMaterialReader};
    let metadata = WorkerAggregateStore::open_read_only(
        aggregate,
        ProfileRuntimeWorkerFactory::runtime_worker_name_for_ref(worker_ref),
    )
    .and_then(|store| store.read_read_only())
    .map_err(|error| format!("Session metadata unavailable: {error}"))?
    .ok_or("Session metadata missing")?;
    if metadata.workspace_id.as_deref() != Some(workspace_id) {
        return Err("Session Workspace does not match the authorized source".into());
    }
    let active = metadata.active.ok_or("Session active pointer is missing")?;
    if active.session_id.to_string() != expected_session_id {
        let runtime_root = aggregate
            .parent()
            .and_then(Path::parent)
            .ok_or("Worker aggregate root is unavailable")?;
        let session = expected_session_id
            .parse()
            .map_err(|_| "Invalid Session identity")?;
        let binding = live_additional_session_material_binding(
            runtime_root,
            workspace_id,
            worker_ref,
            session,
        )?
        .ok_or("Session identity does not match an owned additional Session")?;
        return binding.open_reader(
            session,
            crate::session_retention::runtime_session_retention(runtime_root),
        );
    }
    let reader = SessionPublicMaterialReader::open_worker_with_retention(
        &aggregate.join("session"),
        active
            .segment_id
            .ok_or("Session active Segment is missing")?,
        PublicMaterialLimits::default(),
        crate::session_retention::runtime_session_retention(
            aggregate
                .parent()
                .and_then(Path::parent)
                .ok_or("Worker aggregate root is unavailable")?,
        ),
    )?;
    if reader.session_id() != active.session_id {
        return Err("Session storage identity does not match its active pointer".into());
    }
    Ok(reader)
}

type SpawnModelClientFactory =
    Arc<dyn Fn() -> Box<dyn agen::llm_client::client::LlmClient> + Send + Sync>;

#[derive(Clone)]
pub struct ProfileRuntimeWorkerFactory {
    spawn_model_client_factory: Option<SpawnModelClientFactory>,
    #[cfg(feature = "test-support")]
    test_notification_coalesce_delay: Option<Duration>,
    plugin_runtime: Option<Arc<dyn crate::plugin::PluginToolRuntime>>,
    initialization_registry: Arc<ProfileFeatureInitializationRegistry>,
    observation_hub: Arc<RuntimeWorkerObservationHub>,
    profile_base_dir: PathBuf,
    worker_aggregate_root: Option<PathBuf>,
    resource_client: Option<Arc<dyn BackendResourceClient>>,
    prompt_projection_cache: Arc<WorkspacePromptProjectionCache>,
    runtime_id: Option<String>,
    worker_mutation_identity: Option<RuntimeIdentityMaterial>,
    #[cfg(feature = "http-server")]
    workspace_request_clients: Arc<HashMap<String, RuntimeWorkspaceRequestClient>>,
    embedded_worker_mutation_dispatcher: Option<Arc<dyn EmbeddedWorkerMutationDispatcher>>,
    failed_restore_resources: Arc<Mutex<HashMap<WorkerRef, FailedRestoreResources>>>,
    failed_spawn_resources: Arc<Mutex<HashMap<WorkerRef, FailedSpawnResources>>>,
    #[cfg(test)]
    restore_faults: Arc<RestoreFaults>,
}

#[derive(Clone)]
struct FailedSpawnResources {
    run_dir: PathBuf,
    sessions: Vec<Arc<WorkdirSessionRouter>>,
    allocation: Option<worker::runtime::worker_allocation::ScopeAllocationCleanup>,
    feature_tasks: Option<worker::WorkerStartupFeatureCleanup>,
}

#[derive(Clone)]
struct FailedRestoreResources {
    operation_id: crate::execution::WorkerLifecycleOperationId,
    sessions: Vec<Arc<WorkdirSessionRouter>>,
    candidate_workdir_cleanup: Option<worker::bootstrap::RestoreCandidateWorkdirCleanup>,
    allocation: Option<worker::runtime::worker_allocation::ScopeAllocationCleanup>,
    feature_tasks: Option<worker::WorkerStartupFeatureCleanup>,
}

#[cfg(test)]
#[derive(Default)]
struct RestoreFaults {
    effects_calls: std::sync::atomic::AtomicUsize,
    fail_at: Mutex<Option<RuntimeRestoreStage>>,
    executions: std::sync::atomic::AtomicUsize,
    cleanup_fail: AtomicBool,
    publication_failure: AtomicBool,
    publication_obstructed: AtomicBool,
    publication_attempts: std::sync::atomic::AtomicUsize,
    factory_gate: Mutex<Option<Arc<tokio::sync::Notify>>>,
    factory_entered: Mutex<Option<mpsc::Sender<()>>>,
    prepared_gate: Mutex<Option<Arc<tokio::sync::Notify>>>,
    prepared_entered: Mutex<Option<mpsc::Sender<protocol::Event>>>,
    activation_effects_gate: Mutex<Option<RestoreActivationGate>>,
    activation_started_gate: Mutex<Option<RestoreActivationGate>>,
    cleanup_gate: Mutex<Option<Arc<tokio::sync::Notify>>>,
    cleanup_entered: Mutex<Option<std::sync::mpsc::Sender<()>>>,
}

// Test-only synchronization inside the real postcommit candidate, not around
// factory preparation. The receiver is moved into the operation-owned task;
// dropping the one-shot sender releases it even during test unwinding.
#[cfg(test)]
struct RestoreActivationGate {
    entered: mpsc::Sender<RestoreActivationEvidence>,
    release: tokio::sync::oneshot::Receiver<()>,
}

#[cfg(test)]
struct RestoreActivationEvidence {
    operation_id: crate::execution::WorkerLifecycleOperationId,
    candidate: usize,
    snapshot: Event,
    handle: Option<WorkerHandle>,
    allocation_retained: bool,
}

#[cfg(test)]
impl RestoreActivationGate {
    async fn wait(self, evidence: RestoreActivationEvidence) {
        let _ = self.entered.send(evidence);
        assert!(
            tokio::time::timeout(Duration::from_secs(30), self.release)
                .await
                .is_ok(),
            "test did not release the internal restore activation gate"
        );
    }
}

impl ProfileRuntimeWorkerFactory {
    fn retain_spawn_construction_failure(&self, worker_ref: &WorkerRef, error: &WorkerError) {
        match error {
            WorkerError::StartupFailure { source, .. }
            | WorkerError::RestoreActivationEffects { source } => {
                self.retain_spawn_construction_failure(worker_ref, source)
            }
            WorkerError::ConstructionCleanup {
                allocation,
                sessions,
                ..
            } => {
                if let Some(owner) = self
                    .failed_spawn_resources
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get_mut(worker_ref)
                {
                    owner.allocation = allocation.clone();
                    owner.sessions.push(sessions.clone());
                }
            }
            WorkerError::ScopeLock(error) => {
                if let Some(owner) = self
                    .failed_spawn_resources
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get_mut(worker_ref)
                {
                    owner.allocation = error.allocation_cleanup_handle();
                }
            }
            _ => {}
        }
    }

    fn retain_construction_failure(
        &self,
        request: &WorkerExecutionRestoreRequest,
        error: &WorkerError,
    ) {
        if let WorkerError::RestoreActivationEffects { source }
        | WorkerError::StartupFailure { source, .. } = error
        {
            self.retain_construction_failure(request, source);
            return;
        }
        let mut resources = self
            .failed_restore_resources
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(owner) = resources.get_mut(&request.worker_ref) else {
            return;
        };
        if owner.operation_id != request.operation_id {
            return;
        }
        match error {
            WorkerError::ConstructionCleanup {
                allocation,
                sessions,
                ..
            } => {
                owner.allocation = allocation.clone();
                owner.sessions.push(sessions.clone());
            }
            WorkerError::ScopeLock(error) => owner.allocation = error.allocation_cleanup_handle(),
            _ => {}
        }
    }

    #[cfg(test)]
    fn restore_checkpoint(&self, stage: RuntimeRestoreStage) -> Result<(), String> {
        let mut failure = self.restore_faults.fail_at.lock().unwrap();
        if *failure == Some(stage) {
            failure.take();
            Err("injected restore boundary failure".into())
        } else {
            Ok(())
        }
    }

    pub fn new(profile_base_dir: impl Into<PathBuf>) -> Self {
        let profile_base_dir = profile_base_dir.into();
        Self {
            spawn_model_client_factory: None,
            #[cfg(feature = "test-support")]
            test_notification_coalesce_delay: None,
            plugin_runtime: None,
            initialization_registry: Arc::new(feature_initializers()),
            observation_hub: Arc::new(RuntimeWorkerObservationHub::default()),
            profile_base_dir,
            worker_aggregate_root: None,
            resource_client: None,
            prompt_projection_cache: Arc::new(WorkspacePromptProjectionCache::default()),
            runtime_id: None,
            worker_mutation_identity: None,
            #[cfg(feature = "http-server")]
            workspace_request_clients: Arc::new(HashMap::new()),
            embedded_worker_mutation_dispatcher: None,
            failed_restore_resources: Arc::new(Mutex::new(HashMap::new())),
            failed_spawn_resources: Arc::new(Mutex::new(HashMap::new())),
            #[cfg(test)]
            restore_faults: Arc::new(RestoreFaults::default()),
        }
    }

    /// Supply the model boundary for spawned and restored Controllers and their
    /// Internal descendants. The process-owned supply is never persisted into a
    /// Profile and carries no Workspace authority. Without it, roots and children
    /// continue building clients from their respective model configurations.
    pub fn with_spawn_model_client_factory(
        mut self,
        factory: impl Fn() -> Box<dyn agen::llm_client::client::LlmClient> + Send + Sync + 'static,
    ) -> Self {
        self.spawn_model_client_factory = Some(Arc::new(factory));
        self
    }

    /// Configure only this fixture factory's freshly spawned Controllers.
    #[cfg(feature = "test-support")]
    pub fn with_test_spawn_notification_coalesce_delay(mut self, delay: Duration) -> Self {
        assert!(
            !delay.is_zero(),
            "fixture notifications retain a coalescing window"
        );
        self.test_notification_coalesce_delay = Some(delay);
        self
    }

    /// Trusted Feature composition; durable requests carry envelopes, not adapters.
    pub fn with_feature_initialization_registry(
        mut self,
        registry: Arc<ProfileFeatureInitializationRegistry>,
    ) -> Self {
        self.initialization_registry = registry;
        self
    }

    pub fn with_runtime_id(mut self, runtime_id: impl Into<String>) -> Self {
        self.runtime_id = Some(runtime_id.into());
        self
    }

    pub fn with_remote_worker_mutation_identity(
        mut self,
        identity: RuntimeIdentityMaterial,
    ) -> Self {
        self.runtime_id = Some(identity.identity_id.clone());
        self.worker_mutation_identity = Some(identity);
        self.embedded_worker_mutation_dispatcher = None;
        self
    }

    /// Bind process-owned Plugin composition. Profile selection without this
    /// service fails closed; no ambient or offline fallback is available.
    pub fn with_plugin_runtime(
        mut self,
        runtime: Arc<dyn crate::plugin::PluginToolRuntime>,
    ) -> Self {
        self.plugin_runtime = Some(runtime);
        self
    }

    #[cfg(feature = "http-server")]
    pub fn with_workspace_request_client(mut self, client: RuntimeWorkspaceRequestClient) -> Self {
        self.runtime_id = Some(client.runtime_id().to_string());
        Arc::make_mut(&mut self.workspace_request_clients)
            .insert(client.workspace_id().to_string(), client);
        self
    }

    pub fn with_embedded_worker_mutation_dispatcher(
        mut self,
        runtime_id: impl Into<String>,
        dispatcher: Arc<dyn EmbeddedWorkerMutationDispatcher>,
    ) -> Self {
        self.runtime_id = Some(runtime_id.into());
        self.worker_mutation_identity = None;
        self.embedded_worker_mutation_dispatcher = Some(dispatcher);
        self
    }

    pub fn with_runtime_store_dir(mut self, runtime_store_dir: impl Into<PathBuf>) -> Self {
        self.worker_aggregate_root = Some(runtime_store_dir.into().join("workers"));
        self
    }

    pub fn with_resource_client(mut self, resource_client: Arc<dyn BackendResourceClient>) -> Self {
        self.resource_client = Some(resource_client);
        self
    }

    fn worker_aggregate_dir(&self, worker_ref: &WorkerRef) -> Result<PathBuf, String> {
        self.worker_aggregate_root
            .as_ref()
            .map(|root| root.join(worker_ref.worker_id.to_string()))
            .ok_or_else(|| {
                "Runtime Worker aggregate root is not configured; global Session/metadata roots are migration-only"
                    .to_string()
            })
    }

    /// Open only the saved current Session of this Workspace's Worker. Paths and
    /// restoration state remain inside the Runtime adapter.
    pub fn session_public_material_reader(
        &self,
        workspace_id: &str,
        worker_ref: &WorkerRef,
        expected_session_id: &str,
    ) -> Result<
        session_store::public_material::SessionPublicMaterialReader,
        SessionMaterialSourceError,
    > {
        open_session_public_material_reader(
            &self.worker_aggregate_dir(worker_ref)?,
            workspace_id,
            worker_ref,
            expected_session_id,
        )
    }

    fn session_retention(&self) -> Result<session_store::retention::SessionRetentionStore, String> {
        let root = self
            .worker_aggregate_root
            .as_ref()
            .and_then(|root| root.parent())
            .ok_or("Runtime Worker aggregate root is not configured")?;
        Ok(crate::session_retention::runtime_session_retention(root))
    }

    fn worker_run_dir(&self, worker_ref: &WorkerRef) -> Result<PathBuf, String> {
        Ok(self
            .worker_aggregate_dir(worker_ref)?
            .join("runs")
            .join(uuid::Uuid::now_v7().to_string()))
    }

    fn worker_restore_run_dir(
        &self,
        worker_ref: &WorkerRef,
        operation_id: crate::execution::WorkerLifecycleOperationId,
    ) -> Result<PathBuf, String> {
        Ok(self
            .worker_aggregate_dir(worker_ref)?
            .join("runs")
            .join(format!("restore-{operation_id}")))
    }

    // Called only after the backend has excluded actual and pending executions
    // under its per-Worker operation lock. Persisted run artifacts survive a
    // process restart even when the in-memory restore resource owners do not.
    fn stopped_restore_run_dirs(&self, worker_ref: &WorkerRef) -> Result<Vec<PathBuf>, String> {
        let aggregate = self.worker_aggregate_dir(worker_ref)?;
        let root = aggregate
            .parent()
            .expect("Worker aggregate has configured parent");
        let runs = aggregate.join("runs");
        for path in [root, aggregate.as_path(), runs.as_path()] {
            match std::fs::symlink_metadata(path) {
                Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
                Ok(_) => {
                    return Err(format!(
                        "unsafe restore artifact directory: {}",
                        path.display()
                    ));
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
                Err(error) => {
                    return Err(format!(
                        "inspect restore artifact directory {}: {error}",
                        path.display()
                    ));
                }
            }
        }
        let mut candidates = Vec::new();
        for entry in std::fs::read_dir(&runs)
            .map_err(|error| format!("read restore artifact directory: {error}"))?
        {
            let entry = entry.map_err(|error| format!("read restore artifact entry: {error}"))?;
            let name = entry.file_name();
            let name = name
                .to_str()
                .ok_or_else(|| "invalid restore artifact run name".to_string())?;
            let Some(operation) = name.strip_prefix("restore-") else {
                continue;
            };
            let id = uuid::Uuid::parse_str(operation)
                .map_err(|_| format!("invalid restore artifact operation name: {name}"))?;
            if id.to_string() != operation {
                return Err(format!(
                    "noncanonical restore artifact operation name: {name}"
                ));
            }
            let path = entry.path();
            Self::validate_restore_artifact_tree(&path, true)?;
            candidates.push(path);
        }
        candidates.sort();
        Ok(candidates)
    }

    fn validate_restore_artifact_tree(path: &Path, require_directory: bool) -> Result<(), String> {
        let metadata = std::fs::symlink_metadata(path)
            .map_err(|error| format!("inspect restore artifact {}: {error}", path.display()))?;
        if metadata.file_type().is_symlink() || (require_directory && !metadata.is_dir()) {
            return Err(format!("unsafe restore artifact: {}", path.display()));
        }
        if metadata.is_dir() {
            for entry in std::fs::read_dir(path)
                .map_err(|error| format!("read restore artifact {}: {error}", path.display()))?
            {
                let entry = entry.map_err(|error| format!("read restore artifact: {error}"))?;
                Self::validate_restore_artifact_tree(&entry.path(), false)?;
            }
        }
        Ok(())
    }

    fn remove_restore_run_artifacts(run_dir: &Path) -> Result<(), String> {
        match std::fs::symlink_metadata(run_dir) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(format!("inspect restore run artifacts: {error}")),
            Ok(_) => Self::validate_restore_artifact_tree(run_dir, true)?,
        }
        std::fs::remove_dir_all(run_dir)
            .map_err(|error| format!("failed to clean restore run artifacts: {error}"))
    }

    pub(crate) fn runtime_worker_name_for_ref(worker_ref: &crate::identity::WorkerRef) -> String {
        format!("worker-runtime-{}", worker_ref.worker_id)
    }

    fn runtime_worker_name(request: &WorkerExecutionSpawnRequest) -> String {
        Self::runtime_worker_name_for_ref(&request.worker_ref)
    }

    fn runtime_profile_value(
        profile: &crate::catalog::ProfileSelector,
    ) -> std::borrow::Cow<'_, str> {
        match profile {
            crate::catalog::ProfileSelector::Named(name) => {
                std::borrow::Cow::Borrowed(name.as_str())
            }
            crate::catalog::ProfileSelector::Builtin(name) => {
                if name.starts_with("builtin:") {
                    std::borrow::Cow::Borrowed(name.as_str())
                } else {
                    std::borrow::Cow::Owned(format!("builtin:{name}"))
                }
            }
        }
    }

    fn runtime_profile_for_request(request: &CreateWorkerRequest) -> std::borrow::Cow<'_, str> {
        Self::runtime_profile_value(&request.profile)
    }

    fn runtime_profile(request: &WorkerExecutionSpawnRequest) -> std::borrow::Cow<'_, str> {
        Self::runtime_profile_for_request(&request.request)
    }

    fn reject_retired_memory_profile(request: &CreateWorkerRequest) -> Result<(), String> {
        if matches!(
            Self::runtime_profile_for_request(request).as_ref(),
            "builtin:memory-consolidation" | "memory-consolidation"
        ) {
            return Err("The retired Workspace memory-consolidation Profile cannot execute; create a replacement Worker with a supported Profile".into());
        }
        Ok(())
    }

    fn reject_retired_memory_snapshot(snapshot: &serde_json::Value) -> Result<(), String> {
        let saved = if snapshot.get("schema_version").is_some() {
            snapshot.get("manifest")
        } else {
            Some(snapshot)
        };
        if saved
            .and_then(|saved| saved.pointer("/profile/source/name"))
            .and_then(serde_json::Value::as_str)
            .is_some_and(|name| {
                matches!(
                    name,
                    "memory-consolidation" | "builtin:memory-consolidation"
                )
            })
        {
            // The immutable request selector need not describe the saved
            // resolved Profile. Reject its retired provenance independently,
            // matching Runtime storage migration's unavailable classification.
            return Err("Saved Worker has retired Workspace memory-consolidation Profile provenance that cannot execute; create a replacement Worker with a supported Profile".into());
        }
        if let Some(memory) = saved
            .and_then(|saved| saved.get("feature"))
            .and_then(|features| features.get("memory"))
        {
            // Only the owner-locked Runtime storage migration may remove an
            // explicitly disabled policy. Never repair execution authority in
            // the decoder/restore path, including for malformed legacy values.
            if memory
                .pointer("/profile/enabled")
                .and_then(serde_json::Value::as_bool)
                == Some(false)
            {
                return Err("Saved Worker contains retired feature.memory; disabled legacy snapshots require Runtime storage migration before restore".into());
            }
            return Err("Saved Worker contains retired feature.memory that cannot execute; create a replacement Worker with a supported Profile".into());
        }
        Ok(())
    }

    fn restore_fallback_manifest(
        worker_name: &str,
    ) -> Result<(manifest::WorkerManifest, PromptCatalogSource), String> {
        let mut config = manifest::WorkerManifestConfig::resolution_defaults();
        config.worker.name = Some(worker_name.to_string());
        let manifest = manifest::WorkerManifest::try_from(config)
            .map_err(|err| format!("failed to build restore fallback manifest: {err}"))?;
        Ok((manifest, PromptCatalogSource::builtins_only()))
    }
    fn manifest_for_restore_using(
        initializers: &ProfileFeatureInitializationRegistry,
        metadata: &session_store::WorkerMetadata,
        request: &CreateWorkerRequest,
    ) -> Result<(manifest::WorkerManifest, PromptCatalogSource), String> {
        Self::reject_retired_memory_profile(request)?;
        let (fallback, loader) = Self::restore_fallback_manifest(&metadata.worker_name)?;
        let manifest = match metadata.resolved_manifest_snapshot.clone() {
            Some(snapshot) => {
                Self::reject_retired_memory_snapshot(&snapshot)?;
                manifest::read_persisted_worker_manifest_snapshot(snapshot)
                    .map_err(|error| format!("failed to read saved Worker Manifest: {error}"))?
            }
            None if request.workspace_api.is_some()
                || !request.feature_initialization.is_empty() =>
            {
                return Err("Workspace Worker metadata has no saved Manifest; replacement Worker is required".to_string());
            }
            None => fallback,
        };
        // Saved policy is execution authority. Rebinding current settings here
        // would hide content and attachment mismatches.
        initializers
            .validate_manifest(&manifest, &restore_feature_initialization_context(request))?;
        Ok((manifest, loader))
    }

    fn restore_manifest(
        &self,
        metadata: &session_store::WorkerMetadata,
        request: &CreateWorkerRequest,
    ) -> Result<(manifest::WorkerManifest, PromptCatalogSource), String> {
        Self::manifest_for_restore_using(&self.initialization_registry, metadata, request)
    }

    #[cfg(any(test, feature = "test-support"))]
    fn manifest_for_restore(
        metadata: &session_store::WorkerMetadata,
        request: &CreateWorkerRequest,
    ) -> Result<(manifest::WorkerManifest, PromptCatalogSource), String> {
        Self::manifest_for_restore_using(&feature_initializers(), metadata, request)
    }

    fn observe_bundle_prompt_projection(
        &self,
        bundle: &crate::config_bundle::ConfigBundle,
        expected_workspace_id: Option<&str>,
    ) -> Result<Option<Arc<worker::WorkspacePromptCatalogResolution>>, String> {
        let Some(prompt_catalog) = bundle.prompt_catalog.clone() else {
            return Ok(None);
        };
        if let Some(expected_workspace_id) = expected_workspace_id
            && bundle.metadata.workspace_id != expected_workspace_id
        {
            return Err(format!(
                "Workspace Prompt projection scope mismatch: expected {expected_workspace_id}, got {}",
                bundle.metadata.workspace_id
            ));
        }
        let source_digest = if prompt_catalog.source_digest.is_empty() {
            bundle
                .metadata
                .provenance
                .detail
                .as_deref()
                .and_then(|detail| {
                    detail
                        .split(';')
                        .find_map(|part| part.strip_prefix("source_tree_digest="))
                })
                .unwrap_or(&prompt_catalog.catalog_digest)
                .to_string()
        } else {
            prompt_catalog.source_digest.clone()
        };
        let projection = worker::WorkspacePromptProjection::new(
            bundle.metadata.workspace_id.clone(),
            source_digest,
            prompt_catalog.catalog_digest.clone(),
            prompt_catalog,
        )
        .map_err(|error| error.to_string())?;
        self.prompt_projection_cache.observe(projection).map(Some)
    }

    async fn resolve_profile_source_archive(
        &self,
        source: &ProfileSourceArchiveSource,
        config_bundle: Option<&ConfigBundle>,
    ) -> Result<crate::profile_archive::VerifiedProfileSourceArchive, String> {
        match source {
            ProfileSourceArchiveSource::Embedded { archive } => archive
                .verify()
                .map_err(|err| format!("failed to verify embedded profile source archive: {err}")),
            ProfileSourceArchiveSource::WorkspaceConfig { archive } => {
                let bundle = config_bundle.ok_or_else(|| {
                    "Workspace Config profile source requires a resolved Config Bundle".to_string()
                })?;
                let embedded = bundle.profile_source_archive.as_ref().ok_or_else(|| {
                    "resolved Workspace Config is missing its profile source archive".to_string()
                })?;
                if &embedded.reference != archive {
                    return Err(
                        "Workspace Config profile source archive reference mismatch".to_string()
                    );
                }
                embedded.verify().map_err(|err| {
                    format!("failed to verify Workspace Config profile source archive: {err}")
                })
            }
        }
    }
}

#[derive(Debug, Clone)]
enum RuntimeWorkspaceBackendRef {
    None,
    #[cfg(feature = "http-server")]
    Http {
        workspace_id: String,
        base_url: String,
        runtime_id: String,
    },
}

impl RuntimeWorkspaceBackendRef {
    fn from_worker_request(
        request: &CreateWorkerRequest,
        runtime_id: Option<&str>,
    ) -> Result<Self, &'static str> {
        #[cfg(not(feature = "http-server"))]
        if request.workspace_api.is_some() {
            return Err(WORKSPACE_HTTP_TRANSPORT_UNAVAILABLE);
        }
        match (request.workspace_api.as_ref(), runtime_id) {
            #[cfg(feature = "http-server")]
            (Some(api), Some(runtime_id)) => Ok(Self::Http {
                workspace_id: api.workspace_id.clone(),
                base_url: api.base_url.clone(),
                runtime_id: runtime_id.to_string(),
            }),
            _ => Ok(Self::None),
        }
    }

    fn worker_context(
        &self,
        #[cfg(feature = "http-server")] worker_ref: &WorkerRef,
        #[cfg(feature = "http-server")] workspace_scope: Option<
            &crate::runtime::RuntimeWorkspaceScope,
        >,
        #[cfg(feature = "http-server")] mutation_identity: Option<&RuntimeIdentityMaterial>,
        #[cfg(feature = "http-server")] workspace_request_client: Option<
            &RuntimeWorkspaceRequestClient,
        >,
        #[cfg(feature = "http-server")] embedded_dispatcher: Option<
            &Arc<dyn EmbeddedWorkerMutationDispatcher>,
        >,
        #[cfg(feature = "http-server")] prompt_projection_cache: Option<
            Arc<WorkspacePromptProjectionCache>,
        >,
    ) -> WorkerWorkspaceContext {
        match self {
            Self::None => WorkerWorkspaceContext::no_workspace(),
            #[cfg(feature = "http-server")]
            Self::Http {
                workspace_id,
                base_url,
                runtime_id,
            } => {
                let mut client = workspace_request_client
                    .cloned()
                    .map(|request_client| {
                        RuntimeOwnedWorkspaceClient::from_request_client(
                            request_client,
                            worker_ref.worker_id.to_string(),
                        )
                    })
                    .unwrap_or_else(|| {
                        RuntimeOwnedWorkspaceClient::new(
                            workspace_id.clone(),
                            base_url.clone(),
                            runtime_id.clone(),
                            worker_ref.worker_id.to_string(),
                        )
                    });
                if let Some(cache) = prompt_projection_cache {
                    client = client.with_prompt_projection_cache(cache);
                }
                if let (Some(scope), Some(identity), Some(request_client)) =
                    (workspace_scope, mutation_identity, workspace_request_client)
                {
                    client = client.with_worker_remove(RuntimeWorkerMutationForwarder::remote(
                        identity,
                        scope.clone(),
                        worker_ref.worker_id.to_string(),
                        request_client.clone(),
                    ));
                } else if let (Some(scope), Some(dispatcher)) =
                    (workspace_scope, embedded_dispatcher)
                {
                    client = client.with_worker_remove(RuntimeWorkerMutationForwarder::embedded(
                        runtime_id,
                        scope.clone(),
                        worker_ref.worker_id.to_string(),
                        (*dispatcher).clone(),
                    ));
                }
                WorkerWorkspaceContext::with_client(
                    WorkspaceId::new(workspace_id.clone()).ok(),
                    Arc::new(client),
                )
            }
        }
    }
}

#[cfg(feature = "http-server")]
async fn fetch_workspace_config_http(
    request: &WorkspaceConfigFetchRequest,
    client: &RuntimeWorkspaceRequestClient,
) -> Result<WorkspaceConfigFetchResult, String> {
    if !client.matches_workspace(
        &request.workspace_api.workspace_id,
        &request.workspace_api.base_url,
    ) {
        return Err(format!(
            "Workspace request route does not match Workspace Config source: workspace={} base_url={}",
            request.workspace_api.workspace_id, request.workspace_api.base_url
        ));
    }
    let mut url = reqwest::Url::parse(client.base_url())
        .map_err(|error| format!("Workspace API base URL is invalid: {error}"))?;
    url.set_path(&format!(
        "/api/w/{}/runtime-config",
        request.workspace_api.workspace_id
    ));
    let profile = match &request.profile {
        crate::catalog::ProfileSelector::Builtin(value)
        | crate::catalog::ProfileSelector::Named(value) => value.clone(),
    };
    url.query_pairs_mut().append_pair("profile", &profile);
    let mut headers = reqwest::header::HeaderMap::new();
    if let Some(cached) = request.cached.as_ref() {
        headers.insert(
            reqwest::header::IF_NONE_MATCH,
            reqwest::header::HeaderValue::from_str(&workspace_config_etag(&cached.digest))
                .map_err(|error| format!("Workspace Config ETag is invalid: {error}"))?,
        );
    }
    let mut path_and_query = url.path().to_string();
    if let Some(query) = url.query() {
        path_and_query.push('?');
        path_and_query.push_str(query);
    }
    let response = client
        .execute(RuntimeWorkspaceRequest {
            method: reqwest::Method::GET,
            path_and_query,
            body: Vec::new(),
            headers,
            permission: BACKEND_RESOURCE_FETCH_PERMISSION.to_string(),
            worker_id: None,
            timeout: Some(WORKSPACE_CONFIG_HTTP_TIMEOUT),
            max_response_bytes: MAX_WORKSPACE_CONFIG_RESPONSE_BYTES,
        })
        .await
        .map_err(|error| format!("failed to fetch latest Workspace Config: {error}"))?;
    if response.status == reqwest::StatusCode::NOT_MODIFIED {
        return Ok(WorkspaceConfigFetchResult::NotModified);
    }
    if !response.status.is_success() {
        return Err(format!(
            "latest Workspace Config fetch failed with HTTP {}",
            response.status
        ));
    }
    let response_etag = response
        .headers
        .get(reqwest::header::ETAG)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
        .ok_or_else(|| "latest Workspace Config response is missing its ETag".to_string())?;
    let bundle = serde_json::from_slice::<ConfigBundle>(&response.body)
        .map_err(|error| format!("failed to decode latest Workspace Config: {error}"))?;
    let expected_etag = workspace_config_etag(&bundle.metadata.digest);
    if response_etag != expected_etag {
        return Err(format!(
            "latest Workspace Config ETag mismatch: expected {expected_etag}, got {response_etag}"
        ));
    }
    Ok(WorkspaceConfigFetchResult::Modified(bundle))
}

fn initial_workdir_session_capabilities(
    alias: &WorkdirAttachmentAlias,
    claims: &[crate::catalog::WorkingDirectoryAttachmentClaim],
) -> WorkdirSessionCapabilities {
    claims
        .iter()
        .find(|claim| &claim.alias == alias)
        .map(|claim| claim.capabilities)
        // New Runtime materialization requests have no claim and retain their
        // established full local-session behavior.
        .unwrap_or(WorkdirSessionCapabilities::ALL)
}

fn runtime_attachment_scope(
    root: &Path,
    capabilities: WorkdirSessionCapabilities,
) -> Result<manifest::SharedScope, String> {
    if capabilities == WorkdirSessionCapabilities::EMPTY {
        return Ok(manifest::SharedScope::new(manifest::Scope::empty()));
    }
    let writable = [
        workdir::WorkdirSessionCapability::Write,
        workdir::WorkdirSessionCapability::Edit,
        workdir::WorkdirSessionCapability::Command,
    ]
    .into_iter()
    .any(|capability| capabilities.supports(capability));
    let scope = manifest::Scope::from_config(&manifest::ScopeConfig {
        allow: vec![manifest::ScopeRule {
            target: root.to_path_buf(),
            permission: if writable {
                manifest::Permission::Write
            } else {
                manifest::Permission::Read
            },
            recursive: true,
            symlink_policy: manifest::SymlinkPolicy::Resolved,
        }],
        deny: Vec::new(),
    })
    .map_err(|error| format!("create Runtime-local attachment scope: {error}"))?;
    Ok(manifest::SharedScope::new(scope))
}

fn runtime_local_workdir_session(
    workdir_id: &str,
    root: &Path,
    cwd: &Path,
    scope: manifest::SharedScope,
    capabilities: WorkdirSessionCapabilities,
    command_host: Arc<workdir::CommandHost>,
    command_environment: std::collections::BTreeMap<String, String>,
    resources: Vec<Arc<dyn workdir::WorkdirSessionResource>>,
) -> WorkdirSessionHandle {
    Arc::new(
        LocalWorkdirSession::materialized_bound_with_environment(
            Workdir::new(workdir_id),
            root.to_path_buf(),
            cwd.to_path_buf(),
            scope,
            capabilities,
            command_environment,
            resources,
        )
        .with_command_host(command_host)
        .expect("new provider session is not shared"),
    )
}

// HTTP bindings retain policy and coordinates, not an active materialization lease.
// Local operations acquire that lease; command supervisors own it through cleanup.
fn runtime_operation_workdir_session(
    binding: &WorkingDirectoryBinding,
    scope: manifest::SharedScope,
    capabilities: WorkdirSessionCapabilities,
) -> WorkdirSessionHandle {
    Arc::new(
        LocalWorkdirSession::materialized_bound_with_environment(
            Workdir::new(&binding.working_directory.id),
            binding.root().to_path_buf(),
            binding.cwd().to_path_buf(),
            scope,
            capabilities,
            binding.command_environment(),
            binding.retained_session_resources(),
        )
        .with_command_host(binding.command_host())
        .expect("new provider session is not shared")
        .with_operation_resources(binding.operation_resources())
        .expect("new provider session is not shared"),
    )
}

fn runtime_local_workdir_router(
    attachments: &BTreeMap<WorkdirAttachmentAlias, WorkingDirectoryBinding>,
    capabilities: &BTreeMap<WorkdirAttachmentAlias, WorkdirSessionCapabilities>,
    authorization_client: Option<Arc<dyn WorkspaceClient>>,
    worker_scope: Option<manifest::SharedScope>,
) -> Result<Arc<WorkdirSessionRouter>, RuntimeRestoreFailure> {
    let router = WorkdirSessionRouter::new();
    let router = Arc::new(match &authorization_client {
        Some(client) => {
            router.with_attachment_opener(WorkspaceAttachmentOpener::new(client.clone()))
        }
        None => router,
    });
    for (alias, binding) in attachments {
        let capabilities = capabilities
            .get(alias)
            .copied()
            .unwrap_or(WorkdirSessionCapabilities::READ_ONLY);
        // Capabilities and Host authorization remain independent ceilings. Retain
        // the filesystem Worker's live policy, including its deny rules.
        let scope = match &worker_scope {
            Some(scope) => scope.clone(),
            None => runtime_attachment_scope(binding.root(), capabilities).map_err(|error| {
                RuntimeRestoreFailure::factory(
                    RuntimeRestoreStage::Binding,
                    protocol::startup_failure::RuntimeStartupReason::WorkdirScopeFailed,
                    error,
                )
            })?,
        };
        let source = runtime_local_workdir_session(
            &binding.working_directory.id,
            binding.root(),
            binding.cwd(),
            scope,
            capabilities,
            binding.command_host(),
            binding.command_environment(),
            binding
                .session_resources()
                .map_err(crate::working_directory::workdir_observation_error)
                .map_err(|error| {
                    RuntimeRestoreFailure::from_workdir(
                        workdir::failure::WorkdirFailureOperation::SessionOpen,
                        error,
                    )
                })?,
        );
        let source = match authorization_client.as_ref() {
            Some(client) => worker::authorized_workdir::authorized_workdir_session(
                source,
                client.clone(),
                binding.working_directory.id.clone(),
            ),
            None => source,
        };
        let cwd = binding.cwd().strip_prefix(binding.root()).map_err(|_| {
            RuntimeRestoreFailure::from_workdir(
                workdir::failure::WorkdirFailureOperation::AttachmentProjection,
                workdir::WorkdirError::InvalidArgument(
                    "Workdir cwd is outside its logical root".into(),
                ),
            )
        })?;
        let cwd = workdir::WorkdirPath::new(cwd.to_str().ok_or_else(|| {
            RuntimeRestoreFailure::from_workdir(
                workdir::failure::WorkdirFailureOperation::AttachmentProjection,
                workdir::WorkdirError::InvalidArgument("Workdir cwd is not UTF-8".into()),
            )
        })?)
        .map_err(|error| {
            RuntimeRestoreFailure::from_workdir(
                workdir::failure::WorkdirFailureOperation::AttachmentProjection,
                error.into(),
            )
        })?;
        router
            .attach_at_cwd(alias.clone(), source, cwd)
            .map_err(|error| {
                RuntimeRestoreFailure::from_workdir(
                    workdir::failure::WorkdirFailureOperation::AttachmentProjection,
                    error.into(),
                )
            })?;
    }
    Ok(router)
}

fn restored_workdir_router(
    local_attachments: &BTreeMap<WorkdirAttachmentAlias, WorkingDirectoryBinding>,
    logical_attachments: &[crate::catalog::LogicalWorkdirAttachment],
    deferred_sessions: &BTreeMap<WorkdirAttachmentAlias, WorkdirSessionHandle>,
    claims: &[crate::catalog::WorkingDirectoryAttachmentClaim],
    workspace_client: Arc<dyn WorkspaceClient>,
    worker_scope: Option<manifest::SharedScope>,
) -> Result<Arc<WorkdirSessionRouter>, RuntimeRestoreFailure> {
    workdir_router(
        local_attachments,
        logical_attachments,
        deferred_sessions,
        claims,
        workspace_client,
        worker_scope,
        LogicalWorkdirOpening::Deferred,
    )
}

#[derive(Clone, Copy)]
enum LogicalWorkdirOpening {
    Immediate,
    Deferred,
}

fn workdir_router(
    local_attachments: &BTreeMap<WorkdirAttachmentAlias, WorkingDirectoryBinding>,
    logical_attachments: &[crate::catalog::LogicalWorkdirAttachment],
    deferred_sessions: &BTreeMap<WorkdirAttachmentAlias, WorkdirSessionHandle>,
    claims: &[crate::catalog::WorkingDirectoryAttachmentClaim],
    workspace_client: Arc<dyn WorkspaceClient>,
    worker_scope: Option<manifest::SharedScope>,
    opening: LogicalWorkdirOpening,
) -> Result<Arc<WorkdirSessionRouter>, RuntimeRestoreFailure> {
    let mut local_capabilities = local_attachments
        .keys()
        .map(|alias| {
            (
                alias.clone(),
                initial_workdir_session_capabilities(alias, claims),
            )
        })
        .collect::<BTreeMap<_, _>>();
    for attachment in logical_attachments {
        if local_attachments.contains_key(&attachment.alias) {
            local_capabilities.insert(attachment.alias.clone(), attachment.capabilities);
        }
    }
    let router = runtime_local_workdir_router(
        local_attachments,
        &local_capabilities,
        Some(workspace_client.clone()),
        worker_scope,
    )?;
    let standalone = !workspace_client.is_available()
        && workspace_client.workspace_id().is_none()
        && workspace_client.kind() == "unavailable";
    for (alias, session) in deferred_sessions {
        if let Some(attachment) = logical_attachments.iter().find(|item| &item.alias == alias) {
            if session.workdir().id().as_str() != attachment.working_directory_id {
                return Err(RuntimeRestoreFailure::from_workdir(
                    workdir::failure::WorkdirFailureOperation::AttachmentProjection,
                    workdir::WorkdirError::Conflict(
                        "conflicting restored Workdir attachment".into(),
                    ),
                ));
            }
            let workspace_owned = claims.iter().any(|claim| {
                &claim.alias == alias
                    && claim.provider == crate::catalog::WorkdirAttachmentProvider::Workspace
            });
            // Local status is also persisted as logical metadata. Only an explicit standalone
            // binding may retain its deferred provider; a failed Workspace open never falls back.
            if !standalone || workspace_owned {
                continue;
            }
        }
        if local_attachments.contains_key(alias) {
            return Err(RuntimeRestoreFailure::from_workdir(
                workdir::failure::WorkdirFailureOperation::AttachmentProjection,
                workdir::WorkdirError::Conflict("duplicate restored Workdir attachment".into()),
            ));
        }
        let source = worker::authorized_workdir::authorized_workdir_session(
            session.clone(),
            workspace_client.clone(),
            session.workdir().id().to_string(),
        );
        let cwd = claims
            .iter()
            .find(|claim| &claim.alias == alias)
            .and_then(|claim| claim.relative_cwd.as_deref())
            .unwrap_or("");
        let cwd = workdir::WorkdirPath::new(cwd).map_err(|error| {
            RuntimeRestoreFailure::from_workdir(
                workdir::failure::WorkdirFailureOperation::AttachmentProjection,
                error.into(),
            )
        })?;
        router
            .attach_at_cwd(alias.clone(), source, cwd)
            .map_err(|error| {
                RuntimeRestoreFailure::from_workdir(
                    workdir::failure::WorkdirFailureOperation::AttachmentProjection,
                    error.into(),
                )
            })?;
    }
    for attachment in logical_attachments {
        if let Some(session) = router.session(&attachment.alias) {
            if session.workdir().id().as_str() != attachment.working_directory_id {
                return Err(RuntimeRestoreFailure::from_workdir(
                    workdir::failure::WorkdirFailureOperation::AttachmentProjection,
                    workdir::WorkdirError::Conflict(
                        "conflicting restored Workdir attachment".into(),
                    ),
                ));
            }
            continue;
        }
        let request = workdir::WorkdirAttachmentSessionRequest {
            alias: attachment.alias.clone(),
            working_directory_id: attachment.working_directory_id.clone(),
            expected_connection_id: None,
            capabilities: attachment.capabilities,
            environment: None,
        };
        let source = match opening {
            LogicalWorkdirOpening::Immediate => {
                router.open_attachment(request).map_err(|error| {
                    RuntimeRestoreFailure::from_workdir(
                        workdir::failure::WorkdirFailureOperation::SessionOpen,
                        error,
                    )
                })?
            }
            LogicalWorkdirOpening::Deferred => {
                WorkspaceAttachmentOpener::new(workspace_client.clone()).deferred(request)
            }
        };
        router
            .attach(attachment.alias.clone(), source)
            .map_err(|error| {
                RuntimeRestoreFailure::from_workdir(
                    workdir::failure::WorkdirFailureOperation::AttachmentProjection,
                    error.into(),
                )
            })?;
    }
    Ok(router)
}

fn workdir_spawn_rejection(message: String) -> WorkerExecutionResult {
    WorkerExecutionResult::rejected(WorkerExecutionOperation::Spawn, message).with_startup_failure(
        worker::startup_failure::runtime_startup_attachment(
            protocol::startup_failure::RuntimeStartupCause {
                stage: protocol::startup_failure::StartupStage::Binding,
                reason: protocol::startup_failure::RuntimeStartupReason::ProviderFailed,
            },
        )
        .expect("fixed Workdir binding cause fits the startup budget"),
    )
}

fn workdir_attachment_statuses(
    bindings: &BTreeMap<WorkdirAttachmentAlias, WorkingDirectoryBinding>,
) -> Vec<WorkingDirectoryAttachmentStatus> {
    bindings
        .iter()
        .map(|(alias, binding)| WorkingDirectoryAttachmentStatus {
            alias: alias.clone(),
            working_directory: binding.status(),
        })
        .collect()
}

fn deferred_restore_workdir_sessions(
    request: &WorkerExecutionRestoreRequest,
    materializer: Option<Arc<dyn WorkingDirectoryMaterializer>>,
) -> Result<BTreeMap<WorkdirAttachmentAlias, WorkdirSessionHandle>, String> {
    let mut references = BTreeMap::new();
    for previous in &request.previous_workdir_attachments {
        if references
            .insert(
                previous.alias.clone(),
                previous
                    .working_directory
                    .summary
                    .working_directory_id
                    .clone(),
            )
            .is_some()
        {
            return Err(format!(
                "duplicate persisted Workdir alias `{}`",
                previous.alias
            ));
        }
    }
    for claim in &request.request.workdir_attachments {
        if let Some(previous) = references.get(&claim.alias) {
            if previous != &claim.working_directory_id {
                return Err(format!(
                    "conflicting persisted Workdir alias `{}`",
                    claim.alias
                ));
            }
        } else {
            references.insert(claim.alias.clone(), claim.working_directory_id.clone());
        }
    }
    references
        .into_iter()
        .map(|(alias, workdir_id)| {
            let capabilities = request
                .logical_workdir_attachments
                .iter()
                .find(|attachment| attachment.alias == alias)
                .map(|attachment| attachment.capabilities)
                .unwrap_or_else(|| {
                    initial_workdir_session_capabilities(
                        &alias,
                        &request.request.workdir_attachments,
                    )
                });
            let relative_cwd = request
                .request
                .workdir_attachments
                .iter()
                .find(|claim| claim.alias == alias)
                .and_then(|claim| claim.relative_cwd.clone());
            let materializer = materializer.clone();
            let worker_scope = request.deferred_workdir_scope.clone();
            let id = workdir_id.clone();
            let session = deferred_workdir::DeferredWorkdirSession::handle(
                &workdir_id,
                capabilities,
                move || {
                    // Do not open a provider until the reconstructed Worker has
                    // bound its live policy (including an explicit no-policy case).
                    let worker_scope = worker_scope
                        .get()
                        .ok_or_else(|| "restored Worker scope is not bound".to_string())?;
                    let materializer = materializer
                        .as_ref()
                        .ok_or_else(|| "Workdir provider is not configured".to_string())?;
                    let binding = materializer
                        .bind_working_directory(&id, relative_cwd.as_deref())
                        .map_err(|error| error.to_string())?;
                    let scope = match worker_scope {
                        Some(scope) => scope.clone(),
                        None => runtime_attachment_scope(binding.root(), capabilities)?,
                    };
                    Ok(runtime_local_workdir_session(
                        &id,
                        binding.root(),
                        binding.cwd(),
                        scope,
                        capabilities,
                        binding.command_host(),
                        binding.command_environment(),
                        binding
                            .session_resources()
                            .map_err(|error| error.to_string())?,
                    ))
                },
            );
            Ok((alias, session))
        })
        .collect()
}

pub type ProfileFeatureInitializationRegistry =
    worker::feature::initialization::FeatureInitializationRegistry<
        Box<dyn agen::llm_client::LlmClient>,
        CombinedStore<WorkerSessionStore, WorkerAggregateStore>,
    >;

fn feature_initializers() -> ProfileFeatureInitializationRegistry {
    worker::feature::initialization::builtin_registry()
}

pub(crate) fn feature_initialization_context(
    request: &CreateWorkerRequest,
) -> worker::feature::initialization::InitializationContext<'_> {
    worker::feature::initialization::InitializationContext {
        data: &request.feature_initialization,
        workspace_id: request
            .workspace_api
            .as_ref()
            .map(|api| api.workspace_id.as_str()),
        memory_settings: request.memory_settings.as_ref(),
        backend_job: request.backend_job.as_ref(),
    }
}

// CreateWorkerRequest is an immutable receipt. Before Workspace Memory was
// retired, ordinary Workers also saved memory_settings. Restore must not turn
// that historical metadata into a new Subjektiv attachment or rewrite the
// receipt. Explicit Subjektiv initialization (including invalid data) retains
// the exact settings checks; normal creation uses the strict context above.
fn restore_feature_initialization_context(
    request: &CreateWorkerRequest,
) -> worker::feature::initialization::InitializationContext<'_> {
    let mut context = feature_initialization_context(request);
    if request
        .feature_initialization
        .get(subjektiv_api::worker_initialization::FEATURE_ID)
        .is_none()
    {
        context.memory_settings = None;
    }
    context
}

#[cfg(test)]
fn bind_worker_initialization(
    manifest: &mut manifest::WorkerManifest,
    request: &CreateWorkerRequest,
) -> Result<(), String> {
    feature_initializers().bind_manifest(manifest, &feature_initialization_context(request))
}

#[cfg(test)]
fn validate_worker_initialization(
    manifest: &manifest::WorkerManifest,
    request: &CreateWorkerRequest,
) -> Result<(), String> {
    feature_initializers().validate_manifest(manifest, &feature_initialization_context(request))
}

/// Read-only validation shared with storage migration tests and the offline,
/// feature-gated fixture installer. Neither entrypoint repairs saved authority.
#[cfg(any(test, feature = "test-support"))]
pub(crate) fn validate_fixture_restore_metadata(
    metadata: &session_store::WorkerMetadata,
    request: &CreateWorkerRequest,
) -> Result<(), String> {
    ProfileRuntimeWorkerFactory::manifest_for_restore(metadata, request).map(|_| ())
}

#[async_trait]
impl RuntimeWorkerFactory for ProfileRuntimeWorkerFactory {
    async fn fetch_workspace_config(
        &self,
        request: WorkspaceConfigFetchRequest,
    ) -> Result<WorkspaceConfigFetchResult, String> {
        #[cfg(feature = "http-server")]
        {
            let client = self
                .workspace_request_clients
                .get(&request.workspace_api.workspace_id)
                .ok_or_else(|| {
                    format!(
                        "Workspace request client is unavailable for workspace {}",
                        request.workspace_api.workspace_id
                    )
                })?;
            fetch_workspace_config_http(&request, client).await
        }
        #[cfg(not(feature = "http-server"))]
        {
            let _ = request;
            Err("Workspace Config fetch is unsupported: worker-runtime requires the http-server feature".to_string())
        }
    }

    fn retained_session_snapshot(
        &self,
        worker_ref: &WorkerRef,
    ) -> Result<session_store::RetainedSessionSnapshot, session_store::RetainedSnapshotReadError>
    {
        let aggregate_dir = self
            .worker_aggregate_dir(worker_ref)
            .map_err(|_| session_store::RetainedSnapshotReadError::RetentionMissing)?;
        let worker_name = Self::runtime_worker_name_for_ref(worker_ref);
        session_store::read_retained_session_snapshot(
            &aggregate_dir,
            &worker_name,
            session_store::DEFAULT_RETAINED_SNAPSHOT_MAX_BYTES,
        )
    }

    fn retained_session_history_page(
        &self,
        worker_ref: &WorkerRef,
        cursor: Option<&str>,
        limit: Option<usize>,
    ) -> Result<protocol::SessionHistoryPage, session_store::RetainedHistoryReadError> {
        let aggregate_dir = self
            .worker_aggregate_dir(worker_ref)
            .map_err(|_| session_store::RetainedHistoryReadError::RetentionMissing)?;
        let worker_name = Self::runtime_worker_name_for_ref(worker_ref);
        session_store::read_retained_session_history_page(
            &aggregate_dir,
            &worker_name,
            cursor,
            limit,
            session_store::RetainedHistoryReadLimits::default(),
        )
    }

    fn retained_session_attachment(
        &self,
        worker_ref: &WorkerRef,
        session_id: &str,
        attachment_id: &str,
    ) -> Result<session_store::RetainedSessionAttachment, session_store::RetainedAttachmentReadError>
    {
        let aggregate_dir = self
            .worker_aggregate_dir(worker_ref)
            .map_err(|_| session_store::RetainedAttachmentReadError::RetentionMissing)?;
        let worker_name = Self::runtime_worker_name_for_ref(worker_ref);
        session_store::read_retained_session_attachment(
            &aggregate_dir,
            &worker_name,
            session_id,
            attachment_id,
            session_store::DEFAULT_RETAINED_HISTORY_MAX_SCAN_BYTES,
            10 * 1024 * 1024,
        )
    }

    fn observe_workspace_prompt_projection(
        &self,
        projection: worker::WorkspacePromptProjection,
    ) -> Result<(), String> {
        self.prompt_projection_cache.observe(projection).map(|_| ())
    }

    async fn cleanup_failed_spawn(
        &self,
        worker_ref: &WorkerRef,
    ) -> Result<(), RuntimeRestoreCleanupFailure> {
        let owner = self
            .failed_spawn_resources
            .lock()
            .map_err(|_| RuntimeRestoreCleanupFailure::Ownership)?
            .get(worker_ref)
            .cloned()
            .ok_or(RuntimeRestoreCleanupFailure::Ownership)?;
        if let Some(features) = owner.feature_tasks.as_ref() {
            features
                .shutdown()
                .await
                .map_err(|_| RuntimeRestoreCleanupFailure::Feature)?;
        }
        for sessions in &owner.sessions {
            sessions
                .close_all()
                .await
                .map_err(|_| RuntimeRestoreCleanupFailure::Workdir)?;
        }
        if let Some(allocation) = owner.allocation.as_ref() {
            allocation
                .release()
                .map_err(|_| RuntimeRestoreCleanupFailure::Allocation)?;
        }
        Self::remove_restore_run_artifacts(&owner.run_dir)
            .map_err(|_| RuntimeRestoreCleanupFailure::Artifacts)?;
        self.failed_spawn_resources
            .lock()
            .map_err(|_| RuntimeRestoreCleanupFailure::Ownership)?
            .remove(worker_ref);
        Ok(())
    }

    async fn spawn_controller(
        &self,
        request: WorkerExecutionSpawnRequest,
    ) -> Result<RuntimeWorkerController, RuntimeRestoreFailure> {
        use protocol::startup_failure::RuntimeStartupReason as Reason;
        let failed = |reason, error: String| {
            RuntimeRestoreFailure::factory(RuntimeRestoreStage::Reconstruction, reason, error)
        };
        Self::reject_retired_memory_profile(&request.request)
            .map_err(|error| failed(Reason::RetiredProfile, error))?;
        let worker_name = Self::runtime_worker_name(&request);
        let profile = Self::runtime_profile(&request);
        let logical_attachments = request.request.workspace_workdir_attachments();
        let has_local_filesystem =
            request.workdir_attachments.len() == 1 && logical_attachments.is_empty();
        let only_binding = has_local_filesystem
            .then(|| request.workdir_attachments.values().next())
            .flatten();
        let worker_root = only_binding
            .map(|binding| binding.root().to_path_buf())
            .unwrap_or_else(|| self.profile_base_dir.clone());
        let filesystem_authority = only_binding
            .map(|binding| {
                WorkerFilesystemAuthority::local(
                    binding.root().to_path_buf(),
                    binding.cwd().to_path_buf(),
                )
            })
            .unwrap_or(WorkerFilesystemAuthority::None);
        let workspace_backend_ref = RuntimeWorkspaceBackendRef::from_worker_request(
            &request.request,
            self.runtime_id.as_deref(),
        )
        .map_err(|error| failed(Reason::WorkspaceConnectionFailed, error.into()))?;
        let observation_runtime_id = self.runtime_id.clone();
        let observation_workspace_id = request
            .request
            .workspace_api
            .as_ref()
            .map(|api| api.workspace_id.clone());
        let observation_grants = request.request.worker_observation_grants.clone();
        let observation_enabled = request.request.worker_observation_enabled;
        #[cfg(feature = "http-server")]
        let workspace_request_client = request
            .request
            .workspace_api
            .as_ref()
            .and_then(|api| self.workspace_request_clients.get(&api.workspace_id));
        let workspace_context = workspace_backend_ref.worker_context(
            #[cfg(feature = "http-server")]
            &request.worker_ref,
            #[cfg(feature = "http-server")]
            request.workspace_scope.as_ref(),
            #[cfg(feature = "http-server")]
            self.worker_mutation_identity.as_ref(),
            #[cfg(feature = "http-server")]
            workspace_request_client,
            #[cfg(feature = "http-server")]
            self.embedded_worker_mutation_dispatcher.as_ref(),
            #[cfg(feature = "http-server")]
            Some(self.prompt_projection_cache.clone()),
        );
        let selector = profile.as_ref();
        let archive = self
            .resolve_profile_source_archive(
                &request.request.profile_source,
                request.config_bundle.as_ref(),
            )
            .await
            .map_err(|error| failed(Reason::ProfileSourceFailed, error))?;
        let (mut manifest, mut loader) = {
            let manifest = archive
                .resolve_profile(selector, &worker_root, &worker_name)
                .map_err(|error| failed(Reason::ManifestResolveFailed, error.to_string()))?;
            if has_local_filesystem {
                worker::profile_manifest::resolve_runtime_profile_manifest_from_manifest(
                    manifest,
                    &worker_root,
                    &worker_name,
                )
                .map_err(|error| failed(Reason::ManifestResolveFailed, error))?
            } else {
                worker::profile_manifest::resolve_runtime_profile_manifest_from_manifest_without_filesystem(
                    manifest,
                    &worker_root,
                    &worker_name,
                ).map_err(|error| failed(Reason::ManifestResolveFailed, error))?
            }
        };
        self.initialization_registry
            .bind_manifest(
                &mut manifest,
                &feature_initialization_context(&request.request),
            )
            .map_err(|error| failed(Reason::FeatureBindingFailed, error))?;
        if let Some(bundle) = request.config_bundle.as_ref()
            && let Some(resolution) = self
                .observe_bundle_prompt_projection(bundle, observation_workspace_id.as_deref())
                .map_err(|error| failed(Reason::PromptProjectionFailed, error))?
        {
            loader = loader.with_effective_catalog(resolution.projection.catalog.clone());
        }
        let flow_transition_enabled = manifest.feature.flow.enabled;

        let worker_aggregate_dir = self
            .worker_aggregate_dir(&request.worker_ref)
            .map_err(|error| failed(Reason::RuntimeLayoutFailed, error))?;
        let session_dir = worker_aggregate_dir.join("session");
        let session_store = WorkerSessionStore::new_with_retention(
            &session_dir,
            self.session_retention()
                .map_err(|error| failed(Reason::SessionStoreFailed, error))?,
        )
        .map_err(|error| failed(Reason::SessionStoreFailed, error.to_string()))?;
        let session_store = if let Some(workspace_id) = observation_workspace_id.as_ref() {
            let runtime_root = worker_aggregate_dir
                .parent()
                .and_then(|root| root.parent())
                .ok_or_else(|| {
                    failed(
                        Reason::RuntimeLayoutFailed,
                        "Runtime aggregate root unavailable".into(),
                    )
                })?;
            session_store
                .with_runtime_owner(
                    session_store::worker_sources::WorkerSessionSources::new(
                        runtime_root,
                        session_store::worker_sources::WorkerSessionOwner {
                            workspace_id: workspace_id.clone(),
                            worker_id: request.worker_ref.worker_id.to_string(),
                        },
                    )
                    .map_err(|error| failed(Reason::SessionStoreFailed, error.to_string()))?,
                )
                .map_err(|error| failed(Reason::SessionStoreFailed, error.to_string()))?
        } else {
            session_store
        };
        let worker_metadata_store =
            WorkerAggregateStore::new(&worker_aggregate_dir, worker_name.clone())
                .map_err(|error| failed(Reason::MetadataStoreFailed, error.to_string()))?;
        let store = CombinedStore::new(session_store, worker_metadata_store);

        let run_dir = self
            .worker_run_dir(&request.worker_ref)
            .map_err(|error| failed(Reason::RuntimeLayoutFailed, error))?;
        let bootstrap = WorkerBootstrap::new(
            manifest,
            store,
            loader,
            workspace_context,
            filesystem_authority,
            WorkerBootstrapLayout::RuntimeManagedRun {
                run_dir: run_dir.clone(),
            },
        );
        let bootstrap = match &self.spawn_model_client_factory {
            Some(factory) => {
                let client = factory();
                bootstrap
                    .with_internal_model_client(client.clone_boxed())
                    .with_model_client(client)
            }
            None => bootstrap,
        };
        {
            let mut resources = self
                .failed_spawn_resources
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if resources.contains_key(&request.worker_ref) {
                return Err(RuntimeRestoreFailure::unproven(
                    RuntimeRestoreStage::Reconstruction,
                    "fresh startup resources already retained",
                ));
            }
            resources.insert(
                request.worker_ref.clone(),
                FailedSpawnResources {
                    run_dir: run_dir.clone(),
                    sessions: Vec::new(),
                    allocation: None,
                    feature_tasks: None,
                },
            );
        }
        let mut prepared = bootstrap.prepare().await.map_err(|error| {
            if let WorkerBootstrapError::Worker(source) = &error {
                self.retain_spawn_construction_failure(&request.worker_ref, source);
            }
            RuntimeRestoreFailure::from_bootstrap(RuntimeRestoreStage::Reconstruction, error)
        })?;
        #[cfg(feature = "test-support")]
        if let Some(delay) = self.test_notification_coalesce_delay {
            prepared = prepared.with_test_notification_coalesce_delay(delay);
        }
        let worker = prepared.worker_mut();
        if worker.manifest().feature.sub_worker.enabled {
            let storage = session_store::external_storage::FeatureExternalStorage::open(
                worker_aggregate_dir.join("external/builtin.sub-worker"),
            )
            .map_err(|error| failed(Reason::FeatureStorageFailed, error.to_string()))?
            .with_parent_retention(
                self.session_retention()
                    .map_err(|error| failed(Reason::SessionStoreFailed, error))?,
                worker.session_id(),
            );
            worker.bind_feature_external_storage("builtin.sub-worker", storage);
        }
        {
            let mut resources = self
                .failed_spawn_resources
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let owner = resources
                .get_mut(&request.worker_ref)
                .expect("fresh startup owner");
            owner.allocation = worker.restore_allocation_cleanup_handle();
            owner.feature_tasks = Some(worker.retain_startup_feature_cleanup());
            owner.sessions.push(worker.workdir_sessions());
        }
        if let Some(snapshot) = &request.request.plugin_execution {
            if self.runtime_id.as_deref() != Some(snapshot.plan.execution().runtime_id.as_str()) {
                return Err(failed(
                    Reason::PluginFailed,
                    "Plugin plan Runtime identity mismatch".into(),
                ));
            }
            let runtime = self.plugin_runtime.as_ref().ok_or_else(|| {
                failed(
                    Reason::PluginFailed,
                    "Plugin runtime provider unavailable".into(),
                )
            })?;
            let tools = runtime
                .prepare(
                    &request.worker_ref,
                    snapshot,
                    &worker.session_id().to_string(),
                )
                .await
                .map_err(|error| failed(Reason::PluginFailed, error.to_string()))?;
            worker.bind_plugin_tools(tools);
        }
        if let Some(binding) = request.request.backend_job.as_ref() {
            use worker::feature::builtin::backend_job_result::{
                STORAGE_NAMESPACE, initialize_result_storage,
            };
            let storage = session_store::external_storage::FeatureExternalStorage::open(
                worker_aggregate_dir
                    .join("external")
                    .join(STORAGE_NAMESPACE),
            )
            .map_err(|_| {
                failed(
                    Reason::FeatureStorageFailed,
                    "Job result storage unavailable".into(),
                )
            })?
            .with_parent_retention(
                self.session_retention()
                    .map_err(|error| failed(Reason::SessionStoreFailed, error))?,
                worker.session_id(),
            );
            initialize_result_storage(&storage).map_err(|_| {
                failed(
                    Reason::FeatureStorageFailed,
                    "Job result initialization failed".into(),
                )
            })?;
            worker.bind_feature_external_storage(STORAGE_NAMESPACE, storage);
            worker
                .bind_backend_job(binding.clone())
                .map_err(|error| failed(Reason::BackendJobBindingFailed, error.to_string()))?;
        }
        self.initialization_registry
            .validate_manifest(
                worker.manifest(),
                &feature_initialization_context(&request.request),
            )
            .map_err(|error| failed(Reason::FeatureBindingFailed, error))?;
        startup_failure::finalize_startup_binding(
            &self.initialization_registry,
            worker,
            &request.request.feature_initialization,
        )?;
        let sessions = workdir_router(
            &request.workdir_attachments,
            &logical_attachments,
            &BTreeMap::new(),
            &request.request.workdir_attachments,
            worker.workspace_client_handle(),
            has_local_filesystem.then(|| worker.scope().clone()),
            LogicalWorkdirOpening::Immediate,
        )?;
        self.failed_spawn_resources
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_mut(&request.worker_ref)
            .expect("fresh startup owner")
            .sessions
            .push(sessions.clone());
        worker.bind_workdir_sessions(sessions);
        if let (Some(runtime_id), Some(workspace_id)) =
            (observation_runtime_id, observation_workspace_id.clone())
            && observation_enabled
            && !observation_grants.is_empty()
        {
            worker.bind_worker_observation_provider(Some(Arc::new(
                RuntimeGrantedWorkerObservationProvider {
                    runtime_id,
                    workspace_id,
                    grants: observation_grants.into_iter().take(100).collect(),
                    hub: self.observation_hub.clone(),
                },
            )));
        }
        if flow_transition_enabled {
            let report = worker
                .install_runtime_flow_transition_feature()
                .map_err(|error| failed(Reason::FlowFeatureFailed, error.to_string()))?;
            if report.reports.iter().any(|report| !report.installed) {
                return Err(failed(
                    Reason::FlowFeatureFailed,
                    "Flow transition Feature was not installed".into(),
                ));
            }
        }

        let workdir_source_policy = if has_local_filesystem {
            Some(
                RuntimeWorkdirSourcePolicy::capture(
                    worker.scope().clone(),
                    &request.workdir_attachments,
                    &request.request.workdir_attachments,
                )
                .map_err(|error| failed(Reason::WorkdirScopeFailed, error))?,
            )
        } else if request.request.workspace_api.is_some() {
            self.runtime_id
                .clone()
                .map(|runtime_id| RuntimeWorkdirSourcePolicy::Workspace { runtime_id })
        } else {
            None
        };
        let workspace_client = worker.workspace_client_handle();
        let started = prepared.start().await.map_err(|error| {
            if let WorkerBootstrapError::Worker(source) = &error {
                self.retain_spawn_construction_failure(&request.worker_ref, source);
            }
            RuntimeRestoreFailure::from_bootstrap(RuntimeRestoreStage::Controller, error)
        })?;
        self.failed_spawn_resources
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&request.worker_ref);
        let (handle, shutdown_rx, controller_task) =
            (started.handle, started.shutdown, started.controller_task);
        if let Err(error) = self.observation_hub.register(
            request.worker_ref.clone(),
            observation_workspace_id,
            &handle,
        ) {
            tracing::warn!(%error, "Worker observation registration unavailable");
        }
        Ok(RuntimeWorkerController {
            handle,
            shutdown: Arc::new(tokio::sync::Mutex::new(Some(shutdown_rx))),
            controller_task,
            workspace_client,
            restore_streams: None,
            workdir_source_policy,
        })
    }

    async fn preflight_restore(
        &self,
        request: &WorkerExecutionRestoreRequest,
    ) -> Result<(), RuntimeRestoreFailure> {
        let result: Result<(), String> = async {
            #[cfg(not(feature = "http-server"))]
            RuntimeWorkspaceBackendRef::from_worker_request(
                &request.request,
                self.runtime_id.as_deref(),
            )?;
            let worker_name = Self::runtime_worker_name_for_ref(&request.worker_ref);
            let worker_aggregate_dir = self.worker_aggregate_dir(&request.worker_ref)?;
            if !worker_aggregate_dir.is_dir() {
                return Err("Persisted Worker aggregate metadata is unavailable".to_string());
            }
            if !worker_aggregate_dir.join("session").is_dir() {
                return Err("Persisted Worker Session metadata is unavailable".to_string());
            }
            let metadata_store = WorkerAggregateStore::new(&worker_aggregate_dir, &worker_name)
                .map_err(|error| format!("failed to read Worker aggregate metadata: {error}"))?;
            let metadata = metadata_store
                .read_by_name(&worker_name)
                .map_err(|error| format!("failed to read Worker metadata: {error}"))?
                .ok_or_else(|| "Persisted Worker metadata is unavailable".to_string())?;
            let (manifest, loader) = self.restore_manifest(&metadata, &request.request)?;
            if let Some(active) = metadata.active.as_ref()
                && let Some(segment_id) = active.segment_id
            {
                // Preflight must not create lock files or migrate retained sources.
                // Actual restore reacquires the live guard before any publication.
                self.session_retention()?
                    .ensure_live(active.session_id)
                    .map_err(|error| format!("Worker Session source is unavailable: {error}"))?;
                let session_store =
                    WorkerSessionStore::open_read_only(worker_aggregate_dir.join("session"))
                        .map_err(|error| format!("failed to read Worker Session store: {error}"))?;
                if !session_store
                    .exists(active.session_id, segment_id)
                    .map_err(|error| format!("failed to inspect Worker Session segment: {error}"))?
                {
                    return Err("Persisted Worker Session segment is unavailable".to_string());
                }
                session_store
                    .read_all(active.session_id, segment_id)
                    .map_err(|error| format!("failed to read Worker Session segment: {error}"))?;
            }
            if let Some(api) = request.request.workspace_api.as_ref()
                && metadata
                    .active
                    .as_ref()
                    .is_some_and(|active| active.segment_id.is_none())
            {
                let bundle = request.config_bundle.as_ref().ok_or_else(|| {
                    "Pending Workspace Worker restore requires operation-owned launch material"
                        .to_string()
                })?;
                crate::config_bundle::validate_config_bundle(bundle)
                    .map_err(|error| format!("invalid pending Worker launch material: {error}"))?;
                if bundle.metadata.workspace_id != api.workspace_id {
                    return Err(format!(
                        "Workspace Prompt projection scope mismatch: expected {}, got {}",
                        api.workspace_id, bundle.metadata.workspace_id
                    ));
                }
                let prompt_catalog = bundle.prompt_catalog.as_ref().ok_or_else(|| {
                    "pending Workspace Worker restore requires a saved Workspace Prompt projection"
                        .to_string()
                })?;
                // Validate the exact launch catalog without publishing it into the
                // current projection cache or allocating live Worker resources.
                worker::SystemPromptTemplate::parse(
                    &manifest.engine.instruction,
                    loader.with_effective_catalog(prompt_catalog.clone()),
                )
                .map_err(|error| format!("invalid pending Worker launch Prompt: {error}"))?;
            }
            Ok(())
        }
        .await;
        result.map_err(|diagnostic| {
            let mut failure = RuntimeRestoreFailure::refused(
                RuntimeRestoreStage::Preflight,
                "restore preflight refused",
            );
            failure.legacy_diagnostic = Some(diagnostic);
            failure
        })
    }

    async fn recover_restore_source(
        &self,
        request: &WorkerExecutionRestoreRequest,
    ) -> Result<bool, RuntimeRestoreFailure> {
        #[cfg(not(feature = "http-server"))]
        RuntimeWorkspaceBackendRef::from_worker_request(
            &request.request,
            self.runtime_id.as_deref(),
        )
        .map_err(|cause| RuntimeRestoreFailure::refused(RuntimeRestoreStage::Preflight, cause))?;
        self.recover_saved_restore_source(request)
            .await
            .map_err(|mut failure| {
                failure.durable_effects_possible = true;
                failure
            })
    }

    async fn prepare_restore(
        &self,
        request: WorkerExecutionRestoreRequest,
    ) -> Result<Box<dyn RuntimeRestoreCandidate>, RuntimeRestoreFailure> {
        #[cfg(not(feature = "http-server"))]
        RuntimeWorkspaceBackendRef::from_worker_request(
            &request.request,
            self.runtime_id.as_deref(),
        )
        .map_err(|cause| RuntimeRestoreFailure::refused(RuntimeRestoreStage::Preflight, cause))?;
        self.preflight_restore(&request).await?;
        #[cfg(test)]
        self.restore_faults
            .executions
            .fetch_add(1, Ordering::SeqCst);
        let mut stage = RuntimeRestoreStage::Metadata;
        let mut preparation_failure = None;
        // Reconstruction owns read-only resources; cleanup confirmation must
        // come from that owner even when it cannot return a candidate.
        let result: Result<Box<dyn RuntimeRestoreCandidate>, &'static str> = async {
            #[cfg(test)]
            self.restore_checkpoint(stage)
                .map_err(|_| "injected restore boundary failure")?;
            let worker_name = Self::runtime_worker_name_for_ref(&request.worker_ref);
            let only_binding = (request.workdir_attachments.len() == 1)
                .then(|| request.workdir_attachments.values().next())
                .flatten();
            let filesystem_authority = only_binding
                .map(|binding| {
                    WorkerFilesystemAuthority::local(
                        binding.root().to_path_buf(),
                        binding.cwd().to_path_buf(),
                    )
                })
                .unwrap_or(WorkerFilesystemAuthority::None);
            let workspace_backend_ref = RuntimeWorkspaceBackendRef::from_worker_request(
                &request.request,
                self.runtime_id.as_deref(),
            )?;
            #[cfg(feature = "http-server")]
            let workspace_request_client = request
                .request
                .workspace_api
                .as_ref()
                .and_then(|api| self.workspace_request_clients.get(&api.workspace_id));
            let workspace_context = workspace_backend_ref.worker_context(
                #[cfg(feature = "http-server")]
                &request.worker_ref,
                #[cfg(feature = "http-server")]
                request.workspace_scope.as_ref(),
                #[cfg(feature = "http-server")]
                self.worker_mutation_identity.as_ref(),
                #[cfg(feature = "http-server")]
                workspace_request_client,
                #[cfg(feature = "http-server")]
                self.embedded_worker_mutation_dispatcher.as_ref(),
                #[cfg(feature = "http-server")]
                Some(self.prompt_projection_cache.clone()),
            );

            let worker_aggregate_dir = self
                .worker_aggregate_dir(&request.worker_ref)
                .map_err(|_| "Worker aggregate root unavailable")?;
            let session_dir = worker_aggregate_dir.join("session");
            let session_store = WorkerSessionStore::open_existing_with_retention(
                &session_dir,
                self.session_retention()
                    .map_err(|_| "Session retention unavailable")?,
            )
            .map_err(|_| "canonical Session store initialization failed")?;
            let session_store = if let Some(api) = request.request.workspace_api.as_ref() {
                let runtime_root = worker_aggregate_dir
                    .parent()
                    .and_then(|root| root.parent())
                    .ok_or("Runtime aggregate root unavailable")?;
                session_store
                    .with_runtime_owner(
                        session_store::worker_sources::WorkerSessionSources::new(
                            runtime_root,
                            session_store::worker_sources::WorkerSessionOwner {
                                workspace_id: api.workspace_id.clone(),
                                worker_id: request.worker_ref.worker_id.to_string(),
                            },
                        )
                        .map_err(|_| "Worker Session producer binding failed")?,
                    )
                    .map_err(|_| "Worker Session producer binding failed")?
            } else {
                session_store
            };
            let worker_metadata_store =
                WorkerAggregateStore::open_read_only(&worker_aggregate_dir, worker_name.clone())
                    .map_err(|_| "canonical metadata store initialization failed")?;
            let metadata = worker_metadata_store
                .read_by_name(&worker_name)
                .map_err(|_| "Worker metadata read failed")?
                .ok_or("saved Worker metadata unavailable")?;
            let (manifest, loader) = self
                .restore_manifest(&metadata, &request.request)
                .map_err(|_| "saved manifest resolution failed")?;
            let store = CombinedStore::new(session_store, worker_metadata_store);

            stage = RuntimeRestoreStage::Reconstruction;
            self.failed_restore_resources
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(
                    request.worker_ref.clone(),
                    FailedRestoreResources {
                        operation_id: request.operation_id,
                        sessions: Vec::new(),
                        candidate_workdir_cleanup: None,
                        allocation: None,
                        feature_tasks: None,
                    },
                );
            #[cfg(test)]
            self.restore_checkpoint(stage)
                .map_err(|_| "injected restore boundary failure")?;
            let bootstrap = WorkerBootstrap::new(
                manifest,
                store,
                loader,
                workspace_context,
                filesystem_authority,
                WorkerBootstrapLayout::RuntimeManagedRun {
                    run_dir: self
                        .worker_restore_run_dir(&request.worker_ref, request.operation_id)
                        .map_err(|_| "Worker restore run directory unavailable")?,
                },
            );
            let bootstrap = match &self.spawn_model_client_factory {
                Some(factory) => {
                    let client = factory();
                    bootstrap
                        .with_internal_model_client(client.clone_boxed())
                        .with_model_client(client)
                }
                None => bootstrap,
            };
            let candidate = bootstrap
                .prepare_restored_candidate(&worker_name)
                .await
                .map_err(|error| {
                    if let WorkerBootstrapError::Worker(source) = &error {
                        self.retain_construction_failure(&request, source);
                    }
                    let failure = RuntimeRestoreFailure::from_bootstrap(stage, error);
                    let cause = failure.cause;
                    preparation_failure = Some(failure);
                    cause
                })?;
            self.failed_restore_resources
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get_mut(&request.worker_ref)
                .expect("retained restore owner")
                .candidate_workdir_cleanup = Some(candidate.workdir_cleanup());
            #[cfg(test)]
            {
                let gate = self.restore_faults.factory_gate.lock().unwrap().take();
                if let Some(gate) = gate {
                    if let Some(entered) =
                        self.restore_faults.factory_entered.lock().unwrap().take()
                    {
                        let _ = entered.send(());
                    }
                    gate.notified().await;
                }
            }
            stage = RuntimeRestoreStage::Binding;
            #[cfg(test)]
            self.restore_checkpoint(stage)
                .map_err(|_| "injected restore boundary failure")?;
            self.initialization_registry
                .validate_manifest(
                    candidate.manifest(),
                    &restore_feature_initialization_context(&request.request),
                )
                .map_err(|_| "saved feature initialization mismatch")?;
            self.prepare_unpublished_restore(candidate, &request)
                .await
                .map(|candidate| Box::new(candidate) as Box<dyn RuntimeRestoreCandidate>)
                .map_err(|failure| {
                    let cause = failure.cause;
                    preparation_failure = Some(failure);
                    cause
                })
        }
        .await;
        result.map_err(|cause| {
            preparation_failure.unwrap_or_else(|| RuntimeRestoreFailure::started(stage, cause))
        })
    }

    async fn cleanup_failed_restore(
        &self,
        request: &WorkerExecutionRestoreRequest,
    ) -> Result<(), RuntimeRestoreCleanupFailure> {
        #[cfg(test)]
        {
            let gate = self.restore_faults.cleanup_gate.lock().unwrap().take();
            if let Some(gate) = gate {
                if let Some(entered) = self.restore_faults.cleanup_entered.lock().unwrap().take() {
                    let _ = entered.send(());
                }
                gate.notified().await;
            }
            if self.restore_faults.cleanup_fail.load(Ordering::SeqCst) {
                return Err(RuntimeRestoreCleanupFailure::Workdir);
            }
        }
        let retained = self
            .failed_restore_resources
            .lock()
            .map_err(|_| RuntimeRestoreCleanupFailure::Ownership)?
            .get(&request.worker_ref)
            .cloned();
        if let Some(resources) = retained.as_ref() {
            if resources.operation_id != request.operation_id {
                return Err(RuntimeRestoreCleanupFailure::Ownership);
            }
            if let Some(feature_tasks) = resources.feature_tasks.as_ref() {
                feature_tasks
                    .shutdown()
                    .await
                    .map_err(|_| RuntimeRestoreCleanupFailure::Feature)?;
            }
            if let Some(cleanup) = resources.candidate_workdir_cleanup.as_ref() {
                cleanup
                    .close()
                    .await
                    .map_err(|_| RuntimeRestoreCleanupFailure::Workdir)?;
            }
            for sessions in &resources.sessions {
                sessions
                    .close_all()
                    .await
                    .map_err(|_| RuntimeRestoreCleanupFailure::Workdir)?;
            }
        }
        // Logical attachments can route through a different Workspace session,
        // and reconstruction can fail before any router exists. Close the exact
        // raw handles retained by this operation, never a current alias lookup.
        // An unopened Deferred session closes without contacting its provider.
        for session in request.deferred_workdir_sessions.values() {
            session
                .close()
                .await
                .map_err(|_| RuntimeRestoreCleanupFailure::Workdir)?;
        }
        if let Some(allocation) = retained
            .as_ref()
            .and_then(|resources| resources.allocation.as_ref())
        {
            allocation
                .release()
                .map_err(|_| RuntimeRestoreCleanupFailure::Allocation)?;
        } else {
            // A cold restart loses the retained map as well as allocation guards.
            // Prove absence at the allocation authority even with an empty map;
            // never release a possibly different owner by Worker name.
            let path = worker::runtime::worker_allocation::default_allocation_path()
                .map_err(|_| RuntimeRestoreCleanupFailure::Allocation)?;
            let table = worker::runtime::worker_allocation::LockFileGuard::open(&path)
                .map_err(|_| RuntimeRestoreCleanupFailure::Allocation)?;
            if table
                .data()
                .find(&Self::runtime_worker_name_for_ref(&request.worker_ref))
                .is_some()
            {
                return Err(RuntimeRestoreCleanupFailure::Allocation);
            }
        }
        // Candidate discard settles private Controller resources before cleanup.
        // Remove only this operation's disposable run artifacts, never
        // Session/metadata authority.
        self.stopped_restore_run_dirs(&request.worker_ref)
            .map_err(|_| RuntimeRestoreCleanupFailure::Artifacts)?;
        let run_dir = self
            .worker_restore_run_dir(&request.worker_ref, request.operation_id)
            .map_err(|_| RuntimeRestoreCleanupFailure::Artifacts)?;
        Self::remove_restore_run_artifacts(&run_dir)
            .map_err(|_| RuntimeRestoreCleanupFailure::Artifacts)?;
        let mut resources = self
            .failed_restore_resources
            .lock()
            .map_err(|_| RuntimeRestoreCleanupFailure::Ownership)?;
        if resources
            .get(&request.worker_ref)
            .is_some_and(|owner| owner.operation_id != request.operation_id)
        {
            return Err(RuntimeRestoreCleanupFailure::Ownership);
        }
        resources.remove(&request.worker_ref);
        drop(resources);
        self.observation_hub.get(&request.worker_ref);
        Ok(())
    }

    async fn reconcile_stopped_worker(&self, worker_ref: &WorkerRef) -> Result<(), String> {
        let retained = self
            .failed_restore_resources
            .lock()
            .map_err(|_| "failed restore resources lock is poisoned".to_string())?
            .get(worker_ref)
            .cloned();
        if let Some(resources) = retained.as_ref() {
            if let Some(feature_tasks) = resources.feature_tasks.as_ref() {
                feature_tasks
                    .shutdown()
                    .await
                    .map_err(|_| "failed restore Feature cleanup".to_string())?;
            }
            if let Some(cleanup) = resources.candidate_workdir_cleanup.as_ref() {
                cleanup
                    .close()
                    .await
                    .map_err(|_| "failed candidate Workdir cleanup".to_string())?;
            }
            for sessions in &resources.sessions {
                sessions
                    .close_all()
                    .await
                    .map_err(|_| "failed restore Workdir cleanup".to_string())?;
            }
            if let Some(allocation) = resources.allocation.as_ref() {
                allocation
                    .release()
                    .map_err(|_| "failed restore allocation cleanup".to_string())?;
            }
        }
        // A restart loses the map, not the operation-owned filesystem artifacts.
        // Validate every candidate before deleting any, and retain map/journal
        // retry authority whenever validation or cleanup remains unproven.
        for run_dir in self.stopped_restore_run_dirs(worker_ref)? {
            Self::remove_restore_run_artifacts(&run_dir)?;
        }
        if retained.is_some() {
            self.failed_restore_resources
                .lock()
                .map_err(|_| "failed restore resources lock is poisoned".to_string())?
                .remove(worker_ref);
        }
        Ok(())
    }

    fn activate_restored_controller(
        &self,
        worker_ref: &WorkerRef,
        workspace_id: Option<&str>,
        handle: &WorkerHandle,
    ) -> Result<(), String> {
        self.observation_hub
            .register(worker_ref.clone(), workspace_id.map(str::to_string), handle)
    }

    fn deactivate_stopped_controller(
        &self,
        worker_ref: &WorkerRef,
        handle: &WorkerHandle,
    ) -> Result<(), String> {
        self.observation_hub.unregister(worker_ref, handle)
    }
}

type ProfileRestoreStore = CombinedStore<WorkerSessionStore, WorkerAggregateStore>;

struct ProfileRestoreCandidate {
    prepared: Option<worker::bootstrap::UnpublishedRestoredController<ProfileRestoreStore>>,
    workdir_source_policy: Option<RuntimeWorkdirSourcePolicy>,
    workspace_client: Arc<dyn WorkspaceClient>,
    factory: ProfileRuntimeWorkerFactory,
    request: WorkerExecutionRestoreRequest,
    #[cfg(test)]
    effects_boundary_failed: bool,
}

#[async_trait]
impl RuntimeRestoreCandidate for ProfileRestoreCandidate {
    fn initial_state(&self) -> protocol::WorkerStateSnapshot {
        match self
            .prepared
            .as_ref()
            .expect("same unpublished Controller")
            .snapshot()
        {
            protocol::Event::Snapshot { state, .. } => state.clone(),
            _ => unreachable!("prepared Controller full snapshot"),
        }
    }

    fn can_retry_publication(&self) -> bool {
        #[cfg(test)]
        if self.effects_boundary_failed {
            return false;
        }
        self.prepared
            .as_ref()
            .is_some_and(|prepared| prepared.can_retry_publication())
    }

    async fn activate(&mut self) -> Result<RuntimeWorkerController, RuntimeRestoreFailure> {
        #[cfg(test)]
        let candidate_identity = self as *const Self as usize;
        let prepared = self.prepared.as_mut().ok_or_else(|| {
            RuntimeRestoreFailure::unproven(
                RuntimeRestoreStage::Controller,
                "restore candidate already consumed",
            )
        })?;
        let map_error = |error: WorkerBootstrapError| {
            let (stage, cause, io_kind) = match &error {
                WorkerBootstrapError::Worker(error) => {
                    self.factory
                        .retain_construction_failure(&self.request, error);
                    (
                        RuntimeRestoreStage::Reconstruction,
                        restore_worker_cause(error),
                        None,
                    )
                }
                WorkerBootstrapError::Controller { source, .. } => (
                    RuntimeRestoreStage::Controller,
                    "restored Worker publication failed",
                    Some(source.kind()),
                ),
            };
            let mut failure = RuntimeRestoreFailure::from_bootstrap(stage, error);
            failure.cause = cause;
            failure.durable_effects_possible = true;
            failure.io_kind = io_kind;
            failure
        };
        #[cfg(test)]
        self.factory
            .restore_faults
            .effects_calls
            .fetch_add(1, Ordering::SeqCst);
        prepared.apply_effects().await.map_err(&map_error)?;
        self.factory
            .failed_restore_resources
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_mut(&self.request.worker_ref)
            .expect("retained restore owner")
            .allocation = prepared.allocation_cleanup();
        #[cfg(test)]
        {
            let gate = self
                .factory
                .restore_faults
                .activation_effects_gate
                .lock()
                .unwrap()
                .take();
            if let Some(gate) = gate {
                let allocation_retained = self.factory.failed_restore_resources.lock().unwrap()
                    [&self.request.worker_ref]
                    .allocation
                    .is_some();
                gate.wait(RestoreActivationEvidence {
                    operation_id: self.request.operation_id,
                    candidate: candidate_identity,
                    snapshot: prepared.snapshot().clone(),
                    handle: None,
                    allocation_retained,
                })
                .await;
            }
        }
        #[cfg(test)]
        if self
            .factory
            .restore_checkpoint(RuntimeRestoreStage::ActivationEffects)
            .is_err()
        {
            self.effects_boundary_failed = true;
            let mut failure = RuntimeRestoreFailure::started(
                RuntimeRestoreStage::ActivationEffects,
                "injected restore boundary failure",
            );
            failure.durable_effects_possible = true;
            return Err(failure);
        }
        let started = async {
            #[cfg(test)]
            self.factory
                .restore_faults
                .publication_attempts
                .fetch_add(1, Ordering::SeqCst);
            #[cfg(test)]
            if self
                .factory
                .restore_faults
                .publication_failure
                .swap(false, Ordering::SeqCst)
                || self
                    .factory
                    .restore_faults
                    .publication_obstructed
                    .load(Ordering::SeqCst)
            {
                return Err(WorkerBootstrapError::Controller {
                    source: std::io::Error::other("injected publication boundary failure"),
                    cleanup_failed: true,
                });
            }
            prepared.activate().await
        }
        .await
        .map_err(map_error)?;
        #[cfg(test)]
        {
            let gate = self
                .factory
                .restore_faults
                .activation_started_gate
                .lock()
                .unwrap()
                .take();
            if let Some(gate) = gate {
                let allocation_retained = self.factory.failed_restore_resources.lock().unwrap()
                    [&self.request.worker_ref]
                    .allocation
                    .is_some();
                gate.wait(RestoreActivationEvidence {
                    operation_id: self.request.operation_id,
                    candidate: candidate_identity,
                    snapshot: started.streams.snapshot_event.clone(),
                    handle: Some(started.controller.handle.clone()),
                    allocation_retained,
                })
                .await;
            }
        }
        self.prepared = None;
        self.factory
            .failed_restore_resources
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.request.worker_ref);
        Ok(RuntimeWorkerController {
            handle: started.controller.handle,
            shutdown: Arc::new(tokio::sync::Mutex::new(Some(started.controller.shutdown))),
            controller_task: started.controller.controller_task,
            workspace_client: self.workspace_client.clone(),
            restore_streams: Some(started.streams),
            workdir_source_policy: self.workdir_source_policy.clone(),
        })
    }

    async fn discard(&mut self) -> Result<(), RuntimeRestoreCleanupFailure> {
        if let Some(prepared) = self.prepared.as_mut() {
            prepared
                .discard()
                .await
                .map_err(|_| RuntimeRestoreCleanupFailure::Workdir)?;
        }
        self.prepared = None;
        self.factory.cleanup_failed_restore(&self.request).await
    }
}

impl ProfileRuntimeWorkerFactory {
    async fn prepare_unpublished_restore(
        &self,
        mut candidate: worker::bootstrap::PreparedRestoredWorker<ProfileRestoreStore>,
        request: &WorkerExecutionRestoreRequest,
    ) -> Result<ProfileRestoreCandidate, RuntimeRestoreFailure> {
        let mut stage = RuntimeRestoreStage::Binding;
        let mut io_kind = None;
        let mut primary_failure = None;
        let result: Result<ProfileRestoreCandidate, &str> = async {
            if request.request.backend_job.is_some() {
                use worker::feature::builtin::backend_job_result::STORAGE_NAMESPACE;
                let aggregate = self
                    .worker_aggregate_dir(&request.worker_ref)
                    .map_err(|_| "restore Job aggregate unavailable")?;
                let storage = session_store::external_storage::FeatureExternalStorage::open(
                    aggregate.join("external").join(STORAGE_NAMESPACE),
                )
                .map_err(|_| "restore Job result storage unavailable")?
                .with_parent_retention(
                    self.session_retention()
                        .map_err(|_| "restore retention unavailable")?,
                    candidate.session_id(),
                );
                candidate
                    .bind_feature_external_storage(STORAGE_NAMESPACE, storage)
                    .map_err(|_| "restore Worker unavailable")?;
            }
            if candidate.manifest().feature.sub_worker.enabled {
                let aggregate = self
                    .worker_aggregate_dir(&request.worker_ref)
                    .map_err(|_| "restore Feature aggregate unavailable")?;
                let storage = session_store::external_storage::FeatureExternalStorage::open(
                    aggregate.join("external/builtin.sub-worker"),
                )
                .map_err(|_| "restore Feature storage unavailable")?
                .with_parent_retention(
                    self.session_retention()
                        .map_err(|_| "restore retention unavailable")?,
                    candidate.session_id(),
                );
                candidate
                    .bind_feature_external_storage("builtin.sub-worker", storage)
                    .map_err(|_| "restore Worker unavailable")?;
            }
            let feature_tasks = candidate
                .retain_startup_feature_cleanup()
                .map_err(|_| "restore cleanup ownership unavailable")?;
            self.failed_restore_resources
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get_mut(&request.worker_ref)
                .expect("retained restore owner")
                .feature_tasks = Some(feature_tasks);
            let workspace_client = candidate
                .workspace_client_handle()
                .map_err(|_| "restore Workspace binding unavailable")?;
            let worker_scope = candidate
                .local_workdir_scope()
                .map_err(|_| "restore Worker scope unavailable")?;
            request
                .deferred_workdir_scope
                .set(worker_scope.clone())
                .map_err(|_| "restore Worker scope is already bound")?;
            let workdir_source_policy = worker_scope
                .clone()
                .filter(|_| request.logical_workdir_attachments.is_empty())
                .map(|scope| {
                    RuntimeWorkdirSourcePolicy::capture(
                        scope,
                        &request.workdir_attachments,
                        &request.request.workdir_attachments,
                    )
                })
                .transpose()
                .map_err(|_| "restore source policy unavailable")?
                .or_else(|| {
                    request
                        .request
                        .workspace_api
                        .as_ref()
                        .and_then(|_| self.runtime_id.clone())
                        .map(|runtime_id| RuntimeWorkdirSourcePolicy::Workspace { runtime_id })
                });
            let workdir_sessions = restored_workdir_router(
                &request.workdir_attachments,
                &request.logical_workdir_attachments,
                &request.deferred_workdir_sessions,
                &request.request.workdir_attachments,
                workspace_client.clone(),
                worker_scope,
            )
            .map_err(|mut failure| {
                failure.resources = RuntimeRestoreResources::WorkerStartup;
                primary_failure = Some(failure);
                "restored Workdir binding failed"
            })?;
            self.failed_restore_resources
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get_mut(&request.worker_ref)
                .expect("retained restore owner")
                .sessions
                .push(workdir_sessions.clone());
            let observation_provider = if let (Some(runtime_id), Some(api)) = (
                self.runtime_id.clone(),
                request.request.workspace_api.as_ref(),
            ) && request.request.worker_observation_enabled
                && !request.request.worker_observation_grants.is_empty()
            {
                Some(Arc::new(RuntimeGrantedWorkerObservationProvider {
                    runtime_id,
                    workspace_id: api.workspace_id.clone(),
                    grants: request
                        .request
                        .worker_observation_grants
                        .iter()
                        .take(100)
                        .cloned()
                        .collect(),
                    hub: self.observation_hub.clone(),
                }) as Arc<dyn WorkerObservationProvider>)
            } else {
                None
            };
            #[cfg(test)]
            {
                stage = RuntimeRestoreStage::Feature;
                self.restore_checkpoint(stage)
                    .map_err(|_| "injected restore boundary failure")?;
            }
            stage = RuntimeRestoreStage::Controller;
            #[cfg(test)]
            self.restore_checkpoint(stage)
                .map_err(|_| "injected restore boundary failure")?;
            let run_dir = self
                .worker_restore_run_dir(&request.worker_ref, request.operation_id)
                .map_err(|_| "restore run directory unavailable")?;
            // A process restart loses the candidate, not its exact operation's
            // disposable directory. Never infer writer absence from empty maps.
            match std::fs::symlink_metadata(&run_dir) {
                Ok(_) => {
                    self.stopped_restore_run_dirs(&request.worker_ref)
                        .map_err(|_| "restore run artifacts cannot be validated")?;
                    let path = worker::runtime::worker_allocation::default_allocation_path()
                        .map_err(|_| "restore allocation authority unavailable")?;
                    let mut table = worker::runtime::worker_allocation::LockFileGuard::open(&path)
                        .map_err(|_| "restore allocation authority unavailable")?;
                    // Activated process death leaves a durable allocation entry.
                    // Use the same stale-owner authority as normal registration;
                    // a live or uninspectable owner must still fence reclamation.
                    worker::runtime::worker_allocation::reclaim_stale(&mut table);
                    table
                        .save()
                        .map_err(|_| "restore stale allocation cleanup unconfirmed")?;
                    if table
                        .data()
                        .find(&Self::runtime_worker_name_for_ref(&request.worker_ref))
                        .is_some()
                    {
                        return Err("restore run directory still has an allocation owner");
                    }
                    Self::remove_restore_run_artifacts(&run_dir)
                        .map_err(|_| "restore run artifacts cannot be reclaimed")?;
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => return Err("restore run artifacts cannot be inspected"),
            }
            if let Some(snapshot) = &request.request.plugin_execution {
                if self.runtime_id.as_deref() != Some(snapshot.plan.execution().runtime_id.as_str())
                {
                    return Err("Plugin plan Runtime identity mismatch");
                }
                let runtime = self
                    .plugin_runtime
                    .as_ref()
                    .ok_or("Plugin runtime provider unavailable")?;
                let tools = runtime
                    .prepare(
                        &request.worker_ref,
                        snapshot,
                        &candidate.session_id().to_string(),
                    )
                    .await
                    .map_err(|_| "Plugin restore preparation refused or unavailable")?;
                candidate
                    .bind_plugin_tools(tools)
                    .map_err(|_| "restored Plugin binding failed")?;
            }
            let prepared = candidate
                .prepare_runtime_controller(
                    &run_dir,
                    worker::bootstrap::RestoredControllerBindings {
                        initialization_registry: self.initialization_registry.clone(),
                        backend_job: request.request.backend_job.clone(),
                        workdir_sessions,
                        observation_provider,
                        feature_initialization: request.request.feature_initialization.clone(),
                    },
                )
                .await
                .map_err(|error| match error {
                    WorkerBootstrapError::Worker(error) => {
                        stage = RuntimeRestoreStage::Reconstruction;
                        self.retain_construction_failure(request, &error);
                        let cause = restore_worker_cause(&error);
                        primary_failure = Some(RuntimeRestoreFailure::from_worker(stage, error));
                        cause
                    }
                    error @ WorkerBootstrapError::Controller { .. } => {
                        let failure = RuntimeRestoreFailure::from_bootstrap(
                            RuntimeRestoreStage::Controller,
                            error,
                        );
                        io_kind = failure.io_kind;
                        primary_failure = Some(failure);
                        "restored Worker preparation failed"
                    }
                })?;
            #[cfg(test)]
            {
                let gate = self.restore_faults.prepared_gate.lock().unwrap().take();
                if let Some(gate) = gate {
                    if let Some(entered) =
                        self.restore_faults.prepared_entered.lock().unwrap().take()
                    {
                        let _ = entered.send(prepared.snapshot().clone());
                    }
                    gate.notified().await;
                }
            }
            Ok(ProfileRestoreCandidate {
                prepared: Some(prepared),
                workdir_source_policy,
                workspace_client,
                factory: self.clone(),
                request: request.clone(),
                #[cfg(test)]
                effects_boundary_failed: false,
            })
        }
        .await;
        result.map_err(|cause| {
            let mut failure =
                primary_failure.unwrap_or_else(|| RuntimeRestoreFailure::started(stage, cause));
            failure.io_kind = io_kind;
            failure
        })
    }
}

#[derive(Clone)]
struct RuntimeExecutionTaskScope {
    execution_id: uuid::Uuid,
    shutdown_report: Arc<Mutex<Option<Vec<crate::execution::WorkerFeatureShutdownFailure>>>>,
    submissions: Arc<Mutex<Vec<crate::execution::WorkerSubmissionAck>>>,
    // Dispatch provenance belongs to this original Controller scope, not its
    // WorkerRef or the session receipts inherited by a replacement Controller.
    submission_attempts: Arc<Mutex<HashMap<String, [u8; 32]>>>,
    #[cfg(feature = "ws-server")]
    protocol_bridge: Arc<Mutex<Option<RuntimeProtocolBridge>>>,
    #[cfg(feature = "ws-server")]
    observation_binding: Arc<Mutex<Option<Arc<RuntimeObservationBinding>>>>,
    tasks: Arc<Mutex<Vec<Arc<RuntimeExecutionTask>>>>,
    shutdown_admission: Arc<tokio::sync::Mutex<Option<RuntimeShutdownAdmission>>>,
    // Actual unconnected Controllers whose cleanup failed, owned by this
    // execution's structured scope. No WorkerRef index or presence mirror.
    cleanup_candidates: Arc<Mutex<Vec<Arc<RuntimeWorkerExecution>>>>,
}

// The structured scope owns the original paired subscription until task admission
// succeeds. A failed spawn drops a future, not the committed Controller's streams.
#[cfg(feature = "ws-server")]
struct RuntimeProtocolBridge {
    binding: Arc<RuntimeObservationBinding>,
    streams: Arc<Mutex<Option<worker::ipc::protocol_session::WorkerProtocolSessionStreams>>>,
    snapshot_pending: bool,
}

// The destination belongs to the original execution scope, not to context clones.
// Expired destinations suspend the same paired streams and pending event. A fatal
// bridge failure remains fatal across reconnect; snapshots cannot heal log loss.
#[cfg(feature = "ws-server")]
struct RuntimeObservationBinding {
    state: Mutex<RuntimeObservationBindingState>,
    changed: tokio::sync::Notify,
    settled: std::sync::Condvar,
    #[cfg(test)]
    sync_gate: Mutex<Option<crate::execution::RestoreTestGate<()>>>,
}

#[cfg(feature = "ws-server")]
struct RuntimeObservationBindingState {
    context: crate::execution::WorkerExecutionContext,
    ready: bool,
    failure: Option<String>,
}

#[cfg(feature = "ws-server")]
impl RuntimeObservationBinding {
    fn new(context: crate::execution::WorkerExecutionContext) -> Self {
        Self {
            state: Mutex::new(RuntimeObservationBindingState {
                context,
                ready: true,
                failure: None,
            }),
            changed: tokio::sync::Notify::new(),
            settled: std::sync::Condvar::new(),
            #[cfg(test)]
            sync_gate: Mutex::default(),
        }
    }

    async fn lease(&self) -> Option<Arc<dyn Send + Sync>> {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            {
                let state = self
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if state.context.runtime_owner().is_none() {
                    return None;
                }
                if let Some(lease) = state.context.runtime_lease() {
                    return Some(lease);
                }
            }
            changed.await;
        }
    }

    fn publish(&self, event: Event) -> Result<(), String> {
        self.state
            .lock()
            .map_err(|_| "observation binding poisoned")?
            .context
            .publish_protocol_event(event)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    fn invalidate(&self, message: &str) -> Result<(), String> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| "observation binding poisoned")?;
        state.failure = Some(message.into());
        state.ready = false;
        self.settled.notify_all();
        state
            .context
            .invalidate_observation(message)
            .map_err(|e| e.to_string())
    }

    fn synchronize(
        &self,
        streams: &mut WorkerProtocolSessionStreams,
        current: &Arc<RwLock<protocol::WorkerStateSnapshot>>,
        resubscribe: &mut impl FnMut() -> WorkerProtocolSessionStreams,
        held: &mut Option<Event>,
    ) -> Result<(), String> {
        #[cfg(test)]
        if !self.state.lock().unwrap().ready {
            let gate = self.sync_gate.lock().unwrap().take();
            if let Some(gate) = gate {
                gate.wait(());
            }
        }
        let mut state = self
            .state
            .lock()
            .map_err(|_| "observation binding poisoned")?;
        if let Some(error) = &state.failure {
            return Err(error.clone());
        }
        if !state.ready {
            if streams.events.is_closed() {
                return Err("Worker protocol event stream closed".into());
            }
            let replacement = resubscribe_bridge(resubscribe)?;
            let pending = pending_bridge_log_events(streams)?;
            *streams = replacement;
            let mut publish = |event| {
                state
                    .context
                    .publish_protocol_event(event)
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            };
            publish_bridge_snapshot(streams, current, resubscribe, &mut publish)?;
            if let Some(mut event) = held.take() {
                if apply_protocol_worker_state(current, &mut event)? {
                    publish_bridge_event(event, streams, current, resubscribe, &mut publish)?;
                }
            }
            for event in pending {
                publish_bridge_event(event, streams, current, resubscribe, &mut publish)?;
            }
            state.ready = true;
            self.settled.notify_all();
        }
        Ok(())
    }
}

// The private reply is tied to the actual Controller. Keep its task across
// bounded waits; losing an observer's broadcast cursor cannot lose admission.
struct RuntimeShutdownAdmission {
    command_id: u64,
    send: Option<tokio::task::JoinHandle<Result<protocol::WorkerCommandAcknowledgement, String>>>,
    acknowledgement: Option<protocol::WorkerCommandAcknowledgement>,
    uncertainty: Option<String>,
}

impl RuntimeShutdownAdmission {
    async fn wait(&mut self, timeout: Duration) -> Result<(), String> {
        if self.acknowledgement.is_some() {
            return Ok(());
        }
        let Some(send) = self.send.as_mut() else {
            return Err(self
                .uncertainty
                .clone()
                .unwrap_or_else(|| "Shutdown admission evidence missing".into()));
        };
        let message = match tokio::time::timeout(timeout, send).await {
            Err(_) => {
                let message = format!(
                    "Shutdown command {} acknowledgement timed out; admission is unknown and waiter is retained",
                    self.command_id
                );
                self.uncertainty = Some(message.clone());
                return Err(message);
            }
            Ok(outcome) => {
                self.send.take();
                match outcome {
                    Ok(Ok(ack))
                        if ack.command_id == self.command_id
                            && ack.command == protocol::WorkerCommandKind::Shutdown =>
                    {
                        self.acknowledgement = Some(ack);
                        self.uncertainty = None;
                        return Ok(());
                    }
                    Ok(Ok(_)) => format!(
                        "Shutdown command {} acknowledgement mismatch; admission is unknown",
                        self.command_id
                    ),
                    Ok(Err(error)) => error,
                    Err(error) => {
                        format!("Shutdown send task failed: {error}; admission is unknown")
                    }
                }
            }
        };
        self.uncertainty = Some(message.clone());
        Err(message)
    }
}

struct RuntimeExecutionTask {
    name: &'static str,
    completion: tokio::sync::Mutex<RuntimeExecutionTaskCompletion>,
    abort_before_join: bool,
}

// The scope retains the actual handle while awaiting it and retains its abnormal
// completion after it has been consumed. Neither cancellation of a cleanup
// future nor another Stop attempt can turn an unknown cleanup into an empty scope.
struct RuntimeExecutionTaskCompletion {
    task: Option<tokio::task::JoinHandle<()>>,
    failure: Option<String>,
}

impl RuntimeExecutionTaskScope {
    fn new(controller_task: tokio::task::JoinHandle<()>) -> Self {
        let scope = Self {
            execution_id: uuid::Uuid::now_v7(),
            shutdown_report: Arc::default(),
            submissions: Arc::default(),
            submission_attempts: Arc::default(),
            #[cfg(feature = "ws-server")]
            protocol_bridge: Arc::default(),
            #[cfg(feature = "ws-server")]
            observation_binding: Arc::default(),
            tasks: Arc::new(Mutex::new(Vec::new())),
            shutdown_admission: Arc::new(tokio::sync::Mutex::new(None)),
            cleanup_candidates: Arc::new(Mutex::new(Vec::new())),
        };
        scope.push("controller", controller_task, false);
        scope
    }

    fn submission_fingerprint(
        input: &[Segment],
        source: &protocol::AuthenticatedInputSource,
    ) -> Result<[u8; 32], String> {
        use sha2::Digest as _;
        let payload = serde_json::to_vec(&(input, source))
            .map_err(|_| "cannot bind original Controller submission payload".to_string())?;
        Ok(sha2::Sha256::digest(payload).into())
    }

    fn prepare_submission(
        &self,
        handle: &WorkerHandle,
        request_id: &str,
        input: &[Segment],
        source: &protocol::AuthenticatedInputSource,
    ) -> Result<[u8; 32], String> {
        let fingerprint = Self::submission_fingerprint(input, source)?;
        let mut attempts = self
            .submission_attempts
            .lock()
            .map_err(|_| "original Controller submission ownership is poisoned".to_string())?;
        // An inherited receipt can be read or replayed, but neither attributes
        // its original acceptance to this new Controller. None alone grants no
        // acceptance/replay: bind only the actual dispatch that follows, then
        // require the same handle's exact durable receipt before retaining an ack.
        if !attempts.contains_key(request_id)
            && matches!(
                handle.reconcile_submission(request_id, input, source),
                Ok(None)
            )
        {
            attempts.insert(request_id.to_string(), fingerprint);
        }
        Ok(fingerprint)
    }

    fn retain_submission_acceptance(
        &self,
        ack: &crate::execution::WorkerSubmissionAck,
        fingerprint: &[u8; 32],
    ) -> Result<(), String> {
        let attempts = self
            .submission_attempts
            .lock()
            .map_err(|_| "original Controller submission ownership is poisoned".to_string())?;
        if attempts.get(&ack.submission_request_id) != Some(fingerprint) {
            return Ok(());
        }
        let mut submissions = self
            .submissions
            .lock()
            .map_err(|_| "original Controller submission receipts are poisoned".to_string())?;
        if let Some(saved) = submissions
            .iter()
            .find(|saved| saved.submission_request_id == ack.submission_request_id)
        {
            // Acceptance identity is immutable, but a later exact receipt can
            // observe input commit or a precommit failure. Retain the original
            // acknowledgement without mistaking outcome progress for a new acceptance.
            if saved.submission_id != ack.submission_id || saved.disposition != ack.disposition {
                return Err("original Controller submission acceptance changed".into());
            }
        } else {
            // A joined scope may already have an original canonical receipt,
            // including a pending Stop after resource-cleanup failure. A later
            // read must never amend that immutable evidence.
            if self
                .shutdown_report
                .lock()
                .map_err(|_| "Controller shutdown report lock is poisoned".to_string())?
                .is_some()
            {
                return Ok(());
            }
            submissions.push(ack.clone());
        }
        Ok(())
    }

    fn has_cleanup_candidates(&self) -> Result<bool, String> {
        self.cleanup_candidates
            .lock()
            .map(|candidates| !candidates.is_empty())
            .map_err(|_| "execution cleanup candidate lock is poisoned".to_string())
    }

    async fn request_shutdown(
        &self,
        handle: &WorkerHandle,
        shutdown_requested: &AtomicBool,
        timeout: Duration,
    ) -> Result<(), String> {
        let mut retained = self.shutdown_admission.lock().await;
        if handle.protocol_is_closed() {
            // Endpoint closure alone is not cleanup proof. Drain our send task
            // too, then let the existing completion + all-task join barrier prove it.
            if let Some(pending) = retained.as_mut() {
                if let Some(send) = pending.send.as_mut() {
                    let _ = tokio::time::timeout(timeout, send).await.map_err(|_| {
                        "Shutdown send task still pending on closed endpoint".to_string()
                    })?;
                    pending.send.take();
                }
            }
            shutdown_requested.store(true, Ordering::Release);
            return Ok(());
        }
        if retained.is_none() {
            if shutdown_requested.load(Ordering::Acquire) {
                return Err("Shutdown admission evidence missing; cleanup is unproven".to_string());
            }
            // The bridge cache can lag admission of already queued commands.
            // Rejection retries use the real Controller snapshot, never that cache.
            let command = next_internal_command_for_snapshot(&handle.shared_state.snapshot());
            let worker = handle.clone();
            *retained = Some(RuntimeShutdownAdmission {
                command_id: command.command_id,
                send: Some(tokio::spawn(async move {
                    worker
                        .send_command(Method::Shutdown { command })
                        .await
                        .map_err(|error| format!("failed to send Shutdown: {error}"))
                })),
                acknowledgement: None,
                uncertainty: None,
            });
            shutdown_requested.store(true, Ordering::Release);
        }
        let pending = retained.as_mut().unwrap();
        pending.wait(timeout).await?;
        let acknowledgement = pending.acknowledgement.as_ref().unwrap();
        match acknowledgement.disposition {
            protocol::WorkerCommandDisposition::Accepted => Ok(()),
            disposition => {
                let message = format!(
                    "Shutdown command {} rejected: {disposition:?}; stop remains retryable",
                    acknowledgement.command_id
                );
                retained.take();
                shutdown_requested.store(false, Ordering::Release);
                Err(message)
            }
        }
    }

    fn push(&self, name: &'static str, task: tokio::task::JoinHandle<()>, abort_before_join: bool) {
        let mut tasks = match self.tasks.lock() {
            Ok(tasks) => tasks,
            Err(poisoned) => poisoned.into_inner(),
        };
        tasks.push(Arc::new(RuntimeExecutionTask {
            name,
            completion: tokio::sync::Mutex::new(RuntimeExecutionTaskCompletion {
                task: Some(task),
                failure: None,
            }),
            abort_before_join,
        }));
    }

    fn retain_completion_failure(&self, message: String) -> Result<(), String> {
        self.tasks
            .lock()
            .map_err(|_| "execution task registry lock is poisoned".to_string())?
            .push(Arc::new(RuntimeExecutionTask {
                name: "controller shutdown completion",
                completion: tokio::sync::Mutex::new(RuntimeExecutionTaskCompletion {
                    task: None,
                    failure: Some(message),
                }),
                abort_before_join: false,
            }));
        Ok(())
    }

    fn retain_shutdown_report(
        &self,
        report: worker::controller::ControllerShutdownReport,
    ) -> Result<(), String> {
        *self
            .shutdown_report
            .lock()
            .map_err(|_| "Controller shutdown report lock is poisoned".to_string())? = Some(
            report
                .feature_failures
                .into_iter()
                .map(|failure| crate::execution::WorkerFeatureShutdownFailure {
                    category: failure.category,
                    diagnostic: failure.diagnostic,
                })
                .collect(),
        );
        Ok(())
    }

    async fn confirm_shutdown_and_join(
        &self,
        shutdown: &Arc<tokio::sync::Mutex<Option<worker::ShutdownReceiver>>>,
    ) -> Result<(), String> {
        // Do not consume a completion receiver if its failure cannot be retained.
        drop(
            self.tasks
                .lock()
                .map_err(|_| "execution task registry lock is poisoned".to_string())?,
        );
        let mut confirmation = {
            let mut guard = shutdown.lock().await;
            if let Some(receiver) = guard.as_mut() {
                match tokio::time::timeout(Duration::from_secs(5), receiver).await {
                    Ok(Ok(report)) => {
                        self.retain_shutdown_report(report)?;
                        guard.take();
                        Ok(())
                    }
                    Ok(Err(_)) => {
                        let message =
                            "Worker shutdown completion channel closed; cleanup is unproven"
                                .to_string();
                        self.retain_completion_failure(message.clone())?;
                        guard.take();
                        Err(message)
                    }
                    Err(_) => Err(
                        "Worker shutdown confirmation timed out; stop remains retryable"
                            .to_string(),
                    ),
                }
            } else {
                Ok(())
            }
        };
        // Drain bridges/relays even after an abnormal completion, while keeping
        // the failed completion and all timed-out handles in their owning scope.
        self.join().await?;
        if confirmation.is_err() {
            // Feature/child cleanup can finish after the report wait expires but
            // during the existing task joins. Reobserve this exact receiver without
            // another wait; joined handles alone never substitute for its report.
            let mut guard = shutdown.lock().await;
            if let Some(receiver) = guard.as_mut() {
                match receiver.try_recv() {
                    Ok(report) => {
                        self.retain_shutdown_report(report)?;
                        guard.take();
                        confirmation = Ok(());
                    }
                    Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
                        let message =
                            "Worker shutdown completion channel closed; cleanup is unproven"
                                .to_string();
                        self.retain_completion_failure(message.clone())?;
                        guard.take();
                        confirmation = Err(message);
                    }
                    Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {}
                }
            }
        }
        confirmation?;
        match self
            .shutdown_report
            .lock()
            .map_err(|_| "Controller shutdown report lock is poisoned".to_string())?
            .as_ref()
        {
            Some(failures) if failures.is_empty() => Ok(()),
            Some(_) => Err(
                "Controller joined with Feature shutdown failures; cleanup is insufficient".into(),
            ),
            None => {
                Err("Controller shutdown report is missing; scope termination is unproven".into())
            }
        }
    }

    #[cfg(feature = "test-support")]
    fn report_failed_stop(
        &self,
        worker: &WorkerRef,
        operation: crate::execution::WorkerLifecycleOperationId,
    ) {
        // Capture only structural evidence, not request contents, user paths,
        // submission receipts or feature-provided error text.
        let admission = self.shutdown_admission.try_lock().ok().map(|guard| {
            guard.as_ref().map(|a| {
                (
                    a.command_id,
                    a.send.is_some(),
                    a.acknowledgement.as_ref().map(|ack| ack.disposition),
                )
            })
        });
        let feature_failures = self
            .shutdown_report
            .try_lock()
            .ok()
            .map(|report| report.as_ref().map(Vec::len));
        let outstanding = self.tasks.try_lock().ok().map(|tasks| {
            tasks
                .iter()
                .map(|task| {
                    let status = task.completion.try_lock().ok().map(|c| {
                        (
                            c.task.as_ref().map(|handle| handle.is_finished()),
                            c.failure.is_some(),
                        )
                    });
                    (task.name, status)
                })
                .collect::<Vec<_>>()
        });
        eprintln!(
            "stop-scope worker={worker:?} operation={operation} execution={} admission={admission:?} feature_failures={feature_failures:?} outstanding={outstanding:?} cleanup_candidates={:?}",
            self.execution_id,
            self.cleanup_candidates
                .try_lock()
                .ok()
                .map(|candidates| candidates.len()),
        );
    }

    fn termination(
        &self,
        worker_ref: &WorkerRef,
        operation_id: crate::execution::WorkerLifecycleOperationId,
    ) -> Option<crate::execution::WorkerExecutionTermination> {
        // Only the original receiver and actual joined task handles establish
        // this fact. Closed endpoints, empty backend maps and causes do not.
        if !self.tasks.lock().ok()?.is_empty() || self.has_cleanup_candidates().ok()? {
            return None;
        }
        let feature_failures = self.shutdown_report.lock().ok()?.clone()?;
        let shutdown_command_id = self
            .shutdown_admission
            .try_lock()
            .ok()?
            .as_ref()
            .map(|admission| admission.command_id);
        Some(crate::execution::WorkerExecutionTermination {
            scope: crate::execution::WorkerExecutionTerminationScope::Controller,
            worker_ref: worker_ref.clone(),
            stop_operation_id: operation_id,
            execution_id: self.execution_id,
            shutdown_command_id,
            submissions: self.submissions.lock().ok()?.clone(),
            feature_failures,
        })
    }

    async fn join(&self) -> Result<(), String> {
        let tasks = self
            .tasks
            .lock()
            .map_err(|_| "execution task registry lock is poisoned".to_string())?
            .clone();
        let mut first_failure = None;
        for task in tasks {
            let mut completion = task.completion.lock().await;
            if let Some(message) = completion.failure.as_ref() {
                first_failure.get_or_insert_with(|| message.clone());
                continue;
            }
            if let Some(handle) = completion.task.as_mut() {
                if task.abort_before_join {
                    handle.abort();
                }
                match tokio::time::timeout(Duration::from_secs(5), handle).await {
                    Ok(Ok(())) => {
                        completion.task.take();
                    }
                    Ok(Err(error)) if task.abort_before_join && error.is_cancelled() => {
                        completion.task.take();
                    }
                    Ok(Err(error)) => {
                        let message = format!(
                            "{} task failed while stopping Worker: {error}; cleanup is unproven",
                            task.name
                        );
                        completion.task.take();
                        completion.failure = Some(message.clone());
                        first_failure.get_or_insert(message);
                        continue;
                    }
                    Err(_) => {
                        first_failure.get_or_insert_with(|| {
                            format!(
                                "{} task did not stop before timeout; stop remains retryable",
                                task.name
                            )
                        });
                        continue;
                    }
                }
            }
            drop(completion);
            self.tasks
                .lock()
                .map_err(|_| "execution task registry lock is poisoned".to_string())?
                .retain(|retained| !Arc::ptr_eq(retained, &task));
        }
        match first_failure {
            Some(message) => Err(message),
            None if self.has_cleanup_candidates()? => Err(
                "unconnected Controller cleanup remains unproven; scope is retained".to_string(),
            ),
            None => Ok(()),
        }
    }
}

#[derive(Clone)]
struct RuntimeWorkerExecution {
    handle: WorkerHandle,
    shutdown: Arc<tokio::sync::Mutex<Option<worker::ShutdownReceiver>>>,
    shutdown_requested: Arc<AtomicBool>,
    tasks: RuntimeExecutionTaskScope,
    worker_state: Arc<RwLock<protocol::WorkerStateSnapshot>>,
    workspace_client: Option<Arc<dyn WorkspaceClient>>,
    workspace_id: Option<String>,
    restore_operation_id: Option<crate::execution::WorkerLifecycleOperationId>,
    workdir_attachments: Vec<crate::catalog::WorkingDirectoryAttachmentStatus>,
    workdir_source_policy: Option<RuntimeWorkdirSourcePolicy>,
    workdir_runtime_owner: String,
}

// The fresh factory future and its late result stay with the admitting backend.
// A bounded caller wait never cancels construction or drops a late Controller.
struct PendingRuntimeSpawn {
    execution_id: uuid::Uuid,
    task: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    result: Mutex<Option<Result<RuntimeWorkerController, RuntimeRestoreFailure>>>,
    workdir_attachments: BTreeMap<WorkdirAttachmentAlias, WorkingDirectoryBinding>,
    rollback_workdirs: Vec<String>,
    failure: Mutex<Option<String>>,
}

// Actual operation-owned resources, not a second Worker catalog or presence
// marker. Timeout never drops the factory future or a late Controller result.
struct PendingRuntimeRestore {
    execution_id: uuid::Uuid,
    request: WorkerExecutionRestoreRequest,
    // Authority stays in the admitted request; reconstruction replaces only
    // process-owned scope and sessions. Publication retries retain the attempt.
    attempt_request: Mutex<Option<WorkerExecutionRestoreRequest>>,
    // Transient ownership mode, not a durable phase. Cold restart reclamation
    // must never enter preparation, canonical repair, or activation.
    cleanup_only: bool,
    task: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    task_in_flight: AtomicBool,
    result: Mutex<Option<Result<Box<dyn RuntimeRestoreCandidate>, RuntimeRestoreFailure>>>,
    activated: Mutex<Option<Result<RuntimeWorkerController, RuntimeRestoreFailure>>>,
    // Monotonic for this operation, not a claim that its current candidate has
    // started. A reconstructed candidate has a new result and no completion in
    // `activated`; prior activation/effect evidence must survive that handoff.
    activation_started: AtomicBool,
    discard_started: AtomicBool,
    discard_result: Mutex<Option<Result<(), RuntimeRestoreCleanupFailure>>>,
    failure: Mutex<Option<String>>,
}

struct RestoreTaskCompletion(Arc<PendingRuntimeRestore>);

impl Drop for RestoreTaskCompletion {
    fn drop(&mut self) {
        self.0.task_in_flight.store(false, Ordering::Release);
        self.0
            .request
            .context
            .restore_progressed(self.0.request.operation_id);
    }
}

impl PendingRuntimeRestore {
    fn current_request(&self) -> WorkerExecutionRestoreRequest {
        self.attempt_request
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .unwrap_or_else(|| self.request.clone())
    }

    fn stop_failure_result(&self, message: String) -> WorkerExecutionResult {
        let mut result = self.failure_result(message);
        result.operation = WorkerExecutionOperation::Stop;
        result
    }

    fn task_completion(self: &Arc<Self>) -> RestoreTaskCompletion {
        self.task_in_flight.store(true, Ordering::Release);
        RestoreTaskCompletion(self.clone())
    }

    fn owns_prepared_candidate(&self) -> bool {
        matches!(
            self.result
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref(),
            Some(Ok(_))
        )
    }

    async fn wait(&self, timeout: Duration) -> Result<(), String> {
        let mut task = self.task.lock().await;
        if let Some(message) = self
            .failure
            .lock()
            .map_err(|_| "restore factory failure lock is poisoned".to_string())?
            .as_ref()
        {
            return Err(message.clone());
        }
        if let Some(handle) = task.as_mut() {
            match tokio::time::timeout(timeout, handle).await {
                Ok(Ok(())) => {
                    task.take();
                }
                Ok(Err(error)) => {
                    task.take();
                    let message = format!(
                        "restore factory task failed ({}); cleanup is unproven",
                        if error.is_panic() {
                            "panic"
                        } else {
                            "cancelled"
                        }
                    );
                    *self
                        .failure
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(message.clone());
                    return Err(message);
                }
                Err(_) => {
                    return Err("restore factory is still pending; cleanup is unproven".to_string());
                }
            }
        }
        Ok(())
    }
}

struct SubjectControllerReservation {
    request: runtime_api::SubjectReleaseRequest,
    guard: Option<worker::SubjectReleaseReservation>,
    state: runtime_api::SubjectReleaseState,
}

// Admission identity is retained even when execution publication or stop settlement
// failed. Runtime owns durable exclusion; this guards the adapter's delayed calls.
struct WorkerAdmission {
    workspace_id: Option<String>,
    create_fingerprint: String,
    deletion: Option<runtime_api::SubjectDeleteWorkerRequest>,
    // Stable child Stop for this exact deletion. This is an operation identity,
    // not termination proof; only the original joined owner can issue a receipt.
    deletion_stop_operation_id: Option<crate::execution::WorkerLifecycleOperationId>,
}

#[cfg(test)]
type BeforeStopProof =
    Box<dyn FnOnce(&RuntimeWorkerExecution, crate::execution::WorkerLifecycleOperationId) + Send>;

/// Worker execution backend backed by real worker crate Workers.
pub struct WorkerRuntimeExecutionBackend<F = ProfileRuntimeWorkerFactory> {
    #[cfg(test)]
    bridge_fault: Mutex<Option<crate::execution::RestoreTestGate<WorkerHandle>>>,
    #[cfg(test)]
    lost_submission_ack: Mutex<Option<submission_acceptance::LostSubmissionAck>>,
    #[cfg(test)]
    before_stop_proof: Mutex<Option<BeforeStopProof>>,
    backend_id: String,
    factory: Arc<F>,
    working_directory_materializer: Option<Arc<dyn WorkingDirectoryMaterializer>>,
    runtime: Mutex<Option<Runtime>>,
    workers: Mutex<HashMap<crate::identity::WorkerRef, RuntimeWorkerExecution>>,
    pending_spawns: Mutex<HashMap<WorkerRef, Arc<PendingRuntimeSpawn>>>,
    pending_restores: Mutex<HashMap<WorkerRef, Arc<PendingRuntimeRestore>>>,
    // One completed execution receipt per Worker, separate from live resources.
    // Runtime owns durable request replay; retain this until the next admitted
    // operation so a failed canonical settlement cannot re-execute the factory.
    completed_restore_failures: Mutex<
        HashMap<
            WorkerRef,
            (
                crate::execution::WorkerLifecycleOperationId,
                RuntimeRestoreFailure,
            ),
        >,
    >,
    completed_stops: Mutex<HashMap<WorkerRef, crate::execution::WorkerExecutionTermination>>,
    worker_locks: Mutex<HashMap<WorkerRef, Arc<Mutex<()>>>>,
    admissions: Mutex<HashMap<WorkerRef, WorkerAdmission>>,
    spawn_restore_timeout: Duration,
    subject_reservations: Mutex<HashMap<(WorkerRef, String), SubjectControllerReservation>>,
    shutdown_admission_timeout: Duration,
}

impl<F> WorkerRuntimeExecutionBackend<F>
where
    F: RuntimeWorkerFactory,
{
    pub fn new(factory: F) -> Result<Self, String> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .thread_name("yoi-runtime-worker-adapter")
            .enable_all()
            .build()
            .map_err(|err| format!("failed to build worker adapter runtime: {err}"))?;
        Ok(Self {
            #[cfg(test)]
            bridge_fault: Mutex::default(),
            #[cfg(test)]
            lost_submission_ack: Mutex::default(),
            #[cfg(test)]
            before_stop_proof: Mutex::default(),
            backend_id: DEFAULT_BACKEND_ID.to_string(),
            factory: Arc::new(factory),
            working_directory_materializer: None,
            runtime: Mutex::new(Some(runtime)),
            workers: Mutex::new(HashMap::new()),
            pending_spawns: Mutex::new(HashMap::new()),
            pending_restores: Mutex::new(HashMap::new()),
            completed_restore_failures: Mutex::new(HashMap::new()),
            completed_stops: Mutex::new(HashMap::new()),
            worker_locks: Mutex::new(HashMap::new()),
            admissions: Mutex::new(HashMap::new()),
            spawn_restore_timeout: SPAWN_RESTORE_TASK_TIMEOUT,
            subject_reservations: Mutex::new(HashMap::new()),
            shutdown_admission_timeout: Duration::from_secs(5),
        })
    }

    // Caller holds the adapter Worker lock.
    fn admit_worker(
        &self,
        worker: &WorkerRef,
        workspace: Option<&str>,
        fingerprint: &str,
    ) -> Result<(), String> {
        if self
            .pending_spawns
            .lock()
            .map_err(|_| "fresh spawn owner lock is poisoned")?
            .contains_key(worker)
        {
            return Err(
                "fresh spawn still owns pending resources; Stop must reclaim its original owner"
                    .into(),
            );
        }
        let mut admissions = self
            .admissions
            .lock()
            .map_err(|_| "worker admission lock poisoned")?;
        if let Some(saved) = admissions.get(worker) {
            if saved.deletion.is_some() {
                return Err("Subject Worker permanently excluded".into());
            }
            if saved.workspace_id.as_deref() != workspace || saved.create_fingerprint != fingerprint
            {
                return Err("Worker admission identity mismatch".into());
            }
        } else {
            admissions.insert(
                worker.clone(),
                WorkerAdmission {
                    workspace_id: workspace.map(str::to_string),
                    create_fingerprint: fingerprint.into(),
                    deletion: None,
                    deletion_stop_operation_id: None,
                },
            );
        }
        Ok(())
    }

    fn validate_subject_delete_identity(
        &self,
        request: &runtime_api::SubjectDeleteWorkerRequest,
    ) -> Result<(), String> {
        let admissions = self
            .admissions
            .lock()
            .map_err(|_| "worker admission lock poisoned")?;
        if let Some(saved) = admissions.get(&WorkerRef::new(request.worker_id)) {
            if saved.workspace_id.as_deref() != Some(request.workspace_id.as_str())
                || saved.create_fingerprint != request.create_fingerprint
                || saved
                    .deletion
                    .as_ref()
                    .is_some_and(|saved| saved != request)
            {
                return Err("Subject delete execution identity mismatch".into());
            }
        }
        if let Some(pending) = self.pending_restore(&WorkerRef::new(request.worker_id))? {
            if pending
                .request
                .workspace_scope
                .as_ref()
                .map(|scope| scope.workspace_id.as_str())
                != Some(request.workspace_id.as_str())
                || pending.request.request.create_fingerprint != request.create_fingerprint
            {
                return Err("Subject delete pending execution identity mismatch".into());
            }
        }
        Ok(())
    }

    fn ensure_not_subject_deleted(&self, worker: &WorkerRef) -> Result<(), String> {
        if self
            .admissions
            .lock()
            .map_err(|_| "worker admission lock poisoned")?
            .get(worker)
            .is_some_and(|admission| admission.deletion.is_some())
        {
            return Err("Subject Worker permanently excluded".into());
        }
        Ok(())
    }

    pub fn with_backend_id(mut self, backend_id: impl Into<String>) -> Self {
        self.backend_id = backend_id.into();
        self
    }

    pub fn with_working_directory_materializer(
        mut self,
        materializer: impl WorkingDirectoryMaterializer,
    ) -> Self {
        self.working_directory_materializer = Some(Arc::new(materializer));
        self
    }

    #[cfg(test)]
    fn with_spawn_restore_timeout(mut self, timeout: Duration) -> Self {
        self.spawn_restore_timeout = timeout;
        self
    }

    fn worker_lock(&self, worker_ref: &WorkerRef) -> Result<Arc<Mutex<()>>, String> {
        let mut locks = self
            .worker_locks
            .lock()
            .map_err(|_| "worker operation lock registry is poisoned".to_string())?;
        Ok(locks
            .entry(worker_ref.clone())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone())
    }

    // Caller holds the backend Worker lock, acquired after the Runtime Worker
    // lease. Only current owners matter here; Stop owns termination and cleanup.
    fn confirm_worker_resources_absent_under_lock(
        &self,
        worker_ref: &WorkerRef,
    ) -> Result<(), String> {
        if self
            .workers
            .lock()
            .map_err(|_| "worker registry poisoned")?
            .contains_key(worker_ref)
            || self.pending_spawn_exists(worker_ref)?
            || self
                .pending_restores
                .lock()
                .map_err(|_| "restore registry poisoned")?
                .contains_key(worker_ref)
            || self
                .subject_reservations
                .lock()
                .map_err(|_| "Subject reservations poisoned")?
                .iter()
                .any(|((saved, _), reservation)| {
                    saved == worker_ref
                        && (reservation.guard.is_some()
                            || !matches!(
                                reservation.state,
                                runtime_api::SubjectReleaseState::Cancelled
                                    | runtime_api::SubjectReleaseState::Disconnected
                            ))
                })
        {
            return Err("Worker still has an execution resource owner".into());
        }
        Ok(())
    }

    fn wait_for_runtime_task<T>(receiver: mpsc::Receiver<Result<T, String>>) -> Result<T, String> {
        receiver
            .recv_timeout(RUNTIME_TASK_TIMEOUT)
            .map_err(|err| format!("worker adapter task did not complete: {err}"))?
    }

    fn spawn_on_adapter_runtime<Fut>(
        &self,
        task: Fut,
    ) -> Result<tokio::task::JoinHandle<()>, String>
    where
        Fut: Future<Output = ()> + Send + 'static,
    {
        let runtime = self
            .runtime
            .lock()
            .map_err(|_| "worker adapter runtime lock is poisoned".to_string())?;
        let runtime = runtime
            .as_ref()
            .ok_or_else(|| "worker adapter runtime is shutting down".to_string())?;
        Ok(runtime.spawn(task))
    }

    fn run_on_adapter_runtime<T, Fut>(&self, task: Fut) -> Result<T, String>
    where
        T: Send + 'static,
        Fut: Future<Output = Result<T, String>> + Send + 'static,
    {
        let (tx, rx) = mpsc::sync_channel(1);
        self.spawn_on_adapter_runtime(async move {
            let handle = tokio::spawn(task);
            let result = match handle.await {
                Ok(result) => result,
                Err(err) => Err(format!("worker adapter task failed: {err}")),
            };
            let _ = tx.send(result);
        })?;
        Self::wait_for_runtime_task(rx)
    }

    // Cleanup contains its own bounded waits. Do not return while an outer
    // waiter still owns removed task handles: a retry must see complete scope
    // ownership, rather than mistake an in-flight join for an empty scope.
    fn run_joined_on_adapter_runtime<T, Fut>(&self, task: Fut) -> Result<T, String>
    where
        T: Send + 'static,
        Fut: Future<Output = Result<T, String>> + Send + 'static,
    {
        let (tx, rx) = mpsc::sync_channel(1);
        self.spawn_on_adapter_runtime(async move {
            let result = match tokio::spawn(task).await {
                Ok(result) => result,
                Err(error) => Err(format!("worker adapter cleanup task failed: {error}")),
            };
            let _ = tx.send(result);
        })?;
        rx.recv()
            .map_err(|error| format!("worker adapter cleanup did not complete: {error}"))?
    }

    fn run_cancellable_on_adapter_runtime<T, Fut>(
        &self,
        timeout: Duration,
        task: Fut,
    ) -> Result<T, String>
    where
        T: Send + 'static,
        Fut: Future<Output = Result<T, String>> + Send + 'static,
    {
        let (tx, rx) = mpsc::sync_channel(1);
        self.spawn_on_adapter_runtime(async move {
            let mut handle = tokio::spawn(task);
            let result = tokio::select! {
                biased;
                result = &mut handle => match result {
                    Ok(result) => result,
                    Err(err) => Err(format!("worker adapter task failed: {err}")),
                },
                _ = tokio::time::sleep(timeout) => {
                    handle.abort();
                    match handle.await {
                        Ok(result) => result,
                        Err(err) if err.is_cancelled() => Err(format!(
                            "worker adapter task did not complete within {} seconds and was cancelled",
                            timeout.as_secs_f64()
                        )),
                        Err(err) => Err(format!("worker adapter task failed: {err}")),
                    }
                }
            };
            let _ = tx.send(result);
        })?;
        rx.recv()
            .map_err(|err| format!("worker adapter task did not complete: {err}"))?
    }

    fn pending_spawn_exists(&self, worker_ref: &WorkerRef) -> Result<bool, String> {
        self.pending_spawns
            .lock()
            .map(|owners| owners.contains_key(worker_ref))
            .map_err(|_| "fresh spawn owner lock is poisoned".to_string())
    }

    fn wait_pending_spawn(
        &self,
        pending: &Arc<PendingRuntimeSpawn>,
        timeout: Duration,
    ) -> Result<(), String> {
        let owner = pending.clone();
        self.run_joined_on_adapter_runtime(async move {
            let mut task = owner.task.lock().await;
            if let Some(task_handle) = task.as_mut() {
                match tokio::time::timeout(timeout, task_handle).await {
                    Ok(Ok(())) => {
                        task.take();
                    }
                    Ok(Err(error)) => {
                        let message = format!(
                            "fresh spawn task failed: {error}; resource cleanup is unproven"
                        );
                        *owner
                            .failure
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) =
                            Some(message.clone());
                        task.take();
                        return Err(message);
                    }
                    Err(_) => return Err(
                        "fresh spawn is still owned and pending; late Controller retained for Stop"
                            .into(),
                    ),
                }
            }
            if let Some(failure) = owner
                .failure
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref()
            {
                return Err(failure.clone());
            }
            Ok(())
        })
    }

    fn spawn_controller_retained(
        &self,
        request: WorkerExecutionSpawnRequest,
        rollback_workdirs: Vec<String>,
    ) -> Result<Result<RuntimeWorkerController, RuntimeRestoreFailure>, WorkerExecutionSpawnResult>
    {
        let worker_ref = request.worker_ref.clone();
        let owner = Arc::new(PendingRuntimeSpawn {
            execution_id: uuid::Uuid::now_v7(),
            task: tokio::sync::Mutex::new(None),
            result: Mutex::new(None),
            workdir_attachments: request.workdir_attachments.clone(),
            rollback_workdirs,
            failure: Mutex::new(None),
        });
        let uncertain = |message| WorkerExecutionSpawnResult::ReconciliationRequired {
            result: WorkerExecutionResult::errored(WorkerExecutionOperation::Spawn, message),
            worker_state: None,
            workdir_attachments: workdir_attachment_statuses(&owner.workdir_attachments),
        };
        let mut owners = self
            .pending_spawns
            .lock()
            .map_err(|_| uncertain("fresh spawn owner lock is poisoned".to_string()))?;
        if owners.contains_key(&worker_ref) {
            return Err(uncertain(
                "fresh spawn already owns resources; reconcile with Stop".into(),
            ));
        }
        self.completed_stops
            .lock()
            .map_err(|_| uncertain("Worker termination receipt registry poisoned".into()))?
            .remove(&worker_ref);
        owners.insert(worker_ref.clone(), owner.clone());
        drop(owners);
        let factory = self.factory.clone();
        let pending = owner.clone();
        let task = self
            .spawn_on_adapter_runtime(async move {
                let worker_ref = request.worker_ref.clone();
                let mut result = factory.spawn_controller(request).await;
                if let Err(failure) = &mut result
                    && failure.needs_cleanup()
                {
                    failure.cleanup = match factory.cleanup_failed_spawn(&worker_ref).await {
                        Ok(()) => RuntimeRestoreCleanup::Confirmed,
                        Err(RuntimeRestoreCleanupFailure::Unsupported) => failure.cleanup,
                        Err(error) => {
                            failure.cleanup_failure.get_or_insert(error);
                            RuntimeRestoreCleanup::Failed(error)
                        }
                    };
                }
                *pending
                    .result
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(result);
            })
            .map_err(|message| {
                *owner
                    .failure
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(message.clone());
                uncertain(message)
            })?;
        *owner
            .task
            .try_lock()
            .expect("fresh spawn task not yet awaited") = Some(task);
        self.wait_pending_spawn(&owner, self.spawn_restore_timeout)
            .map_err(uncertain)?;
        let mut result = owner
            .result
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(Err(failure)) = result.as_ref()
            && failure.needs_cleanup()
        {
            return Err(WorkerExecutionSpawnResult::ReconciliationRequired {
                result: failure.execution_result(WorkerExecutionOperation::Spawn),
                worker_state: None,
                workdir_attachments: workdir_attachment_statuses(&owner.workdir_attachments),
            });
        }
        let completed = result
            .take()
            .ok_or_else(|| uncertain("fresh spawn completion is missing".into()))?;
        self.pending_spawns
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&worker_ref);
        Ok(completed)
    }

    fn preflight_restore_inputs(
        &self,
        request: &WorkerExecutionRestoreRequest,
    ) -> Result<(), WorkerExecutionResult> {
        if let Some(workspace_api) = request.request.workspace_api.as_ref() {
            let Some(scope) = request.workspace_scope.as_ref() else {
                return Err(WorkerExecutionResult::rejected(
                    WorkerExecutionOperation::Restore,
                    "Persisted Workspace restore authorization is unavailable",
                ));
            };
            if scope.workspace_id != workspace_api.workspace_id {
                return Err(WorkerExecutionResult::rejected(
                    WorkerExecutionOperation::Restore,
                    "Persisted Workspace restore authorization does not match Worker authority",
                ));
            }
        }

        let factory = Arc::clone(&self.factory);
        let request = request.clone();
        let outcome = self
            .run_on_adapter_runtime(async move { Ok(factory.preflight_restore(&request).await) })
            .map_err(|message| {
                WorkerExecutionResult::rejected(WorkerExecutionOperation::Restore, message)
            })?;
        outcome.map_err(|failure| {
            let mut result = failure.execution_result(WorkerExecutionOperation::Restore);
            result.outcome = crate::execution::WorkerExecutionOutcome::Rejected;
            result
        })?;
        Ok(())
    }

    fn pending_restore(
        &self,
        worker_ref: &WorkerRef,
    ) -> Result<Option<Arc<PendingRuntimeRestore>>, String> {
        self.pending_restores
            .lock()
            .map(|pending| pending.get(worker_ref).cloned())
            .map_err(|_| "pending restore resources lock is poisoned".to_string())
    }

    fn wait_pending_restore(
        &self,
        pending: &Arc<PendingRuntimeRestore>,
        timeout: Duration,
    ) -> Result<(), String> {
        let owner = Arc::clone(pending);
        self.run_cancellable_on_adapter_runtime(timeout + Duration::from_secs(1), async move {
            owner.wait(timeout).await
        })
        .map_err(|message| {
            match pending.result.lock().ok().and_then(|result| {
                result
                    .as_ref()
                    .and_then(|result| result.as_ref().err())
                    .cloned()
            }) {
                Some(failure) => format!("{failure}; {message}"),
                None => message,
            }
        })
    }

    // Called only after joining the previous owned task, under the Worker lock.
    // A caller timeout never cancels this close/join future.
    fn retry_pending_restore_cleanup(
        &self,
        pending: &Arc<PendingRuntimeRestore>,
        resume_activation: bool,
    ) -> Result<(), String> {
        let resume_activation = resume_activation && !pending.cleanup_only;
        let failure = pending
            .result
            .lock()
            .map_err(|_| "restore result lock is poisoned")?
            .as_ref()
            .and_then(|result| result.as_ref().err())
            .filter(|failure| {
                failure.needs_cleanup()
                    || (resume_activation
                        && (failure.durable_effects_possible
                            || pending.activation_started.load(Ordering::Acquire)))
            })
            .cloned();
        if let Some(failure) = failure {
            let owner = Arc::clone(pending);
            let factory = Arc::clone(&self.factory);
            let materializer = self.working_directory_materializer.clone();
            let mut task = pending
                .task
                .try_lock()
                .map_err(|_| "restore task is still owned")?;
            if task.is_some() {
                return Err("restore task has not been joined".into());
            }
            let completion = pending.task_completion();
            *task = Some(self.spawn_on_adapter_runtime(async move {
                let _completion = completion;
                if resume_activation
                    && !failure.needs_cleanup()
                    && (failure.durable_effects_possible
                        || owner.activation_started.load(Ordering::Acquire))
                {
                    let prior_effects = failure.durable_effects_possible
                        || owner.activation_started.load(Ordering::Acquire);
                    let mut request = owner.current_request();
                    request.deferred_workdir_scope = Arc::new(std::sync::OnceLock::new());
                    let prepared = async {
                        request.deferred_workdir_sessions =
                            deferred_restore_workdir_sessions(&request, materializer).map_err(
                                |_| {
                                    RuntimeRestoreFailure::unproven(
                                        RuntimeRestoreStage::Binding,
                                        "restore Workdir session reconstruction failed",
                                    )
                                },
                            )?;
                        *owner
                            .attempt_request
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) =
                            Some(request.clone());
                        prepare_restore_operation(factory.as_ref(), request.clone()).await
                    }
                    .await;
                    let result = match prepared {
                        Ok(candidate) => {
                            Ok(Box::new(EffectRetainingRestoreCandidate { candidate })
                                as Box<dyn RuntimeRestoreCandidate>)
                        }
                        Err(mut failure) => {
                            failure.durable_effects_possible |= prior_effects;
                            Err(finish_restore_failure(
                                factory.as_ref(),
                                &owner.current_request(),
                                failure,
                            )
                            .await)
                        }
                    };
                    // A completed reprepare replaces attempt resources, never
                    // the operation's effect history. Only a ready candidate
                    // may clear the old activation completion for a new attempt.
                    let activated = match &result {
                        Ok(_) => None,
                        Err(failure) if owner.activation_started.load(Ordering::Acquire) => {
                            Some(Err(failure.clone()))
                        }
                        Err(_) => None,
                    };
                    *owner
                        .activated
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = activated;
                    *owner
                        .result
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(result);
                    return;
                }
                let failure =
                    finish_restore_failure(factory.as_ref(), &owner.current_request(), failure)
                        .await;
                if owner.activation_started.load(Ordering::Acquire) {
                    *owner
                        .activated
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) =
                        Some(Err(failure.clone()));
                }
                *owner
                    .result
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Err(failure));
            })?);
        }
        Ok(())
    }

    fn remove_pending_restore(&self, worker_ref: &WorkerRef) -> Result<(), String> {
        self.pending_restores
            .lock()
            .map_err(|_| "pending restore resources lock is poisoned".to_string())?
            .remove(worker_ref);
        Ok(())
    }

    fn get_execution(
        &self,
        worker_ref: &WorkerRef,
    ) -> Result<
        (
            WorkerHandle,
            Arc<RwLock<protocol::WorkerStateSnapshot>>,
            Option<Arc<dyn WorkspaceClient>>,
        ),
        WorkerExecutionResult,
    > {
        let workers = self.workers.lock().map_err(|_| {
            WorkerExecutionResult::errored(
                WorkerExecutionOperation::Input,
                "worker adapter registry lock is poisoned",
            )
        })?;
        workers
            .get(worker_ref)
            .map(|execution| {
                (
                    execution.handle.clone(),
                    execution.worker_state.clone(),
                    execution.workspace_client.clone(),
                )
            })
            .ok_or_else(|| {
                WorkerExecutionResult::rejected(
                    WorkerExecutionOperation::Input,
                    "WorkerRef does not reference a live Worker execution",
                )
            })
    }

    fn validate_protocol_execution_under_lock(
        &self,
        worker_ref: &WorkerRef,
        execution: &RuntimeWorkerExecution,
    ) -> Result<(), WorkerExecutionResult> {
        if execution.shutdown_requested.load(Ordering::Acquire)
            || execution.handle.protocol_is_closed()
        {
            return Err(WorkerExecutionResult::rejected(
                WorkerExecutionOperation::ProtocolMethod,
                "attached Worker protocol endpoint is closed",
            ));
        }
        if self
            .pending_restore(worker_ref)
            .map_err(|message| {
                WorkerExecutionResult::errored(WorkerExecutionOperation::ProtocolMethod, message)
            })?
            .is_some()
        {
            return Err(WorkerExecutionResult::busy(
                WorkerExecutionOperation::ProtocolMethod,
                "Worker restore still owns pending resources",
            ));
        }
        let workers = self.workers.lock().map_err(|_| {
            WorkerExecutionResult::errored(
                WorkerExecutionOperation::ProtocolMethod,
                "worker adapter registry lock is poisoned",
            )
        })?;
        if workers
            .get(worker_ref)
            .is_none_or(|current| !current.handle.same_controller(&execution.handle))
        {
            return Err(WorkerExecutionResult::rejected(
                WorkerExecutionOperation::ProtocolMethod,
                "attached Worker protocol endpoint is no longer current",
            ));
        }
        Ok(())
    }

    #[cfg(feature = "ws-server")]
    fn dispatch_protocol_execution_under_lock(
        &self,
        worker_ref: &WorkerRef,
        execution: &RuntimeWorkerExecution,
        method: Method,
    ) -> Result<Vec<Event>, WorkerExecutionResult> {
        self.validate_protocol_execution_under_lock(worker_ref, execution)?;
        match method {
            Method::ListCompletions {
                request_id,
                kind,
                prefix,
                context,
            } => {
                let handle = execution.handle.clone();
                self.run_cancellable_on_adapter_runtime(USER_INPUT_TASK_TIMEOUT, async move {
                    let entries = handle
                        .completion_entries(kind, &prefix, context.as_ref())
                        .await;
                    Ok(vec![Event::Completions {
                        request_id,
                        kind,
                        prefix,
                        context,
                        entries,
                    }])
                })
                .map_err(|message| {
                    WorkerExecutionResult::errored(
                        WorkerExecutionOperation::ProtocolMethod,
                        message,
                    )
                })
            }
            Method::Shutdown { .. } => {
                // Identity was checked against the captured Controller while
                // this same operation lock is held. Never unlock/rebind here.
                let result = self.stop_worker_under_lock(worker_ref, None);
                if result.is_accepted() {
                    Ok(Vec::new())
                } else {
                    Err(result)
                }
            }
            method if controller_command_identity(&method).is_some() => {
                let mut result = self.send_method(
                    WorkerExecutionOperation::ProtocolMethod,
                    execution.handle.clone(),
                    method,
                );
                result.execution_id = Some(execution.tasks.execution_id);
                match result.command.as_ref() {
                    Some(protocol::WorkerCommandResult::Acknowledged { acknowledgement }) => {
                        // The protocol response is the Controller disposition, including
                        // rejection, not an empty transport-success acknowledgement.
                        Ok(vec![Event::CommandAcknowledged {
                            acknowledgement: acknowledgement.clone(),
                        }])
                    }
                    _ => Err(result),
                }
            }
            method => {
                // The connected protocol owns this bounded admission wait. The old
                // generic adapter waiter could time out while leaving a detached send
                // task alive; it might deliver later after the connection had ended.
                // Join cancellation before releasing endpoint exclusion. A send which
                // raced cancellation remains delivery-unknown, never automatically retried.
                let handle = execution.handle.clone();
                self.run_cancellable_on_adapter_runtime(USER_INPUT_TASK_TIMEOUT, async move {
                    handle.send(method).await.map_err(|error| {
                        format!("connected Worker method delivery failed or is unknown: {error}")
                    })?;
                    Ok(Vec::new())
                })
                .map_err(|message| {
                    WorkerExecutionResult::errored(
                        WorkerExecutionOperation::ProtocolMethod,
                        message,
                    )
                })
            }
        }
    }

    fn send_method(
        &self,
        operation: WorkerExecutionOperation,
        worker: WorkerHandle,
        method: Method,
    ) -> WorkerExecutionResult {
        if let Some((command_id, kind)) = controller_command_identity(&method) {
            return self.wait_for_command(operation, kind, Some(command_id), async move {
                worker.send_command(method).await
            });
        }
        self.run_cancellable_on_adapter_runtime(USER_INPUT_TASK_TIMEOUT, async move {
            worker
                .send(method)
                .await
                .map_err(|err| format!("failed to send Worker method: {err}"))
        })
        .map(|_| WorkerExecutionResult::accepted(operation))
        .unwrap_or_else(|message| WorkerExecutionResult::errored(operation, message))
    }

    fn send_host_command(
        &self,
        operation: WorkerExecutionOperation,
        worker: WorkerHandle,
        kind: protocol::WorkerCommandKind,
    ) -> WorkerExecutionResult {
        self.wait_for_command(operation, kind, None, async move {
            worker.send_host_command(kind).await
        })
    }

    fn wait_for_command<Fut>(
        &self,
        operation: WorkerExecutionOperation,
        kind: protocol::WorkerCommandKind,
        command_id: Option<u64>,
        send: Fut,
    ) -> WorkerExecutionResult
    where
        Fut: Future<
                Output = Result<
                    protocol::WorkerCommandAcknowledgement,
                    worker::WorkerCommandSendError,
                >,
            > + Send
            + 'static,
    {
        // The future owns only this captured endpoint. A bounded wait cancels
        // and joins the waiter, not the enqueued command, and never resends it.
        self.run_joined_on_adapter_runtime(async move {
            Ok(observe_command(operation, send, kind, command_id, USER_INPUT_TASK_TIMEOUT).await)
        })
        .unwrap_or_else(|_| {
            command_execution_result(
                operation,
                protocol::WorkerCommandResult::Unconfirmed {
                    command: kind,
                    command_id,
                    delivery: protocol::WorkerCommandDelivery::Unknown,
                    reason: protocol::WorkerCommandObservationFailure::SendFailed,
                },
            )
        })
    }

    fn send_submit_and_wait_for_acceptance(
        &self,
        operation: WorkerExecutionOperation,
        worker: WorkerHandle,
        method: Method,
        submission_request_id: String,
    ) -> WorkerExecutionResult {
        #[cfg(test)]
        let lost_ack = self.lost_submission_ack.lock().unwrap().take();
        if let Method::SubmitIfIdle {
            submission_request_id,
            input,
            source,
        } = method
        {
            // Use the private Controller reply, not public event text. Keep the
            // nested Result intact across the adapter so a known Busy/Stopped or
            // persistence failure cannot become transport uncertainty.
            let submission =
                self.run_cancellable_on_adapter_runtime(USER_INPUT_TASK_TIMEOUT, async move {
                    let submission = worker
                        .submit_if_idle(submission_request_id, input, source)
                        .await;
                    #[cfg(test)]
                    if let Ok(receipt) = submission.as_ref()
                        && let Some(loss) = lost_ack.as_ref()
                        && loss.drop_typed_receipt(receipt).await
                    {
                        return Err(
                            "timed out waiting for durable Worker Submit acceptance".to_string()
                        );
                    }
                    Ok(submission)
                });
            return match submission {
                Ok(submission) => idle_submission::execution_result(operation, submission),
                Err(message) => WorkerExecutionResult::errored(operation, message)
                    .with_control_cause(
                        protocol::control_failure::RuntimeControlCause::ResultUnavailable,
                    ),
            };
        }

        // Human SubmitTracked retains its FIFO contract. It is not converted to
        // idle-only input as a side effect of the ordinary Runtime adapter fix.
        let request_id = submission_request_id.clone();
        self.run_cancellable_on_adapter_runtime(USER_INPUT_TASK_TIMEOUT, async move {
            // Subscribe before enqueueing so a fast durable acceptance cannot
            // race the Runtime acknowledgement.
            let mut events = worker.subscribe();
            worker
                .send(method)
                .await
                .map_err(|err| format!("failed to send Worker method: {err}"))?;

            submission_acceptance::wait_for_acceptance(
                &mut events,
                &request_id,
                #[cfg(test)]
                lost_ack,
            )
            .await
        })
        .map(|(submission_id, disposition, outcome)| {
            let mut result = WorkerExecutionResult::accepted_submission(
                operation,
                submission_request_id,
                submission_id,
                disposition,
            );
            result
                .submission
                .as_mut()
                .expect("submission receipt")
                .outcome = outcome;
            result
        })
        .unwrap_or_else(|message| WorkerExecutionResult::errored(operation, message))
    }

    fn send_notification_and_wait_for_acceptance(
        &self,
        operation: WorkerExecutionOperation,
        worker: WorkerHandle,
        method: Method,
        notification_request_id: String,
    ) -> WorkerExecutionResult {
        let request_id = notification_request_id.clone();
        let result = self.run_cancellable_on_adapter_runtime(USER_INPUT_TASK_TIMEOUT, async move {
            // Subscribe before enqueueing so a fast durable acceptance cannot
            // race the Runtime acknowledgement.
            let mut events = worker.subscribe();
            worker
                .send(method)
                .await
                .map_err(|err| format!("failed to send Worker method: {err}"))?;

            tokio::time::timeout(USER_INPUT_COMMIT_TIMEOUT, async move {
                loop {
                    match events.recv().await {
                        Ok(Event::NotificationAccepted {
                            notification_request_id,
                        }) if notification_request_id == request_id => {
                            return Ok(NotificationAcceptance::Accepted);
                        }
                        Ok(Event::NotificationRejected {
                            notification_request_id,
                            message,
                        }) if notification_request_id == request_id => {
                            return Ok(NotificationAcceptance::Rejected(message));
                        }
                        Ok(Event::Shutdown) => {
                            return Err(
                                "worker shut down before notification was durably accepted"
                                    .to_string(),
                            );
                        }
                        Ok(_) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                            return Err(format!(
                                "worker notification acknowledgement lagged by {skipped} protocol event(s)"
                            ));
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                            return Err(
                                "worker event stream closed before notification was durably accepted"
                                    .to_string(),
                            );
                        }
                    }
                }
            })
            .await
            .map_err(|_| {
                "timed out waiting for durable Worker notification acceptance".to_string()
            })?
        });

        match result {
            Ok(NotificationAcceptance::Accepted) => {
                WorkerExecutionResult::accepted_notification(operation, notification_request_id)
            }
            Ok(NotificationAcceptance::Rejected(message)) => {
                WorkerExecutionResult::rejected(operation, message)
            }
            Err(message) => WorkerExecutionResult::errored(operation, message),
        }
    }

    fn retain_uncertain_unconnected_controller(
        &self,
        worker_ref: &crate::identity::WorkerRef,
        handle: WorkerHandle,
        shutdown: Arc<tokio::sync::Mutex<Option<worker::ShutdownReceiver>>>,
        shutdown_requested: Arc<AtomicBool>,
        tasks: RuntimeExecutionTaskScope,
        worker_state: Arc<RwLock<protocol::WorkerStateSnapshot>>,
        workspace_client: Option<Arc<dyn WorkspaceClient>>,
        restore_operation_id: Option<crate::execution::WorkerLifecycleOperationId>,
        workdir_attachments: Vec<crate::catalog::WorkingDirectoryAttachmentStatus>,
    ) {
        // Retention must not return the candidate as an error and drop it. Even
        // a poisoned registry keeps its existing actual resource ownership.
        let mut workers = self
            .workers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let workspace_id = workspace_client
            .as_ref()
            .and_then(|client| client.workspace_id().map(str::to_string));
        let candidate = RuntimeWorkerExecution {
            handle,
            shutdown,
            shutdown_requested,
            tasks,
            worker_state,
            workspace_client,
            workspace_id,
            restore_operation_id,
            workdir_attachments,
            // A cleanup-only endpoint is deliberately not a source authority.
            workdir_source_policy: None,
            workdir_runtime_owner: uuid::Uuid::now_v7().to_string(),
        };
        if let Some(existing) = workers.get(worker_ref) {
            // Keep the actual endpoint, admission waiter, shutdown receiver and
            // all task handles without replacing the registered Controller.
            existing
                .tasks
                .cleanup_candidates
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(Arc::new(candidate));
        } else {
            workers.insert(worker_ref.clone(), candidate);
        }
    }

    fn cleanup_unconnected_controller(
        &self,
        handle: &WorkerHandle,
        shutdown: &Arc<tokio::sync::Mutex<Option<worker::ShutdownReceiver>>>,
        tasks: &RuntimeExecutionTaskScope,
        shutdown_requested: &Arc<AtomicBool>,
        _worker_state: &Arc<RwLock<protocol::WorkerStateSnapshot>>,
    ) -> Result<(), String> {
        let handle = handle.clone();
        let shutdown_requested = Arc::clone(shutdown_requested);
        let shutdown = shutdown.clone();
        let tasks_for_join = tasks.clone();
        let admission_timeout = self.shutdown_admission_timeout;
        let cleanup = self.run_joined_on_adapter_runtime(async move {
            tasks_for_join
                .request_shutdown(&handle, &shutdown_requested, admission_timeout)
                .await?;
            tasks_for_join.confirm_shutdown_and_join(&shutdown).await
        });
        cleanup
    }

    fn connect_handle(
        &self,
        operation: WorkerExecutionOperation,
        worker_ref: crate::identity::WorkerRef,
        bridge_context: crate::execution::WorkerExecutionContext,
        handle: WorkerHandle,
        shutdown: Arc<tokio::sync::Mutex<Option<worker::ShutdownReceiver>>>,
        controller_task: tokio::task::JoinHandle<()>,
        restore_operation_id: Option<crate::execution::WorkerLifecycleOperationId>,
        workdir_attachment_statuses: Vec<WorkingDirectoryAttachmentStatus>,
        workspace_client: Option<Arc<dyn WorkspaceClient>>,
        restore_streams: Option<worker::ipc::protocol_session::WorkerProtocolSessionStreams>,
        workdir_source_policy: Option<RuntimeWorkdirSourcePolicy>,
    ) -> WorkerExecutionSpawnResult {
        self.connect_controller_scope(
            operation,
            worker_ref,
            bridge_context,
            handle,
            shutdown,
            RuntimeExecutionTaskScope::new(controller_task),
            Arc::new(AtomicBool::new(false)),
            restore_operation_id,
            workdir_attachment_statuses,
            workspace_client,
            restore_streams,
            workdir_source_policy,
        )
    }

    #[cfg(feature = "ws-server")]
    fn start_protocol_bridge(
        &self,
        handle: &WorkerHandle,
        worker_state: &Arc<RwLock<protocol::WorkerStateSnapshot>>,
        tasks: &RuntimeExecutionTaskScope,
    ) -> Result<(), String> {
        let mut retained = tasks
            .protocol_bridge
            .lock()
            .map_err(|_| "protocol bridge owner lock is poisoned".to_string())?;
        let Some(bridge) = retained.as_mut() else {
            return Ok(());
        };
        if bridge.snapshot_pending {
            let mut streams = bridge
                .streams
                .lock()
                .map_err(|_| "protocol streams lock is poisoned")?;
            publish_bridge_snapshot(
                streams.as_mut().expect("unadmitted bridge owns streams"),
                worker_state,
                &mut || subscribe_worker_protocol_session(handle),
                &mut |event| bridge.binding.publish(event),
            )
            .map_err(|message| {
                if let Err(error) = bridge.binding.invalidate(&message) {
                    tracing::error!(%message, %error, "Worker observation invalidation failed");
                }
                message
            })?;
            bridge.snapshot_pending = false;
        }
        #[cfg(test)]
        {
            let fault = self.bridge_fault.lock().unwrap().take();
            if let Some(fault) = fault {
                fault.wait(handle.clone());
                return Err("injected bridge task admission failure after snapshot".into());
            }
        }
        let streams = bridge.streams.clone();
        let bridge_binding = bridge.binding.clone();
        let bridge_worker_state = worker_state.clone();
        let bridge_handle = handle.clone();
        let task = self.spawn_on_adapter_runtime(async move {
            let streams = streams
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
                .expect("one bridge consumes the paired subscription");
            run_protocol_bridge_with_binding(
                streams,
                bridge_worker_state,
                |event| bridge_handle.alerter.freshen_event(event).map_err(|_| ()),
                || subscribe_worker_protocol_session(&bridge_handle),
                |event| bridge_binding.publish(event),
                |message| bridge_binding.invalidate(message),
                Some(bridge_binding.clone()),
            )
            .await;
        })?;
        tasks.push("protocol bridge", task, true);
        *retained = None;
        Ok(())
    }

    // Own the actual Controller scope before doing any fallible connection work.
    // The split also permits testing duplicate cleanup with an already-pending
    // real admission waiter, rather than relying on a scheduler race.
    fn connect_controller_scope(
        &self,
        operation: WorkerExecutionOperation,
        worker_ref: WorkerRef,
        bridge_context: crate::execution::WorkerExecutionContext,
        handle: WorkerHandle,
        shutdown: Arc<tokio::sync::Mutex<Option<worker::ShutdownReceiver>>>,
        tasks: RuntimeExecutionTaskScope,
        shutdown_requested: Arc<AtomicBool>,
        restore_operation_id: Option<crate::execution::WorkerLifecycleOperationId>,
        workdir_attachment_statuses: Vec<WorkingDirectoryAttachmentStatus>,
        workspace_client: Option<Arc<dyn WorkspaceClient>>,
        restore_streams: Option<worker::ipc::protocol_session::WorkerProtocolSessionStreams>,
        workdir_source_policy: Option<RuntimeWorkdirSourcePolicy>,
    ) -> WorkerExecutionSpawnResult {
        #[cfg(feature = "ws-server")]
        let streams = restore_streams.unwrap_or_else(|| subscribe_worker_protocol_session(&handle));
        #[cfg(feature = "ws-server")]
        let worker_state_snapshot = match &streams.snapshot_event {
            Event::Snapshot { state, .. } => state.clone(),
            _ => unreachable!("Worker protocol subscription snapshot must be a snapshot event"),
        };
        #[cfg(not(feature = "ws-server"))]
        let worker_state_snapshot = handle.shared_state.snapshot();
        let worker_state = Arc::new(RwLock::new(worker_state_snapshot));
        let mut workers = self
            .workers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if workers.contains_key(&worker_ref) {
            drop(workers);
            let cleanup = self.cleanup_unconnected_controller(
                &handle,
                &shutdown,
                &tasks,
                &shutdown_requested,
                &worker_state,
            );
            let result = WorkerExecutionResult::busy(
                operation,
                match &cleanup {
                    Ok(()) => "Worker is already connected to execution backend".to_string(),
                    Err(cleanup) => format!(
                        "Worker is already connected to execution backend; controller cleanup failed: {cleanup}"
                    ),
                },
            );
            return match cleanup {
                Ok(()) => WorkerExecutionSpawnResult::RolledBack(result),
                Err(_) => {
                    self.retain_uncertain_unconnected_controller(
                        &worker_ref,
                        handle,
                        shutdown,
                        shutdown_requested,
                        tasks,
                        worker_state,
                        workspace_client,
                        restore_operation_id,
                        workdir_attachment_statuses.clone(),
                    );
                    WorkerExecutionSpawnResult::ReconciliationRequired {
                        result,
                        worker_state: None,
                        workdir_attachments: workdir_attachment_statuses,
                    }
                }
            };
        }
        #[cfg(feature = "ws-server")]
        let bridge_failure = {
            let binding = Arc::new(RuntimeObservationBinding::new(bridge_context));
            *tasks
                .observation_binding
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(binding.clone());
            *tasks
                .protocol_bridge
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(RuntimeProtocolBridge {
                binding,
                streams: Arc::new(Mutex::new(Some(streams))),
                snapshot_pending: restore_operation_id.is_some(),
            });
            self.start_protocol_bridge(&handle, &worker_state, &tasks)
                .err()
        };
        #[cfg(not(feature = "ws-server"))]
        let bridge_failure: Option<String> = None;
        if let Some(message) = bridge_failure
            .as_ref()
            .filter(|_| restore_operation_id.is_none())
        {
            drop(workers);
            let cleanup = self.cleanup_unconnected_controller(
                &handle,
                &shutdown,
                &tasks,
                &shutdown_requested,
                &worker_state,
            );
            let result = WorkerExecutionResult::errored(
                operation,
                match &cleanup {
                    Ok(()) => message.clone(),
                    Err(cleanup) => format!("{message}; controller cleanup failed: {cleanup}"),
                },
            );
            return match cleanup {
                Ok(()) => WorkerExecutionSpawnResult::RolledBack(result),
                Err(_) => {
                    let retained_state = worker_state.read().ok().map(|state| state.clone());
                    self.retain_uncertain_unconnected_controller(
                        &worker_ref,
                        handle,
                        shutdown,
                        shutdown_requested,
                        tasks,
                        worker_state,
                        workspace_client,
                        restore_operation_id,
                        workdir_attachment_statuses.clone(),
                    );
                    WorkerExecutionSpawnResult::ReconciliationRequired {
                        result,
                        worker_state: retained_state,
                        workdir_attachments: workdir_attachment_statuses,
                    }
                }
            };
        }
        #[cfg(not(feature = "ws-server"))]
        {
            let _ = bridge_context;
        }

        // Connection may retain a subscribe-time snapshot while the Controller
        // has already advanced. Return current source state, not the laggable
        // bridge cache; source sequences order this with concurrent live events.
        let connected_worker_state = handle.shared_state.snapshot();
        let workspace_id = workspace_client
            .as_ref()
            .and_then(|client| client.workspace_id().map(str::to_string));
        workers.insert(
            worker_ref.clone(),
            RuntimeWorkerExecution {
                handle,
                shutdown,
                shutdown_requested,
                tasks,
                worker_state,
                workspace_client,
                workspace_id,
                restore_operation_id,
                workdir_attachments: workdir_attachment_statuses.clone(),
                workdir_source_policy,
                workdir_runtime_owner: uuid::Uuid::now_v7().to_string(),
            },
        );

        if let Some(message) = bridge_failure {
            // A committed restore retains this exact execution and its unadmitted
            // paired bridge in the structured scope. Cleanup is not rollback.
            return WorkerExecutionSpawnResult::ReconciliationRequired {
                result: WorkerExecutionResult::errored(operation, message),
                worker_state: Some(connected_worker_state),
                workdir_attachments: workdir_attachment_statuses,
            };
        }
        WorkerExecutionSpawnResult::Connected {
            worker_state: connected_worker_state,
            workdir_attachments: workdir_attachment_statuses,
        }
    }

    // Called under the same per-Worker operation lock as connect/Stop. Each
    // candidate remains in its actual owning scope until its own cleanup proves
    // success. A failed child does not prevent joining the other Controllers.
    fn cleanup_execution_resources(
        &self,
        execution: &RuntimeWorkerExecution,
    ) -> Result<(), String> {
        let candidates = execution
            .tasks
            .cleanup_candidates
            .lock()
            .map_err(|_| "execution cleanup candidate lock is poisoned".to_string())?
            .clone();
        let mut first_failure = None;
        for candidate in candidates {
            match self.cleanup_execution_resources(&candidate) {
                Ok(()) => {
                    execution
                        .tasks
                        .cleanup_candidates
                        .lock()
                        .map_err(|_| "execution cleanup candidate lock is poisoned".to_string())?
                        .retain(|retained| !Arc::ptr_eq(retained, &candidate));
                }
                Err(message) => {
                    first_failure.get_or_insert(message);
                }
            }
        }
        let handle = execution.handle.clone();
        let shutdown_requested = execution.shutdown_requested.clone();
        let shutdown = execution.shutdown.clone();
        let tasks = execution.tasks.clone();
        let admission_timeout = self.shutdown_admission_timeout;
        let cleanup = self.run_joined_on_adapter_runtime(async move {
            tasks
                .request_shutdown(&handle, &shutdown_requested, admission_timeout)
                .await?;
            tasks.confirm_shutdown_and_join(&shutdown).await?;
            handle.delete_uncommitted_uploaded_files().map_err(|error| {
                format!("uploaded_file_cleanup_failed: {error}; stop remains retryable")
            })
        });
        if let Err(message) = cleanup {
            first_failure.get_or_insert(message);
        }
        match first_failure {
            Some(message) => Err(message),
            None => Ok(()),
        }
    }

    fn cleanup_pending_spawn_bindings(
        &self,
        worker_ref: &WorkerRef,
        pending: &PendingRuntimeSpawn,
    ) -> Result<(), String> {
        if !pending.rollback_workdirs.is_empty() {
            let materializer = self
                .working_directory_materializer
                .as_ref()
                .ok_or("fresh spawn Workdir cleanup owner unavailable")?;
            for id in pending.rollback_workdirs.iter().rev() {
                materializer
                    .cleanup_working_directory(id)
                    .map_err(|error| error.to_string())?;
            }
        }
        self.pending_spawns
            .lock()
            .map_err(|_| "fresh spawn owner lock is poisoned")?
            .remove(worker_ref);
        Ok(())
    }

    // Caller holds the adapter Worker lock through validation, Stop and cleanup.
    fn subject_delete_worker_under_lock(
        &self,
        request: &runtime_api::SubjectDeleteWorkerRequest,
        stop: Option<WorkerExecutionStopRequest>,
        canonical: Option<&crate::execution::WorkerExecutionTermination>,
    ) -> Result<WorkerExecutionResult, String> {
        let worker = WorkerRef::new(request.worker_id);
        self.validate_subject_delete_identity(request)?;
        if stop.as_ref().is_some_and(|stop| stop.worker_ref != worker) {
            return Err("Subject Stop Worker identity mismatch".into());
        }
        let canonical_result = if let Some(saved) = canonical {
            let stop = stop
                .as_ref()
                .ok_or("canonical Stop requires original child")?;
            Some(self.saved_stop_result_under_lock(stop, saved)?)
        } else {
            None
        };
        let operation_id = {
            let mut admissions = self
                .admissions
                .lock()
                .map_err(|_| "worker admission lock poisoned")?;
            let admission = admissions
                .entry(worker.clone())
                .or_insert_with(|| WorkerAdmission {
                    workspace_id: Some(request.workspace_id.clone()),
                    create_fingerprint: request.create_fingerprint.clone(),
                    deletion: None,
                    deletion_stop_operation_id: None,
                });
            admission.deletion = Some(request.clone());
            match admission.deletion_stop_operation_id {
                Some(operation_id) => {
                    if stop
                        .as_ref()
                        .is_some_and(|stop| stop.operation_id != operation_id)
                    {
                        return Err("Subject Stop child identity changed".into());
                    }
                    operation_id
                }
                None => {
                    // Reuse a completed original Stop, never retag its receipt
                    // as a newly generated deletion child. The Stop consumer
                    // below rejects replay if any replacement owner is present.
                    let retained = self
                        .completed_stops
                        .lock()
                        .map_err(|_| "stop completion receipts lock poisoned")?
                        .get(&worker)
                        .map(|receipt| receipt.stop_operation_id);
                    let operation_id = stop
                        .as_ref()
                        .map(|stop| stop.operation_id)
                        .or(retained)
                        .unwrap_or_default();
                    if retained.is_some_and(|original| original != operation_id) {
                        return Err("Subject Stop differs from retained original operation".into());
                    }
                    admission.deletion_stop_operation_id = Some(operation_id);
                    operation_id
                }
            }
        };
        let result = if let Some(result) = canonical_result {
            result
        } else {
            self.stop_worker_operation_under_lock(WorkerExecutionStopRequest {
                worker_ref: worker.clone(),
                operation_id,
            })
        };
        let result = self.reconcile_stop_cleanup_under_lock(&worker, result);
        if !result.is_accepted() {
            return Ok(result);
        }
        self.subject_reservations
            .lock()
            .map_err(|_| "Subject reservations poisoned")?
            .retain(|(saved, _), _| saved != &worker);
        self.completed_restore_failures
            .lock()
            .map_err(|_| "completed restores poisoned")?
            .remove(&worker);
        Ok(result)
    }

    // Caller holds the adapter Worker lock across receipt and cleanup checks.
    fn saved_stop_result_under_lock(
        &self,
        stop: &WorkerExecutionStopRequest,
        saved: &crate::execution::WorkerExecutionTermination,
    ) -> Result<WorkerExecutionResult, String> {
        if !saved.confirms_scope_shutdown(&stop.worker_ref, stop.operation_id) {
            return Err("invalid canonical Stop receipt".into());
        }
        // Even a same-execution live entry is not authority to reuse history.
        let has_execution = self
            .workers
            .lock()
            .map_err(|_| "worker registry poisoned")?
            .contains_key(&stop.worker_ref);
        if has_execution
            || self
                .read_termination_receipt_under_lock(&stop.worker_ref, Some(saved))?
                .as_ref()
                != Some(saved)
        {
            return Err("canonical Stop has a current execution or candidate".into());
        }
        let mut result = WorkerExecutionResult::accepted(WorkerExecutionOperation::Stop);
        result.execution_id = Some(saved.execution_id);
        result.termination = Some(saved.clone());
        Ok(result)
    }

    fn reconcile_stop_cleanup_under_lock(
        &self,
        worker: &WorkerRef,
        mut result: WorkerExecutionResult,
    ) -> WorkerExecutionResult {
        if !result.is_accepted() {
            return result;
        }
        // Scope join and factory-owned cache/artifact cleanup are independent.
        let factory = self.factory.clone();
        let stopped = worker.clone();
        if let Err(error) = self
            .run_cancellable_on_adapter_runtime(RUNTIME_TASK_TIMEOUT, async move {
                factory.reconcile_stopped_worker(&stopped).await
            })
        {
            result.outcome = crate::execution::WorkerExecutionOutcome::Errored;
            result.message = Some(error);
        }
        result
    }

    fn read_termination_receipt(
        &self,
        worker_ref: &WorkerRef,
        saved: Option<&crate::execution::WorkerExecutionTermination>,
    ) -> Result<Option<crate::execution::WorkerExecutionTermination>, String> {
        let operation = self.worker_lock(worker_ref)?;
        let _guard = operation
            .lock()
            .map_err(|_| "Worker operation lock poisoned".to_string())?;
        self.read_termination_receipt_under_lock(worker_ref, saved)
    }

    fn read_termination_receipt_under_lock(
        &self,
        worker_ref: &WorkerRef,
        saved: Option<&crate::execution::WorkerExecutionTermination>,
    ) -> Result<Option<crate::execution::WorkerExecutionTermination>, String> {
        if self
            .pending_spawns
            .lock()
            .map_err(|_| "Worker spawn registry poisoned".to_string())?
            .contains_key(worker_ref)
            || self
                .pending_restores
                .lock()
                .map_err(|_| "Worker restore registry poisoned".to_string())?
                .contains_key(worker_ref)
            || self
                .subject_reservations
                .lock()
                .map_err(|_| "Subject reservation registry poisoned".to_string())?
                .iter()
                .any(|((worker, _), reservation)| {
                    worker == worker_ref
                        && (reservation.guard.is_some()
                            || !matches!(
                                reservation.state,
                                runtime_api::SubjectReleaseState::Cancelled
                                    | runtime_api::SubjectReleaseState::Disconnected
                            ))
                })
        {
            return Ok(None);
        }
        let current_execution = self
            .workers
            .lock()
            .map_err(|_| "Worker execution registry poisoned".to_string())?
            .get(worker_ref)
            .map(|execution| execution.tasks.execution_id);
        let receipt = self
            .completed_stops
            .lock()
            .map_err(|_| "Worker termination receipts poisoned".to_string())?
            .get(worker_ref)
            .cloned();
        if let (Some(current), Some(saved)) = (&receipt, saved)
            && current != saved
        {
            return Err("retained scope termination differs from canonical Stop receipt".into());
        }
        let receipt = receipt.or_else(|| saved.cloned());
        // The positive receipt comes only from the joined scope, never from
        // absence. A Restore's new Controller cannot reuse its predecessor's end.
        Ok(receipt.filter(|receipt| current_execution.is_none_or(|id| id == receipt.execution_id)))
    }

    fn stop_worker_operation_under_lock(
        &self,
        request: WorkerExecutionStopRequest,
    ) -> WorkerExecutionResult {
        let execution = match self.workers.lock() {
            Ok(workers) => workers.get(&request.worker_ref).cloned(),
            Err(_) => {
                return WorkerExecutionResult::errored(
                    WorkerExecutionOperation::Stop,
                    "worker adapter registry lock is poisoned",
                );
            }
        };
        {
            let receipts = match self.completed_stops.lock() {
                Ok(receipts) => receipts,
                Err(_) => {
                    return WorkerExecutionResult::errored(
                        WorkerExecutionOperation::Stop,
                        "stop completion receipts lock is poisoned",
                    );
                }
            };
            if let Some(receipt) = receipts.get(&request.worker_ref)
                && receipt.confirms_scope_shutdown(&request.worker_ref, request.operation_id)
            {
                if execution.is_some()
                    || self
                        .pending_spawn_exists(&request.worker_ref)
                        .unwrap_or(true)
                    || !matches!(self.pending_restore(&request.worker_ref), Ok(None))
                {
                    return WorkerExecutionResult::rejected(
                        WorkerExecutionOperation::Stop,
                        "historical stop operation cannot target a replacement execution or candidate",
                    );
                }
                let mut result = WorkerExecutionResult::accepted(WorkerExecutionOperation::Stop);
                result.execution_id = Some(receipt.execution_id);
                result.termination = Some(receipt.clone());
                return result;
            }
        }
        let mut result =
            self.stop_worker_under_lock(&request.worker_ref, Some(request.operation_id));
        if result.termination.is_none()
            && let Some(execution) = execution
        {
            #[cfg(feature = "test-support")]
            if !result.is_accepted() {
                execution
                    .tasks
                    .report_failed_stop(&request.worker_ref, request.operation_id);
            }
            result.termination = execution
                .tasks
                .termination(&request.worker_ref, request.operation_id);
        }
        result.execution_id = result
            .termination
            .as_ref()
            .map(|termination| termination.execution_id);
        if result.is_accepted() {
            match result.termination.as_ref() {
                Some(termination)
                    if termination
                        .confirms_scope_shutdown(&request.worker_ref, request.operation_id) =>
                {
                    self.completed_stops
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .insert(request.worker_ref, termination.clone());
                }
                _ => {
                    result.outcome = crate::execution::WorkerExecutionOutcome::Errored;
                    result.message =
                        Some("actual scope termination is unproven; stop remains pending".into());
                }
            }
        }
        result
    }

    // Caller owns the per-Worker operation lock for this entire cleanup.
    fn stop_worker_under_lock(
        &self,
        worker_ref: &WorkerRef,
        operation_id: Option<crate::execution::WorkerLifecycleOperationId>,
    ) -> WorkerExecutionResult {
        let mut candidate_termination = None;
        let mut startup_stop_result = None;
        let pending_spawn = match self.pending_spawns.lock() {
            Ok(owners) => owners.get(worker_ref).cloned(),
            Err(_) => {
                return WorkerExecutionResult::errored(
                    WorkerExecutionOperation::Stop,
                    "fresh spawn owner lock is poisoned",
                );
            }
        };
        if let Some(pending) = pending_spawn.as_ref() {
            if let Err(message) = self.wait_pending_spawn(pending, Duration::from_secs(5)) {
                return WorkerExecutionResult::errored(WorkerExecutionOperation::Stop, message);
            }
            let failure = pending
                .result
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref()
                .and_then(|result| result.as_ref().err())
                .filter(|failure| failure.needs_cleanup())
                .cloned();
            if let Some(mut failure) = failure {
                let factory = self.factory.clone();
                let worker_ref = worker_ref.clone();
                let owner = pending.clone();
                if let Err(message) = self.run_joined_on_adapter_runtime(async move {
                    failure.cleanup = match factory.cleanup_failed_spawn(&worker_ref).await {
                        Ok(()) => RuntimeRestoreCleanup::Confirmed,
                        Err(RuntimeRestoreCleanupFailure::Unsupported) => failure.cleanup,
                        Err(error) => {
                            failure.cleanup_failure.get_or_insert(error);
                            RuntimeRestoreCleanup::Failed(error)
                        }
                    };
                    *owner
                        .result
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Err(failure));
                    Ok(())
                }) {
                    return WorkerExecutionResult::errored(WorkerExecutionOperation::Stop, message);
                }
            }
            let mut result = pending
                .result
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match result.as_ref() {
                Some(Ok(_)) => {
                    let controller = result.take().unwrap().unwrap_or_else(|_| unreachable!());
                    let state = Arc::new(RwLock::new(controller.handle.shared_state.snapshot()));
                    self.retain_uncertain_unconnected_controller(
                        worker_ref,
                        controller.handle,
                        controller.shutdown,
                        Arc::new(AtomicBool::new(false)),
                        RuntimeExecutionTaskScope::new(controller.controller_task),
                        state,
                        Some(controller.workspace_client),
                        None,
                        workdir_attachment_statuses(&pending.workdir_attachments),
                    );
                }
                Some(Err(failure)) if failure.needs_cleanup() => {
                    return failure.execution_result(WorkerExecutionOperation::Stop);
                }
                Some(Err(failure)) => {
                    startup_stop_result =
                        Some(failure.execution_result(WorkerExecutionOperation::Stop));
                    if failure.cleanup == RuntimeRestoreCleanup::Confirmed
                        && let Some(operation_id) = operation_id
                    {
                        // The original factory task is joined and its resource
                        // owner explicitly completed cleanup. Never derive this
                        // fact from a projected startup attachment.
                        candidate_termination = Some(
                            crate::execution::WorkerExecutionTermination::joined_startup_candidate(
                                worker_ref.clone(),
                                operation_id,
                                pending.execution_id,
                            ),
                        );
                    }
                }
                // A previous Stop transferred the Controller to its execution scope.
                None => {}
            }
        }
        let pending = match self.pending_restore(worker_ref) {
            Ok(pending) => pending,
            Err(message) => {
                return WorkerExecutionResult::errored(WorkerExecutionOperation::Stop, message);
            }
        };
        if let Some(pending) = pending {
            if let Err(message) = self.wait_pending_restore(&pending, Duration::from_secs(5)) {
                return pending.stop_failure_result(message);
            }
            if let Err(message) = self
                .retry_pending_restore_cleanup(&pending, false)
                .and_then(|()| self.wait_pending_restore(&pending, Duration::from_secs(5)))
            {
                return pending.stop_failure_result(message);
            }
            if let Some(Err(failure)) = pending
                .result
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref()
                && failure.needs_cleanup()
            {
                return failure.execution_result(WorkerExecutionOperation::Stop);
            }
            if pending.activation_started.load(Ordering::Acquire)
                && !pending.owns_prepared_candidate()
            {
                let mut activated = match pending.activated.lock() {
                    Ok(result) => result,
                    Err(_) => {
                        return WorkerExecutionResult::errored(
                            WorkerExecutionOperation::Stop,
                            "restore activation result lock is poisoned",
                        );
                    }
                };
                match activated.as_ref() {
                    Some(Ok(_)) => {
                        let controller =
                            activated.take().unwrap().unwrap_or_else(|_| unreachable!());
                        let state =
                            Arc::new(RwLock::new(controller.handle.shared_state.snapshot()));
                        self.retain_uncertain_unconnected_controller(
                            worker_ref,
                            controller.handle,
                            controller.shutdown,
                            Arc::new(AtomicBool::new(false)),
                            RuntimeExecutionTaskScope::new(controller.controller_task),
                            state,
                            Some(controller.workspace_client),
                            Some(pending.request.operation_id),
                            Vec::new(),
                        );
                    }
                    Some(Err(failure))
                        if matches!(
                            failure.cleanup,
                            RuntimeRestoreCleanup::Confirmed | RuntimeRestoreCleanup::NotNeeded
                        ) => {}
                    Some(Err(failure)) => {
                        return failure.execution_result(WorkerExecutionOperation::Stop);
                    }
                    None => {
                        return WorkerExecutionResult::errored(
                            WorkerExecutionOperation::Stop,
                            "restore activation ownership is unproven",
                        );
                    }
                }
            } else {
                if !pending.discard_started.swap(true, Ordering::AcqRel) {
                    let owner = pending.clone();
                    let task = match self.spawn_on_adapter_runtime(async move {
                        let result = owner
                            .result
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .take();
                        let cleanup = match result {
                            Some(Ok(mut candidate)) => {
                                let result = candidate.discard().await;
                                if result.is_err() {
                                    *owner
                                        .result
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner) =
                                        Some(Ok(candidate));
                                }
                                result
                            }
                            Some(Err(failure)) => {
                                let result = if matches!(
                                    failure.cleanup,
                                    RuntimeRestoreCleanup::Confirmed
                                        | RuntimeRestoreCleanup::NotNeeded
                                ) {
                                    Ok(())
                                } else {
                                    Err(RuntimeRestoreCleanupFailure::Ownership)
                                };
                                *owner
                                    .result
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                                    Some(Err(failure));
                                result
                            }
                            None => Err(RuntimeRestoreCleanupFailure::Ownership),
                        };
                        *owner
                            .discard_result
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(cleanup);
                    }) {
                        Ok(task) => task,
                        Err(message) => {
                            return WorkerExecutionResult::errored(
                                WorkerExecutionOperation::Stop,
                                message,
                            );
                        }
                    };
                    *pending.task.try_lock().expect("joined candidate task") = Some(task);
                }
                if let Err(message) = self.wait_pending_restore(&pending, Duration::from_secs(5)) {
                    return pending.stop_failure_result(message);
                }
                let cleanup = *pending
                    .discard_result
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                match cleanup {
                    Some(Ok(())) => {}
                    Some(Err(error)) => {
                        pending.discard_started.store(false, Ordering::Release);
                        return pending.stop_failure_result(error.to_string());
                    }
                    None => {
                        return WorkerExecutionResult::errored(
                            WorkerExecutionOperation::Stop,
                            "candidate discard has no completion evidence",
                        );
                    }
                }
            }
            let discarded = *pending
                .discard_result
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                == Some(Ok(()));
            let preparation = pending
                .result
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let prepared_cleanup = discarded
                && match preparation.as_ref() {
                    None => true, // The actual candidate's discard completed and joined.
                    Some(Err(failure)) => failure.cleanup == RuntimeRestoreCleanup::Confirmed,
                    Some(Ok(_)) => false,
                };
            if let Some(Err(failure)) = preparation.as_ref() {
                startup_stop_result =
                    Some(failure.execution_result(WorkerExecutionOperation::Stop));
            }
            drop(preparation);
            let activation = pending
                .activated
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let activated_cleanup = matches!(activation.as_ref(), Some(Err(failure)) if failure.cleanup == RuntimeRestoreCleanup::Confirmed);
            if let Some(Err(failure)) = activation.as_ref() {
                startup_stop_result =
                    Some(failure.execution_result(WorkerExecutionOperation::Stop));
            }
            drop(activation);
            if !pending.cleanup_only
                && (prepared_cleanup || activated_cleanup)
                && let Some(operation_id) = operation_id
            {
                candidate_termination = Some(
                    crate::execution::WorkerExecutionTermination::joined_startup_candidate(
                        worker_ref.clone(),
                        operation_id,
                        pending.execution_id,
                    ),
                );
            }
            if candidate_termination.is_none() {
                if let Err(message) = self.remove_pending_restore(worker_ref) {
                    return WorkerExecutionResult::errored(WorkerExecutionOperation::Stop, message);
                }
            }
        }
        let execution = match self.workers.lock() {
            Ok(workers) => workers.get(worker_ref).cloned(),
            Err(_) => {
                return WorkerExecutionResult::errored(
                    WorkerExecutionOperation::Stop,
                    "worker adapter registry lock is poisoned",
                );
            }
        };
        let Some(execution) = execution else {
            let mut result = startup_stop_result.unwrap_or_else(|| WorkerExecutionResult::errored(
                WorkerExecutionOperation::Stop,
                "no retained actual execution termination evidence; map absence is not shutdown proof",
            ));
            // Reconciliation alone cannot issue evidence: the original candidate
            // task must already be joined and its resource owner cleanup confirmed.
            let factory = Arc::clone(&self.factory);
            let stopped_ref = worker_ref.clone();
            if let Err(message) = self
                .run_cancellable_on_adapter_runtime(RUNTIME_TASK_TIMEOUT, async move {
                    factory.reconcile_stopped_worker(&stopped_ref).await
                })
            {
                result.message = Some(message);
                return result;
            }
            if let Some(termination) = candidate_termination {
                if let Some(pending) = pending_spawn.as_ref() {
                    if let Err(message) = self.cleanup_pending_spawn_bindings(worker_ref, pending) {
                        result.message = Some(message);
                        return result;
                    }
                }
                if let Err(message) = self.remove_pending_restore(worker_ref) {
                    result.message = Some(message);
                    return result;
                }
                result.outcome = crate::execution::WorkerExecutionOutcome::Accepted;
                result.termination = Some(termination);
            }
            return result;
        };

        let cleanup = if operation_id
            .is_some_and(|id| execution.tasks.termination(worker_ref, id).is_some())
        {
            execution
                .handle
                .delete_uncommitted_uploaded_files()
                .map(|_| ())
                .map_err(|error| format!("uploaded_file_cleanup_failed: {error}"))
        } else {
            self.cleanup_execution_resources(&execution)
        };
        if let Err(message) = cleanup {
            let mut result = startup_stop_result.clone().unwrap_or_else(|| {
                WorkerExecutionResult::errored(WorkerExecutionOperation::Stop, message.clone())
            });
            result.outcome = crate::execution::WorkerExecutionOutcome::Errored;
            result.message = Some(message);
            result.termination = operation_id
                .and_then(|operation_id| execution.tasks.termination(worker_ref, operation_id));
            return result;
        }
        if let Some(pending) = pending_spawn {
            if let Err(message) = self.cleanup_pending_spawn_bindings(worker_ref, &pending) {
                return WorkerExecutionResult::errored(WorkerExecutionOperation::Stop, message);
            }
        }
        if candidate_termination.is_some() {
            if let Err(message) = self.remove_pending_restore(worker_ref) {
                return WorkerExecutionResult::errored(WorkerExecutionOperation::Stop, message);
            }
        }
        // Capture the same operation's joined scope before committing
        // deactivation. If proof cannot be read, keep the execution owner;
        // removing it would turn a transient proof failure into lost evidence.
        #[cfg(test)]
        if let Some(operation_id) = operation_id {
            let hook = self.before_stop_proof.lock().unwrap().take();
            if let Some(hook) = hook {
                hook(&execution, operation_id);
            }
        }
        let termination = match operation_id {
            Some(operation_id) => match execution.tasks.termination(worker_ref, operation_id) {
                Some(proof) => Some(proof),
                None => {
                    return WorkerExecutionResult::errored(
                        WorkerExecutionOperation::Stop,
                        "actual scope termination is unproven; execution owner retained",
                    );
                }
            },
            None => None,
        };
        // External consumers may retain a closed handle indefinitely. Weak
        // shared-state liveness is not evidence of a published execution.
        if let Err(message) = self
            .factory
            .deactivate_stopped_controller(worker_ref, &execution.handle)
        {
            let mut result =
                WorkerExecutionResult::errored(WorkerExecutionOperation::Stop, message);
            result.termination = termination;
            return result;
        }

        match self.workers.lock() {
            Ok(mut workers) => {
                workers.remove(worker_ref);
            }
            Err(_) => {
                let mut result = WorkerExecutionResult::errored(
                    WorkerExecutionOperation::Stop,
                    "worker adapter registry lock is poisoned; cleanup commit remains retryable",
                );
                result.termination = termination;
                return result;
            }
        }
        let mut result = startup_stop_result
            .unwrap_or_else(|| WorkerExecutionResult::accepted(WorkerExecutionOperation::Stop));
        result.outcome = crate::execution::WorkerExecutionOutcome::Accepted;
        result.termination = termination;
        result
    }
}

impl<F> Drop for WorkerRuntimeExecutionBackend<F> {
    fn drop(&mut self) {
        if let Ok(mut runtime) = self.runtime.lock()
            && let Some(runtime) = runtime.take()
        {
            let _ = std::thread::spawn(move || drop(runtime)).join();
        }
    }
}

fn apply_protocol_worker_state(
    current: &Arc<RwLock<protocol::WorkerStateSnapshot>>,
    event: &mut Event,
) -> Result<bool, String> {
    let full_snapshot = matches!(event, Event::Snapshot { .. });
    let incoming = match event {
        Event::WorkerState { snapshot } => snapshot,
        Event::Snapshot { state, .. } => state,
        _ => return Ok(true),
    };
    let mut current = current
        .write()
        .map_err(|_| "worker state projection lock is poisoned".to_string())?;
    match incoming.state_sequence.cmp(&current.state_sequence) {
        std::cmp::Ordering::Greater => {
            *current = incoming.clone();
            Ok(true)
        }
        std::cmp::Ordering::Equal if *incoming != *current => Err(format!(
            "conflicting Worker state at source sequence {}",
            incoming.state_sequence
        )),
        _ => {
            // A session snapshot still carries history and other observations.
            // Keep those fields, but never replay its older state over live state.
            if full_snapshot {
                *incoming = current.clone();
            }
            Ok(full_snapshot)
        }
    }
}

#[cfg(feature = "ws-server")]
fn pending_bridge_log_events(
    streams: &mut WorkerProtocolSessionStreams,
) -> Result<Vec<Event>, String> {
    // Inspect the old lane before replacing it, so resubscription cannot erase
    // a pending loss/closure signal or facts from a preceding segment.
    let pending = streams.log_entries.len();
    let mut events = Vec::new();
    for _ in 0..pending.saturating_add(1) {
        match streams.log_entries.try_recv() {
            Ok(entry) => {
                if let Some(event) = live_log_entry_event(entry) {
                    events.push(event);
                }
            }
            Err(broadcast::error::TryRecvError::Lagged(skipped)) => {
                return Err(format!(
                    "Worker session log stream lagged by {skipped} entries"
                ));
            }
            Err(broadcast::error::TryRecvError::Closed) => {
                return Err("Worker session log stream closed".into());
            }
            Err(broadcast::error::TryRecvError::Empty) => break,
        }
    }
    Ok(events)
}

#[cfg(feature = "ws-server")]
fn resubscribe_bridge(
    resubscribe: &mut impl FnMut() -> WorkerProtocolSessionStreams,
) -> Result<WorkerProtocolSessionStreams, String> {
    let streams = resubscribe();
    if streams.events.is_closed() {
        return Err("Worker protocol event stream closed".into());
    }
    if streams.log_entries.is_closed() {
        return Err("Worker session log stream closed".into());
    }
    Ok(streams)
}

#[cfg(feature = "ws-server")]
fn publish_bridge_event(
    event: Event,
    streams: &mut WorkerProtocolSessionStreams,
    current: &Arc<RwLock<protocol::WorkerStateSnapshot>>,
    resubscribe: &mut impl FnMut() -> WorkerProtocolSessionStreams,
    publish: &mut impl FnMut(Event) -> Result<(), String>,
) -> Result<(), String> {
    let Err(failure) = publish(event.clone()) else {
        return Ok(());
    };
    let recovery = (|| {
        if streams.events.is_closed() {
            return Err("Worker protocol event stream closed".to_string());
        }
        let replacement = resubscribe_bridge(resubscribe)?;
        let pending = pending_bridge_log_events(streams)?;
        *streams = replacement;
        let mut snapshot = streams.snapshot_event.clone();
        apply_protocol_worker_state(current, &mut snapshot)?;
        // These are deliberately raw publications: recovery gets one attempt,
        // never recursively another recovery on a persistent or unknown error.
        // The owner callback refreshes its canonical fence before accepting it.
        publish(snapshot)?;
        for alert in streams.alert_snapshot.drain(..) {
            publish(Event::Alert(alert))?;
        }
        // A fresh snapshot supersedes failed current-state observations and
        // carries last_finished_submission_request_id. Historical events must
        // retain their original identity and get one retry after that snapshot.
        if !matches!(event, Event::WorkerState { .. } | Event::Snapshot { .. }) {
            publish(event)?;
        }
        for event in pending {
            publish(event)?;
        }
        Ok(())
    })();
    recovery.map_err(|error| {
        format!("Worker publication failed: {failure}; one-shot recovery failed: {error}")
    })
}

#[cfg(feature = "ws-server")]
fn publish_bridge_snapshot(
    streams: &mut WorkerProtocolSessionStreams,
    current: &Arc<RwLock<protocol::WorkerStateSnapshot>>,
    resubscribe: &mut impl FnMut() -> WorkerProtocolSessionStreams,
    publish: &mut impl FnMut(Event) -> Result<(), String>,
) -> Result<(), String> {
    let mut snapshot = streams.snapshot_event.clone();
    apply_protocol_worker_state(current, &mut snapshot)?;
    publish_bridge_event(snapshot, streams, current, resubscribe, publish)?;
    publish_bridge_alerts(streams, current, resubscribe, publish)
}

#[cfg(feature = "ws-server")]
fn publish_bridge_alerts(
    streams: &mut WorkerProtocolSessionStreams,
    current: &Arc<RwLock<protocol::WorkerStateSnapshot>>,
    resubscribe: &mut impl FnMut() -> WorkerProtocolSessionStreams,
    publish: &mut impl FnMut(Event) -> Result<(), String>,
) -> Result<(), String> {
    // Recovery replaces and drains this snapshot, so do not retain an obsolete
    // Alert batch across a successful resubscription.
    while !streams.alert_snapshot.is_empty() {
        let alert = streams.alert_snapshot.remove(0);
        publish_bridge_event(Event::Alert(alert), streams, current, resubscribe, publish)?;
    }
    Ok(())
}

#[cfg(all(test, feature = "ws-server"))]
async fn run_protocol_bridge(
    streams: WorkerProtocolSessionStreams,
    current: Arc<RwLock<protocol::WorkerStateSnapshot>>,
    freshen: impl FnMut(Event) -> Result<Event, ()>,
    resubscribe: impl FnMut() -> WorkerProtocolSessionStreams,
    publish: impl FnMut(Event) -> Result<(), String>,
    invalidate: impl FnMut(&str) -> Result<(), String>,
) {
    run_protocol_bridge_with_binding(
        streams,
        current,
        freshen,
        resubscribe,
        publish,
        invalidate,
        None,
    )
    .await;
}

#[cfg(feature = "ws-server")]
async fn run_protocol_bridge_with_binding(
    mut streams: WorkerProtocolSessionStreams,
    current: Arc<RwLock<protocol::WorkerStateSnapshot>>,
    mut freshen: impl FnMut(Event) -> Result<Event, ()>,
    mut resubscribe: impl FnMut() -> WorkerProtocolSessionStreams,
    mut publish: impl FnMut(Event) -> Result<(), String>,
    mut invalidate: impl FnMut(&str) -> Result<(), String>,
    binding: Option<Arc<RuntimeObservationBinding>>,
) {
    let result: Result<(), String> = async {
        {
            let _lease = match &binding { Some(binding) => binding.lease().await, None => None };
            if let Some(binding) = &binding { binding.synchronize(&mut streams, &current, &mut resubscribe, &mut None)?; }
        publish_bridge_alerts(&mut streams, &current, &mut resubscribe, &mut publish)?;
        }
        loop {
            tokio::select! {
                _ = async {
                    match &binding {
                        Some(binding) => binding.changed.notified().await,
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    let _lease = match &binding { Some(binding) => binding.lease().await, None => None };
                    if let Some(binding) = &binding { binding.synchronize(&mut streams, &current, &mut resubscribe, &mut None)?; }
                }
                event = streams.events.recv() => {
                    let mut event = match event {
                        Ok(event) => freshen(event).ok(),
                        Err(broadcast::error::RecvError::Lagged(_)) => None,
                        Err(broadcast::error::RecvError::Closed) => {
                            return Err("Worker protocol event stream closed".into());
                        }
                    };
                    let _lease = match &binding { Some(binding) => binding.lease().await, None => None };
                    let resnapshot = event.is_none();
                    if let Some(binding) = &binding { binding.synchronize(&mut streams, &current, &mut resubscribe, &mut event)?; }
                    if let Some(mut event) = event {
                        if apply_protocol_worker_state(&current, &mut event)? {
                            publish_bridge_event(event, &mut streams, &current, &mut resubscribe, &mut publish)?;
                        }
                    } else if resnapshot {
                        // Recover even if the last state event was lost and no
                        // future state change will arrive. The owner subscribes
                        // before reading the replacement snapshot.
                        let replacement = resubscribe_bridge(&mut resubscribe)?;
                        let pending = pending_bridge_log_events(&mut streams)?;
                        streams = replacement;
                        for event in pending {
                            publish_bridge_event(event, &mut streams, &current, &mut resubscribe, &mut publish)?;
                        }
                        publish_bridge_snapshot(&mut streams, &current, &mut resubscribe, &mut publish)?;
                    }
                }
                entry = streams.log_entries.recv() => {
                    let mut event = match entry {
                        Ok(entry) => live_log_entry_event(entry),
                        Err(broadcast::error::RecvError::Lagged(skipped)) => {
                            return Err(format!("Worker session log stream lagged by {skipped} entries"));
                        }
                        Err(broadcast::error::RecvError::Closed) => {
                            return Err("Worker session log stream closed".into());
                        }
                    };
                    let _lease = match &binding { Some(binding) => binding.lease().await, None => None };
                    if let Some(binding) = &binding { binding.synchronize(&mut streams, &current, &mut resubscribe, &mut event)?; }
                    if let Some(event) = event {
                        publish_bridge_event(event, &mut streams, &current, &mut resubscribe, &mut publish)?;
                    }
                }
            }
        }
    }.await;
    if let Err(message) = result {
        // The one-shot same-owner recovery has failed, or a stream lost
        // history/closed. No cached snapshot may remain usable after this exit.
        if let Err(error) = invalidate(&message) {
            tracing::error!(%message, %error, "Worker observation invalidation failed");
        } else {
            tracing::warn!(%message, "Worker observation bridge unavailable");
        }
    }
}

impl<F> WorkerExecutionBackend for WorkerRuntimeExecutionBackend<F>
where
    F: RuntimeWorkerFactory,
{
    fn backend_id(&self) -> &str {
        &self.backend_id
    }

    #[cfg(feature = "ws-server")]
    fn reconnect_worker(
        &self,
        request: &crate::execution::WorkerExecutionReconnectRequest,
        install: &mut dyn FnMut(
            crate::execution::WorkerLifecycleOperationId,
            protocol::WorkerStateSnapshot,
        )
            -> Result<crate::execution::WorkerExecutionContext, String>,
    ) -> Result<bool, String> {
        let lock = self.worker_lock(&request.worker_ref)?;
        let _operation = lock.lock().map_err(|_| "worker operation lock poisoned")?;
        let execution = self
            .workers
            .lock()
            .map_err(|_| "worker registry poisoned")?
            .get(&request.worker_ref)
            .cloned();
        let Some(execution) = execution else {
            return Ok(false);
        };
        let workspace = request
            .workspace_scope
            .as_ref()
            .map(|scope| scope.workspace_id.as_str());
        {
            let admissions = self
                .admissions
                .lock()
                .map_err(|_| "worker admission lock poisoned")?;
            let saved = admissions
                .get(&request.worker_ref)
                .ok_or("retained execution has no admission identity")?;
            if saved.deletion.is_some()
                || saved.workspace_id.as_deref() != workspace
                || saved.create_fingerprint != request.request.create_fingerprint
                || execution.workspace_id.as_deref() != workspace
                || request
                    .request
                    .workspace_api
                    .as_ref()
                    .map(|api| api.workspace_id.as_str())
                    != workspace
            {
                return Err("retained execution reconnect admission identity mismatch".into());
            }
        }
        let mut expected_logical = crate::runtime::logical_workdir_attachments_from_statuses(
            &execution.workdir_attachments,
            &request.request.workdir_attachments,
        );
        expected_logical.sort_by(|a, b| a.alias.cmp(&b.alias));
        let mut observed_logical = request.logical_workdir_attachments.clone();
        observed_logical.sort_by(|a, b| a.alias.cmp(&b.alias));
        let desired = request
            .logical_workdir_attachments
            .iter()
            .map(|attachment| {
                (
                    attachment.alias.clone(),
                    attachment.working_directory_id.clone(),
                )
            })
            .collect::<Vec<_>>();
        if execution.shutdown_requested.load(Ordering::Acquire)
            || execution.handle.protocol_is_closed()
            || execution.tasks.has_cleanup_candidates()?
            || expected_logical != observed_logical
            || execution.workdir_attachments != request.workdir_attachments
            || !execution.handle.workdir_attachments_conform_to(&desired)
            || self.pending_spawn_exists(&request.worker_ref)?
            || self.pending_restore(&request.worker_ref)?.is_some()
        {
            return Err("retained execution reconnect conflicts with execution resources".into());
        }
        let binding = execution
            .tasks
            .observation_binding
            .lock()
            .map_err(|_| "observation binding owner poisoned")?
            .clone()
            .ok_or("retained execution has no observation binding")?;
        let mut state = binding
            .state
            .lock()
            .map_err(|_| "observation binding poisoned")?;
        if state.failure.is_some() {
            return Err("retained execution bridge has failed".into());
        }
        let same_destination = state.context.belongs_to_runtime(&request.runtime_lifetime);
        if !same_destination && state.context.runtime_lease().is_some() {
            return Err("retained execution destination is still live".into());
        }
        if !same_destination {
            let owner = state
                .context
                .runtime_owner()
                .ok_or("retained execution has no Runtime owner")?;
            let context = install(owner, execution.handle.shared_state.snapshot())?;
            if context.worker_ref() != &request.worker_ref
                || context.runtime_owner() != Some(owner)
                || context.runtime_lease().is_none()
                || !context.belongs_to_runtime(&request.runtime_lifetime)
            {
                return Err(
                    "reconnect destination does not attest the original execution owner".into(),
                );
            }
            state.context = context;
            state.ready = false;
            binding.changed.notify_waiters();
            binding.changed.notify_one();
        }
        // No Runtime lock is held. Stop uses this same backend operation lock;
        // the bridge's acknowledgement includes checking its original log lane.
        let (state, timeout) = binding
            .settled
            .wait_timeout_while(state, Duration::from_secs(5), |state| {
                !state.ready && state.failure.is_none()
            })
            .map_err(|_| "observation binding poisoned")?;
        if timeout.timed_out() || !state.ready || state.failure.is_some() {
            return Err(
                "retained execution destination synchronization unconfirmed; resources retained"
                    .into(),
            );
        }
        Ok(true)
    }

    fn preflight_subject_delete_worker(
        &self,
        request: &runtime_api::SubjectDeleteWorkerRequest,
    ) -> Result<(), String> {
        let worker = WorkerRef::new(request.worker_id);
        let lock = self.worker_lock(&worker)?;
        let _operation = lock.lock().map_err(|_| "worker operation lock poisoned")?;
        self.validate_subject_delete_identity(request)
    }

    fn subject_delete_worker(
        &self,
        request: &runtime_api::SubjectDeleteWorkerRequest,
    ) -> Result<(), String> {
        let worker = WorkerRef::new(request.worker_id);
        let lock = self.worker_lock(&worker)?;
        let _operation = lock.lock().map_err(|_| "worker operation lock poisoned")?;
        let result = self.subject_delete_worker_under_lock(request, None, None)?;
        if result.is_accepted() {
            Ok(())
        } else {
            Err(result.message_or_default())
        }
    }

    fn fence_subject_delete_worker(
        &self,
        request: &runtime_api::SubjectDeleteWorkerRequest,
    ) -> Result<(), String> {
        let worker = WorkerRef::new(request.worker_id);
        let lock = self.worker_lock(&worker)?;
        let _operation = lock.lock().map_err(|_| "worker operation lock poisoned")?;
        self.validate_subject_delete_identity(request)?;
        self.admissions
            .lock()
            .map_err(|_| "worker admission lock poisoned")?
            .entry(worker)
            .or_insert_with(|| WorkerAdmission {
                workspace_id: Some(request.workspace_id.clone()),
                create_fingerprint: request.create_fingerprint.clone(),
                deletion: None,
                deletion_stop_operation_id: None,
            })
            .deletion = Some(request.clone());
        Ok(())
    }

    fn preflight_worker_removal(&self, worker_ref: &WorkerRef) -> Result<(), String> {
        let lock = self.worker_lock(worker_ref)?;
        let _operation = lock.lock().map_err(|_| "worker operation lock poisoned")?;
        self.confirm_worker_resources_absent_under_lock(worker_ref)
    }

    fn confirm_subject_delete_worker_absent(
        &self,
        request: &runtime_api::SubjectDeleteWorkerRequest,
    ) -> Result<(), String> {
        let worker = WorkerRef::new(request.worker_id);
        let lock = self.worker_lock(&worker)?;
        let _operation = lock.lock().map_err(|_| "worker operation lock poisoned")?;
        self.validate_subject_delete_identity(request)?;
        if self
            .runtime
            .lock()
            .map_err(|_| "adapter runtime poisoned")?
            .is_none()
        {
            return Err("execution backend is unavailable".into());
        }
        if self
            .admissions
            .lock()
            .map_err(|_| "worker admission lock poisoned")?
            .get(&worker)
            .and_then(|admission| admission.deletion.as_ref())
            != Some(request)
        {
            return Err("exact Subject admission fence required".into());
        }
        self.confirm_worker_resources_absent_under_lock(&worker)
    }

    fn subject_delete_worker_stop(
        &self,
        request: &runtime_api::SubjectDeleteWorkerRequest,
        stop: WorkerExecutionStopRequest,
        canonical: Option<&crate::execution::WorkerExecutionTermination>,
    ) -> Result<WorkerExecutionResult, String> {
        let worker = WorkerRef::new(request.worker_id);
        let lock = self.worker_lock(&worker)?;
        let _operation = lock.lock().map_err(|_| "worker operation lock poisoned")?;
        self.subject_delete_worker_under_lock(request, Some(stop), canonical)
    }

    fn recover_subject_create(
        &self,
        request: &runtime_api::SubjectCreateRecoveryRequest,
    ) -> Result<(), String> {
        let worker_ref = WorkerRef::new(request.worker_id);
        let lock = self.worker_lock(&worker_ref)?;
        let _operation = lock.lock().map_err(|_| "worker operation lock poisoned")?;
        if self
            .runtime
            .lock()
            .map_err(|_| "adapter runtime poisoned")?
            .is_none()
        {
            return Err("execution backend is unavailable".into());
        }
        if self.pending_spawn_exists(&worker_ref)? {
            return Err("Subject create fresh spawn still owns resources".into());
        }
        if self
            .pending_restores
            .lock()
            .map_err(|_| "restore registry poisoned")?
            .contains_key(&worker_ref)
        {
            return Err("Subject create has a pending execution candidate".into());
        }
        if self
            .workers
            .lock()
            .map_err(|_| "worker registry poisoned")?
            .contains_key(&worker_ref)
        {
            // Even a closed protocol or stopped snapshot is residual execution,
            // not absence. Recovery does not stop or remove anything.
            return Err("Subject create execution is still present".into());
        }
        Ok(())
    }

    fn subject_release(
        &self,
        request: &runtime_api::SubjectReleaseRequest,
    ) -> Result<runtime_api::SubjectReleaseResponse, String> {
        use runtime_api::{SubjectReleaseAction as Action, SubjectReleaseState as State};
        let worker_ref = WorkerRef::new(request.worker_id);
        let lock = self.worker_lock(&worker_ref)?;
        let _operation = lock.lock().map_err(|_| "worker operation lock poisoned")?;
        let mut reservations = self
            .subject_reservations
            .lock()
            .map_err(|_| "Subject reservation registry poisoned")?;
        let key = (worker_ref.clone(), request.operation_id.clone());
        if let Some(saved) = reservations.get(&key) {
            if saved.request.operation_id != request.operation_id
                || saved.request.binding_id != request.binding_id
                || saved.request.workspace_id != request.workspace_id
            {
                return Err("Worker has another retained Subject release operation".into());
            }
        } else {
            if request.action == Action::Cancel {
                // Runtime has a durable admission intent, but no Controller reservation may
                // have been acquired (or this is a new process). Under the same Worker op
                // lock there is no late local Reserve left to publish. Retain a terminal
                // cancellation receipt so an old Reserve can never rearm this identity.
                reservations.insert(
                    key,
                    SubjectControllerReservation {
                        request: request.clone(),
                        guard: None,
                        state: State::Cancelled,
                    },
                );
                return Ok(runtime_api::SubjectReleaseResponse {
                    recording_scope: None,
                    operation_id: request.operation_id.clone(),
                    binding_id: request.binding_id.clone(),
                    state: State::Cancelled,
                });
            }
            if request.action != Action::Reserve {
                return Err(
                    "Subject reservation is missing; no status-based recovery is allowed".into(),
                );
            }
            if reservations.iter().any(|((worker, _), saved)| {
                *worker == worker_ref && saved.state != State::Cancelled
            }) {
                return Err("Worker has another active Subject reservation".into());
            }
            if self
                .pending_restores
                .lock()
                .map_err(|_| "restore registry poisoned")?
                .contains_key(&worker_ref)
            {
                return Err("Subject Controller restore is unresolved".into());
            }
            let workers = self
                .workers
                .lock()
                .map_err(|_| "worker registry poisoned")?;
            let execution = workers
                .get(&worker_ref)
                .ok_or("Subject Controller is unavailable")?;
            if execution.workspace_id.as_deref() != Some(request.workspace_id.as_str())
                || execution.shutdown_requested.load(Ordering::Acquire)
                || execution.handle.protocol_is_closed()
            {
                return Err("Subject Controller is unavailable or Workspace mismatched".into());
            }
            let handle = execution.handle.clone();
            drop(workers);
            let guard =
                self.run_on_adapter_runtime(async move { handle.reserve_subject_release().await })?;
            reservations.insert(
                key.clone(),
                SubjectControllerReservation {
                    request: request.clone(),
                    guard: Some(guard),
                    state: State::Reserved,
                },
            );
        }
        let saved = reservations.get_mut(&key).expect("reservation inserted");
        match (request.action, saved.state) {
            (Action::Reserve, State::Reserved) => {
                if saved.guard.is_none() {
                    return Err("Controller reservation missing".into());
                }
                let workers = self
                    .workers
                    .lock()
                    .map_err(|_| "worker registry poisoned")?;
                let execution = workers
                    .get(&worker_ref)
                    .ok_or("Subject Controller is unavailable")?;
                if execution.shutdown_requested.load(Ordering::Acquire)
                    || execution.handle.protocol_is_closed()
                {
                    return Err("Subject Controller reservation is no longer live".into());
                }
            }
            (Action::Reserve, State::Disconnected) => {}
            (Action::Disconnect, State::Reserved) => {
                saved
                    .guard
                    .as_mut()
                    .ok_or("Controller reservation missing")?
                    .commit_disconnect()?;
                // The Controller's permanent mutation fence is now committed;
                // the temporary quiescence lease no longer owns a live handoff.
                saved.guard.take();
                saved.state = State::Disconnected;
            }
            (Action::Disconnect, State::Disconnected) | (Action::Cancel, State::Cancelled) => {}
            (Action::Cancel, State::Reserved) => {
                saved.guard.take();
                saved.state = State::Cancelled;
            }
            _ => {
                return Err(
                    "Subject release operation already reached a different terminal state".into(),
                );
            }
        }
        Ok(runtime_api::SubjectReleaseResponse {
            recording_scope: None,
            operation_id: request.operation_id.clone(),
            binding_id: request.binding_id.clone(),
            state: saved.state,
        })
    }

    fn fetch_workspace_config(
        &self,
        request: WorkspaceConfigFetchRequest,
    ) -> Result<WorkspaceConfigFetchResult, String> {
        let factory = self.factory.clone();
        self.run_on_adapter_runtime(async move { factory.fetch_workspace_config(request).await })
    }

    fn worker_session(
        &self,
        request: WorkerSessionObservationRequest,
    ) -> runtime_api::WorkerSessionAvailability {
        let unavailable = |message: String| runtime_api::WorkerSessionAvailability::Unavailable {
            reason: runtime_api::WorkerSessionUnavailableReason::StorageUnavailable,
            message,
        };
        let operation_lock = match self.worker_lock(&request.worker_ref) {
            Ok(lock) => lock,
            Err(message) => return unavailable(message),
        };
        let _operation_guard = match operation_lock.lock() {
            Ok(guard) => guard,
            Err(_) => return unavailable("worker operation lock is poisoned".to_string()),
        };
        let execution = match self.workers.lock() {
            Ok(workers) => workers.get(&request.worker_ref).cloned(),
            Err(_) => return unavailable("worker adapter registry lock is poisoned".to_string()),
        };
        if let Some(execution) = execution {
            // Match protocol attach against the same actual Controller, without
            // holding the registry lock across validation or retained reads.
            match self.validate_protocol_execution_under_lock(&request.worker_ref, &execution) {
                Ok(()) => return runtime_api::WorkerSessionAvailability::LiveProtocol,
                Err(error)
                    if error.outcome == crate::execution::WorkerExecutionOutcome::Errored =>
                {
                    return unavailable(error.message.unwrap_or_else(|| {
                        "Worker protocol availability could not be checked".to_string()
                    }));
                }
                // Closed or pending executions can still expose canonical
                // read-only history, but must not advertise a live endpoint.
                Err(_) => {}
            }
        }

        match self.factory.retained_session_snapshot(&request.worker_ref) {
            Ok(retained) => runtime_api::WorkerSessionAvailability::RetainedSnapshot {
                identity: runtime_api::RetainedSessionIdentity {
                    session_id: retained.identity.session_id,
                    segment_id: retained.identity.segment_id,
                    entry_count: retained.identity.entry_count,
                },
                snapshot: retained.snapshot,
            },
            Err(error) => {
                let reason = match error {
                    session_store::RetainedSnapshotReadError::RetentionMissing => {
                        runtime_api::WorkerSessionUnavailableReason::RetentionMissing
                    }
                    session_store::RetainedSnapshotReadError::ActivePointerMissing => {
                        runtime_api::WorkerSessionUnavailableReason::ActivePointerMissing
                    }
                    session_store::RetainedSnapshotReadError::MigrationRequired => {
                        runtime_api::WorkerSessionUnavailableReason::MigrationRequired
                    }
                    session_store::RetainedSnapshotReadError::CorruptLog => {
                        runtime_api::WorkerSessionUnavailableReason::CorruptLog
                    }
                    session_store::RetainedSnapshotReadError::StorageUnavailable => {
                        runtime_api::WorkerSessionUnavailableReason::StorageUnavailable
                    }
                    session_store::RetainedSnapshotReadError::SnapshotTooLarge => {
                        runtime_api::WorkerSessionUnavailableReason::SnapshotTooLarge
                    }
                };
                runtime_api::WorkerSessionAvailability::Unavailable {
                    reason,
                    message: error.to_string(),
                }
            }
        }
    }

    fn worker_session_history(
        &self,
        request: crate::execution::WorkerSessionHistoryRequest,
    ) -> runtime_api::WorkerSessionHistoryAvailability {
        match self.factory.retained_session_history_page(
            &request.worker_ref,
            request.cursor.as_deref(),
            request.limit,
        ) {
            Ok(page) => runtime_api::WorkerSessionHistoryAvailability::Page { page },
            Err(error) => {
                let reason = match error {
                    session_store::RetainedHistoryReadError::RetentionMissing => {
                        runtime_api::WorkerSessionHistoryUnavailableReason::RetentionMissing
                    }
                    session_store::RetainedHistoryReadError::ActivePointerMissing => {
                        runtime_api::WorkerSessionHistoryUnavailableReason::ActivePointerMissing
                    }
                    session_store::RetainedHistoryReadError::MigrationRequired => {
                        runtime_api::WorkerSessionHistoryUnavailableReason::MigrationRequired
                    }
                    session_store::RetainedHistoryReadError::CorruptLog => {
                        runtime_api::WorkerSessionHistoryUnavailableReason::CorruptLog
                    }
                    session_store::RetainedHistoryReadError::StorageUnavailable => {
                        runtime_api::WorkerSessionHistoryUnavailableReason::StorageUnavailable
                    }
                    session_store::RetainedHistoryReadError::InvalidCursor => {
                        runtime_api::WorkerSessionHistoryUnavailableReason::InvalidCursor
                    }
                    session_store::RetainedHistoryReadError::ResourceLimit => {
                        runtime_api::WorkerSessionHistoryUnavailableReason::ResourceLimit
                    }
                };
                runtime_api::WorkerSessionHistoryAvailability::Unavailable {
                    reason,
                    message: error.to_string(),
                }
            }
        }
    }

    fn worker_session_attachment(
        &self,
        request: crate::execution::WorkerSessionAttachmentRequest,
    ) -> Result<session_store::RetainedSessionAttachment, session_store::RetainedAttachmentReadError>
    {
        let operation_lock = self
            .worker_lock(&request.worker_ref)
            .map_err(|_| session_store::RetainedAttachmentReadError::StorageUnavailable)?;
        let _operation_guard = operation_lock
            .lock()
            .map_err(|_| session_store::RetainedAttachmentReadError::StorageUnavailable)?;
        let live = self
            .workers
            .lock()
            .map_err(|_| session_store::RetainedAttachmentReadError::StorageUnavailable)?
            .get(&request.worker_ref)
            .map(|execution| execution.handle.clone());
        if let Some(handle) = live {
            match handle.session_attachment(
                &request.session_id,
                &request.attachment_id,
                10 * 1024 * 1024,
            ) {
                Ok(attachment) => return Ok(attachment),
                Err(session_store::RetainedAttachmentReadError::SessionMismatch)
                | Err(session_store::RetainedAttachmentReadError::NotFound) => {}
                Err(error) => return Err(error),
            }
        }
        self.factory.retained_session_attachment(
            &request.worker_ref,
            &request.session_id,
            &request.attachment_id,
        )
    }

    fn observe_workspace_prompt_projection(
        &self,
        projection: worker::WorkspacePromptProjection,
    ) -> Result<(), String> {
        self.factory.observe_workspace_prompt_projection(projection)
    }

    fn create_working_directory(
        &self,
        request: &WorkingDirectoryRequest,
    ) -> Result<WorkingDirectoryStatus, WorkingDirectoryDiagnostic> {
        let Some(materializer) = self.working_directory_materializer.as_ref() else {
            return Err(WorkingDirectoryDiagnostic::rejected(
                "working_directory_materializer_unavailable",
                "working directory materialization requested, but no materializer is configured for this runtime backend",
            ));
        };
        Ok(materializer.create(request)?.status())
    }

    fn authorize_working_directory_repository_access(
        &self,
        request: &WorkingDirectoryRepositoryAccessRequest,
    ) -> Result<(), WorkingDirectoryDiagnostic> {
        let materializer = self.working_directory_materializer.as_ref().ok_or_else(|| {
            WorkingDirectoryDiagnostic::rejected(
                "working_directory_materializer_unavailable",
                "working directory Repository access requested, but no materializer is configured for this runtime backend",
            )
        })?;
        materializer.authorize_repository_access(request)
    }

    fn publish_repository_source(
        &self,
        request: &crate::catalog::RepositoryPublicationRequest,
    ) -> Result<crate::catalog::RepositoryPublicationResult, WorkingDirectoryDiagnostic> {
        let denied = |message| {
            WorkingDirectoryDiagnostic::rejected("repository_publication_unavailable", message)
        };
        let materializer = self
            .working_directory_materializer
            .as_ref()
            .ok_or_else(|| denied("Repository materializer unavailable".to_string()))?;
        let worker = WorkerRef::try_from(&request.binding.worker)
            .map_err(|_| denied("Publication Worker identity invalid".to_string()))?;
        let lock = self.worker_lock(&worker).map_err(denied)?;
        let _operation = lock
            .try_lock()
            .map_err(|_| denied("Worker backend operation busy".to_string()))?;
        let execution = self
            .workers
            .lock()
            .map_err(|_| denied("Worker registry unavailable".to_string()))?
            .get(&worker)
            .cloned()
            .ok_or_else(|| denied("Publication Worker is not live".to_string()))?;
        if execution.workspace_id.as_deref() != Some(request.binding.workspace_id.as_str())
            || execution.shutdown_requested.load(Ordering::Acquire)
            || execution.handle.protocol_is_closed()
        {
            return Err(denied(
                "Publication live Worker or attachment mismatch".to_string(),
            ));
        }
        let handle = execution.handle.clone();
        let alias = request.binding.alias.clone();
        let exclusive = self
            .run_joined_on_adapter_runtime(async move {
                tokio::time::timeout(
                    Duration::from_secs(10),
                    handle.reserve_workdir_publication(&alias),
                )
                .await
                .map_err(|_| "Workdir exclusion observation timed out".to_string())?
                .map_err(|_| "Workdir has conflicting operations or commands".to_string())
            })
            .map_err(denied)?;
        let local_matches = execution.workdir_attachments.iter().any(|attachment| {
            attachment.alias == request.binding.alias
                && attachment.working_directory.summary.working_directory_id
                    == request.binding.working_directory_id
        });
        if execution.shutdown_requested.load(Ordering::Acquire)
            || execution.handle.protocol_is_closed()
            || !exclusive.matches_attachment_source(
                &request.binding.working_directory_id,
                &request.binding.connection_id,
                local_matches,
            )
        {
            return Err(denied(
                "Publication reserved Workdir source mismatch".to_string(),
            ));
        }
        let result = materializer.publish_repository_source(request);
        drop(exclusive);
        result
    }

    fn observe_repository_ref(
        &self,
        request: &RepositoryRefObservationRequest,
    ) -> Result<RepositoryRefObservation, WorkingDirectoryDiagnostic> {
        let materializer = self.working_directory_materializer.as_ref().ok_or_else(|| {
            WorkingDirectoryDiagnostic::for_reason(workdir::management_failure::WorkdirManagementReason::RefProviderUnavailable,
                "Repository ref observation requested, but no materializer is configured for this Runtime backend",
            )
        })?;
        materializer.observe_repository_ref(request)
    }

    fn list_working_directories(&self) -> Vec<WorkingDirectoryStatus> {
        self.working_directory_materializer
            .as_ref()
            .and_then(|materializer| materializer.list_working_directories().ok())
            .unwrap_or_default()
    }

    fn working_directory(
        &self,
        working_directory_id: &str,
    ) -> Result<WorkingDirectoryStatus, WorkingDirectoryDiagnostic> {
        let Some(materializer) = self.working_directory_materializer.as_ref() else {
            return Err(WorkingDirectoryDiagnostic::rejected(
                "working_directory_materializer_unavailable",
                "working directory lookup requested, but no materializer is configured for this runtime backend",
            ));
        };
        materializer.working_directory_status(working_directory_id)
    }

    fn open_prepared_workdir_session(
        &self,
        prepared: &workdir::http::PreparedWorkdirSessionBinding,
    ) -> Result<WorkdirSessionHandle, WorkingDirectoryDiagnostic> {
        self.open_profile_workdir_session(&prepared.working_directory_id, &prepared.source_policy)
    }

    fn open_profile_workdir_session(
        &self,
        id: &str,
        policy: &workdir::http::ProviderWorkdirSourcePolicy,
    ) -> Result<WorkdirSessionHandle, WorkingDirectoryDiagnostic> {
        let reject = |message: &str| {
            WorkingDirectoryDiagnostic::rejected("provider_source_policy_invalid", message)
        };
        if policy.authority_id.trim().is_empty() {
            return Err(reject("source authority is missing"));
        }
        let materializer = self
            .working_directory_materializer
            .as_ref()
            .ok_or_else(|| reject("provider materializer is unavailable"))?;
        let binding = materializer.bind_working_directory(id, None)?;
        let resolve = |rules: &[workdir::WorkdirToolScopeRule]| -> Result<Vec<manifest::ScopeRule>, WorkingDirectoryDiagnostic> {
            rules.iter().map(|rule| {
                // FsPath may express host paths elsewhere. This boundary accepts
                // only normalized attachment-relative Profile intent coordinates.
                if Path::new(rule.target.as_str()).is_absolute() || Path::new(rule.target.as_str()).components().any(|part| matches!(part, std::path::Component::ParentDir)) { return Err(reject("Profile rule escapes Workdir coordinates")); }
                let relative = workdir::WorkdirPath::new(rule.target.as_str()).map_err(|_| reject("Profile rule is not Workdir-relative"))?;
                Ok(manifest::ScopeRule {
                    target: binding.root().join(relative.as_str()),
                    permission: match rule.permission { workdir::WorkdirToolScopePermission::Read => manifest::Permission::Read, workdir::WorkdirToolScopePermission::Write => manifest::Permission::Write },
                    recursive: rule.recursive,
                    symlink_policy: rule.symlink_policy,
                })
            }).collect()
        };
        let config = manifest::ScopeConfig {
            allow: resolve(&policy.allow)?,
            deny: resolve(&policy.deny)?,
        };
        let scope = if config.allow.is_empty() {
            manifest::Scope::empty()
        } else {
            manifest::Scope::from_config(&config)
                .map_err(|_| reject("provider cannot resolve Profile scope"))?
        };
        // This factory owns the real policy and materializer leases. Worker-facing
        // local filesystem authority remains absent for logical attachments.
        let scope = manifest::SharedScope::new(scope);
        Ok(runtime_operation_workdir_session(
            &binding,
            scope,
            policy.capabilities,
        ))
    }

    fn open_workdir_observation_session(
        &self,
        id: &str,
    ) -> Result<WorkdirSessionHandle, workdir::WorkdirError> {
        use workdir::{WorkdirError, WorkdirFailureReason};
        let materializer = self
            .working_directory_materializer
            .as_ref()
            .ok_or_else(|| {
                WorkdirError::UnsupportedOperation("read-only Workdir observation".into())
            })?;
        let observation = materializer.bind_working_directory_for_observation(id)?;
        let scope =
            runtime_attachment_scope(&observation.root, WorkdirSessionCapabilities::READ_ONLY)
                .map_err(|_| {
                    WorkdirError::Unavailable("Workdir observation scope is unavailable".into())
                        .with_failure_reason(WorkdirFailureReason::SessionOpenFailed)
                })?;
        Ok(Arc::new(
            LocalWorkdirSession::materialized_bound_with_environment(
                Workdir::new(id),
                observation.root.clone(),
                observation.root,
                scope,
                WorkdirSessionCapabilities::READ_ONLY,
                BTreeMap::new(),
                vec![observation.lease],
            ),
        ))
    }

    fn open_workdir_session(
        &self,
        working_directory_id: &str,
    ) -> Result<WorkdirSessionHandle, WorkingDirectoryDiagnostic> {
        let Some(materializer) = self.working_directory_materializer.as_ref() else {
            return Err(WorkingDirectoryDiagnostic::rejected(
                "working_directory_materializer_unavailable",
                "Workdir session requested, but no materializer is configured for this runtime backend",
            ));
        };
        let binding = materializer.bind_working_directory(working_directory_id, None)?;
        let scope = manifest::Scope::writable(binding.root()).map_err(|error| {
            WorkingDirectoryDiagnostic::rejected(
                "workdir_session_scope_invalid",
                format!("failed to create Workdir session scope: {error}"),
            )
        })?;
        let scope = manifest::SharedScope::new(scope);
        Ok(runtime_operation_workdir_session(
            &binding,
            scope,
            WorkdirSessionCapabilities::ALL,
        ))
    }

    fn cleanup_working_directory(
        &self,
        working_directory_id: &str,
    ) -> Result<WorkingDirectoryStatus, WorkingDirectoryDiagnostic> {
        let Some(materializer) = self.working_directory_materializer.as_ref() else {
            return Err(WorkingDirectoryDiagnostic::rejected(
                "working_directory_materializer_unavailable",
                "working directory cleanup requested, but no materializer is configured for this runtime backend",
            ));
        };
        materializer.cleanup_working_directory(working_directory_id)
    }

    fn discard_partial_working_directory(
        &self,
        working_directory_id: &str,
    ) -> Result<WorkingDirectoryStatus, WorkingDirectoryDiagnostic> {
        let Some(materializer) = self.working_directory_materializer.as_ref() else {
            return Err(WorkingDirectoryDiagnostic::rejected(
                "working_directory_materializer_unavailable",
                "working directory cleanup requested, but no materializer is configured for this runtime backend",
            ));
        };
        materializer.discard_partial_working_directory(working_directory_id)
    }

    fn spawn_worker(&self, request: WorkerExecutionSpawnRequest) -> WorkerExecutionSpawnResult {
        let operation_lock = match self.worker_lock(&request.worker_ref) {
            Ok(lock) => lock,
            Err(message) => {
                return WorkerExecutionSpawnResult::Rejected(WorkerExecutionResult::errored(
                    WorkerExecutionOperation::Spawn,
                    message,
                ));
            }
        };
        let _operation_guard = match operation_lock.lock() {
            Ok(guard) => guard,
            Err(_) => {
                let message = "worker operation lock is poisoned".to_string();
                return WorkerExecutionSpawnResult::Rejected(WorkerExecutionResult::errored(
                    WorkerExecutionOperation::Spawn,
                    message,
                ));
            }
        };
        if let Err(message) = self.admit_worker(
            &request.worker_ref,
            request
                .workspace_scope
                .as_ref()
                .map(|scope| scope.workspace_id.as_str()),
            &request.request.create_fingerprint,
        ) {
            return WorkerExecutionSpawnResult::Rejected(WorkerExecutionResult::rejected(
                WorkerExecutionOperation::Spawn,
                message,
            ));
        }
        match self.pending_restore(&request.worker_ref) {
            Ok(None) => {}
            Ok(Some(_)) => {
                return WorkerExecutionSpawnResult::Rejected(WorkerExecutionResult::busy(
                    WorkerExecutionOperation::Spawn,
                    "Worker restore still owns pending resources",
                ));
            }
            Err(message) => {
                return WorkerExecutionSpawnResult::Rejected(WorkerExecutionResult::errored(
                    WorkerExecutionOperation::Spawn,
                    message,
                ));
            }
        }
        let workers = match self.workers.lock() {
            Ok(workers) => workers,
            Err(_) => {
                return WorkerExecutionSpawnResult::Rejected(WorkerExecutionResult::errored(
                    WorkerExecutionOperation::Spawn,
                    "worker adapter registry lock is poisoned",
                ));
            }
        };
        if workers.contains_key(&request.worker_ref) {
            return WorkerExecutionSpawnResult::Rejected(WorkerExecutionResult::busy(
                WorkerExecutionOperation::Spawn,
                "Worker is already connected to execution backend",
            ));
        }
        drop(workers);

        let mut request = request;
        let runtime_claims = request
            .request
            .workdir_attachments
            .iter()
            .filter(|claim| claim.provider.is_runtime())
            .cloned()
            .collect::<Vec<_>>();
        let Some(materializer) = self.working_directory_materializer.as_ref().or_else(|| {
            (request.request.workdir_attachment_requests.is_empty() && runtime_claims.is_empty())
                .then_some(())
                .and(None)
        }) else {
            if request.request.workdir_attachment_requests.is_empty() && runtime_claims.is_empty() {
                // No provider is needed for a Workdir-less Worker.
                let bridge_context = request.context.clone();
                let worker_ref = request.worker_ref.clone();
                let spawn_result = self.spawn_controller_retained(request, Vec::new());
                let controller = match spawn_result {
                    Ok(Ok(controller)) => controller,
                    Ok(Err(failure)) => {
                        return WorkerExecutionSpawnResult::Errored(
                            failure.execution_result(WorkerExecutionOperation::Spawn),
                        );
                    }
                    Err(result) => return result,
                };
                return self.connect_handle(
                    WorkerExecutionOperation::Spawn,
                    worker_ref,
                    bridge_context,
                    controller.handle,
                    controller.shutdown,
                    controller.controller_task,
                    None,
                    Vec::new(),
                    Some(controller.workspace_client),
                    controller.restore_streams,
                    controller.workdir_source_policy,
                );
            }
            return WorkerExecutionSpawnResult::Rejected(WorkerExecutionResult::rejected(
                WorkerExecutionOperation::Spawn,
                "Workdir attachments were requested, but no materializer is configured for this Runtime backend",
            ));
        };
        let mut rollback_workdirs: Vec<String> = Vec::new();
        for attachment in request.request.workdir_attachment_requests.clone() {
            if request.workdir_attachments.contains_key(&attachment.alias) {
                let message = format!("duplicate Workdir attachment alias `{}`", attachment.alias);
                if let Err(result) = rollback_materialized_spawn_workdirs(
                    materializer.as_ref(),
                    &request.workdir_attachments,
                    &rollback_workdirs,
                    &workdir_spawn_rejection(message.clone()),
                ) {
                    return result;
                }
                return WorkerExecutionSpawnResult::Rejected(workdir_spawn_rejection(message));
            }
            match materializer.materialize(&request.worker_ref, &attachment.working_directory) {
                Ok(binding) => {
                    rollback_workdirs.push(binding.working_directory.id.clone());
                    request
                        .workdir_attachments
                        .insert(attachment.alias, binding);
                }
                Err(error) => {
                    let message = error.to_string();
                    if let Err(result) = rollback_materialized_spawn_workdirs(
                        materializer.as_ref(),
                        &request.workdir_attachments,
                        &rollback_workdirs,
                        &workdir_spawn_rejection(message.clone()),
                    ) {
                        return result;
                    }
                    return WorkerExecutionSpawnResult::Rejected(workdir_spawn_rejection(message));
                }
            }
        }
        for attachment in runtime_claims {
            if request.workdir_attachments.contains_key(&attachment.alias) {
                let message = format!("duplicate Workdir attachment alias `{}`", attachment.alias);
                if let Err(result) = rollback_materialized_spawn_workdirs(
                    materializer.as_ref(),
                    &request.workdir_attachments,
                    &rollback_workdirs,
                    &workdir_spawn_rejection(message.clone()),
                ) {
                    return result;
                }
                return WorkerExecutionSpawnResult::Rejected(workdir_spawn_rejection(message));
            }
            match materializer.bind_working_directory(
                &attachment.working_directory_id,
                attachment.relative_cwd.as_deref(),
            ) {
                Ok(binding) => {
                    request
                        .workdir_attachments
                        .insert(attachment.alias, binding);
                }
                Err(error) => {
                    let message = error.to_string();
                    if let Err(result) = rollback_materialized_spawn_workdirs(
                        materializer.as_ref(),
                        &request.workdir_attachments,
                        &rollback_workdirs,
                        &workdir_spawn_rejection(message.clone()),
                    ) {
                        return result;
                    }
                    return WorkerExecutionSpawnResult::Rejected(workdir_spawn_rejection(message));
                }
            }
        }
        let workdir_attachments = request.workdir_attachments.clone();

        let bridge_context = request.context.clone();
        let worker_ref = request.worker_ref.clone();
        let spawn_result = self.spawn_controller_retained(request, rollback_workdirs.clone());

        let controller = match spawn_result {
            Ok(Ok(controller)) => controller,
            Ok(Err(failure)) => {
                let result = failure.execution_result(WorkerExecutionOperation::Spawn);
                if let Err(cleanup) = rollback_materialized_spawn_workdirs(
                    materializer.as_ref(),
                    &workdir_attachments,
                    &rollback_workdirs,
                    &result,
                ) {
                    return cleanup;
                }
                return WorkerExecutionSpawnResult::Errored(result);
            }
            // The retained owner, not the timed-out caller, owns these bindings.
            Err(result) => return result,
        };

        self.connect_handle(
            WorkerExecutionOperation::Spawn,
            worker_ref,
            bridge_context,
            controller.handle,
            controller.shutdown,
            controller.controller_task,
            None,
            workdir_attachment_statuses(&workdir_attachments),
            Some(controller.workspace_client),
            controller.restore_streams,
            controller.workdir_source_policy,
        )
    }

    fn preflight_restore(
        &self,
        request: &WorkerExecutionRestoreRequest,
    ) -> Result<(), WorkerExecutionResult> {
        let operation_lock = match self.worker_lock(&request.worker_ref) {
            Ok(lock) => lock,
            Err(message) => {
                return Err(WorkerExecutionResult::errored(
                    WorkerExecutionOperation::Restore,
                    message,
                ));
            }
        };
        let _operation_guard = match operation_lock.lock() {
            Ok(guard) => guard,
            Err(_) => {
                let message = "worker operation lock is poisoned".to_string();
                return Err(WorkerExecutionResult::errored(
                    WorkerExecutionOperation::Restore,
                    message,
                ));
            }
        };
        self.ensure_not_subject_deleted(&request.worker_ref)
            .map_err(|message| {
                WorkerExecutionResult::rejected(WorkerExecutionOperation::Restore, message)
            })?;
        if self
            .pending_restore(&request.worker_ref)
            .map_err(|message| {
                WorkerExecutionResult::errored(WorkerExecutionOperation::Restore, message)
            })?
            .is_some()
        {
            return Err(WorkerExecutionResult::busy(
                WorkerExecutionOperation::Restore,
                "Worker restore still owns pending resources",
            ));
        }
        let workers = self.workers.lock().map_err(|_| {
            WorkerExecutionResult::errored(
                WorkerExecutionOperation::Restore,
                "worker adapter registry lock is poisoned",
            )
        })?;
        if let Some(existing) = workers.get(&request.worker_ref) {
            let result = WorkerExecutionResult::busy(
                WorkerExecutionOperation::Restore,
                "Worker execution resources are still owned; if shutdown was requested, issue a fresh Stop to reclaim that owner before Restore",
            );
            if existing.shutdown_requested.load(Ordering::Acquire)
                || existing.tasks.has_cleanup_candidates().map_err(|message| {
                    WorkerExecutionResult::errored(WorkerExecutionOperation::Restore, message)
                })?
            {
                return Err(result);
            }
            let snapshot = existing
                .worker_state
                .read()
                .map_err(|_| {
                    WorkerExecutionResult::errored(
                        WorkerExecutionOperation::Restore,
                        "worker state lock is poisoned",
                    )
                })?
                .clone();
            // Read-only AlreadyConnected evidence. The Runtime may accept this
            // exact restore without journaling or replacing the current owner.
            return Err(result.with_worker_state(snapshot));
        }
        drop(workers);

        self.preflight_restore_inputs(request)
    }

    fn completed_restore_failure(
        &self,
        operation_id: crate::execution::WorkerLifecycleOperationId,
        worker_ref: &WorkerRef,
    ) -> Option<WorkerExecutionSpawnResult> {
        let completed = self
            .completed_restore_failures
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (completed_id, failure) = completed.get(worker_ref)?;
        if *completed_id != operation_id {
            return None;
        }
        let result = failure.execution_result(WorkerExecutionOperation::Restore);
        Some(if failure.cleanup == RuntimeRestoreCleanup::NotNeeded {
            WorkerExecutionSpawnResult::Rejected(result)
        } else {
            WorkerExecutionSpawnResult::RolledBack(result)
        })
    }

    fn restore_worker(
        &self,
        mut request: WorkerExecutionRestoreRequest,
    ) -> WorkerExecutionSpawnResult {
        let operation_lock = match self.worker_lock(&request.worker_ref) {
            Ok(lock) => lock,
            Err(message) => {
                return WorkerExecutionSpawnResult::Rejected(WorkerExecutionResult::errored(
                    WorkerExecutionOperation::Restore,
                    message,
                ));
            }
        };
        let _operation_guard = match operation_lock.lock() {
            Ok(guard) => guard,
            Err(_) => {
                let message = "worker operation lock is poisoned".to_string();
                return WorkerExecutionSpawnResult::Rejected(WorkerExecutionResult::errored(
                    WorkerExecutionOperation::Restore,
                    message,
                ));
            }
        };
        if let Err(message) = self.admit_worker(
            &request.worker_ref,
            request
                .workspace_scope
                .as_ref()
                .map(|scope| scope.workspace_id.as_str()),
            &request.request.create_fingerprint,
        ) {
            return WorkerExecutionSpawnResult::Rejected(WorkerExecutionResult::rejected(
                WorkerExecutionOperation::Restore,
                message,
            ));
        }
        if let Some(result) =
            self.completed_restore_failure(request.operation_id, &request.worker_ref)
        {
            return result;
        }
        let workers = self.workers.lock().map_err(|_| {
            WorkerExecutionResult::errored(
                WorkerExecutionOperation::Restore,
                "worker adapter registry lock is poisoned",
            )
        });
        let workers = match workers {
            Ok(workers) => workers,
            Err(result) => return WorkerExecutionSpawnResult::Rejected(result),
        };
        if let Some(existing) = workers.get(&request.worker_ref) {
            let pending_cleanup = existing.tasks.has_cleanup_candidates();
            if existing.shutdown_requested.load(Ordering::Acquire)
                || !matches!(pending_cleanup.as_ref(), Ok(false))
            {
                return WorkerExecutionSpawnResult::ReconciliationRequired {
                    result: WorkerExecutionResult::errored(
                        WorkerExecutionOperation::Restore,
                        pending_cleanup.err().unwrap_or_else(|| {
                            "Worker still owns unproven Controller cleanup".to_string()
                        }),
                    ),
                    worker_state: None,
                    workdir_attachments: existing.workdir_attachments.clone(),
                };
            }
            if existing.restore_operation_id == Some(request.operation_id) {
                let worker_state = existing
                    .worker_state
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                return WorkerExecutionSpawnResult::Connected {
                    worker_state,
                    workdir_attachments: existing.workdir_attachments.clone(),
                };
            }
            return WorkerExecutionSpawnResult::Rejected(WorkerExecutionResult::busy(
                WorkerExecutionOperation::Restore,
                "Worker is already connected to execution backend by another lifecycle operation",
            ));
        }
        drop(workers);

        // The operation retains its resources across timeouts, but its saved
        // bindings never override a later authoritative attachment/owner change.
        // Compare before substituting the owned request or retrying any effects;
        // drift retains the same owner for reconciliation/Stop, not a new intent.
        let admitted_pending = match self.pending_restore(&request.worker_ref) {
            Ok(Some(pending)) if pending.request.operation_id == request.operation_id => {
                Some(pending)
            }
            Ok(Some(_)) => {
                return WorkerExecutionSpawnResult::ReconciliationRequired {
                    result: WorkerExecutionResult::busy(
                        WorkerExecutionOperation::Restore,
                        "another restore operation still owns pending resources",
                    ),
                    worker_state: None,
                    workdir_attachments: Vec::new(),
                };
            }
            Ok(None) => None,
            Err(message) => {
                return WorkerExecutionSpawnResult::ReconciliationRequired {
                    result: WorkerExecutionResult::errored(
                        WorkerExecutionOperation::Restore,
                        message,
                    ),
                    worker_state: None,
                    workdir_attachments: Vec::new(),
                };
            }
        };
        if let Some(pending) = admitted_pending.as_ref() {
            if pending.cleanup_only {
                return WorkerExecutionSpawnResult::ReconciliationRequired {
                    result: WorkerExecutionResult::rejected(
                        WorkerExecutionOperation::Restore,
                        "cleanup-only restore cannot prepare or reconstruct execution",
                    ),
                    worker_state: None,
                    workdir_attachments: pending.request.previous_workdir_attachments.clone(),
                };
            }
            if request.request != pending.request.request
                || request.workspace_scope != pending.request.workspace_scope
                || request.logical_workdir_attachments
                    != pending.request.logical_workdir_attachments
                || request.previous_workdir_attachments
                    != pending.request.previous_workdir_attachments
            {
                return WorkerExecutionSpawnResult::ReconciliationRequired {
                    result: WorkerExecutionResult::rejected(
                        WorkerExecutionOperation::Restore,
                        "current Worker authority differs from the owned restore candidate",
                    ),
                    worker_state: None,
                    workdir_attachments: Vec::new(),
                };
            }
            request = pending.request.clone();
        } else {
            if let Err(result) = self.preflight_restore_inputs(&request) {
                return WorkerExecutionSpawnResult::Rejected(result);
            }

            // Fresh preparation owns a fresh slot; pending retries above retain
            // the original request, slot and candidate together.
            request.deferred_workdir_scope = Arc::new(std::sync::OnceLock::new());
            request.deferred_workdir_sessions = match deferred_restore_workdir_sessions(
                &request,
                self.working_directory_materializer.clone(),
            ) {
                Ok(sessions) => sessions,
                Err(message) => {
                    return WorkerExecutionSpawnResult::Rejected(WorkerExecutionResult::rejected(
                        WorkerExecutionOperation::Restore,
                        message,
                    ));
                }
            };
        }

        let worker_ref = request.worker_ref.clone();
        let operation_id = request.operation_id;
        let mut existing_pending = false;
        let pending = match self.pending_restore(&worker_ref) {
            Ok(Some(pending)) if pending.request.operation_id == operation_id => {
                existing_pending = true;
                pending
            }
            Ok(Some(_)) => {
                return WorkerExecutionSpawnResult::ReconciliationRequired {
                    result: WorkerExecutionResult::busy(
                        WorkerExecutionOperation::Restore,
                        "another restore operation still owns pending resources",
                    ),
                    worker_state: None,
                    workdir_attachments: Vec::new(),
                };
            }
            Ok(None) => {
                self.completed_restore_failures
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&worker_ref);
                let pending = Arc::new(PendingRuntimeRestore {
                    execution_id: uuid::Uuid::now_v7(),
                    request: request.clone(),
                    attempt_request: Mutex::new(None),
                    cleanup_only: false,
                    task: tokio::sync::Mutex::new(None),
                    task_in_flight: AtomicBool::new(false),
                    result: Mutex::new(None),
                    activated: Mutex::new(None),
                    activation_started: AtomicBool::new(false),
                    discard_started: AtomicBool::new(false),
                    discard_result: Mutex::new(None),
                    failure: Mutex::new(None),
                });
                let mut resources = match self.pending_restores.lock() {
                    Ok(resources) => resources,
                    Err(_) => {
                        return WorkerExecutionSpawnResult::Rejected(
                            WorkerExecutionResult::errored(
                                WorkerExecutionOperation::Restore,
                                "pending restore resources lock is poisoned",
                            ),
                        );
                    }
                };
                match self.completed_stops.lock() {
                    Ok(mut receipts) => {
                        receipts.remove(&worker_ref);
                    }
                    Err(_) => {
                        return WorkerExecutionSpawnResult::Rejected(
                            WorkerExecutionResult::errored(
                                WorkerExecutionOperation::Restore,
                                "Worker termination receipt registry poisoned",
                            ),
                        );
                    }
                }
                resources.insert(worker_ref.clone(), Arc::clone(&pending));
                let factory = Arc::clone(&self.factory);
                let result_owner = Arc::clone(&pending);
                let completion = pending.task_completion();
                let task = self.spawn_on_adapter_runtime(async move {
                    let _completion = completion;
                    let result = match prepare_restore_operation(factory.as_ref(), request.clone())
                        .await
                    {
                        Ok(controller) => Ok(controller),
                        Err(failure) => {
                            *result_owner
                                .result
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                                Some(Err(failure.clone()));
                            Err(finish_restore_failure(factory.as_ref(), &request, failure).await)
                        }
                    };
                    let mut retained = result_owner
                        .result
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    *retained = Some(result);
                });
                match task {
                    Ok(task) => {
                        *pending.task.try_lock().expect("new restore task lock") = Some(task)
                    }
                    Err(message) => {
                        resources.remove(&worker_ref);
                        return WorkerExecutionSpawnResult::Rejected(
                            WorkerExecutionResult::errored(
                                WorkerExecutionOperation::Restore,
                                message,
                            ),
                        );
                    }
                }
                drop(resources);
                pending
            }
            Err(message) => {
                return WorkerExecutionSpawnResult::ReconciliationRequired {
                    result: WorkerExecutionResult::errored(
                        WorkerExecutionOperation::Restore,
                        message,
                    ),
                    worker_state: None,
                    workdir_attachments: Vec::new(),
                };
            }
        };
        if let Err(message) = self.wait_pending_restore(&pending, self.spawn_restore_timeout) {
            return WorkerExecutionSpawnResult::ReconciliationRequired {
                result: pending.failure_result(message),
                worker_state: None,
                workdir_attachments: Vec::new(),
            };
        }
        if existing_pending {
            if let Err(message) = self
                .retry_pending_restore_cleanup(&pending, true)
                .and_then(|()| self.wait_pending_restore(&pending, self.spawn_restore_timeout))
            {
                return WorkerExecutionSpawnResult::ReconciliationRequired {
                    result: pending.failure_result(message),
                    worker_state: None,
                    workdir_attachments: Vec::new(),
                };
            }
        }
        if let Some(Err(failure)) = pending
            .discard_result
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            return WorkerExecutionSpawnResult::ReconciliationRequired {
                result: {
                    let mut result = pending.failure_result(failure.to_string());
                    result.push_secondary_failure(
                        protocol::startup_failure::StartupSecondaryFailure::Cleanup {
                            failure: (*failure).into(),
                        },
                    );
                    result
                },
                worker_state: None,
                workdir_attachments: pending.request.previous_workdir_attachments.clone(),
            };
        }
        if pending.activation_started.load(Ordering::Acquire) && !pending.owns_prepared_candidate()
        {
            let activated = pending
                .activated
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(Ok(controller)) = activated.as_ref() {
                return WorkerExecutionSpawnResult::Connected {
                    worker_state: controller.handle.shared_state.snapshot(),
                    workdir_attachments: pending.request.previous_workdir_attachments.clone(),
                };
            }
            let result = match activated.as_ref() {
                Some(Err(failure)) => failure.execution_result(WorkerExecutionOperation::Restore),
                _ => WorkerExecutionResult::errored(
                    WorkerExecutionOperation::Restore,
                    "restore activation is owned by the same operation; reconcile activation",
                ),
            };
            return WorkerExecutionSpawnResult::ReconciliationRequired {
                result,
                worker_state: None,
                workdir_attachments: pending.request.previous_workdir_attachments.clone(),
            };
        }
        let worker_state = {
            let retained = match pending.result.lock() {
                Ok(retained) => retained,
                Err(_) => {
                    return WorkerExecutionSpawnResult::ReconciliationRequired {
                        result: WorkerExecutionResult::errored(
                            WorkerExecutionOperation::Restore,
                            "restore result lock is poisoned",
                        ),
                        worker_state: None,
                        workdir_attachments: Vec::new(),
                    };
                }
            };
            match retained.as_ref() {
                Some(Ok(candidate)) => candidate.initial_state(),
                Some(Err(failure)) => {
                    let result = failure.execution_result(WorkerExecutionOperation::Restore);
                    let cleanup = failure.cleanup;
                    if failure.durable_effects_possible {
                        return WorkerExecutionSpawnResult::ReconciliationRequired {
                            result,
                            worker_state: None,
                            workdir_attachments: pending
                                .request
                                .previous_workdir_attachments
                                .clone(),
                        };
                    }
                    if matches!(
                        cleanup,
                        RuntimeRestoreCleanup::NotNeeded | RuntimeRestoreCleanup::Confirmed
                    ) {
                        self.completed_restore_failures
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .insert(worker_ref.clone(), (operation_id, failure.clone()));
                        drop(retained);
                        if let Err(message) = self.remove_pending_restore(&worker_ref) {
                            return WorkerExecutionSpawnResult::ReconciliationRequired {
                                result: WorkerExecutionResult::errored(
                                    WorkerExecutionOperation::Restore,
                                    message,
                                ),
                                worker_state: None,
                                workdir_attachments: Vec::new(),
                            };
                        }
                        return if cleanup == RuntimeRestoreCleanup::NotNeeded {
                            WorkerExecutionSpawnResult::Rejected(result)
                        } else {
                            WorkerExecutionSpawnResult::RolledBack(result)
                        };
                    }
                    return WorkerExecutionSpawnResult::ReconciliationRequired {
                        result,
                        worker_state: None,
                        workdir_attachments: Vec::new(),
                    };
                }
                None => {
                    return WorkerExecutionSpawnResult::ReconciliationRequired {
                        result: WorkerExecutionResult::errored(
                            WorkerExecutionOperation::Restore,
                            "restore factory completion has no result; cleanup is unproven",
                        ),
                        worker_state: None,
                        workdir_attachments: Vec::new(),
                    };
                }
            }
        };

        WorkerExecutionSpawnResult::Connected {
            worker_state,
            workdir_attachments: pending.request.previous_workdir_attachments.clone(),
        }
    }

    fn supports_restore_continuation(&self) -> bool {
        true
    }

    fn restore_recovery_disposition(
        &self,
        operation_id: crate::execution::WorkerLifecycleOperationId,
        worker_ref: &WorkerRef,
    ) -> Option<crate::execution::RestoreRecoveryDisposition> {
        use crate::execution::RestoreRecoveryDisposition as D;
        let pending = self.pending_restore(worker_ref).ok()?;
        Some(match pending {
            Some(pending) if pending.request.operation_id == operation_id => {
                if pending.task_in_flight.load(Ordering::Acquire) {
                    D::InFlight
                } else if pending.cleanup_only {
                    D::Reclaim
                } else if pending
                    .discard_result
                    .lock()
                    .ok()
                    .is_some_and(|r| matches!(*r, Some(Ok(()))))
                {
                    // Cleanup is proven; prior repair effects may now require
                    // reconstruction, not repeated discard of a closed candidate.
                    D::Continue
                } else if pending.discard_started.load(Ordering::Acquire)
                    || pending
                        .discard_result
                        .lock()
                        .ok()
                        .is_some_and(|r| r.is_some())
                {
                    D::Discard
                } else {
                    D::Continue
                }
            }
            _ => {
                let workers = self.workers.lock().ok()?;
                if workers
                    .get(worker_ref)
                    .is_some_and(|execution| execution.restore_operation_id == Some(operation_id))
                {
                    D::Continue
                } else {
                    D::Absent
                }
            }
        })
    }

    fn reclaim_uncommitted_restore(
        &self,
        request: WorkerExecutionRestoreRequest,
    ) -> WorkerExecutionSpawnResult {
        let reclaimed = (|| -> Result<WorkerExecutionSpawnResult, String> {
            let worker_ref = &request.worker_ref;
            let operation_id = request.operation_id;
            let operation_lock = self.worker_lock(worker_ref)?;
            let _guard = operation_lock
                .lock()
                .map_err(|_| "worker operation lock is poisoned")?;
            if request.context.worker_ref() != worker_ref {
                return Err("restore cleanup context does not match Worker authority".into());
            }
            if self
                .workers
                .lock()
                .map_err(|_| "worker registry lock is poisoned")?
                .contains_key(worker_ref)
            {
                return Err("uncommitted reclaim cannot target a connected execution".into());
            }
            let pending = match self.pending_restore(worker_ref)? {
                Some(pending) => {
                    if pending.request.operation_id != operation_id || !pending.cleanup_only {
                        return Err(
                            "uncommitted reclaim cannot replace an in-memory restore owner".into(),
                        );
                    }
                    if request.request != pending.request.request
                        || request.workspace_scope != pending.request.workspace_scope
                        || request.logical_workdir_attachments
                            != pending.request.logical_workdir_attachments
                        || request.previous_workdir_attachments
                            != pending.request.previous_workdir_attachments
                        || request.source_repair_possible != pending.request.source_repair_possible
                    {
                        return Err(
                            "current Worker authority differs from the owned restore cleanup"
                                .into(),
                        );
                    }
                    pending
                }
                None => {
                    if let Some(result) = self.completed_restore_failure(operation_id, worker_ref) {
                        return Ok(result);
                    }
                    let mut failure = RuntimeRestoreFailure::unproven(
                        RuntimeRestoreStage::Controller,
                        "restore decision was not committed before restart",
                    );
                    failure.durable_effects_possible = request.source_repair_possible;
                    let pending = Arc::new(PendingRuntimeRestore {
                        execution_id: uuid::Uuid::now_v7(),
                        request: request.clone(),
                        attempt_request: Mutex::new(None),
                        cleanup_only: true,
                        task: tokio::sync::Mutex::new(None),
                        task_in_flight: AtomicBool::new(false),
                        result: Mutex::new(Some(Err(failure))),
                        activated: Mutex::new(None),
                        activation_started: AtomicBool::new(false),
                        discard_started: AtomicBool::new(false),
                        discard_result: Mutex::new(None),
                        failure: Mutex::new(None),
                    });
                    self.pending_restores
                        .lock()
                        .map_err(|_| "pending restore resources lock is poisoned")?
                        .insert(worker_ref.clone(), pending.clone());
                    pending
                }
            };
            // Join the prior task before retrying. A timeout retains this owner,
            // its original context notifier, and its exact task/JoinHandle.
            self.wait_pending_restore(&pending, self.spawn_restore_timeout)?;
            self.retry_pending_restore_cleanup(&pending, false)?;
            self.wait_pending_restore(&pending, self.spawn_restore_timeout)?;
            let failure = pending
                .result
                .lock()
                .map_err(|_| "restore result lock is poisoned")?
                .as_ref()
                .and_then(|result| result.as_ref().err())
                .cloned()
                .ok_or("restore cleanup has no retained failure result")?;
            if failure.needs_cleanup() {
                return Err(failure.to_string());
            }
            if failure.durable_effects_possible {
                return Err("Restore resource cleanup is confirmed; possible earlier canonical effects still require reconciliation".into());
            }
            self.completed_restore_failures
                .lock()
                .map_err(|_| "restore failure receipts lock is poisoned")?
                .insert(worker_ref.clone(), (operation_id, failure.clone()));
            self.remove_pending_restore(worker_ref)?;
            Ok(WorkerExecutionSpawnResult::RolledBack(
                failure.execution_result(WorkerExecutionOperation::Restore),
            ))
        })();
        reclaimed.unwrap_or_else(
            |message| WorkerExecutionSpawnResult::ReconciliationRequired {
                result: WorkerExecutionResult::errored(WorkerExecutionOperation::Restore, message),
                worker_state: None,
                workdir_attachments: request.previous_workdir_attachments.clone(),
            },
        )
    }

    fn discard_uncommitted_restore(
        &self,
        operation_id: crate::execution::WorkerLifecycleOperationId,
        worker_ref: &WorkerRef,
    ) -> WorkerExecutionSpawnResult {
        let discarded = (|| -> Result<WorkerExecutionSpawnResult, String> {
            let operation_lock = self.worker_lock(worker_ref)?;
            let _guard = operation_lock
                .lock()
                .map_err(|_| "worker operation lock is poisoned")?;
            let pending = self
                .pending_restore(worker_ref)?
                .ok_or("unpublished restore owner is unavailable")?;
            if pending.request.operation_id != operation_id
                || pending.cleanup_only
                || pending.activation_started.load(Ordering::Acquire)
            {
                return Err(
                    "uncommitted discard cannot target another or activated operation".into(),
                );
            }
            if self
                .workers
                .lock()
                .map_err(|_| "worker registry lock is poisoned")?
                .contains_key(worker_ref)
            {
                return Err("uncommitted discard cannot target a connected execution".into());
            }
            self.wait_pending_restore(&pending, self.spawn_restore_timeout)?;
            if !pending.discard_started.swap(true, Ordering::AcqRel) {
                let owner = pending.clone();
                let completion = pending.task_completion();
                let task =
                    self.spawn_on_adapter_runtime(async move {
                        let _completion = completion;
                        let retained = owner
                            .result
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .take();
                        let cleanup =
                            match retained {
                                Some(Ok(mut candidate)) => {
                                    let effects = candidate.has_durable_effects();
                                    match candidate.discard().await {
                                        Ok(()) => {
                                            let mut failure = RuntimeRestoreFailure::started(
                                                RuntimeRestoreStage::Controller,
                                                "restore decision was not committed",
                                            );
                                            failure.cleanup = RuntimeRestoreCleanup::Confirmed;
                                            failure.durable_effects_possible = effects;
                                            *owner.result.lock().unwrap_or_else(
                                                std::sync::PoisonError::into_inner,
                                            ) = Some(Err(failure));
                                            Ok(())
                                        }
                                        Err(error) => {
                                            *owner.result.lock().unwrap_or_else(
                                                std::sync::PoisonError::into_inner,
                                            ) = Some(Ok(candidate));
                                            Err(error)
                                        }
                                    }
                                }
                                Some(Err(failure)) => {
                                    let result = if failure.needs_cleanup() {
                                        Err(RuntimeRestoreCleanupFailure::Ownership)
                                    } else {
                                        Ok(())
                                    };
                                    *owner
                                        .result
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner) =
                                        Some(Err(failure));
                                    result
                                }
                                None => Err(RuntimeRestoreCleanupFailure::Ownership),
                            };
                        *owner
                            .discard_result
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(cleanup);
                    })?;
                *pending
                    .task
                    .try_lock()
                    .map_err(|_| "restore discard task is already owned")? = Some(task);
            }
            self.wait_pending_restore(&pending, self.spawn_restore_timeout)?;
            let cleanup = *pending
                .discard_result
                .lock()
                .map_err(|_| "restore discard result lock is poisoned")?;
            match cleanup {
                Some(Ok(())) => {}
                Some(Err(error)) => {
                    pending.discard_started.store(false, Ordering::Release);
                    return Err(error.to_string());
                }
                None => return Err("restore discard is still operation-owned".into()),
            }
            let failure = pending
                .result
                .lock()
                .map_err(|_| "restore result lock is poisoned")?
                .as_ref()
                .and_then(|result| result.as_ref().err())
                .cloned()
                .ok_or("restore discard has no confirmed result")?;
            if failure.durable_effects_possible {
                return Err("uncommitted candidate cleanup confirmed, but prior canonical repair effects require reconciliation".into());
            }
            self.completed_restore_failures
                .lock()
                .map_err(|_| "restore failure receipts lock is poisoned")?
                .insert(worker_ref.clone(), (operation_id, failure.clone()));
            self.remove_pending_restore(worker_ref)?;
            Ok(WorkerExecutionSpawnResult::RolledBack(
                failure.execution_result(WorkerExecutionOperation::Restore),
            ))
        })();
        discarded.unwrap_or_else(
            |message| WorkerExecutionSpawnResult::ReconciliationRequired {
                result: WorkerExecutionResult::errored(WorkerExecutionOperation::Restore, message),
                worker_state: None,
                workdir_attachments: Vec::new(),
            },
        )
    }

    fn activate_restored_worker(
        &self,
        operation_id: crate::execution::WorkerLifecycleOperationId,
        worker_ref: &WorkerRef,
    ) -> Result<(), String> {
        let operation_lock = match self.worker_lock(worker_ref) {
            Ok(lock) => lock,
            Err(message) => return Err(message),
        };
        let _operation_guard = match operation_lock.lock() {
            Ok(guard) => guard,
            Err(_) => {
                let message = "worker operation lock is poisoned".to_string();
                return Err(message);
            }
        };
        self.ensure_not_subject_deleted(worker_ref)?;
        if let Some(pending) = self.pending_restore(worker_ref)? {
            if pending.request.operation_id != operation_id {
                return Err("restored Worker operation identity does not match".into());
            }
            if pending.cleanup_only {
                return Err("cleanup-only restore cannot activate execution".into());
            }
            self.wait_pending_restore(&pending, self.spawn_restore_timeout)?;
            if pending.owns_prepared_candidate() {
                pending.activation_started.store(true, Ordering::Release);
                let owner = pending.clone();
                let factory = self.factory.clone();
                let completion = pending.task_completion();
                let task =
                    self.spawn_on_adapter_runtime(async move {
                        let _completion = completion;
                        let candidate = owner
                            .result
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .take();
                        let result =
                            match candidate {
                                Some(Ok(mut candidate)) => {
                                    let result = candidate.activate().await;
                                    match result {
                                        Ok(controller) => Ok(controller),
                                        Err(failure) if candidate.can_retry_publication() => {
                                            // The durable decision owns this exact receiver and
                                            // paired streams. Do not discard it or rerun restore
                                            // effects merely because publication was unavailable.
                                            *owner.result.lock().unwrap_or_else(
                                                std::sync::PoisonError::into_inner,
                                            ) = Some(Ok(candidate));
                                            Err(failure)
                                        }
                                        Err(mut failure) => {
                                            *owner.result.lock().unwrap_or_else(
                                                std::sync::PoisonError::into_inner,
                                            ) = Some(Err(failure.clone()));
                                            match candidate.discard().await {
                                                Ok(()) => {
                                                    failure.cleanup =
                                                        RuntimeRestoreCleanup::Confirmed
                                                }
                                                Err(error) => {
                                                    failure.cleanup_failure.get_or_insert(error);
                                                    failure.cleanup =
                                                        RuntimeRestoreCleanup::Failed(error);
                                                }
                                            }
                                            let failure = finish_restore_failure(
                                                factory.as_ref(),
                                                &owner.current_request(),
                                                failure,
                                            )
                                            .await;
                                            *owner.result.lock().unwrap_or_else(
                                                std::sync::PoisonError::into_inner,
                                            ) = Some(Err(failure.clone()));
                                            Err(failure)
                                        }
                                    }
                                }
                                Some(Err(failure)) => Err(failure),
                                None => Err(RuntimeRestoreFailure::unproven(
                                    RuntimeRestoreStage::Controller,
                                    "restore candidate ownership unavailable",
                                )),
                            };
                        *owner
                            .activated
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(result);
                    })?;
                *pending
                    .task
                    .try_lock()
                    .map_err(|_| "restore activation task is already owned")? = Some(task);
            }
            self.wait_pending_restore(&pending, self.spawn_restore_timeout)?;
            let controller = {
                let mut result = pending
                    .activated
                    .lock()
                    .map_err(|_| "restore activation result lock is poisoned")?;
                match result.as_ref() {
                    Some(Ok(_)) => result.take().unwrap().map_err(|error| error.to_string())?,
                    Some(Err(failure)) => return Err(failure.to_string()),
                    None => return Err("restore activation has no completion evidence".into()),
                }
            };
            match self.connect_handle(
                WorkerExecutionOperation::Restore,
                worker_ref.clone(),
                pending.request.context.clone(),
                controller.handle,
                controller.shutdown,
                controller.controller_task,
                Some(operation_id),
                pending.request.previous_workdir_attachments.clone(),
                Some(controller.workspace_client),
                controller.restore_streams,
                controller.workdir_source_policy,
            ) {
                WorkerExecutionSpawnResult::Connected { .. } => {
                    self.remove_pending_restore(worker_ref)?
                }
                other => {
                    if self
                        .workers
                        .lock()
                        .map_err(|_| "worker registry lock is poisoned")?
                        .get(worker_ref)
                        .is_some_and(|execution| {
                            execution.restore_operation_id == Some(operation_id)
                        })
                    {
                        self.remove_pending_restore(worker_ref)?;
                    }
                    return Err(format!("restore activation connection failed: {other:?}"));
                }
            }
        }
        let workers = self
            .workers
            .lock()
            .map_err(|_| "worker adapter registry lock is poisoned")?;
        let execution = workers
            .get(worker_ref)
            .ok_or("restored Worker execution is not registered")?;
        if execution.restore_operation_id != Some(operation_id) {
            return Err("restored Worker operation identity does not match".into());
        }
        if execution.shutdown_requested.load(Ordering::Acquire)
            || execution.handle.protocol_is_closed()
        {
            return Err("restored Worker protocol endpoint is not attachable".into());
        }
        #[cfg(feature = "ws-server")]
        self.start_protocol_bridge(&execution.handle, &execution.worker_state, &execution.tasks)?;
        self.factory.activate_restored_controller(
            worker_ref,
            execution.workspace_id.as_deref(),
            &execution.handle,
        )?;
        Ok(())
    }

    fn termination_receipt(
        &self,
        worker_ref: &WorkerRef,
    ) -> Result<Option<crate::execution::WorkerExecutionTermination>, String> {
        self.read_termination_receipt(worker_ref, None)
    }

    fn reconcile_termination_receipt(
        &self,
        worker_ref: &WorkerRef,
        saved: &crate::execution::WorkerExecutionTermination,
    ) -> Result<Option<crate::execution::WorkerExecutionTermination>, String> {
        if !saved.confirms_scope_shutdown(worker_ref, saved.stop_operation_id) {
            return Err(
                "canonical scope termination has a Worker mismatch or Feature failure".into(),
            );
        }
        self.read_termination_receipt(worker_ref, Some(saved))
    }

    fn reconcile_submission(
        &self,
        worker_ref: &WorkerRef,
        input: WorkerInput,
    ) -> WorkerExecutionResult {
        let unknown = |message| {
            WorkerExecutionResult::errored(WorkerExecutionOperation::Input, message)
                .with_control_cause(
                    protocol::control_failure::RuntimeControlCause::ResultUnavailable,
                )
        };
        if !matches!(
            input.kind,
            WorkerInputKind::User | WorkerInputKind::UserIfIdle
        ) {
            return unknown(
                "receipt reconciliation requires a Submit input; acceptance remains unknown",
            );
        }
        let Some(request_id) = input
            .submission_request_id
            .as_deref()
            .filter(|id| !id.trim().is_empty())
        else {
            return unknown(
                "receipt reconciliation has no submission request id; acceptance remains unknown",
            );
        };
        let operation_lock = match self.worker_lock(worker_ref) {
            Ok(lock) => lock,
            Err(_) => {
                return unknown(
                    "Worker operation lock unavailable; submission acceptance remains unknown",
                );
            }
        };
        let _operation_guard = match operation_lock.lock() {
            Ok(guard) => guard,
            Err(_) => {
                return unknown(
                    "Worker operation lock is poisoned; submission acceptance remains unknown",
                );
            }
        };
        let execution = match self.workers.lock() {
            Ok(workers) => match workers.get(worker_ref) {
                Some(execution) => execution.clone(),
                None => {
                    return unknown(
                        "no retained Controller for receipt lookup; submission acceptance remains unknown",
                    );
                }
            },
            Err(_) => {
                return unknown(
                    "Worker registry is unavailable; submission acceptance remains unknown",
                );
            }
        };
        let (segments, source) = runtime_submission_payload(&input, request_id);
        // This reads the Worker's existing namespace+digest receipt. It must not
        // dispatch a Method, reopen admission, or infer nonacceptance from None.
        let mut result = match execution
            .handle
            .reconcile_submission(request_id, &segments, &source)
        {
            Ok(Some(receipt))
                if receipt.submission_request_id == request_id
                    && !receipt.submission_id.trim().is_empty() =>
            {
                let mut result = WorkerExecutionResult::accepted_submission(
                    WorkerExecutionOperation::Input,
                    receipt.submission_request_id,
                    receipt.submission_id,
                    receipt.disposition,
                );
                result
                    .submission
                    .as_mut()
                    .expect("submission receipt")
                    .outcome = receipt.outcome;
                result
            }
            Ok(Some(_)) => unknown(
                "Worker returned a mismatched receipt; submission acceptance remains unknown",
            ),
            Ok(None) => unknown(
                "exact submission receipt is missing; submission acceptance remains unknown",
            ),
            Err(_) => unknown(
                "exact submission receipt lookup failed; submission acceptance remains unknown",
            ),
        };
        if result.is_accepted()
            && let Some(ack) = result.submission.as_ref()
            && let Err(message) = RuntimeExecutionTaskScope::submission_fingerprint(
                &segments, &source,
            )
            .and_then(|fingerprint| {
                execution
                    .tasks
                    .retain_submission_acceptance(ack, &fingerprint)
            })
        {
            // The lookup already proved acceptance. Preserve that receipt when
            // local termination-evidence bookkeeping fails.
            result.outcome = crate::execution::WorkerExecutionOutcome::Errored;
            result.control_cause =
                Some(protocol::control_failure::RuntimeControlCause::StateUnavailable);
            result.message = Some(message);
        }
        // Identify the Controller observed, not the originating run of a receipt
        // retained across Controller replacement. Only this scope's original
        // dispatch binding above permits adding it to termination evidence.
        result.execution_id = Some(execution.tasks.execution_id);
        result
    }

    fn dispatch_input(&self, worker_ref: &WorkerRef, input: WorkerInput) -> WorkerExecutionResult {
        let operation_lock = match self.worker_lock(worker_ref) {
            Ok(lock) => lock,
            Err(message) => {
                return WorkerExecutionResult::errored(WorkerExecutionOperation::Input, message);
            }
        };
        let _operation_guard = match operation_lock.lock() {
            Ok(guard) => guard,
            Err(_) => {
                let message = "worker operation lock is poisoned".to_string();
                return WorkerExecutionResult::errored(WorkerExecutionOperation::Input, message);
            }
        };
        if let Err(error) = crate::runtime::validate_worker_input(&input) {
            return WorkerExecutionResult::rejected(
                WorkerExecutionOperation::Input,
                error.to_string(),
            );
        }
        // Pin the actual endpoint and scope while holding the per-Worker lock;
        // do not attach a late acceptance through a fresh WorkerRef lookup.
        let execution = match self.workers.lock() {
            Ok(workers) => match workers.get(worker_ref) {
                Some(execution) => execution.clone(),
                None => {
                    return WorkerExecutionResult::rejected(
                        WorkerExecutionOperation::Input,
                        "WorkerRef does not reference a live Worker execution",
                    )
                    .with_control_cause(
                        protocol::control_failure::RuntimeControlCause::ExecutionUnavailable,
                    );
                }
            },
            Err(_) => {
                return WorkerExecutionResult::errored(
                    WorkerExecutionOperation::Input,
                    "worker adapter registry lock is poisoned",
                );
            }
        };
        let worker = execution.handle.clone();

        if input.kind == WorkerInputKind::Notify {
            let notification_request_id = input
                .submission_request_id
                .unwrap_or_else(protocol::new_submission_request_id);
            return self.send_notification_and_wait_for_acceptance(
                WorkerExecutionOperation::Input,
                worker,
                Method::NotifyTracked {
                    receipt_scope: protocol::NotificationReceiptScope::Source,
                    notification_request_id: notification_request_id.clone(),
                    message: input.content,
                    source: input.source.unwrap_or_else(|| {
                        protocol::AuthenticatedInputSource::Backend {
                            operation_id: notification_request_id.clone(),
                        }
                    }),
                },
                notification_request_id,
            );
        }

        if input.kind == WorkerInputKind::Compact {
            let mut result = self.send_host_command(
                WorkerExecutionOperation::Input,
                worker,
                protocol::WorkerCommandKind::Compact,
            );
            result.execution_id = Some(execution.tasks.execution_id);
            return result;
        }

        let mut submission_binding = None;
        let (method, submission_request_id) = match input.kind {
            WorkerInputKind::User | WorkerInputKind::UserIfIdle => {
                let Some(submission_id) = input
                    .submission_request_id
                    .as_ref()
                    .filter(|submission_id| !submission_id.trim().is_empty())
                    .cloned()
                else {
                    return WorkerExecutionResult::rejected(
                        WorkerExecutionOperation::Input,
                        "Runtime user input is missing its internal submission id",
                    );
                };
                let (segments, source) = runtime_submission_payload(&input, &submission_id);
                submission_binding = match execution.tasks.prepare_submission(
                    &worker,
                    &submission_id,
                    &segments,
                    &source,
                ) {
                    Ok(fingerprint) => Some(fingerprint),
                    Err(message) => {
                        return WorkerExecutionResult::errored(
                            WorkerExecutionOperation::Input,
                            message,
                        );
                    }
                };
                let method = if input.kind == WorkerInputKind::UserIfIdle {
                    Method::SubmitIfIdle {
                        submission_request_id: submission_id.clone(),
                        input: segments,
                        source,
                    }
                } else {
                    Method::SubmitTracked {
                        submission_request_id: submission_id.clone(),
                        input: segments,
                        source,
                    }
                };
                (method, Some(submission_id))
            }
            WorkerInputKind::Notify => {
                unreachable!("Notify input is dispatched before ordinary input mapping")
            }
            WorkerInputKind::Compact => unreachable!("compact input is dispatched above"),
            WorkerInputKind::RegisterPeer => (
                Method::RegisterPeer {
                    name: input.content.trim().to_string(),
                },
                None,
            ),
        };
        let waits_for_submission_acceptance = submission_request_id.is_some();

        let mut result = if waits_for_submission_acceptance {
            self.send_submit_and_wait_for_acceptance(
                WorkerExecutionOperation::Input,
                worker,
                method,
                submission_request_id
                    .clone()
                    .expect("Submit must have a submission request id"),
            )
        } else {
            self.send_method(WorkerExecutionOperation::Input, worker, method)
        };
        if let Some(ack) = result.submission.as_ref()
            && Some(&ack.submission_request_id) == submission_request_id.as_ref()
            && let Some(fingerprint) = submission_binding
            && let Err(message) = execution
                .tasks
                .retain_submission_acceptance(ack, &fingerprint)
        {
            // Scope bookkeeping failure cannot erase durable acceptance, even
            // when delivery acknowledgement was already unknown.
            result.outcome = crate::execution::WorkerExecutionOutcome::Errored;
            result.control_cause =
                Some(protocol::control_failure::RuntimeControlCause::StateUnavailable);
            result.message = Some(match result.message.take() {
                Some(previous) => format!("{previous}; {message}"),
                None => message,
            });
        }
        result.execution_id = Some(execution.tasks.execution_id);
        result
    }

    fn upload_file(
        &self,
        worker_ref: &WorkerRef,
        file_name: &str,
        media_type: &str,
        content: &[u8],
        context: Option<&session_store::UploadedFileUploadContext>,
    ) -> Result<protocol::UploadedFileRef, WorkerExecutionResult> {
        let operation_lock = match self.worker_lock(worker_ref) {
            Ok(lock) => lock,
            Err(message) => {
                return Err(WorkerExecutionResult::errored(
                    WorkerExecutionOperation::UploadFile,
                    message,
                ));
            }
        };
        let _operation_guard = match operation_lock.lock() {
            Ok(guard) => guard,
            Err(_) => {
                let message = "worker operation lock is poisoned".to_string();
                return Err(WorkerExecutionResult::errored(
                    WorkerExecutionOperation::UploadFile,
                    message,
                ));
            }
        };
        let (worker, _, _) = self.get_execution(worker_ref).map_err(|mut result| {
            result.operation = WorkerExecutionOperation::UploadFile;
            result
        })?;
        let uploaded = match context {
            Some(context) => {
                worker.upload_file_with_context(file_name, media_type, content, context)
            }
            None => worker.upload_file(file_name, media_type, content),
        };
        uploaded.map_err(|error| {
            WorkerExecutionResult::rejected(
                WorkerExecutionOperation::UploadFile,
                format!("uploaded_file_rejected: {error}"),
            )
        })
    }

    fn delete_uploaded_file(
        &self,
        worker_ref: &WorkerRef,
        artifact_id: &str,
    ) -> WorkerExecutionResult {
        let operation_lock = match self.worker_lock(worker_ref) {
            Ok(lock) => lock,
            Err(message) => {
                return WorkerExecutionResult::errored(
                    WorkerExecutionOperation::DeleteUploadedFile,
                    message,
                );
            }
        };
        let _operation_guard = match operation_lock.lock() {
            Ok(guard) => guard,
            Err(_) => {
                let message = "worker operation lock is poisoned".to_string();
                return WorkerExecutionResult::errored(
                    WorkerExecutionOperation::DeleteUploadedFile,
                    message,
                );
            }
        };
        let (worker, _, _) = match self.get_execution(worker_ref) {
            Ok(execution) => execution,
            Err(mut result) => {
                result.operation = WorkerExecutionOperation::DeleteUploadedFile;
                return result;
            }
        };
        match worker.delete_uploaded_file(artifact_id) {
            Ok(_) => WorkerExecutionResult::accepted(WorkerExecutionOperation::DeleteUploadedFile),
            Err(error) => WorkerExecutionResult::rejected(
                WorkerExecutionOperation::DeleteUploadedFile,
                format!("uploaded_file_delete_rejected: {error}"),
            ),
        }
    }

    fn dispatch_method(&self, worker_ref: &WorkerRef, method: Method) -> WorkerExecutionResult {
        let operation_lock = match self.worker_lock(worker_ref) {
            Ok(lock) => lock,
            Err(message) => {
                return WorkerExecutionResult::errored(
                    WorkerExecutionOperation::ProtocolMethod,
                    message,
                );
            }
        };
        let _operation_guard = match operation_lock.lock() {
            Ok(guard) => guard,
            Err(_) => {
                let message = "worker operation lock is poisoned".to_string();
                return WorkerExecutionResult::errored(
                    WorkerExecutionOperation::ProtocolMethod,
                    message,
                );
            }
        };
        let (worker, _worker_state, _workspace_client) = match self.get_execution(worker_ref) {
            Ok(execution) => execution,
            Err(mut result) => {
                result.operation = WorkerExecutionOperation::ProtocolMethod;
                return result;
            }
        };

        self.send_method(WorkerExecutionOperation::ProtocolMethod, worker, method)
    }

    fn cleanup_stopped_worker(
        &self,
        worker_ref: &WorkerRef,
        saved: Option<&crate::execution::WorkerExecutionTermination>,
    ) -> Result<(), String> {
        let lock = self.worker_lock(worker_ref)?;
        let _guard = lock
            .lock()
            .map_err(|_| "worker operation lock is poisoned")?;
        if self.pending_spawn_exists(worker_ref)? || self.pending_restore(worker_ref)?.is_some() {
            return Err("Worker startup resources still have a current owner; stop that owner before retrying cleanup".into());
        }
        let execution = self
            .workers
            .lock()
            .map_err(|_| "worker registry poisoned")?
            .get(worker_ref)
            .cloned();
        if let Some(execution) = execution {
            let saved = saved
                .ok_or("a current execution still owns resources; explicit Stop is required")?;
            if execution
                .tasks
                .termination(worker_ref, saved.stop_operation_id)
                .as_ref()
                != Some(saved)
            {
                return Err("current execution differs from the terminated resource owner".into());
            }
            // Actual join is already confirmed by this original scope. Only the
            // remaining resource effects are retried, never Shutdown or join.
            execution
                .handle
                .delete_uncommitted_uploaded_files()
                .map_err(|error| format!("uploaded_file_cleanup_failed: {error}"))?;
            self.factory
                .deactivate_stopped_controller(worker_ref, &execution.handle)?;
            self.workers
                .lock()
                .map_err(|_| "worker registry poisoned")?
                .remove(worker_ref);
        }
        let factory = self.factory.clone();
        let stopped = worker_ref.clone();
        self.run_cancellable_on_adapter_runtime(RUNTIME_TASK_TIMEOUT, async move {
            factory.reconcile_stopped_worker(&stopped).await
        })
    }

    fn reconcile_stop_worker_operation(
        &self,
        request: WorkerExecutionStopRequest,
        saved: Option<&crate::execution::WorkerExecutionTermination>,
    ) -> WorkerExecutionResult {
        let Some(saved) = saved else {
            return self.stop_worker_operation(request);
        };
        let reconcile = || -> Result<WorkerExecutionResult, String> {
            let lock = self.worker_lock(&request.worker_ref)?;
            let _guard = lock
                .lock()
                .map_err(|_| "worker operation lock is poisoned")?;
            let execution = self
                .workers
                .lock()
                .map_err(|_| "worker registry poisoned")?
                .get(&request.worker_ref)
                .cloned();
            let result = if let Some(execution) = execution {
                // A warm original may still own resource cleanup after its join.
                // Never send Stop to a replacement using the saved predecessor.
                if !saved.confirms_scope_shutdown(&request.worker_ref, request.operation_id)
                    || execution
                        .tasks
                        .termination(&request.worker_ref, request.operation_id)
                        .as_ref()
                        != Some(saved)
                    || self
                        .read_termination_receipt_under_lock(&request.worker_ref, Some(saved))?
                        .as_ref()
                        != Some(saved)
                {
                    return Err("saved Stop differs from current execution or candidate".into());
                }
                self.stop_worker_operation_under_lock(request.clone())
            } else {
                self.saved_stop_result_under_lock(&request, saved)?
            };
            Ok(self.reconcile_stop_cleanup_under_lock(&request.worker_ref, result))
        };
        reconcile().unwrap_or_else(|message| {
            WorkerExecutionResult::errored(WorkerExecutionOperation::Stop, message)
        })
    }

    fn stop_worker_operation(&self, request: WorkerExecutionStopRequest) -> WorkerExecutionResult {
        let lock = match self.worker_lock(&request.worker_ref) {
            Ok(lock) => lock,
            Err(message) => {
                return WorkerExecutionResult::errored(WorkerExecutionOperation::Stop, message);
            }
        };
        let _guard = match lock.lock() {
            Ok(guard) => guard,
            Err(_) => {
                return WorkerExecutionResult::errored(
                    WorkerExecutionOperation::Stop,
                    "worker operation lock is poisoned",
                );
            }
        };
        let worker = request.worker_ref.clone();
        let result = self.stop_worker_operation_under_lock(request);
        self.reconcile_stop_cleanup_under_lock(&worker, result)
    }

    fn stop_worker(&self, worker_ref: &WorkerRef) -> WorkerExecutionResult {
        let operation_lock = match self.worker_lock(worker_ref) {
            Ok(lock) => lock,
            Err(message) => {
                return WorkerExecutionResult::errored(WorkerExecutionOperation::Stop, message);
            }
        };
        let _operation_guard = match operation_lock.lock() {
            Ok(guard) => guard,
            Err(_) => {
                let message = "worker operation lock is poisoned".to_string();
                return WorkerExecutionResult::errored(WorkerExecutionOperation::Stop, message);
            }
        };
        self.stop_worker_under_lock(worker_ref, None)
    }

    fn cancel_worker(&self, worker_ref: &WorkerRef) -> WorkerExecutionResult {
        let operation_lock = match self.worker_lock(worker_ref) {
            Ok(lock) => lock,
            Err(message) => {
                return WorkerExecutionResult::errored(WorkerExecutionOperation::Cancel, message);
            }
        };
        let _operation_guard = match operation_lock.lock() {
            Ok(guard) => guard,
            Err(_) => {
                let message = "worker operation lock is poisoned".to_string();
                return WorkerExecutionResult::errored(WorkerExecutionOperation::Cancel, message);
            }
        };
        let execution = match self.workers.lock() {
            Ok(workers) => match workers.get(worker_ref) {
                Some(execution) => execution.clone(),
                None => {
                    return WorkerExecutionResult::rejected(
                        WorkerExecutionOperation::Cancel,
                        "WorkerRef does not reference a live Worker execution",
                    )
                    .with_control_cause(
                        protocol::control_failure::RuntimeControlCause::ExecutionUnavailable,
                    );
                }
            },
            Err(_) => {
                return WorkerExecutionResult::errored(
                    WorkerExecutionOperation::Cancel,
                    "worker adapter registry lock is poisoned",
                );
            }
        };
        let mut result = self.send_host_command(
            WorkerExecutionOperation::Cancel,
            execution.handle.clone(),
            protocol::WorkerCommandKind::Cancel,
        );
        result.execution_id = Some(execution.tasks.execution_id);
        result
    }

    #[cfg(feature = "ws-server")]
    fn attach_worker_protocol(
        self: Arc<Self>,
        worker_ref: &WorkerRef,
    ) -> Result<WorkerProtocolTransport, WorkerExecutionResult> {
        let operation_lock = self.worker_lock(worker_ref).map_err(|message| {
            WorkerExecutionResult::errored(WorkerExecutionOperation::ProtocolMethod, message)
        })?;
        let _operation_guard = operation_lock.lock().map_err(|_| {
            WorkerExecutionResult::errored(
                WorkerExecutionOperation::ProtocolMethod,
                "worker operation lock is poisoned",
            )
        })?;
        let execution = self
            .workers
            .lock()
            .map_err(|_| {
                WorkerExecutionResult::errored(
                    WorkerExecutionOperation::ProtocolMethod,
                    "worker adapter registry lock is poisoned",
                )
            })?
            .get(worker_ref)
            .cloned()
            .ok_or_else(|| {
                WorkerExecutionResult::rejected(
                    WorkerExecutionOperation::ProtocolMethod,
                    "Worker has no live protocol endpoint",
                )
            })?;
        self.validate_protocol_execution_under_lock(worker_ref, &execution)?;
        let streams = subscribe_worker_protocol_session(&execution.handle);
        let snapshot = streams.snapshot_event;
        let (tx, events) = tokio::sync::mpsc::channel(128);
        let relay_handle = execution.handle.clone();
        let task = self
            .spawn_on_adapter_runtime(async move {
                for alert in streams.alert_snapshot {
                    tokio::select! {
                        biased;
                        _ = relay_handle.protocol_closed() => return,
                        sent = tx.send(Event::Alert(alert)) => if sent.is_err() { return; },
                    }
                }
                let mut protocol_events = streams.events;
                let mut log_entries = streams.log_entries;
                loop {
                    let event = tokio::select! {
                        biased;
                        _ = relay_handle.protocol_closed() => break,
                        _ = tx.closed() => break,
                        event = protocol_events.recv() => match event {
                            Ok(event) => Some(event),
                            Err(_) => break,
                        },
                        entry = log_entries.recv() => match entry {
                            Ok(entry) => live_log_entry_event(entry),
                            Err(_) => break,
                        },
                    };
                    if let Some(event) = event {
                        let Ok(event) = relay_handle.alerter.freshen_event(event) else {
                            // An evicted Alert needs a fresh paired snapshot.
                            break;
                        };
                        tokio::select! {
                            biased;
                            _ = relay_handle.protocol_closed() => break,
                            sent = tx.send(event) => if sent.is_err() { break; },
                        }
                    }
                }
            })
            .map_err(|message| {
                WorkerExecutionResult::errored(WorkerExecutionOperation::ProtocolMethod, message)
            })?;
        // Stop owns the Controller and every attached relay in this same scope.
        // Its abort/join barrier closes the bounded stream before cleanup succeeds.
        execution.tasks.push("protocol transport", task, true);

        let dispatcher_backend = Arc::clone(&self);
        let dispatcher_lock = Arc::clone(&operation_lock);
        let dispatcher_execution = execution.clone();
        let dispatcher_worker_ref = worker_ref.clone();
        let dispatch = Arc::new(move |method| {
            let _guard = dispatcher_lock.lock().map_err(|_| {
                WorkerExecutionResult::errored(
                    WorkerExecutionOperation::ProtocolMethod,
                    "worker operation lock is poisoned",
                )
            })?;
            dispatcher_backend.dispatch_protocol_execution_under_lock(
                &dispatcher_worker_ref,
                &dispatcher_execution,
                method,
            )
        });
        let stop_backend = Arc::clone(&self);
        let stop_lock = Arc::clone(&operation_lock);
        let stop_execution = execution.clone();
        let stop_worker_ref = worker_ref.clone();
        let stop = Arc::new(move |request: WorkerExecutionStopRequest| {
            let _guard = match stop_lock.lock() {
                Ok(guard) => guard,
                Err(_) => {
                    return WorkerExecutionResult::errored(
                        WorkerExecutionOperation::Stop,
                        "worker operation lock is poisoned",
                    );
                }
            };
            if request.worker_ref != stop_worker_ref {
                return WorkerExecutionResult::rejected(
                    WorkerExecutionOperation::Stop,
                    "bound stop target mismatch",
                );
            }
            if let Err(result) = stop_backend
                .validate_protocol_execution_under_lock(&stop_worker_ref, &stop_execution)
            {
                return result;
            }
            stop_backend.stop_worker_operation_under_lock(request)
        });
        let validator_backend = Arc::clone(&self);
        let validator_lock = Arc::clone(&operation_lock);
        let validator_worker_ref = worker_ref.clone();
        let validate = Arc::new(move || {
            let _guard = validator_lock.lock().map_err(|_| {
                WorkerExecutionResult::errored(
                    WorkerExecutionOperation::ProtocolMethod,
                    "worker operation lock is poisoned",
                )
            })?;
            validator_backend
                .validate_protocol_execution_under_lock(&validator_worker_ref, &execution)
        });
        Ok(
            WorkerProtocolTransport::new(worker_ref.clone(), snapshot, events, dispatch, validate)
                .with_stop_dispatch(stop),
        )
    }

    fn observe_workdir_route(
        &self,
        worker_ref: &WorkerRef,
        alias: &WorkdirAttachmentAlias,
    ) -> Result<runtime_api::WorkerWorkdirRouteObservation, String> {
        let lock = self.worker_lock(worker_ref)?;
        let _guard = lock.lock().map_err(|_| "worker lock poisoned")?;
        let workers = self
            .workers
            .lock()
            .map_err(|_| "worker registry poisoned")?;
        let execution = workers
            .get(worker_ref)
            .ok_or("live Controller unavailable")?;
        if execution.shutdown_requested.load(Ordering::Acquire)
            || execution.handle.protocol_is_closed()
        {
            return Err("live Controller is closing".into());
        }
        Ok(runtime_api::WorkerWorkdirRouteObservation {
            worker_ref: runtime_api::WorkerRef {
                worker_id: worker_ref.worker_id,
            },
            alias: alias.clone(),
            route_generation: execution.handle.workdir_route_generation(alias),
            runtime_owner: execution.workdir_runtime_owner.clone(),
        })
    }

    fn reserve_source_bound_workdir_change(
        &self,
        worker_ref: &WorkerRef,
        reservation: &runtime_api::WorkerWorkdirRouteReservationRequest,
        existing_only: bool,
    ) -> Result<runtime_api::WorkerWorkdirRouteReservationOutcome, String> {
        let lock = self.worker_lock(worker_ref)?;
        let _guard = lock.lock().map_err(|_| "worker lock poisoned")?;
        let execution = self
            .workers
            .lock()
            .map_err(|_| "worker registry poisoned")?
            .get(worker_ref)
            .cloned()
            .ok_or("live Controller unavailable")?;
        if execution.shutdown_requested.load(Ordering::Acquire)
            || execution.handle.protocol_is_closed()
            || execution.workdir_runtime_owner != reservation.expected_runtime_owner
        {
            return Err(
                "reserved Runtime owner is unavailable; do not reconstruct its source".into(),
            );
        }
        use runtime_api::WorkerWorkdirRouteReservationOutcome as Admission;
        let exact =
            serde_json::to_string(&reservation.request).map_err(|error| error.to_string())?;
        match execution.handle.check_workdir_change_reservation(
            &exact,
            &reservation.alias,
            reservation.expected_route_generation,
        ) {
            Ok(true) => return Ok(Admission::Reserved),
            Ok(false) if !existing_only => {}
            Ok(false) => {
                return Err(
                    "exact live lease is unavailable; do not reconstruct its source".into(),
                );
            }
            Err(error) => return Err(error.to_string()),
        }
        // Every fresh admission checks the active Backend dispatch. A delayed
        // disconnect or a Runtime-local source needs authorization too, but
        // must not ask the Backend to open a provider session. Runtime holds its
        // Worker operation lock across the callback and Router reserve so exact
        // reads cannot report Absent after this dispatch has been authorized.
        let client = execution
            .workspace_client
            .clone()
            .ok_or("live Worker Workspace authorization unavailable")?;
        let opener = crate::attached_workdir::WorkspaceAttachmentOpener::new(client.clone());
        let desired = reservation
            .request
            .logical_workdir_attachments
            .iter()
            .find(|item| item.alias == reservation.alias);
        let source = if let Some(desired) = desired {
            let policy = execution
                .workdir_source_policy
                .as_ref()
                .ok_or("live Worker has no bound source policy")?;
            Some(match policy {
                RuntimeWorkdirSourcePolicy::Workspace { runtime_id } => {
                    let previous_connection_id = match execution
                        .handle
                        .workdir_backend_source_connection(&reservation.alias)
                    {
                        Ok(previous) => previous,
                        Err(_) => return Ok(Admission::Rejected),
                    };
                    let source = match opener.prepare_managed(
                        runtime_id,
                        &worker_ref.worker_id.to_string(),
                        reservation,
                        previous_connection_id.as_deref(),
                    ) {
                        Ok(source) => source,
                        Err(workdir::WorkdirError::InvalidArgument(_)) => {
                            return Ok(Admission::Rejected);
                        }
                        Err(error) => return Err(error.to_string()),
                    };
                    let cwd = source.environment().cwd;
                    (source, cwd)
                }
                RuntimeWorkdirSourcePolicy::Local { scope, cwds } => {
                    opener
                        .authorize_managed_admission(&reservation.request)
                        .map_err(|error| error.to_string())?;
                    let materializer = self
                        .working_directory_materializer
                        .as_ref()
                        .ok_or("Worker Workdir provider unavailable")?;
                    let binding = materializer
                        .bind_working_directory(
                            &desired.working_directory_id,
                            cwds.get(&desired.working_directory_id).map(String::as_str),
                        )
                        .map_err(|error| error.to_string())?;
                    let source = runtime_local_workdir_session(
                        &desired.working_directory_id,
                        binding.root(),
                        binding.cwd(),
                        scope.clone(),
                        desired.capabilities,
                        binding.command_host(),
                        binding.command_environment(),
                        binding
                            .session_resources()
                            .map_err(|error| error.to_string())?,
                    );
                    let source = worker::authorized_workdir::authorized_workdir_session(
                        source,
                        client,
                        desired.working_directory_id.clone(),
                    );
                    let cwd = binding
                        .cwd()
                        .strip_prefix(binding.root())
                        .map_err(|_| "Worker source cwd is outside Workdir")?
                        .to_str()
                        .ok_or("Worker source cwd is not UTF-8")?;
                    (
                        source,
                        workdir::WorkdirPath::new(cwd).map_err(|error| error.to_string())?,
                    )
                }
            })
        } else {
            opener
                .authorize_managed_admission(&reservation.request)
                .map_err(|error| error.to_string())?;
            None
        };
        let alias = reservation.alias.clone();
        let expected_generation = reservation.expected_route_generation;
        self.run_joined_on_adapter_runtime(async move {
            match tokio::time::timeout(
                Duration::from_secs(10),
                execution
                    .handle
                    .reserve_workdir_change(&exact, alias, expected_generation, source),
            )
            .await
            {
                Ok(Ok(())) => Ok(Admission::Reserved),
                Ok(Err(
                    workdir::WorkdirError::Conflict(_) | workdir::WorkdirError::InvalidArgument(_),
                )) => Ok(Admission::Rejected),
                Ok(Err(error)) => Err(error.to_string()),
                Err(_) => Err("Workdir reservation observation timed out before admission".into()),
            }
        })
    }

    fn admitted_workdir_change_applied(
        &self,
        worker_ref: &WorkerRef,
        request: &runtime_api::WorkerWorkdirAttachmentsOperationRequest,
    ) -> Result<Option<bool>, String> {
        let lock = self.worker_lock(worker_ref)?;
        let _guard = lock.lock().map_err(|_| "worker lock poisoned")?;
        let workers = self
            .workers
            .lock()
            .map_err(|_| "worker registry poisoned")?;
        let Some(execution) = workers.get(worker_ref) else {
            return Ok(None);
        };
        if execution.shutdown_requested.load(Ordering::Acquire)
            || execution.handle.protocol_is_closed()
        {
            return Err("reserved Controller is closing".into());
        }
        let exact = serde_json::to_string(request).map_err(|error| error.to_string())?;
        execution.handle.admitted_workdir_change_applied(&exact)
    }

    fn workdir_route_generation(
        &self,
        worker_ref: &WorkerRef,
        alias: &WorkdirAttachmentAlias,
    ) -> Result<Option<u64>, String> {
        let lock = self.worker_lock(worker_ref)?;
        let _guard = lock.lock().map_err(|_| "worker lock poisoned")?;
        let workers = self
            .workers
            .lock()
            .map_err(|_| "worker registry poisoned")?;
        let execution = workers
            .get(worker_ref)
            .ok_or("live Controller unavailable")?;
        if execution.shutdown_requested.load(Ordering::Acquire)
            || execution.handle.protocol_is_closed()
        {
            return Err("live Controller is closing".into());
        }
        Ok(execution.handle.workdir_route_generation(alias))
    }

    fn reserve_workdir_change(
        &self,
        worker_ref: &WorkerRef,
        change: &crate::execution::WorkerWorkdirRouteChange,
    ) -> Result<(), String> {
        let lock = self.worker_lock(worker_ref)?;
        let _guard = lock.lock().map_err(|_| "worker lock poisoned")?;
        let execution = self
            .workers
            .lock()
            .map_err(|_| "worker registry poisoned")?
            .get(worker_ref)
            .cloned()
            .ok_or("live Controller unavailable for Workdir reservation")?;
        if execution.shutdown_requested.load(Ordering::Acquire)
            || execution.handle.protocol_is_closed()
        {
            return Err("live Controller is closing".into());
        }
        let exact = serde_json::to_string(&change.request).map_err(|error| error.to_string())?;
        let change = change.clone();
        self.run_joined_on_adapter_runtime(async move {
            tokio::time::timeout(
                Duration::from_secs(10),
                execution.handle.reserve_workdir_change(
                    &exact,
                    change.alias,
                    change.expected_route_generation,
                    change.source,
                ),
            )
            .await
            .map_err(|_| {
                "Workdir reservation observation timed out; reconcile the exact request".to_string()
            })?
            .map_err(|error| error.to_string())
        })
    }

    fn apply_reserved_workdir_change(
        &self,
        worker_ref: &WorkerRef,
        request: &runtime_api::WorkerWorkdirAttachmentsOperationRequest,
    ) -> Result<(), String> {
        let lock = self.worker_lock(worker_ref)?;
        let _guard = lock.lock().map_err(|_| "worker lock poisoned")?;
        let workers = self
            .workers
            .lock()
            .map_err(|_| "worker registry poisoned")?;
        let execution = workers
            .get(worker_ref)
            .ok_or("reserved Controller is unavailable")?;
        if execution.shutdown_requested.load(Ordering::Acquire)
            || execution.handle.protocol_is_closed()
        {
            return Err("reserved Controller is closing".into());
        }
        let exact = serde_json::to_string(request).map_err(|error| error.to_string())?;
        execution
            .handle
            .apply_reserved_workdir_change(&exact)
            .map(|_| ())
    }

    fn settle_reserved_workdir_change(
        &self,
        worker_ref: &WorkerRef,
        request: &runtime_api::WorkerWorkdirAttachmentsOperationRequest,
        applied: bool,
    ) -> Result<(), String> {
        let lock = self.worker_lock(worker_ref)?;
        let _guard = lock.lock().map_err(|_| "worker lock poisoned")?;
        let workers = self
            .workers
            .lock()
            .map_err(|_| "worker registry poisoned")?;
        let execution = workers
            .get(worker_ref)
            .ok_or("reserved Controller is unavailable")?;
        let exact = serde_json::to_string(request).map_err(|error| error.to_string())?;
        execution
            .handle
            .settle_reserved_workdir_change(&exact, applied)
    }

    fn revoke_workdir_attachments(
        &self,
        worker_ref: &WorkerRef,
        operation_id: &str,
        desired: &[(workdir::WorkdirAttachmentAlias, String)],
    ) -> Result<(), String> {
        let lock = self.worker_lock(worker_ref)?;
        let _guard = lock.lock().map_err(|_| "worker lock poisoned")?;
        let workers = self
            .workers
            .lock()
            .map_err(|_| "worker registry poisoned")?;
        if let Some(execution) = workers.get(worker_ref) {
            execution
                .handle
                .revoke_workdir_attachments(operation_id, desired)?;
        }
        Ok(())
    }

    fn managed_workdir_routes_match(
        &self,
        worker_ref: &WorkerRef,
        canonical: &[crate::catalog::LogicalWorkdirAttachment],
        pending: Option<(&runtime_api::WorkerWorkdirRouteReservationRequest, bool)>,
    ) -> Result<bool, String> {
        let lock = self.worker_lock(worker_ref)?;
        let _guard = lock.lock().map_err(|_| "worker lock poisoned")?;
        let workers = self
            .workers
            .lock()
            .map_err(|_| "worker registry poisoned")?;
        let execution = workers
            .get(worker_ref)
            .ok_or("live Controller unavailable")?;
        if execution.shutdown_requested.load(Ordering::Acquire)
            || execution.handle.protocol_is_closed()
        {
            return Err("live Controller is closing".into());
        }
        let exact = pending
            .map(|(reservation, _)| serde_json::to_string(&reservation.request))
            .transpose()
            .map_err(|error| error.to_string())?;
        if pending.is_some_and(|(reservation, _)| {
            reservation.expected_runtime_owner != execution.workdir_runtime_owner
        }) {
            return Ok(false);
        }
        let pending = pending
            .zip(exact.as_deref())
            .map(|((reservation, applied), exact)| {
                (
                    exact,
                    &reservation.alias,
                    reservation.expected_route_generation,
                    applied,
                )
            });
        let canonical = canonical
            .iter()
            .map(|item| {
                (
                    item.alias.clone(),
                    item.working_directory_id.clone(),
                    item.capabilities,
                )
            })
            .collect::<Vec<_>>();
        execution
            .handle
            .managed_workdir_routes_match(&canonical, pending)
    }

    fn workdir_attachments_conform_to(
        &self,
        worker_ref: &WorkerRef,
        desired: &[(workdir::WorkdirAttachmentAlias, String)],
    ) -> Result<bool, String> {
        let lock = self.worker_lock(worker_ref)?;
        let _guard = lock.lock().map_err(|_| "worker lock poisoned")?;
        let workers = self
            .workers
            .lock()
            .map_err(|_| "worker registry poisoned")?;
        Ok(workers
            .get(worker_ref)
            .is_none_or(|execution| execution.handle.workdir_attachments_conform_to(desired)))
    }

    #[cfg(feature = "ws-server")]
    fn worker_snapshot(&self, worker_ref: &WorkerRef) -> Option<protocol::Event> {
        let operation_lock = match self.worker_lock(worker_ref) {
            Ok(lock) => lock,
            Err(_) => return None,
        };
        let _operation_guard = match operation_lock.lock() {
            Ok(guard) => guard,
            Err(_) => return None,
        };
        let workers = self.workers.lock().ok()?;
        workers
            .get(worker_ref)
            .map(|execution| execution.handle.snapshot_event())
    }

    fn worker_completions(
        &self,
        worker_ref: &WorkerRef,
        kind: protocol::CompletionKind,
        prefix: &str,
        context: Option<&protocol::CompletionContext>,
    ) -> Vec<protocol::CompletionEntry> {
        let operation_lock = match self.worker_lock(worker_ref) {
            Ok(lock) => lock,
            Err(_) => return Vec::new(),
        };
        let _operation_guard = match operation_lock.lock() {
            Ok(guard) => guard,
            Err(_) => return Vec::new(),
        };
        let Ok(workers) = self.workers.lock() else {
            return Vec::new();
        };
        workers
            .get(worker_ref)
            .map(|execution| {
                futures::executor::block_on(
                    execution.handle.completion_entries(kind, prefix, context),
                )
            })
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    mod command_admission_tests;
    #[cfg(feature = "ws-server")]
    mod private_log_tests;
    #[cfg(all(feature = "fs-store", feature = "ws-server"))]
    mod removal_tests {
        include!("worker_backend/removal_tests.rs");
    }
    use super::*;
    use std::collections::{BTreeMap, BTreeSet};
    use std::fs;
    use std::pin::Pin;
    use std::process::Command;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use crate::Runtime as EmbeddedRuntime;
    use crate::catalog::{
        ConfigBundleRef, CreateWorkerRequest, LogicalWorkdirAttachment, MaterializerKind,
        ProfileSelector, RepositorySelector, WorkingDirectoryAttachmentClaim,
        WorkingDirectoryAttachmentRequest, WorkingDirectoryRepository, WorkingDirectoryRequest,
        WorkingDirectoryStatusKind, WorkspaceApiRef,
    };
    use crate::execution::WorkerExecutionContext;
    use crate::identity::WorkerId;
    use crate::identity::WorkerRef;
    use crate::management::RuntimeOptions;
    #[cfg(feature = "ws-server")]
    use crate::observation::WorkerObservationCursor;
    use crate::restore_test_environment::require_restore_test_environment;
    use crate::working_directory::RuntimeGitMaterializer;
    use agen::Engine;
    use agen::llm_client::event::{Event as LlmEvent, ResponseStatus, StatusEvent};
    use agen::llm_client::{ClientError, LlmClient, Request, RequestConfig};
    use async_trait::async_trait;
    use futures::{Stream, StreamExt};
    use manifest::{Scope, WorkerManifest};
    use session_store::{
        LogEntry, LoggedContentPart, LoggedHistoryEntry, LoggedItem, LoggedRole,
        LoggedSessionHistoryEntryId, LoggedSessionHistoryMetadata, LoggedSessionHistoryOrigin,
        Store, WorkerActiveSegmentRef, WorkerMetadata, WorkerMetadataStore,
    };
    use worker::PreparedWorker;

    include!("subject_delete_backend_tests.rs");
    include!("worker_backend/startup_binding_tests.rs");
    include!("worker_backend/memory_retirement_tests.rs");
    #[cfg(all(feature = "fs-store", feature = "ws-server"))]
    include!("worker_backend/initialization_tests.rs");
    #[cfg(all(feature = "fs-store", feature = "ws-server", feature = "http-server"))]
    include!("worker_backend/subjektiv_initialization_tests.rs");
    include!("worker_backend/spawn_tool_startup_tests.rs");
    include!("worker_backend/sub_worker_runtime_recovery_tests.rs");
    include!("worker_backend/termination_persistence_tests.rs");
    include!("worker_backend/submission_termination_tests.rs");
    include!("worker_backend/idle_submission_tests.rs");
    #[cfg(feature = "fs-store")]
    include!("subject_delete_create_tests.rs");

    // Candidate and failure suites keep the Yoi ownership preflight, while
    // disposable source trees follow the runner's isolated temporary directory.
    fn restore_failure_tempdir() -> tempfile::TempDir {
        require_restore_test_environment();
        tempfile::Builder::new()
            .prefix("r")
            .rand_bytes(3)
            .tempdir()
            .unwrap()
    }

    #[test]
    fn production_source_has_no_repository_derived_runtime_store() {
        let production = include_str!("worker_backend.rs")
            .split_once("#[cfg(test)]\nmod tests")
            .map(|(production, _)| production)
            .expect("worker backend test module marker");
        for forbidden in ["from_workspace", ".yoi/runtime-store"] {
            assert!(
                !production.contains(forbidden),
                "repository-derived Runtime store returned through {forbidden}"
            );
        }
    }

    fn persisted_files(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
        fn collect(root: &Path, current: &Path, files: &mut BTreeMap<PathBuf, Vec<u8>>) {
            if !current.exists() {
                return;
            }
            for entry in fs::read_dir(current).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    collect(root, &path, files);
                } else {
                    files.insert(
                        path.strip_prefix(root).unwrap().to_path_buf(),
                        fs::read(path).unwrap(),
                    );
                }
            }
        }

        let mut files = BTreeMap::new();
        collect(root, root, &mut files);
        files
    }

    fn write_retained_profile_worker(
        runtime_store_dir: &Path,
        worker_ref: &WorkerRef,
    ) -> (session_store::SessionId, session_store::SegmentId, String) {
        let worker_name = ProfileRuntimeWorkerFactory::runtime_worker_name_for_ref(worker_ref);
        let aggregate_dir = runtime_store_dir
            .join("workers")
            .join(worker_ref.worker_id.to_string());
        let aggregate = WorkerAggregateStore::new(&aggregate_dir, &worker_name).unwrap();
        let session_id = session_store::new_session_id();
        let segment_id = session_store::new_segment_id();
        aggregate
            .write(&WorkerMetadata::new(
                &worker_name,
                Some(WorkerActiveSegmentRef::active_segment(
                    session_id, segment_id,
                )),
            ))
            .unwrap();
        let entry_id = LoggedSessionHistoryEntryId::new();
        let expected_entry_id = entry_id.0.clone();
        let log = [LogEntry::AnnotatedSegmentStart {
            ts: 17,
            session_id,
            system_prompt: None,
            config: RequestConfig::default(),
            history: vec![LoggedHistoryEntry {
                item: LoggedItem::Message {
                    role: LoggedRole::Assistant,
                    content: vec![LoggedContentPart::Text {
                        text: "retained response".to_string(),
                    }],
                },
                metadata: LoggedSessionHistoryMetadata {
                    input_metadata: None,
                    entry_id,
                    origin: LoggedSessionHistoryOrigin::LegacyUnknown,
                    derivation: None,
                },
            }],
            forked_from: None,
            compacted_from: None,
        }];
        WorkerSessionStore::new(aggregate_dir.join("session"))
            .unwrap()
            .create_segment(session_id, segment_id, &log)
            .unwrap();
        (session_id, segment_id, expected_entry_id)
    }

    const SAVED_SUBJEKTIV_SYSTEM_PROMPT: &str = "Committed saved Subject Worker system prompt";

    // Substituted Host transport for restore/controller component tests. Only
    // resident Memory read/supply, empty startup Journal read and Session record
    // are granted, on the saved Subject alone. No Feature activation or unrelated
    // operations are granted. This does not exercise authenticated source
    // derivation, Subject policy or revocation in the real Workspace Host.
    fn saved_subjektiv_authorization_fixture(
        input: server_api::authorization::OperationAuthorizationRequest,
    ) -> Result<server_api::authorization::OperationAuthorizationResponse, &'static str> {
        use server_api::authorization::{OperationAuthorizationResponse, PermissionResource};
        if input.validate().is_ok()
            && matches!(
                input.operation.as_str(),
                "memory.resident.read"
                    | "memory.resident.supply"
                    | "journal.startup.read"
                    | "session.record"
            )
            && input.resource
                == (PermissionResource::Subject {
                    workspace_id: "workspace-saved-subjektiv".into(),
                    subject_id: "saved-subject".into(),
                })
        {
            Ok(OperationAuthorizationResponse {
                scope: Some(input.resource),
            })
        } else {
            Err("saved Subject fixture has no matching exact operation/resource grant")
        }
    }

    fn saved_subjektiv_bound_authorization_fixture(
        input: server_api::authorization::BoundOperationAuthorizationRequest,
    ) -> Result<server_api::authorization::OperationAuthorizationResponse, &'static str> {
        use server_api::authorization::{
            BoundAuthorizationTarget, OperationAuthorizationRequest, PermissionResource,
        };
        if input.target != (BoundAuthorizationTarget::Subject {}) {
            return Err("saved Subject fixture has no matching bound target");
        }
        saved_subjektiv_authorization_fixture(OperationAuthorizationRequest {
            operation: input.operation,
            resource: PermissionResource::Subject {
                workspace_id: "workspace-saved-subjektiv".into(),
                subject_id: "saved-subject".into(),
            },
        })
    }

    #[test]
    fn saved_subjektiv_authorization_fixture_grants_only_exact_restore_operations() {
        use server_api::authorization::{
            BoundAuthorizationTarget, BoundOperationAuthorizationRequest,
            OperationAuthorizationRequest, PermissionResource,
        };
        let subject = PermissionResource::Subject {
            workspace_id: "workspace-saved-subjektiv".into(),
            subject_id: "saved-subject".into(),
        };
        for operation in [
            "memory.resident.read",
            "memory.resident.supply",
            "journal.startup.read",
            "session.record",
        ] {
            let response = saved_subjektiv_authorization_fixture(OperationAuthorizationRequest {
                operation: operation.into(),
                resource: subject.clone(),
            })
            .unwrap();
            assert_eq!(response.scope, Some(subject.clone()));
            let bound =
                saved_subjektiv_bound_authorization_fixture(BoundOperationAuthorizationRequest {
                    operation: operation.into(),
                    target: BoundAuthorizationTarget::Subject {},
                })
                .unwrap();
            assert_eq!(bound.scope, Some(subject.clone()));
            for resource in [
                PermissionResource::Feature,
                PermissionResource::Workspace {
                    workspace_id: "workspace-saved-subjektiv".into(),
                },
                PermissionResource::Subject {
                    workspace_id: "other-workspace".into(),
                    subject_id: "saved-subject".into(),
                },
                PermissionResource::Subject {
                    workspace_id: "workspace-saved-subjektiv".into(),
                    subject_id: "other-subject".into(),
                },
            ] {
                assert!(
                    saved_subjektiv_authorization_fixture(OperationAuthorizationRequest {
                        operation: operation.into(),
                        resource,
                    })
                    .is_err(),
                    "out-of-scope grant for {operation}"
                );
            }
            for target in [
                BoundAuthorizationTarget::WorkdirAttachment {
                    alias: "checkout".into(),
                    expected_connection_id: None,
                },
                BoundAuthorizationTarget::NotificationSource {
                    source_event_id: "event".into(),
                },
            ] {
                assert!(
                    saved_subjektiv_bound_authorization_fixture(
                        BoundOperationAuthorizationRequest {
                            operation: operation.into(),
                            target,
                        }
                    )
                    .is_err()
                );
            }
        }
        for operation in [
            "",
            "ticket",
            "subjektiv",
            "workdir_catalog",
            "subjektiv.journal",
            "subjektiv.*",
            "memory.resident",
            "memory.resident.*",
            "memory.resident.write",
            "memory.staging.write",
            "memory.consolidation.request",
            "journal.startup.supply",
            "journal.compaction.read",
        ] {
            for resource in [PermissionResource::Feature, subject.clone()] {
                assert!(
                    saved_subjektiv_authorization_fixture(OperationAuthorizationRequest {
                        operation: operation.into(),
                        resource,
                    })
                    .is_err(),
                    "unexpected grant for {operation}"
                );
            }
            assert!(
                saved_subjektiv_bound_authorization_fixture(BoundOperationAuthorizationRequest {
                    operation: operation.into(),
                    target: BoundAuthorizationTarget::Subject {},
                })
                .is_err()
            );
        }
        assert!(
            serde_json::from_value::<OperationAuthorizationRequest>(serde_json::json!({
                "resource": subject,
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<BoundOperationAuthorizationRequest>(serde_json::json!({
                "target": {"kind": "subject"},
            }))
            .is_err()
        );
    }

    fn saved_subjektiv_policy(
        root: &Path,
        worker_ref: &WorkerRef,
    ) -> (WorkerManifest, CreateWorkerRequest) {
        let worker_name = ProfileRuntimeWorkerFactory::runtime_worker_name_for_ref(worker_ref);
        let mut saved = WorkerManifest::from_toml(&format!(
            r#"
            [worker]
            name = "{worker_name}"
            [model]
            scheme = "anthropic"
            model_id = "saved-test-model"
            auth = {{ kind = "none" }}
            [engine]
            instruction = "default"
            max_tokens = 100
            [[scope.allow]]
            target = "{}"
            permission = "read"
            recursive = true
            symlink_policy = "resolved"
            [feature.subjektiv.profile]
            enabled = true
            [feature.subjektiv.profile.extraction]
            enabled = false
        "#,
            root.display()
        ))
        .unwrap();
        Scope::from_config(&saved.scope)
            .expect("saved fixture must declare a valid resolved scope");
        let mut request = create_request("saved subject policy");
        request.worker_id = worker_ref.worker_id;
        request.workspace_api = Some(WorkspaceApiRef {
            workspace_id: "workspace-saved-subjektiv".to_string(),
            base_url: "http://workspace.invalid".to_string(),
        });
        request.feature_initialization = crate::catalog::test_subject_initialization(
            "workspace-saved-subjektiv",
            "saved-subject",
        );
        request.memory_settings = Some(manifest::SubjektivMemorySettingsSnapshot {
            workspace_id: "workspace-saved-subjektiv".to_string(),
            language: "English".to_string(),
        });
        bind_worker_initialization(&mut saved, &request).unwrap();
        (saved, request)
    }

    // This Subject-backed fixture verifies attribution through an explicit
    // loopback Workspace transport. Its Profile lifecycle consumers require
    // HTTP; no-HTTP tests instead check the explicit transport refusal.
    #[cfg(feature = "http-server")]
    async fn saved_subjektiv_restore_fixture(
        root: &Path,
        materialize_head: bool,
    ) -> WorkerExecutionRestoreRequest {
        require_restore_test_environment();
        let worker_ref = WorkerRef::new(WorkerId::now_v7());
        let worker_name = ProfileRuntimeWorkerFactory::runtime_worker_name_for_ref(&worker_ref);
        let aggregate_dir = root.join("workers").join(worker_ref.worker_id.to_string());
        let session_store = WorkerSessionStore::new(aggregate_dir.join("session")).unwrap();
        let store = WorkerAggregateStore::new(&aggregate_dir, &worker_name).unwrap();
        let (mut saved, mut request) = saved_subjektiv_policy(root, &worker_ref);
        // This fixture bypasses the launch model resolver by injecting an engine.
        // Supply a fully pinned model, with non-default endpoint/window, so exact
        // snapshot equality detects a change of execution authority on restore.
        use agen::llm_client::scheme::{Scheme, anthropic::AnthropicScheme};
        saved.model.base_url = Some("https://saved-model.invalid".into());
        saved.model.context_window = Some(32_768);
        saved.model.capability = Some(AnthropicScheme::new().default_capability());
        let client = MockClient::new(Vec::new());
        let mut engine =
            Engine::<_, agen::state::Mutable, worker::SessionHistoryMetadata>::new_annotated(
                client.clone(),
            );
        engine.set_system_prompt(SAVED_SUBJEKTIV_SYSTEM_PROMPT);
        let mut worker = Worker::new(
            saved.clone(),
            engine,
            CombinedStore::new(session_store.clone(), store.clone()),
            WorkerWorkspaceContext::unavailable(
                Some(WorkspaceId::new("workspace-saved-subjektiv").unwrap()),
                "saved session fixture has no network client",
            ),
            WorkerFilesystemAuthority::None,
            Scope::empty(),
        )
        .await
        .unwrap();
        worker.enable_worker_metadata_write_through().unwrap();
        let session_id = worker.session_id();
        let segment_id = worker.segment_id();
        if materialize_head {
            // Use the Worker's normal typed startup writer, not the retained
            // public-history fixture (which intentionally has no system prompt).
            worker.materialize_durable_session_head().await.unwrap();
            let entries = session_store.read_all(session_id, segment_id).unwrap();
            assert!(
                matches!(entries.first(), Some(LogEntry::AnnotatedSegmentStart {
                session_id: committed_session_id,
                system_prompt: Some(prompt),
                history,
                forked_from: None,
                compacted_from: None,
                ..
            }) if *committed_session_id == session_id
                && prompt == SAVED_SUBJEKTIV_SYSTEM_PROMPT
                && history.is_empty())
            );
            assert_eq!(
                session_store::collect_state(&entries)
                    .system_prompt
                    .as_deref(),
                Some(SAVED_SUBJEKTIV_SYSTEM_PROMPT)
            );
        } else {
            assert!(!session_store.exists(session_id, segment_id).unwrap());
        }
        assert_eq!(client.call_count.load(Ordering::SeqCst), 0);
        drop(worker);
        let mut metadata = store.read_by_name(&worker_name).unwrap().unwrap();
        let (manifest, _) = ProfileRuntimeWorkerFactory::manifest_for_restore(&metadata, &request)
            .expect("fixture must persist valid saved Manifest authority");
        assert_eq!(
            manifest::write_persisted_worker_manifest_snapshot(&manifest).unwrap(),
            manifest::write_persisted_worker_manifest_snapshot(&saved).unwrap()
        );
        assert_eq!(
            metadata.active.as_ref().unwrap().session_id,
            session_id,
            "metadata write-through must preserve the real Worker Session"
        );
        assert_eq!(
            metadata.active.as_ref().unwrap().segment_id,
            materialize_head.then_some(segment_id)
        );
        assert_eq!(
            metadata.workspace_id.as_deref(),
            Some("workspace-saved-subjektiv")
        );
        // Transport for incomplete initial-head repair and subsequent operations.
        // A materialized restore rechecks Host identity but must use saved attribution.
        #[cfg(feature = "http-server")]
        {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            request.workspace_api.as_mut().unwrap().base_url =
                format!("http://{}", listener.local_addr().unwrap());
            let app = axum::Router::new().route(
                "/api/w/workspace-saved-subjektiv/subjektiv/sessions",
                axum::routing::post(
                    move |axum::Json(input): axum::Json<
                        server_api::SubjektivRecordSessionRequest,
                    >| async move {
                        assert!(
                            !input.create_if_missing,
                            "publication must not rewrite attribution"
                        );
                        assert_eq!(input.session_id, session_id.to_string());
                        axum::Json(server_api::SubjektivRecordSessionResponse {
                            session_id: input.session_id,
                            subject_id: "saved-subject".into(),
                        })
                    },
                ),
            );
            let app = app.route(
                "/api/w/workspace-saved-subjektiv/subjektiv/worker-connection",
                axum::routing::get(|| async { axum::Json(serde_json::json!({
                    "workspace_id":"workspace-saved-subjektiv", "subject_id":"saved-subject", "kind":"subject_body"
                })) }),
            );
            let app = app.route(
                "/api/w/workspace-saved-subjektiv/subjektiv/journal/startup",
                axum::routing::get(move || async move {
                    assert!(!materialize_head, "normal restore must not refetch startup");
                    axum::Json(serde_json::json!({
                        "subject_id": "saved-subject", "journals": [], "omitted": false,
                    }))
                }),
            );
            let app = app.route(
                "/api/w/workspace-saved-subjektiv/subjektiv/memory",
                axum::routing::post(
                    |axum::Json(input): axum::Json<server_api::SubjektivMemoryBackendRequest>| async move {
                        assert!(matches!(
                            input.operation,
                            server_api::SubjektivMemoryBackendOperation::ResidentContext(_)
                        ));
                        axum::Json(serde_json::json!({
                            "result": "resident_context",
                            "data": {
                                "behavior_md": "Saved Subject restore behavior",
                                "memory_surface": {"availability": "ungenerated", "content": null},
                            },
                        }))
                    },
                ),
            );
            let app = app.route(
                "/api/w/workspace-saved-subjektiv/authorization/bound-check",
                axum::routing::post(
                    |axum::Json(input): axum::Json<
                        server_api::authorization::BoundOperationAuthorizationRequest,
                    >| async move {
                        match saved_subjektiv_bound_authorization_fixture(input) {
                            Ok(response) => (
                                axum::http::StatusCode::OK,
                                axum::Json(serde_json::to_value(response).unwrap()),
                            ),
                            Err(message) => (
                                axum::http::StatusCode::FORBIDDEN,
                                axum::Json(serde_json::json!({ "message": message })),
                            ),
                        }
                    },
                ),
            );
            let app = app.route(
                "/api/w/workspace-saved-subjektiv/authorization/check",
                axum::routing::post(
                    |axum::Json(input): axum::Json<
                        server_api::authorization::OperationAuthorizationRequest,
                    >| async move {
                        match saved_subjektiv_authorization_fixture(input) {
                            Ok(response) => (
                                axum::http::StatusCode::OK,
                                axum::Json(serde_json::to_value(response).unwrap()),
                            ),
                            Err(message) => (
                                axum::http::StatusCode::FORBIDDEN,
                                axum::Json(serde_json::json!({ "message": message })),
                            ),
                        }
                    },
                ),
            );
            tokio::spawn(async move {
                axum::serve(listener, app).await.unwrap();
            });
        }
        metadata.subjektiv_session_attribution =
            Some(session_store::SubjektivSessionAttributionState::Confirmed {
                session_id,
                subject_id: "saved-subject".to_string(),
            });
        store.write(&metadata).unwrap();
        WorkerExecutionRestoreRequest {
            source_repair_possible: false,
            operation_id: crate::execution::WorkerLifecycleOperationId::new(),
            worker_ref: worker_ref.clone(),
            request,
            workspace_scope: Some(crate::runtime::RuntimeWorkspaceScope::new(
                "workspace-saved-subjektiv",
                "server-main",
            )),
            context: test_execution_context(worker_ref),
            previous_workdir_attachments: Vec::new(),
            logical_workdir_attachments: Vec::new(),
            workdir_attachments: BTreeMap::new(),
            deferred_workdir_sessions: BTreeMap::new(),
            deferred_workdir_scope: Arc::new(std::sync::OnceLock::new()),
            config_bundle: None,
        }
    }

    async fn shutdown_profile_controller(controller: RuntimeWorkerController) {
        let state = Arc::new(RwLock::new(controller.handle.shared_state.snapshot()));
        controller
            .handle
            .send(Method::Shutdown {
                command: next_internal_command(&state).unwrap(),
            })
            .await
            .unwrap();
        let receiver = controller
            .shutdown
            .lock()
            .await
            .take()
            .expect("fixture must retain the original Controller shutdown report");
        let report = tokio::time::timeout(Duration::from_secs(5), receiver)
            .await
            .unwrap()
            .unwrap();
        assert!(report.feature_failures.is_empty(), "{report:?}");
        tokio::time::timeout(Duration::from_secs(5), controller.controller_task)
            .await
            .unwrap()
            .unwrap();
    }

    #[test]
    #[serial_test::serial(worker_allocation)]
    #[cfg(feature = "http-server")]
    fn profile_backend_existing_restore_attestation_is_read_only_under_concurrency() {
        let root = tempfile::tempdir().unwrap();
        let runtime_store = root.path().join("runtime");
        let backend = Arc::new(
            WorkerRuntimeExecutionBackend::new(
                ProfileRuntimeWorkerFactory::new(root.path())
                    .with_runtime_store_dir(&runtime_store)
                    .with_runtime_id("runtime-subjektiv-test"),
            )
            .unwrap(),
        );
        let fixture_root = runtime_store.clone();
        let request = backend
            .run_on_adapter_runtime(async move {
                Ok(saved_subjektiv_restore_fixture(&fixture_root, true).await)
            })
            .unwrap();
        backend.preflight_restore(&request).unwrap();
        let _prepared = match backend.restore_worker(request.clone()) {
            WorkerExecutionSpawnResult::Connected { worker_state, .. } => worker_state,
            other => panic!("real Profile backend restore failed: {other:?}"),
        };
        backend
            .activate_restored_worker(request.operation_id, &request.worker_ref)
            .unwrap();
        let expected = backend.workers.lock().unwrap()[&request.worker_ref]
            .handle
            .shared_state
            .snapshot();
        assert!(matches!(
            backend.worker_session(WorkerSessionObservationRequest {
                worker_ref: request.worker_ref.clone(),
            }),
            runtime_api::WorkerSessionAvailability::LiveProtocol
        ));
        let current = backend
            .workers
            .lock()
            .unwrap()
            .get(&request.worker_ref)
            .unwrap()
            .clone();
        let authority_files = || {
            let mut files = persisted_files(&runtime_store);
            files.retain(|path, _| {
                !path
                    .components()
                    .any(|component| component.as_os_str() == "runs")
            });
            files
        };
        let files_before = authority_files();
        let runs = backend
            .factory
            .worker_aggregate_dir(&request.worker_ref)
            .unwrap()
            .join("runs");
        let run_directories = || {
            fs::read_dir(&runs)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .collect::<BTreeSet<_>>()
        };
        let runs_before = run_directories();
        std::thread::scope(|threads| {
            for _ in 0..8 {
                let backend = Arc::clone(&backend);
                let request = request.clone();
                let expected = expected.clone();
                threads.spawn(move || {
                    for _ in 0..2 {
                        let connected = backend.preflight_restore(&request).unwrap_err();
                        assert_eq!(
                            connected.outcome,
                            crate::execution::WorkerExecutionOutcome::Busy
                        );
                        assert_eq!(connected.worker_state, Some(expected.clone()));
                        match backend.reconcile_restore(request.clone()) {
                            WorkerExecutionSpawnResult::Connected { worker_state, .. } => {
                                assert_eq!(worker_state, expected)
                            }
                            other => {
                                panic!("repeated exact operation was not connected: {other:?}")
                            }
                        }
                    }
                });
            }
        });
        let mut repeated_request = request.clone();
        repeated_request.operation_id = crate::execution::WorkerLifecycleOperationId::new();
        let connected = backend.preflight_restore(&repeated_request).unwrap_err();
        assert_eq!(
            connected.outcome,
            crate::execution::WorkerExecutionOutcome::Busy
        );
        assert_eq!(connected.worker_state, Some(expected));
        let workers = backend.workers.lock().unwrap();
        let unchanged = workers.get(&request.worker_ref).unwrap();
        assert!(Arc::ptr_eq(
            &unchanged.handle.shared_state,
            &current.handle.shared_state
        ));
        assert!(Arc::ptr_eq(&unchanged.worker_state, &current.worker_state));
        assert_eq!(unchanged.restore_operation_id, Some(request.operation_id));
        assert_eq!(workers.len(), 1);
        drop(workers);
        assert_eq!(authority_files(), files_before);
        assert_eq!(run_directories(), runs_before);
        assert!(
            backend
                .pending_restore(&request.worker_ref)
                .unwrap()
                .is_none()
        );
        current.shutdown_requested.store(true, Ordering::Release);
        let pending_cleanup = backend.preflight_restore(&request).unwrap_err();
        assert_eq!(
            pending_cleanup.outcome,
            crate::execution::WorkerExecutionOutcome::Busy
        );
        assert!(
            pending_cleanup.worker_state.is_none(),
            "pending cleanup is not AlreadyConnected evidence"
        );
        current.shutdown_requested.store(false, Ordering::Release);
        assert!(backend.stop_worker(&request.worker_ref).is_accepted());
        assert!(matches!(
            backend.worker_session(WorkerSessionObservationRequest {
                worker_ref: request.worker_ref,
            }),
            runtime_api::WorkerSessionAvailability::RetainedSnapshot { .. }
        ));
    }

    #[cfg(feature = "ws-server")]
    #[test]
    #[serial_test::serial(worker_allocation)]
    fn protocol_transport_stays_bound_to_stopped_execution_after_restore() {
        let root = tempfile::tempdir().unwrap();
        let runtime_store = root.path().join("runtime");
        let backend = Arc::new(
            WorkerRuntimeExecutionBackend::new(
                ProfileRuntimeWorkerFactory::new(root.path())
                    .with_runtime_store_dir(&runtime_store)
                    .with_runtime_id("runtime-subjektiv-test"),
            )
            .unwrap(),
        );
        let fixture_root = runtime_store.clone();
        let mut request = backend
            .run_on_adapter_runtime(async move {
                Ok(saved_subjektiv_restore_fixture(&fixture_root, true).await)
            })
            .unwrap();
        assert!(matches!(
            backend.restore_worker(request.clone()),
            WorkerExecutionSpawnResult::Connected { .. }
        ));
        backend
            .activate_restored_worker(request.operation_id, &request.worker_ref)
            .unwrap();
        let mut transport_a = Arc::clone(&backend)
            .attach_worker_protocol(&request.worker_ref)
            .unwrap();
        assert!(matches!(&transport_a.snapshot, Event::Snapshot { .. }));
        transport_a.validate().unwrap();
        let completion = |id: &str| Method::ListCompletions {
            request_id: Some(id.to_string()),
            kind: protocol::CompletionKind::File,
            prefix: String::new(),
            context: None,
        };
        assert!(
            matches!(transport_a.dispatch(completion("a-completion")).unwrap().as_slice(),
            [Event::Completions { request_id: Some(id), .. }] if id == "a-completion")
        );
        assert!(
            transport_a
                .dispatch(Method::Shutdown {
                    command: WorkerCommandEnvelope::new(1),
                })
                .unwrap()
                .is_empty()
        );
        assert!(
            transport_a.events.is_closed(),
            "stop must join the connection relay before success"
        );
        while transport_a.events.try_recv().is_ok() {}
        assert!(matches!(
            transport_a.events.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected)
        ));
        request.operation_id = crate::execution::WorkerLifecycleOperationId::new();
        assert!(matches!(
            backend.restore_worker(request.clone()),
            WorkerExecutionSpawnResult::Connected { .. }
        ));
        backend
            .activate_restored_worker(request.operation_id, &request.worker_ref)
            .unwrap();
        let current_b = backend
            .workers
            .lock()
            .unwrap()
            .get(&request.worker_ref)
            .unwrap()
            .clone();
        let snapshot_b = current_b.handle.shared_state.snapshot();
        assert!(transport_a.validate().is_err());
        for delayed in [
            Method::Cancel {
                command: WorkerCommandEnvelope::new(900),
            },
            completion("delayed-a-completion"),
            Method::Shutdown {
                command: WorkerCommandEnvelope::new(901),
            },
        ] {
            let rejected = transport_a.dispatch(delayed).unwrap_err();
            assert_eq!(
                rejected.outcome,
                crate::execution::WorkerExecutionOutcome::Rejected
            );
            assert!(rejected.worker_state.is_none());
        }
        assert_eq!(current_b.handle.shared_state.snapshot(), snapshot_b);
        assert_eq!(
            backend
                .workers
                .lock()
                .unwrap()
                .get(&request.worker_ref)
                .unwrap()
                .restore_operation_id,
            Some(request.operation_id)
        );
        let transport_b = Arc::clone(&backend)
            .attach_worker_protocol(&request.worker_ref)
            .unwrap();
        transport_b.validate().unwrap();
        assert!(
            matches!(transport_b.dispatch(completion("b-completion")).unwrap().as_slice(),
            [Event::Completions { request_id: Some(id), .. }] if id == "b-completion")
        );
        let command_id = snapshot_b.last_command_id.saturating_add(1);
        transport_b
            .dispatch(Method::Cancel {
                command: WorkerCommandEnvelope::new(command_id),
            })
            .unwrap();
        let mut b_events = transport_b.events;
        backend.run_on_adapter_runtime(async move {
            tokio::time::timeout(Duration::from_secs(5), async {
                while let Some(event) = b_events.recv().await {
                    if matches!(event, Event::CommandAcknowledged { acknowledgement } if acknowledgement.command_id == command_id) {
                        return Ok(());
                    }
                }
                Err("fresh B protocol stream closed before command acknowledgement".to_string())
            }).await.map_err(|_| "fresh B protocol command acknowledgement timed out".to_string())?
        }).unwrap();
        assert!(
            matches!(
                transport_a.events.try_recv(),
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected)
            ),
            "A must receive no restored B protocol events"
        );
        assert!(backend.stop_worker(&request.worker_ref).is_accepted());
    }

    #[cfg(feature = "ws-server")]
    #[test]
    #[serial_test::serial(worker_allocation)]
    fn protocol_transport_reconnects_instead_of_forwarding_an_evicted_alert() {
        let root = tempfile::tempdir().unwrap();
        let runtime_store = root.path().join("runtime");
        let backend = Arc::new(
            WorkerRuntimeExecutionBackend::new(
                ProfileRuntimeWorkerFactory::new(root.path())
                    .with_runtime_store_dir(&runtime_store)
                    .with_runtime_id("runtime-subjektiv-test"),
            )
            .unwrap(),
        );
        let request = backend
            .run_on_adapter_runtime(async move {
                Ok(saved_subjektiv_restore_fixture(&runtime_store, true).await)
            })
            .unwrap();
        assert!(matches!(
            backend.restore_worker(request.clone()),
            WorkerExecutionSpawnResult::Connected { .. }
        ));
        backend
            .activate_restored_worker(request.operation_id, &request.worker_ref)
            .unwrap();
        let execution = backend.workers.lock().unwrap()[&request.worker_ref].clone();
        let mut transport = Arc::clone(&backend)
            .attach_worker_protocol(&request.worker_ref)
            .unwrap();
        // A queued frame whose ID has left the bounded buffer must not be
        // forwarded with its now-unresolvable pending-text position.
        execution
            .handle
            .publish_alert(protocol::Alert {
                id: Some("evicted-alert".into()),
                position: Some(protocol::AlertPosition::AfterInFlight { block_id: 99 }),
                level: protocol::AlertLevel::Warn,
                source: protocol::AlertSource::Worker,
                message: "stale alert".into(),
                timestamp_ms: 1,
            })
            .unwrap();
        backend.run_on_adapter_runtime(async move {
            tokio::time::timeout(Duration::from_secs(5), async {
                while let Some(event) = transport.events.recv().await {
                    assert!(!matches!(event, Event::Alert(alert) if alert.id.as_deref() == Some("evicted-alert")));
                }
            }).await.map_err(|_| "stale Alert did not close its transport".to_string())?;
            Ok(())
        }).unwrap();
        execution.handle.alerter.alert(
            protocol::AlertLevel::Warn,
            protocol::AlertSource::Worker,
            "retained alert".into(),
        );
        let mut replacement = Arc::clone(&backend)
            .attach_worker_protocol(&request.worker_ref)
            .unwrap();
        backend.run_on_adapter_runtime(async move {
            let event = tokio::time::timeout(Duration::from_secs(5), replacement.events.recv())
                .await.map_err(|_| "replacement Alert replay timed out".to_string())?;
            assert!(matches!(event, Some(Event::Alert(alert)) if alert.message == "retained alert" && alert.id.is_some()));
            Ok(())
        }).unwrap();
        assert!(backend.stop_worker(&request.worker_ref).is_accepted());
    }

    #[cfg(feature = "http-server")]
    fn profile_stop_fixture(
        root: &Path,
    ) -> (WorkerRuntimeExecutionBackend, WorkerExecutionRestoreRequest) {
        let runtime_store = root.join("runtime");
        let backend = WorkerRuntimeExecutionBackend::new(
            ProfileRuntimeWorkerFactory::new(root)
                .with_runtime_store_dir(&runtime_store)
                .with_runtime_id("runtime-subjektiv-test"),
        )
        .unwrap();
        let request = backend
            .run_on_adapter_runtime(async move {
                Ok(saved_subjektiv_restore_fixture(&runtime_store, true).await)
            })
            .unwrap();
        assert!(matches!(
            backend.restore_worker(request.clone()),
            WorkerExecutionSpawnResult::Connected { .. }
        ));
        backend
            .activate_restored_worker(request.operation_id, &request.worker_ref)
            .unwrap();
        (backend, request)
    }
    // Pause just after installing the Shutdown waiter. The actual Controller
    // runs independently; protocol observers can lag without losing admission.
    #[test]
    #[serial_test::serial(worker_allocation)]
    #[cfg(feature = "http-server")]
    fn shutdown_on_busy_event_stream_keeps_private_admission_and_joins() {
        let root = tempfile::tempdir().unwrap();
        let (backend, request) = profile_stop_fixture(root.path());
        let execution = backend.workers.lock().unwrap()[&request.worker_ref].clone();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let mut observer = execution.handle.subscribe();
            let admission = execution.tasks.request_shutdown(
                &execution.handle,
                &execution.shutdown_requested,
                Duration::from_secs(5),
            );
            tokio::pin!(admission);
            // On this single thread the spawned send cannot run until we yield.
            tokio::select! {
                biased;
                result = &mut admission => panic!("unexpected early admission: {result:?}"),
                _ = std::future::ready(()) => {}
            }
            assert!(execution.shutdown_requested.load(Ordering::Acquire));
            for _ in 0..512 {
                execution
                    .handle
                    .publish_alert(protocol::Alert {
                        id: None,
                        position: None,
                        level: protocol::AlertLevel::Warn,
                        source: protocol::AlertSource::Worker,
                        message: "unrelated".into(),
                        timestamp_ms: 1,
                    })
                    .unwrap();
            }
            assert!(matches!(
                observer.try_recv(),
                Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_))
            ));
            let result = admission.await;
            execution
                .tasks
                .confirm_shutdown_and_join(&execution.shutdown)
                .await
                .unwrap();
            assert!(
                result.is_ok(),
                "real shutdown completed but admission was lost: {result:?}"
            );
            let proof = execution
                .tasks
                .termination(&request.worker_ref, request.operation_id)
                .unwrap();
            assert!(proof.confirms_scope_shutdown(&request.worker_ref, request.operation_id));
            assert_eq!(
                proof.shutdown_command_id,
                Some(execution.handle.shared_state.snapshot().last_command_id)
            );
        });
        assert!(backend.stop_worker(&request.worker_ref).is_accepted());
    }

    // Queue a real Cancel first so the exact generated Shutdown ID is either
    // already used by another kind (Conflict) or below the Controller floor.
    // Install the same owned evidence as request_shutdown before enqueueing.
    async fn prepare_rejected_shutdown(
        execution: &RuntimeWorkerExecution,
        stale: bool,
        release: Option<tokio::sync::oneshot::Receiver<()>>,
    ) -> u64 {
        let command = next_internal_command_for_snapshot(&execution.handle.shared_state.snapshot());
        let cancel_id = command.command_id + u64::from(stale);
        let mut cancel_events = execution.handle.subscribe();
        execution
            .handle
            .send(Method::Cancel {
                command: WorkerCommandEnvelope::new(cancel_id),
            })
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if matches!(cancel_events.recv().await.unwrap(), Event::CommandAcknowledged { acknowledgement }
                    if acknowledgement.command_id == cancel_id
                        && acknowledgement.command == protocol::WorkerCommandKind::Cancel) {
                    break;
                }
            }
        }).await.unwrap();
        let handle = execution.handle.clone();
        *execution.tasks.shutdown_admission.lock().await = Some(RuntimeShutdownAdmission {
            command_id: command.command_id,
            send: Some(tokio::spawn(async move {
                if let Some(release) = release {
                    release.await.map_err(|error| error.to_string())?;
                }
                handle
                    .send_command(Method::Shutdown { command })
                    .await
                    .map_err(|error| error.to_string())
            })),
            acknowledgement: None,
            uncertainty: None,
        });
        execution.shutdown_requested.store(true, Ordering::Release);
        command.command_id
    }

    #[test]
    #[serial_test::serial(worker_allocation)]
    #[cfg(feature = "http-server")]
    fn stop_rejected_shutdown_resets_request_and_retries_from_actual_snapshot() {
        for stale in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let (backend, request) = profile_stop_fixture(root.path());
            let execution = backend
                .workers
                .lock()
                .unwrap()
                .get(&request.worker_ref)
                .unwrap()
                .clone();
            let preparing = execution.clone();
            let rejected_id = backend
                .run_on_adapter_runtime(async move {
                    Ok(prepare_rejected_shutdown(&preparing, stale, None).await)
                })
                .unwrap();
            // Explicitly stale bridge cache must not determine the retry ID.
            execution.worker_state.write().unwrap().last_command_id = 0;
            let result = backend.stop_worker(&request.worker_ref);
            assert!(!result.is_accepted());
            let message = result.message.unwrap();
            assert!(
                message.contains(if stale { "StaleCommandId" } else { "Conflict" }),
                "{message}"
            );
            assert!(!execution.shutdown_requested.load(Ordering::Acquire));
            assert!(
                backend
                    .workers
                    .lock()
                    .unwrap()
                    .contains_key(&request.worker_ref)
            );
            assert!(backend.stop_worker(&request.worker_ref).is_accepted());
            assert!(execution.handle.shared_state.snapshot().last_command_id > rejected_id);
            assert!(backend.workers.lock().unwrap().is_empty());
            assert!(execution.tasks.tasks.lock().unwrap().is_empty());
        }
    }

    #[test]
    #[serial_test::serial(worker_allocation)]
    #[cfg(feature = "http-server")]
    fn stop_late_shutdown_rejection_after_timeout_retains_waiter_without_double_enqueue() {
        let root = tempfile::tempdir().unwrap();
        let (backend, request) = profile_stop_fixture(root.path());
        let execution = backend
            .workers
            .lock()
            .unwrap()
            .get(&request.worker_ref)
            .unwrap()
            .clone();
        let checking = execution.clone();
        backend
            .run_on_adapter_runtime(async move {
                let (release, gate) = tokio::sync::oneshot::channel();
                let command_id = prepare_rejected_shutdown(&checking, false, Some(gate)).await;
                for _ in 0..2 {
                    let error = checking
                        .tasks
                        .request_shutdown(
                            &checking.handle,
                            &checking.shutdown_requested,
                            Duration::from_millis(10),
                        )
                        .await
                        .unwrap_err();
                    assert!(error.contains("timed out"), "{error}");
                    assert!(checking.shutdown_requested.load(Ordering::Acquire));
                    let retained = checking.tasks.shutdown_admission.lock().await;
                    let pending = retained.as_ref().unwrap();
                    assert_eq!(pending.command_id, command_id);
                    assert!(
                        pending
                            .send
                            .as_ref()
                            .is_some_and(|task| !task.is_finished())
                    );
                    assert!(pending.acknowledgement.is_none());
                }
                release.send(()).unwrap();
                let error = checking
                    .tasks
                    .request_shutdown(
                        &checking.handle,
                        &checking.shutdown_requested,
                        Duration::from_secs(5),
                    )
                    .await
                    .unwrap_err();
                assert!(error.contains("Conflict"), "{error}");
                assert!(!checking.shutdown_requested.load(Ordering::Acquire));
                assert!(checking.tasks.shutdown_admission.lock().await.is_none());
                Ok(())
            })
            .unwrap();
        assert!(backend.stop_worker(&request.worker_ref).is_accepted());
        assert!(execution.tasks.tasks.lock().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_ack_timeout_then_late_rejection_keeps_exact_receiver() {
        let (reply, receiver) = tokio::sync::oneshot::channel();
        let mut pending = RuntimeShutdownAdmission {
            command_id: 37,
            send: Some(tokio::spawn(async move {
                receiver.await.map_err(|e| e.to_string())
            })),
            acknowledgement: None,
            uncertainty: None,
        };
        let task = pending.send.as_ref().unwrap().id();
        assert!(
            pending
                .wait(Duration::from_millis(10))
                .await
                .unwrap_err()
                .contains("timed out")
        );
        assert!(pending.uncertainty.as_ref().unwrap().contains("timed out"));
        assert!(pending.acknowledgement.is_none());
        assert_eq!(pending.send.as_ref().unwrap().id(), task);
        let acknowledgement = protocol::WorkerCommandAcknowledgement {
            command_id: 37,
            command: protocol::WorkerCommandKind::Shutdown,
            disposition: protocol::WorkerCommandDisposition::StaleCommandId,
            state: protocol::WorkerStateSnapshot::initial(),
        };
        reply.send(acknowledgement.clone()).unwrap();
        pending.wait(Duration::from_secs(1)).await.unwrap();
        assert_eq!(pending.acknowledgement, Some(acknowledgement));
        assert!(pending.uncertainty.is_none());
    }

    #[tokio::test]
    async fn shutdown_ack_lag_and_closed_retain_correlated_unknown_evidence() {
        // A missing or mismatched private response is still unknown, even if
        // a later caller waits again. Broadcast lag is covered on a real endpoint.
        for response in [
            None,
            Some((39, protocol::WorkerCommandKind::Shutdown)),
            Some((38, protocol::WorkerCommandKind::Cancel)),
        ] {
            let (reply, receiver) = tokio::sync::oneshot::channel();
            let mut pending = RuntimeShutdownAdmission {
                command_id: 38,
                send: Some(tokio::spawn(async move {
                    receiver.await.map_err(|e| e.to_string())
                })),
                acknowledgement: None,
                uncertainty: None,
            };
            if let Some((command_id, command)) = response {
                reply
                    .send(protocol::WorkerCommandAcknowledgement {
                        command_id,
                        command,
                        disposition: protocol::WorkerCommandDisposition::Accepted,
                        state: protocol::WorkerStateSnapshot::initial(),
                    })
                    .unwrap();
            } else {
                drop(reply);
            }
            let error = pending.wait(Duration::from_secs(1)).await.unwrap_err();
            assert_eq!(
                pending.wait(Duration::from_secs(1)).await.unwrap_err(),
                error
            );
            assert_eq!(pending.command_id, 38);
            assert_eq!(pending.uncertainty, Some(error));
            assert!(pending.acknowledgement.is_none());
        }
    }

    #[test]
    #[serial_test::serial(worker_allocation)]
    #[cfg(feature = "http-server")]
    fn unconnected_cleanup_rejected_shutdown_retains_scope_for_retry() {
        let root = tempfile::tempdir().unwrap();
        let (backend, request) = profile_stop_fixture(root.path());
        let execution = backend
            .workers
            .lock()
            .unwrap()
            .get(&request.worker_ref)
            .unwrap()
            .clone();
        let preparing = execution.clone();
        backend
            .run_on_adapter_runtime(async move {
                prepare_rejected_shutdown(&preparing, true, None).await;
                Ok(())
            })
            .unwrap();
        let cleanup = || {
            backend.cleanup_unconnected_controller(
                &execution.handle,
                &execution.shutdown,
                &execution.tasks,
                &execution.shutdown_requested,
                &execution.worker_state,
            )
        };
        assert!(cleanup().unwrap_err().contains("StaleCommandId"));
        assert!(!execution.shutdown_requested.load(Ordering::Acquire));
        assert!(!execution.tasks.tasks.lock().unwrap().is_empty());
        assert!(cleanup().is_ok());
        assert!(execution.tasks.tasks.lock().unwrap().is_empty());
        assert!(backend.stop_worker(&request.worker_ref).is_accepted());
    }

    #[test]
    #[serial_test::serial(worker_allocation)]
    #[cfg(feature = "http-server")]
    fn duplicate_connect_rejected_shutdown_retains_actual_candidate_until_stop_retry() {
        for operation in [
            WorkerExecutionOperation::Spawn,
            WorkerExecutionOperation::Restore,
        ] {
            let root = tempfile::tempdir().unwrap();
            let candidate_root = tempfile::tempdir().unwrap();
            let (backend, request) = profile_stop_fixture(root.path());
            let primary = backend
                .workers
                .lock()
                .unwrap()
                .get(&request.worker_ref)
                .unwrap()
                .clone();
            let (candidate_backend, candidate_request) =
                profile_stop_fixture(candidate_root.path());
            let candidate = candidate_backend
                .workers
                .lock()
                .unwrap()
                .remove(&candidate_request.worker_ref)
                .unwrap();
            assert!(!primary.handle.same_controller(&candidate.handle));
            let preparing = candidate.clone();
            candidate_backend
                .run_on_adapter_runtime(async move {
                    prepare_rejected_shutdown(&preparing, true, None).await;
                    Ok(())
                })
                .unwrap();
            let result = {
                let lock = backend.worker_lock(&request.worker_ref).unwrap();
                let _guard = lock.lock().unwrap();
                backend.connect_controller_scope(
                    operation,
                    request.worker_ref.clone(),
                    request.context.clone(),
                    candidate.handle.clone(),
                    candidate.shutdown.clone(),
                    candidate.tasks.clone(),
                    candidate.shutdown_requested.clone(),
                    Some(request.operation_id),
                    Vec::new(),
                    candidate.workspace_client.clone(),
                    None,
                    candidate.workdir_source_policy.clone(),
                )
            };
            match result {
                WorkerExecutionSpawnResult::ReconciliationRequired {
                    result,
                    worker_state,
                    ..
                } => {
                    assert!(result.message.unwrap().contains("StaleCommandId"));
                    assert!(
                        worker_state.is_none(),
                        "existing snapshot is not candidate cleanup proof"
                    );
                }
                other => panic!(
                    "duplicate cleanup failure was classified as side-effect-free: {other:?}"
                ),
            }
            let retained = primary.tasks.cleanup_candidates.lock().unwrap()[0].clone();
            assert!(retained.handle.same_controller(&candidate.handle));
            assert!(Arc::ptr_eq(&retained.shutdown, &candidate.shutdown));
            assert!(Arc::ptr_eq(&retained.tasks.tasks, &candidate.tasks.tasks));
            assert!(Arc::ptr_eq(
                &retained.tasks.shutdown_admission,
                &candidate.tasks.shutdown_admission
            ));
            let registered = backend
                .workers
                .lock()
                .unwrap()
                .get(&request.worker_ref)
                .unwrap()
                .clone();
            assert!(registered.handle.same_controller(&primary.handle));
            assert_eq!(backend.workers.lock().unwrap().len(), 1);
            assert!(
                backend
                    .preflight_restore(&request)
                    .unwrap_err()
                    .worker_state
                    .is_none()
            );
            assert!(matches!(
                backend.restore_worker(request.clone()),
                WorkerExecutionSpawnResult::ReconciliationRequired { .. }
            ));

            // Fail candidate cleanup once more during Stop. The main Controller
            // must still join, but that cannot turn the failed child into Stopped.
            let preparing = candidate.clone();
            candidate_backend
                .run_on_adapter_runtime(async move {
                    prepare_rejected_shutdown(&preparing, false, None).await;
                    Ok(())
                })
                .unwrap();
            let stopped = backend.stop_worker(&request.worker_ref);
            assert!(!stopped.is_accepted());
            assert!(stopped.message.unwrap().contains("Conflict"));
            assert!(primary.handle.protocol_is_closed());
            assert!(primary.tasks.tasks.lock().unwrap().is_empty());
            let checking_scope = primary.tasks.clone();
            let incomplete_scope =
                backend.run_on_adapter_runtime(async move { checking_scope.join().await });
            assert!(
                incomplete_scope
                    .unwrap_err()
                    .contains("unconnected Controller cleanup remains unproven")
            );
            assert!(
                backend
                    .workers
                    .lock()
                    .unwrap()
                    .contains_key(&request.worker_ref)
            );
            assert_eq!(primary.tasks.cleanup_candidates.lock().unwrap().len(), 1);
            assert!(!candidate.tasks.tasks.lock().unwrap().is_empty());
            assert!(backend.stop_worker(&request.worker_ref).is_accepted());
            assert!(candidate.tasks.tasks.lock().unwrap().is_empty());
            assert!(primary.tasks.cleanup_candidates.lock().unwrap().is_empty());
            assert!(backend.workers.lock().unwrap().is_empty());
        }
    }

    #[test]
    #[serial_test::serial(worker_allocation)]
    #[cfg(feature = "http-server")]
    fn duplicate_connect_timeout_retains_candidate_waiter_and_no_false_stop() {
        let root = tempfile::tempdir().unwrap();
        let candidate_root = tempfile::tempdir().unwrap();
        let (mut backend, request) = profile_stop_fixture(root.path());
        // Only admission's deadline is shortened. The real Controller, receipt
        // correlation, retained candidate and completion/join barriers stay live.
        // The candidate send is gated below, so timeout is not a scheduler race.
        let normal_admission_timeout = backend.shutdown_admission_timeout;
        backend.shutdown_admission_timeout = Duration::from_millis(100);
        let primary = backend
            .workers
            .lock()
            .unwrap()
            .get(&request.worker_ref)
            .unwrap()
            .clone();
        let (candidate_backend, candidate_request) = profile_stop_fixture(candidate_root.path());
        let candidate = candidate_backend
            .workers
            .lock()
            .unwrap()
            .remove(&candidate_request.worker_ref)
            .unwrap();
        let (release, gate) = tokio::sync::oneshot::channel();
        let preparing = candidate.clone();
        let command_id = candidate_backend
            .run_on_adapter_runtime(async move {
                Ok(prepare_rejected_shutdown(&preparing, false, Some(gate)).await)
            })
            .unwrap();
        let result = {
            let lock = backend.worker_lock(&request.worker_ref).unwrap();
            let _guard = lock.lock().unwrap();
            backend.connect_controller_scope(
                WorkerExecutionOperation::Restore,
                request.worker_ref.clone(),
                request.context.clone(),
                candidate.handle.clone(),
                candidate.shutdown.clone(),
                candidate.tasks.clone(),
                candidate.shutdown_requested.clone(),
                Some(request.operation_id),
                Vec::new(),
                candidate.workspace_client.clone(),
                None,
                candidate.workdir_source_policy.clone(),
            )
        };
        assert!(matches!(
            result,
            WorkerExecutionSpawnResult::ReconciliationRequired { .. }
        ));
        let stopped = backend.stop_worker(&request.worker_ref);
        assert!(!stopped.is_accepted());
        assert!(stopped.message.unwrap().contains("timed out"));
        assert!(primary.handle.protocol_is_closed());
        let retained = primary.tasks.cleanup_candidates.lock().unwrap()[0].clone();
        assert!(retained.handle.same_controller(&candidate.handle));
        assert!(Arc::ptr_eq(
            &retained.tasks.shutdown_admission,
            &candidate.tasks.shutdown_admission
        ));
        let checking = retained.clone();
        backend
            .run_on_adapter_runtime(async move {
                let admission = checking.tasks.shutdown_admission.lock().await;
                let pending = admission.as_ref().unwrap();
                assert_eq!(
                    pending.command_id, command_id,
                    "unknown admission must not enqueue another command"
                );
                assert!(
                    pending
                        .send
                        .as_ref()
                        .is_some_and(|task| !task.is_finished())
                );
                assert!(pending.uncertainty.as_ref().unwrap().contains("timed out"));
                assert!(pending.acknowledgement.is_none());
                Ok(())
            })
            .unwrap();
        assert!(
            backend
                .workers
                .lock()
                .unwrap()
                .contains_key(&request.worker_ref)
        );
        backend.shutdown_admission_timeout = normal_admission_timeout;
        release.send(()).unwrap();
        let rejected = backend.stop_worker(&request.worker_ref);
        assert!(!rejected.is_accepted());
        assert!(rejected.message.unwrap().contains("Conflict"));
        assert!(!candidate.shutdown_requested.load(Ordering::Acquire));
        assert_eq!(primary.tasks.cleanup_candidates.lock().unwrap().len(), 1);
        assert!(backend.stop_worker(&request.worker_ref).is_accepted());
        assert!(candidate.tasks.tasks.lock().unwrap().is_empty());
        assert!(primary.tasks.tasks.lock().unwrap().is_empty());
        assert!(primary.tasks.cleanup_candidates.lock().unwrap().is_empty());
        assert!(backend.workers.lock().unwrap().is_empty());
    }

    #[test]
    fn subject_create_recovery_checks_actual_absence_and_pending_candidates() {
        let root = tempfile::tempdir().unwrap();
        let backend = WorkerRuntimeExecutionBackend::new(
            ProfileRuntimeWorkerFactory::new(root.path())
                .with_runtime_store_dir(root.path().join("runtime")),
        )
        .unwrap();
        let worker_ref = WorkerRef::new(WorkerId::now_v7());
        let recovery = runtime_api::SubjectCreateRecoveryRequest {
            workspace_id: "ws-test".into(),
            worker_id: worker_ref.worker_id,
            create_fingerprint: "failed-create".into(),
            operation_id: "recovery-1".into(),
        };
        backend.recover_subject_create(&recovery).unwrap();
        // No Controller exists, but unresolved task ownership is not absence.
        backend.pending_restores.lock().unwrap().insert(
            worker_ref.clone(),
            Arc::new(PendingRuntimeRestore {
                execution_id: uuid::Uuid::now_v7(),
                request: direct_restore_request(worker_ref.clone()),
                attempt_request: Mutex::new(None),
                cleanup_only: false,
                task: tokio::sync::Mutex::new(None),
                task_in_flight: AtomicBool::new(false),
                result: Mutex::new(None),
                activated: Mutex::new(None),
                activation_started: AtomicBool::new(false),
                discard_started: AtomicBool::new(false),
                discard_result: Mutex::new(None),
                failure: Mutex::new(Some("task completion unknown".into())),
            }),
        );
        assert!(
            backend
                .recover_subject_create(&recovery)
                .unwrap_err()
                .contains("pending")
        );
        assert!(
            backend
                .pending_restores
                .lock()
                .unwrap()
                .contains_key(&worker_ref)
        );
        assert!(backend.workers.lock().unwrap().is_empty());
    }

    #[test]
    fn pending_restore_join_failure_never_becomes_absence_on_stop_retry() {
        let root = tempfile::tempdir().unwrap();
        let backend = WorkerRuntimeExecutionBackend::new(
            ProfileRuntimeWorkerFactory::new(root.path())
                .with_runtime_store_dir(root.path().join("runtime")),
        )
        .unwrap();
        // No Controller was ever published: this is the pending-task ownership
        // rule, not saved-Session restore. Do not boot a Worker to manufacture it.
        let request = direct_restore_request(WorkerRef::new(WorkerId::now_v7()));
        let failed = backend
            .spawn_on_adapter_runtime(async {
                panic!("factory scope failed before publishing result")
            })
            .unwrap();
        let pending = Arc::new(PendingRuntimeRestore {
            execution_id: uuid::Uuid::now_v7(),
            request: request.clone(),
            attempt_request: Mutex::new(None),
            cleanup_only: false,
            task: tokio::sync::Mutex::new(Some(failed)),
            task_in_flight: AtomicBool::new(false),
            result: Mutex::new(None),
            activated: Mutex::new(None),
            activation_started: AtomicBool::new(false),
            discard_started: AtomicBool::new(false),
            discard_result: Mutex::new(None),
            failure: Mutex::new(None),
        });
        backend
            .pending_restores
            .lock()
            .unwrap()
            .insert(request.worker_ref.clone(), pending.clone());
        for _ in 0..3 {
            let stopped = backend.stop_worker(&request.worker_ref);
            assert!(!stopped.is_accepted());
            assert!(
                stopped
                    .message
                    .unwrap()
                    .contains("restore factory task failed")
            );
            assert!(pending.failure.lock().unwrap().is_some());
            assert!(pending.result.lock().unwrap().is_none());
            assert!(Arc::ptr_eq(
                &backend
                    .pending_restore(&request.worker_ref)
                    .unwrap()
                    .unwrap(),
                &pending
            ));
            assert!(backend.workers.lock().unwrap().is_empty());
        }
        assert!(matches!(
            backend.restore_worker(request),
            WorkerExecutionSpawnResult::ReconciliationRequired { .. }
        ));
    }

    #[test]
    #[serial_test::serial(worker_allocation)]
    #[cfg(feature = "http-server")]
    fn stop_joins_healthy_self_terminated_controller_with_closed_endpoint() {
        let root = tempfile::tempdir().unwrap();
        let (backend, request) = profile_stop_fixture(root.path());
        let recovery = runtime_api::SubjectCreateRecoveryRequest {
            workspace_id: "ws-test".into(),
            worker_id: request.worker_ref.worker_id,
            create_fingerprint: "failed-create".into(),
            operation_id: "recovery-1".into(),
        };
        assert!(
            backend
                .recover_subject_create(&recovery)
                .unwrap_err()
                .contains("still present")
        );
        let execution = backend
            .workers
            .lock()
            .unwrap()
            .get(&request.worker_ref)
            .unwrap()
            .clone();
        let handle = execution.handle.clone();
        let controller = execution.tasks.tasks.lock().unwrap()[0].clone();
        backend
            .run_on_adapter_runtime(async move {
                handle
                    .send(Method::Shutdown {
                        command: WorkerCommandEnvelope::new(1),
                    })
                    .await
                    .map_err(|error| error.to_string())?;
                tokio::time::timeout(Duration::from_secs(5), async {
                    loop {
                        if handle.protocol_is_closed()
                            && controller
                                .completion
                                .lock()
                                .await
                                .task
                                .as_ref()
                                .unwrap()
                                .is_finished()
                        {
                            break;
                        }
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .map_err(|error| error.to_string())?;
                Ok(())
            })
            .unwrap();
        assert!(!execution.shutdown_requested.load(Ordering::Acquire));
        assert!(
            backend
                .recover_subject_create(&recovery)
                .unwrap_err()
                .contains("still present"),
            "closed Controller is still residual execution"
        );
        let stop = WorkerExecutionStopRequest {
            worker_ref: request.worker_ref.clone(),
            operation_id: crate::execution::WorkerLifecycleOperationId::new(),
        };
        let original = backend.stop_worker_operation(stop.clone());
        assert!(original.is_accepted(), "{original:?}");
        let receipt = original.termination.as_ref().unwrap();
        assert_eq!(receipt.execution_id, execution.tasks.execution_id);
        assert!(backend.workers.lock().unwrap().is_empty());
        backend.recover_subject_create(&recovery).unwrap();
        assert!(execution.tasks.tasks.lock().unwrap().is_empty());
        assert_eq!(backend.stop_worker_operation(stop), original);
        assert!(
            !backend.stop_worker(&request.worker_ref).is_accepted(),
            "identity-less absence is not a replay"
        );
    }

    #[test]
    #[serial_test::serial(worker_allocation)]
    #[cfg(feature = "http-server")]
    fn stop_and_unconnected_cleanup_retain_abnormal_controller_completion_across_retries() {
        let root = tempfile::tempdir().unwrap();
        let (backend, request) = profile_stop_fixture(root.path());
        let execution = backend
            .workers
            .lock()
            .unwrap()
            .get(&request.worker_ref)
            .unwrap()
            .clone();
        let controller = execution.tasks.tasks.lock().unwrap()[0].clone();
        let aborted_controller = Arc::clone(&controller);
        backend
            .run_on_adapter_runtime(async move {
                aborted_controller
                    .completion
                    .lock()
                    .await
                    .task
                    .as_ref()
                    .unwrap()
                    .abort();
                tokio::time::timeout(Duration::from_secs(5), async {
                    while !aborted_controller
                        .completion
                        .lock()
                        .await
                        .task
                        .as_ref()
                        .unwrap()
                        .is_finished()
                    {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .map_err(|error| error.to_string())?;
                Ok(())
            })
            .unwrap();
        for _ in 0..3 {
            let cleanup = backend
                .cleanup_unconnected_controller(
                    &execution.handle,
                    &execution.shutdown,
                    &execution.tasks,
                    &execution.shutdown_requested,
                    &execution.worker_state,
                )
                .unwrap_err();
            assert!(cleanup.contains("controller task failed"), "{cleanup}");
            let stopped = backend.stop_worker(&request.worker_ref);
            assert_eq!(
                stopped.outcome,
                crate::execution::WorkerExecutionOutcome::Errored
            );
            assert!(stopped.message.unwrap().contains("controller task failed"));
            let workers = backend.workers.lock().unwrap();
            let retained = workers
                .get(&request.worker_ref)
                .expect("unknown cleanup must retain owner");
            assert!(retained.handle.same_controller(&execution.handle));
            assert!(Arc::ptr_eq(
                &retained.tasks.tasks.lock().unwrap()[0],
                &controller
            ));
        }
        let retained = execution.tasks.tasks.lock().unwrap().clone();
        assert_eq!(
            retained.len(),
            2,
            "failed task and failed shutdown proof remain; relays drain"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial(worker_allocation)]
    #[cfg(feature = "http-server")]
    async fn profile_factory_saved_subjektiv_rechecks_host_without_replaying_registration() {
        let root = tempfile::tempdir().unwrap();
        let runtime_store = root.path().join("runtime");
        let mut request = saved_subjektiv_restore_fixture(&runtime_store, true).await;
        // Permit only the owner connection check. Any registration or protected
        // startup data request is counted and refused, never silently ignored.
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observed_calls = calls.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        request.request.workspace_api.as_mut().unwrap().base_url =
            format!("http://{}", listener.local_addr().unwrap());
        let app = axum::Router::new().route(
            "/api/w/workspace-saved-subjektiv/subjektiv/worker-connection",
            axum::routing::get(|| async { axum::Json(serde_json::json!({
                "workspace_id":"workspace-saved-subjektiv", "subject_id":"saved-subject", "kind":"subject_body"
            })) }),
        ).fallback(move || {
            let calls = observed_calls.clone();
            async move {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                axum::http::StatusCode::SERVICE_UNAVAILABLE
            }
        });
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        struct AbortServer(tokio::task::AbortHandle);
        impl Drop for AbortServer {
            fn drop(&mut self) {
                self.0.abort();
            }
        }
        let _server_cleanup = AbortServer(server.abort_handle());
        let worker_name =
            ProfileRuntimeWorkerFactory::runtime_worker_name_for_ref(&request.worker_ref);
        let aggregate_dir = runtime_store
            .join("workers")
            .join(request.worker_ref.worker_id.to_string());
        let metadata_store = WorkerAggregateStore::new(&aggregate_dir, &worker_name).unwrap();
        let saved_metadata = metadata_store.read_by_name(&worker_name).unwrap().unwrap();
        let saved_active = saved_metadata.active.as_ref().unwrap();
        let session_store = WorkerSessionStore::new(aggregate_dir.join("session")).unwrap();
        for _ in 0..2 {
            request.deferred_workdir_scope = Arc::new(std::sync::OnceLock::new());
            // Fresh factory: exercise the same saved authority after both a
            // restart and another explicit restore, not a mock Controller path.
            let factory =
                ProfileRuntimeWorkerFactory::new(root.path().join("nonexistent-current-profiles"))
                    .with_runtime_store_dir(&runtime_store)
                    .with_runtime_id("runtime-subjektiv-test");
            let before = persisted_files(&runtime_store);
            factory.preflight_restore(&request).await.unwrap();
            assert_eq!(
                persisted_files(&runtime_store),
                before,
                "preflight must be read-only"
            );
            assert!(factory.observation_hub.workers.lock().unwrap().is_empty());
            let controller = factory
                .restore_controller(request.clone())
                .await
                .unwrap_or_else(|error| panic!("saved Subjektiv restore failed: {error}"));
            assert_eq!(
                controller.handle.shared_state.catalog_status(),
                WorkerStatus::Idle
            );
            shutdown_profile_controller(controller).await;
            let restored_metadata = metadata_store.read_by_name(&worker_name).unwrap().unwrap();
            assert_eq!(restored_metadata.active, saved_metadata.active);
            assert_eq!(
                restored_metadata.resolved_manifest_snapshot,
                saved_metadata.resolved_manifest_snapshot
            );
            assert_eq!(
                restored_metadata.subjektiv_session_attribution,
                saved_metadata.subjektiv_session_attribution
            );
            let entries = session_store
                .read_all(saved_active.session_id, saved_active.segment_id.unwrap())
                .unwrap();
            assert!(
                matches!(entries.first(), Some(LogEntry::AnnotatedSegmentStart {
                system_prompt: Some(prompt),
                ..
            }) if prompt == SAVED_SUBJEKTIV_SYSTEM_PROMPT)
            );
            assert_eq!(
                session_store::collect_state(&entries)
                    .system_prompt
                    .as_deref(),
                Some(SAVED_SUBJEKTIV_SYSTEM_PROMPT),
                "actual restore must replay the committed prompt rather than re-render it"
            );
            request.operation_id = crate::execution::WorkerLifecycleOperationId::new();
        }
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "normal restore must not replay registration or fetch startup data"
        );
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
        assert!(!root.path().join("nonexistent-current-profiles").exists());
    }

    #[test]
    #[serial_test::serial(worker_allocation)]
    #[cfg(feature = "http-server")]
    fn profile_backend_restores_saved_workdir_reference_without_a_materializer() {
        let root = tempfile::tempdir().unwrap();
        let store = root.path().join("runtime");
        let setup = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let mut request = setup.block_on(saved_subjektiv_restore_fixture(&store, true));
        let alias = WorkdirAttachmentAlias::new("offline").unwrap();
        request
            .request
            .workdir_attachments
            .push(WorkingDirectoryAttachmentClaim {
                provider: Default::default(),
                alias,
                working_directory_id: "unavailable-checkout".into(),
                relative_cwd: Some("unavailable-cwd".into()),
                capabilities: WorkdirSessionCapabilities::READ_ONLY,
            });
        let backend = WorkerRuntimeExecutionBackend::new(
            ProfileRuntimeWorkerFactory::new(root.path().join("missing-profiles"))
                .with_runtime_store_dir(&store)
                .with_runtime_id("runtime-subjektiv-test"),
        )
        .unwrap();
        backend.preflight_restore(&request).unwrap();
        let restored = backend.restore_worker(request.clone());
        assert!(
            matches!(restored, WorkerExecutionSpawnResult::Connected { .. }),
            "{restored:?}"
        );
        backend
            .activate_restored_worker(request.operation_id, &request.worker_ref)
            .unwrap();
        let session = backend.workers.lock().unwrap()[&request.worker_ref]
            .handle
            .shared_state
            .fs_view()
            .unwrap()
            .session()
            .clone();
        assert_eq!(session.workdir().id().as_str(), "unavailable-checkout");
        backend
            .run_on_adapter_runtime(async move {
                assert!(
                    session
                        .read(workdir::ReadRequest {
                            path: workdir::WorkdirPath::new("README.md").unwrap(),
                            offset: 0,
                            limit: 10,
                            max_bytes: 1024,
                        })
                        .await
                        .is_err()
                );
                Ok(())
            })
            .unwrap();
        assert!(backend.stop_worker(&request.worker_ref).is_accepted());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial(worker_allocation)]
    #[cfg(feature = "http-server")]
    async fn profile_factory_pending_subjektiv_restore_requires_operation_owned_launch_material() {
        let root = tempfile::tempdir().unwrap();
        let runtime_store = root.path().join("runtime");
        let options = crate::fs_store::FsRuntimeStoreOptions::new(&runtime_store)
            .with_runtime_id("runtime-subjektiv-test");
        let runtime = EmbeddedRuntime::with_fs_store(options.clone()).unwrap();
        let mut request = saved_subjektiv_restore_fixture(&runtime_store, false).await;
        // Save the catalog through its normal writer, then cold-open before
        // repair. The Workspace-backed pending Session must not be materialized
        // by discovery, just as the unassigned pending failure fixtures must not.
        runtime
            .test_runtime_store()
            .write_worker_record(&crate::fs_store::PersistedWorkerRecord {
                workdir_attachments_guard: Default::default(),
                restore_guard: Default::default(),
                worker_ref: request.worker_ref.clone(),
                worker_id: request.worker_ref.worker_id,
                profile: request.request.profile.clone(),
                display_name: None,
                profile_source: request.request.profile_source.reference(),
                config_bundle: request.request.config_bundle.clone(),
                created_at_ms: None,
                status: crate::catalog::WorkerStatus::Stopped,
                last_finished_submission_request_id: None,
                execution_state: crate::fs_store::PersistedWorkerExecutionState::Stopped(Some(
                    crate::fs_store::PersistedWorkerExecution {
                        request: request.request.clone(),
                        binding: None,
                    },
                )),
                workspace_id: Some("workspace-saved-subjektiv".into()),
                cancel_results: Default::default(),
                workdir_attachments: Vec::new(),
                logical_workdir_attachments: Vec::new(),
            })
            .unwrap();
        drop(runtime);
        let runtime = EmbeddedRuntime::with_fs_store(options).unwrap();
        assert!(
            !runtime_store
                .join("workers")
                .join(request.worker_ref.worker_id.to_string())
                .join("session/session.json")
                .exists()
        );
        drop(runtime);
        let factory = ProfileRuntimeWorkerFactory::new(root.path())
            .with_runtime_store_dir(&runtime_store)
            .with_runtime_id("runtime-subjektiv-test");
        let worker_name =
            ProfileRuntimeWorkerFactory::runtime_worker_name_for_ref(&request.worker_ref);
        let store = WorkerAggregateStore::new(
            factory.worker_aggregate_dir(&request.worker_ref).unwrap(),
            &worker_name,
        )
        .unwrap();
        let metadata = store.read_by_name(&worker_name).unwrap().unwrap();
        let pending_session_id = metadata.active.as_ref().unwrap().session_id;
        assert!(metadata.active.as_ref().unwrap().segment_id.is_none());
        let before = persisted_files(&runtime_store);
        let error = factory.preflight_restore(&request).await.unwrap_err();
        assert!(
            error
                .legacy_diagnostic
                .as_deref()
                .unwrap_or_default()
                .contains("Pending Workspace Worker restore requires"),
            "{error}"
        );
        assert_eq!(persisted_files(&runtime_store), before);
        let mut bundle = test_bundle();
        bundle.metadata.workspace_id = "workspace-saved-subjektiv".to_string();
        let builtins = worker::PromptCatalog::builtins_only().unwrap();
        let projection = builtins.projection();
        let mut templates = projection.templates.clone();
        templates.insert(
            "default".to_string(),
            "OPERATION-OWNED-PENDING-SYSTEM-PROMPT".to_string(),
        );
        templates.insert(
            "internal.notify_wrapper".to_string(),
            "SAVED {{ message }}".to_string(),
        );
        let mut catalog = worker::EffectivePromptCatalog::new(
            templates,
            projection.schema_fingerprint.clone(),
            projection.toolchain_fingerprint.clone(),
        )
        .unwrap();
        catalog.source_digest = "saved-source".to_string();
        bundle.prompt_catalog = Some(catalog);
        let bundle = bundle.with_computed_digest();
        let mut missing_projection = request.clone();
        let mut missing_projection_bundle = bundle.clone();
        missing_projection_bundle.prompt_catalog = None;
        missing_projection.config_bundle = Some(missing_projection_bundle.with_computed_digest());
        let mut wrong_workspace = request.clone();
        let mut wrong_workspace_bundle = bundle.clone();
        wrong_workspace_bundle.metadata.workspace_id = "another-workspace".to_string();
        wrong_workspace.config_bundle = Some(wrong_workspace_bundle.with_computed_digest());
        let mut missing_instruction = request.clone();
        let mut missing_instruction_bundle = bundle.clone();
        let mut templates = projection.templates.clone();
        templates.remove("default");
        missing_instruction_bundle.prompt_catalog = Some(
            worker::EffectivePromptCatalog::new(
                templates,
                projection.schema_fingerprint.clone(),
                projection.toolchain_fingerprint.clone(),
            )
            .unwrap(),
        );
        missing_instruction.config_bundle = Some(missing_instruction_bundle.with_computed_digest());
        for (invalid, expected) in [
            (request.clone(), "requires operation-owned launch material"),
            (
                missing_projection,
                "requires a saved Workspace Prompt projection",
            ),
            (
                wrong_workspace,
                "Workspace Prompt projection scope mismatch",
            ),
            (missing_instruction, "invalid pending Worker launch Prompt"),
        ] {
            let error = factory.preflight_restore(&invalid).await.unwrap_err();
            assert!(
                error
                    .legacy_diagnostic
                    .as_deref()
                    .unwrap_or_default()
                    .contains(expected),
                "{error}"
            );
            let error = match factory.restore_controller(invalid).await {
                Ok(controller) => {
                    shutdown_profile_controller(controller).await;
                    panic!("invalid pending launch authority started a Controller");
                }
                Err(error) => error,
            };
            assert_eq!(error.stage, RuntimeRestoreStage::Preflight);
            assert_eq!(persisted_files(&runtime_store), before);
            assert!(
                factory
                    .prompt_projection_cache
                    .active("workspace-saved-subjektiv")
                    .unwrap()
                    .is_none()
            );
            assert!(factory.observation_hub.workers.lock().unwrap().is_empty());
        }
        request.config_bundle = Some(bundle);
        factory.preflight_restore(&request).await.unwrap();
        assert_eq!(persisted_files(&runtime_store), before);
        assert!(
            factory
                .prompt_projection_cache
                .active("workspace-saved-subjektiv")
                .unwrap()
                .is_none()
        );
        let controller = factory
            .restore_controller(request.clone())
            .await
            .unwrap_or_else(|error| panic!("pending saved Subjektiv restore failed: {error}"));
        assert_eq!(
            controller.handle.shared_state.catalog_status(),
            WorkerStatus::Idle
        );
        shutdown_profile_controller(controller).await;
        let restored = store.read_by_name(&worker_name).unwrap().unwrap();
        assert_eq!(
            restored.resolved_manifest_snapshot, metadata.resolved_manifest_snapshot,
            "pending launch material must not replace the saved Manifest"
        );
        assert_eq!(
            restored.subjektiv_session_attribution, metadata.subjektiv_session_attribution,
            "pending restore must retain committed Subject attribution"
        );
        let active = restored.active.unwrap();
        assert_eq!(active.session_id, pending_session_id);
        let segment_id = active
            .segment_id
            .expect("operation-owned launch must commit the initial Segment before exposure");
        let entries = WorkerSessionStore::new(
            factory
                .worker_aggregate_dir(&request.worker_ref)
                .unwrap()
                .join("session"),
        )
        .unwrap()
        .read_all(active.session_id, segment_id)
        .unwrap();
        assert!(
            matches!(entries.first(), Some(LogEntry::AnnotatedSegmentStart {
            session_id,
            system_prompt: Some(prompt),
            history,
            forked_from: None,
            compacted_from: None,
            ..
        }) if *session_id == pending_session_id
            && prompt.contains("OPERATION-OWNED-PENDING-SYSTEM-PROMPT")
            && prompt.contains("Saved Subject restore behavior")
            && history.is_empty())
        );
        assert!(
            session_store::collect_state(&entries)
                .system_prompt
                .is_some()
        );
    }

    #[test]
    fn saved_manifest_policy_rejects_mismatched_or_missing_trusted_settings() {
        let root = tempfile::tempdir().unwrap();
        let worker_ref = WorkerRef::new(WorkerId::now_v7());
        let (saved, request) = saved_subjektiv_policy(root.path(), &worker_ref);
        let mut metadata = WorkerMetadata::new(&saved.worker.name, None);
        metadata.resolved_manifest_snapshot =
            Some(manifest::write_persisted_worker_manifest_snapshot(&saved).unwrap());
        let (restored, _) =
            ProfileRuntimeWorkerFactory::manifest_for_restore(&metadata, &request).unwrap();
        assert_eq!(
            manifest::write_persisted_worker_manifest_snapshot(&restored).unwrap(),
            metadata.resolved_manifest_snapshot.clone().unwrap()
        );
        let mut wrong_settings = request.clone();
        wrong_settings.memory_settings.as_mut().unwrap().language = "different language".into();
        let mut detached = request.clone();
        detached.feature_initialization = Default::default();
        let mut missing_settings = request.clone();
        missing_settings.memory_settings = None;
        for (invalid, expected) in [
            (wrong_settings, "subjektiv settings snapshot mismatch"),
            (detached, "unauthorized subjektiv attachment"),
            (missing_settings, "missing its trusted settings snapshot"),
        ] {
            let error = ProfileRuntimeWorkerFactory::manifest_for_restore(&metadata, &invalid)
                .err()
                .expect("invalid saved policy must be rejected");
            assert!(error.contains(expected), "{error}");
        }
    }

    // Integration: real Worker startup writes the saved Manifest/Session, then
    // both factory entry points reject it before allocating any live resources.
    // The local input matrix belongs to saved_manifest_policy_* above.
    #[tokio::test]
    #[serial_test::serial(worker_allocation)]
    #[cfg(feature = "http-server")]
    async fn profile_factory_saved_manifest_mismatch_rejected_before_live_work() {
        let root = tempfile::tempdir().unwrap();
        let runtime_store = root.path().join("runtime");
        let request = saved_subjektiv_restore_fixture(&runtime_store, true).await;
        let factory = ProfileRuntimeWorkerFactory::new(root.path())
            .with_runtime_store_dir(&runtime_store)
            .with_runtime_id("runtime-subjektiv-test");
        let before = persisted_files(&runtime_store);
        let mut wrong_settings = request.clone();
        wrong_settings
            .request
            .memory_settings
            .as_mut()
            .unwrap()
            .language = "different language".into();
        let error = factory
            .preflight_restore(&wrong_settings)
            .await
            .unwrap_err();
        assert!(
            error
                .legacy_diagnostic
                .as_deref()
                .unwrap_or_default()
                .contains("subjektiv settings snapshot mismatch"),
            "{error}"
        );
        let error = match factory.restore_controller(wrong_settings).await {
            Ok(controller) => {
                shutdown_profile_controller(controller).await;
                panic!("invalid restore started a Controller")
            }
            Err(error) => error,
        };
        assert_eq!(error.stage, RuntimeRestoreStage::Preflight);
        assert_eq!(persisted_files(&runtime_store), before);
        assert!(factory.observation_hub.workers.lock().unwrap().is_empty());
        let run_dir = factory
            .worker_aggregate_dir(&request.worker_ref)
            .unwrap()
            .join("runs");
        assert!(
            !run_dir.exists(),
            "mismatch must reject before creating any run resources"
        );
    }

    #[test]
    fn profile_factory_reads_retained_session_from_canonical_worker_aggregate() {
        let root = tempfile::tempdir().unwrap();
        let runtime_store_dir = root.path().join("runtime");
        let worker_ref = WorkerRef::new(WorkerId::now_v7());
        let (session_id, segment_id, entry_id) =
            write_retained_profile_worker(&runtime_store_dir, &worker_ref);
        let canonical_dir = runtime_store_dir
            .join("workers")
            .join(worker_ref.worker_id.to_string());
        let legacy_prefixed_dir = runtime_store_dir.join("workers").join(
            ProfileRuntimeWorkerFactory::runtime_worker_name_for_ref(&worker_ref),
        );
        assert!(!legacy_prefixed_dir.exists());
        let files_before = persisted_files(&runtime_store_dir);
        let backend = WorkerRuntimeExecutionBackend::new(
            ProfileRuntimeWorkerFactory::new(root.path().join("profiles"))
                .with_runtime_store_dir(&runtime_store_dir),
        )
        .unwrap();

        let retained = backend.worker_session(WorkerSessionObservationRequest {
            worker_ref: worker_ref.clone(),
        });

        let runtime_api::WorkerSessionAvailability::RetainedSnapshot { identity, snapshot } =
            retained
        else {
            panic!("canonical aggregate must produce a retained snapshot");
        };
        assert_eq!(identity.session_id, session_id.to_string());
        assert_eq!(identity.segment_id, segment_id.to_string());
        assert_eq!(identity.entry_count, 1);
        assert_eq!(snapshot.entries.len(), 1);
        assert_eq!(snapshot.entries[0].entry_id, entry_id);
        assert_eq!(
            snapshot.entries[0].data,
            protocol::SessionSnapshotEntryData::Message {
                role: protocol::SessionMessageRole::Assistant,
                content: vec![protocol::SessionContentPart::Text {
                    text: "retained response".to_string(),
                }],
            }
        );
        assert!(canonical_dir.is_dir());
        assert!(!legacy_prefixed_dir.exists());
        assert_eq!(persisted_files(&runtime_store_dir), files_before);
        assert!(backend.workers.lock().unwrap().is_empty());
        assert!(
            backend
                .factory
                .observation_hub
                .workers
                .lock()
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn profile_factory_retained_read_keeps_missing_aggregate_typed_and_absent() {
        let root = tempfile::tempdir().unwrap();
        let runtime_store_dir = root.path().join("runtime");
        let worker_ref = WorkerRef::new(WorkerId::now_v7());
        let unconfigured_backend = WorkerRuntimeExecutionBackend::new(
            ProfileRuntimeWorkerFactory::new(root.path().join("unconfigured-profiles")),
        )
        .unwrap();
        assert!(matches!(
            unconfigured_backend.worker_session(WorkerSessionObservationRequest {
                worker_ref: worker_ref.clone(),
            }),
            runtime_api::WorkerSessionAvailability::Unavailable {
                reason: runtime_api::WorkerSessionUnavailableReason::RetentionMissing,
                ..
            }
        ));
        assert!(!root.path().join("unconfigured-profiles").exists());
        assert!(unconfigured_backend.workers.lock().unwrap().is_empty());

        let canonical_dir = runtime_store_dir
            .join("workers")
            .join(worker_ref.worker_id.to_string());
        let backend = WorkerRuntimeExecutionBackend::new(
            ProfileRuntimeWorkerFactory::new(root.path().join("profiles"))
                .with_runtime_store_dir(&runtime_store_dir),
        )
        .unwrap();

        let unavailable = backend.worker_session(WorkerSessionObservationRequest {
            worker_ref: worker_ref.clone(),
        });

        assert!(matches!(
            unavailable,
            runtime_api::WorkerSessionAvailability::Unavailable {
                reason: runtime_api::WorkerSessionUnavailableReason::RetentionMissing,
                ..
            }
        ));
        assert!(!canonical_dir.exists());
        assert!(!runtime_store_dir.exists());
        assert!(backend.workers.lock().unwrap().is_empty());
    }

    #[test]
    fn profile_factory_retained_read_validates_metadata_worker_identity() {
        let root = tempfile::tempdir().unwrap();
        let runtime_store_dir = root.path().join("runtime");
        let worker_ref = WorkerRef::new(WorkerId::now_v7());
        let aggregate_dir = runtime_store_dir
            .join("workers")
            .join(worker_ref.worker_id.to_string());
        fs::create_dir_all(&aggregate_dir).unwrap();
        fs::write(
            aggregate_dir.join("metadata.json"),
            serde_json::to_vec(&WorkerMetadata::new("different-worker", None)).unwrap(),
        )
        .unwrap();
        let files_before = persisted_files(&runtime_store_dir);
        let backend = WorkerRuntimeExecutionBackend::new(
            ProfileRuntimeWorkerFactory::new(root.path().join("profiles"))
                .with_runtime_store_dir(&runtime_store_dir),
        )
        .unwrap();

        let unavailable = backend.worker_session(WorkerSessionObservationRequest { worker_ref });

        assert!(matches!(
            unavailable,
            runtime_api::WorkerSessionAvailability::Unavailable {
                reason: runtime_api::WorkerSessionUnavailableReason::CorruptLog,
                ref message,
            } if message == "retained session log is corrupt"
        ));
        assert_eq!(persisted_files(&runtime_store_dir), files_before);
        assert!(backend.workers.lock().unwrap().is_empty());
    }

    #[derive(Debug)]
    struct RestoreInventoryClient {
        workdir_id: &'static str,
        requests: Mutex<Vec<worker::WorkspaceRequest>>,
        available: bool,
        open_status: u16,
    }

    impl WorkspaceClient for RestoreInventoryClient {
        fn workspace_id(&self) -> Option<&str> {
            Some("workspace-a")
        }
        fn kind(&self) -> &str {
            "restore-inventory-fixture"
        }
        fn is_available(&self) -> bool {
            self.available
        }
        fn execute(
            &self,
            request: worker::WorkspaceRequest,
        ) -> Result<worker::WorkspaceResponse, worker::WorkspaceClientError> {
            let inventory = request.path.contains("/workdir-attachments?");
            let open = request.path.ends_with("/workdir-session/open");
            if open {
                let body: workdir::workspace::WorkspaceWorkdirSessionOpenRequest =
                    serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
                assert_eq!(body.target_workdir, "checkout");
                assert_eq!(body.expected_connection_id, "fresh-connection");
            }
            self.requests.lock().unwrap().push(request);
            if self.available && inventory {
                return Ok(worker::WorkspaceResponse {
                    status: 200,
                    content_type: Some("application/json".into()),
                    body: serde_json::json!({
                        "workspace_id":"workspace-a", "items":[{
                            "alias":"checkout", "working_directory_id":self.workdir_id,
                            "connection_id":"fresh-connection", "capabilities":WorkdirSessionCapabilities::READ_ONLY,
                        }], "next_offset":null, "digest":"inventory",
                    }).to_string(),
                });
            }
            if self.available && open {
                let environment = workdir::WorkdirSessionEnvironment {
                    cwd: workdir::WorkdirPath::root(),
                    scope: Some(vec![workdir::WorkdirToolScopeRule {
                        target: workdir::WorkdirPath::root(),
                        permission: workdir::WorkdirToolScopePermission::Read,
                        recursive: true,
                        symlink_policy: manifest::SymlinkPolicy::Resolved,
                    }]),
                    capabilities: WorkdirSessionCapabilities::READ_ONLY,
                    restrictions: vec!["current provider read ceiling".into()],
                };
                return Ok(worker::WorkspaceResponse {
                    status: self.open_status,
                    content_type: Some("application/json".into()),
                    body: serde_json::to_string(&environment).unwrap(),
                });
            }
            Err(worker::WorkspaceClientError::Unavailable(
                "provider offline".into(),
            ))
        }
    }

    #[test]
    fn restored_router_uses_workspace_proxy_for_logical_only_attachment() {
        let client = Arc::new(RestoreInventoryClient {
            workdir_id: "remote-workdir",
            requests: Mutex::default(),
            available: true,
            open_status: 200,
        });
        let alias = WorkdirAttachmentAlias::new("checkout").unwrap();

        let router = restored_workdir_router(
            &BTreeMap::new(),
            &[LogicalWorkdirAttachment {
                alias: alias.clone(),
                working_directory_id: "remote-workdir".to_string(),
                capabilities: workdir::WorkdirSessionCapabilities::READ_ONLY,
            }],
            &BTreeMap::new(),
            &[],
            client,
            None,
        )
        .unwrap();

        let session = router.session(&alias).unwrap();
        assert_eq!(session.workdir().id().as_str(), "remote-workdir");
        assert_eq!(
            session.capabilities(),
            workdir::WorkdirSessionCapabilities::READ_ONLY
        );
    }

    #[tokio::test]
    async fn restored_standalone_logical_metadata_retains_lazy_local_provider() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("nested")).unwrap();
        std::fs::write(root.path().join("nested/file.txt"), "standalone cwd\n").unwrap();
        let opens = Arc::new(AtomicUsize::new(0));
        let opening = opens.clone();
        let provider_root = root.path().to_path_buf();
        let capabilities = WorkdirSessionCapabilities::READ_ONLY;
        let deferred = deferred_workdir::DeferredWorkdirSession::handle(
            "local-workdir",
            capabilities,
            move || {
                opening.fetch_add(1, Ordering::SeqCst);
                Ok(Arc::new(LocalWorkdirSession::materialized_bound(
                    Workdir::new("local-workdir"),
                    provider_root.clone(),
                    provider_root.clone(),
                    runtime_attachment_scope(&provider_root, capabilities)?,
                    capabilities,
                )))
            },
        );
        let alias = WorkdirAttachmentAlias::new("checkout").unwrap();
        let logical = [LogicalWorkdirAttachment {
            alias: alias.clone(),
            working_directory_id: "local-workdir".into(),
            capabilities,
        }];
        let sessions = BTreeMap::from([(alias.clone(), deferred)]);
        let mut claim = crate::catalog::WorkingDirectoryAttachmentClaim {
            provider: crate::catalog::WorkdirAttachmentProvider::Runtime,
            alias: alias.clone(),
            working_directory_id: "local-workdir".into(),
            relative_cwd: Some("nested".into()),
            capabilities,
        };
        let client = WorkerWorkspaceContext::no_workspace().client_handle();
        let router = restored_workdir_router(
            &BTreeMap::new(),
            &logical,
            &sessions,
            &[claim.clone()],
            client.clone(),
            None,
        )
        .unwrap();
        assert_eq!(opens.load(Ordering::SeqCst), 0, "restore must stay lazy");
        let session = router.session(&alias).unwrap();
        let read = session
            .read(workdir::ReadRequest {
                path: workdir::WorkdirPath::new("file.txt").unwrap(),
                offset: 0,
                limit: 10,
                max_bytes: 1024,
            })
            .await
            .unwrap();
        assert_eq!(read.bytes, b"standalone cwd\n");
        assert_eq!(session.capabilities(), capabilities);
        assert!(
            session
                .write(workdir::WriteRequest {
                    path: workdir::WorkdirPath::new("file.txt").unwrap(),
                    content: "must not write".into(),
                    expected_hash: None,
                })
                .await
                .is_err()
        );
        assert_eq!(opens.load(Ordering::SeqCst), 1);
        // Explicit Workspace ownership must not turn local even with a standalone client.
        claim.provider = crate::catalog::WorkdirAttachmentProvider::Workspace;
        let workspace_router = restored_workdir_router(
            &BTreeMap::new(),
            &logical,
            &sessions,
            &[claim],
            client,
            None,
        )
        .unwrap();
        assert!(
            workspace_router
                .session(&alias)
                .unwrap()
                .read(workdir::ReadRequest {
                    path: workdir::WorkdirPath::new("file.txt").unwrap(),
                    offset: 0,
                    limit: 10,
                    max_bytes: 1024,
                })
                .await
                .is_err()
        );
        assert_eq!(opens.load(Ordering::SeqCst), 1);
        router.close_all().await.unwrap();
    }

    #[tokio::test]
    async fn restored_workspace_attachment_uses_host_operations_instead_of_local_opener() {
        let client = Arc::new(RestoreInventoryClient {
            workdir_id: "saved-ssh-workdir",
            requests: Mutex::default(),
            available: true,
            open_status: 200,
        });
        let alias = WorkdirAttachmentAlias::new("checkout").unwrap();
        let deferred = deferred_workdir::DeferredWorkdirSession::handle(
            "saved-ssh-workdir",
            WorkdirSessionCapabilities::READ_ONLY,
            || panic!("Host-owned Repository access must not use the local opener"),
        );
        let router = restored_workdir_router(
            &BTreeMap::new(),
            &[LogicalWorkdirAttachment {
                alias: alias.clone(),
                working_directory_id: "saved-ssh-workdir".into(),
                capabilities: WorkdirSessionCapabilities::READ_ONLY,
            }],
            &BTreeMap::from([(alias.clone(), deferred)]),
            &[],
            client.clone(),
            None,
        )
        .unwrap();
        assert!(client.requests.lock().unwrap().is_empty());
        let session = router.session(&alias).unwrap();
        assert_eq!(session.attachment_connection_id(), None);
        assert_eq!(session.workdir().id().as_str(), "saved-ssh-workdir");
        assert_eq!(
            session.capabilities(),
            WorkdirSessionCapabilities::READ_ONLY
        );
        assert!(
            session
                .read(workdir::ReadRequest {
                    path: workdir::WorkdirPath::new("README.md").unwrap(),
                    offset: 0,
                    limit: 10,
                    max_bytes: 1024,
                })
                .await
                .is_err()
        );
        let requests = client.requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert!(session.environment().scope.is_some());
        assert_eq!(
            session.environment().restrictions,
            vec!["current provider read ceiling"]
        );
        assert_eq!(
            requests[1].path,
            "/api/w/workspace-a/workers/self/workdir-session/open"
        );
        assert_eq!(
            requests[2].path,
            "/api/w/workspace-a/workers/self/workdir-session/operations"
        );
        let operation: workdir::workspace::WorkspaceWorkdirSessionOperationRequest =
            serde_json::from_str(requests[2].body.as_deref().unwrap()).unwrap();
        assert_eq!(operation.expected_connection_id, "fresh-connection");
    }

    #[tokio::test]
    async fn restore_retains_identity_but_unavailable_source_is_refused_at_first_use() {
        let client = Arc::new(RestoreInventoryClient {
            workdir_id: "saved-workdir",
            requests: Mutex::default(),
            available: false,
            open_status: 200,
        });
        let alias = WorkdirAttachmentAlias::new("checkout").unwrap();
        let deferred = deferred_workdir::DeferredWorkdirSession::handle(
            "saved-workdir",
            WorkdirSessionCapabilities::READ_ONLY,
            || panic!("unverified logical attachment must not fall back to local materialization"),
        );
        let result = restored_workdir_router(
            &BTreeMap::new(),
            &[LogicalWorkdirAttachment {
                alias: alias.clone(),
                working_directory_id: "saved-workdir".into(),
                capabilities: WorkdirSessionCapabilities::READ_ONLY,
            }],
            &BTreeMap::from([(alias, deferred)]),
            &[],
            client.clone(),
            None,
        );
        let session = result.unwrap().resolve(None).unwrap().session;
        assert!(client.requests.lock().unwrap().is_empty());
        assert!(
            session
                .read(workdir::ReadRequest {
                    path: workdir::WorkdirPath::new("README.md").unwrap(),
                    offset: 0,
                    limit: 10,
                    max_bytes: 1024,
                })
                .await
                .is_err()
        );
        assert_eq!(client.requests.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn restored_source_rechecks_current_provider_policy_and_connection_at_first_use() {
        for status in [403, 409] {
            let client = Arc::new(RestoreInventoryClient {
                workdir_id: "saved-workdir",
                requests: Mutex::default(),
                available: true,
                open_status: status,
            });
            let alias = WorkdirAttachmentAlias::new("checkout").unwrap();
            let deferred = deferred_workdir::DeferredWorkdirSession::handle(
                "saved-workdir",
                WorkdirSessionCapabilities::READ_ONLY,
                || panic!("denied current source cannot fall back to saved local authority"),
            );
            let result = restored_workdir_router(
                &BTreeMap::new(),
                &[LogicalWorkdirAttachment {
                    alias: alias.clone(),
                    working_directory_id: "saved-workdir".into(),
                    capabilities: WorkdirSessionCapabilities::READ_ONLY,
                }],
                &BTreeMap::from([(alias, deferred)]),
                &[],
                client.clone(),
                None,
            );
            let session = result.unwrap().resolve(None).unwrap().session;
            assert!(client.requests.lock().unwrap().is_empty());
            let error = session
                .read(workdir::ReadRequest {
                    path: workdir::WorkdirPath::new("README.md").unwrap(),
                    offset: 0,
                    limit: 10,
                    max_bytes: 1024,
                })
                .await
                .unwrap_err();
            assert!(matches!(
                (status, error.classification_source()),
                (403, workdir::WorkdirError::Denied(_)) | (409, workdir::WorkdirError::Conflict(_))
            ));
            let requests = client.requests.lock().unwrap();
            assert_eq!(requests.len(), 2);
            assert!(requests[1].path.ends_with("/workdir-session/open"));
        }
    }

    #[test]
    fn runtime_attachment_scope_matches_session_capabilities() {
        let root = tempfile::tempdir().unwrap();
        let writable = runtime_attachment_scope(root.path(), WorkdirSessionCapabilities::ALL)
            .unwrap()
            .snapshot();
        assert_eq!(
            writable.permission_at(root.path()),
            Some(manifest::Permission::Write)
        );

        let read_only =
            runtime_attachment_scope(root.path(), WorkdirSessionCapabilities::READ_ONLY)
                .unwrap()
                .snapshot();
        assert_eq!(
            read_only.permission_at(root.path()),
            Some(manifest::Permission::Read)
        );
    }

    #[tokio::test]
    async fn restored_router_preserves_read_only_capabilities_for_local_attachment() {
        let runtime_base = tempfile::tempdir().unwrap();
        let repo = create_clean_repo();
        let materializer = RuntimeGitMaterializer::new(runtime_base.path());
        let worker_ref = WorkerRef::new(crate::identity::WorkerId::now_v7());
        let binding = materializer
            .materialize(&worker_ref, &working_directory_request(repo.path()))
            .unwrap();
        let alias = WorkdirAttachmentAlias::new("docs").unwrap();
        let workdir_id = binding.working_directory.id.clone();
        let attachments = BTreeMap::from([(alias.clone(), binding)]);
        let logical = [LogicalWorkdirAttachment {
            alias: alias.clone(),
            working_directory_id: workdir_id,
            capabilities: WorkdirSessionCapabilities::READ_ONLY,
        }];
        // Direct local-router capability test: no Workspace Host transport is
        // installed. Use an explicit standalone binding, not an unavailable
        // Workspace-bound client pretending to authorize operations.
        let client = WorkerWorkspaceContext::no_workspace().client_handle();

        let router =
            restored_workdir_router(&attachments, &logical, &BTreeMap::new(), &[], client, None)
                .unwrap();

        let session = router.session(&alias).unwrap();
        assert_eq!(
            session.capabilities(),
            WorkdirSessionCapabilities::READ_ONLY
        );
        let read = session
            .read(workdir::ReadRequest {
                path: workdir::WorkdirPath::new("README.md").unwrap(),
                offset: 0,
                limit: 10,
                max_bytes: 1024,
            })
            .await
            .unwrap();
        assert_eq!(read.bytes, b"clean\n");
        session
            .authorize_scope_path(workdir::WorkdirScopeAuthorizationRequest {
                rules: vec![workdir::WorkdirToolScopeRule {
                    target: workdir::WorkdirPath::root(),
                    permission: workdir::WorkdirToolScopePermission::Read,
                    recursive: true,
                    symlink_policy: manifest::SymlinkPolicy::Resolved,
                }],
                path: workdir::WorkdirPath::new("README.md").unwrap(),
                permission: workdir::WorkdirToolScopePermission::Read,
            })
            .await
            .unwrap();
    }

    #[cfg(not(feature = "http-server"))]
    #[tokio::test]
    async fn workspace_api_without_http_rejects_spawn_and_restore_before_resource_creation() {
        let root = tempfile::tempdir().unwrap();
        let profile_dir = root.path().join("profiles");
        let store_dir = root.path().join("runtime");
        for runtime_id in [None, Some("runtime-a")] {
            let mut factory =
                ProfileRuntimeWorkerFactory::new(&profile_dir).with_runtime_store_dir(&store_dir);
            if let Some(runtime_id) = runtime_id {
                factory = factory.with_runtime_id(runtime_id);
            }
            let worker_ref = WorkerRef::new(WorkerId::now_v7());
            let mut restore = direct_restore_request(worker_ref.clone());
            restore.request.worker_id = worker_ref.worker_id;
            restore.request.workspace_api = Some(WorkspaceApiRef {
                workspace_id: "workspace-a".to_string(),
                base_url: "https://workspace.invalid".to_string(),
            });
            let spawn = WorkerExecutionSpawnRequest {
                worker_ref,
                request: restore.request.clone(),
                workspace_scope: None,
                context: restore.context.clone(),
                workdir_attachments: BTreeMap::new(),
                config_bundle: None,
            };

            let error = factory
                .spawn_controller(spawn)
                .await
                .err()
                .expect("HTTP is unavailable");
            assert!(
                error.to_string().contains("HTTP transport is unavailable"),
                "{error}"
            );
            let error = factory.preflight_restore(&restore).await.unwrap_err();
            assert!(
                error.to_string().contains("HTTP transport is unavailable"),
                "{error}"
            );
            let failure = factory.recover_restore_source(&restore).await.unwrap_err();
            assert_eq!(failure.stage, RuntimeRestoreStage::Preflight);
            assert_eq!(failure.resources, RuntimeRestoreResources::None);
            assert!(!failure.needs_cleanup());
            assert!(!failure.durable_effects_possible);
            assert!(
                failure
                    .to_string()
                    .contains("HTTP transport is unavailable")
            );
            let failure = factory
                .prepare_restore(restore)
                .await
                .err()
                .expect("HTTP is unavailable");
            assert_eq!(failure.stage, RuntimeRestoreStage::Preflight);
            assert_eq!(failure.resources, RuntimeRestoreResources::None);
            assert!(!failure.needs_cleanup());
            assert!(!failure.durable_effects_possible);
            assert!(
                failure
                    .to_string()
                    .contains("HTTP transport is unavailable")
            );
        }
        assert!(!profile_dir.exists());
        assert!(!store_dir.exists());
    }

    #[cfg(not(feature = "http-server"))]
    #[tokio::test]
    async fn workspace_config_without_http_returns_unsupported_instead_of_cached_success() {
        let root = tempfile::tempdir().unwrap();
        let factory = ProfileRuntimeWorkerFactory::new(root.path());
        let bundle = test_bundle();
        let bundle_ref = ConfigBundleRef {
            id: bundle.metadata.id,
            digest: bundle.metadata.digest,
        };
        let result = factory
            .fetch_workspace_config(WorkspaceConfigFetchRequest {
                workspace_api: WorkspaceApiRef {
                    workspace_id: "workspace-a".to_string(),
                    base_url: "https://workspace.invalid".to_string(),
                },
                profile: ProfileSelector::Builtin("builtin:companion".to_string()),
                expected: bundle_ref.clone(),
                cached: Some(bundle_ref),
            })
            .await;
        let error = result.unwrap_err();
        assert!(error.contains("unsupported"), "{error}");
        assert!(error.contains("http-server"), "{error}");
    }

    #[cfg(feature = "http-server")]
    #[test]
    fn profile_factory_routes_workspace_requests_by_workspace_id() {
        let profiles = tempfile::tempdir().unwrap();
        let identity = RuntimeIdentityMaterial::generate("runtime-a").unwrap();
        let factory = ProfileRuntimeWorkerFactory::new(profiles.path())
            .with_workspace_request_client(
                RuntimeWorkspaceRequestClient::new(
                    "workspace-a",
                    "https://workspace-a.example.test",
                    "runtime-a",
                )
                .with_runtime_request_source(&identity, "server-a"),
            )
            .with_workspace_request_client(
                RuntimeWorkspaceRequestClient::new(
                    "workspace-b",
                    "https://workspace-b.example.test",
                    "runtime-a",
                )
                .with_runtime_request_source(&identity, "server-b"),
            );

        assert_eq!(
            factory
                .workspace_request_clients
                .get("workspace-a")
                .and_then(RuntimeWorkspaceRequestClient::audience),
            Some("server-a")
        );
        assert_eq!(
            factory
                .workspace_request_clients
                .get("workspace-b")
                .and_then(RuntimeWorkspaceRequestClient::audience),
            Some("server-b")
        );
    }

    #[cfg(feature = "http-server")]
    #[tokio::test]
    async fn workspace_config_refresh_uses_workspace_scoped_request_client() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut chunk = [0_u8; 1024];
            loop {
                let read = stream.read(&mut chunk).await.unwrap();
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&chunk[..read]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            stream
                .write_all(b"HTTP/1.1 304 Not Modified\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
            String::from_utf8(request).unwrap()
        });
        let identity = RuntimeIdentityMaterial::generate("runtime-a").unwrap();
        let base_url = format!("http://{address}");
        let client =
            RuntimeWorkspaceRequestClient::new("workspace-b", base_url.clone(), "runtime-a")
                .with_runtime_request_source(&identity, "server-b");
        let bundle = test_bundle();
        let bundle_ref = ConfigBundleRef {
            id: bundle.metadata.id.clone(),
            digest: bundle.metadata.digest.clone(),
        };
        let request = WorkspaceConfigFetchRequest {
            workspace_api: WorkspaceApiRef {
                workspace_id: "workspace-b".to_string(),
                base_url,
            },
            profile: crate::catalog::ProfileSelector::Named("coder".to_string()),
            expected: bundle_ref.clone(),
            cached: Some(bundle_ref),
        };

        let result = fetch_workspace_config_http(&request, &client)
            .await
            .unwrap();
        assert!(matches!(result, WorkspaceConfigFetchResult::NotModified));
        let raw_request = server.await.unwrap();
        let proof = raw_request
            .lines()
            .find_map(|line| {
                line.split_once(':').and_then(|(name, value)| {
                    name.eq_ignore_ascii_case(crate::auth::RUNTIME_REQUEST_SOURCE_PROOF_HEADER)
                        .then(|| value.trim().to_string())
                })
            })
            .unwrap();
        let claims = crate::auth::decode_runtime_request_source_claims(&proof).unwrap();
        assert_eq!(claims.aud, "server-b");
        assert_eq!(claims.workspace_id, "workspace-b");
        assert_eq!(claims.worker_id, None);
        assert_eq!(claims.method, "GET");
        assert_eq!(
            claims.path,
            "/api/w/workspace-b/runtime-config?profile=coder"
        );
    }

    #[tokio::test]
    async fn controller_feature_failure_is_retained_after_real_scope_join_without_cleanup_success()
    {
        let scope = RuntimeExecutionTaskScope::new(tokio::spawn(async {}));
        scope.push(
            "protocol bridge",
            tokio::spawn(std::future::pending()),
            true,
        );
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let failure = worker::hook::HookError::new(
            worker::hook::HookErrorCategory::Timeout,
            "Feature cleanup timed out",
        );
        sender
            .send(worker::controller::ControllerShutdownReport {
                feature_failures: vec![failure.clone()],
            })
            .unwrap();
        let shutdown = Arc::new(tokio::sync::Mutex::new(Some(receiver)));
        let worker_ref = WorkerRef::new(WorkerId::now_v7());
        let operation_id = crate::execution::WorkerLifecycleOperationId::new();
        for _ in 0..2 {
            assert!(
                scope
                    .confirm_shutdown_and_join(&shutdown)
                    .await
                    .unwrap_err()
                    .contains("Feature shutdown failures")
            );
            assert!(scope.tasks.lock().unwrap().is_empty());
            let termination = scope.termination(&worker_ref, operation_id).unwrap();
            assert!(!termination.confirms_scope_shutdown(&worker_ref, operation_id));
            assert_eq!(termination.feature_failures[0].category, failure.category);
            assert_eq!(
                termination.feature_failures[0].diagnostic,
                failure.diagnostic
            );
        }
    }

    // Isolate Runtime's report/join ordering with a gated task and its actual
    // completion channel. This does not attest a real Controller's Feature cleanup;
    // the connected removal suite supplies that integration boundary.
    async fn report_during_scope_join(
        feature_failures: Option<Vec<worker::hook::HookError>>,
    ) -> (RuntimeExecutionTaskScope, Result<(), String>) {
        let (report_tx, report_rx) = tokio::sync::oneshot::channel();
        let (release, waiting) = tokio::sync::oneshot::channel();
        let scope = RuntimeExecutionTaskScope::new(tokio::spawn(async move {
            waiting.await.unwrap();
            if let Some(feature_failures) = feature_failures {
                report_tx
                    .send(worker::controller::ControllerShutdownReport { feature_failures })
                    .unwrap();
            }
        }));
        let owned = scope.tasks.lock().unwrap()[0].clone();
        let shutdown = Arc::new(tokio::sync::Mutex::new(Some(report_rx)));
        let stopping_scope = scope.clone();
        let stopping_receiver = shutdown.clone();
        let stopping = tokio::spawn(async move {
            stopping_scope
                .confirm_shutdown_and_join(&stopping_receiver)
                .await
        });
        while shutdown.try_lock().is_ok() {
            tokio::task::yield_now().await;
        }
        // Advance precisely past the first report wait, not the separate join
        // deadline. The task is still genuinely owned and cannot finish yet.
        tokio::time::advance(Duration::from_secs(5)).await;
        while owned.completion.try_lock().is_ok() {
            tokio::task::yield_now().await;
        }
        assert!(!stopping.is_finished());
        assert!(scope.shutdown_report.lock().unwrap().is_none());
        release.send(()).unwrap();
        (scope, stopping.await.unwrap())
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_report_arriving_during_join_is_consumed_before_stop_classification() {
        let (scope, result) = report_during_scope_join(Some(Vec::new())).await;
        result.unwrap();
        assert!(scope.tasks.lock().unwrap().is_empty());
        let worker_ref = WorkerRef::new(WorkerId::now_v7());
        let operation_id = crate::execution::WorkerLifecycleOperationId::new();
        assert!(
            scope
                .termination(&worker_ref, operation_id)
                .unwrap()
                .confirms_scope_shutdown(&worker_ref, operation_id)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_report_arriving_during_join_preserves_feature_failure() {
        let failure = worker::hook::HookError::new(
            worker::hook::HookErrorCategory::Timeout,
            "Feature cleanup did not complete",
        );
        let (scope, result) = report_during_scope_join(Some(vec![failure.clone()])).await;
        assert!(result.unwrap_err().contains("Feature shutdown failures"));
        let worker_ref = WorkerRef::new(WorkerId::now_v7());
        let operation_id = crate::execution::WorkerLifecycleOperationId::new();
        let termination = scope.termination(&worker_ref, operation_id).unwrap();
        assert!(!termination.confirms_scope_shutdown(&worker_ref, operation_id));
        assert_eq!(termination.feature_failures[0].category, failure.category);
        assert_eq!(
            termination.feature_failures[0].diagnostic,
            failure.diagnostic
        );
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_channel_closing_during_join_retains_unproven_completion() {
        let (scope, result) = report_during_scope_join(None).await;
        assert!(result.unwrap_err().contains("completion channel closed"));
        assert_eq!(scope.tasks.lock().unwrap().len(), 1);
        assert!(
            scope
                .termination(
                    &WorkerRef::new(WorkerId::now_v7()),
                    crate::execution::WorkerLifecycleOperationId::new(),
                )
                .is_none()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn joined_scope_with_unreceived_report_stays_unconfirmed_until_same_receiver_delivers() {
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let scope = RuntimeExecutionTaskScope::new(tokio::spawn(async {}));
        let shutdown = Arc::new(tokio::sync::Mutex::new(Some(receiver)));
        let error = scope
            .confirm_shutdown_and_join(&shutdown)
            .await
            .unwrap_err();
        assert!(error.contains("shutdown confirmation timed out"), "{error}");
        assert!(scope.tasks.lock().unwrap().is_empty());
        let worker_ref = WorkerRef::new(WorkerId::now_v7());
        let operation_id = crate::execution::WorkerLifecycleOperationId::new();
        assert!(scope.termination(&worker_ref, operation_id).is_none());
        assert!(shutdown.lock().await.is_some());
        sender
            .send(worker::controller::ControllerShutdownReport {
                feature_failures: Vec::new(),
            })
            .unwrap();
        scope.confirm_shutdown_and_join(&shutdown).await.unwrap();
        assert!(
            scope
                .termination(&worker_ref, operation_id)
                .unwrap()
                .confirms_scope_shutdown(&worker_ref, operation_id)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn received_shutdown_report_does_not_release_unjoined_execution_task() {
        let (release, waiting) = tokio::sync::oneshot::channel();
        let scope = RuntimeExecutionTaskScope::new(tokio::spawn(async move {
            waiting.await.unwrap();
        }));
        let owned = scope.tasks.lock().unwrap()[0].clone();
        let (sender, receiver) = tokio::sync::oneshot::channel();
        sender
            .send(worker::controller::ControllerShutdownReport {
                feature_failures: Vec::new(),
            })
            .unwrap();
        let shutdown = Arc::new(tokio::sync::Mutex::new(Some(receiver)));
        let error = scope
            .confirm_shutdown_and_join(&shutdown)
            .await
            .unwrap_err();
        assert!(error.contains("controller task did not stop"), "{error}");
        assert!(Arc::ptr_eq(&scope.tasks.lock().unwrap()[0], &owned));
        let worker_ref = WorkerRef::new(WorkerId::now_v7());
        let operation_id = crate::execution::WorkerLifecycleOperationId::new();
        assert!(scope.termination(&worker_ref, operation_id).is_none());
        release.send(()).unwrap();
        scope.confirm_shutdown_and_join(&shutdown).await.unwrap();
        assert!(
            scope
                .termination(&worker_ref, operation_id)
                .unwrap()
                .confirms_scope_shutdown(&worker_ref, operation_id)
        );
    }

    #[tokio::test]
    async fn joined_tasks_without_controller_report_do_not_issue_termination() {
        let scope = RuntimeExecutionTaskScope::new(tokio::spawn(async {}));
        scope.join().await.unwrap();
        let shutdown = Arc::new(tokio::sync::Mutex::new(None));
        assert!(scope.confirm_shutdown_and_join(&shutdown).await.is_err());
        assert!(
            scope
                .termination(
                    &WorkerRef::new(WorkerId::now_v7()),
                    crate::execution::WorkerLifecycleOperationId::new()
                )
                .is_none()
        );
    }

    #[tokio::test]
    async fn execution_scope_drains_remaining_tasks_and_retains_abnormal_completion() {
        let failed = tokio::spawn(async { panic!("injected controller failure") });
        let scope = RuntimeExecutionTaskScope::new(failed);
        scope.push(
            "protocol bridge",
            tokio::spawn(std::future::pending()),
            true,
        );

        let error = scope.join().await.unwrap_err();
        assert!(error.contains("controller task failed"));
        let retained = scope.tasks.lock().unwrap().clone();
        assert_eq!(retained.len(), 1, "only the failed completion must remain");
        assert_eq!(retained[0].name, "controller");
        assert!(retained[0].completion.lock().await.failure.is_some());
        for _ in 0..3 {
            assert_eq!(scope.join().await.unwrap_err(), error);
        }
    }

    #[tokio::test]
    async fn execution_scope_retains_closed_shutdown_completion_after_other_tasks_drain() {
        let scope = RuntimeExecutionTaskScope::new(tokio::spawn(async {}));
        scope.push(
            "protocol bridge",
            tokio::spawn(std::future::pending()),
            true,
        );
        let (sender, receiver) = tokio::sync::oneshot::channel();
        drop(sender);
        let shutdown = Arc::new(tokio::sync::Mutex::new(Some(receiver)));
        for _ in 0..3 {
            let error = scope
                .confirm_shutdown_and_join(&shutdown)
                .await
                .unwrap_err();
            assert!(error.contains("completion channel closed"), "{error}");
            assert_eq!(scope.tasks.lock().unwrap().len(), 1);
        }
        assert!(shutdown.lock().await.is_none());
    }

    #[tokio::test]
    async fn cancelled_execution_scope_join_keeps_actual_task_owned_for_retry() {
        let release = Arc::new(tokio::sync::Notify::new());
        let task_release = Arc::clone(&release);
        let scope = RuntimeExecutionTaskScope::new(tokio::spawn(async move {
            task_release.notified().await;
        }));
        let owned = scope.tasks.lock().unwrap()[0].clone();
        let joining_scope = scope.clone();
        let joining = tokio::spawn(async move { joining_scope.join().await });
        tokio::time::timeout(Duration::from_secs(5), async {
            while owned.completion.try_lock().is_ok() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        joining.abort();
        assert!(joining.await.unwrap_err().is_cancelled());
        assert!(Arc::ptr_eq(&scope.tasks.lock().unwrap()[0], &owned));
        assert!(owned.completion.lock().await.task.is_some());
        release.notify_one();
        scope.join().await.unwrap();
        assert!(scope.tasks.lock().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn execution_scope_timeout_retains_exact_task_until_completion_is_proven() {
        let release = Arc::new(tokio::sync::Notify::new());
        let task_release = Arc::clone(&release);
        let scope = RuntimeExecutionTaskScope::new(tokio::spawn(async move {
            task_release.notified().await;
        }));
        let owned = scope.tasks.lock().unwrap()[0].clone();
        let error = scope.join().await.unwrap_err();
        assert!(
            error.contains("task did not stop before timeout"),
            "{error}"
        );
        assert!(Arc::ptr_eq(&scope.tasks.lock().unwrap()[0], &owned));
        assert!(owned.completion.lock().await.task.is_some());
        release.notify_one();
        scope.join().await.unwrap();
        assert!(scope.tasks.lock().unwrap().is_empty());
    }

    fn adapter_command(
        backend: &WorkerRuntimeExecutionBackend<MockFactory>,
        worker_ref: &WorkerRef,
    ) -> WorkerCommandEnvelope {
        let workers = backend.workers.lock().unwrap();
        // Command IDs belong to the Controller ledger, not the Runtime state
        // projection: rejected acknowledgements do not update that projection.
        let state = workers
            .get(worker_ref)
            .expect("worker execution")
            .handle
            .shared_state
            .snapshot();
        WorkerCommandEnvelope::new(state.last_command_id.saturating_add(1))
    }

    #[test]
    fn protocol_bridge_orders_state_sequences_not_command_ids_and_preserves_ack_evidence() {
        let running = protocol::WorkerStateSnapshot {
            state_sequence: 2,
            state: protocol::WorkerState::Busy(protocol::WorkerBusyState::Run(
                protocol::WorkerRunState::Running,
            )),
            last_command_id: 2,
            last_finished_submission_request_id: Some("request-old".to_string()),
            ..protocol::WorkerStateSnapshot::initial()
        };
        let current = Arc::new(RwLock::new(running.clone()));
        let mut stale = Event::WorkerState {
            snapshot: protocol::WorkerStateSnapshot::initial(),
        };
        assert!(!apply_protocol_worker_state(&current, &mut stale).unwrap());
        assert_eq!(*current.read().unwrap(), running);
        let mut duplicate = Event::WorkerState {
            snapshot: running.clone(),
        };
        assert!(!apply_protocol_worker_state(&current, &mut duplicate).unwrap());
        let mut conflict = Event::WorkerState {
            snapshot: protocol::WorkerStateSnapshot {
                state: protocol::WorkerState::Idle,
                ..running.clone()
            },
        };
        assert!(apply_protocol_worker_state(&current, &mut conflict).is_err());
        assert_eq!(*current.read().unwrap(), running);

        // Finishing an ordinary Run does not require a new lifecycle command.
        let idle = protocol::WorkerStateSnapshot {
            state_sequence: 3,
            state: protocol::WorkerState::Idle,
            last_finished_submission_request_id: Some("request-new".into()),
            ..running.clone()
        };
        let mut finished = Event::WorkerState {
            snapshot: idle.clone(),
        };
        assert!(apply_protocol_worker_state(&current, &mut finished).unwrap());
        assert_eq!(*current.read().unwrap(), idle);
        let mut late_running = Event::WorkerState {
            snapshot: running.clone(),
        };
        assert!(!apply_protocol_worker_state(&current, &mut late_running).unwrap());
        assert_eq!(*current.read().unwrap(), idle);

        let mut acknowledgement = Event::CommandAcknowledged {
            acknowledgement: protocol::WorkerCommandAcknowledgement {
                command_id: 2,
                command: protocol::WorkerCommandKind::Pause,
                disposition: protocol::WorkerCommandDisposition::Accepted,
                state: running.clone(),
            },
        };
        assert!(apply_protocol_worker_state(&current, &mut acknowledgement).unwrap());
        assert_eq!(*current.read().unwrap(), idle);
        assert!(
            matches!(acknowledgement, Event::CommandAcknowledged { acknowledgement } if acknowledgement.state == running)
        );
    }

    fn bridge_snapshot(state: protocol::WorkerStateSnapshot) -> Event {
        Event::Snapshot {
            state,
            session: protocol::SessionSnapshot {
                pending_submissions: Default::default(),
                entries: vec![protocol::SessionSnapshotEntry {
                    entry_id: "durable-entry".into(),
                    timestamp: 1,
                    provenance: protocol::SessionEntryProvenance::HumanInput,
                    derived_from: vec![],
                    use_policy: None,
                    data: protocol::SessionSnapshotEntryData::UserInput { segments: vec![] },
                }],
            },
            greeting: protocol::Greeting {
                worker_name: "bridge".into(),
                cwd: String::new(),
                provider: String::new(),
                model: String::new(),
                scope_summary: String::new(),
                tools: vec![],
                context_window: 0,
                context_tokens: 0,
                reasoning: None,
                context_usage: None,
            },
            in_flight: Default::default(),
            internal_workers: vec![],
            sub_worker_restore_diagnostics: Vec::new(),
        }
    }

    #[test]
    fn protocol_bridge_keeps_full_snapshot_history_without_rolling_back_live_state() {
        let latest = protocol::WorkerStateSnapshot {
            state_sequence: 4,
            last_finished_submission_request_id: Some("request-finished".into()),
            ..protocol::WorkerStateSnapshot::initial()
        };
        let current = Arc::new(RwLock::new(latest.clone()));
        for state in [protocol::WorkerStateSnapshot::initial(), latest.clone()] {
            let mut event = bridge_snapshot(state);
            assert!(apply_protocol_worker_state(&current, &mut event).unwrap());
            assert_eq!(*current.read().unwrap(), latest);
            let Event::Snapshot {
                state,
                session,
                greeting,
                ..
            } = event
            else {
                panic!("snapshot")
            };
            assert_eq!(state, latest);
            assert_eq!(session.entries[0].entry_id, "durable-entry");
            assert_eq!(greeting.worker_name, "bridge");
        }
        let mut conflict = bridge_snapshot(protocol::WorkerStateSnapshot {
            last_finished_submission_request_id: None,
            ..latest.clone()
        });
        assert!(apply_protocol_worker_state(&current, &mut conflict).is_err());
        assert_eq!(*current.read().unwrap(), latest);
    }

    #[cfg(feature = "ws-server")]
    fn bridge_test_streams(
        capacity: usize,
        state: protocol::WorkerStateSnapshot,
    ) -> (
        WorkerProtocolSessionStreams,
        broadcast::Sender<Event>,
        broadcast::Sender<session_store::LogEntry>,
    ) {
        let (events, receiver) = broadcast::channel(capacity);
        let (logs, log_receiver) = broadcast::channel(capacity);
        (
            WorkerProtocolSessionStreams {
                snapshot_event: bridge_snapshot(state),
                alert_snapshot: vec![],
                events: receiver,
                log_entries: log_receiver,
            },
            events,
            logs,
        )
    }

    #[cfg(feature = "ws-server")]
    #[tokio::test]
    async fn protocol_bridge_recovers_lost_last_state_without_a_future_state_event() {
        let initial = protocol::WorkerStateSnapshot::initial();
        let latest = protocol::WorkerStateSnapshot {
            state_sequence: 7,
            last_finished_submission_request_id: Some("last-run".into()),
            ..initial.clone()
        };
        let (streams, events, _logs) = bridge_test_streams(1, initial.clone());
        events
            .send(Event::WorkerState {
                snapshot: latest.clone(),
            })
            .unwrap();
        events.send(Event::ContextUsage { usage: None }).unwrap();
        events.send(Event::Shutdown).unwrap();
        let (mut replacement, replacement_events, _replacement_logs) =
            bridge_test_streams(4, latest.clone());
        replacement.alert_snapshot.push(protocol::Alert {
            id: Some("retained-alert".into()),
            position: None,
            level: protocol::AlertLevel::Warn,
            source: protocol::AlertSource::Worker,
            message: "recovered".into(),
            timestamp_ms: 1,
        });
        // An overlapping queued event must not undo the resnapshot.
        replacement_events
            .send(Event::WorkerState {
                snapshot: initial.clone(),
            })
            .unwrap();
        replacement_events.send(Event::Shutdown).unwrap();
        let mut replacement = Some(replacement);
        let mut replacement_sender = Some(replacement_events);
        let current = Arc::new(RwLock::new(initial));
        let mut published = vec![];
        let mut invalidations = vec![];
        let mut subscriptions = 0;
        tokio::time::timeout(
            Duration::from_secs(5),
            run_protocol_bridge(
                streams,
                current.clone(),
                Ok,
                || {
                    subscriptions += 1;
                    replacement.take().expect("only one recovery")
                },
                |event| {
                    if matches!(event, Event::Shutdown) {
                        replacement_sender.take();
                    }
                    published.push(event);
                    Ok(())
                },
                |reason| {
                    invalidations.push(reason.to_string());
                    Ok(())
                },
            ),
        )
        .await
        .unwrap();
        assert_eq!(subscriptions, 1);
        assert_eq!(*current.read().unwrap(), latest);
        assert!(
            matches!(&published[0], Event::Snapshot { state, session, .. } if *state == latest && session.entries[0].entry_id == "durable-entry")
        );
        assert!(
            matches!(&published[1], Event::Alert(alert) if alert.id.as_deref() == Some("retained-alert"))
        );
        assert!(
            !published
                .iter()
                .any(|event| matches!(event, Event::WorkerState { .. }))
        );
        assert_eq!(invalidations.len(), 1);
        assert!(invalidations[0].contains("event stream closed"));
    }

    #[cfg(feature = "ws-server")]
    #[tokio::test]
    async fn protocol_bridge_invalidates_lost_durable_log_facts_instead_of_continuing() {
        let initial = protocol::WorkerStateSnapshot::initial();
        let (streams, _events, logs) = bridge_test_streams(1, initial.clone());
        for ts in 0..3 {
            logs.send(session_store::LogEntry::RunCancelled { ts, entry_id: None })
                .unwrap();
        }
        let mut invalidations = vec![];
        tokio::time::timeout(
            Duration::from_secs(5),
            run_protocol_bridge(
                streams,
                Arc::new(RwLock::new(initial)),
                Ok,
                || panic!("log loss cannot be repaired by a current segment snapshot"),
                |_| panic!("must not publish a partial log after loss"),
                |reason| {
                    invalidations.push(reason.to_string());
                    Ok(())
                },
            ),
        )
        .await
        .unwrap();
        assert_eq!(invalidations.len(), 1);
        assert!(invalidations[0].contains("log stream lagged"));
    }

    #[cfg(feature = "ws-server")]
    #[tokio::test]
    async fn protocol_bridge_event_resnapshot_cannot_hide_concurrent_log_loss() {
        let initial = protocol::WorkerStateSnapshot::initial();
        let (streams, events, logs) = bridge_test_streams(1, initial.clone());
        for _ in 0..3 {
            events.send(Event::Shutdown).unwrap();
        }
        let (replacement, _replacement_events, _replacement_logs) =
            bridge_test_streams(1, initial.clone());
        let mut replacement = Some(replacement);
        let mut invalidations = vec![];
        tokio::time::timeout(
            Duration::from_secs(5),
            run_protocol_bridge(
                streams,
                Arc::new(RwLock::new(initial)),
                Ok,
                || {
                    // Force the event-lag branch to win, then lose durable history
                    // before the paired receivers are replaced.
                    for ts in 0..3 {
                        logs.send(session_store::LogEntry::RunCancelled { ts, entry_id: None })
                            .unwrap();
                    }
                    replacement.take().unwrap()
                },
                |_| panic!("must invalidate rather than hide old log loss with a fresh snapshot"),
                |reason| {
                    invalidations.push(reason.to_string());
                    Ok(())
                },
            ),
        )
        .await
        .unwrap();
        assert_eq!(invalidations.len(), 1);
        assert!(invalidations[0].contains("log stream lagged"));
    }

    #[cfg(feature = "ws-server")]
    #[tokio::test]
    async fn protocol_bridge_invalidates_both_closed_streams_without_retry() {
        for close_events in [true, false] {
            let initial = protocol::WorkerStateSnapshot::initial();
            let (streams, events, logs) = bridge_test_streams(1, initial.clone());
            let mut events = Some(events);
            let mut logs = Some(logs);
            if close_events {
                events.take();
            } else {
                logs.take();
            }
            let mut invalidations = vec![];
            tokio::time::timeout(
                Duration::from_secs(5),
                run_protocol_bridge(
                    streams,
                    Arc::new(RwLock::new(initial)),
                    Ok,
                    || panic!("closed streams do not cause a retry loop"),
                    |_| panic!("closed streams contain no publishable event"),
                    |reason| {
                        invalidations.push(reason.to_string());
                        Ok(())
                    },
                ),
            )
            .await
            .unwrap();
            assert_eq!(invalidations.len(), 1);
            assert!(invalidations[0].contains(if close_events {
                "event stream closed"
            } else {
                "log stream closed"
            }));
        }
    }

    #[cfg(feature = "ws-server")]
    #[tokio::test]
    async fn protocol_bridge_invalidates_publication_failure_after_local_state_merge() {
        let initial = protocol::WorkerStateSnapshot::initial();
        let latest = protocol::WorkerStateSnapshot {
            state_sequence: 1,
            ..initial.clone()
        };
        let (streams, events, _logs) = bridge_test_streams(4, initial.clone());
        events
            .send(Event::WorkerState {
                snapshot: latest.clone(),
            })
            .unwrap();
        events.send(Event::Shutdown).unwrap();
        let (replacement, _replacement_events, _replacement_logs) =
            bridge_test_streams(4, latest.clone());
        let mut replacement = Some(replacement);
        let current = Arc::new(RwLock::new(initial));
        let mut invalidations = vec![];
        let mut publications = 0;
        let mut recoveries = 0;
        tokio::time::timeout(
            Duration::from_secs(5),
            run_protocol_bridge(
                streams,
                current.clone(),
                Ok,
                || {
                    recoveries += 1;
                    replacement.take().expect("only one recovery")
                },
                |_| {
                    publications += 1;
                    Err("injected durable publication failure".into())
                },
                |reason| {
                    invalidations.push(reason.to_string());
                    Ok(())
                },
            ),
        )
        .await
        .unwrap();
        assert_eq!(*current.read().unwrap(), latest);
        assert_eq!(recoveries, 1);
        assert_eq!(
            publications, 2,
            "initial publication and one recovery snapshot attempt only"
        );
        assert_eq!(invalidations.len(), 1);
        assert!(invalidations[0].contains("injected durable publication failure"));
        assert!(invalidations[0].contains("one-shot recovery failed"));
    }

    #[cfg(feature = "ws-server")]
    #[tokio::test]
    async fn protocol_bridge_transient_state_failure_resnapshots_and_continues_paired_tail() {
        assert_transient_bridge_publication_recovery(false).await;
    }

    #[cfg(feature = "ws-server")]
    #[tokio::test]
    async fn protocol_bridge_transient_history_failure_retries_original_after_snapshot() {
        assert_transient_bridge_publication_recovery(true).await;
    }

    #[cfg(feature = "ws-server")]
    async fn assert_transient_bridge_publication_recovery(history: bool) {
        let initial = protocol::WorkerStateSnapshot::initial();
        let finished = protocol::WorkerStateSnapshot {
            state_sequence: 1,
            last_finished_submission_request_id: Some("finished-before-failure".into()),
            ..initial.clone()
        };
        let tail = protocol::WorkerStateSnapshot {
            state_sequence: 2,
            ..finished.clone()
        };
        let (streams, events, logs) = bridge_test_streams(4, initial.clone());
        let failed_event = if history {
            let entry = session_store::LogEntry::RunCancelled {
                ts: 1,
                entry_id: Some(LoggedSessionHistoryEntryId::new()),
            };
            logs.send(entry.clone()).unwrap();
            live_log_entry_event(entry).unwrap()
        } else {
            let event = Event::WorkerState {
                snapshot: finished.clone(),
            };
            events.send(event.clone()).unwrap();
            event
        };
        let (replacement, replacement_events, _replacement_logs) =
            bridge_test_streams(4, finished.clone());
        replacement_events
            .send(Event::WorkerState {
                snapshot: tail.clone(),
            })
            .unwrap();
        replacement_events.send(Event::Shutdown).unwrap();
        let mut replacement_sender = Some(replacement_events);
        let mut replacement = Some(replacement);
        let current = Arc::new(RwLock::new(initial));
        let mut attempts = vec![];
        let mut published = vec![];
        let mut invalidations = vec![];
        let mut recoveries = 0;
        tokio::time::timeout(
            Duration::from_secs(5),
            run_protocol_bridge(
                streams,
                current.clone(),
                Ok,
                || {
                    recoveries += 1;
                    replacement.take().expect("only one recovery")
                },
                |event| {
                    attempts.push(serde_json::to_value(&event).unwrap());
                    if attempts.len() == 1 {
                        return Err("injected transient publication failure".into());
                    }
                    if matches!(event, Event::Shutdown) {
                        replacement_sender.take();
                    }
                    published.push(event);
                    Ok(())
                },
                |reason| {
                    invalidations.push(reason.to_string());
                    Ok(())
                },
            ),
        )
        .await
        .unwrap();
        assert_eq!(recoveries, 1);
        assert_eq!(attempts[0], serde_json::to_value(&failed_event).unwrap());
        assert!(matches!(&published[0], Event::Snapshot { state, .. } if *state == finished));
        let tail_index = if history {
            assert_eq!(
                serde_json::to_value(&published[1]).unwrap(),
                serde_json::to_value(&failed_event).unwrap(),
                "retry preserves the original durable event identity after the snapshot"
            );
            2
        } else {
            // The canonical snapshot carries the failed completion fence; do
            // not republish an obsolete state event over the fresh observation.
            1
        };
        assert!(
            matches!(&published[tail_index], Event::WorkerState { snapshot } if *snapshot == tail)
        );
        assert!(matches!(&published[tail_index + 1], Event::Shutdown));
        assert_eq!(*current.read().unwrap(), tail);
        assert_eq!(invalidations.len(), 1);
        assert!(
            invalidations[0].contains("event stream closed"),
            "healthy recovery must not invalidate; only the deliberately closed live tail may do so"
        );
    }

    #[cfg(feature = "ws-server")]
    #[test]
    fn protocol_bridge_backend_recovers_real_overflow_and_joins_on_stop() {
        assert_protocol_bridge_backend_connection(true);
    }

    #[cfg(feature = "ws-server")]
    #[test]
    fn protocol_bridge_backend_returns_live_running_after_retaining_initial_idle() {
        assert_protocol_bridge_backend_connection(false);
    }

    // Uses the production adapter connection, paired subscription, Controller,
    // and Stop/join. Only the LLM boundary is substituted; no state is injected.
    #[cfg(feature = "ws-server")]
    fn assert_protocol_bridge_backend_connection(overflow: bool) {
        let root = tempfile::tempdir().unwrap();
        let started = Arc::new(tokio::sync::Notify::new());
        let backend = WorkerRuntimeExecutionBackend::new(MockFactory {
            client: MockClient::sequential(vec![MockResponse::Gated {
                started: started.clone(),
                release: Arc::new(tokio::sync::Notify::new()),
                events: vec![],
            }]),
            runtime_base: root.path().join("control"),
            cwd: root.path().to_path_buf(),
            store_dir: root.path().join("sessions"),
            worker_metadata_dir: root.path().join("metadata"),
            observed_cwds: Arc::default(),
            observed_workspace_clients: Arc::default(),
        })
        .unwrap();
        let request = create_request("bridge overflow");
        let worker_ref = WorkerRef::new(request.worker_id);
        let (published_tx, published) = mpsc::channel();
        let context = WorkerExecutionContext::new(
            worker_ref.clone(),
            Arc::new(move |worker_ref, payload| {
                if matches!(payload, Event::Snapshot { .. }) {
                    published_tx.send(payload.clone()).unwrap();
                }
                Ok(crate::observation::WorkerObservationEvent::new(
                    1, worker_ref, payload,
                ))
            }),
        );
        let spawn_request = WorkerExecutionSpawnRequest {
            worker_ref: worker_ref.clone(),
            request,
            workspace_scope: None,
            context: context.clone(),
            workdir_attachments: BTreeMap::new(),
            config_bundle: None,
        };
        let factory = backend.factory.clone();
        let (controller, streams) = backend
            .run_joined_on_adapter_runtime(async move {
                let controller = factory
                    .spawn_controller(spawn_request)
                    .await
                    .map_err(|error| format!("{error:?}"))?;
                let streams = subscribe_worker_protocol_session(&controller.handle);
                let mut state_events = controller.handle.subscribe();
                controller
                    .handle
                    .send(Method::submit_text("bridge-run", "start"))
                    .await
                    .map_err(|error| error.to_string())?;
                tokio::time::timeout(Duration::from_secs(5), async {
                    started.notified().await;
                    // Model entry can precede the Controller's commit-fence branch.
                    // Observe its publication without draining the retained bridge
                    // subscription, whose stale snapshot and overflow are under test.
                    loop {
                        let event = state_events
                            .recv()
                            .await
                            .map_err(|error| error.to_string())?;
                        if let Event::WorkerState { snapshot } = event {
                            if snapshot.catalog_status() == WorkerStatus::Running {
                                return Ok::<(), String>(());
                            }
                        }
                    }
                })
                .await
                .map_err(|_| {
                    format!(
                        "Controller did not publish Running: {:?}",
                        controller.handle.shared_state.snapshot()
                    )
                })??;
                // The initial Idle snapshot is retained while the real source
                // advances to Running, before bridge admission or connection return.
                // The overflow case additionally drops its last state event.
                if overflow {
                    for _ in 0..1024 {
                        controller.handle.alert(
                            protocol::AlertLevel::Warn,
                            protocol::AlertSource::Worker,
                            "overflow".into(),
                        );
                    }
                }
                Ok((controller, streams))
            })
            .unwrap();
        let Event::Snapshot { state: initial, .. } = &streams.snapshot_event else {
            panic!("snapshot")
        };
        let initial = initial.clone();
        assert_eq!(initial.state, protocol::WorkerState::Idle);
        let result = backend.connect_handle(
            WorkerExecutionOperation::Spawn,
            worker_ref.clone(),
            context,
            controller.handle,
            controller.shutdown,
            controller.controller_task,
            None,
            vec![],
            Some(controller.workspace_client),
            Some(streams),
            controller.workdir_source_policy,
        );
        let WorkerExecutionSpawnResult::Connected {
            worker_state: connected,
            ..
        } = result
        else {
            panic!("connection failed: {result:?}")
        };
        assert!(connected.state_sequence > initial.state_sequence);
        assert_eq!(connected.catalog_status(), WorkerStatus::Running);
        // Runtime fresh detail/reconnect must likewise read the actual source,
        // not the subscribe-time projection retained by this bridge.
        let Event::Snapshot { state: direct, .. } = backend.worker_snapshot(&worker_ref).unwrap()
        else {
            panic!("snapshot")
        };
        assert_eq!(direct, connected);
        if overflow {
            let recovered = published
                .recv_timeout(Duration::from_secs(5))
                .expect("lag must resnapshot without a new state event");
            let Event::Snapshot { state, session, .. } = recovered else {
                panic!("snapshot")
            };
            assert_eq!(state, connected);
            assert!(
                !session.entries.is_empty(),
                "resnapshot includes committed input"
            );
            assert_eq!(
                *backend.workers.lock().unwrap()[&worker_ref]
                    .worker_state
                    .read()
                    .unwrap(),
                state
            );
        }
        assert!(backend.stop_worker(&worker_ref).is_accepted());
        assert!(backend.workers.lock().unwrap().is_empty());
    }

    #[test]
    fn workspace_prompt_projection_notification_advances_shared_cache() {
        let cache = WorkspacePromptProjectionCache::default();
        let catalog_v1 = worker::EffectivePromptCatalog::new(
            BTreeMap::from([("default".to_string(), "prompt-v1".to_string())]),
            "schema",
            "toolchain",
        )
        .unwrap();
        let projection_v1 = worker::WorkspacePromptProjection::new(
            "workspace-a",
            "source-v1",
            catalog_v1.catalog_digest.clone(),
            catalog_v1,
        )
        .unwrap();
        let catalog_v2 = worker::EffectivePromptCatalog::new(
            BTreeMap::from([("default".to_string(), "prompt-v2".to_string())]),
            "schema",
            "toolchain",
        )
        .unwrap();
        let projection_v2 = worker::WorkspacePromptProjection::new(
            "workspace-a",
            "source-v2",
            catalog_v2.catalog_digest.clone(),
            catalog_v2.clone(),
        )
        .unwrap();

        cache.observe(projection_v1).unwrap();
        cache.observe(projection_v2).unwrap();

        let active = cache.active("workspace-a").unwrap().unwrap();
        assert_eq!(active.projection.source_digest, "source-v2");
        assert_eq!(
            active.projection.catalog.catalog_digest,
            catalog_v2.catalog_digest
        );
    }

    #[test]
    fn workspace_prompt_projection_cache_accepts_authoritative_source_change() {
        let catalog = worker::EffectivePromptCatalog::new(
            BTreeMap::from([("default".to_string(), "prompt".to_string())]),
            "schema",
            "toolchain",
        )
        .unwrap();
        let first = worker::WorkspacePromptProjection::new(
            "workspace-a",
            "source-a",
            catalog.catalog_digest.clone(),
            catalog.clone(),
        )
        .unwrap();
        let drifted = worker::WorkspacePromptProjection::new(
            "workspace-a",
            "source-b",
            catalog.catalog_digest.clone(),
            catalog,
        )
        .unwrap();
        let cache = WorkspacePromptProjectionCache::default();

        cache.observe(first).unwrap();
        assert_eq!(
            cache.observe(drifted).unwrap().projection.source_digest,
            "source-b"
        );
    }

    #[test]
    fn workspace_prompt_projection_cache_accepts_authoritative_toolchain_change() {
        let templates = BTreeMap::from([("default".to_string(), "prompt".to_string())]);
        let first_catalog =
            worker::EffectivePromptCatalog::new(templates.clone(), "schema-a", "toolchain")
                .unwrap();
        let drifted_catalog =
            worker::EffectivePromptCatalog::new(templates, "schema-b", "toolchain").unwrap();
        let first = worker::WorkspacePromptProjection::new(
            "workspace-a",
            "source-a",
            first_catalog.catalog_digest.clone(),
            first_catalog,
        )
        .unwrap();
        let drifted = worker::WorkspacePromptProjection::new(
            "workspace-a",
            "source-a",
            drifted_catalog.catalog_digest.clone(),
            drifted_catalog,
        )
        .unwrap();
        let cache = WorkspacePromptProjectionCache::default();

        cache.observe(first).unwrap();
        assert_eq!(
            cache
                .observe(drifted)
                .unwrap()
                .projection
                .schema_fingerprint,
            "schema-b"
        );
    }

    #[cfg(feature = "http-server")]
    #[test]
    fn restart_restore_reconstructs_runtime_owned_worker_mutation_client() {
        let identity = RuntimeIdentityMaterial::generate("runtime-source").unwrap();
        let worker_ref = WorkerRef::new(crate::identity::WorkerId::from_legacy_u64(17));
        let backend = RuntimeWorkspaceBackendRef::Http {
            workspace_id: "workspace-a".to_string(),
            base_url: "https://server.invalid".to_string(),
            runtime_id: "runtime-source".to_string(),
        };
        let scope = crate::runtime::RuntimeWorkspaceScope::new("workspace-a", "server-main");

        let before_restart =
            backend.worker_context(&worker_ref, Some(&scope), Some(&identity), None, None, None);
        let adapter = WorkerRuntimeExecutionBackend::new(FailingFactory).unwrap();
        let (after_restore_kind, after_restore_workspace_id) = adapter
            .run_on_adapter_runtime(async move {
                let after_restore = backend.worker_context(
                    &worker_ref,
                    Some(&scope),
                    Some(&identity),
                    None,
                    None,
                    None,
                );
                let client = after_restore.client_handle();
                Ok((
                    client.kind().to_string(),
                    client.workspace_id().map(str::to_string),
                ))
            })
            .expect("restore must reconstruct its Workspace client inside the adapter Runtime");

        assert_eq!(
            before_restart.client_handle().kind(),
            "runtime-owned-workspace-client"
        );
        assert_eq!(after_restore_kind, "runtime-owned-workspace-client");
        assert_eq!(after_restore_workspace_id.as_deref(), Some("workspace-a"));
    }

    #[derive(Clone)]
    enum MockResponse {
        Complete(Vec<LlmEvent>),
        Hang(Vec<LlmEvent>),
        // Block only the external provider's poll, after yielding to the real
        // Controller's input-commit fence. The finite gate lets admission arrive
        // after Runtime's observation timeout without replacing its command path.
        BlockedPoll {
            entered: std::sync::mpsc::SyncSender<()>,
            release: Arc<Mutex<std::sync::mpsc::Receiver<()>>>,
        },
        Gated {
            started: Arc<tokio::sync::Notify>,
            release: Arc<tokio::sync::Notify>,
            events: Vec<LlmEvent>,
        },
    }

    #[derive(Clone)]
    struct MockClient {
        responses: Arc<Vec<MockResponse>>,
        call_count: Arc<AtomicUsize>,
        captured: Arc<Mutex<Vec<Request>>>,
    }

    impl MockClient {
        fn new(events: Vec<LlmEvent>) -> Self {
            Self::sequential(vec![MockResponse::Complete(events)])
        }

        fn sequential(responses: Vec<MockResponse>) -> Self {
            Self {
                responses: Arc::new(responses),
                call_count: Arc::new(AtomicUsize::new(0)),
                captured: Arc::new(Mutex::new(Vec::new())),
            }
        }
    }

    #[async_trait]
    impl LlmClient for MockClient {
        fn clone_boxed(&self) -> Box<dyn LlmClient> {
            Box::new(self.clone())
        }

        async fn stream(
            &self,
            request: Request,
        ) -> Result<Pin<Box<dyn Stream<Item = Result<LlmEvent, ClientError>> + Send>>, ClientError>
        {
            self.captured.lock().unwrap().push(request);
            let idx = self.call_count.fetch_add(1, Ordering::SeqCst);
            let response = self
                .responses
                .get(idx)
                .cloned()
                .unwrap_or_else(|| MockResponse::Complete(Vec::new()));
            match response {
                MockResponse::Complete(events) => {
                    Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok))))
                }
                MockResponse::Gated {
                    started,
                    release,
                    events,
                } => {
                    started.notify_one();
                    Ok(Box::pin(
                        futures::stream::once(async move {
                            release.notified().await;
                            futures::stream::iter(events.into_iter().map(Ok))
                        })
                        .flatten(),
                    ))
                }
                MockResponse::BlockedPoll { entered, release } => Ok(Box::pin(
                    futures::stream::once(async move {
                        tokio::task::yield_now().await;
                        entered.send(()).expect("provider gate observer");
                        release
                            .lock()
                            .unwrap()
                            .recv_timeout(Duration::from_secs(30))
                            .expect("provider gate must be released within its finite budget");
                        futures::stream::pending::<Result<LlmEvent, ClientError>>()
                    })
                    .flatten(),
                )),
                MockResponse::Hang(events) => Ok(Box::pin(
                    futures::stream::iter(events.into_iter().map(Ok))
                        .chain(futures::stream::pending()),
                )),
            }
        }
    }

    #[cfg(feature = "ws-server")]
    fn test_execution_context(worker_ref: WorkerRef) -> WorkerExecutionContext {
        WorkerExecutionContext::new(
            worker_ref,
            Arc::new(|worker_ref, payload| {
                Ok(crate::observation::WorkerObservationEvent::new(
                    1, worker_ref, payload,
                ))
            }),
        )
    }

    #[cfg(not(feature = "ws-server"))]
    fn test_execution_context(worker_ref: WorkerRef) -> WorkerExecutionContext {
        WorkerExecutionContext::new(worker_ref)
    }

    #[test]
    fn input_commit_budget_leaves_adapter_cancellation_margin() {
        assert!(USER_INPUT_TASK_TIMEOUT > USER_INPUT_COMMIT_TIMEOUT);
        assert_eq!(
            USER_INPUT_TASK_TIMEOUT - USER_INPUT_COMMIT_TIMEOUT,
            Duration::from_secs(1)
        );
    }

    struct TestRestoreCandidate(Option<RuntimeWorkerController>);
    #[async_trait]
    impl RuntimeRestoreCandidate for TestRestoreCandidate {
        fn initial_state(&self) -> protocol::WorkerStateSnapshot {
            self.0.as_ref().unwrap().handle.shared_state.snapshot()
        }
        async fn activate(&mut self) -> Result<RuntimeWorkerController, RuntimeRestoreFailure> {
            Ok(self.0.take().unwrap())
        }
        async fn discard(&mut self) -> Result<(), RuntimeRestoreCleanupFailure> {
            if let Some(controller) = self.0.take() {
                shutdown_profile_controller(controller).await;
            }
            Ok(())
        }
    }

    struct PendingCreateFactory {
        started: mpsc::Sender<()>,
        dropped: mpsc::Sender<()>,
        release: Arc<tokio::sync::Notify>,
        inner: MockFactory,
    }

    struct FactoryFutureDrop(mpsc::Sender<()>);

    impl Drop for FactoryFutureDrop {
        fn drop(&mut self) {
            let _ = self.0.send(());
        }
    }

    #[async_trait]
    impl RuntimeWorkerFactory for PendingCreateFactory {
        async fn prepare_restore(
            &self,
            request: WorkerExecutionRestoreRequest,
        ) -> Result<Box<dyn RuntimeRestoreCandidate>, RuntimeRestoreFailure> {
            self.restore_controller(request).await.map(|controller| {
                Box::new(TestRestoreCandidate(Some(controller))) as Box<dyn RuntimeRestoreCandidate>
            })
        }

        async fn spawn_controller(
            &self,
            request: WorkerExecutionSpawnRequest,
        ) -> Result<RuntimeWorkerController, RuntimeRestoreFailure> {
            let _drop = FactoryFutureDrop(self.dropped.clone());
            self.started.send(()).unwrap();
            self.release.notified().await;
            self.inner.spawn_controller(request).await
        }

        async fn restore_controller(
            &self,
            _request: WorkerExecutionRestoreRequest,
        ) -> Result<RuntimeWorkerController, RuntimeRestoreFailure> {
            panic!("create timeout must not restore a Worker")
        }
    }

    #[cfg(feature = "fs-store")]
    #[test]
    fn create_timeout_retains_factory_and_persisted_worker_until_original_controller_is_joined() {
        let root = tempfile::tempdir().unwrap();
        let runtime_store_dir = root.path().join("runtime");
        let (started_tx, started) = mpsc::channel();
        let (dropped_tx, dropped) = mpsc::channel();
        let release = Arc::new(tokio::sync::Notify::new());
        let backend = Arc::new(
            WorkerRuntimeExecutionBackend::new(PendingCreateFactory {
                started: started_tx,
                dropped: dropped_tx,
                release: release.clone(),
                inner: MockFactory {
                    client: MockClient::new(vec![]),
                    runtime_base: root.path().join("control"),
                    cwd: root.path().to_path_buf(),
                    store_dir: root.path().join("sessions"),
                    worker_metadata_dir: root.path().join("metadata"),
                    observed_cwds: Arc::default(),
                    observed_workspace_clients: Arc::default(),
                },
            })
            .unwrap()
            .with_spawn_restore_timeout(Duration::from_millis(20)),
        );
        let runtime = EmbeddedRuntime::with_fs_store_and_execution_backend(
            crate::fs_store::FsRuntimeStoreOptions {
                root: runtime_store_dir.clone(),
                runtime_id: "create-timeout-runtime".to_string(),
                display_name: None,
            },
            backend.clone(),
        )
        .unwrap();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let request = create_request("create timeout");
        let worker_id = request.worker_id;
        let create_runtime = runtime.clone();
        let create = std::thread::spawn(move || create_runtime.create_worker(request));
        started
            .recv_timeout(Duration::from_secs(5))
            .expect("factory must start before observing concurrent deletion");

        let delete_error = runtime
            .delete_worker(&crate::identity::WorkerRef::new(worker_id))
            .unwrap_err();
        let error = create.join().unwrap().unwrap_err();

        let worker_ref = WorkerRef::new(worker_id);
        assert!(matches!(
            delete_error,
            crate::error::RuntimeError::InvalidRequest(_)
        ));
        assert!(error.to_string().contains("pending"), "{error}");
        assert!(matches!(dropped.try_recv(), Err(mpsc::TryRecvError::Empty)));
        assert!(backend.pending_spawn_exists(&worker_ref).unwrap());
        assert!(
            runtime
                .execution_termination(&worker_ref)
                .unwrap()
                .is_none()
        );
        let worker_path = runtime_store_dir
            .join("workers")
            .join(worker_id.to_string());
        assert!(
            worker_path.exists(),
            "timeout must retain the unresolved Worker"
        );
        assert_eq!(runtime.list_workers().unwrap().len(), 1);

        // Release the original factory, not a replacement. Stop must transfer
        // its actual late Controller into the owned scope and join/report it.
        release.notify_one();
        runtime.stop_worker(&worker_ref, None).unwrap();
        dropped
            .try_recv()
            .expect("factory completed normally before Stop settled");
        assert!(!backend.pending_spawn_exists(&worker_ref).unwrap());
        let original = runtime.execution_termination(&worker_ref).unwrap().unwrap();
        assert_eq!(
            original.scope,
            crate::execution::WorkerExecutionTerminationScope::Controller
        );
        assert!(original.shutdown_command_id.is_some());
        assert!(backend.workers.lock().unwrap().is_empty());
        runtime.delete_worker(&worker_ref).unwrap();
        assert!(!worker_path.exists());
    }

    // Generic controller tests explicitly substitute the Host's non-Subject
    // legacy decision. No Subject authority is modeled here; all other requests
    // still use the original transport and its Backend/provider checks.
    #[derive(Debug)]
    struct LegacyNonSubjectAuthorizationClient(Arc<dyn WorkspaceClient>);

    impl WorkspaceClient for LegacyNonSubjectAuthorizationClient {
        fn workspace_id(&self) -> Option<&str> {
            self.0.workspace_id()
        }

        fn kind(&self) -> &str {
            self.0.kind()
        }

        fn is_available(&self) -> bool {
            self.0.is_available()
        }

        fn execute(
            &self,
            request: worker::WorkspaceRequest,
        ) -> Result<worker::WorkspaceResponse, worker::WorkspaceClientError> {
            if request.method == worker::WorkspaceRequestMethod::Post
                && request.path
                    == format!(
                        "/api/w/{}/authorization/check",
                        self.workspace_id()
                            .expect("legacy fixture needs Workspace identity")
                    )
            {
                let input: server_api::authorization::OperationAuthorizationRequest =
                    serde_json::from_str(request.body.as_deref().unwrap_or_default()).map_err(
                        |error| worker::WorkspaceClientError::Request(error.to_string()),
                    )?;
                input
                    .validate()
                    .map_err(worker::WorkspaceClientError::Request)?;
                return Ok(worker::WorkspaceResponse {
                    content_type: None,
                    status: 200,
                    body: serde_json::to_string(
                        &server_api::authorization::OperationAuthorizationResponse { scope: None },
                    )
                    .unwrap(),
                });
            }
            self.0.execute(request)
        }
    }

    #[test]
    fn legacy_non_subject_authorization_fixture_preserves_other_transport_failures() {
        use server_api::authorization::PermissionResource;
        let client = LegacyNonSubjectAuthorizationClient(
            WorkerWorkspaceContext::local_filesystem(Some(WorkspaceId::new("ws-test").unwrap()))
                .client_handle(),
        );
        assert_eq!(
            client
                .authorize_operation_scope("workdir_catalog", &PermissionResource::Feature)
                .unwrap(),
            None,
        );
        assert_eq!(
            client
                .authorize_operation_scope(
                    "ticket.create",
                    &PermissionResource::Workspace {
                        workspace_id: "ws-test".into(),
                    }
                )
                .unwrap(),
            None,
        );
        assert!(
            client
                .authorize_operation("ticket.*", &PermissionResource::Feature)
                .is_err()
        );
        assert!(matches!(
            client.execute(worker::WorkspaceRequest::get("/api/w/ws-test/tickets")),
            Err(worker::WorkspaceClientError::Unavailable(_)),
        ));
    }

    struct MockFactory {
        client: MockClient,
        runtime_base: PathBuf,
        cwd: PathBuf,
        store_dir: PathBuf,
        worker_metadata_dir: PathBuf,
        observed_cwds: Arc<Mutex<Vec<PathBuf>>>,
        observed_workspace_clients: Arc<Mutex<Vec<(String, Option<String>, bool)>>>,
    }

    impl MockFactory {
        async fn spawn_controller_with_saved_source(
            &self,
            request: WorkerExecutionSpawnRequest,
            save_restore_source: bool,
        ) -> Result<RuntimeWorkerController, RuntimeRestoreFailure> {
            let manifest = WorkerManifest::from_toml(
                r#"
                [worker]
                name = "r"
                pwd = "./"

                [model]
                scheme = "anthropic"
                model_id = "test-model"
                auth = { kind = "none" }

                [engine]
                max_tokens = 100

                [[scope.allow]]
                target = "./"
                permission = "write"
                "#,
            )
            .map_err(|err| err.to_string())?;
            let store = CombinedStore::new(
                FsStore::new(&self.store_dir).map_err(|err| err.to_string())?,
                FsWorkerStore::new(&self.worker_metadata_dir).map_err(|err| err.to_string())?,
            );
            let only_workdir = (request.workdir_attachments.len() == 1)
                .then(|| request.workdir_attachments.values().next())
                .flatten();
            let filesystem_authority = only_workdir
                .map(|binding| {
                    let cwd = binding.cwd().to_path_buf();
                    self.observed_cwds.lock().unwrap().push(cwd.clone());
                    WorkerFilesystemAuthority::local(binding.root().to_path_buf(), cwd)
                })
                .unwrap_or(WorkerFilesystemAuthority::None);
            let scope_root = only_workdir
                .map(|binding| binding.root().to_path_buf())
                .unwrap_or_else(|| self.cwd.clone());
            let workspace_backend_ref = RuntimeWorkspaceBackendRef::from_worker_request(
                &request.request,
                Some("runtime-test"),
            )?;
            let workspace_context = workspace_backend_ref.worker_context(
                #[cfg(feature = "http-server")]
                &request.worker_ref,
                #[cfg(feature = "http-server")]
                request.workspace_scope.as_ref(),
                #[cfg(feature = "http-server")]
                None,
                #[cfg(feature = "http-server")]
                None,
                #[cfg(feature = "http-server")]
                None,
                #[cfg(feature = "http-server")]
                None,
            );
            let workspace_context = if workspace_context.client().is_available()
                && workspace_context.workspace_id().is_some()
            {
                assert!(
                    request.request.feature_initialization.is_empty(),
                    "generic legacy fixture must never authorize a Subject Worker"
                );
                WorkerWorkspaceContext::with_client(
                    workspace_context.workspace_id().cloned(),
                    Arc::new(LegacyNonSubjectAuthorizationClient(
                        workspace_context.client_handle(),
                    )),
                )
            } else {
                workspace_context
            };
            let workspace_client = workspace_context.client_handle();
            self.observed_workspace_clients.lock().unwrap().push((
                workspace_client.kind().to_string(),
                workspace_client.workspace_id().map(str::to_string),
                workspace_client.is_available(),
            ));
            let scope = Scope::writable(&scope_root).map_err(|err| err.to_string())?;
            let mut worker = Worker::new(
                manifest,
                Engine::<_, agen::state::Mutable, worker::SessionHistoryMetadata>::new_annotated(
                    self.client.clone(),
                ),
                store,
                workspace_context,
                filesystem_authority,
                scope,
            )
            .await
            .map_err(|err| err.to_string())?;
            let sessions = restored_workdir_router(
                &request.workdir_attachments,
                &request.request.workspace_workdir_attachments(),
                &BTreeMap::new(),
                &request.request.workdir_attachments,
                worker.workspace_client_handle(),
                only_workdir.map(|_| worker.scope().clone()),
            )?;
            worker.bind_workdir_sessions(sessions);
            if save_restore_source {
                worker
                    .engine_mut()
                    .set_system_prompt("saved original Controller fixture prompt");
                worker
                    .enable_worker_metadata_write_through()
                    .map_err(|error| error.to_string())?;
            }
            let started = worker::bootstrap::start_worker_controller(
                worker,
                worker::bootstrap::WorkerBootstrapLayout::Direct {
                    runtime_base: self.runtime_base.clone(),
                },
            )
            .await
            .map_err(|err| err.to_string())?;
            Ok(RuntimeWorkerController {
                handle: started.handle,
                shutdown: Arc::new(tokio::sync::Mutex::new(Some(started.shutdown))),
                controller_task: started.controller_task,
                workspace_client,
                restore_streams: None,
                workdir_source_policy: None,
            })
        }
    }

    #[async_trait]
    impl RuntimeWorkerFactory for MockFactory {
        async fn prepare_restore(
            &self,
            request: WorkerExecutionRestoreRequest,
        ) -> Result<Box<dyn RuntimeRestoreCandidate>, RuntimeRestoreFailure> {
            self.restore_controller(request).await.map(|controller| {
                Box::new(TestRestoreCandidate(Some(controller))) as Box<dyn RuntimeRestoreCandidate>
            })
        }

        async fn spawn_controller(
            &self,
            request: WorkerExecutionSpawnRequest,
        ) -> Result<RuntimeWorkerController, RuntimeRestoreFailure> {
            self.spawn_controller_with_saved_source(request, false)
                .await
        }
        async fn restore_controller(
            &self,
            request: WorkerExecutionRestoreRequest,
        ) -> Result<RuntimeWorkerController, RuntimeRestoreFailure> {
            let request = WorkerExecutionSpawnRequest {
                worker_ref: request.worker_ref,
                request: request.request,
                workspace_scope: request.workspace_scope,
                context: request.context,
                workdir_attachments: request.workdir_attachments,
                config_bundle: request.config_bundle,
            };
            self.spawn_controller(request).await.map_err(|_| {
                RuntimeRestoreFailure::unproven(
                    RuntimeRestoreStage::Controller,
                    "mock controller startup failed",
                )
            })
        }
    }

    struct FailLiveStopCleanupFactory {
        inner: MockFactory,
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait]
    impl RuntimeWorkerFactory for FailLiveStopCleanupFactory {
        async fn spawn_controller(
            &self,
            request: WorkerExecutionSpawnRequest,
        ) -> Result<RuntimeWorkerController, RuntimeRestoreFailure> {
            self.inner.spawn_controller(request).await
        }
        async fn prepare_restore(
            &self,
            request: WorkerExecutionRestoreRequest,
        ) -> Result<Box<dyn RuntimeRestoreCandidate>, RuntimeRestoreFailure> {
            self.inner.prepare_restore(request).await
        }
        async fn reconcile_stopped_worker(&self, _: &WorkerRef) -> Result<(), String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Err("factory cleanup failed after live join".into())
        }
    }

    #[test]
    fn public_runtime_live_stop_reports_factory_cleanup_failure_after_real_join() {
        require_restore_test_environment();
        let root = tempfile::tempdir_in(".").unwrap();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let backend = Arc::new(
            WorkerRuntimeExecutionBackend::new(FailLiveStopCleanupFactory {
                inner: MockFactory {
                    client: MockClient::new(vec![]),
                    runtime_base: PathBuf::from(root.path().file_name().unwrap())
                        .join("controllers"),
                    cwd: fs::canonicalize(root.path()).unwrap(),
                    store_dir: root.path().join("sessions"),
                    worker_metadata_dir: root.path().join("metadata"),
                    observed_cwds: Arc::default(),
                    observed_workspace_clients: Arc::default(),
                },
                calls: calls.clone(),
            })
            .unwrap(),
        );
        let runtime = EmbeddedRuntime::with_execution_backend(
            crate::RuntimeOptions::default(),
            backend.clone(),
        )
        .unwrap();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let worker = runtime
            .create_worker(create_request("live cleanup failure"))
            .unwrap();
        let execution = backend.workers.lock().unwrap()[&worker.worker_ref].clone();
        let error = runtime.stop_worker(&worker.worker_ref, None).unwrap_err();
        assert_eq!(
            error.control_cause(),
            protocol::control_failure::RuntimeControlCause::StopTerminatedCleanupFailed
        );
        let termination = error
            .execution_result()
            .unwrap()
            .termination
            .as_ref()
            .unwrap();
        assert_eq!(termination.execution_id, execution.tasks.execution_id);
        assert!(
            termination.confirms_scope_shutdown(&worker.worker_ref, termination.stop_operation_id)
        );
        assert!(execution.handle.protocol_is_closed());
        assert!(execution.tasks.tasks.lock().unwrap().is_empty());
        assert!(backend.workers.lock().unwrap().is_empty());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            runtime.worker_detail(&worker.worker_ref).unwrap().lifecycle,
            crate::catalog::WorkerLifecycleState::Stopped
        );
        assert_eq!(
            runtime.execution_termination(&worker.worker_ref).unwrap(),
            Some(termination.clone())
        );
    }

    struct StopDeactivationProbe {
        inner: MockFactory,
        admission: Mutex<Option<Arc<tokio::sync::Mutex<Option<RuntimeShutdownAdmission>>>>>,
        held: Mutex<Option<tokio::sync::OwnedMutexGuard<Option<RuntimeShutdownAdmission>>>>,
        fail_while_holding_admission: bool,
        deactivation_calls: AtomicUsize,
        reconciliation_calls: AtomicUsize,
    }

    #[async_trait]
    impl RuntimeWorkerFactory for StopDeactivationProbe {
        async fn spawn_controller(
            &self,
            request: WorkerExecutionSpawnRequest,
        ) -> Result<RuntimeWorkerController, RuntimeRestoreFailure> {
            self.inner.spawn_controller(request).await
        }

        async fn prepare_restore(
            &self,
            request: WorkerExecutionRestoreRequest,
        ) -> Result<Box<dyn RuntimeRestoreCandidate>, RuntimeRestoreFailure> {
            self.inner.prepare_restore(request).await
        }

        fn deactivate_stopped_controller(
            &self,
            _worker_ref: &WorkerRef,
            _handle: &WorkerHandle,
        ) -> Result<(), String> {
            self.deactivation_calls.fetch_add(1, Ordering::SeqCst);
            if let Some(admission) = self.admission.lock().unwrap().take() {
                // The real scope is joined, but the outer read cannot reacquire admission.
                *self.held.lock().unwrap() = Some(admission.try_lock_owned().unwrap());
                if self.fail_while_holding_admission {
                    return Err("injected Controller deactivation failure".into());
                }
            }
            Ok(())
        }

        async fn reconcile_stopped_worker(&self, _: &WorkerRef) -> Result<(), String> {
            self.reconciliation_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    fn joined_stop_fixture(
        root: &Path,
        fail_while_holding_admission: bool,
    ) -> (
        Arc<WorkerRuntimeExecutionBackend<StopDeactivationProbe>>,
        EmbeddedRuntime,
        WorkerRef,
    ) {
        let factory = StopDeactivationProbe {
            inner: MockFactory {
                client: MockClient::new(vec![]),
                runtime_base: PathBuf::from(root.file_name().unwrap()).join("controllers"),
                cwd: fs::canonicalize(root).unwrap(),
                store_dir: root.join("sessions"),
                worker_metadata_dir: root.join("metadata"),
                observed_cwds: Arc::default(),
                observed_workspace_clients: Arc::default(),
            },
            admission: Mutex::new(None),
            held: Mutex::new(None),
            fail_while_holding_admission,
            deactivation_calls: AtomicUsize::new(0),
            reconciliation_calls: AtomicUsize::new(0),
        };
        let backend = Arc::new(WorkerRuntimeExecutionBackend::new(factory).unwrap());
        let runtime =
            EmbeddedRuntime::with_execution_backend(RuntimeOptions::default(), backend.clone())
                .unwrap();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let worker = runtime
            .create_worker(create_request("joined proof"))
            .unwrap();
        (backend, runtime, worker.worker_ref)
    }

    #[test]
    fn stop_retains_exact_joined_proof_before_deactivating_controller() {
        require_restore_test_environment();
        let root = tempfile::tempdir_in(".").unwrap();
        let (backend, runtime, worker_ref) = joined_stop_fixture(root.path(), false);
        let execution = backend.workers.lock().unwrap()[&worker_ref].clone();
        *backend.factory.admission.lock().unwrap() =
            Some(execution.tasks.shutdown_admission.clone());
        let stopped = runtime.stop_worker(&worker_ref, None);
        let held = backend.factory.held.lock().unwrap().take();
        assert!(
            held.is_some(),
            "deactivation must run with the observation held"
        );
        let stopped = stopped.expect("clean joined Stop must not lose proof in deactivation");
        let proof = runtime.execution_termination(&worker_ref).unwrap().unwrap();
        assert_eq!(
            stopped.lifecycle,
            crate::catalog::WorkerLifecycleState::Stopped
        );
        let receipts = backend.completed_stops.lock().unwrap();
        let receipt = &receipts[&worker_ref];
        assert_eq!(receipt, &proof);
        assert!(proof.confirms_scope_shutdown(&worker_ref, receipt.stop_operation_id));
        assert_eq!(proof.execution_id, execution.tasks.execution_id);
        assert!(proof.shutdown_command_id.is_some());
        assert!(backend.workers.lock().unwrap().is_empty());
    }

    #[test]
    fn stop_without_readable_joined_proof_retains_controller_for_fresh_stop() {
        use crate::catalog::WorkerLifecycleState;
        use crate::execution::WorkerExecutionTerminationScope;
        use protocol::control_failure::RuntimeControlCause;

        require_restore_test_environment();
        let root = tempfile::tempdir_in(".").unwrap();
        let (backend, runtime, worker_ref) = joined_stop_fixture(root.path(), false);
        let execution = backend.workers.lock().unwrap()[&worker_ref].clone();
        // The queued guard outlives the inner proof read and the outer fallback.
        let (send, guard) = mpsc::channel();
        *backend.before_stop_proof.lock().unwrap() = Some(Box::new(move |joined, operation_id| {
            assert!(joined.handle.protocol_is_closed());
            assert!(joined.tasks.tasks.lock().unwrap().is_empty());
            let held = joined
                .tasks
                .shutdown_admission
                .clone()
                .try_lock_owned()
                .unwrap();
            send.send((operation_id, held)).unwrap();
        }));

        let error = runtime.stop_worker(&worker_ref, None).unwrap_err();
        let (failed_operation, held) = guard.try_recv().expect("guard acquired after join");
        assert_eq!(
            error.control_cause(),
            RuntimeControlCause::ExecutionRejected
        );
        let result = error.execution_result().unwrap();
        assert!(result.termination.is_none());
        assert!(result.execution_id.is_none());
        assert!(
            result
                .message_or_default()
                .contains("scope termination is unproven")
        );
        assert!(
            runtime
                .execution_termination(&worker_ref)
                .unwrap()
                .is_none()
        );
        assert!(backend.termination_receipt(&worker_ref).unwrap().is_none());
        assert_ne!(
            runtime.worker_detail(&worker_ref).unwrap().lifecycle,
            WorkerLifecycleState::Stopped
        );
        assert_eq!(backend.factory.deactivation_calls.load(Ordering::SeqCst), 0);
        let retained = backend.workers.lock().unwrap()[&worker_ref].clone();
        assert_eq!(retained.tasks.execution_id, execution.tasks.execution_id);
        assert!(Arc::ptr_eq(
            &retained.handle.shared_state,
            &execution.handle.shared_state
        ));

        let shutdown_command = held.as_ref().unwrap().command_id;
        drop(held);
        let stopped = runtime.stop_worker(&worker_ref, None).unwrap();
        let proof = runtime.execution_termination(&worker_ref).unwrap().unwrap();
        assert_eq!(stopped.lifecycle, WorkerLifecycleState::Stopped);
        assert_ne!(proof.stop_operation_id, failed_operation);
        assert_eq!(proof.scope, WorkerExecutionTerminationScope::Controller);
        assert_eq!(proof.execution_id, execution.tasks.execution_id);
        assert_eq!(proof.shutdown_command_id, Some(shutdown_command));
        assert_eq!(
            backend.termination_receipt(&worker_ref).unwrap(),
            Some(proof)
        );
        assert_eq!(backend.factory.deactivation_calls.load(Ordering::SeqCst), 1);
        assert!(backend.workers.lock().unwrap().is_empty());
    }

    #[test]
    fn stop_deactivation_failure_keeps_joined_proof_for_cleanup_only_retry() {
        use crate::catalog::WorkerLifecycleState;
        use crate::execution::WorkerExecutionTerminationScope;
        use protocol::control_failure::RuntimeControlCause;

        require_restore_test_environment();
        let root = tempfile::tempdir_in(".").unwrap();
        let (backend, runtime, worker_ref) = joined_stop_fixture(root.path(), true);
        let execution = backend.workers.lock().unwrap()[&worker_ref].clone();
        *backend.factory.admission.lock().unwrap() =
            Some(execution.tasks.shutdown_admission.clone());

        let error = runtime.stop_worker(&worker_ref, None).unwrap_err();
        let held = backend
            .factory
            .held
            .lock()
            .unwrap()
            .take()
            .expect("deactivation held admission");
        assert_eq!(
            error.control_cause(),
            RuntimeControlCause::StopTerminatedCleanupFailed
        );
        let result = error.execution_result().unwrap();
        let proof = result
            .termination
            .as_ref()
            .expect("proof captured before deactivation");
        assert_eq!(proof.scope, WorkerExecutionTerminationScope::Controller);
        assert_eq!(proof.execution_id, execution.tasks.execution_id);
        assert_eq!(
            proof.shutdown_command_id,
            Some(held.as_ref().unwrap().command_id)
        );
        assert!(
            execution
                .tasks
                .termination(&worker_ref, proof.stop_operation_id)
                .is_none()
        );
        assert_eq!(
            runtime.execution_termination(&worker_ref).unwrap().as_ref(),
            Some(proof)
        );
        assert_eq!(
            runtime.worker_detail(&worker_ref).unwrap().lifecycle,
            WorkerLifecycleState::Stopped
        );
        assert_eq!(backend.factory.deactivation_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            backend.factory.reconciliation_calls.load(Ordering::SeqCst),
            0
        );
        let retained = backend.workers.lock().unwrap()[&worker_ref].clone();
        assert_eq!(retained.tasks.execution_id, execution.tasks.execution_id);
        assert!(Arc::ptr_eq(
            &retained.handle.shared_state,
            &execution.handle.shared_state
        ));

        drop(held);
        let last_command_id = execution.handle.shared_state.snapshot().last_command_id;
        let stopped = runtime.stop_worker(&worker_ref, None).unwrap();
        assert_eq!(stopped.lifecycle, WorkerLifecycleState::Stopped);
        assert_eq!(
            runtime.execution_termination(&worker_ref).unwrap().as_ref(),
            Some(proof)
        );
        assert_eq!(
            execution.handle.shared_state.snapshot().last_command_id,
            last_command_id
        );
        // A new adapter Stop would create its own completed receipt.
        assert!(backend.completed_stops.lock().unwrap().is_empty());
        assert_eq!(backend.factory.deactivation_calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            backend.factory.reconciliation_calls.load(Ordering::SeqCst),
            1
        );
        assert!(backend.workers.lock().unwrap().is_empty());
    }

    fn core_filesystem_tool_names() -> BTreeSet<&'static str> {
        ["Read", "Write", "Edit", "Glob", "Grep", "Bash"]
            .into_iter()
            .collect()
    }

    fn captured_tool_names(client: &MockClient, index: usize) -> BTreeSet<String> {
        client.captured.lock().unwrap()[index]
            .tools
            .iter()
            .map(|tool| tool.name.clone())
            .collect()
    }

    fn wait_for_controller_command(
        backend: &WorkerRuntimeExecutionBackend<MockFactory>,
        worker_ref: &WorkerRef,
        expected_command_id: u64,
    ) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let observed = {
                let workers = backend.workers.lock().unwrap();
                workers
                    .get(worker_ref)
                    .expect("live Worker execution")
                    .handle
                    .shared_state
                    .snapshot()
                    .last_command_id
            };
            if observed >= expected_command_id {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for Controller command {expected_command_id}; last observed={observed}",
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn wait_for_adapter_state<F: RuntimeWorkerFactory>(
        backend: &WorkerRuntimeExecutionBackend<F>,
        worker_ref: &WorkerRef,
        expected_status: WorkerStatus,
    ) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let observed = {
                let workers = backend.workers.lock().unwrap();
                let execution = workers.get(worker_ref).expect("live Worker execution");
                let projected = execution.worker_state.read().unwrap().catalog_status();
                (execution.handle.shared_state.catalog_status(), projected)
            };
            if observed == (expected_status, expected_status) {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for adapter state {expected_status:?}; last observed controller={:?}, projected={:?}",
                observed.0,
                observed.1,
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn simple_text_events() -> Vec<LlmEvent> {
        vec![
            LlmEvent::text_block_start(0),
            LlmEvent::text_delta(0, "hello"),
            LlmEvent::text_delta(0, " from worker"),
            LlmEvent::text_block_stop(0, None),
            LlmEvent::Status(StatusEvent {
                status: ResponseStatus::Completed,
            }),
        ]
    }

    fn test_bundle() -> crate::config_bundle::ConfigBundle {
        crate::config_bundle::ConfigBundle {
            metadata: crate::config_bundle::ConfigBundleMetadata {
                id: "adapter-test-bundle".to_string(),
                digest: String::new(),
                workspace_id: "adapter-test".to_string(),
                created_at: "test".to_string(),
                provenance: crate::config_bundle::ConfigBundleProvenance {
                    source: "test".to_string(),
                    detail: None,
                },
            },
            profiles: vec![crate::config_bundle::ConfigProfileDescriptor {
                selector: ProfileSelector::Builtin("builtin:companion".to_string()),
                label: Some("adapter-test".to_string()),
            }],
            declarations: Vec::new(),
            prompt_catalog: None,
            profile_source_archive: Some(sample_profile_archive()),
            profile_source_archive_handle: None,
        }
        .with_computed_digest()
    }

    fn sample_profile_archive() -> crate::profile_archive::ProfileSourceArchive {
        let entrypoints = BTreeMap::from([
            ("default".to_string(), "profiles/default.dcdl".to_string()),
            (
                "builtin:default".to_string(),
                "profiles/default.dcdl".to_string(),
            ),
            (
                "builtin:companion".to_string(),
                "profiles/default.dcdl".to_string(),
            ),
        ]);
        let sources = BTreeMap::from([(
            "profiles/default.dcdl".to_string(),
            r#"{
                slug = "default";
                description = "Default";
                scope = "workspace_read";
                model = {
                    scheme = "anthropic";
                    model_id = "test-model";
                    auth = { kind = "none"; };
                };
                engine = { max_tokens = 100; };
            }"#
            .to_string(),
        )]);
        crate::profile_archive::ProfileSourceArchive::build(
            crate::profile_archive::ProfileSourceArchiveInput {
                id: "profile-source-archive:test".to_string(),
                entrypoints,
                imports: BTreeMap::new(),
                sources,
            },
        )
        .unwrap()
    }

    fn create_request(_name: &str) -> CreateWorkerRequest {
        let bundle = test_bundle();
        CreateWorkerRequest {
            plugin_execution: None,
            worker_id: WorkerId::now_v7(),
            create_fingerprint: "test-create".to_string(),
            profile: ProfileSelector::Builtin("builtin:companion".to_string()),
            display_name: None,
            profile_source: crate::catalog::ProfileSourceArchiveSource::Embedded {
                archive: bundle.profile_source_archive.clone().unwrap(),
            },
            config_bundle: Some(ConfigBundleRef {
                id: bundle.metadata.id,
                digest: bundle.metadata.digest,
            }),
            initial_input: None,
            workdir_attachment_requests: Vec::new(),
            workdir_attachments: Vec::new(),
            worker_observation_enabled: false,
            worker_observation_grants: Vec::new(),
            workspace_api: None,
            memory_settings: None,
            feature_initialization: Default::default(),
            backend_job: None,
        }
    }

    #[test]
    fn host_attachment_alone_activates_subjektiv_profile_policy() {
        let manifest = || {
            let mut manifest = WorkerManifest::from_toml(
                r#"
                [worker]
                name = "subjektiv-attachment-test"
                pwd = "./"

                [model]
                scheme = "anthropic"
                model_id = "test-model"
                auth = { kind = "none" }

                [engine]
                max_tokens = 100

                [[scope.allow]]
                target = "./"
                permission = "read"
                "#,
            )
            .unwrap();
            manifest.feature.subjektiv.profile.enabled = true;
            manifest.feature.subjektiv.profile.extraction.enabled = true;
            manifest
        };
        let settings = manifest::SubjektivMemorySettingsSnapshot {
            workspace_id: "workspace-subject".to_string(),
            language: "English".to_string(),
        };
        let mut ordinary_request = create_request("ordinary");
        ordinary_request.workspace_api = Some(WorkspaceApiRef {
            workspace_id: settings.workspace_id.clone(),
            base_url: "http://workspace.invalid".to_string(),
        });
        let mut ordinary = manifest();
        bind_worker_initialization(&mut ordinary, &ordinary_request).unwrap();
        assert!(ordinary.feature.subjektiv.profile.enabled);
        assert!(!ordinary.feature.subjektiv.execution_enabled());
        validate_worker_initialization(&ordinary, &ordinary_request).unwrap();

        let mut attached_request = ordinary_request.clone();
        attached_request.feature_initialization =
            crate::catalog::test_subject_initialization("workspace-subject", "subject-test");
        attached_request.memory_settings = Some(settings.clone());
        let mut attached = manifest();
        bind_worker_initialization(&mut attached, &attached_request).unwrap();
        assert!(attached.feature.subjektiv.execution_enabled());
        assert_eq!(
            attached.feature.subjektiv.workspace_settings(),
            Some(settings.clone())
        );
        validate_worker_initialization(&attached, &attached_request).unwrap();
        assert!(validate_worker_initialization(&attached, &ordinary_request).is_err());

        attached_request.memory_settings = None;
        assert!(bind_worker_initialization(&mut manifest(), &attached_request).is_err());
    }

    fn git(path: &std::path::Path, args: &[&str]) {
        let status = Command::new("git")
            .arg("-C")
            .arg(path)
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {:?} failed", args);
    }

    #[derive(Clone)]
    struct FailingFactory;

    #[async_trait]
    impl RuntimeWorkerFactory for FailingFactory {
        async fn prepare_restore(
            &self,
            request: WorkerExecutionRestoreRequest,
        ) -> Result<Box<dyn RuntimeRestoreCandidate>, RuntimeRestoreFailure> {
            self.restore_controller(request).await.map(|controller| {
                Box::new(TestRestoreCandidate(Some(controller))) as Box<dyn RuntimeRestoreCandidate>
            })
        }

        async fn spawn_controller(
            &self,
            _request: WorkerExecutionSpawnRequest,
        ) -> Result<RuntimeWorkerController, RuntimeRestoreFailure> {
            // This fixture returns before constructing a Worker, Controller or
            // background resource. Unlike a string failure, these are known
            // owner facts and allow only the adapter-created workdir rollback.
            Err(RuntimeRestoreFailure::refused(
                RuntimeRestoreStage::Preflight,
                "spawn failed",
            ))
        }

        async fn restore_controller(
            &self,
            _request: WorkerExecutionRestoreRequest,
        ) -> Result<RuntimeWorkerController, RuntimeRestoreFailure> {
            Err(RuntimeRestoreFailure::unproven(
                RuntimeRestoreStage::Reconstruction,
                "restore failed",
            ))
        }
    }

    #[cfg(feature = "fs-store")]
    struct RestartArtifactFailureFactory {
        inner: MockFactory,
        runtime_store: PathBuf,
        restore_id: Arc<Mutex<Option<crate::execution::WorkerLifecycleOperationId>>>,
    }

    #[cfg(feature = "fs-store")]
    #[async_trait]
    impl RuntimeWorkerFactory for RestartArtifactFailureFactory {
        async fn prepare_restore(
            &self,
            request: WorkerExecutionRestoreRequest,
        ) -> Result<Box<dyn RuntimeRestoreCandidate>, RuntimeRestoreFailure> {
            self.restore_controller(request).await.map(|controller| {
                Box::new(TestRestoreCandidate(Some(controller))) as Box<dyn RuntimeRestoreCandidate>
            })
        }

        async fn spawn_controller(
            &self,
            request: WorkerExecutionSpawnRequest,
        ) -> Result<RuntimeWorkerController, RuntimeRestoreFailure> {
            self.inner.spawn_controller(request).await
        }

        async fn restore_controller(
            &self,
            request: WorkerExecutionRestoreRequest,
        ) -> Result<RuntimeWorkerController, RuntimeRestoreFailure> {
            *self.restore_id.lock().unwrap() = Some(request.operation_id);
            let runs = self
                .runtime_store
                .join("workers")
                .join(request.worker_ref.worker_id.to_string())
                .join("runs");
            fs::create_dir_all(&runs).unwrap();
            // Deterministic cleanup-validation failure, including for root users.
            fs::write(
                runs.join(format!("restore-{}", request.operation_id)),
                b"incomplete restore artifact",
            )
            .unwrap();
            Err(RuntimeRestoreFailure::unproven(
                RuntimeRestoreStage::Controller,
                "injected restore failure with persisted artifacts",
            ))
        }

        async fn cleanup_failed_restore(
            &self,
            _: &WorkerExecutionRestoreRequest,
        ) -> Result<(), RuntimeRestoreCleanupFailure> {
            Err(RuntimeRestoreCleanupFailure::Artifacts)
        }
    }

    #[cfg(feature = "fs-store")]
    #[test]
    fn fs_restart_artifact_cleanup_does_not_replace_lost_execution_termination_evidence() {
        require_restore_test_environment();
        let root = tempfile::tempdir_in(".").unwrap();
        let socket_base = Path::new(root.path().file_name().unwrap()).join("controllers");
        let runtime_store = root.path().join("runtime");
        let options = crate::fs_store::FsRuntimeStoreOptions {
            root: runtime_store.clone(),
            runtime_id: "restart-artifact-runtime".to_string(),
            display_name: None,
        };
        let restore_id = Arc::new(Mutex::new(None));
        let backend = Arc::new(
            WorkerRuntimeExecutionBackend::new(RestartArtifactFailureFactory {
                inner: MockFactory {
                    client: MockClient::sequential(vec![]),
                    runtime_base: socket_base,
                    cwd: root.path().to_path_buf(),
                    store_dir: root.path().join("sessions"),
                    worker_metadata_dir: root.path().join("metadata"),
                    observed_cwds: Arc::new(Mutex::new(Vec::new())),
                    observed_workspace_clients: Arc::new(Mutex::new(Vec::new())),
                },
                runtime_store: runtime_store.clone(),
                restore_id: Arc::clone(&restore_id),
            })
            .unwrap(),
        );
        let runtime =
            EmbeddedRuntime::with_fs_store_and_execution_backend(options.clone(), backend.clone())
                .unwrap();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let worker = runtime
            .create_worker(create_request("restart cleanup"))
            .unwrap();
        runtime.stop_worker(&worker.worker_ref, None).unwrap();
        assert!(
            runtime
                .restore_worker(
                    &worker.worker_ref,
                    runtime.test_restore_request(&worker.worker_ref)
                )
                .is_err()
        );
        assert!(runtime.stop_worker(&worker.worker_ref, None).is_err());
        let prior_restore_id = restore_id.lock().unwrap().unwrap();
        let aggregate = runtime_store
            .join("workers")
            .join(worker.worker_id.to_string());
        let journal_path = aggregate.join("worker.json");
        let journal_before = fs::read(&journal_path).unwrap();
        let journal: serde_json::Value = serde_json::from_slice(&journal_before).unwrap();
        assert_eq!(
            journal["execution_state"]["execution"]["operation"],
            "restore"
        );
        assert_eq!(
            journal["execution_state"]["execution"]["intent"]["operation_id"],
            prior_restore_id.to_string()
        );
        assert_eq!(
            journal["restore_guard"]["automatic_restore_suppressed"],
            true
        );
        let artifact = aggregate
            .join("runs")
            .join(format!("restore-{prior_restore_id}"));
        let create_run = aggregate
            .join("runs")
            .join(uuid::Uuid::now_v7().to_string());
        fs::create_dir_all(&create_run).unwrap();
        fs::write(create_run.join("keep.log"), "ordinary creation run").unwrap();
        let another_worker = runtime_store
            .join("workers")
            .join(WorkerId::now_v7().to_string())
            .join("runs")
            .join(format!(
                "restore-{}",
                crate::execution::WorkerLifecycleOperationId::new()
            ));
        fs::create_dir_all(&another_worker).unwrap();
        fs::write(another_worker.join("keep.log"), "another Worker").unwrap();
        // Retained authority must have a real Session identity. Loose files in
        // an otherwise uninitialized Session directory are correctly rejected
        // by cold migration discovery, before artifact cleanup can be tested.
        let (retained_session, _, _) =
            write_retained_profile_worker(&runtime_store, &worker.worker_ref);
        assert_eq!(
            crate::retention::aggregate_session_id(&aggregate).unwrap(),
            Some(retained_session)
        );
        let retained_material = persisted_files(&aggregate.join("session"));
        let retained_metadata = fs::read(aggregate.join("metadata.json")).unwrap();
        drop(runtime);
        drop(backend);

        // All backend maps are empty after process restart. The nested journal
        // restore id is not part of StopRequest; artifacts are discovered only
        // below this exact Worker's aggregate, after excluding live resources.
        let profile_base = root.path().join("must-not-launch-current-profile");
        let backend = Arc::new(
            WorkerRuntimeExecutionBackend::new(
                ProfileRuntimeWorkerFactory::new(&profile_base)
                    .with_runtime_store_dir(&runtime_store),
            )
            .unwrap(),
        );
        let restarted =
            EmbeddedRuntime::with_fs_store_and_execution_backend(options.clone(), backend.clone())
                .unwrap();
        assert_eq!(fs::read(&journal_path).unwrap(), journal_before);
        assert!(backend.workers.lock().unwrap().is_empty());
        assert!(backend.pending_restores.lock().unwrap().is_empty());
        assert!(
            backend
                .factory
                .failed_restore_resources
                .lock()
                .unwrap()
                .is_empty()
        );
        // A fresh Stop rotates only the observation fence. It must retain the
        // independent Restore identity and all other canonical material.
        let assert_retained_restore = || {
            let mut observed: serde_json::Value =
                serde_json::from_slice(&fs::read(&journal_path).unwrap()).unwrap();
            observed["restore_guard"]["observation_token"] =
                journal["restore_guard"]["observation_token"].clone();
            assert_eq!(observed, journal);
        };
        let failed = restarted.stop_worker(&worker.worker_ref, None).unwrap_err();
        assert!(
            failed.to_string().contains("unsafe restore artifact"),
            "{failed}"
        );
        assert_retained_restore();
        assert!(artifact.is_file());
        assert!(!profile_base.exists());

        fs::remove_file(&artifact).unwrap();
        fs::create_dir(&artifact).unwrap();
        fs::write(artifact.join("worker.err.log"), "stale restore diagnostics").unwrap();
        let unresolved = restarted.stop_worker(&worker.worker_ref, None).unwrap_err();
        assert!(
            unresolved
                .to_string()
                .contains("map absence is not shutdown proof")
        );
        assert!(!artifact.exists());
        assert_retained_restore();
        assert_eq!(
            persisted_files(&aggregate.join("session")),
            retained_material
        );
        assert_eq!(
            fs::read(aggregate.join("metadata.json")).unwrap(),
            retained_metadata
        );
        assert!(create_run.join("keep.log").is_file());
        assert!(another_worker.join("keep.log").is_file());
        assert!(!profile_base.exists());
        assert!(backend.workers.lock().unwrap().is_empty());
        assert!(restarted.stop_worker(&worker.worker_ref, None).is_err());
    }

    #[tokio::test]
    async fn profile_restore_artifact_failure_retains_failed_session_owner_for_retry() {
        let root = tempfile::tempdir().unwrap();
        let factory =
            ProfileRuntimeWorkerFactory::new(root.path()).with_runtime_store_dir(root.path());
        let worker_ref = WorkerRef::new(WorkerId::now_v7());
        let request = direct_restore_request(worker_ref.clone());
        let run = factory
            .worker_restore_run_dir(&worker_ref, request.operation_id)
            .unwrap();
        fs::create_dir_all(run.parent().unwrap()).unwrap();
        fs::write(&run, "invalid restore artifact").unwrap();
        let sessions = Arc::new(WorkdirSessionRouter::new());
        factory.failed_restore_resources.lock().unwrap().insert(
            worker_ref.clone(),
            FailedRestoreResources {
                operation_id: request.operation_id,
                sessions: vec![Arc::clone(&sessions)],
                candidate_workdir_cleanup: None,
                allocation: None,
                feature_tasks: None,
            },
        );
        assert!(
            factory.cleanup_failed_restore(&request).await.unwrap_err()
                == RuntimeRestoreCleanupFailure::Artifacts
        );
        assert!(
            factory
                .reconcile_stopped_worker(&worker_ref)
                .await
                .unwrap_err()
                .contains("unsafe restore artifact")
        );
        let retained = factory
            .failed_restore_resources
            .lock()
            .unwrap()
            .get(&worker_ref)
            .cloned()
            .unwrap();
        assert_eq!(retained.operation_id, request.operation_id);
        assert!(Arc::ptr_eq(&retained.sessions[0], &sessions));
        fs::remove_file(&run).unwrap();
        fs::create_dir(&run).unwrap();
        fs::write(run.join("worker.out.log"), "stale restore artifact").unwrap();
        factory.reconcile_stopped_worker(&worker_ref).await.unwrap();
        assert!(!run.exists());
        assert!(factory.failed_restore_resources.lock().unwrap().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn stopped_restore_artifact_cleanup_rejects_symlinks_and_noncanonical_names() {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("keep"), "outside authority").unwrap();
        let factory =
            ProfileRuntimeWorkerFactory::new(root.path()).with_runtime_store_dir(root.path());
        let worker_ref = WorkerRef::new(WorkerId::now_v7());
        let run = factory
            .worker_restore_run_dir(
                &worker_ref,
                crate::execution::WorkerLifecycleOperationId::new(),
            )
            .unwrap();
        let runs = run.parent().unwrap();
        fs::create_dir_all(runs).unwrap();
        symlink(outside.path(), &run).unwrap();
        assert!(
            factory
                .stopped_restore_run_dirs(&worker_ref)
                .unwrap_err()
                .contains("unsafe restore artifact")
        );
        fs::remove_file(&run).unwrap();
        fs::create_dir(&run).unwrap();
        symlink(outside.path(), run.join("escaped")).unwrap();
        assert!(factory.stopped_restore_run_dirs(&worker_ref).is_err());
        assert!(run.exists());
        fs::remove_file(run.join("escaped")).unwrap();
        let invalid = runs.join("restore-not-an-operation");
        fs::create_dir(&invalid).unwrap();
        assert!(
            factory
                .stopped_restore_run_dirs(&worker_ref)
                .unwrap_err()
                .contains("invalid restore artifact operation name")
        );
        fs::remove_dir(&invalid).unwrap();
        let noncanonical = runs.join("restore-550E8400-E29B-41D4-A716-446655440000");
        fs::create_dir(&noncanonical).unwrap();
        assert!(
            factory
                .stopped_restore_run_dirs(&worker_ref)
                .unwrap_err()
                .contains("noncanonical restore artifact operation name")
        );
        fs::remove_dir(&noncanonical).unwrap();
        fs::remove_dir(&run).unwrap();
        fs::remove_dir(runs).unwrap();
        symlink(outside.path(), runs).unwrap();
        assert!(
            factory
                .stopped_restore_run_dirs(&worker_ref)
                .unwrap_err()
                .contains("unsafe restore artifact directory")
        );
        assert_eq!(
            fs::read_to_string(outside.path().join("keep")).unwrap(),
            "outside authority"
        );
    }

    #[cfg(feature = "fs-store")]
    include!("worker_backend_restore_failure_tests.rs");
    include!("worker_backend_restore_candidate_tests.rs");
    include!("worker_backend_notify_transport_tests.rs");
    #[cfg(all(feature = "ws-server", feature = "fs-store"))]
    include!("worker_backend_reconnect_tests.rs");

    struct PendingFailureFactory {
        restore_calls: Arc<AtomicUsize>,
        cleanup_calls: Arc<AtomicUsize>,
        cleanup_allowed: Arc<AtomicBool>,
    }

    #[async_trait]
    impl RuntimeWorkerFactory for PendingFailureFactory {
        async fn prepare_restore(
            &self,
            request: WorkerExecutionRestoreRequest,
        ) -> Result<Box<dyn RuntimeRestoreCandidate>, RuntimeRestoreFailure> {
            self.restore_controller(request).await.map(|controller| {
                Box::new(TestRestoreCandidate(Some(controller))) as Box<dyn RuntimeRestoreCandidate>
            })
        }

        async fn spawn_controller(
            &self,
            _request: WorkerExecutionSpawnRequest,
        ) -> Result<RuntimeWorkerController, RuntimeRestoreFailure> {
            panic!("stop must not spawn a Controller")
        }
        async fn restore_controller(
            &self,
            _request: WorkerExecutionRestoreRequest,
        ) -> Result<RuntimeWorkerController, RuntimeRestoreFailure> {
            self.restore_calls.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(50)).await;
            Err(RuntimeRestoreFailure::unproven(
                RuntimeRestoreStage::Reconstruction,
                "injected uncertain restore side effect",
            ))
        }
        async fn cleanup_failed_restore(
            &self,
            _request: &WorkerExecutionRestoreRequest,
        ) -> Result<(), RuntimeRestoreCleanupFailure> {
            self.cleanup_calls.fetch_add(1, Ordering::SeqCst);
            if self.cleanup_allowed.load(Ordering::SeqCst) {
                Ok(())
            } else {
                Err(RuntimeRestoreCleanupFailure::Workdir)
            }
        }
    }

    fn direct_restore_request(worker_ref: WorkerRef) -> WorkerExecutionRestoreRequest {
        WorkerExecutionRestoreRequest {
            source_repair_possible: false,
            operation_id: crate::execution::WorkerLifecycleOperationId::new(),
            request: create_request("pending operation"),
            workspace_scope: None,
            context: test_execution_context(worker_ref.clone()),
            worker_ref,
            previous_workdir_attachments: Vec::new(),
            logical_workdir_attachments: Vec::new(),
            workdir_attachments: BTreeMap::new(),
            deferred_workdir_sessions: BTreeMap::new(),
            deferred_workdir_scope: Arc::new(std::sync::OnceLock::new()),
            config_bundle: None,
        }
    }

    // Backend component seam only: no saved Worker, model, or Controller is
    // constructed. Any accidental preparation/recovery is an immediate failure.
    struct CleanupOnlyFactory {
        cleanup_calls: Arc<AtomicUsize>,
        cleanup_allowed: Arc<AtomicBool>,
        release: Option<Arc<tokio::sync::Notify>>,
    }

    #[async_trait]
    impl RuntimeWorkerFactory for CleanupOnlyFactory {
        async fn spawn_controller(
            &self,
            _: WorkerExecutionSpawnRequest,
        ) -> Result<RuntimeWorkerController, RuntimeRestoreFailure> {
            panic!("reclaim must not spawn")
        }

        async fn preflight_restore(
            &self,
            _: &WorkerExecutionRestoreRequest,
        ) -> Result<(), RuntimeRestoreFailure> {
            panic!("reclaim must not preflight preparation")
        }

        async fn recover_restore_source(
            &self,
            _: &WorkerExecutionRestoreRequest,
        ) -> Result<bool, RuntimeRestoreFailure> {
            panic!("reclaim must not repair canonical source")
        }

        async fn prepare_restore(
            &self,
            _: WorkerExecutionRestoreRequest,
        ) -> Result<Box<dyn RuntimeRestoreCandidate>, RuntimeRestoreFailure> {
            panic!("reclaim must not prepare")
        }

        async fn cleanup_failed_restore(
            &self,
            _: &WorkerExecutionRestoreRequest,
        ) -> Result<(), RuntimeRestoreCleanupFailure> {
            if self.cleanup_calls.fetch_add(1, Ordering::SeqCst) == 0 {
                if let Some(release) = &self.release {
                    release.notified().await;
                }
            }
            if self.cleanup_allowed.load(Ordering::SeqCst) {
                Ok(())
            } else {
                Err(RuntimeRestoreCleanupFailure::Workdir)
            }
        }

        async fn reconcile_stopped_worker(&self, _: &WorkerRef) -> Result<(), String> {
            panic!("reclaim must not clean all Worker operations through Stop")
        }
    }

    #[test]
    fn cold_reclaim_retries_cleanup_only_and_keeps_cleaned_receipt_idempotent() {
        use crate::execution::RestoreRecoveryDisposition as D;
        let cleanup_calls = Arc::new(AtomicUsize::new(0));
        let cleanup_allowed = Arc::new(AtomicBool::new(false));
        let backend = WorkerRuntimeExecutionBackend::new(CleanupOnlyFactory {
            cleanup_calls: cleanup_calls.clone(),
            cleanup_allowed: cleanup_allowed.clone(),
            release: None,
        })
        .unwrap();
        let request = direct_restore_request(WorkerRef::new(WorkerId::now_v7()));
        let worker_ref = &request.worker_ref;
        assert_eq!(
            backend.restore_recovery_disposition(request.operation_id, worker_ref),
            Some(D::Absent)
        );
        assert!(matches!(
            backend.reclaim_uncommitted_restore(request.clone()),
            WorkerExecutionSpawnResult::ReconciliationRequired { .. }
        ));
        let owner = backend.pending_restore(worker_ref).unwrap().unwrap();
        assert!(owner.cleanup_only);
        assert_eq!(cleanup_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            backend.restore_recovery_disposition(request.operation_id, worker_ref),
            Some(D::Reclaim)
        );
        // Wrong operation and changed authority must not replace or retry it.
        let mut different = request.clone();
        different.operation_id = crate::execution::WorkerLifecycleOperationId::new();
        assert!(matches!(
            backend.reclaim_uncommitted_restore(different),
            WorkerExecutionSpawnResult::ReconciliationRequired { .. }
        ));
        let mut mismatched = request.clone();
        mismatched.request = create_request("changed cleanup authority");
        assert!(matches!(
            backend.reclaim_uncommitted_restore(mismatched),
            WorkerExecutionSpawnResult::ReconciliationRequired { .. }
        ));
        assert!(Arc::ptr_eq(
            &owner,
            &backend.pending_restore(worker_ref).unwrap().unwrap()
        ));
        // Erroneous generic callers cannot reconstruct, activate, or substitute
        // in-process candidate discard for cold cleanup.
        assert!(matches!(
            backend.restore_worker(request.clone()),
            WorkerExecutionSpawnResult::ReconciliationRequired { .. }
        ));
        assert!(
            backend
                .activate_restored_worker(request.operation_id, worker_ref)
                .is_err()
        );
        assert!(matches!(
            backend.discard_uncommitted_restore(request.operation_id, worker_ref),
            WorkerExecutionSpawnResult::ReconciliationRequired { .. }
        ));
        assert_eq!(cleanup_calls.load(Ordering::SeqCst), 1);
        cleanup_allowed.store(true, Ordering::SeqCst);
        assert!(matches!(
            backend.reclaim_uncommitted_restore(request.clone()),
            WorkerExecutionSpawnResult::RolledBack(_)
        ));
        assert!(backend.pending_restore(worker_ref).unwrap().is_none());
        assert!(matches!(
            backend.reclaim_uncommitted_restore(request.clone()),
            WorkerExecutionSpawnResult::RolledBack(_)
        ));
        assert!(matches!(
            backend.restore_worker(request),
            WorkerExecutionSpawnResult::RolledBack(_)
        ));
        assert_eq!(cleanup_calls.load(Ordering::SeqCst), 2);
        assert!(backend.workers.lock().unwrap().is_empty());
    }

    #[test]
    fn cold_reclaim_preserves_possible_effects_without_repreparing() {
        use crate::execution::RestoreRecoveryDisposition as D;
        let cleanup_calls = Arc::new(AtomicUsize::new(0));
        let backend = WorkerRuntimeExecutionBackend::new(CleanupOnlyFactory {
            cleanup_calls: cleanup_calls.clone(),
            cleanup_allowed: Arc::new(AtomicBool::new(true)),
            release: None,
        })
        .unwrap();
        let mut request = direct_restore_request(WorkerRef::new(WorkerId::now_v7()));
        request.source_repair_possible = true;
        for _ in 0..2 {
            assert!(matches!(
                backend.reclaim_uncommitted_restore(request.clone()),
                WorkerExecutionSpawnResult::ReconciliationRequired { .. }
            ));
        }
        let owner = backend
            .pending_restore(&request.worker_ref)
            .unwrap()
            .unwrap();
        assert!(owner.cleanup_only);
        let retained = owner.result.lock().unwrap();
        let failure = retained.as_ref().unwrap().as_ref().err().unwrap();
        assert!(failure.durable_effects_possible);
        assert_eq!(failure.cleanup, RuntimeRestoreCleanup::Confirmed);
        drop(retained);
        // Even an internal retry with the wrong resume flag cannot prepare.
        backend.retry_pending_restore_cleanup(&owner, true).unwrap();
        assert!(owner.task.try_lock().unwrap().is_none());
        assert!(
            backend
                .completed_restore_failure(request.operation_id, &request.worker_ref)
                .is_none()
        );
        assert_eq!(
            backend.restore_recovery_disposition(request.operation_id, &request.worker_ref),
            Some(D::Reclaim)
        );
        assert!(matches!(
            backend.reconcile_restore(request.clone()),
            WorkerExecutionSpawnResult::ReconciliationRequired { .. }
        ));
        assert!(
            backend
                .activate_restored_worker(request.operation_id, &request.worker_ref)
                .is_err()
        );
        assert_eq!(cleanup_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn cold_reclaim_timeout_retains_same_task_and_notifies_before_cleanup_retry() {
        use crate::execution::RestoreRecoveryDisposition as D;
        let cleanup_calls = Arc::new(AtomicUsize::new(0));
        let cleanup_allowed = Arc::new(AtomicBool::new(false));
        let release = Arc::new(tokio::sync::Notify::new());
        let mut backend = WorkerRuntimeExecutionBackend::new(CleanupOnlyFactory {
            cleanup_calls: cleanup_calls.clone(),
            cleanup_allowed: cleanup_allowed.clone(),
            release: Some(release.clone()),
        })
        .unwrap()
        .with_spawn_restore_timeout(Duration::from_millis(1));
        let mut request = direct_restore_request(WorkerRef::new(WorkerId::now_v7()));
        let (progress, progressed) = mpsc::channel();
        request.context = request
            .context
            .with_restore_progress(Arc::new(move |operation| {
                let _ = progress.send(operation);
            }));
        assert!(matches!(
            backend.reclaim_uncommitted_restore(request.clone()),
            WorkerExecutionSpawnResult::ReconciliationRequired { .. }
        ));
        let owner = backend
            .pending_restore(&request.worker_ref)
            .unwrap()
            .unwrap();
        let task_id = owner.task.try_lock().unwrap().as_ref().unwrap().id();
        assert_eq!(
            backend.restore_recovery_disposition(request.operation_id, &request.worker_ref),
            Some(D::InFlight)
        );
        assert!(matches!(
            backend.reclaim_uncommitted_restore(request.clone()),
            WorkerExecutionSpawnResult::ReconciliationRequired { .. }
        ));
        assert!(Arc::ptr_eq(
            &owner,
            &backend
                .pending_restore(&request.worker_ref)
                .unwrap()
                .unwrap()
        ));
        assert_eq!(
            owner.task.try_lock().unwrap().as_ref().unwrap().id(),
            task_id
        );
        release.notify_one();
        assert_eq!(
            progressed.recv_timeout(Duration::from_secs(5)).unwrap(),
            request.operation_id
        );
        backend
            .wait_pending_restore(&owner, Duration::from_secs(5))
            .unwrap();
        assert!(owner.task.try_lock().unwrap().is_none());
        assert_eq!(cleanup_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            backend.restore_recovery_disposition(request.operation_id, &request.worker_ref),
            Some(D::Reclaim)
        );
        backend.spawn_restore_timeout = Duration::from_secs(5);
        cleanup_allowed.store(true, Ordering::SeqCst);
        assert!(matches!(
            backend.reclaim_uncommitted_restore(request.clone()),
            WorkerExecutionSpawnResult::RolledBack(_)
        ));
        assert_eq!(
            progressed.recv_timeout(Duration::from_secs(5)).unwrap(),
            request.operation_id
        );
        assert_eq!(cleanup_calls.load(Ordering::SeqCst), 2);
        assert!(backend.workers.lock().unwrap().is_empty());
    }

    #[test]
    fn cold_reclaim_refuses_existing_candidate_owner_even_for_same_operation() {
        let backend = WorkerRuntimeExecutionBackend::new(CleanupOnlyFactory {
            cleanup_calls: Arc::new(AtomicUsize::new(0)),
            cleanup_allowed: Arc::new(AtomicBool::new(true)),
            release: None,
        })
        .unwrap();
        let request = direct_restore_request(WorkerRef::new(WorkerId::now_v7()));
        let owner = Arc::new(PendingRuntimeRestore {
            execution_id: uuid::Uuid::now_v7(),
            request: request.clone(),
            attempt_request: Mutex::new(None),
            cleanup_only: false,
            task: tokio::sync::Mutex::new(None),
            task_in_flight: AtomicBool::new(false),
            result: Mutex::new(None),
            activated: Mutex::new(None),
            activation_started: AtomicBool::new(false),
            discard_started: AtomicBool::new(false),
            discard_result: Mutex::new(None),
            failure: Mutex::new(None),
        });
        backend
            .pending_restores
            .lock()
            .unwrap()
            .insert(request.worker_ref.clone(), owner.clone());
        assert!(matches!(
            backend.reclaim_uncommitted_restore(request.clone()),
            WorkerExecutionSpawnResult::ReconciliationRequired { .. }
        ));
        assert!(Arc::ptr_eq(
            &owner,
            &backend
                .pending_restore(&request.worker_ref)
                .unwrap()
                .unwrap()
        ));
        assert_eq!(backend.factory.cleanup_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn absent_execution_stop_reconciles_pending_restore_cleanup_without_launching() {
        let restore_calls = Arc::new(AtomicUsize::new(0));
        let cleanup_calls = Arc::new(AtomicUsize::new(0));
        let cleanup_allowed = Arc::new(AtomicBool::new(false));
        let backend = WorkerRuntimeExecutionBackend::new(PendingFailureFactory {
            restore_calls: Arc::clone(&restore_calls),
            cleanup_calls: Arc::clone(&cleanup_calls),
            cleanup_allowed: Arc::clone(&cleanup_allowed),
        })
        .unwrap()
        .with_spawn_restore_timeout(Duration::from_millis(1));
        let worker_ref = WorkerRef::new(WorkerId::now_v7());
        let request = direct_restore_request(worker_ref.clone());
        let operation_id = request.operation_id;
        assert!(matches!(
            backend.restore_worker(request.clone()),
            WorkerExecutionSpawnResult::ReconciliationRequired { .. }
        ));
        assert!(backend.workers.lock().unwrap().is_empty());
        assert_eq!(
            backend
                .pending_restore(&worker_ref)
                .unwrap()
                .unwrap()
                .request
                .operation_id,
            operation_id
        );
        // Same operation must await/reuse the original future, never start again.
        assert!(matches!(
            backend.reconcile_restore(request.clone()),
            WorkerExecutionSpawnResult::ReconciliationRequired { .. }
        ));
        let pending = backend.preflight_restore(&request).unwrap_err();
        assert_eq!(
            pending.outcome,
            crate::execution::WorkerExecutionOutcome::Busy
        );
        assert!(
            pending.worker_state.is_none(),
            "pending resources must not attest AlreadyConnected"
        );
        let stop = WorkerExecutionStopRequest {
            operation_id: crate::execution::WorkerLifecycleOperationId::new(),
            worker_ref: worker_ref.clone(),
        };
        let failed = backend.stop_worker_operation(stop.clone());
        assert_eq!(
            failed.outcome,
            crate::execution::WorkerExecutionOutcome::Errored
        );
        assert!(failed.message.unwrap().contains("Workdir"));
        assert_eq!(
            backend
                .pending_restore(&worker_ref)
                .unwrap()
                .unwrap()
                .request
                .operation_id,
            operation_id
        );
        cleanup_allowed.store(true, Ordering::SeqCst);
        let cleaned = backend.stop_worker_operation(stop.clone());
        assert!(cleaned.is_accepted(), "{cleaned:?}");
        assert_eq!(cleaned.startup_failure, failed.startup_failure);
        assert_eq!(cleaned.secondary_failures, failed.secondary_failures);
        assert_eq!(
            cleaned.startup_failure_persistence,
            failed.startup_failure_persistence
        );
        assert!(cleaned.startup_resources.is_some());
        let termination = cleaned.termination.as_ref().unwrap();
        assert_eq!(
            termination.scope,
            crate::execution::WorkerExecutionTerminationScope::UnpublishedStartupCandidate
        );
        assert!(termination.confirms_scope_shutdown(&worker_ref, stop.operation_id));
        assert!(backend.pending_restore(&worker_ref).unwrap().is_none());
        assert!(
            backend.stop_worker_operation(stop).is_accepted(),
            "cleanup then catalog-commit retry must converge"
        );
        assert_eq!(restore_calls.load(Ordering::SeqCst), 1);
        assert_eq!(cleanup_calls.load(Ordering::SeqCst), 3);
    }

    struct LateSpawnFactory {
        inner: MockFactory,
        spawns: Arc<AtomicUsize>,
        release: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl RuntimeWorkerFactory for LateSpawnFactory {
        async fn spawn_controller(
            &self,
            request: WorkerExecutionSpawnRequest,
        ) -> Result<RuntimeWorkerController, RuntimeRestoreFailure> {
            self.spawns.fetch_add(1, Ordering::SeqCst);
            self.release.notified().await;
            self.inner.spawn_controller(request).await
        }

        async fn prepare_restore(
            &self,
            request: WorkerExecutionRestoreRequest,
        ) -> Result<Box<dyn RuntimeRestoreCandidate>, RuntimeRestoreFailure> {
            self.inner.prepare_restore(request).await
        }
    }

    #[test]
    fn fresh_spawn_timeout_retains_factory_and_late_controller_until_bound_stop_joins() {
        let root = tempfile::tempdir().unwrap();
        let spawns = Arc::new(AtomicUsize::new(0));
        let release = Arc::new(tokio::sync::Notify::new());
        let backend = WorkerRuntimeExecutionBackend::new(LateSpawnFactory {
            inner: MockFactory {
                client: MockClient::sequential(vec![]),
                runtime_base: root.path().join("runtime"),
                cwd: root.path().to_path_buf(),
                store_dir: root.path().join("sessions"),
                worker_metadata_dir: root.path().join("workers"),
                observed_cwds: Arc::new(Mutex::new(Vec::new())),
                observed_workspace_clients: Arc::new(Mutex::new(Vec::new())),
            },
            spawns: spawns.clone(),
            release: release.clone(),
        })
        .unwrap()
        .with_spawn_restore_timeout(Duration::from_millis(1));
        let worker_ref = WorkerRef::new(WorkerId::now_v7());
        let request = WorkerExecutionSpawnRequest {
            worker_ref: worker_ref.clone(),
            request: create_request("late fresh Controller"),
            workspace_scope: None,
            context: test_execution_context(worker_ref.clone()),
            workdir_attachments: BTreeMap::new(),
            config_bundle: None,
        };
        assert!(matches!(
            backend.spawn_worker(request),
            WorkerExecutionSpawnResult::ReconciliationRequired { .. }
        ));
        assert!(
            backend
                .pending_spawns
                .lock()
                .unwrap()
                .contains_key(&worker_ref)
        );
        assert!(backend.workers.lock().unwrap().is_empty());
        assert!(backend.termination_receipt(&worker_ref).unwrap().is_none());
        release.notify_one();
        let stop = WorkerExecutionStopRequest {
            worker_ref: worker_ref.clone(),
            operation_id: crate::execution::WorkerLifecycleOperationId::new(),
        };
        let result = backend.stop_worker_operation(stop.clone());
        assert!(result.is_accepted(), "{result:?}");
        let termination = result.termination.unwrap();
        assert!(termination.confirms_scope_shutdown(&worker_ref, stop.operation_id));
        assert_eq!(
            backend.termination_receipt(&worker_ref).unwrap(),
            Some(termination.clone())
        );
        assert_eq!(spawns.load(Ordering::SeqCst), 1);
        assert!(backend.pending_spawns.lock().unwrap().is_empty());
        assert!(backend.workers.lock().unwrap().is_empty());
        let replay = backend.stop_worker_operation(stop);
        assert_eq!(replay.termination, Some(termination));
        let unrelated = backend.stop_worker_operation(WorkerExecutionStopRequest {
            worker_ref,
            operation_id: crate::execution::WorkerLifecycleOperationId::new(),
        });
        assert!(!unrelated.is_accepted());
        assert!(unrelated.termination.is_none());
    }

    struct LateControllerFactory {
        inner: MockFactory,
        restores: Arc<AtomicUsize>,
        release: Arc<tokio::sync::Notify>,
        actual_handles: Arc<Mutex<Vec<WorkerHandle>>>,
    }

    #[async_trait]
    impl RuntimeWorkerFactory for LateControllerFactory {
        async fn prepare_restore(
            &self,
            request: WorkerExecutionRestoreRequest,
        ) -> Result<Box<dyn RuntimeRestoreCandidate>, RuntimeRestoreFailure> {
            self.restore_controller(request).await.map(|controller| {
                Box::new(TestRestoreCandidate(Some(controller))) as Box<dyn RuntimeRestoreCandidate>
            })
        }

        async fn spawn_controller(
            &self,
            request: WorkerExecutionSpawnRequest,
        ) -> Result<RuntimeWorkerController, RuntimeRestoreFailure> {
            self.inner.spawn_controller(request).await
        }
        async fn restore_controller(
            &self,
            request: WorkerExecutionRestoreRequest,
        ) -> Result<RuntimeWorkerController, RuntimeRestoreFailure> {
            let first = self.restores.fetch_add(1, Ordering::SeqCst) == 0;
            if first {
                self.release.notified().await;
            }
            let controller = self.inner.restore_controller(request).await?;
            self.actual_handles
                .lock()
                .unwrap()
                .push(controller.handle.clone());
            Ok(controller)
        }
    }

    #[test]
    fn stop_joins_late_restore_controller_and_old_methods_do_not_follow_new_execution() {
        let root = tempfile::tempdir().unwrap();
        let restores = Arc::new(AtomicUsize::new(0));
        let release = Arc::new(tokio::sync::Notify::new());
        let actual_handles = Arc::new(Mutex::new(Vec::new()));
        let backend = WorkerRuntimeExecutionBackend::new(LateControllerFactory {
            inner: MockFactory {
                client: MockClient::sequential(vec![]),
                runtime_base: root.path().join("runtime"),
                cwd: root.path().to_path_buf(),
                store_dir: root.path().join("sessions"),
                worker_metadata_dir: root.path().join("workers"),
                observed_cwds: Arc::new(Mutex::new(Vec::new())),
                observed_workspace_clients: Arc::new(Mutex::new(Vec::new())),
            },
            restores: Arc::clone(&restores),
            release: Arc::clone(&release),
            actual_handles: Arc::clone(&actual_handles),
        })
        .unwrap()
        .with_spawn_restore_timeout(Duration::from_millis(1));
        let worker_ref = WorkerRef::new(WorkerId::now_v7());
        assert!(matches!(
            backend.restore_worker(direct_restore_request(worker_ref.clone())),
            WorkerExecutionSpawnResult::ReconciliationRequired { .. }
        ));
        assert!(backend.workers.lock().unwrap().is_empty());
        release.notify_one();
        let stopped = backend.stop_worker_operation(WorkerExecutionStopRequest {
            worker_ref: worker_ref.clone(),
            operation_id: crate::execution::WorkerLifecycleOperationId::new(),
        });
        assert!(stopped.is_accepted(), "{stopped:?}");
        assert!(backend.termination_receipt(&worker_ref).unwrap().is_some());
        assert_eq!(
            restores.load(Ordering::SeqCst),
            1,
            "stop must await, not relaunch"
        );
        assert!(backend.workers.lock().unwrap().is_empty());
        assert!(backend.pending_restore(&worker_ref).unwrap().is_none());
        #[cfg(feature = "ws-server")]
        assert!(backend.worker_snapshot(&worker_ref).is_none());
        let old_handle = actual_handles.lock().unwrap()[0].clone();
        // Restore the same identity, but long-lived consumers keep the actual
        // old Controller transport rather than acquiring a WorkerRef token.
        let mut backend = backend;
        backend.spawn_restore_timeout = Duration::from_secs(5);
        assert!(matches!(
            backend.restore_worker(direct_restore_request(worker_ref.clone())),
            WorkerExecutionSpawnResult::Connected { .. }
        ));
        assert!(
            backend.termination_receipt(&worker_ref).unwrap().is_none(),
            "the replacement Controller must not reuse its predecessor's termination"
        );
        let old_send = backend.run_on_adapter_runtime(async move {
            old_handle
                .send(Method::ListWorkers)
                .await
                .map_err(|error| error.to_string())
        });
        assert!(
            old_send.is_err(),
            "old protocol transport must stay closed after restore"
        );
        assert_eq!(restores.load(Ordering::SeqCst), 2);
        let second = backend.stop_worker_operation(WorkerExecutionStopRequest {
            worker_ref: worker_ref.clone(),
            operation_id: crate::execution::WorkerLifecycleOperationId::new(),
        });
        assert!(second.is_accepted(), "{second:?}");
        let retained = backend.termination_receipt(&worker_ref).unwrap().unwrap();
        assert_ne!(
            retained.execution_id,
            stopped.termination.unwrap().execution_id
        );
        #[cfg(feature = "ws-server")]
        assert!(backend.worker_snapshot(&worker_ref).is_none());
    }

    #[test]
    fn connected_protocol_admission_timeout_joins_pending_send_before_capacity_reopens() {
        // This is the adapter's cancellation/join policy boundary used by the
        // captured protocol endpoint, not an execution-side-effect rollback.
        let backend = WorkerRuntimeExecutionBackend::new(FailingFactory).unwrap();
        let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
        sender.try_send(Method::ListPendingSubmissions).unwrap();
        let dropped = Arc::new(AtomicBool::new(false));
        struct PendingSendDrop(Arc<AtomicBool>);
        impl Drop for PendingSendDrop {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let owned = PendingSendDrop(dropped.clone());
        let error = backend
            .run_cancellable_on_adapter_runtime(Duration::from_millis(5), async move {
                let _owned = owned;
                sender
                    .send(Method::ListWorkers)
                    .await
                    .map_err(|error| error.to_string())
            })
            .unwrap_err();
        assert!(error.contains("was cancelled"), "{error}");
        assert!(
            dropped.load(Ordering::SeqCst),
            "must join task cancellation before returning"
        );
        assert!(matches!(
            receiver.try_recv(),
            Ok(Method::ListPendingSubmissions)
        ));
        assert!(
            matches!(
                receiver.try_recv(),
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected)
            ),
            "timeout must not leave an admission task capable of a late send"
        );
    }

    #[test]
    #[cfg(feature = "ws-server")]
    #[serial_test::serial(worker_allocation)]
    fn receipt_reconciliation_reads_worker_receipts_without_appending_or_activating_input() {
        // Real Runtime adapter + Controller + pending receipt storage. Only the
        // model stream is gated so queries cannot race unrelated history appends.
        for explicit_segments in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let started = Arc::new(tokio::sync::Notify::new());
            let release = Arc::new(tokio::sync::Notify::new());
            let client = MockClient::sequential(vec![MockResponse::Gated {
                started: started.clone(),
                release: release.clone(),
                events: simple_text_events(),
            }]);
            let calls = client.call_count.clone();
            let backend = Arc::new(
                WorkerRuntimeExecutionBackend::new(MockFactory {
                    client,
                    runtime_base: root.path().join("runtime"),
                    cwd: root.path().to_path_buf(),
                    store_dir: root.path().join("sessions"),
                    worker_metadata_dir: root.path().join("workers"),
                    observed_cwds: Arc::new(Mutex::new(Vec::new())),
                    observed_workspace_clients: Arc::new(Mutex::new(Vec::new())),
                })
                .unwrap(),
            );
            let runtime =
                EmbeddedRuntime::with_execution_backend(RuntimeOptions::default(), backend.clone())
                    .unwrap();
            runtime.store_config_bundle(test_bundle()).unwrap();
            let detail = runtime
                .create_worker(create_request("read-only receipt"))
                .unwrap();
            let handle = backend.get_execution(&detail.worker_ref).unwrap().0;
            let session = || match handle.snapshot_event() {
                Event::Snapshot { session, .. } => session,
                _ => unreachable!("Controller full snapshot"),
            };
            let mut input = WorkerInput::user("  fallback text  ");
            input.kind = WorkerInputKind::UserIfIdle;
            input.submission_request_id = Some("receipt-query".into());
            if explicit_segments {
                input.segments = Some(vec![Segment::text("  explicit text  ")]);
            }
            let before = session();
            let missing = backend.reconcile_submission(&detail.worker_ref, input.clone());
            assert_eq!(
                missing.outcome,
                crate::execution::WorkerExecutionOutcome::Errored
            );
            assert!(missing.submission.is_none());
            assert!(missing.termination.is_none());
            assert_eq!(session(), before);
            assert_eq!(calls.load(Ordering::SeqCst), 0);

            let accepted = backend.dispatch_input(&detail.worker_ref, input.clone());
            assert!(accepted.is_accepted(), "{accepted:?}");
            backend
                .run_on_adapter_runtime(async move {
                    tokio::time::timeout(Duration::from_secs(5), started.notified())
                        .await
                        .map_err(|_| "model stream did not reach query gate".to_string())
                })
                .unwrap();
            let before = session();
            let entries_before = handle.committed_entries();
            let original = accepted.submission.clone().unwrap();
            assert_eq!(original.outcome, protocol::SubmissionOutcome::Accepted);
            let retained = backend.workers.lock().unwrap()[&detail.worker_ref]
                .tasks
                .submissions
                .clone();
            assert_eq!(*retained.lock().unwrap(), vec![original.clone()]);
            let found = backend.reconcile_submission(&detail.worker_ref, input.clone());
            assert!(found.is_accepted(), "{found:?}");
            let mut committed = original.clone();
            committed.outcome = protocol::SubmissionOutcome::InputCommitted;
            assert_eq!(found.submission, Some(committed.clone()));
            assert_eq!(
                before.pending_submissions.outcomes,
                vec![protocol::SubmissionOutcomeSummary {
                    submission_request_id: committed.submission_request_id.clone(),
                    submission_id: committed.submission_id.clone(),
                    outcome: committed.outcome,
                }]
            );
            assert_eq!(*retained.lock().unwrap(), vec![original]);
            assert_eq!(
                serde_json::to_value(handle.committed_entries()).unwrap(),
                serde_json::to_value(&entries_before).unwrap()
            );
            assert_eq!(found.execution_id, accepted.execution_id);
            assert!(found.termination.is_none());

            let mut conflicting = input.clone();
            conflicting.segments = Some(vec![Segment::text("different payload")]);
            let conflict = backend.reconcile_submission(&detail.worker_ref, conflicting);
            assert_eq!(
                conflict.outcome,
                crate::execution::WorkerExecutionOutcome::Errored
            );
            assert!(conflict.submission.is_none());
            let mut missing_input = input;
            missing_input.submission_request_id = Some("absent-request".into());
            let missing = backend.reconcile_submission(&detail.worker_ref, missing_input);
            assert_eq!(
                missing.outcome,
                crate::execution::WorkerExecutionOutcome::Errored
            );
            assert!(missing.submission.is_none());
            assert_eq!(session(), before);
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            runtime.stop_worker(&detail.worker_ref, None).unwrap();
        }
    }

    #[test]
    fn absent_execution_has_typed_input_rejection_but_no_stop_evidence() {
        let backend = WorkerRuntimeExecutionBackend::new(FailingFactory).unwrap();
        let worker_ref = WorkerRef::new(WorkerId::now_v7());
        let rejected = backend.dispatch_input(&worker_ref, WorkerInput::user("input"));
        assert_eq!(rejected.operation, WorkerExecutionOperation::Input);
        assert_eq!(
            rejected.outcome,
            crate::execution::WorkerExecutionOutcome::Rejected
        );
        assert!(rejected.message.unwrap().contains("live Worker execution"));
        let stopped = backend.stop_worker(&worker_ref);
        assert!(!stopped.is_accepted());
        assert!(stopped.termination.is_none());
        assert!(backend.workers.lock().unwrap().is_empty());
    }

    #[test]
    fn poisoned_pending_resources_are_not_absence_evidence_for_stop() {
        let backend = WorkerRuntimeExecutionBackend::new(FailingFactory).unwrap();
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = backend.pending_restores.lock().unwrap();
            panic!("injected resource registry poison");
        }));
        let stopped = backend.stop_worker(&WorkerRef::new(WorkerId::now_v7()));
        assert_eq!(
            stopped.outcome,
            crate::execution::WorkerExecutionOutcome::Errored
        );
        assert!(
            stopped
                .message
                .unwrap()
                .contains("pending restore resources lock is poisoned")
        );
    }

    #[test]
    fn adapter_runtime_reports_task_panic() {
        let backend = WorkerRuntimeExecutionBackend::new(FailingFactory).unwrap();

        let error = backend
            .run_on_adapter_runtime(async {
                panic!("adapter boom");
                #[allow(unreachable_code)]
                Ok::<(), String>(())
            })
            .unwrap_err();

        assert!(error.contains("worker adapter task failed"));
        assert!(error.contains("adapter boom") || error.contains("panicked"));
    }

    fn create_clean_repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init"]);
        git(
            dir.path(),
            &["config", "user.email", "test@example.invalid"],
        );
        git(dir.path(), &["config", "user.name", "Yoi Test"]);
        fs::write(dir.path().join("README.md"), "clean\n").unwrap();
        git(dir.path(), &["add", "README.md"]);
        git(dir.path(), &["commit", "-m", "init"]);
        dir
    }

    fn working_directory_request(repo: &std::path::Path) -> WorkingDirectoryRequest {
        WorkingDirectoryRequest {
            repository: WorkingDirectoryRepository {
                id: "repo-main".to_string(),
                provider: "git".to_string(),
                source: server_api::RepositorySource {
                    kind: server_api::RepositorySourceKind::LocalPath,
                    uri: repo.display().to_string(),
                },
                source_fingerprint: "sha256:test".to_string(),
                selector: Some(RepositorySelector::from("HEAD")),
            },
            display_name: None,
            materializer: MaterializerKind::RuntimeGitClone,
            backend_workdir_id: None,
            materialization: None,
        }
    }

    fn materialized_clone_root(
        runtime_base: &std::path::Path,
        working_directory_id: &str,
    ) -> PathBuf {
        runtime_base.join(working_directory_id).join("checkout")
    }

    #[tokio::test]
    async fn runtime_provider_projects_only_explicit_live_canonical_grants() {
        let hub = Arc::new(RuntimeWorkerObservationHub::default());
        let worker_id = crate::identity::WorkerId::from_legacy_u64(7);
        let worker_ref = WorkerRef::new(worker_id);
        let root = tempfile::tempdir().unwrap();
        let factory = MockFactory {
            client: MockClient::new(vec![]),
            runtime_base: root.path().join("control"),
            cwd: root.path().to_path_buf(),
            store_dir: root.path().join("sessions"),
            worker_metadata_dir: root.path().join("metadata"),
            observed_cwds: Arc::default(),
            observed_workspace_clients: Arc::default(),
        };
        let mut request = create_request("peer-worker");
        request.worker_id = worker_id;
        let controller = factory
            .spawn_controller(WorkerExecutionSpawnRequest {
                worker_ref: worker_ref.clone(),
                request,
                workspace_scope: None,
                context: test_execution_context(worker_ref.clone()),
                workdir_attachments: BTreeMap::new(),
                config_bundle: None,
            })
            .await
            .unwrap();
        hub.register(worker_ref, Some("workspace-1".into()), &controller.handle)
            .unwrap();
        let grant = crate::identity::RuntimeWorkerRef::new("runtime-1", worker_id.to_string());
        let provider = RuntimeGrantedWorkerObservationProvider {
            runtime_id: "runtime-1".to_string(),
            workspace_id: "workspace-1".to_string(),
            grants: std::collections::HashSet::from([grant.clone()]),
            hub: hub.clone(),
        };

        let listed = provider.list_worker_sessions().await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(
            listed[0].subject,
            WorkerObservationSubjectRef::RuntimeWorker {
                runtime_id: "runtime-1".to_string(),
                worker_id: worker_id.to_string(),
            }
        );
        // The production grant/provider/projection connection reads a persisted
        // fixture mirror larger than the legacy portable export envelope.
        let fixture = session_store::FsStore::new(root.path().join("observation-fixture")).unwrap();
        let fixture_session = session_store::new_session_id();
        let fixture_segment = session_store::new_segment_id();
        let mut log = vec![session_store::LogEntry::AnnotatedSegmentStart {
            ts: 0,
            session_id: fixture_session,
            system_prompt: None,
            config: Default::default(),
            history: Vec::new(),
            forked_from: None,
            compacted_from: None,
        }];
        for label in ["OLD_PEER_PROOF", "MIDDLE_PEER_PROOF", "CURRENT_PEER_PROOF"] {
            log.push(session_store::LogEntry::AnnotatedAssistantItem {
                ts: 1,
                entry: session_store::LoggedHistoryEntry {
                    item: agen::Item::user_message(format!(
                        "{label} {}",
                        "x".repeat(6 * 1024 * 1024)
                    ))
                    .into(),
                    metadata: session_store::LoggedSessionHistoryMetadata {
                        entry_id: session_store::LoggedSessionHistoryEntryId::new(),
                        origin: session_store::LoggedSessionHistoryOrigin::LocalHumanInput,
                        input_metadata: None,
                        derivation: None,
                    },
                },
            });
        }
        session_store::Store::create_segment(&fixture, fixture_session, fixture_segment, &log)
            .unwrap();
        controller.handle.sink.reset_with_initial_entries(
            session_store::Store::read_all(&fixture, fixture_session, fixture_segment).unwrap(),
        );
        let observed = provider
            .capture_worker_session(&listed[0].subject)
            .await
            .expect("granted live peer should be capturable");
        let capture = session_store::capture::SessionCapture::from_session_snapshot(
            "peer-scope",
            observed.segment_id,
            observed.session,
        )
        .unwrap();
        assert!(matches!(
            capture.encode(Default::default()),
            Err(session_store::capture::CaptureError::ResourceLimit {
                dimension: "encoded_bytes",
                ..
            })
        ));
        for query in ["OLD_PEER_PROOF", "CURRENT_PEER_PROOF"] {
            let hits = capture
                .search_checked(&session_store::capture::SearchOptions {
                    query: query.into(),
                    ..Default::default()
                })
                .unwrap();
            assert_eq!(hits.len(), 1);
            let read = capture
                .read_checked(
                    session_store::capture::ReadSelector::Id(hits[0].id.as_str()),
                    session_store::capture::ReadOptions {
                        max_bytes: 256,
                        ..Default::default()
                    },
                )
                .unwrap();
            assert!(read.entries[0].text.contains(query));
            assert!(read.truncated);
        }
        assert!(
            capture
                .slice(
                    session_store::capture::CapturePurpose::Observation,
                    None,
                    2,
                    2048
                )
                .unwrap()
                .encoded_len()
                <= 2048
        );

        let hidden = provider
            .capture_worker_session(&WorkerObservationSubjectRef::RuntimeWorker {
                runtime_id: "runtime-1".to_string(),
                worker_id: "8".to_string(),
            })
            .await
            .unwrap_err();
        assert!(matches!(hidden, WorkerObservationError::NotFound));

        let cross_workspace = RuntimeGrantedWorkerObservationProvider {
            runtime_id: "runtime-1".to_string(),
            workspace_id: "workspace-2".to_string(),
            grants: std::collections::HashSet::from([grant]),
            hub: hub.clone(),
        };
        assert!(
            cross_workspace
                .list_worker_sessions()
                .await
                .unwrap()
                .is_empty()
        );
        let hidden = cross_workspace
            .capture_worker_session(&listed[0].subject)
            .await
            .unwrap_err();
        assert!(matches!(hidden, WorkerObservationError::NotFound));

        shutdown_profile_controller(controller).await;
        assert!(provider.list_worker_sessions().await.unwrap().is_empty());
    }

    #[test]
    fn runtime_worker_name_uses_workspace_worker_identity() {
        let worker_ref =
            crate::identity::WorkerRef::new(crate::identity::WorkerId::from_legacy_u64(1));
        let request = WorkerExecutionSpawnRequest {
            worker_ref: worker_ref.clone(),
            request: create_request("1"),
            workspace_scope: None,
            context: test_execution_context(worker_ref),
            workdir_attachments: BTreeMap::new(),
            config_bundle: None,
        };

        assert_eq!(
            ProfileRuntimeWorkerFactory::runtime_worker_name(&request),
            format!("worker-runtime-{}", request.worker_ref.worker_id)
        );
        assert_ne!(
            ProfileRuntimeWorkerFactory::runtime_worker_name(&request),
            "00000001"
        );
    }

    #[test]
    fn initial_claim_capabilities_override_full_materialization_default() {
        let checkout = WorkdirAttachmentAlias::new("checkout").unwrap();
        let docs = WorkdirAttachmentAlias::new("docs").unwrap();
        let claims = [WorkingDirectoryAttachmentClaim {
            provider: Default::default(),
            alias: docs.clone(),
            working_directory_id: "workdir-docs".to_string(),
            relative_cwd: None,
            capabilities: WorkdirSessionCapabilities::READ_ONLY,
        }];

        assert_eq!(
            initial_workdir_session_capabilities(&docs, &claims),
            WorkdirSessionCapabilities::READ_ONLY
        );
        assert_eq!(
            initial_workdir_session_capabilities(&checkout, &claims),
            WorkdirSessionCapabilities::ALL
        );
    }

    #[test]
    fn restore_opens_a_fresh_session_with_the_same_read_only_capabilities() {
        let root = tempfile::tempdir().unwrap();
        let spawned_scope = manifest::SharedScope::new(Scope::writable(root.path()).unwrap());
        let spawned = runtime_local_workdir_session(
            "working-directory-42",
            root.path(),
            root.path(),
            spawned_scope,
            WorkdirSessionCapabilities::READ_ONLY,
            Arc::new(workdir::CommandHost::default()),
            Default::default(),
            Vec::new(),
        );
        let restored_scope = manifest::SharedScope::new(Scope::writable(root.path()).unwrap());
        let restored = runtime_local_workdir_session(
            "working-directory-42",
            root.path(),
            root.path(),
            restored_scope,
            WorkdirSessionCapabilities::READ_ONLY,
            Arc::new(workdir::CommandHost::default()),
            Default::default(),
            Vec::new(),
        );

        assert_eq!(spawned.workdir().id().as_str(), "working-directory-42");
        assert_eq!(restored.workdir().id().as_str(), "working-directory-42");
        assert_eq!(
            spawned.capabilities(),
            WorkdirSessionCapabilities::READ_ONLY
        );
        assert_eq!(
            restored.capabilities(),
            WorkdirSessionCapabilities::READ_ONLY
        );
        assert!(!Arc::ptr_eq(&spawned, &restored));
    }

    #[tokio::test]
    async fn embedded_profile_source_archive_does_not_require_backend_resource_fetch() {
        let factory = ProfileRuntimeWorkerFactory::new(tempfile::tempdir().unwrap().path());
        let bundle = test_bundle();
        let source = crate::catalog::ProfileSourceArchiveSource::Embedded {
            archive: bundle.profile_source_archive.clone().unwrap(),
        };
        factory
            .resolve_profile_source_archive(&source, None)
            .await
            .expect("embedded archive should resolve without Backend resource client");
    }

    #[test]
    fn pending_restore_launch_material_preserves_workspace_prompt_catalog() {
        let root = tempfile::tempdir().unwrap();
        let factory = ProfileRuntimeWorkerFactory::new(root.path());
        let builtins = worker::PromptCatalog::builtins_only().unwrap();
        let projection = builtins.projection();
        let mut templates = projection.templates.clone();
        templates.insert(
            "internal.notify_wrapper".to_string(),
            "PENDING-LAUNCH {{ message }}".to_string(),
        );
        let mut effective = worker::EffectivePromptCatalog::new(
            templates,
            projection.schema_fingerprint.clone(),
            projection.toolchain_fingerprint.clone(),
        )
        .unwrap();
        effective.source_digest = "source-7".to_string();
        let mut bundle = test_bundle();
        bundle.metadata.workspace_id = "workspace-restore".to_string();
        bundle.prompt_catalog = Some(effective);
        bundle = bundle.with_computed_digest();

        let resolution = factory
            .observe_bundle_prompt_projection(&bundle, Some("workspace-restore"))
            .unwrap()
            .unwrap();

        assert_eq!(resolution.projection.source_digest, "source-7");
        assert_eq!(
            resolution.catalog.notify_wrapper("restored").unwrap(),
            "PENDING-LAUNCH restored"
        );
    }

    #[tokio::test]
    #[serial_test::serial(worker_allocation)]
    async fn restore_legacy_workspace_worker_without_manifest_snapshot_requires_replacement() {
        let root = tempfile::tempdir().unwrap();
        let runtime_store_dir = root.path().join("runtime");
        let worker_ref = WorkerRef::new(crate::identity::WorkerId::from_legacy_u64(1));
        let worker_aggregate_dir = runtime_store_dir
            .join("workers")
            .join(worker_ref.worker_id.to_string());
        WorkerSessionStore::new(worker_aggregate_dir.join("session")).unwrap();
        let worker_name = ProfileRuntimeWorkerFactory::runtime_worker_name_for_ref(&worker_ref);
        let session_id = session_store::new_session_id();
        WorkerAggregateStore::new(&worker_aggregate_dir, &worker_name)
            .unwrap()
            .set_active(
                &worker_name,
                Some(session_store::WorkerActiveSegmentRef::pending_segment(
                    session_id,
                )),
                None,
            )
            .unwrap();

        let mut request = create_request("restore");
        request.workspace_api = Some(crate::catalog::WorkspaceApiRef {
            workspace_id: "workspace-restore".to_string(),
            base_url: "http://workspace.invalid".to_string(),
        });
        let identity = RuntimeIdentityMaterial::generate("runtime-restore").unwrap();
        let error = match ProfileRuntimeWorkerFactory::new(root.path())
            .with_runtime_store_dir(&runtime_store_dir)
            .with_remote_worker_mutation_identity(identity)
            .restore_controller(WorkerExecutionRestoreRequest {
                source_repair_possible: false,
                operation_id: crate::execution::WorkerLifecycleOperationId::new(),
                worker_ref: worker_ref.clone(),
                request,
                workspace_scope: Some(crate::runtime::RuntimeWorkspaceScope::new(
                    "workspace-restore",
                    "server-main",
                )),
                context: test_execution_context(worker_ref),
                previous_workdir_attachments: Vec::new(),
                logical_workdir_attachments: Vec::new(),
                workdir_attachments: BTreeMap::new(),
                deferred_workdir_sessions: BTreeMap::new(),
                deferred_workdir_scope: Arc::new(std::sync::OnceLock::new()),
                config_bundle: None,
            })
            .await
        {
            Ok(_) => panic!("legacy Workspace Worker restore unexpectedly succeeded"),
            Err(error) => error,
        };
        assert_eq!(error.stage, RuntimeRestoreStage::Preflight);
    }

    #[tokio::test]
    #[serial_test::serial(worker_allocation)]
    async fn in_process_restore_does_not_bind_unix_socket_under_overlong_store_path() {
        let root = tempfile::tempdir().unwrap();
        let long_component = "embedded-workspace-store-segment".repeat(4);
        let runtime_store_dir = root.path().join(long_component);
        let worker_ref = WorkerRef::new(crate::identity::WorkerId::now_v7());
        let worker_aggregate_dir = runtime_store_dir
            .join("workers")
            .join(worker_ref.worker_id.to_string());
        WorkerSessionStore::new(worker_aggregate_dir.join("session")).unwrap();
        let worker_name = ProfileRuntimeWorkerFactory::runtime_worker_name_for_ref(&worker_ref);
        let session_id = session_store::new_session_id();
        let manifest = manifest::WorkerManifest::from_toml(&format!(
            r#"
                [worker]
                name = "{}"
                pwd = "{}"

                [model]
                scheme = "anthropic"
                model_id = "test-model"
                auth = {{ kind = "none" }}

                [engine]
                max_tokens = 100

                [[scope.allow]]
                target = "{}"
                permission = "write"
            "#,
            worker_name,
            root.path().display(),
            root.path().display(),
        ))
        .unwrap();
        WorkerAggregateStore::new(&worker_aggregate_dir, &worker_name)
            .unwrap()
            .set_active(
                &worker_name,
                Some(session_store::WorkerActiveSegmentRef::pending_segment(
                    session_id,
                )),
                Some(manifest::write_persisted_worker_manifest_snapshot(&manifest).unwrap()),
            )
            .unwrap();

        let runs_dir = runtime_store_dir
            .join("workers")
            .join(worker_ref.worker_id.to_string())
            .join("runs");
        let socket_path = runs_dir
            .join(uuid::Uuid::nil().to_string())
            .join("worker.sock");
        assert!(
            socket_path.as_os_str().as_encoded_bytes().len() > 107,
            "test path must exceed Linux sockaddr_un.sun_path capacity: {}",
            socket_path.display()
        );

        let controller = ProfileRuntimeWorkerFactory::new(root.path())
            .with_runtime_store_dir(&runtime_store_dir)
            .restore_controller(WorkerExecutionRestoreRequest {
                source_repair_possible: false,
                operation_id: crate::execution::WorkerLifecycleOperationId::new(),
                worker_ref: worker_ref.clone(),
                request: create_request("embedded restore"),
                workspace_scope: None,
                context: test_execution_context(worker_ref),
                previous_workdir_attachments: Vec::new(),
                logical_workdir_attachments: Vec::new(),
                workdir_attachments: BTreeMap::new(),
                deferred_workdir_sessions: BTreeMap::new(),
                deferred_workdir_scope: Arc::new(std::sync::OnceLock::new()),
                config_bundle: None,
            })
            .await
            .expect("in-process restore must not bind the overlong Unix socket path");

        assert_eq!(
            controller.handle.shared_state.catalog_status(),
            WorkerStatus::Idle
        );
        let run_dir = std::fs::read_dir(&runs_dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .next()
            .expect("restore must create one run artifact directory");
        assert!(!run_dir.join("worker.sock").exists());
        assert!(run_dir.join("worker.out.log").is_file());
        assert!(run_dir.join("worker.err.log").is_file());
        let worker_state = Arc::new(RwLock::new(controller.handle.shared_state.snapshot()));
        controller
            .handle
            .send(Method::Shutdown {
                command: next_internal_command(&worker_state).unwrap(),
            })
            .await
            .unwrap();
        if let Some(receiver) = controller.shutdown.lock().await.take() {
            tokio::time::timeout(Duration::from_secs(5), receiver)
                .await
                .expect("controller shutdown signal timed out")
                .unwrap();
        }
        tokio::time::timeout(Duration::from_secs(5), controller.controller_task)
            .await
            .expect("controller task join timed out")
            .unwrap();
        assert!(!socket_path.exists());
    }

    #[cfg(feature = "fs-store")]
    #[test]
    #[serial_test::serial(worker_allocation)]
    fn shared_bootstrap_preserves_in_process_transport_for_fresh_and_restored_runtime_workers() {
        let root = tempfile::tempdir().unwrap();
        let long_component = "embedded-workspace-store-segment".repeat(4);
        let runtime_store_dir = root.path().join(long_component);
        let runtime_options = crate::fs_store::FsRuntimeStoreOptions {
            root: runtime_store_dir.clone(),
            runtime_id: "test-runtime".to_string(),
            display_name: Some("embedded".to_string()),
        };

        let backend = Arc::new(
            WorkerRuntimeExecutionBackend::new(
                ProfileRuntimeWorkerFactory::new(root.path())
                    .with_runtime_store_dir(&runtime_store_dir),
            )
            .unwrap(),
        );
        let runtime = EmbeddedRuntime::with_fs_store_and_execution_backend(
            runtime_options.clone(),
            backend.clone(),
        )
        .unwrap();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let mut request = create_request("embedded singleton");
        request.profile = ProfileSelector::Builtin("default".to_string());
        let worker = runtime.create_worker(request).unwrap();
        let runs_dir = runtime_store_dir
            .join("workers")
            .join(worker.worker_id.to_string())
            .join("runs");
        let first_run = std::fs::read_dir(&runs_dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .next()
            .expect("fresh launch must create one run artifact directory");
        let first_run_socket = first_run.join("worker.sock");
        assert!(
            first_run_socket.as_os_str().as_encoded_bytes().len() > 107,
            "test path must exceed Linux sockaddr_un.sun_path capacity: {}",
            first_run_socket.display()
        );
        assert!(!first_run_socket.exists());

        let worker_ref = worker.worker_ref.clone();
        assert!(backend.stop_worker(&worker_ref).is_accepted());
        drop(runtime);
        drop(backend);

        let restored_backend = Arc::new(
            WorkerRuntimeExecutionBackend::new(
                ProfileRuntimeWorkerFactory::new(root.path())
                    .with_runtime_store_dir(&runtime_store_dir),
            )
            .unwrap(),
        );
        let restored = EmbeddedRuntime::with_fs_store_and_execution_backend(
            runtime_options,
            restored_backend.clone(),
        )
        .expect("persisted in-process Worker must restore without binding its run path");
        let restored_worker = restored.worker_detail(&worker.worker_ref).unwrap();
        let diagnostics = restored.diagnostics().unwrap();
        assert_eq!(
            restored_worker.status,
            crate::catalog::WorkerStatus::Idle,
            "restore diagnostics: {diagnostics:#?}"
        );
        assert!(!diagnostics.iter().any(|diagnostic| {
            diagnostic.code == "worker_execution_restore_failed"
                && diagnostic.worker_ref.as_ref() == Some(&worker.worker_ref)
        }));
        let restored_run = std::fs::read_dir(&runs_dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path != &first_run)
            .expect("restore must create a distinct run artifact directory");
        assert!(!restored_run.join("worker.sock").exists());
        assert!(restored_run.join("worker.out.log").is_file());
        assert!(restored_run.join("worker.err.log").is_file());

        restored
            .stop_worker(&worker.worker_ref, Some("test cleanup".to_string()))
            .unwrap();
        drop(restored);
        drop(restored_backend);
    }

    #[test]
    #[serial_test::serial(worker_allocation)]
    fn restore_reconciliation_reuses_the_operation_controller() {
        let client = MockClient::sequential(Vec::new());
        let runtime_base = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        let observed_workspace_clients = Arc::new(Mutex::new(Vec::new()));
        let factory = MockFactory {
            client,
            runtime_base: runtime_base.path().to_path_buf(),
            cwd: cwd.path().to_path_buf(),
            store_dir: store.path().join("sessions"),
            worker_metadata_dir: store.path().join("workers"),
            observed_cwds: Arc::new(Mutex::new(Vec::new())),
            observed_workspace_clients: observed_workspace_clients.clone(),
        };
        let backend = Arc::new(WorkerRuntimeExecutionBackend::new(factory).unwrap());
        let runtime =
            EmbeddedRuntime::with_execution_backend(RuntimeOptions::default(), backend.clone())
                .unwrap();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let request = create_request("idempotent restore reconciliation");
        let worker = runtime.create_worker(request.clone()).unwrap();
        runtime.stop_worker(&worker.worker_ref, None).unwrap();
        let operation_id = crate::execution::WorkerLifecycleOperationId::new();
        let restore_request = WorkerExecutionRestoreRequest {
            source_repair_possible: false,
            operation_id,
            worker_ref: worker.worker_ref.clone(),
            request,
            workspace_scope: None,
            context: test_execution_context(worker.worker_ref.clone()),
            previous_workdir_attachments: Vec::new(),
            logical_workdir_attachments: Vec::new(),
            workdir_attachments: BTreeMap::new(),
            deferred_workdir_sessions: BTreeMap::new(),
            deferred_workdir_scope: Arc::new(std::sync::OnceLock::new()),
            config_bundle: None,
        };

        let first = backend.restore_worker(restore_request.clone());
        match first {
            WorkerExecutionSpawnResult::Connected { .. } => (),
            other => panic!("initial restore was not connected: {other:?}"),
        };
        let factory_calls_after_restore = observed_workspace_clients.lock().unwrap().len();

        let reconciled = backend.reconcile_restore(restore_request);
        assert!(matches!(
            reconciled,
            WorkerExecutionSpawnResult::Connected { .. }
        ));
        assert_eq!(
            observed_workspace_clients.lock().unwrap().len(),
            factory_calls_after_restore,
            "reconciliation must not construct a second controller"
        );
        backend
            .activate_restored_worker(operation_id, &worker.worker_ref)
            .unwrap();
        let workers = backend.workers.lock().unwrap();
        let execution = workers.get(&worker.worker_ref).unwrap();
        assert_eq!(execution.restore_operation_id, Some(operation_id));
        assert_eq!(workers.len(), 1);
        drop(workers);

        assert!(backend.stop_worker(&worker.worker_ref).is_accepted());
    }

    #[test]
    fn profile_restore_run_directory_is_operation_scoped() {
        let root = tempfile::tempdir().unwrap();
        let runtime_store_dir = root.path().join("runtime");
        let factory = ProfileRuntimeWorkerFactory::new(root.path())
            .with_runtime_store_dir(&runtime_store_dir);
        let worker_ref = WorkerRef::new(WorkerId::now_v7());
        let operation_id = crate::execution::WorkerLifecycleOperationId::new();

        let first = factory
            .worker_restore_run_dir(&worker_ref, operation_id)
            .unwrap();
        let retry = factory
            .worker_restore_run_dir(&worker_ref, operation_id)
            .unwrap();
        let different = factory
            .worker_restore_run_dir(
                &worker_ref,
                crate::execution::WorkerLifecycleOperationId::new(),
            )
            .unwrap();

        assert_eq!(first, retry);
        assert_ne!(first, different);
        assert_eq!(
            first.file_name().unwrap().to_string_lossy(),
            format!("restore-{operation_id}")
        );
    }

    #[test]
    fn builtin_profile_selector_is_not_double_prefixed() {
        assert_eq!(
            ProfileRuntimeWorkerFactory::runtime_profile_value(
                &crate::catalog::ProfileSelector::Builtin("coder".to_string())
            )
            .as_ref(),
            "builtin:coder"
        );
        assert_eq!(
            ProfileRuntimeWorkerFactory::runtime_profile_value(
                &crate::catalog::ProfileSelector::Builtin("builtin:coder".to_string())
            )
            .as_ref(),
            "builtin:coder"
        );
    }

    #[test]
    fn running_worker_replays_retry_and_queues_a_new_submit() {
        let started = Arc::new(tokio::sync::Notify::new());
        let client = MockClient::sequential(vec![MockResponse::Gated {
            started: started.clone(),
            release: Arc::new(tokio::sync::Notify::new()),
            events: simple_text_events(),
        }]);
        let calls = client.call_count.clone();
        let runtime_base = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        let factory = MockFactory {
            client,
            runtime_base: runtime_base.path().to_path_buf(),
            cwd: cwd.path().to_path_buf(),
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
            .create_worker(create_request("queued-submit"))
            .unwrap();

        let mut first_input = WorkerInput::user("first");
        first_input.submission_request_id = Some("request-first".into());
        let first = runtime
            .send_input(&detail.worker_ref, first_input.clone())
            .unwrap();
        assert_eq!(
            first.submission.as_ref().map(|ack| ack.disposition),
            Some(protocol::SubmissionDisposition::Started)
        );
        backend
            .run_on_adapter_runtime(async move {
                tokio::time::timeout(Duration::from_secs(5), started.notified())
                    .await
                    .map_err(|_| "model stream did not reach retry gate".to_string())
            })
            .unwrap();
        let handle = backend.get_execution(&detail.worker_ref).unwrap().0;
        let entries_before = handle.committed_entries();
        let original = first.submission.clone().unwrap();
        assert_eq!(original.outcome, protocol::SubmissionOutcome::Accepted);
        let retry = runtime.send_input(&detail.worker_ref, first_input).unwrap();
        let mut committed = original.clone();
        committed.outcome = protocol::SubmissionOutcome::InputCommitted;
        assert_eq!(retry.submission, Some(committed));
        assert_eq!(
            serde_json::to_value(handle.committed_entries()).unwrap(),
            serde_json::to_value(&entries_before).unwrap()
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            *backend.workers.lock().unwrap()[&detail.worker_ref]
                .tasks
                .submissions
                .lock()
                .unwrap(),
            vec![original]
        );
        let mut conflicting_retry = WorkerInput::user("different");
        conflicting_retry.submission_request_id = Some("request-first".into());
        assert!(
            runtime
                .send_input(&detail.worker_ref, conflicting_retry)
                .is_err(),
            "same request id with a different payload must fail"
        );

        let mut second_input = WorkerInput::user("second");
        second_input.submission_request_id = Some("request-second".into());
        let second = runtime
            .send_input(&detail.worker_ref, second_input.clone())
            .expect("a new Submit must queue while the Worker is running");
        assert_eq!(
            second.submission.as_ref().map(|ack| ack.disposition),
            Some(protocol::SubmissionDisposition::Queued)
        );
        let retry = runtime
            .send_input(&detail.worker_ref, second_input)
            .unwrap();
        assert_eq!(retry.submission, second.submission);
    }

    #[test]
    #[cfg(feature = "ws-server")]
    fn running_worker_waits_for_durable_notify_receipt() {
        let client = MockClient::sequential(vec![MockResponse::Hang(vec![])]);
        let runtime_base = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        let factory = MockFactory {
            client,
            runtime_base: runtime_base.path().to_path_buf(),
            cwd: cwd.path().to_path_buf(),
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
            .create_worker(create_request("running-notify"))
            .unwrap();

        runtime
            .send_input(&detail.worker_ref, WorkerInput::user("first"))
            .unwrap();
        wait_for_adapter_state(&backend, &detail.worker_ref, WorkerStatus::Running);

        let mut notification = WorkerInput::notify("advisory context");
        notification.submission_request_id = Some("notification-request".into());
        let acknowledgement = runtime
            .send_input(&detail.worker_ref, notification)
            .expect("Running Worker must accept Notify without a Submit receipt");

        assert!(acknowledgement.submission.is_none());
        assert_eq!(
            acknowledgement
                .notification
                .as_ref()
                .map(|ack| ack.notification_request_id.as_str()),
            Some("notification-request")
        );
        wait_for_adapter_state(&backend, &detail.worker_ref, WorkerStatus::Running);
    }

    #[test]
    fn create_with_initial_input_returns_after_durable_submission_acceptance() {
        let client = MockClient::new(simple_text_events());
        let runtime_base = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        let factory = MockFactory {
            client,
            runtime_base: runtime_base.path().to_path_buf(),
            cwd: cwd.path().to_path_buf(),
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
        let mut request = create_request("initial-commit");
        request.initial_input = Some(WorkerInput::user("start the ticket"));

        let detail = runtime.create_worker(request).unwrap();

        let handle = backend
            .workers
            .lock()
            .unwrap()
            .get(&detail.worker_ref)
            .expect("live Worker execution")
            .handle
            .clone();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let entries = loop {
            let entries = handle.committed_entries();
            if entries.iter().any(|entry| {
                matches!(
                    entry,
                    LogEntry::AnnotatedUserInput { segments, .. }
                        if segments == &vec![Segment::text("start the ticket")]
                )
            }) {
                break entries;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "durably accepted initial input must eventually commit to history"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        let submission_id = entries
            .iter()
            .find_map(|entry| {
                let extensions = match entry {
                    LogEntry::AnnotatedUserInput { extensions, .. } => extensions,
                    _ => return None,
                };
                extensions
                    .iter()
                    .find(|extension| extension.domain == "worker.pending_activations.v1")
                    .and_then(|extension| {
                        extension.payload["receipts"][0]["submission_id"].as_str()
                    })
            })
            .expect("committed input submission id");
        uuid::Uuid::parse_str(submission_id).expect("opaque submission id is a UUID");
    }

    #[cfg(feature = "ws-server")]
    #[test]
    fn adapter_dispatches_user_input_through_worker_run_lifecycle() {
        let client = MockClient::new(simple_text_events());
        let runtime_base = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        let observed_cwds = Arc::new(Mutex::new(Vec::new()));
        let observed_workspace_clients = Arc::new(Mutex::new(Vec::new()));
        let factory = MockFactory {
            client: client.clone(),
            runtime_base: runtime_base.path().to_path_buf(),
            cwd: cwd.path().to_path_buf(),
            store_dir: store.path().join("sessions"),
            worker_metadata_dir: store.path().join("workers"),
            observed_cwds: observed_cwds.clone(),
            observed_workspace_clients: observed_workspace_clients.clone(),
        };
        let backend = WorkerRuntimeExecutionBackend::new(factory).unwrap();
        let runtime =
            EmbeddedRuntime::with_execution_backend(RuntimeOptions::default(), Arc::new(backend))
                .unwrap();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let mut request = create_request("chat");
        request.workspace_api = Some(crate::catalog::WorkspaceApiRef {
            workspace_id: "ws-test".to_string(),
            base_url: "http://127.0.0.1:3999".to_string(),
        });
        let detail = runtime.create_worker(request).unwrap();

        runtime
            .send_input(&detail.worker_ref, WorkerInput::user("say hello"))
            .unwrap();

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let observations = runtime
                .read_worker_observation_events(&detail.worker_ref, WorkerObservationCursor::zero())
                .unwrap();
            if observations.iter().any(|event| {
                matches!(
                    &event.payload,
                    protocol::Event::TextDone { text } if text == "hello from worker"
                )
            }) {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for assistant protocol observation"
            );
            std::thread::sleep(Duration::from_millis(20));
        }

        assert_eq!(client.captured.lock().unwrap().len(), 1);
        assert!(observed_cwds.lock().unwrap().is_empty());
        assert_eq!(
            observed_workspace_clients.lock().unwrap().as_slice(),
            &[(
                "runtime-owned-workspace-client".to_string(),
                Some("ws-test".to_string()),
                true,
            )]
        );
        let names = captured_tool_names(&client, 0);
        for expected in core_filesystem_tool_names() {
            assert!(
                names.contains(expected),
                "no-workdir Worker did not expose stable routed tool {expected}; tools={names:?}"
            );
        }
        let observations = runtime
            .read_worker_observation_events(&detail.worker_ref, WorkerObservationCursor::zero())
            .unwrap();
        assert!(
            observations
                .iter()
                .any(|event| matches!(event.payload, protocol::Event::TextDone { .. }))
        );
    }

    #[cfg(target_os = "linux")]
    fn pending_owner_restore_fixture() -> (
        tempfile::TempDir,
        WorkerRuntimeExecutionBackend<MockFactory>,
        WorkerExecutionRestoreRequest,
        PathBuf,
        Arc<Mutex<Vec<PathBuf>>>,
    ) {
        use crate::working_directory::{WorkingDirectoryMaterializer, fail_workdir_cleanup_once};
        let root = tempfile::tempdir().unwrap();
        let repo = create_clean_repo();
        let workdirs = root.path().join("workdirs");
        let materializer = RuntimeGitMaterializer::new(&workdirs);
        let binding = materializer
            .create(&working_directory_request(repo.path()))
            .unwrap();
        let id = binding.working_directory.id.clone();
        let observed = Arc::new(Mutex::new(Vec::new()));
        let factory = || MockFactory {
            client: MockClient::new(simple_text_events()),
            runtime_base: root.path().join("runtime"),
            cwd: root.path().to_path_buf(),
            store_dir: root.path().join("sessions"),
            worker_metadata_dir: root.path().join("workers"),
            observed_cwds: observed.clone(),
            observed_workspace_clients: Arc::new(Mutex::new(Vec::new())),
        };
        let backend = Arc::new(
            WorkerRuntimeExecutionBackend::new(factory())
                .unwrap()
                .with_working_directory_materializer(materializer),
        );
        let runtime =
            EmbeddedRuntime::with_execution_backend(RuntimeOptions::default(), backend.clone())
                .unwrap();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let mut request = create_request("cleanup-owner");
        request.workdir_attachments = vec![WorkingDirectoryAttachmentClaim {
            provider: Default::default(),
            alias: WorkdirAttachmentAlias::new("checkout").unwrap(),
            working_directory_id: id.clone(),
            relative_cwd: None,
            capabilities: WorkdirSessionCapabilities::ALL,
        }];
        let detail = runtime.create_worker(request.clone()).unwrap();
        runtime.stop_worker(&detail.worker_ref, None).unwrap();
        let restore = WorkerExecutionRestoreRequest {
            source_repair_possible: false,
            operation_id: crate::execution::WorkerLifecycleOperationId::new(),
            worker_ref: detail.worker_ref.clone(),
            request,
            workspace_scope: None,
            context: test_execution_context(detail.worker_ref),
            previous_workdir_attachments: detail.workdir_attachments,
            logical_workdir_attachments: Vec::new(),
            workdir_attachments: BTreeMap::new(),
            deferred_workdir_sessions: BTreeMap::new(),
            deferred_workdir_scope: Arc::new(std::sync::OnceLock::new()),
            config_bundle: None,
        };
        drop(runtime);
        drop(backend);
        // Interrupt deletion after normal work has stopped, not before a real
        // session activates (which now leaves the pending state).
        fail_workdir_cleanup_once(&RuntimeGitMaterializer::new(&workdirs), &id);
        fs::write(binding.root.join("README.md"), "owner recovery in progress").unwrap();
        // A fresh backend/materializer reads the existing materialization record.
        let restarted = WorkerRuntimeExecutionBackend::new(factory())
            .unwrap()
            .with_working_directory_materializer(RuntimeGitMaterializer::new(&workdirs));
        (root, restarted, restore, binding.root, observed)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cleanup_pending_owner_restores_without_opening_dirty_checkout() {
        let (root, backend, request, checkout, observed) = pending_owner_restore_fixture();
        let before = persisted_files(&root.path().join("workdirs"));
        backend.preflight_restore(&request).unwrap();
        assert_eq!(
            persisted_files(&root.path().join("workdirs")),
            before,
            "preflight must not rewrite the materialization record or Git state"
        );
        let restored = match backend.restore_worker(request.clone()) {
            WorkerExecutionSpawnResult::Connected {
                workdir_attachments,
                ..
            } => workdir_attachments,
            other => panic!("cleanup-owner restore failed: {other:?}"),
        };
        assert_eq!(restored.len(), 1);
        // Lazy restore projects the previously saved attachment, without
        // opening its checkout. The current provider state remains pending.
        let id = &restored[0].working_directory.summary.working_directory_id;
        let materializer = backend.working_directory_materializer.as_ref().unwrap();
        let observed_status = materializer.working_directory_status(id).unwrap().summary;
        assert_eq!(
            observed_status.status,
            WorkingDirectoryStatusKind::CleanupPending
        );
        assert_eq!(observed_status.cleanliness.as_deref(), Some("unknown"));
        assert_eq!(observed.lock().unwrap().as_slice(), &[checkout.clone()]);
        assert_eq!(
            fs::read_to_string(checkout.join("README.md")).unwrap(),
            "owner recovery in progress"
        );
        let stop = WorkerExecutionStopRequest {
            worker_ref: request.worker_ref.clone(),
            operation_id: crate::execution::WorkerLifecycleOperationId::new(),
        };
        let result = backend.stop_worker_operation(stop.clone());
        assert!(result.is_accepted(), "{result:?}");
        assert!(
            result
                .termination
                .as_ref()
                .unwrap()
                .confirms_scope_shutdown(&stop.worker_ref, stop.operation_id)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn damaged_checkout_does_not_block_restore_but_is_rejected_when_used() {
        for damage in ["missing_git", "replacement", "missing_after_preflight"] {
            let (root, backend, request, checkout, observed) = pending_owner_restore_fixture();
            if damage == "missing_after_preflight" {
                backend.preflight_restore(&request).unwrap();
            }
            if damage == "replacement" {
                fs::rename(&checkout, root.path().join("original-checkout")).unwrap();
                fs::create_dir(&checkout).unwrap();
                fs::create_dir(checkout.join(".git")).unwrap();
            } else {
                fs::remove_dir_all(checkout.join(".git")).unwrap();
            }
            let before = persisted_files(&root.path().join("workdirs"));
            backend.preflight_restore(&request).unwrap();
            request.deferred_workdir_scope.set(None).unwrap();
            let sessions = deferred_restore_workdir_sessions(
                &request,
                backend.working_directory_materializer.clone(),
            )
            .unwrap();
            let alias = WorkdirAttachmentAlias::new("checkout").unwrap();
            let session = sessions[&alias].clone();
            assert!(matches!(
                backend.restore_worker(request.clone()),
                WorkerExecutionSpawnResult::Connected { .. }
            ));
            let error = backend
                .run_on_adapter_runtime(async move {
                    let result = session
                        .read(workdir::ReadRequest {
                            path: workdir::WorkdirPath::new("README.md").unwrap(),
                            offset: 0,
                            limit: 10,
                            max_bytes: 1024,
                        })
                        .await;
                    session.close().await.unwrap();
                    Ok(result.unwrap_err())
                })
                .unwrap();
            // The String-returning opener cannot safely classify its raw cause. The
            // deferred boundary must preserve its typed stage without exposing that text.
            assert_eq!(
                error.failure_reason(),
                Some(workdir::WorkdirFailureReason::SessionOpenFailed),
                "{damage}: {error:?}"
            );
            assert!(
                matches!(error.classification_source(), workdir::WorkdirError::Unavailable(message)
                    if message == "Workdir session could not be opened"),
                "{damage}: {error:?}"
            );
            assert_eq!(
                error.denial_reason(),
                None,
                "{damage}: no guessed denial cause"
            );
            assert_eq!(
                observed.lock().unwrap().len(),
                1,
                "restore must not bind a cwd"
            );
            assert_eq!(
                persisted_files(&root.path().join("workdirs")),
                before,
                "damaged checkout must be retained"
            );
            let stop = WorkerExecutionStopRequest {
                worker_ref: request.worker_ref.clone(),
                operation_id: crate::execution::WorkerLifecycleOperationId::new(),
            };
            let result = backend.stop_worker_operation(stop.clone());
            assert!(result.is_accepted(), "{result:?}");
            assert!(
                result
                    .termination
                    .as_ref()
                    .unwrap()
                    .confirms_scope_shutdown(&stop.worker_ref, stop.operation_id)
            );
            println!(
                "damage={damage}; reason={:?}; classification={:?}; cwd_bind_count={}; retained_files={}; retained_data_unchanged=true; stopped=true",
                error.failure_reason(),
                error.classification_source(),
                observed.lock().unwrap().len(),
                before.len(),
            );
        }
    }

    #[test]
    fn worker_spawn_receives_materialized_workspace_cwd_instead_of_source_repo() {
        let client = MockClient::new(simple_text_events());
        let runtime_base = tempfile::tempdir().unwrap();
        let repo = create_clean_repo();
        let store = tempfile::tempdir().unwrap();
        let observed_cwds = Arc::new(Mutex::new(Vec::new()));
        let observed_workspace_clients = Arc::new(Mutex::new(Vec::new()));
        let factory = MockFactory {
            client: client.clone(),
            runtime_base: runtime_base.path().to_path_buf(),
            cwd: repo.path().to_path_buf(),
            store_dir: store.path().join("sessions"),
            worker_metadata_dir: store.path().join("workers"),
            observed_cwds: observed_cwds.clone(),
            observed_workspace_clients: observed_workspace_clients.clone(),
        };
        let backend = WorkerRuntimeExecutionBackend::new(factory)
            .unwrap()
            .with_working_directory_materializer(RuntimeGitMaterializer::new(runtime_base.path()));
        let runtime =
            EmbeddedRuntime::with_execution_backend(RuntimeOptions::default(), Arc::new(backend))
                .unwrap();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let mut request = create_request("chat");
        request.workdir_attachment_requests = vec![WorkingDirectoryAttachmentRequest {
            alias: workdir::WorkdirAttachmentAlias::new("checkout").unwrap(),
            working_directory: working_directory_request(repo.path()),
        }];

        let detail = runtime.create_worker(request).unwrap();
        assert!(
            !repo.path().join(".yoi").exists(),
            "Worker launch must not create repository-local authority"
        );
        runtime
            .send_input(&detail.worker_ref, WorkerInput::user("inspect tools"))
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while client.captured.lock().unwrap().is_empty() {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for materialized-worker request"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        let names = captured_tool_names(&client, 0);
        for expected in core_filesystem_tool_names() {
            assert!(
                names.contains(expected),
                "local Worker did not expose {expected}; tools={names:?}"
            );
        }

        assert_eq!(detail.workdir_attachments.len(), 1);
        let cwds = observed_cwds.lock().unwrap();
        assert_eq!(cwds.len(), 1);
        let cwd = &cwds[0];
        assert!(cwd.starts_with(runtime_base.path()));
        assert!(!cwd.starts_with(repo.path()));
        assert!(cwd.join("README.md").exists());
        assert_eq!(
            observed_workspace_clients.lock().unwrap().as_slice(),
            &[("unavailable".to_string(), None, false)]
        );

        let detached = runtime
            .replace_worker_workdir_attachments(&detail.worker_ref, Vec::new())
            .unwrap();
        assert!(detached.workdir_attachments.is_empty());
        runtime.stop_worker(&detail.worker_ref, None).unwrap();
        let restored_without_workdir = runtime
            .restore_worker(
                &detail.worker_ref,
                runtime.test_restore_request(&detail.worker_ref),
            )
            .unwrap();
        assert!(restored_without_workdir.workdir_attachments.is_empty());
        assert!(
            !repo.path().join(".yoi").exists(),
            "Worker restore must not create repository-local authority"
        );
    }

    #[test]
    #[cfg(feature = "ws-server")]
    #[serial_test::serial(worker_allocation)]
    fn adapter_resumes_paused_turn_once_and_preserves_idle_not_paused_error() {
        let hanging_events = || simple_text_events().into_iter().take(2).collect::<Vec<_>>();
        let client = MockClient::sequential(vec![
            MockResponse::Hang(hanging_events()),
            MockResponse::Hang(hanging_events()),
            MockResponse::Complete(simple_text_events()),
        ]);
        let call_count = client.call_count.clone();
        let runtime_base = tempfile::tempdir().unwrap();
        let repo = create_clean_repo();
        let store = tempfile::tempdir().unwrap();
        let factory = MockFactory {
            client,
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
            .create_worker(create_request("paused-resume"))
            .unwrap();

        runtime
            .send_input(&detail.worker_ref, WorkerInput::user("pause and resume"))
            .expect("start initial turn");
        wait_for_adapter_state(&backend, &detail.worker_ref, WorkerStatus::Running);

        let running_resume = adapter_command(&backend, &detail.worker_ref);
        runtime
            .send_protocol_method(
                &detail.worker_ref,
                Method::Resume {
                    command: running_resume,
                },
            )
            .expect_err("running Resume returns the Controller InvalidState disposition");
        wait_for_controller_command(&backend, &detail.worker_ref, running_resume.command_id);

        runtime
            .send_protocol_method(
                &detail.worker_ref,
                Method::Pause {
                    command: adapter_command(&backend, &detail.worker_ref),
                },
            )
            .expect("pause initial turn");
        wait_for_adapter_state(&backend, &detail.worker_ref, WorkerStatus::Paused);

        runtime
            .send_protocol_method(
                &detail.worker_ref,
                Method::Resume {
                    command: adapter_command(&backend, &detail.worker_ref),
                },
            )
            .expect("resume paused turn");
        wait_for_adapter_state(&backend, &detail.worker_ref, WorkerStatus::Running);

        let duplicate_resume = adapter_command(&backend, &detail.worker_ref);
        runtime
            .send_protocol_method(
                &detail.worker_ref,
                Method::Resume {
                    command: duplicate_resume,
                },
            )
            .expect_err("duplicate Resume returns the Controller InvalidState disposition");
        wait_for_controller_command(&backend, &detail.worker_ref, duplicate_resume.command_id);

        runtime
            .send_protocol_method(
                &detail.worker_ref,
                Method::Pause {
                    command: adapter_command(&backend, &detail.worker_ref),
                },
            )
            .expect("pause resumed turn");
        wait_for_adapter_state(&backend, &detail.worker_ref, WorkerStatus::Paused);
        runtime
            .send_protocol_method(
                &detail.worker_ref,
                Method::Resume {
                    command: adapter_command(&backend, &detail.worker_ref),
                },
            )
            .expect("resume paused turn a second time");
        wait_for_adapter_state(&backend, &detail.worker_ref, WorkerStatus::Idle);
        assert_eq!(call_count.load(Ordering::SeqCst), 3);

        let idle_resume = adapter_command(&backend, &detail.worker_ref);
        runtime
            .send_protocol_method(
                &detail.worker_ref,
                Method::Resume {
                    command: idle_resume,
                },
            )
            .expect_err("Idle Resume preserves controller InvalidState semantics");
        wait_for_controller_command(&backend, &detail.worker_ref, idle_resume.command_id);
        wait_for_adapter_state(&backend, &detail.worker_ref, WorkerStatus::Idle);
        let events = runtime
            .read_worker_observation_events(&detail.worker_ref, WorkerObservationCursor::zero())
            .expect("read protocol events");
        assert!(events.iter().any(|event| {
            matches!(
                &event.payload,
                Event::CommandAcknowledged { acknowledgement }
                    if acknowledgement.command == protocol::WorkerCommandKind::Resume
                        && acknowledgement.disposition
                            == protocol::WorkerCommandDisposition::InvalidState
            )
        }));
        assert_eq!(call_count.load(Ordering::SeqCst), 3);
    }

    #[test]
    #[cfg(feature = "ws-server")]
    #[serial_test::serial(worker_allocation)]
    fn idle_only_input_acknowledges_idle_and_rejects_running_paused_and_stopped() {
        let client = MockClient::sequential(vec![
            MockResponse::Hang(simple_text_events().into_iter().take(2).collect()),
            MockResponse::Hang(simple_text_events().into_iter().take(2).collect()),
        ]);
        let runtime_base = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        let factory = MockFactory {
            client,
            runtime_base: runtime_base.path().to_path_buf(),
            cwd: cwd.path().to_path_buf(),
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
        let detail = runtime.create_worker(create_request("idle-only")).unwrap();
        let input = |id: &str| {
            let mut input = WorkerInput::user(id);
            input.kind = WorkerInputKind::UserIfIdle;
            input.submission_request_id = Some(id.to_string());
            input
        };
        let mut streaming = backend
            .workers
            .lock()
            .unwrap()
            .get(&detail.worker_ref)
            .unwrap()
            .handle
            .subscribe();
        let ack = runtime
            .send_input(&detail.worker_ref, input("idle-input"))
            .unwrap();
        assert_eq!(ack.submission.unwrap().submission_request_id, "idle-input");
        // Pausing before any assistant output rolls back rather than retaining a
        // paused run. Synchronize on output, not merely accepted/running input.
        backend
            .run_on_adapter_runtime(async move {
                tokio::time::timeout(Duration::from_secs(5), async {
                    while !matches!(
                        streaming.recv().await.map_err(|e| e.to_string())?,
                        Event::TextDelta { .. }
                    ) {}
                    Ok::<(), String>(())
                })
                .await
                .map_err(|e| e.to_string())?
            })
            .unwrap();
        wait_for_adapter_state(&backend, &detail.worker_ref, WorkerStatus::Running);
        let error = runtime
            .send_input(&detail.worker_ref, input("running-input"))
            .unwrap_err();
        assert!(error.to_string().contains("WorkerNotify"), "{error}");
        let result = error.execution_result().expect("typed busy input result");
        assert_eq!(
            result.outcome,
            crate::execution::WorkerExecutionOutcome::Busy
        );
        assert_eq!(
            result.control_cause,
            Some(protocol::control_failure::RuntimeControlCause::ExecutionRejected)
        );
        assert!(result.submission.is_none());
        // The saved receipt is replayed even while the Worker is Busy, without
        // enqueueing a second turn or falling back to public protocol events.
        let replay = runtime
            .send_input(&detail.worker_ref, input("idle-input"))
            .unwrap()
            .submission
            .unwrap();
        assert_eq!(replay.submission_request_id, "idle-input");
        assert_eq!(replay.disposition, protocol::SubmissionDisposition::Started);
        assert_eq!(replay.outcome, protocol::SubmissionOutcome::InputCommitted);
        // Notify resumes Paused turns. Observe its durable receipt while the
        // model is still Running, before testing the Paused admission boundary.
        let mut notify = WorkerInput::user("advisory");
        notify.kind = WorkerInputKind::Notify;
        assert!(
            runtime
                .send_input(&detail.worker_ref, notify)
                .unwrap()
                .notification
                .is_some()
        );
        runtime
            .send_protocol_method(
                &detail.worker_ref,
                Method::Pause {
                    command: adapter_command(&backend, &detail.worker_ref),
                },
            )
            .unwrap();
        wait_for_adapter_state(&backend, &detail.worker_ref, WorkerStatus::Paused);
        let error = runtime
            .send_input(&detail.worker_ref, input("paused-input"))
            .unwrap_err();
        assert!(error.to_string().contains("WorkerNotify"), "{error}");
        let result = error.execution_result().expect("typed paused input result");
        assert_eq!(
            result.outcome,
            crate::execution::WorkerExecutionOutcome::Busy
        );
        assert_eq!(
            result.control_cause,
            Some(protocol::control_failure::RuntimeControlCause::ExecutionRejected)
        );
        assert!(result.submission.is_none());
        let handle = backend
            .workers
            .lock()
            .unwrap()
            .get(&detail.worker_ref)
            .unwrap()
            .handle
            .clone();
        let pending = backend
            .run_on_adapter_runtime(async move {
                let mut events = handle.subscribe();
                handle
                    .send(Method::ListPendingSubmissions)
                    .await
                    .map_err(|e| e.to_string())?;
                tokio::time::timeout(Duration::from_secs(2), async {
                    loop {
                        if let Ok(Event::PendingSubmissionsChanged { pending }) =
                            events.recv().await
                        {
                            break pending;
                        }
                    }
                })
                .await
                .map_err(|e| e.to_string())
            })
            .unwrap();
        assert!(pending.submissions.is_empty());
        // Human Submit queues while paused; Notify resumes the existing run.
        let ack = runtime
            .send_input(&detail.worker_ref, WorkerInput::user("human-input"))
            .unwrap();
        assert_eq!(
            ack.submission.unwrap().disposition,
            protocol::SubmissionDisposition::Queued
        );
        let mut notify = WorkerInput::user("advisory");
        notify.kind = WorkerInputKind::Notify;
        assert!(
            runtime
                .send_input(&detail.worker_ref, notify)
                .unwrap()
                .notification
                .is_some()
        );
        wait_for_adapter_state(&backend, &detail.worker_ref, WorkerStatus::Running);
        let handle = backend
            .workers
            .lock()
            .unwrap()
            .get(&detail.worker_ref)
            .unwrap()
            .handle
            .clone();
        let entries = serde_json::to_string(&handle.committed_entries()).unwrap();
        assert!(!entries.contains("running-input"));
        assert!(!entries.contains("paused-input"));
        runtime.stop_worker(&detail.worker_ref, None).unwrap();
        // Exercise the same adapter helper on the captured closed endpoint.
        // Runtime's stopped lifecycle precheck is owned by the parent caller.
        let result = backend.send_submit_and_wait_for_acceptance(
            WorkerExecutionOperation::Input,
            handle,
            Method::SubmitIfIdle {
                submission_request_id: "closed-input".into(),
                input: vec![Segment::text("closed-input")],
                source: protocol::AuthenticatedInputSource::Backend {
                    operation_id: "closed-input".into(),
                },
            },
            "closed-input".into(),
        );
        assert_eq!(
            result.outcome,
            crate::execution::WorkerExecutionOutcome::Rejected
        );
        assert_eq!(
            result.control_cause,
            Some(protocol::control_failure::RuntimeControlCause::ExecutionUnavailable)
        );
        assert!(result.submission.is_none());
        let error = runtime
            .send_input(&detail.worker_ref, input("stopped-input"))
            .unwrap_err();
        let crate::error::RuntimeError::WorkerExecutionRejected { result, .. } = error else {
            panic!("expected typed stopped input refusal");
        };
        assert_eq!(
            result.control_cause,
            Some(protocol::control_failure::RuntimeControlCause::ExecutionUnavailable)
        );
    }

    #[test]
    #[cfg(all(feature = "fs-store", feature = "ws-server"))]
    #[serial_test::serial(worker_allocation)]
    fn subject_release_reserves_real_controller_and_excludes_runtime_lifecycle() {
        use runtime_api::{SubjectReleaseAction as Action, SubjectReleaseState as State};
        let store = tempfile::tempdir().unwrap();
        let backend = Arc::new(
            WorkerRuntimeExecutionBackend::new(removal_tests::RemovalFactory {
                root: store.path().into(),
                client: MockClient::new(simple_text_events()),
            })
            .unwrap(),
        );
        let runtime = EmbeddedRuntime::with_fs_store_and_execution_backend(
            crate::FsRuntimeStoreOptions::new(store.path()).with_runtime_id("release-runtime"),
            backend.clone(),
        )
        .unwrap();
        runtime.bind_runtime_identity("release-runtime").unwrap();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let mut create = create_request("subject-release");
        create.workspace_api = Some(crate::catalog::WorkspaceApiRef {
            workspace_id: "ws-test".into(),
            base_url: "http://127.0.0.1:3999".into(),
        });
        let scope = crate::runtime::RuntimeWorkspaceScope::new("ws-test", "embedded-backend");
        let detail = runtime.create_worker_scoped(&scope, create).unwrap();
        let mut release = runtime_api::SubjectReleaseRequest {
            workspace_id: "ws-test".into(),
            worker_id: detail.worker_ref.worker_id,
            binding_id: "original-binding".into(),
            operation_id: "subject-release-1".into(),
            action: Action::Reserve,
        };
        let reserved = runtime
            .subject_release_scoped(&scope, release.clone())
            .unwrap();
        assert_eq!(reserved.state, State::Reserved);
        assert_eq!(
            runtime
                .subject_release_scoped(&scope, release.clone())
                .unwrap(),
            reserved
        );
        let before = backend
            .workers
            .lock()
            .unwrap()
            .get(&detail.worker_ref)
            .unwrap()
            .handle
            .committed_entries();
        let blocked = runtime
            .send_input(
                &detail.worker_ref,
                WorkerInput::user("must not enter history"),
            )
            .unwrap_err();
        assert!(blocked.to_string().contains("Subject"));
        assert!(
            runtime
                .stop_worker(&detail.worker_ref, None)
                .unwrap_err()
                .to_string()
                .contains("Subject")
        );
        assert!(
            runtime
                .delete_worker(&detail.worker_ref)
                .unwrap_err()
                .to_string()
                .contains("Subject")
        );
        assert!(
            runtime
                .restore_worker(
                    &detail.worker_ref,
                    runtime.test_restore_request(&detail.worker_ref)
                )
                .is_err()
        );
        let after = backend
            .workers
            .lock()
            .unwrap()
            .get(&detail.worker_ref)
            .unwrap()
            .handle
            .committed_entries();
        assert_eq!(
            serde_json::to_value(after).unwrap(),
            serde_json::to_value(before).unwrap()
        );
        let mut conflicting = release.clone();
        conflicting.binding_id = "later-binding".into();
        assert!(runtime.subject_release_scoped(&scope, conflicting).is_err());
        release.action = Action::Cancel;
        assert_eq!(
            runtime
                .subject_release_scoped(&scope, release.clone())
                .unwrap()
                .state,
            State::Cancelled
        );
        release.operation_id = "subject-release-2".into();
        release.action = Action::Reserve;
        assert_eq!(
            runtime
                .subject_release_scoped(&scope, release.clone())
                .unwrap()
                .state,
            State::Reserved
        );
        release.action = Action::Disconnect;
        assert_eq!(
            runtime
                .subject_release_scoped(&scope, release.clone())
                .unwrap()
                .state,
            State::Disconnected
        );
        assert_eq!(
            runtime
                .subject_release_scoped(&scope, release.clone())
                .unwrap()
                .state,
            State::Disconnected
        );
        release.action = Action::Cancel;
        assert!(runtime.subject_release_scoped(&scope, release).is_err());
        assert!(
            runtime
                .send_input(&detail.worker_ref, WorkerInput::user("after disconnect"))
                .is_err()
        );
        assert!(
            runtime
                .restore_worker(
                    &detail.worker_ref,
                    runtime.test_restore_request(&detail.worker_ref)
                )
                .is_err()
        );
        runtime.stop_worker(&detail.worker_ref, None).unwrap();
    }

    #[test]
    fn stopped_runtime_worker_can_restore_and_accept_input() {
        let client = MockClient::new(simple_text_events());
        let runtime_base = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        let factory = MockFactory {
            client,
            runtime_base: runtime_base.path().to_path_buf(),
            cwd: cwd.path().to_path_buf(),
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
            .create_worker(create_request("restore-after-stop"))
            .unwrap();
        runtime.stop_worker(&detail.worker_ref, None).unwrap();
        assert_eq!(
            runtime.worker_detail(&detail.worker_ref).unwrap().status,
            crate::catalog::WorkerStatus::Stopped
        );
        assert!(
            !backend
                .workers
                .lock()
                .unwrap()
                .contains_key(&detail.worker_ref)
        );

        runtime
            .restore_worker(
                &detail.worker_ref,
                runtime.test_restore_request(&detail.worker_ref),
            )
            .unwrap();
        assert_eq!(
            runtime.worker_detail(&detail.worker_ref).unwrap().status,
            crate::catalog::WorkerStatus::Idle
        );
        assert!(
            backend
                .workers
                .lock()
                .unwrap()
                .contains_key(&detail.worker_ref)
        );
        runtime
            .send_input(&detail.worker_ref, WorkerInput::user("continue"))
            .unwrap();
    }

    include!("worker_backend/publication_tests.rs");
    include!("worker_backend/routing_scope_tests.rs");
    include!("worker_backend/workdir_disconnect_tests.rs");

    #[test]
    fn stopping_and_deleting_worker_preserves_bound_working_directory() {
        let client = MockClient::new(simple_text_events());
        let runtime_base = tempfile::tempdir().unwrap();
        let repo = create_clean_repo();
        let store = tempfile::tempdir().unwrap();
        let factory = MockFactory {
            client,
            runtime_base: runtime_base.path().to_path_buf(),
            cwd: repo.path().to_path_buf(),
            store_dir: store.path().join("sessions"),
            worker_metadata_dir: store.path().join("workers"),
            observed_cwds: Arc::new(Mutex::new(Vec::new())),
            observed_workspace_clients: Arc::new(Mutex::new(Vec::new())),
        };
        let backend = WorkerRuntimeExecutionBackend::new(factory)
            .unwrap()
            .with_working_directory_materializer(RuntimeGitMaterializer::new(runtime_base.path()));
        let runtime =
            EmbeddedRuntime::with_execution_backend(RuntimeOptions::default(), Arc::new(backend))
                .unwrap();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let mut request = create_request("chat");
        request.workdir_attachment_requests = vec![WorkingDirectoryAttachmentRequest {
            alias: workdir::WorkdirAttachmentAlias::new("checkout").unwrap(),
            working_directory: working_directory_request(repo.path()),
        }];
        let detail = runtime.create_worker(request).unwrap();
        let workdir_id = detail.workdir_attachments[0]
            .working_directory
            .summary
            .working_directory_id
            .clone();
        let clone_root = materialized_clone_root(runtime_base.path(), &workdir_id);
        assert!(clone_root.join("README.md").exists());

        runtime.stop_worker(&detail.worker_ref, None).unwrap();
        runtime.delete_worker(&detail.worker_ref).unwrap();

        assert!(clone_root.join("README.md").exists());
        let status = runtime.working_directory(&workdir_id).unwrap();
        assert_eq!(
            status.summary.status,
            crate::catalog::WorkingDirectoryStatusKind::Active
        );
        assert_eq!(status.summary.cleanliness.as_deref(), Some("clean"));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn idle_source_session_does_not_replace_attachment_router_cleanup_ownership() {
        let runtime_base = tempfile::tempdir().unwrap();
        let repo = create_clean_repo();
        let materializer = RuntimeGitMaterializer::new(runtime_base.path());
        let binding = materializer
            .create(&working_directory_request(repo.path()))
            .unwrap();
        let id = &binding.working_directory.id;
        let backend = WorkerRuntimeExecutionBackend::new(FailingFactory)
            .unwrap()
            .with_working_directory_materializer(materializer.clone());
        let session = backend.open_workdir_session(id).unwrap();
        let session_clone = session.clone();
        drop(session);
        session_clone
            .stat(workdir::StatRequest {
                path: workdir::WorkdirPath::new("README.md").unwrap(),
            })
            .await
            .unwrap();

        let alias = WorkdirAttachmentAlias::new("checkout").unwrap();
        let attachments = BTreeMap::from([(alias, binding.clone())]);
        let router =
            runtime_local_workdir_router(&attachments, &BTreeMap::new(), None, None).unwrap();
        session_clone.close().await.unwrap();
        assert_eq!(
            materializer.cleanup_working_directory(id).unwrap_err().code,
            "working_directory_cleanup_resource_busy"
        );
        router.close_all().await.unwrap();
        // Closed handles, router and passive bindings can remain alive.
        materializer.cleanup_working_directory(id).unwrap();
        assert!(!binding.working_directory_root().exists());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn local_attachment_router_keeps_each_binding_cwd_and_capability_ceiling() {
        let runtime_base = tempfile::tempdir().unwrap();
        let repo = create_clean_repo();
        let materializer = RuntimeGitMaterializer::new(runtime_base.path());
        let root_binding = materializer
            .create(&working_directory_request(repo.path()))
            .unwrap();
        std::fs::create_dir(root_binding.root().join("nested")).unwrap();
        std::fs::write(root_binding.root().join("marker"), "root").unwrap();
        std::fs::write(root_binding.root().join("nested/marker"), "nested").unwrap();
        let mut nested_binding = root_binding.clone();
        nested_binding.cwd = root_binding.root().join("nested");
        let root_alias = WorkdirAttachmentAlias::new("root").unwrap();
        let nested_alias = WorkdirAttachmentAlias::new("nested").unwrap();
        let attachments = BTreeMap::from([
            (root_alias.clone(), root_binding),
            (nested_alias.clone(), nested_binding),
        ]);
        let ceilings = BTreeMap::from([
            (root_alias, WorkdirSessionCapabilities::ALL),
            (nested_alias, WorkdirSessionCapabilities::READ_ONLY),
        ]);
        let router = runtime_local_workdir_router(&attachments, &ceilings, None, None).unwrap();
        assert!(router.resolve(None).is_err());
        for (alias, cwd, content, command) in [
            ("root", "", "root", true),
            ("nested", "nested", "nested", false),
        ] {
            let selected = router.resolve(Some(alias)).unwrap().session;
            let environment = selected.environment();
            assert_eq!(environment.cwd.as_str(), cwd);
            assert_eq!(
                environment
                    .capabilities
                    .supports(workdir::WorkdirSessionCapability::Command),
                command
            );
            let read = selected
                .read(workdir::ReadRequest {
                    path: workdir::WorkdirPath::new("marker").unwrap(),
                    offset: 0,
                    limit: 10,
                    max_bytes: 100,
                })
                .await
                .unwrap();
            assert_eq!(read.bytes, content.as_bytes());
            assert_eq!(read.path.as_str(), "marker");
        }
        router.close_all().await.unwrap();
    }

    #[test]
    fn workspace_attachment_reaches_factory_without_local_materialization() {
        for with_materializer in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let mut backend = WorkerRuntimeExecutionBackend::new(FailingFactory).unwrap();
            if with_materializer {
                backend = backend
                    .with_working_directory_materializer(RuntimeGitMaterializer::new(root.path()));
            }
            let runtime = EmbeddedRuntime::with_execution_backend(
                RuntimeOptions::default(),
                Arc::new(backend),
            )
            .unwrap();
            runtime.store_config_bundle(test_bundle()).unwrap();
            let mut request = create_request("external");
            request.workspace_api = Some(crate::catalog::WorkspaceApiRef {
                workspace_id: "ws-test".into(),
                base_url: "http://127.0.0.1:1".into(),
            });
            request
                .workdir_attachments
                .push(WorkingDirectoryAttachmentClaim {
                    provider: crate::catalog::WorkdirAttachmentProvider::Workspace,
                    alias: WorkdirAttachmentAlias::new("external").unwrap(),
                    working_directory_id: "not-materialized-here".into(),
                    relative_cwd: None,
                    capabilities: WorkdirSessionCapabilities::READ_ONLY,
                });
            let error = runtime.create_worker(request).unwrap_err();
            assert!(
                format!("{error:?}").contains("spawn failed"),
                "must reach factory, not fail in the local materializer: {error:?}"
            );
            assert!(!root.path().join("not-materialized-here").exists());
        }
    }

    #[test]
    fn missing_runtime_workdir_retains_binding_failure_in_public_startup_evidence() {
        let root = tempfile::tempdir().unwrap();
        let backend = WorkerRuntimeExecutionBackend::new(FailingFactory)
            .unwrap()
            .with_working_directory_materializer(RuntimeGitMaterializer::new(root.path()));
        let runtime =
            EmbeddedRuntime::with_execution_backend(RuntimeOptions::default(), Arc::new(backend))
                .unwrap();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let mut request = create_request("missing-checkout");
        request
            .workdir_attachments
            .push(WorkingDirectoryAttachmentClaim {
                provider: crate::catalog::WorkdirAttachmentProvider::Runtime,
                alias: WorkdirAttachmentAlias::new("checkout").unwrap(),
                working_directory_id: "missing-checkout".into(),
                relative_cwd: None,
                capabilities: WorkdirSessionCapabilities::READ_ONLY,
            });
        let error = runtime.create_worker(request).unwrap_err();
        let failure = error.create_failure().unwrap();
        let cause = failure.startup().primary.project_for::<error_contract::InternalTransfer, protocol::startup_failure::RuntimeStartupCause>(&()).unwrap();
        assert_eq!(
            cause.details().stage,
            protocol::startup_failure::StartupStage::Binding
        );
        assert_eq!(
            cause.details().reason,
            protocol::startup_failure::RuntimeStartupReason::ProviderFailed
        );
        assert!(
            !failure
                .encode_storage()
                .unwrap()
                .contains(root.path().to_str().unwrap())
        );
    }

    #[test]
    fn spawn_failure_with_existing_working_directory_preserves_workdir() {
        let runtime_base = tempfile::tempdir().unwrap();
        let repo = create_clean_repo();
        let backend = WorkerRuntimeExecutionBackend::new(FailingFactory)
            .unwrap()
            .with_working_directory_materializer(RuntimeGitMaterializer::new(runtime_base.path()));
        let runtime =
            EmbeddedRuntime::with_execution_backend(RuntimeOptions::default(), Arc::new(backend))
                .unwrap();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let status = runtime
            .create_working_directory(working_directory_request(repo.path()))
            .unwrap();
        let workdir_id = status.summary.working_directory_id.clone();
        let clone_root = materialized_clone_root(runtime_base.path(), &workdir_id);
        assert!(clone_root.join("README.md").exists());
        let mut request = create_request("chat");
        request.workdir_attachments = vec![WorkingDirectoryAttachmentClaim {
            provider: Default::default(),
            alias: workdir::WorkdirAttachmentAlias::new("workdir").unwrap(),
            working_directory_id: workdir_id.clone(),
            relative_cwd: None,
            capabilities: workdir::WorkdirSessionCapabilities::ALL,
        }];

        let error = runtime.create_worker(request).unwrap_err();

        assert!(format!("{error:?}").contains("spawn failed"));
        assert!(clone_root.join("README.md").exists());
        let status = runtime.working_directory(&workdir_id).unwrap();
        assert_eq!(
            status.summary.status,
            crate::catalog::WorkingDirectoryStatusKind::Active
        );
    }

    #[test]
    fn spawn_failure_with_new_materialization_rolls_back_workdir_record() {
        let runtime_base = tempfile::tempdir().unwrap();
        let repo = create_clean_repo();
        let backend = WorkerRuntimeExecutionBackend::new(FailingFactory)
            .unwrap()
            .with_working_directory_materializer(RuntimeGitMaterializer::new(runtime_base.path()));
        let runtime =
            EmbeddedRuntime::with_execution_backend(RuntimeOptions::default(), Arc::new(backend))
                .unwrap();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let mut request = create_request("chat");
        let second_repo = create_clean_repo();
        request.workdir_attachment_requests = vec![
            WorkingDirectoryAttachmentRequest {
                alias: workdir::WorkdirAttachmentAlias::new("checkout").unwrap(),
                working_directory: working_directory_request(repo.path()),
            },
            WorkingDirectoryAttachmentRequest {
                alias: workdir::WorkdirAttachmentAlias::new("docs").unwrap(),
                working_directory: working_directory_request(second_repo.path()),
            },
        ];

        let error = runtime.create_worker(request).unwrap_err();

        assert!(format!("{error:?}").contains("spawn failed"));
        let working_directories_root = runtime_base.path();
        let remaining_workdirs = fs::read_dir(working_directories_root)
            .map(|entries| {
                entries
                    .flatten()
                    .filter(|entry| !entry.file_name().to_string_lossy().starts_with('.'))
                    .count()
            })
            .unwrap_or(0);
        assert_eq!(remaining_workdirs, 0);
        assert!(!working_directories_root.join(".repository-cache").exists());
    }

    #[test]
    fn second_materialization_failure_rolls_back_first_attachment() {
        let runtime_base = tempfile::tempdir().unwrap();
        let repo = create_clean_repo();
        let missing_repo = runtime_base.path().join("missing-repository");
        let backend = WorkerRuntimeExecutionBackend::new(FailingFactory)
            .unwrap()
            .with_working_directory_materializer(RuntimeGitMaterializer::new(runtime_base.path()));
        let runtime =
            EmbeddedRuntime::with_execution_backend(RuntimeOptions::default(), Arc::new(backend))
                .unwrap();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let mut request = create_request("chat");
        request.workdir_attachment_requests = vec![
            WorkingDirectoryAttachmentRequest {
                alias: workdir::WorkdirAttachmentAlias::new("checkout").unwrap(),
                working_directory: working_directory_request(repo.path()),
            },
            WorkingDirectoryAttachmentRequest {
                alias: workdir::WorkdirAttachmentAlias::new("docs").unwrap(),
                working_directory: working_directory_request(&missing_repo),
            },
        ];

        let error = runtime.create_worker(request).unwrap_err();
        assert!(format!("{error:?}").contains("repository"));
        let remaining_workdirs = fs::read_dir(runtime_base.path())
            .map(|entries| {
                entries
                    .flatten()
                    .filter(|entry| !entry.file_name().to_string_lossy().starts_with('.'))
                    .count()
            })
            .unwrap_or(0);
        assert_eq!(remaining_workdirs, 0);
    }
}
