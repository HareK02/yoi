//! Ownership of Runtime-local repository materialization and session resources.
//!
//! Independently of Backend inventory, Runtime checks duplicate primary Workdir ownership and
//! current bindings. Usability depends on materialization identity, current state, and occupancy,
//! not creation provenance alone. Per-target provider leases exclude competing creation, access,
//! and cleanup; the admission bookkeeping mutex is not held during filesystem work.
//! Fresh roots are created exclusively; failures do not delete another creator's tree.
//!
//! Binding clones are passive; only activating session resources inhibits cleanup.
//! Resource clones held by sessions and commands maintain that protection. Deletion invalidates
//! the materialization generation, so recreating the same ID cannot activate old bindings.
//!
//! Deletion uses the current materialization record, mount boundaries, and Git cleanliness.
//! List/detail report pending removal without inspecting the checkout. An ordinary retry grants
//! no authority from the prior attempt; a separate explicit request can discard managed residue.
//! A usable checkout can be reattached to preserve or resolve changes.

use crate::catalog::{
    MaterializerKind, RepositoryRefObservation, RepositoryRefObservationRequest,
    RepositorySshMaterializationAccess, WorkingDirectoryCleanupTarget,
    WorkingDirectoryRepositoryAccessRequest, WorkingDirectoryRequest, WorkingDirectoryStatus,
    WorkingDirectoryStatusKind, WorkingDirectorySummary,
};
use crate::identity::WorkerRef;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use workdir::management_failure::WorkdirManagementReason;

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
#[cfg(unix)]
use std::net::Shutdown;
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use workdir::WorkdirSessionResource;

mod cleanup;
mod occupancy;
mod publication;

#[cfg(all(test, target_os = "linux"))]
pub(crate) use cleanup::tests::fail_once as fail_workdir_cleanup_once;

const CHECKOUT_DIR: &str = "checkout";
const MATERIALIZATION_RECORD: &str = "materialization.json";
const REPOSITORY_ACCESS_DIR: &str = ".repository-access";
const REPOSITORY_COMMAND_TIMEOUT: Duration = Duration::from_secs(300);
const REPOSITORY_SSH_CONNECT_TIMEOUT_SECONDS: &str = "10";
const REPOSITORY_SSH_SERVER_ALIVE_INTERVAL_SECONDS: &str = "15";
const REPOSITORY_SSH_SERVER_ALIVE_COUNT_MAX: &str = "2";
const REPOSITORY_MAX_OBJECTS: u64 = 5_000_000;
const REPOSITORY_MAX_BYTES: u64 = 5 * 1024 * 1024 * 1024;
static NEXT_WORKING_DIRECTORY_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "FrozenEvidenceRead")]
pub struct WorkingDirectoryEvidence {
    pub repository_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_selector: Option<String>,
    pub resolved_commit: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_tree: Option<String>,
    pub materializer_kind: MaterializerKind,
    /// SSH authority must be reacquired before opening a session, even if an old
    /// record has no concrete key fingerprint. Never inferred as false from that omission.
    pub repository_access_required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository_source_fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_key_fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_key_fingerprint: Option<String>,
}

// Frozen persisted evidence reader. At decode time, reject zero legacy counters
// and use their presence only to require fresh SSH access before session opening.
// They never identify keys or grant access; live authority checks fingerprints.
#[derive(Deserialize)]
struct FrozenEvidenceRead {
    repository_id: String,
    requested_selector: Option<String>,
    resolved_commit: String,
    resolved_tree: Option<String>,
    materializer_kind: MaterializerKind,
    repository_source_fingerprint: Option<String>,
    operation_id: Option<String>,
    public_key_fingerprint: Option<String>,
    host_key_fingerprint: Option<String>,
    repository_access_required: Option<bool>,
    #[serde(rename = "credential_revision")]
    legacy_credential_counter: Option<u64>,
    #[serde(rename = "host_trust_revision")]
    legacy_host_trust_counter: Option<u64>,
}

