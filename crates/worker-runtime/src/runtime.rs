#[cfg(feature = "fs-store")]
mod parent_erase;
#[cfg(feature = "fs-store")]
pub(crate) use parent_erase::{ErasedParentCleanup, erased_parent_cleanup};
#[cfg(feature = "fs-store")]
mod physical_removal;
#[cfg(feature = "fs-store")]
mod removal;
mod subject_delete;
pub(crate) use subject_delete::SubjectDeleteWorkerFence;
#[cfg(feature = "restore-checkpoints")]
mod restore_checkpoint;
mod restore_continuation;
use crate::catalog::{
    ConfigBundleRef, CreateWorkerRequest, LogicalWorkdirAttachment, ProfileSelector,
    ProfileSourceArchiveSource, RepositoryRefObservation, RepositoryRefObservationRequest,
    WorkerDetail, WorkerLifecycleAck, WorkerStatus, WorkerSummary,
    WorkingDirectoryRepositoryAccessRequest, WorkingDirectoryRequest,
    WorkingDirectoryStatus as CatalogWorkingDirectoryStatus, WorkspaceApiRef,
};
use crate::config_bundle::{
    ConfigBundle, ConfigBundleAvailability, ConfigBundleSummary, validate_config_bundle,
    validate_config_bundle_ref,
};
use crate::diagnostics::{DiagnosticSeverity, RuntimeDiagnostic};
use crate::error::RuntimeError;
use crate::execution::WorkerExecutionRestoreRequest;
use crate::execution::{
    WorkerExecutionBackend, WorkerExecutionBackendRef, WorkerExecutionOperation,
    WorkerExecutionResult, WorkerExecutionSpawnRequest, WorkerExecutionSpawnResult,
    WorkerExecutionStopRequest, WorkerLifecycleOperationId, WorkerSessionHistoryRequest,
    WorkerSessionObservationRequest, WorkspaceConfigFetchRequest, WorkspaceConfigFetchResult,
};
#[cfg(feature = "fs-store")]
use crate::fs_store::{
    FsRuntimeStore, FsRuntimeStoreOptions, PersistedRuntimeState, PersistedWorkerCreateOperation,
    PersistedWorkerExecution, PersistedWorkerExecutionBinding, PersistedWorkerExecutionState,
    PersistedWorkerLifecycleOperation, PersistedWorkerRecord, PersistedWorkerRestoreAdmission,
    PersistedWorkerRestoreFinalization, PersistedWorkerRestoreMode,
    PersistedWorkerRestoreOperation, RestoreFinalizationEvidence,
};
use crate::identity::{WorkerId, WorkerRef};
use crate::interaction::{WorkerInput, WorkerInputKind, WorkerInteractionAck};
use crate::management::{
    RuntimeBackendKind, RuntimeOptions, RuntimeStatus, RuntimeSummary, WorkerDeleteResult,
};
#[cfg(feature = "ws-server")]
use crate::observation::{WorkerObservationCursor, WorkerObservationEvent};
use crate::profile_archive::ProfileSourceArchiveRef;
use crate::resource::{
    BackendResourceClient, BackendResourceError, BackendResourceFetchRequest, BackendResourceKind,
    REPOSITORY_SSH_ACCESS_CONTENT_TYPE, RepositorySshAccessSecret,
};
#[cfg(feature = "fs-store")]
use crate::retention::{
    FsWorkerRetentionProvider, WorkerRetentionExecutionRequest, WorkerRetentionExecutionResult,
    WorkerRetentionInventory, WorkerRetentionInventorySnapshot, WorkerRetentionProvider,
};
use protocol::control_failure::RuntimeControlCause;
use protocol::startup_failure::{
    StartupFailurePhase, StartupPersistenceOutcome, StartupSecondaryFailure,
};
use protocol::subscription::{
    EventSubscriptionSelector, SubscriptionEventPayload, SubscriptionSnapshot,
    SubscriptionValidationError, SubscriptionWorkdirId, SubscriptionWorker, SubscriptionWorkerId,
    SubscriptionWorkerState, SubscriptionWorkerWorkdirAttachment,
};
use protocol::{Event, Method};
use runtime_api::startup::{
    CompensationOutcome, CreationAcceptance, ExecutionOutcome, FinalizeFacts, FinalizeStage,
    StartupBoundaryCause, StartupBoundaryReason, StartupCause, StartupCorrelation,
    StartupOperationFacts, WorkerCreateFailure,
};
use server_api::WorkerRestoreState;
use std::collections::BTreeMap;
#[cfg(feature = "ws-server")]
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
#[cfg(feature = "ws-server")]
use tokio::sync::broadcast;
use tokio::sync::mpsc;
use uuid::Uuid;

include!("runtime/lifecycle.rs");
pub(crate) mod cancel;
mod publication;
pub(crate) use cancel::CancelRequestResult;
mod workdir_attachments;
mod workdir_capacity;
mod workdir_session;
pub(crate) use workdir_attachments::WorkdirAttachmentsGuard;

#[cfg(feature = "fs-store")]
#[derive(Clone, Copy)]
enum WorkerRetentionMode<'a> {
    Execute,
    CompletedOnly(&'a RuntimeWorkspaceScope),
}

#[derive(Debug)]
enum WorkdirOperation {
    Use(usize),
    Cleanup,
}

/// Transient admission authority, not persisted cleanup or recovery state.
#[derive(Debug)]
struct WorkdirOperationGuard {
    state: Weak<Mutex<RuntimeState>>,
    ids: Vec<String>,
    cleanup: bool,
}

impl Drop for WorkdirOperationGuard {
    fn drop(&mut self) {
        let Some(state) = self.state.upgrade() else {
            return;
        };
        let mut state = state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for id in &self.ids {
            match state.workdir_operations.get_mut(id) {
                Some(WorkdirOperation::Use(count)) if !self.cleanup && *count > 1 => *count -= 1,
                Some(WorkdirOperation::Use(_)) if !self.cleanup => {
                    state.workdir_operations.remove(id);
                }
                Some(WorkdirOperation::Cleanup) if self.cleanup => {
                    state.workdir_operations.remove(id);
                }
                _ => {}
            }
        }
    }
}

impl WorkdirOperationGuard {
    fn reserve<'a>(
        state: &Arc<Mutex<RuntimeState>>,
        ids: impl IntoIterator<Item = &'a str>,
    ) -> Result<Self, RuntimeError> {
        let mut ids: Vec<String> = ids.into_iter().map(str::to_string).collect();
        ids.sort();
        ids.dedup();
        let mut current = state.lock().map_err(|_| RuntimeError::StatePoisoned)?;
        current.ensure_running()?;
        for id in &ids {
            current.ensure_workdir_not_removing(id)?;
        }
        for id in &ids {
            match current
                .workdir_operations
                .entry(id.clone())
                .or_insert(WorkdirOperation::Use(0))
            {
                WorkdirOperation::Use(count) => *count += 1,
                WorkdirOperation::Cleanup => {
                    unreachable!("cleanup admission checked under state lock")
                }
            }
        }
        Ok(Self {
            state: Arc::downgrade(state),
            ids,
            cleanup: false,
        })
    }
}

fn workdir_operation_busy(id: &str, action: &str, blocking: &WorkdirOperation) -> RuntimeError {
    let (busy_reason, active_use_count) = match blocking {
        WorkdirOperation::Use(count) => ("active_use", *count),
        WorkdirOperation::Cleanup => ("cleanup_in_progress", 0),
    };
    tracing::warn!(target: "yoi::workdir_cleanup",
        working_directory_id = id,
        action,
        busy_source = "runtime_operation",
        busy_reason,
        active_use_count,
        "Workdir operation blocked by busy resource");
    RuntimeError::WorkingDirectory(
        crate::working_directory::WorkingDirectoryDiagnostic::for_reason(
            workdir::management_failure::WorkdirManagementReason::CleanupResourceBusy,
            "Workdir has an in-progress operation; retry after it finishes",
        ),
    )
}

/// Workspace-scoped Runtime authorization context supplied by a trusted backend.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct RuntimeWorkspaceScope {
    pub workspace_id: String,
    pub server_id: String,
}

impl RuntimeWorkspaceScope {
    pub fn new(workspace_id: impl Into<String>, server_id: impl Into<String>) -> Self {
        Self {
            workspace_id: workspace_id.into(),
            server_id: server_id.into(),
        }
    }
}

const SUBSCRIPTION_QUEUE_CAPACITY: usize = 256;

#[cfg(feature = "fs-store")]
fn session_public_source_unavailable(
    source: &runtime_api::SessionPublicSource,
    error: &RuntimeError,
) -> Option<(runtime_api::SessionPublicUnavailableReason, &'static str)> {
    use runtime_api::SessionPublicUnavailableReason as Reason;

    match (source, error) {
        (
            runtime_api::SessionPublicSource::Retained { .. },
            RuntimeError::WorkerNotFound { .. },
        ) => Some((
            Reason::RetentionMissing,
            "retained Session storage is missing",
        )),
        (runtime_api::SessionPublicSource::Archived { .. }, RuntimeError::StoreMissing { .. }) => {
            Some((
                Reason::ArchiveIncomplete,
                "committed Session archive is incomplete",
            ))
        }
        (runtime_api::SessionPublicSource::Archived { .. }, RuntimeError::StoreCorrupt { .. }) => {
            Some((
                Reason::ArchiveIncomplete,
                "committed Session archive failed integrity validation",
            ))
        }
        (_, RuntimeError::StoreIo { .. } | RuntimeError::StoreCommitOutcomeUnknown { .. }) => {
            Some((Reason::StorageUnavailable, "Session storage is unavailable"))
        }
        _ => None,
    }
}

const WORKER_DELETE_FAILURE_DIAGNOSTIC_CODE: &str = "worker_delete_persistence_failed";
const WORKER_DELETE_FAILURE_DIAGNOSTIC_MESSAGE: &str =
    "Worker metadata deletion failed; the persisted Worker identity was retained for retry";
const WORKER_DELETE_FAILURE_MESSAGE_MAX_BYTES: usize = 256;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum WorkerRestoreMode {
    Explicit,
    Automatic,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum RestoreRecoveryAction {
    Continue,
    ReclaimUncommitted,
}

#[cfg(feature = "fs-store")]
impl From<WorkerRestoreMode> for PersistedWorkerRestoreMode {
    fn from(mode: WorkerRestoreMode) -> Self {
        match mode {
            WorkerRestoreMode::Explicit => Self::Explicit,
            WorkerRestoreMode::Automatic => Self::Automatic,
        }
    }
}

#[cfg(feature = "fs-store")]
impl From<PersistedWorkerRestoreMode> for WorkerRestoreMode {
    fn from(mode: PersistedWorkerRestoreMode) -> Self {
        match mode {
            PersistedWorkerRestoreMode::Explicit => Self::Explicit,
            PersistedWorkerRestoreMode::Automatic => Self::Automatic,
        }
    }
}

/// Runtime-internal restore result consumed by both embedded and HTTP
/// providers. Typed owner-selected causes and startup observations travel with
/// the existing request receipt; detailed backend Display errors remain in logs.
/// Saved observations do not grant disclosure or retry authority.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RuntimeWorkerRestoreResult {
    pub state: WorkerRestoreState,
    pub worker: Option<WorkerDetail>,
    pub reason_code: Option<String>,
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control: Option<protocol::control_failure::RuntimeControlCause>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub startup: Option<runtime_api::WorkerStartupFailure>,
}

impl RuntimeWorkerRestoreResult {
    fn accepted(worker: WorkerDetail) -> Self {
        Self {
            state: WorkerRestoreState::Accepted,
            worker: Some(worker),
            reason_code: None,
            message: None,
            control: None,
            startup: None,
        }
    }

    fn failed(
        state: WorkerRestoreState,
        control: RuntimeControlCause,
        reason_code: &'static str,
        message: impl Into<String>,
    ) -> Self {
        Self {
            state,
            worker: None,
            reason_code: Some(reason_code.to_string()),
            message: Some(message.into()),
            control: Some(control),
            startup: None,
        }
    }

    /// Retain the execution owner's structured primary and independent secondary
    /// observations. Settlement remains in `state`; neither Display nor the
    /// legacy diagnostic code classifies a cause or authorizes another attempt.
    fn with_execution_failure(mut self, result: &WorkerExecutionResult) -> Self {
        self.startup =
            result
                .startup_failure
                .as_ref()
                .map(|primary| runtime_api::WorkerStartupFailure {
                    primary: primary.clone(),
                    secondary: result.secondary_failures.clone(),
                    resources: result.startup_resources,
                    persistence: result.startup_failure_persistence,
                    io_kind: result.startup_io_kind,
                });
        self
    }

    fn superseded_by_stop(pending: Option<PendingWorkerRestore>) -> Self {
        let (code, message) = match pending {
            Some(pending) if pending.commit == RestoreCommitFact::Committed => (
                "worker_restore_committed_then_stopped",
                "Restore committed, then its execution was stopped; prior durable effects are not rolled back",
            ),
            Some(pending) if pending.commit == RestoreCommitFact::LegacyUnknown => (
                "worker_restore_unknown_decision_then_stopped",
                "Restore execution was stopped; its earlier commit decision remains unknown",
            ),
            Some(pending) if pending.source_repair_possible => (
                "worker_restore_source_repair_then_stopped",
                "Uncommitted Restore was stopped; prior source repair effects may remain",
            ),
            _ => (
                "worker_restore_superseded_by_stop",
                "Worker Restore was superseded by confirmed Stop",
            ),
        };
        Self::failed(
            WorkerRestoreState::Superseded,
            RuntimeControlCause::ExecutionRejected,
            code,
            message,
        )
    }

    fn into_legacy_result(self) -> Result<WorkerDetail, RuntimeError> {
        match (self.state, self.worker) {
            (WorkerRestoreState::Accepted, Some(worker)) => Ok(worker),
            _ => Err(RuntimeError::InvalidRequest(
                self.message
                    .unwrap_or_else(|| "Worker restore did not commit".to_string()),
            )),
        }
    }
}

#[derive(Clone, Debug)]
pub struct RuntimeSubscriptionUpdate {
    pub payload: SubscriptionEventPayload,
}

#[derive(Debug, thiserror::Error)]
pub enum RuntimeSubscriptionRecvError {
    #[error("Runtime event subscription lagged and requires a fresh snapshot")]
    Lagged,
    #[error("Runtime event subscription closed")]
    Closed,
}

/// A gap-free snapshot/live subscription owned by one Runtime connection.
/// Dropping the subscription removes its bounded producer queue.
pub struct RuntimeEventSelectorSubscription {
    subscription_id: u64,
    selector: EventSubscriptionSelector,
    snapshot: SubscriptionSnapshot,
    receiver: mpsc::Receiver<RuntimeSubscriptionUpdate>,
    lagged: Arc<AtomicBool>,
    runtime: Weak<Mutex<RuntimeState>>,
}

impl RuntimeEventSelectorSubscription {
    pub fn selector(&self) -> &EventSubscriptionSelector {
        &self.selector
    }

    pub fn snapshot(&self) -> &SubscriptionSnapshot {
        &self.snapshot
    }

    pub async fn recv(
        &mut self,
    ) -> Result<RuntimeSubscriptionUpdate, RuntimeSubscriptionRecvError> {
        if self.lagged.load(Ordering::Acquire) {
            self.receiver.close();
            return Err(RuntimeSubscriptionRecvError::Lagged);
        }
        match self.receiver.recv().await {
            Some(_) if self.lagged.load(Ordering::Acquire) => {
                self.receiver.close();
                Err(RuntimeSubscriptionRecvError::Lagged)
            }
            Some(update) => Ok(update),
            None if self.lagged.load(Ordering::Acquire) => {
                Err(RuntimeSubscriptionRecvError::Lagged)
            }
            None => Err(RuntimeSubscriptionRecvError::Closed),
        }
    }
}

impl Drop for RuntimeEventSelectorSubscription {
    fn drop(&mut self) {
        let Some(runtime) = self.runtime.upgrade() else {
            return;
        };
        if let Ok(mut state) = runtime.lock() {
            state.subscriptions.remove(&self.subscription_id);
        }
    }
}

/// Domain entity managing Worker lifecycles and Runtime-local resources.
///
/// Memory-backed by default, with persistence provided by `fs-store`. Workspace registry
/// projections do not authorize controller input admission. Scoped operations validate current
/// Workspace membership and delegate to execution backends/controllers. Per-Worker operation
/// locks serialize lifecycle changes.
///
/// Workdir cleanup reserves target IDs under the state mutex, then inspects and deletes files
/// outside it. Conflicting use/cleanup of the same target is rejected without blocking unrelated
/// Worker observations on long I/O. Transient reservations replace neither durable deletion
/// evidence nor Backend attachment authority.
///
/// Restore/Stop separate settled status from pending operations, persisting intent before backend
/// side effects. Pending operations reject conflicting input, lifecycle, deletion, and retention
/// even when status appears Idle/Stopped. Startup reconciles pending Stop first and does not
/// auto-restore Workers whose stop is confirmed and committed. Restore reuses the same operation
/// ID; candidates with uncertain commit/cleanup are not replaced by new executions. Successful
/// commit publishes backend observation registration and buffered protocol events; rollback
/// discards the candidate.
#[derive(Clone, Debug)]
pub struct Runtime {
    inner: Arc<Mutex<RuntimeState>>,
    worker_operations: Arc<Mutex<BTreeMap<WorkerId, Arc<Mutex<()>>>>>,
    restore_continuations: Arc<restore_continuation::RestoreContinuations>,
    #[cfg(all(feature = "fs-store", any(test, feature = "test-support")))]
    physical_removal_fault: Arc<Mutex<Option<std::path::PathBuf>>>,
}

struct WorkerOperationLease {
    worker_id: WorkerId,
    operation_lock: Arc<Mutex<()>>,
    registry: Arc<Mutex<BTreeMap<WorkerId, Arc<Mutex<()>>>>>,
}

impl std::ops::Deref for WorkerOperationLease {
    type Target = Mutex<()>;

    fn deref(&self) -> &Self::Target {
        self.operation_lock.as_ref()
    }
}

impl Drop for WorkerOperationLease {
    fn drop(&mut self) {
        let mut registry = match self.registry.lock() {
            Ok(registry) => registry,
            Err(poisoned) => poisoned.into_inner(),
        };
        if Arc::strong_count(&self.operation_lock) == 2
            && registry
                .get(&self.worker_id)
                .is_some_and(|current| Arc::ptr_eq(current, &self.operation_lock))
        {
            registry.remove(&self.worker_id);
        }
    }
}

/// Irreversible admission exclusion, independent of the removable Worker aggregate.
/// A saved response is historical: retries still require a fresh backend absence check.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SubjectCreateRecoveryFence {
    pub(crate) request: runtime_api::SubjectCreateRecoveryRequest,
    pub(crate) response: Option<runtime_api::SubjectCreateRecoveryResponse>,
}

impl Runtime {
    pub fn recover_subject_create_scoped(
        &self,
        scope: &RuntimeWorkspaceScope,
        request: runtime_api::SubjectCreateRecoveryRequest,
    ) -> Result<runtime_api::SubjectCreateRecoveryResponse, RuntimeError> {
        if request.workspace_id != scope.workspace_id
            || request.create_fingerprint.trim().is_empty()
            || request.operation_id.trim().is_empty()
            || request.create_fingerprint.len() > 512
            || request.operation_id.len() > 512
        {
            return Err(RuntimeError::InvalidRequest(
                "invalid Subject create recovery identity".into(),
            ));
        }
        let lease = self.worker_operation_lock(request.worker_id)?;
        let _operation = lease.lock().map_err(|_| RuntimeError::StatePoisoned)?;
        let backend = {
            let mut state = self.lock()?;
            state.ensure_running()?;
            // A memory-only Runtime cannot issue durable proof.
            if state.backend == RuntimeBackendKind::Memory {
                return Err(RuntimeError::InvalidRequest(
                    "Subject create recovery requires durable storage".into(),
                ));
            }
            state.ensure_workspace_owner(scope, false)?;
            if state.workers.contains_key(&request.worker_id) {
                return Err(RuntimeError::InvalidRequest(
                    "Subject create catalog record is still present".into(),
                ));
            }
            if let Some(saved) = state.subject_create_recovery_fences.get(&request.worker_id) {
                if saved.request != request {
                    return Err(RuntimeError::InvalidRequest(
                        "different Subject create recovery is retained".into(),
                    ));
                }
            } else {
                state.ensure_workspace_owner(scope, true)?;
                state.subject_create_recovery_fences.insert(
                    request.worker_id,
                    SubjectCreateRecoveryFence {
                        request: request.clone(),
                        response: None,
                    },
                );
            }
            // Never roll back admission exclusion, including uncertain persistence failures.
            // Persist it before even checking backend availability.
            state.persist_runtime_snapshot()?;
            state.execution_backend.clone().ok_or_else(|| {
                RuntimeError::InvalidRequest(
                    "Subject create execution absence cannot be confirmed".into(),
                )
            })?
        };
        backend
            .recover_subject_create(&request)
            .map_err(RuntimeError::InvalidRequest)?;
        let response = runtime_api::SubjectCreateRecoveryResponse {
            workspace_id: request.workspace_id.clone(),
            worker_id: request.worker_id,
            create_fingerprint: request.create_fingerprint.clone(),
            operation_id: request.operation_id.clone(),
        };
        let mut state = self.lock()?;
        state
            .subject_create_recovery_fences
            .get_mut(&request.worker_id)
            .expect("recovery fence retained under Worker operation lock")
            .response = Some(response.clone());
        state.persist_runtime_snapshot()?;
        Ok(response)
    }

    /// Reserves the actual Controller while the Host reconciles final saved Journal material.
    /// A Runtime restart loses proof of a reservation, never reconstructs it from Worker status.
    pub fn subject_release_scoped(
        &self,
        scope: &RuntimeWorkspaceScope,
        request: runtime_api::SubjectReleaseRequest,
    ) -> Result<runtime_api::SubjectReleaseResponse, RuntimeError> {
        #[cfg(feature = "fs-store")]
        {
            self.subject_release_with_sources(scope, request)
        }
        #[cfg(not(feature = "fs-store"))]
        {
            let _ = (scope, request);
            // Without producer-owned sources no complete recording scope can be proven.
            // Reject before reserving a Controller or publishing a release intention.
            Err(RuntimeError::RecordingSourceUnavailable {
                message: "Subject release requires producer-owned filesystem sources".into(),
            })
        }
    }

    fn reserve_workdir_use<'a>(
        &self,
        ids: impl IntoIterator<Item = &'a str>,
    ) -> Result<WorkdirOperationGuard, RuntimeError> {
        WorkdirOperationGuard::reserve(&self.inner, ids)
    }

    /// Create a memory-backed Runtime with generated identity.
    pub fn new_memory() -> Self {
        Self::with_options(RuntimeOptions::default())
    }

    /// Create a memory-backed Runtime with explicit options.
    pub fn with_options(options: RuntimeOptions) -> Self {
        let state = RuntimeState::new(options.display_name);
        Self {
            inner: Arc::new(Mutex::new(state)),
            worker_operations: Arc::new(Mutex::new(BTreeMap::new())),
            restore_continuations: Arc::default(),
            #[cfg(all(feature = "fs-store", any(test, feature = "test-support")))]
            physical_removal_fault: Arc::default(),
        }
    }

    /// Create a memory-backed Runtime with an attached execution backend.
    pub fn with_execution_backend(
        options: RuntimeOptions,
        backend: Arc<dyn WorkerExecutionBackend>,
    ) -> Result<Self, RuntimeError> {
        let runtime = Self::with_options(options);
        runtime.install_execution_backend(backend)?;
        Ok(runtime)
    }

    pub fn install_backend_resource_client(
        &self,
        client: Arc<dyn BackendResourceClient>,
    ) -> Result<(), RuntimeError> {
        self.lock()?.backend_resource_client = Some(BackendResourceClientRef(client));
        Ok(())
    }

    pub fn install_workspace_backend_resource_client(
        &self,
        workspace_id: impl Into<String>,
        client: Arc<dyn BackendResourceClient>,
    ) -> Result<(), RuntimeError> {
        let workspace_id = workspace_id.into();
        if workspace_id.trim().is_empty() {
            return Err(RuntimeError::InvalidRequest(
                "Backend resource client Workspace id is empty".to_string(),
            ));
        }
        self.lock()?
            .workspace_backend_resource_clients
            .insert(workspace_id, BackendResourceClientRef(client));
        Ok(())
    }

    /// Create or restore a filesystem-backed Runtime.
    ///
    /// The store is scoped by `options.root`; if the directory already exists,
    /// persisted state is loaded and validated. If it does not exist, a fresh
    /// Runtime is initialized and durable files are created before return.
    #[cfg(feature = "fs-store")]
    pub fn with_fs_store(options: FsRuntimeStoreOptions) -> Result<Self, RuntimeError> {
        Self::with_fs_store_inner(options, None)
    }

    /// Create or restore a filesystem-backed Runtime with an execution backend.
    #[cfg(feature = "fs-store")]
    pub fn with_fs_store_and_execution_backend(
        options: FsRuntimeStoreOptions,
        backend: Arc<dyn WorkerExecutionBackend>,
    ) -> Result<Self, RuntimeError> {
        Self::with_fs_store_inner(options, Some(WorkerExecutionBackendRef::new(backend)?))
    }

    #[cfg(feature = "fs-store")]
    fn with_fs_store_inner(
        options: FsRuntimeStoreOptions,
        execution_backend: Option<WorkerExecutionBackendRef>,
    ) -> Result<Self, RuntimeError> {
        let opened = FsRuntimeStore::open_or_create(options.root, &options.runtime_id)?;
        let mut state = if let Some(persisted) = opened.state {
            RuntimeState::from_persisted(persisted, opened.store)?
        } else {
            let state = RuntimeState::new_fs_backed(options.display_name, opened.store);
            state.persist_runtime_snapshot()?;
            state
        };
        state.execution_backend = execution_backend;
        // Initialize legacy observation tokens durably before exposing an observation.
        state.persist_workers()?;
        let runtime = Self {
            inner: Arc::new(Mutex::new(state)),
            worker_operations: Arc::new(Mutex::new(BTreeMap::new())),
            restore_continuations: Arc::default(),
            #[cfg(all(feature = "fs-store", any(test, feature = "test-support")))]
            physical_removal_fault: Arc::default(),
        };
        runtime.restore_persisted_worker_executions()?;
        Ok(runtime)
    }

    /// Management-plane summary.
    pub fn summary(&self) -> Result<RuntimeSummary, RuntimeError> {
        let state = self.lock()?;
        let mut active_worker_count = 0;
        let mut stopped_worker_count = 0;
        for worker in state.workers.values() {
            if !worker.execution_metadata_available() {
                continue;
            }
            match worker.status() {
                WorkerStatus::Idle | WorkerStatus::Running | WorkerStatus::Paused => {
                    active_worker_count += 1;
                }
                WorkerStatus::Stopped => stopped_worker_count += 1,
            }
        }

        Ok(RuntimeSummary {
            display_name: state.display_name.clone(),
            backend: state.backend,
            status: state.status,
            worker_count: state.workers.len(),
            active_worker_count,
            stopped_worker_count,
            diagnostic_count: state.diagnostics.len(),
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
            worker_creation_available: state.execution_backend.is_some(),
        })
    }

    /// Current Runtime lifecycle state.
    pub fn status(&self) -> Result<RuntimeStatus, RuntimeError> {
        Ok(self.lock()?.status)
    }

    /// Store a backend-synced Profile/config bundle for later Worker creation.
    pub fn store_config_bundle(
        &self,
        bundle: ConfigBundle,
    ) -> Result<ConfigBundleAvailability, RuntimeError> {
        validate_config_bundle(&bundle)?;
        let mut state = self.lock()?;
        state.ensure_running()?;
        let reference = ConfigBundleRef {
            id: bundle.metadata.id.clone(),
            digest: bundle.metadata.digest.clone(),
        };
        let summary = bundle.summary();
        if let Some(existing) = state.config_bundles.get(&bundle.metadata.id) {
            if existing.metadata.digest != bundle.metadata.digest {
                return Err(RuntimeError::ConfigBundleDigestMismatch {
                    bundle_id: bundle.metadata.id.clone(),
                    expected_digest: existing.metadata.digest.clone(),
                    actual_digest: bundle.metadata.digest.clone(),
                });
            }
            return Ok(ConfigBundleAvailability {
                reference,
                summary: existing.summary(),
            });
        }
        state
            .config_bundles
            .insert(bundle.metadata.id.clone(), bundle);
        state.persist_runtime_snapshot()?;
        Ok(ConfigBundleAvailability { reference, summary })
    }

    /// List synced config bundles known to this Runtime.
    pub fn list_config_bundles(&self) -> Result<Vec<ConfigBundleSummary>, RuntimeError> {
        Ok(self
            .lock()?
            .config_bundles
            .values()
            .map(ConfigBundle::summary)
            .collect())
    }

    /// Validate that a config bundle reference is present and digest-matched.
    pub fn check_config_bundle(
        &self,
        reference: &ConfigBundleRef,
    ) -> Result<ConfigBundleAvailability, RuntimeError> {
        let state = self.lock()?;
        state.check_config_bundle_ref(reference)
    }

    /// Notify the execution backend of the Workspace's current immutable
    /// Prompt projection. The Runtime keeps this cache outside persisted Worker
    /// restore authority.
    pub fn observe_workspace_prompt_projection(
        &self,
        projection: worker::WorkspacePromptProjection,
    ) -> Result<(), RuntimeError> {
        let backend = {
            let state = self.lock()?;
            state.ensure_running()?;
            state.execution_backend.clone().ok_or_else(|| {
                RuntimeError::ExecutionBackendUnavailable {
                    message:
                        "Workspace Prompt projection notification requires an execution backend"
                            .to_string(),
                }
            })?
        };
        backend
            .observe_workspace_prompt_projection(projection)
            .map_err(|message| RuntimeError::ExecutionBackendUnavailable { message })
    }

    /// Stop the Runtime.  v0 keeps data readable after stop, but rejects new
    /// create/send/worker lifecycle mutations.
    pub fn stop_runtime(&self) -> Result<(), RuntimeError> {
        let mut state = self.lock()?;
        if state.status == RuntimeStatus::Stopped {
            return Ok(());
        }
        state.status = RuntimeStatus::Stopped;
        state.persist_runtime_snapshot()?;
        state.persist_workers()?;
        Ok(())
    }

    /// Create a Runtime-owned working directory through the attached execution backend.
    pub fn create_working_directory(
        &self,
        mut request: WorkingDirectoryRequest,
    ) -> Result<CatalogWorkingDirectoryStatus, RuntimeError> {
        let id = request
            .backend_workdir_id
            .get_or_insert_with(|| {
                crate::working_directory::next_working_directory_id(&request.repository.id)
            })
            .clone();
        let _operation = self.reserve_workdir_use([id.as_str()])?;
        let backend = {
            let state = self.lock()?;
            state.ensure_running()?;
            state.execution_backend.clone().ok_or_else(|| {
                RuntimeError::ExecutionBackendUnavailable {
                    message: "working directory creation requires an execution backend".to_string(),
                }
            })?
        };
        backend
            .create_working_directory(&request)
            .map_err(RuntimeError::from)
    }

    pub async fn create_working_directory_from_resource(
        &self,
        mut request: WorkingDirectoryRequest,
    ) -> Result<CatalogWorkingDirectoryStatus, RuntimeError> {
        if let Some(ssh) = request
            .materialization
            .as_mut()
            .and_then(|materialization| materialization.ssh.as_mut())
        {
            self.resolve_repository_access_resource(ssh).await?;
        }
        self.create_working_directory(request)
    }

    pub async fn observe_repository_ref_from_resource(
        &self,
        mut request: RepositoryRefObservationRequest,
    ) -> Result<RepositoryRefObservation, RuntimeError> {
        if let Some(ssh) = request
            .materialization
            .as_mut()
            .and_then(|materialization| materialization.ssh.as_mut())
        {
            self.resolve_repository_access_resource(ssh).await?;
        }
        self.observe_repository_ref(request)
    }

    pub fn observe_repository_ref(
        &self,
        request: RepositoryRefObservationRequest,
    ) -> Result<RepositoryRefObservation, RuntimeError> {
        let backend = {
            let state = self.lock()?;
            state.ensure_running()?;
            state.execution_backend.clone().ok_or_else(|| {
                RuntimeError::ExecutionBackendUnavailable {
                    message: "Repository ref observation requires an execution backend".to_string(),
                }
            })?
        };
        backend
            .observe_repository_ref(&request)
            .map_err(RuntimeError::from)
    }

    pub fn authorize_working_directory_repository_access(
        &self,
        request: WorkingDirectoryRepositoryAccessRequest,
    ) -> Result<(), RuntimeError> {
        let _operation = self.reserve_workdir_use([request.working_directory_id.as_str()])?;
        let backend = {
            let state = self.lock()?;
            state.ensure_running()?;
            state.execution_backend.clone().ok_or_else(|| {
                RuntimeError::ExecutionBackendUnavailable {
                    message: "working directory Repository access requires an execution backend"
                        .to_string(),
                }
            })?
        };
        backend
            .authorize_working_directory_repository_access(&request)
            .map_err(RuntimeError::from)
    }

    async fn resolve_repository_access_resource(
        &self,
        ssh: &mut crate::catalog::RepositorySshMaterializationAccess,
    ) -> Result<(), RuntimeError> {
        if ssh.credential_candidates.is_empty() {
            return Err(RuntimeError::InvalidRequest(
                "Repository SSH access requires at least one credential candidate".to_string(),
            ));
        }
        if ssh
            .credential_candidates
            .iter()
            .all(|candidate| !candidate.private_key.expose().is_empty())
            && !ssh.known_hosts_entry.expose().is_empty()
        {
            return Ok(());
        }
        let (client, runtime_id) = {
            let state = self.lock()?;
            let client = state
                .workspace_backend_resource_clients
                .get(&ssh.secret_resource.workspace_id)
                .cloned()
                .or_else(|| state.backend_resource_client.clone())
                .ok_or_else(|| {
                    RuntimeError::InvalidRequest(format!(
                        "Backend Repository access resource client is unavailable for Workspace `{}`",
                        ssh.secret_resource.workspace_id
                    ))
                })?;
            let runtime_id = state.runtime_identity.clone().ok_or_else(|| {
                RuntimeError::InvalidRequest("Runtime identity is unavailable".to_string())
            })?;
            (client, runtime_id)
        };
        tracing::info!(
            target: "yoi::repository_access",
            event = "repository_access_resource_fetch_started",
            workspace_id = %ssh.secret_resource.workspace_id,
            resource_id = %ssh.secret_resource.resource_id,
            runtime_id = %runtime_id,
            credential_candidate_count = ssh.credential_candidates.len(),
            "fetching Repository SSH access resource from Workspace Backend"
        );
        let mut response = client
            .0
            .fetch_resource(BackendResourceFetchRequest {
                handle: ssh.secret_resource.clone(),
                runtime_id: runtime_id.clone(),
                worker_id: None,
                audit_correlation_id: ssh.secret_resource.audit_correlation_id.clone(),
            })
            .await
            .map_err(repository_resource_error)?;
        if response.kind != BackendResourceKind::RepositorySshAccess
            || response.content_type != REPOSITORY_SSH_ACCESS_CONTENT_TYPE
            || response.resource_id != ssh.secret_resource.resource_id
            || response.digest != ssh.secret_resource.digest
            || response.bytes.len() as u64 > ssh.secret_resource.max_bytes
        {
            return Err(RuntimeError::InvalidRequest(
                "Backend Repository SSH access resource response was invalid".to_string(),
            ));
        }
        let secret = serde_json::from_slice::<RepositorySshAccessSecret>(&response.bytes);
        response.bytes.fill(0);
        let mut secret = secret.map_err(|_| {
            RuntimeError::InvalidRequest(
                "Backend Repository SSH access resource payload was invalid".to_string(),
            )
        })?;
        if secret.credential_candidates.len() != ssh.credential_candidates.len()
            || secret
                .credential_candidates
                .iter()
                .zip(&ssh.credential_candidates)
                .any(|(secret, metadata)| {
                    secret.credential_id != metadata.credential_id
                        || secret.public_key_fingerprint != metadata.public_key_fingerprint
                })
        {
            return Err(RuntimeError::InvalidRequest(
                "Backend Repository SSH access resource credential metadata was invalid"
                    .to_string(),
            ));
        }
        for (candidate, secret) in ssh
            .credential_candidates
            .iter_mut()
            .zip(&mut secret.credential_candidates)
        {
            candidate.private_key =
                crate::catalog::SensitiveString::new(std::mem::take(&mut secret.private_key));
        }
        ssh.known_hosts_entry =
            crate::catalog::SensitiveString::new(std::mem::take(&mut secret.known_hosts_entry));
        tracing::info!(
            target: "yoi::repository_access",
            event = "repository_access_resource_fetch_succeeded",
            workspace_id = %ssh.secret_resource.workspace_id,
            resource_id = %ssh.secret_resource.resource_id,
            runtime_id = %runtime_id,
            credential_candidate_count = ssh.credential_candidates.len(),
            "fetched Repository SSH access resource from Workspace Backend"
        );
        Ok(())
    }

    pub async fn authorize_working_directory_repository_access_from_resource(
        &self,
        mut request: WorkingDirectoryRepositoryAccessRequest,
    ) -> Result<(), RuntimeError> {
        let materialization_runtime_id = request.materialization.runtime_id.clone();
        let ssh = request.materialization.ssh.as_mut().ok_or_else(|| {
            RuntimeError::InvalidRequest("Repository SSH access metadata is missing".to_string())
        })?;
        if let Err(error) = self.resolve_repository_access_resource(ssh).await {
            tracing::warn!(
                target: "yoi::repository_access",
                event = "repository_access_resource_fetch_failed",
                workspace_id = %ssh.secret_resource.workspace_id,
                resource_id = %ssh.secret_resource.resource_id,
                runtime_id = %materialization_runtime_id,
                error = %error,
                "failed to fetch Repository SSH access resource from Workspace Backend"
            );
            return Err(error);
        }
        self.authorize_working_directory_repository_access(request)
    }

    /// List Runtime-owned working directories through the attached execution backend.
    pub fn list_working_directories(
        &self,
    ) -> Result<Vec<CatalogWorkingDirectoryStatus>, RuntimeError> {
        let backend = {
            let state = self.lock()?;
            state.ensure_running()?;
            state.execution_backend.clone().ok_or_else(|| {
                RuntimeError::ExecutionBackendUnavailable {
                    message: "working directory listing requires an execution backend".to_string(),
                }
            })?
        };
        let statuses = backend.list_working_directories();
        self.annotate_working_directory_statuses(statuses)
    }

    /// Get a Runtime-owned working directory status.
    pub fn working_directory(
        &self,
        working_directory_id: &str,
    ) -> Result<CatalogWorkingDirectoryStatus, RuntimeError> {
        let backend = {
            let state = self.lock()?;
            state.ensure_running()?;
            state.execution_backend.clone().ok_or_else(|| {
                RuntimeError::ExecutionBackendUnavailable {
                    message: "working directory lookup requires an execution backend".to_string(),
                }
            })?
        };
        let status = backend
            .working_directory(working_directory_id)
            .map_err(RuntimeError::from)?;
        self.annotate_working_directory_status(status)
    }

    /// Open a fresh Workdir operation session in this Runtime's authorized Workspace.
    ///
    /// A same-Runtime owner Worker can be supplied as an additional persisted-binding check.
    /// Cross-Runtime callers rely on the Runtime's Workspace capability scope and the existence
    /// of the Runtime-owned materialization; Backend attachment remains occupancy authority.
    pub fn open_workdir_session_scoped(
        &self,
        scope: &RuntimeWorkspaceScope,
        working_directory_id: &str,
        owner_worker_ref: Option<&WorkerRef>,
    ) -> Result<workdir::WorkdirSessionHandle, RuntimeError> {
        let operation = self.reserve_workdir_use([working_directory_id])?;
        let backend = {
            let mut state = self.lock()?;
            state.ensure_running()?;
            state.ensure_workspace_owner(scope, false)?;

            if let Some(worker_ref) = owner_worker_ref {
                let owns_workdir = state
                    .workers
                    .get(&worker_ref.worker_id)
                    .is_some_and(|worker| {
                        worker.belongs_to_workspace(&scope.workspace_id)
                            && (worker.workdir_attachments.iter().any(|attachment| {
                                attachment.working_directory.summary.working_directory_id
                                    == working_directory_id
                            }) || worker.logical_workdir_attachments.iter().any(|attachment| {
                                attachment.working_directory_id == working_directory_id
                            }))
                    });
                if !owns_workdir {
                    return Err(RuntimeError::WorkingDirectory(
                        crate::working_directory::WorkingDirectoryDiagnostic::for_reason(
                            workdir::management_failure::WorkdirManagementReason::NotFound,
                            "working directory was not assigned to the authorized owner Worker",
                        ),
                    ));
                }
            }
            state.execution_backend.clone().ok_or_else(|| {
                RuntimeError::ExecutionBackendUnavailable {
                    message: "opening a Workdir session requires an execution backend".to_string(),
                }
            })?
        };
        backend
            .working_directory(working_directory_id)
            .map_err(RuntimeError::WorkingDirectory)?;
        let session = backend
            .open_workdir_session(working_directory_id)
            .map_err(RuntimeError::WorkingDirectory)?;
        Ok(workdir_session::scope_operations(session, operation))
    }

    /// Open a source with a Backend-authenticated current Profile ceiling.
    /// Physical binding is only the coordinate/lease source, never authority.
    pub fn open_profile_workdir_session_scoped(
        &self,
        scope: &RuntimeWorkspaceScope,
        id: &str,
        policy: &workdir::http::ProviderWorkdirSourcePolicy,
    ) -> Result<workdir::WorkdirSessionHandle, RuntimeError> {
        let operation = self.reserve_workdir_use([id])?;
        let backend = {
            let mut state = self.lock()?;
            state.ensure_running()?;
            state.ensure_workspace_owner(scope, false)?;
            state.execution_backend.clone().ok_or_else(|| {
                RuntimeError::ExecutionBackendUnavailable {
                    message: "provider source factory unavailable".into(),
                }
            })?
        };
        let source = backend
            .open_profile_workdir_session(id, policy)
            .map_err(RuntimeError::WorkingDirectory)?;
        Ok(workdir_session::scope_operations(source, operation))
    }

    /// Open under a pending binding authenticated by the Workspace Backend.
    /// Unlike owner=None this names its exact target and generation. Provider
    /// policy and resources remain in the real provider session, not a DTO.
    pub fn open_prepared_workdir_session_scoped(
        &self,
        scope: &RuntimeWorkspaceScope,
        binding: &workdir::http::PreparedWorkdirSessionBinding,
    ) -> Result<workdir::WorkdirSessionHandle, RuntimeError> {
        if [
            &binding.operation_id,
            &binding.child_id,
            &binding.expected_generation,
            &binding.worker_runtime_id,
            &binding.worker_id,
            &binding.alias,
            &binding.connection_id,
            &binding.working_directory_id,
        ]
        .iter()
        .any(|value| value.trim().is_empty())
        {
            return Err(RuntimeError::InvalidRequest(
                "incomplete prepared Workdir binding".into(),
            ));
        }
        let operation = self.reserve_workdir_use([binding.working_directory_id.as_str()])?;
        let backend = {
            let mut state = self.lock()?;
            state.ensure_running()?;
            state.ensure_workspace_owner(scope, false)?;
            let runtime_id = state.runtime_identity.as_deref().ok_or_else(|| {
                RuntimeError::InvalidRequest("provider Runtime identity is unavailable".into())
            })?;
            if runtime_id == binding.worker_runtime_id {
                let worker_id = WorkerId::parse(&binding.worker_id).ok_or_else(|| {
                    RuntimeError::InvalidRequest("invalid prepared Worker".into())
                })?;
                let worker = state
                    .workers
                    .get(&worker_id)
                    .filter(|worker| worker.belongs_to_workspace(&scope.workspace_id))
                    .ok_or_else(|| {
                        RuntimeError::InvalidRequest(
                            "prepared Worker is not in this Workspace".into(),
                        )
                    })?;
                if worker.workdir_attachments_guard.generation != binding.expected_generation {
                    return Err(RuntimeError::InvalidRequest(
                        "prepared attachment generation changed".into(),
                    ));
                }
            }
            state.execution_backend.clone().ok_or_else(|| {
                RuntimeError::ExecutionBackendUnavailable {
                    message: "prepared Workdir source requires its provider".into(),
                }
            })?
        };
        backend
            .working_directory(&binding.working_directory_id)
            .map_err(RuntimeError::WorkingDirectory)?;
        let source = backend
            .open_prepared_workdir_session(binding)
            .map_err(RuntimeError::WorkingDirectory)?;
        // Attenuate the actual provider handle; never synthesize a root scope
        // from requested capabilities or model-facing environment metadata.
        let session = workdir::WorkdirToolBroker::with_capabilities(source, binding.capabilities)
            .tool_session();
        Ok(workdir_session::scope_operations(session, operation))
    }

    /// Cleanup a Runtime-owned working directory.
    pub fn cleanup_working_directory(
        &self,
        working_directory_id: &str,
    ) -> Result<CatalogWorkingDirectoryStatus, RuntimeError> {
        self.cleanup_working_directory_with_mode(working_directory_id, false)
    }

    pub(crate) fn cleanup_working_directory_with_mode(
        &self,
        working_directory_id: &str,
        discard_partial: bool,
    ) -> Result<CatalogWorkingDirectoryStatus, RuntimeError> {
        // Admit cleanup atomically with attachment/use admission, but reserve
        // only this Workdir while the provider inspects/unlinks. No filesystem
        // work or wait for a Workdir operation may hold the global state mutex.
        let backend = {
            let mut state = self.lock()?;
            state.ensure_running()?;
            if let Some(blocking) = state.workdir_operations.get(working_directory_id) {
                return Err(workdir_operation_busy(
                    working_directory_id,
                    "cleanup_working_directory",
                    blocking,
                ));
            }
            if let Some(worker_id) = state.worker_id_for_workdir(working_directory_id) {
                return Err(RuntimeError::InvalidRequest(format!(
                    "working directory {working_directory_id} is assigned to worker {worker_id}"
                )));
            }
            if state.workers.values().any(|worker| {
                worker
                    .workdir_attachments_guard
                    .reserves_workdir(working_directory_id)
            }) {
                return Err(RuntimeError::InvalidRequest(format!(
                    "working directory {working_directory_id} has a reserved Worker route"
                )));
            }
            let backend = state.execution_backend.clone().ok_or_else(|| {
                RuntimeError::ExecutionBackendUnavailable {
                    message: "working directory cleanup requires an execution backend".to_string(),
                }
            })?;
            state
                .workdir_operations
                .insert(working_directory_id.to_string(), WorkdirOperation::Cleanup);
            backend
        };
        // Construct/drop the RAII owner outside the state guard: failure, panic
        // and request cancellation must not leave stale exclusion or deadlock.
        let _operation = WorkdirOperationGuard {
            state: Arc::downgrade(&self.inner),
            ids: vec![working_directory_id.to_string()],
            cleanup: true,
        };
        backend
            .cleanup_working_directory(working_directory_id, discard_partial)
            .map_err(RuntimeError::from)
    }

    fn annotate_working_directory_statuses(
        &self,
        statuses: Vec<CatalogWorkingDirectoryStatus>,
    ) -> Result<Vec<CatalogWorkingDirectoryStatus>, RuntimeError> {
        statuses
            .into_iter()
            .map(|status| self.annotate_working_directory_status(status))
            .collect()
    }

    fn annotate_working_directory_status(
        &self,
        status: CatalogWorkingDirectoryStatus,
    ) -> Result<CatalogWorkingDirectoryStatus, RuntimeError> {
        Ok(status)
    }

    /// Create a Worker through the canonical profile-source + execution backend path.
    pub fn create_worker(
        &self,
        request: CreateWorkerRequest,
    ) -> Result<WorkerDetail, RuntimeError> {
        self.create_worker_with_workspace(request, None)
    }

    /// Create a Worker scoped to a workspace authorization context.
    pub fn create_worker_scoped(
        &self,
        scope: &RuntimeWorkspaceScope,
        request: CreateWorkerRequest,
    ) -> Result<WorkerDetail, RuntimeError> {
        self.create_worker_with_workspace(request, Some(scope))
    }

    fn existing_worker_for_create(
        &self,
        request: &CreateWorkerRequest,
        scope: Option<&RuntimeWorkspaceScope>,
    ) -> Result<Option<WorkerDetail>, RuntimeError> {
        let mut state = self.lock()?;
        state.ensure_running()?;
        validate_create_worker_request(request)?;
        validate_create_workspace_scope(request, scope.map(|scope| scope.workspace_id.as_str()))?;
        if let Some(scope) = scope {
            state.ensure_workspace_owner(scope, false)?;
        }
        let workspace_id = scope.map(|scope| scope.workspace_id.as_str());
        if let Some(existing) = state.workers.get(&request.worker_id) {
            if existing.workspace_id.as_deref() != workspace_id {
                return Err(RuntimeError::InvalidRequest(format!(
                    "worker {} already belongs to another Workspace scope",
                    request.worker_id
                )));
            }
            let existing_request = existing.request.as_ref().ok_or_else(|| {
                RuntimeError::WorkerExecutionUnavailable {
                    worker_id: existing.worker_id,
                    message: "persisted Worker restore request is unavailable".to_string(),
                }
            })?;
            if existing_request.create_fingerprint != request.create_fingerprint
                || existing_request.backend_job != request.backend_job
                || existing_request.plugin_execution != request.plugin_execution
            {
                return Err(RuntimeError::WorkerCreateConflict {
                    worker_id: request.worker_id,
                });
            }
            return Ok(Some(existing.detail()));
        }
        Ok(None)
    }

    fn refresh_workspace_config(&self, request: &CreateWorkerRequest) -> Result<(), RuntimeError> {
        let ProfileSourceArchiveSource::WorkspaceConfig {
            archive: expected_archive,
        } = &request.profile_source
        else {
            return Ok(());
        };
        let expected = request.config_bundle.as_ref().ok_or_else(|| {
            RuntimeError::InvalidRequest(
                "Workspace Config profile source requires a config_bundle reference".to_string(),
            )
        })?;
        let workspace_api = request.workspace_api.clone().ok_or_else(|| {
            RuntimeError::InvalidRequest(
                "Workspace Config profile source requires a Workspace API reference".to_string(),
            )
        })?;
        let profile_key = match &request.profile {
            ProfileSelector::Builtin(value) | ProfileSelector::Named(value) => value.clone(),
        };
        let cache_key = format!(
            "{}\u{0}{}\u{0}{}",
            workspace_api.base_url, workspace_api.workspace_id, profile_key
        );
        let fetch_gate = {
            let mut state = self.lock()?;
            state
                .workspace_config_fetch_gates
                .entry(cache_key.clone())
                .or_insert_with(|| Arc::new(Mutex::new(())))
                .clone()
        };
        let _fetch_guard = fetch_gate.lock().map_err(|_| RuntimeError::StatePoisoned)?;
        let (backend, cached) = {
            let state = self.lock()?;
            let cached_reference = state
                .workspace_config_latest
                .get(&cache_key)
                .unwrap_or(expected);
            let cached = state
                .config_bundles
                .get(&cached_reference.id)
                .filter(|bundle| bundle.metadata.digest == cached_reference.digest)
                .map(|bundle| ConfigBundleRef {
                    id: bundle.metadata.id.clone(),
                    digest: bundle.metadata.digest.clone(),
                });
            (state.execution_backend.clone(), cached)
        };
        let backend = backend.ok_or_else(|| RuntimeError::ExecutionBackendUnavailable {
            message: "Workspace Config refresh requires an execution backend".to_string(),
        })?;
        let fetched = backend
            .fetch_workspace_config(WorkspaceConfigFetchRequest {
                workspace_api,
                profile: request.profile.clone(),
                expected: expected.clone(),
                cached: cached.clone(),
            })
            .map_err(|message| {
                RuntimeError::InvalidRequest(format!(
                    "failed to refresh latest Workspace Config: {message}"
                ))
            })?;
        let resolved = match fetched {
            WorkspaceConfigFetchResult::NotModified => cached.ok_or_else(|| {
                RuntimeError::InvalidRequest(
                    "latest Workspace Config returned not-modified without a cached bundle"
                        .to_string(),
                )
            })?,
            WorkspaceConfigFetchResult::Modified(bundle) => {
                self.store_config_bundle(bundle)?.reference
            }
        };
        if &resolved != expected {
            return Err(RuntimeError::InvalidRequest(format!(
                "latest Workspace Config changed while Worker creation was being prepared: expected '{}@{}', got '{}@{}'",
                expected.id, expected.digest, resolved.id, resolved.digest
            )));
        }
        let mut state = self.lock()?;
        let bundle = state.config_bundles.get(&resolved.id).ok_or_else(|| {
            RuntimeError::InvalidRequest(
                "latest Workspace Config was not available after refresh".to_string(),
            )
        })?;
        let archive = bundle.profile_source_archive.as_ref().ok_or_else(|| {
            RuntimeError::InvalidRequest(
                "latest Workspace Config is missing its profile source archive".to_string(),
            )
        })?;
        if &archive.reference != expected_archive {
            return Err(RuntimeError::InvalidRequest(
                "latest Workspace Config profile source archive reference mismatch".to_string(),
            ));
        }
        state.workspace_config_latest.insert(cache_key, resolved);
        Ok(())
    }

    fn create_worker_with_workspace(
        &self,
        request: CreateWorkerRequest,
        scope: Option<&RuntimeWorkspaceScope>,
    ) -> Result<WorkerDetail, RuntimeError> {
        let worker_id = request.worker_id;
        let workspace_id = scope.map(|scope| scope.workspace_id.as_str());
        let started_at = std::time::Instant::now();
        let result = self
            .create_worker_with_workspace_inner(request, scope)
            .map_err(|error| {
                // Use only the host-bound local identity, never received correlation.
                // A poisoned/unbound Runtime cannot invent correlation authority.
                let correlation = self.lock().ok().and_then(|state| {
                    state.runtime_identity.as_deref().map(|runtime_id| {
                        StartupCorrelation::for_worker(runtime_id, &worker_id.to_string())
                    })
                });
                match (error.create_failure(), correlation) {
                    (Some(failure), Some(correlation)) => {
                        let mut operation = failure.operation().clone();
                        operation.correlation = Some(correlation);
                        let failure = Box::new(failure.with_operation(operation));
                        match error {
                            RuntimeError::WorkerCreateFailed { source, .. } => {
                                RuntimeError::WorkerCreateFailed { failure, source }
                            }
                            source => RuntimeError::WorkerCreateFailed {
                                failure,
                                source: Box::new(source),
                            },
                        }
                    }
                    _ => error,
                }
            });
        if let Err(error) = &result {
            write_runtime_worker_create_failure(
                worker_id,
                workspace_id,
                error,
                started_at.elapsed(),
            );
        }
        result
    }

    fn create_worker_with_workspace_inner(
        &self,
        mut request: CreateWorkerRequest,
        scope: Option<&RuntimeWorkspaceScope>,
    ) -> Result<WorkerDetail, RuntimeError> {
        let operation_lock = self.worker_operation_lock(request.worker_id)?;
        let _operation_guard = operation_lock
            .lock()
            .map_err(|_| RuntimeError::StatePoisoned)?;
        self.lock()?
            .ensure_subject_create_not_fenced(request.worker_id)?;
        #[cfg(feature = "fs-store")]
        self.lock()?
            .ensure_worker_removal_not_frozen(request.worker_id)?;
        if let Some(existing) = self.existing_worker_for_create(&request, scope)? {
            return Ok(existing);
        }
        // Assign generated materializations before publishing the durable
        // request, so cleanup cannot discover an unclaimed creation mid-spawn.
        for attachment in &mut request.workdir_attachment_requests {
            let directory = &mut attachment.working_directory;
            if directory.backend_workdir_id.is_none() {
                directory.backend_workdir_id = Some(
                    crate::working_directory::next_working_directory_id(&directory.repository.id),
                );
            }
        }
        let _workdir_operation = self.reserve_workdir_use(requested_workdir_ids(&request))?;
        self.refresh_workspace_config(&request)?;
        let (backend, worker_ref, spawn_request) = {
            let mut state = self.lock()?;
            state.ensure_running()?;
            validate_create_worker_request(&request)?;
            validate_create_workspace_scope(
                &request,
                scope.map(|scope| scope.workspace_id.as_str()),
            )?;
            if let Some(scope) = scope {
                state.ensure_workspace_owner(scope, true)?;
            };
            let workspace_id = scope.map(|scope| scope.workspace_id.as_str());
            if let Some(existing) = state.workers.get(&request.worker_id) {
                if existing.workspace_id.as_deref() != workspace_id {
                    return Err(RuntimeError::InvalidRequest(format!(
                        "worker {} already belongs to another Workspace scope",
                        request.worker_id
                    )));
                }
                let existing_request = existing.request.as_ref().ok_or_else(|| {
                    RuntimeError::WorkerExecutionUnavailable {
                        worker_id: existing.worker_id,
                        message: "persisted Worker restore request is unavailable".to_string(),
                    }
                })?;
                if existing_request.create_fingerprint != request.create_fingerprint
                    || existing_request.backend_job != request.backend_job
                    || existing_request.plugin_execution != request.plugin_execution
                {
                    return Err(RuntimeError::WorkerCreateConflict {
                        worker_id: request.worker_id,
                    });
                }
                return Ok(existing.detail());
            }
            state.validate_worker_config_boundary(&request)?;
            for working_directory_id in requested_workdir_ids(&request) {
                if let Some(owner_worker_id) = state.worker_id_for_workdir(working_directory_id) {
                    return Err(RuntimeError::InvalidRequest(format!(
                        "working directory {working_directory_id} is already assigned to worker {owner_worker_id}"
                    )));
                }
            }
            let backend = state.execution_backend.clone().ok_or_else(|| {
                RuntimeError::ExecutionBackendUnavailable {
                    message: "worker creation requires an execution backend".to_string(),
                }
            })?;
            let config_bundle = state.resolve_config_bundle_ref(request.config_bundle.as_ref())?;

            let worker_id = request.worker_id;
            let worker_ref = WorkerRef::new(worker_id);

            let durable_request = durable_create_worker_request(&request);
            let execution_owner = WorkerLifecycleOperationId::new();
            let record = WorkerRecord {
                cancel_results: BTreeMap::new(),
                workdir_attachments_guard: WorkdirAttachmentsGuard::default(),
                restore_guard: RestoreGuard::default(),
                worker_ref: worker_ref.clone(),
                worker_id: worker_id.clone(),
                execution: WorkerExecutionState::Creating(CreateOperation {
                    operation_id: Some(execution_owner),
                    snapshot: None,
                    observation_valid: true,
                    internal_workers: InternalWorkerActivityProjection::default(),
                }),
                last_finished_submission_request_id: None,
                execution_reconstructed: false,
                workspace_id: scope.map(|scope| scope.workspace_id.clone()),
                profile: durable_request.profile.clone(),
                display_name: durable_request.display_name.clone(),
                profile_source: durable_request.profile_source.reference(),
                config_bundle: durable_request.config_bundle.clone(),
                request: Some(durable_request),
                created_at_ms: Some(
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis()
                        .min(u128::from(u64::MAX)) as u64,
                ),
                execution_bound: true,
                workdir_attachments: Vec::new(),
                logical_workdir_attachments: request.workspace_workdir_attachments(),
            };
            state.workers.insert(worker_id, record);
            state.persist_runtime_snapshot()?;
            state.persist_worker(&worker_ref.worker_id)?;
            let spawn_request = WorkerExecutionSpawnRequest {
                worker_ref: worker_ref.clone(),
                request,
                workspace_scope: scope.cloned(),
                context: self.execution_context(worker_ref.clone(), execution_owner),
                workdir_attachments: BTreeMap::new(),
                config_bundle,
            };
            (backend, worker_ref, spawn_request)
        };

        let spawn_result = backend.spawn_worker(spawn_request);
        let (initial_worker_state, workdir_attachments) = match spawn_result {
            WorkerExecutionSpawnResult::Connected {
                worker_state,
                workdir_attachments,
            } => (worker_state, workdir_attachments),
            WorkerExecutionSpawnResult::Rejected(mut result)
            | WorkerExecutionSpawnResult::RolledBack(mut result)
            | WorkerExecutionSpawnResult::Errored(mut result) => {
                if let Err((_error, phase, outcome)) =
                    self.rollback_failed_create_with_phase(&worker_ref)
                {
                    tracing::error!(
                        worker_id = %worker_ref.worker_id,
                        ?phase,
                        ?outcome,
                        "failed to roll back Worker creation"
                    );
                    // A later failure must not make a confirmed record deletion
                    // indistinguishable from a failed deletion with unknown effects.
                    if matches!(
                        phase,
                        StartupFailurePhase::RuntimeSnapshotSave
                            | StartupFailurePhase::RuntimeRemovalPublish
                    ) {
                        result.push_secondary_failure(StartupSecondaryFailure::Persistence {
                            phase: StartupFailurePhase::RuntimeRecordDelete,
                            outcome: StartupPersistenceOutcome::Persisted,
                        });
                    }
                    if phase == StartupFailurePhase::RuntimeRemovalPublish {
                        result.push_secondary_failure(StartupSecondaryFailure::Persistence {
                            phase: StartupFailurePhase::RuntimeSnapshotSave,
                            outcome: StartupPersistenceOutcome::Persisted,
                        });
                    }
                    result.push_secondary_failure(StartupSecondaryFailure::Persistence {
                        phase,
                        outcome,
                    });
                }
                return Err(RuntimeError::WorkerExecutionRejected {
                    worker_id: worker_ref.worker_id.clone(),
                    operation: result.operation,
                    outcome: result.outcome,
                    message: result.message_or_default(),
                    result,
                });
            }
            WorkerExecutionSpawnResult::ReconciliationRequired {
                mut result,
                worker_state,
                workdir_attachments,
            } => {
                let retain_result = if let Some(worker_state) = worker_state {
                    self.retain_create_execution_evidence(
                        &worker_ref,
                        worker_state,
                        workdir_attachments,
                    )
                } else {
                    self.retain_create_reconciliation_pending(&worker_ref, workdir_attachments)
                };
                if let Err((phase, error)) = retain_result {
                    let outcome = if matches!(error, RuntimeError::StoreCommitOutcomeUnknown { .. })
                    {
                        StartupPersistenceOutcome::OutcomeUnknown
                    } else {
                        StartupPersistenceOutcome::NotSaved
                    };
                    if phase == StartupFailurePhase::RuntimeReconciliationPublish {
                        result.push_secondary_failure(StartupSecondaryFailure::Persistence {
                            phase: StartupFailurePhase::RuntimeReconciliationRecordSave,
                            outcome: StartupPersistenceOutcome::Persisted,
                        });
                    }
                    result.push_secondary_failure(StartupSecondaryFailure::Persistence {
                        phase,
                        outcome,
                    });
                    tracing::error!(
                        worker_id = %worker_ref.worker_id,
                        ?phase,
                        ?outcome,
                        "failed to persist Worker create reconciliation evidence"
                    );
                } else {
                    result.push_secondary_failure(StartupSecondaryFailure::Persistence {
                        phase: StartupFailurePhase::RuntimeReconciliationRecordSave,
                        outcome: StartupPersistenceOutcome::Persisted,
                    });
                }
                return Err(RuntimeError::WorkerExecutionRejected {
                    worker_id: worker_ref.worker_id.clone(),
                    operation: result.operation,
                    outcome: result.outcome,
                    message: result.message_or_default(),
                    result,
                });
            }
        };

        // From Connected onward this owner, not the independent Input API,
        // supplies creation context. Later cleanup must not replace the source.
        let mut execution = ExecutionOutcome::Unknown;
        let mut stage = FinalizeStage::InitialInput;
        let mut reason = StartupBoundaryReason::FinalizeFailed;
        let mut persistence_phase = None;
        let mut input_result = None;
        let result = (|| {
            let initial_input = {
                let state = self.lock()?;
                state
                    .worker(&worker_ref)?
                    .request
                    .as_ref()
                    .and_then(|request| request.initial_input.clone())
            };
            if let Some(mut initial_input) = initial_input {
                let expected_submission_id = initial_input
                    .submission_request_id
                    .clone()
                    .filter(|request_id| !request_id.trim().is_empty())
                    .unwrap_or_else(|| Uuid::now_v7().to_string());
                initial_input.submission_request_id = Some(expected_submission_id.clone());
                let dispatch_result = backend.dispatch_input(&worker_ref, initial_input.clone());
                let has_durable_acceptance = dispatch_result
                    .submission
                    .as_ref()
                    .is_some_and(|ack| ack.submission_request_id == expected_submission_id);
                input_result = Some(dispatch_result.clone());
                if !dispatch_result.is_accepted() {
                    // Confirmed rejection is failed initial execution. A lost
                    // acknowledgement does not establish non-execution.
                    execution = match dispatch_result.outcome {
                        crate::execution::WorkerExecutionOutcome::Errored
                            if !has_durable_acceptance =>
                        {
                            ExecutionOutcome::Unknown
                        }
                        _ => ExecutionOutcome::Errored,
                    };
                    return Err(RuntimeError::WorkerExecutionRejected {
                        worker_id: worker_ref.worker_id,
                        operation: dispatch_result.operation,
                        outcome: dispatch_result.outcome,
                        message: dispatch_result.message_or_default(),
                        result: dispatch_result,
                    });
                }
                if !has_durable_acceptance {
                    reason = StartupBoundaryReason::InvalidResponse;
                    return Err(RuntimeError::WorkerExecutionRejected {
                        worker_id: worker_ref.worker_id,
                        operation: dispatch_result.operation,
                        outcome: dispatch_result.outcome,
                        message: "initial input has no matching durable acknowledgement".into(),
                        result: dispatch_result,
                    });
                }
                execution = ExecutionOutcome::Accepted;
                stage = FinalizeStage::Publication;
                let detail = self.commit_created_worker(
                    &worker_ref,
                    initial_worker_state,
                    workdir_attachments,
                    dispatch_result,
                    &mut persistence_phase,
                )?;
                self.record_input_observation(&worker_ref, initial_input)?;
                Ok(detail)
            } else {
                execution = ExecutionOutcome::Accepted;
                stage = FinalizeStage::Publication;
                self.commit_created_worker(
                    &worker_ref,
                    initial_worker_state,
                    workdir_attachments,
                    WorkerExecutionResult::accepted(WorkerExecutionOperation::Spawn),
                    &mut persistence_phase,
                )
            }
        })();
        result.map_err(|source| {
            let mut startup = connected_create_startup(&source, input_result.as_ref(), reason);
            if let Some(phase) = persistence_phase {
                push_create_secondary(
                    &mut startup,
                    StartupSecondaryFailure::Persistence {
                        phase,
                        outcome: create_persistence_outcome(&source),
                    },
                );
            }
            let compensation =
                self.cleanup_connected_failed_create(&backend, &worker_ref, &mut startup);
            let failure = WorkerCreateFailure::new(
                startup,
                StartupOperationFacts {
                    acceptance: CreationAcceptance::Accepted,
                    execution,
                    finalize: Some(FinalizeFacts {
                        stage,
                        compensation,
                    }),
                    backend_compensation: None,
                    correlation: None,
                },
            )
            .expect("connected create facts have bounded secondary observations");
            RuntimeError::WorkerCreateFailed {
                failure: Box::new(failure),
                source: Box::new(source),
            }
        })
    }

    /// List Workers known to this Runtime.
    pub fn list_workers(&self) -> Result<Vec<WorkerSummary>, RuntimeError> {
        let state = self.lock()?;
        Ok(state.workers.values().map(WorkerRecord::summary).collect())
    }

    pub fn subscribe_event_selector(
        &self,
        selector: EventSubscriptionSelector,
    ) -> Result<RuntimeEventSelectorSubscription, RuntimeError> {
        self.subscribe_event_selector_for_workspace(None, selector)
    }

    pub fn subscribe_event_selector_scoped(
        &self,
        scope: &RuntimeWorkspaceScope,
        selector: EventSubscriptionSelector,
    ) -> Result<RuntimeEventSelectorSubscription, RuntimeError> {
        self.subscribe_event_selector_for_workspace(Some(scope), selector)
    }

    fn subscribe_event_selector_for_workspace(
        &self,
        scope: Option<&RuntimeWorkspaceScope>,
        selector: EventSubscriptionSelector,
    ) -> Result<RuntimeEventSelectorSubscription, RuntimeError> {
        selector.validate().map_err(subscription_validation_error)?;
        if matches!(
            selector,
            EventSubscriptionSelector::WorkerProtocol { .. }
                | EventSubscriptionSelector::WorkspaceWorkers
                | EventSubscriptionSelector::UserNotifications
                | EventSubscriptionSelector::WorkspaceWorkdirs
        ) {
            return Err(RuntimeError::InvalidRequest(
                "Runtime event subscriptions support only runtime_workers and worker_lifecycle selectors"
                    .to_string(),
            ));
        }

        let mut state = self.lock()?;
        if let Some(scope) = scope {
            state.ensure_workspace_owner_for_existing_workers(scope)?;
            state.persist_runtime_snapshot()?;
        }
        let snapshot = state.subscription_snapshot(scope, &selector)?;
        let subscription_id = state.next_event_subscription_id;
        state.next_event_subscription_id = state.next_event_subscription_id.saturating_add(1);
        let (sender, receiver) = mpsc::channel(SUBSCRIPTION_QUEUE_CAPACITY);
        let lagged = Arc::new(AtomicBool::new(false));
        state.subscriptions.insert(
            subscription_id,
            SubscriptionSink {
                selector: selector.clone(),
                workspace_id: scope.map(|scope| scope.workspace_id.clone()),
                sender,
                lagged: lagged.clone(),
            },
        );

        Ok(RuntimeEventSelectorSubscription {
            subscription_id,
            selector,
            snapshot,
            receiver,
            lagged,
            runtime: Arc::downgrade(&self.inner),
        })
    }

    /// List stopped Workers known to this Runtime.
    pub fn list_stopped_workers(&self) -> Result<Vec<WorkerSummary>, RuntimeError> {
        let state = self.lock()?;
        Ok(state
            .workers
            .values()
            .filter(|worker| matches!(worker.execution, WorkerExecutionState::Stopped))
            .map(WorkerRecord::summary)
            .collect())
    }

    /// List Workers visible to a workspace-scoped Runtime authorization context.
    pub fn list_workers_scoped(
        &self,
        scope: &RuntimeWorkspaceScope,
    ) -> Result<Vec<WorkerSummary>, RuntimeError> {
        let mut state = self.lock()?;
        let visible_workspace = state.ensure_workspace_owner_for_existing_workers(scope)?;
        if !visible_workspace {
            return Ok(Vec::new());
        }
        state.persist_runtime_snapshot()?;
        Ok(state
            .workers
            .values()
            .filter(|worker| worker.belongs_to_workspace(&scope.workspace_id))
            .map(WorkerRecord::summary)
            .collect())
    }

    /// List stopped Workers visible to a workspace-scoped Runtime authorization context.
    pub fn list_stopped_workers_scoped(
        &self,
        scope: &RuntimeWorkspaceScope,
    ) -> Result<Vec<WorkerSummary>, RuntimeError> {
        let mut state = self.lock()?;
        let visible_workspace = state.ensure_workspace_owner_for_existing_workers(scope)?;
        if !visible_workspace {
            return Ok(Vec::new());
        }
        state.persist_runtime_snapshot()?;
        Ok(state
            .workers
            .values()
            .filter(|worker| {
                matches!(worker.execution, WorkerExecutionState::Stopped)
                    && worker.belongs_to_workspace(&scope.workspace_id)
            })
            .map(WorkerRecord::summary)
            .collect())
    }

    /// Fetch Worker detail through a workspace-scoped Runtime authorization context.
    pub fn worker_detail_scoped(
        &self,
        scope: &RuntimeWorkspaceScope,
        worker_ref: &WorkerRef,
    ) -> Result<WorkerDetail, RuntimeError> {
        let mut state = self.lock()?;
        let worker = state.worker(worker_ref)?;
        if !worker.belongs_to_workspace(&scope.workspace_id) {
            return Err(RuntimeError::WorkerNotFound {
                worker_id: worker_ref.worker_id,
            });
        }
        state.ensure_workspace_owner(scope, true)?;
        state.persist_runtime_snapshot()?;
        drop(state);
        self.worker_detail(worker_ref)
    }

    /// Fetch Worker detail.  The supplied [`WorkerRef`] must match this Runtime.
    pub fn worker_detail(&self, worker_ref: &WorkerRef) -> Result<WorkerDetail, RuntimeError> {
        let operation_lock = self.worker_operation_lock(worker_ref.worker_id)?;
        let _guard = match operation_lock.try_lock() {
            Ok(guard) => Some(guard),
            Err(std::sync::TryLockError::WouldBlock) => None,
            Err(std::sync::TryLockError::Poisoned(_)) => return Err(RuntimeError::StatePoisoned),
        };
        let (backend, owner) = {
            let state = self.lock()?;
            let worker = state.worker(worker_ref)?;
            (
                state.execution_backend.clone(),
                worker
                    .active_execution()
                    .filter(|active| active.observation_valid)
                    .and_then(|active| active.owner),
            )
        };
        #[cfg(feature = "ws-server")]
        if _guard.is_some()
            && let Some(owner) = owner
        {
            let snapshot = backend.and_then(|backend| backend.worker_snapshot(worker_ref));
            let mut state = self.lock()?;
            if let Some(snapshot) = snapshot {
                let incoming = match &snapshot {
                    protocol::Event::WorkerState { snapshot }
                    | protocol::Event::Snapshot {
                        state: snapshot, ..
                    } => Some(snapshot),
                    _ => None,
                };
                let refreshed = incoming
                    .ok_or_else(|| {
                        RuntimeError::InvalidRequest("backend returned no state snapshot".into())
                    })
                    .and_then(|snapshot| state.commit_response_snapshot(worker_ref, snapshot));
                if let Err(error) = refreshed {
                    tracing::warn!(worker_id = %worker_ref.worker_id, %error, "fresh Worker detail unavailable");
                    state.invalidate_owned_observation(
                        worker_ref,
                        owner,
                        "fresh snapshot could not be committed",
                    )?;
                }
            } else {
                state.invalidate_owned_observation(
                    worker_ref,
                    owner,
                    "current execution snapshot unavailable",
                )?;
            }
        }
        #[cfg(not(feature = "ws-server"))]
        let _ = (backend, owner);
        let state = self.lock()?;
        let mut worker = state.worker(worker_ref)?.clone();
        if _guard.is_none() {
            worker.invalidate_observation();
        }
        Ok(worker.detail())
    }

    /// Look up the originally reserved Job Worker by its saved creation identity.
    /// This confirms identity only: it never creates/activates a Controller or
    /// proves Submit acceptance, execution termination, or Host drain.
    pub fn lookup_job_worker_creation(
        &self,
        workspace_id: &str,
        worker_ref: &WorkerRef,
        create_fingerprint: &str,
        binding: &crate::catalog::BackendJobExecutionBinding,
    ) -> Result<Option<WorkerDetail>, RuntimeError> {
        self.lookup_job_worker_creation_inner(
            None,
            workspace_id,
            worker_ref,
            create_fingerprint,
            binding,
        )
    }

    /// Read the original creation identity without claiming Workspace ownership.
    pub fn lookup_job_worker_creation_scoped(
        &self,
        scope: &RuntimeWorkspaceScope,
        worker_ref: &WorkerRef,
        create_fingerprint: &str,
        binding: &crate::catalog::BackendJobExecutionBinding,
    ) -> Result<Option<WorkerDetail>, RuntimeError> {
        self.lookup_job_worker_creation_inner(
            Some(scope),
            &scope.workspace_id,
            worker_ref,
            create_fingerprint,
            binding,
        )
    }

    fn lookup_job_worker_creation_inner(
        &self,
        scope: Option<&RuntimeWorkspaceScope>,
        workspace_id: &str,
        worker_ref: &WorkerRef,
        create_fingerprint: &str,
        binding: &crate::catalog::BackendJobExecutionBinding,
    ) -> Result<Option<WorkerDetail>, RuntimeError> {
        if workspace_id.is_empty() || create_fingerprint.is_empty() {
            return Err(RuntimeError::InvalidRequest(
                "Job creation lookup requires Workspace and fingerprint".into(),
            ));
        }
        let mut state = self.lock()?;
        if let Some(scope) = scope {
            state.ensure_workspace_owner(scope, false)?;
        }
        let Some(worker) = state.workers.get(&worker_ref.worker_id) else {
            return Ok(None);
        };
        if worker.workspace_id.as_deref() != Some(workspace_id) {
            return Err(RuntimeError::WorkerNotFound {
                worker_id: worker_ref.worker_id,
            });
        }
        let request = worker
            .request
            .as_ref()
            .filter(|_| worker.execution_metadata_available())
            .ok_or_else(|| RuntimeError::WorkerExecutionUnavailable {
                worker_id: worker_ref.worker_id,
                message: "saved Job Worker creation metadata unavailable".into(),
            })?;
        if request.create_fingerprint != create_fingerprint
            || request.backend_job.as_ref() != Some(binding)
        {
            return Err(RuntimeError::InvalidRequest(
                "saved Job Worker creation binding mismatch".into(),
            ));
        }
        Ok(Some(worker.detail()))
    }

    /// A signed Job termination lookup checks Workspace and dedicated Worker
    /// identity under the same operation lock as the receipt read.
    pub fn execution_termination_scoped(
        &self,
        scope: &RuntimeWorkspaceScope,
        worker_ref: &WorkerRef,
    ) -> Result<Option<crate::execution::WorkerExecutionTermination>, RuntimeError> {
        let operation_lock = self.worker_operation_lock(worker_ref.worker_id)?;
        let _guard = operation_lock
            .lock()
            .map_err(|_| RuntimeError::StatePoisoned)?;
        {
            let mut state = self.lock()?;
            state.ensure_workspace_owner(scope, false)?;
            let worker = state.worker(worker_ref)?;
            if worker.workspace_id.as_deref() != Some(scope.workspace_id.as_str())
                || !worker
                    .request
                    .as_ref()
                    .is_some_and(|request| request.backend_job.is_some())
            {
                return Err(RuntimeError::WorkerNotFound {
                    worker_id: worker_ref.worker_id,
                });
            }
        }
        self.execution_termination_under_lock(worker_ref)
    }

    fn ensure_worker_in_workspace(
        &self,
        scope: &RuntimeWorkspaceScope,
        worker_ref: &WorkerRef,
    ) -> Result<(), RuntimeError> {
        let mut state = self.lock()?;
        let worker = state.worker(worker_ref)?;
        if !worker.belongs_to_workspace(&scope.workspace_id) {
            return Err(RuntimeError::WorkerNotFound {
                worker_id: worker_ref.worker_id,
            });
        }
        state.ensure_workspace_owner(scope, true)?;
        state.persist_runtime_snapshot()?;
        Ok(())
    }

    /// Replace the Workspace API identity binding persisted for a Worker.
    pub fn replace_worker_workspace_api_scoped(
        &self,
        scope: &RuntimeWorkspaceScope,
        worker_ref: &WorkerRef,
        workspace_api: WorkspaceApiRef,
    ) -> Result<WorkerDetail, RuntimeError> {
        self.ensure_worker_in_workspace(scope, worker_ref)?;
        if workspace_api.workspace_id != scope.workspace_id {
            return Err(RuntimeError::InvalidRequest(format!(
                "Workspace API scope `{}` does not match authorized workspace `{}`",
                workspace_api.workspace_id, scope.workspace_id
            )));
        }
        self.replace_worker_workspace_api(worker_ref, workspace_api)
    }

    pub fn replace_worker_workspace_api(
        &self,
        worker_ref: &WorkerRef,
        workspace_api: WorkspaceApiRef,
    ) -> Result<WorkerDetail, RuntimeError> {
        let previous_workspace_api = {
            let state = self.lock()?;
            let worker = state.worker(worker_ref)?;
            if let Some(operation) = worker.pending_lifecycle_operation_name() {
                return Err(RuntimeError::InvalidRequest(format!(
                    "worker {} has pending {operation} reconciliation",
                    worker_ref.worker_id
                )));
            }
            let request = worker.request.as_ref().ok_or_else(|| {
                RuntimeError::WorkerExecutionUnavailable {
                    worker_id: worker.worker_id,
                    message: "persisted Worker restore request is unavailable".to_string(),
                }
            })?;
            if let Some(existing) = request.workspace_api.as_ref()
                && (existing.workspace_id != workspace_api.workspace_id
                    || existing.base_url.trim_end_matches('/')
                        != workspace_api.base_url.trim_end_matches('/'))
            {
                return Err(RuntimeError::InvalidRequest(
                    "Workspace API replacement cannot change Worker Workspace identity or base URL"
                        .to_string(),
                ));
            }
            request.workspace_api.clone()
        };

        {
            let mut state = self.lock()?;
            let worker = state.worker_mut(worker_ref)?;
            if let Some(operation) = worker.pending_lifecycle_operation_name() {
                return Err(RuntimeError::InvalidRequest(format!(
                    "worker {} has pending {operation} reconciliation",
                    worker_ref.worker_id
                )));
            }
            let request = worker.request.as_mut().ok_or_else(|| {
                RuntimeError::WorkerExecutionUnavailable {
                    worker_id: worker.worker_id,
                    message: "persisted Worker restore request is unavailable".to_string(),
                }
            })?;
            request.workspace_api = Some(workspace_api);
            if let Err(error) = state.persist_worker(&worker_ref.worker_id) {
                state
                    .worker_mut(worker_ref)?
                    .request
                    .as_mut()
                    .expect("restore request existed before persistence")
                    .workspace_api = previous_workspace_api;
                return Err(error);
            }
        }

        let state = self.lock()?;
        Ok(state.worker(worker_ref)?.detail())
    }

    pub fn replace_worker_workdir_attachments_scoped(
        &self,
        scope: &RuntimeWorkspaceScope,
        worker_ref: &WorkerRef,
        attachments: Vec<LogicalWorkdirAttachment>,
    ) -> Result<WorkerDetail, RuntimeError> {
        self.replace_worker_workdir_attachments_with_scope(worker_ref, attachments, Some(scope))
    }

    /// Persist the Workspace-authoritative logical attachment set used by live
    /// mutation and future restore. Runtime-local bindings remain a separate,
    /// optional implementation detail and never authorize logical attachment.
    pub fn replace_worker_workdir_attachments(
        &self,
        worker_ref: &WorkerRef,
        attachments: Vec<LogicalWorkdirAttachment>,
    ) -> Result<WorkerDetail, RuntimeError> {
        self.replace_worker_workdir_attachments_with_scope(worker_ref, attachments, None)
    }

    fn replace_worker_workdir_attachments_with_scope(
        &self,
        worker_ref: &WorkerRef,
        attachments: Vec<LogicalWorkdirAttachment>,
        scope: Option<&RuntimeWorkspaceScope>,
    ) -> Result<WorkerDetail, RuntimeError> {
        let operation_lock = self.worker_operation_lock(worker_ref.worker_id)?;
        let _operation_guard = operation_lock
            .lock()
            .map_err(|_| RuntimeError::StatePoisoned)?;
        if let Some(scope) = scope {
            self.ensure_worker_in_workspace(scope, worker_ref)?;
        }
        self.replace_worker_workdir_attachments_under_lock(worker_ref, attachments, false)
    }

    fn replace_worker_workdir_attachments_under_lock(
        &self,
        worker_ref: &WorkerRef,
        mut attachments: Vec<LogicalWorkdirAttachment>,
        restoring: bool,
    ) -> Result<WorkerDetail, RuntimeError> {
        validate_logical_workdir_attachments(&attachments)?;
        attachments.sort_by(|left, right| left.alias.cmp(&right.alias));

        let mut state = self.lock()?;
        state.refresh_uncertain_worker_write(worker_ref)?;
        if !restoring {
            for attachment in &attachments {
                state.ensure_workdir_not_removing(&attachment.working_directory_id)?;
            }
        }
        let mut candidate = state.worker(worker_ref)?.clone();
        candidate.apply_logical_workdir_attachments(attachments)?;
        state.persist_worker_record_with_fence(&candidate)?;
        state.workers.insert(worker_ref.worker_id, candidate);
        state.publish_worker_upsert(worker_ref.worker_id)?;
        Ok(state.worker(worker_ref)?.detail())
    }

    /// Observe the exact logical request under the same lifecycle/Workspace fence
    /// as replacement. A post-rename error can leave memory and durable authority
    /// different; neither a summary nor one matching copy confirms settlement.
    pub fn observe_worker_workdir_attachments(
        &self,
        worker_ref: &WorkerRef,
        attachments: Vec<LogicalWorkdirAttachment>,
    ) -> Result<runtime_api::WorkerWorkdirAttachmentsMatch, RuntimeError> {
        self.observe_worker_workdir_attachments_with_scope(worker_ref, attachments, None, false)
            .map(|observation| observation.result)
    }

    pub fn observe_worker_workdir_attachments_scoped(
        &self,
        scope: &RuntimeWorkspaceScope,
        worker_ref: &WorkerRef,
        attachments: Vec<LogicalWorkdirAttachment>,
    ) -> Result<runtime_api::WorkerWorkdirAttachmentsMatch, RuntimeError> {
        self.observe_worker_workdir_attachments_with_scope(
            worker_ref,
            attachments,
            Some(scope),
            false,
        )
        .map(|observation| observation.result)
    }

    pub fn observe_managed_worker_workdir_attachments_scoped(
        &self,
        scope: &RuntimeWorkspaceScope,
        worker_ref: &WorkerRef,
        attachments: Vec<LogicalWorkdirAttachment>,
    ) -> Result<runtime_api::WorkerWorkdirAttachmentsObservation, RuntimeError> {
        self.observe_worker_workdir_attachments_with_scope(
            worker_ref,
            attachments,
            Some(scope),
            true,
        )
    }

    fn observe_worker_workdir_attachments_with_scope(
        &self,
        worker_ref: &WorkerRef,
        mut attachments: Vec<LogicalWorkdirAttachment>,
        scope: Option<&RuntimeWorkspaceScope>,
        managed: bool,
    ) -> Result<runtime_api::WorkerWorkdirAttachmentsObservation, RuntimeError> {
        use runtime_api::WorkerWorkdirAttachmentsMatch as Observation;
        let operation_lock = self.worker_operation_lock(worker_ref.worker_id)?;
        let _operation_guard = operation_lock
            .lock()
            .map_err(|_| RuntimeError::StatePoisoned)?;
        validate_logical_workdir_attachments(&attachments)?;
        let request = runtime_api::WorkerWorkdirAttachmentsRequest {
            logical_workdir_attachments: attachments
                .iter()
                .map(|attachment| runtime_api::LogicalWorkdirAttachment {
                    alias: attachment.alias.clone(),
                    working_directory_id: attachment.working_directory_id.clone(),
                    capabilities: attachment.capabilities,
                })
                .collect(),
        };
        attachments.sort_by(|left, right| left.alias.cmp(&right.alias));
        let mut state = self.lock()?;
        state.check_attachment_scope(worker_ref, scope)?;
        let worker = state.worker(worker_ref)?;
        let mut consistent = true;
        #[cfg(feature = "fs-store")]
        if let Some(store) = state.fs_store() {
            // Read and sync without adopting canonical memory or an owner.
            consistent = store.reconcile_worker_record(&worker.persisted_record())?.1;
        }
        if managed {
            let generation = worker.workdir_attachments_guard.generation.clone();
            let logical_matches = worker.logical_workdir_attachments == attachments;
            let current = consistent && !worker.has_pending_lifecycle_operation();
            let canonical = worker.logical_workdir_attachments.clone();
            let guard = worker.workdir_attachments_guard.clone();
            let backend = state.execution_backend.clone();
            drop(state);
            let confirmed =
                current && guard.managed_routes_confirmed(worker_ref, backend, &canonical);
            return Ok(runtime_api::WorkerWorkdirAttachmentsObservation {
                worker_ref: runtime_api::WorkerRef {
                    worker_id: worker_ref.worker_id,
                },
                request,
                result: if !confirmed {
                    Observation::Unconfirmed
                } else if logical_matches {
                    Observation::Matching
                } else {
                    Observation::Different
                },
                current_generation: confirmed.then_some(generation),
            });
        }
        let logical_matches = worker.logical_workdir_attachments == attachments;
        let generation = worker.workdir_attachments_guard.generation.clone();
        let lifecycle_pending = worker.has_pending_lifecycle_operation();
        let backend = state.execution_backend.clone();
        drop(state);
        let desired = attachments
            .iter()
            .map(|attachment| {
                (
                    attachment.alias.clone(),
                    attachment.working_directory_id.clone(),
                )
            })
            .collect::<Vec<_>>();
        let live_matches = if lifecycle_pending {
            Err("Worker lifecycle operation is pending".to_owned())
        } else if let Some(backend) = backend {
            backend.workdir_attachments_conform_to(worker_ref, &desired)
        } else {
            Ok(true)
        };
        Ok(runtime_api::WorkerWorkdirAttachmentsObservation {
            worker_ref: runtime_api::WorkerRef {
                worker_id: worker_ref.worker_id,
            },
            request,
            result: if !consistent || live_matches.is_err() {
                Observation::Unconfirmed
            } else if logical_matches && live_matches == Ok(true) {
                Observation::Matching
            } else {
                Observation::Different
            },
            current_generation: (consistent && live_matches.is_ok()).then_some(generation),
        })
    }

    /// Observe a Worker's live protocol availability or its retained Session.
    /// The same lifecycle lock used by stop/restore fences the decision and read.
    pub fn worker_session_scoped(
        &self,
        scope: &RuntimeWorkspaceScope,
        worker_ref: &WorkerRef,
    ) -> Result<runtime_api::WorkerSessionAvailability, RuntimeError> {
        let operation_lock = self.worker_operation_lock(worker_ref.worker_id)?;
        let _operation_guard = operation_lock
            .lock()
            .map_err(|_| RuntimeError::StatePoisoned)?;
        self.ensure_worker_in_workspace(scope, worker_ref)?;
        let backend = {
            let state = self.lock()?;
            state.worker(worker_ref)?;
            state.execution_backend.clone()
        };
        Ok(match backend {
            Some(backend) => backend.worker_session(WorkerSessionObservationRequest {
                worker_ref: worker_ref.clone(),
            }),
            None => runtime_api::WorkerSessionAvailability::Unavailable {
                reason: runtime_api::WorkerSessionUnavailableReason::StorageUnavailable,
                message: "retained session storage is unavailable".to_string(),
            },
        })
    }

    /// Read one bounded page from the adopted durable Session lineage without
    /// restoring the Worker or modifying model context.
    pub fn worker_session_history_scoped(
        &self,
        scope: &RuntimeWorkspaceScope,
        worker_ref: &WorkerRef,
        cursor: Option<String>,
        limit: Option<usize>,
    ) -> Result<runtime_api::WorkerSessionHistoryAvailability, RuntimeError> {
        let operation_lock = self.worker_operation_lock(worker_ref.worker_id)?;
        let _operation_guard = operation_lock
            .lock()
            .map_err(|_| RuntimeError::StatePoisoned)?;
        // Reading a page must not claim an absent owner or persist a snapshot.
        let backend = {
            let mut state = self.lock()?;
            state.check_worker_read_scope(worker_ref, scope)?;
            state.execution_backend.clone()
        };
        Ok(match backend {
            Some(backend) => backend.worker_session_history(WorkerSessionHistoryRequest {
                worker_ref: worker_ref.clone(),
                cursor,
                limit,
            }),
            None => runtime_api::WorkerSessionHistoryAvailability::Unavailable {
                reason: runtime_api::WorkerSessionHistoryUnavailableReason::Unsupported,
                message: "session history paging is not supported by this Runtime".to_string(),
            },
        })
    }

    pub fn worker_session_attachment_scoped(
        &self,
        scope: &RuntimeWorkspaceScope,
        worker_ref: &WorkerRef,
        session_id: String,
        attachment_id: String,
    ) -> Result<session_store::RetainedSessionAttachment, session_store::RetainedAttachmentReadError>
    {
        let operation_lock = self
            .worker_operation_lock(worker_ref.worker_id)
            .map_err(|_| session_store::RetainedAttachmentReadError::RetentionMissing)?;
        let _operation_guard = operation_lock
            .lock()
            .map_err(|_| session_store::RetainedAttachmentReadError::StorageUnavailable)?;
        self.ensure_worker_in_workspace(scope, worker_ref)
            .map_err(|_| session_store::RetainedAttachmentReadError::NotFound)?;
        let backend = {
            let state = self
                .lock()
                .map_err(|_| session_store::RetainedAttachmentReadError::StorageUnavailable)?;
            state
                .worker(worker_ref)
                .map_err(|_| session_store::RetainedAttachmentReadError::NotFound)?;
            state.execution_backend.clone()
        }
        .ok_or(session_store::RetainedAttachmentReadError::StorageUnavailable)?;
        backend.worker_session_attachment(crate::execution::WorkerSessionAttachmentRequest {
            worker_ref: worker_ref.clone(),
            session_id,
            attachment_id,
        })
    }

    /// Restore admission is fenced by the same lock as every lifecycle mutation.
    pub fn restore_worker_scoped(
        &self,
        scope: &RuntimeWorkspaceScope,
        worker_ref: &WorkerRef,
        request: runtime_api::WorkerRestoreRequest,
    ) -> Result<WorkerDetail, RuntimeError> {
        self.restore_worker_operation_scoped(scope, worker_ref, request)?
            .into_legacy_result()
    }

    /// Admits Restore with a fixed observation token and request ID.
    ///
    /// Revalidates the token under the Worker operation lock and saves the request owner and
    /// `pending_restore` operation ID in the same Worker record before preparation/execution.
    /// The same request reuses its stored payload; replaying a terminal receipt never restarts
    /// a Worker stopped later. New intent with an old token conflicts. This token is an admission
    /// boundary distinct from controller command IDs and cleanup-plan digests.
    ///
    /// If a saved pending operation has no public owner, binds recovery to that operation without
    /// substituting another request or preparing a new candidate. Uncertain commits/responses
    /// retain ReconciliationRequired, never implying no effect or rollback. Accepted denotes
    /// Restore commit, not success of a subsequent Run.
    pub fn restore_worker_operation_scoped(
        &self,
        scope: &RuntimeWorkspaceScope,
        worker_ref: &WorkerRef,
        request: runtime_api::WorkerRestoreRequest,
    ) -> Result<RuntimeWorkerRestoreResult, RuntimeError> {
        self.restore_worker_operation_with_scope(worker_ref, request, Some(scope))
    }

    pub fn restore_worker(
        &self,
        worker_ref: &WorkerRef,
        request: runtime_api::WorkerRestoreRequest,
    ) -> Result<WorkerDetail, RuntimeError> {
        self.restore_worker_operation(worker_ref, request)?
            .into_legacy_result()
    }

    pub fn restore_worker_operation(
        &self,
        worker_ref: &WorkerRef,
        request: runtime_api::WorkerRestoreRequest,
    ) -> Result<RuntimeWorkerRestoreResult, RuntimeError> {
        self.restore_worker_operation_with_scope(worker_ref, request, None)
    }

    pub fn coordinate_worker_restore_operation(
        &self,
        worker_ref: &WorkerRef,
        request: runtime_api::WorkerRestoreCoordinationRequest,
        scope: Option<&RuntimeWorkspaceScope>,
    ) -> Result<
        (
            Option<RuntimeWorkerRestoreResult>,
            Option<runtime_api::WorkerRestorePreparation>,
        ),
        RuntimeError,
    > {
        self.dispatch_restore_worker_with_scope(
            worker_ref,
            runtime_api::WorkerRestoreRequest {
                expected_observation_token: request.expected_observation_token,
                request_id: request.request_id,
                preparation: request.preparation,
            },
            scope,
            true,
        )
    }

    fn restore_worker_operation_with_scope(
        &self,
        worker_ref: &WorkerRef,
        request: runtime_api::WorkerRestoreRequest,
        scope: Option<&RuntimeWorkspaceScope>,
    ) -> Result<RuntimeWorkerRestoreResult, RuntimeError> {
        self.dispatch_restore_worker_with_scope(worker_ref, request, scope, false)?
            .0
            .ok_or_else(|| RuntimeError::InvalidRequest("Restore preparation is required".into()))
    }

    fn dispatch_restore_worker_with_scope(
        &self,
        worker_ref: &WorkerRef,
        mut request: runtime_api::WorkerRestoreRequest,
        scope: Option<&RuntimeWorkspaceScope>,
        coordinate: bool,
    ) -> Result<
        (
            Option<RuntimeWorkerRestoreResult>,
            Option<runtime_api::WorkerRestorePreparation>,
        ),
        RuntimeError,
    > {
        let operation_lock = self.worker_operation_lock(worker_ref.worker_id)?;
        let _operation_guard = if coordinate {
            // Admission may run under a Backend gate needed by in-flight
            // lifecycle callbacks; never wait for their Worker lock here.
            operation_lock.try_lock().map_err(|error| match error {
                std::sync::TryLockError::WouldBlock => RuntimeError::RestoreAdmissionBusy {
                    worker_id: worker_ref.worker_id,
                },
                std::sync::TryLockError::Poisoned(_) => RuntimeError::StatePoisoned,
            })?
        } else {
            operation_lock
                .lock()
                .map_err(|_| RuntimeError::StatePoisoned)?
        };
        self.lock()?
            .ensure_subject_not_reserved(worker_ref, false)?;
        if let Some(scope) = scope {
            let mut state = self.lock()?;
            if !state
                .worker(worker_ref)?
                .belongs_to_workspace(&scope.workspace_id)
            {
                return Err(RuntimeError::WorkerNotFound {
                    worker_id: worker_ref.worker_id,
                });
            }
            // Authorization is read-only until token admission succeeds.
            state.ensure_workspace_owner(scope, false)?;
        }
        if let Err(error) = self.lock()?.refresh_uncertain_worker_write(worker_ref) {
            return Ok((
                Some(RuntimeWorkerRestoreResult::failed(
                    WorkerRestoreState::ReconciliationRequired,
                    error.control_cause(),
                    "worker_restore_canonical_write_unknown",
                    sanitize_worker_restore_failure_message(&error.to_string()),
                )),
                None,
            ));
        }
        if request.request_id.trim().is_empty()
            || request.request_id.len() > 512
            || request.expected_observation_token.is_empty()
            || request.expected_observation_token.len() > 256
        {
            return Err(RuntimeError::InvalidRequest(
                "Restore requires a nonempty request_id and expected_observation_token".to_string(),
            ));
        }
        use sha2::Digest;
        // Preparation contains ephemeral Workspace/resource handles, not public
        // intent. Retries must use the first admitted owner's durable payload.
        // The owner map is scoped to this Worker, so bind only the external fence.
        let bytes = serde_json::to_vec(&(&request.expected_observation_token, &request.request_id))
            .map_err(|error| RuntimeError::InvalidRequest(error.to_string()))?;
        let fingerprint = sha2::Sha256::digest(bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        {
            let mut state = self.lock()?;
            let mut candidate = state.worker(worker_ref)?.clone();
            let conflict = || RuntimeError::RestoreObservationConflict {
                worker_id: worker_ref.worker_id,
            };
            if let Some(owner) = candidate
                .restore_guard
                .owners
                .get(&request.request_id)
                .cloned()
            {
                if owner.fingerprint != fingerprint {
                    return Err(conflict());
                }
                // Replay is historical: it must not attach a controller after a later stop.
                if let Some(receipt) = &owner.receipt {
                    // A terminal receipt alone cannot restore missing specification
                    // or binding facts. Keep that finalization owner unresolved.
                    #[cfg(feature = "fs-store")]
                    if candidate.restore_guard.active_request_id.as_deref()
                        == Some(&request.request_id)
                        && candidate.request.is_some()
                        && (!candidate.status().is_active() || candidate.execution_bound)
                        && matches!(&candidate.execution, WorkerExecutionState::RecoveryRequired(WorkerLifecycleOperation::RestoreFinalization(finalization))
                            if finalization.operation_id == owner.operation_id && finalization.evidence == RestoreFinalizationEvidence::ReceiptStored)
                    {
                        candidate.restore_guard.finish(receipt.clone());
                        candidate.settle_restore();
                        state.persist_restore_worker_record(&candidate)?;
                        state.workers.insert(worker_ref.worker_id, candidate);
                        state.publish_worker_upsert(worker_ref.worker_id)?;
                    }
                    return Ok((Some(receipt.clone()), None));
                }
                if candidate.restore_guard.active_request_id.as_deref() != Some(&request.request_id)
                    || candidate.restore_operation_id() != Some(owner.operation_id)
                {
                    return Err(conflict());
                }
                if let Err(error) = owner.validate_workdir_preparation_authority(&candidate) {
                    return Ok((
                        Some(RuntimeWorkerRestoreResult::failed(
                            WorkerRestoreState::ReconciliationRequired,
                            error.control_cause(),
                            "worker_restore_authority_changed",
                            sanitize_worker_restore_failure_message(&error.to_string()),
                        )),
                        None,
                    ));
                }
            } else {
                // Startup/older persisted pending operations have a lifecycle
                // owner but no public request receipt. Bind recovery to that
                // exact operation; never allocate replacement execution or apply
                // candidate preparation. The current observation still fences
                // stale callers, and a second request cannot steal this receipt.
                if candidate.workdir_attachments_guard.has_pending_route() {
                    return Err(RuntimeError::WorkdirAttachmentsRequestConflict {
                        worker_id: worker_ref.worker_id,
                    });
                }
                let recovering_pending = candidate.pending_restore().is_some()
                    && candidate.pending_stop().is_none()
                    && candidate.restore_guard.active_request_id.is_none();
                if coordinate && request.preparation.is_none() && !recovering_pending {
                    if candidate.restore_guard.observation_token
                        != request.expected_observation_token
                    {
                        return Err(RuntimeError::RestoreObservationStale {
                            worker_id: worker_ref.worker_id,
                        });
                    }
                    if candidate.restore_guard.active_request_id.is_some()
                        || candidate.has_pending_lifecycle_operation()
                    {
                        return Err(conflict());
                    }
                    return Ok((None, None));
                }
                if coordinate
                    && request
                        .preparation
                        .as_ref()
                        .is_some_and(|prep| !prep.repository_access.is_empty())
                {
                    return Err(RuntimeError::InvalidRequest(
                        "Admission accepts read-only preparation references only".into(),
                    ));
                }
                state.ensure_running()?;
                if candidate.restore_guard.observation_token != request.expected_observation_token {
                    return Err(RuntimeError::RestoreObservationStale {
                        worker_id: worker_ref.worker_id,
                    });
                }
                if candidate.restore_guard.active_request_id.is_some()
                    || (candidate.has_pending_lifecycle_operation() && !recovering_pending)
                {
                    return Err(conflict());
                }
                if (scope.is_some() || candidate.workspace_id.is_some())
                    && request.preparation.is_none()
                    && !recovering_pending
                {
                    return Err(RuntimeError::InvalidRequest(
                        "New Workspace Restore requires preparation".into(),
                    ));
                }
                if let Some(scope) = scope {
                    state.ensure_workspace_owner(scope, true)?;
                    state.persist_runtime_snapshot()?;
                }
                // Recovery uses the persisted operation, not new preparation.
                // Discard it before checking Workdir admission as well as before
                // publishing the owner; unrelated cleanup must not reject recovery.
                if recovering_pending {
                    request.preparation = None;
                }
                let pending = candidate
                    .pending_restore()
                    .unwrap_or_else(|| PendingWorkerRestore {
                        operation_id: WorkerLifecycleOperationId::new(),
                        mode: WorkerRestoreMode::Explicit,
                        commit: RestoreCommitFact::NotCommitted,
                        source_repair_possible: false,
                        last_settled_status: candidate.status(),
                    });
                let operation_id = pending.operation_id;
                candidate.begin_restore(pending, candidate.restore_candidate_context());
                candidate.restore_guard.rotate();
                candidate.restore_guard.automatic_restore_suppressed = false;
                candidate.restore_guard.active_request_id = Some(request.request_id.clone());
                let workdir_attachment_preparation_base = request
                    .preparation
                    .as_ref()
                    .and_then(|preparation| preparation.workdir_attachments.as_ref())
                    .map(|_| candidate.logical_workdir_attachments.clone());
                candidate.restore_guard.owners.insert(
                    request.request_id.clone(),
                    RestoreRequestOwner {
                        fingerprint,
                        operation_id,
                        request,
                        workdir_attachment_preparation_base,
                        preparation_applied: recovering_pending,
                        execution_started: recovering_pending,
                        receipt: None,
                    },
                );
                match state.persist_restore_worker_record(&candidate) {
                    Ok(()) => {}
                    Err(error @ RuntimeError::StoreCommitOutcomeUnknown { .. }) => {
                        drop(state);
                        if !coordinate {
                            self.start_restore_continuation(worker_ref.clone(), operation_id)?;
                        }
                        return Ok((
                            Some(RuntimeWorkerRestoreResult::failed(
                                WorkerRestoreState::ReconciliationRequired,
                                error.control_cause(),
                                "worker_restore_admission_commit_unknown",
                                sanitize_worker_restore_failure_message(&error.to_string()),
                            )),
                            None,
                        ));
                    }
                    Err(error) => return Err(error),
                }
                state.workers.insert(worker_ref.worker_id, candidate);
                state.publish_worker_upsert(worker_ref.worker_id)?;
            }
        }
        if coordinate {
            let state = self.lock()?;
            let candidate = state.worker(worker_ref)?;
            let id = candidate
                .restore_guard
                .active_request_id
                .as_ref()
                .expect("admitted request");
            let owner = &candidate.restore_guard.owners[id];
            if !owner.preparation_applied
                && !owner.execution_started
                && owner.request.preparation.is_some()
            {
                return Ok((None, owner.request.preparation.clone()));
            }
        }
        let result =
            self.restore_admitted_worker_under_lock(worker_ref, WorkerRestoreMode::Explicit);
        self.ensure_restore_continuation(worker_ref)?;
        result.map(|result| (Some(result), None))
    }

    #[cfg(all(test, feature = "fs-store"))]
    pub(crate) fn test_runtime_store(&self) -> FsRuntimeStore {
        match &self.lock().unwrap().persistence {
            RuntimePersistence::Fs(store) => store.clone(),
            RuntimePersistence::Memory => panic!("expected filesystem Runtime"),
        }
    }

    #[cfg(test)]
    pub(crate) fn test_terminal_receipt_gate(
        &self,
        gate: crate::execution::RestoreTestGate<WorkerLifecycleOperationId>,
    ) {
        assert!(
            self.restore_continuations
                .terminal_receipt_gate
                .lock()
                .unwrap()
                .replace(gate)
                .is_none()
        );
    }

    #[cfg(test)]
    pub(crate) fn test_pending_restore_context(
        &self,
        worker_ref: &WorkerRef,
    ) -> (
        WorkerLifecycleOperationId,
        crate::execution::WorkerExecutionContext,
        bool,
    ) {
        let state = self.lock().unwrap();
        let worker = state.worker(worker_ref).unwrap();
        assert!(
            worker
                .restore_guard
                .owners
                .values()
                .all(|owner| owner.receipt.is_none())
        );
        (
            worker.pending_restore().unwrap().operation_id,
            worker.restore_candidate_context().clone().unwrap(),
            state
                .unreconciled_worker_writes
                .contains(&worker_ref.worker_id),
        )
    }

    // Seed durable crash checkpoints without launching a second Controller.
    // Tests then reopen the real store with empty backend resource maps.
    #[cfg(all(test, feature = "fs-store"))]
    pub(crate) fn test_stage_restore_checkpoint(
        &self,
        worker_ref: &WorkerRef,
        commit: RestoreCommitFact,
        source_repair_possible: bool,
    ) -> WorkerLifecycleOperationId {
        let lease = self.worker_operation_lock(worker_ref.worker_id).unwrap();
        let _guard = lease.lock().unwrap();
        let operation = self
            .lock()
            .unwrap()
            .worker(worker_ref)
            .unwrap()
            .pending_restore()
            .unwrap();
        self.begin_restore_operation(
            worker_ref,
            operation.operation_id,
            operation.mode,
            self.restore_candidate_execution_context(worker_ref.clone(), operation.operation_id),
        )
        .unwrap();
        if source_repair_possible {
            self.restore_repair_authorizer(worker_ref.clone())(operation.operation_id).unwrap();
        }
        match commit {
            RestoreCommitFact::Committed => {
                self.commit_restored_worker_execution(
                    worker_ref,
                    protocol::WorkerStatus::Idle.into(),
                    WorkerStatus::Idle,
                    Vec::new(),
                )
                .unwrap();
            }
            RestoreCommitFact::LegacyUnknown => {
                let mut state = self.lock().unwrap();
                let mut worker = state.worker(worker_ref).unwrap().clone();
                worker.pending_restore_mut().unwrap().commit = commit;
                state.persist_restore_worker_record(&worker).unwrap();
                state.workers.insert(worker_ref.worker_id, worker);
            }
            RestoreCommitFact::NotCommitted => {}
        }
        operation.operation_id
    }

    #[cfg(test)]
    pub(crate) fn test_restore_request(
        &self,
        worker_ref: &WorkerRef,
    ) -> runtime_api::WorkerRestoreRequest {
        let state = self.lock().unwrap();
        let worker = state.worker(worker_ref).unwrap();
        if let Some(id) = &worker.restore_guard.active_request_id {
            return worker.restore_guard.owners[id].request.clone();
        }
        runtime_api::WorkerRestoreRequest {
            expected_observation_token: worker.restore_guard.observation_token.clone(),
            request_id: uuid::Uuid::now_v7().to_string(),
            preparation: worker
                .workspace_id
                .as_ref()
                .map(|_| runtime_api::WorkerRestorePreparation::default()),
        }
    }

    /// Private startup and exact pending-owner reconciliation use the durable payload.
    fn restore_admitted_worker_under_lock(
        &self,
        worker_ref: &WorkerRef,
        mode: WorkerRestoreMode,
    ) -> Result<RuntimeWorkerRestoreResult, RuntimeError> {
        self.restore_admitted_with_recovery_under_lock(
            worker_ref,
            mode,
            RestoreRecoveryAction::Continue,
        )
    }

    fn restore_admitted_with_recovery_under_lock(
        &self,
        worker_ref: &WorkerRef,
        mode: WorkerRestoreMode,
        recovery: RestoreRecoveryAction,
    ) -> Result<RuntimeWorkerRestoreResult, RuntimeError> {
        self.lock()?
            .ensure_subject_not_reserved(worker_ref, false)?;
        let owner = {
            let state = self.lock()?;
            let worker = state.worker(worker_ref)?;
            match worker.restore_guard.active_request_id.as_ref() {
                Some(id) => {
                    let owner = worker.restore_guard.owners.get(id).ok_or_else(|| {
                        RuntimeError::InvalidRequest(
                            "Active Restore request has no persisted owner".into(),
                        )
                    })?;
                    if worker
                        .pending_restore()
                        .is_some_and(|pending| pending.operation_id != owner.operation_id)
                    {
                        return Err(RuntimeError::RestoreObservationConflict {
                            worker_id: worker_ref.worker_id,
                        });
                    }
                    Some(owner.clone())
                }
                None => None,
            }
        };
        if let Some(owner) = owner {
            // A settled owner must never turn into a fresh execution, including
            // when startup encounters an old active-request marker.
            if let Some(receipt) = owner.receipt {
                return Ok(receipt);
            }
            if owner.execution_started {
                let committed_detail = {
                    let state = self.lock()?;
                    let worker = state.worker(worker_ref)?;
                    if worker.pending_restore().is_none() && worker.pending_stop().is_none() {
                        if !worker.execution_bound || !worker.status().is_active() {
                            return Ok(RuntimeWorkerRestoreResult::failed(
                                WorkerRestoreState::ReconciliationRequired,
                                RuntimeControlCause::ResultUnavailable,
                                "worker_restore_terminal_receipt_missing",
                                "Restore execution was started but its terminal receipt is unavailable",
                            ));
                        }
                        Some(worker.restored_detail())
                    } else {
                        None
                    }
                };
                if let Some(detail) = committed_detail {
                    // A historical binding is not current readiness. The exact
                    // execution must still attest its operation and endpoint.
                    let backend = self.lock()?.execution_backend.clone();
                    let readiness = backend
                        .ok_or_else(|| "Runtime has no Worker execution backend".to_owned())
                        .and_then(|backend| {
                            backend.activate_restored_worker(owner.operation_id, worker_ref)
                        });
                    if let Err(message) = readiness {
                        return Ok(RuntimeWorkerRestoreResult::failed(
                            WorkerRestoreState::ReconciliationRequired,
                            RuntimeControlCause::ExecutionUnavailable,
                            "worker_restore_saved_binding_not_ready",
                            sanitize_worker_restore_failure_message(&message),
                        ));
                    }
                    let result = RuntimeWorkerRestoreResult::accepted(detail);
                    self.finish_restore_receipt(worker_ref, &result)?;
                    return Ok(result);
                }
            }
        }
        let result = self.restore_worker_with_recovery_under_lock(worker_ref, mode, recovery)?;
        self.finish_restore_receipt(worker_ref, &result)?;
        Ok(result)
    }

    fn finish_restore_receipt(
        &self,
        worker_ref: &WorkerRef,
        result: &RuntimeWorkerRestoreResult,
    ) -> Result<(), RuntimeError> {
        if result.state == WorkerRestoreState::ReconciliationRequired {
            return Ok(());
        }
        #[cfg(test)]
        if result.state == WorkerRestoreState::Accepted {
            let gate = self
                .restore_continuations
                .terminal_receipt_gate
                .lock()
                .unwrap()
                .take();
            if let Some(gate) = gate {
                let operation = self
                    .lock()?
                    .worker(worker_ref)?
                    .pending_restore()
                    .expect("terminal receipt follows committed operation")
                    .operation_id;
                gate.wait(operation);
            }
        }
        let mut state = self.lock()?;
        let mut candidate = state.worker(worker_ref)?.clone();
        if candidate.restore_guard.active_request_id.is_some()
            || candidate.pending_restore().is_some()
        {
            if result.state != WorkerRestoreState::Accepted {
                candidate.ensure_restore_rollback_allowed()?;
            }
            candidate.restore_guard.finish(result.clone());
            candidate.settle_restore();
            state.persist_restore_worker_record(&candidate)?;
            state.workers.insert(worker_ref.worker_id, candidate);
            if result.state == WorkerRestoreState::Accepted {
                state.publish_worker_upsert(worker_ref.worker_id)?;
            }
        }
        Ok(())
    }

    #[cfg(test)]
    fn restore_worker_under_lock(
        &self,
        worker_ref: &WorkerRef,
        mode: WorkerRestoreMode,
    ) -> Result<RuntimeWorkerRestoreResult, RuntimeError> {
        self.restore_worker_with_recovery_under_lock(
            worker_ref,
            mode,
            RestoreRecoveryAction::Continue,
        )
    }

    fn restore_worker_with_recovery_under_lock(
        &self,
        worker_ref: &WorkerRef,
        mode: WorkerRestoreMode,
        recovery: RestoreRecoveryAction,
    ) -> Result<RuntimeWorkerRestoreResult, RuntimeError> {
        self.lock()?
            .ensure_subject_not_reserved(worker_ref, false)?;
        let fresh_operation_id = {
            let state = self.lock()?;
            let worker = state.worker(worker_ref)?;
            worker
                .restore_guard
                .active_request_id
                .as_ref()
                .and_then(|id| worker.restore_guard.owners.get(id))
                .map(|owner| owner.operation_id)
                .unwrap_or_else(WorkerLifecycleOperationId::new)
        };
        let (backend, request, operation_id, operation_mode, reconcile, candidate_context) = {
            let state = self.lock()?;
            state.ensure_running()?;
            let worker = state.worker(worker_ref)?;
            if worker.pending_stop().is_some() {
                return Ok(RuntimeWorkerRestoreResult::failed(
                    WorkerRestoreState::ReconciliationRequired,
                    RuntimeControlCause::RestoreAdmissionBusy,
                    "worker_stop_reconciliation_pending",
                    "Worker stop reconciliation is still pending",
                ));
            }
            let pending_restore = worker.pending_restore();
            if pending_restore
                .is_some_and(|pending| pending.commit == RestoreCommitFact::LegacyUnknown)
            {
                return Ok(RuntimeWorkerRestoreResult::failed(
                    WorkerRestoreState::ReconciliationRequired,
                    RuntimeControlCause::ResultUnavailable,
                    "worker_restore_legacy_decision_unknown",
                    "The saved Restore lacks commit evidence; do not replay execution or infer rollback",
                ));
            }
            let reconcile = pending_restore.is_some()
                && worker
                    .restore_guard
                    .active_request_id
                    .as_ref()
                    .and_then(|id| worker.restore_guard.owners.get(id))
                    .is_none_or(|owner| owner.execution_started);
            let operation_id = pending_restore
                .map(|pending| pending.operation_id)
                .unwrap_or(fresh_operation_id);
            let operation_mode = pending_restore.map(|pending| pending.mode).unwrap_or(mode);
            if !reconcile && mode == WorkerRestoreMode::Automatic && !worker.awaiting_restore() {
                return Ok(RuntimeWorkerRestoreResult::accepted(worker.detail()));
            }
            let owner = worker
                .restore_guard
                .active_request_id
                .as_ref()
                .and_then(|id| worker.restore_guard.owners.get(id));
            let prepared_worker = match owner.map_or_else(
                || Ok(worker.clone()),
                |owner| owner.prepared_worker_record(worker),
            ) {
                Ok(prepared) => prepared,
                Err(error) => {
                    return Ok(RuntimeWorkerRestoreResult::failed(
                        if reconcile {
                            WorkerRestoreState::ReconciliationRequired
                        } else {
                            WorkerRestoreState::Rejected
                        },
                        error.control_cause(),
                        "worker_restore_preparation_rejected",
                        sanitize_worker_restore_failure_message(&error.to_string()),
                    ));
                }
            };
            let worker = &prepared_worker;
            let Some(worker_request) = worker.request.clone() else {
                return Ok(RuntimeWorkerRestoreResult::failed(
                    WorkerRestoreState::Rejected,
                    RuntimeControlCause::StoreUnavailable,
                    "worker_restore_metadata_unavailable",
                    "Persisted Worker restore metadata is unavailable",
                ));
            };
            let Some(backend) = state.execution_backend.clone() else {
                return Ok(RuntimeWorkerRestoreResult::failed(
                    WorkerRestoreState::Rejected,
                    RuntimeControlCause::ExecutionUnavailable,
                    "worker_restore_backend_unavailable",
                    "Runtime has no Worker execution backend",
                ));
            };
            let workspace_scope = worker_request.workspace_api.as_ref().and_then(|api| {
                state
                    .workspace_owners
                    .get(&api.workspace_id)
                    .map(|server_id| RuntimeWorkspaceScope::new(&api.workspace_id, server_id))
            });
            let candidate_context =
                worker
                    .restore_candidate_context()
                    .clone()
                    .unwrap_or_else(|| {
                        self.restore_candidate_execution_context(worker_ref.clone(), operation_id)
                    });
            // First-head repair needs the original launch Prompt material. Use
            // only the exact cached snapshot, never current Profile resolution;
            // ordinary saved-head restore still works without that cache.
            let config_bundle = worker_request.config_bundle.as_ref().and_then(|reference| {
                state
                    .config_bundles
                    .get(&reference.id)
                    .filter(|bundle| bundle.metadata.digest == reference.digest)
                    .cloned()
            });
            let request = WorkerExecutionRestoreRequest {
                // A committed decision also permits canonical activation effects.
                // Cold reconstruction must retain that possibility through even a
                // read-only failure, not cache it as an uncommitted rollback.
                source_repair_possible: pending_restore.is_some_and(|pending| {
                    pending.source_repair_possible || pending.commit == RestoreCommitFact::Committed
                }),
                operation_id,
                worker_ref: worker_ref.clone(),
                request: worker_request,
                workspace_scope,
                context: candidate_context.clone(),
                previous_workdir_attachments: worker.workdir_attachments.clone(),
                logical_workdir_attachments: worker.logical_workdir_attachments.clone(),
                workdir_attachments: BTreeMap::new(),
                deferred_workdir_sessions: BTreeMap::new(),
                deferred_workdir_scope: Arc::new(std::sync::OnceLock::new()),
                config_bundle,
            };
            (
                backend,
                request,
                operation_id,
                operation_mode,
                reconcile,
                candidate_context,
            )
        };

        let uncommitted = self
            .lock()?
            .worker(worker_ref)?
            .pending_restore()
            .is_some_and(|pending| {
                pending.operation_id == operation_id
                    && pending.commit == RestoreCommitFact::NotCommitted
            });
        let reclaim = uncommitted
            && (recovery == RestoreRecoveryAction::ReclaimUncommitted
                || (reconcile
                    && match backend.restore_recovery_disposition(operation_id, worker_ref) {
                        Some(crate::execution::RestoreRecoveryDisposition::Reclaim) | None => true,
                        Some(crate::execution::RestoreRecoveryDisposition::Absent) => self
                            .lock()?
                            .worker(worker_ref)?
                            .restore_candidate_context()
                            .is_none(),
                        Some(_) => false,
                    }));
        let reconcile = reconcile || reclaim;
        if !reconcile && let Err(result) = backend.preflight_restore(&request) {
            // A preflight may attest an already-connected Controller snapshot.
            // Repeated restore is read-only; do not replace its operation owner.
            if result.outcome == crate::execution::WorkerExecutionOutcome::Busy
                && let Some(snapshot) = result.worker_state.as_ref()
            {
                let unfinished_context = {
                    self.lock()?
                        .worker(worker_ref)?
                        .restore_candidate_context()
                        .clone()
                };
                if let Some(context) = unfinished_context {
                    // The prior aggregate commit succeeded, but observation
                    // activation can still be unfinished after a transient error.
                    if let Err(error) =
                        self.activate_restore_candidate_context(worker_ref, &context)
                    {
                        return Ok(RuntimeWorkerRestoreResult::failed(
                            WorkerRestoreState::ReconciliationRequired,
                            error.control_cause(),
                            "worker_restore_observation_activation_pending",
                            sanitize_worker_restore_failure_message(&error.to_string()),
                        ));
                    }
                } else {
                    self.lock()?
                        .worker_mut(worker_ref)?
                        .attest_existing_execution(snapshot)?;
                }
                let mut detail = self.lock()?.worker(worker_ref)?.restored_detail();
                detail.worker_state = Some(snapshot.clone());
                return Ok(RuntimeWorkerRestoreResult::accepted(detail));
            }
            return Ok(RuntimeWorkerRestoreResult::failed(
                WorkerRestoreState::Rejected,
                match result.outcome {
                    crate::execution::WorkerExecutionOutcome::Busy
                    | crate::execution::WorkerExecutionOutcome::Rejected => {
                        RuntimeControlCause::ExecutionRejected
                    }
                    crate::execution::WorkerExecutionOutcome::Unsupported => {
                        RuntimeControlCause::UnsupportedOperation
                    }
                    crate::execution::WorkerExecutionOutcome::Errored => {
                        RuntimeControlCause::ExecutionFailed
                    }
                    crate::execution::WorkerExecutionOutcome::Accepted => {
                        RuntimeControlCause::ResultUnavailable
                    }
                },
                "worker_restore_preflight_rejected",
                sanitize_worker_restore_failure_message(&result.message_or_default()),
            )
            .with_execution_failure(&result));
        }

        if !reconcile
            && let Err(error) = self.begin_restore_operation(
                worker_ref,
                operation_id,
                operation_mode,
                candidate_context.clone(),
            )
        {
            if matches!(error, RuntimeError::StoreCommitOutcomeUnknown { .. }) {
                return Ok(RuntimeWorkerRestoreResult::failed(
                    WorkerRestoreState::ReconciliationRequired,
                    error.control_cause(),
                    "worker_restore_operation_commit_unknown",
                    "Worker restore operation persistence is uncertain; reconcile before retrying",
                ));
            }
            return Err(error);
        }

        let completed_failure = backend.completed_restore_failure(operation_id, worker_ref);
        let has_completed_failure = completed_failure.is_some();
        let restore_result = if let Some(result) = completed_failure {
            result
        } else if reclaim {
            backend.reclaim_uncommitted_restore(request)
        } else if reconcile {
            backend.reconcile_restore(request)
        } else {
            backend.restore_worker(request)
        };
        match restore_result {
            WorkerExecutionSpawnResult::Connected {
                worker_state,
                workdir_attachments,
            } => {
                #[cfg(feature = "restore-checkpoints")]
                self.test_restore_checkpoint(
                    worker_ref,
                    operation_id,
                    crate::restore_checkpoints::RestoreCheckpointStage::PreparedNotCommitted,
                );
                let commit = self.commit_restored_worker_execution(
                    worker_ref,
                    worker_state.clone(),
                    WorkerStatus::Idle,
                    workdir_attachments.clone(),
                );
                match commit {
                    Ok(_) => {
                        #[cfg(feature = "restore-checkpoints")]
                        self.test_restore_checkpoint(
                            worker_ref,
                            operation_id,
                            crate::restore_checkpoints::RestoreCheckpointStage::CommittedPreterminal,
                        );
                        if let Err(error) =
                            backend.activate_restored_worker(operation_id, worker_ref)
                        {
                            self.retain_restore_reconciliation_pending(
                                worker_ref,
                                candidate_context.clone(),
                            )?;
                            return Ok(RuntimeWorkerRestoreResult::failed(
                                WorkerRestoreState::ReconciliationRequired,
                                RuntimeControlCause::ExecutionUnavailable,
                                "worker_restore_activation_pending",
                                sanitize_worker_restore_failure_message(&error),
                            ));
                        }
                        #[cfg(feature = "restore-checkpoints")]
                        self.test_restore_checkpoint(
                            worker_ref,
                            operation_id,
                            crate::restore_checkpoints::RestoreCheckpointStage::ActivatedPreterminal,
                        );
                        if let Err(error) =
                            self.activate_restore_candidate_context(worker_ref, &candidate_context)
                        {
                            tracing::error!(
                                worker_id = %worker_ref.worker_id,
                                error = %error,
                                "Worker restore committed but buffered protocol observations could not be activated"
                            );
                            return Ok(RuntimeWorkerRestoreResult::failed(
                                WorkerRestoreState::ReconciliationRequired,
                                error.control_cause(),
                                "worker_restore_observation_activation_pending",
                                sanitize_worker_restore_failure_message(&error.to_string()),
                            ));
                        }
                        let worker = self.lock()?.worker(worker_ref)?.restored_detail();
                        let result = RuntimeWorkerRestoreResult::accepted(worker);
                        if let Err(error) = self.finish_restore_receipt(worker_ref, &result) {
                            return Ok(RuntimeWorkerRestoreResult::failed(
                                WorkerRestoreState::ReconciliationRequired,
                                error.control_cause(),
                                "worker_restore_receipt_commit_pending",
                                sanitize_worker_restore_failure_message(&error.to_string()),
                            ));
                        }
                        Ok(result)
                    }
                    Err(error) => {
                        let known_uncommitted =
                            !matches!(error, RuntimeError::StoreCommitOutcomeUnknown { .. })
                                && self
                                    .lock()?
                                    .worker(worker_ref)?
                                    .pending_restore()
                                    .is_some_and(|pending| {
                                        pending.operation_id == operation_id
                                            && pending.commit == RestoreCommitFact::NotCommitted
                                    });
                        if known_uncommitted {
                            if let WorkerExecutionSpawnResult::RolledBack(discard_result) =
                                backend.discard_uncommitted_restore(operation_id, worker_ref)
                            {
                                self.discard_restore_candidate_context(
                                    worker_ref,
                                    &candidate_context,
                                )?;
                                let receipt = RuntimeWorkerRestoreResult::failed(
                                    WorkerRestoreState::RolledBack,
                                    error.control_cause(),
                                    "worker_restore_decision_not_committed",
                                    sanitize_worker_restore_failure_message(&error.to_string()),
                                )
                                .with_execution_failure(&discard_result);
                                if self.settle_restore_rollback(worker_ref, &receipt).is_ok() {
                                    return Ok(receipt);
                                }
                            }
                        }
                        tracing::error!(
                            worker_id = %worker_ref.worker_id,
                            error = %error,
                            "Worker restore decision did not confirm success; preserving operation ownership"
                        );
                        if let Err(retain_error) = self.retain_restore_execution_evidence(
                            worker_ref,
                            worker_state,
                            workdir_attachments,
                            candidate_context.clone(),
                        ) {
                            tracing::error!(
                                worker_id = %worker_ref.worker_id,
                                error = %retain_error,
                                "failed to persist restore execution evidence; original operation remains pending"
                            );
                        }
                        Ok(RuntimeWorkerRestoreResult::failed(
                            WorkerRestoreState::ReconciliationRequired,
                            error.control_cause(),
                            "worker_restore_commit_reconciliation_required",
                            sanitize_worker_restore_failure_message(&error.to_string()),
                        ))
                    }
                }
            }
            WorkerExecutionSpawnResult::Rejected(result) => {
                if reconcile && !has_completed_failure {
                    return Ok(RuntimeWorkerRestoreResult::failed(
                        WorkerRestoreState::ReconciliationRequired,
                        match result.outcome {
                            crate::execution::WorkerExecutionOutcome::Busy
                            | crate::execution::WorkerExecutionOutcome::Rejected => {
                                RuntimeControlCause::ExecutionRejected
                            }
                            crate::execution::WorkerExecutionOutcome::Unsupported => {
                                RuntimeControlCause::UnsupportedOperation
                            }
                            crate::execution::WorkerExecutionOutcome::Errored => {
                                RuntimeControlCause::ExecutionFailed
                            }
                            crate::execution::WorkerExecutionOutcome::Accepted => {
                                RuntimeControlCause::ResultUnavailable
                            }
                        },
                        "worker_restore_reconciliation_rejected",
                        sanitize_worker_restore_failure_message(&result.message_or_default()),
                    )
                    .with_execution_failure(&result));
                }
                self.discard_restore_candidate_context(worker_ref, &candidate_context)?;
                let receipt = RuntimeWorkerRestoreResult::failed(
                    WorkerRestoreState::Rejected,
                    match result.outcome {
                        crate::execution::WorkerExecutionOutcome::Busy
                        | crate::execution::WorkerExecutionOutcome::Rejected => {
                            RuntimeControlCause::ExecutionRejected
                        }
                        crate::execution::WorkerExecutionOutcome::Unsupported => {
                            RuntimeControlCause::UnsupportedOperation
                        }
                        crate::execution::WorkerExecutionOutcome::Errored => {
                            RuntimeControlCause::ExecutionFailed
                        }
                        crate::execution::WorkerExecutionOutcome::Accepted => {
                            RuntimeControlCause::ResultUnavailable
                        }
                    },
                    "worker_restore_rejected",
                    sanitize_worker_restore_failure_message(&result.message_or_default()),
                )
                .with_execution_failure(&result);
                if let Err(error) = self.settle_restore_rollback(worker_ref, &receipt) {
                    tracing::error!(
                        worker_id = %worker_ref.worker_id,
                        error = %error,
                        "Worker restore was rejected but its durable operation could not be settled"
                    );
                    return Ok(RuntimeWorkerRestoreResult::failed(
                        WorkerRestoreState::ReconciliationRequired,
                        error.control_cause(),
                        "worker_restore_rejection_commit_failed",
                        "Worker restore was rejected but durable reconciliation is still required",
                    )
                    .with_execution_failure(&result));
                }
                Ok(receipt)
            }
            WorkerExecutionSpawnResult::RolledBack(_result) => {
                let receipt = RuntimeWorkerRestoreResult::failed(
                    WorkerRestoreState::RolledBack,
                    match _result.outcome {
                        crate::execution::WorkerExecutionOutcome::Busy
                        | crate::execution::WorkerExecutionOutcome::Rejected => {
                            RuntimeControlCause::ExecutionRejected
                        }
                        crate::execution::WorkerExecutionOutcome::Unsupported => {
                            RuntimeControlCause::UnsupportedOperation
                        }
                        crate::execution::WorkerExecutionOutcome::Errored => {
                            RuntimeControlCause::ExecutionFailed
                        }
                        crate::execution::WorkerExecutionOutcome::Accepted => {
                            RuntimeControlCause::ResultUnavailable
                        }
                    },
                    "worker_restore_rolled_back",
                    sanitize_worker_restore_failure_message(&_result.message_or_default()),
                )
                .with_execution_failure(&_result);
                self.discard_restore_candidate_context(worker_ref, &candidate_context)?;
                #[cfg(feature = "fs-store")]
                if let Err(error) = self
                    .lock()?
                    .record_restore_failure(worker_ref, &_result, &receipt)
                {
                    tracing::error!(
                        worker_id = %worker_ref.worker_id,
                        error = %error,
                        "Worker restore rolled back but its durable operation could not be settled"
                    );
                    return Ok(RuntimeWorkerRestoreResult::failed(
                        WorkerRestoreState::ReconciliationRequired,
                        error.control_cause(),
                        "worker_restore_rollback_commit_failed",
                        "Worker restore rolled back but durable reconciliation is still required",
                    )
                    .with_execution_failure(&_result));
                }
                #[cfg(not(feature = "fs-store"))]
                self.settle_restore_rollback(worker_ref, &receipt)?;
                Ok(receipt)
            }
            WorkerExecutionSpawnResult::ReconciliationRequired {
                result,
                worker_state,
                workdir_attachments,
            } => {
                if let Some(worker_state) = worker_state {
                    if let Err(retain_error) = self.retain_restore_execution_evidence(
                        worker_ref,
                        worker_state,
                        workdir_attachments,
                        candidate_context.clone(),
                    ) {
                        tracing::error!(
                            worker_id = %worker_ref.worker_id,
                            error = %retain_error,
                            "failed to persist restore execution evidence; in-process reconciliation remains required"
                        );
                    }
                } else if let Err(retain_error) = self
                    .retain_restore_reconciliation_pending(worker_ref, candidate_context.clone())
                {
                    tracing::error!(
                        worker_id = %worker_ref.worker_id,
                        error = %retain_error,
                        "failed to persist pending restore reconciliation marker"
                    );
                }
                Ok(RuntimeWorkerRestoreResult::failed(
                    WorkerRestoreState::ReconciliationRequired,
                    match result.outcome {
                        crate::execution::WorkerExecutionOutcome::Busy
                        | crate::execution::WorkerExecutionOutcome::Rejected => {
                            RuntimeControlCause::ExecutionRejected
                        }
                        crate::execution::WorkerExecutionOutcome::Unsupported => {
                            RuntimeControlCause::UnsupportedOperation
                        }
                        crate::execution::WorkerExecutionOutcome::Errored => {
                            RuntimeControlCause::ExecutionFailed
                        }
                        crate::execution::WorkerExecutionOutcome::Accepted => {
                            RuntimeControlCause::ResultUnavailable
                        }
                    },
                    "worker_restore_reconciliation_required",
                    sanitize_worker_restore_failure_message(&format!(
                        "Worker restore requires reconciliation ({:?}): {}",
                        result.outcome,
                        result.message_or_default(),
                    )),
                )
                .with_execution_failure(&result))
            }
            WorkerExecutionSpawnResult::Errored(_result) => {
                if let Err(retain_error) = self
                    .retain_restore_reconciliation_pending(worker_ref, candidate_context.clone())
                {
                    tracing::error!(
                        worker_id = %worker_ref.worker_id,
                        error = %retain_error,
                        "failed to persist pending restore reconciliation marker"
                    );
                }
                Ok(RuntimeWorkerRestoreResult::failed(
                    WorkerRestoreState::ReconciliationRequired,
                    match _result.outcome {
                        crate::execution::WorkerExecutionOutcome::Busy
                        | crate::execution::WorkerExecutionOutcome::Rejected => {
                            RuntimeControlCause::ExecutionRejected
                        }
                        crate::execution::WorkerExecutionOutcome::Unsupported => {
                            RuntimeControlCause::UnsupportedOperation
                        }
                        crate::execution::WorkerExecutionOutcome::Errored => {
                            RuntimeControlCause::ExecutionFailed
                        }
                        crate::execution::WorkerExecutionOutcome::Accepted => {
                            RuntimeControlCause::ResultUnavailable
                        }
                    },
                    "worker_restore_backend_outcome_unknown",
                    sanitize_worker_restore_failure_message(&_result.message_or_default()),
                )
                .with_execution_failure(&_result))
            }
        }
    }

    fn activate_restore_candidate_context(
        &self,
        worker_ref: &WorkerRef,
        context: &crate::execution::WorkerExecutionContext,
    ) -> Result<(), RuntimeError> {
        // Backend activation precedes this owner-side candidate handoff.
        self.lock()?
            .worker_mut(worker_ref)?
            .begin_restore_publication()?;
        context.activate_candidate()?;
        Ok(())
    }

    fn discard_restore_candidate_context(
        &self,
        worker_ref: &WorkerRef,
        context: &crate::execution::WorkerExecutionContext,
    ) -> Result<(), RuntimeError> {
        // Cleanup/rejection proved no live candidate remains. Detach its
        // discarded publication owner even if journal settlement later fails.
        self.lock()?
            .worker_mut(worker_ref)?
            .take_restore_candidate_context();
        context.discard_candidate();
        Ok(())
    }

    fn ensure_worker_operation_settled(&self, worker_ref: &WorkerRef) -> Result<(), RuntimeError> {
        let mut state = self.lock()?;
        state.refresh_uncertain_worker_write(worker_ref)?;
        state.ensure_subject_not_reserved(worker_ref, false)?;
        let worker = state.worker(worker_ref)?;
        if let Some(operation) = worker.pending_lifecycle_operation_name() {
            return Err(RuntimeError::WorkerExecutionUnavailable {
                worker_id: worker_ref.worker_id,
                message: format!("worker {operation} reconciliation is pending"),
            });
        }
        Ok(())
    }

    /// Accept input into a Worker through a workspace-scoped Runtime authorization context.
    pub fn send_input_scoped(
        &self,
        scope: &RuntimeWorkspaceScope,
        worker_ref: &WorkerRef,
        input: WorkerInput,
    ) -> Result<WorkerInteractionAck, RuntimeError> {
        self.send_input_with_scope(worker_ref, input, Some(scope))
    }

    /// Accept input into a Worker.
    pub fn send_input(
        &self,
        worker_ref: &WorkerRef,
        input: WorkerInput,
    ) -> Result<WorkerInteractionAck, RuntimeError> {
        self.send_input_with_scope(worker_ref, input, None)
    }

    /// Observe canonical Stopped without retaining lifecycle exclusion after return.
    /// Use [`Self::with_current_stopped_execution`] to act under that exclusion.
    pub fn current_stopped_execution(
        &self,
        worker_ref: &WorkerRef,
        expected_observation_token: &str,
    ) -> Result<Option<crate::execution::WorkerExecutionTermination>, RuntimeError> {
        self.with_current_stopped_execution(worker_ref, expected_observation_token, |receipt| {
            receipt
        })
    }

    /// Run an action under the Worker operation lock after confirming canonical
    /// normal Stopped and the exact observed lifecycle token. Runtime state is
    /// unlocked before the action; Restore remains excluded until it returns.
    /// The action must not reenter an API that waits for this Worker's operation lock.
    ///
    /// The optional retained receipt is provenance, not an additional shutdown
    /// prerequisite. This never stops/restores a Worker or fabricates missing
    /// submission history. A missing receipt still permits the action.
    ///
    /// The token rejects intervening lifecycle changes, not a mismatched Job binding.
    /// Callers still own that binding and Host drain. Historical stop replay is not
    /// a current read. No exclusion or persistent seal survives the action's return.
    pub fn with_current_stopped_execution<T>(
        &self,
        worker_ref: &WorkerRef,
        expected_observation_token: &str,
        action: impl FnOnce(Option<crate::execution::WorkerExecutionTermination>) -> T,
    ) -> Result<T, RuntimeError> {
        let operation_lock = self.worker_operation_lock(worker_ref.worker_id)?;
        let _guard = operation_lock.try_lock().map_err(|error| match error {
            std::sync::TryLockError::WouldBlock => RuntimeError::WorkerExecutionUnavailable {
                worker_id: worker_ref.worker_id,
                message: "worker lifecycle operation is in progress".into(),
            },
            std::sync::TryLockError::Poisoned(_) => RuntimeError::StatePoisoned,
        })?;
        let mut state = self.lock()?;
        state.refresh_uncertain_worker_write(worker_ref)?;
        let worker = state.worker(worker_ref)?;
        if worker.restore_guard.observation_token != expected_observation_token {
            return Err(RuntimeError::WorkerExecutionUnavailable {
                worker_id: worker_ref.worker_id,
                message: "worker lifecycle observation changed".into(),
            });
        }
        if !matches!(worker.execution, WorkerExecutionState::Stopped)
            || worker.restore_guard.active_request_id.is_some()
        {
            return Err(RuntimeError::WorkerExecutionUnavailable {
                worker_id: worker_ref.worker_id,
                message: "worker is not currently normally Stopped".into(),
            });
        }
        let termination = worker.restore_guard.execution_termination.clone();
        drop(state);
        Ok(action(termination))
    }

    /// Read the execution owner's retained termination receipt without stopping,
    /// restoring or inferring shutdown from persisted status or process restart.
    pub fn execution_termination(
        &self,
        worker_ref: &WorkerRef,
    ) -> Result<Option<crate::execution::WorkerExecutionTermination>, RuntimeError> {
        let operation_lock = self.worker_operation_lock(worker_ref.worker_id)?;
        let _guard = operation_lock
            .lock()
            .map_err(|_| RuntimeError::StatePoisoned)?;
        self.execution_termination_under_lock(worker_ref)
    }

    // Caller holds the Runtime Worker operation lock, including deletion callers.
    fn execution_termination_under_lock(
        &self,
        worker_ref: &WorkerRef,
    ) -> Result<Option<crate::execution::WorkerExecutionTermination>, RuntimeError> {
        let (backend, saved) = {
            let mut state = self.lock()?;
            state.ensure_worker_ref(worker_ref)?;
            // Unknown save acknowledgements must resolve against the same
            // canonical operation before exposing its termination evidence.
            state.refresh_uncertain_worker_write(worker_ref)?;
            let worker = state.worker(worker_ref)?;
            let saved = worker
                .stop_termination()
                .cloned()
                .or_else(|| worker.restore_guard.execution_termination.clone())
                .filter(|receipt| {
                    worker.pending_stop().map_or_else(
                        || {
                            worker.status() == WorkerStatus::Stopped
                                && worker.pending_restore().is_none()
                        },
                        |pending| pending.operation_id == receipt.stop_operation_id,
                    )
                });
            let backend = state.execution_backend.clone().ok_or_else(|| {
                RuntimeError::WorkerExecutionUnavailable {
                    worker_id: worker_ref.worker_id,
                    message: "runtime has no execution backend".into(),
                }
            })?;
            (backend, saved)
        };
        let Some(saved) = saved else {
            // A backend map or stopped observation alone is not durable evidence.
            return Ok(None);
        };
        let receipt = backend
            .reconcile_termination_receipt(worker_ref, &saved)
            .map_err(|message| RuntimeError::WorkerExecutionUnavailable {
                worker_id: worker_ref.worker_id,
                message,
            })?;
        if receipt.as_ref().is_some_and(|receipt| {
            !receipt.confirms_scope_shutdown(worker_ref, receipt.stop_operation_id)
                || &saved != receipt
        }) {
            return Err(RuntimeError::WorkerExecutionUnavailable {
                worker_id: worker_ref.worker_id,
                message: "scope-termination receipt does not match canonical operation evidence"
                    .into(),
            });
        }
        Ok(receipt)
    }

    /// Read the existing exact Submit receipt without dispatching input, restoring a
    /// Controller, changing lifecycle state, or replacing retained execution failures.
    /// A missing receipt does not establish nonacceptance.
    pub fn reconcile_input(
        &self,
        worker_ref: &WorkerRef,
        input: WorkerInput,
    ) -> Result<WorkerExecutionResult, RuntimeError> {
        validate_worker_input(&input)?;
        let expected = input
            .submission_request_id
            .as_deref()
            .filter(|id| !id.trim().is_empty())
            .ok_or_else(|| {
                RuntimeError::InvalidRequest(
                    "receipt lookup requires a stable submission request id".into(),
                )
            })?;
        if !matches!(
            input.kind,
            WorkerInputKind::User | WorkerInputKind::UserIfIdle
        ) {
            return Err(RuntimeError::InvalidRequest(
                "receipt lookup requires Submit input".into(),
            ));
        }
        let operation_lock = self.worker_operation_lock(worker_ref.worker_id)?;
        let _guard = operation_lock
            .lock()
            .map_err(|_| RuntimeError::StatePoisoned)?;
        let backend = {
            let state = self.lock()?;
            state.ensure_running()?;
            state.ensure_worker_ref(worker_ref)?;
            state.worker(worker_ref)?;
            state.execution_backend.clone().ok_or_else(|| {
                RuntimeError::WorkerExecutionUnavailable {
                    worker_id: worker_ref.worker_id,
                    message: "runtime has no execution backend".into(),
                }
            })?
        };
        let mut receipt = backend.reconcile_submission(worker_ref, input.clone());
        if receipt.is_accepted()
            && (receipt.operation != WorkerExecutionOperation::Input
                || receipt.submission.as_ref().is_none_or(|ack| {
                    ack.submission_request_id != expected || ack.submission_id.trim().is_empty()
                }))
        {
            receipt.outcome = crate::execution::WorkerExecutionOutcome::Errored;
            receipt.submission = None;
            receipt.message =
                Some("exact submission receipt mismatch; acceptance is not established".into());
        }
        Ok(receipt)
    }

    fn send_input_with_scope(
        &self,
        worker_ref: &WorkerRef,
        mut input: WorkerInput,
        scope: Option<&RuntimeWorkspaceScope>,
    ) -> Result<WorkerInteractionAck, RuntimeError> {
        let operation_lock = self.worker_operation_lock(worker_ref.worker_id)?;
        let _operation_guard = operation_lock
            .lock()
            .map_err(|_| RuntimeError::StatePoisoned)?;
        if let Some(scope) = scope {
            self.ensure_worker_in_workspace(scope, worker_ref)?;
        }
        validate_worker_input(&input)?;
        if matches!(
            input.kind,
            WorkerInputKind::User | WorkerInputKind::UserIfIdle | WorkerInputKind::Notify
        ) {
            let request_id = input
                .submission_request_id
                .clone()
                .filter(|request_id| !request_id.trim().is_empty())
                .unwrap_or_else(|| Uuid::now_v7().to_string());
            input.submission_request_id = Some(request_id);
        }
        let expected_submission_id = matches!(
            input.kind,
            WorkerInputKind::User | WorkerInputKind::UserIfIdle
        )
        .then(|| {
            input
                .submission_request_id
                .clone()
                .expect("User input request id must be assigned before dispatch")
        });
        let expected_notification_id = (input.kind == WorkerInputKind::Notify).then(|| {
            input
                .submission_request_id
                .clone()
                .expect("Notify request id must be assigned before dispatch")
        });
        if input.kind == WorkerInputKind::UserIfIdle {
            let state = self.lock()?;
            let worker = state.worker(worker_ref)?;
            // Stopped/restoring Workers have no controller to enforce admission.
            // Live busy state is checked atomically by the controller, not here.
            if worker.status() == WorkerStatus::Stopped || worker.has_pending_lifecycle_operation()
            {
                let cause = if worker.status() == WorkerStatus::Stopped {
                    protocol::control_failure::RuntimeControlCause::ExecutionUnavailable
                } else {
                    protocol::control_failure::RuntimeControlCause::CommandInvalidState
                };
                let result = WorkerExecutionResult::rejected(
                    WorkerExecutionOperation::Input,
                    "WorkerSendInput was not dispatched: no settled live Controller",
                )
                .with_control_cause(cause);
                return Err(RuntimeError::WorkerExecutionRejected {
                    worker_id: worker_ref.worker_id,
                    operation: result.operation,
                    outcome: result.outcome,
                    message: result.message_or_default(),
                    result,
                });
            }
        }
        self.ensure_worker_operation_settled(worker_ref)?;
        let backend = {
            let state = self.lock()?;
            state.ensure_running()?;
            state.ensure_worker_ref(worker_ref)?;
            if state.worker(worker_ref)?.active_execution().is_none() {
                let result = WorkerExecutionResult::rejected(
                    WorkerExecutionOperation::Input,
                    "Worker has no current Active execution; restore explicitly",
                );
                return Err(RuntimeError::WorkerExecutionRejected {
                    worker_id: worker_ref.worker_id,
                    operation: result.operation,
                    outcome: result.outcome,
                    message: result.message_or_default(),
                    result,
                });
            }
            state.execution_backend.clone().ok_or_else(|| {
                RuntimeError::WorkerExecutionUnavailable {
                    worker_id: worker_ref.worker_id,
                    message: "runtime has no execution backend".to_string(),
                }
            })?
        };

        let mut dispatch_result = backend.dispatch_input(worker_ref, input.clone());
        if input.kind == WorkerInputKind::Compact {
            dispatch_result.require_command_acknowledgement(protocol::WorkerCommandKind::Compact);
        }
        if let Some(expected) = expected_submission_id.as_ref()
            && !matches!(
                dispatch_result.control_cause,
                Some(protocol::control_failure::RuntimeControlCause::PersistenceFailed)
            )
            && matches!(
                dispatch_result.outcome,
                crate::execution::WorkerExecutionOutcome::Accepted
                    | crate::execution::WorkerExecutionOutcome::Errored
            )
            && dispatch_result.submission.as_ref().is_none_or(|ack| {
                &ack.submission_request_id != expected || ack.submission_id.trim().is_empty()
            })
        {
            let receipt = backend.reconcile_submission(worker_ref, input.clone());
            if receipt.is_accepted()
                && receipt.operation == WorkerExecutionOperation::Input
                && dispatch_result
                    .execution_id
                    .is_none_or(|execution_id| receipt.execution_id == Some(execution_id))
                && receipt.submission.as_ref().is_some_and(|ack| {
                    &ack.submission_request_id == expected && !ack.submission_id.trim().is_empty()
                })
            {
                // Receipt acceptance is independent of a later dispatch failure.
                // Keep the original outcome and startup failure attachments intact.
                dispatch_result.submission = receipt.submission;
                if dispatch_result.is_accepted() && receipt.worker_state.is_some() {
                    dispatch_result.worker_state = receipt.worker_state;
                }
            } else {
                // A missing receipt, changed Controller or mismatched acknowledgement
                // cannot establish rejection. Do not retain a foreign request's ack.
                dispatch_result.submission = None;
                dispatch_result.outcome = crate::execution::WorkerExecutionOutcome::Errored;
                let uncertainty = format!(
                    "submission acceptance is unknown for request {expected}; exact receipt reconciliation did not confirm acceptance on the same execution"
                );
                dispatch_result.message = Some(match dispatch_result.message.take() {
                    Some(message) => format!("{message}; {uncertainty}"),
                    None => uncertainty,
                });
            }
        }
        if !dispatch_result.is_accepted() {
            self.record_execution_result(worker_ref, dispatch_result.clone())?;
            return Err(RuntimeError::WorkerExecutionRejected {
                worker_id: worker_ref.worker_id.clone(),
                operation: dispatch_result.operation,
                outcome: dispatch_result.outcome,
                message: dispatch_result.message_or_default(),
                result: dispatch_result,
            });
        }

        if let Some(expected_notification_id) = expected_notification_id
            && dispatch_result
                .notification
                .as_ref()
                .is_none_or(|ack| ack.notification_request_id != expected_notification_id)
        {
            let result = WorkerExecutionResult::rejected(
                WorkerExecutionOperation::Input,
                "execution backend did not acknowledge the durable Runtime notification request id",
            );
            self.record_execution_result(worker_ref, result.clone())?;
            return Err(RuntimeError::WorkerExecutionRejected {
                worker_id: worker_ref.worker_id.clone(),
                operation: result.operation,
                outcome: result.outcome,
                message: result.message_or_default(),
                result,
            });
        }

        let command = dispatch_result.command.clone();
        let submission = dispatch_result.submission.clone();
        let notification = dispatch_result.notification.clone();
        let mut state = self.lock()?;
        state.ensure_running()?;
        if dispatch_result.command.is_none()
            && let Some(snapshot) = dispatch_result.worker_state.as_ref()
        {
            state.commit_response_snapshot(worker_ref, snapshot)?;
        }
        let status = state.worker(worker_ref)?.status();
        #[cfg(feature = "ws-server")]
        if let Some(payload) = input_protocol_event(&input) {
            state.push_worker_observation_event(worker_ref.clone(), payload);
        }

        Ok(WorkerInteractionAck {
            command,
            worker_ref: worker_ref.clone(),
            status,
            submission,
            notification,
        })
    }

    /// Store a client-local file in the owning Worker session before input submit.
    pub fn upload_worker_file_scoped(
        &self,
        scope: &RuntimeWorkspaceScope,
        worker_ref: &WorkerRef,
        file_name: &str,
        media_type: &str,
        content: &[u8],
    ) -> Result<protocol::UploadedFileRef, RuntimeError> {
        self.upload_worker_file_inner(
            worker_ref,
            file_name,
            media_type,
            content,
            None,
            Some(scope),
        )
    }

    pub fn upload_worker_file(
        &self,
        worker_ref: &WorkerRef,
        file_name: &str,
        media_type: &str,
        content: &[u8],
    ) -> Result<protocol::UploadedFileRef, RuntimeError> {
        self.upload_worker_file_inner(worker_ref, file_name, media_type, content, None, None)
    }

    pub fn upload_worker_file_with_context_scoped(
        &self,
        scope: &RuntimeWorkspaceScope,
        worker_ref: &WorkerRef,
        file_name: &str,
        media_type: &str,
        content: &[u8],
        context: &session_store::UploadedFileUploadContext,
    ) -> Result<protocol::UploadedFileRef, RuntimeError> {
        self.upload_worker_file_inner(
            worker_ref,
            file_name,
            media_type,
            content,
            Some(context),
            Some(scope),
        )
    }

    pub fn upload_worker_file_with_context(
        &self,
        worker_ref: &WorkerRef,
        file_name: &str,
        media_type: &str,
        content: &[u8],
        context: &session_store::UploadedFileUploadContext,
    ) -> Result<protocol::UploadedFileRef, RuntimeError> {
        self.upload_worker_file_inner(
            worker_ref,
            file_name,
            media_type,
            content,
            Some(context),
            None,
        )
    }

    fn upload_worker_file_inner(
        &self,
        worker_ref: &WorkerRef,
        file_name: &str,
        media_type: &str,
        content: &[u8],
        context: Option<&session_store::UploadedFileUploadContext>,
        scope: Option<&RuntimeWorkspaceScope>,
    ) -> Result<protocol::UploadedFileRef, RuntimeError> {
        let operation_lock = self.worker_operation_lock(worker_ref.worker_id)?;
        let _operation_guard = operation_lock
            .lock()
            .map_err(|_| RuntimeError::StatePoisoned)?;
        if let Some(scope) = scope {
            self.ensure_worker_in_workspace(scope, worker_ref)?;
        }
        self.ensure_worker_operation_settled(worker_ref)?;
        let backend = {
            let state = self.lock()?;
            state.ensure_running()?;
            state.ensure_worker_ref(worker_ref)?;
            state.worker(worker_ref)?;
            state.execution_backend.clone().ok_or_else(|| {
                RuntimeError::WorkerExecutionUnavailable {
                    worker_id: worker_ref.worker_id,
                    message: "runtime has no execution backend".to_string(),
                }
            })?
        };
        backend
            .upload_file(worker_ref, file_name, media_type, content, context)
            .map_err(|result| RuntimeError::WorkerExecutionRejected {
                worker_id: worker_ref.worker_id.clone(),
                operation: result.operation,
                outcome: result.outcome,
                message: result.message_or_default(),
                result,
            })
    }

    /// Delete an unsubmitted uploaded file from the owning Worker session.
    pub fn delete_worker_uploaded_file_scoped(
        &self,
        scope: &RuntimeWorkspaceScope,
        worker_ref: &WorkerRef,
        artifact_id: &str,
    ) -> Result<(), RuntimeError> {
        self.delete_worker_uploaded_file_with_scope(worker_ref, artifact_id, Some(scope))
    }

    pub fn delete_worker_uploaded_file(
        &self,
        worker_ref: &WorkerRef,
        artifact_id: &str,
    ) -> Result<(), RuntimeError> {
        self.delete_worker_uploaded_file_with_scope(worker_ref, artifact_id, None)
    }

    fn delete_worker_uploaded_file_with_scope(
        &self,
        worker_ref: &WorkerRef,
        artifact_id: &str,
        scope: Option<&RuntimeWorkspaceScope>,
    ) -> Result<(), RuntimeError> {
        let operation_lock = self.worker_operation_lock(worker_ref.worker_id)?;
        let _operation_guard = operation_lock
            .lock()
            .map_err(|_| RuntimeError::StatePoisoned)?;
        if let Some(scope) = scope {
            self.ensure_worker_in_workspace(scope, worker_ref)?;
        }
        self.ensure_worker_operation_settled(worker_ref)?;
        let backend = {
            let state = self.lock()?;
            state.ensure_running()?;
            state.ensure_worker_ref(worker_ref)?;
            state.worker(worker_ref)?;
            state.execution_backend.clone().ok_or_else(|| {
                RuntimeError::WorkerExecutionUnavailable {
                    worker_id: worker_ref.worker_id,
                    message: "runtime has no execution backend".to_string(),
                }
            })?
        };
        let result = backend.delete_uploaded_file(worker_ref, artifact_id);
        if result.is_accepted() {
            Ok(())
        } else {
            Err(RuntimeError::WorkerExecutionRejected {
                worker_id: worker_ref.worker_id.clone(),
                operation: result.operation,
                outcome: result.outcome,
                message: result.message_or_default(),
                result,
            })
        }
    }

    /// Return live completion entries through a workspace-scoped Runtime authorization context.
    pub fn worker_completions_scoped(
        &self,
        scope: &RuntimeWorkspaceScope,
        worker_ref: &WorkerRef,
        kind: protocol::CompletionKind,
        prefix: &str,
        context: Option<&protocol::CompletionContext>,
    ) -> Result<Vec<protocol::CompletionEntry>, RuntimeError> {
        self.worker_completions_with_scope(worker_ref, kind, prefix, context, Some(scope))
    }

    /// Return live completion entries for the Worker composer.
    pub fn worker_completions(
        &self,
        worker_ref: &WorkerRef,
        kind: protocol::CompletionKind,
        prefix: &str,
        context: Option<&protocol::CompletionContext>,
    ) -> Result<Vec<protocol::CompletionEntry>, RuntimeError> {
        self.worker_completions_with_scope(worker_ref, kind, prefix, context, None)
    }

    fn worker_completions_with_scope(
        &self,
        worker_ref: &WorkerRef,
        kind: protocol::CompletionKind,
        prefix: &str,
        context: Option<&protocol::CompletionContext>,
        scope: Option<&RuntimeWorkspaceScope>,
    ) -> Result<Vec<protocol::CompletionEntry>, RuntimeError> {
        let operation_lock = self.worker_operation_lock(worker_ref.worker_id)?;
        let _operation_guard = operation_lock
            .lock()
            .map_err(|_| RuntimeError::StatePoisoned)?;
        if let Some(scope) = scope {
            self.ensure_worker_in_workspace(scope, worker_ref)?;
        }
        let backend = {
            let state = self.lock()?;
            state.ensure_worker_ref(worker_ref)?;
            let worker = state.worker(worker_ref)?;
            if worker.has_pending_lifecycle_operation() {
                return Ok(Vec::new());
            }
            state.execution_backend.clone()
        };
        let Some(backend) = backend else {
            return Ok(Vec::new());
        };
        Ok(backend.worker_completions(worker_ref, kind, prefix, context))
    }

    /// Accept a protocol method through a workspace-scoped Runtime authorization context.
    pub fn send_protocol_method_scoped(
        &self,
        scope: &RuntimeWorkspaceScope,
        worker_ref: &WorkerRef,
        method: Method,
    ) -> Result<Vec<Event>, RuntimeError> {
        self.send_protocol_method_with_scope(worker_ref, method, Some(scope))
    }

    /// Accept a protocol method for a Worker through a Backend/runtime transport.
    ///
    /// Most methods are delivered to the execution backend unchanged. Methods with
    /// direct same-connection replies in the local socket protocol return those
    /// events from this function so WebSocket transports can write them back to the
    /// requesting client without rebroadcasting them.
    pub fn send_protocol_method(
        &self,
        worker_ref: &WorkerRef,
        method: Method,
    ) -> Result<Vec<Event>, RuntimeError> {
        self.send_protocol_method_with_scope(worker_ref, method, None)
    }

    fn send_protocol_method_with_scope(
        &self,
        worker_ref: &WorkerRef,
        method: Method,
        scope: Option<&RuntimeWorkspaceScope>,
    ) -> Result<Vec<Event>, RuntimeError> {
        if let Method::ListCompletions {
            kind,
            prefix,
            request_id,
            context,
        } = method
        {
            let entries = self.worker_completions_with_scope(
                worker_ref,
                kind,
                &prefix,
                context.as_ref(),
                scope,
            )?;
            return Ok(vec![Event::Completions {
                kind,
                prefix,
                request_id,
                context,
                entries,
            }]);
        }
        if matches!(&method, Method::Shutdown { .. }) {
            self.stop_worker_with_scope(
                worker_ref,
                runtime_api::WorkerLifecycleRequest {
                    reason: Some("worker protocol shutdown".to_string()),
                    stop_intent: None,
                },
                scope,
            )?;
            return Ok(Vec::new());
        }
        let operation_lock = self.worker_operation_lock(worker_ref.worker_id)?;
        let _operation_guard = operation_lock
            .lock()
            .map_err(|_| RuntimeError::StatePoisoned)?;
        if let Some(scope) = scope {
            self.ensure_worker_in_workspace(scope, worker_ref)?;
        }
        self.ensure_worker_operation_settled(worker_ref)?;

        let backend = {
            let state = self.lock()?;
            state.ensure_running()?;
            state.ensure_worker_ref(worker_ref)?;
            state.worker(worker_ref)?;
            state.execution_backend.clone().ok_or_else(|| {
                RuntimeError::WorkerExecutionUnavailable {
                    worker_id: worker_ref.worker_id,
                    message: "runtime has no execution backend".to_string(),
                }
            })?
        };

        let dispatch_result = backend.dispatch_method(worker_ref, method);
        if !dispatch_result.is_accepted() {
            self.record_execution_result(worker_ref, dispatch_result.clone())?;
            return Err(RuntimeError::WorkerExecutionRejected {
                worker_id: worker_ref.worker_id.clone(),
                operation: dispatch_result.operation,
                outcome: dispatch_result.outcome,
                message: dispatch_result.message_or_default(),
                result: dispatch_result,
            });
        }

        self.record_execution_result(worker_ref, dispatch_result)?;
        Ok(Vec::new())
    }

    /// Attach one protocol transport under the same admission/authorization lock
    /// as lifecycle operations. The backend owns the real Controller endpoint;
    /// this session is never a Worker catalog field or a routing token.
    #[cfg(feature = "ws-server")]
    pub fn attach_worker_protocol(
        &self,
        worker_ref: &WorkerRef,
    ) -> Result<crate::execution::WorkerProtocolTransport, RuntimeError> {
        self.attach_worker_protocol_with_scope(worker_ref, None)
    }

    #[cfg(feature = "ws-server")]
    fn attach_worker_protocol_with_scope(
        &self,
        worker_ref: &WorkerRef,
        scope: Option<&RuntimeWorkspaceScope>,
    ) -> Result<crate::execution::WorkerProtocolTransport, RuntimeError> {
        let operation_lock = self.worker_operation_lock(worker_ref.worker_id)?;
        let _operation_guard = operation_lock
            .lock()
            .map_err(|_| RuntimeError::StatePoisoned)?;
        if let Some(scope) = scope {
            self.ensure_worker_in_workspace(scope, worker_ref)?;
        }
        self.ensure_worker_operation_settled(worker_ref)?;
        let backend = {
            let state = self.lock()?;
            state.ensure_running()?;
            state.worker(worker_ref)?;
            state.execution_backend.clone().ok_or_else(|| {
                RuntimeError::WorkerExecutionUnavailable {
                    worker_id: worker_ref.worker_id,
                    message: "runtime has no execution backend".to_string(),
                }
            })?
        };
        let transport = backend
            .attach_worker_protocol(worker_ref)
            .map_err(|result| RuntimeError::WorkerExecutionRejected {
                worker_id: worker_ref.worker_id,
                operation: result.operation,
                outcome: result.outcome,
                message: result.message_or_default(),
                result,
            })?;
        if &transport.worker_ref != worker_ref {
            return Err(RuntimeError::WorkerExecutionUnavailable {
                worker_id: worker_ref.worker_id,
                message: "protocol endpoint target does not match the authorized Worker".into(),
            });
        }
        Ok(transport)
    }

    #[cfg(feature = "ws-server")]
    pub fn attach_worker_protocol_scoped(
        &self,
        scope: &RuntimeWorkspaceScope,
        worker_ref: &WorkerRef,
    ) -> Result<crate::execution::WorkerProtocolTransport, RuntimeError> {
        self.attach_worker_protocol_with_scope(worker_ref, Some(scope))
    }

    /// Select a visible saved child Session within the authorized parent endpoint.
    /// The returned transport has no control dispatcher and filters each live
    /// event on the same paired stream used to capture its initial snapshot.
    #[cfg(feature = "ws-server")]
    pub fn attach_internal_worker_protocol_scoped(
        &self,
        scope: &RuntimeWorkspaceScope,
        worker_ref: &WorkerRef,
        internal_session_id: &str,
    ) -> Result<crate::execution::InternalWorkerProtocolTransport, RuntimeError> {
        EventSubscriptionSelector::WorkerProtocol {
            worker_id: protocol::subscription::SubscriptionWorkerId::new(
                worker_ref.worker_id.to_string(),
            )
            .map_err(subscription_validation_error)?,
            runtime_id: None,
            internal_session_id: Some(internal_session_id.to_owned()),
        }
        .validate()
        .map_err(subscription_validation_error)?;
        let transport = self.attach_worker_protocol_with_scope(worker_ref, Some(scope))?;
        crate::execution::InternalWorkerProtocolTransport::select(transport, internal_session_id)
            .map_err(RuntimeError::InvalidRequest)
    }

    #[cfg(feature = "ws-server")]
    /// Checks the authorized Worker against the captured execution endpoint before operating.
    ///
    /// Validates scope, pending lifecycle settlement, and endpoint freshness before durable mutation.
    /// Never forwards send/Shutdown to the next execution of the same WorkerRef, even if this
    /// connection has not observed the old execution ending. Continued registry observation
    /// and the operational connection have separate lifetimes.
    pub fn send_connected_protocol_method_scoped(
        &self,
        scope: &RuntimeWorkspaceScope,
        worker_ref: &WorkerRef,
        transport: &crate::execution::WorkerProtocolTransport,
        method: Method,
    ) -> Result<Vec<Event>, RuntimeError> {
        self.send_connected_protocol_method_with_scope(worker_ref, transport, method, Some(scope))
    }

    #[cfg(feature = "ws-server")]
    pub fn send_connected_protocol_method(
        &self,
        worker_ref: &WorkerRef,
        transport: &crate::execution::WorkerProtocolTransport,
        method: Method,
    ) -> Result<Vec<Event>, RuntimeError> {
        self.send_connected_protocol_method_with_scope(worker_ref, transport, method, None)
    }

    #[cfg(feature = "ws-server")]
    fn send_connected_protocol_method_with_scope(
        &self,
        worker_ref: &WorkerRef,
        transport: &crate::execution::WorkerProtocolTransport,
        method: Method,
        scope: Option<&RuntimeWorkspaceScope>,
    ) -> Result<Vec<Event>, RuntimeError> {
        // Authorization must address the endpoint's actual target, not a
        // different WorkerRef supplied beside a transport captured elsewhere.
        if &transport.worker_ref != worker_ref {
            return Err(RuntimeError::WorkerNotFound {
                worker_id: worker_ref.worker_id,
            });
        }
        let operation_lock = self.worker_operation_lock(worker_ref.worker_id)?;
        let _operation_guard = operation_lock
            .lock()
            .map_err(|_| RuntimeError::StatePoisoned)?;
        if let Some(scope) = scope {
            self.ensure_worker_in_workspace(scope, worker_ref)?;
        }
        self.lock()?.ensure_running()?;
        self.ensure_worker_operation_settled(worker_ref)?;
        let rejection = |result: WorkerExecutionResult| RuntimeError::WorkerExecutionRejected {
            worker_id: worker_ref.worker_id,
            operation: result.operation,
            outcome: result.outcome,
            message: result.message_or_default(),
            result,
        };
        // Validate the captured endpoint before ANY durable mutation. Even if
        // this socket processes terminal closure late, it cannot stop or send
        // to the next execution under the same WorkerRef.
        transport.validate().map_err(rejection)?;
        if matches!(&method, Method::Shutdown { .. }) {
            let operation_id = WorkerLifecycleOperationId::new();
            self.begin_stop_operation(worker_ref, operation_id)?;
            let result = transport.stop(WorkerExecutionStopRequest {
                operation_id,
                worker_ref: worker_ref.clone(),
            });
            self.commit_stopped_worker(worker_ref, operation_id, result)?;
            return Ok(Vec::new());
        }
        transport.dispatch(method).map_err(rejection)
    }

    fn commit_created_worker(
        &self,
        worker_ref: &WorkerRef,
        initial_worker_state: protocol::WorkerStateSnapshot,
        workdir_attachments: Vec<crate::catalog::WorkingDirectoryAttachmentStatus>,
        result: WorkerExecutionResult,
        persistence_phase: &mut Option<StartupFailurePhase>,
    ) -> Result<WorkerDetail, RuntimeError> {
        let mut state = self.lock()?;
        state.refresh_uncertain_worker_write(worker_ref)?;
        let mut candidate = state.worker(worker_ref)?.clone();
        candidate.execution_bound = true;
        candidate.handoff_active(initial_worker_state)?;
        if let Some(snapshot) = result.worker_state.as_ref() {
            let _ = candidate.apply_worker_state(snapshot);
        }

        let claims = candidate
            .request
            .as_ref()
            .map(|request| request.workdir_attachments.as_slice())
            .unwrap_or_default();
        candidate.logical_workdir_attachments =
            logical_workdir_attachments_from_statuses(&workdir_attachments, claims);
        candidate.workdir_attachments = workdir_attachments;
        candidate.workdir_attachments_guard.rotate();
        *persistence_phase = Some(StartupFailurePhase::RuntimeSnapshotSave);
        state.persist_runtime_snapshot()?;
        *persistence_phase = Some(StartupFailurePhase::RuntimeReconciliationRecordSave);
        if let Err(error) = state.persist_worker_record_with_fence(&candidate) {
            #[cfg(feature = "fs-store")]
            if matches!(error, RuntimeError::StoreCommitOutcomeUnknown { .. }) {
                state.reconcile_failed_create_publication(&candidate);
            }
            return Err(error);
        }
        let detail = candidate.detail();
        state.workers.insert(worker_ref.worker_id, candidate);
        *persistence_phase = None;
        state.publish_worker_upsert(worker_ref.worker_id)?;
        Ok(detail)
    }

    /// Create compensation uses a call-local Stop. Its unresolved Create owner
    /// survives failure, but the Stop call and its join position do not.
    fn cleanup_connected_failed_create(
        &self,
        backend: &WorkerExecutionBackendRef,
        worker_ref: &WorkerRef,
        startup: &mut runtime_api::WorkerStartupFailure,
    ) -> CompensationOutcome {
        use protocol::startup_failure::{
            StartupCleanup, StartupCleanupFailure, StartupResourceFacts, StartupResources,
        };
        let operation_id = WorkerLifecycleOperationId::new();
        if let Err(error) = self.begin_stop_operation(worker_ref, operation_id) {
            let outcome = create_persistence_outcome(&error);
            record_create_persistence_failure(
                startup,
                &error,
                StartupFailurePhase::RuntimeReconciliationRecordSave,
                outcome,
            );
            if let Ok(mut state) = self.lock() {
                if let Ok(worker) = state.worker_mut(worker_ref) {
                    worker.require_recovery();
                }
            }
            return CompensationOutcome::Unknown;
        }
        let stop_result = backend.stop_worker_operation(WorkerExecutionStopRequest {
            operation_id,
            worker_ref: worker_ref.clone(),
        });
        for secondary in &stop_result.secondary_failures {
            push_create_secondary(startup, secondary.clone());
        }
        if startup.io_kind.is_none() {
            startup.io_kind = stop_result.startup_io_kind;
        }
        // Preserve the original owner's resource facts, if present. In their
        // absence, connection establishes startup resources but not their release.
        let had_resources = startup.resources.is_some() || stop_result.startup_resources.is_some();
        startup
            .resources
            .get_or_insert(
                stop_result
                    .startup_resources
                    .unwrap_or(StartupResourceFacts {
                        resources: StartupResources::WorkerStartup,
                        cleanup: StartupCleanup::Required,
                        durable_effects_possible: true,
                    }),
            );
        if let Some(outcome) = stop_result.startup_failure_persistence {
            push_create_secondary(
                startup,
                StartupSecondaryFailure::Persistence {
                    phase: StartupFailurePhase::MetadataSave,
                    outcome,
                },
            );
        }
        let terminated = stop_result.operation == WorkerExecutionOperation::Stop
            && stop_result.execution_id
                == stop_result
                    .termination
                    .as_ref()
                    .map(|termination| termination.execution_id)
            && stop_result.termination.as_ref().is_some_and(|termination| {
                termination.confirms_scope_shutdown(worker_ref, operation_id)
            });
        if terminated {
            if let Err(error) =
                self.commit_stopped_worker(worker_ref, operation_id, stop_result.clone())
            {
                if !matches!(&error, RuntimeError::WorkerExecutionRejected { .. }) {
                    let outcome = create_persistence_outcome(&error);
                    record_create_persistence_failure(
                        startup,
                        &error,
                        StartupFailurePhase::RuntimeReconciliationRecordSave,
                        outcome,
                    );
                }
            }
            if !stop_result.is_accepted() {
                let failure = StartupCleanupFailure::Feature;
                push_create_secondary(startup, StartupSecondaryFailure::Cleanup { failure });
                if !had_resources {
                    startup.resources.as_mut().unwrap().cleanup = StartupCleanup::Failed(failure);
                }
                return CompensationOutcome::Residual;
            }
            if !had_resources {
                // Confirms scope shutdown only, not removal of Workdir contents
                // or undoing already accepted initial-input effects.
                startup.resources.as_mut().unwrap().cleanup = StartupCleanup::Confirmed;
            }
            match self.rollback_failed_create_with_phase(worker_ref) {
                Ok(()) => CompensationOutcome::Completed,
                Err((error, phase, outcome)) => {
                    if matches!(
                        phase,
                        StartupFailurePhase::RuntimeSnapshotSave
                            | StartupFailurePhase::RuntimeRemovalPublish
                    ) {
                        push_create_secondary(
                            startup,
                            StartupSecondaryFailure::Persistence {
                                phase: StartupFailurePhase::RuntimeRecordDelete,
                                outcome: StartupPersistenceOutcome::Persisted,
                            },
                        );
                    }
                    if phase == StartupFailurePhase::RuntimeRemovalPublish {
                        push_create_secondary(
                            startup,
                            StartupSecondaryFailure::Persistence {
                                phase: StartupFailurePhase::RuntimeSnapshotSave,
                                outcome: StartupPersistenceOutcome::Persisted,
                            },
                        );
                    }
                    record_create_persistence_failure(startup, &error, phase, outcome);
                    if outcome == StartupPersistenceOutcome::OutcomeUnknown {
                        CompensationOutcome::Unknown
                    } else {
                        CompensationOutcome::Residual
                    }
                }
            }
        } else {
            let failed = !stop_result.is_accepted()
                && stop_result.outcome != crate::execution::WorkerExecutionOutcome::Errored;
            let feature_failed = stop_result.termination.as_ref().is_some_and(|receipt| {
                receipt.worker_ref == *worker_ref
                    && receipt.stop_operation_id == operation_id
                    && !receipt.feature_failures.is_empty()
            });
            if failed || feature_failed {
                let failure = if feature_failed {
                    StartupCleanupFailure::Feature
                } else if stop_result.outcome
                    == crate::execution::WorkerExecutionOutcome::Unsupported
                {
                    StartupCleanupFailure::Unsupported
                } else {
                    StartupCleanupFailure::Ownership
                };
                push_create_secondary(startup, StartupSecondaryFailure::Cleanup { failure });
                if !had_resources {
                    startup.resources.as_mut().unwrap().cleanup = StartupCleanup::Failed(failure);
                }
            }
            let mut phase = StartupFailurePhase::RuntimeSnapshotSave;
            let retained = (|| {
                let mut state = self.lock()?;
                let record = state.worker_mut(worker_ref)?;
                record.finish_failed_stop(operation_id);
                if let Some(snapshot) = &stop_result.worker_state {
                    record.retain_candidate_snapshot(snapshot.clone());
                }
                state.persist_runtime_snapshot()?;
                phase = StartupFailurePhase::RuntimeReconciliationRecordSave;
                state.persist_worker(&worker_ref.worker_id)
            })();
            match retained {
                Ok(()) => push_create_secondary(
                    startup,
                    StartupSecondaryFailure::Persistence {
                        phase: StartupFailurePhase::RuntimeReconciliationRecordSave,
                        outcome: StartupPersistenceOutcome::Persisted,
                    },
                ),
                Err(error) => {
                    let outcome = create_persistence_outcome(&error);
                    record_create_persistence_failure(startup, &error, phase, outcome);
                }
            }
            if failed || feature_failed {
                CompensationOutcome::Residual
            } else {
                CompensationOutcome::Unknown
            }
        }
    }

    // The legacy caller still receives its RuntimeError. Spawn failures instead
    // retain their primary result and attach the completed/uncertain rollback phases.
    fn rollback_failed_create_with_phase(
        &self,
        worker_ref: &WorkerRef,
    ) -> Result<(), (RuntimeError, StartupFailurePhase, StartupPersistenceOutcome)> {
        let mut state = self.lock().map_err(|error| {
            (
                error,
                StartupFailurePhase::RuntimeRecordDelete,
                StartupPersistenceOutcome::NotSaved,
            )
        })?;
        if state.workers.contains_key(&worker_ref.worker_id) {
            state
                .delete_worker_record(&worker_ref.worker_id)
                .map_err(|error| {
                    (
                        error,
                        StartupFailurePhase::RuntimeRecordDelete,
                        StartupPersistenceOutcome::OutcomeUnknown,
                    )
                })?;
            let record = state
                .workers
                .remove(&worker_ref.worker_id)
                .expect("Worker existence checked before failed-create rollback");
            let workspace_id = record.workspace_id.clone();
            if let Some(workspace_id) = workspace_id.as_deref() {
                state.forget_workspace_owner_if_unused(workspace_id);
            }
            #[cfg(feature = "ws-server")]
            state
                .observation_events
                .retain(|event| event.worker_ref != *worker_ref);
            state.persist_runtime_snapshot().map_err(|error| {
                (
                    error,
                    StartupFailurePhase::RuntimeSnapshotSave,
                    StartupPersistenceOutcome::OutcomeUnknown,
                )
            })?;
            state
                .publish_worker_removed(worker_ref.worker_id, workspace_id.as_deref())
                .map_err(|error| {
                    (
                        error,
                        StartupFailurePhase::RuntimeRemovalPublish,
                        StartupPersistenceOutcome::OutcomeUnknown,
                    )
                })?;
        }
        Ok(())
    }

    fn record_execution_result(
        &self,
        worker_ref: &WorkerRef,
        result: WorkerExecutionResult,
    ) -> Result<(), RuntimeError> {
        // Accepted dispatch without a state snapshot is transport evidence only;
        // the Controller protocol stream remains live authority. Test/detached
        // backends may return an exact full snapshot as their acknowledgement.
        if !result.is_accepted() || result.command.is_some() {
            return Ok(());
        }
        let Some(snapshot) = result.worker_state else {
            return Ok(());
        };
        let mut state = self.lock()?;
        state.commit_response_snapshot(worker_ref, &snapshot)?;
        Ok(())
    }

    fn dispatch_lifecycle_to_backend(
        &self,
        worker_ref: &WorkerRef,
        operation: WorkerExecutionOperation,
    ) -> Result<Option<WorkerExecutionResult>, RuntimeError> {
        let backend = {
            let state = self.lock()?;
            state.ensure_worker_ref(worker_ref)?;
            let worker = state.worker(worker_ref)?;
            if !worker.status().is_active() {
                return Ok(None);
            }
            state.execution_backend.clone().ok_or_else(|| {
                RuntimeError::WorkerExecutionUnavailable {
                    worker_id: worker_ref.worker_id,
                    message: "runtime has no execution backend".to_string(),
                }
            })?
        };

        let mut result = match operation {
            WorkerExecutionOperation::Stop => backend.stop_worker(worker_ref),
            WorkerExecutionOperation::Cancel => backend.cancel_worker(worker_ref),
            WorkerExecutionOperation::Spawn
            | WorkerExecutionOperation::Restore
            | WorkerExecutionOperation::Input
            | WorkerExecutionOperation::UploadFile
            | WorkerExecutionOperation::DeleteUploadedFile
            | WorkerExecutionOperation::ProtocolMethod => return Ok(None),
        };
        if operation == WorkerExecutionOperation::Cancel {
            result.require_command_acknowledgement(protocol::WorkerCommandKind::Cancel);
        }
        if result.is_accepted() {
            return Ok(Some(result));
        }
        Err(RuntimeError::WorkerExecutionRejected {
            worker_id: worker_ref.worker_id.clone(),
            operation: result.operation,
            outcome: result.outcome,
            message: result.message_or_default(),
            result,
        })
    }

    /// Stop a Worker through a workspace-scoped Runtime authorization context.
    pub fn stop_worker_scoped(
        &self,
        scope: &RuntimeWorkspaceScope,
        worker_ref: &WorkerRef,
        reason: Option<String>,
    ) -> Result<WorkerLifecycleAck, RuntimeError> {
        self.stop_worker_request_scoped(
            scope,
            worker_ref,
            runtime_api::WorkerLifecycleRequest {
                reason,
                ..Default::default()
            },
        )
    }

    /// Stop a Worker. Repeated stops are idempotent. The per-Worker lifecycle
    /// lock remains held until backend cleanup and the terminal catalog commit
    /// have both completed.
    pub fn stop_worker(
        &self,
        worker_ref: &WorkerRef,
        reason: Option<String>,
    ) -> Result<WorkerLifecycleAck, RuntimeError> {
        self.stop_worker_request(
            worker_ref,
            runtime_api::WorkerLifecycleRequest {
                reason,
                ..Default::default()
            },
        )
    }

    /// Stop with durable caller identity and an observation fence. Exact replay
    /// returns only the historical receipt, even after a subsequent Restore.
    pub fn stop_worker_request_scoped(
        &self,
        scope: &RuntimeWorkspaceScope,
        worker_ref: &WorkerRef,
        request: runtime_api::WorkerLifecycleRequest,
    ) -> Result<WorkerLifecycleAck, RuntimeError> {
        self.stop_worker_with_scope(worker_ref, request, Some(scope))
    }

    pub fn stop_worker_request(
        &self,
        worker_ref: &WorkerRef,
        request: runtime_api::WorkerLifecycleRequest,
    ) -> Result<WorkerLifecycleAck, RuntimeError> {
        self.stop_worker_with_scope(worker_ref, request, None)
    }

    /// Look up an exact stop intent without admitting it, reconciling backend
    /// cleanup, rotating observations, or changing lifecycle state. Canonical
    /// reads may refresh an earlier uncertain write; errors remain unknown.
    pub fn worker_stop_outcome(
        &self,
        worker_ref: &WorkerRef,
        request: runtime_api::WorkerLifecycleRequest,
    ) -> Result<crate::catalog::WorkerStopOutcome, RuntimeError> {
        self.worker_stop_outcome_with_scope(worker_ref, request, None)
    }

    pub fn worker_stop_outcome_scoped(
        &self,
        scope: &RuntimeWorkspaceScope,
        worker_ref: &WorkerRef,
        request: runtime_api::WorkerLifecycleRequest,
    ) -> Result<crate::catalog::WorkerStopOutcome, RuntimeError> {
        self.worker_stop_outcome_with_scope(worker_ref, request, Some(scope))
    }

    fn worker_stop_outcome_with_scope(
        &self,
        worker_ref: &WorkerRef,
        request: runtime_api::WorkerLifecycleRequest,
        scope: Option<&RuntimeWorkspaceScope>,
    ) -> Result<crate::catalog::WorkerStopOutcome, RuntimeError> {
        let operation_lock = self.worker_operation_lock(worker_ref.worker_id)?;
        let _operation_guard = operation_lock
            .lock()
            .map_err(|_| RuntimeError::StatePoisoned)?;
        if let Some(scope) = scope {
            let mut state = self.lock()?;
            if !state
                .worker(worker_ref)?
                .belongs_to_workspace(&scope.workspace_id)
            {
                return Err(RuntimeError::WorkerNotFound {
                    worker_id: worker_ref.worker_id,
                });
            }
            state.ensure_workspace_owner(scope, false)?;
        }
        let intent = validate_stop_intent(&request)?.ok_or_else(|| {
            RuntimeError::InvalidRequest("stop outcome requires stop_intent".into())
        })?;
        let mut state = self.lock()?;
        state.refresh_uncertain_worker_write(worker_ref)?;
        let worker = state.worker(worker_ref)?;
        let Some(owner) = worker.restore_guard.stop_results.get(&intent.request_id) else {
            return Ok(crate::catalog::WorkerStopOutcome::NotFound);
        };
        owner.ensure_request(worker_ref, &request)?;
        if let Some(cause) = owner.failure {
            return Ok(crate::catalog::WorkerStopOutcome::Failed { cause });
        }
        if let Some(ack) = &owner.receipt {
            return Ok(crate::catalog::WorkerStopOutcome::Stopped {
                ack: ack.historical_stop_receipt(),
            });
        }
        if worker
            .stop_operation()
            .is_some_and(|stop| stop.request.as_ref() == Some(&request))
        {
            Ok(crate::catalog::WorkerStopOutcome::Pending)
        } else {
            Ok(crate::catalog::WorkerStopOutcome::Interrupted)
        }
    }

    /// Admit the exact stop under the Worker lifecycle lock without invoking
    /// backend cleanup. Callers must release their own lifecycle gates before
    /// dispatching the same request through stop_worker_request.
    pub fn coordinate_worker_stop(
        &self,
        worker_ref: &WorkerRef,
        request: runtime_api::WorkerLifecycleRequest,
    ) -> Result<crate::catalog::WorkerStopOutcome, RuntimeError> {
        self.coordinate_worker_stop_with_scope(worker_ref, request, None)
    }

    pub fn coordinate_worker_stop_scoped(
        &self,
        scope: &RuntimeWorkspaceScope,
        worker_ref: &WorkerRef,
        request: runtime_api::WorkerLifecycleRequest,
    ) -> Result<crate::catalog::WorkerStopOutcome, RuntimeError> {
        self.coordinate_worker_stop_with_scope(worker_ref, request, Some(scope))
    }

    fn coordinate_worker_stop_with_scope(
        &self,
        worker_ref: &WorkerRef,
        request: runtime_api::WorkerLifecycleRequest,
        scope: Option<&RuntimeWorkspaceScope>,
    ) -> Result<crate::catalog::WorkerStopOutcome, RuntimeError> {
        if validate_stop_intent(&request)?.is_none() {
            return Err(RuntimeError::InvalidRequest(
                "stop admission requires stop_intent".into(),
            ));
        }
        if let Some(scope) = scope {
            let mut state = self.lock()?;
            if !state
                .worker(worker_ref)?
                .belongs_to_workspace(&scope.workspace_id)
            {
                return Err(RuntimeError::WorkerNotFound {
                    worker_id: worker_ref.worker_id,
                });
            }
            state.ensure_workspace_owner(scope, false)?;
        }
        let operation_lock = self.worker_operation_lock(worker_ref.worker_id)?;
        // A caller may hold a Backend gate needed by an in-flight cleanup's
        // callbacks. Never wait for that cleanup while retaining the gate.
        let _operation_guard = operation_lock.try_lock().map_err(|error| match error {
            std::sync::TryLockError::WouldBlock => RuntimeError::StopAdmissionBusy {
                worker_id: worker_ref.worker_id,
            },
            std::sync::TryLockError::Poisoned(_) => RuntimeError::StatePoisoned,
        })?;
        match self.admit_worker_stop_under_lock(worker_ref, request, scope)? {
            StopAdmission::Pending(_) => Ok(crate::catalog::WorkerStopOutcome::Pending),
            StopAdmission::Stopped(ack) => Ok(crate::catalog::WorkerStopOutcome::Stopped {
                ack: ack.historical_stop_receipt(),
            }),
        }
    }

    fn stop_worker_with_scope(
        &self,
        worker_ref: &WorkerRef,
        request: runtime_api::WorkerLifecycleRequest,
        scope: Option<&RuntimeWorkspaceScope>,
    ) -> Result<WorkerLifecycleAck, RuntimeError> {
        let operation_lock = self.worker_operation_lock(worker_ref.worker_id)?;
        let _operation_guard = operation_lock
            .lock()
            .map_err(|_| RuntimeError::StatePoisoned)?;
        let operation_id = match self.admit_worker_stop_under_lock(worker_ref, request, scope)? {
            StopAdmission::Stopped(ack) => return Ok(ack),
            StopAdmission::Pending(operation_id) => operation_id,
        };
        let backend = self.lock()?.execution_backend.clone().ok_or_else(|| {
            RuntimeError::WorkerExecutionUnavailable {
                worker_id: worker_ref.worker_id,
                message: "runtime has no execution backend".into(),
            }
        })?;
        let result = backend.stop_worker_operation(WorkerExecutionStopRequest {
            operation_id,
            worker_ref: worker_ref.clone(),
        });
        #[cfg(feature = "test-support")]
        if !result.is_accepted()
            || !result.termination.as_ref().is_some_and(|t| {
                result.execution_id == Some(t.execution_id)
                    && t.confirms_scope_shutdown(worker_ref, operation_id)
            })
        {
            let proof = result.termination.as_ref().map(|t| {
                (
                    &t.worker_ref,
                    t.stop_operation_id,
                    t.execution_id,
                    t.shutdown_command_id,
                    t.feature_failures.len(),
                )
            });
            eprintln!(
                "stop-before-projection worker={worker_ref:?} operation={operation_id} outcome={:?} execution={:?} proof={proof:?}",
                result.outcome, result.execution_id,
            );
        }
        self.commit_stopped_worker(worker_ref, operation_id, result)
    }

    fn admit_worker_stop_under_lock(
        &self,
        worker_ref: &WorkerRef,
        request: runtime_api::WorkerLifecycleRequest,
        scope: Option<&RuntimeWorkspaceScope>,
    ) -> Result<StopAdmission, RuntimeError> {
        if let Some(scope) = scope {
            let mut state = self.lock()?;
            if !state
                .worker(worker_ref)?
                .belongs_to_workspace(&scope.workspace_id)
            {
                return Err(RuntimeError::WorkerNotFound {
                    worker_id: worker_ref.worker_id,
                });
            }
            // Replays and rejected fences do not bind ownership or write snapshots.
            state.ensure_workspace_owner(scope, false)?;
        }

        self.lock()?.refresh_uncertain_worker_write(worker_ref)?;
        let intent = validate_stop_intent(&request)?;
        if let Some(intent) = intent {
            let state = self.lock()?;
            let worker = state.worker(worker_ref)?;
            if let Some(owner) = worker.restore_guard.stop_results.get(&intent.request_id) {
                owner.ensure_request(worker_ref, &request)?;
                if let Some(cause) = owner.failure {
                    return Err(RuntimeError::StopRequestFailed {
                        worker_id: worker_ref.worker_id,
                        cause,
                    });
                }
                if let Some(ack) = &owner.receipt {
                    return Ok(StopAdmission::Stopped(ack.historical_stop_receipt()));
                }
                if !worker
                    .stop_operation()
                    .is_some_and(|stop| stop.request.as_ref() == Some(&request))
                {
                    return Err(RuntimeError::StopRequestInterrupted {
                        worker_id: worker_ref.worker_id,
                    });
                }
            } else {
                if intent.expected_observation_token != worker.restore_guard.observation_token {
                    return Err(RuntimeError::StopObservationConflict {
                        worker_id: worker_ref.worker_id,
                    });
                }
                if worker
                    .stop_operation()
                    .is_some_and(|stop| stop.request.is_some())
                {
                    return Err(RuntimeError::StopRequestConflict {
                        worker_id: worker_ref.worker_id,
                    });
                }
            }
        }
        if let Some(scope) = scope {
            self.ensure_worker_in_workspace(scope, worker_ref)?;
        }
        self.lock()?.ensure_subject_not_reserved(worker_ref, true)?;
        let (backend, pending_stop, settled) = {
            let state = self.lock()?;
            state.ensure_running()?;
            let worker = state.worker(worker_ref)?;
            (
                state.execution_backend.clone(),
                worker.pending_stop(),
                worker.is_settled_inactive(),
            )
        };
        if settled {
            let saved = self
                .lock()?
                .worker(worker_ref)?
                .restore_guard
                .execution_termination
                .clone();
            if let Some(backend) = &backend {
                backend
                    .cleanup_stopped_worker(worker_ref, saved.as_ref())
                    .map_err(|message| {
                        let mut result = WorkerExecutionResult::errored(
                            WorkerExecutionOperation::Stop,
                            message.clone(),
                        );
                        result.execution_id = saved.as_ref().map(|end| end.execution_id);
                        result.termination = saved.clone();
                        RuntimeError::WorkerExecutionRejected {
                            worker_id: worker_ref.worker_id,
                            operation: result.operation,
                            outcome: result.outcome,
                            message,
                            result,
                        }
                    })?;
            }
            let mut state = self.lock()?;
            let mut worker = state.worker(worker_ref)?.clone();
            worker.restore_guard.automatic_restore_suppressed = true;
            worker.restore_guard.rotate();
            worker
                .restore_guard
                .finish(RuntimeWorkerRestoreResult::superseded_by_stop(None));
            let ack = WorkerLifecycleAck {
                command: None,
                replayed: false,
                worker_ref: worker_ref.clone(),
                status: worker.status(),
                lifecycle: worker.lifecycle(),
                worker_state: worker.worker_state().clone(),
            };
            if let Some(intent) = intent {
                worker.restore_guard.stop_results.insert(
                    intent.request_id.clone(),
                    StopRequestResult {
                        request: request.clone(),
                        receipt: Some(ack.clone()),
                        failure: None,
                    },
                );
            }
            state.persist_worker_record_with_fence(&worker)?;
            state.workers.insert(worker_ref.worker_id, worker);
            state.publish_worker_upsert(worker_ref.worker_id)?;
            return Ok(StopAdmission::Stopped(ack));
        }
        let _backend = backend.ok_or_else(|| RuntimeError::WorkerExecutionUnavailable {
            worker_id: worker_ref.worker_id,
            message: "runtime has no execution backend".to_string(),
        })?;
        let operation_id = match pending_stop {
            Some(pending) => {
                if let Some(intent) = intent {
                    let mut state = self.lock()?;
                    let mut candidate = state.worker(worker_ref)?.clone();
                    if !candidate
                        .restore_guard
                        .stop_results
                        .contains_key(&intent.request_id)
                    {
                        candidate.restore_guard.stop_results.insert(
                            intent.request_id.clone(),
                            StopRequestResult {
                                request: request.clone(),
                                receipt: None,
                                failure: None,
                            },
                        );
                        candidate.stop_operation_mut().expect("memory Stop").request =
                            Some(request.clone());
                        state.preflight_stop_owner_growth(&candidate)?;
                        state.persist_worker_record_with_fence(&candidate)?;
                        state.workers.insert(worker_ref.worker_id, candidate);
                    }
                }
                pending.operation_id
            }
            None => {
                let operation_id = WorkerLifecycleOperationId::new();
                self.begin_stop_operation_request(
                    worker_ref,
                    operation_id,
                    intent.map(|_| request.clone()),
                )?;
                operation_id
            }
        };
        Ok(StopAdmission::Pending(operation_id))
    }

    /// Cancel a Worker through a workspace-scoped Runtime authorization context.
    pub fn cancel_worker_scoped(
        &self,
        scope: &RuntimeWorkspaceScope,
        worker_ref: &WorkerRef,
        reason: Option<String>,
    ) -> Result<WorkerLifecycleAck, RuntimeError> {
        self.cancel_worker_with_scope(worker_ref, reason, Some(scope))
    }

    /// Cancel the current run while keeping the Worker session available.
    pub fn cancel_worker(
        &self,
        worker_ref: &WorkerRef,
        reason: Option<String>,
    ) -> Result<WorkerLifecycleAck, RuntimeError> {
        self.cancel_worker_with_scope(worker_ref, reason, None)
    }

    fn cancel_worker_with_scope(
        &self,
        worker_ref: &WorkerRef,
        reason: Option<String>,
        scope: Option<&RuntimeWorkspaceScope>,
    ) -> Result<WorkerLifecycleAck, RuntimeError> {
        let operation_lock = self.worker_operation_lock(worker_ref.worker_id)?;
        let _operation_guard = operation_lock
            .lock()
            .map_err(|_| RuntimeError::StatePoisoned)?;
        if let Some(scope) = scope {
            self.ensure_worker_in_workspace(scope, worker_ref)?;
        }
        self.cancel_worker_locked(worker_ref, reason)
    }

    // Both entry paths hold the lifecycle lock and have checked current scope.
    fn cancel_worker_locked(
        &self,
        worker_ref: &WorkerRef,
        reason: Option<String>,
    ) -> Result<WorkerLifecycleAck, RuntimeError> {
        {
            let state = self.lock()?;
            state.ensure_running()?;
            let worker = state.worker(worker_ref)?;
            if let Some(operation) = worker.pending_lifecycle_operation_name() {
                return Err(RuntimeError::InvalidRequest(format!(
                    "worker {} has pending {operation} reconciliation",
                    worker_ref.worker_id
                )));
            }
            if worker.status() == WorkerStatus::Stopped {
                return Ok(WorkerLifecycleAck {
                    command: None,
                    replayed: false,
                    worker_ref: worker_ref.clone(),
                    status: WorkerStatus::Stopped,
                    lifecycle: worker.lifecycle(),
                    worker_state: None,
                });
            }
        }
        let result =
            self.dispatch_lifecycle_to_backend(worker_ref, WorkerExecutionOperation::Cancel)?;
        let _ = reason;
        let state = self.lock()?;
        let worker = state.worker(worker_ref)?;
        Ok(WorkerLifecycleAck {
            command: result.and_then(|result| result.command),
            replayed: false,
            worker_ref: worker_ref.clone(),
            status: worker.status(),
            lifecycle: worker.lifecycle(),
            worker_state: worker.worker_state().clone(),
        })
    }

    /// Delete a non-running Worker through a workspace-scoped Runtime authorization context.
    pub fn delete_worker_scoped(
        &self,
        scope: &RuntimeWorkspaceScope,
        worker_ref: &WorkerRef,
    ) -> Result<WorkerDeleteResult, RuntimeError> {
        self.delete_worker_with_scope(
            worker_ref,
            Some(scope),
            session_store::retention::SessionDeletionIntent::Ordinary,
        )
    }

    /// Delete a non-running Worker from Runtime state and persisted Worker storage.
    pub fn delete_worker(
        &self,
        worker_ref: &WorkerRef,
    ) -> Result<WorkerDeleteResult, RuntimeError> {
        self.delete_worker_with_scope(
            worker_ref,
            None,
            session_store::retention::SessionDeletionIntent::Ordinary,
        )
    }

    /// A trusted Host must choose explicit erase intent separately from policy
    /// Purge. This also permits finishing aggregate removal after source erasure.
    #[cfg(feature = "fs-store")]
    pub fn delete_worker_with_intent_scoped(
        &self,
        scope: &RuntimeWorkspaceScope,
        worker_ref: &WorkerRef,
        intent: session_store::retention::SessionDeletionIntent,
    ) -> Result<WorkerDeleteResult, RuntimeError> {
        self.delete_worker_with_scope(worker_ref, Some(scope), intent)
    }

    fn delete_worker_with_scope(
        &self,
        worker_ref: &WorkerRef,
        scope: Option<&RuntimeWorkspaceScope>,
        intent: session_store::retention::SessionDeletionIntent,
    ) -> Result<WorkerDeleteResult, RuntimeError> {
        let operation_lock = self.worker_operation_lock(worker_ref.worker_id)?;
        let _operation_guard = operation_lock
            .lock()
            .map_err(|_| RuntimeError::StatePoisoned)?;
        if let Some(scope) = scope {
            self.ensure_worker_in_workspace(scope, worker_ref)?;
        }
        let mut state = self.lock()?;
        state.ensure_running()?;
        state.ensure_worker_ref(worker_ref)?;
        state.ensure_subject_not_reserved(worker_ref, true)?;
        state.refresh_uncertain_worker_write(worker_ref)?;
        let worker = state.worker(worker_ref)?;
        if let Some(operation) = worker.pending_lifecycle_operation_name() {
            return Err(RuntimeError::InvalidRequest(format!(
                "worker {} has pending {operation} reconciliation and cannot be deleted",
                worker_ref.worker_id
            )));
        }
        if !worker.is_settled_inactive() {
            return Err(RuntimeError::InvalidRequest(format!(
                "worker {} is active or requires reconciliation and must be stopped before deletion",
                worker_ref.worker_id
            )));
        }
        if worker.workdir_attachments_guard.has_pending_route() {
            return Err(RuntimeError::RecordingExecutionUnconfirmed {
                message: "Worker deletion is blocked by an unresolved Workdir route reservation"
                    .into(),
            });
        }
        // The canonical lifecycle already owns termination and cleanup. Keep the
        // lifecycle lease through deletion; current resource conflicts are not
        // historical Stop evidence and never cause a replacement to be stopped.
        let backend = state.execution_backend.clone();
        drop(state);
        if let Some(backend) = backend {
            backend
                .preflight_worker_removal(worker_ref)
                .map_err(RuntimeError::InvalidRequest)?;
        }
        let mut state = self.lock()?;
        state.ensure_running()?;
        let worker = state.worker(worker_ref)?;
        if !worker.is_settled_inactive() {
            return Err(RuntimeError::InvalidRequest(
                "Worker lifecycle changed before deletion".into(),
            ));
        }
        #[cfg(feature = "fs-store")]
        let deletion = match state.fs_store() {
            Some(store) => store.delete_worker_record_with_intent(&worker_ref.worker_id, intent),
            None => Ok(()),
        };
        #[cfg(not(feature = "fs-store"))]
        let deletion = {
            let _ = intent;
            state.delete_worker_record(&worker_ref.worker_id)
        };
        if deletion.is_err() {
            state.record_worker_delete_persistence_failure(worker_ref);
            let _diagnostic_persistence = state.persist_runtime_snapshot();
            return Err(RuntimeError::WorkerDeletePersistenceFailed {
                worker_id: worker_ref.worker_id,
                message: WORKER_DELETE_FAILURE_DIAGNOSTIC_MESSAGE.to_string(),
            });
        }
        let removed = state.workers.remove(&worker_ref.worker_id).ok_or_else(|| {
            RuntimeError::WorkerNotFound {
                worker_id: worker_ref.worker_id,
            }
        })?;
        let removed_workspace_id = removed.workspace_id.clone();
        if let Some(workspace_id) = removed_workspace_id.as_deref() {
            state.forget_workspace_owner_if_unused(workspace_id);
        }
        #[cfg(feature = "ws-server")]
        state
            .observation_events
            .retain(|event| event.worker_ref != *worker_ref);
        state.persist_runtime_snapshot()?;
        state.publish_worker_removed(worker_ref.worker_id, removed_workspace_id.as_deref())?;
        Ok(WorkerDeleteResult {
            worker_id: removed.worker_id,
            deleted: true,
        })
    }

    /// Cursor pointing after the current worker-scoped protocol observation event.
    #[cfg(feature = "ws-server")]
    pub fn worker_observation_cursor_now(
        &self,
        worker_ref: &WorkerRef,
    ) -> Result<WorkerObservationCursor, RuntimeError> {
        let state = self.lock()?;
        state.ensure_worker_ref(worker_ref)?;
        let sequence = state
            .observation_events
            .iter()
            .rev()
            .find(|event| &event.worker_ref == worker_ref)
            .map(|event| event.sequence)
            .unwrap_or(0);
        Ok(WorkerObservationCursor::new(sequence))
    }

    /// Build the current Worker Snapshot event used as the first observation frame.
    #[cfg(feature = "ws-server")]
    pub fn worker_observation_snapshot(
        &self,
        worker_ref: &WorkerRef,
    ) -> Result<protocol::Event, RuntimeError> {
        let operation_lock = self.worker_operation_lock(worker_ref.worker_id)?;
        let _operation_guard = operation_lock
            .lock()
            .map_err(|_| RuntimeError::StatePoisoned)?;
        let (backend, owner) = {
            let state = self.lock()?;
            let worker = state.worker(worker_ref)?;
            let owner = worker
                .active_execution()
                .filter(|active| active.observation_valid)
                .and_then(|active| active.owner)
                .ok_or_else(|| RuntimeError::WorkerExecutionUnavailable {
                    worker_id: worker_ref.worker_id,
                    message: "current observation has no usable Active execution stream".into(),
                })?;
            (state.execution_backend.clone(), owner)
        };
        if let Some(backend) = backend {
            if let Some(mut snapshot) = backend.worker_snapshot(worker_ref) {
                let mut state = self.lock()?;
                let incoming = match &mut snapshot {
                    protocol::Event::WorkerState { snapshot }
                    | protocol::Event::Snapshot {
                        state: snapshot, ..
                    } => snapshot,
                    _ => {
                        return Err(RuntimeError::InvalidRequest(
                            "backend returned no state snapshot".into(),
                        ));
                    }
                };
                if !state.worker(worker_ref)?.accepts_observation_owner(owner) {
                    return Err(RuntimeError::WorkerExecutionUnavailable {
                        worker_id: worker_ref.worker_id,
                        message: "snapshot execution changed".into(),
                    });
                }
                state.commit_response_snapshot(worker_ref, incoming)?;
                if let Some(current) = state.worker(worker_ref)?.worker_state() {
                    *incoming = current;
                }
                return Ok(snapshot);
            }
        }
        Err(RuntimeError::WorkerExecutionUnavailable {
            worker_id: worker_ref.worker_id,
            message: "authoritative Worker snapshot is unavailable".to_string(),
        })
    }

    /// Replay retained worker-scoped protocol observation events after a cursor.
    #[cfg(feature = "ws-server")]
    pub fn read_worker_observation_events(
        &self,
        worker_ref: &WorkerRef,
        cursor: WorkerObservationCursor,
    ) -> Result<Vec<WorkerObservationEvent>, RuntimeError> {
        let state = self.lock()?;
        state.ensure_worker_ref(worker_ref)?;
        state.validate_worker_observation_cursor(worker_ref, cursor)?;
        Ok(state
            .observation_events
            .iter()
            .filter(|event| &event.worker_ref == worker_ref && event.sequence > cursor.sequence)
            .cloned()
            .collect())
    }

    /// Subscribe to live protocol observation events.
    #[cfg(feature = "ws-server")]
    pub fn subscribe_worker_observation(
        &self,
    ) -> Result<broadcast::Receiver<WorkerObservationEvent>, RuntimeError> {
        Ok(self.lock()?.observation_tx.subscribe())
    }

    /// Test injection bypasses execution capability checks; never used by production.
    #[cfg(all(feature = "ws-server", any(test, feature = "test-support")))]
    pub fn observe_worker_event(
        &self,
        worker_ref: &WorkerRef,
        payload: protocol::Event,
    ) -> Result<WorkerObservationEvent, RuntimeError> {
        let mut state = self.lock()?;
        state.ensure_worker_ref(worker_ref)?;
        let worker_state_changed =
            state.project_protocol_event_to_worker_state(worker_ref, &payload);
        let activity_changed = state.project_internal_worker_activity(worker_ref, &payload);
        if worker_state_changed {
            state.persist_runtime_snapshot()?;
            state.persist_worker(&worker_ref.worker_id)?;
        }
        if worker_state_changed || activity_changed {
            state.publish_worker_upsert(worker_ref.worker_id)?;
        }
        let event = state.push_worker_observation_event(worker_ref.clone(), payload);
        Ok(event)
    }

    /// Snapshot current diagnostics.
    pub fn diagnostics(&self) -> Result<Vec<RuntimeDiagnostic>, RuntimeError> {
        Ok(self.lock()?.diagnostics.clone())
    }

    #[cfg(feature = "ws-server")]
    fn record_input_observation(
        &self,
        worker_ref: &WorkerRef,
        input: WorkerInput,
    ) -> Result<(), RuntimeError> {
        let mut state = self.lock()?;
        state.ensure_worker_ref(worker_ref)?;
        if let Some(payload) = input_protocol_event(&input) {
            state.push_worker_observation_event(worker_ref.clone(), payload);
        }
        Ok(())
    }

    #[cfg(not(feature = "ws-server"))]
    fn record_input_observation(
        &self,
        _worker_ref: &WorkerRef,
        _input: WorkerInput,
    ) -> Result<(), RuntimeError> {
        Ok(())
    }

    fn install_execution_backend(
        &self,
        backend: Arc<dyn WorkerExecutionBackend>,
    ) -> Result<(), RuntimeError> {
        let backend = WorkerExecutionBackendRef::new(backend)?;
        let mut state = self.lock()?;
        state.execution_backend = Some(backend);
        Ok(())
    }

    #[cfg(feature = "ws-server")]
    fn execution_context(
        &self,
        worker_ref: WorkerRef,
        owner: WorkerLifecycleOperationId,
    ) -> crate::execution::WorkerExecutionContext {
        self.owned_execution_context(worker_ref, owner, false)
    }

    #[cfg(feature = "ws-server")]
    fn owned_execution_context(
        &self,
        worker_ref: WorkerRef,
        owner: WorkerLifecycleOperationId,
        candidate: bool,
    ) -> crate::execution::WorkerExecutionContext {
        let runtime = Arc::downgrade(&self.inner);
        let publisher = Arc::new(move |worker_ref: WorkerRef, payload| {
            let runtime = runtime.upgrade().ok_or(RuntimeError::RuntimeStopped)?;
            let mut state = runtime.lock().map_err(|_| RuntimeError::StatePoisoned)?;
            state.publish_owned_observation(&worker_ref, owner, payload)
        });
        let runtime = Arc::downgrade(&self.inner);
        let invalidated_worker = worker_ref.clone();
        let invalidator = Arc::new(move |message: &str| {
            let runtime = runtime.upgrade().ok_or(RuntimeError::RuntimeStopped)?;
            let mut state = runtime.lock().map_err(|_| RuntimeError::StatePoisoned)?;
            state.invalidate_owned_observation(&invalidated_worker, owner, message)
        });
        let context = if candidate {
            crate::execution::WorkerExecutionContext::candidate(worker_ref, publisher)
        } else {
            crate::execution::WorkerExecutionContext::new(worker_ref, publisher)
        };
        let lifetime: Arc<dyn Send + Sync> = self.inner.clone();
        context
            .with_observation_invalidator(invalidator)
            .with_runtime_owner(owner, Arc::downgrade(&lifetime))
    }

    #[cfg(not(feature = "ws-server"))]
    fn execution_context(
        &self,
        worker_ref: WorkerRef,
        owner: WorkerLifecycleOperationId,
    ) -> crate::execution::WorkerExecutionContext {
        let lifetime: Arc<dyn Send + Sync> = self.inner.clone();
        crate::execution::WorkerExecutionContext::new(worker_ref)
            .with_runtime_owner(owner, Arc::downgrade(&lifetime))
    }

    fn restore_progress_notifier(
        &self,
        worker_ref: WorkerRef,
    ) -> Arc<dyn Fn(WorkerLifecycleOperationId) + Send + Sync> {
        let continuations = Arc::downgrade(&self.restore_continuations);
        Arc::new(move |operation| {
            if let Some(continuations) = continuations.upgrade() {
                continuations.signal(&worker_ref, operation);
            }
        })
    }

    #[cfg(feature = "ws-server")]
    fn restore_candidate_execution_context(
        &self,
        worker_ref: WorkerRef,
        owner: WorkerLifecycleOperationId,
    ) -> crate::execution::WorkerExecutionContext {
        let progress = self.restore_progress_notifier(worker_ref.clone());
        let repair = self.restore_repair_authorizer(worker_ref.clone());
        self.owned_execution_context(worker_ref, owner, true)
            .with_restore_progress(progress)
            .with_restore_repair_authorizer(repair)
    }

    #[cfg(not(feature = "ws-server"))]
    fn restore_candidate_execution_context(
        &self,
        worker_ref: WorkerRef,
        _owner: WorkerLifecycleOperationId,
    ) -> crate::execution::WorkerExecutionContext {
        let progress = self.restore_progress_notifier(worker_ref.clone());
        let repair = self.restore_repair_authorizer(worker_ref.clone());
        crate::execution::WorkerExecutionContext::candidate(worker_ref)
            .with_restore_progress(progress)
            .with_restore_repair_authorizer(repair)
    }

    #[cfg(feature = "fs-store")]
    fn restore_persisted_worker_executions(&self) -> Result<(), RuntimeError> {
        let candidates = {
            let state = self.lock()?;
            if state.execution_backend.is_none() {
                return Ok(());
            }
            state
                .workers
                .values()
                .filter(|worker| {
                    state
                        .ensure_subject_not_reserved(&worker.worker_ref, false)
                        .is_ok()
                        && !worker.restore_guard.automatic_restore_suppressed
                        && worker.restore_guard.active_request_id.is_none()
                        && worker.pending_restore().is_none()
                        && worker.pending_stop().is_none()
                        && worker.execution_bound
                        && worker.status().is_active()
                        && worker.awaiting_restore()
                })
                .map(|worker| worker.worker_ref.clone())
                .collect::<Vec<_>>()
        };

        let pending_restores =
            {
                let state = self.lock()?;
                state
                    .workers
                    .values()
                    .filter(|worker| {
                        !worker.restore_guard.automatic_restore_suppressed
                            && worker.pending_stop().is_none()
                            && state
                                .ensure_subject_not_reserved(&worker.worker_ref, false)
                                .is_ok()
                    })
                    .filter_map(|worker| {
                        worker
                            .pending_restore()
                            .map(|pending| (worker.worker_ref.clone(), pending.mode))
                            .or_else(|| {
                                worker.restore_guard.active_request_id.as_ref().map(|_| {
                                    (worker.worker_ref.clone(), WorkerRestoreMode::Explicit)
                                })
                            })
                    })
                    .collect::<Vec<_>>()
            };
        for (worker_ref, mode) in pending_restores {
            let operation_lock = self.worker_operation_lock(worker_ref.worker_id)?;
            let _operation_guard = operation_lock
                .lock()
                .map_err(|_| RuntimeError::StatePoisoned)?;
            let recovery = {
                let mut state = self.lock()?;
                state.refresh_uncertain_worker_write(&worker_ref)?;
                let pending = state.worker(&worker_ref)?.pending_restore();
                let retained = pending.is_some_and(|pending| {
                    state.execution_backend.as_ref().is_some_and(|backend| {
                        matches!(
                            backend.restore_recovery_disposition(pending.operation_id, &worker_ref),
                            Some(
                                crate::execution::RestoreRecoveryDisposition::Continue
                                    | crate::execution::RestoreRecoveryDisposition::InFlight
                                    | crate::execution::RestoreRecoveryDisposition::Discard
                            )
                        )
                    })
                });
                if pending.is_some_and(|pending| pending.commit == RestoreCommitFact::NotCommitted)
                    && !retained
                {
                    RestoreRecoveryAction::ReclaimUncommitted
                } else {
                    RestoreRecoveryAction::Continue
                }
            };
            let result =
                self.restore_admitted_with_recovery_under_lock(&worker_ref, mode, recovery);
            self.ensure_restore_continuation(&worker_ref)?;
            self.record_startup_restore_result(&worker_ref, &result?)?;
        }

        for worker_ref in candidates {
            let operation_lock = self.worker_operation_lock(worker_ref.worker_id)?;
            let _operation_guard = operation_lock
                .lock()
                .map_err(|_| RuntimeError::StatePoisoned)?;
            if self.reconnect_persisted_worker_under_lock(&worker_ref)? {
                continue;
            }
            let result =
                self.restore_admitted_worker_under_lock(&worker_ref, WorkerRestoreMode::Automatic);
            self.ensure_restore_continuation(&worker_ref)?;
            self.record_startup_restore_result(&worker_ref, &result?)?;
        }
        Ok(())
    }

    #[cfg(feature = "fs-store")]
    fn reconnect_persisted_worker_under_lock(
        &self,
        worker_ref: &WorkerRef,
    ) -> Result<bool, RuntimeError> {
        let lifetime: Arc<dyn Send + Sync> = self.inner.clone();
        let (backend, request) = {
            let state = self.lock()?;
            let worker = state.worker(worker_ref)?;
            let Some(request) = worker.request.clone() else {
                return Ok(false);
            };
            let workspace_scope = request.workspace_api.as_ref().and_then(|api| {
                state
                    .workspace_owners
                    .get(&api.workspace_id)
                    .map(|server| RuntimeWorkspaceScope::new(&api.workspace_id, server))
            });
            (
                state
                    .execution_backend
                    .clone()
                    .expect("startup requires backend"),
                crate::execution::WorkerExecutionReconnectRequest {
                    runtime_lifetime: Arc::downgrade(&lifetime),
                    worker_ref: worker_ref.clone(),
                    request,
                    workspace_scope,
                    workdir_attachments: worker.workdir_attachments.clone(),
                    logical_workdir_attachments: worker.logical_workdir_attachments.clone(),
                },
            )
        };
        backend
            .reconnect_worker(&request, &mut |owner, snapshot| {
                let mut state = self.lock().map_err(|e| e.to_string())?;
                state
                    .ensure_subject_not_reserved(worker_ref, false)
                    .map_err(|e| e.to_string())?;
                let worker = state.worker_mut(worker_ref).map_err(|e| e.to_string())?;
                if !worker.awaiting_restore()
                    || worker.pending_lifecycle_operation_name().is_some()
                    || worker.request.as_ref() != Some(&request.request)
                    || worker.restore_guard.active_request_id.is_some()
                    || worker.restore_guard.automatic_restore_suppressed
                {
                    return Err(
                        "retained execution reconnect conflicts with Runtime lifecycle".into(),
                    );
                }
                // This owner comes from the actual locked Controller's binding, not
                // a catalog snapshot or a newly manufactured Restore operation.
                let mut active = ActiveWorkerExecution::new(snapshot);
                active.owner = Some(owner);
                active.observation_valid = false;
                worker.execution = WorkerExecutionState::Active(active);
                Ok(self.execution_context(worker_ref.clone(), owner))
            })
            .map_err(|message| RuntimeError::WorkerExecutionUnavailable {
                worker_id: worker_ref.worker_id,
                message,
            })
    }

    #[cfg(feature = "fs-store")]
    fn record_startup_restore_result(
        &self,
        worker_ref: &WorkerRef,
        result: &RuntimeWorkerRestoreResult,
    ) -> Result<(), RuntimeError> {
        match result.state {
            WorkerRestoreState::Accepted => return Ok(()),
            WorkerRestoreState::Rejected
            | WorkerRestoreState::RolledBack
            | WorkerRestoreState::Superseded
            | WorkerRestoreState::ReconciliationRequired => {}
        }
        let mut state = self.lock()?;
        let diagnostic_id = state.next_diagnostic_id;
        state.next_diagnostic_id = state.next_diagnostic_id.saturating_add(1);
        let message = sanitize_worker_restore_failure_message(
            result
                .message
                .as_deref()
                .unwrap_or("Worker restore did not commit"),
        );
        tracing::warn!(worker_id = %worker_ref.worker_id, restore_state = ?result.state, reason = ?result.reason_code, %message, "Worker startup restore did not commit");
        state.diagnostics.push(RuntimeDiagnostic {
            id: diagnostic_id,
            severity: DiagnosticSeverity::Warning,
            code: "worker_execution_restore_failed".to_string(),
            message,
            worker_ref: Some(worker_ref.clone()),
        });
        state.persist_runtime_snapshot()
    }

    fn begin_stop_operation(
        &self,
        worker_ref: &WorkerRef,
        operation_id: WorkerLifecycleOperationId,
    ) -> Result<(), RuntimeError> {
        self.begin_stop_operation_request(worker_ref, operation_id, None)
    }

    fn begin_stop_operation_request(
        &self,
        worker_ref: &WorkerRef,
        operation_id: WorkerLifecycleOperationId,
        request: Option<runtime_api::WorkerLifecycleRequest>,
    ) -> Result<(), RuntimeError> {
        let mut state = self.lock()?;
        let mut candidate = state.worker(worker_ref)?.clone();
        if candidate.pending_stop().is_some() {
            return Err(RuntimeError::InvalidRequest(format!(
                "worker {} already has pending stop reconciliation",
                worker_ref.worker_id
            )));
        }
        if !candidate.status().is_active()
            && !candidate.awaiting_restore()
            && candidate.pending_restore().is_none()
        {
            return Err(RuntimeError::InvalidRequest(format!(
                "worker {} cannot begin a stop operation from its current state",
                worker_ref.worker_id
            )));
        }
        candidate.restore_guard.rotate();
        candidate.restore_guard.execution_termination = None;
        candidate.begin_stop(PendingWorkerStop {
            operation_id,
            last_settled_status: candidate.status(),
        });
        candidate.restore_guard.automatic_restore_suppressed = true;
        candidate.stop_operation_mut().expect("new Stop").request = request.clone();
        if let Some(request) = request {
            let intent = request.stop_intent.as_ref().expect("validated stop intent");
            candidate.restore_guard.stop_results.insert(
                intent.request_id.clone(),
                StopRequestResult {
                    request,
                    receipt: None,
                    failure: None,
                },
            );
        }
        state.preflight_stop_owner_growth(&candidate)?;
        match state.persist_worker_record_with_fence(&candidate) {
            Ok(()) => {
                state.workers.insert(worker_ref.worker_id, candidate);
                Ok(())
            }
            Err(error @ RuntimeError::StoreCommitOutcomeUnknown { .. }) => {
                candidate.finish_failed_stop(operation_id);
                state.workers.insert(worker_ref.worker_id, candidate);
                Err(error)
            }
            Err(error) => Err(error),
        }
    }

    fn commit_stopped_worker(
        &self,
        worker_ref: &WorkerRef,
        operation_id: WorkerLifecycleOperationId,
        mut result: WorkerExecutionResult,
    ) -> Result<WorkerLifecycleAck, RuntimeError> {
        let termination = result
            .termination
            .as_ref()
            .filter(|termination| {
                result.operation == WorkerExecutionOperation::Stop
                    && result.execution_id == Some(termination.execution_id)
                    && termination.confirms_scope_shutdown(worker_ref, operation_id)
            })
            .cloned();
        if termination.is_none() {
            // Invalid/unmatched response evidence is not a termination fact.
            result.termination = None;
            if result.is_accepted() {
                result.outcome = crate::execution::WorkerExecutionOutcome::Errored;
                result.message =
                    Some("stop returned without matching actual scope termination evidence".into());
            }
            let mut state = self.lock()?;
            let candidate = state.worker_mut(worker_ref)?;
            if candidate
                .pending_stop()
                .is_none_or(|pending| pending.operation_id != operation_id)
            {
                return Err(RuntimeError::InvalidRequest(format!(
                    "worker {} stop operation identity changed during reconciliation",
                    worker_ref.worker_id
                )));
            }
            if let Some(id) = candidate
                .stop_operation()
                .and_then(|stop| stop.request.as_ref())
                .and_then(|request| request.stop_intent.as_ref())
                .map(|intent| intent.request_id.clone())
                && let Some(history) = candidate.restore_guard.stop_results.get_mut(&id)
            {
                history.failure = Some(RuntimeControlCause::ExecutionRejected);
            }
            candidate.finish_failed_stop(operation_id);
            candidate.invalidate_observation();
            let failed = candidate.clone();
            if let Err(source) = state.persist_worker_record_with_fence(&failed) {
                return Err(RuntimeError::WorkerStopPersistenceFailed {
                    worker_id: worker_ref.worker_id,
                    result,
                    source: Box::new(source),
                });
            }
            // The persisted admission is already terminal interrupted history.
            // A timeout does not certify either liveness or termination. The
            // execution owner retains its tasks/cleanup; no Stop continuation is saved.
            state.publish_worker_upsert(worker_ref.worker_id)?;
            drop(state);
            self.record_execution_result(worker_ref, result.clone())?;
            return Err(RuntimeError::WorkerExecutionRejected {
                worker_id: worker_ref.worker_id,
                operation: result.operation,
                outcome: result.outcome,
                message: result.message_or_default(),
                result,
            });
        }
        let mut state = self.lock()?;
        let mut candidate = state.worker(worker_ref)?.clone();
        if candidate
            .pending_stop()
            .is_none_or(|pending| pending.operation_id != operation_id)
        {
            return Err(RuntimeError::InvalidRequest(format!(
                "worker {} stop operation identity changed during reconciliation",
                worker_ref.worker_id
            )));
        }
        if let Some(context) = candidate.take_restore_candidate_context() {
            context.discard_candidate();
        }
        candidate
            .retain_stop_termination(operation_id, termination.expect("validated termination"))?;
        candidate.restore_guard.execution_termination = candidate.stop_termination().cloned();
        if !result.is_accepted() {
            candidate.record_stop_failure(RuntimeControlCause::StopTerminatedCleanupFailed);
        }
        let request_id = candidate
            .stop_operation()
            .and_then(|stop| stop.request.as_ref())
            .and_then(|request| request.stop_intent.as_ref())
            .map(|intent| intent.request_id.clone());
        let (mut candidate, ack) = candidate.stopped_candidate(operation_id);
        let event_id = operation_id.to_string();
        candidate
            .restore_guard
            .completed_stop_facts
            .entry(event_id.clone())
            .or_insert_with(|| runtime_api::WorkerStoppedFact {
                operation_id: event_id,
                occurred_at_ms: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis()
                    .min(u64::MAX as u128) as u64,
            });
        // Join is an execution fact, not contingent on saving its projection.
        // Keep it in memory BEFORE attempting the fallible canonical write.
        state
            .workers
            .insert(worker_ref.worker_id, candidate.clone());
        if let Err(source) = state.persist_worker_record_with_fence(&candidate) {
            // A stopped projection is current, but its receipt is NOT yet durable.
            // Expose this distinct result without authorizing another join.
            let cause = if matches!(source, RuntimeError::StoreCommitOutcomeUnknown { .. }) {
                RuntimeControlCause::StopTerminatedPersistenceOutcomeUnknown
            } else {
                RuntimeControlCause::StopTerminatedPersistenceFailed
            };
            if let Some(id) = request_id
                && let Some(request) = candidate.restore_guard.stop_results.get_mut(&id)
            {
                request.receipt = None;
                request.failure = Some(cause);
            }
            state.workers.insert(worker_ref.worker_id, candidate);
            return Err(RuntimeError::WorkerStopPersistenceFailed {
                worker_id: worker_ref.worker_id,
                result,
                source: Box::new(source),
            });
        }
        state.publish_worker_upsert(worker_ref.worker_id)?;
        if let Err(error) = state.persist_runtime_snapshot() {
            tracing::warn!(
                worker_id = %worker_ref.worker_id,
                error = %error,
                "Worker stop committed to its canonical record but Runtime snapshot refresh failed"
            );
        }
        if !result.is_accepted() {
            return Err(RuntimeError::WorkerExecutionRejected {
                worker_id: worker_ref.worker_id,
                operation: result.operation,
                outcome: result.outcome,
                message: result.message_or_default(),
                result,
            });
        }
        Ok(ack)
    }

    fn begin_restore_operation(
        &self,
        worker_ref: &WorkerRef,
        operation_id: WorkerLifecycleOperationId,
        mode: WorkerRestoreMode,
        candidate_context: crate::execution::WorkerExecutionContext,
    ) -> Result<(), RuntimeError> {
        let mut state = self.lock()?;
        state.ensure_worker_ref(worker_ref)?;
        let mut candidate = state.worker(worker_ref)?.clone();
        if candidate.pending_stop().is_some()
            || candidate
                .pending_restore()
                .is_some_and(|pending| pending.operation_id != operation_id)
        {
            return Err(RuntimeError::InvalidRequest(format!(
                "worker {} already has pending lifecycle reconciliation",
                worker_ref.worker_id
            )));
        }
        if candidate.request.is_none() {
            return Err(RuntimeError::InvalidRequest(format!(
                "worker {} has no persisted restore specification",
                worker_ref.worker_id
            )));
        }
        if let Some(id) = &candidate.restore_guard.active_request_id {
            let owner = candidate.restore_guard.owners.get_mut(id).ok_or_else(|| {
                RuntimeError::InvalidRequest("Active Restore request has no persisted owner".into())
            })?;
            if owner.operation_id != operation_id || owner.receipt.is_some() {
                return Err(RuntimeError::RestoreObservationConflict {
                    worker_id: worker_ref.worker_id,
                });
            }
            owner.execution_started = true;
        }
        candidate.restore_guard.rotate();
        candidate.restore_guard.automatic_restore_suppressed = false;
        candidate.restore_guard.execution_termination = None;
        candidate.begin_restore(
            PendingWorkerRestore {
                operation_id,
                mode,
                commit: candidate
                    .pending_restore()
                    .map_or(RestoreCommitFact::NotCommitted, |pending| pending.commit),
                source_repair_possible: candidate
                    .pending_restore()
                    .is_some_and(|pending| pending.source_repair_possible),
                last_settled_status: candidate.status(),
            },
            Some(candidate_context),
        );
        match state.persist_restore_worker_record(&candidate) {
            Ok(()) => {
                state.workers.insert(worker_ref.worker_id, candidate);
                Ok(())
            }
            Err(error @ RuntimeError::StoreCommitOutcomeUnknown { .. }) => Err(error),
            Err(error) => Err(error),
        }
    }

    fn settle_restore_rollback(
        &self,
        worker_ref: &WorkerRef,
        receipt: &RuntimeWorkerRestoreResult,
    ) -> Result<(), RuntimeError> {
        let mut state = self.lock()?;
        let mut candidate = state.worker(worker_ref)?.clone();
        candidate.ensure_restore_rollback_allowed()?;
        candidate.restore_guard.rotate();
        candidate.restore_guard.finish(receipt.clone());
        candidate.settle_restore();
        state.persist_restore_worker_record(&candidate)?;
        state.workers.insert(worker_ref.worker_id, candidate);
        Ok(())
    }

    fn commit_restored_worker_execution(
        &self,
        worker_ref: &WorkerRef,

        worker_state: protocol::WorkerStateSnapshot,
        status: WorkerStatus,
        workdir_attachments: Vec<crate::catalog::WorkingDirectoryAttachmentStatus>,
    ) -> Result<WorkerDetail, RuntimeError> {
        let mut state = self.lock()?;
        state.ensure_worker_ref(worker_ref)?;
        let previous = state.worker(worker_ref)?;
        if previous.pending_stop().is_some()
            || previous
                .pending_restore()
                .is_none_or(|pending| pending.commit == RestoreCommitFact::LegacyUnknown)
        {
            return Err(RuntimeError::RestoreObservationConflict {
                worker_id: worker_ref.worker_id,
            });
        }
        let mut candidate = if let Some(id) = &previous.restore_guard.active_request_id {
            let owner = previous.restore_guard.owners.get(id).ok_or_else(|| {
                RuntimeError::InvalidRequest("Active Restore request has no persisted owner".into())
            })?;
            if previous
                .pending_restore()
                .is_none_or(|pending| pending.operation_id != owner.operation_id)
            {
                return Err(RuntimeError::RestoreObservationConflict {
                    worker_id: worker_ref.worker_id,
                });
            }
            let mut candidate = owner.prepared_worker_record(previous)?;
            candidate
                .restore_guard
                .owners
                .get_mut(id)
                .expect("admitted owner")
                .preparation_applied = true;
            candidate
        } else {
            previous.clone()
        };
        candidate.restore_guard.rotate();
        candidate.execution_bound = true;
        // Keep pending/owner until buffered observations also activate. Otherwise
        // a retry could replay Accepted after a failed publication activation.
        // Activation follows this pending decision; terminal success is still absent.
        debug_assert!(status.is_active());
        candidate.retain_candidate_snapshot(worker_state);
        if let Some(pending) = candidate.pending_restore_mut() {
            pending.commit = RestoreCommitFact::Committed;
            pending.last_settled_status = status;
        }

        candidate.workdir_attachments = workdir_attachments;
        candidate.workdir_attachments_guard.rotate();

        // Validate the exact subscription projection before persistence. The
        // subsequent publish uses the same pure projection while the Worker
        // operation lock keeps this candidate stable.
        candidate.restore_guard.rotate();
        let _subscription_projection = state.subscription_worker(&candidate)?;

        // Persist the execution projection before publishing observations. Terminal
        // receipt settlement follows successful observation activation separately.
        state.persist_restore_worker_record(&candidate)?;
        let detail = candidate.detail();
        state.workers.insert(worker_ref.worker_id, candidate);

        if let Err(error) = state.persist_runtime_snapshot() {
            tracing::warn!(
                worker_id = %worker_ref.worker_id,
                error = %error,
                "Worker restore committed to its canonical record but Runtime snapshot refresh failed"
            );
        }
        Ok(detail)
    }

    fn retain_create_execution_evidence(
        &self,
        worker_ref: &WorkerRef,

        worker_state: protocol::WorkerStateSnapshot,
        workdir_attachments: Vec<crate::catalog::WorkingDirectoryAttachmentStatus>,
    ) -> Result<(), (StartupFailurePhase, RuntimeError)> {
        let record_error = |error| (StartupFailurePhase::RuntimeReconciliationRecordSave, error);
        let mut state = self.lock().map_err(record_error)?;
        let mut candidate = state.worker(worker_ref).map_err(record_error)?.clone();

        candidate.restore_guard.rotate();
        candidate.execution_bound = true;
        candidate.retain_candidate_snapshot(worker_state);
        candidate.require_create_recovery();

        candidate.workdir_attachments = workdir_attachments;
        candidate.workdir_attachments_guard.rotate();
        state
            .persist_worker_record_with_fence(&candidate)
            .map_err(record_error)?;
        state.workers.insert(worker_ref.worker_id, candidate);
        state
            .publish_worker_upsert(worker_ref.worker_id)
            .map_err(|error| (StartupFailurePhase::RuntimeReconciliationPublish, error))?;
        Ok(())
    }

    fn retain_restore_execution_evidence(
        &self,
        worker_ref: &WorkerRef,
        _worker_state: protocol::WorkerStateSnapshot,
        _workdir_attachments: Vec<crate::catalog::WorkingDirectoryAttachmentStatus>,
        candidate_context: crate::execution::WorkerExecutionContext,
    ) -> Result<(), RuntimeError> {
        let mut state = self.lock()?;
        // Keep the actual resource owner even if canonical authority is unreadable.
        // Execution evidence cannot authorize overwriting a post-rename decision.
        state
            .worker_mut(worker_ref)?
            .retain_restore_candidate_context(candidate_context)?;
        state.refresh_uncertain_worker_write(worker_ref)
    }

    fn retain_create_reconciliation_pending(
        &self,
        worker_ref: &WorkerRef,
        workdir_attachments: Vec<crate::catalog::WorkingDirectoryAttachmentStatus>,
    ) -> Result<(), (StartupFailurePhase, RuntimeError)> {
        let record_error = |error| (StartupFailurePhase::RuntimeReconciliationRecordSave, error);
        let mut state = self.lock().map_err(record_error)?;
        let mut candidate = state.worker(worker_ref).map_err(record_error)?.clone();

        candidate.restore_guard.rotate();
        candidate.execution_bound = true;
        candidate.require_create_recovery();

        let claims = candidate
            .request
            .as_ref()
            .map(|request| request.workdir_attachments.as_slice())
            .unwrap_or_default();
        candidate.logical_workdir_attachments =
            logical_workdir_attachments_from_statuses(&workdir_attachments, claims);
        candidate.workdir_attachments = workdir_attachments;
        candidate.workdir_attachments_guard.rotate();
        state
            .persist_worker_record_with_fence(&candidate)
            .map_err(record_error)?;
        state.workers.insert(worker_ref.worker_id, candidate);
        state
            .publish_worker_upsert(worker_ref.worker_id)
            .map_err(|error| (StartupFailurePhase::RuntimeReconciliationPublish, error))?;
        Ok(())
    }

    fn retain_restore_reconciliation_pending(
        &self,
        worker_ref: &WorkerRef,
        candidate_context: crate::execution::WorkerExecutionContext,
    ) -> Result<(), RuntimeError> {
        let mut state = self.lock()?;
        let mut candidate = state.worker(worker_ref)?.clone();
        if candidate.pending_restore().is_none() {
            return Err(RuntimeError::InvalidRequest(format!(
                "worker {} has no pending restore operation",
                worker_ref.worker_id
            )));
        }
        candidate.retain_restore_candidate_context(candidate_context)?;
        candidate.require_recovery();
        state.workers.insert(worker_ref.worker_id, candidate);
        Ok(())
    }

    /// Bind the Backend registry identity once. Retention evidence fails closed
    /// until the Runtime host supplies this trusted configuration.
    pub fn bind_runtime_identity(&self, runtime_id: &str) -> Result<(), RuntimeError> {
        if runtime_id.trim().is_empty() || runtime_id.len() > 160 {
            return Err(RuntimeError::InvalidRequest(
                "Runtime identity must be non-empty and bounded".to_string(),
            ));
        }
        let mut state = self.lock()?;
        match state.runtime_identity.as_deref() {
            Some(current) if current == runtime_id => Ok(()),
            Some(_) => Err(RuntimeError::InvalidRequest(
                "Runtime identity is already bound".to_string(),
            )),
            None => {
                state.runtime_identity = Some(runtime_id.to_string());
                Ok(())
            }
        }
    }

    /// Read canonical aggregate facts needed by a Backend removal plan.
    #[cfg(feature = "fs-store")]
    pub fn worker_retention_inventory(
        &self,
        workspace_id: &str,
        worker_ref: &WorkerRef,
    ) -> Result<WorkerRetentionInventory, RuntimeError> {
        let state = self.lock()?;
        let runtime_id = state.runtime_identity.as_deref().ok_or_else(|| {
            RuntimeError::InvalidRequest(
                "Runtime identity is not bound for Worker retention".to_string(),
            )
        })?;
        let worker = state.worker(worker_ref)?;
        if worker.workspace_id.as_deref() != Some(workspace_id) {
            return Err(RuntimeError::WorkerNotFound {
                worker_id: worker_ref.worker_id,
            });
        }
        let store = state.fs_store().ok_or_else(|| {
            RuntimeError::InvalidRequest(
                "Worker retention archive authority requires an fs-backed Runtime".to_string(),
            )
        })?;
        FsWorkerRetentionProvider::new(store.runtime_dir()).inventory(
            workspace_id,
            runtime_id,
            worker.worker_id,
        )
    }

    /// Retain only an authenticated source whose saved Session identity matches.
    /// The existence check and pin publication share the physical deletion lock.
    #[cfg(feature = "fs-store")]
    pub fn pin_session_public_source_scoped(
        &self,
        scope: &RuntimeWorkspaceScope,
        source: &runtime_api::SessionPublicSource,
        expected_session_id: &str,
        pin: session_store::retention::SessionRetentionPin,
    ) -> Result<(), RuntimeError> {
        let session = expected_session_id
            .parse::<session_store::SessionId>()
            .map_err(|_| RuntimeError::InvalidRequest("Invalid Session identity".into()))?;
        if let Some(binding) = self.additional_session_binding_scoped(scope, source, session)? {
            return self
                .session_retention_store()?
                .pin(session, pin, || binding.verify(session))
                .map_err(crate::retention::retention_error);
        }
        let (root, _) = self.resolve_session_public_source(scope, source)?;
        let session = expected_session_id
            .parse::<session_store::SessionId>()
            .map_err(|_| RuntimeError::InvalidRequest("Invalid Session identity".into()))?;
        self.session_retention_store()?
            .pin(session, pin, || {
                let store = match session_store::WorkerSessionStore::open_read_only(&root) {
                    Ok(store) => store,
                    Err(session_store::StoreError::Io(error))
                        if error.kind() == std::io::ErrorKind::NotFound =>
                    {
                        return Ok(false);
                    }
                    Err(error) => return Err(error),
                };
                Ok(store.session_id()? == Some(session))
            })
            .map_err(crate::retention::retention_error)
    }

    #[cfg(feature = "fs-store")]
    pub fn release_session_public_source_pin_scoped(
        &self,
        scope: &RuntimeWorkspaceScope,
        source: &runtime_api::SessionPublicSource,
        expected_session_id: &str,
        pin: session_store::retention::SessionRetentionPin,
    ) -> Result<(), RuntimeError> {
        let session = expected_session_id
            .parse::<session_store::SessionId>()
            .map_err(|_| RuntimeError::InvalidRequest("Invalid Session identity".into()))?;
        if self
            .additional_session_binding_scoped(scope, source, session)?
            .is_some()
        {
            return self
                .session_retention_store()?
                .release(session, pin)
                .map_err(crate::retention::retention_error);
        }
        let (root, archive) =
            self.resolve_session_public_source_with_validation(scope, source, false)?;
        let session = expected_session_id
            .parse::<session_store::SessionId>()
            .map_err(|_| RuntimeError::InvalidRequest("Invalid Session identity".into()))?;
        let owned_session = match archive {
            Some(manifest) => manifest.source_session_id.parse().ok(),
            None => {
                crate::retention::aggregate_session_id(root.parent().ok_or_else(|| {
                    RuntimeError::InvalidRequest("Session root unavailable".into())
                })?)?
            }
        };
        if owned_session != Some(session) {
            return Err(RuntimeError::InvalidRequest(
                "Session source identity mismatch".into(),
            ));
        }
        self.session_retention_store()?
            .release(session, pin)
            .map_err(crate::retention::retention_error)
    }

    /// Physical source deletion is separate from Worker registration/lifecycle.
    /// Only this explicit intent may invalidate pins and persist an erase fence;
    /// a retention policy's Purge remains ordinary deletion.
    #[cfg(feature = "fs-store")]
    pub fn delete_session_public_source_scoped(
        &self,
        scope: &RuntimeWorkspaceScope,
        source: &runtime_api::SessionPublicSource,
        expected_session_id: &str,
        intent: session_store::retention::SessionDeletionIntent,
    ) -> Result<(), RuntimeError> {
        if self.erase_parent_source_scoped(scope, source, expected_session_id, intent)? {
            return Ok(());
        }
        if self.delete_additional_session_source_scoped(
            scope,
            source,
            expected_session_id,
            intent,
        )? {
            return Ok(());
        }
        let (root, archive) =
            self.resolve_session_public_source_with_validation(scope, source, false)?;
        let owner = match source {
            runtime_api::SessionPublicSource::Retained { worker_id } => *worker_id,
            runtime_api::SessionPublicSource::Archived { .. } => {
                archive
                    .as_ref()
                    .ok_or_else(|| {
                        RuntimeError::InvalidRequest("Archive identity unavailable".into())
                    })?
                    .source_worker_id
            }
        };
        let operation_lock = self.worker_operation_lock(owner)?;
        let _operation_guard = operation_lock
            .lock()
            .map_err(|_| RuntimeError::StatePoisoned)?;
        let state = self.lock()?;
        if let Some(worker) = state.workers.get(&owner) {
            if worker.workspace_id.as_deref() != Some(scope.workspace_id.as_str())
                || !worker.is_settled_inactive()
                || worker.pending_lifecycle_operation_name().is_some()
            {
                return Err(RuntimeError::InvalidRequest(
                    "Session deletion requires a stopped, settled source Worker".into(),
                ));
            }
        }
        let store = state.fs_store().ok_or_else(|| {
            RuntimeError::InvalidRequest("Session deletion requires filesystem storage".into())
        })?;
        let session = expected_session_id
            .parse::<session_store::SessionId>()
            .map_err(|_| RuntimeError::InvalidRequest("Invalid Session identity".into()))?;
        let source_session = match archive.as_ref() {
            Some(manifest) => manifest
                .source_session_id
                .parse::<session_store::SessionId>()
                .ok(),
            None => {
                crate::retention::aggregate_session_id(root.parent().ok_or_else(|| {
                    RuntimeError::InvalidRequest("Source root unavailable".into())
                })?)?
            }
        };
        if source_session != Some(session) {
            return Err(RuntimeError::InvalidRequest(
                "Session source identity mismatch".into(),
            ));
        }
        delete_parent_session_source(
            store.runtime_dir(),
            &root,
            archive.as_ref(),
            owner,
            &scope.workspace_id,
            session,
            intent,
        )
        .map_err(crate::retention::retention_error)
    }

    /// Freeze committed original public bodies once; no catalog/read pagination
    /// or restored Worker is involved. Publication and erasure share this fence.
    #[cfg(feature = "fs-store")]
    pub fn session_recording_capture_scoped(
        &self,
        scope: &RuntimeWorkspaceScope,
        request: &runtime_api::SessionRecordingCaptureRequest,
    ) -> runtime_api::SessionRecordingCaptureAvailability {
        use crate::worker_backend::SessionMaterialSourceError as Error;
        use runtime_api::{
            SessionPublicUnavailableReason as R, SessionRecordingCaptureAvailability as A,
        };
        use session_store::public_material::{PublicMaterialError as E, PublicMaterialLimits};
        let result = (|| -> Result<_, Error> {
            if scope.workspace_id != request.workspace_id {
                return Err("Session Workspace scope mismatch".into());
            }
            if !(1..=4096).contains(&request.max_entries)
                || !(1024..=4 * 1024 * 1024).contains(&request.max_serialized_bytes)
            {
                return Err(E::ResourceLimit.into());
            }
            let session = request
                .expected_session_id
                .parse::<session_store::SessionId>()
                .map_err(|_| "Invalid Session identity")?;
            // Resolve attribution without reading archive bodies. Do not acquire
            // the Runtime mutex under the Session lock: archive execution takes
            // those locks in the opposite order.
            let (root, archive) = self
                .resolve_session_public_source_with_validation(scope, &request.source, false)
                .map_err(|e| e.to_string())?;
            let runtime_dir = {
                let state = self.lock().map_err(|e| e.to_string())?;
                state
                    .fs_store()
                    .ok_or("Session storage unavailable")?
                    .runtime_dir()
                    .to_path_buf()
            };
            // This is the storage append fence used by live Runtime publishers,
            // also fencing archive transfer and erase. Resolve the pointer under it.
            let retention = crate::retention::runtime_session_retention(&runtime_dir);
            let guard = retention.lock_live(session).map_err(|error| match error {
                session_store::StoreError::SessionErased(_) => E::Erased,
                _ => E::Unavailable,
            })?;
            let mut archive_to_verify = None;
            let active = match (&request.source, archive) {
                (runtime_api::SessionPublicSource::Retained { worker_id }, None) => {
                    let metadata = session_store::worker_metadata::WorkerAggregateStore::open_read_only(
                        root.parent().ok_or("Session root is unavailable")?,
                        crate::worker_backend::ProfileRuntimeWorkerFactory::runtime_worker_name_for_ref(&WorkerRef::new(*worker_id)),
                    ).and_then(|store| store.read_read_only()).map_err(|e| e.to_string())?.ok_or("Session metadata missing")?;
                    if metadata.workspace_id.as_deref() != Some(scope.workspace_id.as_str()) {
                        return Err("Session Workspace mismatch".into());
                    }
                    let active = metadata.active.ok_or("Session active pointer missing")?;
                    if active.session_id != session {
                        return Err("Session identity mismatch".into());
                    }
                    match active.segment_id {
                        Some(segment) => segment,
                        None if request.start
                            == session_store::capture::RecordingPosition::default()
                            && crate::retention::unmaterialized_session(
                                root.parent().ok_or("Session root unavailable")?,
                                &scope.workspace_id,
                            )
                            .map_err(|e| e.to_string())?
                                == Some(session) =>
                        {
                            return Ok(A::NotMaterialized {
                                session_id: session.to_string(),
                            });
                        }
                        None => return Err("Session active Segment missing".into()),
                    }
                }
                (runtime_api::SessionPublicSource::Archived { archive_id }, Some(manifest)) => {
                    archive_to_verify = Some((archive_id, manifest.clone()));
                    if manifest.source_session_id != request.expected_session_id {
                        return Err("Archive Session identity mismatch".into());
                    }
                    manifest
                        .source_active_segment_id
                        .ok_or("Archive active Segment missing")?
                }
                _ => return Err("Session source unavailable".into()),
            };
            let slice = session_store::capture::capture_recording_slice_worker_guarded(
                &root,
                session,
                active,
                PublicMaterialLimits::default(),
                request.start,
                request.max_entries,
                request.max_serialized_bytes,
                &guard,
            )?;
            if let Some((archive_id, manifest)) = archive_to_verify {
                // Validate archive checksums only after capture froze every file
                // end, still under the same publication/erase fence.
                let (verified, verified_root) = FsWorkerRetentionProvider::new(&runtime_dir)
                    .session_archive(archive_id)
                    .map_err(|e| e.to_string())?;
                if verified != manifest || verified_root != root {
                    return Err(E::Changed.into());
                }
            }
            Ok(A::Captured { slice })
        })();
        match result {
            Ok(availability) => availability,
            Err(error) => A::Unavailable {
                reason: match error {
                    Error::Material(E::ResourceLimit) => R::ResourceLimit,
                    Error::Material(E::InvalidOffset | E::Changed) => R::InvalidCursor,
                    Error::Material(E::Missing | E::Erased) => R::RetentionMissing,
                    Error::Material(E::Inconsistent | E::Record(_)) => R::CorruptLog,
                    _ => R::StorageUnavailable,
                },
                message: "Committed Session recording capture unavailable".into(),
            },
        }
    }

    #[cfg(feature = "fs-store")]
    pub fn session_material_catalog_scoped(
        &self,
        scope: &RuntimeWorkspaceScope,
        request: &runtime_api::SessionMaterialCatalogRequest,
    ) -> runtime_api::SessionMaterialCatalogAvailability {
        crate::session_material::catalog(self, scope, request)
    }

    #[cfg(feature = "fs-store")]
    pub fn session_material_read_scoped(
        &self,
        scope: &RuntimeWorkspaceScope,
        request: &runtime_api::SessionMaterialReadRequest,
    ) -> runtime_api::SessionMaterialReadAvailability {
        crate::session_material::read(self, scope, request)
    }

    /// Read committed activity without restoring a Worker or running cleanup.
    #[cfg(feature = "fs-store")]
    pub fn worker_activity_scoped(
        &self,
        scope: &RuntimeWorkspaceScope,
        request: &runtime_api::WorkerActivityRequest,
    ) -> Result<runtime_api::WorkerActivityResponse, RuntimeError> {
        use runtime_api::{RunTerminalAvailability as A, SessionPublicUnavailableReason as R};
        if scope.workspace_id != request.workspace_id
            || request.stop_after.as_ref().is_some_and(|v| v.len() > 128)
        {
            return Err(RuntimeError::InvalidRequest(
                "Invalid Worker activity scope or cursor".into(),
            ));
        }
        let worker_id: WorkerId = request
            .worker_id
            .parse()
            .map_err(|_| RuntimeError::InvalidRequest("Invalid Worker identity".into()))?;
        let worker_ref = WorkerRef::new(worker_id);
        let operation = self.worker_operation_lock(worker_id)?;
        let _operation_guard = operation.lock().map_err(|_| RuntimeError::StatePoisoned)?;
        let (runtime_root, stops, next_stop) = {
            let state = self.lock()?;
            let worker = state.worker(&worker_ref)?;
            if worker.workspace_id.as_deref() != Some(scope.workspace_id.as_str()) {
                return Err(RuntimeError::WorkerNotFound { worker_id });
            }
            let store = state.fs_store().ok_or_else(|| {
                RuntimeError::InvalidRequest("Worker activity requires retained storage".into())
            })?;
            let mut stops: Vec<_> = worker
                .restore_guard
                .completed_stop_facts
                .iter()
                .filter(|(id, _)| request.stop_after.as_ref().is_none_or(|after| *id > after))
                .take(101)
                .map(|(_, fact)| fact.clone())
                .collect();
            let more = stops.len() > 100;
            stops.truncate(100);
            let next_stop = more.then(|| {
                stops
                    .last()
                    .expect("nonempty bounded page")
                    .operation_id
                    .clone()
            });
            (store.runtime_dir().to_path_buf(), stops, next_stop)
        };
        let aggregate = runtime_root.join("workers").join(worker_id.to_string());
        let run = (|| -> Result<_, crate::worker_backend::SessionMaterialSourceError> {
            let metadata = session_store::worker_metadata::WorkerAggregateStore::open_read_only(
                &aggregate,
                crate::worker_backend::ProfileRuntimeWorkerFactory::runtime_worker_name_for_ref(
                    &worker_ref,
                ),
            )
            .and_then(|s| s.read_read_only())
            .map_err(|_| "Worker Session metadata unavailable")?
            .ok_or("Worker Session metadata missing")?;
            if metadata.workspace_id.as_deref() != Some(scope.workspace_id.as_str()) {
                return Err("Session Workspace mismatch".into());
            }
            let active = metadata.active.ok_or("Session pointer missing")?;
            if active.segment_id.is_none() {
                if crate::retention::unmaterialized_session(&aggregate, &scope.workspace_id)
                    .map_err(|_| "Session storage unavailable")?
                    == Some(active.session_id)
                {
                    return Ok(A::NotMaterialized);
                }
                return Err("Session active Segment missing".into());
            }
            let retention = crate::retention::runtime_session_retention(&runtime_root);
            let guard = retention
                .lock_live(active.session_id)
                .map_err(|_| "Session is unavailable or erased")?;
            let page = session_store::public_material::scan_worker_run_terminals_guarded(
                &aggregate.join("session"),
                active.session_id,
                request.run_cursor.as_ref(),
                &guard,
            )?;
            Ok(A::Page { page })
        })();
        let run = run.unwrap_or_else(|error| {
            use session_store::public_material::PublicMaterialError as E;
            A::Unavailable {
                reason: match error {
                    crate::worker_backend::SessionMaterialSourceError::Material(
                        E::ResourceLimit,
                    ) => R::ResourceLimit,
                    crate::worker_backend::SessionMaterialSourceError::Material(
                        E::InvalidOffset | E::Changed,
                    ) => R::InvalidCursor,
                    crate::worker_backend::SessionMaterialSourceError::Material(
                        E::Missing | E::Erased,
                    ) => R::RetentionMissing,
                    crate::worker_backend::SessionMaterialSourceError::Material(
                        E::Inconsistent | E::Record(_),
                    ) => R::CorruptLog,
                    _ => R::StorageUnavailable,
                },
            }
        });
        Ok(runtime_api::WorkerActivityResponse {
            run,
            stops,
            next_stop,
        })
    }

    #[cfg(feature = "fs-store")]
    fn session_retention_store(
        &self,
    ) -> Result<session_store::retention::SessionRetentionStore, RuntimeError> {
        let state = self.lock()?;
        let store = state.fs_store().ok_or_else(|| {
            RuntimeError::InvalidRequest("Session retention requires an fs-backed Runtime".into())
        })?;
        Ok(crate::retention::runtime_session_retention(
            store.runtime_dir(),
        ))
    }

    /// Prove an attributed but not yet materialized Session without treating a
    /// missing committed log as empty. The source/Workspace binding is resolved first.
    #[cfg(feature = "fs-store")]
    pub(crate) fn session_not_materialized_scoped(
        &self,
        scope: &RuntimeWorkspaceScope,
        source: &runtime_api::SessionPublicSource,
        expected_session_id: &str,
    ) -> Result<bool, RuntimeError> {
        let (root, archive) = self.resolve_session_public_source(scope, source)?;
        if archive.is_some() {
            return Ok(false);
        }
        let session = expected_session_id
            .parse::<session_store::SessionId>()
            .map_err(|_| RuntimeError::InvalidRequest("Invalid Session identity".into()))?;
        let retention = self.session_retention_store()?;
        let _guard = retention
            .lock_live(session)
            .map_err(crate::retention::retention_error)?;
        Ok(crate::retention::unmaterialized_session(
            root.parent()
                .ok_or_else(|| RuntimeError::InvalidRequest("Session root unavailable".into()))?,
            &scope.workspace_id,
        )? == Some(session))
    }

    /// Resolve the Backend-selected source without exposing local storage paths.
    /// The saved active pointer, never a caller-provided Segment, selects lineage.
    #[cfg(feature = "fs-store")]
    pub fn session_public_material_reader_scoped(
        &self,
        scope: &RuntimeWorkspaceScope,
        source: &runtime_api::SessionPublicSource,
        expected_session_id: &str,
    ) -> Result<
        session_store::public_material::SessionPublicMaterialReader,
        crate::worker_backend::SessionMaterialSourceError,
    > {
        use crate::worker_backend::SessionMaterialSourceError::Source;
        use session_store::public_material::{PublicMaterialLimits, SessionPublicMaterialReader};
        let (session_root, archive) = self
            .resolve_session_public_source(scope, source)
            .map_err(|error| Source(error.to_string()))?;
        let reader = match (source, archive) {
            (runtime_api::SessionPublicSource::Retained { worker_id }, None) => {
                crate::worker_backend::open_session_public_material_reader(
                    session_root.parent().ok_or("Session root is unavailable")?,
                    &scope.workspace_id,
                    &WorkerRef::new(*worker_id),
                    expected_session_id,
                )?
            }
            (runtime_api::SessionPublicSource::Archived { .. }, Some(manifest)) => {
                if manifest.source_session_id != expected_session_id {
                    let session = expected_session_id
                        .parse()
                        .map_err(|_| Source("Invalid Session identity".into()))?;
                    let binding =
                        crate::worker_backend::archived_additional_session_material_binding(
                            &session_root,
                            &manifest,
                            session,
                        )?
                        .ok_or_else(|| Source("Archive Session identity mismatch".into()))?;
                    binding.open_reader(
                        session,
                        self.session_retention_store()
                            .map_err(|error| Source(error.to_string()))?,
                    )?
                } else {
                    SessionPublicMaterialReader::open_worker_with_retention(
                        &session_root,
                        manifest
                            .source_active_segment_id
                            .ok_or("Archive has no canonical active Segment")?,
                        PublicMaterialLimits::default(),
                        self.session_retention_store()
                            .map_err(|error| Source(error.to_string()))?,
                    )?
                }
            }
            _ => return Err(Source("Session source is unavailable".into())),
        };
        if reader.session_id().to_string() != expected_session_id {
            return Err(Source("Session identity mismatch".into()));
        }
        Ok(reader)
    }

    /// Search the committed public projection of one Backend-selected retained
    /// Session or verified archive without restoring a Worker.
    #[cfg(feature = "fs-store")]
    pub fn session_public_search_scoped(
        &self,
        scope: &RuntimeWorkspaceScope,
        request: &runtime_api::SessionPublicSearchRequest,
    ) -> Result<runtime_api::SessionPublicSearchAvailability, RuntimeError> {
        let (session_root, archive) =
            match self.resolve_session_public_source(scope, &request.source) {
                Ok(source) => source,
                Err(error) => {
                    if let Some((reason, message)) =
                        session_public_source_unavailable(&request.source, &error)
                    {
                        return Ok(runtime_api::SessionPublicSearchAvailability::Unavailable {
                            reason,
                            message: message.to_string(),
                        });
                    }
                    return Err(error);
                }
            };
        Ok(crate::session_public::search(
            &session_root,
            request,
            archive.as_ref(),
        ))
    }

    /// Read one exact public entry from a Backend-selected retained Session or
    /// verified archive. No fallback Worker, Segment, or entry is selected.
    #[cfg(feature = "fs-store")]
    pub fn session_public_read_scoped(
        &self,
        scope: &RuntimeWorkspaceScope,
        request: &runtime_api::SessionPublicReadRequest,
    ) -> Result<runtime_api::SessionPublicReadAvailability, RuntimeError> {
        let (session_root, archive) =
            match self.resolve_session_public_source(scope, &request.source) {
                Ok(source) => source,
                Err(error) => {
                    if let Some((reason, message)) =
                        session_public_source_unavailable(&request.source, &error)
                    {
                        return Ok(runtime_api::SessionPublicReadAvailability::Unavailable {
                            reason,
                            message: message.to_string(),
                        });
                    }
                    return Err(error);
                }
            };
        Ok(crate::session_public::read(
            &session_root,
            request,
            archive.as_ref(),
        ))
    }

    #[cfg(feature = "fs-store")]
    fn resolve_session_public_source(
        &self,
        scope: &RuntimeWorkspaceScope,
        source: &runtime_api::SessionPublicSource,
    ) -> Result<
        (
            std::path::PathBuf,
            Option<crate::retention::WorkerSessionArchiveManifest>,
        ),
        RuntimeError,
    > {
        self.resolve_session_public_source_with_validation(scope, source, true)
    }

    #[cfg(feature = "fs-store")]
    fn resolve_session_public_source_with_validation(
        &self,
        scope: &RuntimeWorkspaceScope,
        source: &runtime_api::SessionPublicSource,
        verify_archive: bool,
    ) -> Result<
        (
            std::path::PathBuf,
            Option<crate::retention::WorkerSessionArchiveManifest>,
        ),
        RuntimeError,
    > {
        let state = self.lock()?;
        let store = state.fs_store().ok_or_else(|| {
            RuntimeError::InvalidRequest(
                "Session public reads require an fs-backed Runtime".to_string(),
            )
        })?;
        match source {
            runtime_api::SessionPublicSource::Retained { worker_id } => {
                let worker_ref = WorkerRef::new(*worker_id);
                let worker = state.worker(&worker_ref)?;
                if worker.workspace_id.as_deref() != Some(scope.workspace_id.as_str()) {
                    return Err(RuntimeError::WorkerNotFound {
                        worker_id: *worker_id,
                    });
                }
                Ok((
                    store
                        .runtime_dir()
                        .join("workers")
                        .join(worker_id.to_string())
                        .join("session"),
                    None,
                ))
            }
            runtime_api::SessionPublicSource::Archived { archive_id } => {
                let runtime_id = state.runtime_identity.as_deref().ok_or_else(|| {
                    RuntimeError::InvalidRequest(
                        "Runtime identity is not bound for Session archive reads".to_string(),
                    )
                })?;
                let provider = FsWorkerRetentionProvider::new(store.runtime_dir());
                let (manifest, session_root) = if verify_archive {
                    provider.session_archive_contents(archive_id)?
                } else {
                    provider.session_archive_identity(archive_id)?
                };
                if manifest.workspace_id != scope.workspace_id
                    || manifest.source_runtime_id != runtime_id
                {
                    return Err(RuntimeError::InvalidRequest(
                        "Session archive scope does not match the authenticated Runtime capability"
                            .to_string(),
                    ));
                }
                Ok((session_root, Some(manifest)))
            }
        }
    }

    /// Enumerate host-authoritative Runtime inventory for Backend orphan
    /// reconciliation. Runtime identity and Workspace scope are derived here,
    /// not accepted in a diagnostic payload.
    #[cfg(feature = "fs-store")]
    pub fn list_worker_retention_inventory(
        &self,
        workspace_id: &str,
    ) -> Result<WorkerRetentionInventorySnapshot, RuntimeError> {
        let state = self.lock()?;
        let runtime_id = state.runtime_identity.as_deref().ok_or_else(|| {
            RuntimeError::InvalidRequest(
                "Runtime identity is not bound for Worker retention".to_string(),
            )
        })?;
        let store = state.fs_store().ok_or_else(|| {
            RuntimeError::InvalidRequest(
                "Worker retention inventory requires an fs-backed Runtime".to_string(),
            )
        })?;
        let provider = FsWorkerRetentionProvider::new(store.runtime_dir());
        provider.snapshot(workspace_id, runtime_id)
    }

    /// Execute a Backend-resolved retention plan. Only stopped Workers are
    /// eligible. Provider receipt lookup happens before live lookup so exact
    /// retries converge after aggregate removal.
    #[cfg(feature = "fs-store")]
    pub fn execute_worker_retention(
        &self,
        request: &WorkerRetentionExecutionRequest,
    ) -> Result<WorkerRetentionExecutionResult, RuntimeError> {
        self.worker_retention(request, WorkerRetentionMode::Execute)?
            .ok_or_else(|| RuntimeError::InvalidRequest("Worker retention result is absent".into()))
    }

    /// Verify a completed receipt and reconcile the Runtime projection only. A
    /// missing or pending receipt never authorizes new retention effects.
    #[cfg(feature = "fs-store")]
    pub fn reconcile_completed_worker_retention_scoped(
        &self,
        scope: &RuntimeWorkspaceScope,
        request: &WorkerRetentionExecutionRequest,
    ) -> Result<Option<WorkerRetentionExecutionResult>, RuntimeError> {
        if request.workspace_id != scope.workspace_id {
            return Err(RuntimeError::WorkerNotFound {
                worker_id: request.worker_id,
            });
        }
        self.worker_retention(request, WorkerRetentionMode::CompletedOnly(scope))
    }

    #[cfg(feature = "fs-store")]
    fn worker_retention(
        &self,
        request: &WorkerRetentionExecutionRequest,
        mode: WorkerRetentionMode<'_>,
    ) -> Result<Option<WorkerRetentionExecutionResult>, RuntimeError> {
        let _timing = crate::retention::RemovalTiming::start(request, "runtime_total");
        let lock_wait =
            crate::retention::RemovalTiming::start(request, "runtime_operation_lock_wait");
        let operation_lock = self.worker_operation_lock(request.worker_id)?;
        let _operation_guard = operation_lock
            .lock()
            .map_err(|_| RuntimeError::StatePoisoned)?;
        drop(lock_wait);
        let preflight = crate::retention::RemovalTiming::start(request, "runtime_preflight");
        let mut state = self.lock()?;
        let runtime_id = state.runtime_identity.clone().ok_or_else(|| {
            RuntimeError::InvalidRequest(
                "Runtime identity is not bound for Worker retention".to_string(),
            )
        })?;
        if request.source_runtime_id != runtime_id {
            return Err(RuntimeError::InvalidRequest(
                "Worker retention Runtime identity mismatch".to_string(),
            ));
        }
        if let WorkerRetentionMode::CompletedOnly(scope) = mode {
            state.ensure_running()?;
            state.ensure_workspace_owner(scope, false)?;
            if let Some(worker) = state.workers.get(&request.worker_id)
                && !worker.belongs_to_workspace(&scope.workspace_id)
            {
                return Err(RuntimeError::WorkerNotFound {
                    worker_id: request.worker_id,
                });
            }
        }
        let backend = state.execution_backend.clone();
        drop(state);
        if let Some(backend) = backend {
            backend
                .preflight_worker_removal(&WorkerRef::new(request.worker_id))
                .map_err(RuntimeError::InvalidRequest)?;
        }
        let mut state = self.lock()?;
        state.ensure_running()?;
        if let WorkerRetentionMode::CompletedOnly(scope) = mode {
            state.ensure_workspace_owner(scope, false)?;
        }
        let store = state.fs_store().ok_or_else(|| {
            RuntimeError::InvalidRequest(
                "Worker retention requires an fs-backed Runtime".to_string(),
            )
        })?;
        let provider = FsWorkerRetentionProvider::new(store.runtime_dir());
        if state
            .unreconciled_worker_writes
            .contains(&request.worker_id)
        {
            return Err(RuntimeError::InvalidRequest(
                "Worker canonical write outcome must be reconciled before retention effects".into(),
            ));
        }
        removal::check_retention_freeze(
            store.runtime_dir(),
            request,
            state
                .workers
                .get(&request.worker_id)
                .and_then(|worker| worker.request.as_ref())
                .map(|request| request.create_fingerprint.as_str()),
        )?;
        if let Some(completed) = provider.completed_for(request)? {
            if matches!(mode, WorkerRetentionMode::CompletedOnly(_))
                && state.workers.get(&request.worker_id).is_some_and(|worker| {
                    !worker.is_settled_inactive() || worker.has_pending_lifecycle_operation()
                })
            {
                return Err(RuntimeError::InvalidRequest(
                    "Completed retention conflicts with current Worker execution".into(),
                ));
            }
            state.workers.remove(&request.worker_id);
            state.persist_runtime_snapshot()?;
            return Ok(Some(completed));
        }
        // Receipt-only recovery must not promote a pending receipt, finish
        // physical cleanup, or start a retention operation against live sources.
        if matches!(mode, WorkerRetentionMode::CompletedOnly(_)) {
            return Ok(None);
        }
        let Some(worker) = state.workers.get(&request.worker_id) else {
            // Recover a pending receipt after a crash between aggregate removal
            // and final receipt/Runtime catalog commit.
            return provider.recover_after_source_removal(request).map(Some);
        };
        if worker.workspace_id.as_deref() != Some(request.workspace_id.as_str()) {
            return Err(RuntimeError::WorkerNotFound {
                worker_id: request.worker_id,
            });
        }
        if !worker.is_settled_inactive() {
            return Err(RuntimeError::InvalidRequest(
                "Worker retention requires a settled NotStarted or Stopped Worker".to_string(),
            ));
        }
        // A stopped Controller does not prove an unresolved route is released.
        // Check the current exclusion under the same lock as application, not
        // replay receipts or historical rejection entries.
        if worker.workdir_attachments_guard.has_pending_route() {
            return Err(RuntimeError::RecordingExecutionUnconfirmed {
                message:
                    "Worker retention cannot proceed with an unresolved Workdir route reservation"
                        .into(),
            });
        }
        // Keep accepted submissions and diagnostics as history, not as a second
        // eligibility check. Cold settled Workers need no execution owner.
        let shutdown = worker.request.as_ref().and_then(|create| {
            worker
                .restore_guard
                .execution_termination
                .as_ref()
                .map(|termination| crate::retention::RetainedWorkerShutdown {
                    create_fingerprint: create.create_fingerprint.clone(),
                    stop_operation_id: termination.stop_operation_id,
                    termination: termination.clone(),
                })
        });
        let expected = worker.persisted_record();
        let (_, matches) = match store.reconcile_worker_record(&expected) {
            Ok(observation) => observation,
            Err(error) => {
                // Only the exact retention receipt may finish the source-removed
                // window while this catalog still holds the original record.
                let Ok(result) = provider.recover_after_source_removal(request) else {
                    return Err(error);
                };
                state.workers.remove(&request.worker_id);
                state.persist_runtime_snapshot()?;
                return Ok(Some(result));
            }
        };
        if !matches {
            return Err(RuntimeError::InvalidRequest(
                "Worker retention canonical source changed".into(),
            ));
        }
        drop(preflight);
        let result = provider.execute_with_shutdown(request, shutdown)?;
        let _commit = crate::retention::RemovalTiming::start(request, "runtime_catalog_commit");
        state.workers.remove(&request.worker_id);
        state.persist_runtime_snapshot()?;
        Ok(Some(result))
    }

    fn worker_operation_lock(
        &self,
        worker_id: WorkerId,
    ) -> Result<WorkerOperationLease, RuntimeError> {
        let operation_lock = {
            let mut operations = self
                .worker_operations
                .lock()
                .map_err(|_| RuntimeError::StatePoisoned)?;
            operations
                .entry(worker_id)
                .or_insert_with(|| Arc::new(Mutex::new(())))
                .clone()
        };
        Ok(WorkerOperationLease {
            worker_id,
            operation_lock,
            registry: self.worker_operations.clone(),
        })
    }

    fn lock(&self) -> Result<MutexGuard<'_, RuntimeState>, RuntimeError> {
        self.inner.lock().map_err(|_| RuntimeError::StatePoisoned)
    }
}

#[cfg_attr(not(feature = "fs-store"), allow(dead_code))]
#[derive(Clone, Debug)]
enum RuntimePersistence {
    Memory,
    #[cfg(feature = "fs-store")]
    Fs(FsRuntimeStore),
}

#[derive(Debug)]
struct SubscriptionSink {
    selector: EventSubscriptionSelector,
    workspace_id: Option<String>,
    sender: mpsc::Sender<RuntimeSubscriptionUpdate>,
    lagged: Arc<AtomicBool>,
}

#[derive(Clone)]
struct BackendResourceClientRef(Arc<dyn BackendResourceClient>);

impl std::fmt::Debug for BackendResourceClientRef {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("BackendResourceClientRef(..)")
    }
}

#[derive(Debug)]
struct RuntimeState {
    #[cfg(feature = "restore-checkpoints")]
    restore_checkpoint: Option<crate::restore_checkpoints::RestoreCheckpointConfig>,
    display_name: Option<String>,
    backend: RuntimeBackendKind,
    /// Backend-bound stable identity used for cross-boundary retention evidence.
    /// It is configured once by the Runtime host and never model input.
    runtime_identity: Option<String>,
    #[cfg_attr(not(feature = "fs-store"), allow(dead_code))]
    persistence: RuntimePersistence,
    status: RuntimeStatus,
    execution_backend: Option<WorkerExecutionBackendRef>,
    backend_resource_client: Option<BackendResourceClientRef>,
    workspace_backend_resource_clients: BTreeMap<String, BackendResourceClientRef>,
    #[cfg(feature = "fs-store")]
    next_diagnostic_id: u64,
    workers: BTreeMap<WorkerId, WorkerRecord>,
    // Ephemeral write barrier, not authority: only canonical reread + sync can
    // release it. Prevents another mutation from persisting an older projection.
    unreconciled_worker_writes: std::collections::BTreeSet<WorkerId>,
    #[cfg(test)]
    fail_next_observation_publication: bool,
    subject_delete_worker_fences: BTreeMap<WorkerId, SubjectDeleteWorkerFence>,
    subject_create_recovery_fences: BTreeMap<WorkerId, SubjectCreateRecoveryFence>,
    subject_release_operations: BTreeMap<
        (WorkerId, String),
        (
            runtime_api::SubjectReleaseRequest,
            runtime_api::SubjectReleaseState,
        ),
    >,
    workdir_operations: BTreeMap<String, WorkdirOperation>,
    workspace_owners: BTreeMap<String, String>,
    config_bundles: BTreeMap<String, ConfigBundle>,
    workspace_config_latest: BTreeMap<String, ConfigBundleRef>,
    workspace_config_fetch_gates: BTreeMap<String, Arc<Mutex<()>>>,
    diagnostics: Vec<RuntimeDiagnostic>,
    next_event_subscription_id: u64,
    subscriptions: BTreeMap<u64, SubscriptionSink>,
    #[cfg(feature = "ws-server")]
    next_observation_sequence: u64,
    #[cfg(feature = "ws-server")]
    observation_events: VecDeque<WorkerObservationEvent>,
    #[cfg(feature = "ws-server")]
    observation_tx: broadcast::Sender<WorkerObservationEvent>,
}

impl RuntimeState {
    fn new(display_name: Option<String>) -> Self {
        Self {
            display_name,
            backend: RuntimeBackendKind::Memory,
            runtime_identity: None,
            #[cfg(feature = "restore-checkpoints")]
            restore_checkpoint: None,
            persistence: RuntimePersistence::Memory,
            status: RuntimeStatus::Running,
            execution_backend: None,
            backend_resource_client: None,
            workspace_backend_resource_clients: BTreeMap::new(),
            #[cfg(feature = "fs-store")]
            next_diagnostic_id: 1,
            workers: BTreeMap::new(),
            unreconciled_worker_writes: Default::default(),
            #[cfg(test)]
            fail_next_observation_publication: false,
            subject_delete_worker_fences: BTreeMap::new(),
            subject_create_recovery_fences: BTreeMap::new(),
            subject_release_operations: BTreeMap::new(),
            workdir_operations: BTreeMap::new(),
            workspace_owners: BTreeMap::new(),
            config_bundles: BTreeMap::new(),
            workspace_config_latest: BTreeMap::new(),
            workspace_config_fetch_gates: BTreeMap::new(),
            diagnostics: Vec::new(),
            next_event_subscription_id: 1,
            subscriptions: BTreeMap::new(),
            #[cfg(feature = "ws-server")]
            next_observation_sequence: 1,
            #[cfg(feature = "ws-server")]
            observation_events: VecDeque::new(),
            #[cfg(feature = "ws-server")]
            observation_tx: broadcast::channel(256).0,
        }
    }

    #[cfg(feature = "fs-store")]
    fn new_fs_backed(display_name: Option<String>, store: FsRuntimeStore) -> Self {
        Self {
            display_name,
            backend: RuntimeBackendKind::FsStore,
            runtime_identity: None,
            #[cfg(feature = "restore-checkpoints")]
            restore_checkpoint: None,
            persistence: RuntimePersistence::Fs(store),
            status: RuntimeStatus::Running,
            execution_backend: None,
            backend_resource_client: None,
            workspace_backend_resource_clients: BTreeMap::new(),
            #[cfg(feature = "fs-store")]
            next_diagnostic_id: 1,
            workers: BTreeMap::new(),
            unreconciled_worker_writes: Default::default(),
            #[cfg(test)]
            fail_next_observation_publication: false,
            subject_delete_worker_fences: BTreeMap::new(),
            subject_create_recovery_fences: BTreeMap::new(),
            subject_release_operations: BTreeMap::new(),
            workdir_operations: BTreeMap::new(),
            workspace_owners: BTreeMap::new(),
            config_bundles: BTreeMap::new(),
            workspace_config_latest: BTreeMap::new(),
            workspace_config_fetch_gates: BTreeMap::new(),
            diagnostics: Vec::new(),
            next_event_subscription_id: 1,
            subscriptions: BTreeMap::new(),
            #[cfg(feature = "ws-server")]
            next_observation_sequence: 1,
            #[cfg(feature = "ws-server")]
            observation_events: VecDeque::new(),
            #[cfg(feature = "ws-server")]
            observation_tx: broadcast::channel(256).0,
        }
    }

    #[cfg(feature = "fs-store")]
    fn from_persisted(
        persisted: PersistedRuntimeState,
        store: FsRuntimeStore,
    ) -> Result<Self, RuntimeError> {
        let mut workers = BTreeMap::new();
        let diagnostics = persisted.diagnostics;
        let next_diagnostic_id = persisted.next_diagnostic_id;
        for (worker_id, worker) in persisted.workers {
            let mut record = WorkerRecord::from_persisted(worker);
            // A prior active Controller is not live in this process. Keep
            // stopped observations stable; canonical rereads never rotate them.
            if record.status().is_active() && record.execution_bound {
                record.restore_guard.rotate();
            }
            workers.insert(worker_id, record);
        }

        Ok(Self {
            display_name: persisted.display_name,
            backend: RuntimeBackendKind::FsStore,
            runtime_identity: None,
            #[cfg(feature = "restore-checkpoints")]
            restore_checkpoint: None,
            persistence: RuntimePersistence::Fs(store),
            status: persisted.status,
            execution_backend: None,
            backend_resource_client: None,
            workspace_backend_resource_clients: BTreeMap::new(),
            next_diagnostic_id,
            workers,
            unreconciled_worker_writes: Default::default(),
            #[cfg(test)]
            fail_next_observation_publication: false,
            subject_delete_worker_fences: persisted.subject_delete_worker_fences,
            subject_create_recovery_fences: persisted.subject_create_recovery_fences,
            subject_release_operations: persisted
                .subject_releases
                .into_iter()
                .map(|(request, state)| {
                    (
                        (request.worker_id, request.operation_id.clone()),
                        (request, state),
                    )
                })
                .collect(),
            workdir_operations: BTreeMap::new(),
            config_bundles: BTreeMap::new(),
            workspace_config_latest: BTreeMap::new(),
            workspace_config_fetch_gates: BTreeMap::new(),
            workspace_owners: persisted.workspace_owners,
            diagnostics,
            next_event_subscription_id: 1,
            subscriptions: BTreeMap::new(),
            #[cfg(feature = "ws-server")]
            next_observation_sequence: 1,
            #[cfg(feature = "ws-server")]
            observation_events: VecDeque::new(),
            #[cfg(feature = "ws-server")]
            observation_tx: broadcast::channel(256).0,
        })
    }

    #[cfg(feature = "fs-store")]
    fn persisted_state(&self) -> PersistedRuntimeState {
        PersistedRuntimeState {
            subject_delete_worker_fences: self.subject_delete_worker_fences.clone(),
            subject_create_recovery_fences: self.subject_create_recovery_fences.clone(),
            subject_releases: self.subject_release_operations.values().cloned().collect(),
            display_name: self.display_name.clone(),
            status: self.status,
            next_diagnostic_id: self.next_diagnostic_id,
            workers: self
                .workers
                .iter()
                .map(|(worker_id, worker)| (worker_id.clone(), worker.persisted_record()))
                .collect(),
            workspace_owners: self.workspace_owners.clone(),
            diagnostics: self.diagnostics.clone(),
        }
    }

    #[cfg(feature = "fs-store")]
    fn fs_store(&self) -> Option<&FsRuntimeStore> {
        match &self.persistence {
            RuntimePersistence::Memory => None,
            RuntimePersistence::Fs(store) => Some(store),
        }
    }

    #[cfg(feature = "fs-store")]
    fn persist_runtime_snapshot(&self) -> Result<(), RuntimeError> {
        if let Some(store) = self.fs_store() {
            store.write_runtime_snapshot(&self.persisted_state())?;
        }
        Ok(())
    }

    fn preflight_stop_owner_growth(&self, worker: &WorkerRecord) -> Result<(), RuntimeError> {
        #[cfg(feature = "fs-store")]
        if let Some(store) = self.fs_store() {
            store.validate_worker_record_size(&worker.persisted_record())?;
            if let Some(pending) = worker.pending_stop() {
                // Reserve the receipt and any superseded Restore receipt too,
                // not merely the smaller pending admission representation.
                let (settled, _) = worker.stopped_candidate(pending.operation_id);
                store.validate_worker_record_size(&settled.persisted_record())?;
            }
        }
        let _ = worker;
        Ok(())
    }

    /// Unknown aggregate publication fences all later writes until canonical refresh.
    fn fence_worker_write_outcome(
        &mut self,
        worker_id: WorkerId,
        result: Result<(), RuntimeError>,
    ) -> Result<(), RuntimeError> {
        if matches!(&result, Err(RuntimeError::StoreCommitOutcomeUnknown { .. })) {
            self.unreconciled_worker_writes.insert(worker_id);
            if let Some(worker) = self.workers.get_mut(&worker_id) {
                if !worker.is_settled_inactive() {
                    worker.require_recovery();
                }
            }
        }
        result
    }

    fn persist_worker_record_with_fence(
        &mut self,
        worker: &WorkerRecord,
    ) -> Result<(), RuntimeError> {
        let result = self.persist_worker_record(worker);
        self.fence_worker_write_outcome(worker.worker_id, result)
    }

    /// An uncertain Restore write is resolved only from the locked canonical
    /// aggregate and a successful durability barrier, never a second blind write.
    fn persist_restore_worker_record(&mut self, worker: &WorkerRecord) -> Result<(), RuntimeError> {
        match self.persist_worker_record_with_fence(worker) {
            Err(error @ RuntimeError::StoreCommitOutcomeUnknown { .. }) => {
                if worker.has_pending_lifecycle_operation() {
                    let mut recovery = worker.clone();
                    recovery.require_recovery();
                    self.workers.insert(worker.worker_id, recovery);
                }
                #[cfg(feature = "fs-store")]
                if let RuntimePersistence::Fs(store) = &self.persistence {
                    match store.reconcile_worker_record(&worker.persisted_record()) {
                        Ok((observed, matches)) => {
                            self.apply_canonical_worker_record(observed)?;
                            if matches {
                                return Ok(());
                            }
                        }
                        Err(reconcile_error) => {
                            tracing::warn!(worker_id = %worker.worker_id, error = %reconcile_error,
                                "Restore aggregate remains uncertain after canonical reconciliation");
                        }
                    }
                }
                Err(error)
            }
            outcome => outcome,
        }
    }

    /// The create owner still holds the Worker operation lock and the exact
    /// failed publication candidate. Only a durable full-aggregate match can
    /// discharge its write fence; a different receipt, owner, Stop or attachment
    /// generation is not this creation. This does not authorize rollback: the
    /// caller retains its original error and separately requires scope shutdown.
    #[cfg(feature = "fs-store")]
    fn reconcile_failed_create_publication(&mut self, candidate: &WorkerRecord) {
        if let RuntimePersistence::Fs(store) = &self.persistence {
            match store.reconcile_worker_record(&candidate.persisted_record()) {
                Ok((observed, true)) => {
                    if let Err(error) = self.apply_canonical_worker_record(observed) {
                        tracing::warn!(worker_id = %candidate.worker_id, error = %error,
                            "Failed-create publication remains uncertain after canonical reconciliation");
                    }
                }
                Ok((_, false)) => {}
                Err(error) => {
                    tracing::warn!(worker_id = %candidate.worker_id, error = %error,
                        "Failed-create publication remains uncertain after canonical reconciliation");
                }
            }
        }
    }

    #[cfg(feature = "fs-store")]
    fn apply_canonical_worker_record(
        &mut self,
        observed: PersistedWorkerRecord,
    ) -> Result<(), RuntimeError> {
        let previous = self.worker(&observed.worker_ref)?;
        let mut current = WorkerRecord::from_persisted(observed);
        // Canonical authority replaces only the saved projection. A read is
        // neither process reconstruction nor evidence that a Controller closed.
        current.execution_reconstructed = previous.execution_reconstructed;
        current.retain_live_projection(previous);
        if previous.is_settled_inactive() && previous.restore_guard.execution_termination.is_some()
        {
            current.execution = WorkerExecutionState::Stopped;
            current.restore_guard.execution_termination =
                previous.restore_guard.execution_termination.clone();
        }
        let completed_restore_publication =
            previous.restore_operation().is_some() && current.active_execution().is_some();
        let worker_id = current.worker_id;
        self.unreconciled_worker_writes.remove(&worker_id);
        self.workers.insert(worker_id, current);
        if completed_restore_publication {
            // A durable terminal receipt can settle an uncertain write without
            // reentering finish_restore_receipt. Existing subscribers still need
            // the same owner-side handoff that a normal receipt commit publishes.
            self.publish_worker_upsert(worker_id)?;
        }
        Ok(())
    }

    fn refresh_uncertain_worker_write(
        &mut self,
        worker_ref: &WorkerRef,
    ) -> Result<(), RuntimeError> {
        if !self
            .unreconciled_worker_writes
            .contains(&worker_ref.worker_id)
        {
            return Ok(());
        }
        #[cfg(feature = "fs-store")]
        if let RuntimePersistence::Fs(store) = &self.persistence {
            let observed = store.read_durable_worker_record(worker_ref)?;
            return self.apply_canonical_worker_record(observed);
        }
        Err(RuntimeError::InvalidRequest(
            "Worker canonical write outcome remains unresolved".into(),
        ))
    }

    #[cfg(feature = "fs-store")]
    fn persist_worker_record(&self, worker: &WorkerRecord) -> Result<(), RuntimeError> {
        if self.unreconciled_worker_writes.contains(&worker.worker_id) {
            return Err(RuntimeError::InvalidRequest(
                "Worker canonical write outcome must be reconciled before another mutation".into(),
            ));
        }
        if let Some(store) = self.fs_store() {
            store.write_worker_record(&worker.persisted_record())?;
        }
        Ok(())
    }

    #[cfg(feature = "fs-store")]
    fn persist_worker(&mut self, worker_id: &WorkerId) -> Result<(), RuntimeError> {
        if self.fs_store().is_some() {
            let worker =
                self.workers
                    .get(worker_id)
                    .ok_or_else(|| RuntimeError::WorkerNotFound {
                        worker_id: *worker_id,
                    })?;
            let result = self.persist_worker_record(worker);
            self.fence_worker_write_outcome(*worker_id, result)?;
        }
        Ok(())
    }

    #[cfg(feature = "fs-store")]
    fn delete_worker_record(&self, worker_id: &WorkerId) -> Result<(), RuntimeError> {
        if self.unreconciled_worker_writes.contains(worker_id) {
            return Err(RuntimeError::InvalidRequest(
                "Worker canonical write outcome must be reconciled before removal".into(),
            ));
        }
        if let Some(store) = self.fs_store() {
            store.delete_worker_record(worker_id)?;
        }
        Ok(())
    }

    #[cfg(feature = "fs-store")]
    fn persist_workers(&mut self) -> Result<(), RuntimeError> {
        if self.fs_store().is_some() {
            let worker_ids = self.workers.keys().copied().collect::<Vec<_>>();
            for worker_id in worker_ids {
                self.persist_worker(&worker_id)?;
            }
        }
        Ok(())
    }

    #[cfg(not(feature = "fs-store"))]
    fn persist_runtime_snapshot(&self) -> Result<(), RuntimeError> {
        Ok(())
    }

    #[cfg(not(feature = "fs-store"))]
    fn persist_worker_record(&self, _worker: &WorkerRecord) -> Result<(), RuntimeError> {
        Ok(())
    }

    #[cfg(not(feature = "fs-store"))]
    fn persist_worker(&self, _worker_id: &WorkerId) -> Result<(), RuntimeError> {
        Ok(())
    }

    #[cfg(not(feature = "fs-store"))]
    fn delete_worker_record(&self, _worker_id: &WorkerId) -> Result<(), RuntimeError> {
        Ok(())
    }

    #[cfg(not(feature = "fs-store"))]
    fn persist_workers(&self) -> Result<(), RuntimeError> {
        Ok(())
    }

    fn ensure_running(&self) -> Result<(), RuntimeError> {
        if self.status == RuntimeStatus::Stopped {
            Err(RuntimeError::RuntimeStopped)
        } else {
            Ok(())
        }
    }

    fn check_config_bundle_ref(
        &self,
        reference: &ConfigBundleRef,
    ) -> Result<ConfigBundleAvailability, RuntimeError> {
        validate_config_bundle_ref(reference)?;
        let bundle = self.config_bundles.get(&reference.id).ok_or_else(|| {
            RuntimeError::ConfigBundleMissing {
                bundle_id: reference.id.clone(),
            }
        })?;
        if bundle.metadata.digest != reference.digest {
            return Err(RuntimeError::ConfigBundleDigestMismatch {
                bundle_id: reference.id.clone(),
                expected_digest: reference.digest.clone(),
                actual_digest: bundle.metadata.digest.clone(),
            });
        }
        Ok(ConfigBundleAvailability {
            reference: reference.clone(),
            summary: bundle.summary(),
        })
    }

    fn resolve_config_bundle_ref(
        &self,
        reference: Option<&ConfigBundleRef>,
    ) -> Result<Option<ConfigBundle>, RuntimeError> {
        let Some(reference) = reference else {
            return Ok(None);
        };
        self.check_config_bundle_ref(reference)?;
        Ok(self.config_bundles.get(&reference.id).cloned())
    }

    fn validate_worker_config_boundary(
        &self,
        _request: &CreateWorkerRequest,
    ) -> Result<(), RuntimeError> {
        Ok(())
    }

    fn ensure_subject_create_not_fenced(&self, worker_id: WorkerId) -> Result<(), RuntimeError> {
        if self.subject_create_recovery_fences.contains_key(&worker_id)
            || self.subject_delete_worker_fences.contains_key(&worker_id)
        {
            return Err(RuntimeError::InvalidRequest(
                "Subject create identity is irreversibly fenced".into(),
            ));
        }
        Ok(())
    }

    fn ensure_subject_not_reserved(
        &self,
        worker: &WorkerRef,
        allow_disconnected: bool,
    ) -> Result<(), RuntimeError> {
        if allow_disconnected
            && self
                .subject_delete_worker_fences
                .get(&worker.worker_id)
                .is_some_and(|fence| fence.response.is_some())
        {
            return Ok(());
        }
        #[cfg(feature = "fs-store")]
        if !allow_disconnected {
            self.ensure_worker_removal_not_frozen(worker.worker_id)?;
        }
        self.ensure_subject_create_not_fenced(worker.worker_id)?;
        use runtime_api::SubjectReleaseState as State;
        if self
            .subject_release_operations
            .iter()
            .any(|((id, _), (_, state))| {
                *id == worker.worker_id
                    && (*state == State::Reserved
                        || (!allow_disconnected && *state == State::Disconnected))
            })
        {
            return Err(RuntimeError::InvalidRequest(
                "Subject Controller is reserved for release or disconnected".into(),
            ));
        }
        Ok(())
    }

    fn ensure_worker_ref(&self, worker_ref: &WorkerRef) -> Result<(), RuntimeError> {
        if !self.workers.contains_key(&worker_ref.worker_id) {
            return Err(RuntimeError::WorkerNotFound {
                worker_id: worker_ref.worker_id,
            });
        }
        Ok(())
    }

    fn check_worker_read_scope(
        &mut self,
        worker_ref: &WorkerRef,
        scope: &RuntimeWorkspaceScope,
    ) -> Result<(), RuntimeError> {
        if !self
            .worker(worker_ref)?
            .belongs_to_workspace(&scope.workspace_id)
            || !self.ensure_workspace_owner(scope, false)?
        {
            return Err(RuntimeError::WorkerNotFound {
                worker_id: worker_ref.worker_id,
            });
        }
        Ok(())
    }

    fn ensure_workspace_owner(
        &mut self,
        scope: &RuntimeWorkspaceScope,
        claim_if_missing: bool,
    ) -> Result<bool, RuntimeError> {
        if scope.workspace_id.trim().is_empty() {
            return Err(RuntimeError::InvalidRequest(
                "Runtime auth workspace_id must not be empty".to_string(),
            ));
        }
        if scope.server_id.trim().is_empty() {
            return Err(RuntimeError::InvalidRequest(
                "Runtime auth server_id must not be empty".to_string(),
            ));
        }
        match self.workspace_owners.get(&scope.workspace_id) {
            Some(owner_server_id) if owner_server_id == &scope.server_id => Ok(true),
            Some(owner_server_id) => Err(RuntimeError::WorkspaceOwnerMismatch {
                workspace_id: scope.workspace_id.clone(),
                owner_server_id: owner_server_id.clone(),
                requester_server_id: scope.server_id.clone(),
            }),
            None if claim_if_missing => {
                self.workspace_owners
                    .insert(scope.workspace_id.clone(), scope.server_id.clone());
                Ok(true)
            }
            None => Ok(false),
        }
    }

    fn ensure_workspace_owner_for_existing_workers(
        &mut self,
        scope: &RuntimeWorkspaceScope,
    ) -> Result<bool, RuntimeError> {
        let has_workspace_worker = self
            .workers
            .values()
            .any(|worker| worker.belongs_to_workspace(&scope.workspace_id));
        self.ensure_workspace_owner(scope, has_workspace_worker)
    }

    fn forget_workspace_owner_if_unused(&mut self, workspace_id: &str) -> bool {
        if self
            .subject_delete_worker_fences
            .values()
            .any(|fence| fence.request.workspace_id == workspace_id)
        {
            return false;
        }
        if self
            .subject_create_recovery_fences
            .values()
            .any(|fence| fence.request.workspace_id == workspace_id)
        {
            return false;
        }
        if self
            .workers
            .values()
            .any(|worker| worker.belongs_to_workspace(workspace_id))
        {
            return false;
        }
        self.workspace_owners.remove(workspace_id).is_some()
    }

    fn worker(&self, worker_ref: &WorkerRef) -> Result<&WorkerRecord, RuntimeError> {
        self.ensure_worker_ref(worker_ref)?;
        self.workers
            .get(&worker_ref.worker_id)
            .ok_or_else(|| RuntimeError::WorkerNotFound {
                worker_id: worker_ref.worker_id,
            })
    }

    fn worker_mut(&mut self, worker_ref: &WorkerRef) -> Result<&mut WorkerRecord, RuntimeError> {
        self.ensure_worker_ref(worker_ref)?;
        self.workers
            .get_mut(&worker_ref.worker_id)
            .ok_or_else(|| RuntimeError::WorkerNotFound {
                worker_id: worker_ref.worker_id,
            })
    }

    fn subscription_snapshot(
        &self,
        scope: Option<&RuntimeWorkspaceScope>,
        selector: &EventSubscriptionSelector,
    ) -> Result<SubscriptionSnapshot, RuntimeError> {
        let workers = match selector {
            EventSubscriptionSelector::RuntimeWorkers => self
                .workers
                .values()
                .filter(|worker| {
                    scope.is_none_or(|scope| worker.belongs_to_workspace(&scope.workspace_id))
                })
                .map(|worker| self.subscription_worker(worker))
                .collect::<Result<Vec<_>, _>>()?,
            EventSubscriptionSelector::WorkerLifecycle { worker_ids } => {
                let mut selected = Vec::with_capacity(worker_ids.as_slice().len());
                for worker_id in worker_ids.as_slice() {
                    let runtime_worker_id = WorkerId::parse(worker_id.as_str()).ok_or_else(|| {
                        RuntimeError::InvalidRequest(format!(
                            "worker_lifecycle selector contains invalid Runtime Worker id {worker_id}"
                        ))
                    })?;
                    let worker = self.workers.get(&runtime_worker_id).ok_or(
                        RuntimeError::WorkerNotFound {
                            worker_id: runtime_worker_id,
                        },
                    )?;
                    if scope.is_some_and(|scope| !worker.belongs_to_workspace(&scope.workspace_id))
                    {
                        return Err(RuntimeError::WorkerNotFound {
                            worker_id: runtime_worker_id,
                        });
                    }
                    selected.push(self.subscription_worker(worker)?);
                }
                selected
            }
            EventSubscriptionSelector::WorkerProtocol { .. }
            | EventSubscriptionSelector::WorkspaceWorkers
            | EventSubscriptionSelector::UserNotifications
            | EventSubscriptionSelector::WorkspaceWorkdirs => {
                return Err(RuntimeError::InvalidRequest(
                    "selector is not produced by the Runtime lifecycle subscription".to_string(),
                ));
            }
        };
        Ok(SubscriptionSnapshot::Workers { workers })
    }

    fn subscription_worker(
        &self,
        worker: &WorkerRecord,
    ) -> Result<SubscriptionWorker, RuntimeError> {
        let worker_id = SubscriptionWorkerId::new(worker.worker_id.to_string())
            .map_err(subscription_validation_error)?;
        let workdir_attachments = worker
            .workdir_attachments
            .iter()
            .map(|attachment| {
                Ok(SubscriptionWorkerWorkdirAttachment {
                    alias: attachment.alias.to_string(),
                    repository_id: Some(attachment.working_directory.summary.repository_id.clone()),
                    repository_key: None,
                    working_directory_id: SubscriptionWorkdirId::new(
                        attachment
                            .working_directory
                            .summary
                            .working_directory_id
                            .clone(),
                    )
                    .map_err(subscription_validation_error)?,
                })
            })
            .collect::<Result<Vec<_>, RuntimeError>>()?;
        let profile = match &worker.profile {
            ProfileSelector::Builtin(name) | ProfileSelector::Named(name) => Some(name.clone()),
        };
        Ok(SubscriptionWorker {
            restore_observation_token: Some(worker.restore_guard.observation_token.clone()),
            worker_id,
            runtime_id: None,
            resource_key: None,
            availability: if worker.is_settled_inactive()
                || matches!(
                    worker.observation_state(),
                    crate::catalog::WorkerObservationState::Current { .. }
                ) {
                protocol::subscription::SubscriptionWorkerAvailability::Observed
            } else {
                protocol::subscription::SubscriptionWorkerAvailability::Unavailable
            },
            worker_state: worker.worker_state().clone(),
            state: subscription_worker_state(worker.status()),
            lifecycle: Some(worker.lifecycle()),
            has_running_internal_workers: worker
                .observation_execution()
                .is_some_and(|active| active.internal_workers.has_running_worker()),
            workspace_id: worker.workspace_id.clone(),
            display_name: worker.display_name.clone(),
            profile,
            job: None,
            workdir_attachments,
        })
    }

    fn publish_worker_upsert(&mut self, worker_id: WorkerId) -> Result<(), RuntimeError> {
        #[cfg(test)]
        if std::mem::take(&mut self.fail_next_observation_publication) {
            return Err(RuntimeError::InvalidRequest(
                "injected Worker observation publication failure".into(),
            ));
        }
        let worker = self
            .workers
            .get(&worker_id)
            .ok_or(RuntimeError::WorkerNotFound { worker_id })?;
        let workspace_id = worker.workspace_id.clone();
        let projected = self.subscription_worker(worker)?;
        let projected_worker_id = projected.worker_id.clone();
        self.deliver_worker_subscription_update(
            &projected_worker_id,
            workspace_id.as_deref(),
            RuntimeSubscriptionUpdate {
                payload: SubscriptionEventPayload::WorkerUpserted { worker: projected },
            },
        );
        Ok(())
    }

    fn publish_worker_removed(
        &mut self,
        worker_id: WorkerId,
        workspace_id: Option<&str>,
    ) -> Result<(), RuntimeError> {
        let worker_id = SubscriptionWorkerId::new(worker_id.to_string())
            .map_err(subscription_validation_error)?;
        self.deliver_worker_subscription_update(
            &worker_id,
            workspace_id,
            RuntimeSubscriptionUpdate {
                payload: SubscriptionEventPayload::WorkerRemoved {
                    worker_id: worker_id.clone(),
                    runtime_id: None,
                },
            },
        );
        Ok(())
    }

    fn deliver_worker_subscription_update(
        &mut self,
        worker_id: &SubscriptionWorkerId,
        workspace_id: Option<&str>,
        update: RuntimeSubscriptionUpdate,
    ) {
        let mut closed = Vec::new();
        for (subscription_id, sink) in &self.subscriptions {
            if sink
                .workspace_id
                .as_deref()
                .is_some_and(|expected| workspace_id != Some(expected))
            {
                continue;
            }
            let selected = match &sink.selector {
                EventSubscriptionSelector::RuntimeWorkers => true,
                EventSubscriptionSelector::WorkerLifecycle { worker_ids } => {
                    worker_ids.contains(worker_id)
                }
                EventSubscriptionSelector::WorkerProtocol { .. }
                | EventSubscriptionSelector::WorkspaceWorkers
                | EventSubscriptionSelector::UserNotifications
                | EventSubscriptionSelector::WorkspaceWorkdirs => false,
            };
            if !selected {
                continue;
            }
            match sink.sender.try_send(update.clone()) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(_)) => {
                    sink.lagged.store(true, Ordering::Release);
                    closed.push(*subscription_id);
                }
                Err(mpsc::error::TrySendError::Closed(_)) => closed.push(*subscription_id),
            }
        }
        for subscription_id in closed {
            self.subscriptions.remove(&subscription_id);
        }
    }

    fn ensure_workdir_not_removing(&self, id: &str) -> Result<(), RuntimeError> {
        if let Some(blocking @ WorkdirOperation::Cleanup) = self.workdir_operations.get(id) {
            return Err(workdir_operation_busy(id, "admit_use", blocking));
        }
        Ok(())
    }

    fn worker_id_for_workdir(&self, working_directory_id: &str) -> Option<WorkerId> {
        self.workers.values().find_map(|worker| {
            let has_status = worker.workdir_attachments.iter().any(|attachment| {
                attachment.working_directory.summary.working_directory_id == working_directory_id
            });
            let has_request = worker.request.as_ref().is_some_and(|request| {
                requested_workdir_ids(request).contains(&working_directory_id)
            });
            let has_logical = worker
                .logical_workdir_attachments
                .iter()
                .any(|attachment| attachment.working_directory_id == working_directory_id);
            let has_preparation = worker
                .restore_guard
                .active_request_id
                .as_ref()
                .and_then(|id| worker.restore_guard.owners.get(id))
                .filter(|owner| owner.receipt.is_none())
                .and_then(|owner| owner.request.preparation.as_ref())
                .is_some_and(|preparation| {
                    preparation_workdir_ids(preparation, self.runtime_identity.as_deref())
                        .contains(&working_directory_id)
                });
            (has_status || has_request || has_logical || has_preparation)
                .then_some(worker.worker_id)
        })
    }

    fn record_worker_delete_persistence_failure(&mut self, worker_ref: &WorkerRef) {
        debug_assert!(
            WORKER_DELETE_FAILURE_DIAGNOSTIC_MESSAGE.len()
                <= WORKER_DELETE_FAILURE_MESSAGE_MAX_BYTES
        );
        if self.diagnostics.iter().any(|diagnostic| {
            diagnostic.code == WORKER_DELETE_FAILURE_DIAGNOSTIC_CODE
                && diagnostic.worker_ref.as_ref() == Some(worker_ref)
        }) {
            return;
        }
        #[cfg(feature = "fs-store")]
        let diagnostic_id = {
            let diagnostic_id = self.next_diagnostic_id;
            self.next_diagnostic_id = self.next_diagnostic_id.saturating_add(1);
            diagnostic_id
        };
        #[cfg(not(feature = "fs-store"))]
        let diagnostic_id = self
            .diagnostics
            .iter()
            .map(|diagnostic| diagnostic.id)
            .max()
            .unwrap_or(0)
            .saturating_add(1);
        self.diagnostics.push(RuntimeDiagnostic {
            id: diagnostic_id,
            code: WORKER_DELETE_FAILURE_DIAGNOSTIC_CODE.to_string(),
            severity: DiagnosticSeverity::Error,
            message: WORKER_DELETE_FAILURE_DIAGNOSTIC_MESSAGE.to_string(),
            worker_ref: Some(worker_ref.clone()),
        });
    }

    #[cfg(feature = "fs-store")]
    fn record_restore_failure(
        &mut self,
        worker_ref: &WorkerRef,
        result: &WorkerExecutionResult,
        receipt: &RuntimeWorkerRestoreResult,
    ) -> Result<(), RuntimeError> {
        let message = sanitize_worker_restore_failure_message(&result.message_or_default());
        let diagnostic_id = self.next_diagnostic_id;
        let workspace_id = self
            .workers
            .get(&worker_ref.worker_id)
            .and_then(|worker| worker.workspace_id.clone())
            .unwrap_or_else(|| "<unscoped>".to_string());
        let mut candidate = self.worker(worker_ref)?.clone();
        candidate.ensure_restore_rollback_allowed()?;

        candidate.execution_bound = false;
        candidate.restore_guard.finish(receipt.clone());
        candidate.settle_stopped();
        candidate.restore_guard.rotate();

        self.persist_worker_record_with_fence(&candidate)?;

        self.next_diagnostic_id += 1;
        eprintln!(
            "yoi-runtime: Worker execution restore failed: diagnostic_id={diagnostic_id} runtime_id={} workspace_id={workspace_id} worker_id={} operation={:?} outcome={:?}: {message}",
            self.runtime_identity.as_deref().unwrap_or("<unbound>"),
            worker_ref.worker_id,
            result.operation,
            result.outcome,
        );
        self.diagnostics.push(RuntimeDiagnostic {
            id: diagnostic_id,
            severity: DiagnosticSeverity::Warning,
            code: "worker_execution_restore_failed".to_string(),
            message: format!(
                "worker {} execution restore failed: {message}",
                worker_ref.worker_id
            ),
            worker_ref: Some(worker_ref.clone()),
        });
        self.workers.insert(worker_ref.worker_id, candidate);
        self.persist_runtime_snapshot()?;
        self.publish_worker_upsert(worker_ref.worker_id)?;
        Ok(())
    }

    #[cfg(feature = "ws-server")]
    fn validate_worker_observation_cursor(
        &self,
        worker_ref: &WorkerRef,
        cursor: WorkerObservationCursor,
    ) -> Result<(), RuntimeError> {
        if let Some(first) = self
            .observation_events
            .iter()
            .find(|event| &event.worker_ref == worker_ref)
        {
            if cursor.sequence != 0 && cursor.sequence < first.sequence {
                return Err(RuntimeError::InvalidRequest(format!(
                    "worker observation cursor {} is expired for worker {}",
                    cursor.encode(),
                    worker_ref.worker_id
                )));
            }
        }
        if cursor.sequence >= self.next_observation_sequence {
            return Err(RuntimeError::InvalidRequest(format!(
                "worker observation cursor {} is unknown for worker {}",
                cursor.encode(),
                worker_ref.worker_id
            )));
        }
        Ok(())
    }

    #[cfg(feature = "ws-server")]
    fn push_worker_observation_event(
        &mut self,
        worker_ref: WorkerRef,
        payload: protocol::Event,
    ) -> WorkerObservationEvent {
        const MAX_OBSERVATION_BACKLOG: usize = 1024;

        let sequence = self.next_observation_sequence;
        self.next_observation_sequence += 1;
        let event = WorkerObservationEvent::new(sequence, worker_ref, payload);
        self.observation_events.push_back(event.clone());
        while self.observation_events.len() > MAX_OBSERVATION_BACKLOG {
            self.observation_events.pop_front();
        }
        let _ = self.observation_tx.send(event.clone());
        event
    }

    fn internal_worker_snapshot_statuses(
        activity: &mut InternalWorkerActivityProjection,
        snapshot: &protocol::InternalWorkerSnapshot,
    ) {
        Self::internal_worker_snapshot_observations(activity, snapshot, false);
    }

    fn internal_worker_snapshot_observations(
        activity: &mut InternalWorkerActivityProjection,
        snapshot: &protocol::InternalWorkerSnapshot,
        ancestor_unavailable: bool,
    ) {
        let unavailable = ancestor_unavailable || snapshot.state.is_none();
        activity.workers.insert(
            snapshot.worker.session_id.clone(),
            InternalWorkerActivity {
                observation_unavailable: unavailable,
                snapshot: if unavailable {
                    None
                } else {
                    snapshot.state.clone()
                },
                state_sequence: snapshot.state.as_ref().map(|state| state.state_sequence),
                parent_session_id: snapshot.worker.parent_session_id.clone(),
            },
        );
        for child in &snapshot.internal_workers {
            Self::internal_worker_snapshot_observations(activity, child, unavailable);
        }
    }

    fn internal_worker_subtree_ids(
        activity: &InternalWorkerActivityProjection,
        root_session_id: &str,
    ) -> Vec<String> {
        let mut subtree = vec![root_session_id.to_string()];
        let mut index = 0;
        while index < subtree.len() {
            let parent_session_id = subtree[index].clone();
            for (session_id, worker) in &activity.workers {
                if worker.parent_session_id.as_deref() == Some(parent_session_id.as_str())
                    && !subtree.contains(session_id)
                {
                    subtree.push(session_id.clone());
                }
            }
            for (session_id, worker) in &activity.removed_workers {
                if worker.parent_session_id.as_deref() == Some(parent_session_id.as_str())
                    && !subtree.contains(session_id)
                {
                    subtree.push(session_id.clone());
                }
            }
            index += 1;
        }
        subtree
    }

    fn clear_internal_worker_subtree(
        activity: &mut InternalWorkerActivityProjection,
        root_session_id: &str,
    ) {
        for session_id in Self::internal_worker_subtree_ids(activity, root_session_id) {
            activity.workers.remove(&session_id);
            activity.removed_workers.remove(&session_id);
        }
    }

    fn remove_internal_worker_subtree(
        activity: &mut InternalWorkerActivityProjection,
        worker: &protocol::InternalWorkerRef,
    ) {
        for session_id in Self::internal_worker_subtree_ids(activity, &worker.session_id) {
            let active = activity.workers.remove(&session_id);
            let removed = activity.removed_workers.remove(&session_id);
            let parent_session_id = if session_id == worker.session_id {
                worker.parent_session_id.clone()
            } else if let Some(active) = active {
                active.parent_session_id
            } else if let Some(removed) = removed {
                removed.parent_session_id
            } else {
                continue;
            };
            activity.removed_workers.insert(
                session_id,
                RemovedInternalWorkerActivity { parent_session_id },
            );
        }
    }

    fn touch_internal_worker_activity(
        activity: &mut InternalWorkerActivityProjection,
        worker: &protocol::InternalWorkerRef,
    ) {
        activity
            .workers
            .entry(worker.session_id.clone())
            .and_modify(|activity| activity.parent_session_id = worker.parent_session_id.clone())
            .or_insert_with(|| InternalWorkerActivity {
                observation_unavailable: false,
                snapshot: None,
                state_sequence: None,
                parent_session_id: worker.parent_session_id.clone(),
            });
    }

    fn invalidate_internal_worker_observation(
        activity: &mut InternalWorkerActivityProjection,
        worker: &protocol::InternalWorkerRef,
    ) {
        Self::touch_internal_worker_activity(activity, worker);
        for session in Self::internal_worker_subtree_ids(activity, &worker.session_id) {
            if let Some(current) = activity.workers.get_mut(&session) {
                current.observation_unavailable = true;
                current.snapshot = None;
            }
        }
    }

    fn project_internal_worker_event(
        activity: &mut InternalWorkerActivityProjection,
        worker: &protocol::InternalWorkerRef,
        event: &protocol::Event,
    ) {
        if activity.removed_workers.contains_key(&worker.session_id)
            || activity
                .workers
                .get(&worker.session_id)
                .is_some_and(|state| state.observation_unavailable)
        {
            return;
        }
        match event {
            protocol::Event::Shutdown => {
                Self::invalidate_internal_worker_observation(activity, worker)
            }
            protocol::Event::InternalWorkerObservationUnavailable { worker: child } => {
                Self::invalidate_internal_worker_observation(activity, child)
            }
            protocol::Event::Snapshot {
                state,
                internal_workers,
                ..
            } => {
                let previous = activity.clone();
                Self::clear_internal_worker_subtree(activity, &worker.session_id);
                activity.workers.insert(
                    worker.session_id.clone(),
                    InternalWorkerActivity {
                        observation_unavailable: false,
                        snapshot: Some(state.clone()),
                        state_sequence: Some(state.state_sequence),
                        parent_session_id: worker.parent_session_id.clone(),
                    },
                );
                for child in internal_workers {
                    Self::internal_worker_snapshot_statuses(activity, child);
                }
                Self::retain_newer_internal_states(activity, &previous);
            }
            protocol::Event::InternalWorker {
                worker: nested_worker,
                event,
            } => {
                Self::touch_internal_worker_activity(activity, worker);
                Self::project_internal_worker_event(activity, nested_worker, event);
            }
            protocol::Event::InternalWorkerRemoved {
                worker: removed_worker,
            } => {
                Self::touch_internal_worker_activity(activity, worker);
                Self::remove_internal_worker_subtree(activity, removed_worker);
            }
            protocol::Event::WorkerState { snapshot } => {
                if let Some(old) = activity.workers.get(&worker.session_id) {
                    if old
                        .state_sequence
                        .is_some_and(|sequence| sequence > snapshot.state_sequence)
                    {
                        return;
                    }
                }
                activity.workers.insert(
                    worker.session_id.clone(),
                    InternalWorkerActivity {
                        observation_unavailable: false,
                        snapshot: Some(snapshot.clone()),
                        state_sequence: Some(snapshot.state_sequence),
                        parent_session_id: worker.parent_session_id.clone(),
                    },
                );
            }
            _ => Self::touch_internal_worker_activity(activity, worker),
        }
    }

    fn retain_newer_internal_states(
        activity: &mut InternalWorkerActivityProjection,
        previous: &InternalWorkerActivityProjection,
    ) {
        for (session, current) in &mut activity.workers {
            if let Some(old) = previous.workers.get(session) {
                if current.observation_unavailable {
                    current.state_sequence = current.state_sequence.max(old.state_sequence);
                }
            }
            if let Some(old) = previous.workers.get(session)
                && let (Some(old_sequence), Some(current_sequence)) =
                    (old.state_sequence, current.state_sequence)
                && old_sequence > current_sequence
            {
                if !current.observation_unavailable {
                    current.snapshot = old.snapshot.clone();
                    current.observation_unavailable = old.observation_unavailable;
                }
                current.state_sequence = old.state_sequence;
            }
        }
    }

    // The public payload and the activity projection must observe the same child
    // high-water marks. A parent's sequence cannot order its independent children.
    fn reconcile_internal_snapshot(
        activity: &InternalWorkerActivityProjection,
        snapshot: &mut protocol::InternalWorkerSnapshot,
    ) {
        if let Some(incoming) = &snapshot.state
            && let Some(previous) = activity.workers.get(&snapshot.worker.session_id)
            && previous
                .state_sequence
                .is_some_and(|sequence| sequence > incoming.state_sequence)
        {
            snapshot.state = previous.snapshot.clone();
        }
        if let Some(state) = &snapshot.state {
            snapshot.status = state.catalog_status();
        }
        for child in &mut snapshot.internal_workers {
            Self::reconcile_internal_snapshot(activity, child);
        }
    }

    fn reconcile_internal_payload(
        activity: &InternalWorkerActivityProjection,
        payload: &mut protocol::Event,
    ) {
        match payload {
            protocol::Event::Snapshot {
                internal_workers, ..
            } => {
                for child in internal_workers {
                    Self::reconcile_internal_snapshot(activity, child);
                }
            }
            protocol::Event::InternalWorker { worker, event } => {
                if activity.removed_workers.contains_key(&worker.session_id)
                    || activity
                        .workers
                        .get(&worker.session_id)
                        .is_some_and(|previous| previous.observation_unavailable)
                {
                    // Queued events cannot recover a closed child stream. Only a
                    // paired ancestor snapshot may reopen it at its high-water mark.
                    *payload = protocol::Event::InternalWorkerObservationUnavailable {
                        worker: worker.clone(),
                    };
                    return;
                }
                if let protocol::Event::WorkerState { snapshot }
                | protocol::Event::Snapshot {
                    state: snapshot, ..
                } = &mut **event
                    && let Some(previous) = activity.workers.get(&worker.session_id)
                    && let Some(latest) = &previous.snapshot
                    && latest.state_sequence > snapshot.state_sequence
                {
                    *snapshot = latest.clone();
                }
                Self::reconcile_internal_payload(activity, event);
            }
            _ => {}
        }
    }

    fn update_internal_worker_activity(
        activity: &mut InternalWorkerActivityProjection,
        event: &protocol::Event,
    ) -> bool {
        let was_running = activity.has_running_worker();
        match event {
            protocol::Event::InternalWorkerObservationUnavailable { worker } => {
                Self::invalidate_internal_worker_observation(activity, worker)
            }
            protocol::Event::Snapshot {
                internal_workers, ..
            } => {
                let previous = activity.clone();
                activity.clear();
                for child in internal_workers {
                    Self::internal_worker_snapshot_statuses(activity, child);
                }
                Self::retain_newer_internal_states(activity, &previous);
            }
            protocol::Event::InternalWorker { worker, event } => {
                Self::project_internal_worker_event(activity, worker, event);
            }
            protocol::Event::InternalWorkerRemoved { worker } => {
                Self::remove_internal_worker_subtree(activity, worker);
            }
            _ => {}
        }
        was_running != activity.has_running_worker()
    }

    fn project_internal_worker_activity(
        &mut self,
        worker_ref: &WorkerRef,
        event: &protocol::Event,
    ) -> bool {
        let Some(worker) = self.workers.get_mut(&worker_ref.worker_id) else {
            return false;
        };
        worker
            .observation_activity_mut()
            .is_some_and(|activity| Self::update_internal_worker_activity(activity, event))
    }

    fn commit_response_snapshot(
        &mut self,
        worker_ref: &WorkerRef,
        snapshot: &protocol::WorkerStateSnapshot,
    ) -> Result<(), RuntimeError> {
        self.refresh_uncertain_worker_write(worker_ref)?;
        let current = self.worker(worker_ref)?;
        let active =
            current
                .active_execution()
                .ok_or_else(|| RuntimeError::WorkerExecutionUnavailable {
                    worker_id: worker_ref.worker_id,
                    message: "response snapshot has no current Active execution".into(),
                })?;
        if snapshot.state_sequence == active.snapshot.state_sequence && snapshot != &active.snapshot
        {
            return Err(RuntimeError::InvalidRequest(
                "conflicting Worker response source sequence".into(),
            ));
        }
        let was_valid = active.observation_valid;
        let mut candidate = current.clone();
        if !candidate.apply_worker_state(snapshot) {
            return Ok(());
        }
        // A response observes this endpoint, but cannot repair a disconnected live tail.
        if !was_valid {
            candidate.invalidate_observation();
        }
        let durable = candidate.restore_guard.observation_token
            != current.restore_guard.observation_token
            || candidate.last_finished_submission_request_id
                != current.last_finished_submission_request_id;
        if durable {
            if let Err(error) = self.persist_worker_record_with_fence(&candidate) {
                self.worker_mut(worker_ref)?.invalidate_observation();
                if let Err(publication) = self.publish_worker_upsert(worker_ref.worker_id) {
                    tracing::error!(%publication, "failed response observation could not be published unavailable");
                }
                return Err(error);
            }
        }
        self.workers.insert(worker_ref.worker_id, candidate);
        if let Err(error) = self.publish_worker_upsert(worker_ref.worker_id) {
            self.worker_mut(worker_ref)?.invalidate_observation();
            if let Err(publication) = self.publish_worker_upsert(worker_ref.worker_id) {
                tracing::error!(%publication, "response publication failure remains unavailable");
            }
            return Err(error);
        }
        Ok(())
    }

    #[cfg(feature = "ws-server")]
    fn invalidate_owned_observation(
        &mut self,
        worker_ref: &WorkerRef,
        owner: WorkerLifecycleOperationId,
        message: &str,
    ) -> Result<(), RuntimeError> {
        let worker = self.worker_mut(worker_ref)?;
        if !worker.owns_observation_context(owner) {
            return Err(RuntimeError::WorkerExecutionUnavailable {
                worker_id: worker_ref.worker_id,
                message: "observation owner is no longer current".into(),
            });
        }
        worker.invalidate_observation();
        tracing::warn!(worker_id = %worker_ref.worker_id, %owner, %message,
            "Worker observation invalidated; an owner snapshot is required");
        self.publish_worker_upsert(worker_ref.worker_id)?;
        self.push_worker_observation_event(
            worker_ref.clone(),
            protocol::Event::Error {
                code: protocol::ErrorCode::Internal,
                message: "Worker observation is unavailable; obtain a fresh snapshot".into(),
            },
        );
        Ok(())
    }

    #[cfg(feature = "ws-server")]
    fn publish_owned_observation(
        &mut self,
        worker_ref: &WorkerRef,
        owner: WorkerLifecycleOperationId,
        mut payload: protocol::Event,
    ) -> Result<WorkerObservationEvent, RuntimeError> {
        self.refresh_uncertain_worker_write(worker_ref)?;
        let current = self.worker(worker_ref)?;
        if !current.accepts_observation_owner(owner) {
            return Err(RuntimeError::WorkerExecutionUnavailable {
                worker_id: worker_ref.worker_id,
                message: "observation owner is no longer current".into(),
            });
        }
        let mut candidate = current.clone();
        let incoming = match &mut payload {
            protocol::Event::WorkerState { snapshot }
            | protocol::Event::Snapshot {
                state: snapshot, ..
            } => Some(snapshot),
            _ => None,
        };
        if let Some(incoming) = incoming {
            if let Some(active) = current.observation_execution() {
                if incoming.state_sequence == active.snapshot.state_sequence
                    && incoming != &active.snapshot
                {
                    let error = RuntimeError::InvalidRequest(
                        "conflicting Worker state source sequence".into(),
                    );
                    if let Err(invalidation) = self.invalidate_owned_observation(
                        worker_ref,
                        owner,
                        "conflicting source sequence",
                    ) {
                        tracing::error!(%invalidation, "conflicting observation could not be invalidated");
                    }
                    return Err(error);
                }
                // Full snapshots retain non-state content, but their state uses the same
                // source sequence as live events and command responses.
                if incoming.state_sequence < active.snapshot.state_sequence {
                    *incoming = active.snapshot.clone();
                }
            }
            candidate.apply_owned_observation(incoming);
        }
        if let Some(activity) = candidate.observation_activity_mut() {
            Self::reconcile_internal_payload(activity, &mut payload);
        }
        let activity_changed = candidate
            .observation_activity_mut()
            .is_some_and(|activity| Self::update_internal_worker_activity(activity, &payload));
        let change = WorkerObservationChange {
            projection: candidate.worker_state() != current.worker_state() || activity_changed,
            durable: candidate.restore_guard.observation_token
                != current.restore_guard.observation_token
                || candidate.last_finished_submission_request_id
                    != current.last_finished_submission_request_id,
        };
        if change.durable {
            if let Err(error) = self.persist_worker_record_with_fence(&candidate) {
                // Preserve the original candidate outside memory until canonical refresh
                // discharges an unknown-outcome fence. Never publish its durable facts.
                if let Err(invalidation) = self.invalidate_owned_observation(
                    worker_ref,
                    owner,
                    "durable state commit failed",
                ) {
                    tracing::error!(%invalidation, "failed durable observation could not be invalidated");
                }
                return Err(error);
            }
        }
        self.workers.insert(worker_ref.worker_id, candidate);
        if change.projection || change.durable {
            if let Err(error) = self.publish_worker_upsert(worker_ref.worker_id) {
                if let Err(invalidation) =
                    self.invalidate_owned_observation(worker_ref, owner, "state publication failed")
                {
                    tracing::error!(%invalidation, "failed observation publication could not be invalidated");
                }
                return Err(error);
            }
        }
        Ok(self.push_worker_observation_event(worker_ref.clone(), payload))
    }

    fn project_protocol_event_to_worker_state(
        &mut self,
        worker_ref: &WorkerRef,
        event: &protocol::Event,
    ) -> bool {
        let Some(worker) = self.workers.get_mut(&worker_ref.worker_id) else {
            return false;
        };
        let incoming = match event {
            protocol::Event::WorkerState { snapshot }
            | protocol::Event::Snapshot {
                state: snapshot, ..
            } => snapshot,
            _ => return false,
        };
        worker.apply_owned_observation(incoming)
    }
}

#[derive(Debug, Clone, Copy)]
struct WorkerObservationChange {
    projection: bool,
    durable: bool,
}

#[derive(Debug, Clone)]
struct InternalWorkerActivity {
    observation_unavailable: bool,
    snapshot: Option<protocol::WorkerStateSnapshot>,
    state_sequence: Option<u64>,
    parent_session_id: Option<String>,
}

#[derive(Debug, Clone)]
struct RemovedInternalWorkerActivity {
    parent_session_id: Option<String>,
}

#[derive(Debug, Default, Clone)]
struct InternalWorkerActivityProjection {
    workers: BTreeMap<String, InternalWorkerActivity>,
    removed_workers: BTreeMap<String, RemovedInternalWorkerActivity>,
}

impl InternalWorkerActivityProjection {
    fn clear(&mut self) {
        self.workers.clear();
        self.removed_workers.clear();
    }

    fn has_running_worker(&self) -> bool {
        self.workers.values().any(|worker| {
            worker.snapshot.as_ref().is_some_and(|snapshot| {
                snapshot.catalog_status() == protocol::WorkerStatus::Running
            })
        })
    }
}

/// A durable decision is separate from both admission and a live Controller.
/// Legacy pending operations lack sufficient evidence to choose either branch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RestoreCommitFact {
    NotCommitted,
    Committed,
    LegacyUnknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PendingWorkerRestore {
    operation_id: WorkerLifecycleOperationId,
    mode: WorkerRestoreMode,
    commit: RestoreCommitFact,
    // False proves Runtime never granted this operation authority to repair
    // canonical source before its decision. True includes legacy uncertainty.
    source_repair_possible: bool,
    last_settled_status: WorkerStatus,
}

enum StopAdmission {
    Pending(WorkerLifecycleOperationId),
    Stopped(WorkerLifecycleAck),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PendingWorkerStop {
    operation_id: WorkerLifecycleOperationId,
    last_settled_status: WorkerStatus,
}

fn validate_stop_intent(
    request: &runtime_api::WorkerLifecycleRequest,
) -> Result<Option<&runtime_api::WorkerStopIntent>, RuntimeError> {
    if let Some(intent) = &request.stop_intent
        && (intent.request_id.trim().is_empty()
            || intent.request_id.len() > 512
            || intent.expected_observation_token.is_empty()
            || intent.expected_observation_token.len() > 256)
    {
        return Err(RuntimeError::InvalidRequest(
            "Stop requires a nonempty request_id (max 512 bytes) and expected_observation_token (max 256 bytes)".into(),
        ));
    }
    Ok(request.stop_intent.as_ref())
}

/// Historical request result, never authority to resume a Stop. A missing receipt
/// records an interrupted request, not evidence about execution termination.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct StopRequestResult {
    request: runtime_api::WorkerLifecycleRequest,
    receipt: Option<WorkerLifecycleAck>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    failure: Option<RuntimeControlCause>,
}

impl StopRequestResult {
    fn ensure_request(
        &self,
        worker_ref: &WorkerRef,
        request: &runtime_api::WorkerLifecycleRequest,
    ) -> Result<(), RuntimeError> {
        if self.request != *request {
            return Err(RuntimeError::StopRequestConflict {
                worker_id: worker_ref.worker_id,
            });
        }
        Ok(())
    }
}

/// Durable Restore admission/replay metadata. Never discard receipts on stop.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct RestoreRequestOwner {
    fingerprint: String,
    operation_id: WorkerLifecycleOperationId,
    request: runtime_api::WorkerRestoreRequest,
    // This is the admission comparison input, not a second attachment authority.
    // Without it an old preparation could hide a later canonical revocation.
    // Older owners lacking this fact cannot safely reapply attachment overrides.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    workdir_attachment_preparation_base: Option<Vec<LogicalWorkdirAttachment>>,
    preparation_applied: bool,
    #[serde(default)]
    execution_started: bool,
    receipt: Option<RuntimeWorkerRestoreResult>,
}

impl RestoreRequestOwner {
    fn validate_workdir_preparation_authority(
        &self,
        worker: &WorkerRecord,
    ) -> Result<(), RuntimeError> {
        if !self.preparation_applied
            && self
                .request
                .preparation
                .as_ref()
                .is_some_and(|preparation| preparation.workdir_attachments.is_some())
            && self.workdir_attachment_preparation_base.as_ref()
                != Some(&worker.logical_workdir_attachments)
        {
            return Err(RuntimeError::InvalidRequest(
                "current Worker authority differs from admitted Restore attachment preparation"
                    .into(),
            ));
        }
        Ok(())
    }

    fn prepared_worker_record(&self, worker: &WorkerRecord) -> Result<WorkerRecord, RuntimeError> {
        if self.preparation_applied {
            return Ok(worker.clone());
        }
        self.validate_workdir_preparation_authority(worker)?;
        worker.prepared_restore_record(self.request.preparation.as_ref())
    }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RestoreGuard {
    observation_token: String,
    active_request_id: Option<String>,
    owners: BTreeMap<String, RestoreRequestOwner>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    stop_results: BTreeMap<String, StopRequestResult>,
    // Explicit stop intent survives restart without preserving a function call.
    #[serde(default)]
    automatic_restore_suppressed: bool,
    // Committed Stop events are historical facts, not an alternative current
    // execution state. Recorded by the same canonical stop commit, including
    // internal stops that have no public request owner. Older stops are not invented.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    completed_stop_facts: BTreeMap<String, runtime_api::WorkerStoppedFact>,
    // Original execution-owner evidence, independent of lifecycle/cleanup success.
    // Older aggregates lack it; neither migration nor a stopped status creates it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    execution_termination: Option<crate::execution::WorkerExecutionTermination>,
}

impl Default for RestoreGuard {
    fn default() -> Self {
        Self {
            observation_token: uuid::Uuid::now_v7().to_string(),
            active_request_id: None,
            owners: BTreeMap::new(),
            stop_results: BTreeMap::new(),
            automatic_restore_suppressed: false,
            completed_stop_facts: BTreeMap::new(),
            execution_termination: None,
        }
    }
}

#[cfg(feature = "fs-store")]
pub(crate) struct RestoreLifecycleEvidence {
    pub(crate) operation_id: WorkerLifecycleOperationId,
    pub(crate) receipt_stored: bool,
    pub(crate) execution_started: bool,
}

impl RestoreGuard {
    pub(crate) fn automatic_restore_suppressed(&self) -> bool {
        self.automatic_restore_suppressed
    }

    #[cfg(feature = "fs-store")]
    pub(crate) fn historical_termination(
        &self,
    ) -> Option<&crate::execution::WorkerExecutionTermination> {
        self.execution_termination.as_ref()
    }

    #[cfg(feature = "fs-store")]
    pub(crate) fn active_lifecycle_evidence(
        &self,
    ) -> Result<Option<RestoreLifecycleEvidence>, RuntimeError> {
        let Some(id) = &self.active_request_id else {
            return Ok(None);
        };
        let owner = self
            .owners
            .get(id)
            .filter(|owner| owner.request.request_id == *id)
            .ok_or_else(|| {
                RuntimeError::InvalidRequest("invalid active Restore admission owner".into())
            })?;
        Ok(Some(RestoreLifecycleEvidence {
            operation_id: owner.operation_id,
            receipt_stored: owner.receipt.is_some(),
            execution_started: owner.execution_started,
        }))
    }

    pub(crate) fn pending_preparation(
        &self,
        operation_id: WorkerLifecycleOperationId,
    ) -> Option<&runtime_api::WorkerRestorePreparation> {
        let id = self.active_request_id.as_ref()?;
        let owner = self.owners.get(id)?;
        if owner.operation_id != operation_id
            || owner.receipt.is_some()
            || owner.request.request_id != *id
        {
            return None;
        }
        owner.request.preparation.as_ref()
    }

    fn rotate(&mut self) {
        self.observation_token = uuid::Uuid::now_v7().to_string();
    }

    fn finish(&mut self, result: RuntimeWorkerRestoreResult) {
        if let Some(id) = self.active_request_id.take()
            && let Some(owner) = self.owners.get_mut(&id)
        {
            if owner.receipt.is_none() {
                owner.receipt = Some(result);
            }
        }
    }
}

#[derive(Debug, Clone)]
struct WorkerRecord {
    cancel_results: BTreeMap<String, CancelRequestResult>,
    workdir_attachments_guard: WorkdirAttachmentsGuard,
    restore_guard: RestoreGuard,
    worker_ref: WorkerRef,
    worker_id: WorkerId,
    execution: WorkerExecutionState,
    last_finished_submission_request_id: Option<String>,
    execution_reconstructed: bool,
    workspace_id: Option<String>,
    profile: ProfileSelector,
    display_name: Option<String>,
    profile_source: ProfileSourceArchiveRef,
    config_bundle: Option<ConfigBundleRef>,
    request: Option<CreateWorkerRequest>,
    created_at_ms: Option<u64>,
    execution_bound: bool,
    workdir_attachments: Vec<crate::catalog::WorkingDirectoryAttachmentStatus>,
    logical_workdir_attachments: Vec<LogicalWorkdirAttachment>,
}

impl WorkerRecord {
    fn retain_stop_termination(
        &mut self,
        operation_id: WorkerLifecycleOperationId,
        termination: crate::execution::WorkerExecutionTermination,
    ) -> Result<(), RuntimeError> {
        if self
            .pending_stop()
            .is_none_or(|pending| pending.operation_id != operation_id)
            || !termination.confirms_scope_shutdown(&self.worker_ref, operation_id)
            || self
                .stop_termination()
                .is_some_and(|saved| saved != &termination)
        {
            return Err(RuntimeError::InvalidRequest(
                "scope termination differs from the canonical Stop operation".into(),
            ));
        }
        self.stop_operation_mut()
            .expect("validated Stop owner")
            .progress = StopProgress::ScopeTerminated(termination);
        Ok(())
    }

    // Pure projection shared by terminal commit and stop-owner capacity preflight.
    // Resource cleanup is deliberately outside this method.
    fn stopped_candidate(
        &self,
        operation_id: WorkerLifecycleOperationId,
    ) -> (Self, WorkerLifecycleAck) {
        let mut candidate = self.clone();
        let restore_receipt =
            RuntimeWorkerRestoreResult::superseded_by_stop(candidate.pending_restore());
        #[cfg(feature = "fs-store")]
        let restore_receipt = if candidate
            .stop_operation()
            .and_then(|stop| stop.restore_finalization.as_ref())
            .is_some_and(|finalization| {
                finalization.evidence == RestoreFinalizationEvidence::LegacyAggregatePublished
            }) {
            RuntimeWorkerRestoreResult::failed(
                WorkerRestoreState::Superseded,
                RuntimeControlCause::ExecutionRejected,
                "worker_restore_committed_then_stopped",
                "Restore aggregate was published, then its execution was stopped; prior durable effects are not rolled back",
            )
        } else {
            restore_receipt
        };
        candidate.settle_stopped();
        candidate.restore_guard.rotate();

        candidate.restore_guard.finish(restore_receipt);
        let ack = WorkerLifecycleAck {
            command: None,
            replayed: false,
            worker_ref: candidate.worker_ref.clone(),
            status: candidate.status(),
            lifecycle: candidate.lifecycle(),
            worker_state: None,
        };
        if let Some(request) = self.stop_operation().and_then(|stop| stop.request.as_ref())
            && let Some(intent) = &request.stop_intent
            && let Some(result) = candidate
                .restore_guard
                .stop_results
                .get_mut(&intent.request_id)
        {
            result.receipt = Some(ack.clone());
        }
        let _ = operation_id;
        (candidate, ack)
    }

    fn ensure_restore_rollback_allowed(&self) -> Result<(), RuntimeError> {
        if self.pending_restore().is_some_and(|pending| {
            pending.commit != RestoreCommitFact::NotCommitted || pending.source_repair_possible
        }) {
            return Err(RuntimeError::InvalidRequest(
                "A committed or legacy-unknown Restore cannot be settled as a rollback".into(),
            ));
        }
        Ok(())
    }
    fn apply_logical_workdir_attachments(
        &mut self,
        attachments: Vec<LogicalWorkdirAttachment>,
    ) -> Result<(), RuntimeError> {
        self.apply_logical_workdir_attachments_with_route_admission(attachments, false)
    }

    // Only the exact Controller reservation can replace a Runtime-local route.
    // Plain projection updates and Restore preparation cannot retire local claims
    // as evidence of a live exchange they never reserved or applied.
    fn apply_logical_workdir_attachments_with_route_admission(
        &mut self,
        mut attachments: Vec<LogicalWorkdirAttachment>,
        reserved_route_change: bool,
    ) -> Result<(), RuntimeError> {
        if !reserved_route_change && self.workdir_attachments_guard.has_pending_route() {
            return Err(RuntimeError::WorkdirAttachmentsRequestConflict {
                worker_id: self.worker_id,
            });
        }
        validate_logical_workdir_attachments(&attachments)?;
        attachments.sort_by(|left, right| left.alias.cmp(&right.alias));
        if !attachments.is_empty() && self.workspace_id.is_none() {
            return Err(RuntimeError::InvalidRequest(
                "logical Workdir attachments require Workspace authority".to_string(),
            ));
        }
        if self.request.is_none() {
            return Err(RuntimeError::WorkerExecutionUnavailable {
                worker_id: self.worker_id,
                message: "persisted Worker restore request is unavailable".to_string(),
            });
        }
        let logical_by_alias = attachments
            .iter()
            .map(|attachment| {
                (
                    attachment.alias.clone(),
                    attachment.working_directory_id.as_str(),
                )
            })
            .collect::<BTreeMap<_, _>>();
        for local in &self.workdir_attachments {
            let local_id = local
                .working_directory
                .summary
                .working_directory_id
                .as_str();
            if let Some(logical_id) = logical_by_alias.get(&local.alias)
                && *logical_id != local_id
                && !reserved_route_change
            {
                return Err(RuntimeError::InvalidRequest(format!(
                    "logical Workdir attachment alias `{}` conflicts with Runtime-local Workdir {}",
                    local.alias, local_id
                )));
            }
        }
        let retained_local = self
            .workdir_attachments
            .iter()
            .filter_map(|local| {
                let local_id = local
                    .working_directory
                    .summary
                    .working_directory_id
                    .as_str();
                (logical_by_alias.get(&local.alias).copied() == Some(local_id))
                    .then(|| (local.alias.clone(), local_id.to_string()))
            })
            .collect::<BTreeMap<_, _>>();
        self.workdir_attachments
            .retain(|local| retained_local.contains_key(&local.alias));
        let request = self
            .request
            .as_mut()
            .expect("restore request existence checked above");
        request
            .workdir_attachment_requests
            .retain(|local| retained_local.contains_key(&local.alias));
        request.workdir_attachments.retain(|local| {
            retained_local
                .get(&local.alias)
                .is_some_and(|workdir_id| workdir_id == &local.working_directory_id)
        });
        self.logical_workdir_attachments = attachments;
        self.workdir_attachments_guard.rotate();
        Ok(())
    }

    // Overlay preparation on an unpublished clone, never on Runtime authority.
    // The same validation is repeated at the effect boundary under the Worker lock.
    fn prepared_restore_record(
        &self,
        preparation: Option<&runtime_api::WorkerRestorePreparation>,
    ) -> Result<Self, RuntimeError> {
        let mut candidate = self.clone();
        let Some(preparation) = preparation else {
            return Ok(candidate);
        };
        if let Some(api) = &preparation.workspace_api {
            let api: WorkspaceApiRef = serde_json::from_value(
                serde_json::to_value(api)
                    .map_err(|error| RuntimeError::InvalidRequest(error.to_string()))?,
            )
            .map_err(|error| RuntimeError::InvalidRequest(error.to_string()))?;
            if candidate.workspace_id.as_deref() != Some(api.workspace_id.as_str()) {
                return Err(RuntimeError::InvalidRequest(
                    "Prepared Workspace API does not match Worker Workspace identity".into(),
                ));
            }
            let persisted = candidate.request.as_mut().ok_or_else(|| {
                RuntimeError::InvalidRequest("Restore specification is missing".into())
            })?;
            if persisted.workspace_api.as_ref().is_some_and(|existing| {
                existing.workspace_id != api.workspace_id
                    || existing.base_url.trim_end_matches('/') != api.base_url.trim_end_matches('/')
            }) {
                return Err(RuntimeError::InvalidRequest(
                    "Workspace API preparation cannot change Worker identity or base URL".into(),
                ));
            }
            persisted.workspace_api = Some(api);
        }
        if let Some(attachments) = &preparation.workdir_attachments {
            let attachments: Vec<LogicalWorkdirAttachment> = serde_json::from_value(
                serde_json::to_value(attachments)
                    .map_err(|error| RuntimeError::InvalidRequest(error.to_string()))?,
            )
            .map_err(|error| RuntimeError::InvalidRequest(error.to_string()))?;
            candidate.apply_logical_workdir_attachments(attachments)?;
        }
        Ok(candidate)
    }

    fn apply_worker_state(&mut self, incoming: &protocol::WorkerStateSnapshot) -> bool {
        let Some(active) = self.active_execution() else {
            return false;
        };
        if incoming.state_sequence < active.snapshot.state_sequence
            || (incoming == &active.snapshot && active.observation_valid)
        {
            return false;
        }
        if active.snapshot.state_sequence != incoming.state_sequence {
            self.restore_guard.rotate();
        }
        self.remember_finished_submission(incoming);
        let active = self.active_execution_mut().expect("Active update");
        active.snapshot = incoming.clone();
        active.observation_valid = true;
        true
    }

    fn pending_lifecycle_operation_name(&self) -> Option<&'static str> {
        match &self.execution {
            WorkerExecutionState::Creating(_)
            | WorkerExecutionState::RecoveryRequired(WorkerLifecycleOperation::Create(_)) => {
                Some("create")
            }
            WorkerExecutionState::Restoring(_)
            | WorkerExecutionState::RecoveryRequired(WorkerLifecycleOperation::Restore(_)) => {
                Some("restore")
            }
            WorkerExecutionState::Stopping(_)
            | WorkerExecutionState::RecoveryRequired(WorkerLifecycleOperation::Stop(_)) => {
                Some("stop")
            }
            #[cfg(feature = "fs-store")]
            WorkerExecutionState::RecoveryRequired(
                WorkerLifecycleOperation::RestoreFinalization(_),
            ) => Some("restore"),
            _ => None,
        }
    }

    fn has_pending_lifecycle_operation(&self) -> bool {
        self.pending_lifecycle_operation_name().is_some()
    }

    fn belongs_to_workspace(&self, workspace_id: &str) -> bool {
        self.workspace_id.as_deref() == Some(workspace_id)
    }

    fn summary(&self) -> WorkerSummary {
        WorkerSummary {
            restore_observation_token: Some(self.restore_guard.observation_token.clone()),
            worker_ref: self.worker_ref.clone(),
            worker_id: self.worker_id,
            status: self.status(),
            lifecycle: self.lifecycle(),
            observation: self.observation_state(),
            created_at_ms: self.created_at_ms,
            execution_metadata_available: self.execution_metadata_available(),
            worker_state: self.worker_state().clone(),
            last_finished_submission_request_id: self.last_finished_submission_request_id.clone(),
            workspace_id: self.workspace_id.clone(),
            workdir_attachments: self.workdir_attachments.clone(),
            profile: self.profile.clone(),
            display_name: self.display_name.clone(),
            profile_source: self.profile_source.clone(),
            config_bundle: self.config_bundle.clone(),
        }
    }

    fn detail(&self) -> WorkerDetail {
        WorkerDetail {
            restore_observation_token: Some(self.restore_guard.observation_token.clone()),
            worker_ref: self.worker_ref.clone(),
            worker_id: self.worker_id,
            status: self.status(),
            lifecycle: self.lifecycle(),
            observation: self.observation_state(),
            created_at_ms: self.created_at_ms,
            execution_metadata_available: self.execution_metadata_available(),
            execution_reconstructed: self.execution_reconstructed,
            worker_state: self.worker_state().clone(),
            last_finished_submission_request_id: self.last_finished_submission_request_id.clone(),
            workspace_id: self.workspace_id.clone(),
            workdir_attachments: self.workdir_attachments.clone(),
            profile: self.profile.clone(),
            display_name: self.display_name.clone(),
            profile_source: self.profile_source.clone(),
            config_bundle: self.config_bundle.clone(),
        }
    }

    #[cfg(feature = "fs-store")]
    fn from_persisted(worker: PersistedWorkerRecord) -> Self {
        let (execution, request, execution_bound) = match worker.execution_state {
            PersistedWorkerExecutionState::NotStarted(spec) => (
                WorkerExecutionState::NotStarted,
                spec.as_ref().map(|spec| spec.request.clone()),
                spec.is_some_and(|spec| spec.binding.is_some()),
            ),
            PersistedWorkerExecutionState::Runnable(spec) => (
                WorkerExecutionState::AwaitingRestore(worker.status),
                Some(spec.request),
                spec.binding.is_some(),
            ),
            PersistedWorkerExecutionState::RestoreAdmitted(admitted) => (
                WorkerExecutionState::Restoring(RestoreOperation {
                    pending: PendingWorkerRestore {
                        operation_id: admitted.operation_id,
                        mode: WorkerRestoreMode::Explicit,
                        commit: RestoreCommitFact::NotCommitted,
                        source_repair_possible: false,
                        last_settled_status: worker.status,
                    },
                    candidate_context: None,
                    candidate: RestoreCandidate::Unprepared,
                }),
                admitted.execution.as_ref().map(|spec| spec.request.clone()),
                admitted
                    .execution
                    .is_some_and(|spec| spec.binding.is_some()),
            ),
            PersistedWorkerExecutionState::RestoreFinalization(finalization) => (
                WorkerExecutionState::RecoveryRequired(
                    WorkerLifecycleOperation::RestoreFinalization(RestoreFinalization {
                        operation_id: finalization.operation_id,
                        evidence: finalization.evidence,
                        last_settled_status: worker.status,
                    }),
                ),
                finalization
                    .execution
                    .as_ref()
                    .map(|spec| spec.request.clone()),
                finalization
                    .execution
                    .is_some_and(|spec| spec.binding.is_some()),
            ),
            PersistedWorkerExecutionState::Suspended(spec) => (
                WorkerExecutionState::AwaitingRestore(worker.status),
                spec.as_ref().map(|spec| spec.request.clone()),
                spec.is_some_and(|spec| spec.binding.is_some()),
            ),
            PersistedWorkerExecutionState::Stopped(spec) => (
                WorkerExecutionState::Stopped,
                spec.as_ref().map(|spec| spec.request.clone()),
                spec.is_some_and(|spec| spec.binding.is_some()),
            ),
            PersistedWorkerExecutionState::ReconciliationRequired(operation) => {
                let (operation, request, bound) = match operation {
                    PersistedWorkerLifecycleOperation::Create(create) => (
                        WorkerLifecycleOperation::Create(CreateOperation {
                            operation_id: create.operation_id,
                            snapshot: None,
                            observation_valid: false,
                            internal_workers: InternalWorkerActivityProjection::default(),
                        }),
                        create.request,
                        create.binding.is_some(),
                    ),
                    PersistedWorkerLifecycleOperation::Restore(restore) => {
                        let request = Some(restore.request.clone());
                        let bound = restore.binding.is_some();
                        (
                            WorkerLifecycleOperation::Restore(RestoreOperation::from_persisted(
                                restore,
                            )),
                            request,
                            bound,
                        )
                    }
                };
                (
                    WorkerExecutionState::RecoveryRequired(operation),
                    request,
                    bound,
                )
            }
        };
        // Authority is canonical, including an explicitly empty logical set.
        Self {
            cancel_results: worker.cancel_results,
            workdir_attachments_guard: worker.workdir_attachments_guard,
            restore_guard: worker.restore_guard,
            worker_ref: worker.worker_ref,
            worker_id: worker.worker_id,
            execution,
            last_finished_submission_request_id: worker.last_finished_submission_request_id,
            execution_reconstructed: true,
            workspace_id: worker.workspace_id,
            profile: worker.profile,
            display_name: worker.display_name,
            profile_source: worker.profile_source,
            config_bundle: worker.config_bundle,
            request,
            created_at_ms: worker.created_at_ms,
            execution_bound,
            workdir_attachments: worker.workdir_attachments,
            logical_workdir_attachments: worker.logical_workdir_attachments,
        }
    }

    #[cfg(feature = "fs-store")]
    fn persisted_record(&self) -> PersistedWorkerRecord {
        let spec = || {
            self.request
                .clone()
                .map(|request| PersistedWorkerExecution {
                    request,
                    binding: self
                        .execution_bound
                        .then_some(PersistedWorkerExecutionBinding {}),
                })
        };
        let create = |create: &CreateOperation| {
            PersistedWorkerExecutionState::ReconciliationRequired(
                PersistedWorkerLifecycleOperation::Create(PersistedWorkerCreateOperation {
                    operation_id: create.operation_id,
                    request: self.request.clone(),
                    binding: self
                        .execution_bound
                        .then_some(PersistedWorkerExecutionBinding {}),
                }),
            )
        };
        let restore = |restore: &RestoreOperation| {
            if self
                .restore_guard
                .active_request_id
                .as_ref()
                .and_then(|id| self.restore_guard.owners.get(id))
                .is_some_and(|owner| !owner.execution_started)
            {
                PersistedWorkerExecutionState::RestoreAdmitted(PersistedWorkerRestoreAdmission {
                    operation_id: restore.pending.operation_id,
                    execution: spec(),
                })
            } else {
                PersistedWorkerExecutionState::ReconciliationRequired(
                    PersistedWorkerLifecycleOperation::Restore(restore.persisted(self)),
                )
            }
        };
        let stop = |stop: &StopOperation| {
            if let Some(restore_operation) = &stop.restore {
                restore(restore_operation)
            } else if let Some(create_operation) = &stop.create {
                create(create_operation)
            } else if let Some(finalization) = &stop.restore_finalization {
                PersistedWorkerExecutionState::RestoreFinalization(
                    PersistedWorkerRestoreFinalization {
                        operation_id: finalization.operation_id,
                        evidence: finalization.evidence,
                        execution: spec(),
                    },
                )
            } else {
                PersistedWorkerExecutionState::Suspended(spec())
            }
        };
        let execution_state = match &self.execution {
            WorkerExecutionState::NotStarted => PersistedWorkerExecutionState::NotStarted(spec()),
            WorkerExecutionState::Stopped => PersistedWorkerExecutionState::Stopped(spec()),
            WorkerExecutionState::AwaitingRestore(_) | WorkerExecutionState::Active(_) => {
                if self.restore_guard.automatic_restore_suppressed {
                    PersistedWorkerExecutionState::Suspended(spec())
                } else {
                    PersistedWorkerExecutionState::Runnable(
                        spec().expect("runnable Worker retains restore specification"),
                    )
                }
            }
            WorkerExecutionState::Creating(operation)
            | WorkerExecutionState::RecoveryRequired(WorkerLifecycleOperation::Create(operation)) => {
                create(operation)
            }
            WorkerExecutionState::Restoring(operation)
            | WorkerExecutionState::RecoveryRequired(WorkerLifecycleOperation::Restore(
                operation,
            )) => restore(operation),
            WorkerExecutionState::Stopping(operation)
            | WorkerExecutionState::RecoveryRequired(WorkerLifecycleOperation::Stop(operation)) => {
                stop(operation)
            }
            WorkerExecutionState::RecoveryRequired(
                WorkerLifecycleOperation::RestoreFinalization(finalization),
            ) => PersistedWorkerExecutionState::RestoreFinalization(
                PersistedWorkerRestoreFinalization {
                    operation_id: finalization.operation_id,
                    evidence: finalization.evidence,
                    execution: spec(),
                },
            ),
        };
        PersistedWorkerRecord {
            cancel_results: self.cancel_results.clone(),
            workdir_attachments_guard: self.workdir_attachments_guard.clone(),
            restore_guard: self.restore_guard.clone(),
            worker_ref: self.worker_ref.clone(),
            worker_id: self.worker_id,
            profile: self.profile.clone(),
            display_name: self.display_name.clone(),
            profile_source: self.profile_source.clone(),
            config_bundle: self.config_bundle.clone(),
            created_at_ms: self.created_at_ms,
            status: self.status(),
            last_finished_submission_request_id: self.last_finished_submission_request_id.clone(),
            execution_state,
            workspace_id: self.workspace_id.clone(),
            workdir_attachments: self.workdir_attachments.clone(),
            logical_workdir_attachments: self.logical_workdir_attachments.clone(),
        }
    }
}

fn repository_resource_error(error: BackendResourceError) -> RuntimeError {
    let (code, message) = match error {
        BackendResourceError::Expired => (
            "repository_access_credential_expired",
            "Repository access credential lease expired",
        ),
        BackendResourceError::Unauthorized { .. } => (
            "repository_access_credential_unauthorized",
            "Repository access credential lease was rejected",
        ),
        BackendResourceError::MissingResource => (
            "repository_access_credential_unavailable",
            "Repository access credential lease is unavailable or already consumed",
        ),
        BackendResourceError::Timeout => (
            "repository_access_resource_fetch_timeout",
            "Timed out while fetching Repository SSH access from Workspace Backend",
        ),
        BackendResourceError::Transport { .. } => (
            "repository_access_provider_unavailable",
            "Repository access credential provider is unavailable",
        ),
        BackendResourceError::UnsupportedKind
        | BackendResourceError::Oversized { .. }
        | BackendResourceError::DigestMismatch { .. }
        | BackendResourceError::ContentTypeMismatch { .. }
        | BackendResourceError::InvalidResponse { .. } => (
            "repository_access_credential_invalid",
            "Repository access credential response is invalid",
        ),
    };
    RuntimeError::WorkingDirectory(
        crate::working_directory::WorkingDirectoryDiagnostic::rejected(code, message),
    )
}

fn durable_create_worker_request(request: &CreateWorkerRequest) -> CreateWorkerRequest {
    let mut durable = request.clone();
    for attachment in &mut durable.workdir_attachment_requests {
        if let Some(materialization) = attachment.working_directory.materialization.as_mut() {
            materialization.ssh = None;
        }
    }
    durable
}

fn preparation_workdir_ids<'a>(
    preparation: &'a runtime_api::WorkerRestorePreparation,
    runtime_id: Option<&str>,
) -> Vec<&'a str> {
    let local = |owner: &str| runtime_id.is_none_or(|runtime_id| runtime_id == owner);
    preparation
        .workdir_attachments
        .iter()
        .flatten()
        .map(|attachment| attachment.working_directory_id.as_str())
        .chain(
            preparation
                .repository_access_workdirs
                .iter()
                .filter(|reference| local(&reference.runtime_id))
                .map(|reference| reference.working_directory_id.as_str()),
        )
        .chain(
            preparation
                .repository_access
                .iter()
                .filter(|access| local(&access.materialization.runtime_id))
                .map(|access| access.working_directory_id.as_str()),
        )
        .collect()
}

fn requested_workdir_ids(request: &CreateWorkerRequest) -> Vec<&str> {
    request
        .workdir_attachments
        .iter()
        .map(|claim| claim.working_directory_id.as_str())
        .chain(
            request
                .workdir_attachment_requests
                .iter()
                .filter_map(|attachment| {
                    attachment.working_directory.backend_workdir_id.as_deref()
                }),
        )
        .collect()
}

pub(crate) fn logical_workdir_attachments_from_statuses(
    attachments: &[crate::catalog::WorkingDirectoryAttachmentStatus],
    claims: &[crate::catalog::WorkingDirectoryAttachmentClaim],
) -> Vec<LogicalWorkdirAttachment> {
    let mut logical = attachments
        .iter()
        .map(|attachment| {
            let working_directory_id = &attachment.working_directory.summary.working_directory_id;
            let capabilities = match claims.iter().find(|claim| claim.alias == attachment.alias) {
                Some(claim) if claim.working_directory_id == *working_directory_id => {
                    claim.capabilities
                }
                // An alias/id mismatch is invalid at the operation boundary. If
                // corrupted persisted state reaches this compatibility path,
                // fail closed rather than silently restoring write authority.
                Some(_) => workdir::WorkdirSessionCapabilities::READ_ONLY,
                // Runtime-materialized attachment requests predate capability
                // claims and retain their existing full local-session behavior.
                None => workdir::WorkdirSessionCapabilities::ALL,
            };
            LogicalWorkdirAttachment {
                alias: attachment.alias.clone(),
                working_directory_id: working_directory_id.clone(),
                capabilities,
            }
        })
        .collect::<Vec<_>>();
    for claim in claims
        .iter()
        .filter(|claim| claim.provider == crate::catalog::WorkdirAttachmentProvider::Workspace)
    {
        if !logical
            .iter()
            .any(|attachment| attachment.alias == claim.alias)
        {
            logical.push(LogicalWorkdirAttachment {
                alias: claim.alias.clone(),
                working_directory_id: claim.working_directory_id.clone(),
                capabilities: claim.capabilities,
            });
        }
    }
    logical
}

fn validate_logical_workdir_attachments(
    attachments: &[LogicalWorkdirAttachment],
) -> Result<(), RuntimeError> {
    let mut aliases = std::collections::BTreeSet::new();
    let mut workdir_ids = std::collections::BTreeSet::new();
    for attachment in attachments {
        let workdir_id = attachment.working_directory_id.trim();
        if workdir_id.is_empty() || workdir_id.chars().any(char::is_control) {
            return Err(RuntimeError::InvalidRequest(
                "logical Workdir attachment id must not be empty or contain control characters"
                    .to_string(),
            ));
        }
        if !aliases.insert(attachment.alias.as_str()) {
            return Err(RuntimeError::InvalidRequest(format!(
                "duplicate logical Workdir attachment alias `{}`",
                attachment.alias
            )));
        }
        if !workdir_ids.insert(workdir_id) {
            return Err(RuntimeError::InvalidRequest(format!(
                "logical working directory `{workdir_id}` cannot be attached more than once"
            )));
        }
    }
    Ok(())
}

fn validate_create_worker_request(request: &CreateWorkerRequest) -> Result<(), RuntimeError> {
    for claim in request
        .workdir_attachments
        .iter()
        .filter(|claim| claim.provider == crate::catalog::WorkdirAttachmentProvider::Workspace)
    {
        if request.workspace_api.is_none() {
            return Err(RuntimeError::InvalidRequest(
                "Workspace Workdir attachments require a Workspace API binding".into(),
            ));
        }
        if claim
            .relative_cwd
            .as_deref()
            .is_some_and(|cwd| !cwd.trim().is_empty() && cwd.trim() != ".")
        {
            return Err(RuntimeError::InvalidRequest(
                "Workspace Workdir attachments use the provider session cwd".into(),
            ));
        }
    }
    if let Some(snapshot) = &request.plugin_execution {
        let valid = snapshot.plan.validate_canonical().is_ok()
            && snapshot.plan.fingerprint().ok().as_ref() == Some(&snapshot.fingerprint)
            && !snapshot.plan_id.is_empty()
            && snapshot.plan.execution().worker_id == request.worker_id.to_string()
            && request
                .workspace_api
                .as_ref()
                .is_some_and(|api| api.workspace_id == snapshot.plan.workspace_id());
        if !valid {
            return Err(RuntimeError::InvalidRequest(
                "Plugin execution snapshot does not match this Worker launch".into(),
            ));
        }
    }
    if let Some(binding) = &request.backend_job {
        binding
            .validate()
            .map_err(|e| RuntimeError::InvalidRequest(e.into()))?;
        if request.workspace_api.is_none() {
            return Err(RuntimeError::InvalidRequest(
                "Backend Job capability requires Workspace authority".into(),
            ));
        }
    }
    if request.create_fingerprint.trim().is_empty() {
        return Err(RuntimeError::InvalidRequest(
            "create_fingerprint must not be empty".to_string(),
        ));
    }
    let mut aliases = std::collections::BTreeSet::new();
    let mut workdir_ids = std::collections::BTreeSet::new();
    for (alias, workdir_id) in request
        .workdir_attachments
        .iter()
        .map(|attachment| {
            (
                &attachment.alias,
                Some(attachment.working_directory_id.as_str()),
            )
        })
        .chain(
            request
                .workdir_attachment_requests
                .iter()
                .map(|attachment| {
                    (
                        &attachment.alias,
                        attachment.working_directory.backend_workdir_id.as_deref(),
                    )
                }),
        )
    {
        if !aliases.insert(alias.as_str()) {
            return Err(RuntimeError::InvalidRequest(format!(
                "duplicate Workdir attachment alias `{alias}`"
            )));
        }
        if let Some(workdir_id) = workdir_id
            && !workdir_ids.insert(workdir_id)
        {
            return Err(RuntimeError::InvalidRequest(format!(
                "working directory `{workdir_id}` cannot be attached more than once"
            )));
        }
    }
    match &request.profile_source {
        crate::catalog::ProfileSourceArchiveSource::Embedded { archive } => {
            archive.verify().map_err(|err| {
                RuntimeError::InvalidRequest(format!("profile_source archive is invalid: {err}"))
            })?;
        }
        crate::catalog::ProfileSourceArchiveSource::WorkspaceConfig { archive } => {
            if archive.digest.trim().is_empty() {
                return Err(RuntimeError::InvalidRequest(
                    "profile_source.archive.digest must not be empty".to_string(),
                ));
            }
        }
    }
    if let Some(input) = &request.initial_input {
        if input.kind != WorkerInputKind::User {
            return Err(RuntimeError::InvalidInitialInputKind {
                kind: format!("{:?}", input.kind),
            });
        }
        let has_segments = input
            .segments
            .as_ref()
            .is_some_and(|segments| !segments.is_empty());
        if input.content.trim().is_empty() && !has_segments {
            return Err(RuntimeError::InvalidRequest(
                "initial_input.content must not be empty".to_string(),
            ));
        }
    }
    Ok(())
}

/// Keep the original result's typed facts even when publication is the failing
/// boundary. No message/path parsing is used to choose the fallback cause.
fn connected_create_startup(
    source: &RuntimeError,
    result: Option<&WorkerExecutionResult>,
    reason: StartupBoundaryReason,
) -> runtime_api::WorkerStartupFailure {
    let fallback = WorkerCreateFailure::from_cause(
        StartupCause::Boundary(StartupBoundaryCause { reason }),
        StartupOperationFacts {
            acceptance: CreationAcceptance::Accepted,
            execution: ExecutionOutcome::Unknown,
            finalize: None,
            backend_compensation: None,
            correlation: None,
        },
    )
    .expect("closed startup boundary cause is valid");
    let (mut startup, _) = fallback.into_parts();
    if let Some(result) = result {
        if let Some(primary) = &result.startup_failure {
            startup.primary = primary.clone();
        }
        for secondary in &result.secondary_failures {
            push_create_secondary(&mut startup, secondary.clone());
        }
        startup.resources = result.startup_resources;
        startup.persistence = result.startup_failure_persistence;
        startup.io_kind = result.startup_io_kind;
    }
    if startup.io_kind.is_none() {
        startup.io_kind = create_io_kind(source);
    }
    startup
}

fn create_io_kind(error: &RuntimeError) -> Option<protocol::startup_failure::StartupIoKind> {
    match error {
        RuntimeError::StoreIo { source, .. }
        | RuntimeError::StoreCommitOutcomeUnknown { source, .. } => Some(source.kind().into()),
        _ => None,
    }
}

fn create_persistence_outcome(error: &RuntimeError) -> StartupPersistenceOutcome {
    if matches!(error, RuntimeError::StoreCommitOutcomeUnknown { .. }) {
        StartupPersistenceOutcome::OutcomeUnknown
    } else {
        StartupPersistenceOutcome::NotSaved
    }
}

fn push_create_secondary(
    startup: &mut runtime_api::WorkerStartupFailure,
    secondary: StartupSecondaryFailure,
) {
    // The create DTO has the core diagnostic bound; this is an observation,
    // not another durable ledger. The original error remains boxed as source.
    if startup.secondary.len() < error_contract::MAX_DIAGNOSTICS {
        startup.secondary.push(secondary);
    }
}

fn record_create_persistence_failure(
    startup: &mut runtime_api::WorkerStartupFailure,
    error: &RuntimeError,
    phase: StartupFailurePhase,
    outcome: StartupPersistenceOutcome,
) {
    push_create_secondary(
        startup,
        StartupSecondaryFailure::Persistence { phase, outcome },
    );
    if startup.io_kind.is_none() {
        startup.io_kind = create_io_kind(error);
    }
    tracing::error!(
        ?phase,
        ?outcome,
        "Worker create compensation persistence failed"
    );
}

#[cfg(test)]
fn runtime_worker_create_failure_fields(
    error: &RuntimeError,
) -> (&'static str, Option<String>, Option<String>) {
    match error {
        RuntimeError::CancelObservationStale { .. }
        | RuntimeError::CancelRequestConflict { .. }
        | RuntimeError::CancelResultCapacity { .. } => (error.control_cause().reason(), None, None),
        RuntimeError::RestoreObservationStale { .. } => ("restore_observation_stale", None, None),
        RuntimeError::RestoreObservationConflict { .. } => {
            ("restore_observation_conflict", None, None)
        }
        RuntimeError::RestoreAdmissionBusy { .. } => ("restore_admission_busy", None, None),
        RuntimeError::StopObservationConflict { .. } => ("stop_observation_conflict", None, None),
        RuntimeError::StopRequestConflict { .. } => ("stop_request_conflict", None, None),
        RuntimeError::StopAdmissionBusy { .. } => ("stop_admission_busy", None, None),
        RuntimeError::StopRequestInterrupted { .. }
        | RuntimeError::StopRequestFailed { .. }
        | RuntimeError::WorkerStopPersistenceFailed { .. } => {
            (error.control_cause().reason(), None, None)
        }
        RuntimeError::WorkdirAttachmentsRequestConflict { .. } => {
            ("workdir_attachments_request_conflict", None, None)
        }
        RuntimeError::WorkdirAttachmentsGenerationStale { .. } => {
            ("workdir_attachments_generation_stale", None, None)
        }
        RuntimeError::RuntimeStopped => ("runtime_stopped", None, None),
        RuntimeError::RuntimeStoreAlreadyOpen { .. } => ("runtime_store_already_open", None, None),
        RuntimeError::InvalidInitialInputKind { .. } => ("invalid_initial_input_kind", None, None),
        RuntimeError::WorkerNotFound { .. } => ("worker_not_found", None, None),
        RuntimeError::WorkerExecutionUnavailable { .. } => {
            ("worker_execution_unavailable", None, None)
        }
        RuntimeError::WorkerDeletePersistenceFailed { .. } => {
            (WORKER_DELETE_FAILURE_DIAGNOSTIC_CODE, None, None)
        }
        RuntimeError::ExecutionBackendUnavailable { .. } => {
            ("execution_backend_unavailable", None, None)
        }
        RuntimeError::WorkerCreateFailed { .. } => ("worker_create_failed", None, None),
        RuntimeError::WorkerExecutionRejected {
            operation, outcome, ..
        } => (
            "worker_execution_rejected",
            Some(format!("{operation:?}")),
            Some(format!("{outcome:?}")),
        ),
        RuntimeError::RecordingSourceUnavailable { .. } => ("source_unavailable", None, None),
        RuntimeError::RecordingOwnershipUnknown { .. } => ("ownership_unknown", None, None),
        RuntimeError::RecordingExecutionUnconfirmed { .. } => ("execution_unconfirmed", None, None),
        RuntimeError::LimitTooLarge { .. } => ("limit_too_large", None, None),
        RuntimeError::WorkerCreateConflict { .. } => ("worker_create_conflict", None, None),
        RuntimeError::InvalidRequest(_) => ("invalid_request", None, None),
        RuntimeError::WorkspaceOwnerMismatch { .. } => ("workspace_owner_mismatch", None, None),
        RuntimeError::WorkingDirectory(_) => ("working_directory", None, None),
        RuntimeError::ConfigBundleMissing { .. } => ("config_bundle_missing", None, None),
        RuntimeError::ConfigBundleDigestMismatch { .. } => {
            ("config_bundle_digest_mismatch", None, None)
        }
        RuntimeError::InvalidProfileSelector { .. } => ("invalid_profile_selector", None, None),
        RuntimeError::UnsupportedConfigDeclaration { .. } => {
            ("unsupported_config_declaration", None, None)
        }
        RuntimeError::StoreIo { .. } => ("store_io", None, None),
        RuntimeError::StoreCommitOutcomeUnknown { .. } => {
            ("store_commit_outcome_unknown", None, None)
        }
        RuntimeError::StoreMissing { .. } => ("store_missing", None, None),
        RuntimeError::StoreCorrupt { .. } => ("store_corrupt", None, None),
        RuntimeError::StatePoisoned => ("state_poisoned", None, None),
    }
}

// Legacy Restore diagnostic presentation only. This is not a create failure
// projector or telemetry allowlist; creation uses startup_observation instead.
const WORKER_RESTORE_FAILURE_MESSAGE_LIMIT: usize = 512;

fn sanitize_worker_restore_failure_message(message: &str) -> String {
    let mut redact_next = false;
    let detail = message
        .split_whitespace()
        .map(|part| {
            if redact_next {
                redact_next = false;
                return "[redacted]";
            }
            let lowercase = part.to_ascii_lowercase();
            let label =
                lowercase.trim_matches(|character: char| !character.is_ascii_alphanumeric());
            let redact_following = matches!(
                label,
                "bearer" | "credential" | "key" | "password" | "secret" | "session" | "token"
            );
            if redact_following {
                redact_next = true;
            }
            if part.contains('/')
                || part.contains('\\')
                || (!redact_following
                    && ["credential", "password", "secret", "session", "token"]
                        .iter()
                        .any(|marker| label.contains(marker)))
                || lowercase.contains("credential=")
                || lowercase.contains("key=")
                || lowercase.contains("password=")
                || lowercase.contains("secret=")
                || lowercase.contains("session=")
                || lowercase.contains("session_id=")
                || lowercase.contains("token=")
            {
                "[redacted]"
            } else {
                part
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    let truncated = detail.chars().count() > WORKER_RESTORE_FAILURE_MESSAGE_LIMIT;
    let mut detail = detail
        .chars()
        .take(WORKER_RESTORE_FAILURE_MESSAGE_LIMIT)
        .collect::<String>();
    if truncated {
        detail.push('…');
    }
    detail
}

fn write_runtime_worker_create_failure(
    worker_id: WorkerId,
    workspace_id: Option<&str>,
    error: &RuntimeError,
    elapsed: std::time::Duration,
) {
    crate::startup_observation::write_create_failure(worker_id, workspace_id, error, elapsed);
}

fn validate_create_workspace_scope(
    request: &CreateWorkerRequest,
    workspace_id: Option<&str>,
) -> Result<(), RuntimeError> {
    let Some(workspace_id) = workspace_id else {
        return Ok(());
    };
    if workspace_id.trim().is_empty() {
        return Err(RuntimeError::InvalidRequest(
            "Runtime auth workspace_id must not be empty".to_string(),
        ));
    }
    if let Some(request_workspace_id) = request
        .workspace_api
        .as_ref()
        .map(|workspace_api| workspace_api.workspace_id.as_str())
    {
        if request_workspace_id != workspace_id {
            return Err(RuntimeError::InvalidRequest(format!(
                "request workspace_id {request_workspace_id} does not match Runtime auth workspace_id {workspace_id}"
            )));
        }
    }
    // Ordinary Workspace Workers do not need Memory settings. A host-bound
    // Subjektiv attachment requires its snapshot through its initialization adapter.
    let Some(snapshot) = request.memory_settings.as_ref() else {
        return Ok(());
    };
    if snapshot.workspace_id != workspace_id {
        return Err(RuntimeError::InvalidRequest(format!(
            "Subjektiv Memory settings workspace_id {} does not match Runtime auth workspace_id {workspace_id}",
            snapshot.workspace_id
        )));
    }
    if !manifest::is_normalized_subjektiv_memory_language(&snapshot.language) {
        return Err(RuntimeError::InvalidRequest(
            "Memory settings language must be a normalized bounded UTF-8 value".to_string(),
        ));
    }
    Ok(())
}

pub(crate) fn validate_worker_input(input: &WorkerInput) -> Result<(), RuntimeError> {
    if input.segments.as_ref().is_some_and(|segments| {
        segments
            .iter()
            .any(|segment| matches!(segment, protocol::Segment::Unknown))
    }) {
        return Err(RuntimeError::InvalidRequest(
            "unsupported typed input must not be discarded; use a compatible client and host"
                .into(),
        ));
    }
    if !matches!(
        input.kind,
        WorkerInputKind::User | WorkerInputKind::UserIfIdle
    ) && input.segments.as_ref().is_some_and(|segments| {
        segments
            .iter()
            .any(|segment| !matches!(segment, protocol::Segment::Text { .. }))
    }) {
        return Err(RuntimeError::InvalidRequest(
            "Notify and control inputs cannot carry typed submission intent; use Submit".into(),
        ));
    }
    let has_segments = input
        .segments
        .as_ref()
        .is_some_and(|segments| !segments.is_empty());
    if !input.kind.is_empty_content_allowed() && input.content.trim().is_empty() && !has_segments {
        return Err(RuntimeError::InvalidRequest(
            "worker input content must not be empty".to_string(),
        ));
    }
    if input
        .segments
        .as_ref()
        .is_some_and(|segments| segments.is_empty())
    {
        return Err(RuntimeError::InvalidRequest(
            "worker input segments must not be empty".to_string(),
        ));
    }
    Ok(())
}

#[cfg(feature = "ws-server")]
fn input_protocol_event(input: &WorkerInput) -> Option<protocol::Event> {
    match input.kind {
        // Submit is projected only after the Worker commits UserInput. Queued
        // payloads must never become model- or client-visible history early.
        WorkerInputKind::User | WorkerInputKind::UserIfIdle | WorkerInputKind::Notify => None,
        WorkerInputKind::Compact | WorkerInputKind::RegisterPeer => {
            Some(protocol::Event::SystemItem {
                entry_id: None,
                item: serde_json::json!({
                    "kind": "embedded_worker_command_input",
                    "command": input.kind,
                    "content": input.content.clone(),
                }),
            })
        }
    }
}

fn subscription_validation_error(error: SubscriptionValidationError) -> RuntimeError {
    RuntimeError::InvalidRequest(format!("invalid event subscription: {error}"))
}

fn subscription_worker_state(status: WorkerStatus) -> SubscriptionWorkerState {
    match status {
        WorkerStatus::Idle => SubscriptionWorkerState::Idle,
        WorkerStatus::Running => SubscriptionWorkerState::Running,
        WorkerStatus::Paused => SubscriptionWorkerState::Paused,
        WorkerStatus::Stopped => SubscriptionWorkerState::Stopped,
    }
}

// Parent deletion also owns the external sibling tree, but only for this exact
// aggregate Session. The caller holds the Worker operation/lifecycle exclusion;
// generic external publishers and deletion additionally share the parent fence.
#[cfg(feature = "fs-store")]
fn delete_parent_session_source(
    runtime_root: &std::path::Path,
    root: &std::path::Path,
    archive: Option<&crate::retention::WorkerSessionArchiveManifest>,
    owner: WorkerId,
    workspace: &str,
    session: session_store::SessionId,
    intent: session_store::retention::SessionDeletionIntent,
) -> Result<(), session_store::StoreError> {
    use session_store::retention::{SessionDeletionIntent, SessionRetentionStore};
    use session_store::{SessionId, StoreError};
    let invalid = |error: RuntimeError| StoreError::Io(std::io::Error::other(error.to_string()));
    let retention = crate::retention::runtime_session_retention(runtime_root);
    // Nested callbacks retain every guard until physical removal has finished.
    fn descendants(
        retention: &SessionRetentionStore,
        sessions: &[SessionId],
        intent: SessionDeletionIntent,
        remove: impl FnOnce() -> Result<(), StoreError>,
    ) -> Result<(), StoreError> {
        match sessions.split_first() {
            Some((session, rest)) => retention.delete(*session, intent, || {
                descendants(retention, rest, intent, remove)
            }),
            None => remove(),
        }
    }
    fn remove_directory(path: &std::path::Path) -> Result<(), StoreError> {
        match std::fs::remove_dir_all(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }
    retention.delete(session, intent, || {
        let aggregate = root
            .parent()
            .ok_or(StoreError::SessionSourceMissing(session))?;
        let saved = match archive {
            Some(manifest) => manifest.source_session_id.parse().ok(),
            None => crate::retention::aggregate_session_id(aggregate).map_err(invalid)?,
        };
        if saved != Some(session) {
            return Err(StoreError::SessionSourceMissing(session));
        }
        let erase = intent == SessionDeletionIntent::ErasePermanently;
        let mut children = Vec::new();
        if let Some(manifest) = archive {
            children.extend(
                crate::retention::archive_external_bindings(aggregate, manifest)
                    .map_err(invalid)?
                    .into_iter()
                    .filter_map(|binding| binding.session_id),
            );
        } else {
            children.extend(
                crate::retention::external_session_bindings(aggregate, workspace)
                    .map_err(invalid)?
                    .into_iter()
                    .filter_map(|binding| binding.session_id),
            );
        }
        let original = runtime_root.join("workers").join(owner.to_string());
        let original_owned = if erase && original != aggregate {
            // A stopped Worker with the same name/id may now point at another
            // Session. Its metadata, Session and external tree must remain intact.
            if crate::retention::aggregate_session_id(&original).map_err(invalid)? == Some(session)
            {
                let metadata: session_store::WorkerMetadata =
                    serde_json::from_slice(&std::fs::read(original.join("metadata.json"))?)?;
                if metadata.workspace_id.as_deref() != Some(workspace) {
                    return Err(StoreError::SessionSourceMissing(session));
                }
                children.extend(
                    crate::retention::external_session_bindings(&original, workspace)
                        .map_err(invalid)?
                        .into_iter()
                        .filter_map(|binding| binding.session_id),
                );
                true
            } else {
                false
            }
        } else {
            false
        };
        if erase {
            // Permanent erasure also removes interrupted/published archive copies.
            // Discover their descendants before any copy is removed, under the
            // parent fence, so no archived child pin or late publisher escapes.
            let archives = runtime_root.join("archives/workers");
            let entries = match std::fs::read_dir(&archives) {
                Ok(entries) => Some(entries),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => return Err(error.into()),
            };
            for entry in entries.into_iter().flatten() {
                let entry = entry?;
                if !entry.file_type()?.is_dir() {
                    continue;
                }
                let bytes = match std::fs::read(entry.path().join("manifest.json")) {
                    Ok(bytes) => bytes,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        // Legacy interrupted copies have only a canonical Session
                        // identity. The eraser below also recognizes this form.
                        let session_root = entry.path().join("session");
                        let identity = match std::fs::read(session_root.join("session.json")) {
                            Ok(bytes) => bytes,
                            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                            Err(error) => return Err(error.into()),
                        };
                        #[derive(serde::Deserialize)]
                        struct Identity {
                            session_id: String,
                        }
                        let identity: Identity = serde_json::from_slice(&identity)?;
                        if identity.session_id == session.to_string() {
                            children.extend(
                                crate::retention::external_session_bindings(
                                    &session_root,
                                    workspace,
                                )
                                .map_err(invalid)?
                                .into_iter()
                                .filter_map(|binding| binding.session_id),
                            );
                        }
                        continue;
                    }
                    Err(error) => return Err(error.into()),
                };
                let manifest: crate::retention::WorkerSessionArchiveManifest =
                    serde_json::from_slice(&bytes)?;
                if manifest.source_session_id != session.to_string() {
                    continue;
                }
                if manifest.source_worker_id != owner || manifest.workspace_id != workspace {
                    return Err(StoreError::SessionSourceMissing(session));
                }
                children.extend(
                    crate::retention::archive_external_bindings(&entry.path(), &manifest)
                        .map_err(invalid)?
                        .into_iter()
                        .filter_map(|binding| binding.session_id),
                );
            }
        }
        if children.contains(&session) {
            return Err(StoreError::Io(std::io::Error::other(
                "External Session aliases parent",
            )));
        }
        children.sort();
        children.dedup();
        descendants(&retention, &children, intent, || {
            if erase {
                // Erase children first while the complete route inventory still
                // exists. Parent cleanup may remove all of session/external.
                for child in &children {
                    crate::retention::remove_archived_session_copies(runtime_root, *child)?;
                }
                crate::retention::remove_archived_session_copies(runtime_root, session)?;
                if original_owned {
                    remove_directory(&original.join("external"))?;
                    remove_directory(&original.join("session"))?;
                }
            }
            if archive.is_none() {
                remove_directory(&aggregate.join("external"))?;
            }
            if archive.is_some_and(|manifest| !manifest.retained_sessions.is_empty()) {
                crate::retention::erase_archive_primary(root).map_err(Into::into)
            } else {
                remove_directory(root)
            }
        })
    })
}

#[cfg(test)]
mod tests {
    include!("runtime/lifecycle_tests.rs");
    #[cfg(feature = "fs-store")]
    mod durable_cancel_tests {
        include!("runtime/cancel_tests.rs");
    }
    #[cfg(not(feature = "fs-store"))]
    #[test]
    fn subject_release_without_filesystem_sources_rejects_before_reservation() {
        let runtime = Runtime::new_memory();
        let worker = WorkerId::now_v7();
        let scope = RuntimeWorkspaceScope::new("release-without-sources", "server");
        for action in [
            runtime_api::SubjectReleaseAction::Reserve,
            runtime_api::SubjectReleaseAction::Disconnect,
            runtime_api::SubjectReleaseAction::Cancel,
        ] {
            let error = runtime
                .subject_release_scoped(
                    &scope,
                    runtime_api::SubjectReleaseRequest {
                        workspace_id: "release-without-sources".into(),
                        worker_id: worker,
                        binding_id: "binding".into(),
                        operation_id: "release".into(),
                        action,
                    },
                )
                .unwrap_err();
            assert!(matches!(
                error,
                RuntimeError::RecordingSourceUnavailable { .. }
            ));
            assert!(
                runtime
                    .lock()
                    .unwrap()
                    .subject_release_operations
                    .is_empty()
            );
        }
    }

    #[cfg(feature = "restore-checkpoints")]
    mod restore_checkpoint_tests {
        include!("runtime/restore_checkpoint_tests.rs");
    }
    use super::*;
    use crate::catalog::{
        ConfigBundleRef, MaterializerKind, ProfileSelector, RepositoryMaterializationContext,
        RepositorySshCredentialCandidate, RepositorySshMaterializationAccess, SensitiveString,
        WorkingDirectoryAttachmentClaim, WorkingDirectoryAttachmentRequest,
        WorkingDirectoryAttachmentStatus, WorkingDirectoryRepository, WorkingDirectoryRequest,
        WorkspaceApiRef,
    };
    use crate::config_bundle::{
        ConfigBundle, ConfigBundleMetadata, ConfigBundleProvenance, ConfigDeclaration,
        ConfigDeclarationKind, ConfigProfileDescriptor,
    };
    use crate::execution::{
        WorkerExecutionBackend, WorkerExecutionContext, WorkerExecutionRestoreRequest,
    };
    use crate::working_directory::WorkingDirectoryDiagnostic;
    use async_trait::async_trait;
    use std::collections::BTreeMap;
    #[cfg(feature = "fs-store")]
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Barrier, Condvar, Mutex};

    #[cfg(feature = "fs-store")]
    mod external_session_deletion_tests {
        //! Real Runtime source deletion, Host external storage and durable fences.
        //! Only execution startup is the existing fixture; no model or Feature
        //! registry decoder participates. Runs in the normal library test target.
        use super::*;
        use session_store::WorkerMetadataStore;
        use session_store::retention::{SessionDeletionIntent, SessionRetentionPin};

        fn seed_external(
            root: &std::path::Path,
            worker: WorkerId,
            parent: session_store::SessionId,
        ) -> (
            session_store::external_storage::FeatureExternalStorage,
            Vec<session_store::SessionId>,
        ) {
            let aggregate = root.join("workers").join(worker.to_string());
            std::fs::create_dir_all(aggregate.join("session")).unwrap();
            let mut metadata = session_store::WorkerMetadata::new(
                crate::worker_backend::ProfileRuntimeWorkerFactory::runtime_worker_name_for_ref(
                    &WorkerRef::new(worker),
                ),
                Some(session_store::WorkerActiveSegmentRef::pending_segment(
                    parent,
                )),
            );
            metadata.workspace_id = Some("workspace-a".into());
            std::fs::write(
                aggregate.join("metadata.json"),
                serde_json::to_vec(&metadata).unwrap(),
            )
            .unwrap();
            let storage = session_store::external_storage::FeatureExternalStorage::open(
                aggregate.join("external/builtin.sub-worker"),
            )
            .unwrap()
            .with_parent_retention(crate::retention::runtime_session_retention(root), parent);
            storage.publish_registry(b"\xffopaque registry").unwrap();
            let mut children = Vec::new();
            for name in ["child", "grandchild"] {
                let session = session_store::new_session_id();
                let child = storage
                    .child_store(uuid::Uuid::now_v7(), name, true)
                    .unwrap();
                let mut metadata = session_store::WorkerMetadata::new(
                    name,
                    Some(session_store::WorkerActiveSegmentRef::pending_segment(
                        session,
                    )),
                );
                metadata.workspace_id = Some("workspace-a".into());
                child.write(&metadata).unwrap();
                children.push(session);
            }
            (storage, children)
        }

        #[test]
        fn parent_source_erase_reopens_after_fence_and_torn_child_without_touching_replacements() {
            use crate::runtime::parent_erase::{FailurePoint, inject_failure};
            for archived in [false, true] {
                for point in [FailurePoint::ParentFenced, FailurePoint::PartialChild] {
                    let root = tempfile::tempdir().unwrap();
                    let runtime = Runtime::with_fs_store_and_execution_backend(
                        FsRuntimeStoreOptions::new(root.path()).with_runtime_id("runtime-a"),
                        Arc::new(TestExecutionBackend::default()),
                    )
                    .unwrap();
                    runtime.bind_runtime_identity("runtime-a").unwrap();
                    runtime.store_config_bundle(test_bundle()).unwrap();
                    let scope = scope("workspace-a", "server-a");
                    let worker = runtime
                        .create_worker_scoped(
                            &scope,
                            scoped_task_request("retry parent erase", "workspace-a"),
                        )
                        .unwrap();
                    runtime
                        .stop_worker_scoped(&scope, &worker.worker_ref, None)
                        .unwrap();
                    let owner = worker.worker_ref.worker_id;
                    let parent = session_store::new_session_id();
                    let (storage, children) = seed_external(root.path(), owner, parent);
                    let aggregate = root.path().join("workers").join(owner.to_string());
                    let request = WorkerRetentionExecutionRequest {
                        operation_id: "parent-retry-freeze".into(),
                        input_fingerprint: "parent-retry-input".into(),
                        archive_id: Some("parent-retry-archive".into()),
                        workspace_id: "workspace-a".into(),
                        source_runtime_id: "runtime-a".into(),
                        worker_id: owner,
                        source_created_at: "2026-01-01T00:00:00Z".into(),
                        removed_at: "2026-01-02T00:00:00Z".into(),
                        effective_profile: None,
                        retention_class: None,
                        policy_id: "test".into(),
                        session_disposition: crate::retention::SessionDisposition::Archive,
                        diagnostics_disposition: crate::retention::DiagnosticsDisposition::Purge,
                    };
                    FsWorkerRetentionProvider::new(root.path())
                        .commit_session_archive_fixture(&request)
                        .unwrap();
                    let source = if archived {
                        runtime_api::SessionPublicSource::Archived {
                            archive_id: "parent-retry-archive".into(),
                        }
                    } else {
                        runtime_api::SessionPublicSource::Retained { worker_id: owner }
                    };
                    let unrelated_parent = session_store::new_session_id();
                    let unrelated_worker = runtime
                        .create_worker_scoped(
                            &scope,
                            scoped_task_request("unrelated parent erase source", "workspace-a"),
                        )
                        .unwrap();
                    runtime
                        .stop_worker_scoped(&scope, &unrelated_worker.worker_ref, None)
                        .unwrap();
                    let (unrelated_storage, unrelated_children) = seed_external(
                        root.path(),
                        unrelated_worker.worker_ref.worker_id,
                        unrelated_parent,
                    );
                    let unrelated_registry = unrelated_storage.read_registry().unwrap().unwrap();
                    inject_failure(point);
                    let interruption = runtime
                        .delete_session_public_source_scoped(
                            &scope,
                            &source,
                            &parent.to_string(),
                            SessionDeletionIntent::ErasePermanently,
                        )
                        .unwrap_err();
                    assert!(
                        interruption
                            .to_string()
                            .contains("injected parent erase interruption"),
                        "archived={archived} phase={}: {interruption:?}",
                        point as u8
                    );
                    let retention = crate::retention::runtime_session_retention(root.path());
                    assert!(
                        matches!(retention.ensure_live(parent), Err(session_store::StoreError::SessionErased(id)) if id == parent)
                    );
                    assert!(aggregate.join("external").exists());
                    drop(storage);
                    drop(runtime);
                    let replacement = if archived {
                        std::fs::remove_dir_all(aggregate.join("external")).unwrap();
                        std::fs::remove_dir_all(aggregate.join("session")).unwrap();
                        let replacement = session_store::new_session_id();
                        let (storage, children) = seed_external(root.path(), owner, replacement);
                        Some((storage, replacement, children))
                    } else {
                        None
                    };
                    let reopened = Runtime::with_fs_store_and_execution_backend(
                        FsRuntimeStoreOptions::new(root.path()).with_runtime_id("runtime-a"),
                        Arc::new(TestExecutionBackend::default()),
                    )
                    .unwrap();
                    reopened.bind_runtime_identity("runtime-a").unwrap();
                    // A foreign Workspace and an ordinary-delete intent cannot adopt
                    // the erased source checkpoint to bypass current authority.
                    assert!(
                        reopened
                            .delete_session_public_source_scoped(
                                &super::scope("workspace-other", "server-a"),
                                &source,
                                &parent.to_string(),
                                SessionDeletionIntent::ErasePermanently
                            )
                            .is_err()
                    );
                    assert!(
                        reopened
                            .delete_session_public_source_scoped(
                                &scope,
                                &source,
                                &parent.to_string(),
                                SessionDeletionIntent::Ordinary
                            )
                            .is_err()
                    );
                    for _ in 0..2 {
                        reopened
                            .delete_session_public_source_scoped(
                                &scope,
                                &source,
                                &parent.to_string(),
                                SessionDeletionIntent::ErasePermanently,
                            )
                            .unwrap();
                    }
                    assert!(
                        !root
                            .path()
                            .join("archives/workers/parent-retry-archive/session")
                            .exists()
                    );
                    for session in std::iter::once(parent).chain(children) {
                        assert!(
                            matches!(retention.ensure_live(session), Err(session_store::StoreError::SessionErased(id)) if id == session)
                        );
                    }
                    if let Some((storage, session, children)) = replacement {
                        assert!(
                            aggregate
                                .join("external/builtin.sub-worker/registry.json")
                                .is_file()
                        );
                        storage.publish_registry(b"replacement still live").unwrap();
                        for session in std::iter::once(session).chain(children) {
                            retention.ensure_live(session).unwrap();
                        }
                    } else {
                        assert!(!aggregate.join("external").exists());
                        assert!(!aggregate.join("session").exists());
                    }
                    assert_eq!(
                        unrelated_storage.read_registry().unwrap().unwrap(),
                        unrelated_registry
                    );
                    for session in std::iter::once(unrelated_parent).chain(unrelated_children) {
                        retention.ensure_live(session).unwrap();
                    }
                }
            }
        }

        #[test]
        fn stopped_parent_source_delete_honors_descendant_pin_and_erases_exact_external_tree() {
            let root = tempfile::tempdir().unwrap();
            let runtime = Runtime::with_fs_store_and_execution_backend(
                FsRuntimeStoreOptions::new(root.path()).with_runtime_id("runtime-a"),
                Arc::new(TestExecutionBackend::default()),
            )
            .unwrap();
            runtime.store_config_bundle(test_bundle()).unwrap();
            let scope = scope("workspace-a", "server-a");
            let worker = runtime
                .create_worker_scoped(
                    &scope,
                    scoped_task_request("delete external Sessions", "workspace-a"),
                )
                .unwrap();
            runtime
                .stop_worker_scoped(&scope, &worker.worker_ref, None)
                .unwrap();
            let parent = session_store::new_session_id();
            let owner = worker.worker_ref.worker_id;
            let (storage, children) = seed_external(root.path(), owner, parent);
            let aggregate = root.path().join("workers").join(owner.to_string());
            let unrelated = root
                .path()
                .join("workers")
                .join(WorkerId::now_v7().to_string())
                .join("external");
            std::fs::create_dir_all(&unrelated).unwrap();
            std::fs::write(unrelated.join("sentinel"), b"unrelated stopped data").unwrap();
            let retention = crate::retention::runtime_session_retention(root.path());
            let pin = SessionRetentionPin(uuid::Uuid::now_v7());
            retention
                .retain_before_publication(children[1], pin)
                .unwrap();
            let source = runtime_api::SessionPublicSource::Retained { worker_id: owner };
            assert!(
                runtime
                    .delete_session_public_source_scoped(
                        &scope,
                        &source,
                        &parent.to_string(),
                        SessionDeletionIntent::Ordinary
                    )
                    .is_err()
            );
            assert!(aggregate.join("session").is_dir());
            assert!(aggregate.join("external").is_dir());
            assert_eq!(retention.pins(children[1]).unwrap(), [pin]);
            runtime
                .delete_session_public_source_scoped(
                    &scope,
                    &source,
                    &parent.to_string(),
                    SessionDeletionIntent::ErasePermanently,
                )
                .unwrap();
            assert!(!aggregate.join("session").exists());
            assert!(!aggregate.join("external").exists());
            assert!(aggregate.join("metadata.json").is_file());
            let reopened = crate::retention::runtime_session_retention(root.path());
            for session in std::iter::once(parent).chain(children) {
                assert!(
                    matches!(reopened.ensure_live(session), Err(session_store::StoreError::SessionErased(id)) if id == session)
                );
                assert!(reopened.pins(session).unwrap().is_empty());
            }
            assert!(storage.publish_registry(b"late publication").is_err());
            assert_eq!(
                std::fs::read(unrelated.join("sentinel")).unwrap(),
                b"unrelated stopped data"
            );
        }

        #[test]
        fn archived_parent_erase_does_not_delete_same_worker_different_session_external_tree() {
            let root = tempfile::tempdir().unwrap();
            let owner = WorkerId::now_v7();
            let parent = session_store::new_session_id();
            let (storage, children) = seed_external(root.path(), owner, parent);
            let provider = FsWorkerRetentionProvider::new(root.path());
            let request = WorkerRetentionExecutionRequest {
                operation_id: "external-freeze".into(),
                input_fingerprint: "external-freeze-input".into(),
                archive_id: Some("external-archive".into()),
                workspace_id: "workspace-a".into(),
                source_runtime_id: "runtime-a".into(),
                worker_id: owner,
                source_created_at: "2026-01-01T00:00:00Z".into(),
                removed_at: "2026-01-02T00:00:00Z".into(),
                effective_profile: None,
                retention_class: None,
                policy_id: "test".into(),
                session_disposition: crate::retention::SessionDisposition::Archive,
                diagnostics_disposition: crate::retention::DiagnosticsDisposition::Purge,
            };
            let manifest = provider.commit_session_archive_fixture(&request).unwrap();
            drop(storage);
            let aggregate = root.path().join("workers").join(owner.to_string());
            std::fs::remove_dir_all(&aggregate).unwrap();
            let replacement = session_store::new_session_id();
            let (_replacement_storage, replacement_children) =
                seed_external(root.path(), owner, replacement);
            let external = aggregate.join("external/builtin.sub-worker/registry.json");
            let before = std::fs::read(&external).unwrap();
            let archived_root = root
                .path()
                .join("archives/workers/external-archive/session");
            let retention = crate::retention::runtime_session_retention(root.path());
            let pin = SessionRetentionPin(uuid::Uuid::now_v7());
            retention
                .retain_before_publication(children[1], pin)
                .unwrap();
            assert!(
                delete_parent_session_source(
                    root.path(),
                    &archived_root,
                    Some(&manifest),
                    owner,
                    "workspace-a",
                    parent,
                    SessionDeletionIntent::Ordinary
                )
                .is_err()
            );
            assert!(archived_root.join("external").is_dir());
            assert_eq!(retention.pins(children[1]).unwrap(), [pin]);
            delete_parent_session_source(
                root.path(),
                &archived_root,
                Some(&manifest),
                owner,
                "workspace-a",
                parent,
                SessionDeletionIntent::ErasePermanently,
            )
            .unwrap();
            assert!(!archived_root.exists());
            assert!(aggregate.join("session").is_dir());
            assert_eq!(std::fs::read(&external).unwrap(), before);
            let retention = crate::retention::runtime_session_retention(root.path());
            for session in std::iter::once(replacement).chain(replacement_children) {
                retention.ensure_live(session).unwrap();
            }
            for session in std::iter::once(parent).chain(children) {
                assert!(
                    matches!(retention.ensure_live(session), Err(session_store::StoreError::SessionErased(id)) if id == session)
                );
            }
        }
    }

    mod create_failure_tests {
        use super::*;
        include!("runtime/create_failure_tests.rs");
    }

    #[cfg(feature = "fs-store")]
    mod create_rollback_tests {
        //! Connect the real create/rollback path to FsRuntimeStore and reopen its disk state.
        //! Only execution startup is a fixture. Filesystem topology faults are injected after
        //! the initial record is durable; existing write hooks cover Worker writes, not these
        //! delete/snapshot boundaries. Run with the normal worker-runtime library tests.
        use super::*;
        use error_contract::{
            DecodeFailure, FailureFacts, InternalTransfer, OperationContext, project_failure,
        };
        use protocol::startup_failure::{
            RuntimeStartupCause, StartupCleanup, StartupCleanupFailure, StartupFailureAttachment,
            StartupResourceFacts, StartupResources, StartupStage,
        };

        #[derive(Clone, Copy)]
        enum Fault {
            None,
            RecordDelete,
            SnapshotSave,
        }

        fn primary_failure() -> WorkerExecutionResult {
            let mut facts = FailureFacts::new(RuntimeStartupCause {
                reason: protocol::startup_failure::RuntimeStartupReason::StartupFailed,
                stage: StartupStage::Controller,
            })
            .unwrap();
            facts
                .with_context(OperationContext::new("worker_startup", "runtime").unwrap())
                .unwrap();
            let projected = project_failure::<InternalTransfer, _>(&facts, &()).unwrap();
            let attachment = StartupFailureAttachment::from_projected(&projected).unwrap();
            let mut result = WorkerExecutionResult::errored(
                WorkerExecutionOperation::Spawn,
                "primary startup failure",
            )
            .with_startup_failure(attachment)
            .with_worker_state(protocol::WorkerStatus::Stopped.into());
            result.push_secondary_failure(StartupSecondaryFailure::Cleanup {
                failure: StartupCleanupFailure::Workdir,
            });
            result.startup_resources = Some(StartupResourceFacts {
                resources: StartupResources::Unproven,
                cleanup: StartupCleanup::Failed(StartupCleanupFailure::Workdir),
                durable_effects_possible: true,
            });
            result
        }

        include!("runtime/create_reconciliation_tests.rs");

        fn check_rollback(fault: Fault) {
            let primary = primary_failure();
            for spawn_result in [
                WorkerExecutionSpawnResult::Rejected(primary.clone()),
                WorkerExecutionSpawnResult::RolledBack(primary.clone()),
                WorkerExecutionSpawnResult::Errored(primary.clone()),
            ] {
                let root = tempfile::tempdir().unwrap();
                let store_root = root.path().join("runtime");
                let options =
                    FsRuntimeStoreOptions::new(&store_root).with_runtime_id("create-rollback");
                let backend = Arc::new(TestExecutionBackend::default());
                let runtime =
                    Runtime::with_fs_store_and_execution_backend(options.clone(), backend.clone())
                        .unwrap();
                runtime.store_config_bundle(test_bundle()).unwrap();
                let request = task_request("failed create rollback");
                let worker_ref = WorkerRef::new(request.worker_id);
                let worker_dir = store_root
                    .join("workers")
                    .join(request.worker_id.to_string());
                let runtime_path = store_root.join("runtime.json");
                let saved_snapshot = root.path().join("saved-runtime.json");
                let record_fault_path = worker_dir.join("metadata.json");
                *backend.spawn_result.lock().unwrap() = Some(spawn_result);
                *backend.before_spawn_result.lock().unwrap() = Some(Box::new({
                    let worker_dir = worker_dir.clone();
                    let runtime_path = runtime_path.clone();
                    let saved_snapshot = saved_snapshot.clone();
                    let record_fault_path = record_fault_path.clone();
                    move || {
                        assert!(worker_dir.join("worker.json").is_file());
                        match fault {
                            Fault::None => {}
                            Fault::RecordDelete => {
                                // Reading a directory as metadata fails before aggregate removal.
                                std::fs::create_dir(record_fault_path).unwrap();
                            }
                            Fault::SnapshotSave => {
                                std::fs::rename(&runtime_path, saved_snapshot).unwrap();
                                std::fs::create_dir(runtime_path).unwrap();
                            }
                        }
                    }
                }));

                let error = runtime.create_worker(request).unwrap_err();
                let RuntimeError::WorkerExecutionRejected {
                    worker_id,
                    operation,
                    outcome,
                    message,
                    result,
                } = error
                else {
                    panic!("rollback must not replace the primary execution result: {error:?}");
                };
                assert_eq!(worker_id, worker_ref.worker_id);
                assert_eq!(operation, primary.operation);
                assert_eq!(outcome, primary.outcome);
                assert_eq!(message, primary.message_or_default());
                let mut expected = primary.clone();
                match fault {
                    Fault::None => {}
                    Fault::RecordDelete => {
                        expected.push_secondary_failure(StartupSecondaryFailure::Persistence {
                            phase: StartupFailurePhase::RuntimeRecordDelete,
                            outcome: StartupPersistenceOutcome::OutcomeUnknown,
                        });
                    }
                    Fault::SnapshotSave => {
                        expected.push_secondary_failure(StartupSecondaryFailure::Persistence {
                            phase: StartupFailurePhase::RuntimeRecordDelete,
                            outcome: StartupPersistenceOutcome::Persisted,
                        });
                        expected.push_secondary_failure(StartupSecondaryFailure::Persistence {
                            phase: StartupFailurePhase::RuntimeSnapshotSave,
                            outcome: StartupPersistenceOutcome::OutcomeUnknown,
                        });
                    }
                }
                assert_eq!(
                    result, expected,
                    "primary facts and existing cleanup must survive"
                );
                let Some(DecodeFailure::Known(decoded)) =
                    result.startup_failure::<RuntimeStartupCause>()
                else {
                    panic!("primary typed cause must remain decodable");
                };
                assert_eq!(decoded.facts().cause().stage, StartupStage::Controller);
                assert_eq!(
                    decoded.facts().context().operations,
                    vec![OperationContext::new("worker_startup", "runtime").unwrap()]
                );

                let record_retained = matches!(fault, Fault::RecordDelete);
                assert_eq!(worker_dir.join("worker.json").is_file(), record_retained);
                assert_eq!(runtime.worker_detail(&worker_ref).is_ok(), record_retained);
                match fault {
                    Fault::RecordDelete => {
                        let persisted = runtime_store(&runtime)
                            .read_worker_record(&worker_ref)
                            .unwrap();
                        assert_eq!(persisted.worker_ref, worker_ref);
                        assert!(
                            runtime_store(&runtime)
                                .load_runtime_state()
                                .unwrap()
                                .workers
                                .contains_key(&worker_ref.worker_id)
                        );
                        // Remove only the injected obstruction, never the retained record.
                        std::fs::remove_dir(record_fault_path).unwrap();
                    }
                    Fault::SnapshotSave => {
                        assert!(runtime_path.is_dir());
                        assert!(runtime_store(&runtime).load_runtime_state().is_err());
                    }
                    Fault::None => {
                        assert!(
                            !runtime_store(&runtime)
                                .load_runtime_state()
                                .unwrap()
                                .workers
                                .contains_key(&worker_ref.worker_id)
                        );
                    }
                }
                drop(runtime);
                drop(backend);
                if matches!(fault, Fault::SnapshotSave) {
                    assert!(Runtime::with_fs_store(options.clone()).is_err());
                    // Repair the injected obstruction with the last durable snapshot,
                    // not a new snapshot synthesized from the in-memory rollback.
                    std::fs::remove_dir(runtime_path.clone()).unwrap();
                    std::fs::rename(saved_snapshot, runtime_path).unwrap();
                }
                let reopened = Runtime::with_fs_store(options).unwrap();
                assert_eq!(reopened.worker_detail(&worker_ref).is_ok(), record_retained);
                assert_eq!(
                    runtime_store(&reopened)
                        .load_runtime_state()
                        .unwrap()
                        .workers
                        .contains_key(&worker_ref.worker_id),
                    record_retained
                );
            }
        }

        #[test]
        fn create_rollback_success_preserves_primary_and_existing_cleanup() {
            check_rollback(Fault::None);
        }

        #[test]
        fn create_rollback_record_delete_failure_preserves_primary_and_retained_record() {
            check_rollback(Fault::RecordDelete);
        }

        #[test]
        fn create_rollback_snapshot_failure_preserves_primary_and_confirmed_record_deletion() {
            check_rollback(Fault::SnapshotSave);
        }
    }

    fn test_command() -> protocol::WorkerCommandEnvelope {
        protocol::WorkerCommandEnvelope { command_id: 1 }
    }

    #[test]
    fn repository_resource_failures_keep_typed_credential_diagnostics() {
        let cases = [
            (
                BackendResourceError::Expired,
                "repository_access_credential_expired",
            ),
            (
                BackendResourceError::MissingResource,
                "repository_access_credential_unavailable",
            ),
            (
                BackendResourceError::Timeout,
                "repository_access_resource_fetch_timeout",
            ),
            (
                BackendResourceError::Unauthorized {
                    message: "denied".to_string(),
                },
                "repository_access_credential_unauthorized",
            ),
        ];
        for (error, expected_code) in cases {
            let RuntimeError::WorkingDirectory(diagnostic) = repository_resource_error(error)
            else {
                panic!("Repository resource failure lost its typed diagnostic")
            };
            assert_eq!(diagnostic.code, expected_code);
        }
    }

    fn internal_worker_ref(
        session_id: &str,
        parent_session_id: Option<&str>,
    ) -> protocol::InternalWorkerRef {
        protocol::InternalWorkerRef {
            session_id: session_id.to_string(),
            parent_session_id: parent_session_id.map(str::to_string),
            name: session_id.to_string(),
            kind: protocol::InternalWorkerKind::SubWorker,
        }
    }

    fn internal_worker_status_event(
        worker: protocol::InternalWorkerRef,
        status: protocol::WorkerStatus,
    ) -> protocol::Event {
        protocol::Event::InternalWorker {
            worker,
            event: Box::new(protocol::Event::WorkerState {
                snapshot: status.into(),
            }),
        }
    }

    fn internal_worker_snapshot(
        worker: protocol::InternalWorkerRef,
        status: protocol::WorkerStatus,
        internal_workers: Vec<protocol::InternalWorkerSnapshot>,
    ) -> protocol::InternalWorkerSnapshot {
        protocol::InternalWorkerSnapshot {
            worker,
            status,
            state: Some(status.into()),
            greeting: None,
            session: Some(protocol::SessionSnapshot {
                pending_submissions: protocol::PendingSubmissionsSnapshot::default(),
                entries: Vec::new(),
            }),
            in_flight: protocol::InFlightSnapshot::default(),
            error: None,
            internal_workers,
            sub_worker_restore_diagnostics: Vec::new(),
        }
    }

    fn parent_snapshot(internal_workers: Vec<protocol::InternalWorkerSnapshot>) -> protocol::Event {
        protocol::Event::Snapshot {
            session: protocol::SessionSnapshot {
                pending_submissions: protocol::PendingSubmissionsSnapshot::default(),
                entries: Vec::new(),
            },
            greeting: protocol::Greeting {
                worker_name: "parent".to_string(),
                cwd: "/tmp".to_string(),
                provider: "test".to_string(),
                model: "test".to_string(),
                scope_summary: String::new(),
                tools: Vec::new(),
                context_window: 0,
                context_tokens: 0,
                reasoning: None,
                context_usage: None,
            },
            state: protocol::WorkerStatus::Idle.into(),
            in_flight: protocol::InFlightSnapshot::default(),
            internal_workers,
            sub_worker_restore_diagnostics: Vec::new(),
        }
    }

    #[test]
    fn command_replay_does_not_rewrite_internal_worker_activity() {
        let mut activity = InternalWorkerActivityProjection::default();
        let child = internal_worker_ref("command-child", None);
        RuntimeState::update_internal_worker_activity(
            &mut activity,
            &internal_worker_status_event(child.clone(), protocol::WorkerStatus::Running),
        );
        for command in [
            protocol::WorkerCommandKind::Cancel,
            protocol::WorkerCommandKind::Compact,
        ] {
            let replay = protocol::Event::InternalWorker {
                worker: child.clone(),
                event: Box::new(protocol::Event::CommandAcknowledged {
                    acknowledgement: protocol::WorkerCommandAcknowledgement {
                        command_id: 1,
                        command,
                        disposition: protocol::WorkerCommandDisposition::Accepted,
                        state: protocol::WorkerStateSnapshot::initial(),
                    },
                }),
            };
            RuntimeState::update_internal_worker_activity(&mut activity, &replay);
            assert_eq!(
                activity.workers["command-child"]
                    .snapshot
                    .as_ref()
                    .map(protocol::WorkerStateSnapshot::catalog_status),
                Some(protocol::WorkerStatus::Running)
            );
        }
    }

    #[test]
    fn internal_worker_activity_tracks_running_children_independently() {
        let mut activity = InternalWorkerActivityProjection::default();
        assert!(RuntimeState::update_internal_worker_activity(
            &mut activity,
            &internal_worker_status_event(
                internal_worker_ref("child-a", None),
                protocol::WorkerStatus::Running,
            ),
        ));
        assert!(!RuntimeState::update_internal_worker_activity(
            &mut activity,
            &internal_worker_status_event(
                internal_worker_ref("child-b", None),
                protocol::WorkerStatus::Running,
            ),
        ));
        assert!(!RuntimeState::update_internal_worker_activity(
            &mut activity,
            &internal_worker_status_event(
                internal_worker_ref("child-a", None),
                protocol::WorkerStatus::Idle,
            ),
        ));
        assert!(RuntimeState::update_internal_worker_activity(
            &mut activity,
            &internal_worker_status_event(
                internal_worker_ref("child-b", None),
                protocol::WorkerStatus::Stopped,
            ),
        ));
    }

    #[test]
    fn nested_internal_worker_activity_reaches_the_parent_projection() {
        let mut activity = InternalWorkerActivityProjection::default();
        let direct_child = internal_worker_ref("child", None);
        let nested_running = protocol::Event::InternalWorker {
            worker: direct_child.clone(),
            event: Box::new(internal_worker_status_event(
                internal_worker_ref("grandchild", Some("child")),
                protocol::WorkerStatus::Running,
            )),
        };
        assert!(RuntimeState::update_internal_worker_activity(
            &mut activity,
            &nested_running,
        ));

        let nested_idle = protocol::Event::InternalWorker {
            worker: direct_child,
            event: Box::new(internal_worker_status_event(
                internal_worker_ref("grandchild", Some("child")),
                protocol::WorkerStatus::Idle,
            )),
        };
        assert!(RuntimeState::update_internal_worker_activity(
            &mut activity,
            &nested_idle,
        ));
    }

    #[test]
    fn parent_snapshot_replaces_stale_internal_worker_activity() {
        let mut activity = InternalWorkerActivityProjection::default();
        RuntimeState::update_internal_worker_activity(
            &mut activity,
            &internal_worker_status_event(
                internal_worker_ref("child-a", None),
                protocol::WorkerStatus::Running,
            ),
        );
        let snapshot = parent_snapshot(Vec::new());
        assert!(RuntimeState::update_internal_worker_activity(
            &mut activity,
            &snapshot,
        ));
        assert!(activity.workers.is_empty());
        assert!(activity.removed_workers.is_empty());
    }

    #[test]
    fn internal_worker_removal_is_session_fenced_until_parent_snapshot() {
        let mut activity = InternalWorkerActivityProjection::default();
        let child_a = internal_worker_ref("child-a", None);
        let child_b = internal_worker_ref("child-b", None);

        assert!(RuntimeState::update_internal_worker_activity(
            &mut activity,
            &internal_worker_status_event(child_a.clone(), protocol::WorkerStatus::Running),
        ));
        assert!(!RuntimeState::update_internal_worker_activity(
            &mut activity,
            &internal_worker_status_event(child_b.clone(), protocol::WorkerStatus::Running),
        ));

        assert!(!RuntimeState::update_internal_worker_activity(
            &mut activity,
            &protocol::Event::InternalWorkerRemoved { worker: child_a },
        ));
        assert!(!activity.workers.contains_key("child-a"));
        assert!(activity.removed_workers.contains_key("child-a"));
        assert!(activity.has_running_worker());

        assert!(RuntimeState::update_internal_worker_activity(
            &mut activity,
            &protocol::Event::InternalWorkerRemoved {
                worker: child_b.clone(),
            },
        ));
        assert!(!activity.has_running_worker());

        assert!(!RuntimeState::update_internal_worker_activity(
            &mut activity,
            &internal_worker_status_event(child_b.clone(), protocol::WorkerStatus::Running),
        ));
        assert!(!activity.workers.contains_key("child-b"));
        assert!(!activity.has_running_worker());

        assert!(RuntimeState::update_internal_worker_activity(
            &mut activity,
            &parent_snapshot(vec![internal_worker_snapshot(
                child_b,
                protocol::WorkerStatus::Running,
                Vec::new(),
            )]),
        ));
        assert!(activity.has_running_worker());
        assert!(activity.removed_workers.is_empty());
    }

    #[test]
    fn nested_internal_worker_removal_discards_descendants_and_late_events() {
        let mut activity = InternalWorkerActivityProjection::default();
        let child = internal_worker_ref("child", None);
        let grandchild = internal_worker_ref("grandchild", Some("child"));
        let great_grandchild = internal_worker_ref("great-grandchild", Some("grandchild"));

        assert!(!RuntimeState::update_internal_worker_activity(
            &mut activity,
            &internal_worker_status_event(child.clone(), protocol::WorkerStatus::Idle),
        ));
        assert!(RuntimeState::update_internal_worker_activity(
            &mut activity,
            &protocol::Event::InternalWorker {
                worker: child.clone(),
                event: Box::new(internal_worker_status_event(
                    grandchild.clone(),
                    protocol::WorkerStatus::Running,
                )),
            },
        ));
        assert!(!RuntimeState::update_internal_worker_activity(
            &mut activity,
            &protocol::Event::InternalWorker {
                worker: child.clone(),
                event: Box::new(protocol::Event::InternalWorker {
                    worker: grandchild.clone(),
                    event: Box::new(internal_worker_status_event(
                        great_grandchild,
                        protocol::WorkerStatus::Running,
                    )),
                }),
            },
        ));

        assert!(RuntimeState::update_internal_worker_activity(
            &mut activity,
            &protocol::Event::InternalWorker {
                worker: child.clone(),
                event: Box::new(protocol::Event::InternalWorkerRemoved {
                    worker: grandchild.clone(),
                }),
            },
        ));
        assert!(activity.workers.contains_key("child"));
        assert!(!activity.workers.contains_key("grandchild"));
        assert!(!activity.workers.contains_key("great-grandchild"));
        assert!(activity.removed_workers.contains_key("grandchild"));
        assert!(activity.removed_workers.contains_key("great-grandchild"));
        assert!(!activity.has_running_worker());

        assert!(!RuntimeState::update_internal_worker_activity(
            &mut activity,
            &protocol::Event::InternalWorker {
                worker: child,
                event: Box::new(internal_worker_status_event(
                    grandchild,
                    protocol::WorkerStatus::Running,
                )),
            },
        ));
        assert!(!activity.has_running_worker());
        assert!(!activity.workers.contains_key("grandchild"));
    }

    #[test]
    fn runtime_identity_binding_is_immutable_and_host_owned() {
        let runtime = Runtime::new_memory();
        runtime.bind_runtime_identity("runtime-a").unwrap();
        runtime.bind_runtime_identity("runtime-a").unwrap();
        assert!(runtime.bind_runtime_identity("runtime-b").is_err());
        assert_eq!(
            runtime.lock().unwrap().runtime_identity.as_deref(),
            Some("runtime-a")
        );
    }

    #[test]
    fn typed_segments_allow_empty_flat_content() {
        let input = WorkerInput {
            kind: WorkerInputKind::User,
            content: String::new(),
            source: None,
            submission_request_id: None,
            segments: Some(vec![protocol::Segment::Flow {
                selector: "builtin:coder-review".to_string(),
            }]),
        };
        assert!(validate_worker_input(&input).is_ok());
    }

    #[test]
    fn empty_user_input_without_segments_is_rejected() {
        let input = WorkerInput {
            kind: WorkerInputKind::User,
            content: String::new(),
            source: None,
            submission_request_id: None,
            segments: Some(Vec::new()),
        };
        assert!(matches!(
            validate_worker_input(&input),
            Err(RuntimeError::InvalidRequest(_))
        ));
    }

    #[test]
    fn typed_flow_segments_allow_empty_initial_flat_content() {
        let mut request = task_request("flow");
        request.initial_input = Some(WorkerInput {
            kind: WorkerInputKind::User,
            content: String::new(),
            source: None,
            submission_request_id: None,
            segments: Some(vec![protocol::Segment::Flow {
                selector: "builtin:coder-review".to_string(),
            }]),
        });
        assert!(validate_create_worker_request(&request).is_ok());
    }

    fn test_profile_source_archive() -> crate::profile_archive::ProfileSourceArchive {
        crate::profile_archive::ProfileSourceArchive::build(
            crate::profile_archive::ProfileSourceArchiveInput {
                id: "test-profile-source".to_string(),
                entrypoints: BTreeMap::from([(
                    "builtin:coder".to_string(),
                    "profiles/coder.dcdl".to_string(),
                )]),
                imports: BTreeMap::new(),
                sources: BTreeMap::from([("profiles/coder.dcdl".to_string(), "{}".to_string())]),
            },
        )
        .unwrap()
    }

    fn task_request(_objective: &str) -> CreateWorkerRequest {
        let profile = ProfileSelector::Builtin("builtin:coder".to_string());
        let bundle = test_bundle_for_profile(profile.clone());
        CreateWorkerRequest {
            plugin_execution: None,
            worker_id: WorkerId::now_v7(),
            create_fingerprint: "test-create".to_string(),
            profile,
            display_name: None,
            profile_source: crate::catalog::ProfileSourceArchiveSource::Embedded {
                archive: test_profile_source_archive(),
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
    fn job_creation_lookup_checks_saved_identity_without_activating_or_resubmitting() {
        let (runtime, backend) = runtime_and_backend();
        let mut request = scoped_task_request("saved allocation", "workspace-a");
        let binding = crate::catalog::BackendJobExecutionBinding {
            job_id: "job-1".into(),
            attempt_id: "attempt-1".into(),
            input_digest: Some(format!("sha256:{}", "a".repeat(64))),
            subjektiv_consolidation: false,
            subjektiv_journal: false,
        };
        request.backend_job = Some(binding.clone());
        let worker = runtime
            .create_worker_scoped(&scope("workspace-a", "server-a"), request.clone())
            .unwrap();
        let bindings_before = backend.job_bindings.lock().unwrap().clone();
        let activations_before = backend.activation_operation_ids.lock().unwrap().clone();
        let query = |workspace: &str,
                     fingerprint: &str,
                     binding: &crate::catalog::BackendJobExecutionBinding| {
            runtime.lookup_job_worker_creation(workspace, &worker.worker_ref, fingerprint, binding)
        };
        assert!(
            query("workspace-a", &request.create_fingerprint, &binding)
                .unwrap()
                .is_some()
        );
        assert!(query("workspace-b", &request.create_fingerprint, &binding).is_err());
        assert!(query("workspace-a", "foreign-fingerprint", &binding).is_err());
        let mut foreign = binding.clone();
        foreign.attempt_id = "attempt-other".into();
        assert!(query("workspace-a", &request.create_fingerprint, &foreign).is_err());
        foreign = binding.clone();
        foreign.input_digest = Some("foreign-input".into());
        assert!(query("workspace-a", &request.create_fingerprint, &foreign).is_err());
        let mut absent = worker.worker_ref.clone();
        absent.worker_id = WorkerId::now_v7();
        assert!(
            runtime
                .lookup_job_worker_creation(
                    "workspace-a",
                    &absent,
                    &request.create_fingerprint,
                    &binding
                )
                .unwrap()
                .is_none()
        );
        assert_eq!(*backend.job_bindings.lock().unwrap(), bindings_before);
        assert_eq!(
            *backend.activation_operation_ids.lock().unwrap(),
            activations_before
        );
        assert!(backend.dispatched_inputs.lock().unwrap().is_empty());
        assert_eq!(*backend.restore_count.lock().unwrap(), 0);
    }

    #[cfg(feature = "fs-store")]
    #[test]
    fn backend_job_binding_survives_restart_and_restore_without_profile_inference() {
        let dir = tempfile::tempdir().unwrap();
        let options = crate::fs_store::FsRuntimeStoreOptions {
            root: dir.path().join("runtime"),
            runtime_id: "job-runtime".into(),
            display_name: None,
        };
        let backend = Arc::new(TestExecutionBackend::default());
        let runtime =
            Runtime::with_fs_store_and_execution_backend(options.clone(), backend.clone()).unwrap();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let mut request = task_request("bound Job");
        request.workspace_api = Some(WorkspaceApiRef {
            workspace_id: "local".into(),
            base_url: "https://backend.invalid".into(),
        });
        request.backend_job = Some(crate::catalog::BackendJobExecutionBinding {
            job_id: "job-1".into(),
            attempt_id: "attempt-1".into(),
            input_digest: Some(format!("sha256:{}", "a".repeat(64))),
            subjektiv_consolidation: false,
            subjektiv_journal: false,
        });
        let owner = scope("local", "server-job-test");
        let created = runtime
            .create_worker_scoped(&owner, request.clone())
            .unwrap();
        assert_eq!(
            backend.job_bindings.lock().unwrap().as_slice(),
            &[request.backend_job.clone()]
        );
        let mut changed = request.clone();
        changed.backend_job.as_mut().unwrap().attempt_id = "attempt-other".into();
        assert!(runtime.create_worker_scoped(&owner, changed).is_err());
        drop(runtime);
        let restored_backend = Arc::new(TestExecutionBackend::default());
        let restored =
            Runtime::with_fs_store_and_execution_backend(options, restored_backend.clone())
                .unwrap();
        assert_eq!(
            restored
                .lock()
                .unwrap()
                .worker(&created.worker_ref)
                .unwrap()
                .request
                .as_ref()
                .unwrap()
                .backend_job,
            request.backend_job
        );
        restored
            .restore_worker(
                &created.worker_ref,
                restored.test_restore_request(&created.worker_ref),
            )
            .unwrap();
        assert_eq!(
            restored_backend.job_bindings.lock().unwrap().as_slice(),
            &[request.backend_job]
        );
    }

    #[test]
    fn backend_job_binding_requires_workspace_and_valid_identity() {
        let mut request = task_request("Job binding validation");
        request.backend_job = Some(crate::catalog::BackendJobExecutionBinding {
            job_id: "job-1".into(),
            attempt_id: "attempt-1".into(),
            input_digest: None,
            subjektiv_consolidation: true,
            subjektiv_journal: false,
        });
        assert!(validate_create_worker_request(&request).is_err());
        request.workspace_api = Some(WorkspaceApiRef {
            workspace_id: "local".into(),
            base_url: "https://backend.invalid".into(),
        });
        // Feature-owned connection policy is checked by the selected factory adapter.
        assert!(validate_create_worker_request(&request).is_ok());
        request.backend_job.as_mut().unwrap().attempt_id.clear();
        assert!(validate_create_worker_request(&request).is_err());
    }

    #[test]
    fn durable_worker_request_omits_repository_credentials() {
        let mut request = task_request("worker-secret-redaction");
        request.workdir_attachment_requests = vec![WorkingDirectoryAttachmentRequest {
            alias: workdir::WorkdirAttachmentAlias::new("checkout").unwrap(),
            working_directory: WorkingDirectoryRequest {
                repository: WorkingDirectoryRepository {
                    id: "repository-1".to_string(),
                    provider: "git".to_string(),
                    source: server_api::RepositorySource {
                        kind: server_api::RepositorySourceKind::Ssh,
                        uri: "ssh://git@example.test/repo.git".to_string(),
                    },
                    source_fingerprint: "sha256:source".to_string(),
                    selector: None,
                },
                display_name: None,
                materializer: MaterializerKind::RuntimeGitClone,
                backend_workdir_id: Some("working-directory-1".to_string()),
                materialization: Some(RepositoryMaterializationContext {
                    workspace_id: "workspace-1".to_string(),
                    runtime_id: "runtime-1".to_string(),
                    operation_id: "operation-1".to_string(),
                    config_projection_digest: "sha256:projection".to_string(),
                    ssh: Some(RepositorySshMaterializationAccess {
                        credential_candidates: vec![RepositorySshCredentialCandidate {
                            credential_id: "credential-1".to_string(),
                            public_key_fingerprint: "key-1".into(),
                            private_key: SensitiveString::new("private-key-bytes"),
                        }],
                        host_trust_id: "host-trust-1".to_string(),
                        host_key_fingerprint: "key-1".into(),
                        access: server_api::RepositoryAccessMode::ReadOnly,
                        expires_at_epoch_seconds: u64::MAX,
                        repository_id: "repository-1".to_string(),
                        repository_source_fingerprint: "sha256:source".to_string(),
                        repository_uri: "ssh://git@example.test/repo.git".to_string(),
                        secret_resource: repository_resource_handle(),
                        known_hosts_entry: SensitiveString::new("known-hosts-entry"),
                    }),
                }),
            },
        }];

        let durable = durable_create_worker_request(&request);

        assert!(
            request
                .workdir_attachment_requests
                .first()
                .and_then(|attachment| attachment.working_directory.materialization.as_ref())
                .and_then(|materialization| materialization.ssh.as_ref())
                .is_some()
        );
        assert!(
            durable
                .workdir_attachment_requests
                .first()
                .and_then(|attachment| attachment.working_directory.materialization.as_ref())
                .and_then(|materialization| materialization.ssh.as_ref())
                .is_none()
        );
        let serialized = serde_json::to_string(&durable).unwrap();
        assert!(!serialized.contains("private-key-bytes"));
        assert!(!serialized.contains("known-hosts-entry"));
    }

    fn repository_resource_handle() -> crate::resource::BackendResourceHandle {
        crate::resource::BackendResourceHandle {
            kind: crate::resource::BackendResourceKind::RepositorySshAccess,
            workspace_id: "workspace-1".to_string(),
            scope_id: Some("repository-ssh-access".to_string()),
            runtime_id: Some("runtime-1".to_string()),
            worker_id: None,
            resource_id: "repository-access-1".to_string(),
            digest: "opaque:repository-access-1".to_string(),
            operation: crate::resource::BackendResourceOperation::FetchOnce,
            expires_at_unix_seconds: i64::MAX,
            nonce: "repository-access-1".to_string(),
            max_bytes: crate::resource::DEFAULT_REPOSITORY_SSH_ACCESS_MAX_BYTES,
            content_type: crate::resource::REPOSITORY_SSH_ACCESS_CONTENT_TYPE.to_string(),
            redaction: crate::resource::ResourceRedactionPolicy::RuntimeInternalOnly,
            audit_correlation_id: "repository-access-1".to_string(),
            profile_source_graph: None,
        }
    }

    #[tokio::test]
    async fn repository_access_resource_is_fetched_before_provider_authorization() {
        let (runtime, backend) = runtime_and_backend();
        backend
            .repository_access_available
            .store(true, Ordering::SeqCst);
        runtime.bind_runtime_identity("runtime-1").unwrap();
        let handle = repository_resource_handle();
        runtime
            .install_workspace_backend_resource_client(
                "workspace-1",
                Arc::new(TestRepositoryResourceClient {
                    response: Mutex::new(Some(crate::resource::BackendResourceFetchResponse {
                        kind: crate::resource::BackendResourceKind::RepositorySshAccess,
                        resource_id: handle.resource_id.clone(),
                        digest: handle.digest.clone(),
                        content_type: crate::resource::REPOSITORY_SSH_ACCESS_CONTENT_TYPE
                            .to_string(),
                        bytes: serde_json::to_vec(&RepositorySshAccessSecret {
                            credential_candidates: vec![
                                crate::resource::RepositorySshAccessSecretCandidate {
                                    credential_id: "credential-1".to_string(),
                                    public_key_fingerprint: "key-1".into(),
                                    private_key: "private-key-bytes-1".to_string(),
                                },
                                crate::resource::RepositorySshAccessSecretCandidate {
                                    credential_id: "credential-2".to_string(),
                                    public_key_fingerprint: "key-3".into(),
                                    private_key: "private-key-bytes-2".to_string(),
                                },
                            ],
                            known_hosts_entry: "known-hosts-entry".to_string(),
                        })
                        .unwrap(),
                        audit_correlation_id: handle.audit_correlation_id.clone(),
                    })),
                }),
            )
            .unwrap();
        let request = WorkingDirectoryRepositoryAccessRequest {
            working_directory_id: "working-directory-1".to_string(),
            materialization: RepositoryMaterializationContext {
                workspace_id: "workspace-1".to_string(),
                runtime_id: "runtime-1".to_string(),
                operation_id: "operation-1".to_string(),
                config_projection_digest: "sha256:projection".to_string(),
                ssh: Some(RepositorySshMaterializationAccess {
                    credential_candidates: vec![
                        RepositorySshCredentialCandidate {
                            credential_id: "credential-1".to_string(),
                            public_key_fingerprint: "key-1".into(),
                            private_key: SensitiveString::default(),
                        },
                        RepositorySshCredentialCandidate {
                            credential_id: "credential-2".to_string(),
                            public_key_fingerprint: "key-3".into(),
                            private_key: SensitiveString::default(),
                        },
                    ],
                    host_trust_id: "host-trust-1".to_string(),
                    host_key_fingerprint: "key-1".into(),
                    access: server_api::RepositoryAccessMode::ReadOnly,
                    expires_at_epoch_seconds: u64::MAX,
                    repository_id: "repository-1".to_string(),
                    repository_source_fingerprint: "sha256:source".to_string(),
                    repository_uri: "ssh://git@example.test/repo.git".to_string(),
                    secret_resource: handle,
                    known_hosts_entry: SensitiveString::default(),
                }),
            },
        };

        let replay = request.clone();
        runtime
            .authorize_working_directory_repository_access_from_resource(request)
            .await
            .unwrap();
        assert!(
            runtime
                .authorize_working_directory_repository_access_from_resource(replay)
                .await
                .is_err()
        );

        let accesses = backend.repository_accesses.lock().unwrap();
        assert_eq!(accesses.len(), 1);
        let access = accesses[0].materialization.ssh.as_ref().unwrap();
        assert_eq!(access.credential_candidates.len(), 2);
        assert_eq!(
            access.credential_candidates[0].credential_id,
            "credential-1"
        );
        assert_eq!(
            access.credential_candidates[1].credential_id,
            "credential-2"
        );
        assert_eq!(
            access.credential_candidates[0].private_key.expose(),
            "private-key-bytes-1"
        );
        assert_eq!(
            access.credential_candidates[1].private_key.expose(),
            "private-key-bytes-2"
        );
        assert_eq!(access.known_hosts_entry.expose(), "known-hosts-entry");
    }

    #[tokio::test]
    async fn working_directory_create_fetches_repository_access_before_provider_call() {
        let (runtime, backend) = runtime_and_backend();
        backend
            .repository_access_available
            .store(true, Ordering::SeqCst);
        runtime.bind_runtime_identity("runtime-1").unwrap();
        let handle = repository_resource_handle();
        runtime
            .install_workspace_backend_resource_client(
                "workspace-1",
                Arc::new(TestRepositoryResourceClient {
                    response: Mutex::new(Some(crate::resource::BackendResourceFetchResponse {
                        kind: crate::resource::BackendResourceKind::RepositorySshAccess,
                        resource_id: handle.resource_id.clone(),
                        digest: handle.digest.clone(),
                        content_type: crate::resource::REPOSITORY_SSH_ACCESS_CONTENT_TYPE
                            .to_string(),
                        bytes: serde_json::to_vec(&RepositorySshAccessSecret {
                            credential_candidates: vec![
                                crate::resource::RepositorySshAccessSecretCandidate {
                                    credential_id: "credential-1".to_string(),
                                    public_key_fingerprint: "key-1".into(),
                                    private_key: "create-private-key-bytes-1".to_string(),
                                },
                                crate::resource::RepositorySshAccessSecretCandidate {
                                    credential_id: "credential-2".to_string(),
                                    public_key_fingerprint: "key-3".into(),
                                    private_key: "create-private-key-bytes-2".to_string(),
                                },
                            ],
                            known_hosts_entry: "create-known-hosts-entry".to_string(),
                        })
                        .unwrap(),
                        audit_correlation_id: handle.audit_correlation_id.clone(),
                    })),
                }),
            )
            .unwrap();
        let request = WorkingDirectoryRequest {
            repository: WorkingDirectoryRepository {
                id: "repository-1".to_string(),
                provider: "git".to_string(),
                source: server_api::RepositorySource {
                    kind: server_api::RepositorySourceKind::Ssh,
                    uri: "ssh://git@example.test/repo.git".to_string(),
                },
                source_fingerprint: "sha256:source".to_string(),
                selector: None,
            },
            display_name: None,
            materializer: MaterializerKind::RuntimeGitClone,
            backend_workdir_id: Some("working-directory-1".to_string()),
            materialization: Some(RepositoryMaterializationContext {
                workspace_id: "workspace-1".to_string(),
                runtime_id: "runtime-1".to_string(),
                operation_id: "operation-create".to_string(),
                config_projection_digest: "sha256:projection".to_string(),
                ssh: Some(RepositorySshMaterializationAccess {
                    credential_candidates: vec![
                        RepositorySshCredentialCandidate {
                            credential_id: "credential-1".to_string(),
                            public_key_fingerprint: "key-1".into(),
                            private_key: SensitiveString::default(),
                        },
                        RepositorySshCredentialCandidate {
                            credential_id: "credential-2".to_string(),
                            public_key_fingerprint: "key-3".into(),
                            private_key: SensitiveString::default(),
                        },
                    ],
                    host_trust_id: "host-trust-1".to_string(),
                    host_key_fingerprint: "key-1".into(),
                    access: server_api::RepositoryAccessMode::ReadOnly,
                    expires_at_epoch_seconds: u64::MAX,
                    repository_id: "repository-1".to_string(),
                    repository_source_fingerprint: "sha256:source".to_string(),
                    repository_uri: "ssh://git@example.test/repo.git".to_string(),
                    secret_resource: handle,
                    known_hosts_entry: SensitiveString::default(),
                }),
            }),
        };

        assert!(
            runtime
                .create_working_directory_from_resource(request)
                .await
                .is_err()
        );

        let requests = backend.working_directory_requests.lock().unwrap();
        let access = requests[0]
            .materialization
            .as_ref()
            .and_then(|materialization| materialization.ssh.as_ref())
            .unwrap();
        assert_eq!(
            access.credential_candidates[0].private_key.expose(),
            "create-private-key-bytes-1"
        );
        assert_eq!(
            access.credential_candidates[1].private_key.expose(),
            "create-private-key-bytes-2"
        );
        assert_eq!(
            access.known_hosts_entry.expose(),
            "create-known-hosts-entry"
        );
    }

    fn scoped_task_request(objective: &str, workspace_id: &str) -> CreateWorkerRequest {
        let mut request = task_request(objective);
        request.workspace_api = Some(WorkspaceApiRef {
            workspace_id: workspace_id.to_string(),
            base_url: format!("https://workspace.example/{workspace_id}"),
        });
        request.memory_settings = None;
        request
    }

    #[test]
    fn workspace_create_does_not_require_subjektiv_settings() {
        let (runtime, backend) = runtime_and_backend();
        let request = scoped_task_request("ordinary-worker", "workspace-a");
        let scope = scope("workspace-a", "server-a");
        let created = runtime.create_worker_scoped(&scope, request).unwrap();
        assert_eq!(created.workspace_id.as_deref(), Some("workspace-a"));
        assert_eq!(created.status, WorkerStatus::Idle);
        assert!(
            backend
                .contexts
                .lock()
                .unwrap()
                .contains_key(&created.worker_ref.worker_id)
        );
        assert_eq!(
            runtime
                .worker_detail_scoped(&scope, &created.worker_ref)
                .unwrap()
                .worker_ref,
            created.worker_ref
        );
    }

    #[test]
    fn workspace_create_checks_supplied_subjektiv_settings() {
        let mut request = scoped_task_request("subjektiv-snapshot", "workspace-a");
        request.memory_settings = Some(manifest::SubjektivMemorySettingsSnapshot {
            workspace_id: "workspace-a".to_string(),
            language: "Français".to_string(),
        });
        assert!(validate_create_workspace_scope(&request, Some("workspace-a")).is_ok());

        request.memory_settings = Some(manifest::SubjektivMemorySettingsSnapshot {
            workspace_id: "workspace-b".to_string(),
            language: "English".to_string(),
        });
        assert!(validate_create_workspace_scope(&request, Some("workspace-a")).is_err());

        request.memory_settings = Some(manifest::SubjektivMemorySettingsSnapshot {
            workspace_id: "workspace-a".to_string(),
            language: " english ".to_string(),
        });
        assert!(validate_create_workspace_scope(&request, Some("workspace-a")).is_err());
    }

    fn scope(workspace_id: &str, server_id: &str) -> RuntimeWorkspaceScope {
        RuntimeWorkspaceScope::new(workspace_id, server_id)
    }

    fn test_bundle_for_profile(profile: ProfileSelector) -> ConfigBundle {
        ConfigBundle {
            metadata: ConfigBundleMetadata {
                id: "bundle-1".to_string(),
                digest: String::new(),
                workspace_id: "workspace-1".to_string(),
                created_at: "2026-06-26T00:00:00Z".to_string(),
                provenance: ConfigBundleProvenance {
                    source: "workspace-backend".to_string(),
                    detail: Some("profile-sync".to_string()),
                },
            },
            profiles: vec![ConfigProfileDescriptor {
                selector: profile,
                label: Some("Coder".to_string()),
            }],
            declarations: vec![ConfigDeclaration {
                kind: ConfigDeclarationKind::CapabilityGrant,
                name: "read".to_string(),
                reference: "capability:read".to_string(),
            }],
            prompt_catalog: None,
            profile_source_archive: None,
            profile_source_archive_handle: None,
        }
        .with_computed_digest()
    }

    #[derive(Default)]
    struct RestoreGate {
        entered: Mutex<u64>,
        entered_changed: Condvar,
        released: Mutex<bool>,
        released_changed: Condvar,
    }

    impl RestoreGate {
        fn enter_and_wait(&self) {
            let mut entered = self.entered.lock().unwrap();
            *entered += 1;
            self.entered_changed.notify_all();
            drop(entered);
            let mut released = self.released.lock().unwrap();
            while !*released {
                released = self.released_changed.wait(released).unwrap();
            }
        }

        fn wait_for_entered(&self, expected: u64, timeout: std::time::Duration) -> bool {
            let entered = self.entered.lock().unwrap();
            let (entered, _) = self
                .entered_changed
                .wait_timeout_while(entered, timeout, |entered| *entered < expected)
                .unwrap();
            *entered >= expected
        }

        fn release(&self) {
            *self.released.lock().unwrap() = true;
            self.released_changed.notify_all();
        }
    }

    struct WorkdirEffectGate {
        entered: std::sync::mpsc::Sender<String>,
        release: std::sync::mpsc::Receiver<()>,
    }

    impl WorkdirEffectGate {
        fn wait(slot: &Mutex<Option<Self>>, id: &str) {
            let gate = slot.lock().unwrap().take();
            if let Some(gate) = gate {
                gate.entered.send(id.to_string()).unwrap();
                gate.release
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .expect("Workdir effect did not receive release before timeout");
            }
        }

        fn install(
            slot: &Mutex<Option<Self>>,
        ) -> (
            std::sync::mpsc::Receiver<String>,
            std::sync::mpsc::Sender<()>,
        ) {
            let (entered, receiver) = std::sync::mpsc::channel();
            let (sender, release) = std::sync::mpsc::channel();
            *slot.lock().unwrap() = Some(Self { entered, release });
            (receiver, sender)
        }
    }

    #[derive(Default)]
    struct TestExecutionBackend {
        deletion_confirmed: AtomicBool,
        deletion_checks: std::sync::atomic::AtomicUsize,
        recovery_absent: AtomicBool,
        recovery_checks: std::sync::atomic::AtomicUsize,
        spawn_result: Mutex<Option<WorkerExecutionSpawnResult>>,
        before_spawn_result: Mutex<Option<Box<dyn FnOnce() + Send>>>,
        job_bindings: Mutex<Vec<Option<crate::catalog::BackendJobExecutionBinding>>>,
        dispatch_result: Mutex<Option<WorkerExecutionResult>>,
        submission_receipt_result: Mutex<Option<WorkerExecutionResult>>,
        submission_receipt_queries: Mutex<Vec<WorkerInput>>,
        stop_result: Mutex<Option<WorkerExecutionResult>>,
        cancel_result: Mutex<Option<WorkerExecutionResult>>,
        cancel_count: std::sync::atomic::AtomicUsize,
        before_cancel_result: Mutex<Option<Box<dyn FnOnce() + Send>>>,
        stop_gate: Mutex<Option<Arc<RestoreGate>>>,
        stop_count: Mutex<u64>,
        stop_operation_ids: Mutex<Vec<WorkerLifecycleOperationId>>,
        stop_terminations: Mutex<
            std::collections::HashMap<
                WorkerLifecycleOperationId,
                crate::execution::WorkerExecutionTermination,
            >,
        >,
        restore_result: Mutex<Option<WorkerExecutionSpawnResult>>,
        preflight_restore_result: Mutex<Option<WorkerExecutionResult>>,
        restore_gate: Mutex<Option<Arc<RestoreGate>>>,
        restore_count: Mutex<u64>,
        restore_operation_ids: Mutex<Vec<WorkerLifecycleOperationId>>,
        reclaim_operation_ids: Mutex<Vec<WorkerLifecycleOperationId>>,
        activation_result: Mutex<Option<Result<(), String>>>,
        activation_gate: Mutex<Option<Arc<RestoreGate>>>,
        activation_operation_ids: Mutex<Vec<WorkerLifecycleOperationId>>,
        restore_requests: Mutex<Vec<WorkerExecutionRestoreRequest>>,
        #[cfg(feature = "ws-server")]
        restore_event: Mutex<Option<protocol::Event>>,
        #[cfg(feature = "ws-server")]
        create_event: Mutex<Option<protocol::Event>>,
        config_bundles: Mutex<Vec<Option<ConfigBundle>>>,
        workspace_config_fetches: Mutex<Vec<WorkspaceConfigFetchRequest>>,
        workspace_config_results: Mutex<Vec<WorkspaceConfigFetchResult>>,
        contexts: Mutex<BTreeMap<WorkerId, WorkerExecutionContext>>,
        dispatched_inputs: Mutex<Vec<WorkerInput>>,
        completion_queries: Mutex<
            Vec<(
                protocol::CompletionKind,
                String,
                Option<protocol::CompletionContext>,
            )>,
        >,
        repository_accesses: Mutex<Vec<WorkingDirectoryRepositoryAccessRequest>>,
        repository_access_available: AtomicBool,
        working_directory_requests: Mutex<Vec<WorkingDirectoryRequest>>,
        cleanup_occupancy_probe: Mutex<Option<Arc<Mutex<RuntimeState>>>>,
        cleanup_gate: Mutex<Option<WorkdirEffectGate>>,
        workdir_use_gate: Mutex<Option<WorkdirEffectGate>>,
        cleanup_calls: std::sync::atomic::AtomicUsize,
        cleanup_panics: AtomicBool,
        preserve_submission_acknowledgement_id: AtomicBool,
        #[cfg(feature = "ws-server")]
        snapshots: Mutex<BTreeMap<WorkerId, protocol::Event>>,
    }

    impl TestExecutionBackend {
        fn set_dispatch_result(&self, result: WorkerExecutionResult) {
            *self.dispatch_result.lock().unwrap() = Some(result);
        }

        fn set_stop_result(&self, result: WorkerExecutionResult) {
            *self.stop_result.lock().unwrap() = Some(result);
        }

        fn preserve_submission_acknowledgement_id(&self) {
            self.preserve_submission_acknowledgement_id
                .store(true, Ordering::SeqCst);
        }

        #[cfg(feature = "ws-server")]
        fn set_worker_snapshot(&self, worker_ref: &WorkerRef, snapshot: protocol::Event) {
            self.snapshots
                .lock()
                .unwrap()
                .insert(worker_ref.worker_id.clone(), snapshot);
        }

        #[cfg(feature = "ws-server")]
        fn publish_text_delta(
            &self,
            worker_ref: &WorkerRef,
            text: &str,
        ) -> Result<crate::observation::WorkerObservationEvent, RuntimeError> {
            let contexts = self.contexts.lock().unwrap();
            let context = contexts.get(&worker_ref.worker_id).expect("context stored");
            match context
                .publish_protocol_event(protocol::Event::TextDelta { text: text.into() })?
            {
                crate::execution::WorkerObservationPublication::Published(event) => Ok(event),
                crate::execution::WorkerObservationPublication::Buffered => Err(
                    RuntimeError::InvalidRequest("test requires published observation".into()),
                ),
            }
        }
    }

    impl WorkerExecutionBackend for TestExecutionBackend {
        fn reserve_source_bound_workdir_change(
            &self,
            _: &WorkerRef,
            reservation: &runtime_api::WorkerWorkdirRouteReservationRequest,
            _existing_only: bool,
        ) -> Result<runtime_api::WorkerWorkdirRouteReservationOutcome, String> {
            if reservation.expected_runtime_owner == "refusing-fixture" {
                Ok(runtime_api::WorkerWorkdirRouteReservationOutcome::Rejected)
            } else {
                Err("unsupported".into())
            }
        }

        // This fixture has no live Controllers. Real route/notice coverage is in
        // worker_backend and Controller connection tests.
        fn revoke_workdir_attachments(
            &self,
            _: &WorkerRef,
            _: &str,
            _: &[(workdir::WorkdirAttachmentAlias, String)],
        ) -> Result<(), String> {
            Ok(())
        }
        fn workdir_attachments_conform_to(
            &self,
            _: &WorkerRef,
            _: &[(workdir::WorkdirAttachmentAlias, String)],
        ) -> Result<bool, String> {
            Ok(true)
        }

        fn preflight_subject_delete_worker(
            &self,
            _request: &runtime_api::SubjectDeleteWorkerRequest,
        ) -> Result<(), String> {
            Ok(())
        }
        fn subject_delete_worker(
            &self,
            _request: &runtime_api::SubjectDeleteWorkerRequest,
        ) -> Result<(), String> {
            self.deletion_checks.fetch_add(1, Ordering::SeqCst);
            if self.deletion_confirmed.load(Ordering::SeqCst) {
                Ok(())
            } else {
                Err("shutdown is unconfirmed".into())
            }
        }
        fn fence_subject_delete_worker(
            &self,
            request: &runtime_api::SubjectDeleteWorkerRequest,
        ) -> Result<(), String> {
            self.subject_delete_worker(request)
        }
        fn subject_delete_worker_stop(
            &self,
            _request: &runtime_api::SubjectDeleteWorkerRequest,
            stop: WorkerExecutionStopRequest,
            canonical: Option<&crate::execution::WorkerExecutionTermination>,
        ) -> Result<WorkerExecutionResult, String> {
            // Component substitution only. Real owner/report/join coverage lives
            // in subject_delete_backend_tests, never in this response fixture.
            if let Some(saved) = canonical {
                let mut result = WorkerExecutionResult::accepted(WorkerExecutionOperation::Stop);
                result.execution_id = Some(saved.execution_id);
                result.termination = Some(saved.clone());
                Ok(result)
            } else {
                Ok(self.stop_worker_operation(stop))
            }
        }
        fn confirm_subject_delete_worker_absent(
            &self,
            request: &runtime_api::SubjectDeleteWorkerRequest,
        ) -> Result<(), String> {
            // Replaces only the adapter boundary in these persistence tests.
            self.subject_delete_worker(request)
        }
        fn recover_subject_create(
            &self,
            _request: &runtime_api::SubjectCreateRecoveryRequest,
        ) -> Result<(), String> {
            self.recovery_checks.fetch_add(1, Ordering::SeqCst);
            if self.recovery_absent.load(Ordering::SeqCst) {
                Ok(())
            } else {
                Err("execution absence is unconfirmed".into())
            }
        }

        fn subject_release(
            &self,
            request: &runtime_api::SubjectReleaseRequest,
        ) -> Result<runtime_api::SubjectReleaseResponse, String> {
            use runtime_api::{SubjectReleaseAction as A, SubjectReleaseState as S};
            Ok(runtime_api::SubjectReleaseResponse {
                operation_id: request.operation_id.clone(),
                binding_id: request.binding_id.clone(),
                recording_scope: None,
                state: match request.action {
                    A::Observe => panic!("observation must not reach the Controller"),
                    A::Reserve => S::Reserved,
                    A::Cancel => S::Cancelled,
                    A::Disconnect => S::Disconnected,
                },
            })
        }
        fn cleanup_working_directory(
            &self,
            _id: &str,
        ) -> Result<CatalogWorkingDirectoryStatus, WorkingDirectoryDiagnostic> {
            self.cleanup_calls.fetch_add(1, Ordering::SeqCst);
            WorkdirEffectGate::wait(&self.cleanup_gate, _id);
            if self.cleanup_panics.load(Ordering::SeqCst) {
                panic!("cleanup provider failed after admission");
            }
            if let Some(state) = self.cleanup_occupancy_probe.lock().unwrap().as_ref() {
                let state = state
                    .try_lock()
                    .expect("physical cleanup must not hold global Runtime state");
                assert!(
                    matches!(
                        state.workdir_operations.get(_id),
                        Some(WorkdirOperation::Cleanup)
                    ),
                    "the target Workdir must remain reserved during physical cleanup"
                );
            }
            Err(WorkingDirectoryDiagnostic::for_reason(
                workdir::management_failure::WorkdirManagementReason::CleanupResourceBusy,
                "Retry removal after releasing the resource",
            ))
        }

        fn backend_id(&self) -> &str {
            "test-execution-backend"
        }

        fn fetch_workspace_config(
            &self,
            request: WorkspaceConfigFetchRequest,
        ) -> Result<WorkspaceConfigFetchResult, String> {
            self.workspace_config_fetches.lock().unwrap().push(request);
            let mut results = self.workspace_config_results.lock().unwrap();
            if results.is_empty() {
                return Err("no Workspace Config fetch result configured".to_string());
            }
            Ok(results.remove(0))
        }

        fn create_working_directory(
            &self,
            request: &WorkingDirectoryRequest,
        ) -> Result<CatalogWorkingDirectoryStatus, WorkingDirectoryDiagnostic> {
            WorkdirEffectGate::wait(
                &self.workdir_use_gate,
                request.backend_workdir_id.as_deref().unwrap(),
            );
            self.working_directory_requests
                .lock()
                .unwrap()
                .push(request.clone());
            Err(WorkingDirectoryDiagnostic::rejected(
                "working_directory_unsupported",
                "Worker execution backend does not support working directory materialization",
            ))
        }

        fn authorize_working_directory_repository_access(
            &self,
            request: &WorkingDirectoryRepositoryAccessRequest,
        ) -> Result<(), WorkingDirectoryDiagnostic> {
            WorkdirEffectGate::wait(&self.workdir_use_gate, &request.working_directory_id);
            self.repository_accesses
                .lock()
                .unwrap()
                .push(request.clone());
            if self.repository_access_available.load(Ordering::SeqCst) {
                Ok(())
            } else {
                Err(WorkingDirectoryDiagnostic::rejected(
                    "working_directory_repository_access_unsupported",
                    "Worker execution backend does not support Repository access authorization",
                ))
            }
        }

        fn spawn_worker(&self, request: WorkerExecutionSpawnRequest) -> WorkerExecutionSpawnResult {
            self.job_bindings
                .lock()
                .unwrap()
                .push(request.request.backend_job.clone());
            if let Some(before_result) = self.before_spawn_result.lock().unwrap().take() {
                before_result();
            }
            if let Some(result) = self.spawn_result.lock().unwrap().take() {
                return result;
            }
            self.config_bundles
                .lock()
                .unwrap()
                .push(request.config_bundle.clone());
            #[cfg(feature = "ws-server")]
            self.set_worker_snapshot(
                &request.worker_ref,
                protocol::Event::WorkerState {
                    snapshot: protocol::WorkerStateSnapshot::initial(),
                },
            );
            #[cfg(feature = "ws-server")]
            if let Some(event) = self.create_event.lock().unwrap().take() {
                self.set_worker_snapshot(&request.worker_ref, event.clone());
                request.context.publish_protocol_event(event).unwrap();
            }
            self.contexts
                .lock()
                .unwrap()
                .insert(request.worker_ref.worker_id.clone(), request.context);
            WorkerExecutionSpawnResult::Connected {
                worker_state: protocol::WorkerStateSnapshot {
                    ..protocol::WorkerStatus::Idle.into()
                },
                workdir_attachments: request
                    .workdir_attachments
                    .iter()
                    .map(
                        |(alias, binding)| crate::catalog::WorkingDirectoryAttachmentStatus {
                            alias: alias.clone(),
                            working_directory: binding.status(),
                        },
                    )
                    .collect(),
            }
        }

        fn worker_session(
            &self,
            request: WorkerSessionObservationRequest,
        ) -> runtime_api::WorkerSessionAvailability {
            if self
                .contexts
                .lock()
                .unwrap()
                .contains_key(&request.worker_ref.worker_id)
            {
                runtime_api::WorkerSessionAvailability::LiveProtocol
            } else {
                runtime_api::WorkerSessionAvailability::Unavailable {
                    reason: runtime_api::WorkerSessionUnavailableReason::StorageUnavailable,
                    message: "test backend has no retained session".to_string(),
                }
            }
        }

        fn preflight_restore(
            &self,
            request: &WorkerExecutionRestoreRequest,
        ) -> Result<(), WorkerExecutionResult> {
            if self
                .contexts
                .lock()
                .unwrap()
                .contains_key(&request.worker_ref.worker_id)
            {
                return Err(WorkerExecutionResult::busy(
                    WorkerExecutionOperation::Restore,
                    "Worker is already connected",
                )
                .with_worker_state(protocol::WorkerStatus::Idle.into()));
            }
            match self.preflight_restore_result.lock().unwrap().clone() {
                Some(result) => Err(result),
                None => Ok(()),
            }
        }

        fn restore_worker(
            &self,
            request: WorkerExecutionRestoreRequest,
        ) -> WorkerExecutionSpawnResult {
            self.restore_requests.lock().unwrap().push(request.clone());
            self.job_bindings
                .lock()
                .unwrap()
                .push(request.request.backend_job.clone());
            *self.restore_count.lock().unwrap() += 1;
            self.restore_operation_ids
                .lock()
                .unwrap()
                .push(request.operation_id);
            #[cfg(feature = "ws-server")]
            self.set_worker_snapshot(
                &request.worker_ref,
                protocol::Event::WorkerState {
                    snapshot: protocol::WorkerStateSnapshot::initial(),
                },
            );
            #[cfg(feature = "ws-server")]
            if let Some(event) = self.restore_event.lock().unwrap().take() {
                self.set_worker_snapshot(&request.worker_ref, event.clone());
                request.context.publish_protocol_event(event).unwrap();
            }
            let restore_gate = self.restore_gate.lock().unwrap().clone();
            if let Some(gate) = restore_gate {
                gate.enter_and_wait();
            }
            self.config_bundles
                .lock()
                .unwrap()
                .push(request.config_bundle.clone());
            if let Some(result) = self.restore_result.lock().unwrap().clone() {
                return result;
            }
            self.contexts
                .lock()
                .unwrap()
                .insert(request.worker_ref.worker_id.clone(), request.context);
            WorkerExecutionSpawnResult::Connected {
                worker_state: protocol::WorkerStateSnapshot {
                    ..protocol::WorkerStatus::Idle.into()
                },
                workdir_attachments: request
                    .workdir_attachments
                    .iter()
                    .map(
                        |(alias, binding)| crate::catalog::WorkingDirectoryAttachmentStatus {
                            alias: alias.clone(),
                            working_directory: binding.status(),
                        },
                    )
                    .collect(),
            }
        }

        fn restore_recovery_disposition(
            &self,
            operation_id: WorkerLifecycleOperationId,
            _worker_ref: &WorkerRef,
        ) -> Option<crate::execution::RestoreRecoveryDisposition> {
            Some(
                if self
                    .restore_operation_ids
                    .lock()
                    .unwrap()
                    .contains(&operation_id)
                {
                    crate::execution::RestoreRecoveryDisposition::Continue
                } else {
                    crate::execution::RestoreRecoveryDisposition::Absent
                },
            )
        }

        fn reclaim_uncommitted_restore(
            &self,
            request: WorkerExecutionRestoreRequest,
        ) -> WorkerExecutionSpawnResult {
            self.reclaim_operation_ids
                .lock()
                .unwrap()
                .push(request.operation_id);
            assert!(
                !self
                    .contexts
                    .lock()
                    .unwrap()
                    .contains_key(&request.worker_ref.worker_id)
            );
            if request.source_repair_possible {
                WorkerExecutionSpawnResult::ReconciliationRequired {
                    result: WorkerExecutionResult::errored(
                        WorkerExecutionOperation::Restore,
                        "prior repair may remain",
                    ),
                    worker_state: None,
                    workdir_attachments: Vec::new(),
                }
            } else {
                WorkerExecutionSpawnResult::RolledBack(WorkerExecutionResult::errored(
                    WorkerExecutionOperation::Restore,
                    "cold request resources confirmed absent",
                ))
            }
        }

        fn reconcile_restore(
            &self,
            request: WorkerExecutionRestoreRequest,
        ) -> WorkerExecutionSpawnResult {
            let known = self
                .restore_requests
                .lock()
                .unwrap()
                .iter()
                .any(|previous| {
                    previous.operation_id == request.operation_id
                        && previous.worker_ref == request.worker_ref
                });
            if known
                && self
                    .contexts
                    .lock()
                    .unwrap()
                    .contains_key(&request.worker_ref.worker_id)
            {
                return WorkerExecutionSpawnResult::Connected {
                    worker_state: protocol::WorkerStatus::Idle.into(),
                    workdir_attachments: request.previous_workdir_attachments,
                };
            }
            self.restore_worker(request)
        }

        fn activate_restored_worker(
            &self,
            operation_id: WorkerLifecycleOperationId,
            _worker_ref: &WorkerRef,
        ) -> Result<(), String> {
            self.activation_operation_ids
                .lock()
                .unwrap()
                .push(operation_id);
            let gate = self.activation_gate.lock().unwrap().clone();
            if let Some(gate) = gate {
                gate.enter_and_wait();
            }
            self.activation_result
                .lock()
                .unwrap()
                .clone()
                .unwrap_or(Ok(()))
        }

        fn worker_completions(
            &self,
            _worker_ref: &WorkerRef,
            kind: protocol::CompletionKind,
            prefix: &str,
            context: Option<&protocol::CompletionContext>,
        ) -> Vec<protocol::CompletionEntry> {
            self.completion_queries
                .lock()
                .unwrap()
                .push((kind, prefix.into(), context.cloned()));
            vec![protocol::CompletionEntry {
                value: "資料/a b".into(),
                ..Default::default()
            }]
        }

        fn reconcile_submission(
            &self,
            _worker_ref: &WorkerRef,
            input: WorkerInput,
        ) -> WorkerExecutionResult {
            self.submission_receipt_queries.lock().unwrap().push(input);
            self.submission_receipt_result
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_else(|| {
                    WorkerExecutionResult::errored(
                        WorkerExecutionOperation::Input,
                        "receipt missing; acceptance unknown",
                    )
                })
        }

        fn dispatch_input(
            &self,
            worker_ref: &WorkerRef,
            input: WorkerInput,
        ) -> WorkerExecutionResult {
            if !self
                .contexts
                .lock()
                .unwrap()
                .contains_key(&worker_ref.worker_id)
            {
                return WorkerExecutionResult::rejected(
                    WorkerExecutionOperation::Input,
                    "WorkerRef does not reference a live Worker execution",
                );
            }
            let request_id = input.submission_request_id.clone();
            let input_kind = input.kind.clone();
            self.dispatched_inputs.lock().unwrap().push(input);
            let mut result = self
                .dispatch_result
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_else(|| {
                    if input_kind == WorkerInputKind::Notify {
                        WorkerExecutionResult::accepted_notification(
                            WorkerExecutionOperation::Input,
                            request_id
                                .clone()
                                .expect("Runtime assigns Notify request identity before dispatch"),
                        )
                    } else {
                        WorkerExecutionResult::accepted_submission(
                            WorkerExecutionOperation::Input,
                            "request-test",
                            "test-submission",
                            protocol::SubmissionDisposition::Started,
                        )
                    }
                });
            if !self
                .preserve_submission_acknowledgement_id
                .load(Ordering::SeqCst)
                && let (Some(ack), Some(request_id)) = (result.submission.as_mut(), request_id)
            {
                ack.submission_request_id = request_id;
            }
            result
        }

        fn termination_receipt(
            &self,
            worker_ref: &WorkerRef,
        ) -> Result<Option<crate::execution::WorkerExecutionTermination>, String> {
            Ok(self
                .stop_terminations
                .lock()
                .unwrap()
                .values()
                .find(|receipt| &receipt.worker_ref == worker_ref)
                .cloned())
        }

        fn stop_worker_operation(
            &self,
            request: WorkerExecutionStopRequest,
        ) -> WorkerExecutionResult {
            self.stop_operation_ids
                .lock()
                .unwrap()
                .push(request.operation_id);
            let configured = self.stop_result.lock().unwrap().is_some();
            let mut result = self.stop_worker(&request.worker_ref);
            if !configured && result.is_accepted() {
                // This catalog fixture substitutes only the backend response;
                // real Controller completion/join is tested in worker_backend.
                let termination = self
                    .stop_terminations
                    .lock()
                    .unwrap()
                    .entry(request.operation_id)
                    .or_insert_with(|| crate::execution::WorkerExecutionTermination {
                        scope: crate::execution::WorkerExecutionTerminationScope::Controller,
                        worker_ref: request.worker_ref.clone(),
                        stop_operation_id: request.operation_id,
                        execution_id: uuid::Uuid::now_v7(),
                        shutdown_command_id: None,
                        submissions: Vec::new(),
                        feature_failures: Vec::new(),
                    })
                    .clone();
                result.execution_id = Some(termination.execution_id);
                result.termination = Some(termination);
            }
            result
        }

        fn stop_worker(&self, worker_ref: &WorkerRef) -> WorkerExecutionResult {
            *self.stop_count.lock().unwrap() += 1;
            let stop_gate = self.stop_gate.lock().unwrap().clone();
            if let Some(gate) = stop_gate {
                gate.enter_and_wait();
            }
            let result =
                self.stop_result.lock().unwrap().take().unwrap_or_else(|| {
                    WorkerExecutionResult::accepted(WorkerExecutionOperation::Stop)
                });
            if result.is_accepted() {
                self.contexts.lock().unwrap().remove(&worker_ref.worker_id);
            }
            result
        }

        fn cancel_worker(&self, _worker_ref: &WorkerRef) -> WorkerExecutionResult {
            self.cancel_count.fetch_add(1, Ordering::SeqCst);
            if let Some(before) = self.before_cancel_result.lock().unwrap().take() {
                before();
            }
            self.cancel_result
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_else(|| {
                    let mut result =
                        WorkerExecutionResult::accepted(WorkerExecutionOperation::Cancel);
                    result.command = Some(protocol::WorkerCommandResult::Acknowledged {
                        acknowledgement: protocol::WorkerCommandAcknowledgement {
                            command_id: 1,
                            command: protocol::WorkerCommandKind::Cancel,
                            disposition: protocol::WorkerCommandDisposition::Accepted,
                            state: protocol::WorkerStateSnapshot::initial(),
                        },
                    });
                    result
                })
        }

        #[cfg(feature = "ws-server")]
        fn worker_snapshot(&self, worker_ref: &WorkerRef) -> Option<protocol::Event> {
            self.snapshots
                .lock()
                .unwrap()
                .get(&worker_ref.worker_id)
                .cloned()
        }
    }

    struct TestRepositoryResourceClient {
        response: Mutex<Option<crate::resource::BackendResourceFetchResponse>>,
    }

    #[async_trait]
    impl BackendResourceClient for TestRepositoryResourceClient {
        async fn fetch_resource(
            &self,
            _request: BackendResourceFetchRequest,
        ) -> Result<crate::resource::BackendResourceFetchResponse, BackendResourceError> {
            self.response
                .lock()
                .unwrap()
                .take()
                .ok_or(BackendResourceError::MissingResource)
        }
    }

    fn runtime_with_backend() -> Runtime {
        let runtime = Runtime::with_execution_backend(
            RuntimeOptions::default(),
            Arc::new(TestExecutionBackend::default()),
        )
        .unwrap();
        runtime.store_config_bundle(test_bundle()).unwrap();
        runtime
    }

    fn runtime_and_backend() -> (Runtime, Arc<TestExecutionBackend>) {
        let backend = Arc::new(TestExecutionBackend::default());
        let runtime =
            Runtime::with_execution_backend(RuntimeOptions::default(), backend.clone()).unwrap();
        runtime.store_config_bundle(test_bundle()).unwrap();
        (runtime, backend)
    }

    fn test_bundle() -> ConfigBundle {
        test_bundle_for_profile(ProfileSelector::Builtin("builtin:coder".to_string()))
    }

    fn bundled_task_request(objective: &str, bundle: &ConfigBundle) -> CreateWorkerRequest {
        let mut request = task_request(objective);
        request.config_bundle = Some(ConfigBundleRef {
            id: bundle.metadata.id.clone(),
            digest: bundle.metadata.digest.clone(),
        });
        request
    }

    fn receive_subscription_update(
        subscription: &mut RuntimeEventSelectorSubscription,
    ) -> Result<RuntimeSubscriptionUpdate, RuntimeSubscriptionRecvError> {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(subscription.recv())
    }

    #[test]
    fn busy_admission_logs_runtime_use_and_cleanup_blockers() {
        use std::io::{Read, Seek, SeekFrom};

        let mut output = tempfile::tempfile().unwrap();
        let writer = output.try_clone().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .without_time()
            .with_writer(move || writer.try_clone().unwrap())
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            tracing::callsite::rebuild_interest_cache();
            let (runtime, backend) = runtime_and_backend();
            let first = runtime.reserve_workdir_use(["workdir-used"]).unwrap();
            let second = runtime.reserve_workdir_use(["workdir-used"]).unwrap();
            assert_workdir_busy(
                runtime
                    .cleanup_working_directory("workdir-used")
                    .unwrap_err(),
            );
            drop((first, second));
            assert!(runtime.inner.lock().unwrap().workdir_operations.is_empty());

            let (entered, release) = WorkdirEffectGate::install(&backend.cleanup_gate);
            let cleanup_runtime = runtime.clone();
            let cleanup = std::thread::spawn(move || {
                cleanup_runtime.cleanup_working_directory("workdir-removing")
            });
            entered
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            assert_workdir_busy(
                runtime
                    .cleanup_working_directory("workdir-removing")
                    .unwrap_err(),
            );
            assert_workdir_busy(
                runtime
                    .reserve_workdir_use(["workdir-removing"])
                    .unwrap_err(),
            );
            release.send(()).unwrap();
            assert_workdir_busy(cleanup.join().unwrap().unwrap_err());
            assert!(runtime.inner.lock().unwrap().workdir_operations.is_empty());
        });
        output.seek(SeekFrom::Start(0)).unwrap();
        let mut log = String::new();
        output.read_to_string(&mut log).unwrap();
        let events: Vec<_> = log
            .lines()
            .filter(|line| line.contains("busy_source="))
            .collect();
        assert_eq!(events.len(), 3, "{log}");
        for (event, (id, action, reason, count)) in events.iter().zip([
            ("workdir-used", "cleanup_working_directory", "active_use", 2),
            (
                "workdir-removing",
                "cleanup_working_directory",
                "cleanup_in_progress",
                0,
            ),
            ("workdir-removing", "admit_use", "cleanup_in_progress", 0),
        ]) {
            for field in [
                "WARN".to_string(),
                "yoi::workdir_cleanup".to_string(),
                format!("working_directory_id=\"{id}\""),
                format!("action=\"{action}\""),
                "busy_source=\"runtime_operation\"".to_string(),
                format!("busy_reason=\"{reason}\""),
                format!("active_use_count={count}"),
            ] {
                assert!(event.contains(&field), "missing {field}: {event}");
            }
        }
    }

    #[test]
    fn workdir_removal_reserves_only_its_target_and_releases_on_failure() {
        let (runtime, backend) = runtime_and_backend();
        *backend.cleanup_occupancy_probe.lock().unwrap() = Some(runtime.inner.clone());
        let error = runtime
            .cleanup_working_directory("workdir-test")
            .unwrap_err();
        assert!(
            matches!(error, RuntimeError::WorkingDirectory(ref diagnostic)
            if diagnostic.code == "working_directory_cleanup_resource_busy")
        );
        // Failure releases the per-target reservation for normal use/retry.
        assert!(runtime.inner.lock().unwrap().workdir_operations.is_empty());
        *backend.cleanup_occupancy_probe.lock().unwrap() = None;
    }

    fn workdir_effect_request(id: Option<&str>) -> WorkingDirectoryRequest {
        WorkingDirectoryRequest {
            repository: WorkingDirectoryRepository {
                id: "repository-1".into(),
                provider: "git".into(),
                source: server_api::RepositorySource {
                    kind: server_api::RepositorySourceKind::LocalPath,
                    uri: "/unused-test-repository".into(),
                },
                source_fingerprint: "sha256:test-source".into(),
                selector: None,
            },
            display_name: None,
            materializer: MaterializerKind::RuntimeGitClone,
            backend_workdir_id: id.map(str::to_string),
            materialization: None,
        }
    }

    fn workdir_access_request(id: &str) -> WorkingDirectoryRepositoryAccessRequest {
        WorkingDirectoryRepositoryAccessRequest {
            working_directory_id: id.into(),
            materialization: RepositoryMaterializationContext {
                workspace_id: "workspace-a".into(),
                runtime_id: "runtime-1".into(),
                operation_id: "operation-1".into(),
                config_projection_digest: "sha256:test-projection".into(),
                ssh: None,
            },
        }
    }

    fn assert_workdir_busy(error: RuntimeError) {
        assert!(
            matches!(error, RuntimeError::WorkingDirectory(ref diagnostic)
            if diagnostic.code == "working_directory_cleanup_resource_busy"),
            "{error:?}"
        );
    }

    #[test]
    fn active_workdir_cleanup_blocks_access_but_allows_reference_only_restore() {
        let (runtime, backend) = runtime_and_backend();
        let owner = scope("workspace-a", "server-a");
        let worker = runtime
            .create_worker_scoped(&owner, scoped_task_request("unrelated", "workspace-a"))
            .unwrap();
        let id = "workdir-cleanup-active";
        let (entered, release) = WorkdirEffectGate::install(&backend.cleanup_gate);
        let cleanup_runtime = runtime.clone();
        let cleanup = std::thread::spawn(move || cleanup_runtime.cleanup_working_directory(id));
        assert_eq!(
            entered
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap(),
            id
        );

        assert_eq!(runtime.list_workers_scoped(&owner).unwrap().len(), 1);
        assert_workdir_busy(runtime.cleanup_working_directory(id).unwrap_err());
        assert_workdir_busy(
            runtime
                .create_working_directory(workdir_effect_request(Some(id)))
                .unwrap_err(),
        );
        assert_workdir_busy(
            runtime
                .authorize_working_directory_repository_access(workdir_access_request(id))
                .unwrap_err(),
        );
        assert_workdir_busy(
            runtime
                .open_workdir_session_scoped(&owner, id, None)
                .unwrap_err(),
        );
        let mut create = scoped_task_request("conflicting attachment", "workspace-a");
        create.workdir_attachments = vec![WorkingDirectoryAttachmentClaim {
            provider: Default::default(),
            alias: workdir::WorkdirAttachmentAlias::new("checkout").unwrap(),
            working_directory_id: id.into(),
            relative_cwd: None,
            capabilities: workdir::WorkdirSessionCapabilities::ALL,
        }];
        assert_workdir_busy(runtime.create_worker_scoped(&owner, create).unwrap_err());
        let attachment = LogicalWorkdirAttachment {
            alias: workdir::WorkdirAttachmentAlias::new("checkout").unwrap(),
            working_directory_id: id.into(),
            capabilities: workdir::WorkdirSessionCapabilities::ALL,
        };
        assert_workdir_busy(
            runtime
                .replace_worker_workdir_attachments_scoped(
                    &owner,
                    &worker.worker_ref,
                    vec![attachment.clone()],
                )
                .unwrap_err(),
        );
        runtime
            .stop_worker_scoped(&owner, &worker.worker_ref, None)
            .unwrap();
        let restore = runtime.test_restore_request(&worker.worker_ref);
        let (result, preparation) = runtime
            .coordinate_worker_restore_operation(
                &worker.worker_ref,
                runtime_api::WorkerRestoreCoordinationRequest {
                    expected_observation_token: restore.expected_observation_token.clone(),
                    request_id: restore.request_id.clone(),
                    preparation: Some(runtime_api::WorkerRestorePreparation {
                        workdir_attachments: Some(vec![runtime_api::LogicalWorkdirAttachment {
                            alias: attachment.alias.clone(),
                            working_directory_id: attachment.working_directory_id.clone(),
                            capabilities: attachment.capabilities,
                        }]),
                        ..Default::default()
                    }),
                },
                Some(&owner),
            )
            .unwrap();
        assert!(result.is_none());
        assert!(preparation.is_some());
        let restored = runtime
            .restore_worker_operation_scoped(&owner, &worker.worker_ref, restore)
            .unwrap();
        assert_eq!(restored.state, WorkerRestoreState::Accepted);
        assert_eq!(
            runtime
                .lock()
                .unwrap()
                .worker(&worker.worker_ref)
                .unwrap()
                .logical_workdir_attachments,
            vec![attachment]
        );
        assert_workdir_busy(
            runtime
                .open_workdir_session_scoped(&owner, id, None)
                .unwrap_err(),
        );
        assert_eq!(runtime.list_workers_scoped(&owner).unwrap().len(), 1);
        // Different IDs and Worker creation remain available during cleanup.
        runtime
            .create_worker_scoped(
                &owner,
                scoped_task_request("another unrelated", "workspace-a"),
            )
            .unwrap();
        let other = runtime
            .create_working_directory(workdir_effect_request(Some("workdir-other")))
            .unwrap_err();
        assert!(
            matches!(other, RuntimeError::WorkingDirectory(ref diagnostic) if diagnostic.code == "working_directory_unsupported")
        );
        assert_eq!(backend.cleanup_calls.load(Ordering::SeqCst), 1);
        release.send(()).unwrap();
        assert_workdir_busy(cleanup.join().unwrap().unwrap_err());
        assert!(runtime.lock().unwrap().workdir_operations.is_empty());
    }

    #[test]
    fn in_flight_creation_and_access_exclude_cleanup_including_generated_ids() {
        for operation in ["explicit-create", "generated-create", "access"] {
            let (runtime, backend) = runtime_and_backend();
            let (entered, release) = WorkdirEffectGate::install(&backend.workdir_use_gate);
            let effect_runtime = runtime.clone();
            let effect = std::thread::spawn(move || {
                if operation == "access" {
                    effect_runtime.authorize_working_directory_repository_access(
                        workdir_access_request("workdir-in-use"),
                    )
                } else {
                    effect_runtime
                        .create_working_directory(workdir_effect_request(
                            (operation == "explicit-create").then_some("workdir-in-use"),
                        ))
                        .map(|_| ())
                }
            });
            let id = entered
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            assert!(!id.is_empty());
            assert_workdir_busy(runtime.cleanup_working_directory(&id).unwrap_err());
            assert_eq!(backend.cleanup_calls.load(Ordering::SeqCst), 0);
            runtime
                .create_worker(task_request("unrelated during effect"))
                .unwrap();
            release.send(()).unwrap();
            assert!(effect.join().unwrap().is_err());
            // Failed provider effects release their reservation for ordinary retry.
            assert_workdir_busy(runtime.cleanup_working_directory(&id).unwrap_err());
            assert_eq!(backend.cleanup_calls.load(Ordering::SeqCst), 1);
        }
    }

    #[test]
    fn logical_attachments_and_unsettled_restore_preparation_exclude_cleanup() {
        for pending in [false, true] {
            let (runtime, backend) = runtime_and_backend();
            let owner = scope("workspace-a", "server-a");
            let worker = runtime
                .create_worker_scoped(&owner, scoped_task_request("logical owner", "workspace-a"))
                .unwrap();
            let id = "workdir-logical-owner";
            let attachment = LogicalWorkdirAttachment {
                alias: workdir::WorkdirAttachmentAlias::new("checkout").unwrap(),
                working_directory_id: id.into(),
                capabilities: workdir::WorkdirSessionCapabilities::ALL,
            };
            if pending {
                runtime
                    .stop_worker_scoped(&owner, &worker.worker_ref, None)
                    .unwrap();
                let restore = runtime.test_restore_request(&worker.worker_ref);
                let preparation = runtime_api::WorkerRestorePreparation {
                    workdir_attachments: Some(vec![runtime_api::LogicalWorkdirAttachment {
                        alias: attachment.alias,
                        working_directory_id: attachment.working_directory_id,
                        capabilities: attachment.capabilities,
                    }]),
                    ..Default::default()
                };
                let coordinated = runtime
                    .coordinate_worker_restore_operation(
                        &worker.worker_ref,
                        runtime_api::WorkerRestoreCoordinationRequest {
                            expected_observation_token: restore.expected_observation_token,
                            request_id: restore.request_id,
                            preparation: Some(preparation.clone()),
                        },
                        Some(&owner),
                    )
                    .unwrap();
                assert_eq!(coordinated, (None, Some(preparation)));
            } else {
                runtime
                    .replace_worker_workdir_attachments_scoped(
                        &owner,
                        &worker.worker_ref,
                        vec![attachment],
                    )
                    .unwrap();
            }
            assert!(
                matches!(runtime.cleanup_working_directory(id).unwrap_err(), RuntimeError::InvalidRequest(message) if message.contains("assigned to worker"))
            );
            assert_eq!(backend.cleanup_calls.load(Ordering::SeqCst), 0);
        }
    }

    #[test]
    fn unowned_restore_recovery_ignores_new_preparation_for_a_workdir_being_cleaned() {
        let (runtime, backend) = runtime_and_backend();
        let owner = scope("workspace-a", "server-a");
        let worker = runtime
            .create_worker_scoped(
                &owner,
                scoped_task_request("recover persisted operation", "workspace-a"),
            )
            .unwrap();
        runtime
            .stop_worker_scoped(&owner, &worker.worker_ref, None)
            .unwrap();
        // Persisted lifecycle recovery may have no request owner (e.g. after an
        // interrupted older admission). New preparation is not its authority.
        runtime
            .lock()
            .unwrap()
            .worker_mut(&worker.worker_ref)
            .unwrap()
            .begin_restore(
                PendingWorkerRestore {
                    operation_id: WorkerLifecycleOperationId::new(),
                    mode: WorkerRestoreMode::Explicit,
                    commit: RestoreCommitFact::NotCommitted,
                    source_repair_possible: false,
                    last_settled_status: WorkerStatus::Stopped,
                },
                None,
            );
        let id = "workdir-irrelevant-to-recovery";
        let (entered, release) = WorkdirEffectGate::install(&backend.cleanup_gate);
        let cleanup_runtime = runtime.clone();
        let cleanup = std::thread::spawn(move || cleanup_runtime.cleanup_working_directory(id));
        entered
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        let restore = runtime.test_restore_request(&worker.worker_ref);
        let (result, preparation) = runtime
            .coordinate_worker_restore_operation(
                &worker.worker_ref,
                runtime_api::WorkerRestoreCoordinationRequest {
                    expected_observation_token: restore.expected_observation_token,
                    request_id: restore.request_id,
                    preparation: Some(runtime_api::WorkerRestorePreparation {
                        workdir_attachments: Some(vec![runtime_api::LogicalWorkdirAttachment {
                            alias: workdir::WorkdirAttachmentAlias::new("ignored").unwrap(),
                            working_directory_id: id.into(),
                            capabilities: workdir::WorkdirSessionCapabilities::ALL,
                        }]),
                        ..Default::default()
                    }),
                },
                Some(&owner),
            )
            .unwrap();
        assert_eq!(result.unwrap().state, WorkerRestoreState::RolledBack);
        assert_eq!(*backend.restore_count.lock().unwrap(), 0);
        assert_eq!(backend.reclaim_operation_ids.lock().unwrap().len(), 1);
        assert!(preparation.is_none());
        assert!(
            runtime
                .lock()
                .unwrap()
                .worker(&worker.worker_ref)
                .unwrap()
                .logical_workdir_attachments
                .is_empty()
        );
        release.send(()).unwrap();
        assert_workdir_busy(cleanup.join().unwrap().unwrap_err());
    }

    #[tokio::test]
    async fn idle_workdir_session_handles_do_not_reserve_runtime_cleanup() {
        let (runtime, backend) = runtime_and_backend();
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("proof.txt"), "request lifetime").unwrap();
        let id = "workdir-idle-session";
        let provider: workdir::WorkdirSessionHandle =
            Arc::new(workdir::LocalWorkdirSession::materialized_bound(
                workdir::Workdir::new(id),
                root.path().to_path_buf(),
                root.path().to_path_buf(),
                manifest::SharedScope::new(manifest::Scope::writable(root.path()).unwrap()),
                workdir::WorkdirSessionCapabilities::ALL,
            ));
        let session =
            workdir_session::scope_operations(provider, runtime.reserve_workdir_use([id]).unwrap());
        let clone = session.clone();
        drop(session);
        assert!(runtime.lock().unwrap().workdir_operations.is_empty());
        clone
            .stat(workdir::StatRequest {
                path: workdir::WorkdirPath::new("proof.txt").unwrap(),
            })
            .await
            .unwrap();
        assert!(runtime.lock().unwrap().workdir_operations.is_empty());
        // The fixture backend rejects cleanup itself. Reaching it proves an idle
        // Runtime handle does not retain the old session-lifetime reservation.
        assert_workdir_busy(runtime.cleanup_working_directory(id).unwrap_err());
        assert_eq!(backend.cleanup_calls.load(Ordering::SeqCst), 1);
        clone.close().await.unwrap();
        assert!(runtime.lock().unwrap().workdir_operations.is_empty());
        assert_workdir_busy(runtime.cleanup_working_directory(id).unwrap_err());
        assert_eq!(backend.cleanup_calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn workdir_cleanup_panic_releases_reservation_without_poisoning_runtime() {
        let (runtime, backend) = runtime_and_backend();
        backend.cleanup_panics.store(true, Ordering::SeqCst);
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                || runtime.cleanup_working_directory("workdir-panic")
            ))
            .is_err()
        );
        assert!(runtime.lock().unwrap().workdir_operations.is_empty());
        backend.cleanup_panics.store(false, Ordering::SeqCst);
        runtime
            .create_worker(task_request("after cleanup panic"))
            .unwrap();
        assert_workdir_busy(
            runtime
                .cleanup_working_directory("workdir-panic")
                .unwrap_err(),
        );
        assert_eq!(backend.cleanup_calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn unknown_typed_intent_is_rejected_before_backend_dispatch() {
        let (runtime, backend) = runtime_and_backend();
        let worker = runtime
            .create_worker(task_request("unsupported input"))
            .unwrap();
        let mut input = WorkerInput::user("normal prose");
        input.segments = Some(vec![
            protocol::Segment::text("normal prose"),
            protocol::Segment::Unknown,
        ]);
        assert!(matches!(
            runtime.send_input(&worker.worker_ref, input),
            Err(RuntimeError::InvalidRequest(_))
        ));
        assert!(backend.dispatched_inputs.lock().unwrap().is_empty());
    }

    #[test]
    fn notify_rejects_typed_feature_intent_before_backend_dispatch() {
        let (runtime, backend) = runtime_and_backend();
        let worker = runtime.create_worker(task_request("notification")).unwrap();
        let invoke = protocol::Segment::FeatureInvoke {
            invocation: protocol::FeatureInvocation {
                invocation_id: "not-executed".into(),
                identity: protocol::FeatureInvocationIdentity("builtin:test/run".into()),
                name: "run".into(),
                arguments: Vec::new(),
            },
        };
        let mut input = WorkerInput::user("/run()");
        input.kind = WorkerInputKind::Notify;
        input.segments = Some(vec![invoke]);
        assert!(matches!(
            runtime.send_input(&worker.worker_ref, input),
            Err(RuntimeError::InvalidRequest(_))
        ));
        assert!(backend.dispatched_inputs.lock().unwrap().is_empty());
        let mut text = WorkerInput::user("/run() advisory text");
        text.kind = WorkerInputKind::Notify;
        assert!(
            runtime
                .send_input(&worker.worker_ref, text)
                .unwrap()
                .notification
                .is_some()
        );
        assert_eq!(backend.dispatched_inputs.lock().unwrap().len(), 1);
    }

    #[test]
    fn feature_argument_completions_preserve_context_and_workspace_authority() {
        let (runtime, backend) = runtime_and_backend();
        let owner = scope("workspace-a", "server-a");
        let worker = runtime
            .create_worker_scoped(&owner, scoped_task_request("completion", "workspace-a"))
            .unwrap();
        let context = protocol::CompletionContext {
            invocation: protocol::FeatureInvocationIdentity("builtin:test/prepare".into()),
            argument: Some("path".into()),
        };
        let events = runtime
            .send_protocol_method_scoped(
                &owner,
                &worker.worker_ref,
                Method::ListCompletions {
                    kind: protocol::CompletionKind::FeatureArgument,
                    prefix: "資料/".into(),
                    request_id: Some("query-current".into()),
                    context: Some(context.clone()),
                },
            )
            .unwrap();
        assert!(
            matches!(&events[0], Event::Completions { kind: protocol::CompletionKind::FeatureArgument, prefix, request_id: Some(request_id), context: Some(restored), entries }
            if request_id == "query-current" && prefix == "資料/" && restored == &context && entries[0].value == "資料/a b")
        );
        assert_eq!(
            *backend.completion_queries.lock().unwrap(),
            vec![(
                protocol::CompletionKind::FeatureArgument,
                "資料/".into(),
                Some(context.clone())
            )]
        );
        let outsider = scope("workspace-b", "server-b");
        assert!(
            runtime
                .worker_completions_scoped(
                    &outsider,
                    &worker.worker_ref,
                    protocol::CompletionKind::FeatureArgument,
                    "",
                    Some(&context)
                )
                .is_err()
        );
        assert_eq!(backend.completion_queries.lock().unwrap().len(), 1);
        assert!(backend.dispatched_inputs.lock().unwrap().is_empty());
    }

    #[cfg(feature = "ws-server")]
    #[test]
    fn runtime_worker_subscription_has_gap_free_snapshot_and_live_updates() {
        let runtime = runtime_with_backend();
        let mut subscription = runtime
            .subscribe_event_selector(EventSubscriptionSelector::RuntimeWorkers)
            .unwrap();
        let SubscriptionSnapshot::Workers { workers } = subscription.snapshot() else {
            panic!("runtime_workers must return a Worker snapshot");
        };
        assert!(workers.is_empty());

        let created = runtime.create_worker(task_request("live")).unwrap();
        let update = receive_subscription_update(&mut subscription).unwrap();
        match update.payload {
            SubscriptionEventPayload::WorkerUpserted { worker } => {
                assert_eq!(worker.worker_id.as_str(), created.worker_id.to_string());
                assert_eq!(worker.state, SubscriptionWorkerState::Idle);
            }
            payload => panic!("unexpected subscription payload: {payload:?}"),
        }

        runtime
            .observe_worker_event(
                &created.worker_ref,
                internal_worker_status_event(
                    internal_worker_ref("child-live", None),
                    protocol::WorkerStatus::Running,
                ),
            )
            .unwrap();
        let update = receive_subscription_update(&mut subscription).unwrap();
        match update.payload {
            SubscriptionEventPayload::WorkerUpserted { worker } => {
                assert_eq!(worker.state, SubscriptionWorkerState::Idle);
                assert!(worker.has_running_internal_workers);
            }
            payload => panic!("unexpected subscription payload: {payload:?}"),
        }

        runtime
            .observe_worker_event(
                &created.worker_ref,
                protocol::Event::InternalWorkerRemoved {
                    worker: internal_worker_ref("child-live", None),
                },
            )
            .unwrap();
        let update = receive_subscription_update(&mut subscription).unwrap();
        match update.payload {
            SubscriptionEventPayload::WorkerUpserted { worker } => {
                assert_eq!(worker.state, SubscriptionWorkerState::Idle);
                assert!(!worker.has_running_internal_workers);
            }
            payload => panic!("unexpected subscription payload: {payload:?}"),
        }

        runtime
            .observe_worker_event(
                &created.worker_ref,
                internal_worker_status_event(
                    internal_worker_ref("child-live", None),
                    protocol::WorkerStatus::Running,
                ),
            )
            .unwrap();
        assert!(
            !runtime
                .lock()
                .unwrap()
                .workers
                .get(&created.worker_id)
                .unwrap()
                .active_execution()
                .is_some_and(|active| active.internal_workers.has_running_worker())
        );

        runtime
            .observe_worker_event(
                &created.worker_ref,
                parent_snapshot(vec![internal_worker_snapshot(
                    internal_worker_ref("child-live", None),
                    protocol::WorkerStatus::Running,
                    Vec::new(),
                )]),
            )
            .unwrap();
        let update = receive_subscription_update(&mut subscription).unwrap();
        match update.payload {
            SubscriptionEventPayload::WorkerUpserted { worker } => {
                assert_eq!(worker.state, SubscriptionWorkerState::Idle);
                assert!(worker.has_running_internal_workers);
            }
            payload => panic!("unexpected subscription payload: {payload:?}"),
        }

        runtime.stop_worker(&created.worker_ref, None).unwrap();
        let update = receive_subscription_update(&mut subscription).unwrap();
        match update.payload {
            SubscriptionEventPayload::WorkerUpserted { worker } => {
                assert_eq!(worker.worker_id.as_str(), created.worker_id.to_string());
                assert_eq!(worker.state, SubscriptionWorkerState::Stopped);
                assert_eq!(
                    worker.lifecycle,
                    Some(protocol::WorkerLifecycleState::Stopped)
                );
                assert_eq!(
                    worker.availability,
                    protocol::subscription::SubscriptionWorkerAvailability::Observed
                );
                assert!(worker.worker_state.is_none());
                assert!(worker.restore_observation_token.is_some());
                assert!(!worker.has_running_internal_workers);
            }
            payload => panic!("unexpected subscription payload: {payload:?}"),
        }
        let reconnected = runtime
            .subscribe_event_selector(EventSubscriptionSelector::RuntimeWorkers)
            .unwrap();
        let SubscriptionSnapshot::Workers { workers } = reconnected.snapshot() else {
            panic!("expected Worker snapshot");
        };
        assert_eq!(workers[0].state, SubscriptionWorkerState::Stopped);
        assert_eq!(
            workers[0].availability,
            protocol::subscription::SubscriptionWorkerAvailability::Observed
        );
        assert!(workers[0].worker_state.is_none());
        assert!(workers[0].restore_observation_token.is_some());
        runtime.stop_runtime().unwrap();
    }

    #[test]
    fn concurrent_snapshot_and_worker_creation_cross_the_boundary_exactly_once() {
        use crate::catalog::WorkerLifecycleState::{Active, Creating, Stopped};

        // Exercise the real Runtime snapshot/publication boundary, substituting
        // only execution. A reservation is Creating (with a legacy Idle projection) while spawn runs;
        // its later Active publication is a state change, not a duplicate creation.
        let (runtime, backend) = runtime_and_backend();
        let before_reservation = runtime
            .subscribe_event_selector(EventSubscriptionSelector::RuntimeWorkers)
            .unwrap();
        let (created, while_spawning) = std::thread::scope(|scope| {
            let (entered_tx, entered_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let timeout = std::time::Duration::from_secs(5);
            *backend.before_spawn_result.lock().unwrap() = Some(Box::new(move || {
                entered_tx.send(()).unwrap();
                release_rx
                    .recv_timeout(timeout)
                    .expect("spawn was not released");
            }));
            let creator = scope.spawn(|| {
                runtime
                    .create_worker(task_request("concurrent-boundary"))
                    .unwrap()
            });
            entered_rx
                .recv_timeout(timeout)
                .expect("creation did not reach spawn");
            let while_spawning =
                runtime.subscribe_event_selector(EventSubscriptionSelector::RuntimeWorkers);
            // Release and join before asserting, including on subscription errors.
            release_tx.send(()).unwrap();
            (creator.join().unwrap(), while_spawning.unwrap())
        });
        let completed = runtime
            .subscribe_event_selector(EventSubscriptionSelector::RuntimeWorkers)
            .unwrap();
        assert_eq!(created.status, WorkerStatus::Idle);

        // Queue a subsequent transition as well: the completion must precede it
        // exactly once, with neither a gap nor an extra event at any cut.
        runtime.stop_worker(&created.worker_ref, None).unwrap();
        for (cut, mut subscription, expected_snapshot, expected_suffix) in [
            (
                "before reservation",
                before_reservation,
                vec![],
                vec![Active, Stopped],
            ),
            (
                "reservation while spawning",
                while_spawning,
                vec![Creating],
                vec![Active, Stopped],
            ),
            ("completed", completed, vec![Active], vec![Stopped]),
        ] {
            let SubscriptionSnapshot::Workers { workers } = subscription.snapshot() else {
                panic!("runtime_workers must return a Worker snapshot");
            };
            let snapshot: Vec<_> = workers
                .iter()
                .map(|worker| {
                    assert_eq!(worker.worker_id.as_str(), created.worker_id.to_string());
                    worker.lifecycle.expect("observed Runtime lifecycle")
                })
                .collect();
            assert_eq!(snapshot, expected_snapshot, "snapshot at {cut}");
            let mut suffix = Vec::new();
            loop {
                match subscription.receiver.try_recv() {
                    Ok(RuntimeSubscriptionUpdate {
                        payload: SubscriptionEventPayload::WorkerUpserted { worker },
                    }) => {
                        assert_eq!(worker.worker_id.as_str(), created.worker_id.to_string());
                        suffix.push(worker.lifecycle.expect("observed Runtime lifecycle"));
                    }
                    Ok(update) => panic!("unexpected subscription update at {cut}: {update:?}"),
                    Err(mpsc::error::TryRecvError::Empty) => break,
                    Err(error) => panic!("unexpected subscription receive error at {cut}: {error}"),
                }
            }
            assert_eq!(suffix, expected_suffix, "ordered suffix at {cut}");
            assert_eq!(
                snapshot
                    .iter()
                    .chain(&suffix)
                    .filter(|&&state| state == Active)
                    .count(),
                1,
                "completed creation must occur exactly once across snapshot and suffix at {cut}"
            );
        }
    }

    #[cfg(feature = "fs-store")]
    #[test]
    fn restarted_runtime_subscription_starts_from_persisted_authoritative_snapshot() {
        let root = tempfile::tempdir().unwrap();
        let options = crate::fs_store::FsRuntimeStoreOptions {
            root: root.path().join("runtime"),
            runtime_id: "subscription-restart".to_string(),
            display_name: None,
        };
        let runtime = Runtime::with_fs_store_and_execution_backend(
            options.clone(),
            Arc::new(TestExecutionBackend::default()),
        )
        .unwrap();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let worker = runtime
            .create_worker(task_request("persisted-subscription-worker"))
            .unwrap();
        drop(runtime);

        let restarted = Runtime::with_fs_store_and_execution_backend(
            options,
            Arc::new(TestExecutionBackend::default()),
        )
        .unwrap();
        let subscription = restarted
            .subscribe_event_selector(EventSubscriptionSelector::RuntimeWorkers)
            .unwrap();
        let SubscriptionSnapshot::Workers { workers } = subscription.snapshot() else {
            panic!("runtime_workers must return a Worker snapshot");
        };
        assert!(workers.iter().any(|candidate| {
            candidate.worker_id.as_str() == worker.worker_id.to_string()
                && candidate.availability
                    == protocol::subscription::SubscriptionWorkerAvailability::Observed
        }));
    }

    #[test]
    fn worker_lifecycle_subscription_delivers_only_selected_workers() {
        let runtime = runtime_with_backend();
        let first = runtime.create_worker(task_request("first")).unwrap();
        let second = runtime.create_worker(task_request("second")).unwrap();
        let selected_id = SubscriptionWorkerId::new(first.worker_id.to_string()).unwrap();
        let mut subscription = runtime
            .subscribe_event_selector(EventSubscriptionSelector::WorkerLifecycle {
                worker_ids: protocol::subscription::SubscriptionWorkerIds::new([
                    selected_id.clone()
                ])
                .unwrap(),
            })
            .unwrap();
        let SubscriptionSnapshot::Workers { workers } = subscription.snapshot() else {
            panic!("worker_lifecycle must return a Worker snapshot");
        };
        assert_eq!(workers.len(), 1);
        assert_eq!(workers[0].worker_id, selected_id);

        runtime.stop_worker(&second.worker_ref, None).unwrap();
        assert!(matches!(
            subscription.receiver.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));

        runtime.stop_worker(&first.worker_ref, None).unwrap();
        let update = receive_subscription_update(&mut subscription).unwrap();
        assert!(matches!(
            update.payload,
            SubscriptionEventPayload::WorkerUpserted { worker }
                if worker.worker_id == selected_id
        ));
    }

    #[test]
    fn scoped_runtime_worker_subscription_hides_other_workspaces() {
        let runtime = runtime_with_backend();
        let workspace_a = runtime
            .create_worker_scoped(
                &scope("workspace-a", "server-a"),
                scoped_task_request("a", "workspace-a"),
            )
            .unwrap();
        let workspace_b = runtime
            .create_worker_scoped(
                &scope("workspace-b", "server-b"),
                scoped_task_request("b", "workspace-b"),
            )
            .unwrap();
        let mut subscription = runtime
            .subscribe_event_selector_scoped(
                &scope("workspace-a", "server-a"),
                EventSubscriptionSelector::RuntimeWorkers,
            )
            .unwrap();
        let SubscriptionSnapshot::Workers { workers } = subscription.snapshot() else {
            panic!("runtime_workers must return a Worker snapshot");
        };
        assert_eq!(workers.len(), 1);
        assert_eq!(
            workers[0].worker_id.as_str(),
            workspace_a.worker_id.to_string()
        );

        runtime.stop_worker(&workspace_b.worker_ref, None).unwrap();
        assert!(matches!(
            subscription.receiver.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        runtime.stop_worker(&workspace_a.worker_ref, None).unwrap();
        assert!(receive_subscription_update(&mut subscription).is_ok());
    }

    #[test]
    fn lagged_runtime_subscription_closes_without_blocking_mutation() {
        let runtime = runtime_with_backend();
        let created = runtime.create_worker(task_request("lag")).unwrap();
        let mut subscription = runtime
            .subscribe_event_selector(EventSubscriptionSelector::RuntimeWorkers)
            .unwrap();
        {
            let mut state = runtime.lock().unwrap();
            for _ in 0..=SUBSCRIPTION_QUEUE_CAPACITY {
                state.publish_worker_upsert(created.worker_id).unwrap();
            }
        }
        assert_eq!(subscription.receiver.len(), SUBSCRIPTION_QUEUE_CAPACITY);
        assert!(matches!(
            receive_subscription_update(&mut subscription),
            Err(RuntimeSubscriptionRecvError::Lagged)
        ));
    }

    #[test]
    fn dropping_runtime_subscription_releases_producer_state() {
        let runtime = runtime_with_backend();
        let subscription = runtime
            .subscribe_event_selector(EventSubscriptionSelector::RuntimeWorkers)
            .unwrap();
        assert_eq!(runtime.lock().unwrap().subscriptions.len(), 1);
        drop(subscription);
        assert!(runtime.lock().unwrap().subscriptions.is_empty());
    }

    #[test]
    fn scoped_worker_access_hides_other_workspace_workers() {
        let runtime = runtime_with_backend();
        let workspace_a = runtime
            .create_worker_scoped(
                &scope("workspace-a", "server-a"),
                scoped_task_request("a", "workspace-a"),
            )
            .unwrap();
        let workspace_b = runtime
            .create_worker_scoped(
                &scope("workspace-b", "server-b"),
                scoped_task_request("b", "workspace-b"),
            )
            .unwrap();

        assert_eq!(workspace_a.workspace_id.as_deref(), Some("workspace-a"));
        assert_eq!(workspace_b.workspace_id.as_deref(), Some("workspace-b"));
        assert_eq!(
            runtime
                .list_workers_scoped(&scope("workspace-a", "server-a"))
                .unwrap()
                .into_iter()
                .map(|worker| worker.worker_ref)
                .collect::<Vec<_>>(),
            vec![workspace_a.worker_ref.clone()]
        );
        assert_eq!(
            runtime
                .list_workers_scoped(&scope("workspace-b", "server-b"))
                .unwrap()
                .into_iter()
                .map(|worker| worker.worker_ref)
                .collect::<Vec<_>>(),
            vec![workspace_b.worker_ref.clone()]
        );

        let detail_error = runtime
            .worker_detail_scoped(&scope("workspace-a", "server-a"), &workspace_b.worker_ref)
            .unwrap_err();
        assert!(matches!(detail_error, RuntimeError::WorkerNotFound { .. }));

        let input_error = runtime
            .send_input_scoped(
                &scope("workspace-a", "server-a"),
                &workspace_b.worker_ref,
                WorkerInput::user("cross workspace"),
            )
            .unwrap_err();
        assert!(matches!(input_error, RuntimeError::WorkerNotFound { .. }));

        let protocol_error = runtime
            .send_protocol_method_scoped(
                &scope("workspace-a", "server-a"),
                &workspace_b.worker_ref,
                Method::Shutdown {
                    command: test_command(),
                },
            )
            .unwrap_err();
        assert!(matches!(
            protocol_error,
            RuntimeError::WorkerNotFound { .. }
        ));
        assert_eq!(
            runtime
                .worker_detail(&workspace_b.worker_ref)
                .unwrap()
                .status,
            WorkerStatus::Idle
        );
    }

    #[test]
    fn workspace_api_replacement_updates_persisted_request() {
        let (runtime, _backend) = runtime_and_backend();
        let scope = scope("workspace-a", "server-a");
        let worker = runtime
            .create_worker_scoped(
                &scope,
                scoped_task_request("repair credential", "workspace-a"),
            )
            .unwrap();
        let replacement = WorkspaceApiRef {
            workspace_id: "workspace-a".to_string(),
            base_url: "https://workspace.example/workspace-a/".to_string(),
        };

        runtime
            .replace_worker_workspace_api_scoped(&scope, &worker.worker_ref, replacement.clone())
            .unwrap();

        let state = runtime.lock().unwrap();
        assert_eq!(
            state
                .worker(&worker.worker_ref)
                .unwrap()
                .request
                .as_ref()
                .and_then(|request| request.workspace_api.clone()),
            Some(replacement)
        );
    }

    #[test]
    fn attachment_observation_uses_current_workspace_owner_without_claiming_it() {
        let runtime = runtime_with_backend();
        let workspace_scope = scope("workspace-a", "server-a");
        let worker = runtime
            .create_worker_scoped(
                &workspace_scope,
                scoped_task_request("observe attachment", "workspace-a"),
            )
            .unwrap();
        assert_eq!(
            runtime
                .observe_worker_workdir_attachments_scoped(
                    &workspace_scope,
                    &worker.worker_ref,
                    Vec::new(),
                )
                .unwrap(),
            runtime_api::WorkerWorkdirAttachmentsMatch::Matching
        );
        assert!(matches!(
            runtime.observe_worker_workdir_attachments_scoped(
                &scope("workspace-b", "server-a"),
                &worker.worker_ref,
                Vec::new(),
            ),
            Err(RuntimeError::WorkerNotFound { .. })
        ));
        assert!(matches!(
            runtime.observe_worker_workdir_attachments_scoped(
                &scope("workspace-a", "server-b"),
                &worker.worker_ref,
                Vec::new(),
            ),
            Err(RuntimeError::WorkspaceOwnerMismatch { .. })
        ));
        let owners = runtime.lock().unwrap().workspace_owners.clone();
        runtime
            .lock()
            .unwrap()
            .workspace_owners
            .remove("workspace-a");
        assert!(matches!(
            runtime.observe_worker_workdir_attachments_scoped(
                &workspace_scope,
                &worker.worker_ref,
                Vec::new(),
            ),
            Err(RuntimeError::WorkerNotFound { .. })
        ));
        assert!(runtime.lock().unwrap().workspace_owners.is_empty());
        runtime.lock().unwrap().workspace_owners = owners;
    }

    #[cfg(feature = "fs-store")]
    #[test]
    fn attachment_operation_commit_prunes_local_restore_claims_with_receipt_in_same_aggregate() {
        // Runtime/FsStore component fixture. The execution backend is substituted;
        // local bindings below are projection input, not a materialization claim.
        let temp = tempfile::tempdir().unwrap();
        let backend = Arc::new(TestExecutionBackend::default());
        let runtime = Runtime::with_fs_store_and_execution_backend(
            FsRuntimeStoreOptions::new(temp.path().join("runtime"))
                .with_runtime_id("attachment-pruning"),
            backend,
        )
        .unwrap();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let owner = scope("workspace-a", "server-a");
        let worker = runtime
            .create_worker_scoped(
                &owner,
                scoped_task_request("prune local attachment", "workspace-a"),
            )
            .unwrap();
        let alias = workdir::WorkdirAttachmentAlias::new("checkout").unwrap();
        {
            let mut state = runtime.lock().unwrap();
            let record = state.worker_mut(&worker.worker_ref).unwrap();
            record.workdir_attachments = vec![
                serde_json::from_value(serde_json::json!({
                    "alias": alias,
                    "working_directory": {"summary": {
                        "working_directory_id": "local-workdir", "repository_id": "repo",
                        "materializer_kind": "runtime_git_clone", "status": "active"
                    }}
                }))
                .unwrap(),
            ];
            record.logical_workdir_attachments = vec![LogicalWorkdirAttachment {
                alias: alias.clone(),
                working_directory_id: "local-workdir".into(),
                capabilities: workdir::WorkdirSessionCapabilities::READ_ONLY,
            }];
            let request = record.request.as_mut().unwrap();
            request.workdir_attachments = vec![WorkingDirectoryAttachmentClaim {
                provider: Default::default(),
                alias: alias.clone(),
                working_directory_id: "local-workdir".into(),
                relative_cwd: None,
                capabilities: workdir::WorkdirSessionCapabilities::READ_ONLY,
            }];
            request.workdir_attachment_requests =
                vec![crate::catalog::WorkingDirectoryAttachmentRequest {
                    alias,
                    working_directory: workdir_effect_request(Some("local-workdir")),
                }];
            record.workdir_attachments_guard.rotate();
            state.persist_worker(&worker.worker_id).unwrap();
        }
        let generation = runtime
            .observe_worker_workdir_attachments_state(&worker.worker_ref, Vec::new())
            .unwrap()
            .current_generation
            .unwrap();
        let operation = runtime_api::WorkerWorkdirAttachmentsOperationRequest {
            request_id: "remove-local-claims".into(),
            expected_generation: generation,
            logical_workdir_attachments: Vec::new(),
        };
        let receipt = runtime
            .apply_worker_workdir_attachments_operation_scoped(
                &owner,
                &worker.worker_ref,
                operation.clone(),
            )
            .unwrap();
        let store = runtime.test_runtime_store();
        let saved = store.read_worker_record(&worker.worker_ref).unwrap();
        assert!(saved.workdir_attachments.is_empty());
        assert!(saved.logical_workdir_attachments.is_empty());
        assert_eq!(
            saved.workdir_attachments_guard.generation,
            receipt.resulting_generation
        );
        let PersistedWorkerExecutionState::Runnable(execution) = saved.execution_state else {
            panic!("lost restore request")
        };
        assert!(execution.request.workdir_attachments.is_empty());
        assert!(execution.request.workdir_attachment_requests.is_empty());
        let observed = runtime
            .observe_worker_workdir_attachments_operation_scoped(
                &owner,
                &worker.worker_ref,
                operation,
            )
            .unwrap();
        assert_eq!(
            observed.result,
            runtime_api::WorkerWorkdirAttachmentsOperationOutcome::Receipt { receipt }
        );
    }

    #[cfg(feature = "fs-store")]
    #[test]
    fn reservation_failure_does_not_write_worker_aggregate_or_reopen_as_pending() {
        use runtime_api::WorkerWorkdirAttachmentsOperationOutcome as Outcome;
        let dir = tempfile::tempdir().unwrap();
        let options = || {
            FsRuntimeStoreOptions::new(dir.path().join("runtime")).with_runtime_id("route-restart")
        };
        let runtime = Runtime::with_fs_store_and_execution_backend(
            options(),
            Arc::new(TestExecutionBackend::default()),
        )
        .unwrap();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let owner = scope("workspace-a", "server-a");
        let worker = runtime
            .create_worker_scoped(
                &owner,
                scoped_task_request("observe route admission", "workspace-a"),
            )
            .unwrap()
            .worker_ref;
        let generation = runtime
            .observe_worker_workdir_attachments_state(&worker, Vec::new())
            .unwrap()
            .current_generation
            .unwrap();
        let request = |id: &str| runtime_api::WorkerWorkdirAttachmentsOperationRequest {
            request_id: id.into(),
            expected_generation: generation.clone(),
            logical_workdir_attachments: vec![],
        };
        let reserve = |id: &str| {
            runtime.reserve_source_bound_workdir_change_scoped(
                &owner,
                &worker,
                runtime_api::WorkerWorkdirRouteReservationRequest {
                    request: request(id),
                    alias: workdir::WorkdirAttachmentAlias::new("checkout").unwrap(),
                    expected_runtime_owner: id.into(),
                    expected_route_generation: None,
                },
            )
        };
        let store = runtime.test_runtime_store();
        let before = store.read_durable_worker_record(&worker).unwrap();
        store.fail_next_worker_write(crate::fs_store::AtomicWriteFault::BeforeRename);
        assert_eq!(
            reserve("refusing-fixture").unwrap().outcome,
            runtime_api::WorkerWorkdirRouteReservationOutcome::Rejected
        );
        assert!(reserve("missing-controller").is_err());
        assert!(store.reconcile_worker_record(&before).unwrap().1);
        assert!(
            store.write_worker_record(&before).is_err(),
            "reservation must not have consumed the write fault"
        );
        drop(store);
        drop(runtime);
        let runtime = Runtime::with_fs_store(options()).unwrap();
        let observe = |query| {
            runtime
                .observe_worker_workdir_attachments_operation_scoped(&owner, &worker, query)
                .unwrap()
                .result
        };
        assert_eq!(observe(request("no-record")), Outcome::Absent);
        for id in ["refusing-fixture", "missing-controller"] {
            let mut query = request(id);
            assert_eq!(observe(query.clone()), Outcome::Absent);
            query.expected_generation.push('x');
            assert_eq!(observe(query), Outcome::Absent);
        }
    }

    #[cfg(feature = "fs-store")]
    #[test]
    fn attachment_operation_receipt_is_fenced_after_unrelated_aggregate_write_is_unknown() {
        let temp = tempfile::tempdir().unwrap();
        let runtime = Runtime::with_fs_store_and_execution_backend(
            FsRuntimeStoreOptions::new(temp.path().join("runtime"))
                .with_runtime_id("attachment-fence"),
            Arc::new(TestExecutionBackend::default()),
        )
        .unwrap();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let owner = scope("workspace-a", "server-a");
        let worker = runtime
            .create_worker_scoped(
                &owner,
                scoped_task_request("attachment unrelated write", "workspace-a"),
            )
            .unwrap();
        let operation = runtime_api::WorkerWorkdirAttachmentsOperationRequest {
            request_id: "retained-before-unknown-write".into(),
            expected_generation: runtime
                .observe_worker_workdir_attachments_state(&worker.worker_ref, Vec::new())
                .unwrap()
                .current_generation
                .unwrap(),
            logical_workdir_attachments: Vec::new(),
        };
        let receipt = runtime
            .apply_worker_workdir_attachments_operation_scoped(
                &owner,
                &worker.worker_ref,
                operation.clone(),
            )
            .unwrap();
        let store = runtime.test_runtime_store();
        store.fail_next_worker_write(crate::fs_store::AtomicWriteFault::AfterRename);
        assert!(matches!(
            runtime.replace_worker_workspace_api_scoped(
                &owner,
                &worker.worker_ref,
                WorkspaceApiRef {
                    workspace_id: "workspace-a".into(),
                    base_url: "https://workspace.example/workspace-a/".into(),
                }
            ),
            Err(RuntimeError::StoreCommitOutcomeUnknown { .. })
        ));
        {
            let mut state = runtime.lock().unwrap();
            assert!(state.unreconciled_worker_writes.contains(&worker.worker_id));
            assert!(state.persist_worker(&worker.worker_id).is_err());
        }
        let observed = runtime
            .observe_worker_workdir_attachments_operation_scoped(
                &owner,
                &worker.worker_ref,
                operation.clone(),
            )
            .unwrap();
        assert_eq!(
            observed.result,
            runtime_api::WorkerWorkdirAttachmentsOperationOutcome::Receipt {
                receipt: receipt.clone()
            }
        );
        assert_eq!(observed.current_generation, None);
        // Query did not adopt canonical memory or discharge the write fence.
        assert!(
            runtime
                .lock()
                .unwrap()
                .unreconciled_worker_writes
                .contains(&worker.worker_id)
        );
        assert_eq!(
            runtime
                .apply_worker_workdir_attachments_operation_scoped(
                    &owner,
                    &worker.worker_ref,
                    operation
                )
                .unwrap(),
            receipt
        );
        let saved = store.read_worker_record(&worker.worker_ref).unwrap();
        let PersistedWorkerExecutionState::Runnable(execution) = saved.execution_state else {
            panic!("lost execution request")
        };
        assert_eq!(
            execution.request.workspace_api.unwrap().base_url,
            "https://workspace.example/workspace-a/"
        );
        assert_eq!(
            runtime
                .observe_worker_workdir_attachments_state(&worker.worker_ref, Vec::new())
                .unwrap()
                .current_generation,
            Some(receipt.resulting_generation)
        );
    }

    #[test]
    fn attachment_operation_generation_rejects_worker_aba_without_affecting_replacement() {
        let runtime = runtime_with_backend();
        let workspace_scope = scope("workspace-a", "server-a");
        let create = scoped_task_request("attachment incarnation", "workspace-a");
        let worker = runtime
            .create_worker_scoped(&workspace_scope, create.clone())
            .unwrap();
        let initial = runtime
            .observe_worker_workdir_attachments_state_scoped(
                &workspace_scope,
                &worker.worker_ref,
                Vec::new(),
            )
            .unwrap()
            .current_generation
            .unwrap();
        let operation = runtime_api::WorkerWorkdirAttachmentsOperationRequest {
            request_id: "old-incarnation-operation".into(),
            expected_generation: initial.clone(),
            logical_workdir_attachments: Vec::new(),
        };
        runtime
            .apply_worker_workdir_attachments_operation_scoped(
                &workspace_scope,
                &worker.worker_ref,
                operation.clone(),
            )
            .unwrap();
        runtime.stop_worker(&worker.worker_ref, None).unwrap();
        runtime
            .delete_worker_scoped(&workspace_scope, &worker.worker_ref)
            .unwrap();
        let replacement = runtime
            .create_worker_scoped(&workspace_scope, create)
            .unwrap();
        assert_eq!(replacement.worker_ref, worker.worker_ref);
        let now = runtime
            .observe_worker_workdir_attachments_state_scoped(
                &workspace_scope,
                &worker.worker_ref,
                Vec::new(),
            )
            .unwrap()
            .current_generation
            .unwrap();
        assert_ne!(now, initial);
        let observed = runtime
            .observe_worker_workdir_attachments_operation_scoped(
                &workspace_scope,
                &worker.worker_ref,
                operation.clone(),
            )
            .unwrap();
        assert_eq!(
            observed.result,
            runtime_api::WorkerWorkdirAttachmentsOperationOutcome::Absent
        );
        assert_eq!(observed.current_generation, Some(now.clone()));
        assert!(matches!(
            runtime.apply_worker_workdir_attachments_operation_scoped(
                &workspace_scope,
                &worker.worker_ref,
                operation
            ),
            Err(RuntimeError::WorkdirAttachmentsGenerationStale { .. })
        ));
        assert_eq!(
            runtime
                .observe_worker_workdir_attachments_state(&worker.worker_ref, Vec::new())
                .unwrap()
                .current_generation,
            Some(now)
        );
    }

    #[test]
    fn attachment_operation_legacy_same_set_and_restore_preparation_invalidate_generation() {
        let runtime = runtime_with_backend();
        let workspace_scope = scope("workspace-a", "server-a");
        let worker = runtime
            .create_worker_scoped(
                &workspace_scope,
                scoped_task_request("attachment restore", "workspace-a"),
            )
            .unwrap();
        let first = runtime
            .observe_worker_workdir_attachments_state(&worker.worker_ref, Vec::new())
            .unwrap()
            .current_generation
            .unwrap();
        let original = runtime_api::WorkerWorkdirAttachmentsOperationRequest {
            request_id: "original-attachment-operation".into(),
            expected_generation: first.clone(),
            logical_workdir_attachments: Vec::new(),
        };
        let receipt = runtime
            .apply_worker_workdir_attachments_operation_scoped(
                &workspace_scope,
                &worker.worker_ref,
                original.clone(),
            )
            .unwrap();
        runtime
            .replace_worker_workdir_attachments_scoped(
                &workspace_scope,
                &worker.worker_ref,
                Vec::new(),
            )
            .unwrap();
        let after_legacy = runtime
            .observe_worker_workdir_attachments_state(&worker.worker_ref, Vec::new())
            .unwrap()
            .current_generation
            .unwrap();
        assert_ne!(after_legacy, receipt.resulting_generation);
        runtime.stop_worker(&worker.worker_ref, None).unwrap();
        let mut restore = runtime.test_restore_request(&worker.worker_ref);
        restore.preparation = Some(runtime_api::WorkerRestorePreparation {
            workdir_attachments: Some(Vec::new()),
            ..Default::default()
        });
        runtime
            .restore_worker_scoped(&workspace_scope, &worker.worker_ref, restore)
            .unwrap();
        let after_restore = runtime
            .observe_worker_workdir_attachments_state(&worker.worker_ref, Vec::new())
            .unwrap()
            .current_generation
            .unwrap();
        assert_ne!(after_restore, after_legacy);
        let stale = runtime_api::WorkerWorkdirAttachmentsOperationRequest {
            request_id: "pre-restore-attempt".into(),
            expected_generation: after_legacy,
            logical_workdir_attachments: Vec::new(),
        };
        assert!(matches!(
            runtime.apply_worker_workdir_attachments_operation_scoped(
                &workspace_scope,
                &worker.worker_ref,
                stale
            ),
            Err(RuntimeError::WorkdirAttachmentsGenerationStale { .. })
        ));
        let observed = runtime
            .observe_worker_workdir_attachments_operation_scoped(
                &workspace_scope,
                &worker.worker_ref,
                original.clone(),
            )
            .unwrap();
        assert_eq!(
            observed.result,
            runtime_api::WorkerWorkdirAttachmentsOperationOutcome::Receipt {
                receipt: receipt.clone()
            }
        );
        assert_eq!(observed.current_generation, Some(after_restore.clone()));
        assert_eq!(
            runtime
                .apply_worker_workdir_attachments_operation_scoped(
                    &workspace_scope,
                    &worker.worker_ref,
                    original
                )
                .unwrap(),
            receipt
        );
        assert_eq!(
            runtime
                .observe_worker_workdir_attachments_state(&worker.worker_ref, Vec::new())
                .unwrap()
                .current_generation,
            Some(after_restore)
        );
    }

    #[test]
    fn attachment_operation_scope_checks_do_not_adopt_workspace_owner_or_disclose_receipt() {
        let runtime = runtime_with_backend();
        let workspace_scope = scope("workspace-a", "server-a");
        let worker = runtime
            .create_worker_scoped(
                &workspace_scope,
                scoped_task_request("operation scope", "workspace-a"),
            )
            .unwrap();
        let operation = runtime_api::WorkerWorkdirAttachmentsOperationRequest {
            request_id: "scope-attempt".into(),
            expected_generation: runtime
                .observe_worker_workdir_attachments_state(&worker.worker_ref, Vec::new())
                .unwrap()
                .current_generation
                .unwrap(),
            logical_workdir_attachments: Vec::new(),
        };
        runtime
            .apply_worker_workdir_attachments_operation_scoped(
                &workspace_scope,
                &worker.worker_ref,
                operation.clone(),
            )
            .unwrap();
        for bad_scope in [
            scope("workspace-b", "server-a"),
            scope("workspace-a", "server-b"),
        ] {
            assert!(
                runtime
                    .observe_worker_workdir_attachments_operation_scoped(
                        &bad_scope,
                        &worker.worker_ref,
                        operation.clone()
                    )
                    .is_err()
            );
            assert!(
                runtime
                    .apply_worker_workdir_attachments_operation_scoped(
                        &bad_scope,
                        &worker.worker_ref,
                        operation.clone()
                    )
                    .is_err()
            );
        }
        runtime.lock().unwrap().workspace_owners.clear();
        assert!(matches!(
            runtime.observe_worker_workdir_attachments_operation_scoped(
                &workspace_scope,
                &worker.worker_ref,
                operation.clone()
            ),
            Err(RuntimeError::WorkerNotFound { .. })
        ));
        assert!(matches!(
            runtime.apply_worker_workdir_attachments_operation_scoped(
                &workspace_scope,
                &worker.worker_ref,
                operation
            ),
            Err(RuntimeError::WorkerNotFound { .. })
        ));
        assert!(runtime.lock().unwrap().workspace_owners.is_empty());
    }

    #[test]
    fn reserved_route_exchange_prunes_only_replaced_local_restore_claims() {
        let runtime = runtime_with_backend();
        let workspace_scope = scope("workspace-a", "server-a");
        let worker = runtime
            .create_worker_scoped(
                &workspace_scope,
                scoped_task_request("local route replacement", "workspace-a"),
            )
            .unwrap();
        let mut record = runtime
            .lock()
            .unwrap()
            .worker(&worker.worker_ref)
            .unwrap()
            .clone();
        let alias = workdir::WorkdirAttachmentAlias::new("checkout").unwrap();
        let retained_alias = workdir::WorkdirAttachmentAlias::new("reference").unwrap();
        // Exercise the durable claim transform, not provider or live-use admission.
        // The real Controller admission path is covered by reserved_live_change.
        for (name, id) in [(&alias, "old-local"), (&retained_alias, "retained-local")] {
            record
                .workdir_attachments
                .push(WorkingDirectoryAttachmentStatus {
                    alias: name.clone(),
                    working_directory: serde_json::from_value(serde_json::json!({
                        "summary": {
                            "working_directory_id": id, "repository_id": "repo",
                            "materializer_kind": "runtime_git_clone", "status": "active"
                        }
                    }))
                    .unwrap(),
                });
            record.request.as_mut().unwrap().workdir_attachments.push(
                WorkingDirectoryAttachmentClaim {
                    provider: Default::default(),
                    alias: name.clone(),
                    working_directory_id: id.into(),
                    relative_cwd: Some("nested".into()),
                    capabilities: workdir::WorkdirSessionCapabilities::READ_ONLY,
                },
            );
            record
                .request
                .as_mut()
                .unwrap()
                .workdir_attachment_requests
                .push(WorkingDirectoryAttachmentRequest {
                    alias: name.clone(),
                    working_directory: WorkingDirectoryRequest {
                        repository: WorkingDirectoryRepository {
                            id: "repo".into(),
                            provider: "git".into(),
                            source: server_api::RepositorySource {
                                kind: server_api::RepositorySourceKind::Https,
                                uri: "https://example.invalid/repository.git".into(),
                            },
                            source_fingerprint: "source".into(),
                            selector: None,
                        },
                        display_name: None,
                        materializer: MaterializerKind::RuntimeGitClone,
                        backend_workdir_id: Some(id.into()),
                        materialization: None,
                    },
                });
        }
        let desired = vec![
            LogicalWorkdirAttachment {
                alias: alias.clone(),
                working_directory_id: "new-remote".into(),
                capabilities: workdir::WorkdirSessionCapabilities::ALL,
            },
            LogicalWorkdirAttachment {
                alias: retained_alias.clone(),
                working_directory_id: "retained-local".into(),
                capabilities: workdir::WorkdirSessionCapabilities::READ_ONLY,
            },
        ];
        let mut projection = record.clone();
        assert!(
            projection
                .apply_logical_workdir_attachments(desired.clone())
                .is_err()
        );
        assert_eq!(projection.workdir_attachments, record.workdir_attachments);
        assert_eq!(projection.request, record.request);
        record
            .apply_logical_workdir_attachments_with_route_admission(desired.clone(), true)
            .unwrap();
        assert_eq!(record.logical_workdir_attachments, desired);
        assert_eq!(record.workdir_attachments.len(), 1);
        assert_eq!(record.workdir_attachments[0].alias, retained_alias);
        let request = record.request.as_ref().unwrap();
        assert_eq!(request.workdir_attachment_requests.len(), 1);
        assert_eq!(request.workdir_attachment_requests[0].alias, retained_alias);
        assert_eq!(request.workdir_attachments.len(), 1);
        assert_eq!(
            request.workdir_attachments[0].working_directory_id,
            "retained-local"
        );
        assert_eq!(
            request.workdir_attachments[0].relative_cwd.as_deref(),
            Some("nested")
        );
    }

    #[test]
    fn logical_workdir_attachments_do_not_require_local_materialization() {
        let runtime = runtime_with_backend();
        let workspace_scope = scope("workspace-a", "server-a");
        let worker = runtime
            .create_worker_scoped(
                &workspace_scope,
                scoped_task_request("logical attachment", "workspace-a"),
            )
            .unwrap();
        let attachment = LogicalWorkdirAttachment {
            alias: workdir::WorkdirAttachmentAlias::new("checkout").unwrap(),
            working_directory_id: "workdir-on-another-runtime".to_string(),
            capabilities: workdir::WorkdirSessionCapabilities::ALL,
        };

        let detail = runtime
            .replace_worker_workdir_attachments_scoped(
                &workspace_scope,
                &worker.worker_ref,
                vec![attachment.clone()],
            )
            .unwrap();

        assert!(detail.workdir_attachments.is_empty());
        {
            let state = runtime.lock().unwrap();
            assert_eq!(
                state
                    .worker(&worker.worker_ref)
                    .unwrap()
                    .logical_workdir_attachments,
                [attachment.clone()]
            );
        }
        runtime.stop_worker(&worker.worker_ref, None).unwrap();
        runtime
            .replace_worker_workdir_attachments_scoped(
                &workspace_scope,
                &worker.worker_ref,
                vec![attachment.clone()],
            )
            .unwrap();
        runtime
            .restore_worker(
                &worker.worker_ref,
                runtime.test_restore_request(&worker.worker_ref),
            )
            .unwrap();
        let state = runtime.lock().unwrap();
        assert_eq!(
            state
                .worker(&worker.worker_ref)
                .unwrap()
                .logical_workdir_attachments,
            [attachment]
        );
    }

    #[test]
    fn workspace_owner_binding_rejects_other_backend_and_forgets_after_last_worker_delete() {
        let runtime = runtime_with_backend();
        let server_a = scope("workspace-a", "server-a");
        let server_b = scope("workspace-a", "server-b");
        let first = runtime
            .create_worker_scoped(&server_a, scoped_task_request("first", "workspace-a"))
            .unwrap();
        let second = runtime
            .create_worker_scoped(&server_a, scoped_task_request("second", "workspace-a"))
            .unwrap();

        let create_error = runtime
            .create_worker_scoped(&server_b, scoped_task_request("stolen", "workspace-a"))
            .unwrap_err();
        assert!(matches!(
            create_error,
            RuntimeError::WorkspaceOwnerMismatch { .. }
        ));
        let read_error = runtime
            .worker_detail_scoped(&server_b, &first.worker_ref)
            .unwrap_err();
        assert!(matches!(
            read_error,
            RuntimeError::WorkspaceOwnerMismatch { .. }
        ));

        runtime.stop_worker(&first.worker_ref, None).unwrap();
        runtime.stop_worker(&second.worker_ref, None).unwrap();
        runtime
            .delete_worker_scoped(&server_a, &first.worker_ref)
            .unwrap();
        let still_owned_error = runtime
            .create_worker_scoped(&server_b, scoped_task_request("still owned", "workspace-a"))
            .unwrap_err();
        assert!(matches!(
            still_owned_error,
            RuntimeError::WorkspaceOwnerMismatch { .. }
        ));

        runtime
            .delete_worker_scoped(&server_a, &second.worker_ref)
            .unwrap();
        let rebound = runtime
            .create_worker_scoped(&server_b, scoped_task_request("rebound", "workspace-a"))
            .unwrap();
        assert_eq!(rebound.workspace_id.as_deref(), Some("workspace-a"));
    }

    #[test]
    fn scoped_create_rejects_request_workspace_mismatch() {
        let runtime = runtime_with_backend();
        let error = runtime
            .create_worker_scoped(
                &scope("workspace-a", "server-a"),
                scoped_task_request("mismatch", "workspace-b"),
            )
            .unwrap_err();
        assert!(matches!(error, RuntimeError::InvalidRequest(_)));
        assert!(runtime.list_workers().unwrap().is_empty());
    }

    #[test]
    fn unscoped_legacy_workers_are_hidden_from_scoped_access() {
        let runtime = runtime_with_backend();
        let legacy = runtime.create_worker(task_request("legacy")).unwrap();

        assert!(legacy.workspace_id.is_none());
        assert!(
            runtime
                .list_workers_scoped(&scope("workspace-a", "server-a"))
                .unwrap()
                .is_empty()
        );
        let detail_error = runtime
            .worker_detail_scoped(&scope("workspace-a", "server-a"), &legacy.worker_ref)
            .unwrap_err();
        assert!(matches!(detail_error, RuntimeError::WorkerNotFound { .. }));
    }

    #[test]
    fn stopped_worker_scoped_list_uses_workspace_boundary() {
        let runtime = runtime_with_backend();
        let workspace_a = runtime
            .create_worker_scoped(
                &scope("workspace-a", "server-a"),
                scoped_task_request("a", "workspace-a"),
            )
            .unwrap();
        let workspace_b = runtime
            .create_worker_scoped(
                &scope("workspace-b", "server-b"),
                scoped_task_request("b", "workspace-b"),
            )
            .unwrap();
        runtime.stop_worker(&workspace_a.worker_ref, None).unwrap();
        runtime.stop_worker(&workspace_b.worker_ref, None).unwrap();

        let stopped = runtime
            .list_stopped_workers_scoped(&scope("workspace-a", "server-a"))
            .unwrap();
        assert_eq!(stopped.len(), 1);
        assert_eq!(stopped[0].worker_ref, workspace_a.worker_ref);
    }

    #[test]
    fn create_list_and_detail_preserve_runtime_local_worker_authority() {
        let runtime = runtime_with_backend();
        let detail = runtime.create_worker(task_request("implement v0")).unwrap();

        assert_eq!(detail.status, WorkerStatus::Idle);
        assert_eq!(detail.config_bundle.as_ref().unwrap().id, "bundle-1");

        let list = runtime.list_workers().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].worker_ref, detail.worker_ref);
        assert_eq!(list[0].config_bundle, detail.config_bundle);

        let fetched = runtime.worker_detail(&detail.worker_ref).unwrap();
        assert_eq!(fetched.worker_id, detail.worker_id);
        assert_eq!(fetched.profile, detail.profile);
    }

    #[test]
    fn stopped_worker_list_excludes_alive_and_cancelled_workers() {
        let runtime = runtime_with_backend();
        let alive = runtime.create_worker(task_request("alive")).unwrap();
        let stopped = runtime.create_worker(task_request("stopped")).unwrap();
        let cancelled = runtime.create_worker(task_request("cancelled")).unwrap();

        runtime.stop_worker(&stopped.worker_ref, None).unwrap();
        runtime.cancel_worker(&cancelled.worker_ref, None).unwrap();

        let candidates = runtime.list_stopped_workers().unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].worker_ref, stopped.worker_ref);
        assert_eq!(candidates[0].status, WorkerStatus::Stopped);
        assert_ne!(candidates[0].worker_ref, alive.worker_ref);
        assert_ne!(candidates[0].worker_ref, cancelled.worker_ref);
    }

    #[test]
    fn synced_config_bundle_is_stored_checked_and_used_for_worker_creation_and_restore() {
        let backend = Arc::new(TestExecutionBackend::default());
        let runtime =
            Runtime::with_execution_backend(RuntimeOptions::default(), backend.clone()).unwrap();
        let mut bundle = test_bundle();
        bundle.prompt_catalog = Some(
            worker::EffectivePromptCatalog::new(
                BTreeMap::from([("default".to_string(), "workspace prompt".to_string())]),
                "schema",
                "toolchain",
            )
            .unwrap(),
        );
        bundle = bundle.with_computed_digest();
        let availability = runtime.store_config_bundle(bundle.clone()).unwrap();
        assert_eq!(availability.reference.id, "bundle-1");
        assert_eq!(availability.reference.digest, bundle.metadata.digest);
        let mut conflicting_bundle = bundle.clone();
        conflicting_bundle.profiles[0].label = Some("conflicting".to_string());
        conflicting_bundle = conflicting_bundle.with_computed_digest();
        assert!(matches!(
            runtime.store_config_bundle(conflicting_bundle),
            Err(RuntimeError::ConfigBundleDigestMismatch { .. })
        ));

        let listed = runtime.list_config_bundles().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, "bundle-1");

        let checked = runtime
            .check_config_bundle(&availability.reference)
            .unwrap();
        assert_eq!(checked.summary.digest, availability.summary.digest);

        let detail = runtime
            .create_worker(bundled_task_request("synced", &bundle))
            .unwrap();
        assert_eq!(detail.config_bundle, Some(availability.reference));
        assert_eq!(
            backend.config_bundles.lock().unwrap().as_slice(),
            &[Some(bundle.clone())]
        );

        runtime.stop_worker(&detail.worker_ref, None).unwrap();
        runtime
            .restore_worker(
                &detail.worker_ref,
                runtime.test_restore_request(&detail.worker_ref),
            )
            .unwrap();
        assert_eq!(
            backend.config_bundles.lock().unwrap().as_slice(),
            &[Some(bundle.clone()), Some(bundle)]
        );
    }

    #[test]
    fn remote_create_refreshes_workspace_config_and_revalidates_cached_etag() {
        let backend = Arc::new(TestExecutionBackend::default());
        let runtime =
            Runtime::with_execution_backend(RuntimeOptions::default(), backend.clone()).unwrap();
        let mut bundle = test_bundle();
        let archive = test_profile_source_archive();
        bundle.profile_source_archive = Some(archive.clone());
        bundle = bundle.with_computed_digest();
        backend.workspace_config_results.lock().unwrap().extend([
            WorkspaceConfigFetchResult::Modified(bundle.clone()),
            WorkspaceConfigFetchResult::NotModified,
        ]);
        let archive = archive.reference;
        let request = |objective: &str| {
            let mut request = bundled_task_request(objective, &bundle);
            request.profile_source = ProfileSourceArchiveSource::WorkspaceConfig {
                archive: archive.clone(),
            };
            request.workspace_api = Some(WorkspaceApiRef {
                workspace_id: "workspace-test".to_string(),
                base_url: "https://workspace.example".to_string(),
            });
            request
        };

        let first = request("first refresh");
        let second = request("cached refresh");
        runtime.create_worker(first).unwrap();
        runtime.create_worker(second.clone()).unwrap();
        runtime.create_worker(second).unwrap();

        let fetches = backend.workspace_config_fetches.lock().unwrap();
        assert_eq!(fetches.len(), 2);
        assert_eq!(fetches[0].cached, None);
        assert_eq!(
            fetches[1].cached,
            Some(ConfigBundleRef {
                id: bundle.metadata.id.clone(),
                digest: bundle.metadata.digest.clone(),
            })
        );
    }

    #[test]
    fn restore_does_not_require_recorded_config_bundle() {
        let (runtime, backend) = runtime_and_backend();
        let bundle = test_bundle();
        let detail = runtime
            .create_worker(bundled_task_request("missing-on-restore", &bundle))
            .unwrap();
        runtime.stop_worker(&detail.worker_ref, None).unwrap();
        runtime.lock().unwrap().config_bundles.clear();
        runtime
            .restore_worker(
                &detail.worker_ref,
                runtime.test_restore_request(&detail.worker_ref),
            )
            .unwrap();
        assert_eq!(
            backend.config_bundles.lock().unwrap().as_slice(),
            &[Some(bundle), None]
        );

        let (runtime, backend) = runtime_and_backend();
        let bundle = test_bundle();
        let detail = runtime
            .create_worker(bundled_task_request("mismatch-on-restore", &bundle))
            .unwrap();
        runtime.stop_worker(&detail.worker_ref, None).unwrap();
        let mut replacement = bundle.clone();
        replacement.profiles[0].label = Some("replacement".to_string());
        replacement = replacement.with_computed_digest();
        runtime
            .lock()
            .unwrap()
            .config_bundles
            .insert(replacement.metadata.id.clone(), replacement);
        runtime
            .restore_worker(
                &detail.worker_ref,
                runtime.test_restore_request(&detail.worker_ref),
            )
            .unwrap();
        assert_eq!(
            backend.config_bundles.lock().unwrap().as_slice(),
            &[Some(bundle), None]
        );
    }

    #[test]
    fn config_bundle_errors_are_typed() {
        let runtime = Runtime::new_memory();
        let bundle = test_bundle();

        runtime.store_config_bundle(bundle.clone()).unwrap();
        let mismatch = runtime
            .check_config_bundle(&ConfigBundleRef {
                id: bundle.metadata.id.clone(),
                digest: "0".repeat(64),
            })
            .unwrap_err();
        assert!(matches!(
            mismatch,
            RuntimeError::ConfigBundleDigestMismatch { .. }
        ));

        let mut unsupported = test_bundle();
        unsupported.declarations.push(ConfigDeclaration {
            kind: ConfigDeclarationKind::Unsupported,
            name: "plugin-registry".to_string(),
            reference: "plugin-registry:v0".to_string(),
        });
        unsupported = unsupported.with_computed_digest();
        let unsupported_err = runtime.store_config_bundle(unsupported).unwrap_err();
        assert!(matches!(
            unsupported_err,
            RuntimeError::UnsupportedConfigDeclaration { .. }
        ));
    }

    #[test]
    fn create_worker_idempotency_reuses_worker_and_rejects_different_input() {
        let runtime = runtime_with_backend();
        let mut request = task_request("idempotent");
        request.create_fingerprint = "sha256:input-1".to_string();
        request.workdir_attachments = vec![WorkingDirectoryAttachmentClaim {
            provider: Default::default(),
            alias: workdir::WorkdirAttachmentAlias::new("workdir").unwrap(),
            working_directory_id: "workdir-idempotent".to_string(),
            relative_cwd: None,
            capabilities: workdir::WorkdirSessionCapabilities::ALL,
        }];

        let first = runtime.create_worker(request.clone()).unwrap();
        let workdir_count_after_first = runtime.list_working_directories().unwrap().len();
        let replayed = runtime.create_worker(request.clone()).unwrap();
        assert_eq!(replayed.worker_ref, first.worker_ref);
        assert_eq!(runtime.list_workers().unwrap().len(), 1);
        assert_eq!(
            runtime.list_working_directories().unwrap().len(),
            workdir_count_after_first
        );

        request.create_fingerprint = "sha256:different".to_string();
        let error = runtime.create_worker(request).unwrap_err();
        assert!(
            matches!(error, RuntimeError::WorkerCreateConflict { worker_id } if worker_id == first.worker_ref.worker_id)
        );
        assert_eq!(runtime.list_workers().unwrap().len(), 1);
    }

    #[test]
    fn create_worker_rejects_system_initial_input_without_persisting_worker() {
        let runtime = runtime_with_backend();
        let mut request = task_request("system initial input");
        request.initial_input = Some(WorkerInput::notify("role/system belongs in config bundle"));

        let error = runtime.create_worker(request).unwrap_err();
        assert!(matches!(
            error,
            RuntimeError::InvalidInitialInputKind { .. }
        ));
        assert!(runtime.list_workers().unwrap().is_empty());
    }

    #[test]
    fn create_worker_does_not_infer_state_from_started_submission_ack() {
        let (runtime, backend) = runtime_and_backend();
        backend.set_dispatch_result(WorkerExecutionResult::accepted_submission(
            WorkerExecutionOperation::Input,
            "request-test",
            "test-submission",
            protocol::SubmissionDisposition::Started,
        ));
        let mut request = task_request("committed initial input is already idle");
        request.initial_input = Some(WorkerInput::user("start the ticket"));

        let detail = runtime.create_worker(request).unwrap();

        assert_eq!(detail.status, WorkerStatus::Idle);
        assert_eq!(
            detail.worker_state.as_ref().map(|snapshot| &snapshot.state),
            Some(&protocol::WorkerState::Idle)
        );
    }

    #[test]
    fn remove_waits_for_in_flight_restore_and_cannot_delete_live_execution() {
        let backend = Arc::new(TestExecutionBackend::default());
        let runtime = Arc::new(
            Runtime::with_execution_backend(RuntimeOptions::default(), backend.clone()).unwrap(),
        );
        runtime.store_config_bundle(test_bundle()).unwrap();
        let created = runtime
            .create_worker(task_request("restore remove race"))
            .unwrap();
        runtime.stop_worker(&created.worker_ref, None).unwrap();
        let gate = Arc::new(RestoreGate::default());
        *backend.restore_gate.lock().unwrap() = Some(gate.clone());

        let restore_runtime = runtime.clone();
        let restore_ref = created.worker_ref.clone();
        let restoring = std::thread::spawn(move || {
            restore_runtime.restore_worker(
                &restore_ref,
                restore_runtime.test_restore_request(&restore_ref),
            )
        });
        assert!(gate.wait_for_entered(1, std::time::Duration::from_secs(2)));
        let remove_runtime = runtime.clone();
        let remove_ref = created.worker_ref.clone();
        let removing = std::thread::spawn(move || remove_runtime.delete_worker(&remove_ref));
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert_eq!(runtime.list_workers().unwrap().len(), 1);

        gate.release();
        assert_eq!(
            restoring.join().unwrap().unwrap().status,
            WorkerStatus::Idle
        );
        assert!(matches!(
            removing.join().unwrap().unwrap_err(),
            RuntimeError::InvalidRequest(message) if message.contains("must be stopped")
        ));
        assert_eq!(runtime.list_workers().unwrap().len(), 1);
        assert!(runtime.worker_operations.lock().unwrap().is_empty());
    }

    fn assert_pending_lifecycle_errors(runtime: &Runtime, worker_ref: &WorkerRef, operation: &str) {
        let input_error = runtime
            .send_input(worker_ref, WorkerInput::user("blocked while pending"))
            .unwrap_err();
        assert_eq!(
            input_error.to_string(),
            format!(
                "worker {} execution is unavailable: worker {operation} reconciliation is pending",
                worker_ref.worker_id
            )
        );
        for error in [
            runtime.cancel_worker(worker_ref, None).unwrap_err(),
            runtime.delete_worker(worker_ref).unwrap_err(),
        ] {
            assert!(
                error
                    .to_string()
                    .contains(&format!("pending {operation} reconciliation")),
                "{error}"
            );
        }
    }

    fn test_stop_request(
        runtime: &Runtime,
        worker_ref: &WorkerRef,
        id: &str,
    ) -> runtime_api::WorkerLifecycleRequest {
        runtime_api::WorkerLifecycleRequest {
            reason: Some("normal stop".into()),
            stop_intent: Some(runtime_api::WorkerStopIntent {
                expected_observation_token: runtime
                    .worker_detail(worker_ref)
                    .unwrap()
                    .restore_observation_token
                    .unwrap(),
                request_id: id.into(),
            }),
        }
    }

    #[test]
    fn coordinate_stop_admits_without_cleanup_and_dispatches_the_same_operation() {
        let (runtime, backend) = runtime_and_backend();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let worker = runtime
            .create_worker(task_request("two-phase stop"))
            .unwrap();
        let request = test_stop_request(&runtime, &worker.worker_ref, "admit-then-dispatch");
        assert!(matches!(
            runtime.coordinate_worker_stop(
                &worker.worker_ref,
                runtime_api::WorkerLifecycleRequest::default()
            ),
            Err(RuntimeError::InvalidRequest(_))
        ));
        assert_eq!(
            runtime
                .coordinate_worker_stop(&worker.worker_ref, request.clone())
                .unwrap(),
            crate::catalog::WorkerStopOutcome::Pending
        );
        let operation_id = runtime
            .lock()
            .unwrap()
            .worker(&worker.worker_ref)
            .unwrap()
            .pending_stop()
            .unwrap()
            .operation_id;
        let admitted_token = runtime
            .worker_detail(&worker.worker_ref)
            .unwrap()
            .restore_observation_token;
        assert_eq!(
            runtime
                .coordinate_worker_stop(&worker.worker_ref, request.clone())
                .unwrap(),
            crate::catalog::WorkerStopOutcome::Pending
        );
        assert_eq!(
            runtime
                .worker_detail(&worker.worker_ref)
                .unwrap()
                .restore_observation_token,
            admitted_token
        );
        assert_eq!(*backend.stop_count.lock().unwrap(), 0);
        assert_eq!(
            runtime.worker_detail(&worker.worker_ref).unwrap().status,
            WorkerStatus::Idle
        );
        let mut changed = request.clone();
        changed.reason = Some("changed admission input".into());
        assert!(matches!(
            runtime.coordinate_worker_stop(&worker.worker_ref, changed),
            Err(RuntimeError::StopRequestConflict { .. })
        ));
        let ack = runtime
            .stop_worker_request(&worker.worker_ref, request.clone())
            .unwrap();
        assert!(!ack.replayed);
        assert_eq!(
            backend.stop_operation_ids.lock().unwrap().as_slice(),
            &[operation_id]
        );
        runtime
            .restore_worker(
                &worker.worker_ref,
                runtime.test_restore_request(&worker.worker_ref),
            )
            .unwrap();
        let restored_token = runtime
            .worker_detail(&worker.worker_ref)
            .unwrap()
            .restore_observation_token;
        assert!(
            matches!(runtime.coordinate_worker_stop(&worker.worker_ref, request.clone()).unwrap(), crate::catalog::WorkerStopOutcome::Stopped { ack } if ack.replayed)
        );
        let mut unseen_old = request;
        unseen_old.stop_intent.as_mut().unwrap().request_id = "unseen-old-generation".into();
        assert!(matches!(
            runtime.coordinate_worker_stop(&worker.worker_ref, unseen_old),
            Err(RuntimeError::StopObservationConflict { .. })
        ));
        assert_eq!(*backend.stop_count.lock().unwrap(), 1);
        assert_eq!(
            runtime
                .worker_detail(&worker.worker_ref)
                .unwrap()
                .restore_observation_token,
            restored_token
        );
    }

    #[test]
    fn coordinate_stop_never_waits_for_cleanup_while_a_caller_gate_may_be_held() {
        let (runtime, backend) = runtime_and_backend();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let worker = runtime
            .create_worker(task_request("stop admission busy"))
            .unwrap();
        let request = test_stop_request(&runtime, &worker.worker_ref, "busy-stop");
        let operation_lock = runtime.worker_operation_lock(worker.worker_id).unwrap();
        let guard = operation_lock.lock().unwrap();
        assert!(matches!(
            runtime.coordinate_worker_stop(&worker.worker_ref, request.clone()),
            Err(RuntimeError::StopAdmissionBusy { .. })
        ));
        assert!(
            runtime
                .lock()
                .unwrap()
                .worker(&worker.worker_ref)
                .unwrap()
                .restore_guard
                .stop_results
                .is_empty()
        );
        assert_eq!(*backend.stop_count.lock().unwrap(), 0);
        drop(guard);
        assert_eq!(
            runtime
                .coordinate_worker_stop(&worker.worker_ref, request)
                .unwrap(),
            crate::catalog::WorkerStopOutcome::Pending
        );
    }

    #[cfg(feature = "fs-store")]
    #[test]
    fn coordinate_stop_unknown_admission_ends_interrupted_without_backend_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let options = FsRuntimeStoreOptions::new(dir.path()).with_runtime_id("stop-admit-unknown");
        let backend = Arc::new(TestExecutionBackend::default());
        let runtime =
            Runtime::with_fs_store_and_execution_backend(options.clone(), backend.clone()).unwrap();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let worker = runtime
            .create_worker(task_request("unknown Stop admission"))
            .unwrap();
        let request = test_stop_request(&runtime, &worker.worker_ref, "interrupted");
        runtime_store(&runtime)
            .fail_next_worker_write(crate::fs_store::AtomicWriteFault::AfterRename);
        assert!(matches!(
            runtime.coordinate_worker_stop(&worker.worker_ref, request.clone()),
            Err(RuntimeError::StoreCommitOutcomeUnknown { .. })
        ));
        runtime_store(&runtime).fail_next_worker_reconcile_read();
        assert!(
            runtime
                .worker_stop_outcome(&worker.worker_ref, request.clone())
                .is_err()
        );
        assert_eq!(
            runtime
                .worker_stop_outcome(&worker.worker_ref, request.clone())
                .unwrap(),
            crate::catalog::WorkerStopOutcome::Interrupted
        );
        assert!(matches!(
            runtime.stop_worker_request(&worker.worker_ref, request.clone()),
            Err(RuntimeError::StopRequestInterrupted { .. })
        ));
        assert_eq!(*backend.stop_count.lock().unwrap(), 0);
        drop(runtime);
        let backend = Arc::new(TestExecutionBackend::default());
        let reopened =
            Runtime::with_fs_store_and_execution_backend(options, backend.clone()).unwrap();
        assert_eq!(
            reopened
                .worker_stop_outcome(&worker.worker_ref, request)
                .unwrap(),
            crate::catalog::WorkerStopOutcome::Interrupted
        );
        assert_eq!(*backend.stop_count.lock().unwrap(), 0);
        assert_eq!(*backend.restore_count.lock().unwrap(), 0);
    }

    #[cfg(feature = "fs-store")]
    #[test]
    fn stop_owner_capacity_rejects_admission_before_mutation_or_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let backend = Arc::new(TestExecutionBackend::default());
        let runtime = Runtime::with_fs_store_and_execution_backend(
            crate::fs_store::FsRuntimeStoreOptions {
                root: dir.path().join("runtime"),
                runtime_id: "stop-admit-capacity".into(),
                display_name: None,
            },
            backend.clone(),
        )
        .unwrap();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let worker = runtime
            .create_worker(task_request("stop admission capacity"))
            .unwrap();
        let mut request = test_stop_request(&runtime, &worker.worker_ref, "oversized-stop-owner");
        request.reason = Some("x".repeat(8 * 1024 * 1024));
        for result in [
            runtime
                .coordinate_worker_stop(&worker.worker_ref, request.clone())
                .map(|_| ()),
            runtime
                .stop_worker_request(&worker.worker_ref, request.clone())
                .map(|_| ()),
        ] {
            assert!(
                matches!(result, Err(RuntimeError::InvalidRequest(message)) if message.contains("canonical reader limit"))
            );
        }
        let observed = runtime_store(&runtime)
            .read_worker_record(&worker.worker_ref)
            .unwrap();
        assert_eq!(observed.status, WorkerStatus::Idle);
        let state = runtime.lock().unwrap();
        let record = state.worker(&worker.worker_ref).unwrap();
        assert!(record.pending_stop().is_none());
        assert!(record.restore_guard.stop_results.is_empty());
        assert_eq!(
            Some(record.restore_guard.observation_token.clone()),
            worker.restore_observation_token
        );
        assert_eq!(*backend.stop_count.lock().unwrap(), 0);
    }

    #[test]
    fn stop_intent_rejects_unseen_old_observation_after_restore_and_replays_historical_receipt() {
        let (runtime, backend) = runtime_and_backend();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let worker = runtime.create_worker(task_request("fenced stop")).unwrap();
        let old = test_stop_request(&runtime, &worker.worker_ref, "late-unseen");
        runtime.stop_worker(&worker.worker_ref, None).unwrap();
        let restore = runtime.test_restore_request(&worker.worker_ref);
        runtime
            .restore_worker(&worker.worker_ref, restore.clone())
            .unwrap();
        assert!(matches!(
            runtime.stop_worker_request(&worker.worker_ref, old.clone()),
            Err(RuntimeError::StopObservationConflict { .. })
        ));
        assert_eq!(
            runtime
                .worker_stop_outcome(&worker.worker_ref, old)
                .unwrap(),
            crate::catalog::WorkerStopOutcome::NotFound
        );
        assert_eq!(*backend.stop_count.lock().unwrap(), 1);

        let stop = test_stop_request(&runtime, &worker.worker_ref, "owned-stop");
        let mut receipt = runtime
            .stop_worker_request(&worker.worker_ref, stop.clone())
            .unwrap();
        assert!(!receipt.replayed, "first stop is not a historical receipt");
        receipt.replayed = true; // Expected transport evidence on replay/query only.
        // A stop must preserve the earlier Restore receipt as historical only.
        runtime.restore_worker(&worker.worker_ref, restore).unwrap();
        assert_eq!(
            runtime.worker_detail(&worker.worker_ref).unwrap().status,
            WorkerStatus::Stopped
        );
        runtime
            .restore_worker(
                &worker.worker_ref,
                runtime.test_restore_request(&worker.worker_ref),
            )
            .unwrap();
        let before = runtime.worker_detail(&worker.worker_ref).unwrap();
        assert_eq!(
            runtime
                .stop_worker_request(&worker.worker_ref, stop.clone())
                .unwrap(),
            receipt
        );
        assert_eq!(
            runtime
                .worker_stop_outcome(&worker.worker_ref, stop)
                .unwrap(),
            crate::catalog::WorkerStopOutcome::Stopped { ack: receipt }
        );
        let after = runtime.worker_detail(&worker.worker_ref).unwrap();
        assert_eq!(after.status, WorkerStatus::Idle);
        assert_eq!(
            after.restore_observation_token,
            before.restore_observation_token
        );
        assert_eq!(*backend.stop_count.lock().unwrap(), 2);
        assert_eq!(*backend.restore_count.lock().unwrap(), 2);
    }

    #[test]
    fn current_stopped_status_and_cancel_are_not_historical_stop_receipts() {
        let (runtime, backend) = runtime_and_backend();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let worker = runtime
            .create_worker(task_request("current lifecycle ack"))
            .unwrap();
        assert!(
            !runtime
                .cancel_worker(&worker.worker_ref, None)
                .unwrap()
                .replayed
        );
        assert!(
            !runtime
                .stop_worker(&worker.worker_ref, None)
                .unwrap()
                .replayed
        );
        assert!(
            !runtime
                .cancel_worker(&worker.worker_ref, None)
                .unwrap()
                .replayed
        );
        let request = test_stop_request(&runtime, &worker.worker_ref, "already-stopped");
        let current = runtime
            .stop_worker_request(&worker.worker_ref, request.clone())
            .unwrap();
        assert!(
            !current.replayed,
            "new stop intent on current stopped status is fresh"
        );
        assert!(
            runtime
                .stop_worker_request(&worker.worker_ref, request.clone())
                .unwrap()
                .replayed
        );
        assert!(
            matches!(runtime.worker_stop_outcome(&worker.worker_ref, request).unwrap(), crate::catalog::WorkerStopOutcome::Stopped { ack } if ack.replayed)
        );
        assert!(
            !runtime
                .stop_worker(&worker.worker_ref, None)
                .unwrap()
                .replayed
        );
        assert_eq!(*backend.stop_count.lock().unwrap(), 1);
    }

    #[test]
    fn stop_intent_same_id_binds_reason_and_observation_for_stop_and_lookup() {
        let (runtime, backend) = runtime_and_backend();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let worker = runtime
            .create_worker(task_request("stop input binding"))
            .unwrap();
        let request = test_stop_request(&runtime, &worker.worker_ref, "bound-stop");
        runtime
            .stop_worker_request(&worker.worker_ref, request.clone())
            .unwrap();
        let mut changed_reason = request.clone();
        changed_reason.reason = None;
        let mut changed_token = request.clone();
        changed_token
            .stop_intent
            .as_mut()
            .unwrap()
            .expected_observation_token
            .push_str("-changed");
        for changed in [changed_reason, changed_token] {
            assert!(matches!(
                runtime.stop_worker_request(&worker.worker_ref, changed.clone()),
                Err(RuntimeError::StopRequestConflict { .. })
            ));
            assert!(matches!(
                runtime.worker_stop_outcome(&worker.worker_ref, changed),
                Err(RuntimeError::StopRequestConflict { .. })
            ));
        }
        assert_eq!(*backend.stop_count.lock().unwrap(), 1);
    }

    #[test]
    fn failed_stop_intent_is_terminal_and_cannot_target_a_restored_execution() {
        let (runtime, backend) = runtime_and_backend();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let worker = runtime
            .create_worker(task_request("failed typed Stop"))
            .unwrap();
        let request = test_stop_request(&runtime, &worker.worker_ref, "failed-stop");
        backend.set_stop_result(WorkerExecutionResult::errored(
            WorkerExecutionOperation::Stop,
            "timeout before termination",
        ));
        runtime
            .stop_worker_request(&worker.worker_ref, request.clone())
            .unwrap_err();
        assert!(matches!(
            runtime
                .worker_stop_outcome(&worker.worker_ref, request.clone())
                .unwrap(),
            crate::catalog::WorkerStopOutcome::Failed { .. }
        ));
        assert!(
            runtime
                .lock()
                .unwrap()
                .worker(&worker.worker_ref)
                .unwrap()
                .pending_stop()
                .is_none()
        );
        assert!(matches!(
            runtime.stop_worker_request(&worker.worker_ref, request.clone()),
            Err(RuntimeError::StopRequestFailed {
                cause: RuntimeControlCause::ExecutionRejected,
                ..
            })
        ));
        runtime.stop_worker(&worker.worker_ref, None).unwrap();
        runtime
            .restore_worker(
                &worker.worker_ref,
                runtime.test_restore_request(&worker.worker_ref),
            )
            .unwrap();
        assert!(matches!(
            runtime.stop_worker_request(&worker.worker_ref, request),
            Err(RuntimeError::StopRequestFailed {
                cause: RuntimeControlCause::ExecutionRejected,
                ..
            })
        ));
        let ids = backend.stop_operation_ids.lock().unwrap();
        assert_eq!(ids.len(), 2);
        assert_ne!(ids[0], ids[1]);
        assert_eq!(
            runtime.worker_detail(&worker.worker_ref).unwrap().status,
            WorkerStatus::Idle
        );
    }

    #[test]
    fn failed_legacy_stop_allows_a_fresh_request_not_the_same_operation() {
        let (runtime, backend) = runtime_and_backend();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let worker = runtime
            .create_worker(task_request("legacy pending stop"))
            .unwrap();
        backend.set_stop_result(WorkerExecutionResult::errored(
            WorkerExecutionOperation::Stop,
            "cleanup unknown",
        ));
        runtime.stop_worker(&worker.worker_ref, None).unwrap_err();
        let request = test_stop_request(&runtime, &worker.worker_ref, "legacy-recovery");
        let mut receipt = runtime
            .stop_worker_request(&worker.worker_ref, request.clone())
            .unwrap();
        assert!(!receipt.replayed, "new Stop request is fresh");
        receipt.replayed = true;
        assert_eq!(
            runtime
                .worker_stop_outcome(&worker.worker_ref, request)
                .unwrap(),
            crate::catalog::WorkerStopOutcome::Stopped { ack: receipt }
        );
        let ids = backend.stop_operation_ids.lock().unwrap();
        assert_eq!(ids.len(), 2);
        assert_ne!(ids[0], ids[1]);
    }

    #[cfg(feature = "fs-store")]
    include!("runtime/execution_termination_tests.rs");

    include!("runtime/trusted_removal_tests.rs");

    #[cfg(feature = "fs-store")]
    #[test]
    fn legacy_restore_guard_without_stop_results_reopens_without_losing_observation() {
        let dir = tempfile::tempdir().unwrap();
        let options = crate::fs_store::FsRuntimeStoreOptions {
            root: dir.path().join("runtime"),
            runtime_id: "legacy-stop-guard".into(),
            display_name: None,
        };
        let runtime = Runtime::with_fs_store_and_execution_backend(
            options.clone(),
            Arc::new(TestExecutionBackend::default()),
        )
        .unwrap();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let worker = runtime
            .create_worker(task_request("legacy stop guard"))
            .unwrap();
        runtime.stop_worker(&worker.worker_ref, None).unwrap();
        let observed = runtime
            .worker_detail(&worker.worker_ref)
            .unwrap()
            .restore_observation_token;
        let document: serde_json::Value = serde_json::from_slice(
            &std::fs::read(
                options
                    .root
                    .join("workers")
                    .join(worker.worker_id.to_string())
                    .join("worker.json"),
            )
            .unwrap(),
        )
        .unwrap();
        assert!(document["restore_guard"].get("stop_results").is_none());
        drop(runtime);
        let runtime = Runtime::with_fs_store_and_execution_backend(
            options,
            Arc::new(TestExecutionBackend::default()),
        )
        .unwrap();
        assert_eq!(
            runtime
                .worker_detail(&worker.worker_ref)
                .unwrap()
                .restore_observation_token,
            observed
        );
        let request = test_stop_request(&runtime, &worker.worker_ref, "never-admitted");
        assert_eq!(
            runtime
                .worker_stop_outcome(&worker.worker_ref, request)
                .unwrap(),
            crate::catalog::WorkerStopOutcome::NotFound
        );
    }

    #[cfg(feature = "fs-store")]
    #[test]
    fn interrupted_stop_admission_reopens_without_owner_and_allows_explicit_restore() {
        let dir = tempfile::tempdir().unwrap();
        let options =
            FsRuntimeStoreOptions::new(dir.path()).with_runtime_id("interrupted-stop-reopen");
        let backend = Arc::new(TestExecutionBackend::default());
        let runtime =
            Runtime::with_fs_store_and_execution_backend(options.clone(), backend.clone()).unwrap();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let worker = runtime
            .create_worker(task_request("interrupted Stop"))
            .unwrap();
        let request = test_stop_request(&runtime, &worker.worker_ref, "old-stop");
        runtime
            .coordinate_worker_stop(&worker.worker_ref, request.clone())
            .unwrap();
        drop(runtime);
        let backend = Arc::new(TestExecutionBackend::default());
        let reopened =
            Runtime::with_fs_store_and_execution_backend(options, backend.clone()).unwrap();
        assert_eq!(*backend.stop_count.lock().unwrap(), 0);
        assert_eq!(*backend.restore_count.lock().unwrap(), 0);
        assert!(
            reopened
                .lock()
                .unwrap()
                .worker(&worker.worker_ref)
                .unwrap()
                .pending_stop()
                .is_none()
        );
        assert_eq!(
            reopened
                .worker_stop_outcome(&worker.worker_ref, request.clone())
                .unwrap(),
            crate::catalog::WorkerStopOutcome::Interrupted
        );
        reopened
            .restore_worker(
                &worker.worker_ref,
                reopened.test_restore_request(&worker.worker_ref),
            )
            .unwrap();
        assert!(matches!(
            reopened.stop_worker_request(&worker.worker_ref, request),
            Err(RuntimeError::StopRequestInterrupted { .. })
        ));
        assert_eq!(*backend.stop_count.lock().unwrap(), 0);
        assert_eq!(*backend.restore_count.lock().unwrap(), 1);
    }

    #[cfg(feature = "fs-store")]
    #[test]
    fn stop_intent_failed_admission_does_not_bind_id_or_rotate_observation() {
        let dir = tempfile::tempdir().unwrap();
        let backend = Arc::new(TestExecutionBackend::default());
        let runtime = Runtime::with_fs_store_and_execution_backend(
            crate::fs_store::FsRuntimeStoreOptions {
                root: dir.path().join("runtime"),
                runtime_id: "stop-intent-failed-write".into(),
                display_name: None,
            },
            backend.clone(),
        )
        .unwrap();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let worker = runtime
            .create_worker(task_request("failed stop admission"))
            .unwrap();
        let request = test_stop_request(&runtime, &worker.worker_ref, "retry-admission");
        runtime_store(&runtime)
            .fail_next_worker_write(crate::fs_store::AtomicWriteFault::BeforeRename);
        assert!(
            runtime
                .stop_worker_request(&worker.worker_ref, request.clone())
                .is_err()
        );
        assert_eq!(
            runtime
                .worker_stop_outcome(&worker.worker_ref, request.clone())
                .unwrap(),
            crate::catalog::WorkerStopOutcome::NotFound
        );
        assert_eq!(*backend.stop_count.lock().unwrap(), 0);
        assert_eq!(
            runtime
                .worker_detail(&worker.worker_ref)
                .unwrap()
                .restore_observation_token,
            worker.restore_observation_token
        );
        runtime
            .stop_worker_request(&worker.worker_ref, request)
            .unwrap();
        assert_eq!(*backend.stop_count.lock().unwrap(), 1);
    }

    #[cfg(feature = "fs-store")]
    #[test]
    fn stop_intent_terminal_unknown_lookup_recovers_receipt_without_restop() {
        let dir = tempfile::tempdir().unwrap();
        let backend = Arc::new(TestExecutionBackend::default());
        let runtime = Arc::new(
            Runtime::with_fs_store_and_execution_backend(
                crate::fs_store::FsRuntimeStoreOptions {
                    root: dir.path().join("runtime"),
                    runtime_id: "stop-intent-terminal-unknown".into(),
                    display_name: None,
                },
                backend.clone(),
            )
            .unwrap(),
        );
        runtime.store_config_bundle(test_bundle()).unwrap();
        let worker = runtime
            .create_worker(task_request("terminal stop unknown"))
            .unwrap();
        let request = test_stop_request(&runtime, &worker.worker_ref, "terminal-unknown");
        let gate = Arc::new(RestoreGate::default());
        *backend.stop_gate.lock().unwrap() = Some(gate.clone());
        let stopping = {
            let runtime = runtime.clone();
            let worker_ref = worker.worker_ref.clone();
            let request = request.clone();
            std::thread::spawn(move || runtime.stop_worker_request(&worker_ref, request))
        };
        let entered = gate.wait_for_entered(1, std::time::Duration::from_secs(2));
        if entered {
            runtime_store(&runtime)
                .fail_next_worker_write(crate::fs_store::AtomicWriteFault::AfterRename);
        }
        gate.release();
        let result = stopping.join().unwrap();
        assert!(entered, "backend stop did not reach the test gate");
        assert!(matches!(
            result,
            Err(RuntimeError::WorkerStopPersistenceFailed { .. })
        ));
        assert!(matches!(
            runtime
                .worker_stop_outcome(&worker.worker_ref, request.clone())
                .unwrap(),
            crate::catalog::WorkerStopOutcome::Stopped { ack } if ack.replayed
        ));
        let replay = runtime
            .stop_worker_request(&worker.worker_ref, request)
            .unwrap();
        assert!(replay.replayed);
        assert_eq!(*backend.stop_count.lock().unwrap(), 1);
    }

    #[test]
    fn failed_stop_ends_call_and_a_fresh_request_rechecks_the_execution_owner() {
        let (runtime, backend) = runtime_and_backend();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let worker = runtime.create_worker(task_request("failed Stop")).unwrap();
        backend.set_stop_result(WorkerExecutionResult::errored(
            WorkerExecutionOperation::Stop,
            "termination timed out",
        ));
        assert!(matches!(
            runtime.stop_worker(&worker.worker_ref, None),
            Err(RuntimeError::WorkerExecutionRejected { .. })
        ));
        assert!(
            runtime
                .lock()
                .unwrap()
                .worker(&worker.worker_ref)
                .unwrap()
                .pending_stop()
                .is_none()
        );
        assert_eq!(
            runtime.worker_detail(&worker.worker_ref).unwrap().status,
            WorkerStatus::Idle
        );
        runtime.stop_worker(&worker.worker_ref, None).unwrap();
        let ids = backend.stop_operation_ids.lock().unwrap();
        assert_eq!(ids.len(), 2);
        assert_ne!(ids[0], ids[1]);
        assert_eq!(
            runtime.worker_detail(&worker.worker_ref).unwrap().status,
            WorkerStatus::Stopped
        );
    }

    #[cfg(feature = "fs-store")]
    #[test]
    fn fs_store_metadata_free_stop_preserves_identity_without_restarting_the_call() {
        let dir = tempfile::tempdir().unwrap();
        let options = FsRuntimeStoreOptions::new(dir.path()).with_runtime_id("metadata-free-stop");
        let backend = Arc::new(TestExecutionBackend::default());
        let runtime =
            Runtime::with_fs_store_and_execution_backend(options.clone(), backend.clone()).unwrap();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let worker = runtime
            .create_worker(task_request("metadata-free Stop"))
            .unwrap();
        runtime
            .lock()
            .unwrap()
            .worker_mut(&worker.worker_ref)
            .unwrap()
            .request = None;
        runtime_store(&runtime)
            .fail_next_worker_write(crate::fs_store::AtomicWriteFault::AfterRename);
        assert!(matches!(
            runtime.stop_worker(&worker.worker_ref, None),
            Err(RuntimeError::StoreCommitOutcomeUnknown { .. })
        ));
        drop(runtime);
        let backend = Arc::new(TestExecutionBackend::default());
        let reopened =
            Runtime::with_fs_store_and_execution_backend(options, backend.clone()).unwrap();
        let detail = reopened.worker_detail(&worker.worker_ref).unwrap();
        assert!(!detail.execution_metadata_available);
        assert_eq!(
            detail.lifecycle,
            crate::catalog::WorkerLifecycleState::AwaitingRestore
        );
        assert_eq!(*backend.stop_count.lock().unwrap(), 0);
        assert_eq!(*backend.restore_count.lock().unwrap(), 0);
        assert!(
            reopened
                .execution_termination(&worker.worker_ref)
                .unwrap()
                .is_none()
        );
    }

    #[cfg(feature = "fs-store")]
    #[test]
    fn fs_store_stop_intent_survives_restart_without_a_stop_continuation_or_auto_restore() {
        let dir = tempfile::tempdir().unwrap();
        let options = FsRuntimeStoreOptions::new(dir.path()).with_runtime_id("stop-intent-only");
        let backend = Arc::new(TestExecutionBackend::default());
        let runtime =
            Runtime::with_fs_store_and_execution_backend(options.clone(), backend.clone()).unwrap();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let worker = runtime
            .create_worker(task_request("persist only stop intent"))
            .unwrap();
        let request = test_stop_request(&runtime, &worker.worker_ref, "interrupted-intent");
        runtime
            .coordinate_worker_stop(&worker.worker_ref, request.clone())
            .unwrap();
        let path = options
            .root
            .join("workers")
            .join(worker.worker_id.to_string())
            .join("worker.json");
        let disk: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(disk["execution_state"]["state"], "suspended");
        assert!(disk["restore_guard"].get("stop_owners").is_none());
        assert!(
            disk["restore_guard"]["stop_results"]["interrupted-intent"]
                .get("operation_id")
                .is_none()
        );
        assert!(disk["restore_guard"]["stop_results"]["interrupted-intent"]["receipt"].is_null());
        assert_eq!(*backend.stop_count.lock().unwrap(), 0);
        drop(runtime);
        for _ in 0..2 {
            let backend = Arc::new(TestExecutionBackend::default());
            let reopened =
                Runtime::with_fs_store_and_execution_backend(options.clone(), backend.clone())
                    .unwrap();
            assert_eq!(*backend.stop_count.lock().unwrap(), 0);
            assert_eq!(*backend.restore_count.lock().unwrap(), 0);
            assert!(
                reopened
                    .lock()
                    .unwrap()
                    .worker(&worker.worker_ref)
                    .unwrap()
                    .pending_stop()
                    .is_none()
            );
            assert_eq!(
                reopened
                    .worker_stop_outcome(&worker.worker_ref, request.clone())
                    .unwrap(),
                crate::catalog::WorkerStopOutcome::Interrupted
            );
            reopened
                .lock()
                .unwrap()
                .persist_worker(&worker.worker_id)
                .unwrap();
        }
    }

    #[test]
    fn restore_waits_for_in_flight_stop_cleanup() {
        let backend = Arc::new(TestExecutionBackend::default());
        let runtime = Arc::new(
            Runtime::with_execution_backend(RuntimeOptions::default(), backend.clone()).unwrap(),
        );
        runtime.store_config_bundle(test_bundle()).unwrap();
        let created = runtime
            .create_worker(task_request("stop restore race"))
            .unwrap();
        let gate = Arc::new(RestoreGate::default());
        *backend.stop_gate.lock().unwrap() = Some(gate.clone());

        let stop_runtime = runtime.clone();
        let stop_ref = created.worker_ref.clone();
        let stopping = std::thread::spawn(move || stop_runtime.stop_worker(&stop_ref, None));
        assert!(gate.wait_for_entered(1, std::time::Duration::from_secs(2)));

        let restore_runtime = runtime.clone();
        let restore_ref = created.worker_ref.clone();
        let request = runtime.test_restore_request(&restore_ref);
        let restoring =
            std::thread::spawn(move || restore_runtime.restore_worker(&restore_ref, request));
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert_eq!(
            *backend.restore_count.lock().unwrap(),
            0,
            "restore reached the backend before stop cleanup completed"
        );

        gate.release();
        stopping.join().unwrap().unwrap();
        assert!(matches!(
            restoring.join().unwrap(),
            Err(RuntimeError::RestoreObservationStale { .. })
        ));
        assert_eq!(*backend.stop_count.lock().unwrap(), 1);
        assert_eq!(*backend.restore_count.lock().unwrap(), 0);
        let restored = runtime
            .restore_worker(
                &created.worker_ref,
                runtime.test_restore_request(&created.worker_ref),
            )
            .unwrap();
        assert_eq!(*backend.restore_count.lock().unwrap(), 1);
        assert_eq!(restored.status, WorkerStatus::Idle);
        assert_eq!(
            restored.worker_state.as_ref().map(|state| &state.state),
            Some(&protocol::WorkerState::Idle)
        );
    }

    #[cfg(feature = "fs-store")]
    #[test]
    fn stop_preserves_pending_restore_owner_across_unknown_commit_and_restart() {
        for mode in [WorkerRestoreMode::Automatic, WorkerRestoreMode::Explicit] {
            let dir = tempfile::tempdir().unwrap();
            let options = crate::fs_store::FsRuntimeStoreOptions {
                root: dir.path().join("runtime"),
                runtime_id: "stop-pending-restore".to_string(),
                display_name: None,
            };
            let backend = Arc::new(TestExecutionBackend::default());
            let runtime =
                Runtime::with_fs_store_and_execution_backend(options.clone(), backend.clone())
                    .unwrap();
            runtime.store_config_bundle(test_bundle()).unwrap();
            let worker = runtime
                .create_worker(task_request("stop pending restore"))
                .unwrap();
            runtime.stop_worker(&worker.worker_ref, None).unwrap();
            if mode == WorkerRestoreMode::Automatic {
                let mut state = runtime.lock().unwrap();
                let record = state.worker_mut(&worker.worker_ref).unwrap();
                record.execution = WorkerExecutionState::AwaitingRestore(WorkerStatus::Idle);

                state.persist_worker(&worker.worker_id).unwrap();
            }
            *backend.restore_result.lock().unwrap() =
                Some(WorkerExecutionSpawnResult::ReconciliationRequired {
                    result: WorkerExecutionResult::errored(
                        WorkerExecutionOperation::Restore,
                        "cleanup owner is pending",
                    ),
                    worker_state: None,
                    workdir_attachments: Vec::new(),
                });
            let restored = runtime
                .restore_worker_under_lock(&worker.worker_ref, mode)
                .unwrap();
            assert_eq!(restored.state, WorkerRestoreState::ReconciliationRequired);
            let restore_id = runtime
                .lock()
                .unwrap()
                .worker(&worker.worker_ref)
                .unwrap()
                .pending_restore()
                .unwrap()
                .operation_id;
            runtime_store(&runtime)
                .fail_next_worker_write(crate::fs_store::AtomicWriteFault::AfterRename);
            assert!(matches!(
                runtime.stop_worker(&worker.worker_ref, None),
                Err(RuntimeError::StoreCommitOutcomeUnknown { .. })
            ));
            let state = runtime.lock().unwrap();
            let record = state.worker(&worker.worker_ref).unwrap();
            assert!(record.pending_stop().is_none());
            assert!(record.restore_guard.automatic_restore_suppressed);
            assert_eq!(record.pending_restore().unwrap().operation_id, restore_id);
            drop(state);
            drop(runtime);
            let retry_backend = Arc::new(TestExecutionBackend::default());
            let retry =
                Runtime::with_fs_store_and_execution_backend(options, retry_backend.clone())
                    .unwrap();
            assert_eq!(
                *retry_backend.restore_count.lock().unwrap(),
                0,
                "Stop must not launch a Controller to clean up restore"
            );
            assert!(retry_backend.stop_operation_ids.lock().unwrap().is_empty());
            {
                let state = retry.lock().unwrap();
                let record = state.worker(&worker.worker_ref).unwrap();
                assert!(record.pending_stop().is_none());
                assert!(record.restore_guard.automatic_restore_suppressed);
                assert_eq!(record.pending_restore().unwrap().operation_id, restore_id);
            }
            // An independent unresolved Restore owner remains intact. Only a
            // new explicit Stop may ask the current owner to end its resources.
            retry.stop_worker(&worker.worker_ref, None).unwrap();
            let stop_ids = retry_backend.stop_operation_ids.lock().unwrap();
            assert_eq!(stop_ids.len(), 1);
            assert_ne!(stop_ids[0], restore_id);
            drop(stop_ids);
            assert_eq!(
                retry.worker_detail(&worker.worker_ref).unwrap().status,
                WorkerStatus::Stopped
            );
            assert!(retry.delete_worker(&worker.worker_ref).unwrap().deleted);
        }
    }

    #[test]
    fn concurrent_exact_restores_share_one_execution() {
        let backend = Arc::new(TestExecutionBackend::default());
        let runtime = Arc::new(
            Runtime::with_execution_backend(RuntimeOptions::default(), backend.clone()).unwrap(),
        );
        runtime.store_config_bundle(test_bundle()).unwrap();
        let created = runtime
            .create_worker(task_request("concurrent restore"))
            .unwrap();
        runtime.stop_worker(&created.worker_ref, None).unwrap();

        let gate = Arc::new(RestoreGate::default());
        *backend.restore_gate.lock().unwrap() = Some(gate.clone());
        let request = runtime.test_restore_request(&created.worker_ref);
        let start = Arc::new(Barrier::new(3));
        let mut threads = Vec::new();
        for _ in 0..2 {
            let runtime = runtime.clone();
            let worker_ref = created.worker_ref.clone();
            let start = start.clone();
            let request = request.clone();
            threads.push(std::thread::spawn(move || {
                start.wait();
                runtime.restore_worker(&worker_ref, request)
            }));
        }
        start.wait();
        assert!(gate.wait_for_entered(1, std::time::Duration::from_secs(2)));
        let duplicate_entered = gate.wait_for_entered(2, std::time::Duration::from_millis(100));
        gate.release();

        let restored = threads
            .into_iter()
            .map(|thread| thread.join().unwrap().unwrap())
            .collect::<Vec<_>>();
        assert!(
            !duplicate_entered,
            "a second backend restore ran concurrently"
        );
        assert_eq!(*backend.restore_count.lock().unwrap(), 1);
        assert_eq!(restored[0].worker_ref, restored[1].worker_ref);
        assert_eq!(restored[0].worker_state, restored[1].worker_state);
        assert!(runtime.worker_operations.lock().unwrap().is_empty());
    }

    #[test]
    fn restore_coordination_busy_preserves_pending_stop_and_retained_receipts() {
        let (runtime, backend) = runtime_and_backend();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let worker = runtime
            .create_worker(task_request("restore admission busy"))
            .unwrap();
        runtime.stop_worker(&worker.worker_ref, None).unwrap();
        runtime
            .restore_worker(
                &worker.worker_ref,
                runtime.test_restore_request(&worker.worker_ref),
            )
            .unwrap();
        let stop = test_stop_request(&runtime, &worker.worker_ref, "admitted-stop");
        runtime
            .coordinate_worker_stop(&worker.worker_ref, stop)
            .unwrap();
        let snapshot = || {
            let state = runtime.lock().unwrap();
            let record = state.worker(&worker.worker_ref).unwrap();
            assert!(
                record
                    .restore_guard
                    .owners
                    .values()
                    .any(|owner| owner.receipt.is_some())
            );
            (
                serde_json::to_value(&record.restore_guard).unwrap(),
                record.pending_stop(),
                record.pending_restore(),
                record.status(),
            )
        };
        let before = snapshot();
        for preparation in [Some(runtime_api::WorkerRestorePreparation::default()), None] {
            let operation_lock = runtime.worker_operation_lock(worker.worker_id).unwrap();
            let guard = operation_lock.lock().unwrap();
            let request = runtime_api::WorkerRestoreCoordinationRequest {
                expected_observation_token: runtime
                    .worker_detail(&worker.worker_ref)
                    .unwrap()
                    .restore_observation_token
                    .unwrap(),
                request_id: "busy-restore".into(),
                preparation,
            };
            let (tx, rx) = std::sync::mpsc::channel();
            let coordinating = {
                let runtime = runtime.clone();
                let worker_ref = worker.worker_ref.clone();
                std::thread::spawn(move || {
                    let _ = tx.send(runtime.coordinate_worker_restore_operation(
                        &worker_ref,
                        request,
                        None,
                    ));
                })
            };
            let result = rx.recv_timeout(std::time::Duration::from_secs(2));
            // Release before joining even on regression, so a blocking lock
            // produces a test failure rather than leaving the test hung.
            drop(guard);
            coordinating.join().unwrap();
            assert!(matches!(
                result,
                Ok(Err(RuntimeError::RestoreAdmissionBusy { .. }))
            ));
            assert_eq!(
                snapshot(),
                before,
                "busy coordination changed lifecycle ownership or receipts"
            );
        }
        assert_eq!(*backend.stop_count.lock().unwrap(), 1);
        assert_eq!(*backend.restore_count.lock().unwrap(), 1);
    }

    #[test]
    fn restore_guard_coordination_is_authorized_and_none_cannot_admit_new_intent() {
        let (runtime, backend) = runtime_and_backend();
        let scope = scope("workspace-a", "server-a");
        let worker = runtime
            .create_worker_scoped(&scope, scoped_task_request("coordinate", "workspace-a"))
            .unwrap();
        runtime.stop_worker(&worker.worker_ref, None).unwrap();
        let observed = runtime.worker_detail(&worker.worker_ref).unwrap();
        let mut request = runtime.test_restore_request(&worker.worker_ref);
        request.preparation = None;
        let coordination = runtime_api::WorkerRestoreCoordinationRequest {
            expected_observation_token: request.expected_observation_token.clone(),
            request_id: request.request_id.clone(),
            preparation: None,
        };
        assert_eq!(
            runtime
                .coordinate_worker_restore_operation(
                    &worker.worker_ref,
                    coordination.clone(),
                    Some(&scope)
                )
                .unwrap(),
            (None, None)
        );
        assert_eq!(runtime.worker_detail(&worker.worker_ref).unwrap(), observed);
        assert!(
            runtime
                .lock()
                .unwrap()
                .worker(&worker.worker_ref)
                .unwrap()
                .restore_guard
                .owners
                .is_empty()
        );
        assert!(matches!(
            runtime.restore_worker_operation_scoped(&scope, &worker.worker_ref, request.clone()),
            Err(RuntimeError::InvalidRequest(_))
        ));
        let wrong = RuntimeWorkspaceScope::new("workspace-a", "different-server");
        assert!(
            runtime
                .coordinate_worker_restore_operation(
                    &worker.worker_ref,
                    coordination.clone(),
                    Some(&wrong)
                )
                .is_err()
        );
        let mut admitted = coordination.clone();
        admitted.preparation = Some(runtime_api::WorkerRestorePreparation::default());
        assert!(
            runtime
                .coordinate_worker_restore_operation(&worker.worker_ref, admitted, Some(&scope))
                .unwrap()
                .1
                .is_some()
        );
        let admitted_observation = runtime.worker_detail(&worker.worker_ref).unwrap();
        for preparation in [None, Some(runtime_api::WorkerRestorePreparation::default())] {
            for (request_id, token, expected_code) in [
                (
                    "unseen-owner",
                    coordination.expected_observation_token.clone(),
                    "restore_observation_stale",
                ),
                (
                    "unseen-owner",
                    admitted_observation
                        .restore_observation_token
                        .clone()
                        .unwrap(),
                    "restore_observation_conflict",
                ),
                (
                    coordination.request_id.as_str(),
                    "different-owner-input".into(),
                    "restore_observation_conflict",
                ),
            ] {
                let error = runtime
                    .coordinate_worker_restore_operation(
                        &worker.worker_ref,
                        runtime_api::WorkerRestoreCoordinationRequest {
                            expected_observation_token: token,
                            request_id: request_id.into(),
                            preparation: preparation.clone(),
                        },
                        Some(&scope),
                    )
                    .unwrap_err();
                assert_eq!(
                    runtime_worker_create_failure_fields(&error).0,
                    expected_code
                );
                assert_eq!(
                    runtime.worker_detail(&worker.worker_ref).unwrap(),
                    admitted_observation
                );
            }
        }
        let operation_id = runtime
            .lock()
            .unwrap()
            .worker(&worker.worker_ref)
            .unwrap()
            .pending_restore()
            .unwrap()
            .operation_id;
        assert!(
            runtime
                .coordinate_worker_restore_operation(
                    &worker.worker_ref,
                    coordination.clone(),
                    Some(&scope)
                )
                .unwrap()
                .1
                .is_some()
        );
        assert_eq!(*backend.restore_count.lock().unwrap(), 0);
        request.preparation = Some(runtime_api::WorkerRestorePreparation::default());
        let receipt = runtime
            .restore_worker_operation_scoped(&scope, &worker.worker_ref, request)
            .unwrap();
        assert_eq!(receipt.state, WorkerRestoreState::Accepted);
        assert_eq!(
            backend.restore_operation_ids.lock().unwrap().as_slice(),
            &[operation_id]
        );
        runtime.stop_worker(&worker.worker_ref, None).unwrap();
        assert!(
            runtime
                .coordinate_worker_restore_operation(
                    &worker.worker_ref,
                    coordination.clone(),
                    Some(&wrong)
                )
                .is_err()
        );
        assert_eq!(
            runtime
                .coordinate_worker_restore_operation(&worker.worker_ref, coordination, Some(&scope))
                .unwrap()
                .0,
            Some(receipt)
        );
        assert_eq!(*backend.restore_count.lock().unwrap(), 1);
        assert_eq!(
            runtime.worker_detail(&worker.worker_ref).unwrap().status,
            WorkerStatus::Stopped
        );
    }

    #[test]
    fn retained_restore_resource_snapshot_does_not_require_workspace_completion() {
        for completed in [false, true] {
            let (runtime, backend) = runtime_and_backend();
            let scope = scope("workspace-a", "server-a");
            let worker = runtime
                .create_worker_scoped(
                    &scope,
                    scoped_task_request("resource coordination", "workspace-a"),
                )
                .unwrap();
            runtime.stop_worker(&worker.worker_ref, None).unwrap();
            let mut request = runtime.test_restore_request(&worker.worker_ref);
            let mut preparation = runtime_api::WorkerRestorePreparation::default();
            preparation.repository_access_workdirs.push(
                runtime_api::RepositoryAccessWorkdirReference {
                    runtime_id: "offline-peer".into(),
                    working_directory_id: "peer-workdir".into(),
                },
            );
            if completed {
                preparation.repository_access.push(
                    runtime_api::WorkingDirectoryRepositoryAccessRequest {
                        working_directory_id: "peer-workdir".into(),
                        materialization: runtime_api::RepositoryMaterializationContext {
                            workspace_id: "workspace-a".into(),
                            runtime_id: "offline-peer".into(),
                            operation_id: format!("worker-restore:{}", request.request_id),
                            config_projection_digest: "snapshot".into(),
                            ssh: None,
                        },
                    },
                );
            }
            for include_resources in [false, completed] {
                let mut admitted = preparation.clone();
                if !include_resources {
                    admitted.repository_access.clear();
                }
                runtime
                    .coordinate_worker_restore_operation(
                        &worker.worker_ref,
                        runtime_api::WorkerRestoreCoordinationRequest {
                            expected_observation_token: request.expected_observation_token.clone(),
                            request_id: request.request_id.clone(),
                            preparation: Some(admitted),
                        },
                        Some(&scope),
                    )
                    .unwrap();
            }
            request.preparation = None;
            let restored = runtime
                .restore_worker_operation_scoped(&scope, &worker.worker_ref, request.clone())
                .unwrap();
            assert_eq!(restored.state, WorkerRestoreState::Accepted);
            let replay = runtime
                .restore_worker_operation_scoped(&scope, &worker.worker_ref, request)
                .unwrap();
            assert_eq!(replay, restored);
            assert_eq!(*backend.restore_count.lock().unwrap(), 1);
            assert!(backend.repository_accesses.lock().unwrap().is_empty());
        }
    }

    #[test]
    fn restore_guard_stale_preparation_has_no_effects() {
        let (runtime, backend) = runtime_and_backend();
        let worker = runtime
            .create_worker(task_request("stale preparation"))
            .unwrap();
        let mut stale = runtime.test_restore_request(&worker.worker_ref);
        stale.preparation = Some(serde_json::from_value(serde_json::json!({
            "workspace_api": { "workspace_id": "must-not-bind", "base_url": "https://invalid.example" },
            "workdir_attachments": [],
            "repository_access": []
        })).unwrap());
        runtime.stop_worker(&worker.worker_ref, None).unwrap();
        let before = runtime.worker_detail(&worker.worker_ref).unwrap();
        assert!(matches!(
            runtime.restore_worker_operation(&worker.worker_ref, stale),
            Err(RuntimeError::RestoreObservationStale { .. })
        ));
        assert_eq!(runtime.worker_detail(&worker.worker_ref).unwrap(), before);
        let state = runtime.lock().unwrap();
        let record = state.worker(&worker.worker_ref).unwrap();
        assert!(record.request.as_ref().unwrap().workspace_api.is_none());
        assert!(record.restore_guard.owners.is_empty());
        assert_eq!(*backend.restore_count.lock().unwrap(), 0);
        assert!(backend.repository_accesses.lock().unwrap().is_empty());
    }

    #[test]
    fn restore_guard_lifecycle_aba_and_historical_replay_after_stop() {
        let (runtime, backend) = runtime_and_backend();
        let worker = runtime.create_worker(task_request("restore ABA")).unwrap();
        runtime.stop_worker(&worker.worker_ref, None).unwrap();
        let request = runtime.test_restore_request(&worker.worker_ref);
        let mut other_intent = request.clone();
        other_intent.request_id = "other-intent".into();
        let accepted = runtime
            .restore_worker_operation(&worker.worker_ref, request.clone())
            .unwrap();
        assert_eq!(accepted.state, WorkerRestoreState::Accepted);
        runtime.stop_worker(&worker.worker_ref, None).unwrap();
        assert!(matches!(
            runtime.restore_worker_operation(&worker.worker_ref, other_intent),
            Err(RuntimeError::RestoreObservationStale { .. })
        ));
        let stopped = runtime.worker_detail(&worker.worker_ref).unwrap();
        assert_ne!(
            stopped.restore_observation_token.as_deref(),
            Some(request.expected_observation_token.as_str())
        );
        assert_eq!(
            runtime
                .restore_worker_operation(&worker.worker_ref, request.clone())
                .unwrap(),
            accepted
        );
        assert_eq!(runtime.worker_detail(&worker.worker_ref).unwrap(), stopped);
        assert_eq!(*backend.restore_count.lock().unwrap(), 1);
        let mut altered = request;
        altered.expected_observation_token = stopped.restore_observation_token.unwrap();
        assert!(matches!(
            runtime.restore_worker_operation(&worker.worker_ref, altered),
            Err(RuntimeError::RestoreObservationConflict { .. })
        ));
    }

    #[test]
    fn restore_guard_protocol_state_aba_rotates_observation_token() {
        let (runtime, backend) = runtime_and_backend();
        let worker = runtime.create_worker(task_request("state ABA")).unwrap();
        let request = runtime.test_restore_request(&worker.worker_ref);
        {
            let mut state = runtime.lock().unwrap();
            for (index, status) in [
                protocol::WorkerStatus::Running,
                protocol::WorkerStatus::Idle,
            ]
            .into_iter()
            .enumerate()
            {
                assert!(state.project_protocol_event_to_worker_state(
                    &worker.worker_ref,
                    &protocol::Event::WorkerState {
                        snapshot: protocol::WorkerStateSnapshot {
                            state_sequence: index as u64 + 1,
                            ..status.into()
                        }
                    }
                ));
                state.persist_worker(&worker.worker_id).unwrap();
            }
        }
        backend.set_worker_snapshot(
            &worker.worker_ref,
            protocol::Event::WorkerState {
                snapshot: protocol::WorkerStateSnapshot {
                    state_sequence: 2,
                    ..protocol::WorkerStatus::Idle.into()
                },
            },
        );
        assert_eq!(
            runtime
                .worker_detail(&worker.worker_ref)
                .unwrap()
                .worker_state
                .unwrap()
                .state,
            protocol::WorkerState::Idle
        );
        assert!(matches!(
            runtime.restore_worker_operation(&worker.worker_ref, request),
            Err(RuntimeError::RestoreObservationStale { .. })
        ));
        assert_eq!(*backend.restore_count.lock().unwrap(), 0);
    }

    #[test]
    fn restore_guard_distinct_contenders_are_fenced_before_preparation() {
        let (runtime, backend) = runtime_and_backend();
        let worker = runtime
            .create_worker(task_request("distinct contenders"))
            .unwrap();
        runtime.stop_worker(&worker.worker_ref, None).unwrap();
        let request = runtime.test_restore_request(&worker.worker_ref);
        let mut contender = request.clone();
        contender.request_id = "losing-request".into();
        contender.preparation = Some(serde_json::from_value(serde_json::json!({
            "workspace_api": { "workspace_id": "must-not-bind", "base_url": "https://invalid.example" },
            "repository_access": []
        })).unwrap());
        let gate = Arc::new(RestoreGate::default());
        backend.restore_gate.lock().unwrap().replace(gate.clone());
        let first_runtime = runtime.clone();
        let first_ref = worker.worker_ref.clone();
        let first =
            std::thread::spawn(move || first_runtime.restore_worker_operation(&first_ref, request));
        assert!(gate.wait_for_entered(1, std::time::Duration::from_secs(2)));
        let second_runtime = runtime.clone();
        let second_ref = worker.worker_ref.clone();
        let second = std::thread::spawn(move || {
            second_runtime.restore_worker_operation(&second_ref, contender)
        });
        gate.release();
        assert_eq!(
            first.join().unwrap().unwrap().state,
            WorkerRestoreState::Accepted
        );
        assert!(matches!(
            second.join().unwrap(),
            Err(RuntimeError::RestoreObservationStale { .. })
        ));
        assert_eq!(*backend.restore_count.lock().unwrap(), 1);
        assert!(
            runtime
                .lock()
                .unwrap()
                .worker(&worker.worker_ref)
                .unwrap()
                .request
                .as_ref()
                .unwrap()
                .workspace_api
                .is_none()
        );
    }

    #[test]
    fn restore_guard_applies_preparation_once_and_replays_changed_candidate() {
        let (runtime, backend) = runtime_and_backend();
        let scope = scope("workspace-a", "server-a");
        let worker = runtime
            .create_worker_scoped(
                &scope,
                scoped_task_request("prepared restore", "workspace-a"),
            )
            .unwrap();
        runtime.stop_worker(&worker.worker_ref, None).unwrap();
        let mut request = runtime.test_restore_request(&worker.worker_ref);
        request.preparation = Some(serde_json::from_value(serde_json::json!({
            "workspace_api": { "workspace_id": "workspace-a", "base_url": "https://workspace.example/workspace-a" },
            "workdir_attachments": [],
            "repository_access": []
        })).unwrap());
        let receipt = runtime
            .restore_worker_operation_scoped(&scope, &worker.worker_ref, request.clone())
            .unwrap();
        assert_eq!(receipt.state, WorkerRestoreState::Accepted);
        runtime.stop_worker(&worker.worker_ref, None).unwrap();
        let logical = vec![LogicalWorkdirAttachment {
            alias: workdir::WorkdirAttachmentAlias::new("changed-after-stop").unwrap(),
            working_directory_id: "workdir-later".into(),
            capabilities: workdir::WorkdirSessionCapabilities::READ_ONLY,
        }];
        runtime
            .replace_worker_workdir_attachments(&worker.worker_ref, logical.clone())
            .unwrap();
        assert_eq!(
            runtime
                .restore_worker_operation_scoped(&scope, &worker.worker_ref, request.clone())
                .unwrap(),
            receipt
        );
        assert_eq!(
            runtime
                .lock()
                .unwrap()
                .worker(&worker.worker_ref)
                .unwrap()
                .logical_workdir_attachments,
            logical
        );
        assert_eq!(*backend.restore_count.lock().unwrap(), 1);
        request.preparation = Some(serde_json::from_value(serde_json::json!({
            "workspace_api": { "workspace_id": "must-not-bind", "base_url": "https://fresh.invalid.example" },
            "workdir_attachments": [],
            "repository_access": []
        })).unwrap());
        assert_eq!(
            runtime
                .restore_worker_operation_scoped(&scope, &worker.worker_ref, request.clone())
                .unwrap(),
            receipt
        );
        let state = runtime.lock().unwrap();
        let record = state.worker(&worker.worker_ref).unwrap();
        assert_eq!(record.logical_workdir_attachments, logical);
        let owner = &record.restore_guard.owners[&request.request_id];
        assert_eq!(
            owner
                .request
                .preparation
                .as_ref()
                .unwrap()
                .workspace_api
                .as_ref()
                .unwrap()
                .base_url,
            "https://workspace.example/workspace-a"
        );
        assert_eq!(*backend.restore_count.lock().unwrap(), 1);
    }

    #[cfg(feature = "fs-store")]
    #[test]
    fn restore_guard_admission_retry_uses_first_persisted_preparation() {
        let dir = tempfile::tempdir().unwrap();
        let options = FsRuntimeStoreOptions::new(dir.path().join("runtime"))
            .with_runtime_id("guard-first-preparation");
        let backend = Arc::new(TestExecutionBackend::default());
        let runtime =
            Runtime::with_fs_store_and_execution_backend(options.clone(), backend.clone()).unwrap();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let scope = scope("workspace-a", "server-a");
        let mut create = scoped_task_request("first preparation", "workspace-a");
        create.workspace_api.as_mut().unwrap().base_url = "https://first.example".into();
        let worker = runtime.create_worker_scoped(&scope, create).unwrap();
        runtime.stop_worker(&worker.worker_ref, None).unwrap();
        let mut request = runtime.test_restore_request(&worker.worker_ref);
        request.preparation = Some(serde_json::from_value(serde_json::json!({
            "workspace_api": { "workspace_id": "workspace-a", "base_url": "https://first.example" },
            "repository_access": []
        })).unwrap());
        runtime_store(&runtime)
            .fail_next_worker_write(crate::fs_store::AtomicWriteFault::AfterRename);
        runtime_store(&runtime).fail_next_worker_reconcile_sync();
        assert_eq!(
            runtime
                .restore_worker_operation(&worker.worker_ref, request.clone())
                .unwrap()
                .state,
            WorkerRestoreState::ReconciliationRequired
        );
        assert_eq!(*backend.restore_count.lock().unwrap(), 0);
        drop(runtime);
        // No backend on restart: admission survives, preparation has not run.
        let resumed = Runtime::with_fs_store(options).unwrap();
        resumed.lock().unwrap().execution_backend =
            Some(crate::execution::WorkerExecutionBackendRef::new(backend.clone()).unwrap());
        request.preparation = Some(serde_json::from_value(serde_json::json!({
            "workspace_api": { "workspace_id": "must-not-bind", "base_url": "https://fresh.invalid.example" },
            "repository_access": []
        })).unwrap());
        assert!(
            resumed.worker_detail(&worker.worker_ref).is_ok(),
            "{:?}",
            resumed.lock().unwrap().diagnostics
        );
        let receipt = resumed
            .restore_worker_operation(&worker.worker_ref, request.clone())
            .unwrap();
        assert_eq!(receipt.state, WorkerRestoreState::Accepted);
        assert_eq!(*backend.restore_count.lock().unwrap(), 1);
        let state = resumed.lock().unwrap();
        let record = state.worker(&worker.worker_ref).unwrap();
        assert_eq!(
            record
                .request
                .as_ref()
                .unwrap()
                .workspace_api
                .as_ref()
                .unwrap()
                .base_url,
            "https://first.example"
        );
        let owner = &record.restore_guard.owners[&request.request_id];
        assert_eq!(
            owner
                .request
                .preparation
                .as_ref()
                .unwrap()
                .workspace_api
                .as_ref()
                .unwrap()
                .base_url,
            "https://first.example"
        );
        assert_eq!(owner.receipt.as_ref(), Some(&receipt));
    }

    #[cfg(feature = "fs-store")]
    #[test]
    fn restore_guard_interrupted_preparation_reclaims_original_pending_operation() {
        let dir = tempfile::tempdir().unwrap();
        let options = FsRuntimeStoreOptions::new(dir.path().join("runtime"))
            .with_runtime_id("guard-partial-preparation");
        let backend = Arc::new(TestExecutionBackend::default());
        let runtime =
            Runtime::with_fs_store_and_execution_backend(options.clone(), backend.clone()).unwrap();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let scope = scope("workspace-a", "server-a");
        let mut create = scoped_task_request("interrupted preparation", "workspace-a");
        create.workspace_api = None;
        let worker = runtime.create_worker_scoped(&scope, create).unwrap();
        runtime.stop_worker(&worker.worker_ref, None).unwrap();
        let mut request = runtime.test_restore_request(&worker.worker_ref);
        request.preparation = Some(serde_json::from_value(serde_json::json!({
            "workspace_api": { "workspace_id": "workspace-a", "base_url": "https://partially-applied.example" },
            "workdir_attachments": [], "repository_access": []
        })).unwrap());
        let (_, preparation) = runtime
            .coordinate_worker_restore_operation(
                &worker.worker_ref,
                runtime_api::WorkerRestoreCoordinationRequest {
                    expected_observation_token: request.expected_observation_token.clone(),
                    request_id: request.request_id.clone(),
                    preparation: request.preparation.clone(),
                },
                Some(&scope),
            )
            .unwrap();
        assert!(preparation.is_some());
        let operation_id = runtime
            .lock()
            .unwrap()
            .worker(&worker.worker_ref)
            .unwrap()
            .pending_restore()
            .unwrap()
            .operation_id;
        runtime_store(&runtime)
            .fail_next_worker_write(crate::fs_store::AtomicWriteFault::AfterRename);
        runtime_store(&runtime).fail_next_worker_reconcile_sync();
        request.preparation = None;
        assert_eq!(
            runtime
                .restore_worker_operation(&worker.worker_ref, request.clone())
                .unwrap()
                .state,
            WorkerRestoreState::ReconciliationRequired
        );
        assert_eq!(*backend.restore_count.lock().unwrap(), 0);
        assert_eq!(
            runtime
                .lock()
                .unwrap()
                .worker(&worker.worker_ref)
                .unwrap()
                .pending_restore()
                .unwrap()
                .operation_id,
            operation_id
        );
        drop(runtime);
        let resumed = Runtime::with_fs_store(options).unwrap();
        resumed.lock().unwrap().execution_backend =
            Some(crate::execution::WorkerExecutionBackendRef::new(backend.clone()).unwrap());
        let receipt = resumed
            .restore_worker_operation(&worker.worker_ref, request)
            .unwrap();
        assert_eq!(receipt.state, WorkerRestoreState::RolledBack);
        assert_eq!(*backend.restore_count.lock().unwrap(), 0);
        assert_eq!(
            backend.reclaim_operation_ids.lock().unwrap().as_slice(),
            &[operation_id]
        );
        assert!(
            resumed
                .lock()
                .unwrap()
                .worker(&worker.worker_ref)
                .unwrap()
                .pending_restore()
                .is_none()
        );
    }

    #[cfg(feature = "fs-store")]
    #[test]
    fn restore_guard_unowned_pending_operation_recovers_exact_lifecycle_owner_after_restart() {
        let dir = tempfile::tempdir().unwrap();
        let options = FsRuntimeStoreOptions::new(dir.path().join("runtime"))
            .with_runtime_id("guard-unowned-pending");
        let backend = Arc::new(TestExecutionBackend::default());
        let runtime =
            Runtime::with_fs_store_and_execution_backend(options.clone(), backend.clone()).unwrap();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let worker = runtime
            .create_worker(task_request("recover existing pending operation"))
            .unwrap();
        runtime.stop_worker(&worker.worker_ref, None).unwrap();
        *backend.restore_result.lock().unwrap() =
            Some(WorkerExecutionSpawnResult::ReconciliationRequired {
                result: WorkerExecutionResult::errored(
                    WorkerExecutionOperation::Restore,
                    "unknown acknowledgement",
                ),
                worker_state: None,
                workdir_attachments: Vec::new(),
            });
        // Existing startup/old-contract pending operation: no public receipt owner.
        assert_eq!(
            runtime
                .restore_worker_under_lock(&worker.worker_ref, WorkerRestoreMode::Explicit)
                .unwrap()
                .state,
            WorkerRestoreState::ReconciliationRequired
        );
        let operation_id = runtime
            .lock()
            .unwrap()
            .worker(&worker.worker_ref)
            .unwrap()
            .pending_restore()
            .unwrap()
            .operation_id;
        drop(runtime);
        let path = dir
            .path()
            .join("runtime/workers")
            .join(worker.worker_id.to_string())
            .join("worker.json");
        let mut aggregate: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        aggregate.as_object_mut().unwrap().remove("restore_guard");
        std::fs::write(&path, serde_json::to_vec_pretty(&aggregate).unwrap()).unwrap();
        let resumed = Runtime::with_fs_store(options).unwrap();
        resumed.lock().unwrap().execution_backend =
            Some(crate::execution::WorkerExecutionBackendRef::new(backend.clone()).unwrap());
        let request = runtime_api::WorkerRestoreCoordinationRequest {
            expected_observation_token: resumed
                .worker_detail(&worker.worker_ref)
                .unwrap()
                .restore_observation_token
                .unwrap(),
            request_id: "explicit-pending-recovery".into(),
            preparation: None,
        };
        assert_eq!(
            resumed
                .coordinate_worker_restore_operation(&worker.worker_ref, request.clone(), None)
                .unwrap()
                .0
                .unwrap()
                .state,
            WorkerRestoreState::ReconciliationRequired
        );
        let count = *backend.restore_count.lock().unwrap();
        let mut competitor = request.clone();
        competitor.request_id = "different-intent".into();
        assert!(matches!(
            resumed.coordinate_worker_restore_operation(&worker.worker_ref, competitor, None),
            Err(RuntimeError::RestoreObservationStale { .. })
        ));
        assert_eq!(*backend.restore_count.lock().unwrap(), count);
        *backend.restore_result.lock().unwrap() = None;
        assert_eq!(
            resumed
                .coordinate_worker_restore_operation(&worker.worker_ref, request.clone(), None)
                .unwrap()
                .0
                .unwrap()
                .state,
            WorkerRestoreState::Accepted
        );
        assert!(
            backend
                .restore_operation_ids
                .lock()
                .unwrap()
                .iter()
                .all(|id| *id == operation_id)
        );
        assert!(
            resumed
                .lock()
                .unwrap()
                .worker(&worker.worker_ref)
                .unwrap()
                .pending_restore()
                .is_none()
        );
        resumed.stop_worker(&worker.worker_ref, None).unwrap();
        let count = *backend.restore_count.lock().unwrap();
        assert_eq!(
            resumed
                .coordinate_worker_restore_operation(&worker.worker_ref, request, None)
                .unwrap()
                .0
                .unwrap()
                .state,
            WorkerRestoreState::Accepted
        );
        assert_eq!(*backend.restore_count.lock().unwrap(), count);
        assert_eq!(
            resumed.worker_detail(&worker.worker_ref).unwrap().status,
            WorkerStatus::Stopped
        );
    }

    #[cfg(feature = "fs-store")]
    #[test]
    fn restore_guard_unknown_preparation_write_reclaims_same_pending_operation() {
        let dir = tempfile::tempdir().unwrap();
        let options = FsRuntimeStoreOptions::new(dir.path().join("runtime"))
            .with_runtime_id("guard-unknown-preparation");
        let backend = Arc::new(TestExecutionBackend::default());
        let runtime =
            Runtime::with_fs_store_and_execution_backend(options.clone(), backend.clone()).unwrap();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let worker = runtime
            .create_worker(task_request("unknown preparation commit"))
            .unwrap();
        runtime.stop_worker(&worker.worker_ref, None).unwrap();
        let mut request = runtime.test_restore_request(&worker.worker_ref);
        request.preparation = Some(
            serde_json::from_value(serde_json::json!({
                "workdir_attachments": [], "repository_access": []
            }))
            .unwrap(),
        );
        runtime_store(&runtime)
            .fail_next_worker_write(crate::fs_store::AtomicWriteFault::AfterRename);
        runtime_store(&runtime).fail_next_worker_reconcile_sync();
        assert_eq!(
            runtime
                .restore_worker_operation(&worker.worker_ref, request.clone())
                .unwrap()
                .state,
            WorkerRestoreState::ReconciliationRequired
        );
        // Resolve admission authority before injecting a different write fault.
        // Otherwise the next failed sync would only exercise admission reread.
        {
            let lease = runtime.worker_operation_lock(worker.worker_id).unwrap();
            let _guard = lease.lock().unwrap();
            runtime
                .lock()
                .unwrap()
                .refresh_uncertain_worker_write(&worker.worker_ref)
                .unwrap();
        }
        // This write interrupts idempotent attachment completion after admission.
        runtime_store(&runtime)
            .fail_next_worker_write(crate::fs_store::AtomicWriteFault::AfterRename);
        runtime_store(&runtime).fail_next_worker_reconcile_sync();
        assert_eq!(
            runtime
                .restore_worker_operation(&worker.worker_ref, request.clone())
                .unwrap()
                .state,
            WorkerRestoreState::ReconciliationRequired
        );
        assert_eq!(*backend.restore_count.lock().unwrap(), 0);
        drop(runtime);
        let resumed_backend = Arc::new(TestExecutionBackend::default());
        let resumed =
            Runtime::with_fs_store_and_execution_backend(options, resumed_backend.clone()).unwrap();
        request.preparation = None;
        assert_eq!(
            resumed
                .restore_worker_operation(&worker.worker_ref, request)
                .unwrap()
                .state,
            WorkerRestoreState::RolledBack
        );
        assert_eq!(*resumed_backend.restore_count.lock().unwrap(), 0);
        assert_eq!(
            resumed_backend.reclaim_operation_ids.lock().unwrap().len(),
            1
        );
        assert_eq!(
            resumed.worker_detail(&worker.worker_ref).unwrap().status,
            WorkerStatus::Stopped
        );
    }

    #[cfg(feature = "fs-store")]
    #[test]
    fn restore_guard_terminal_commit_is_atomic_and_settled_owner_never_resumes() {
        fn persist_finalization(
            runtime: &Runtime,
            worker: &WorkerRef,
            request_id: &str,
            receipt_stored: bool,
        ) {
            let store = runtime_store(runtime);
            let mut saved = store.read_worker_record(worker).unwrap();
            let execution = match &saved.execution_state {
                PersistedWorkerExecutionState::Runnable(execution) => execution.clone(),
                other => panic!("expected writer-produced Restore execution: {other:?}"),
            };
            assert!(execution.binding.is_some());
            let owner = saved.restore_guard.owners.get_mut(request_id).unwrap();
            assert!(owner.execution_started);
            assert!(owner.receipt.is_some());
            let operation_id = owner.operation_id;
            if !receipt_stored {
                owner.receipt = None;
            }
            saved.restore_guard.active_request_id = Some(request_id.into());
            saved.execution_state = PersistedWorkerExecutionState::RestoreFinalization(
                PersistedWorkerRestoreFinalization {
                    operation_id,
                    execution: Some(execution),
                    evidence: if receipt_stored {
                        RestoreFinalizationEvidence::ReceiptStored
                    } else {
                        RestoreFinalizationEvidence::LegacyAggregatePublished
                    },
                },
            );
            store.write_worker_record(&saved).unwrap();
        }
        let dir = tempfile::tempdir().unwrap();
        let options = FsRuntimeStoreOptions::new(dir.path().join("runtime"))
            .with_runtime_id("guard-terminal-commit");
        let backend = Arc::new(TestExecutionBackend::default());
        let runtime =
            Runtime::with_fs_store_and_execution_backend(options.clone(), backend).unwrap();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let worker = runtime
            .create_worker(task_request("atomic terminal receipt"))
            .unwrap();
        runtime.stop_worker(&worker.worker_ref, None).unwrap();
        let request = runtime.test_restore_request(&worker.worker_ref);
        let receipt = runtime
            .restore_worker_operation(&worker.worker_ref, request.clone())
            .unwrap();
        let aggregate: serde_json::Value = serde_json::from_slice(
            &std::fs::read(
                dir.path()
                    .join("runtime/workers")
                    .join(worker.worker_id.to_string())
                    .join("worker.json"),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(aggregate["status"], "idle");
        assert!(aggregate["restore_guard"]["active_request_id"].is_null());
        assert_eq!(
            aggregate["restore_guard"]["owners"][&request.request_id]["receipt"],
            serde_json::to_value(&receipt).unwrap()
        );
        // Model the current receipt-finalization recovery state using the real
        // Restore's owner, receipt and execution binding, not pre-20 inference.
        persist_finalization(&runtime, &worker.worker_ref, &request.request_id, true);
        drop(runtime);
        let resumed_backend = Arc::new(TestExecutionBackend::default());
        let resumed =
            Runtime::with_fs_store_and_execution_backend(options, resumed_backend.clone()).unwrap();
        assert_eq!(*resumed_backend.restore_count.lock().unwrap(), 0);
        assert_eq!(
            resumed
                .restore_worker_operation(&worker.worker_ref, request.clone())
                .unwrap(),
            receipt
        );
        {
            let state = resumed.lock().unwrap();
            let record = state.worker(&worker.worker_ref).unwrap();
            assert!(
                record.restore_guard.active_request_id.is_none(),
                "replay must finalize the matching durable terminal owner"
            );
            assert_eq!(
                record.lifecycle(),
                crate::catalog::WorkerLifecycleState::AwaitingRestore
            );
            assert!(record.worker_state().is_none());
        }
        assert_eq!(*resumed_backend.restore_count.lock().unwrap(), 0);
        // The retained aggregate-published recovery form must also preserve
        // that same Restore operation without constructing a new execution.
        persist_finalization(&resumed, &worker.worker_ref, &request.request_id, false);
        drop(resumed);
        let gap_backend = Arc::new(TestExecutionBackend::default());
        let gap_resumed = Runtime::with_fs_store_and_execution_backend(
            FsRuntimeStoreOptions::new(dir.path().join("runtime"))
                .with_runtime_id("guard-terminal-commit"),
            gap_backend.clone(),
        )
        .unwrap();
        assert_eq!(*gap_backend.restore_count.lock().unwrap(), 0);
        assert!(gap_backend.restore_operation_ids.lock().unwrap().is_empty());
        // Coordination must recognize the finalization identity without turning
        // it into a fresh uncommitted Restore or requesting new preparation.
        let coordinated = gap_resumed
            .coordinate_worker_restore_operation(
                &worker.worker_ref,
                runtime_api::WorkerRestoreCoordinationRequest {
                    request_id: request.request_id.clone(),
                    expected_observation_token: request.expected_observation_token.clone(),
                    preparation: None,
                },
                None,
            )
            .unwrap();
        assert!(
            coordinated
                .0
                .is_none_or(|receipt| receipt.state == WorkerRestoreState::Accepted)
        );
        assert!(coordinated.1.is_none());
        assert_eq!(*gap_backend.restore_count.lock().unwrap(), 0);
        assert_eq!(
            gap_resumed
                .restore_worker_operation(&worker.worker_ref, request)
                .unwrap()
                .state,
            WorkerRestoreState::Accepted
        );
    }

    fn restore_domain_failure_fixture() -> WorkerExecutionResult {
        use protocol::session_failure::{
            SessionPrincipal, SessionRegistrationCause, session_registration_attachment,
        };
        use protocol::startup_failure::{
            StartupCleanup, StartupCleanupFailure, StartupIoKind, StartupResourceFacts,
            StartupResources,
        };
        let mut failure = WorkerExecutionResult::rejected(
            WorkerExecutionOperation::Restore,
            "presentation is not the cause",
        )
        .with_startup_failure(
            session_registration_attachment(SessionRegistrationCause::denied(
                SessionPrincipal::Subject,
            ))
            .unwrap(),
        );
        failure.secondary_failures = vec![
            StartupSecondaryFailure::Cleanup {
                failure: StartupCleanupFailure::Feature,
            },
            StartupSecondaryFailure::Persistence {
                phase: StartupFailurePhase::MetadataSave,
                outcome: StartupPersistenceOutcome::OutcomeUnknown,
            },
        ];
        failure.startup_resources = Some(StartupResourceFacts {
            resources: StartupResources::WorkerStartup,
            cleanup: StartupCleanup::Failed(StartupCleanupFailure::Feature),
            durable_effects_possible: true,
        });
        failure.startup_failure_persistence = Some(StartupPersistenceOutcome::OutcomeUnknown);
        failure.startup_io_kind = Some(StartupIoKind::PermissionDenied);
        failure
    }

    fn assert_restore_startup_failure(
        receipt: &RuntimeWorkerRestoreResult,
        failure: &WorkerExecutionResult,
    ) {
        use protocol::session_failure::{SessionPrincipal, SessionRegistrationCause};
        let startup = receipt.startup.as_ref().expect("retain startup primary");
        assert_eq!(Some(&startup.primary), failure.startup_failure.as_ref());
        assert_eq!(startup.secondary, failure.secondary_failures);
        assert_eq!(startup.resources, failure.startup_resources);
        assert_eq!(startup.persistence, failure.startup_failure_persistence);
        assert_eq!(startup.io_kind, failure.startup_io_kind);
        match startup.primary.decode::<SessionRegistrationCause>() {
            error_contract::DecodeFailure::Known(received) => assert_eq!(
                received.facts().cause(),
                &SessionRegistrationCause::denied(SessionPrincipal::Subject),
            ),
            _ => panic!("Restore lost the primary Session domain cause"),
        }
    }

    #[test]
    fn restore_result_cause_is_explicit_and_legacy_receipts_remain_readable() {
        let mut result = RuntimeWorkerRestoreResult::failed(
            WorkerRestoreState::Rejected,
            RuntimeControlCause::RestoreObservationStale,
            "cosmetic-code",
            "presentation may change independently",
        );
        result.reason_code = Some("another-code".into());
        result.message = Some("another explanation".into());
        assert_eq!(
            result.control,
            Some(RuntimeControlCause::RestoreObservationStale)
        );
        let mut legacy = serde_json::to_value(&result).unwrap();
        legacy.as_object_mut().unwrap().remove("control");
        assert!(legacy.get("startup").is_none());
        let decoded: RuntimeWorkerRestoreResult = serde_json::from_value(legacy).unwrap();
        assert_eq!(decoded.state, result.state);
        assert_eq!(decoded.control, None);
        assert_eq!(decoded.startup, None);
        let encoded = serde_json::to_value(decoded).unwrap();
        assert!(encoded.get("control").is_none());
        assert!(encoded.get("startup").is_none());
    }

    #[test]
    fn restore_guard_terminal_rejection_replays_without_repreparation() {
        let (runtime, backend) = runtime_and_backend();
        let worker = runtime
            .create_worker(task_request("rejected owner"))
            .unwrap();
        runtime.stop_worker(&worker.worker_ref, None).unwrap();
        let request = runtime.test_restore_request(&worker.worker_ref);
        let failure = restore_domain_failure_fixture();
        backend
            .restore_result
            .lock()
            .unwrap()
            .replace(WorkerExecutionSpawnResult::Rejected(failure.clone()));
        let receipt = runtime
            .restore_worker_operation(&worker.worker_ref, request.clone())
            .unwrap();
        assert_eq!(receipt.state, WorkerRestoreState::Rejected);
        assert_eq!(
            receipt.control,
            Some(RuntimeControlCause::ExecutionRejected)
        );
        assert_restore_startup_failure(&receipt, &failure);
        let encoded = serde_json::to_vec(&receipt).unwrap();
        assert_eq!(
            serde_json::from_slice::<RuntimeWorkerRestoreResult>(&encoded).unwrap(),
            receipt,
        );
        backend.restore_result.lock().unwrap().take();
        runtime.stop_worker(&worker.worker_ref, None).unwrap();
        assert_eq!(
            runtime
                .restore_worker_operation(&worker.worker_ref, request)
                .unwrap(),
            receipt
        );
        assert_eq!(*backend.restore_count.lock().unwrap(), 1);
        assert_eq!(
            runtime.worker_detail(&worker.worker_ref).unwrap().status,
            WorkerStatus::Stopped
        );
    }

    #[cfg(feature = "fs-store")]
    #[test]
    fn restore_guard_typed_failure_receipt_survives_restart_and_same_request_replay() {
        // Real admission, persistence, reload and public result/replay path;
        // only the execution backend is substituted at its typed fault boundary.
        for rolled_back in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let options = FsRuntimeStoreOptions::new(dir.path().join("runtime"))
                .with_runtime_id("typed-restore-receipt");
            let backend = Arc::new(TestExecutionBackend::default());
            let runtime =
                Runtime::with_fs_store_and_execution_backend(options.clone(), backend.clone())
                    .unwrap();
            runtime.store_config_bundle(test_bundle()).unwrap();
            let worker = runtime
                .create_worker(task_request("typed restore fault"))
                .unwrap();
            runtime.stop_worker(&worker.worker_ref, None).unwrap();
            let request = runtime.test_restore_request(&worker.worker_ref);
            let failure = restore_domain_failure_fixture();
            *backend.restore_result.lock().unwrap() = Some(if rolled_back {
                WorkerExecutionSpawnResult::RolledBack(failure.clone())
            } else {
                WorkerExecutionSpawnResult::Rejected(failure.clone())
            });
            let receipt = runtime
                .restore_worker_operation(&worker.worker_ref, request.clone())
                .unwrap();
            assert_eq!(
                receipt.state,
                if rolled_back {
                    WorkerRestoreState::RolledBack
                } else {
                    WorkerRestoreState::Rejected
                }
            );
            assert_eq!(
                receipt.control,
                Some(RuntimeControlCause::ExecutionRejected)
            );
            assert_restore_startup_failure(&receipt, &failure);
            let saved = runtime_store(&runtime)
                .read_worker_record(&worker.worker_ref)
                .unwrap();
            let guard = saved.restore_guard;
            let owner = &guard.owners[&request.request_id];
            assert_eq!(owner.request, request);
            assert_eq!(owner.receipt.as_ref(), Some(&receipt));
            let operation_id = owner.operation_id;
            assert_eq!(
                backend.restore_operation_ids.lock().unwrap().as_slice(),
                &[operation_id]
            );
            drop(runtime);

            // The reopened Runtime has no execution backend: this must load the
            // saved result, not reconstruct execution or fabricate a new request.
            let restarted = Runtime::with_fs_store(options).unwrap();
            let replay = restarted
                .restore_worker_operation(&worker.worker_ref, request.clone())
                .unwrap();
            assert_eq!(replay, receipt);
            assert_restore_startup_failure(&replay, &failure);
            assert_eq!(*backend.restore_count.lock().unwrap(), 1);
            assert_eq!(
                restarted.worker_detail(&worker.worker_ref).unwrap().status,
                WorkerStatus::Stopped
            );
            let mut new_intent = request;
            new_intent.request_id = "different-intent-with-old-observation".into();
            let error = restarted
                .restore_worker_operation(&worker.worker_ref, new_intent)
                .unwrap_err();
            assert_eq!(
                error.control_cause(),
                RuntimeControlCause::RestoreObservationStale
            );
        }
    }

    #[cfg(feature = "fs-store")]
    #[test]
    fn restore_guard_pending_owner_survives_restart_and_reuses_operation_id() {
        let dir = tempfile::tempdir().unwrap();
        let options =
            FsRuntimeStoreOptions::new(dir.path().join("runtime")).with_runtime_id("guard-pending");
        let backend = Arc::new(TestExecutionBackend::default());
        let runtime =
            Runtime::with_fs_store_and_execution_backend(options.clone(), backend.clone()).unwrap();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let worker = runtime
            .create_worker(task_request("durable pending owner"))
            .unwrap();
        runtime.stop_worker(&worker.worker_ref, None).unwrap();
        let request = runtime.test_restore_request(&worker.worker_ref);
        backend
            .restore_result
            .lock()
            .unwrap()
            .replace(WorkerExecutionSpawnResult::Errored(
                WorkerExecutionResult::rejected(WorkerExecutionOperation::Restore, "uncertain"),
            ));
        assert_eq!(
            runtime
                .restore_worker_operation(&worker.worker_ref, request.clone())
                .unwrap()
                .state,
            WorkerRestoreState::ReconciliationRequired
        );
        let operation_id = backend.restore_operation_ids.lock().unwrap()[0];
        drop(runtime);
        let restarted = Runtime::with_fs_store(options.clone()).unwrap();
        let mut other = request.clone();
        other.request_id = "not-persisted-owner".into();
        other.expected_observation_token = restarted
            .worker_detail(&worker.worker_ref)
            .unwrap()
            .restore_observation_token
            .unwrap();
        assert!(matches!(
            restarted.restore_worker_operation(&worker.worker_ref, other),
            Err(RuntimeError::RestoreObservationConflict { .. })
        ));
        drop(restarted);
        let resumed_backend = Arc::new(TestExecutionBackend::default());
        let resumed =
            Runtime::with_fs_store_and_execution_backend(options, resumed_backend.clone()).unwrap();
        assert_eq!(
            resumed_backend
                .reclaim_operation_ids
                .lock()
                .unwrap()
                .as_slice(),
            &[operation_id]
        );
        let receipt = resumed
            .restore_worker_operation(&worker.worker_ref, request)
            .unwrap();
        assert_eq!(receipt.state, WorkerRestoreState::RolledBack);
        assert_eq!(*resumed_backend.restore_count.lock().unwrap(), 0);
    }

    #[test]
    fn restore_guard_pending_owner_is_only_reconciliation_intent() {
        let (runtime, backend) = runtime_and_backend();
        let worker = runtime
            .create_worker(task_request("pending owner"))
            .unwrap();
        runtime.stop_worker(&worker.worker_ref, None).unwrap();
        let mut request = runtime.test_restore_request(&worker.worker_ref);
        request.preparation = Some(
            serde_json::from_value(serde_json::json!({
                "workdir_attachments": [], "repository_access": []
            }))
            .unwrap(),
        );
        backend
            .restore_result
            .lock()
            .unwrap()
            .replace(WorkerExecutionSpawnResult::Errored(
                WorkerExecutionResult::rejected(WorkerExecutionOperation::Restore, "uncertain"),
            ));
        assert_eq!(
            runtime
                .restore_worker_operation(&worker.worker_ref, request.clone())
                .unwrap()
                .state,
            WorkerRestoreState::ReconciliationRequired
        );
        // A retry may carry newly minted preparation. It must reconcile the
        // first persisted owner, not apply this invalid replacement payload.
        request.preparation = Some(serde_json::from_value(serde_json::json!({
            "workspace_api": { "workspace_id": "must-not-bind", "base_url": "https://fresh.invalid.example" },
            "repository_access": []
        })).unwrap());
        let mut fresh = runtime.test_restore_request(&worker.worker_ref);
        fresh.request_id = "new-owner".into();
        fresh.expected_observation_token = runtime
            .worker_detail(&worker.worker_ref)
            .unwrap()
            .restore_observation_token
            .unwrap();
        assert!(matches!(
            runtime.restore_worker_operation(&worker.worker_ref, fresh),
            Err(RuntimeError::RestoreObservationConflict { .. })
        ));
        backend.restore_result.lock().unwrap().take();
        assert_eq!(
            runtime
                .restore_worker_operation(&worker.worker_ref, request)
                .unwrap()
                .state,
            WorkerRestoreState::Accepted
        );
        let ids = backend.restore_operation_ids.lock().unwrap();
        assert_eq!(ids.len(), 2);
        assert_eq!(ids[0], ids[1]);
    }

    #[cfg(feature = "fs-store")]
    #[test]
    fn restore_guard_observation_token_and_terminal_receipt_survive_restart() {
        let dir = tempfile::tempdir().unwrap();
        let options =
            FsRuntimeStoreOptions::new(dir.path().join("runtime")).with_runtime_id("guard-test");
        let backend = Arc::new(TestExecutionBackend::default());
        let runtime =
            Runtime::with_fs_store_and_execution_backend(options.clone(), backend.clone()).unwrap();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let worker = runtime
            .create_worker(task_request("durable replay"))
            .unwrap();
        runtime.stop_worker(&worker.worker_ref, None).unwrap();
        let request = runtime.test_restore_request(&worker.worker_ref);
        let receipt = runtime
            .restore_worker_operation(&worker.worker_ref, request.clone())
            .unwrap();
        runtime.stop_worker(&worker.worker_ref, None).unwrap();
        let observation_token = runtime
            .worker_detail(&worker.worker_ref)
            .unwrap()
            .restore_observation_token;
        drop(runtime);
        let restarted = Runtime::with_fs_store(options).unwrap();
        assert_eq!(
            restarted
                .worker_detail(&worker.worker_ref)
                .unwrap()
                .restore_observation_token,
            observation_token
        );
        assert_eq!(
            restarted
                .restore_worker_operation(&worker.worker_ref, request.clone())
                .unwrap(),
            receipt
        );
        let mut stale = request;
        stale.request_id = "stale-after-restart".into();
        assert!(matches!(
            restarted.restore_worker_operation(&worker.worker_ref, stale),
            Err(RuntimeError::RestoreObservationStale { .. })
        ));
        assert_eq!(
            restarted.worker_detail(&worker.worker_ref).unwrap().status,
            WorkerStatus::Stopped
        );
        assert_eq!(*backend.restore_count.lock().unwrap(), 1);
    }

    #[test]
    fn operation_lock_registry_reclaims_idle_worker_entries() {
        let runtime = runtime_with_backend();
        for _ in 0..256 {
            let lease = runtime.worker_operation_lock(WorkerId::now_v7()).unwrap();
            let guard = lease.lock().unwrap();
            drop(guard);
            drop(lease);
        }
        assert!(runtime.worker_operations.lock().unwrap().is_empty());
    }

    #[test]
    fn scoped_attachment_replacement_revalidates_workspace_after_worker_lock() {
        let runtime = Arc::new(runtime_with_backend());
        runtime.store_config_bundle(test_bundle()).unwrap();
        let workspace_scope = scope("workspace-a", "server-a");
        let worker = runtime
            .create_worker_scoped(
                &workspace_scope,
                scoped_task_request("attachment scope race", "workspace-a"),
            )
            .unwrap();
        let lease = runtime.worker_operation_lock(worker.worker_id).unwrap();
        let guard = lease.lock().unwrap();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let replacing_runtime = runtime.clone();
        let worker_ref = worker.worker_ref.clone();
        let replacing = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            replacing_runtime.replace_worker_workdir_attachments_scoped(
                &workspace_scope,
                &worker_ref,
                Vec::new(),
            )
        });
        started_rx.recv().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while Arc::strong_count(&lease.operation_lock) < 3 {
            assert!(
                std::time::Instant::now() < deadline,
                "attachment replacement did not reach its Worker lock"
            );
            std::thread::yield_now();
        }
        {
            let mut state = runtime.lock().unwrap();
            state.worker_mut(&worker.worker_ref).unwrap().workspace_id = Some("workspace-b".into());
        }
        drop(guard);
        drop(lease);
        assert!(matches!(
            replacing.join().unwrap(),
            Err(RuntimeError::WorkerNotFound { .. })
        ));
        assert!(
            runtime
                .lock()
                .unwrap()
                .worker(&worker.worker_ref)
                .unwrap()
                .logical_workdir_attachments
                .is_empty()
        );
    }

    #[test]
    fn scoped_stop_revalidates_workspace_after_waiting_for_worker_lock() {
        let (runtime, backend) = runtime_and_backend();
        let runtime = Arc::new(runtime);
        runtime.store_config_bundle(test_bundle()).unwrap();
        let workspace_scope = scope("workspace-a", "server-a");
        let worker = runtime
            .create_worker_scoped(
                &workspace_scope,
                scoped_task_request("scoped stop race", "workspace-a"),
            )
            .unwrap();
        let lease = runtime
            .worker_operation_lock(worker.worker_ref.worker_id)
            .unwrap();
        let guard = lease.lock().unwrap();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let stopping_runtime = runtime.clone();
        let stopping_ref = worker.worker_ref.clone();
        let stopping_scope = workspace_scope.clone();
        let stopping = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            stopping_runtime.stop_worker_scoped(&stopping_scope, &stopping_ref, None)
        });
        started_rx.recv().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while Arc::strong_count(&lease.operation_lock) < 3 {
            assert!(
                std::time::Instant::now() < deadline,
                "scoped operation did not reach its Worker lock"
            );
            std::thread::yield_now();
        }
        {
            let mut state = runtime.lock().unwrap();
            state.worker_mut(&worker.worker_ref).unwrap().workspace_id =
                Some("workspace-b".to_string());
        }
        drop(guard);
        drop(lease);

        let error = stopping.join().unwrap().unwrap_err();
        assert!(matches!(error, RuntimeError::WorkerNotFound { .. }));
        assert_eq!(*backend.stop_count.lock().unwrap(), 0);
        assert!(runtime.worker_operations.lock().unwrap().is_empty());
    }

    #[cfg(all(feature = "fs-store", feature = "ws-server"))]
    #[test]
    fn rejected_restore_settlement_failure_detaches_discarded_publication_owner() {
        for rolled_back in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let backend = Arc::new(TestExecutionBackend::default());
            let runtime = Arc::new(
                Runtime::with_fs_store_and_execution_backend(
                    crate::fs_store::FsRuntimeStoreOptions {
                        root: dir.path().join("runtime"),
                        runtime_id: "test-runtime".into(),
                        display_name: None,
                    },
                    backend.clone(),
                )
                .unwrap(),
            );
            runtime.store_config_bundle(test_bundle()).unwrap();
            let worker = runtime
                .create_worker(task_request("discarded context settlement"))
                .unwrap();
            runtime.stop_worker(&worker.worker_ref, None).unwrap();
            let failure = restore_domain_failure_fixture();
            backend
                .restore_result
                .lock()
                .unwrap()
                .replace(if rolled_back {
                    WorkerExecutionSpawnResult::RolledBack(failure.clone())
                } else {
                    WorkerExecutionSpawnResult::Rejected(failure.clone())
                });
            let gate = Arc::new(RestoreGate::default());
            backend.restore_gate.lock().unwrap().replace(gate.clone());
            let restoring_runtime = runtime.clone();
            let worker_ref = worker.worker_ref.clone();
            let restoring = std::thread::spawn(move || {
                restoring_runtime.restore_worker_operation(
                    &worker_ref,
                    restoring_runtime.test_restore_request(&worker_ref),
                )
            });
            assert!(gate.wait_for_entered(1, std::time::Duration::from_secs(2)));
            let operation_id = runtime
                .lock()
                .unwrap()
                .worker(&worker.worker_ref)
                .unwrap()
                .pending_restore()
                .unwrap()
                .operation_id;
            runtime_store(&runtime)
                .fail_next_worker_write(crate::fs_store::AtomicWriteFault::BeforeRename);
            gate.release();
            let result = restoring.join().unwrap().unwrap();
            assert_eq!(result.state, WorkerRestoreState::ReconciliationRequired);
            assert_eq!(result.control, Some(RuntimeControlCause::PersistenceFailed));
            // The independent persistence failure must not replace the original
            // Session cause or cleanup/resource observations from execution.
            assert_restore_startup_failure(&result, &failure);
            {
                let state = runtime.lock().unwrap();
                let record = state.worker(&worker.worker_ref).unwrap();
                assert_eq!(record.pending_restore().unwrap().operation_id, operation_id);
                assert!(record.restore_candidate_context().is_none());
            }
            backend.restore_result.lock().unwrap().take();
            backend.restore_gate.lock().unwrap().take();
            backend
                .restore_event
                .lock()
                .unwrap()
                .replace(protocol::Event::TextDelta {
                    text: "new candidate".into(),
                });
            let cursor = runtime
                .worker_observation_cursor_now(&worker.worker_ref)
                .unwrap();
            assert_eq!(
                runtime
                    .restore_worker_operation(
                        &worker.worker_ref,
                        runtime.test_restore_request(&worker.worker_ref)
                    )
                    .unwrap()
                    .state,
                WorkerRestoreState::Accepted
            );
            backend
                .publish_text_delta(&worker.worker_ref, "live candidate")
                .unwrap();
            let events = runtime
                .read_worker_observation_events(&worker.worker_ref, cursor)
                .unwrap();
            assert_eq!(events.len(), 2);
            assert_eq!(
                backend.restore_operation_ids.lock().unwrap().as_slice(),
                &[operation_id, operation_id]
            );
        }
    }

    #[test]
    fn restore_activation_failure_never_records_or_replays_accepted() {
        let (runtime, backend) = runtime_and_backend();
        let worker = runtime
            .create_worker(task_request("activation failure"))
            .unwrap();
        runtime.stop_worker(&worker.worker_ref, None).unwrap();
        let stops = *backend.stop_count.lock().unwrap();
        let request = runtime.test_restore_request(&worker.worker_ref);
        *backend.activation_result.lock().unwrap() = Some(Err("partial activation".into()));
        let mut operation_id = None;
        for _ in 0..2 {
            let result = runtime
                .restore_worker_operation(&worker.worker_ref, request.clone())
                .unwrap();
            assert_eq!(result.state, WorkerRestoreState::ReconciliationRequired);
            let state = runtime.lock().unwrap();
            let record = state.worker(&worker.worker_ref).unwrap();
            let pending = record.pending_restore().unwrap();
            assert_eq!(
                *operation_id.get_or_insert(pending.operation_id),
                pending.operation_id
            );
            assert!(record.restore_candidate_context().is_some());
            let owner = &record.restore_guard.owners[&request.request_id];
            assert_eq!(owner.operation_id, pending.operation_id);
            assert!(owner.receipt.is_none());
            assert_eq!(
                record.restore_guard.active_request_id.as_ref(),
                Some(&request.request_id)
            );
            assert_eq!(*backend.stop_count.lock().unwrap(), stops);
        }
        assert_eq!(*backend.restore_count.lock().unwrap(), 1);
        *backend.activation_result.lock().unwrap() = None;
        let accepted = runtime
            .restore_worker_operation(&worker.worker_ref, request.clone())
            .unwrap();
        assert_eq!(accepted.state, WorkerRestoreState::Accepted);
        assert_eq!(accepted.control, None);
        assert_eq!(accepted.startup, None);
        let encoded = serde_json::to_value(&accepted).unwrap();
        assert!(encoded.get("control").is_none());
        assert!(encoded.get("startup").is_none());
        let activations = backend.activation_operation_ids.lock().unwrap().len();
        assert_eq!(
            runtime
                .restore_worker_operation(&worker.worker_ref, request)
                .unwrap(),
            accepted
        );
        assert_eq!(
            backend.activation_operation_ids.lock().unwrap().len(),
            activations
        );
        assert!(
            backend
                .activation_operation_ids
                .lock()
                .unwrap()
                .iter()
                .all(|id| Some(*id) == operation_id)
        );
        assert_eq!(*backend.restore_count.lock().unwrap(), 1);
    }

    #[cfg(feature = "fs-store")]
    #[test]
    fn activated_restore_commit_failure_preserves_pending_owner_without_stopping_execution() {
        for fault in [
            crate::fs_store::AtomicWriteFault::BeforeRename,
            crate::fs_store::AtomicWriteFault::AfterRename,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let backend = Arc::new(TestExecutionBackend::default());
            let runtime = Arc::new(
                Runtime::with_fs_store_and_execution_backend(
                    FsRuntimeStoreOptions::new(dir.path().join("runtime"))
                        .with_runtime_id("activation-commit"),
                    backend.clone(),
                )
                .unwrap(),
            );
            runtime.store_config_bundle(test_bundle()).unwrap();
            let worker = runtime
                .create_worker(task_request("activated commit failure"))
                .unwrap();
            runtime.stop_worker(&worker.worker_ref, None).unwrap();
            let stops = *backend.stop_count.lock().unwrap();
            let request = runtime.test_restore_request(&worker.worker_ref);
            let gate = Arc::new(RestoreGate::default());
            *backend.activation_gate.lock().unwrap() = Some(gate.clone());
            let restoring_runtime = runtime.clone();
            let restoring_ref = worker.worker_ref.clone();
            let restoring_request = request.clone();
            let restoring = std::thread::spawn(move || {
                restoring_runtime.restore_worker_operation(&restoring_ref, restoring_request)
            });
            assert!(gate.wait_for_entered(1, std::time::Duration::from_secs(2)));
            let operation_id = runtime
                .lock()
                .unwrap()
                .worker(&worker.worker_ref)
                .unwrap()
                .pending_restore()
                .unwrap()
                .operation_id;
            runtime_store(&runtime).fail_next_worker_write(fault);
            if matches!(fault, crate::fs_store::AtomicWriteFault::AfterRename) {
                runtime_store(&runtime).fail_next_worker_reconcile_sync();
            }
            gate.release();
            assert_eq!(
                restoring.join().unwrap().unwrap().state,
                WorkerRestoreState::ReconciliationRequired
            );
            {
                let state = runtime.lock().unwrap();
                let record = state.worker(&worker.worker_ref).unwrap();
                assert_eq!(record.pending_restore().unwrap().operation_id, operation_id);
                assert!(record.restore_candidate_context().is_some());
                assert!(
                    record.restore_guard.owners[&request.request_id]
                        .receipt
                        .is_none()
                );
            }
            let persisted: serde_json::Value = serde_json::from_slice(
                &std::fs::read(
                    dir.path()
                        .join("runtime/workers")
                        .join(worker.worker_id.to_string())
                        .join("worker.json"),
                )
                .unwrap(),
            )
            .unwrap();
            let saved_receipt =
                &persisted["restore_guard"]["owners"][&request.request_id]["receipt"];
            if matches!(fault, crate::fs_store::AtomicWriteFault::BeforeRename) {
                assert!(saved_receipt.is_null());
            } else {
                // Activation was confirmed before this uncertain terminal write.
                assert_eq!(saved_receipt["state"], "accepted");
            }
            assert_eq!(*backend.stop_count.lock().unwrap(), stops);
            *backend.activation_gate.lock().unwrap() = None;
            let accepted = runtime
                .restore_worker_operation(&worker.worker_ref, request.clone())
                .unwrap();
            assert_eq!(accepted.state, WorkerRestoreState::Accepted);
            assert_eq!(
                runtime
                    .restore_worker_operation(&worker.worker_ref, request)
                    .unwrap(),
                accepted
            );
            assert_eq!(*backend.restore_count.lock().unwrap(), 1);
            assert_eq!(*backend.stop_count.lock().unwrap(), stops);
        }
    }

    #[cfg(all(feature = "fs-store", feature = "ws-server"))]
    #[test]
    fn buffered_restore_state_write_failure_keeps_valid_pending_owner_and_replays_once() {
        for fault in [
            crate::fs_store::AtomicWriteFault::BeforeRename,
            crate::fs_store::AtomicWriteFault::AfterRename,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let backend = Arc::new(TestExecutionBackend::default());
            let runtime = Arc::new(
                Runtime::with_fs_store_and_execution_backend(
                    FsRuntimeStoreOptions::new(dir.path().join("runtime"))
                        .with_runtime_id("buffered-state"),
                    backend.clone(),
                )
                .unwrap(),
            );
            runtime.store_config_bundle(test_bundle()).unwrap();
            let worker = runtime
                .create_worker(task_request("buffered live state"))
                .unwrap();
            runtime.stop_worker(&worker.worker_ref, None).unwrap();
            let request = runtime.test_restore_request(&worker.worker_ref);
            let gate = Arc::new(RestoreGate::default());
            *backend.activation_gate.lock().unwrap() = Some(gate.clone());
            *backend.restore_event.lock().unwrap() = Some(protocol::Event::WorkerState {
                snapshot: protocol::WorkerStateSnapshot {
                    state_sequence: 1,
                    ..protocol::WorkerStatus::Running.into()
                },
            });
            let restoring_runtime = runtime.clone();
            let restoring_ref = worker.worker_ref.clone();
            let restoring_request = request.clone();
            let restoring = std::thread::spawn(move || {
                restoring_runtime.restore_worker_operation(&restoring_ref, restoring_request)
            });
            assert!(gate.wait_for_entered(1, std::time::Duration::from_secs(2)));
            let operation_id = runtime
                .lock()
                .unwrap()
                .worker(&worker.worker_ref)
                .unwrap()
                .pending_restore()
                .unwrap()
                .operation_id;
            // The pending execution projection is committed, but its live
            // Running observation is buffered until backend activation returns.
            runtime_store(&runtime).fail_next_worker_write(fault);
            gate.release();
            assert_eq!(
                restoring.join().unwrap().unwrap().state,
                WorkerRestoreState::ReconciliationRequired
            );
            let persisted = runtime_store(&runtime).load_runtime_state().unwrap();
            let record = &persisted.workers[&worker.worker_id];
            assert_eq!(record.status, WorkerStatus::Idle);
            let PersistedWorkerExecutionState::ReconciliationRequired(
                PersistedWorkerLifecycleOperation::Restore(pending),
            ) = &record.execution_state
            else {
                panic!("pending owner disappeared")
            };
            assert_eq!(pending.last_settled_status, record.status);
            assert_eq!(pending.operation_id, operation_id);
            assert!(
                record.restore_guard.owners[&request.request_id]
                    .receipt
                    .is_none()
            );
            let unavailable = runtime.worker_detail(&worker.worker_ref).unwrap();
            assert!(unavailable.worker_state.is_none());
            assert_eq!(
                unavailable.observation,
                crate::catalog::WorkerObservationState::Unavailable
            );
            *backend.activation_gate.lock().unwrap() = None;
            let accepted = runtime
                .restore_worker_operation(&worker.worker_ref, request.clone())
                .unwrap();
            assert_eq!(accepted.state, WorkerRestoreState::Accepted);
            assert_eq!(
                runtime
                    .restore_worker_operation(&worker.worker_ref, request)
                    .unwrap(),
                accepted
            );
            assert_eq!(*backend.restore_count.lock().unwrap(), 1);
            assert!(
                backend
                    .activation_operation_ids
                    .lock()
                    .unwrap()
                    .iter()
                    .all(|id| *id == operation_id)
            );
            assert!(matches!(
                runtime_store(&runtime)
                    .load_runtime_state()
                    .unwrap()
                    .workers[&worker.worker_id]
                    .execution_state,
                PersistedWorkerExecutionState::Runnable(_)
            ));
        }
    }

    #[test]
    fn restore_candidate_receives_prepared_bindings_without_mutating_runtime_authority() {
        let (runtime, backend) = runtime_and_backend();
        let runtime = Arc::new(runtime);
        let workspace_scope = scope("workspace-a", "server-a");
        let mut create = scoped_task_request("read-only candidate bindings", "workspace-a");
        create.workspace_api = None;
        let worker = runtime
            .create_worker_scoped(&workspace_scope, create)
            .unwrap();
        runtime.stop_worker(&worker.worker_ref, None).unwrap();
        let mut request = runtime.test_restore_request(&worker.worker_ref);
        request.preparation = Some(serde_json::from_value(serde_json::json!({
            "workspace_api": { "workspace_id": "workspace-a", "base_url": "https://prepared.example" },
            "workdir_attachments": [{ "alias": "checkout", "working_directory_id": "prepared-logical-workdir" }], "repository_access": []
        })).unwrap());
        let gate = Arc::new(RestoreGate::default());
        *backend.restore_gate.lock().unwrap() = Some(gate.clone());
        let restoring_runtime = runtime.clone();
        let restoring_ref = worker.worker_ref.clone();
        let restoring_scope = workspace_scope.clone();
        let restoring = std::thread::spawn(move || {
            restoring_runtime.restore_worker_operation_scoped(
                &restoring_scope,
                &restoring_ref,
                request,
            )
        });
        assert!(gate.wait_for_entered(1, std::time::Duration::from_secs(2)));
        {
            let state = runtime.lock().unwrap();
            let record = state.worker(&worker.worker_ref).unwrap();
            assert!(record.request.as_ref().unwrap().workspace_api.is_none());
            assert!(record.logical_workdir_attachments.is_empty());
            let owner = record.restore_guard.owners.values().next().unwrap();
            let mut saved_owner = serde_json::to_value(owner).unwrap();
            let decoded: RestoreRequestOwner = serde_json::from_value(saved_owner.clone()).unwrap();
            assert!(
                decoded
                    .validate_workdir_preparation_authority(record)
                    .is_ok()
            );
            saved_owner
                .as_object_mut()
                .unwrap()
                .remove("workdir_attachment_preparation_base");
            let legacy: RestoreRequestOwner = serde_json::from_value(saved_owner).unwrap();
            assert!(
                legacy
                    .validate_workdir_preparation_authority(record)
                    .is_err(),
                "a missing historical comparison input must not be invented from current authority"
            );
            assert!(
                !record
                    .restore_guard
                    .owners
                    .values()
                    .next()
                    .unwrap()
                    .preparation_applied
            );
        }
        assert_eq!(
            backend.restore_requests.lock().unwrap()[0]
                .request
                .workspace_api
                .as_ref()
                .unwrap()
                .base_url,
            "https://prepared.example"
        );
        assert_eq!(
            backend.restore_requests.lock().unwrap()[0].logical_workdir_attachments[0]
                .working_directory_id,
            "prepared-logical-workdir"
        );
        assert!(backend.activation_operation_ids.lock().unwrap().is_empty());
        gate.release();
        assert_eq!(
            restoring.join().unwrap().unwrap().state,
            WorkerRestoreState::Accepted
        );
        let state = runtime.lock().unwrap();
        assert_eq!(
            state
                .worker(&worker.worker_ref)
                .unwrap()
                .request
                .as_ref()
                .unwrap()
                .workspace_api
                .as_ref()
                .unwrap()
                .base_url,
            "https://prepared.example"
        );
        let record = state.worker(&worker.worker_ref).unwrap();
        assert_eq!(
            record.logical_workdir_attachments[0].working_directory_id,
            "prepared-logical-workdir"
        );
        let owner = record.restore_guard.owners.values().next().unwrap();
        assert!(owner.preparation_applied);
        let mut revoked = record.clone();
        revoked
            .apply_logical_workdir_attachments(Vec::new())
            .unwrap();
        assert!(
            owner
                .prepared_worker_record(&revoked)
                .unwrap()
                .logical_workdir_attachments
                .is_empty(),
            "a committed preparation is not a perpetual grant"
        );
    }

    #[cfg(feature = "ws-server")]
    #[test]
    fn committed_restore_retries_retained_observation_activation() {
        let (runtime, backend) = runtime_and_backend();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let worker = runtime
            .create_worker(task_request("activation retry"))
            .unwrap();
        runtime.stop_worker(&worker.worker_ref, None).unwrap();
        let cursor = runtime
            .worker_observation_cursor_now(&worker.worker_ref)
            .unwrap();
        let operation_id = WorkerLifecycleOperationId::new();
        let actual = runtime.execution_context(worker.worker_ref.clone(), operation_id);
        let fail_once = Arc::new(AtomicBool::new(true));
        let failure = fail_once.clone();
        let context = WorkerExecutionContext::candidate(
            worker.worker_ref.clone(),
            Arc::new(move |_, event| {
                if failure.swap(false, Ordering::SeqCst) {
                    return Err(RuntimeError::InvalidRequest(
                        "injected publication failure".into(),
                    ));
                }
                match actual.publish_observation(event)? {
                    crate::execution::WorkerObservationPublication::Published(event) => Ok(event),
                    crate::execution::WorkerObservationPublication::Buffered => unreachable!(),
                }
            }),
        );
        runtime
            .begin_restore_operation(
                &worker.worker_ref,
                operation_id,
                WorkerRestoreMode::Explicit,
                context,
            )
            .unwrap();
        backend
            .restore_event
            .lock()
            .unwrap()
            .replace(protocol::Event::TextDelta {
                text: "first".into(),
            });
        let first = runtime
            .restore_admitted_worker_under_lock(&worker.worker_ref, WorkerRestoreMode::Explicit)
            .unwrap();
        assert_eq!(first.state, WorkerRestoreState::ReconciliationRequired);
        assert!(
            runtime
                .lock()
                .unwrap()
                .worker(&worker.worker_ref)
                .unwrap()
                .restore_candidate_context()
                .is_some()
        );
        assert!(
            runtime
                .read_worker_observation_events(&worker.worker_ref, cursor)
                .unwrap()
                .is_empty()
        );
        assert!(matches!(
            backend.contexts.lock().unwrap()[&worker.worker_id]
                .publish_protocol_event(protocol::Event::TextDelta {
                    text: "second".into()
                })
                .unwrap(),
            crate::execution::WorkerObservationPublication::Buffered
        ));
        let retry = runtime
            .restore_worker_operation(
                &worker.worker_ref,
                runtime.test_restore_request(&worker.worker_ref),
            )
            .unwrap();
        assert_eq!(retry.state, WorkerRestoreState::Accepted);
        assert_eq!(
            *backend.restore_count.lock().unwrap(),
            1,
            "activation retry must not replace the execution"
        );
        assert!(
            runtime
                .lock()
                .unwrap()
                .worker(&worker.worker_ref)
                .unwrap()
                .restore_candidate_context()
                .is_none()
        );
        backend
            .publish_text_delta(&worker.worker_ref, "third")
            .unwrap();
        let texts = runtime
            .read_worker_observation_events(&worker.worker_ref, cursor)
            .unwrap()
            .into_iter()
            .filter_map(|event| match event.payload {
                protocol::Event::TextDelta { text } => Some(text),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(texts, ["first", "second", "third"]);
    }

    #[cfg(feature = "ws-server")]
    #[test]
    fn restore_candidate_observation_is_hidden_until_aggregate_commit() {
        let backend = Arc::new(TestExecutionBackend::default());
        let runtime = Arc::new(
            Runtime::with_execution_backend(RuntimeOptions::default(), backend.clone()).unwrap(),
        );
        runtime.store_config_bundle(test_bundle()).unwrap();
        let worker = runtime
            .create_worker(task_request("isolated restore observation"))
            .unwrap();
        runtime.stop_worker(&worker.worker_ref, None).unwrap();
        let cursor_before = runtime
            .worker_observation_cursor_now(&worker.worker_ref)
            .unwrap();
        backend
            .restore_event
            .lock()
            .unwrap()
            .replace(protocol::Event::WorkerState {
                snapshot: protocol::WorkerStateSnapshot {
                    state_sequence: 1,
                    ..protocol::WorkerStatus::Running.into()
                },
            });
        let gate = Arc::new(RestoreGate::default());
        *backend.restore_gate.lock().unwrap() = Some(gate.clone());

        let restoring_runtime = runtime.clone();
        let restoring_ref = worker.worker_ref.clone();
        let restoring = std::thread::spawn(move || {
            restoring_runtime.restore_worker_operation(
                &restoring_ref,
                restoring_runtime.test_restore_request(&restoring_ref),
            )
        });
        assert!(gate.wait_for_entered(1, std::time::Duration::from_secs(2)));

        let pending = runtime.worker_detail(&worker.worker_ref).unwrap();
        assert_eq!(pending.status, WorkerStatus::Stopped);
        assert!(pending.worker_state.is_none());
        assert_eq!(
            runtime
                .worker_observation_cursor_now(&worker.worker_ref)
                .unwrap(),
            cursor_before
        );

        gate.release();
        let result = restoring.join().unwrap().unwrap();
        assert_eq!(result.state, WorkerRestoreState::Accepted);
        backend.set_worker_snapshot(
            &worker.worker_ref,
            protocol::Event::WorkerState {
                snapshot: protocol::WorkerStateSnapshot {
                    state_sequence: 1,
                    ..protocol::WorkerStatus::Running.into()
                },
            },
        );
        let committed = runtime.worker_detail(&worker.worker_ref).unwrap();
        assert_eq!(committed.status, WorkerStatus::Running);
        assert_eq!(
            committed.lifecycle,
            crate::catalog::WorkerLifecycleState::Active
        );
        assert_eq!(
            committed
                .worker_state
                .as_ref()
                .map(protocol::WorkerStateSnapshot::catalog_status),
            Some(protocol::WorkerStatus::Running)
        );
        assert!(
            runtime
                .worker_observation_cursor_now(&worker.worker_ref)
                .unwrap()
                > cursor_before
        );
    }

    #[test]
    fn restored_worker_exposes_the_backend_initial_state_snapshot() {
        let (runtime, _) = runtime_and_backend();
        let created = runtime
            .create_worker(task_request("restore initial state"))
            .unwrap();
        runtime.stop_worker(&created.worker_ref, None).unwrap();

        let restored = runtime
            .restore_worker(
                &created.worker_ref,
                runtime.test_restore_request(&created.worker_ref),
            )
            .unwrap();

        let worker_state = restored
            .worker_state
            .expect("restored Worker must expose its initial state");
        assert_eq!(worker_state.last_command_id, 0);
        assert_eq!(worker_state.state, protocol::WorkerState::Idle);
    }

    #[test]
    fn runtime_orders_full_snapshots_by_source_state_sequence() {
        let (runtime, backend) = runtime_and_backend();
        let detail = runtime
            .create_worker(task_request("state replacement"))
            .unwrap();
        let running = protocol::WorkerStateSnapshot {
            state_sequence: 2,
            state: protocol::WorkerState::Busy(protocol::WorkerBusyState::Run(
                protocol::WorkerRunState::Running,
            )),
            last_command_id: 2,
            last_finished_submission_request_id: Some("request-old".to_string()),
            ..protocol::WorkerStateSnapshot::initial()
        };
        {
            let mut state = runtime.lock().unwrap();
            assert!(state.project_protocol_event_to_worker_state(
                &detail.worker_ref,
                &protocol::Event::WorkerState {
                    snapshot: running.clone(),
                },
            ));
        }
        backend.set_worker_snapshot(
            &detail.worker_ref,
            protocol::Event::WorkerState {
                snapshot: running.clone(),
            },
        );
        assert_eq!(
            runtime
                .worker_detail(&detail.worker_ref)
                .unwrap()
                .worker_state,
            Some(running)
        );

        let fresh = protocol::WorkerStateSnapshot {
            state_sequence: 3,
            state: protocol::WorkerState::Idle,
            last_command_id: 2,
            last_finished_submission_request_id: None,
            ..protocol::WorkerStateSnapshot::initial()
        };
        {
            let mut state = runtime.lock().unwrap();
            assert!(state.project_protocol_event_to_worker_state(
                &detail.worker_ref,
                &protocol::Event::WorkerState {
                    snapshot: fresh.clone(),
                },
            ));
        }
        backend.set_worker_snapshot(
            &detail.worker_ref,
            protocol::Event::WorkerState {
                snapshot: fresh.clone(),
            },
        );
        let after = runtime.worker_detail(&detail.worker_ref).unwrap();
        assert_eq!(after.status, WorkerStatus::Idle);
        assert_eq!(after.worker_state, Some(fresh));
    }

    #[test]
    fn input_ack_mismatch_queries_exact_receipt_without_resubmitting_or_claiming_rejection() {
        for found in [false, true] {
            let (runtime, backend) = runtime_and_backend();
            let detail = runtime
                .create_worker(task_request("receipt reconciliation"))
                .unwrap();
            backend.preserve_submission_acknowledgement_id();
            backend.set_dispatch_result(WorkerExecutionResult::accepted_submission(
                WorkerExecutionOperation::Input,
                "another-request",
                "another-submission",
                protocol::SubmissionDisposition::Started,
            ));
            let mut input = WorkerInput::user("same payload");
            input.submission_request_id = Some("exact-request".into());
            if found {
                *backend.submission_receipt_result.lock().unwrap() =
                    Some(WorkerExecutionResult::accepted_submission(
                        WorkerExecutionOperation::Input,
                        "exact-request",
                        "retained-submission",
                        protocol::SubmissionDisposition::Started,
                    ));
            }
            let response = runtime.send_input(&detail.worker_ref, input);
            if found {
                assert_eq!(
                    response.unwrap().submission.unwrap().submission_id,
                    "retained-submission"
                );
            } else {
                assert!(matches!(
                    response,
                    Err(RuntimeError::WorkerExecutionRejected {
                        outcome: crate::execution::WorkerExecutionOutcome::Errored,
                        ..
                    })
                ));
            }
            let queries = backend.submission_receipt_queries.lock().unwrap();
            assert_eq!(queries.len(), 1);
            assert_eq!(
                queries[0].submission_request_id.as_deref(),
                Some("exact-request")
            );
            assert_eq!(queries[0].content, "same payload");
            assert_eq!(backend.dispatched_inputs.lock().unwrap().len(), 1);
            assert_eq!(*backend.stop_count.lock().unwrap(), 0);
        }
    }

    #[test]
    fn receipt_from_replacement_controller_does_not_repair_original_dispatch_ack() {
        let (runtime, backend) = runtime_and_backend();
        let detail = runtime
            .create_worker(task_request("receipt execution binding"))
            .unwrap();
        let original_execution_id = uuid::Uuid::now_v7();
        let mut dispatched = WorkerExecutionResult::accepted(WorkerExecutionOperation::Input);
        dispatched.execution_id = Some(original_execution_id);
        backend.set_dispatch_result(dispatched);
        let mut receipt = WorkerExecutionResult::accepted_submission(
            WorkerExecutionOperation::Input,
            "bound-request",
            "retained-submission",
            protocol::SubmissionDisposition::Started,
        );
        receipt.execution_id = Some(uuid::Uuid::now_v7());
        *backend.submission_receipt_result.lock().unwrap() = Some(receipt);
        let mut input = WorkerInput::user("same payload");
        input.submission_request_id = Some("bound-request".into());
        let RuntimeError::WorkerExecutionRejected { result, .. } =
            runtime.send_input(&detail.worker_ref, input).unwrap_err()
        else {
            panic!("replacement Controller cannot repair original execution acknowledgement");
        };
        assert_eq!(
            result.outcome,
            crate::execution::WorkerExecutionOutcome::Errored
        );
        assert_eq!(result.execution_id, Some(original_execution_id));
        assert!(result.submission.is_none());
        assert!(result.termination.is_none());
        assert_eq!(backend.submission_receipt_queries.lock().unwrap().len(), 1);
        assert_eq!(backend.dispatched_inputs.lock().unwrap().len(), 1);
    }

    #[test]
    fn reconciled_receipt_preserves_independent_dispatch_failure_facts() {
        use protocol::startup_failure::*;
        let (runtime, backend) = runtime_and_backend();
        let detail = runtime
            .create_worker(task_request("receipt and Worker failure"))
            .unwrap();
        let mut failure = WorkerExecutionResult::errored(
            WorkerExecutionOperation::Input,
            "post-admission Worker failure",
        )
        .with_startup_failure(
            worker::startup_failure::runtime_startup_attachment(RuntimeStartupCause {
                stage: StartupStage::Feature,
                reason: RuntimeStartupReason::FeatureFailed,
            })
            .unwrap(),
        );
        failure.execution_id = Some(uuid::Uuid::now_v7());
        failure
            .secondary_failures
            .push(StartupSecondaryFailure::Cleanup {
                failure: StartupCleanupFailure::Feature,
            });
        failure.startup_resources = Some(StartupResourceFacts {
            resources: StartupResources::WorkerStartup,
            cleanup: StartupCleanup::Failed(StartupCleanupFailure::Feature),
            durable_effects_possible: true,
        });
        failure.startup_failure_persistence = Some(StartupPersistenceOutcome::NotSaved);
        backend.set_dispatch_result(failure.clone());
        let mut receipt = WorkerExecutionResult::accepted_submission(
            WorkerExecutionOperation::Input,
            "accepted-before-failure",
            "retained-submission",
            protocol::SubmissionDisposition::Started,
        );
        receipt.execution_id = failure.execution_id;
        failure.submission = receipt.submission.clone();
        *backend.submission_receipt_result.lock().unwrap() = Some(receipt);
        let mut input = WorkerInput::user("same payload");
        input.submission_request_id = Some("accepted-before-failure".into());
        let RuntimeError::WorkerExecutionRejected { result, .. } = runtime
            .send_input(&detail.worker_ref, input.clone())
            .unwrap_err()
        else {
            panic!("receipt must not erase a later Worker failure");
        };
        assert_eq!(result, failure);
        assert_eq!(
            backend
                .submission_receipt_queries
                .lock()
                .unwrap()
                .as_slice(),
            &[input]
        );
        assert_eq!(backend.dispatched_inputs.lock().unwrap().len(), 1);
        assert_eq!(*backend.stop_count.lock().unwrap(), 0);
    }

    #[test]
    fn explicit_receipt_lookup_is_read_only_and_rejects_foreign_acknowledgements() {
        let (runtime, backend) = runtime_and_backend();
        let detail = runtime
            .create_worker(task_request("read-only receipt lookup"))
            .unwrap();
        let mut input = WorkerInput::user("frozen input");
        input.submission_request_id = Some("exact-request".into());
        let before = runtime.worker_detail(&detail.worker_ref).unwrap();
        let receipts = [None, Some("exact-request"), Some("foreign-request")];
        for request_id in receipts {
            *backend.submission_receipt_result.lock().unwrap() = request_id.map(|id| {
                WorkerExecutionResult::accepted_submission(
                    WorkerExecutionOperation::Input,
                    id,
                    "retained-submission",
                    protocol::SubmissionDisposition::Started,
                )
            });
            let result = runtime
                .reconcile_input(&detail.worker_ref, input.clone())
                .unwrap();
            assert_eq!(result.is_accepted(), request_id == Some("exact-request"));
            assert_eq!(runtime.worker_detail(&detail.worker_ref).unwrap(), before);
            assert!(backend.dispatched_inputs.lock().unwrap().is_empty());
            assert_eq!(*backend.stop_count.lock().unwrap(), 0);
        }
        let queries = backend.submission_receipt_queries.lock().unwrap().len();
        input.submission_request_id = None;
        assert!(runtime.reconcile_input(&detail.worker_ref, input).is_err());
        assert_eq!(
            backend.submission_receipt_queries.lock().unwrap().len(),
            queries
        );
    }

    #[test]
    fn delayed_failed_stop_response_cannot_mutate_a_new_stop_request() {
        let (runtime, backend) = runtime_and_backend();
        let worker = runtime
            .create_worker(task_request("late failed Stop"))
            .unwrap();
        let old_request = test_stop_request(&runtime, &worker.worker_ref, "old-failed-stop");
        backend.set_stop_result(WorkerExecutionResult::errored(
            WorkerExecutionOperation::Stop,
            "first call timed out",
        ));
        runtime
            .stop_worker_request(&worker.worker_ref, old_request)
            .unwrap_err();
        let old_operation = backend.stop_operation_ids.lock().unwrap()[0];
        let fresh = test_stop_request(&runtime, &worker.worker_ref, "new-stop");
        assert_eq!(
            runtime
                .coordinate_worker_stop(&worker.worker_ref, fresh.clone())
                .unwrap(),
            crate::catalog::WorkerStopOutcome::Pending
        );
        let new_operation = runtime
            .lock()
            .unwrap()
            .worker(&worker.worker_ref)
            .unwrap()
            .pending_stop()
            .unwrap()
            .operation_id;
        assert_ne!(old_operation, new_operation);
        let token = runtime
            .worker_detail(&worker.worker_ref)
            .unwrap()
            .restore_observation_token;
        assert!(
            runtime
                .commit_stopped_worker(
                    &worker.worker_ref,
                    old_operation,
                    WorkerExecutionResult::errored(WorkerExecutionOperation::Stop, "late error"),
                )
                .is_err()
        );
        {
            let state = runtime.lock().unwrap();
            let record = state.worker(&worker.worker_ref).unwrap();
            assert_eq!(record.pending_stop().unwrap().operation_id, new_operation);
            assert_eq!(Some(record.restore_guard.observation_token.clone()), token);
            let fresh_result = &record.restore_guard.stop_results["new-stop"];
            assert!(fresh_result.failure.is_none());
            assert!(fresh_result.receipt.is_none());
            assert!(record.restore_guard.execution_termination.is_none());
        }
        assert_eq!(*backend.stop_count.lock().unwrap(), 1);
        runtime
            .stop_worker_request(&worker.worker_ref, fresh)
            .unwrap();
        assert_eq!(*backend.stop_count.lock().unwrap(), 2);
    }

    #[test]
    fn accepted_stop_without_bound_termination_finishes_failed_without_termination() {
        let (runtime, backend) = runtime_and_backend();
        let detail = runtime
            .create_worker(task_request("stop evidence"))
            .unwrap();
        backend.set_stop_result(WorkerExecutionResult::accepted(
            WorkerExecutionOperation::Stop,
        ));
        let error = runtime.stop_worker(&detail.worker_ref, None).unwrap_err();
        assert!(matches!(
            error,
            RuntimeError::WorkerExecutionRejected {
                outcome: crate::execution::WorkerExecutionOutcome::Errored,
                ..
            }
        ));
        let state = runtime.lock().unwrap();
        let worker = state.worker(&detail.worker_ref).unwrap();
        assert!(worker.pending_stop().is_none());
        assert!(worker.restore_guard.execution_termination.is_none());
        assert_ne!(worker.status(), WorkerStatus::Stopped);
    }

    #[test]
    fn create_worker_rejects_mismatched_submission_acknowledgement() {
        let (runtime, backend) = runtime_and_backend();
        backend.preserve_submission_acknowledgement_id();
        backend.set_dispatch_result(WorkerExecutionResult::accepted_submission(
            WorkerExecutionOperation::Input,
            "request-test",
            "forged-submission",
            protocol::SubmissionDisposition::Started,
        ));
        let mut request = task_request("mismatched initial input commit ack");
        request.initial_input = Some(WorkerInput::user("start the ticket"));

        let error = runtime.create_worker(request).unwrap_err();

        create_failure_tests::assert_ack_failure(&error);
        assert!(runtime.list_workers().unwrap().is_empty());
    }

    #[test]
    fn create_worker_rejects_initial_input_without_durable_submission_acknowledgement() {
        let (runtime, backend) = runtime_and_backend();
        backend.set_dispatch_result(WorkerExecutionResult::accepted(
            WorkerExecutionOperation::Input,
        ));
        let mut request = task_request("missing initial input commit ack");
        request.initial_input = Some(WorkerInput::user("start the ticket"));

        let error = runtime.create_worker(request).unwrap_err();

        create_failure_tests::assert_ack_failure(&error);
        assert!(runtime.list_workers().unwrap().is_empty());
    }

    #[test]
    fn reconciliation_required_create_retains_durable_worker_evidence() {
        let (runtime, backend) = runtime_and_backend();
        runtime.store_config_bundle(test_bundle()).unwrap();
        *backend.spawn_result.lock().unwrap() =
            Some(WorkerExecutionSpawnResult::ReconciliationRequired {
                result: WorkerExecutionResult::errored(
                    WorkerExecutionOperation::Spawn,
                    "Workdir cleanup could not be proven",
                ),
                worker_state: None,
                workdir_attachments: vec![WorkingDirectoryAttachmentStatus {
                    alias: workdir::WorkdirAttachmentAlias::new("checkout").unwrap(),
                    working_directory: serde_json::from_value(serde_json::json!({
                        "summary": {
                            "working_directory_id": "wd-uncertain",
                            "repository_id": "repo",
                            "materializer_kind": "runtime_git_clone",
                            "status": "active"
                        }
                    }))
                    .unwrap(),
                }],
            });
        let mut request = task_request("uncertain create cleanup");
        request.workdir_attachments = vec![WorkingDirectoryAttachmentClaim {
            provider: Default::default(),
            alias: workdir::WorkdirAttachmentAlias::new("checkout").unwrap(),
            working_directory_id: "wd-uncertain".to_string(),
            relative_cwd: None,
            capabilities: workdir::WorkdirSessionCapabilities::READ_ONLY,
        }];
        let worker_ref = WorkerRef::new(request.worker_id);

        let error = runtime.create_worker(request).unwrap_err();

        assert!(matches!(
            error,
            RuntimeError::WorkerExecutionRejected { .. }
        ));
        let retained = runtime.worker_detail(&worker_ref).unwrap();
        assert_eq!(retained.status, WorkerStatus::Idle);
        assert!(retained.execution_metadata_available);
        assert_eq!(
            retained.lifecycle,
            crate::catalog::WorkerLifecycleState::RecoveryRequired
        );
        assert_eq!(
            runtime
                .lock()
                .unwrap()
                .worker(&worker_ref)
                .unwrap()
                .logical_workdir_attachments[0]
                .capabilities,
            workdir::WorkdirSessionCapabilities::READ_ONLY
        );
        assert!(matches!(
            runtime.delete_worker(&worker_ref),
            Err(RuntimeError::InvalidRequest(_))
        ));
    }

    #[test]
    fn create_worker_without_execution_backend_is_rejected_and_not_persisted() {
        let runtime = Runtime::new_memory();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let error = runtime
            .create_worker(task_request("no backend"))
            .unwrap_err();
        assert!(matches!(
            error,
            RuntimeError::ExecutionBackendUnavailable { .. }
        ));
        assert!(runtime.list_workers().unwrap().is_empty());
    }

    #[test]
    fn create_worker_without_execution_backend_is_rejected_before_persisting_worker() {
        let runtime = Runtime::new_memory();
        let error = runtime
            .create_worker(task_request("missing backend"))
            .unwrap_err();
        assert!(matches!(
            error,
            RuntimeError::ExecutionBackendUnavailable { .. }
        ));
        assert!(runtime.list_workers().unwrap().is_empty());
    }

    #[test]
    fn notify_rejects_backend_enqueue_without_durable_worker_receipt() {
        let (runtime, backend) = runtime_and_backend();
        backend.set_dispatch_result(WorkerExecutionResult::accepted(
            WorkerExecutionOperation::Input,
        ));
        let detail = runtime
            .create_worker(task_request("notify receipt"))
            .unwrap();
        let mut input = WorkerInput::notify("do not acknowledge enqueue alone");
        input.submission_request_id = Some("notification-request".to_string());

        let error = runtime.send_input(&detail.worker_ref, input).unwrap_err();

        assert!(matches!(
            error,
            RuntimeError::WorkerExecutionRejected {
                outcome: crate::execution::WorkerExecutionOutcome::Rejected,
                ..
            }
        ));
    }

    #[test]
    fn connected_backend_busy_dispatch_is_typed_and_not_transcribed() {
        let (runtime, backend) = runtime_and_backend();
        backend.set_dispatch_result(WorkerExecutionResult::busy(
            WorkerExecutionOperation::Input,
            "worker is already running",
        ));
        let detail = runtime.create_worker(task_request("busy")).unwrap();

        let err = runtime
            .send_input(&detail.worker_ref, WorkerInput::user("wait"))
            .unwrap_err();
        assert!(matches!(
            err,
            RuntimeError::WorkerExecutionRejected {
                outcome: crate::execution::WorkerExecutionOutcome::Busy,
                ..
            }
        ));
        let refreshed = runtime.worker_detail(&detail.worker_ref).unwrap();
        assert_eq!(refreshed.status, WorkerStatus::Idle);
        #[cfg(feature = "ws-server")]
        assert!(
            runtime
                .read_worker_observation_events(&detail.worker_ref, WorkerObservationCursor::zero())
                .unwrap()
                .is_empty()
        );
    }

    #[cfg(feature = "ws-server")]
    #[test]
    fn backend_protocol_publish_hook_writes_observation_bus() {
        let (runtime, backend) = runtime_and_backend();
        let detail = runtime.create_worker(task_request("observe")).unwrap();

        let observation = backend
            .publish_text_delta(&detail.worker_ref, "from backend")
            .unwrap();
        assert_eq!(observation.worker_ref, detail.worker_ref);

        let observations = runtime
            .read_worker_observation_events(&detail.worker_ref, WorkerObservationCursor::zero())
            .unwrap();
        assert_eq!(observations.len(), 1);
        assert!(matches!(
            observations[0].payload,
            protocol::Event::TextDelta { .. }
        ));
    }

    #[cfg(feature = "ws-server")]
    #[test]
    fn observation_snapshot_prefers_live_backend_snapshot() {
        let (runtime, backend) = runtime_and_backend();
        let detail = runtime
            .create_worker(task_request("observe snapshot"))
            .unwrap();
        let expected_entry = serde_json::json!({"kind": "restored-log-entry"});
        backend.set_worker_snapshot(
            &detail.worker_ref,
            protocol::Event::Snapshot {
                session: protocol::SessionSnapshot {
                    pending_submissions: protocol::PendingSubmissionsSnapshot::default(),
                    entries: vec![protocol::SessionSnapshotEntry {
                        use_policy: None,
                        entry_id: "restored-log-entry".to_owned(),
                        timestamp: 1,
                        provenance: protocol::SessionEntryProvenance::LegacyUnknown,
                        derived_from: Vec::new(),
                        data: protocol::SessionSnapshotEntryData::RunError {
                            message: expected_entry.to_string(),
                            failure: None,
                        },
                    }],
                },
                greeting: protocol::Greeting {
                    worker_name: "live-worker".to_string(),
                    cwd: "/tmp/live".to_string(),
                    provider: "test-provider".to_string(),
                    model: "test-model".to_string(),
                    scope_summary: "live snapshot".to_string(),
                    tools: Vec::new(),
                    context_window: 128,
                    context_tokens: 64,
                    reasoning: None,
                    context_usage: None,
                },
                state: protocol::WorkerStateSnapshot {
                    state_sequence: 1,
                    ..protocol::WorkerStatus::Running.into()
                },
                in_flight: protocol::InFlightSnapshot {
                    block_ids: Vec::new(),
                    blocks: Vec::new(),
                    commands: Vec::new(),
                    compaction: None,
                },
                internal_workers: Vec::new(),
                sub_worker_restore_diagnostics: Vec::new(),
            },
        );

        let snapshot = runtime
            .worker_observation_snapshot(&detail.worker_ref)
            .unwrap();
        match snapshot {
            protocol::Event::Snapshot {
                session,
                greeting,
                state,
                ..
            } => {
                assert_eq!(session.entries.len(), 1);
                assert_eq!(session.entries[0].entry_id, "restored-log-entry");
                assert_eq!(greeting.worker_name, "live-worker");
                assert_eq!(state.catalog_status(), protocol::WorkerStatus::Running);
            }
            other => panic!("expected snapshot, got {other:?}"),
        }
    }

    #[cfg(feature = "ws-server")]
    #[test]
    fn observation_snapshot_fails_closed_when_backend_snapshot_is_unavailable() {
        let (runtime, backend) = runtime_and_backend();
        let detail = runtime
            .create_worker(task_request("snapshot unavailable"))
            .unwrap();

        backend.snapshots.lock().unwrap().remove(&detail.worker_id);
        assert!(matches!(
            runtime
                .worker_observation_snapshot(&detail.worker_ref)
                .unwrap_err(),
            RuntimeError::WorkerExecutionUnavailable {
                worker_id,
                message,
            } if worker_id == detail.worker_ref.worker_id
                && message == "authoritative Worker snapshot is unavailable"
        ));
    }

    struct InputOnlyBackend;

    impl WorkerExecutionBackend for InputOnlyBackend {
        fn backend_id(&self) -> &str {
            "input-only"
        }

        fn spawn_worker(&self, request: WorkerExecutionSpawnRequest) -> WorkerExecutionSpawnResult {
            WorkerExecutionSpawnResult::Connected {
                worker_state: protocol::WorkerStateSnapshot {
                    ..protocol::WorkerStatus::Idle.into()
                },
                workdir_attachments: request
                    .workdir_attachments
                    .iter()
                    .map(
                        |(alias, binding)| crate::catalog::WorkingDirectoryAttachmentStatus {
                            alias: alias.clone(),
                            working_directory: binding.status(),
                        },
                    )
                    .collect(),
            }
        }

        fn dispatch_input(
            &self,
            _worker_ref: &WorkerRef,
            input: WorkerInput,
        ) -> WorkerExecutionResult {
            WorkerExecutionResult::accepted_submission(
                WorkerExecutionOperation::Input,
                "request-test",
                input
                    .submission_request_id
                    .expect("Runtime submission request id"),
                protocol::SubmissionDisposition::Started,
            )
        }
    }

    #[test]
    fn connected_backend_stop_unsupported_is_typed_rejection() {
        let runtime =
            Runtime::with_execution_backend(RuntimeOptions::default(), Arc::new(InputOnlyBackend))
                .unwrap();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let detail = runtime.create_worker(task_request("no stop")).unwrap();

        let err = runtime
            .stop_worker(&detail.worker_ref, Some("stop".to_string()))
            .unwrap_err();
        assert!(matches!(
            err,
            RuntimeError::WorkerExecutionRejected {
                outcome: crate::execution::WorkerExecutionOutcome::Unsupported,
                ..
            }
        ));
        assert_eq!(
            runtime.worker_detail(&detail.worker_ref).unwrap().status,
            WorkerStatus::Idle
        );
    }

    #[cfg(feature = "ws-server")]
    #[test]
    fn connected_protocol_cannot_authorize_a_different_transport_target() {
        let (runtime, _) = runtime_and_backend();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let a_scope = scope("workspace-a", "server-a");
        let b_scope = scope("workspace-b", "server-b");
        let a = runtime
            .create_worker_scoped(&a_scope, scoped_task_request("a", "workspace-a"))
            .unwrap();
        let b = runtime
            .create_worker_scoped(&b_scope, scoped_task_request("b", "workspace-b"))
            .unwrap();
        let (_, events) = tokio::sync::mpsc::channel(1);
        let transport = crate::execution::WorkerProtocolTransport::new(
            a.worker_ref.clone(),
            protocol::Event::TextDelta {
                text: "endpoint a".into(),
            },
            events,
            Arc::new(|_| panic!("scope for B must not authorize endpoint A")),
            Arc::new(|| Ok(())),
        );
        let method = Method::Shutdown {
            command: protocol::WorkerCommandEnvelope { command_id: 1 },
        };
        assert!(matches!(
            runtime.send_connected_protocol_method_scoped(
                &b_scope,
                &b.worker_ref,
                &transport,
                method
            ),
            Err(RuntimeError::WorkerNotFound { .. })
        ));
        for worker_ref in [&a.worker_ref, &b.worker_ref] {
            let state = runtime.lock().unwrap();
            let record = state.worker(worker_ref).unwrap();
            assert!(record.pending_stop().is_none());
            assert_eq!(record.status(), WorkerStatus::Idle);
        }
    }

    #[cfg(feature = "ws-server")]
    #[test]
    fn closed_protocol_transport_cannot_journal_shutdown_or_dispatch_into_restored_worker() {
        let (runtime, backend) = runtime_and_backend();
        let worker = runtime
            .create_worker(task_request("old protocol endpoint"))
            .unwrap();
        let (_, events) = tokio::sync::mpsc::channel(1);
        let transport = crate::execution::WorkerProtocolTransport::new(
            worker.worker_ref.clone(),
            protocol::Event::TextDelta {
                text: "old transport".to_string(),
            },
            events,
            Arc::new(|_| panic!("closed transport must be rejected before dispatch")),
            Arc::new(|| {
                Err(WorkerExecutionResult::rejected(
                    WorkerExecutionOperation::ProtocolMethod,
                    "original Controller transport is closed",
                ))
            }),
        );
        runtime.stop_worker(&worker.worker_ref, None).unwrap();
        runtime
            .restore_worker(
                &worker.worker_ref,
                runtime.test_restore_request(&worker.worker_ref),
            )
            .unwrap();
        let stop_count = *backend.stop_count.lock().unwrap();
        let detail = runtime.worker_detail(&worker.worker_ref).unwrap();
        for method in [
            Method::Submit {
                submission_request_id: "old-request".to_string(),
                input: Vec::new(),
            },
            Method::ListCompletions {
                kind: protocol::CompletionKind::File,
                prefix: "".to_string(),
                request_id: None,
                context: None,
            },
            Method::Shutdown {
                command: test_command(),
            },
        ] {
            assert!(matches!(
                runtime.send_connected_protocol_method(&worker.worker_ref, &transport, method),
                Err(RuntimeError::WorkerExecutionRejected { .. })
            ));
        }
        assert_eq!(*backend.stop_count.lock().unwrap(), stop_count);
        assert!(backend.dispatched_inputs.lock().unwrap().is_empty());
        let state = runtime.lock().unwrap();
        assert!(
            state
                .worker(&worker.worker_ref)
                .unwrap()
                .pending_stop()
                .is_none()
        );
        assert_eq!(runtime.worker_operations.lock().unwrap().len(), 0);
        assert_eq!(state.worker(&worker.worker_ref).unwrap().detail(), detail);
    }

    #[test]
    fn protocol_shutdown_transitions_worker_to_stopped() {
        let runtime = runtime_with_backend();
        let detail = runtime
            .create_worker(task_request("shutdown from client"))
            .unwrap();

        runtime
            .send_protocol_method(
                &detail.worker_ref,
                Method::Shutdown {
                    command: test_command(),
                },
            )
            .unwrap();

        assert_eq!(
            runtime.worker_detail(&detail.worker_ref).unwrap().status,
            WorkerStatus::Stopped
        );
    }

    #[test]
    fn console_history_rechecks_workspace_and_never_claims_an_absent_owner() {
        let runtime = runtime_with_backend();
        let owner = scope("workspace-a", "server-a");
        let worker = runtime
            .create_worker_scoped(&owner, scoped_task_request("history", "workspace-a"))
            .unwrap();
        let read = |scope: &RuntimeWorkspaceScope| {
            runtime.worker_session_history_scoped(
                scope,
                &worker.worker_ref,
                Some("same-page".into()),
                Some(5),
            )
        };
        let first = read(&owner).unwrap();
        assert_eq!(read(&owner).unwrap(), first);
        assert!(matches!(
            read(&scope("workspace-b", "server-a")),
            Err(RuntimeError::WorkerNotFound { .. })
        ));
        assert!(matches!(
            read(&scope("workspace-a", "server-b")),
            Err(RuntimeError::WorkspaceOwnerMismatch { .. })
        ));
        runtime.lock().unwrap().workspace_owners.clear();
        assert!(matches!(
            read(&owner),
            Err(RuntimeError::WorkerNotFound { .. })
        ));
        assert!(runtime.lock().unwrap().workspace_owners.is_empty());
    }

    #[test]
    fn session_observation_distinguishes_live_and_retained_without_restore() {
        let (runtime, backend) = runtime_and_backend();
        let scope = scope("local", "server-a");
        let detail = runtime
            .create_worker_scoped(&scope, task_request("observe without restore"))
            .unwrap();

        assert!(matches!(
            runtime
                .worker_session_scoped(&scope, &detail.worker_ref)
                .unwrap(),
            runtime_api::WorkerSessionAvailability::LiveProtocol
        ));

        runtime
            .send_protocol_method(
                &detail.worker_ref,
                Method::Shutdown {
                    command: test_command(),
                },
            )
            .unwrap();
        let observation = runtime
            .worker_session_scoped(&scope, &detail.worker_ref)
            .unwrap();

        assert!(matches!(
            observation,
            runtime_api::WorkerSessionAvailability::Unavailable { .. }
        ));
        assert_eq!(*backend.restore_count.lock().unwrap(), 0);
    }

    #[test]
    fn stopped_worker_rejects_input_until_explicitly_restored() {
        let (runtime, backend) = runtime_and_backend();
        let detail = runtime
            .create_worker(task_request("restore explicitly"))
            .unwrap();
        runtime
            .send_protocol_method(
                &detail.worker_ref,
                Method::Shutdown {
                    command: test_command(),
                },
            )
            .unwrap();

        assert!(matches!(
            runtime.send_input(&detail.worker_ref, WorkerInput::user("do not wake")),
            Err(RuntimeError::WorkerExecutionRejected {
                outcome: crate::execution::WorkerExecutionOutcome::Rejected,
                ..
            })
        ));
        assert_eq!(*backend.restore_count.lock().unwrap(), 0);

        runtime
            .restore_worker(
                &detail.worker_ref,
                runtime.test_restore_request(&detail.worker_ref),
            )
            .unwrap();
        runtime
            .send_input(&detail.worker_ref, WorkerInput::user("wake up"))
            .unwrap();

        assert_eq!(*backend.restore_count.lock().unwrap(), 1);
        let restored = runtime.worker_detail(&detail.worker_ref).unwrap();
        assert_eq!(restored.status, WorkerStatus::Idle);
        assert_eq!(
            restored
                .worker_state
                .as_ref()
                .map(|snapshot| &snapshot.state),
            Some(&protocol::WorkerState::Idle)
        );
    }

    #[test]
    fn restore_does_not_redispatch_spawn_initial_submit() {
        let backend = Arc::new(TestExecutionBackend::default());
        let runtime = Runtime::with_execution_backend(
            RuntimeOptions {
                ..RuntimeOptions::default()
            },
            backend.clone(),
        )
        .unwrap();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let mut request = task_request("flow restore");
        request.initial_input = Some(WorkerInput {
            kind: WorkerInputKind::User,
            content: String::new(),
            source: None,
            submission_request_id: None,
            segments: Some(vec![
                protocol::Segment::Flow {
                    selector: "builtin:coder-review".to_string(),
                },
                protocol::Segment::text("Implement Ticket 00001"),
            ]),
        });
        let detail = runtime.create_worker(request).unwrap();
        assert_eq!(backend.dispatched_inputs.lock().unwrap().len(), 1);

        runtime
            .stop_worker(&detail.worker_ref, Some("restore test".to_string()))
            .unwrap();
        runtime
            .restore_worker(
                &detail.worker_ref,
                runtime.test_restore_request(&detail.worker_ref),
            )
            .unwrap();

        assert_eq!(
            backend.dispatched_inputs.lock().unwrap().len(),
            1,
            "restore must continue durable Worker state without replaying spawn initial input"
        );
    }

    #[test]
    fn send_input_dispatches_segment_only_flow_submission() {
        let backend = Arc::new(TestExecutionBackend::default());
        let runtime = Runtime::with_execution_backend(
            RuntimeOptions {
                ..RuntimeOptions::default()
            },
            backend.clone(),
        )
        .unwrap();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let detail = runtime.create_worker(task_request("flow segment")).unwrap();
        let input = WorkerInput {
            kind: WorkerInputKind::User,
            content: String::new(),
            source: None,
            submission_request_id: None,
            segments: Some(vec![protocol::Segment::Flow {
                selector: "builtin:coder-review".to_string(),
            }]),
        };

        runtime
            .send_input(&detail.worker_ref, input.clone())
            .unwrap();

        let dispatched = backend.dispatched_inputs.lock().unwrap();
        assert_eq!(dispatched.len(), 1);
        assert_eq!(dispatched[0].kind, input.kind);
        assert_eq!(dispatched[0].content, input.content);
        assert_eq!(dispatched[0].segments, input.segments);
        let submission_request_id = dispatched[0]
            .submission_request_id
            .as_deref()
            .expect("Runtime submission request id");
        Uuid::parse_str(submission_request_id).expect("submission request id UUID");
    }

    #[cfg(feature = "ws-server")]
    #[test]
    fn notify_input_does_not_duplicate_committed_notification_observation() {
        let runtime = Runtime::with_execution_backend(
            RuntimeOptions {
                ..RuntimeOptions::default()
            },
            Arc::new(TestExecutionBackend::default()),
        )
        .unwrap();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let detail = runtime.create_worker(task_request("chat")).unwrap();

        runtime
            .send_input(&detail.worker_ref, WorkerInput::user("hello"))
            .unwrap();
        runtime
            .send_input(&detail.worker_ref, WorkerInput::notify("note"))
            .unwrap();

        let observations = runtime
            .read_worker_observation_events(&detail.worker_ref, WorkerObservationCursor::zero())
            .unwrap();
        assert!(observations.is_empty());

        runtime
            .observe_worker_event(
                &detail.worker_ref,
                protocol::Event::SystemItem {
                    entry_id: Some("entry-1".to_string()),
                    item: serde_json::json!({
                        "kind": "notification",
                        "message": "note",
                        "body": "[Notification] note",
                    }),
                },
            )
            .unwrap();

        let observations = runtime
            .read_worker_observation_events(&detail.worker_ref, WorkerObservationCursor::zero())
            .unwrap();
        assert_eq!(observations.len(), 1);
        let protocol::Event::SystemItem { entry_id, item } = &observations[0].payload else {
            panic!("committed notification observation must be a system item");
        };
        assert_eq!(entry_id.as_deref(), Some("entry-1"));
        assert_eq!(item["kind"], "notification");
        assert!(observations.iter().all(|observation| {
            !matches!(
                &observation.payload,
                protocol::Event::SystemItem { item, .. }
                    if item["kind"] == "embedded_worker_notification"
            )
        }));
    }

    #[test]
    fn command_acknowledgements_are_returned_without_overwriting_live_state() {
        let (runtime, backend) = runtime_and_backend();
        let worker = runtime
            .create_worker(task_request("command observation"))
            .unwrap();
        let initial = runtime.worker_detail(&worker.worker_ref).unwrap();
        let mut snapshot = protocol::WorkerStateSnapshot::initial();
        snapshot.last_command_id = 91;
        snapshot.state = protocol::WorkerState::Busy(protocol::WorkerBusyState::Run(
            protocol::WorkerRunState::Cancelling,
        ));
        for (kind, operation) in [
            (
                protocol::WorkerCommandKind::Compact,
                WorkerExecutionOperation::Input,
            ),
            (
                protocol::WorkerCommandKind::Cancel,
                WorkerExecutionOperation::Cancel,
            ),
        ] {
            let command = protocol::WorkerCommandResult::Acknowledged {
                acknowledgement: protocol::WorkerCommandAcknowledgement {
                    command_id: 91,
                    command: kind,
                    disposition: protocol::WorkerCommandDisposition::Accepted,
                    state: snapshot.clone(),
                },
            };
            let mut result =
                WorkerExecutionResult::accepted(operation).with_worker_state(snapshot.clone());
            result.command = Some(command.clone());
            let observed = if kind == protocol::WorkerCommandKind::Compact {
                *backend.dispatch_result.lock().unwrap() = Some(result);
                runtime
                    .send_input(
                        &worker.worker_ref,
                        WorkerInput {
                            kind: WorkerInputKind::Compact,
                            ..WorkerInput::user("")
                        },
                    )
                    .unwrap()
                    .command
            } else {
                *backend.cancel_result.lock().unwrap() = Some(result);
                runtime
                    .cancel_worker(&worker.worker_ref, None)
                    .unwrap()
                    .command
            };
            assert_eq!(observed, Some(command));
            let current = runtime.worker_detail(&worker.worker_ref).unwrap();
            assert_eq!(current.status, initial.status);
            assert_eq!(current.worker_state, initial.worker_state);
        }
    }

    #[test]
    fn command_transport_success_without_admission_evidence_is_not_accepted() {
        let (runtime, backend) = runtime_and_backend();
        let worker = runtime
            .create_worker(task_request("missing admission"))
            .unwrap();
        *backend.dispatch_result.lock().unwrap() = Some(WorkerExecutionResult::accepted(
            WorkerExecutionOperation::Input,
        ));
        let error = runtime
            .send_input(
                &worker.worker_ref,
                WorkerInput {
                    kind: WorkerInputKind::Compact,
                    ..WorkerInput::user("")
                },
            )
            .unwrap_err();
        assert_eq!(
            error.execution_result().unwrap().outcome,
            crate::execution::WorkerExecutionOutcome::Errored
        );
        *backend.cancel_result.lock().unwrap() = Some(WorkerExecutionResult::accepted(
            WorkerExecutionOperation::Cancel,
        ));
        let error = runtime.cancel_worker(&worker.worker_ref, None).unwrap_err();
        assert_eq!(
            error.execution_result().unwrap().outcome,
            crate::execution::WorkerExecutionOutcome::Errored
        );
    }

    #[test]
    fn stop_and_cancel_workers_keep_four_state_summary() {
        let runtime = runtime_with_backend();
        let stopped = runtime.create_worker(task_request("stop me")).unwrap();
        let cancelled = runtime.create_worker(task_request("cancel me")).unwrap();
        runtime
            .send_input(&cancelled.worker_ref, WorkerInput::user("start"))
            .unwrap();

        let stop_ack = runtime
            .stop_worker(&stopped.worker_ref, Some("done".to_string()))
            .unwrap();
        assert_eq!(stop_ack.status, WorkerStatus::Stopped);

        let cancel_ack = runtime
            .cancel_worker(&cancelled.worker_ref, Some("abort".to_string()))
            .unwrap();
        assert_eq!(cancel_ack.status, WorkerStatus::Idle);

        let summary = runtime.summary().unwrap();
        assert_eq!(summary.worker_count, 2);
        assert_eq!(summary.active_worker_count, 1);
        assert_eq!(summary.stopped_worker_count, 1);
        assert!(serde_json::from_value::<WorkerStatus>(serde_json::json!("cancelled")).is_err());
    }

    #[test]
    fn delete_worker_removes_stopped_worker_from_runtime() {
        let runtime = runtime_with_backend();
        let worker = runtime.create_worker(task_request("delete me")).unwrap();
        assert!(runtime.delete_worker(&worker.worker_ref).is_err());
        runtime
            .stop_worker(&worker.worker_ref, Some("done".to_string()))
            .unwrap();

        let result = runtime.delete_worker(&worker.worker_ref).unwrap();
        assert!(result.deleted);
        assert_eq!(result.worker_id, worker.worker_id);
        assert!(matches!(
            runtime.worker_detail(&worker.worker_ref),
            Err(RuntimeError::WorkerNotFound { .. })
        ));
        let summary = runtime.summary().unwrap();
        assert_eq!(summary.worker_count, 0);
    }

    #[cfg(feature = "fs-store")]
    #[test]
    fn delete_worker_persistence_failure_retains_identity_and_bounded_diagnostic() {
        let root = tempfile::tempdir().unwrap();
        let store_root = root.path().join("runtime");
        let runtime = Runtime::with_fs_store_and_execution_backend(
            crate::fs_store::FsRuntimeStoreOptions {
                root: store_root.clone(),
                runtime_id: "delete-persistence-failure".to_string(),
                display_name: None,
            },
            Arc::new(TestExecutionBackend::default()),
        )
        .unwrap();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let worker = runtime
            .create_worker(task_request("retain identity after delete failure"))
            .unwrap();
        runtime
            .stop_worker(&worker.worker_ref, Some("done".to_string()))
            .unwrap();
        let worker_dir = store_root
            .join("workers")
            .join(worker.worker_id.to_string());
        let saved_worker_dir = store_root.join("saved-worker-record");
        std::fs::rename(&worker_dir, &saved_worker_dir).unwrap();
        std::fs::write(&worker_dir, b"not a directory").unwrap();

        let error = runtime.delete_worker(&worker.worker_ref).unwrap_err();

        assert!(matches!(
            &error,
            RuntimeError::WorkerDeletePersistenceFailed { worker_id, message }
                if *worker_id == worker.worker_id
                    && message == WORKER_DELETE_FAILURE_DIAGNOSTIC_MESSAGE
                    && message.len() <= WORKER_DELETE_FAILURE_MESSAGE_MAX_BYTES
        ));
        let error_text = error.to_string();
        assert!(error_text.len() <= WORKER_DELETE_FAILURE_MESSAGE_MAX_BYTES + 96);
        assert!(!error_text.contains(root.path().to_string_lossy().as_ref()));
        assert_eq!(
            runtime.worker_detail(&worker.worker_ref).unwrap().worker_id,
            worker.worker_id
        );
        let diagnostic = runtime
            .diagnostics()
            .unwrap()
            .into_iter()
            .find(|diagnostic| {
                diagnostic.code == WORKER_DELETE_FAILURE_DIAGNOSTIC_CODE
                    && diagnostic.worker_ref.as_ref() == Some(&worker.worker_ref)
            })
            .expect("retained delete failure diagnostic");
        assert_eq!(diagnostic.message, WORKER_DELETE_FAILURE_DIAGNOSTIC_MESSAGE);
        assert!(diagnostic.message.len() <= WORKER_DELETE_FAILURE_MESSAGE_MAX_BYTES);
        assert!(
            !diagnostic
                .message
                .contains(root.path().to_string_lossy().as_ref())
        );
        let persisted_runtime: serde_json::Value = serde_json::from_slice(
            &std::fs::read(store_root.join("runtime.json")).expect("runtime snapshot"),
        )
        .expect("runtime snapshot json");
        assert!(
            persisted_runtime["diagnostics"]
                .as_array()
                .unwrap()
                .iter()
                .any(|diagnostic| {
                    diagnostic["code"] == WORKER_DELETE_FAILURE_DIAGNOSTIC_CODE
                        && diagnostic["message"] == WORKER_DELETE_FAILURE_DIAGNOSTIC_MESSAGE
                })
        );
        assert!(matches!(
            runtime.delete_worker(&worker.worker_ref),
            Err(RuntimeError::WorkerDeletePersistenceFailed { .. })
        ));
        assert_eq!(
            runtime
                .diagnostics()
                .unwrap()
                .iter()
                .filter(|diagnostic| {
                    diagnostic.code == WORKER_DELETE_FAILURE_DIAGNOSTIC_CODE
                        && diagnostic.worker_ref.as_ref() == Some(&worker.worker_ref)
                })
                .count(),
            1
        );

        std::fs::remove_file(&worker_dir).unwrap();
        std::fs::rename(&saved_worker_dir, &worker_dir).unwrap();
        assert!(runtime.delete_worker(&worker.worker_ref).unwrap().deleted);
        assert!(matches!(
            runtime.worker_detail(&worker.worker_ref),
            Err(RuntimeError::WorkerNotFound { .. })
        ));
    }

    #[cfg(feature = "fs-store")]
    #[test]
    fn delete_worker_waits_for_execution_shutdown_before_removing_snapshot() {
        let root = tempfile::tempdir().unwrap();
        let store_root = root.path().join("runtime");
        let backend = Arc::new(TestExecutionBackend::default());
        let runtime = Runtime::with_fs_store_and_execution_backend(
            crate::fs_store::FsRuntimeStoreOptions {
                root: store_root.clone(),
                runtime_id: "delete-shutdown-barrier".to_string(),
                display_name: None,
            },
            backend.clone(),
        )
        .unwrap();
        runtime.store_config_bundle(test_bundle()).unwrap();
        backend.set_dispatch_result(WorkerExecutionResult::errored(
            WorkerExecutionOperation::Input,
            "initial input failed",
        ));
        backend.set_stop_result(WorkerExecutionResult::errored(
            WorkerExecutionOperation::Stop,
            "shutdown is still pending",
        ));
        let mut request = task_request("delete shutdown barrier");
        request.initial_input = Some(WorkerInput::user("start"));
        let worker_id = request.worker_id;
        runtime.create_worker(request).unwrap_err();
        let worker_ref = WorkerRef::new(worker_id);
        backend.set_stop_result(WorkerExecutionResult::errored(
            WorkerExecutionOperation::Stop,
            "shutdown is still pending",
        ));

        let error = runtime.delete_worker(&worker_ref).unwrap_err();

        assert!(matches!(error, RuntimeError::InvalidRequest(_)));
        assert_eq!(
            runtime.worker_detail(&worker_ref).unwrap().lifecycle,
            crate::catalog::WorkerLifecycleState::RecoveryRequired
        );
        {
            let state = runtime.lock().unwrap();
            let record = state.worker(&worker_ref).unwrap();
            assert!(record.pending_stop().is_none());
            assert!(matches!(
                record.execution,
                WorkerExecutionState::RecoveryRequired(WorkerLifecycleOperation::Create(_))
            ));
        }
        assert!(
            store_root
                .join("workers")
                .join(worker_id.to_string())
                .exists(),
            "Worker aggregate must remain until backend shutdown is confirmed"
        );

        assert!(matches!(
            runtime.stop_worker(&worker_ref, None),
            Err(RuntimeError::WorkerExecutionRejected {
                operation: WorkerExecutionOperation::Stop,
                ..
            })
        ));
        runtime.stop_worker(&worker_ref, None).unwrap();
        assert!(runtime.delete_worker(&worker_ref).unwrap().deleted);
        assert!(
            !store_root
                .join("workers")
                .join(worker_id.to_string())
                .exists()
        );
    }

    #[test]
    fn stop_then_cancel_preserves_stopped_terminal_state() {
        let runtime = runtime_with_backend();
        let worker = runtime
            .create_worker(task_request("stable stopped"))
            .unwrap();

        let stop_ack = runtime
            .stop_worker(&worker.worker_ref, Some("done".to_string()))
            .unwrap();
        let cancel_ack = runtime
            .cancel_worker(&worker.worker_ref, Some("late cancel".to_string()))
            .unwrap();

        assert_eq!(stop_ack.status, WorkerStatus::Stopped);
        assert_eq!(cancel_ack.status, WorkerStatus::Stopped);
        assert_eq!(
            runtime.worker_detail(&worker.worker_ref).unwrap().status,
            WorkerStatus::Stopped
        );

        let summary = runtime.summary().unwrap();
        assert_eq!(summary.active_worker_count, 0);
        assert_eq!(summary.stopped_worker_count, 1);
    }

    #[test]
    fn cancel_then_stop_transitions_idle_session_to_stopped() {
        let runtime = runtime_with_backend();
        let worker = runtime
            .create_worker(task_request("cancel then stop"))
            .unwrap();
        runtime
            .send_input(&worker.worker_ref, WorkerInput::user("start"))
            .unwrap();

        let cancel_ack = runtime
            .cancel_worker(&worker.worker_ref, Some("abort".to_string()))
            .unwrap();
        let stop_ack = runtime
            .stop_worker(&worker.worker_ref, Some("late stop".to_string()))
            .unwrap();

        assert_eq!(cancel_ack.status, WorkerStatus::Idle);
        assert_eq!(stop_ack.status, WorkerStatus::Stopped);
        assert_eq!(
            runtime.worker_detail(&worker.worker_ref).unwrap().status,
            WorkerStatus::Stopped
        );

        let summary = runtime.summary().unwrap();
        assert_eq!(summary.active_worker_count, 0);
        assert_eq!(summary.stopped_worker_count, 1);
    }

    #[cfg(feature = "fs-store")]
    static NEXT_FS_TEST_ROOT: AtomicU64 = AtomicU64::new(1);

    #[cfg(feature = "fs-store")]
    fn fs_store_root(label: &str) -> std::path::PathBuf {
        let sequence = NEXT_FS_TEST_ROOT.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "worker-runtime-fs-store-{label}-{}-{sequence}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        root
    }

    #[cfg(feature = "fs-store")]
    fn runtime_store(runtime: &Runtime) -> FsRuntimeStore {
        let state = runtime.lock().unwrap();
        match &state.persistence {
            RuntimePersistence::Fs(store) => store.clone(),
            RuntimePersistence::Memory => panic!("expected fs-backed runtime"),
        }
    }

    #[cfg(feature = "fs-store")]
    #[test]
    fn fs_store_rejects_schema_older_than_previous_release() {
        let root = fs_store_root("unsupported-old-schema");
        let runtime = Runtime::with_fs_store(crate::fs_store::FsRuntimeStoreOptions {
            root: root.clone(),
            runtime_id: "test-runtime".to_string(),
            display_name: None,
        })
        .unwrap();
        drop(runtime);

        let runtime_path = root.join("runtime.json");
        let mut runtime_json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&runtime_path).unwrap()).unwrap();
        runtime_json["schema_version"] = serde_json::json!(2);
        std::fs::write(
            &runtime_path,
            serde_json::to_vec_pretty(&runtime_json).unwrap(),
        )
        .unwrap();

        let error = Runtime::with_fs_store(crate::fs_store::FsRuntimeStoreOptions {
            root: root.clone(),
            runtime_id: "test-runtime".to_string(),
            display_name: None,
        })
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("unsupported Runtime store schema version 2")
        );
        assert!(
            error
                .to_string()
                .contains(&format!("or {}", crate::fs_store::SCHEMA_VERSION))
        );

        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(feature = "fs-store")]
    #[test]
    fn fs_store_restores_stopped_worker_aggregate_without_observation_history() {
        let root = fs_store_root("restore");
        let runtime = Runtime::with_fs_store_and_execution_backend(
            crate::fs_store::FsRuntimeStoreOptions {
                root: root.clone(),
                runtime_id: "test-runtime".to_string(),
                display_name: Some("filesystem runtime".to_string()),
            },
            Arc::new(TestExecutionBackend::default()),
        )
        .unwrap();
        assert_eq!(
            runtime.summary().unwrap().backend,
            RuntimeBackendKind::FsStore
        );
        let transport_bundle = test_bundle();
        runtime
            .store_config_bundle(transport_bundle.clone())
            .unwrap();

        let worker = runtime.create_worker(task_request("persist me")).unwrap();
        runtime
            .send_input(&worker.worker_ref, WorkerInput::user("first"))
            .unwrap();
        runtime
            .send_input(&worker.worker_ref, WorkerInput::notify("second"))
            .unwrap();
        runtime
            .stop_worker(&worker.worker_ref, Some("finished".to_string()))
            .unwrap();
        let worker_store_dir = root.join("workers").join(worker.worker_id.to_string());
        let worker_aggregate: serde_json::Value =
            serde_json::from_slice(&std::fs::read(worker_store_dir.join("worker.json")).unwrap())
                .unwrap();
        assert_eq!(
            worker_aggregate["schema_version"],
            serde_json::json!(crate::fs_store::SCHEMA_VERSION)
        );
        assert_eq!(worker_aggregate["status"], serde_json::json!("stopped"));
        assert_eq!(
            worker_aggregate["execution_state"]["state"],
            serde_json::json!("stopped")
        );
        assert_eq!(
            worker_aggregate["execution_state"]["execution"]["binding"],
            serde_json::json!({})
        );
        assert!(
            worker_aggregate["execution_state"]["execution"]
                .get("restore_intent")
                .is_none()
        );
        assert!(!worker_store_dir.join("execution.json").exists());
        assert!(!root.join("events.jsonl").exists());
        drop(runtime);

        let restored = Runtime::with_fs_store(crate::fs_store::FsRuntimeStoreOptions {
            root: root.clone(),
            runtime_id: "test-runtime".to_string(),
            display_name: None,
        })
        .unwrap();
        let restored_worker = restored.worker_detail(&worker.worker_ref).unwrap();
        assert_eq!(restored_worker.status, WorkerStatus::Stopped);
        assert!(matches!(
            restored.check_config_bundle(&ConfigBundleRef {
                id: transport_bundle.metadata.id.clone(),
                digest: transport_bundle.metadata.digest.clone(),
            }),
            Err(RuntimeError::ConfigBundleMissing { .. })
        ));
        assert!(!root.join("events.jsonl").exists());
        #[cfg(feature = "ws-server")]
        {
            let observations = restored
                .read_worker_observation_events(&worker.worker_ref, WorkerObservationCursor::zero())
                .unwrap();
            assert!(observations.is_empty());
        }

        #[cfg(feature = "ws-server")]
        {
            let observation = restored
                .observe_worker_event(
                    &worker.worker_ref,
                    protocol::Event::TextDelta {
                        text: "restored observation bus".to_string(),
                    },
                )
                .unwrap();
            assert_eq!(observation.sequence, 1);
            let observations = restored
                .read_worker_observation_events(&worker.worker_ref, WorkerObservationCursor::zero())
                .unwrap();
            assert_eq!(observations.len(), 1);
            assert_eq!(observations[0].cursor, observation.cursor);
        }

        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(feature = "fs-store")]
    #[test]
    fn fs_store_restores_explicit_workspace_identity_without_inference() {
        let root = fs_store_root("workspace-scope");
        let runtime = Runtime::with_fs_store_and_execution_backend(
            crate::fs_store::FsRuntimeStoreOptions {
                root: root.clone(),
                runtime_id: "test-runtime".to_string(),
                display_name: None,
            },
            Arc::new(TestExecutionBackend::default()),
        )
        .unwrap();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let scoped = runtime
            .create_worker_scoped(
                &scope("workspace-a", "server-a"),
                scoped_task_request("persist workspace", "workspace-a"),
            )
            .unwrap();
        let legacy = runtime
            .create_worker(task_request("legacy persist"))
            .unwrap();
        let recoverable_legacy = runtime
            .create_worker(scoped_task_request(
                "legacy recoverable persist",
                "workspace-b",
            ))
            .unwrap();
        drop(runtime);

        let restored = Runtime::with_fs_store(crate::fs_store::FsRuntimeStoreOptions {
            root: root.clone(),
            runtime_id: "test-runtime".to_string(),
            display_name: None,
        })
        .unwrap();
        let restored_scoped = restored.worker_detail(&scoped.worker_ref).unwrap();
        assert_eq!(restored_scoped.workspace_id.as_deref(), Some("workspace-a"));
        assert_eq!(
            restored
                .list_workers_scoped(&scope("workspace-a", "server-a"))
                .unwrap()
                .into_iter()
                .map(|worker| worker.worker_ref)
                .collect::<Vec<_>>(),
            vec![scoped.worker_ref.clone()]
        );
        let legacy_error = restored
            .worker_detail_scoped(&scope("workspace-a", "server-a"), &legacy.worker_ref)
            .unwrap_err();
        assert!(matches!(legacy_error, RuntimeError::WorkerNotFound { .. }));
        let missing_identity_error = restored
            .worker_detail_scoped(
                &scope("workspace-b", "server-b"),
                &recoverable_legacy.worker_ref,
            )
            .unwrap_err();
        assert!(matches!(
            missing_identity_error,
            RuntimeError::WorkerNotFound { .. }
        ));
        assert!(matches!(
            restored.worker_detail(&recoverable_legacy.worker_ref),
            Err(RuntimeError::WorkerNotFound { .. })
        ));

        let _ = std::fs::remove_dir_all(root);
    }

    include!("runtime/subject_delete_tests.rs");

    #[cfg(feature = "fs-store")]
    #[test]
    fn subject_create_recovery_is_durable_exact_and_rechecks_absence() {
        let root = tempfile::tempdir().unwrap();
        let options = crate::fs_store::FsRuntimeStoreOptions::new(root.path())
            .with_runtime_id("test-runtime");
        let scoped = scope("workspace-a", "server-a");
        let backend = Arc::new(TestExecutionBackend::default());
        backend.recovery_absent.store(true, Ordering::SeqCst);
        let runtime =
            Runtime::with_fs_store_and_execution_backend(options.clone(), backend.clone()).unwrap();
        let create = scoped_task_request("unpublished create", "workspace-a");
        let request = runtime_api::SubjectCreateRecoveryRequest {
            workspace_id: scoped.workspace_id.clone(),
            worker_id: create.worker_id,
            create_fingerprint: create.create_fingerprint.clone(),
            operation_id: "recovery-1".into(),
        };
        runtime.store_config_bundle(test_bundle()).unwrap();
        *backend.spawn_result.lock().unwrap() = Some(WorkerExecutionSpawnResult::RolledBack(
            WorkerExecutionResult::rejected(
                WorkerExecutionOperation::Spawn,
                "create failed before publication",
            ),
        ));
        assert!(
            runtime
                .create_worker_scoped(&scoped, create.clone())
                .is_err()
        );
        assert!(
            !runtime
                .lock()
                .unwrap()
                .workers
                .contains_key(&create.worker_id)
        );
        let response = runtime
            .recover_subject_create_scoped(&scoped, request.clone())
            .unwrap();
        assert_eq!(response.worker_id, request.worker_id);
        assert!(
            runtime
                .create_worker_scoped(&scoped, create.clone())
                .is_err()
        );
        assert!(
            !runtime
                .lock()
                .unwrap()
                .forget_workspace_owner_if_unused("workspace-a")
        );
        assert_eq!(
            runtime
                .lock()
                .unwrap()
                .workspace_owners
                .get("workspace-a")
                .map(String::as_str),
            Some("server-a")
        );
        assert_eq!(
            runtime
                .recover_subject_create_scoped(&scoped, request.clone())
                .unwrap(),
            response
        );
        assert_eq!(backend.recovery_checks.load(Ordering::SeqCst), 2);
        for mut mismatch in [request.clone(), request.clone(), request.clone()]
            .into_iter()
            .enumerate()
        {
            match mismatch.0 {
                0 => mismatch.1.create_fingerprint.push_str("-wrong"),
                1 => mismatch.1.operation_id.push_str("-wrong"),
                _ => mismatch.1.workspace_id.push_str("-wrong"),
            }
            assert!(
                runtime
                    .recover_subject_create_scoped(&scoped, mismatch.1)
                    .is_err()
            );
        }
        assert!(
            runtime
                .recover_subject_create_scoped(
                    &scope("workspace-a", "other-server"),
                    request.clone()
                )
                .is_err()
        );
        drop(runtime);
        let backend = Arc::new(TestExecutionBackend::default());
        let reopened =
            Runtime::with_fs_store_and_execution_backend(options, backend.clone()).unwrap();
        assert_eq!(*backend.restore_count.lock().unwrap(), 0);
        assert!(reopened.create_worker_scoped(&scoped, create).is_err());
        assert!(
            reopened
                .recover_subject_create_scoped(&scoped, request.clone())
                .is_err(),
            "saved success cannot replace fresh absence proof"
        );
        backend.recovery_absent.store(true, Ordering::SeqCst);
        assert_eq!(
            reopened
                .recover_subject_create_scoped(&scoped, request)
                .unwrap(),
            response
        );
        assert_eq!(backend.recovery_checks.load(Ordering::SeqCst), 2);
    }

    #[cfg(feature = "fs-store")]
    #[test]
    fn subject_create_recovery_unknown_backend_retains_fence_and_owner() {
        let root = tempfile::tempdir().unwrap();
        let options = crate::fs_store::FsRuntimeStoreOptions::new(root.path())
            .with_runtime_id("test-runtime");
        let scoped = scope("workspace-a", "server-a");
        let runtime = Runtime::with_fs_store(options.clone()).unwrap();
        let create = scoped_task_request("unpublished create", "workspace-a");
        let request = runtime_api::SubjectCreateRecoveryRequest {
            workspace_id: scoped.workspace_id.clone(),
            worker_id: create.worker_id,
            create_fingerprint: create.create_fingerprint.clone(),
            operation_id: "recovery-unknown".into(),
        };
        assert!(
            runtime
                .recover_subject_create_scoped(&scoped, request.clone())
                .is_err()
        );
        assert!(
            runtime
                .lock()
                .unwrap()
                .subject_create_recovery_fences
                .get(&request.worker_id)
                .unwrap()
                .response
                .is_none()
        );
        drop(runtime);
        let backend = Arc::new(TestExecutionBackend::default());
        let reopened =
            Runtime::with_fs_store_and_execution_backend(options, backend.clone()).unwrap();
        assert!(reopened.create_worker_scoped(&scoped, create).is_err());
        assert!(
            reopened
                .recover_subject_create_scoped(
                    &scope("workspace-a", "other-server"),
                    request.clone()
                )
                .is_err()
        );
        assert!(
            reopened
                .recover_subject_create_scoped(&scoped, request.clone())
                .is_err()
        );
        backend.recovery_absent.store(true, Ordering::SeqCst);
        reopened
            .recover_subject_create_scoped(&scoped, request)
            .unwrap();
    }

    #[cfg(feature = "fs-store")]
    #[test]
    fn subject_create_recovery_rejects_existing_catalog_even_when_stopped() {
        let root = tempfile::tempdir().unwrap();
        let backend = Arc::new(TestExecutionBackend::default());
        backend.recovery_absent.store(true, Ordering::SeqCst);
        let runtime = Runtime::with_fs_store_and_execution_backend(
            crate::fs_store::FsRuntimeStoreOptions::new(root.path())
                .with_runtime_id("test-runtime"),
            backend.clone(),
        )
        .unwrap();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let scoped = scope("workspace-a", "server-a");
        let create = scoped_task_request("existing subject", "workspace-a");
        let worker = runtime
            .create_worker_scoped(&scoped, create.clone())
            .unwrap();
        runtime.stop_worker(&worker.worker_ref, None).unwrap();
        let request = runtime_api::SubjectCreateRecoveryRequest {
            workspace_id: scoped.workspace_id.clone(),
            worker_id: create.worker_id,
            create_fingerprint: create.create_fingerprint.clone(),
            operation_id: "not-unpublished".into(),
        };
        assert!(
            runtime
                .recover_subject_create_scoped(&scoped, request)
                .is_err()
        );
        assert_eq!(backend.recovery_checks.load(Ordering::SeqCst), 0);
        assert!(
            runtime
                .lock()
                .unwrap()
                .subject_create_recovery_fences
                .is_empty()
        );
    }

    // Persistence component test; real Controller reservation has separate coverage.
    #[cfg(feature = "fs-store")]
    #[test]
    fn subject_release_fence_survives_reopen_without_automatic_or_explicit_restore() {
        let root = tempfile::tempdir().unwrap();
        let options = crate::fs_store::FsRuntimeStoreOptions::new(root.path())
            .with_runtime_id("test-runtime");
        let scoped = scope("workspace-a", "server-a");
        let runtime = Runtime::with_fs_store_and_execution_backend(
            options.clone(),
            Arc::new(TestExecutionBackend::default()),
        )
        .unwrap();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let worker = runtime
            .create_worker_scoped(
                &scoped,
                scoped_task_request("release durable", "workspace-a"),
            )
            .unwrap();
        let mut request = runtime_api::SubjectReleaseRequest {
            workspace_id: "workspace-a".into(),
            worker_id: worker.worker_id,
            binding_id: "writer-1".into(),
            operation_id: "release-1".into(),
            action: runtime_api::SubjectReleaseAction::Reserve,
        };
        assert!(
            matches!(
                runtime.subject_release_scoped(&scoped, request.clone()),
                Err(RuntimeError::RecordingOwnershipUnknown { .. })
            ),
            "a backend-only ACK with missing producer identity must retain occupancy"
        );
        drop(runtime);
        let backend = Arc::new(TestExecutionBackend::default());
        let reopened =
            Runtime::with_fs_store_and_execution_backend(options.clone(), backend.clone()).unwrap();
        assert_eq!(*backend.restore_count.lock().unwrap(), 0);
        assert!(
            reopened
                .send_input(&worker.worker_ref, WorkerInput::user("must remain fenced"))
                .is_err()
        );
        assert!(
            reopened
                .restore_worker(
                    &worker.worker_ref,
                    reopened.test_restore_request(&worker.worker_ref)
                )
                .is_err()
        );
        request.action = runtime_api::SubjectReleaseAction::Observe;
        let observed = reopened
            .subject_release_scoped(&scoped, request.clone())
            .unwrap();
        assert_eq!(observed.state, runtime_api::SubjectReleaseState::Reserved);
        assert!(observed.recording_scope.is_none());
        for foreign in [
            runtime_api::SubjectReleaseRequest {
                binding_id: "other".into(),
                ..request.clone()
            },
            runtime_api::SubjectReleaseRequest {
                operation_id: "other".into(),
                ..request.clone()
            },
        ] {
            assert!(reopened.subject_release_scoped(&scoped, foreign).is_err());
        }
        request.action = runtime_api::SubjectReleaseAction::Cancel;
        assert_eq!(
            reopened
                .subject_release_scoped(&scoped, request.clone())
                .unwrap()
                .state,
            runtime_api::SubjectReleaseState::Cancelled
        );
        request.action = runtime_api::SubjectReleaseAction::Observe;
        assert_eq!(
            reopened
                .subject_release_scoped(&scoped, request.clone())
                .unwrap()
                .state,
            runtime_api::SubjectReleaseState::Cancelled
        );
        request.action = runtime_api::SubjectReleaseAction::Reserve;
        assert!(
            reopened
                .subject_release_scoped(&scoped, request.clone())
                .is_err(),
            "cancelled identity must never rearm"
        );
        drop(reopened);
        let reopened = Runtime::with_fs_store_and_execution_backend(
            options,
            Arc::new(TestExecutionBackend::default()),
        )
        .unwrap();
        assert!(
            reopened
                .subject_release_scoped(&scoped, request.clone())
                .is_err(),
            "terminal cancellation survives restart"
        );
    }

    #[cfg(feature = "fs-store")]
    #[test]
    fn fs_store_restores_active_worker_executions() {
        let root = fs_store_root("execution-restore");
        let runtime = Runtime::with_fs_store_and_execution_backend(
            crate::fs_store::FsRuntimeStoreOptions {
                root: root.clone(),
                runtime_id: "test-runtime".to_string(),
                display_name: None,
            },
            Arc::new(TestExecutionBackend::default()),
        )
        .unwrap();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let worker = runtime
            .create_worker(task_request("restore active worker"))
            .unwrap();
        drop(runtime);

        let backendless = Runtime::with_fs_store(crate::fs_store::FsRuntimeStoreOptions {
            root: root.clone(),
            runtime_id: "test-runtime".to_string(),
            display_name: None,
        })
        .unwrap();
        let persisted_worker = backendless.worker_detail(&worker.worker_ref).unwrap();
        assert_eq!(persisted_worker.status, WorkerStatus::Idle);
        drop(backendless);

        let restoring_backend = Arc::new(TestExecutionBackend::default());
        let restored = Runtime::with_fs_store_and_execution_backend(
            crate::fs_store::FsRuntimeStoreOptions {
                root: root.clone(),
                runtime_id: "test-runtime".to_string(),
                display_name: None,
            },
            restoring_backend.clone(),
        )
        .unwrap();

        assert_eq!(*restoring_backend.restore_count.lock().unwrap(), 1);
        let restored_worker = restored.worker_detail(&worker.worker_ref).unwrap();
        assert_eq!(restored_worker.status, WorkerStatus::Idle);
        restored
            .send_input(&worker.worker_ref, WorkerInput::user("after restart"))
            .unwrap();

        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(feature = "fs-store")]
    #[test]
    fn fs_store_preserves_finished_submission_fence_across_active_restore() {
        let root = fs_store_root("finished-submission-restore");
        let options = crate::fs_store::FsRuntimeStoreOptions {
            root: root.clone(),
            runtime_id: "test-runtime".to_string(),
            display_name: None,
        };
        let execution = Arc::new(TestExecutionBackend::default());
        let runtime =
            Runtime::with_fs_store_and_execution_backend(options.clone(), execution.clone())
                .unwrap();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let worker = runtime
            .create_worker(task_request("persist finished submission fence"))
            .unwrap();
        execution.set_dispatch_result(
            WorkerExecutionResult::accepted_submission(
                WorkerExecutionOperation::Input,
                "job-attempt-request",
                "submission-id",
                protocol::SubmissionDisposition::Started,
            )
            .with_worker_state(protocol::WorkerStateSnapshot {
                state_sequence: 1,
                state: protocol::WorkerState::Idle,
                // Production Submit Run does not consume a lifecycle command
                // id, so this intentionally remains zero.
                last_command_id: 0,
                last_finished_submission_request_id: Some("job-attempt-request".to_string()),
                ..protocol::WorkerStateSnapshot::initial()
            }),
        );
        let mut input = WorkerInput::user("run durable Backend Job attempt");
        input.submission_request_id = Some("job-attempt-request".to_string());
        runtime.send_input(&worker.worker_ref, input).unwrap();
        assert!(
            !runtime
                .worker_detail(&worker.worker_ref)
                .unwrap()
                .execution_reconstructed
        );

        let aggregate_path = root
            .join("workers")
            .join(worker.worker_id.to_string())
            .join("worker.json");
        let aggregate: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&aggregate_path).unwrap()).unwrap();
        assert_eq!(
            aggregate["last_finished_submission_request_id"],
            serde_json::json!("job-attempt-request")
        );
        drop(runtime);

        let restored = Runtime::with_fs_store_and_execution_backend(
            options,
            Arc::new(TestExecutionBackend::default()),
        )
        .unwrap();
        let restored_detail = restored.worker_detail(&worker.worker_ref).unwrap();
        assert!(restored_detail.execution_reconstructed);
        let restored_state = restored_detail
            .worker_state
            .expect("automatic restore publishes fresh Worker state");
        assert_eq!(restored_state.last_command_id, 0);
        assert_eq!(
            restored_detail
                .last_finished_submission_request_id
                .as_deref(),
            Some("job-attempt-request")
        );

        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(feature = "fs-store")]
    #[test]
    fn active_startup_preflight_rejection_is_observable_bounded_and_stop_reconciles_absence() {
        let dir = tempfile::tempdir().unwrap();
        let options = crate::fs_store::FsRuntimeStoreOptions {
            root: dir.path().join("runtime"),
            runtime_id: "active-preflight-rejection".to_string(),
            display_name: None,
        };
        let runtime = Runtime::with_fs_store_and_execution_backend(
            options.clone(),
            Arc::new(TestExecutionBackend::default()),
        )
        .unwrap();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let worker = runtime
            .create_worker(task_request("saved active preflight rejection"))
            .unwrap();
        drop(runtime);
        let backend = Arc::new(TestExecutionBackend::default());
        let reason = format!(
            "saved Manifest attachment mismatch token credential-value /private/path {}",
            "details ".repeat(100)
        );
        *backend.preflight_restore_result.lock().unwrap() = Some(WorkerExecutionResult::rejected(
            WorkerExecutionOperation::Restore,
            reason,
        ));
        let runtime =
            Runtime::with_fs_store_and_execution_backend(options, backend.clone()).unwrap();
        let detail = runtime.worker_detail(&worker.worker_ref).unwrap();
        assert_eq!(detail.status, WorkerStatus::Idle);
        assert!(detail.worker_state.is_none());
        assert_eq!(*backend.restore_count.lock().unwrap(), 0);
        let diagnostics = runtime.diagnostics().unwrap();
        let diagnostic = diagnostics
            .iter()
            .find(|entry| entry.worker_ref.as_ref() == Some(&worker.worker_ref))
            .unwrap();
        assert!(
            diagnostic
                .message
                .starts_with("saved Manifest attachment mismatch")
        );
        assert!(!diagnostic.message.contains("credential-value"));
        assert!(!diagnostic.message.contains("/private/path"));
        assert!(diagnostic.message.chars().count() <= WORKER_RESTORE_FAILURE_MESSAGE_LIMIT + 1);
        let before = std::fs::read(
            dir.path()
                .join("runtime/workers")
                .join(worker.worker_id.to_string())
                .join("worker.json"),
        )
        .unwrap();
        assert_eq!(
            runtime
                .restore_worker_operation(
                    &worker.worker_ref,
                    runtime.test_restore_request(&worker.worker_ref)
                )
                .unwrap()
                .state,
            WorkerRestoreState::Rejected
        );
        let mut before: serde_json::Value = serde_json::from_slice(&before).unwrap();
        let mut after: serde_json::Value = serde_json::from_slice(
            &std::fs::read(
                dir.path()
                    .join("runtime/workers")
                    .join(worker.worker_id.to_string())
                    .join("worker.json"),
            )
            .unwrap(),
        )
        .unwrap();
        let old_guard = before
            .as_object_mut()
            .unwrap()
            .remove("restore_guard")
            .unwrap();
        let guard = after
            .as_object_mut()
            .unwrap()
            .remove("restore_guard")
            .unwrap();
        assert_ne!(guard["observation_token"], old_guard["observation_token"]);
        assert!(guard["active_request_id"].is_null());
        assert_eq!(
            guard["owners"]
                .as_object()
                .unwrap()
                .values()
                .next()
                .unwrap()["receipt"]["state"],
            "rejected"
        );
        assert_eq!(
            after, before,
            "preflight changes only durable intent/receipt metadata, never execution"
        );
        assert!(matches!(
            runtime.send_input(
                &worker.worker_ref,
                WorkerInput::notify("no implicit restore")
            ),
            Err(RuntimeError::WorkerExecutionRejected {
                outcome: crate::execution::WorkerExecutionOutcome::Rejected,
                ..
            })
        ));
        let stopped = runtime.stop_worker(&worker.worker_ref, None).unwrap();
        assert_eq!(stopped.status, WorkerStatus::Stopped);
        assert!(stopped.worker_state.is_none());
        assert_eq!(*backend.restore_count.lock().unwrap(), 0);
        assert_eq!(backend.stop_operation_ids.lock().unwrap().len(), 1);
        assert!(runtime.delete_worker(&worker.worker_ref).unwrap().deleted);
    }

    #[cfg(feature = "fs-store")]
    #[test]
    fn fs_store_explicitly_retries_rejected_automatic_restore() {
        let root = fs_store_root("retry-rejected-automatic-restore");
        let options = crate::fs_store::FsRuntimeStoreOptions {
            root: root.clone(),
            runtime_id: "test-runtime".to_string(),
            display_name: None,
        };
        let runtime = Runtime::with_fs_store_and_execution_backend(
            options.clone(),
            Arc::new(TestExecutionBackend::default()),
        )
        .unwrap();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let worker = runtime
            .create_worker(task_request("retry rejected automatic restore"))
            .unwrap();
        drop(runtime);

        let restoring_backend = Arc::new(TestExecutionBackend::default());
        *restoring_backend.restore_result.lock().unwrap() = Some(
            WorkerExecutionSpawnResult::Rejected(WorkerExecutionResult::rejected(
                WorkerExecutionOperation::Restore,
                "repository access must be reacquired",
            )),
        );
        let restored =
            Runtime::with_fs_store_and_execution_backend(options, restoring_backend.clone())
                .unwrap();

        assert_eq!(*restoring_backend.restore_count.lock().unwrap(), 1);
        let pending_worker = restored.worker_detail(&worker.worker_ref).unwrap();
        assert_eq!(pending_worker.status, WorkerStatus::Idle);
        assert!(pending_worker.execution_metadata_available);
        assert!(
            restored
                .lock()
                .unwrap()
                .worker(&worker.worker_ref)
                .unwrap()
                .pending_restore()
                .is_none()
        );

        restoring_backend.restore_result.lock().unwrap().take();
        let retry = restored
            .restore_worker_operation(
                &worker.worker_ref,
                restored.test_restore_request(&worker.worker_ref),
            )
            .unwrap();

        assert_eq!(retry.state, WorkerRestoreState::Accepted);
        assert_eq!(*restoring_backend.restore_count.lock().unwrap(), 2);
        restored
            .send_input(
                &worker.worker_ref,
                WorkerInput::user("after repository access renewal"),
            )
            .unwrap();

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn restore_reconciliation_exposes_bounded_redacted_backend_reason() {
        for has_state in [false, true] {
            let (runtime, backend) = runtime_and_backend();
            let worker = runtime
                .create_worker(task_request("restore diagnosis"))
                .unwrap();
            let worker_state = if has_state {
                runtime
                    .worker_detail(&worker.worker_ref)
                    .unwrap()
                    .worker_state
            } else {
                None
            };
            runtime.stop_worker(&worker.worker_ref, None).unwrap();
            *backend.restore_result.lock().unwrap() = Some(
                WorkerExecutionSpawnResult::ReconciliationRequired {
                    result: WorkerExecutionResult::busy(
                        WorkerExecutionOperation::Restore,
                        format!(
                            "controller acknowledgement timed out at /private/runtime/worker.sock token=restore-token password hidden-value {}",
                            "x".repeat(512),
                        ),
                    ),
                    worker_state,
                    workdir_attachments: Vec::new(),
                },
            );
            let result = runtime
                .restore_worker_operation(
                    &worker.worker_ref,
                    runtime.test_restore_request(&worker.worker_ref),
                )
                .unwrap();
            assert_eq!(result.state, WorkerRestoreState::ReconciliationRequired);
            assert_eq!(
                result.reason_code.as_deref(),
                Some("worker_restore_reconciliation_required")
            );
            let message = result.message.unwrap();
            assert!(
                message.contains("controller acknowledgement timed out"),
                "{message}"
            );
            assert!(message.contains("Busy"), "{message}");
            assert!(!message.contains("/private"), "{message}");
            assert!(!message.contains("restore-token"), "{message}");
            assert!(!message.contains("hidden-value"), "{message}");
            assert!(message.chars().count() <= WORKER_RESTORE_FAILURE_MESSAGE_LIMIT + 1);
            assert!(
                runtime
                    .lock()
                    .unwrap()
                    .worker(&worker.worker_ref)
                    .unwrap()
                    .pending_restore()
                    .is_some()
            );
            assert_eq!(*backend.restore_count.lock().unwrap(), 1);
        }
    }

    #[cfg(feature = "fs-store")]
    #[test]
    fn startup_restore_persists_redacted_reconciliation_reason() {
        // Real Runtime startup and durable diagnostics; only execution is substituted.
        let dir = tempfile::tempdir().unwrap();
        let options = FsRuntimeStoreOptions::new(dir.path().join("runtime"))
            .with_runtime_id("restore-diagnostics");
        let initial = Runtime::with_fs_store_and_execution_backend(
            options.clone(),
            Arc::new(TestExecutionBackend::default()),
        )
        .unwrap();
        initial.store_config_bundle(test_bundle()).unwrap();
        let worker = initial
            .create_worker(task_request("startup diagnosis"))
            .unwrap();
        drop(initial);
        let backend = Arc::new(TestExecutionBackend::default());
        *backend.restore_result.lock().unwrap() =
            Some(WorkerExecutionSpawnResult::ReconciliationRequired {
                result: WorkerExecutionResult::errored(
                    WorkerExecutionOperation::Restore,
                    "controller connection timed out at /private/worker.sock token=hidden-token",
                ),
                worker_state: None,
                workdir_attachments: Vec::new(),
            });
        let restored =
            Runtime::with_fs_store_and_execution_backend(options.clone(), backend.clone()).unwrap();
        assert_eq!(*backend.restore_count.lock().unwrap(), 1);
        assert!(
            restored
                .lock()
                .unwrap()
                .worker(&worker.worker_ref)
                .unwrap()
                .pending_restore()
                .is_some()
        );
        drop(restored);
        let reopened = Runtime::with_fs_store(options).unwrap();
        let state = reopened.lock().unwrap();
        let diagnostic = state
            .diagnostics
            .iter()
            .find(|diagnostic| {
                diagnostic.code == "worker_execution_restore_failed"
                    && diagnostic.worker_ref.as_ref() == Some(&worker.worker_ref)
            })
            .unwrap();
        assert!(
            diagnostic
                .message
                .contains("controller connection timed out")
        );
        assert!(diagnostic.message.contains("Errored"));
        assert!(!diagnostic.message.contains("/private"));
        assert!(!diagnostic.message.contains("hidden-token"));
    }

    #[test]
    fn rolled_back_restore_settles_the_pending_operation() {
        let (runtime, backend) = runtime_and_backend();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let worker = runtime
            .create_worker(task_request("rolled back restore"))
            .unwrap();
        runtime.stop_worker(&worker.worker_ref, None).unwrap();
        backend
            .restore_result
            .lock()
            .unwrap()
            .replace(WorkerExecutionSpawnResult::RolledBack(
                WorkerExecutionResult::errored(
                    WorkerExecutionOperation::Restore,
                    "controller launch failed and cleanup completed",
                ),
            ));

        let result = runtime
            .restore_worker_operation(
                &worker.worker_ref,
                runtime.test_restore_request(&worker.worker_ref),
            )
            .unwrap();

        assert_eq!(result.state, WorkerRestoreState::RolledBack);
        assert_eq!(*backend.restore_count.lock().unwrap(), 1);
        assert!(
            runtime
                .lock()
                .unwrap()
                .worker(&worker.worker_ref)
                .unwrap()
                .pending_restore()
                .is_none()
        );

        backend.restore_result.lock().unwrap().take();
        let retry = runtime
            .restore_worker_operation(
                &worker.worker_ref,
                runtime.test_restore_request(&worker.worker_ref),
            )
            .unwrap();
        assert_eq!(retry.state, WorkerRestoreState::Accepted);
        assert_eq!(*backend.restore_count.lock().unwrap(), 2);
    }

    #[test]
    fn restore_preflight_rejection_is_typed_and_side_effect_free() {
        let (runtime, backend) = runtime_and_backend();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let created = runtime
            .create_worker(task_request("restore preflight"))
            .unwrap();
        runtime.stop_worker(&created.worker_ref, None).unwrap();
        let before = runtime.worker_detail(&created.worker_ref).unwrap();
        backend
            .preflight_restore_result
            .lock()
            .unwrap()
            .replace(WorkerExecutionResult::rejected(
                WorkerExecutionOperation::Restore,
                "profile is no longer permitted",
            ));

        let result = runtime
            .restore_worker_operation(
                &created.worker_ref,
                runtime.test_restore_request(&created.worker_ref),
            )
            .unwrap();

        assert_eq!(result.state, WorkerRestoreState::Rejected);
        assert!(result.worker.is_none());
        assert_eq!(*backend.restore_count.lock().unwrap(), 0);
        let mut after = runtime.worker_detail(&created.worker_ref).unwrap();
        assert_ne!(
            after.restore_observation_token,
            before.restore_observation_token
        );
        after.restore_observation_token = before.restore_observation_token.clone();
        assert_eq!(
            after, before,
            "admission may rotate the fence but must not change execution state"
        );
        let state = runtime.lock().unwrap();
        let record = state.worker(&created.worker_ref).unwrap();
        assert!(record.pending_restore().is_none());
        assert!(record.restore_guard.active_request_id.is_none());
        assert_eq!(record.restore_guard.owners.len(), 1);
        assert_eq!(
            record
                .restore_guard
                .owners
                .values()
                .next()
                .unwrap()
                .receipt
                .as_ref(),
            Some(&result)
        );
    }

    #[test]
    fn uncertain_restore_backend_outcome_requires_reconciliation() {
        let (runtime, backend) = runtime_and_backend();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let created = runtime
            .create_worker(task_request("restore reconciliation"))
            .unwrap();
        runtime.stop_worker(&created.worker_ref, None).unwrap();
        backend.restore_result.lock().unwrap().replace(
            WorkerExecutionSpawnResult::ReconciliationRequired {
                result: WorkerExecutionResult::errored(
                    WorkerExecutionOperation::Restore,
                    "controller handshake outcome was not observable",
                ),
                worker_state: None,
                workdir_attachments: Vec::new(),
            },
        );

        let result = runtime
            .restore_worker_operation(
                &created.worker_ref,
                runtime.test_restore_request(&created.worker_ref),
            )
            .unwrap();

        assert_eq!(result.state, WorkerRestoreState::ReconciliationRequired);
        assert!(result.worker.is_none());
        assert_eq!(
            runtime.worker_detail(&created.worker_ref).unwrap().status,
            WorkerStatus::Stopped
        );
        let operation_id = runtime
            .lock()
            .unwrap()
            .worker(&created.worker_ref)
            .unwrap()
            .pending_restore()
            .unwrap()
            .operation_id;
        assert_pending_lifecycle_errors(&runtime, &created.worker_ref, "restore");
        let delete_error = runtime.delete_worker(&created.worker_ref).unwrap_err();
        assert!(
            delete_error
                .to_string()
                .contains("pending restore reconciliation")
        );
        assert_eq!(
            backend.restore_operation_ids.lock().unwrap().as_slice(),
            &[operation_id]
        );
        backend.restore_result.lock().unwrap().take();
        let retry = runtime
            .restore_worker_operation(
                &created.worker_ref,
                runtime.test_restore_request(&created.worker_ref),
            )
            .unwrap();
        assert_eq!(retry.state, WorkerRestoreState::Accepted);
        assert_eq!(*backend.restore_count.lock().unwrap(), 2);
        assert_eq!(
            backend.restore_operation_ids.lock().unwrap().as_slice(),
            &[operation_id, operation_id]
        );
        assert!(
            runtime
                .lock()
                .unwrap()
                .worker(&created.worker_ref)
                .unwrap()
                .pending_restore()
                .is_none()
        );
    }

    #[cfg(feature = "fs-store")]
    #[test]
    fn fs_store_automatically_restores_every_active_lifecycle_state() {
        for status in ["idle", "running", "paused"] {
            let root = fs_store_root(&format!("automatic-{status}"));
            let options = crate::fs_store::FsRuntimeStoreOptions {
                root: root.clone(),
                runtime_id: "test-runtime".to_string(),
                display_name: None,
            };
            let runtime = Runtime::with_fs_store_and_execution_backend(
                options.clone(),
                Arc::new(TestExecutionBackend::default()),
            )
            .unwrap();
            runtime.store_config_bundle(test_bundle()).unwrap();
            let worker = runtime
                .create_worker(task_request(&format!("restore {status}")))
                .unwrap();
            drop(runtime);

            let worker_path = root
                .join("workers")
                .join(worker.worker_id.to_string())
                .join("worker.json");
            let mut worker_json: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&worker_path).unwrap()).unwrap();
            worker_json["status"] = serde_json::json!(status);
            std::fs::write(
                &worker_path,
                serde_json::to_vec_pretty(&worker_json).unwrap(),
            )
            .unwrap();

            let backend = Arc::new(TestExecutionBackend::default());
            let restored =
                Runtime::with_fs_store_and_execution_backend(options, backend.clone()).unwrap();
            assert_eq!(*backend.restore_count.lock().unwrap(), 1, "status={status}");
            assert_eq!(
                restored.worker_detail(&worker.worker_ref).unwrap().status,
                WorkerStatus::Idle,
                "status={status}"
            );

            let _ = std::fs::remove_dir_all(root);
        }
    }

    #[cfg(feature = "fs-store")]
    #[test]
    fn fs_store_rejects_corrupt_worker_aggregate() {
        let root = fs_store_root("corrupt-worker-aggregate");
        let options = crate::fs_store::FsRuntimeStoreOptions {
            root: root.clone(),
            runtime_id: "test-runtime".to_string(),
            display_name: None,
        };
        let runtime = Runtime::with_fs_store_and_execution_backend(
            options.clone(),
            Arc::new(TestExecutionBackend::default()),
        )
        .unwrap();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let worker = runtime
            .create_worker(task_request("corrupt execution metadata"))
            .unwrap();
        let restorable = runtime
            .create_worker(task_request("restore persisted Worker identity"))
            .unwrap();
        runtime
            .stop_worker(&restorable.worker_ref, None)
            .expect("stop Worker before Runtime restart");
        drop(runtime);

        let worker_dir = root.join("workers").join(worker.worker_id.to_string());
        let restorable_worker_dir = root.join("workers").join(restorable.worker_id.to_string());
        let aggregate_path = worker_dir.join("worker.json");
        let mut aggregate: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&aggregate_path).unwrap()).unwrap();
        aggregate["execution_state"]["execution"]["restore_intent"] = serde_json::json!(17);
        std::fs::write(
            &aggregate_path,
            serde_json::to_vec_pretty(&aggregate).unwrap(),
        )
        .unwrap();

        let restored = Runtime::with_fs_store_and_execution_backend(
            options,
            Arc::new(TestExecutionBackend::default()),
        )
        .unwrap();
        let workers = restored.list_workers().unwrap();
        assert_eq!(workers.len(), 1);
        assert!(
            workers
                .iter()
                .all(|summary| summary.worker_id != worker.worker_id)
        );
        assert!(matches!(
            restored.worker_detail(&worker.worker_ref),
            Err(RuntimeError::WorkerNotFound { .. })
        ));
        assert!(
            restored
                .diagnostics()
                .unwrap()
                .iter()
                .any(|diagnostic| diagnostic.code == "worker_record_unavailable")
        );

        let restored_detail = restored
            .restore_worker(
                &restorable.worker_ref,
                restored.test_restore_request(&restorable.worker_ref),
            )
            .expect("explicit restore reconstructs execution metadata");
        assert!(restored_detail.execution_metadata_available);
        restored
            .stop_worker(&restorable.worker_ref, None)
            .expect("stop restored Worker");
        assert!(
            restored
                .delete_worker(&restorable.worker_ref)
                .unwrap()
                .deleted
        );
        assert!(restored.list_workers().unwrap().is_empty());
        assert!(!restorable_worker_dir.exists());

        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(feature = "fs-store")]
    #[test]
    fn fs_store_shutdown_preserves_runnable_execution_without_restore_intent() {
        let root = fs_store_root("shutdown-preserves-worker");
        let runtime = Runtime::with_fs_store_and_execution_backend(
            crate::fs_store::FsRuntimeStoreOptions {
                root: root.clone(),
                runtime_id: "test-runtime".to_string(),
                display_name: None,
            },
            Arc::new(TestExecutionBackend::default()),
        )
        .unwrap();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let worker = runtime
            .create_worker(task_request("preserve active worker"))
            .unwrap();

        runtime.stop_runtime().unwrap();

        let aggregate: serde_json::Value = serde_json::from_slice(
            &std::fs::read(
                root.join("workers")
                    .join(worker.worker_id.to_string())
                    .join("worker.json"),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(aggregate["status"], serde_json::json!("idle"));
        assert_eq!(
            aggregate["execution_state"]["state"],
            serde_json::json!("runnable")
        );
        assert!(
            !root
                .join("workers")
                .join(worker.worker_id.to_string())
                .join("execution.json")
                .exists()
        );

        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(feature = "fs-store")]
    #[test]
    fn fs_store_stopped_worker_requires_explicit_restore() {
        let root = fs_store_root("stopped-explicit-restore");
        let runtime = Runtime::with_fs_store_and_execution_backend(
            crate::fs_store::FsRuntimeStoreOptions {
                root: root.clone(),
                runtime_id: "test-runtime".to_string(),
                display_name: None,
            },
            Arc::new(TestExecutionBackend::default()),
        )
        .unwrap();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let worker = runtime
            .create_worker(task_request("explicit restore only"))
            .unwrap();
        runtime
            .stop_worker(&worker.worker_ref, Some("operator stop".to_string()))
            .unwrap();
        drop(runtime);

        let backend = Arc::new(TestExecutionBackend::default());
        let restored = Runtime::with_fs_store_and_execution_backend(
            crate::fs_store::FsRuntimeStoreOptions {
                root: root.clone(),
                runtime_id: "test-runtime".to_string(),
                display_name: None,
            },
            backend.clone(),
        )
        .unwrap();
        assert_eq!(*backend.restore_count.lock().unwrap(), 0);
        assert_eq!(
            restored.worker_detail(&worker.worker_ref).unwrap().status,
            WorkerStatus::Stopped
        );
        assert!(matches!(
            restored.send_input(&worker.worker_ref, WorkerInput::user("implicit restore")),
            Err(RuntimeError::WorkerExecutionRejected {
                outcome: crate::execution::WorkerExecutionOutcome::Rejected,
                ..
            })
        ));
        assert_eq!(*backend.restore_count.lock().unwrap(), 0);

        restored
            .restore_worker(
                &worker.worker_ref,
                restored.test_restore_request(&worker.worker_ref),
            )
            .unwrap();
        assert_eq!(*backend.restore_count.lock().unwrap(), 1);
        assert_eq!(
            restored.worker_detail(&worker.worker_ref).unwrap().status,
            WorkerStatus::Idle
        );

        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(feature = "fs-store")]
    #[test]
    fn fs_store_migrates_retained_worker_aggregate() {
        let root = fs_store_root("retained-aggregate");
        let options = crate::fs_store::FsRuntimeStoreOptions {
            root: root.clone(),
            runtime_id: "test-runtime".to_string(),
            display_name: None,
        };
        let runtime = Runtime::with_fs_store_and_execution_backend(
            options.clone(),
            Arc::new(TestExecutionBackend::default()),
        )
        .unwrap();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let worker = runtime
            .create_worker(task_request("retained worker"))
            .unwrap();
        drop(runtime);

        let worker_dir = root.join("workers").join(worker.worker_id.to_string());
        let worker_path = worker_dir.join("worker.json");
        let execution_path = worker_dir.join("execution.json");
        let mut runtime_snapshot: serde_json::Value = serde_json::from_slice(
            &std::fs::read(root.join("runtime.json")).expect("runtime snapshot"),
        )
        .expect("runtime snapshot json");
        runtime_snapshot["schema_version"] = serde_json::json!(21);
        std::fs::write(
            root.join("runtime.json"),
            serde_json::to_vec_pretty(&runtime_snapshot).expect("runtime snapshot bytes"),
        )
        .expect("write runtime snapshot");
        let mut worker_identity: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&worker_path).expect("worker aggregate"))
                .expect("worker aggregate json");
        worker_identity["schema_version"] = serde_json::json!(21);
        worker_identity
            .as_object_mut()
            .unwrap()
            .remove("cancel_results");
        std::fs::write(
            &worker_path,
            serde_json::to_vec_pretty(&worker_identity).expect("worker record bytes"),
        )
        .expect("write worker record");
        assert!(!execution_path.exists());

        let plan = crate::fs_store::FsRuntimeStore::migration_plan(&options)
            .expect("read-only migration preflight");
        assert!(plan.migration_required);
        let preflight_runtime: serde_json::Value = serde_json::from_slice(
            &std::fs::read(root.join("runtime.json")).expect("preflight runtime snapshot"),
        )
        .expect("preflight runtime json");
        assert_eq!(preflight_runtime["schema_version"], serde_json::json!(21));
        assert!(!execution_path.exists());

        let backend = Arc::new(TestExecutionBackend::default());
        let migrated =
            Runtime::with_fs_store_and_execution_backend(options, backend.clone()).unwrap();
        assert_eq!(*backend.restore_count.lock().unwrap(), 1);
        assert_eq!(
            migrated.worker_detail(&worker.worker_ref).unwrap().status,
            WorkerStatus::Idle
        );
        let migrated_aggregate: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&worker_path).unwrap()).unwrap();
        assert_eq!(
            migrated_aggregate["schema_version"],
            serde_json::json!(crate::fs_store::SCHEMA_VERSION)
        );
        assert!(migrated_aggregate.get("request").is_none());
        assert!(migrated_aggregate.get("execution").is_none());
        assert_eq!(
            migrated_aggregate["execution_state"]["state"],
            serde_json::json!("runnable")
        );
        assert_eq!(
            migrated_aggregate["execution_state"]["execution"]["request"]["worker_id"],
            worker.worker_id.to_string()
        );
        assert_eq!(
            migrated_aggregate["execution_state"]["execution"]["binding"],
            serde_json::json!({})
        );
        assert_eq!(
            migrated_aggregate["execution_state"]["state"],
            serde_json::json!("runnable")
        );
        assert!(!execution_path.exists());

        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(feature = "fs-store")]
    #[test]
    fn restore_source_repair_authority_is_durable_before_effects_without_reentering_lifecycle_lock()
    {
        for fault in [
            None,
            Some(crate::fs_store::AtomicWriteFault::BeforeRename),
            Some(crate::fs_store::AtomicWriteFault::AfterRename),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let options = FsRuntimeStoreOptions::new(dir.path().join("runtime"))
                .with_runtime_id("repair-authority");
            let runtime = Runtime::with_fs_store_and_execution_backend(
                options,
                Arc::new(TestExecutionBackend::default()),
            )
            .unwrap();
            runtime.store_config_bundle(test_bundle()).unwrap();
            let worker = runtime
                .create_worker(task_request("repair authority"))
                .unwrap();
            runtime.stop_worker(&worker.worker_ref, None).unwrap();
            let lease = runtime.worker_operation_lock(worker.worker_id).unwrap();
            let _guard = lease.lock().unwrap();
            let operation = WorkerLifecycleOperationId::new();
            runtime
                .begin_restore_operation(
                    &worker.worker_ref,
                    operation,
                    WorkerRestoreMode::Explicit,
                    runtime
                        .restore_candidate_execution_context(worker.worker_ref.clone(), operation),
                )
                .unwrap();
            if let Some(fault) = fault {
                runtime_store(&runtime).fail_next_worker_write(fault);
                if matches!(fault, crate::fs_store::AtomicWriteFault::AfterRename) {
                    runtime_store(&runtime).fail_next_worker_reconcile_sync();
                }
            }
            let authorizer = runtime.restore_repair_authorizer(worker.worker_ref.clone());
            let callback = authorizer.clone();
            let (sent, received) = std::sync::mpsc::channel();
            let task = std::thread::spawn(move || sent.send(callback(operation)).unwrap());
            // The lifecycle lock above remains held while this exact factory
            // callback persists its grant. Waiting on that lock would deadlock.
            let granted = received
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("repair callback reentered lifecycle lock");
            task.join().unwrap();
            assert_eq!(granted.is_ok(), fault.is_none());
            let saved = runtime_store(&runtime)
                .read_worker_record(&worker.worker_ref)
                .unwrap();
            let PersistedWorkerExecutionState::ReconciliationRequired(
                PersistedWorkerLifecycleOperation::Restore(saved),
            ) = saved.execution_state
            else {
                panic!("repair grant lost operation")
            };
            assert_eq!(saved.operation_id, operation);
            assert_eq!(saved.commit, RestoreCommitFact::NotCommitted);
            assert_eq!(
                saved.source_repair_possible,
                !matches!(fault, Some(crate::fs_store::AtomicWriteFault::BeforeRename))
            );
            // A denied/unknown grant must not authorize external repair. Once
            // storage is healthy the same operation reconciles, never a new ID.
            authorizer(operation).unwrap();
            let rollback = RuntimeWorkerRestoreResult::failed(
                WorkerRestoreState::RolledBack,
                RuntimeControlCause::ExecutionRejected,
                "unsafe",
                "repair effects may exist",
            );
            assert!(
                runtime
                    .settle_restore_rollback(&worker.worker_ref, &rollback)
                    .is_err()
            );
        }
    }

    #[cfg(feature = "fs-store")]
    #[test]
    fn stop_retains_restore_decision_evidence_in_superseded_receipt_across_restart() {
        // Component scope: real Runtime admission and durable store; execution
        // is substituted. Controller shutdown races are covered separately.
        for (commit, repaired, code) in [
            (
                RestoreCommitFact::NotCommitted,
                false,
                "worker_restore_superseded_by_stop",
            ),
            (
                RestoreCommitFact::NotCommitted,
                true,
                "worker_restore_source_repair_then_stopped",
            ),
            (
                RestoreCommitFact::Committed,
                false,
                "worker_restore_committed_then_stopped",
            ),
            (
                RestoreCommitFact::LegacyUnknown,
                true,
                "worker_restore_unknown_decision_then_stopped",
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let options = FsRuntimeStoreOptions::new(dir.path().join("runtime"))
                .with_runtime_id("stop-restore-evidence");
            let backend = Arc::new(TestExecutionBackend::default());
            let runtime =
                Runtime::with_fs_store_and_execution_backend(options.clone(), backend.clone())
                    .unwrap();
            runtime.store_config_bundle(test_bundle()).unwrap();
            let worker = runtime
                .create_worker(task_request("stop restore evidence"))
                .unwrap();
            runtime.stop_worker(&worker.worker_ref, None).unwrap();
            let request = runtime.test_restore_request(&worker.worker_ref);
            *backend.restore_result.lock().unwrap() = Some(WorkerExecutionSpawnResult::Errored(
                WorkerExecutionResult::errored(
                    WorkerExecutionOperation::Restore,
                    "publication not confirmed",
                ),
            ));
            assert_eq!(
                runtime
                    .restore_worker_operation(&worker.worker_ref, request.clone())
                    .unwrap()
                    .state,
                WorkerRestoreState::ReconciliationRequired
            );
            {
                // Fixture represents each canonical checkpoint. Stop must keep
                // its classification, rather than infer rollback from cleanup.
                let mut state = runtime.lock().unwrap();
                let record = state.worker_mut(&worker.worker_ref).unwrap();
                let pending = record.pending_restore_mut().unwrap();
                pending.commit = commit;
                pending.source_repair_possible = repaired;
                state.persist_worker(&worker.worker_id).unwrap();
            }
            runtime.stop_worker(&worker.worker_ref, None).unwrap();
            let receipt = runtime
                .restore_worker_operation(&worker.worker_ref, request.clone())
                .unwrap();
            assert_eq!(receipt.state, WorkerRestoreState::Superseded);
            assert_eq!(receipt.reason_code.as_deref(), Some(code));
            assert!(receipt.worker.is_none());
            drop(runtime);
            let restarted_backend = Arc::new(TestExecutionBackend::default());
            let restarted =
                Runtime::with_fs_store_and_execution_backend(options, restarted_backend.clone())
                    .unwrap();
            assert_eq!(
                restarted
                    .restore_worker_operation(&worker.worker_ref, request.clone())
                    .unwrap(),
                receipt
            );
            assert_eq!(*restarted_backend.restore_count.lock().unwrap(), 0);
            assert_eq!(
                restarted.worker_detail(&worker.worker_ref).unwrap().status,
                WorkerStatus::Stopped
            );
            let mut input = WorkerInput::user("must not revive");
            input.kind = WorkerInputKind::UserIfIdle;
            assert!(restarted.send_input(&worker.worker_ref, input).is_err());
            let mut stale = request;
            stale.request_id = "new-intent-with-old-token".into();
            assert!(matches!(
                restarted.restore_worker_operation(&worker.worker_ref, stale),
                Err(RuntimeError::RestoreObservationStale { .. })
            ));
        }
    }

    #[cfg(feature = "fs-store")]
    #[test]
    fn restore_decision_reread_preserves_commit_across_uncertainty_stop_and_restart() {
        // Component scope: real Runtime aggregate owner/store, substituted
        // execution backend. This does not attest Controller readiness or input.
        for sync_failure in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let options = FsRuntimeStoreOptions::new(dir.path().join("runtime"))
                .with_runtime_id("decision-reconciliation");
            let backend = Arc::new(TestExecutionBackend::default());
            let runtime =
                Runtime::with_fs_store_and_execution_backend(options.clone(), backend.clone())
                    .unwrap();
            runtime.store_config_bundle(test_bundle()).unwrap();
            let worker = runtime
                .create_worker(task_request("decision fact"))
                .unwrap();
            runtime.stop_worker(&worker.worker_ref, None).unwrap();
            let lease = runtime.worker_operation_lock(worker.worker_id).unwrap();
            let guard = lease.lock().unwrap();
            let operation_id = WorkerLifecycleOperationId::new();
            runtime
                .begin_restore_operation(
                    &worker.worker_ref,
                    operation_id,
                    WorkerRestoreMode::Explicit,
                    runtime.restore_candidate_execution_context(
                        worker.worker_ref.clone(),
                        operation_id,
                    ),
                )
                .unwrap();
            runtime_store(&runtime)
                .fail_next_worker_write(crate::fs_store::AtomicWriteFault::AfterRename);
            if sync_failure {
                runtime_store(&runtime).fail_next_worker_reconcile_sync();
            }
            let result = runtime.commit_restored_worker_execution(
                &worker.worker_ref,
                protocol::WorkerStatus::Idle.into(),
                WorkerStatus::Idle,
                Vec::new(),
            );
            assert_eq!(result.is_ok(), !sync_failure);
            let path = options
                .root
                .join("workers")
                .join(worker.worker_id.to_string())
                .join("worker.json");
            let bytes = std::fs::read(&path).unwrap();
            let observed = runtime_store(&runtime)
                .read_worker_record(&worker.worker_ref)
                .unwrap();
            let PersistedWorkerExecutionState::ReconciliationRequired(
                PersistedWorkerLifecycleOperation::Restore(pending),
            ) = observed.execution_state
            else {
                panic!("committed decision lost its operation")
            };
            assert_eq!(pending.operation_id, operation_id);
            assert_eq!(pending.commit, RestoreCommitFact::Committed);
            assert_eq!(
                pending.request,
                runtime
                    .lock()
                    .unwrap()
                    .worker(&worker.worker_ref)
                    .unwrap()
                    .request
                    .clone()
                    .unwrap()
            );
            let rollback = RuntimeWorkerRestoreResult::failed(
                WorkerRestoreState::RolledBack,
                RuntimeControlCause::ExecutionRejected,
                "must-not-revert",
                "committed decision cannot become rollback",
            );
            assert!(
                runtime
                    .settle_restore_rollback(&worker.worker_ref, &rollback)
                    .is_err()
            );
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
            // Cleanup confirmation from a backend is not evidence that the
            // Runtime's durable decision was uncommitted.
            assert!(
                runtime
                    .lock()
                    .unwrap()
                    .record_restore_failure(
                        &worker.worker_ref,
                        &WorkerExecutionResult::errored(
                            WorkerExecutionOperation::Restore,
                            "backend confirmed cleanup after reconstruction failure",
                        ),
                        &rollback,
                    )
                    .is_err()
            );
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
            if sync_failure {
                assert!(
                    runtime
                        .lock()
                        .unwrap()
                        .unreconciled_worker_writes
                        .contains(&worker.worker_id)
                );
                // Substitute unreadable storage only. No production recovery
                // path repairs it from an old memory record.
                std::fs::write(&path, b"not-json").unwrap();
                assert!(
                    runtime
                        .lock()
                        .unwrap()
                        .refresh_uncertain_worker_write(&worker.worker_ref)
                        .is_err()
                );
                assert!(
                    runtime
                        .lock()
                        .unwrap()
                        .persist_worker(&worker.worker_id)
                        .is_err()
                );
                assert!(
                    runtime
                        .begin_stop_operation(&worker.worker_ref, WorkerLifecycleOperationId::new())
                        .is_err()
                );
                assert_eq!(std::fs::read(&path).unwrap(), b"not-json");
                assert_eq!(*backend.stop_count.lock().unwrap(), 1);
                // End the storage fault with the exact post-rename bytes, not
                // an inferred projection; recovery still performs its real sync.
                std::fs::write(&path, &bytes).unwrap();
                runtime
                    .lock()
                    .unwrap()
                    .refresh_uncertain_worker_write(&worker.worker_ref)
                    .unwrap();
            }
            let current = runtime
                .lock()
                .unwrap()
                .worker(&worker.worker_ref)
                .unwrap()
                .pending_restore()
                .unwrap();
            assert_eq!(current.commit, RestoreCommitFact::Committed);
            assert_eq!(current.operation_id, operation_id);
            runtime
                .begin_stop_operation(&worker.worker_ref, WorkerLifecycleOperationId::new())
                .unwrap();
            let saved = runtime_store(&runtime)
                .read_worker_record(&worker.worker_ref)
                .unwrap();
            let PersistedWorkerExecutionState::ReconciliationRequired(
                PersistedWorkerLifecycleOperation::Restore(restore),
            ) = saved.execution_state
            else {
                panic!("independent Restore authority was lost")
            };
            assert_eq!(restore.commit, RestoreCommitFact::Committed);
            assert!(saved.restore_guard.automatic_restore_suppressed);
            drop(guard);
            drop(lease);
            drop(runtime);
            let reopened = Runtime::with_fs_store(options).unwrap();
            let state = reopened.lock().unwrap();
            let restored = state.worker(&worker.worker_ref).unwrap();
            assert!(restored.pending_stop().is_none());
            assert_eq!(
                restored.pending_restore().unwrap().commit,
                RestoreCommitFact::Committed
            );
            assert_eq!(
                restored.pending_restore().unwrap().operation_id,
                operation_id
            );
        }
    }

    #[cfg(feature = "fs-store")]
    #[test]
    fn fs_store_preserves_an_unknown_restore_operation_commit() {
        let root = fs_store_root("restore-commit-outcome-unknown");
        let backend = Arc::new(TestExecutionBackend::default());
        let runtime = Runtime::with_fs_store_and_execution_backend(
            crate::fs_store::FsRuntimeStoreOptions {
                root: root.clone(),
                runtime_id: "test-runtime".to_string(),
                display_name: None,
            },
            backend.clone(),
        )
        .unwrap();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let worker = runtime
            .create_worker(task_request("uncertain restore commit"))
            .unwrap();
        runtime.stop_worker(&worker.worker_ref, None).unwrap();
        assert_eq!(*backend.stop_count.lock().unwrap(), 1);

        runtime_store(&runtime)
            .fail_next_worker_write(crate::fs_store::AtomicWriteFault::AfterRename);
        runtime_store(&runtime).fail_next_worker_reconcile_sync();
        let operation_id = WorkerLifecycleOperationId::new();
        let result = runtime.begin_restore_operation(
            &worker.worker_ref,
            operation_id,
            WorkerRestoreMode::Explicit,
            runtime.restore_candidate_execution_context(worker.worker_ref.clone(), operation_id),
        );

        assert!(matches!(
            result,
            Err(RuntimeError::StoreCommitOutcomeUnknown { .. })
        ));
        assert_eq!(*backend.restore_count.lock().unwrap(), 0);
        assert_eq!(*backend.stop_count.lock().unwrap(), 1);
        assert_eq!(
            runtime.worker_detail(&worker.worker_ref).unwrap().status,
            WorkerStatus::Stopped
        );
        {
            let state = runtime.lock().unwrap();
            assert!(state.unreconciled_worker_writes.contains(&worker.worker_id));
            assert!(
                state
                    .worker(&worker.worker_ref)
                    .unwrap()
                    .pending_restore()
                    .is_some_and(|pending| pending.operation_id == operation_id),
                "failed sync must retain its exact recovery owner without publishing Active"
            );
        }
        let aggregate: serde_json::Value = serde_json::from_slice(
            &std::fs::read(
                root.join("workers")
                    .join(worker.worker_id.to_string())
                    .join("worker.json"),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(aggregate["status"], serde_json::json!("stopped"));
        assert_eq!(
            aggregate["execution_state"]["state"],
            serde_json::json!("reconciliation_required")
        );
        assert_eq!(
            aggregate["execution_state"]["execution"]["operation"],
            serde_json::json!("restore")
        );
        assert_eq!(
            aggregate["execution_state"]["execution"]["intent"]["operation_id"],
            serde_json::json!(operation_id.to_string())
        );
        assert_eq!(
            aggregate["execution_state"]["execution"]["intent"]["mode"],
            serde_json::json!("explicit")
        );

        drop(runtime);
        let restarted_backend = Arc::new(TestExecutionBackend::default());
        let restarted = Runtime::with_fs_store_and_execution_backend(
            crate::fs_store::FsRuntimeStoreOptions {
                root: root.clone(),
                runtime_id: "test-runtime".to_string(),
                display_name: None,
            },
            restarted_backend.clone(),
        )
        .unwrap();
        assert_eq!(
            restarted_backend
                .reclaim_operation_ids
                .lock()
                .unwrap()
                .as_slice(),
            &[operation_id]
        );
        assert_eq!(*restarted_backend.restore_count.lock().unwrap(), 0);
        assert_eq!(
            restarted.worker_detail(&worker.worker_ref).unwrap().status,
            WorkerStatus::Stopped
        );
        // A deliberate fresh intent may restore after the old uncommitted
        // request was reclaimed. It must allocate a different operation.
        let retry = restarted
            .restore_worker_operation(
                &worker.worker_ref,
                restarted.test_restore_request(&worker.worker_ref),
            )
            .unwrap();
        assert_eq!(retry.state, WorkerRestoreState::Accepted);
        assert_eq!(*restarted_backend.restore_count.lock().unwrap(), 1);
        assert_ne!(
            restarted_backend.restore_operation_ids.lock().unwrap()[0],
            operation_id
        );
        assert!(
            restarted
                .lock()
                .unwrap()
                .worker(&worker.worker_ref)
                .unwrap()
                .pending_restore()
                .is_none()
        );
        assert_eq!(
            restarted.worker_detail(&worker.worker_ref).unwrap().status,
            WorkerStatus::Idle
        );

        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(feature = "fs-store")]
    #[test]
    fn fs_store_marks_worker_for_reconciliation_when_execution_restore_is_uncertain() {
        let root = fs_store_root("execution-restore-failed");
        let runtime = Runtime::with_fs_store_and_execution_backend(
            crate::fs_store::FsRuntimeStoreOptions {
                root: root.clone(),
                runtime_id: "test-runtime".to_string(),
                display_name: None,
            },
            Arc::new(TestExecutionBackend::default()),
        )
        .unwrap();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let worker = runtime
            .create_worker(task_request("restore failure"))
            .unwrap();
        drop(runtime);

        let restoring_backend = Arc::new(TestExecutionBackend::default());
        *restoring_backend.restore_result.lock().unwrap() =
            Some(WorkerExecutionSpawnResult::Errored(
                WorkerExecutionResult::errored(WorkerExecutionOperation::Restore, "restore boom"),
            ));
        let restored = Runtime::with_fs_store_and_execution_backend(
            crate::fs_store::FsRuntimeStoreOptions {
                root: root.clone(),
                runtime_id: "test-runtime".to_string(),
                display_name: None,
            },
            restoring_backend.clone(),
        )
        .unwrap();

        assert_eq!(*restoring_backend.restore_count.lock().unwrap(), 1);
        let restored_worker = restored.worker_detail(&worker.worker_ref).unwrap();
        assert_eq!(restored_worker.status, WorkerStatus::Idle);
        let operation_id = restored
            .lock()
            .unwrap()
            .worker(&worker.worker_ref)
            .unwrap()
            .pending_restore()
            .unwrap()
            .operation_id;
        restoring_backend.restore_result.lock().unwrap().take();
        // An explicit observed recovery may bind a receipt to an unowned
        // startup pending operation, but must preserve its lifecycle ID. It
        // cannot allocate a new execution operation or overwrite preparation.
        let retry = restored
            .restore_worker_operation(
                &worker.worker_ref,
                restored.test_restore_request(&worker.worker_ref),
            )
            .unwrap();
        assert_eq!(retry.state, WorkerRestoreState::Accepted);
        assert_eq!(*restoring_backend.restore_count.lock().unwrap(), 2);
        assert_eq!(
            restoring_backend
                .restore_operation_ids
                .lock()
                .unwrap()
                .as_slice(),
            &[operation_id, operation_id]
        );
        assert!(
            restored
                .lock()
                .unwrap()
                .worker(&worker.worker_ref)
                .unwrap()
                .pending_restore()
                .is_none()
        );
        restored
            .send_input(
                &worker.worker_ref,
                WorkerInput::user("after restore reconciliation"),
            )
            .unwrap();
        restored.stop_worker(&worker.worker_ref, None).unwrap();

        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(feature = "fs-store")]
    #[test]
    fn fs_store_reports_corrupt_and_missing_data() {
        let corrupt_root = fs_store_root("corrupt");
        let corrupt_runtime = Runtime::with_fs_store(crate::fs_store::FsRuntimeStoreOptions {
            root: corrupt_root.clone(),
            runtime_id: "test-runtime".to_string(),
            display_name: None,
        })
        .unwrap();
        let corrupt_store = runtime_store(&corrupt_runtime);
        std::fs::write(
            corrupt_store.runtime_dir().join("runtime.json"),
            b"not json",
        )
        .unwrap();
        drop(corrupt_runtime);
        drop(corrupt_store);
        let err = Runtime::with_fs_store(crate::fs_store::FsRuntimeStoreOptions {
            root: corrupt_root.clone(),
            runtime_id: "test-runtime".to_string(),
            display_name: None,
        })
        .unwrap_err();
        assert!(matches!(err, RuntimeError::StoreCorrupt { .. }));
        let _ = std::fs::remove_dir_all(corrupt_root);

        let missing_root = fs_store_root("missing");
        let missing_runtime = Runtime::with_fs_store_and_execution_backend(
            crate::fs_store::FsRuntimeStoreOptions {
                root: missing_root.clone(),
                runtime_id: "test-runtime".to_string(),
                display_name: None,
            },
            Arc::new(TestExecutionBackend::default()),
        )
        .unwrap();
        missing_runtime.store_config_bundle(test_bundle()).unwrap();
        missing_runtime
            .create_worker(task_request("missing Worker identity"))
            .unwrap();
        let missing_store = runtime_store(&missing_runtime);
        let mut worker_dirs = std::fs::read_dir(missing_store.runtime_dir().join("workers"))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        worker_dirs.sort_by_key(|entry| entry.path());
        std::fs::remove_file(worker_dirs[0].path().join("worker.json")).unwrap();
        drop(missing_runtime);
        drop(missing_store);
        let loaded = Runtime::with_fs_store(crate::fs_store::FsRuntimeStoreOptions {
            root: missing_root.clone(),
            runtime_id: "test-runtime".to_string(),
            display_name: None,
        })
        .expect("invalid Worker identity should not make Runtime store unreadable");
        assert!(loaded.list_workers().unwrap().is_empty());
        assert!(
            loaded
                .diagnostics()
                .unwrap()
                .iter()
                .any(|diagnostic| diagnostic.code == "worker_record_unavailable")
        );
        let _ = std::fs::remove_dir_all(missing_root);
    }
    include!("runtime/observation_tests.rs");
}