impl TryFrom<FrozenEvidenceRead> for WorkingDirectoryEvidence {
    type Error = &'static str;
    fn try_from(wire: FrozenEvidenceRead) -> Result<Self, Self::Error> {
        if wire.legacy_credential_counter == Some(0) || wire.legacy_host_trust_counter == Some(0) {
            return Err("legacy SSH evidence contains an invalid authority marker");
        }
        let repository_access_required = wire.repository_access_required.unwrap_or(false)
            || wire.legacy_credential_counter.is_some()
            || wire.legacy_host_trust_counter.is_some()
            || wire.public_key_fingerprint.is_some()
            || wire.host_key_fingerprint.is_some();
        Ok(Self {
            repository_id: wire.repository_id,
            requested_selector: wire.requested_selector,
            resolved_commit: wire.resolved_commit,
            resolved_tree: wire.resolved_tree,
            materializer_kind: wire.materializer_kind,
            repository_access_required,
            repository_source_fingerprint: wire.repository_source_fingerprint,
            operation_id: wire.operation_id,
            public_key_fingerprint: wire.public_key_fingerprint,
            host_key_fingerprint: wire.host_key_fingerprint,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkingDirectory {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    pub repository_id: String,
    pub materializer_kind: MaterializerKind,
    pub evidence: WorkingDirectoryEvidence,
    pub cleanup_target: WorkingDirectoryCleanupTarget,
    pub status: WorkingDirectoryStatusKind,
}

impl WorkingDirectory {
    pub fn status_summary(&self) -> WorkingDirectorySummary {
        WorkingDirectorySummary {
            working_directory_id: self.id.clone(),
            display_name: self.display_name.clone(),
            repository_id: self.repository_id.clone(),
            creation_selector: self.evidence.requested_selector.clone(),
            creation_ref: Some(self.evidence.resolved_commit.clone()),
            creation_tree: self.evidence.resolved_tree.clone(),
            current_selector: None,
            current_ref: None,
            current_tree: None,
            observed_at_epoch_seconds: None,
            materializer_kind: self.materializer_kind.clone(),
            cleanup_target: Some(self.cleanup_target.clone()),
            status: self.status.clone(),
            cleanliness: None,
            occupied_by: None,
        }
    }
}

/// A read-only existing materialization observation. Only cleanup admission is
/// retained; Repository credentials, command environments and ordinary session
/// resources are never activated.
#[derive(Debug)]
pub struct WorkingDirectoryObservation {
    pub(crate) root: PathBuf,
    pub(crate) lease: Arc<dyn WorkdirSessionResource>,
}

#[derive(Clone, Debug)]
pub struct WorkingDirectoryBinding {
    pub working_directory: WorkingDirectory,
    pub root: PathBuf,
    pub cwd: PathBuf,
    working_directory_root: PathBuf,
    command_environment: BTreeMap<String, String>,
    command_host: Arc<workdir::CommandHost>,
    session_resources: Vec<Arc<dyn WorkdirSessionResource>>,
    occupancy: occupancy::Occupancy,
    occupancy_id: String,
    generation: occupancy::Generation,
}

impl WorkingDirectoryBinding {
    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    pub fn working_directory_root(&self) -> &Path {
        &self.working_directory_root
    }

    pub fn command_host(&self) -> Arc<workdir::CommandHost> {
        self.command_host.clone()
    }

    pub fn command_environment(&self) -> BTreeMap<String, String> {
        self.command_environment.clone()
    }

    /// Activate resources for a local session. Cloning a binding alone is passive;
    /// the returned lease excludes cleanup until the last resource clone drops.
    pub fn session_resources(
        &self,
    ) -> Result<Vec<Arc<dyn WorkdirSessionResource>>, WorkingDirectoryDiagnostic> {
        let lease = self
            .occupancy
            .acquire_session_use(&self.occupancy_id, &self.generation)?;
        if !binding_paths_are_available(self) {
            return Err(WorkingDirectoryDiagnostic::new(
                WorkdirManagementReason::NotFound,
                "Workdir binding is no longer available; acquire a fresh binding",
            ));
        }
        resume_working_use(&self.root, &self.occupancy_id, &self.generation)?;
        let mut resources = self.session_resources.clone();
        resources.push(Arc::new(lease));
        Ok(resources)
    }

    fn management_status(&self) -> WorkingDirectoryStatus {
        if self.working_directory.status == WorkingDirectoryStatusKind::CleanupPending {
            let mut summary = self.working_directory.status_summary();
            summary.cleanliness = Some("unknown".to_string());
            WorkingDirectoryStatus { summary }
        } else {
            self.status()
        }
    }

    pub fn status(&self) -> WorkingDirectoryStatus {
        let mut working_directory = self.working_directory.clone();
        if working_directory.status == WorkingDirectoryStatusKind::Active
            && !binding_paths_are_available(self)
        {
            working_directory.status = WorkingDirectoryStatusKind::Corrupted;
        }
        let mut summary = working_directory.status_summary();
        summary.cleanliness = if matches!(
            summary.status,
            WorkingDirectoryStatusKind::Active | WorkingDirectoryStatusKind::CleanupPending
        ) && binding_paths_are_available(self)
        {
            let (current_selector, current_ref, current_tree) = binding_current_commit(self);
            summary.current_selector = current_selector;
            summary.current_ref = current_ref;
            summary.current_tree = current_tree;
            summary.observed_at_epoch_seconds = Some(
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs(),
            );
            Some(binding_cleanliness(self))
        } else {
            Some("unknown".to_string())
        };
        WorkingDirectoryStatus { summary }
    }
}

impl WorkingDirectoryBinding {
    pub(crate) fn operation_resources(&self) -> Arc<dyn workdir::WorkdirOperationResources> {
        Arc::new(WorkingDirectoryOperationResources {
            occupancy: self.occupancy.clone(),
            id: self.occupancy_id.clone(),
            generation: self.generation.clone(),
            root: self.root.clone(),
        })
    }

    // Credential authority remains session-scoped and is revoked by provider close.
    // The passive operation factory must not retain a second credential owner.
    pub(crate) fn retained_session_resources(&self) -> Vec<Arc<dyn WorkdirSessionResource>> {
        self.session_resources.clone()
    }
}

#[derive(Debug)]
struct WorkingDirectoryOperationResources {
    occupancy: occupancy::Occupancy,
    id: String,
    generation: occupancy::Generation,
    root: PathBuf,
}

impl workdir::WorkdirOperationResources for WorkingDirectoryOperationResources {
    fn acquire(&self) -> Result<Vec<Arc<dyn WorkdirSessionResource>>, workdir::WorkdirError> {
        let lease = self
            .occupancy
            .acquire_session_use(&self.id, &self.generation)
            .map_err(|error| match error.reason {
                Some(WorkdirManagementReason::NotFound) => stale_operation_binding(),
                Some(WorkdirManagementReason::CleanupResourceBusy) => {
                    workdir::WorkdirError::Conflict("Workdir removal is in progress".into())
                }
                _ => workdir::WorkdirError::Unavailable(
                    "Workdir operation resources could not be acquired".into(),
                ),
            })?;
        if !workdir_root_is_available(&self.root) {
            return Err(stale_operation_binding());
        }
        resume_working_use(&self.root, &self.id, &self.generation)
            .map_err(workdir_observation_error)?;
        Ok(vec![Arc::new(lease)])
    }

    fn checkout_lock(&self) -> Arc<std::sync::Mutex<()>> {
        self.generation.checkout_lock()
    }
}

fn resume_working_use(
    root: &Path,
    id: &str,
    generation: &occupancy::Generation,
) -> Result<(), WorkingDirectoryDiagnostic> {
    #[cfg(target_os = "linux")]
    {
        // A passive binding can predate an interrupted deletion. Check current
        // materialization under the use lease, before giving a writer access.
        let _record = generation.lock_record();
        cleanup::resume_working_use(root, id)?;
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (root, id, generation);
    Ok(())
}

fn stale_operation_binding() -> workdir::WorkdirError {
    workdir::WorkdirError::NotFound(PathBuf::from("."))
        .with_failure_reason(workdir::WorkdirFailureReason::WorkingDirectoryNotFound)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkingDirectoryDiagnostic {
    pub reason: Option<WorkdirManagementReason>,
    pub code: String,
    pub message: String,
}

impl WorkingDirectoryDiagnostic {
    /// A custom/older backend may have only an opaque code. Do not reconstruct
    /// a cause or infer HTTP/recovery decisions from that spelling.
    pub fn rejected(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            reason: None,
            code: code.into(),
            message: message.into(),
        }
    }

    pub fn for_reason(reason: WorkdirManagementReason, message: impl Into<String>) -> Self {
        Self::new(reason, message)
    }

    fn new(reason: WorkdirManagementReason, message: impl Into<String>) -> Self {
        Self {
            reason: Some(reason),
            code: reason.as_str().into(),
            message: message.into(),
        }
    }
}

pub(crate) fn workdir_observation_error(
    error: WorkingDirectoryDiagnostic,
) -> workdir::WorkdirError {
    use workdir::{WorkdirError as E, WorkdirFailureReason as R};
    match error.reason {
        Some(WorkdirManagementReason::NotFound) => {
            E::NotFound(PathBuf::new()).with_failure_reason(R::WorkingDirectoryNotFound)
        }
        Some(WorkdirManagementReason::NotActive) => {
            E::Unavailable("Workdir materialization is not active".into())
                .with_failure_reason(R::WorkingDirectoryNotActive)
        }
        Some(WorkdirManagementReason::RecordInvalid) => {
            E::Unavailable("Workdir materialization record is invalid".into())
                .with_failure_reason(R::WorkingDirectoryRecordInvalid)
        }
        Some(WorkdirManagementReason::RepositoryAccessUnavailable) => {
            E::Unavailable("Workdir access is unavailable".into())
                .with_failure_reason(R::WorkingDirectoryAccessUnavailable)
        }
        Some(WorkdirManagementReason::CleanupResourceBusy) => {
            E::Conflict("Workdir removal or creation is active".into())
        }
        Some(WorkdirManagementReason::IdInvalid) => {
            E::InvalidArgument("Workdir identity is invalid".into())
                .with_failure_reason(R::RuntimeInvalidRequest)
        }
        _ => E::Unavailable("Workdir observation could not be opened".into())
            .with_failure_reason(R::SessionOpenFailed),
    }
}

impl std::fmt::Display for WorkingDirectoryDiagnostic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for WorkingDirectoryDiagnostic {}

pub trait WorkingDirectoryMaterializer: Send + Sync + 'static {
    fn materialize(
        &self,
        worker_ref: &WorkerRef,
        request: &WorkingDirectoryRequest,
    ) -> Result<WorkingDirectoryBinding, WorkingDirectoryDiagnostic>;

    fn create(
        &self,
        request: &WorkingDirectoryRequest,
    ) -> Result<WorkingDirectoryBinding, WorkingDirectoryDiagnostic>;

    fn authorize_repository_access(
        &self,
        request: &WorkingDirectoryRepositoryAccessRequest,
    ) -> Result<(), WorkingDirectoryDiagnostic>;

    fn observe_repository_ref(
        &self,
        request: &RepositoryRefObservationRequest,
    ) -> Result<RepositoryRefObservation, WorkingDirectoryDiagnostic>;

    /// Errors are pre-dispatch failures; uncertain external effects must return Unknown.
    fn publish_repository_source(
        &self,
        _request: &crate::catalog::RepositoryPublicationRequest,
    ) -> Result<crate::catalog::RepositoryPublicationResult, WorkingDirectoryDiagnostic> {
        Err(WorkingDirectoryDiagnostic::rejected(
            "repository_publication_unsupported",
            "Repository publication is unavailable",
        ))
    }

    fn bind_working_directory(
        &self,
        working_directory_id: &str,
        relative_cwd: Option<&str>,
    ) -> Result<WorkingDirectoryBinding, WorkingDirectoryDiagnostic>;

    fn bind_working_directory_for_observation(
        &self,
        _working_directory_id: &str,
    ) -> Result<WorkingDirectoryObservation, workdir::WorkdirError> {
        Err(workdir::WorkdirError::UnsupportedOperation(
            "read-only Workdir observation".into(),
        ))
    }

    /// Read-only bind validation: do not consume Repository credentials or open
    /// session resources during restore preflight. Providers must opt in with
    /// current usable-checkout validation to support non-active attachments.
    fn preflight_bind_working_directory(
        &self,
        working_directory_id: &str,
        _relative_cwd: Option<&str>,
    ) -> Result<(), WorkingDirectoryDiagnostic> {
        let current = self.working_directory_status(working_directory_id)?;
        if current.summary.status != WorkingDirectoryStatusKind::Active {
            return Err(WorkingDirectoryDiagnostic::new(
                WorkdirManagementReason::NotActive,
                "Persisted Workdir is not active and its provider cannot validate recovery binding",
            ));
        }
        Ok(())
    }

    fn list_working_directories(
        &self,
    ) -> Result<Vec<WorkingDirectoryStatus>, WorkingDirectoryDiagnostic>;

    fn working_directory_status(
        &self,
        working_directory_id: &str,
    ) -> Result<WorkingDirectoryStatus, WorkingDirectoryDiagnostic>;

    fn cleanup_working_directory(
        &self,
        working_directory_id: &str,
    ) -> Result<WorkingDirectoryStatus, WorkingDirectoryDiagnostic>;

    fn discard_partial_working_directory(
        &self,
        _working_directory_id: &str,
    ) -> Result<WorkingDirectoryStatus, WorkingDirectoryDiagnostic> {
        Err(WorkingDirectoryDiagnostic::new(
            WorkdirManagementReason::CleanupChangesUnknown,
            "This materializer does not support explicit partial discard",
        ))
    }

    fn cleanup(&self, binding: &WorkingDirectoryBinding) -> Result<(), WorkingDirectoryDiagnostic>;
}

fn binding_paths_are_available(binding: &WorkingDirectoryBinding) -> bool {
    workdir_root_is_available(binding.root())
}

fn workdir_root_is_available(path: &Path) -> bool {
    let Ok(root) = path.canonicalize() else {
        return false;
    };
    if !root.is_dir() {
        return false;
    }
    root.join(".git").is_dir()
}

fn binding_current_commit(
    binding: &WorkingDirectoryBinding,
) -> (Option<String>, Option<String>, Option<String>) {
    let current_ref = git_stdout(binding.root(), ["rev-parse", "HEAD"])
        .ok()
        .filter(|value| !value.is_empty());
    if current_ref.is_none() {
        return (None, None, None);
    }
    let current_selector = git_stdout(
        binding.root(),
        ["symbolic-ref", "--short", "--quiet", "HEAD"],
    )
    .ok()
    .filter(|value| !value.is_empty());
    let current_tree = git_stdout(binding.root(), ["rev-parse", "HEAD^{tree}"])
        .ok()
        .filter(|value| !value.is_empty());
    (current_selector, current_ref, current_tree)
}

fn binding_cleanliness(binding: &WorkingDirectoryBinding) -> String {
    match git_stdout(binding.root(), ["status", "--porcelain"]) {
        Ok(output) if output.is_empty() => "clean".to_string(),
        Ok(_) => "dirty".to_string(),
        Err(_) => "unknown".to_string(),
    }
}

#[derive(Debug)]
struct PendingRepositoryAccessLease {
    lease_id: uuid::Uuid,
    access: RepositorySshMaterializationAccess,
}

#[derive(Debug, Default)]
struct RepositoryAccessExpiryState {
    pending: HashMap<String, PendingRepositoryAccessLease>,
    shutdown: bool,
}

#[derive(Debug)]
struct RepositoryAccessExpirySchedulerInner {
    state: Mutex<RepositoryAccessExpiryState>,
    wake: Condvar,
    worker_starts: AtomicUsize,
}

#[derive(Debug)]
struct RepositoryAccessExpirySchedulerLifecycle {
    inner: Arc<RepositoryAccessExpirySchedulerInner>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

#[derive(Clone, Debug)]
struct RepositoryAccessExpiryScheduler {
    inner: Arc<RepositoryAccessExpirySchedulerInner>,
    _lifecycle: Arc<RepositoryAccessExpirySchedulerLifecycle>,
}

impl RepositoryAccessExpiryScheduler {
    const MAX_WAIT: Duration = Duration::from_secs(60 * 60);

    fn new() -> Self {
        let inner = Arc::new(RepositoryAccessExpirySchedulerInner {
            state: Mutex::new(RepositoryAccessExpiryState::default()),
            wake: Condvar::new(),
            worker_starts: AtomicUsize::new(0),
        });
        let worker_inner = Arc::clone(&inner);
        let worker = std::thread::Builder::new()
            .name("repository-access-expiry".to_string())
            .spawn(move || Self::run(worker_inner))
            .expect("failed to spawn repository access expiry scheduler");
        inner.worker_starts.fetch_add(1, Ordering::Relaxed);
        let lifecycle = Arc::new(RepositoryAccessExpirySchedulerLifecycle {
            inner: Arc::clone(&inner),
            worker: Mutex::new(Some(worker)),
        });
        Self {
            inner,
            _lifecycle: lifecycle,
        }
    }

    fn store_pending(
        &self,
        working_directory_id: &str,
        access: RepositorySshMaterializationAccess,
    ) -> Result<uuid::Uuid, WorkingDirectoryDiagnostic> {
        let mut state = self.inner.state.lock().map_err(|_| {
            WorkingDirectoryDiagnostic::new(
                WorkdirManagementReason::RepositoryAccessUnavailable,
                "Runtime Repository access state is unavailable",
            )
        })?;
        if state.shutdown {
            return Err(WorkingDirectoryDiagnostic::new(
                WorkdirManagementReason::RepositoryAccessUnavailable,
                "Runtime Repository access state is shutting down",
            ));
        }
        let lease_id = uuid::Uuid::now_v7();
        state.pending.insert(
            working_directory_id.to_string(),
            PendingRepositoryAccessLease { lease_id, access },
        );
        drop(state);
        self.inner.wake.notify_one();
        Ok(lease_id)
    }

    fn pending(
        &self,
        working_directory_id: &str,
    ) -> Result<Option<RepositorySshMaterializationAccess>, WorkingDirectoryDiagnostic> {
        self.inner
            .state
            .lock()
            .map_err(|_| {
                WorkingDirectoryDiagnostic::new(
                    WorkdirManagementReason::RepositoryAccessUnavailable,
                    "Runtime Repository access state is unavailable",
                )
            })
            .map(|state| {
                state
                    .pending
                    .get(working_directory_id)
                    .map(|lease| lease.access.clone())
            })
    }

    fn take_pending(
        &self,
        working_directory_id: &str,
    ) -> Result<Option<RepositorySshMaterializationAccess>, WorkingDirectoryDiagnostic> {
        let mut state = self.inner.state.lock().map_err(|_| {
            WorkingDirectoryDiagnostic::new(
                WorkdirManagementReason::RepositoryAccessUnavailable,
                "Runtime Repository access state is unavailable",
            )
        })?;
        let access = state
            .pending
            .remove(working_directory_id)
            .map(|lease| lease.access);
        drop(state);
        self.inner.wake.notify_one();
        Ok(access)
    }

    fn remove_pending(&self, working_directory_id: &str) -> Result<(), WorkingDirectoryDiagnostic> {
        let mut state = self.inner.state.lock().map_err(|_| {
            WorkingDirectoryDiagnostic::new(
                WorkdirManagementReason::RepositoryAccessUnavailable,
                "Runtime Repository access state is unavailable",
            )
        })?;
        state.pending.remove(working_directory_id);
        drop(state);
        self.inner.wake.notify_one();
        Ok(())
    }

    fn next_expiry(state: &RepositoryAccessExpiryState) -> Option<(String, uuid::Uuid, u64)> {
        state
            .pending
            .iter()
            .map(|(working_directory_id, lease)| {
                (
                    working_directory_id.clone(),
                    lease.lease_id,
                    lease.access.expires_at_epoch_seconds,
                )
            })
            .min_by_key(|(_, _, expires_at)| *expires_at)
    }

    fn expire_if_current(
        state: &mut RepositoryAccessExpiryState,
        working_directory_id: &str,
        lease_id: uuid::Uuid,
        now_epoch_seconds: u64,
    ) {
        let should_remove = state
            .pending
            .get(working_directory_id)
            .is_some_and(|lease| {
                lease.lease_id == lease_id
                    && lease.access.expires_at_epoch_seconds <= now_epoch_seconds
            });
        if should_remove {
            state.pending.remove(working_directory_id);
        }
    }

    fn run(inner: Arc<RepositoryAccessExpirySchedulerInner>) {
        loop {
            let mut state = match inner.state.lock() {
                Ok(state) => state,
                Err(_) => return,
            };
            loop {
                if state.shutdown {
                    return;
                }
                let Some((working_directory_id, lease_id, expires_at_epoch_seconds)) =
                    Self::next_expiry(&state)
                else {
                    state = match inner.wake.wait(state) {
                        Ok(state) => state,
                        Err(_) => return,
                    };
                    continue;
                };
                let now_epoch_seconds = repository_access_now_epoch_seconds();
                if expires_at_epoch_seconds > now_epoch_seconds {
                    let wait = Duration::from_secs(
                        (expires_at_epoch_seconds - now_epoch_seconds)
                            .min(Self::MAX_WAIT.as_secs()),
                    );
                    state = match inner.wake.wait_timeout(state, wait) {
                        Ok((state, _)) => state,
                        Err(_) => return,
                    };
                    continue;
                }
                Self::expire_if_current(
                    &mut state,
                    &working_directory_id,
                    lease_id,
                    now_epoch_seconds,
                );
                break;
            }
        }
    }

    #[cfg(test)]
    fn pending_lease_id(&self, working_directory_id: &str) -> Option<uuid::Uuid> {
        self.inner
            .state
            .lock()
            .ok()?
            .pending
            .get(working_directory_id)
            .map(|lease| lease.lease_id)
    }

    #[cfg(test)]
    fn expire_pending_for_test(
        &self,
        working_directory_id: &str,
        lease_id: uuid::Uuid,
        now_epoch_seconds: u64,
    ) {
        let Ok(mut state) = self.inner.state.lock() else {
            return;
        };
        Self::expire_if_current(
            &mut state,
            working_directory_id,
            lease_id,
            now_epoch_seconds,
        );
    }

    #[cfg(test)]
    fn pending_count(&self) -> usize {
        self.inner
            .state
            .lock()
            .map(|state| state.pending.len())
            .unwrap_or_default()
    }

    #[cfg(test)]
    fn worker_start_count(&self) -> usize {
        self.inner.worker_starts.load(Ordering::Relaxed)
    }
}

impl Drop for RepositoryAccessExpirySchedulerLifecycle {
    fn drop(&mut self) {
        {
            let mut state = match self.inner.state.lock() {
                Ok(state) => state,
                Err(poisoned) => poisoned.into_inner(),
            };
            state.shutdown = true;
            state.pending.clear();
        }
        self.inner.wake.notify_all();
        let worker = match self.worker.lock() {
            Ok(mut worker) => worker.take(),
            Err(mut poisoned) => poisoned.get_mut().take(),
        };
        if let Some(worker) = worker {
            let _ = worker.join();
        }
    }
}

fn repository_access_now_epoch_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[derive(Clone, Debug)]
pub struct RuntimeGitMaterializer {
    runtime_root: PathBuf,
    command_host: Arc<workdir::CommandHost>,
    repository_access: RepositoryAccessExpiryScheduler,
    occupancy: occupancy::Occupancy,
}

impl RuntimeGitMaterializer {
    fn remove_working_directory(
        &self,
        working_directory_id: &str,
        discard_partial: bool,
    ) -> Result<WorkingDirectoryStatus, WorkingDirectoryDiagnostic> {
        validate_working_directory_id(working_directory_id)?;
        let _cleanup_lease = self.occupancy.acquire_cleanup(working_directory_id)?;
        let status = cleanup::remove(self, working_directory_id, discard_partial)?;
        self.occupancy.invalidate_generation(working_directory_id);
        Ok(status)
    }

    pub fn new(runtime_root: impl Into<PathBuf>) -> Self {
        Self {
            runtime_root: runtime_root.into(),
            command_host: Arc::new(workdir::CommandHost::default()),
            repository_access: RepositoryAccessExpiryScheduler::new(),
            occupancy: occupancy::Occupancy::default(),
        }
    }

    pub fn with_command_host(mut self, host: Arc<workdir::CommandHost>) -> Self {
        self.command_host = host;
        self
    }

    pub fn runtime_root(&self) -> &Path {
        &self.runtime_root
    }

    fn working_directory_id(_worker_ref: &WorkerRef, repository_id: &str) -> String {
        next_working_directory_id(repository_id)
    }

    fn working_directory_root(&self, working_directory_id: &str) -> PathBuf {
        self.runtime_root.join(working_directory_id)
    }

    fn corrupted_status(&self, working_directory_id: &str) -> WorkingDirectoryStatus {
        WorkingDirectoryStatus {
            summary: WorkingDirectorySummary {
                working_directory_id: working_directory_id.to_string(),
                display_name: None,
                repository_id: "unknown".to_string(),
                creation_selector: None,
                creation_ref: None,
                creation_tree: None,
                current_selector: None,
                current_ref: None,
                current_tree: None,
                observed_at_epoch_seconds: None,
                materializer_kind: MaterializerKind::RuntimeGitClone,
                cleanup_target: Some(WorkingDirectoryCleanupTarget {
                    kind: "runtime_git_clone".to_string(),
                    working_directory_id: working_directory_id.to_string(),
                    repository_id: "unknown".to_string(),
                }),
                status: WorkingDirectoryStatusKind::Corrupted,
                cleanliness: Some("unknown".to_string()),
                occupied_by: None,
            },
        }
    }

    fn write_record(
        &self,
        binding: &WorkingDirectoryBinding,
    ) -> Result<(), WorkingDirectoryDiagnostic> {
        let record = WorkingDirectoryMaterializationRecord {
            working_directory: binding.working_directory.clone(),
            root: binding.root.clone(),
        };
        let path = binding.working_directory_root.join(MATERIALIZATION_RECORD);
        let raw = serde_json::to_vec_pretty(&record).map_err(|error| {
            WorkingDirectoryDiagnostic::new(
                WorkdirManagementReason::RecordSerializeFailed,
                format!("failed to serialize working directory record: {error}"),
            )
        })?;
        fs::write(&path, raw).map_err(|_| {
            WorkingDirectoryDiagnostic::new(WorkdirManagementReason::RecordWriteFailed,
                "failed to write working directory record; backend-private path details were omitted",
            )
        })
    }

    fn checked_binding(
        &self,
        working_directory_id: &str,
        relative_cwd: Option<&str>,
    ) -> Result<WorkingDirectoryBinding, WorkingDirectoryDiagnostic> {
        validate_working_directory_id(working_directory_id)?;
        let binding = self.read_binding(working_directory_id)?;
        if !matches!(
            binding.working_directory.status,
            WorkingDirectoryStatusKind::Active | WorkingDirectoryStatusKind::CleanupPending
        ) {
            return Err(WorkingDirectoryDiagnostic::new(
                WorkdirManagementReason::NotActive,
                "working directory working_directory is not active",
            ));
        }
        if binding.working_directory.status == WorkingDirectoryStatusKind::CleanupPending {
            cleanup::validate_recovery_binding(self, working_directory_id, &binding)?;
        }
        let cwd = validate_relative_cwd(binding.root(), relative_cwd)?;
        Ok(WorkingDirectoryBinding { cwd, ..binding })
    }

    fn read_binding(
        &self,
        working_directory_id: &str,
    ) -> Result<WorkingDirectoryBinding, WorkingDirectoryDiagnostic> {
        // Frozen evidence normalization can write the record. Keep it inside
        // use admission so observational reads cannot race physical cleanup.
        let _use_lease = self.occupancy.acquire_use(working_directory_id)?;
        self.read_binding_record(working_directory_id)
    }

    fn read_binding_record(
        &self,
        working_directory_id: &str,
    ) -> Result<WorkingDirectoryBinding, WorkingDirectoryDiagnostic> {
        let generation = self.occupancy.generation(working_directory_id);
        let _record = generation.lock_record();
        self.read_binding_record_inner(working_directory_id, true)
    }

    fn read_binding_record_inner(
        &self,
        working_directory_id: &str,
        normalize: bool,
    ) -> Result<WorkingDirectoryBinding, WorkingDirectoryDiagnostic> {
        let working_directory_root = self.working_directory_root(working_directory_id);
        let path = working_directory_root.join(MATERIALIZATION_RECORD);
        let raw = fs::read(&path).map_err(|_| {
            WorkingDirectoryDiagnostic::new(
                WorkdirManagementReason::NotFound,
                "working directory working_directory was not found",
            )
        })?;
        let record: WorkingDirectoryMaterializationRecord = serde_json::from_slice(&raw).map_err(|_| {
            WorkingDirectoryDiagnostic::new(WorkdirManagementReason::RecordInvalid,
                "working directory working_directory record is invalid; backend-private path details were omitted",
            )
        })?;
        let binding = WorkingDirectoryBinding {
            working_directory: record.working_directory,
            root: record.root.clone(),
            cwd: record.root,
            working_directory_root,
            command_environment: BTreeMap::new(),
            command_host: self.command_host.clone(),
            session_resources: Vec::new(),
            occupancy: self.occupancy.clone(),
            occupancy_id: working_directory_id.to_string(),
            generation: self.occupancy.generation(&working_directory_id),
        };
        let canonical = serde_json::to_vec_pretty(&WorkingDirectoryMaterializationRecord {
            working_directory: binding.working_directory.clone(),
            root: binding.root.clone(),
        })
        .map_err(|_| {
            WorkingDirectoryDiagnostic::new(
                WorkdirManagementReason::RecordInvalid,
                "materialization evidence is invalid",
            )
        })?;
        if normalize && canonical != raw {
            let temporary = path.with_extension(format!("migration-{}.tmp", uuid::Uuid::now_v7()));
            let result = (|| -> std::io::Result<()> {
                let mut file = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&temporary)?;
                file.write_all(&canonical)?;
                file.sync_all()?;
                fs::rename(&temporary, &path)?;
                fs::File::open(&binding.working_directory_root)?.sync_all()?;
                Ok(())
            })();
            if result.is_err() {
                let _ = fs::remove_file(&temporary);
                return Err(WorkingDirectoryDiagnostic::new(
                    WorkdirManagementReason::RecordWriteFailed,
                    "materialization evidence migration could not be committed",
                ));
            }
        }
        Ok(binding)
    }

    fn store_repository_access(
        &self,
        working_directory_id: &str,
        ssh: &RepositorySshMaterializationAccess,
    ) -> Result<(), WorkingDirectoryDiagnostic> {
        validate_ssh_materialization_access(ssh)?;
        self.repository_access
            .store_pending(working_directory_id, ssh.clone())?;
        Ok(())
    }

    fn bind_repository_access(
        &self,
        working_directory_id: &str,
        mut binding: WorkingDirectoryBinding,
    ) -> Result<WorkingDirectoryBinding, WorkingDirectoryDiagnostic> {
        let access = self.repository_access.take_pending(working_directory_id)?;
        let Some(access) = access else {
            if binding
                .working_directory
                .evidence
                .repository_access_required
            {
                return Err(WorkingDirectoryDiagnostic::new(
                    WorkdirManagementReason::RemoteRepositoryAccessRequired,
                    "SSH Repository access must be reacquired before opening the Workdir session",
                ));
            }
            return Ok(binding);
        };
        validate_ssh_materialization_access(&access)?;
        apply_repository_access_policy(binding.root(), access.access)?;
        let command_access = Arc::new(RepositoryCommandAccess::prepare_ssh(
            &self.runtime_root,
            &format!("attachment-{working_directory_id}"),
            &binding.working_directory.repository_id,
            &access,
        )?);
        binding
            .command_environment
            .insert("SSH_AUTH_SOCK".to_string(), "/dev/null".to_string());
        binding.command_environment.insert(
            "GIT_SSH_COMMAND".to_string(),
            command_access.ssh_command.to_string_lossy().to_string(),
        );
        binding.command_environment.insert(
            "YOI_REPOSITORY_ACCESS".to_string(),
            match access.access {
                server_api::RepositoryAccessMode::ReadOnly => "read_only",
                server_api::RepositoryAccessMode::ReadWrite => "read_write",
            }
            .to_string(),
        );
        // The expiry bounds one-shot delivery before binding. Once bound, the
        // brokered key stays Runtime-internal and is held by the Workdir session;
        // closing the session drops this resource and revokes access.
        binding.session_resources.push(command_access);
        Ok(binding)
    }

    fn validate_plain_http_source(
        request: &WorkingDirectoryRequest,
    ) -> Result<(), WorkingDirectoryDiagnostic> {
        if url::Url::parse(&request.repository.source.uri).is_ok_and(|url| url.scheme() == "http") {
            return Err(WorkingDirectoryDiagnostic::new(
                WorkdirManagementReason::RepositoryPlainHttpUnsupported,
                "plain HTTP Repository sources are not executable; register an HTTPS or SSH source instead",
            ));
        }
        Ok(())
    }

    fn validate_request(
        request: &WorkingDirectoryRequest,
    ) -> Result<(), WorkingDirectoryDiagnostic> {
        if !matches!(request.materializer, MaterializerKind::RuntimeGitClone) {
            return Err(WorkingDirectoryDiagnostic::new(
                WorkdirManagementReason::MaterializerUnsupported,
                "the requested working directory materializer is unsupported",
            ));
        }
        if request.repository.provider != "git" {
            return Err(WorkingDirectoryDiagnostic::new(
                WorkdirManagementReason::RepositoryProviderUnsupported,
                "the configured Repository provider is unsupported",
            ));
        }
        Self::validate_plain_http_source(request)?;
        if matches!(
            request.repository.source.kind,
            server_api::RepositorySourceKind::Https | server_api::RepositorySourceKind::Ssh
        ) {
            validate_remote_source_uri(request)?;
            let materialization = request.materialization.as_ref().ok_or_else(|| {
                WorkingDirectoryDiagnostic::new(WorkdirManagementReason::RepositoryMaterializationAuthorityRequired,
                    "remote Repository materialization requires Backend-authored operation authority",
                )
            })?;
            if materialization.workspace_id.trim().is_empty()
                || materialization.runtime_id.trim().is_empty()
                || materialization.operation_id.trim().is_empty()
                || materialization.config_projection_digest.trim().is_empty()
            {
                return Err(WorkingDirectoryDiagnostic::new(
                    WorkdirManagementReason::RepositoryMaterializationAuthorityInvalid,
                    "remote Repository materialization authority is invalid",
                ));
            }
        }
        match request.repository.source.kind {
            server_api::RepositorySourceKind::LocalPath
            | server_api::RepositorySourceKind::File
            | server_api::RepositorySourceKind::Https => {}
            server_api::RepositorySourceKind::Ssh => {
                let ssh = request
                    .materialization
                    .as_ref()
                    .and_then(|materialization| materialization.ssh.as_ref())
                    .ok_or_else(|| {
                        WorkingDirectoryDiagnostic::new(WorkdirManagementReason::RemoteRepositoryAccessRequired,
                            "SSH Repository materialization requires operation-scoped credential and host-trust authority",
                        )
                    })?;
                validate_ssh_materialization_access(ssh)?;
            }
            server_api::RepositorySourceKind::Invalid => {
                return Err(WorkingDirectoryDiagnostic::new(
                    WorkdirManagementReason::RepositorySourceInvalid,
                    "configured Repository source is invalid and cannot be materialized",
                ));
            }
        }
        validate_selector(request.repository.selector.as_deref().unwrap_or("HEAD"))
    }

    fn request_with_authorized_repository_access(
        &self,
        working_directory_id: &str,
        request: &WorkingDirectoryRequest,
    ) -> Result<WorkingDirectoryRequest, WorkingDirectoryDiagnostic> {
        let mut request = request.clone();
        if request.repository.provider != "git"
            || request.repository.source.kind != server_api::RepositorySourceKind::Ssh
        {
            return Ok(request);
        }
        if let Some(access) = request
            .materialization
            .as_ref()
            .and_then(|materialization| materialization.ssh.as_ref())
        {
            validate_ssh_materialization_access(access)?;
            validate_repository_access_binding(
                access,
                &request.repository.id,
                &request.repository.source_fingerprint,
                Some(request.repository.source.uri.as_str()),
            )?;
            return Ok(request);
        }
        let access = self
            .repository_access
            .pending(working_directory_id)?
            .ok_or_else(|| {
                WorkingDirectoryDiagnostic::new(WorkdirManagementReason::RemoteRepositoryAccessRequired,
                    "SSH Repository materialization requires pre-authorized credential and host-trust authority",
                )
            })?;
        validate_ssh_materialization_access(&access)?;
        validate_repository_access_binding(
            &access,
            &request.repository.id,
            &request.repository.source_fingerprint,
            Some(request.repository.source.uri.as_str()),
        )?;
        request
            .materialization
            .as_mut()
            .ok_or_else(|| {
                WorkingDirectoryDiagnostic::new(WorkdirManagementReason::RepositoryMaterializationAuthorityRequired,
                    "remote Repository materialization requires Backend-authored operation authority",
                )
            })?
            .ssh = Some(access);
        Ok(request)
    }

    fn materialize_with_working_directory_id(
        &self,
        working_directory_id: String,
        request: &WorkingDirectoryRequest,
    ) -> Result<WorkingDirectoryBinding, WorkingDirectoryDiagnostic> {
        validate_working_directory_id(&working_directory_id)?;
        let _creation_lease = self.occupancy.acquire_creation(&working_directory_id)?;
        Self::validate_plain_http_source(request)?;
        let request =
            self.request_with_authorized_repository_access(&working_directory_id, request)?;
        Self::validate_request(&request)?;
        let selector = request.repository.selector.as_deref().unwrap_or("HEAD");
        let working_directory_root = self.working_directory_root(&working_directory_id);
        let checkout_root = working_directory_root.join(CHECKOUT_DIR);
        if working_directory_root.symlink_metadata().is_ok() {
            return Err(WorkingDirectoryDiagnostic::new(
                WorkdirManagementReason::Exists,
                "working directory target already exists; cleanup or choose a new working_directory",
            ));
        }
        fs::create_dir_all(&self.runtime_root).map_err(|_| {
            WorkingDirectoryDiagnostic::new(
                WorkdirManagementReason::CreateFailed,
                "failed to create working directory storage",
            )
        })?;
        // Prepare fallible access before owning a root that must not be adopted
        // by a retry after failure.
        let access = RepositoryCommandAccess::prepare(&self.runtime_root, &request)?;
        // Atomically own this new root before any rollback can remove it. Do
        // not adopt an existing partial-cleanup directory or another creator's root.
        fs::create_dir(&working_directory_root).map_err(|_| {
            WorkingDirectoryDiagnostic::new(
                WorkdirManagementReason::CreateFailed,
                "failed to create working directory; backend-private path details were omitted",
            )
        })?;

        let mut clone = repository_git_command(&request, access.as_ref());
        clone
            .args([
                "clone",
                "--no-checkout",
                "--no-hardlinks",
                "--origin",
                "origin",
                "--",
            ])
            .arg(&request.repository.source.uri)
            .arg(&checkout_root);
        if let Err(error) =
            run_repository_git(clone, WorkdirManagementReason::RepositoryCloneFailed)
        {
            let _ = fs::remove_dir_all(&working_directory_root);
            return Err(error);
        }
        drop(access);
        if let Err(error) = validate_repository_limits(&checkout_root) {
            let _ = fs::remove_dir_all(&working_directory_root);
            return Err(error);
        }

        let resolved_commit = match resolve_cloned_commit(&checkout_root, selector) {
            Ok(commit) => commit,
            Err(error) => {
                let _ = fs::remove_dir_all(&working_directory_root);
                return Err(error);
            }
        };
        let mut checkout = isolated_git_command();
        checkout
            .arg("-C")
            .arg(&checkout_root)
            .args(["checkout", "--detach"])
            .arg(&resolved_commit)
            .arg("--");
        if let Err(error) =
            run_repository_git(checkout, WorkdirManagementReason::RepositoryCheckoutFailed)
        {
            let _ = fs::remove_dir_all(&working_directory_root);
            return Err(error);
        }
        if let Some(ssh) = request
            .materialization
            .as_ref()
            .and_then(|materialization| materialization.ssh.as_ref())
            && let Err(error) = apply_repository_access_policy(&checkout_root, ssh.access)
        {
            let _ = fs::remove_dir_all(&working_directory_root);
            return Err(error);
        }
        let tree_spec = format!("{resolved_commit}^{{tree}}");
        let resolved_tree = git_stdout(&checkout_root, ["rev-parse", tree_spec.as_str()])
            .ok()
            .filter(|value| !value.is_empty());

        let context = request.materialization.as_ref();
        let working_directory = WorkingDirectory {
            id: working_directory_id.clone(),
            display_name: request.display_name.clone(),
            repository_id: request.repository.id.clone(),
            materializer_kind: MaterializerKind::RuntimeGitClone,
            evidence: WorkingDirectoryEvidence {
                repository_id: request.repository.id.clone(),
                requested_selector: request
                    .repository
                    .selector
                    .as_ref()
                    .map(|selector| selector.as_ref().to_string()),
                resolved_commit,
                resolved_tree,
                materializer_kind: MaterializerKind::RuntimeGitClone,
                repository_access_required: request.repository.source.kind
                    == server_api::RepositorySourceKind::Ssh,
                repository_source_fingerprint: Some(request.repository.source_fingerprint.clone()),
                operation_id: context.map(|value| value.operation_id.clone()),
                public_key_fingerprint: context
                    .and_then(|value| value.ssh.as_ref())
                    .and_then(|value| value.credential_candidates.first())
                    .map(|candidate| candidate.public_key_fingerprint.clone()),
                host_key_fingerprint: context
                    .and_then(|value| value.ssh.as_ref())
                    .map(|value| value.host_key_fingerprint.clone()),
            },
            cleanup_target: WorkingDirectoryCleanupTarget {
                kind: "runtime_git_clone".to_string(),
                working_directory_id: working_directory_id.clone(),
                repository_id: request.repository.id.clone(),
            },
            status: WorkingDirectoryStatusKind::Active,
        };
        let binding = WorkingDirectoryBinding {
            working_directory,
            root: checkout_root.clone(),
            cwd: checkout_root.clone(),
            working_directory_root: working_directory_root.clone(),
            command_environment: BTreeMap::new(),
            command_host: self.command_host.clone(),
            session_resources: Vec::new(),
            occupancy: self.occupancy.clone(),
            occupancy_id: working_directory_id.to_string(),
            generation: self.occupancy.generation(&working_directory_id),
        };
        if let Err(error) = self.write_record(&binding) {
            let _ = fs::remove_dir_all(&working_directory_root);
            return Err(error);
        }
        if let Some(ssh) = request
            .materialization
            .as_ref()
            .and_then(|materialization| materialization.ssh.as_ref())
            && let Err(error) = self.store_repository_access(&working_directory_id, ssh)
        {
            let _ = fs::remove_dir_all(&working_directory_root);
            return Err(error);
        }
        Ok(binding)
    }
}

impl WorkingDirectoryMaterializer for RuntimeGitMaterializer {
    fn publish_repository_source(
        &self,
        request: &crate::catalog::RepositoryPublicationRequest,
    ) -> Result<crate::catalog::RepositoryPublicationResult, WorkingDirectoryDiagnostic> {
        self.publish_fixed_source(request)
    }
    fn materialize(
        &self,
        worker_ref: &WorkerRef,
        request: &WorkingDirectoryRequest,
    ) -> Result<WorkingDirectoryBinding, WorkingDirectoryDiagnostic> {
        let working_directory_id = request
            .backend_workdir_id
            .clone()
            .unwrap_or_else(|| Self::working_directory_id(worker_ref, &request.repository.id));
        self.materialize_with_working_directory_id(working_directory_id, request)
    }

    fn create(
        &self,
        request: &WorkingDirectoryRequest,
    ) -> Result<WorkingDirectoryBinding, WorkingDirectoryDiagnostic> {
        let working_directory_id = request
            .backend_workdir_id
            .clone()
            .unwrap_or_else(|| next_working_directory_id(&request.repository.id));
        self.materialize_with_working_directory_id(working_directory_id, request)
    }

    fn authorize_repository_access(
        &self,
        request: &WorkingDirectoryRepositoryAccessRequest,
    ) -> Result<(), WorkingDirectoryDiagnostic> {
        validate_working_directory_id(&request.working_directory_id)?;
        let _use_lease = self.occupancy.acquire_use(&request.working_directory_id)?;
        let ssh = request.materialization.ssh.as_ref().ok_or_else(|| {
            WorkingDirectoryDiagnostic::new(
                WorkdirManagementReason::RemoteRepositoryAccessRequired,
                "SSH Repository access authority is required",
            )
        })?;
        validate_ssh_materialization_access(ssh)?;
        let generation = self.occupancy.generation(&request.working_directory_id);
        let _record = generation.lock_record();
        let mut binding = match self.read_binding_record_inner(&request.working_directory_id, true)
        {
            Ok(binding) => binding,
            Err(error) if error.code == "working_directory_not_found" => {
                return self.store_repository_access(&request.working_directory_id, ssh);
            }
            Err(error) => return Err(error),
        };
        if !binding
            .working_directory
            .evidence
            .repository_access_required
        {
            return Err(WorkingDirectoryDiagnostic::new(
                WorkdirManagementReason::RepositoryAccessNotApplicable,
                "Workdir is not backed by an SSH Repository",
            ));
        }
        validate_repository_access_binding(
            ssh,
            &binding.working_directory.evidence.repository_id,
            binding
                .working_directory
                .evidence
                .repository_source_fingerprint
                .as_deref()
                .unwrap_or_default(),
            None,
        )?;
        binding.working_directory.evidence.operation_id =
            Some(request.materialization.operation_id.clone());
        binding.working_directory.evidence.public_key_fingerprint = Some(
            ssh.credential_candidates
                .first()
                .expect("validated SSH credential candidate")
                .public_key_fingerprint
                .clone(),
        );
        binding.working_directory.evidence.host_key_fingerprint =
            Some(ssh.host_key_fingerprint.clone());
        self.write_record(&binding)?;
        self.store_repository_access(&request.working_directory_id, ssh)
    }

    fn observe_repository_ref(
        &self,
        request: &RepositoryRefObservationRequest,
    ) -> Result<RepositoryRefObservation, WorkingDirectoryDiagnostic> {
        let selector = request.selector.trim();
        validate_exact_branch_selector(selector)?;

        let working_request = WorkingDirectoryRequest {
            repository: request.repository.clone(),
            display_name: None,
            materializer: MaterializerKind::RuntimeGitClone,
            backend_workdir_id: None,
            materialization: request.materialization.clone(),
        };
        Self::validate_request(&working_request)?;
        let access = RepositoryCommandAccess::prepare(&self.runtime_root, &working_request)?;
        let mut command = repository_git_command(&working_request, access.as_ref());
        command.args([
            "ls-remote",
            "--exit-code",
            "--refs",
            request.repository.source.uri.as_str(),
            selector,
        ]);
        let output = run_repository_git_stdout(command, request.repository.source.kind)?;
        let mut lines = output.lines();
        let line = lines.next().ok_or_else(|| {
            WorkingDirectoryDiagnostic::new(
                WorkdirManagementReason::RefNotFound,
                "Repository provider did not return the requested ref",
            )
        })?;
        if lines.next().is_some() {
            return Err(WorkingDirectoryDiagnostic::new(
                WorkdirManagementReason::RefResponseInvalid,
                "Repository provider returned an ambiguous ref observation",
            ));
        }
        let (resolved_ref, observed_selector) = line.split_once('\t').ok_or_else(|| {
            WorkingDirectoryDiagnostic::new(
                WorkdirManagementReason::RefResponseInvalid,
                "Repository provider returned an invalid ref observation",
            )
        })?;
        if observed_selector != selector
            || !matches!(resolved_ref.len(), 40 | 64)
            || !resolved_ref.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err(WorkingDirectoryDiagnostic::new(
                WorkdirManagementReason::RefResponseInvalid,
                "Repository provider returned an invalid ref observation",
            ));
        }

        let contained_commit = match &request.required_ancestor {
            Some(ancestor)
                if self.verify_provider_ancestor(
                    &working_request,
                    access.as_ref(),
                    selector,
                    resolved_ref,
                    ancestor,
                )? =>
            {
                Some(ancestor.clone())
            }
            _ => None,
        };
        Ok(RepositoryRefObservation {
            repository_id: request.repository.id.clone(),
            source_fingerprint: request.repository.source_fingerprint.clone(),
            selector: selector.to_string(),
            resolved_ref: resolved_ref.to_ascii_lowercase(),
            contained_commit,
            observed_at_epoch_seconds: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
        })
    }

    fn bind_working_directory(
        &self,
        working_directory_id: &str,
        relative_cwd: Option<&str>,
    ) -> Result<WorkingDirectoryBinding, WorkingDirectoryDiagnostic> {
        validate_working_directory_id(working_directory_id)?;
        let _use_lease = self.occupancy.acquire_use(working_directory_id)?;
        let binding = self.checked_binding(working_directory_id, relative_cwd)?;
        self.bind_repository_access(working_directory_id, binding)
    }

    fn bind_working_directory_for_observation(
        &self,
        id: &str,
    ) -> Result<WorkingDirectoryObservation, workdir::WorkdirError> {
        let observe = || -> Result<WorkingDirectoryObservation, WorkingDirectoryDiagnostic> {
            validate_working_directory_id(id)?;
            let lease = self.occupancy.acquire_use(id)?;
            // No canonical-record rewrite, Git invocation, SSH access rebinding,
            // saved session resources or attachment activation for an observation.
            let binding = self.read_binding_record_inner(id, false)?;
            cleanup::validate_binding(self, id, &binding)?;
            if !matches!(
                binding.working_directory.status,
                WorkingDirectoryStatusKind::Active | WorkingDirectoryStatusKind::CleanupPending
            ) {
                return Err(WorkingDirectoryDiagnostic::new(
                    WorkdirManagementReason::NotActive,
                    "Workdir materialization is not available for observation",
                ));
            }
            if !binding_paths_are_available(&binding) {
                return Err(WorkingDirectoryDiagnostic::new(
                    WorkdirManagementReason::NotFound,
                    "Workdir materialization is unavailable",
                ));
            }
            Ok(WorkingDirectoryObservation {
                root: binding.root,
                lease: Arc::new(lease),
            })
        };
        observe().map_err(workdir_observation_error)
    }

    fn preflight_bind_working_directory(
        &self,
        working_directory_id: &str,
        relative_cwd: Option<&str>,
    ) -> Result<(), WorkingDirectoryDiagnostic> {
        self.checked_binding(working_directory_id, relative_cwd)
            .map(|_| ())
    }

    fn list_working_directories(
        &self,
    ) -> Result<Vec<WorkingDirectoryStatus>, WorkingDirectoryDiagnostic> {
        let entries = match fs::read_dir(&self.runtime_root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(_) => {
                return Err(WorkingDirectoryDiagnostic::new(
                    WorkdirManagementReason::ListFailed,
                    "failed to list working directory working_directories; backend-private path details were omitted",
                ));
            }
        };
        let mut statuses = Vec::new();
        for entry in entries.flatten() {
            let file_type = match entry.file_type() {
                Ok(file_type) => file_type,
                Err(_) => continue,
            };
            if !file_type.is_dir() {
                continue;
            }
            let working_directory_id = entry.file_name().to_string_lossy().to_string();
            if working_directory_id.starts_with('.')
                || validate_working_directory_id(&working_directory_id).is_err()
            {
                continue;
            }
            match self.read_binding(&working_directory_id) {
                Ok(binding) => statuses.push(binding.management_status()),
                Err(_) => statuses.push(self.corrupted_status(&working_directory_id)),
            }
        }
        statuses.sort_by(|left, right| {
            left.summary
                .working_directory_id
                .cmp(&right.summary.working_directory_id)
        });
        Ok(statuses)
    }

    fn working_directory_status(
        &self,
        working_directory_id: &str,
    ) -> Result<WorkingDirectoryStatus, WorkingDirectoryDiagnostic> {
        validate_working_directory_id(working_directory_id)?;
        let working_directory_root = self.working_directory_root(working_directory_id);
        match fs::symlink_metadata(&working_directory_root) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(WorkingDirectoryDiagnostic::new(
                    WorkdirManagementReason::NotFound,
                    "Runtime working directory was not found",
                ));
            }
            Err(error) => {
                return Err(cleanup::os_failure(
                    working_directory_id,
                    "lookup_cleanup_root",
                    error,
                ));
            }
        }
        match self.read_binding(working_directory_id) {
            Ok(binding) => Ok(binding.management_status()),
            Err(_) => Ok(self.corrupted_status(working_directory_id)),
        }
    }

    fn cleanup_working_directory(
        &self,
        working_directory_id: &str,
    ) -> Result<WorkingDirectoryStatus, WorkingDirectoryDiagnostic> {
        self.remove_working_directory(working_directory_id, false)
    }

    fn discard_partial_working_directory(
        &self,
        working_directory_id: &str,
    ) -> Result<WorkingDirectoryStatus, WorkingDirectoryDiagnostic> {
        self.remove_working_directory(working_directory_id, true)
    }

    fn cleanup(&self, binding: &WorkingDirectoryBinding) -> Result<(), WorkingDirectoryDiagnostic> {
        // Reload current authority rather than trusting a stale in-memory binding.
        self.cleanup_working_directory(&binding.working_directory.id)
            .map(|_| ())
    }
}

#[derive(Debug)]
struct RepositorySshAgent {
    root: PathBuf,
    socket: PathBuf,
    child: Mutex<Option<std::process::Child>>,
}

impl RepositorySshAgent {
    fn start(
        runtime_root: &Path,
        working_directory_id: &str,
        access: &RepositorySshMaterializationAccess,
    ) -> Result<Self, WorkingDirectoryDiagnostic> {
        let mut digest = Sha256::new();
        digest.update(working_directory_id.as_bytes());
        digest.update([0]);
        digest.update(next_working_directory_id("agent").as_bytes());
        let agent_id = digest
            .finalize()
            .iter()
            .take(8)
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        let root = runtime_root.join(".repository-agents").join(agent_id);
        fs::create_dir_all(&root).map_err(|_| {
            WorkingDirectoryDiagnostic::new(
                WorkdirManagementReason::RepositoryAgentFailed,
                "Runtime-managed Repository SSH agent could not be created",
            )
        })?;
        set_directory_owner_only(&root)?;
        let socket = root.join("agent.sock");
        let mut child = Command::new("ssh-agent")
            .args(["-D", "-a"])
            .arg(&socket)
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| {
                WorkingDirectoryDiagnostic::new(
                    WorkdirManagementReason::RepositoryAgentUnavailable,
                    "Runtime-managed Repository SSH agent is unavailable",
                )
            })?;
        let started = Instant::now();
        loop {
            if socket.exists() {
                break;
            }
            if matches!(child.try_wait(), Ok(Some(_)) | Err(_))
                || started.elapsed() >= Duration::from_secs(2)
            {
                let _ = child.kill();
                let _ = child.wait();
                let _ = fs::remove_dir_all(&root);
                return Err(WorkingDirectoryDiagnostic::new(
                    WorkdirManagementReason::RepositoryAgentFailed,
                    "Runtime-managed Repository SSH agent could not be started",
                ));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let agent = Self {
            root,
            socket,
            child: Mutex::new(Some(child)),
        };
        for candidate in &access.credential_candidates {
            let mut add = match Command::new("ssh-add")
                .arg("-")
                .env("SSH_AUTH_SOCK", &agent.socket)
                .env("SSH_ASKPASS", "/bin/false")
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                Ok(add) => add,
                Err(_) => {
                    drop(agent);
                    return Err(WorkingDirectoryDiagnostic::new(
                        WorkdirManagementReason::RepositoryAgentUnavailable,
                        "Runtime-managed Repository SSH agent is unavailable",
                    ));
                }
            };
            let write_result = add.stdin.as_mut().map_or_else(
                || Err(std::io::Error::other("ssh-add stdin unavailable")),
                |stdin| stdin.write_all(candidate.private_key.expose().as_bytes()),
            );
            let status = add.wait();
            if write_result.is_err() || !matches!(status, Ok(status) if status.success()) {
                drop(agent);
                return Err(WorkingDirectoryDiagnostic::new(
                    WorkdirManagementReason::RepositoryAgentFailed,
                    "Runtime-managed Repository SSH agent rejected credential material",
                ));
            }
        }
        Ok(agent)
    }

    fn stop(&self) {
        if let Ok(mut child) = self.child.lock()
            && let Some(mut child) = child.take()
        {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

impl Drop for RepositorySshAgent {
    fn drop(&mut self) {
        self.stop();
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(tag = "channel", rename_all = "snake_case")]
enum RepositorySshBrokerHeader {
    Data {
        request_id: String,
        args: Vec<String>,
    },
    Stderr {
        request_id: String,
    },
    Status {
        request_id: String,
    },
}

#[derive(Default)]
struct PendingRepositorySshRequest {
    created_at: Option<Instant>,
    args: Option<Vec<String>>,
    data: Option<UnixStream>,
    stderr: Option<UnixStream>,
    status: Option<UnixStream>,
}

impl std::fmt::Debug for PendingRepositorySshRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PendingRepositorySshRequest")
            .field("args", &self.args)
            .field("data_ready", &self.data.is_some())
            .field("stderr_ready", &self.stderr.is_some())
            .field("status_ready", &self.status.is_some())
            .finish()
    }
}

#[derive(Debug)]
struct RepositorySshBroker {
    socket: PathBuf,
    stopped: Arc<AtomicBool>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl RepositorySshBroker {
    fn start(
        root: &Path,
        agent: Arc<RepositorySshAgent>,
        known_hosts: PathBuf,
        policy: RepositorySshCommandPolicy,
    ) -> Result<Self, WorkingDirectoryDiagnostic> {
        let socket = root.join("b.sock");
        let listener = UnixListener::bind(&socket).map_err(|_| {
            WorkingDirectoryDiagnostic::new(
                WorkdirManagementReason::RepositoryAccessSetupFailed,
                "Repository SSH broker could not be prepared",
            )
        })?;
        listener.set_nonblocking(true).map_err(|_| {
            WorkingDirectoryDiagnostic::new(
                WorkdirManagementReason::RepositoryAccessSetupFailed,
                "Repository SSH broker could not be prepared",
            )
        })?;
        let stopped = Arc::new(AtomicBool::new(false));
        let broker_stopped = Arc::clone(&stopped);
        let thread = std::thread::spawn(move || {
            let mut pending = HashMap::<String, PendingRepositorySshRequest>::new();
            while !broker_stopped.load(Ordering::Acquire) {
                pending.retain(|_, request| {
                    request
                        .created_at
                        .is_some_and(|created_at| created_at.elapsed() < Duration::from_secs(5))
                });
                match listener.accept() {
                    Ok((stream, _)) => {
                        if let Some((request_id, request)) =
                            receive_repository_ssh_channel(stream, &mut pending)
                        {
                            let request_agent = Arc::clone(&agent);
                            let request_known_hosts = known_hosts.clone();
                            let request_policy = policy.clone();
                            std::thread::spawn(move || {
                                run_brokered_repository_ssh(
                                    request,
                                    &request_agent.socket,
                                    &request_known_hosts,
                                    &request_policy,
                                );
                            });
                            pending.remove(&request_id);
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        Ok(Self {
            socket,
            stopped,
            thread: Mutex::new(Some(thread)),
        })
    }

    fn stop(&self) {
        if self.stopped.swap(true, Ordering::AcqRel) {
            return;
        }
        let _ = UnixStream::connect(&self.socket);
        if let Ok(mut thread) = self.thread.lock()
            && let Some(thread) = thread.take()
        {
            let _ = thread.join();
        }
        let _ = fs::remove_file(&self.socket);
    }
}

impl Drop for RepositorySshBroker {
    fn drop(&mut self) {
        self.stop();
    }
}

fn receive_repository_ssh_channel(
    stream: UnixStream,
    pending: &mut HashMap<String, PendingRepositorySshRequest>,
) -> Option<(String, PendingRepositorySshRequest)> {
    let mut header = String::new();
    if BufReader::new(stream.try_clone().ok()?)
        .take(8_193)
        .read_line(&mut header)
        .ok()?
        == 0
        || header.len() > 8_192
    {
        return None;
    }
    let header: RepositorySshBrokerHeader = serde_json::from_str(header.trim_end()).ok()?;
    let request_id = match &header {
        RepositorySshBrokerHeader::Data { request_id, .. }
        | RepositorySshBrokerHeader::Stderr { request_id }
        | RepositorySshBrokerHeader::Status { request_id } => request_id.clone(),
    };
    if request_id.is_empty() || request_id.len() > 128 {
        return None;
    }
    if !pending.contains_key(&request_id) && pending.len() >= 16 {
        return None;
    }
    let request = pending.entry(request_id.clone()).or_default();
    request.created_at.get_or_insert_with(Instant::now);
    match header {
        RepositorySshBrokerHeader::Data { args, .. } => {
            request.args = Some(args);
            request.data = Some(stream);
        }
        RepositorySshBrokerHeader::Stderr { .. } => request.stderr = Some(stream),
        RepositorySshBrokerHeader::Status { .. } => request.status = Some(stream),
    }
    if request.args.is_some()
        && request.data.is_some()
        && request.stderr.is_some()
        && request.status.is_some()
    {
        pending
            .remove(&request_id)
            .map(|request| (request_id, request))
    } else {
        None
    }
}

fn run_brokered_repository_ssh(
    mut request: PendingRepositorySshRequest,
    agent_socket: &Path,
    known_hosts: &Path,
    policy: &RepositorySshCommandPolicy,
) {
    let args = request.args.take().unwrap_or_default();
    let mut data = request.data.take().expect("complete broker request data");
    let mut stderr_stream = request
        .stderr
        .take()
        .expect("complete broker request stderr");
    let mut status_stream = request
        .status
        .take()
        .expect("complete broker request status");
    let status = if !validate_repository_ssh_args(&args, policy) {
        tracing::warn!(
            target: "yoi::repository_access",
            event = "repository_ssh_broker_request_rejected",
            host = %policy.host,
            port = policy.port.unwrap_or(22),
            argument_count = args.len(),
            "Repository SSH broker rejected command arguments"
        );
        let _ = stderr_stream.write_all(b"Repository SSH operation denied\n");
        let _ = stderr_stream.shutdown(Shutdown::Write);
        let _ = data.shutdown(Shutdown::Both);
        126
    } else if args.iter().any(|argument| argument == "-G") {
        let _ = stderr_stream.shutdown(Shutdown::Write);
        let _ = data.shutdown(Shutdown::Both);
        0
    } else {
        tracing::info!(
            target: "yoi::repository_access",
            event = "repository_ssh_process_started",
            host = %policy.host,
            port = policy.port.unwrap_or(22),
            "starting brokered Repository SSH process"
        );
        let mut command = Command::new("ssh");
        command
            .args(["-F", "/dev/null"])
            .args(["-o", "BatchMode=yes"])
            .args([
                "-o",
                &format!("ConnectTimeout={REPOSITORY_SSH_CONNECT_TIMEOUT_SECONDS}"),
            ])
            .args(["-o", "ConnectionAttempts=1"])
            .args([
                "-o",
                &format!("ServerAliveInterval={REPOSITORY_SSH_SERVER_ALIVE_INTERVAL_SECONDS}"),
            ])
            .args([
                "-o",
                &format!("ServerAliveCountMax={REPOSITORY_SSH_SERVER_ALIVE_COUNT_MAX}"),
            ])
            .args(["-o", "IdentitiesOnly=no"])
            .args(["-o", "IdentityFile=/dev/null"])
            .args(["-o", "IdentityAgent=SSH_AUTH_SOCK"])
            .args(["-o", "StrictHostKeyChecking=yes"])
            .arg("-o")
            .arg(format!(
                "UserKnownHostsFile={}",
                known_hosts.to_string_lossy()
            ))
            .args(["-o", "ClearAllForwardings=yes"])
            .args(["-o", "PermitLocalCommand=no"])
            .args(&args)
            .env("SSH_AUTH_SOCK", agent_socket)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        match command.spawn() {
            Ok(mut child) => {
                let mut child_stdin = child.stdin.take().expect("piped ssh stdin");
                let mut input = data.try_clone().expect("clone broker data stream");
                let input_thread = std::thread::spawn(move || {
                    let _ = copy_streaming(&mut input, &mut child_stdin, "git_to_ssh");
                });
                let mut child_stdout = child.stdout.take().expect("piped ssh stdout");
                let output_thread = std::thread::spawn(move || {
                    let _ = copy_streaming(&mut child_stdout, &mut data, "ssh_to_git");
                    let _ = data.shutdown(Shutdown::Write);
                });
                let mut child_stderr = child.stderr.take().expect("piped ssh stderr");
                let error_thread = std::thread::spawn(move || {
                    let _ = std::io::copy(&mut child_stderr, &mut stderr_stream);
                    let _ = stderr_stream.shutdown(Shutdown::Write);
                });
                let status = child
                    .wait()
                    .ok()
                    .and_then(|status| status.code())
                    .unwrap_or(1);
                tracing::info!(
                    target: "yoi::repository_access",
                    event = "repository_ssh_process_completed",
                    host = %policy.host,
                    port = policy.port.unwrap_or(22),
                    exit_status = status,
                    "brokered Repository SSH process completed"
                );
                let _ = input_thread.join();
                let _ = output_thread.join();
                let _ = error_thread.join();
                status
            }
            Err(_) => 1,
        }
    };
    let _ = writeln!(status_stream, "{status}");
    let _ = status_stream.shutdown(Shutdown::Write);
}

#[derive(Clone, Debug)]
struct ParsedRepositorySshSource {
    host: String,
    username: Option<String>,
    port: Option<u16>,
    repository_path: String,
}

fn parse_repository_ssh_source(value: &str) -> Option<ParsedRepositorySshSource> {
    if let Ok(uri) = url::Url::parse(value) {
        if uri.scheme() != "ssh"
            || uri.password().is_some()
            || uri.query().is_some()
            || uri.fragment().is_some()
        {
            return None;
        }
        let host = uri.host_str()?.to_string();
        let username = (!uri.username().is_empty()).then(|| uri.username().to_string());
        if username
            .as_deref()
            .is_some_and(|username| !is_safe_ssh_destination(username))
            || uri.path().is_empty()
            || uri.path() == "/"
            || !is_safe_repository_path(uri.path())
        {
            return None;
        }
        return Some(ParsedRepositorySshSource {
            host,
            username,
            port: uri.port(),
            repository_path: uri.path().to_string(),
        });
    }

    if value.contains("://")
        || value.contains('?')
        || value.contains('#')
        || value.chars().any(char::is_whitespace)
    {
        return None;
    }
    let (identity, repository_path) = value.split_once(':')?;
    let (username, host) = identity.split_once('@')?;
    if username.is_empty()
        || host.is_empty()
        || repository_path.is_empty()
        || username.contains('@')
        || username.contains(':')
        || host.contains('@')
        || repository_path.starts_with('-')
        || !is_safe_ssh_destination(username)
        || !is_safe_ssh_destination(host)
        || !is_safe_repository_path(repository_path)
    {
        return None;
    }
    Some(ParsedRepositorySshSource {
        host: host.to_ascii_lowercase(),
        username: Some(username.to_string()),
        port: None,
        repository_path: repository_path.to_string(),
    })
}

#[derive(Clone, Debug)]
struct RepositorySshCommandPolicy {
    host: String,
    username: Option<String>,
    port: Option<u16>,
    repository_path: String,
    access: server_api::RepositoryAccessMode,
}

impl RepositorySshCommandPolicy {
    fn from_access(
        access: &RepositorySshMaterializationAccess,
    ) -> Result<Self, WorkingDirectoryDiagnostic> {
        let source = parse_repository_ssh_source(&access.repository_uri).ok_or_else(|| {
            WorkingDirectoryDiagnostic::new(
                WorkdirManagementReason::RepositoryAccessBindingMismatch,
                "Repository SSH access URI is invalid",
            )
        })?;
        Ok(Self {
            host: source.host,
            username: source.username,
            port: source.port,
            repository_path: source.repository_path,
            access: access.access,
        })
    }

    fn destination_matches(&self, destination: &str, login: Option<&str>) -> bool {
        let host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        match self.username.as_deref() {
            Some(username) => {
                (login.is_none() && destination == format!("{username}@{host}"))
                    || (login == Some(username) && destination == host)
            }
            None => login.is_none() && destination == host,
        }
    }
}

fn validate_repository_ssh_args(args: &[String], policy: &RepositorySshCommandPolicy) -> bool {
    let mut index = 0;
    let mut probe = false;
    let mut port = None;
    let mut login = None;
    let mut positional = Vec::new();
    while index < args.len() {
        match args[index].as_str() {
            "-G" => probe = true,
            "-4" | "-6" | "-v" | "-vv" | "-vvv" => {}
            "-p" => {
                if port.is_some() {
                    return false;
                }
                index += 1;
                let Some(value) = args.get(index).and_then(|value| value.parse::<u16>().ok())
                else {
                    return false;
                };
                port = Some(value);
            }
            "-l" => {
                if login.is_some() {
                    return false;
                }
                index += 1;
                let Some(value) = args
                    .get(index)
                    .filter(|value| is_safe_ssh_destination(value))
                else {
                    return false;
                };
                login = Some(value.as_str());
            }
            "-o" => {
                index += 1;
                if index >= args.len() || !is_safe_git_ssh_option(&args[index]) {
                    return false;
                }
            }
            option if option.starts_with("-o") => {
                if !is_safe_git_ssh_option(&option[2..]) {
                    return false;
                }
            }
            option if option.starts_with('-') => return false,
            value => positional.push(value),
        }
        index += 1;
    }
    if port != policy.port
        || positional.is_empty()
        || !policy.destination_matches(positional[0], login)
    {
        return false;
    }
    if probe {
        positional.len() == 1
    } else {
        positional.len() == 2 && repository_command_matches(positional[1], policy)
    }
}

fn is_safe_git_ssh_option(option: &str) -> bool {
    option == "SendEnv=GIT_PROTOCOL"
        || option
            .strip_prefix("SetEnv=GIT_PROTOCOL=")
            .is_some_and(|value| {
                !value.is_empty()
                    && value
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-'))
            })
}

fn is_safe_ssh_destination(value: &str) -> bool {
    !value.is_empty()
        && value.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(byte, b'.' | b'-' | b'_' | b'@' | b':' | b'[' | b']')
        })
}

fn is_safe_repository_path(path: &str) -> bool {
    !path.is_empty()
        && path.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(
                    byte,
                    b'/' | b'.' | b'-' | b'_' | b'@' | b':' | b'+' | b'~' | b' ' | b'%'
                )
        })
}

fn repository_command_matches(command: &str, policy: &RepositorySshCommandPolicy) -> bool {
    let (operation, argument) = if let Some(argument) = command.strip_prefix("git-upload-pack ") {
        ("upload-pack", argument)
    } else if let Some(argument) = command.strip_prefix("git-upload-archive ") {
        ("upload-archive", argument)
    } else if let Some(argument) = command.strip_prefix("git-receive-pack ") {
        ("receive-pack", argument)
    } else {
        return false;
    };
    if operation == "receive-pack" && policy.access != server_api::RepositoryAccessMode::ReadWrite {
        return false;
    }
    let argument = argument
        .strip_prefix('\'')
        .and_then(|argument| argument.strip_suffix('\''))
        .unwrap_or(argument);
    is_safe_repository_path(argument) && argument == policy.repository_path
}

pub fn run_repository_ssh_client(arguments: &[String]) -> Result<i32, String> {
    let (socket, ssh_args) = arguments
        .split_first()
        .ok_or_else(|| "Repository SSH broker socket is missing".to_string())?;
    let request_id = format!(
        "{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    );
    let mut data = connect_repository_ssh_broker_channel(
        socket,
        &RepositorySshBrokerHeader::Data {
            request_id: request_id.clone(),
            args: ssh_args.to_vec(),
        },
    )?;
    let mut stderr_stream = connect_repository_ssh_broker_channel(
        socket,
        &RepositorySshBrokerHeader::Stderr {
            request_id: request_id.clone(),
        },
    )?;
    let status_stream = connect_repository_ssh_broker_channel(
        socket,
        &RepositorySshBrokerHeader::Status { request_id },
    )?;
    let mut input = data
        .try_clone()
        .map_err(|_| "Repository SSH broker input failed".to_string())?;
    let input_thread = std::thread::spawn(move || {
        let _ = copy_streaming(&mut std::io::stdin(), &mut input, "git_to_broker");
        let _ = input.shutdown(Shutdown::Write);
    });
    let error_thread = std::thread::spawn(move || {
        let _ = std::io::copy(&mut stderr_stream, &mut std::io::stderr());
    });
    let mut stdout = std::io::stdout();
    copy_streaming(&mut data, &mut stdout, "broker_to_git")
        .map_err(|_| "Repository SSH broker output failed".to_string())?;
    complete_repository_ssh_client(data, input_thread, error_thread, status_stream)
}

fn copy_streaming<R: Read, W: Write>(
    reader: &mut R,
    writer: &mut W,
    direction: &'static str,
) -> std::io::Result<u64> {
    let mut copied = 0u64;
    let mut buffer = [0u8; 16 * 1024];
    loop {
        let read = match reader.read(&mut buffer) {
            Ok(0) => {
                tracing::info!(
                    target: "yoi::repository_access",
                    event = "repository_ssh_stream_completed",
                    direction,
                    bytes = copied,
                    "Repository SSH byte stream completed"
                );
                return Ok(copied);
            }
            Ok(read) => read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        if copied == 0 {
            tracing::info!(
                target: "yoi::repository_access",
                event = "repository_ssh_stream_first_chunk",
                direction,
                bytes = read,
                "Repository SSH byte stream received its first chunk"
            );
        }
        writer.write_all(&buffer[..read])?;
        writer.flush()?;
        copied = copied.saturating_add(read as u64);
    }
}

fn complete_repository_ssh_client(
    data: UnixStream,
    input_thread: std::thread::JoinHandle<()>,
    error_thread: std::thread::JoinHandle<()>,
    mut status_stream: UnixStream,
) -> Result<i32, String> {
    // The parent Git process keeps this client's stdin open until the client exits. Do not join
    // the stdin pump here: that would wait for Git while Git waits for the broker status. Closing
    // the data channel is enough to release the broker-side stdin pump.
    let _ = data.shutdown(Shutdown::Both);
    drop(input_thread);
    let _ = error_thread.join();
    let mut status = String::new();
    status_stream
        .read_to_string(&mut status)
        .map_err(|_| "Repository SSH broker status failed".to_string())?;
    status
        .trim()
        .parse::<i32>()
        .map_err(|_| "Repository SSH broker status was invalid".to_string())
}

fn connect_repository_ssh_broker_channel(
    socket: &str,
    header: &RepositorySshBrokerHeader,
) -> Result<UnixStream, String> {
    let mut stream = UnixStream::connect(socket)
        .map_err(|_| "Repository SSH broker is unavailable".to_string())?;
    serde_json::to_writer(&mut stream, header)
        .map_err(|_| "Repository SSH broker request failed".to_string())?;
    stream
        .write_all(b"\n")
        .map_err(|_| "Repository SSH broker request failed".to_string())?;
    Ok(stream)
}

fn repository_command_access_root(
    runtime_root: &Path,
    operation_id: &str,
    repository_id: &str,
) -> PathBuf {
    let mut digest = Sha256::new();
    digest.update(operation_id.as_bytes());
    digest.update([0]);
    digest.update(repository_id.as_bytes());
    digest.update([0]);
    digest.update(next_working_directory_id("access").as_bytes());
    let access_id = digest
        .finalize()
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    // Keep operation-scoped Unix socket paths below sockaddr_un::sun_path on deep runtime roots.
    runtime_root.join(REPOSITORY_ACCESS_DIR).join(access_id)
}

#[derive(Debug)]
struct RepositoryCommandAccess {
    root: PathBuf,
    ssh_command: PathBuf,
    agent: Arc<RepositorySshAgent>,
    ssh_broker: Option<RepositorySshBroker>,
}

impl RepositoryCommandAccess {
    fn prepare(
        runtime_root: &Path,
        request: &WorkingDirectoryRequest,
    ) -> Result<Option<Self>, WorkingDirectoryDiagnostic> {
        if request.repository.source.kind != server_api::RepositorySourceKind::Ssh {
            return Ok(None);
        }
        let Some(ssh) = request
            .materialization
            .as_ref()
            .and_then(|materialization| materialization.ssh.as_ref())
        else {
            return Ok(None);
        };
        let operation_id = request
            .materialization
            .as_ref()
            .map(|materialization| materialization.operation_id.as_str())
            .unwrap_or("operation");
        Ok(Some(Self::prepare_materialization_ssh(
            runtime_root,
            operation_id,
            &request.repository.id,
            ssh,
        )?))
    }

    fn prepare_materialization_ssh(
        runtime_root: &Path,
        operation_id: &str,
        repository_id: &str,
        ssh: &RepositorySshMaterializationAccess,
    ) -> Result<Self, WorkingDirectoryDiagnostic> {
        Self::prepare_fixed_ssh(runtime_root, operation_id, repository_id, ssh, false)
    }

    fn prepare_fixed_ssh(
        runtime_root: &Path,
        operation_id: &str,
        repository_id: &str,
        ssh: &RepositorySshMaterializationAccess,
        publication: bool,
    ) -> Result<Self, WorkingDirectoryDiagnostic> {
        validate_ssh_materialization_access(ssh)?;
        if publication && ssh.access != server_api::RepositoryAccessMode::ReadWrite {
            return Err(WorkingDirectoryDiagnostic::rejected(
                "repository_publication_access_denied",
                "Publication requires Repository write access",
            ));
        }
        let root = repository_command_access_root(runtime_root, operation_id, repository_id);
        fs::create_dir_all(&root).map_err(|_| {
            WorkingDirectoryDiagnostic::new(
                WorkdirManagementReason::RepositoryAccessSetupFailed,
                "operation-scoped Repository access could not be prepared",
            )
        })?;
        set_directory_owner_only(&root)?;
        let known_hosts = root.join("known_hosts");
        let ssh_command = root.join("ssh-command");
        write_owner_only(&known_hosts, ssh.known_hosts_entry.expose().as_bytes())?;
        let agent = Arc::new(RepositorySshAgent::start(runtime_root, operation_id, ssh)?);
        let policy = RepositorySshCommandPolicy::from_access(ssh)?;
        let destination = match policy.username.as_deref() {
            Some(username) => format!("{username}@{}", policy.host),
            None => policy.host.clone(),
        };
        let port = policy
            .port
            .map(|port| format!("-p {} ", shell_quote(&port.to_string())))
            .unwrap_or_default();
        let service = if publication {
            "git-receive-pack"
        } else {
            "git-upload-pack"
        };
        let remote_command = format!("{service} {}", shell_quote(&policy.repository_path));
        let script = format!(
            "#!/bin/sh\nfor arg in \"$@\"; do [ \"$arg\" = -G ] && exit 0; done\nexec ssh -F /dev/null -o BatchMode=yes -o ConnectTimeout={} -o ConnectionAttempts=1 -o ServerAliveInterval={} -o ServerAliveCountMax={} -o IdentitiesOnly=no -o IdentityFile=/dev/null -o GlobalKnownHostsFile=/dev/null -o StrictHostKeyChecking=yes -o UserKnownHostsFile={} -o ClearAllForwardings=yes -o PermitLocalCommand=no {}-- {} {}\n",
            REPOSITORY_SSH_CONNECT_TIMEOUT_SECONDS,
            REPOSITORY_SSH_SERVER_ALIVE_INTERVAL_SECONDS,
            REPOSITORY_SSH_SERVER_ALIVE_COUNT_MAX,
            shell_quote_path(&known_hosts)?,
            port,
            shell_quote(&destination),
            shell_quote(&remote_command),
        );
        write_owner_only(&ssh_command, script.as_bytes())?;
        set_file_owner_executable(&ssh_command)?;
        Ok(Self {
            root,
            ssh_command,
            agent,
            ssh_broker: None,
        })
    }

    fn prepare_ssh(
        runtime_root: &Path,
        operation_id: &str,
        repository_id: &str,
        ssh: &RepositorySshMaterializationAccess,
    ) -> Result<Self, WorkingDirectoryDiagnostic> {
        let root = repository_command_access_root(runtime_root, operation_id, repository_id);
        fs::create_dir_all(&root).map_err(|_| {
            WorkingDirectoryDiagnostic::new(
                WorkdirManagementReason::RepositoryAccessSetupFailed,
                "operation-scoped Repository access could not be prepared",
            )
        })?;
        set_directory_owner_only(&root)?;
        let known_hosts = root.join("known_hosts");
        let ssh_command = root.join("ssh-command");
        write_owner_only(&known_hosts, ssh.known_hosts_entry.expose().as_bytes())?;
        let agent = Arc::new(RepositorySshAgent::start(runtime_root, operation_id, ssh)?);
        let policy = RepositorySshCommandPolicy::from_access(ssh)?;
        let ssh_broker = Some(RepositorySshBroker::start(
            &root,
            Arc::clone(&agent),
            known_hosts.clone(),
            policy,
        )?);
        let broker = ssh_broker.as_ref().expect("Repository SSH broker");
        let executable = std::env::current_exe().map_err(|_| {
            WorkingDirectoryDiagnostic::new(
                WorkdirManagementReason::RepositoryAccessSetupFailed,
                "Repository SSH broker client could not be resolved",
            )
        })?;
        let script = format!(
            "#!/bin/sh\nexec {} __repository-ssh {} \"$@\"\n",
            shell_quote_path(&executable)?,
            shell_quote_path(&broker.socket)?,
        );
        write_owner_only(&ssh_command, script.as_bytes())?;
        set_file_owner_executable(&ssh_command)?;
        Ok(Self {
            root,
            ssh_command,
            agent,
            ssh_broker,
        })
    }

    fn stop(&self) {
        if let Some(broker) = self.ssh_broker.as_ref() {
            broker.stop();
        }
        self.agent.stop();
        let _ = fs::remove_dir_all(&self.root);
    }
}

impl Drop for RepositoryCommandAccess {
    fn drop(&mut self) {
        self.stop();
    }
}

fn validate_repository_access_binding(
    access: &RepositorySshMaterializationAccess,
    repository_id: &str,
    repository_source_fingerprint: &str,
    repository_uri: Option<&str>,
) -> Result<(), WorkingDirectoryDiagnostic> {
    if access.repository_id != repository_id
        || access.repository_source_fingerprint != repository_source_fingerprint
        || repository_uri.is_some_and(|repository_uri| access.repository_uri != repository_uri)
    {
        return Err(WorkingDirectoryDiagnostic::new(
            WorkdirManagementReason::RepositoryAccessBindingMismatch,
            "Repository SSH access authority does not match the requested Repository source",
        ));
    }
    Ok(())
}

fn validate_ssh_materialization_access(
    access: &RepositorySshMaterializationAccess,
) -> Result<(), WorkingDirectoryDiagnostic> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    if access.expires_at_epoch_seconds <= now {
        return Err(WorkingDirectoryDiagnostic::new(
            WorkdirManagementReason::RepositoryAccessExpired,
            "operation-scoped SSH credential and host-trust authority has expired",
        ));
    }
    if access.credential_candidates.is_empty()
        || access.credential_candidates.iter().any(|candidate| {
            candidate.credential_id.trim().is_empty()
                || candidate.public_key_fingerprint.trim().is_empty()
                || !candidate.private_key.expose().contains("PRIVATE KEY")
        })
        || access.host_trust_id.trim().is_empty()
        || access.host_key_fingerprint.trim().is_empty()
        || access.known_hosts_entry.expose().trim().is_empty()
    {
        return Err(WorkingDirectoryDiagnostic::new(
            WorkdirManagementReason::RemoteRepositoryAccessInvalid,
            "operation-scoped SSH credential or host-trust authority is invalid",
        ));
    }
    Ok(())
}

fn validate_remote_source_uri(
    request: &WorkingDirectoryRequest,
) -> Result<(), WorkingDirectoryDiagnostic> {
    if request.repository.source.kind == server_api::RepositorySourceKind::Ssh {
        let source =
            parse_repository_ssh_source(&request.repository.source.uri).ok_or_else(|| {
                WorkingDirectoryDiagnostic::new(
                    WorkdirManagementReason::RepositorySourceInvalid,
                    "remote Repository source URI is invalid",
                )
            })?;
        let access = request
            .materialization
            .as_ref()
            .and_then(|materialization| materialization.ssh.as_ref())
            .ok_or_else(|| {
                WorkingDirectoryDiagnostic::new(WorkdirManagementReason::RemoteRepositoryAccessRequired,
                    "SSH Repository materialization requires operation-scoped credential and host-trust authority",
                )
            })?;
        let known_host = if source.port.unwrap_or(22) == 22 {
            format!("{} ", source.host)
        } else {
            format!("[{}]:{} ", source.host, source.port.unwrap_or(22))
        };
        if !access.known_hosts_entry.expose().starts_with(&known_host) {
            return Err(WorkingDirectoryDiagnostic::new(
                WorkdirManagementReason::RemoteRepositoryHostTrustMismatch,
                "SSH Repository source does not match the operation-scoped host-trust authority",
            ));
        }
        return Ok(());
    }

    let url = url::Url::parse(&request.repository.source.uri).map_err(|_| {
        WorkingDirectoryDiagnostic::new(
            WorkdirManagementReason::RepositorySourceInvalid,
            "remote Repository source URI is invalid",
        )
    })?;
    if request.repository.source.kind != server_api::RepositorySourceKind::Https {
        return Ok(());
    }
    if url.scheme() != "https"
        || url.host_str().is_none()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || !url.username().is_empty()
    {
        return Err(WorkingDirectoryDiagnostic::new(
            WorkdirManagementReason::RepositorySourceInvalid,
            "remote Repository source URI is invalid or contains forbidden credentials",
        ));
    }
    Ok(())
}

fn validate_selector(selector: &str) -> Result<(), WorkingDirectoryDiagnostic> {
    let valid = !selector.is_empty()
        && selector.len() <= 512
        && !selector.starts_with('-')
        && !selector.ends_with('.')
        && !selector.contains("..")
        && !selector.contains("@{")
        && !selector.contains("//")
        && !selector.chars().any(|ch| {
            ch.is_control()
                || ch.is_whitespace()
                || matches!(ch, '~' | '^' | ':' | '?' | '*' | '[' | '\\')
        });
    if !valid {
        return Err(WorkingDirectoryDiagnostic::new(
            WorkdirManagementReason::RepositorySelectorInvalid,
            "configured Repository selector is invalid",
        ));
    }
    Ok(())
}

fn isolated_git_command() -> Command {
    let mut command = Command::new("git");
    command
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_ASKPASS", "/bin/false")
        .env("SSH_ASKPASS", "/bin/false")
        .env("LC_ALL", "C")
        .args([
            "-c",
            "credential.helper=",
            "-c",
            "core.askPass=/bin/false",
            "-c",
            "http.followRedirects=false",
            "-c",
            "protocol.ext.allow=never",
            "-c",
            "submodule.recurse=false",
        ]);
    command
}

fn repository_git_command(
    request: &WorkingDirectoryRequest,
    access: Option<&RepositoryCommandAccess>,
) -> Command {
    let mut command = isolated_git_command();
    let file_policy = if matches!(
        request.repository.source.kind,
        server_api::RepositorySourceKind::LocalPath | server_api::RepositorySourceKind::File
    ) {
        "always"
    } else {
        "never"
    };
    command.args(["-c", &format!("protocol.file.allow={file_policy}")]);
    if let Some(access) = access {
        command
            .env("GIT_SSH_COMMAND", &access.ssh_command)
            .env("SSH_AUTH_SOCK", &access.agent.socket);
    }
    command
}

fn validate_exact_branch_selector(selector: &str) -> Result<(), WorkingDirectoryDiagnostic> {
    validate_selector(selector).map_err(|_| {
        WorkingDirectoryDiagnostic::new(
            WorkdirManagementReason::RefSelectorInvalid,
            "Repository ref observation requires a valid exact branch selector",
        )
    })?;
    if !selector.starts_with("refs/heads/") {
        return Err(WorkingDirectoryDiagnostic::new(
            WorkdirManagementReason::RefSelectorInvalid,
            "Repository ref observation requires an exact branch selector",
        ));
    }
    let status = Command::new("git")
        .args(["check-ref-format", selector])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|_| {
            WorkingDirectoryDiagnostic::new(
                WorkdirManagementReason::RefProviderUnavailable,
                "Git ref validation could not be started",
            )
        })?;
    if !status.success() {
        return Err(WorkingDirectoryDiagnostic::new(
            WorkdirManagementReason::RefSelectorInvalid,
            "Repository ref observation requires a valid exact branch selector",
        ));
    }
    Ok(())
}

#[derive(Default)]
struct BoundedCommandOutput {
    bytes: Vec<u8>,
    complete: bool,
}

fn capture_bounded_command_output(mut reader: impl Read) -> BoundedCommandOutput {
    const MAX_CAPTURE_BYTES: usize = 8192;
    let mut captured = BoundedCommandOutput {
        bytes: Vec::new(),
        complete: true,
    };
    let mut chunk = [0_u8; 4096];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => {
                captured.complete = false;
                break;
            }
            Ok(read) => {
                let remaining = MAX_CAPTURE_BYTES.saturating_sub(captured.bytes.len());
                captured
                    .bytes
                    .extend_from_slice(&chunk[..read.min(remaining)]);
                captured.complete &= read <= remaining;
            }
        }
    }
    captured
}

fn read_bounded_command_output(reader: impl Read) -> Vec<u8> {
    capture_bounded_command_output(reader).bytes
}

struct RepositoryGitOutput {
    status: std::process::ExitStatus,
    stdout: BoundedCommandOutput,
    stderr: BoundedCommandOutput,
}

#[cfg(test)]
thread_local! {
    static TEST_REPOSITORY_GIT_INVOCATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn test_repository_git_invocation_count() -> usize {
    TEST_REPOSITORY_GIT_INVOCATIONS.with(std::cell::Cell::get)
}

fn run_repository_git_output(
    mut command: Command,
    timeout: Duration,
) -> Result<RepositoryGitOutput, WorkingDirectoryDiagnostic> {
    #[cfg(test)]
    TEST_REPOSITORY_GIT_INVOCATIONS.with(|count| count.set(count.get().saturating_add(1)));

    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().map_err(|_| {
        WorkingDirectoryDiagnostic::new(
            WorkdirManagementReason::RefProviderUnavailable,
            "Repository provider operation could not be started",
        )
    })?;
    let stdout = child.stdout.take().ok_or_else(|| {
        WorkingDirectoryDiagnostic::new(
            WorkdirManagementReason::RefProviderUnavailable,
            "Repository provider response could not be captured",
        )
    })?;
    let stderr = child.stderr.take().ok_or_else(|| {
        WorkingDirectoryDiagnostic::new(
            WorkdirManagementReason::RefProviderUnavailable,
            "Repository provider diagnostic could not be captured",
        )
    })?;
    let stdout_reader = std::thread::spawn(move || capture_bounded_command_output(stdout));
    let stderr_reader = std::thread::spawn(move || capture_bounded_command_output(stderr));
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().map_err(|_| {
            WorkingDirectoryDiagnostic::new(
                WorkdirManagementReason::RefProviderUnavailable,
                "Repository provider operation status could not be observed",
            )
        })? {
            break status;
        }
        if started.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            let _ = stdout_reader.join();
            let _ = stderr_reader.join();
            return Err(WorkingDirectoryDiagnostic::new(
                WorkdirManagementReason::RefProviderTimeout,
                "Repository provider operation exceeded the Runtime time limit",
            ));
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    Ok(RepositoryGitOutput {
        status,
        stdout: stdout_reader.join().unwrap_or_default(),
        stderr: stderr_reader.join().unwrap_or_default(),
    })
}

fn run_repository_git_stdout(
    command: Command,
    source_kind: server_api::RepositorySourceKind,
) -> Result<String, WorkingDirectoryDiagnostic> {
    // Existing observation callers retain their success-only/error mapping contract.
    let output = run_repository_git_output(command, REPOSITORY_COMMAND_TIMEOUT)?;
    let status = output.status;
    if status.success() {
        return String::from_utf8(output.stdout.bytes).map_err(|_| {
            WorkingDirectoryDiagnostic::new(
                WorkdirManagementReason::RefResponseInvalid,
                "Repository provider returned a non-UTF-8 ref observation",
            )
        });
    }
    if status.code() == Some(2) {
        return Err(WorkingDirectoryDiagnostic::new(
            WorkdirManagementReason::RefNotFound,
            "Repository provider did not return the requested ref",
        ));
    }
    let diagnostic = String::from_utf8_lossy(&output.stderr.bytes).to_ascii_lowercase();
    let auth_failed = source_kind.is_remote()
        && [
            "authentication failed",
            "permission denied",
            "could not read username",
            "publickey",
        ]
        .iter()
        .any(|marker| diagnostic.contains(marker));
    Err(WorkingDirectoryDiagnostic::new(
        if auth_failed {
            WorkdirManagementReason::RefProviderAuthFailed
        } else {
            WorkdirManagementReason::RefProviderUnavailable
        },
        if auth_failed {
            "Repository provider rejected the operation-scoped authentication"
        } else {
            "Repository provider operation failed"
        },
    ))
}

fn run_repository_git(
    mut command: Command,
    code: WorkdirManagementReason,
) -> Result<(), WorkingDirectoryDiagnostic> {
    #[cfg(test)]
    TEST_REPOSITORY_GIT_INVOCATIONS.with(|count| count.set(count.get().saturating_add(1)));

    tracing::info!(
        target: "yoi::repository_access",
        event = "repository_git_operation_started",
        stage = code.as_str(),
        "starting Git Repository operation"
    );
    let started = Instant::now();
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|_| {
            WorkingDirectoryDiagnostic::new(
                WorkdirManagementReason::GitUnavailable,
                "Git command could not be executed; backend-private path details were omitted",
            )
        })?;
    let mut stderr = child.stderr.take().expect("piped Git stderr");
    let stderr_reader = std::thread::spawn(move || read_bounded_command_output(&mut stderr));
    let status = loop {
        if let Some(status) = child.try_wait().map_err(|_| {
            WorkingDirectoryDiagnostic::new(
                code,
                "Git Repository operation failed; credentials and backend-private path details were omitted",
            )
        })? {
            break status;
        }
        if started.elapsed() >= REPOSITORY_COMMAND_TIMEOUT {
            let _ = child.kill();
            let _ = child.wait();
            tracing::warn!(
                target: "yoi::repository_access",
                event = "repository_git_operation_timed_out",
                stage = code.as_str(),
                elapsed_ms = started.elapsed().as_millis() as u64,
                "Git Repository operation exceeded the Runtime time limit"
            );
            return Err(WorkingDirectoryDiagnostic::new(
                WorkdirManagementReason::RepositoryTimeout,
                "Git Repository operation exceeded the Runtime time limit",
            ));
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    let stderr = stderr_reader.join().unwrap_or_default();
    if status.success() {
        tracing::info!(
            target: "yoi::repository_access",
            event = "repository_git_operation_succeeded",
            stage = code.as_str(),
            elapsed_ms = started.elapsed().as_millis() as u64,
            "Git Repository operation succeeded"
        );
        Ok(())
    } else {
        let diagnostic = repository_git_failure_diagnostic(code, &stderr);
        tracing::warn!(
            target: "yoi::repository_access",
            event = "repository_git_operation_failed",
            stage = code.as_str(),
            diagnostic_code = %diagnostic.code,
            elapsed_ms = started.elapsed().as_millis() as u64,
            exit_status = %status,
            "Git Repository operation failed"
        );
        Err(diagnostic)
    }
}

fn repository_git_failure_diagnostic(
    default_code: WorkdirManagementReason,
    stderr: &[u8],
) -> WorkingDirectoryDiagnostic {
    let stderr = String::from_utf8_lossy(stderr).to_ascii_lowercase();
    let (code, message) = if stderr.contains("repository ssh operation denied") {
        (
            WorkdirManagementReason::RepositoryAccessDenied,
            "Git SSH command was rejected by the operation-scoped Repository access policy",
        )
    } else if stderr.contains("host key verification failed")
        || stderr.contains("no ed25519 host key is known")
    {
        (
            WorkdirManagementReason::RepositoryHostTrustFailed,
            "Git SSH host key verification failed",
        )
    } else if stderr.contains("permission denied") || stderr.contains("publickey") {
        (
            WorkdirManagementReason::RepositoryAuthenticationFailed,
            "Git SSH authentication failed for every operation-scoped credential candidate",
        )
    } else if stderr.contains("connection timed out")
        || stderr.contains("connection refused")
        || stderr.contains("network is unreachable")
        || stderr.contains("no route to host")
        || stderr.contains("could not resolve hostname")
        || stderr.contains("name or service not known")
    {
        (
            WorkdirManagementReason::RepositoryConnectionFailed,
            "Git SSH connection to the Repository host failed",
        )
    } else if stderr.contains("repository not found") {
        (
            WorkdirManagementReason::RepositoryNotFound,
            "Git Repository was not found or is not accessible",
        )
    } else {
        (
            default_code,
            "Git Repository operation failed; credentials and backend-private path details were omitted",
        )
    };
    WorkingDirectoryDiagnostic::new(code, message)
}

fn resolve_cloned_commit(
    repository_root: &Path,
    selector: &str,
) -> Result<String, WorkingDirectoryDiagnostic> {
    let mut candidates = Vec::new();
    if selector == "HEAD" {
        candidates.push("HEAD".to_string());
    } else if let Some(branch) = selector.strip_prefix("refs/heads/") {
        candidates.push(format!("refs/remotes/origin/{branch}"));
    } else if selector.starts_with("refs/") || selector.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        candidates.push(selector.to_string());
    } else {
        candidates.push(format!("refs/remotes/origin/{selector}"));
        candidates.push(selector.to_string());
    }
    for candidate in candidates {
        let spec = format!("{candidate}^{{commit}}");
        if let Ok(commit) = git_stdout(repository_root, ["rev-parse", spec.as_str()])
            && !commit.is_empty()
        {
            return Ok(commit);
        }
    }
    Err(WorkingDirectoryDiagnostic::new(
        WorkdirManagementReason::RepositorySelectorUnresolved,
        "configured Repository selector could not be resolved to a commit",
    ))
}

fn apply_repository_access_policy(
    repository_root: &Path,
    access: server_api::RepositoryAccessMode,
) -> Result<(), WorkingDirectoryDiagnostic> {
    match access {
        server_api::RepositoryAccessMode::ReadOnly => {
            let mut disable_push = isolated_git_command();
            disable_push.arg("-C").arg(repository_root).args([
                "remote",
                "set-url",
                "--push",
                "origin",
                "yoi-read-only://repository-push-disabled",
            ]);
            run_repository_git(
                disable_push,
                WorkdirManagementReason::RepositoryPolicyFailed,
            )
        }
        server_api::RepositoryAccessMode::ReadWrite => {
            if git_stdout(
                repository_root,
                ["config", "--get-all", "remote.origin.pushurl"],
            )
            .is_err()
            {
                return Ok(());
            }
            let mut enable_push = isolated_git_command();
            enable_push.arg("-C").arg(repository_root).args([
                "config",
                "--unset-all",
                "remote.origin.pushurl",
            ]);
            run_repository_git(enable_push, WorkdirManagementReason::RepositoryPolicyFailed)
        }
    }
}

fn validate_repository_limits(repository_root: &Path) -> Result<(), WorkingDirectoryDiagnostic> {
    let report = git_stdout(repository_root, ["count-objects", "-v"])?;
    validate_repository_limits_report(&report)
}

fn validate_repository_limits_report(report: &str) -> Result<(), WorkingDirectoryDiagnostic> {
    let mut objects = 0u64;
    let mut kibibytes = 0u64;
    for line in report.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim().parse::<u64>().unwrap_or(u64::MAX);
        match key {
            "count" | "in-pack" | "garbage" => objects = objects.saturating_add(value),
            "size" | "size-pack" | "size-garbage" => kibibytes = kibibytes.saturating_add(value),
            _ => {}
        }
    }
    if objects > REPOSITORY_MAX_OBJECTS || kibibytes.saturating_mul(1024) > REPOSITORY_MAX_BYTES {
        return Err(WorkingDirectoryDiagnostic::new(
            WorkdirManagementReason::RepositoryLimitExceeded,
            "Git Repository exceeds Runtime object or storage limits",
        ));
    }
    Ok(())
}

fn write_owner_only(path: &Path, content: &[u8]) -> Result<(), WorkingDirectoryDiagnostic> {
    let mut options = fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path).map_err(|_| {
        WorkingDirectoryDiagnostic::new(
            WorkdirManagementReason::RepositoryAccessSetupFailed,
            "operation-scoped Repository access could not be prepared",
        )
    })?;
    file.write_all(content).map_err(|_| {
        WorkingDirectoryDiagnostic::new(
            WorkdirManagementReason::RepositoryAccessSetupFailed,
            "operation-scoped Repository access could not be prepared",
        )
    })
}

fn set_directory_owner_only(path: &Path) -> Result<(), WorkingDirectoryDiagnostic> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).map_err(|_| {
            WorkingDirectoryDiagnostic::new(
                WorkdirManagementReason::RepositoryAccessSetupFailed,
                "operation-scoped Repository access could not be prepared",
            )
        })?;
    }
    Ok(())
}

fn set_file_owner_executable(path: &Path) -> Result<(), WorkingDirectoryDiagnostic> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).map_err(|_| {
            WorkingDirectoryDiagnostic::new(
                WorkdirManagementReason::RepositoryAccessSetupFailed,
                "operation-scoped Repository access could not be prepared",
            )
        })?;
    }
    Ok(())
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn shell_quote_path(path: &Path) -> Result<String, WorkingDirectoryDiagnostic> {
    Ok(shell_quote(&path_str(path)?))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct WorkingDirectoryMaterializationRecord {
    working_directory: WorkingDirectory,
    root: PathBuf,
}

fn git_stdout<'a, I>(repository_path: &Path, args: I) -> Result<String, WorkingDirectoryDiagnostic>
where
    I: IntoIterator<Item = &'a str>,
{
    let output = Command::new("git")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .arg("-C")
        .arg(repository_path)
        .args(args)
        .output()
        .map_err(|_| {
            WorkingDirectoryDiagnostic::new(
                WorkdirManagementReason::GitUnavailable,
                "Git command could not be executed; backend-private path details were omitted",
            )
        })?;
    if !output.status.success() {
        return Err(WorkingDirectoryDiagnostic::new(
            WorkdirManagementReason::GitFailed,
            "Git command failed; backend-private path details were omitted",
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn path_str(path: &Path) -> Result<String, WorkingDirectoryDiagnostic> {
    path.to_str().map(ToString::to_string).ok_or_else(|| {
        WorkingDirectoryDiagnostic::new(
            WorkdirManagementReason::NonUtf8Path,
            "working directory path is not valid UTF-8; backend-private path details were omitted",
        )
    })
}

fn sanitize_path_component(value: &str) -> String {
    let sanitized = value
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
                ch
            } else {
                '-'
            }
        })
        .collect::<String>();
    let trimmed = sanitized.trim_matches(['-', '.']).to_string();
    if trimmed.is_empty() {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis())
            .unwrap_or_default();
        format!("workspace-{now}")
    } else {
        trimmed
    }
}

pub(crate) fn next_working_directory_id(_repository_id: &str) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or_default();
    let sequence = NEXT_WORKING_DIRECTORY_SEQUENCE.fetch_add(1, Ordering::Relaxed) & 0x00ff_ffff;
    format!("{now:013x}{sequence:06x}")
}

fn validate_working_directory_id(
    working_directory_id: &str,
) -> Result<(), WorkingDirectoryDiagnostic> {
    let sanitized = sanitize_path_component(working_directory_id);
    if working_directory_id.is_empty()
        || working_directory_id != sanitized
        || working_directory_id.contains(std::path::MAIN_SEPARATOR)
        || working_directory_id.contains('/')
        || working_directory_id.contains('\\')
    {
        return Err(WorkingDirectoryDiagnostic::new(
            WorkdirManagementReason::IdInvalid,
            "working directory working_directory id is invalid",
        ));
    }
    Ok(())
}

fn validate_relative_cwd(
    root: &Path,
    relative_cwd: Option<&str>,
) -> Result<PathBuf, WorkingDirectoryDiagnostic> {
    let root = root.canonicalize().map_err(|_| {
        WorkingDirectoryDiagnostic::new(
            WorkdirManagementReason::RootUnavailable,
            "working directory root is unavailable; backend-private path details were omitted",
        )
    })?;
    let relative = relative_cwd.unwrap_or(".").trim();
    if relative.is_empty() || relative == "." {
        return Ok(root);
    }
    let relative_path = Path::new(relative);
    if relative_path.is_absolute()
        || relative_path.components().any(|component| {
            matches!(
                component,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        return Err(WorkingDirectoryDiagnostic::new(
            WorkdirManagementReason::RelativeCwdInvalid,
            "working directory relative_cwd must be a relative path inside the working directory root",
        ));
    }
    let target = root.join(relative_path).canonicalize().map_err(|_| {
        WorkingDirectoryDiagnostic::new(
            WorkdirManagementReason::RelativeCwdUnavailable,
            "working directory relative_cwd does not identify an existing directory",
        )
    })?;
    if !target.starts_with(&root) || !target.is_dir() {
        return Err(WorkingDirectoryDiagnostic::new(
            WorkdirManagementReason::RelativeCwdEscapeRejected,
            "working directory relative_cwd must resolve to a directory inside the working directory root",
        ));
    }
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{RepositorySelector, WorkingDirectoryRepository};
    use crate::identity::{WorkerId, WorkerRef};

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

    fn repository_ssh_access() -> crate::catalog::RepositorySshMaterializationAccess {
        crate::catalog::RepositorySshMaterializationAccess {
            credential_candidates: vec![crate::catalog::RepositorySshCredentialCandidate {
                credential_id: "credential-1".to_string(),
                public_key_fingerprint: "key-2".into(),
                private_key: crate::catalog::SensitiveString::new("PRIVATE KEY secret bytes"),
            }],
            host_trust_id: "trust-1".to_string(),
            host_key_fingerprint: "key-4".into(),
            access: server_api::RepositoryAccessMode::ReadOnly,
            expires_at_epoch_seconds: u64::MAX,
            repository_id: "repo-main".to_string(),
            repository_source_fingerprint: "sha256:test".to_string(),
            repository_uri: "ssh://git@example.test/repo.git".to_string(),
            secret_resource: repository_resource_handle(),
            known_hosts_entry: crate::catalog::SensitiveString::new("host key secret bytes"),
        }
    }

    #[test]
    fn publication_ssh_access_rejects_read_only_and_expired_authority_before_setup() {
        let root = tempfile::tempdir().unwrap();
        let mut access = repository_ssh_access();
        let error = RepositoryCommandAccess::prepare_fixed_ssh(
            root.path(),
            "publication",
            "repo-main",
            &access,
            true,
        )
        .err()
        .unwrap();
        assert_eq!(error.code, "repository_publication_access_denied");
        access.access = server_api::RepositoryAccessMode::ReadWrite;
        access.expires_at_epoch_seconds = 0;
        let error = RepositoryCommandAccess::prepare_fixed_ssh(
            root.path(),
            "publication",
            "repo-main",
            &access,
            true,
        )
        .err()
        .unwrap();
        assert_eq!(
            error.reason,
            Some(WorkdirManagementReason::RepositoryAccessExpired)
        );
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
    }

    #[test]
    fn repository_access_expiry_fences_a_stale_pending_lease_id_after_refresh() {
        let scheduler = RepositoryAccessExpiryScheduler::new();
        let working_directory_id = "working-directory-refresh";
        let old_expiry = repository_access_now_epoch_seconds() + 60;
        let mut old_access = repository_ssh_access();
        old_access.expires_at_epoch_seconds = old_expiry;
        scheduler
            .store_pending(working_directory_id, old_access)
            .unwrap();
        let old_lease_id = scheduler
            .pending_lease_id(working_directory_id)
            .expect("old pending lease_id");

        let barrier = Arc::new(std::sync::Barrier::new(2));
        let refresh_barrier = Arc::clone(&barrier);
        let refresh_scheduler = scheduler.clone();
        let refresh = std::thread::spawn(move || {
            let mut refreshed_access = repository_ssh_access();
            refreshed_access.expires_at_epoch_seconds = old_expiry + 60;
            refresh_barrier.wait();
            refresh_scheduler
                .store_pending(working_directory_id, refreshed_access)
                .unwrap();
        });
        barrier.wait();
        refresh.join().unwrap();
        let refreshed_lease_id = scheduler
            .pending_lease_id(working_directory_id)
            .expect("refreshed pending lease_id");
        assert_ne!(old_lease_id, refreshed_lease_id);

        scheduler.expire_pending_for_test(working_directory_id, old_lease_id, old_expiry);
        let refreshed = scheduler
            .pending(working_directory_id)
            .unwrap()
            .expect("stale expiry must retain refreshed access");
        assert_eq!(refreshed.expires_at_epoch_seconds, old_expiry + 60);
    }

    #[test]
    fn repository_access_expiry_uses_one_worker_for_many_live_leases() {
        let scheduler = RepositoryAccessExpiryScheduler::new();
        for index in 0..1_024 {
            scheduler
                .store_pending(
                    &format!("working-directory-{index}"),
                    repository_ssh_access(),
                )
                .unwrap();
        }
        assert_eq!(scheduler.worker_start_count(), 1);
        assert_eq!(scheduler.pending_count(), 1_024);

        for index in 0..512 {
            assert!(
                scheduler
                    .take_pending(&format!("working-directory-{index}"))
                    .unwrap()
                    .is_some()
            );
        }
        for index in 512..1_024 {
            scheduler
                .remove_pending(&format!("working-directory-{index}"))
                .unwrap();
        }
        assert_eq!(scheduler.pending_count(), 0);
        assert_eq!(scheduler.worker_start_count(), 1);
    }

    #[test]
    fn repository_access_expiry_discards_unused_pending_authority() {
        let scheduler = RepositoryAccessExpiryScheduler::new();
        let expiry = repository_access_now_epoch_seconds() + 1;
        let mut pending = repository_ssh_access();
        pending.expires_at_epoch_seconds = expiry;
        scheduler
            .store_pending("working-directory-expiring", pending)
            .unwrap();

        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while scheduler.pending_count() != 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(scheduler.pending_count(), 0);
    }

    #[test]
    fn repository_access_expiry_shutdown_discards_pending_and_joins() {
        let scheduler = RepositoryAccessExpiryScheduler::new();
        let scheduler_inner = Arc::downgrade(&scheduler.inner);
        scheduler
            .store_pending("working-directory-pending", repository_ssh_access())
            .unwrap();

        drop(scheduler);
        assert!(scheduler_inner.upgrade().is_none());
    }

    pub(super) fn git(path: &Path, args: &[&str]) {
        let status = Command::new("git")
            .arg("-C")
            .arg(path)
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {:?} failed", args);
    }

    pub(super) fn create_clean_repo() -> tempfile::TempDir {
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

    pub(super) fn request(repo: &Path) -> WorkingDirectoryRequest {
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

    fn worker_ref(sequence: u64) -> WorkerRef {
        WorkerRef::new(WorkerId::from_legacy_u64(sequence))
    }

    #[test]
    fn legacy_ssh_evidence_requires_fresh_access_and_is_rewritten_without_counters() {
        let repository = create_clean_repo();
        let runtime = tempfile::tempdir().unwrap();
        let materializer = RuntimeGitMaterializer::new(runtime.path());
        let binding = materializer.create(&request(repository.path())).unwrap();
        let id = binding.working_directory.id.clone();
        let record_path = binding.working_directory_root.join(MATERIALIZATION_RECORD);
        let mut record: serde_json::Value =
            serde_json::from_slice(&fs::read(&record_path).unwrap()).unwrap();
        let evidence = record["working_directory"]["evidence"]
            .as_object_mut()
            .unwrap();
        let mut expected_evidence = evidence.clone();
        expected_evidence.insert("repository_access_required".into(), serde_json::json!(true));
        evidence.remove("repository_access_required");
        evidence.insert("credential_revision".into(), serde_json::json!(3));
        evidence.insert("host_trust_revision".into(), serde_json::json!(2));
        fs::write(&record_path, serde_json::to_vec(&record).unwrap()).unwrap();
        drop(binding);
        assert_eq!(
            materializer
                .bind_working_directory(&id, None)
                .unwrap_err()
                .code,
            "working_directory_remote_repository_access_required"
        );
        let migrated: serde_json::Value =
            serde_json::from_slice(&fs::read(&record_path).unwrap()).unwrap();
        let evidence = &migrated["working_directory"]["evidence"];
        assert_eq!(evidence, &serde_json::json!(expected_evidence));
        drop(materializer);
        assert_eq!(
            RuntimeGitMaterializer::new(runtime.path())
                .bind_working_directory(&id, None)
                .unwrap_err()
                .code,
            "working_directory_remote_repository_access_required"
        );
    }

    #[test]
    fn repository_ref_observation_reads_the_provider_fresh() {
        let repo = create_clean_repo();
        git(repo.path(), &["branch", "published"]);
        let runtime_root = tempfile::tempdir().unwrap();
        let materializer = RuntimeGitMaterializer::new(runtime_root.path());
        let repository = request(repo.path()).repository;
        let observation_request = RepositoryRefObservationRequest {
            required_ancestor: None,
            repository,
            selector: "refs/heads/published".to_string(),
            materialization: None,
        };

        let first = materializer
            .observe_repository_ref(&observation_request)
            .unwrap();
        assert_eq!(
            first.resolved_ref,
            git_stdout(repo.path(), ["rev-parse", "published"]).unwrap()
        );
        fs::write(repo.path().join("second.txt"), "second\n").unwrap();
        git(repo.path(), &["add", "second.txt"]);
        git(repo.path(), &["commit", "-m", "second"]);
        git(repo.path(), &["branch", "-f", "published"]);

        let second = materializer
            .observe_repository_ref(&observation_request)
            .unwrap();
        assert_ne!(first.resolved_ref, second.resolved_ref);
        assert_eq!(
            second.resolved_ref,
            git_stdout(repo.path(), ["rev-parse", "published"]).unwrap()
        );
    }

    #[test]
    fn repository_ref_observation_ignores_unpublished_and_stale_workdir_or_cache_refs() {
        let seed = create_clean_repo();
        let layout = tempfile::tempdir().unwrap();
        let provider = layout.path().join("provider.git");
        git(
            layout.path(),
            &[
                "clone",
                "--bare",
                seed.path().to_str().unwrap(),
                provider.to_str().unwrap(),
            ],
        );
        let cache = layout.path().join("cache");
        git(
            layout.path(),
            &["clone", provider.to_str().unwrap(), cache.to_str().unwrap()],
        );
        let workdir = layout.path().join("workdir");
        git(
            layout.path(),
            &[
                "clone",
                provider.to_str().unwrap(),
                workdir.to_str().unwrap(),
            ],
        );
        git(&workdir, &["config", "user.name", "Yoi Test"]);
        git(&workdir, &["config", "user.email", "yoi@example.com"]);
        git(&workdir, &["switch", "-c", "published-source"]);
        fs::write(workdir.join("source.txt"), "first\n").unwrap();
        git(&workdir, &["add", "source.txt"]);
        git(&workdir, &["commit", "-m", "source first"]);

        let runtime_root = tempfile::tempdir().unwrap();
        let materializer = RuntimeGitMaterializer::new(runtime_root.path());
        let repository = request(&provider).repository;
        let observation_request = RepositoryRefObservationRequest {
            required_ancestor: None,
            repository,
            selector: "refs/heads/published-source".to_string(),
            materialization: None,
        };
        assert_eq!(
            materializer
                .observe_repository_ref(&observation_request)
                .unwrap_err()
                .code,
            "repository_ref_not_found"
        );

        git(
            &workdir,
            &["push", "origin", "HEAD:refs/heads/published-source"],
        );
        let first = materializer
            .observe_repository_ref(&observation_request)
            .unwrap();
        fs::write(workdir.join("source.txt"), "second\n").unwrap();
        git(&workdir, &["add", "source.txt"]);
        git(&workdir, &["commit", "-m", "source second"]);
        let unpublished_second = git_stdout(&workdir, ["rev-parse", "HEAD"]).unwrap();
        let still_first = materializer
            .observe_repository_ref(&observation_request)
            .unwrap();
        assert_eq!(still_first.resolved_ref, first.resolved_ref);
        assert_ne!(still_first.resolved_ref, unpublished_second);

        git(
            &workdir,
            &["push", "origin", "HEAD:refs/heads/published-source"],
        );
        let second = materializer
            .observe_repository_ref(&observation_request)
            .unwrap();
        assert_eq!(second.resolved_ref, unpublished_second);
        assert_ne!(second.resolved_ref, first.resolved_ref);
        assert_ne!(
            git_stdout(&cache, ["rev-parse", "HEAD"]).unwrap(),
            second.resolved_ref
        );
    }

    #[test]
    fn repository_ref_observation_proves_containment_from_fresh_provider_graph() {
        let seed = create_clean_repo();
        let base = git_stdout(seed.path(), ["rev-parse", "HEAD"]).unwrap();
        git(seed.path(), &["branch", "published"]);
        let runtime_root = tempfile::tempdir().unwrap();
        let materializer = RuntimeGitMaterializer::new(runtime_root.path());
        let mut observation = RepositoryRefObservationRequest {
            repository: request(seed.path()).repository,
            selector: "refs/heads/published".into(),
            required_ancestor: Some(base.clone()),
            materialization: None,
        };
        assert_eq!(
            materializer
                .observe_repository_ref(&observation)
                .unwrap()
                .contained_commit,
            Some(base.clone())
        );
        fs::write(seed.path().join("later.txt"), "later\n").unwrap();
        git(seed.path(), &["add", "later.txt"]);
        git(
            seed.path(),
            &["commit", "-m", "feat: advance provider target"],
        );
        let later = git_stdout(seed.path(), ["rev-parse", "HEAD"]).unwrap();
        observation.required_ancestor = Some(later.clone());
        assert!(
            materializer
                .observe_repository_ref(&observation)
                .unwrap()
                .contained_commit
                .is_none(),
            "unpublished descendant must not count as containment"
        );
        git(seed.path(), &["branch", "-f", "published"]);
        observation.required_ancestor = Some(base);
        let result = materializer.observe_repository_ref(&observation).unwrap();
        assert_eq!(result.resolved_ref, later);
        assert_eq!(result.contained_commit, observation.required_ancestor);
        observation.required_ancestor = Some("HEAD".into());
        assert!(
            materializer.observe_repository_ref(&observation).is_err(),
            "symbolic local ref is not an exact commit ID"
        );
        assert!(
            fs::read_dir(runtime_root.path()).unwrap().next().is_none(),
            "observation retains no execution record or object snapshot"
        );
    }

    #[test]
    fn repository_ref_observation_rejects_missing_and_non_branch_selectors() {
        let repo = create_clean_repo();
        let runtime_root = tempfile::tempdir().unwrap();
        let materializer = RuntimeGitMaterializer::new(runtime_root.path());
        let repository = request(repo.path()).repository;

        let missing = materializer
            .observe_repository_ref(&RepositoryRefObservationRequest {
                required_ancestor: None,
                repository: repository.clone(),
                selector: "refs/heads/not-published".to_string(),
                materialization: None,
            })
            .unwrap_err();
        assert_eq!(missing.code, "repository_ref_not_found");
        let non_branch = materializer
            .observe_repository_ref(&RepositoryRefObservationRequest {
                required_ancestor: None,
                repository: repository.clone(),
                selector: "HEAD".to_string(),
                materialization: None,
            })
            .unwrap_err();
        assert_eq!(non_branch.code, "repository_ref_selector_invalid");
        let wildcard = materializer
            .observe_repository_ref(&RepositoryRefObservationRequest {
                required_ancestor: None,
                repository,
                selector: "refs/heads/release/*".to_string(),
                materialization: None,
            })
            .unwrap_err();
        assert_eq!(wildcard.code, "repository_ref_selector_invalid");
    }

    #[test]
    fn reopening_workdirs_uses_the_current_host_budget_not_saved_repository_metadata() {
        let repo = create_clean_repo();
        let runtime_root = tempfile::tempdir().unwrap();
        let host = Arc::new(workdir::CommandHost::default());
        let materializer =
            RuntimeGitMaterializer::new(runtime_root.path()).with_command_host(host.clone());
        let first = materializer
            .materialize(&worker_ref(1), &request(repo.path()))
            .unwrap();
        let second = materializer
            .bind_working_directory(&first.working_directory.id, None)
            .unwrap();
        assert!(Arc::ptr_eq(&first.command_host(), &host));
        assert!(Arc::ptr_eq(&second.command_host(), &host));
        let current = Arc::new(workdir::CommandHost::default());
        let reopened = RuntimeGitMaterializer::new(runtime_root.path())
            .with_command_host(current.clone())
            .bind_working_directory(&first.working_directory.id, None)
            .unwrap();
        assert!(Arc::ptr_eq(&reopened.command_host(), &current));
        assert!(!Arc::ptr_eq(&reopened.command_host(), &host));
    }

    #[test]
    fn local_git_repo_materializes_self_contained_clone_under_runtime_root() {
        let repo = create_clean_repo();
        let runtime_root = tempfile::tempdir().unwrap();
        let materializer = RuntimeGitMaterializer::new(runtime_root.path());
        let binding = materializer
            .materialize(&worker_ref(1), &request(repo.path()))
            .unwrap();

        assert!(binding.root.starts_with(runtime_root.path()));
        assert_eq!(
            binding.working_directory_root(),
            runtime_root
                .path()
                .join(&binding.working_directory.id)
                .as_path()
        );
        assert_eq!(
            binding.root(),
            binding.working_directory_root().join(CHECKOUT_DIR)
        );
        assert!(binding.root.join("README.md").exists());
        assert!(binding.root.join(".git").is_dir());
        assert!(!binding.root.join(".git/objects/info/alternates").exists());
        assert!(git_stdout(binding.root(), ["status", "--porcelain"]).is_ok());
        let branch = git_stdout(binding.root(), ["branch", "--show-current"]).unwrap();
        assert!(branch.is_empty(), "clone should be detached, got {branch}");
        assert_eq!(
            binding.working_directory.materializer_kind,
            MaterializerKind::RuntimeGitClone
        );
        assert!(
            binding
                .working_directory_root()
                .join(MATERIALIZATION_RECORD)
                .exists()
        );
    }

    #[test]
    fn multiple_workers_materialize_distinct_paths_for_same_source_repo() {
        let repo = create_clean_repo();
        let runtime_root = tempfile::tempdir().unwrap();
        let materializer = RuntimeGitMaterializer::new(runtime_root.path());
        let first = materializer
            .materialize(&worker_ref(1), &request(repo.path()))
            .unwrap();
        let second = materializer
            .materialize(&worker_ref(2), &request(repo.path()))
            .unwrap();

        assert_ne!(first.root, second.root);
        assert!(first.root.starts_with(runtime_root.path()));
        assert!(second.root.starts_with(runtime_root.path()));
        assert!(!first.root.starts_with(repo.path()));
        assert!(!second.root.starts_with(repo.path()));
    }

    #[test]
    fn dirty_source_is_ignored_by_commit_only_materialization() {
        let repo = create_clean_repo();
        fs::write(repo.path().join("dirty.txt"), "dirty\n").unwrap();
        let runtime_root = tempfile::tempdir().unwrap();
        let materializer = RuntimeGitMaterializer::new(runtime_root.path());

        let binding = materializer
            .materialize(&worker_ref(1), &request(repo.path()))
            .unwrap();

        assert!(binding.root.join("README.md").exists());
        assert!(!binding.root.join("dirty.txt").exists());
    }

    #[test]
    fn branch_selector_allows_dirty_source_materialization() {
        let repo = create_clean_repo();
        git(repo.path(), &["branch", "pinned"]);
        fs::write(repo.path().join("dirty.txt"), "dirty\n").unwrap();
        let runtime_root = tempfile::tempdir().unwrap();
        let materializer = RuntimeGitMaterializer::new(runtime_root.path());
        let mut request = request(repo.path());
        request.repository.selector = Some(RepositorySelector::from("pinned"));

        let binding = materializer.materialize(&worker_ref(1), &request).unwrap();

        assert_eq!(
            binding
                .working_directory
                .evidence
                .requested_selector
                .as_deref(),
            Some("pinned")
        );
        assert!(binding.root.join("README.md").exists());
        assert!(!binding.root.join("dirty.txt").exists());
    }

    #[test]
    fn file_and_local_sources_create_independent_clones() {
        let repo = create_clean_repo();
        let runtime_root = tempfile::tempdir().unwrap();
        let materializer = RuntimeGitMaterializer::new(runtime_root.path());
        let local = materializer
            .materialize(&worker_ref(1), &request(repo.path()))
            .unwrap();
        let second = materializer
            .materialize(&worker_ref(2), &request(repo.path()))
            .unwrap();

        assert!(local.root.join(".git").is_dir());
        assert!(second.root.join(".git").is_dir());
        assert_ne!(local.root.join(".git"), second.root.join(".git"));
        assert!(!runtime_root.path().join(".repository-cache").exists());

        let mut file_request = request(repo.path());
        file_request.repository.source.kind = server_api::RepositorySourceKind::File;
        file_request.repository.source.uri = format!("file://{}", repo.path().display());
        file_request.repository.source_fingerprint = "sha256:file-source".to_string();
        let file = materializer
            .materialize(&worker_ref(3), &file_request)
            .unwrap();
        assert!(file.root.join("README.md").exists());
        assert!(file.root.join(".git").is_dir());
        assert!(git_stdout(&file.root, ["status", "--porcelain"]).is_ok());
    }

    #[test]
    fn materialization_context_is_audited_without_secret_values() {
        let repo = create_clean_repo();
        let runtime_root = tempfile::tempdir().unwrap();
        let materializer = RuntimeGitMaterializer::new(runtime_root.path());
        let mut request = request(repo.path());
        request.materialization = Some(crate::catalog::RepositoryMaterializationContext {
            workspace_id: "workspace-1".to_string(),
            runtime_id: "runtime-1".to_string(),
            operation_id: "operation-1".to_string(),
            config_projection_digest: "sha256:projection".to_string(),
            ssh: None,
        });

        let binding = materializer.materialize(&worker_ref(1), &request).unwrap();
        assert_eq!(
            binding.working_directory.evidence.operation_id.as_deref(),
            Some("operation-1")
        );
        let record = fs::read_to_string(
            binding
                .working_directory_root()
                .join(MATERIALIZATION_RECORD),
        )
        .unwrap();
        assert!(!record.contains("private key"));
    }

    #[test]
    fn sensitive_repository_access_debug_output_is_redacted() {
        let access = repository_ssh_access();

        let debug = format!("{access:?}");
        assert!(!debug.contains("secret bytes"));
        assert!(debug.contains("[REDACTED]"));

        let serialized = serde_json::to_value(&access).unwrap();
        assert_eq!(
            serialized["credential_candidates"][0]["credential_id"],
            "credential-1"
        );
        assert_eq!(
            serialized["credential_candidates"][0]["public_key_fingerprint"],
            "key-2"
        );
        assert!(
            serialized["credential_candidates"][0]
                .get("private_key")
                .is_none()
        );
        assert!(serialized.get("known_hosts_entry").is_none());
        let decoded: crate::catalog::RepositorySshMaterializationAccess =
            serde_json::from_value(serialized).unwrap();
        assert!(
            decoded.credential_candidates[0]
                .private_key
                .expose()
                .is_empty()
        );
        assert!(decoded.known_hosts_entry.expose().is_empty());
    }

    #[test]
    fn repository_ssh_access_rejects_empty_credential_candidates() {
        let mut access = repository_ssh_access();
        access.credential_candidates.clear();

        let error = validate_ssh_materialization_access(&access).unwrap_err();
        assert_eq!(
            error.code,
            "working_directory_remote_repository_access_invalid"
        );
    }

    #[tokio::test]
    async fn bound_ssh_workdir_uses_attachment_scoped_agent_and_cleans_it_up() {
        crate::restore_test_environment::require_restore_test_environment();
        let repo = create_clean_repo();
        // ssh-agent and the broker receive relative socket paths in this owned
        // fixture tree, so the test does not depend on checkout/TMPDIR length.
        // Neither this process nor its peers change cwd.
        let runtime_root = tempfile::tempdir_in(".").unwrap();
        let runtime_path = Path::new(runtime_root.path().file_name().unwrap());
        let key_root = tempfile::tempdir().unwrap();
        let key_path = key_root.path().join("id_ed25519");
        let fallback_key_path = key_root.path().join("id_ed25519_fallback");
        for path in [&key_path, &fallback_key_path] {
            let status = Command::new("ssh-keygen")
                .args(["-q", "-t", "ed25519", "-N", "", "-f"])
                .arg(path)
                .status()
                .unwrap();
            assert!(status.success());
        }
        let materializer = RuntimeGitMaterializer::new(runtime_path);
        let mut request = request(repo.path());
        request.materialization = Some(crate::catalog::RepositoryMaterializationContext {
            workspace_id: "workspace-1".to_string(),
            runtime_id: "runtime-1".to_string(),
            operation_id: "operation-agent".to_string(),
            config_projection_digest: "sha256:projection".to_string(),
            ssh: Some(crate::catalog::RepositorySshMaterializationAccess {
                credential_candidates: vec![
                    crate::catalog::RepositorySshCredentialCandidate {
                        credential_id: "credential-1".to_string(),
                        public_key_fingerprint: "key-1".into(),
                        private_key: crate::catalog::SensitiveString::new(
                            fs::read_to_string(&key_path).unwrap(),
                        ),
                    },
                    crate::catalog::RepositorySshCredentialCandidate {
                        credential_id: "credential-2".to_string(),
                        public_key_fingerprint: "key-3".into(),
                        private_key: crate::catalog::SensitiveString::new(
                            fs::read_to_string(&fallback_key_path).unwrap(),
                        ),
                    },
                ],
                host_trust_id: "trust-1".to_string(),
                host_key_fingerprint: "key-1".into(),
                access: server_api::RepositoryAccessMode::ReadWrite,
                expires_at_epoch_seconds: u64::MAX,
                repository_id: "repo-main".to_string(),
                repository_source_fingerprint: "sha256:test".to_string(),
                repository_uri: "ssh://git@example.test/repo.git".to_string(),
                secret_resource: repository_resource_handle(),
                known_hosts_entry: crate::catalog::SensitiveString::new(
                    "example.test ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIexample",
                ),
            }),
        });
        let mut ssh_operation = request.clone();
        ssh_operation.repository.source = server_api::RepositorySource {
            kind: server_api::RepositorySourceKind::Ssh,
            uri: "ssh://git@example.test/repo.git".to_string(),
        };
        let command_access = RepositoryCommandAccess::prepare(runtime_path, &ssh_operation)
            .unwrap()
            .unwrap();
        assert!(!command_access.root.join("identity").exists());
        assert!(command_access.ssh_broker.is_none());
        let materialization_ssh_command = fs::read_to_string(&command_access.ssh_command).unwrap();
        assert!(materialization_ssh_command.contains("exec ssh -F /dev/null"));
        assert!(materialization_ssh_command.contains("git-upload-pack"));
        assert!(!materialization_ssh_command.contains("__repository-ssh"));
        assert!(!materialization_ssh_command.contains("PRIVATE KEY"));
        let fake_bin = command_access.root.join("fake-bin");
        fs::create_dir(&fake_bin).unwrap();
        let fake_ssh = fake_bin.join("ssh");
        write_owner_only(
            &fake_ssh,
            b"#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$CAPTURE\"\n",
        )
        .unwrap();
        set_file_owner_executable(&fake_ssh).unwrap();
        let captured = command_access.root.join("captured-ssh-args");
        let wrapper_status = Command::new(&command_access.ssh_command)
            .args(["attacker@example.invalid", "arbitrary-command"])
            .env("PATH", &fake_bin)
            .env("CAPTURE", &captured)
            .status()
            .unwrap();
        assert!(wrapper_status.success());
        let captured = fs::read_to_string(captured).unwrap();
        assert!(captured.contains("git@example.test"));
        assert!(captured.contains("git-upload-pack '/repo.git'"));
        assert!(!captured.contains("attacker@example.invalid"));
        assert!(!captured.contains("arbitrary-command"));
        assert!(command_access.agent.socket.exists());
        let identities = Command::new("ssh-add")
            .arg("-L")
            .env("SSH_AUTH_SOCK", &command_access.agent.socket)
            .output()
            .unwrap();
        assert!(identities.status.success());
        let identity_blobs = String::from_utf8(identities.stdout)
            .unwrap()
            .lines()
            .map(|line| line.split_whitespace().nth(1).unwrap().to_string())
            .collect::<Vec<_>>();
        let expected_blobs = [&key_path, &fallback_key_path]
            .into_iter()
            .map(|path| {
                fs::read_to_string(path.with_extension("pub"))
                    .unwrap()
                    .split_whitespace()
                    .nth(1)
                    .unwrap()
                    .to_string()
            })
            .collect::<Vec<_>>();
        assert_eq!(identity_blobs, expected_blobs);
        let operation_socket = command_access.agent.socket.clone();
        drop(command_access);
        assert!(!operation_socket.exists());

        let initial_materialization = request.materialization.clone().unwrap();
        let working_directory_id = "working-directory-agent".to_string();
        materializer
            .authorize_repository_access(&WorkingDirectoryRepositoryAccessRequest {
                working_directory_id: working_directory_id.clone(),
                materialization: initial_materialization.clone(),
            })
            .unwrap();
        request.backend_workdir_id = Some(working_directory_id.clone());
        request.materialization.as_mut().unwrap().ssh = None;
        let mut authorized_ssh_request = request.clone();
        authorized_ssh_request.repository.source = server_api::RepositorySource {
            kind: server_api::RepositorySourceKind::Ssh,
            uri: "ssh://git@example.test/repo.git".to_string(),
        };
        assert!(
            materializer
                .request_with_authorized_repository_access(
                    &working_directory_id,
                    &authorized_ssh_request,
                )
                .unwrap()
                .materialization
                .unwrap()
                .ssh
                .is_some()
        );
        let mut mismatched_source_request = authorized_ssh_request.clone();
        mismatched_source_request.repository.source.uri =
            "ssh://git@example.test/other.git".to_string();
        assert_eq!(
            materializer
                .request_with_authorized_repository_access(
                    &working_directory_id,
                    &mismatched_source_request,
                )
                .unwrap_err()
                .code,
            "working_directory_repository_access_binding_mismatch"
        );
        let mut mismatched_repository_request = authorized_ssh_request.clone();
        mismatched_repository_request.repository.id = "repo-other".to_string();
        assert_eq!(
            materializer
                .request_with_authorized_repository_access(
                    &working_directory_id,
                    &mismatched_repository_request,
                )
                .unwrap_err()
                .code,
            "working_directory_repository_access_binding_mismatch"
        );
        let created = materializer.create(&request).unwrap();
        let id = created.working_directory.id;
        assert_eq!(id, working_directory_id);
        let mut ssh_backed_binding = materializer.read_binding(&id).unwrap();
        ssh_backed_binding
            .working_directory
            .evidence
            .public_key_fingerprint = Some("key-1".into());
        ssh_backed_binding
            .working_directory
            .evidence
            .host_key_fingerprint = Some("key-1".into());
        materializer.write_record(&ssh_backed_binding).unwrap();
        #[cfg(target_os = "linux")]
        fail_workdir_cleanup_once(&materializer, &id);
        let mut session_materialization = initial_materialization.clone();
        let session_delivery_expiry = repository_access_now_epoch_seconds() + 1;
        session_materialization
            .ssh
            .as_mut()
            .expect("SSH materialization")
            .expires_at_epoch_seconds = session_delivery_expiry;
        materializer
            .authorize_repository_access(&WorkingDirectoryRepositoryAccessRequest {
                working_directory_id: id.clone(),
                materialization: session_materialization,
            })
            .unwrap();
        // Restore preflight must validate without consuming this one-shot SSH
        // delivery or creating agent/session resources needed by actual bind.
        let record_before = fs::read(runtime_path.join(&id).join(MATERIALIZATION_RECORD)).unwrap();
        materializer
            .preflight_bind_working_directory(&id, None)
            .unwrap();
        assert_eq!(
            fs::read(runtime_path.join(&id).join(MATERIALIZATION_RECORD)).unwrap(),
            record_before
        );
        assert_eq!(materializer.list_working_directories().unwrap().len(), 1);
        assert_eq!(
            fs::read_dir(runtime_path.join(".repository-agents"))
                .map(|entries| entries.count())
                .unwrap_or_default(),
            0
        );
        let binding = materializer.bind_working_directory(&id, None).unwrap();
        let environment = binding.command_environment();
        assert_eq!(environment["SSH_AUTH_SOCK"], "/dev/null");
        let ssh_command = PathBuf::from(environment["GIT_SSH_COMMAND"].clone());
        assert!(ssh_command.exists());
        let ssh_policy = fs::read_to_string(&ssh_command).unwrap();
        assert!(ssh_policy.contains("__repository-ssh"));
        assert!(!ssh_policy.contains("SSH_AUTH_SOCK"));
        assert_eq!(
            fs::read_dir(runtime_path.join(".repository-agents"))
                .map(|entries| entries.count())
                .unwrap_or_default(),
            1
        );
        assert_eq!(environment["YOI_REPOSITORY_ACCESS"], "read_write");
        let delivery_expiry_deadline = Instant::now() + Duration::from_secs(3);
        while repository_access_now_epoch_seconds() <= session_delivery_expiry
            && Instant::now() < delivery_expiry_deadline
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        std::thread::sleep(Duration::from_millis(50));
        assert!(
            ssh_command.exists(),
            "consumed delivery expiry must not revoke a live Workdir session"
        );
        assert_eq!(
            fs::read_dir(runtime_path.join(".repository-agents"))
                .map(|entries| entries.count())
                .unwrap_or_default(),
            1,
            "live Workdir session must retain its Runtime-internal agent"
        );
        let session_root = binding.root().canonicalize().unwrap();
        let session = workdir::LocalWorkdirSession::materialized_bound_with_environment(
            workdir::Workdir::new(&id),
            session_root.clone(),
            binding.cwd().canonicalize().unwrap(),
            manifest::SharedScope::new(manifest::Scope::writable(&session_root).unwrap()),
            workdir::WorkdirSessionCapabilities::ALL,
            binding.command_environment(),
            binding.retained_session_resources(),
        )
        .with_operation_resources(binding.operation_resources())
        .unwrap();
        drop(binding);
        assert!(
            ssh_command.exists(),
            "the open session owns credential authority"
        );
        workdir::WorkdirSession::close(&session).await.unwrap();
        // The closed handle and passive factory remain alive, but neither may
        // retain the revoked broker/agent resource.
        assert!(!ssh_command.exists());
        assert_eq!(
            fs::read_dir(runtime_path.join(".repository-agents"))
                .map(|entries| entries.count())
                .unwrap_or_default(),
            0
        );
        assert_eq!(
            materializer
                .bind_working_directory(&id, None)
                .unwrap_err()
                .code,
            "working_directory_remote_repository_access_required"
        );
        let mut rotated = initial_materialization.clone();
        rotated.operation_id = "operation-agent-rotated".to_string();
        rotated.ssh.as_mut().unwrap().credential_candidates[0].public_key_fingerprint =
            "key-2".into();
        rotated.ssh.as_mut().unwrap().access = server_api::RepositoryAccessMode::ReadOnly;
        materializer
            .authorize_repository_access(&WorkingDirectoryRepositoryAccessRequest {
                working_directory_id: id.clone(),
                materialization: rotated.clone(),
            })
            .unwrap();
        let rebound = materializer.bind_working_directory(&id, None).unwrap();
        assert_eq!(
            rebound.working_directory.evidence.public_key_fingerprint,
            Some("key-2".into())
        );
        let rebound_environment = rebound.command_environment();
        assert_eq!(rebound_environment["YOI_REPOSITORY_ACCESS"], "read_only");
        assert_eq!(rebound_environment["SSH_AUTH_SOCK"], "/dev/null");
        let read_only_ssh = &rebound_environment["GIT_SSH_COMMAND"];
        let read_only_policy = fs::read_to_string(read_only_ssh).unwrap();
        assert!(read_only_policy.contains("__repository-ssh"));
        assert!(!read_only_policy.contains("SSH_AUTH_SOCK"));
        assert!(!read_only_policy.contains(".repository-agents"));
        assert!(!read_only_policy.contains("known_hosts"));
        let read_only_command_policy =
            RepositorySshCommandPolicy::from_access(rotated.ssh.as_ref().unwrap()).unwrap();
        assert!(!validate_repository_ssh_args(
            &[
                "git@example.test".to_string(),
                "git-receive-pack '/repo.git'".to_string(),
            ],
            &read_only_command_policy,
        ));
        let broker_socket = fs::read_dir(runtime_path.join(REPOSITORY_ACCESS_DIR))
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.path().join("b.sock"))
            .find(|path| path.exists())
            .expect("read-only broker socket");
        assert_eq!(
            run_repository_ssh_client(&[
                broker_socket.to_string_lossy().to_string(),
                "-G".to_string(),
                "git@example.test".to_string(),
            ])
            .unwrap(),
            0
        );
        assert_eq!(
            run_repository_ssh_client(&[
                broker_socket.to_string_lossy().to_string(),
                "git@example.test".to_string(),
                "git-receive-pack '/repo.git'".to_string(),
            ])
            .unwrap(),
            126
        );
        assert!(!validate_repository_ssh_args(
            &[
                "-o".to_string(),
                "ProxyCommand=sh -c exploit".to_string(),
                "git@example.test".to_string(),
                "git-upload-pack '/repo.git'".to_string(),
            ],
            &read_only_command_policy,
        ));
        assert!(validate_repository_ssh_args(
            &[
                "-o".to_string(),
                "SendEnv=GIT_PROTOCOL".to_string(),
                "git@example.test".to_string(),
                "git-upload-pack '/repo.git'".to_string(),
            ],
            &read_only_command_policy,
        ));
        assert!(!validate_repository_ssh_args(
            &[
                "git@other.test".to_string(),
                "git-upload-pack '/repo.git'".to_string(),
            ],
            &read_only_command_policy,
        ));
        let mut port_bound_access = rotated.ssh.as_ref().unwrap().clone();
        port_bound_access.repository_uri = "ssh://git@example.test:2222/repo.git".to_string();
        let port_bound_policy =
            RepositorySshCommandPolicy::from_access(&port_bound_access).unwrap();
        assert!(validate_repository_ssh_args(
            &[
                "-p".to_string(),
                "2222".to_string(),
                "git@example.test".to_string(),
                "git-upload-pack '/repo.git'".to_string(),
            ],
            &port_bound_policy,
        ));
        assert!(!validate_repository_ssh_args(
            &[
                "-p".to_string(),
                "22".to_string(),
                "git@example.test".to_string(),
                "git-upload-pack '/repo.git'".to_string(),
            ],
            &port_bound_policy,
        ));
        assert!(!validate_repository_ssh_args(
            &[
                "git@example.test".to_string(),
                "git-upload-pack '/other.git'".to_string(),
            ],
            &read_only_command_policy,
        ));
        assert_eq!(
            git_stdout(rebound.root(), ["config", "--get", "remote.origin.pushurl"],).unwrap(),
            "yoi-read-only://repository-push-disabled"
        );
        drop(rebound);
        assert!(!broker_socket.exists());

        let mut read_write = rotated;
        read_write.operation_id = "operation-agent-read-write".to_string();
        read_write.ssh.as_mut().unwrap().credential_candidates[0].public_key_fingerprint =
            "key-3".into();
        read_write.ssh.as_mut().unwrap().access = server_api::RepositoryAccessMode::ReadWrite;
        let read_write_command_policy =
            RepositorySshCommandPolicy::from_access(read_write.ssh.as_ref().unwrap()).unwrap();
        materializer
            .authorize_repository_access(&WorkingDirectoryRepositoryAccessRequest {
                working_directory_id: id.clone(),
                materialization: read_write,
            })
            .unwrap();
        let rebound = materializer.bind_working_directory(&id, None).unwrap();
        assert_eq!(
            rebound.command_environment()["YOI_REPOSITORY_ACCESS"],
            "read_write"
        );
        assert_eq!(rebound.command_environment()["SSH_AUTH_SOCK"], "/dev/null");
        assert!(validate_repository_ssh_args(
            &[
                "git@example.test".to_string(),
                "git-receive-pack '/repo.git'".to_string(),
            ],
            &read_write_command_policy,
        ));
        assert!(!validate_repository_ssh_args(
            &[
                "git@example.test".to_string(),
                "git-receive-pack '/other.git'".to_string(),
            ],
            &read_write_command_policy,
        ));
        assert!(git_stdout(rebound.root(), ["config", "--get", "remote.origin.pushurl"],).is_err());
        drop(rebound);

        let mut expired = initial_materialization;
        expired.ssh.as_mut().unwrap().expires_at_epoch_seconds = 1;
        assert_eq!(
            materializer
                .authorize_repository_access(&WorkingDirectoryRepositoryAccessRequest {
                    working_directory_id: id.clone(),
                    materialization: expired,
                })
                .unwrap_err()
                .code,
            "working_directory_repository_access_expired"
        );
        let restored = RuntimeGitMaterializer::new(runtime_path);
        assert_eq!(
            restored.bind_working_directory(&id, None).unwrap_err().code,
            "working_directory_remote_repository_access_required"
        );
        #[cfg(target_os = "linux")]
        {
            // Real SSH reauthorization updated access evidence repeatedly, but
            // did not replace this materialization or require manual recovery.
            // Status does not inspect content; cleanup still verifies it below.
            assert_eq!(
                restored
                    .working_directory_status(&id)
                    .unwrap()
                    .summary
                    .cleanliness
                    .as_deref(),
                Some("unknown")
            );
            restored.cleanup_working_directory(&id).unwrap();
            assert!(!restored.working_directory_root(&id).exists());
        }
    }

    #[test]
    fn read_only_repository_access_disables_default_push_target() {
        let repo = create_clean_repo();
        let runtime_root = tempfile::tempdir().unwrap();
        let materializer = RuntimeGitMaterializer::new(runtime_root.path());
        let mut request = request(repo.path());
        request.materialization = Some(crate::catalog::RepositoryMaterializationContext {
            workspace_id: "workspace-1".to_string(),
            runtime_id: "runtime-1".to_string(),
            operation_id: "operation-read-only".to_string(),
            config_projection_digest: "sha256:projection".to_string(),
            ssh: Some(crate::catalog::RepositorySshMaterializationAccess {
                credential_candidates: vec![crate::catalog::RepositorySshCredentialCandidate {
                    credential_id: "credential-1".to_string(),
                    public_key_fingerprint: "key-1".into(),
                    private_key: crate::catalog::SensitiveString::new("PRIVATE KEY placeholder"),
                }],
                host_trust_id: "trust-1".to_string(),
                host_key_fingerprint: "key-1".into(),
                access: server_api::RepositoryAccessMode::ReadOnly,
                expires_at_epoch_seconds: u64::MAX,
                repository_id: "repo-main".to_string(),
                repository_source_fingerprint: "sha256:test".to_string(),
                repository_uri: "ssh://git@example.test/repo.git".to_string(),
                secret_resource: repository_resource_handle(),
                known_hosts_entry: crate::catalog::SensitiveString::new(
                    "example.test ssh-ed25519 placeholder",
                ),
            }),
        });

        let binding = materializer.create(&request).unwrap();
        assert_eq!(
            git_stdout(binding.root(), ["config", "--get", "remote.origin.pushurl"],).unwrap(),
            "yoi-read-only://repository-push-disabled"
        );
    }

    #[test]
    fn selector_is_not_accepted_as_a_git_option_or_refspec() {
        let repo = create_clean_repo();
        let runtime_root = tempfile::tempdir().unwrap();
        let materializer = RuntimeGitMaterializer::new(runtime_root.path());
        for selector in ["--upload-pack=evil", "refs/heads/main:evil", "main@{1}"] {
            let mut request = request(repo.path());
            request.repository.selector = Some(RepositorySelector::from(selector));
            assert_eq!(
                materializer
                    .materialize(&worker_ref(1), &request)
                    .unwrap_err()
                    .code,
                "working_directory_repository_selector_invalid"
            );
        }
    }

    #[test]
    fn repository_ssh_output_flushes_every_protocol_chunk() {
        struct ChunkReader {
            chunks: std::collections::VecDeque<&'static [u8]>,
        }
        impl Read for ChunkReader {
            fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                let Some(chunk) = self.chunks.pop_front() else {
                    return Ok(0);
                };
                buffer[..chunk.len()].copy_from_slice(chunk);
                Ok(chunk.len())
            }
        }
        #[derive(Default)]
        struct FlushRecorder {
            pending: Vec<u8>,
            flushed: Vec<Vec<u8>>,
        }
        impl Write for FlushRecorder {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.pending.extend_from_slice(bytes);
                Ok(bytes.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                self.flushed.push(std::mem::take(&mut self.pending));
                Ok(())
            }
        }

        let mut reader = ChunkReader {
            chunks: std::collections::VecDeque::from([&b"0008"[..], &b"NAK\n"[..]]),
        };
        let mut writer = FlushRecorder::default();
        assert_eq!(
            copy_streaming(&mut reader, &mut writer, "test_protocol").unwrap(),
            8
        );
        assert_eq!(writer.flushed, [b"0008".to_vec(), b"NAK\n".to_vec()]);
    }

    #[test]
    fn repository_git_stderr_is_classified_without_exposing_raw_output() {
        let cases: &[(&[u8], &str)] = &[
            (
                b"git@example.test: Permission denied (publickey).\n",
                "working_directory_repository_authentication_failed",
            ),
            (
                b"Host key verification failed.\n",
                "working_directory_repository_host_trust_failed",
            ),
            (
                b"ssh: connect to host example.test port 22: Connection timed out\n",
                "working_directory_repository_connection_failed",
            ),
            (
                b"Repository SSH operation denied\n",
                "working_directory_repository_access_denied",
            ),
        ];
        for (stderr, expected_code) in cases {
            let diagnostic = repository_git_failure_diagnostic(
                WorkdirManagementReason::RepositoryCloneFailed,
                stderr,
            );
            assert_eq!(&diagnostic.code, expected_code);
            assert!(!diagnostic.message.contains("example.test"));
        }
    }

    #[test]
    fn repository_ssh_client_completion_does_not_wait_for_parent_stdin() {
        let (data, _broker_data) = UnixStream::pair().unwrap();
        let (status, mut broker_status) = UnixStream::pair().unwrap();
        broker_status.write_all(b"0\n").unwrap();
        broker_status.shutdown(Shutdown::Write).unwrap();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (finished_tx, finished_rx) = std::sync::mpsc::channel();
        let input_thread = std::thread::spawn(move || {
            release_rx.recv().unwrap();
            finished_tx.send(()).unwrap();
        });
        let error_thread = std::thread::spawn(|| {});

        assert_eq!(
            complete_repository_ssh_client(data, input_thread, error_thread, status).unwrap(),
            0
        );
        release_tx.send(()).unwrap();
        finished_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("detached stdin pump exits after its input closes");
    }

    #[test]
    fn scp_like_ssh_source_is_validated_and_authorized() {
        let uri = "git@example.test:team/repo.git";
        let source = parse_repository_ssh_source(uri).expect("SCP-like source parses");
        assert_eq!(source.host, "example.test");
        assert_eq!(source.username.as_deref(), Some("git"));
        assert_eq!(source.port, None);
        assert_eq!(source.repository_path, "team/repo.git");

        let mut access = repository_ssh_access();
        access.repository_uri = uri.to_string();
        access.known_hosts_entry =
            crate::catalog::SensitiveString::new("example.test ssh-ed25519 placeholder");
        let policy = RepositorySshCommandPolicy::from_access(&access).unwrap();
        assert_eq!(policy.host, "example.test");
        assert_eq!(policy.username.as_deref(), Some("git"));
        assert_eq!(policy.repository_path, "team/repo.git");

        let mut request = request(Path::new("."));
        request.repository.source = server_api::RepositorySource {
            kind: server_api::RepositorySourceKind::Ssh,
            uri: uri.to_string(),
        };
        request.materialization = Some(crate::catalog::RepositoryMaterializationContext {
            workspace_id: "workspace-1".to_string(),
            runtime_id: "runtime-1".to_string(),
            operation_id: "operation-1".to_string(),
            config_projection_digest: "sha256:projection".to_string(),
            ssh: Some(access),
        });
        validate_remote_source_uri(&request).unwrap();

        for invalid in [
            "git@example.test:",
            "@example.test:team/repo.git",
            "git@:team/repo.git",
            "git@example.test:-upload-pack",
            "git@example.test:team/repo.git?ref=main",
        ] {
            assert!(
                parse_repository_ssh_source(invalid).is_none(),
                "invalid SCP-like source was accepted: {invalid}"
            );
        }
    }

    #[test]
    fn remote_source_rejects_uri_credentials_and_mismatched_host_trust() {
        let repo = create_clean_repo();
        let runtime_root = tempfile::tempdir().unwrap();
        let materializer = RuntimeGitMaterializer::new(runtime_root.path());
        let context = |ssh| crate::catalog::RepositoryMaterializationContext {
            workspace_id: "workspace-1".to_string(),
            runtime_id: "runtime-1".to_string(),
            operation_id: "operation-1".to_string(),
            config_projection_digest: "sha256:projection".to_string(),
            ssh,
        };

        let mut https = request(repo.path());
        https.repository.source = server_api::RepositorySource {
            kind: server_api::RepositorySourceKind::Https,
            uri: "https://token@example.test/repo.git".to_string(),
        };
        https.materialization = Some(context(None));
        assert_eq!(
            materializer
                .materialize(&worker_ref(1), &https)
                .unwrap_err()
                .code,
            "working_directory_repository_source_invalid"
        );

        let mut http = request(repo.path());
        http.repository.source = serde_json::from_value(serde_json::json!({
            "kind": "http",
            "uri": "http://example.test/repo.git",
        }))
        .unwrap();
        http.materialization = Some(context(None));
        let git_invocations_before = test_repository_git_invocation_count();
        let error = materializer
            .materialize(&worker_ref(3), &http)
            .expect_err("historical plain HTTP source must fail before Git execution");
        assert_eq!(
            error.code,
            "working_directory_repository_plain_http_unsupported"
        );
        assert!(error.message.contains("HTTPS or SSH"));
        assert_eq!(
            test_repository_git_invocation_count(),
            git_invocations_before,
            "plain HTTP rejection must occur before invoking Git"
        );

        for (offset, kind) in [
            server_api::RepositorySourceKind::LocalPath,
            server_api::RepositorySourceKind::File,
            server_api::RepositorySourceKind::Https,
        ]
        .into_iter()
        .enumerate()
        {
            let mut mismatched_http = request(repo.path());
            mismatched_http.repository.source = server_api::RepositorySource {
                kind,
                uri: "http://example.test/repo.git".to_string(),
            };
            let git_invocations_before = test_repository_git_invocation_count();
            let error = materializer
                .materialize(&worker_ref(4 + offset as u64), &mismatched_http)
                .expect_err("plain HTTP URI must fail regardless of its declared source kind");
            assert_eq!(
                error.code,
                "working_directory_repository_plain_http_unsupported"
            );
            assert_eq!(
                test_repository_git_invocation_count(),
                git_invocations_before,
                "mismatched plain HTTP source must fail before invoking Git"
            );
        }

        let mut ssh = request(repo.path());
        ssh.repository.source = server_api::RepositorySource {
            kind: server_api::RepositorySourceKind::Ssh,
            uri: "ssh://git@example.test/repo.git".to_string(),
        };
        ssh.materialization = Some(context(Some(
            crate::catalog::RepositorySshMaterializationAccess {
                credential_candidates: vec![crate::catalog::RepositorySshCredentialCandidate {
                    credential_id: "credential-1".to_string(),
                    public_key_fingerprint: "key-1".into(),
                    private_key: crate::catalog::SensitiveString::new("PRIVATE KEY placeholder"),
                }],
                host_trust_id: "trust-1".to_string(),
                host_key_fingerprint: "key-1".into(),
                access: server_api::RepositoryAccessMode::ReadOnly,
                expires_at_epoch_seconds: u64::MAX,
                repository_id: "repo-main".to_string(),
                repository_source_fingerprint: "sha256:test".to_string(),
                repository_uri: "ssh://git@example.test/repo.git".to_string(),
                secret_resource: repository_resource_handle(),
                known_hosts_entry: crate::catalog::SensitiveString::new(
                    "other.test ssh-ed25519 placeholder",
                ),
            },
        )));
        assert_eq!(
            materializer
                .materialize(&worker_ref(2), &ssh)
                .unwrap_err()
                .code,
            "working_directory_remote_repository_host_trust_mismatch"
        );
    }

    #[test]
    fn unsupported_remote_and_non_git_provider_return_typed_diagnostics() {
        let runtime_root = tempfile::tempdir().unwrap();
        let materializer = RuntimeGitMaterializer::new(runtime_root.path());
        let mut remote = request(Path::new("."));
        remote.repository.source = server_api::RepositorySource {
            kind: server_api::RepositorySourceKind::Ssh,
            uri: "ssh://git@example.invalid/repo.git".to_string(),
        };
        remote.materialization = Some(crate::catalog::RepositoryMaterializationContext {
            workspace_id: "workspace-1".to_string(),
            runtime_id: "runtime-1".to_string(),
            operation_id: "operation-1".to_string(),
            config_projection_digest: "sha256:projection".to_string(),
            ssh: None,
        });
        let error = materializer
            .materialize(&worker_ref(1), &remote)
            .unwrap_err();
        assert_eq!(
            error.code,
            "working_directory_remote_repository_access_required"
        );

        let mut non_git = remote;
        non_git.repository.provider = "archive".to_string();
        non_git.repository.source.uri = ".".to_string();
        let error = materializer
            .materialize(&worker_ref(2), &non_git)
            .unwrap_err();
        assert_eq!(
            error.code,
            "working_directory_repository_provider_unsupported"
        );
    }

    #[test]
    fn working_directory_binds_safe_relative_cwd_and_lists_without_paths() {
        let repo = create_clean_repo();
        fs::create_dir_all(repo.path().join("crates/yoi")).unwrap();
        fs::write(repo.path().join("crates/yoi/lib.rs"), "// ok\n").unwrap();
        git(repo.path(), &["add", "crates/yoi/lib.rs"]);
        git(repo.path(), &["commit", "-m", "add crate"]);
        let runtime_root = tempfile::tempdir().unwrap();
        let materializer = RuntimeGitMaterializer::new(runtime_root.path());
        let working_directory = materializer.create(&request(repo.path())).unwrap();

        let bound = materializer
            .bind_working_directory(&working_directory.working_directory.id, Some("crates/yoi"))
            .unwrap();
        assert_eq!(bound.cwd.file_name().unwrap(), "yoi");
        let listed = materializer.list_working_directories().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(
            listed[0].summary.working_directory_id,
            working_directory.working_directory.id
        );
        assert_eq!(listed[0].summary.creation_selector.as_deref(), Some("HEAD"));
        assert_eq!(listed[0].summary.current_selector, None);
        assert_eq!(
            listed[0].summary.current_ref,
            listed[0].summary.creation_ref
        );
    }

    #[test]
    fn working_directory_observes_current_selector_and_ref_without_changing_creation_evidence() {
        let repo = create_clean_repo();
        let runtime_root = tempfile::tempdir().unwrap();
        let materializer = RuntimeGitMaterializer::new(runtime_root.path());
        let working_directory = materializer.create(&request(repo.path())).unwrap();
        let bound = materializer
            .bind_working_directory(&working_directory.working_directory.id, None)
            .unwrap();
        let initial_ref = bound.status().summary.creation_ref.expect("creation ref");

        git(&bound.root, &["switch", "-c", "observed-branch"]);
        git(&bound.root, &["config", "user.name", "Yoi Test"]);
        git(
            &bound.root,
            &["config", "user.email", "test@example.invalid"],
        );
        fs::write(bound.root.join("observed.txt"), "observed\n").unwrap();
        git(&bound.root, &["add", "observed.txt"]);
        git(&bound.root, &["commit", "-m", "advance workdir"]);

        let summary = materializer.list_working_directories().unwrap()[0]
            .summary
            .clone();
        assert_eq!(summary.creation_selector.as_deref(), Some("HEAD"));
        assert_eq!(summary.creation_ref.as_deref(), Some(initial_ref.as_str()));
        assert_eq!(summary.current_selector.as_deref(), Some("observed-branch"));
        assert_ne!(summary.current_ref.as_deref(), Some(initial_ref.as_str()));
        assert!(summary.creation_tree.is_some());
        assert!(summary.current_tree.is_some());
        assert_ne!(summary.current_tree, summary.creation_tree);
        assert!(summary.observed_at_epoch_seconds.is_some());
        assert_eq!(summary.cleanliness.as_deref(), Some("clean"));

        fs::write(bound.root.join("dirty.txt"), "dirty\n").unwrap();
        let dirty = materializer.list_working_directories().unwrap()[0]
            .summary
            .clone();
        assert_eq!(dirty.creation_ref, summary.creation_ref);
        assert_eq!(dirty.current_ref, summary.current_ref);
        assert_eq!(dirty.current_tree, summary.current_tree);
        assert_eq!(dirty.cleanliness.as_deref(), Some("dirty"));
        assert!(dirty.observed_at_epoch_seconds.is_some());
    }

    #[test]
    fn relative_cwd_rejects_absolute_parent_nonexistent_file_and_symlink_escape() {
        let repo = create_clean_repo();
        fs::create_dir_all(repo.path().join("inside")).unwrap();
        fs::write(repo.path().join("inside/file.txt"), "file\n").unwrap();
        git(repo.path(), &["add", "inside/file.txt"]);
        git(repo.path(), &["commit", "-m", "add inside"]);
        let runtime_root = tempfile::tempdir().unwrap();
        let materializer = RuntimeGitMaterializer::new(runtime_root.path());
        let working_directory = materializer.create(&request(repo.path())).unwrap();

        assert_eq!(
            materializer
                .bind_working_directory(&working_directory.working_directory.id, Some("/tmp"))
                .unwrap_err()
                .code,
            "working_directory_relative_cwd_invalid"
        );
        assert_eq!(
            materializer
                .bind_working_directory(&working_directory.working_directory.id, Some("../outside"))
                .unwrap_err()
                .code,
            "working_directory_relative_cwd_invalid"
        );
        assert_eq!(
            materializer
                .bind_working_directory(&working_directory.working_directory.id, Some("missing"))
                .unwrap_err()
                .code,
            "working_directory_relative_cwd_unavailable"
        );
        assert_eq!(
            materializer
                .bind_working_directory(
                    &working_directory.working_directory.id,
                    Some("inside/file.txt")
                )
                .unwrap_err()
                .code,
            "working_directory_relative_cwd_escape_rejected"
        );

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("/tmp", working_directory.root().join("escape")).unwrap();
            assert_eq!(
                materializer
                    .bind_working_directory(&working_directory.working_directory.id, Some("escape"))
                    .unwrap_err()
                    .code,
                "working_directory_relative_cwd_escape_rejected"
            );
        }
    }

    #[test]
    fn corrupted_working_directory_without_removal_authority_is_retained() {
        let runtime_root = tempfile::tempdir().unwrap();
        let materializer = RuntimeGitMaterializer::new(runtime_root.path());
        let working_directory_id = "workdir-corrupted";
        let root = materializer.working_directory_root(working_directory_id);
        fs::create_dir_all(root.join(CHECKOUT_DIR)).unwrap();
        fs::write(root.join(MATERIALIZATION_RECORD), b"not-json").unwrap();

        let status = materializer
            .working_directory_status(working_directory_id)
            .unwrap();
        assert_eq!(status.summary.status, WorkingDirectoryStatusKind::Corrupted);

        let error = materializer
            .cleanup_working_directory(working_directory_id)
            .unwrap_err();
        assert_eq!(error.code, "working_directory_cleanup_ownership_unknown");
        assert!(root.exists());
    }

    fn materialization_context(
        ssh: Option<RepositorySshMaterializationAccess>,
    ) -> crate::catalog::RepositoryMaterializationContext {
        crate::catalog::RepositoryMaterializationContext {
            workspace_id: "workspace-1".to_string(),
            runtime_id: "runtime-1".to_string(),
            operation_id: "operation-1".to_string(),
            config_projection_digest: "sha256:projection".to_string(),
            ssh,
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn live_session_resources_block_cleanup_until_last_clone_drops() {
        let repo = create_clean_repo();
        let runtime_root = tempfile::tempdir().unwrap();
        let materializer = RuntimeGitMaterializer::new(runtime_root.path());
        let binding = materializer.create(&request(repo.path())).unwrap();
        let id = &binding.working_directory.id;
        // Read bindings and materializer clones must share the same admission.
        let restored = materializer.bind_working_directory(id, None).unwrap();
        let resources = restored.session_resources().unwrap();
        let resource_clone = resources.clone();
        let second_resources = binding.session_resources().unwrap();
        let clone = materializer.clone();

        for _ in 0..2 {
            assert_eq!(
                clone.cleanup_working_directory(id).unwrap_err().code,
                "working_directory_cleanup_resource_busy"
            );
        }
        assert!(binding.root().join("README.md").exists());
        drop(resources);
        drop(second_resources);
        assert_eq!(
            clone.cleanup_working_directory(id).unwrap_err().code,
            "working_directory_cleanup_resource_busy"
        );
        drop(resource_clone);
        clone.cleanup_working_directory(id).unwrap();
        // Both bindings are still alive and passive after resource release.
        assert!(!binding.working_directory_root().exists());
        assert!(!restored.root().exists());
    }

    #[test]
    fn active_cleanup_rejects_creation_and_access_before_effects() {
        let repo = tempfile::tempdir().unwrap();
        let runtime_root = tempfile::tempdir().unwrap();
        let materializer = RuntimeGitMaterializer::new(runtime_root.path());
        let id = "workdir-cleanup-active";
        let cleanup = materializer.occupancy.acquire_cleanup(id).unwrap();
        let mut create_request = request(repo.path());
        create_request.backend_workdir_id = Some(id.to_string());
        let access_request = WorkingDirectoryRepositoryAccessRequest {
            working_directory_id: id.to_string(),
            materialization: materialization_context(Some(repository_ssh_access())),
        };

        assert_eq!(
            materializer.create(&create_request).unwrap_err().code,
            "working_directory_cleanup_resource_busy"
        );
        assert_eq!(
            materializer
                .materialize(&worker_ref(1), &create_request)
                .unwrap_err()
                .code,
            "working_directory_cleanup_resource_busy"
        );
        assert_eq!(
            materializer
                .authorize_repository_access(&access_request)
                .unwrap_err()
                .code,
            "working_directory_cleanup_resource_busy"
        );
        assert_eq!(
            materializer
                .bind_working_directory(id, None)
                .unwrap_err()
                .code,
            "working_directory_cleanup_resource_busy"
        );
        assert!(!materializer.working_directory_root(id).exists());
        assert_eq!(materializer.repository_access.pending_count(), 0);
        drop(cleanup);
        // The cleanup reservation was transient, not a persisted lifecycle.
        assert_ne!(
            materializer.create(&create_request).unwrap_err().code,
            "working_directory_cleanup_resource_busy"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn active_cleanup_rejects_existing_binding_resources_but_not_other_ids() {
        let repo = create_clean_repo();
        let runtime_root = tempfile::tempdir().unwrap();
        let materializer = RuntimeGitMaterializer::new(runtime_root.path());
        let binding = materializer.create(&request(repo.path())).unwrap();
        let id = &binding.working_directory.id;
        let cleanup = materializer.occupancy.acquire_cleanup(id).unwrap();
        assert_eq!(
            binding.session_resources().unwrap_err().code,
            "working_directory_cleanup_resource_busy"
        );
        assert_eq!(
            materializer.cleanup_working_directory(id).unwrap_err().code,
            "working_directory_cleanup_resource_busy"
        );
        let other = materializer.create(&request(repo.path())).unwrap();
        let other_resources = other.session_resources().unwrap();
        drop(other_resources);
        materializer
            .cleanup_working_directory(&other.working_directory.id)
            .unwrap();
        drop(cleanup);
        let resources = binding.session_resources().unwrap();
        drop(resources);
        materializer.cleanup_working_directory(id).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cleanup_error_releases_lease_for_session_and_safe_retry() {
        let repo = create_clean_repo();
        let runtime_root = tempfile::tempdir().unwrap();
        let materializer = RuntimeGitMaterializer::new(runtime_root.path());
        let binding = materializer.create(&request(repo.path())).unwrap();
        let changed = binding.root().join("untracked.txt");
        fs::write(&changed, "preserve me\n").unwrap();
        assert_eq!(
            materializer
                .cleanup_working_directory(&binding.working_directory.id)
                .unwrap_err()
                .code,
            "working_directory_cleanup_changes_present"
        );
        let resources = binding.session_resources().unwrap();
        fs::remove_file(changed).unwrap();
        drop(resources);
        materializer
            .cleanup_working_directory(&binding.working_directory.id)
            .unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn legacy_evidence_normalization_is_excluded_by_cleanup_and_cleanup_reads_do_not_rewrite() {
        let repo = create_clean_repo();
        let runtime_root = tempfile::tempdir().unwrap();
        let materializer = RuntimeGitMaterializer::new(runtime_root.path());
        let binding = materializer.create(&request(repo.path())).unwrap();
        let id = &binding.working_directory.id;
        let path = binding
            .working_directory_root()
            .join(MATERIALIZATION_RECORD);
        let mut legacy: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let expected_evidence = legacy["working_directory"]["evidence"].clone();
        legacy["working_directory"]["evidence"]["obsolete_test_attribute"] = serde_json::json!(7);
        let original = serde_json::to_vec_pretty(&legacy).unwrap();
        fs::write(&path, &original).unwrap();

        let cleanup = materializer.occupancy.acquire_cleanup(id).unwrap();
        assert_eq!(
            materializer.read_binding(id).unwrap_err().code,
            "working_directory_cleanup_resource_busy"
        );
        drop(cleanup);
        // Actual cleanup admission reads the legacy record without rewriting it
        // before change protection has admitted removal.
        fs::write(binding.root.join("README.md"), "preserve change").unwrap();
        assert_eq!(
            materializer.cleanup_working_directory(id).unwrap_err().code,
            "working_directory_cleanup_changes_present"
        );
        assert_eq!(fs::read(&path).unwrap(), original);
        git(binding.root(), &["restore", "README.md"]);

        materializer.read_binding(id).unwrap();
        let canonical: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            canonical["working_directory"]["evidence"],
            expected_evidence
        );
        materializer.cleanup_working_directory(id).unwrap();
        assert!(!binding.working_directory_root().exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn removed_binding_cannot_activate_against_recreated_same_id() {
        let repo = create_clean_repo();
        let runtime_root = tempfile::tempdir().unwrap();
        let materializer = RuntimeGitMaterializer::new(runtime_root.path());
        let mut create = request(repo.path());
        create.backend_workdir_id = Some("workdir-reused-id".into());
        let old = materializer.create(&create).unwrap();
        materializer
            .cleanup_working_directory(&old.working_directory.id)
            .unwrap();
        assert_eq!(
            old.session_resources().unwrap_err().code,
            "working_directory_not_found"
        );
        let fresh = materializer.create(&create).unwrap();
        assert_eq!(
            old.session_resources().unwrap_err().code,
            "working_directory_not_found"
        );
        let resources = fresh.session_resources().unwrap();
        assert_eq!(
            materializer
                .cleanup_working_directory(&fresh.working_directory.id)
                .unwrap_err()
                .code,
            "working_directory_cleanup_resource_busy"
        );
        drop(resources);
        materializer
            .cleanup_working_directory(&fresh.working_directory.id)
            .unwrap();
    }

    #[test]
    fn same_id_creation_is_exclusive_and_never_adopts_existing_partial_root() {
        let repo = tempfile::tempdir().unwrap();
        let runtime_root = tempfile::tempdir().unwrap();
        let materializer = RuntimeGitMaterializer::new(runtime_root.path());
        let id = "workdir-creation-owner";
        let mut create = request(repo.path());
        create.backend_workdir_id = Some(id.into());
        let creation = materializer.occupancy.acquire_creation(id).unwrap();
        assert_eq!(
            materializer.clone().create(&create).unwrap_err().code,
            "working_directory_cleanup_resource_busy"
        );
        assert_eq!(
            materializer
                .bind_working_directory(id, None)
                .unwrap_err()
                .code,
            "working_directory_cleanup_resource_busy"
        );
        assert_eq!(
            materializer.cleanup_working_directory(id).unwrap_err().code,
            "working_directory_cleanup_resource_busy"
        );
        assert!(!materializer.working_directory_root(id).exists());
        drop(creation);
        let partial = materializer.working_directory_root(id);
        fs::create_dir(&partial).unwrap();
        fs::write(
            partial.join("owner-content"),
            "preserve partial removal state",
        )
        .unwrap();
        assert_eq!(
            materializer.create(&create).unwrap_err().code,
            "working_directory_exists"
        );
        assert_eq!(
            fs::read_to_string(partial.join("owner-content")).unwrap(),
            "preserve partial removal state"
        );
    }

    #[test]
    fn failed_access_preparation_does_not_strand_a_creation_root() {
        let repo = tempfile::tempdir().unwrap();
        let runtime_root = tempfile::tempdir().unwrap();
        let materializer = RuntimeGitMaterializer::new(runtime_root.path());
        let mut create = request(repo.path());
        create.backend_workdir_id = Some("workdir-access-setup-failure".into());
        let mut ssh = repository_ssh_access();
        ssh.known_hosts_entry =
            crate::catalog::SensitiveString::new("example.test ssh-ed25519 placeholder");
        create.repository.source = server_api::RepositorySource {
            kind: server_api::RepositorySourceKind::Ssh,
            uri: ssh.repository_uri.clone(),
        };
        create.materialization = Some(materialization_context(Some(ssh)));
        // A local storage failure stops access setup before any SSH transport or
        // agent can start. The materialization must remain retryable, not adopted.
        fs::write(
            runtime_root.path().join(REPOSITORY_ACCESS_DIR),
            "storage obstruction",
        )
        .unwrap();
        assert_eq!(
            materializer.create(&create).unwrap_err().code,
            "working_directory_repository_access_setup_failed"
        );
        assert!(
            !materializer
                .working_directory_root(create.backend_workdir_id.as_deref().unwrap())
                .exists()
        );
    }

    #[test]
    fn failed_creation_and_access_release_use_leases() {
        let repo = tempfile::tempdir().unwrap();
        let runtime_root = tempfile::tempdir().unwrap();
        let materializer = RuntimeGitMaterializer::new(runtime_root.path());
        let id = "workdir-effect-errors";
        let mut create_request = request(repo.path());
        create_request.backend_workdir_id = Some(id.to_string());
        // Validation fails after admission but before effects.
        create_request.repository.provider = "unsupported".to_string();
        assert_eq!(
            materializer.create(&create_request).unwrap_err().code,
            "working_directory_repository_provider_unsupported"
        );
        drop(materializer.occupancy.acquire_cleanup(id).unwrap());
        // A clone failure has already created the target and must also release
        // admission after rolling its filesystem effects back.
        create_request.repository.provider = "git".to_string();
        assert_eq!(
            materializer.create(&create_request).unwrap_err().code,
            "working_directory_repository_clone_failed"
        );
        assert!(!materializer.working_directory_root(id).exists());
        drop(materializer.occupancy.acquire_cleanup(id).unwrap());
        let access_request = WorkingDirectoryRepositoryAccessRequest {
            working_directory_id: id.to_string(),
            materialization: materialization_context(None),
        };
        assert_eq!(
            materializer
                .authorize_repository_access(&access_request)
                .unwrap_err()
                .code,
            "working_directory_remote_repository_access_required"
        );
        drop(materializer.occupancy.acquire_cleanup(id).unwrap());
        assert!(materializer.bind_working_directory(id, None).is_err());
        drop(materializer.occupancy.acquire_cleanup(id).unwrap());
    }

    #[test]
    fn cleanup_working_directory_removes_clone_and_record() {
        let repo = create_clean_repo();
        let runtime_root = tempfile::tempdir().unwrap();
        let materializer = RuntimeGitMaterializer::new(runtime_root.path());
        let binding = materializer
            .materialize(&worker_ref(1), &request(repo.path()))
            .unwrap();
        let root = binding.root.clone();
        let record_root = binding.working_directory_root().to_path_buf();

        let status = materializer
            .cleanup_working_directory(&binding.working_directory.id)
            .unwrap();

        assert_eq!(status.summary.status, WorkingDirectoryStatusKind::NotFound);
        assert!(!root.exists());
        assert!(!record_root.exists());
    }
}
