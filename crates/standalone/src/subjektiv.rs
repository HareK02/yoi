//! Subjects in operator-managed state scopes and explicit Host capabilities.
//!
//! Issues durable storage-scope identity in a private state directory; the shared domain issues
//! Subject IDs. Cwd, Worker names, and Profiles are not sharing boundaries. Rejects symlinks and
//! non-private nodes; delegates schema/migration to `subjektiv` and connection policy to `feature-storage`.
//!
//! The Host holds each selected Subject's exclusive kernel lease through body execution and
//! confirmed delegated Job cleanup. Kernel lock release never clears durable body ownership:
//! shutdown/process death permits only the same body to restore, not a replacement to start.
//! Explicit disconnection requires actual Controller quiescence and final Journal completion;
//! storage then revokes that writer lifetime before the lease is released. Uncertain cleanup
//! retains leases. Launches without a selected Subject do not implicitly connect this store.
//!
//! The selected Subject's Job store is shared across Workers; the generic Jobs service owns execution
//! and cleanup. Consolidation grants allow only immutable candidate batches and limited operations,
//! not body leases or parent filesystems. Startup pending processing follows Host connections.
//! Execution receipts and domain results are reconciled without blindly replaying effects;
//! delivery failures for accepted results do not trigger model reexecution. Memory application
//! and surface repair use shared-domain CAS/receipts.

mod admission;
mod authority;
use admission::{ConsolidationAdmission, schedule_job};
pub(crate) mod journal;
pub(crate) use journal::prepare_worker_deletion;

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

use feature_storage::FeatureStorage;
use fs4::fs_std::FileExt;
use protocol::session_failure::{SessionPrincipal, SessionRegistrationCause};
use serde::{Deserialize, Serialize};
use server_api::*;
use subjektiv::{SubjectRecord, SubjectRole, SubjectSessionAttribution, SubjektivStore};
use worker::subjektiv::{
    SubjektivHost, SubjektivHostContext, SubjektivHostError, SubjektivHostSettings,
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StandaloneSubjectBinding {
    pub scope_id: String,
    pub subject_id: String,
}

#[derive(Debug, thiserror::Error)]
pub enum SubjectError {
    #[error("local Subject storage: {0}")]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Domain(#[from] subjektiv::SubjektivError),
    #[error(transparent)]
    Journal(#[from] subjektiv::journal::JournalError),
    #[error(transparent)]
    Storage(#[from] feature_storage::FeatureStorageError),
    #[error("local Subject Job shutdown: {0}")]
    JobShutdown(#[from] crate::jobs::JobServiceError),
    #[error("local Subject Job migration: {0}")]
    JobMigration(#[from] crate::jobs::JobStoreError),
    #[error("local Subject storage metadata: {0}")]
    Json(#[from] serde_json::Error),
    #[error("local Subject storage permission or identity is invalid: {0}")]
    InvalidScope(String),
    #[error("Subject `{0}` is already active; its kernel lease cannot be replaced")]
    Active(String),
}

/// Explicit operator create/list surface, not a model-accessible database handle.
pub struct StandaloneSubjects {
    state_root: PathBuf,
    root: PathBuf,
    scope_id: String,
    memory_language: String,
    manager: FeatureStorage,
    store: SubjektivStore,
    // Retain the registration only for fixture-local SQLite connection policy.
    #[cfg(test)]
    registration: feature_storage::RegisteredFeature,
    permissions: Mutex<worker::feature::permissions::FeaturePermissionRegistry>,
}

impl StandaloneSubjects {
    pub fn open(state_dir: impl AsRef<Path>) -> Result<Self, SubjectError> {
        Self::open_inner(state_dir.as_ref(), true)
    }

    pub(crate) fn open_existing(state_dir: &Path) -> Result<Self, SubjectError> {
        Self::open_inner(state_dir, false)
    }

    fn open_inner(state_dir: &Path, create: bool) -> Result<Self, SubjectError> {
        if create {
            private_dir(state_dir, true)?;
        }
        validate_directory(state_dir, true)?;
        let state_root = fs::canonicalize(state_dir)?;
        let root = state_root.join("subjektiv");
        if create {
            private_dir(&root, true)?;
        }
        validate_directory(&root, true)?;
        let init_lock = private_file(&root.join("scope.lock"), create)?;
        init_lock.lock_exclusive()?;
        let scope_path = root.join("scope.json");
        let scope_id: String = match fs::symlink_metadata(&scope_path) {
            Ok(_) => {
                validate_file(&scope_path)?;
                serde_json::from_slice(&fs::read(&scope_path)?)?
            }
            Err(e) if create && e.kind() == std::io::ErrorKind::NotFound => {
                let id = uuid::Uuid::now_v7().to_string();
                let mut file = private_file(&scope_path, true)?;
                file.write_all(&serde_json::to_vec(&id)?)?;
                file.sync_all()?;
                File::open(&root)?.sync_all()?;
                id
            }
            Err(e) => return Err(e.into()),
        };
        if uuid::Uuid::parse_str(&scope_id).is_err() {
            return Err(SubjectError::InvalidScope(
                "storage scope id is invalid".into(),
            ));
        }
        let language_path = root.join("language.json");
        let memory_language: String = match fs::symlink_metadata(&language_path) {
            Ok(_) => {
                validate_file(&language_path)?;
                serde_json::from_slice(&fs::read(&language_path)?)?
            }
            Err(error) if create && error.kind() == std::io::ErrorKind::NotFound => {
                let language = "English".to_owned();
                let mut file = private_file(&language_path, true)?;
                file.write_all(&serde_json::to_vec(&language)?)?;
                file.sync_all()?;
                File::open(&root)?.sync_all()?;
                language
            }
            Err(error) => return Err(error.into()),
        };
        if !manifest::is_normalized_subjektiv_memory_language(&memory_language) {
            return Err(SubjectError::InvalidScope(
                "invalid local Memory language setting".into(),
            ));
        }
        let db_root = root.join("features");
        if create {
            private_dir(&db_root, true)?;
        }
        validate_directory(&db_root, true)?;
        // Validate every existing node before SQLite opens it. Private parents
        // prevent another user from replacing a checked node during the open.
        validate_tree(&db_root)?;
        let manager = FeatureStorage::new(&db_root);
        let scope = manager.scope(&scope_id)?;
        let registration = SubjektivStore::register(&scope)?;
        let store = SubjektivStore::open(&scope, &registration)?;
        protect_tree(&db_root)?;
        let permissions = worker::feature::permissions::builtin_permission_registry(
            ::feature_permissions::WorkspaceId::parse(scope_id.clone())
                .map_err(SubjectError::InvalidScope)?,
        )
        .map_err(|error| SubjectError::InvalidScope(error.to_string()))?;
        Ok(Self {
            state_root,
            root,
            scope_id,
            memory_language,
            manager,
            store,
            #[cfg(test)]
            registration,
            permissions: Mutex::new(permissions),
        })
    }

    pub fn create(
        &self,
        role: &str,
        behavior_md: Option<&str>,
    ) -> Result<SubjectRecord, SubjectError> {
        Ok(self.store.create_subject_with_behavior(
            SubjectRole::new(role)?,
            behavior_md.unwrap_or_default().to_owned(),
        )?)
    }

    pub fn list(&self) -> Result<Vec<SubjectRecord>, SubjectError> {
        let mut items = Vec::new();
        let mut after: Option<(String, String)> = None;
        loop {
            let page = self.store.list_subjects_after(
                100,
                after
                    .as_ref()
                    .map(|(created, id)| (created.as_str(), id.as_str())),
            )?;
            if page.has_more {
                after = page
                    .items
                    .last()
                    .map(|item| (item.created_at.clone(), item.id.clone()));
            }
            items.extend(page.items);
            if !page.has_more {
                return Ok(items);
            }
        }
    }

    pub(crate) fn connect(
        self,
        subject_id: &str,
        worker_id: protocol::WorkerId,
    ) -> Result<SubjectConnection, SubjectError> {
        let subject = self.store.subject(subject_id)?.ok_or_else(|| {
            SubjectError::InvalidScope(
                "selected Subject does not exist in this storage scope".into(),
            )
        })?;
        if subject.state != subjektiv::SubjectState::Active {
            return Err(SubjectError::InvalidScope(
                "selected Subject is retired".into(),
            ));
        }
        // Canonical common-issued UUID is required before using it as a path.
        if !valid_subject_id(subject_id) || subject.id != subject_id {
            return Err(SubjectError::InvalidScope("invalid Subject id".into()));
        }
        let leases = self.root.join("leases");
        private_dir(&leases, true)?;
        let lease = private_file(&leases.join(format!("{subject_id}.lock")), true)?;
        if !lease.try_lock_exclusive()? {
            return Err(SubjectError::Active(subject_id.into()));
        }
        let jobs_root = self.root.join("jobs");
        private_dir(&jobs_root, true)?;
        let jobs_dir = jobs_root.join(subject_id);
        private_dir(&jobs_dir, true)?;
        validate_tree(&jobs_dir)?;
        let binding = StandaloneSubjectBinding {
            scope_id: self.scope_id.clone(),
            subject_id: subject_id.to_string(),
        };
        if self.store.journal_worker_was_released(
            subject_id,
            &self.scope_id,
            &worker_id.to_string(),
        )? {
            return Err(SubjectError::InvalidScope("this body's Subject binding was released; start a new Worker/Session rather than restore its old authority".into()));
        }
        // Before writer lifetimes existed, a saved body record was the only durable
        // attachment evidence. Never interpret its stopped status as a release on upgrade.
        let workers = crate::store::StandaloneWorkerStore::open_existing(&self.state_root)
            .map_err(|error| SubjectError::InvalidScope(error.to_string()))?;
        for entry in fs::read_dir(&self.state_root)? {
            let entry = entry?;
            let Ok(prior_id) = entry
                .file_name()
                .to_string_lossy()
                .parse::<protocol::WorkerId>()
            else {
                continue;
            };
            if prior_id == worker_id {
                continue;
            }
            let prior = match workers.load(prior_id) {
                Ok(prior) => prior,
                Err(crate::store::StandaloneStoreError::WorkerNotFound(_)) => continue,
                Err(error) => return Err(SubjectError::InvalidScope(error.to_string())),
            };
            if prior.subject.as_ref() == Some(&binding)
                && !self.store.journal_worker_was_released(
                    subject_id,
                    &self.scope_id,
                    &prior_id.to_string(),
                )?
            {
                return Err(SubjectError::InvalidScope("saved Subject body has no explicit release; restore it and complete the Idle/Journal handoff, rather than treating inactive storage as unoccupied".into()));
            }
        }
        // The exclusive Subject lease is already held. Finish cross-database
        // migration before publishing a Host, claiming a new writer, or allowing
        // Job restart recovery. Pin the physical target before any Feature effect;
        // a failed Feature transaction or queue acknowledgement is retried on open.
        let jobs_path = jobs_dir.join("jobs.sqlite3");
        {
            let mut jobs = crate::job_store::JobStore::open(&jobs_path)?;
            let identity = self.store.database_identity()?;
            let ids = jobs.pin_reference_retirement(
                subject_id,
                &feature_storage::DatabaseIdentity {
                    scope: identity.scope_id,
                    feature: identity.feature_id,
                    physical: identity.physical_id,
                },
            )?;
            if !ids.is_empty() {
                self.store
                    .retire_migrated_subject_job_references(subject_id, &ids)?;
                jobs.complete_reference_retirement(&ids)?;
            }
        }
        let writer =
            self.store
                .claim_journal_writer(subject_id, &self.scope_id, &worker_id.to_string())?;
        let host = Arc::new_cyclic(|weak| LocalSubjectHost {
            writer,
            self_weak: weak.clone(),
            journal_dispatch: Mutex::new(false),
            consolidation_recovery: Mutex::new(std::collections::HashMap::new()),
            consolidation_admissions: Mutex::new(std::collections::HashMap::new()),
            #[cfg(test)]
            registration_before_attribution: Mutex::new(None),
            language: self.memory_language.clone(),
            catalog: self,
            binding: binding.clone(),
            worker_id,
            worker_key: format!("standalone-{worker_id}"),
            live: AtomicBool::new(true),
            jobs: Mutex::new(None),
        });
        Ok(SubjectConnection {
            host,
            binding,
            lease: Some(lease),
            jobs_path,
            armed: false,
        })
    }
}

pub(crate) struct SubjectConnection {
    pub host: Arc<LocalSubjectHost>,
    pub binding: StandaloneSubjectBinding,
    lease: Option<File>,
    pub jobs_path: PathBuf,
    armed: bool,
}
impl SubjectConnection {
    /// Construction failed before any Controller or mandatory startup context was published.
    /// This is cancellation of an unpublished reservation, not Idle inferred from a stopped body.
    pub(crate) fn abort_unpublished_start(&mut self) -> Result<(), SubjectError> {
        self.host
            .catalog
            .store
            .release_journal_writer(&self.host.writer)?;
        self.close()
    }

    pub(crate) fn writer_released_or_unknown(&self) -> bool {
        self.host
            .catalog
            .store
            .journal_writer_active(&self.host.writer)
            .map(|active| !active)
            .unwrap_or(true)
    }

    pub(crate) fn release_for_handoff(
        &mut self,
        record: &crate::store::StandaloneWorkerRecord,
        reservation: &mut worker::SubjectReleaseReservation,
    ) -> Result<(), String> {
        if let Err(error) = self.host.release_for_handoff(record, reservation) {
            self.host.wake_journals();
            return Err(error.to_string());
        }
        reservation.commit_disconnect()
    }

    pub fn arm(&mut self) {
        self.armed = true;
    }
    pub fn retain(&mut self) {
        if let Some(file) = self.lease.take() {
            std::mem::forget(file);
        }
    }
    pub fn close(&mut self) -> Result<(), SubjectError> {
        self.host.live.store(false, Ordering::Release);
        {
            let mut jobs = self.host.jobs.lock().expect("Subject Jobs poisoned");
            if let Some(service) = jobs.as_ref() {
                // Signal cancellation, but retain the handle and exclusive lease until
                // the generic owner confirms local request/history/resource teardown.
                service.try_shutdown()?;
            }
            jobs.take();
        }
        self.host.catalog.manager.shutdown()?;
        if let Some(file) = &self.lease {
            file.unlock()?;
        }
        self.lease.take();
        self.armed = false;
        Ok(())
    }
}

impl Drop for SubjectConnection {
    fn drop(&mut self) {
        if self.armed {
            self.retain();
        }
    }
}

#[derive(Debug, thiserror::Error)]
enum ConsolidationRecoveryError {
    #[error(transparent)]
    Host(#[from] SubjektivHostError),
    #[error(transparent)]
    Service(#[from] crate::jobs::JobServiceError),
    #[error(transparent)]
    Domain(#[from] subjektiv::api::OperationError),
    #[error(transparent)]
    Writer(#[from] subjektiv::journal::JournalError),
}

impl ConsolidationRecoveryError {
    fn into_service(self) -> crate::jobs::JobServiceError {
        use crate::jobs::JobServiceError;
        match self {
            Self::Service(error) => error,
            Self::Domain(subjektiv::api::OperationError::Storage(error))
            | Self::Writer(subjektiv::journal::JournalError::Storage(error))
            | Self::Writer(subjektiv::journal::JournalError::Subject(
                subjektiv::SubjektivError::Storage(error),
            )) => JobServiceError::DomainStorage(error),
            error => JobServiceError::Configuration(error.to_string()),
        }
    }
    fn retryable_read_or_storage(&self) -> bool {
        use crate::jobs::{JobServiceError, JobStoreError};
        fn sqlite(error: &rusqlite::Error) -> bool {
            matches!(error, rusqlite::Error::SqliteFailure(cause, _)
                if matches!(cause.code,
                    rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                    | rusqlite::ErrorCode::SystemIoFailure | rusqlite::ErrorCode::DiskFull
                    | rusqlite::ErrorCode::CannotOpen))
        }
        fn io(error: &std::io::Error) -> bool {
            matches!(
                error.kind(),
                std::io::ErrorKind::Interrupted
                    | std::io::ErrorKind::WouldBlock
                    | std::io::ErrorKind::TimedOut
            )
        }
        fn storage(error: &feature_storage::FeatureStorageError) -> bool {
            match error {
                feature_storage::FeatureStorageError::Sqlite(error) => sqlite(error),
                feature_storage::FeatureStorageError::Io(error) => io(error),
                _ => false,
            }
        }
        match self {
            Self::Service(JobServiceError::Store(JobStoreError::Sqlite(error))) => sqlite(error),
            Self::Service(JobServiceError::Store(JobStoreError::Io(error))) => io(error),
            Self::Service(JobServiceError::DomainStorage(error))
            | Self::Service(JobServiceError::Store(JobStoreError::Storage(error)))
            | Self::Domain(subjektiv::api::OperationError::Storage(error))
            | Self::Writer(subjektiv::journal::JournalError::Storage(error))
            | Self::Writer(subjektiv::journal::JournalError::Subject(
                subjektiv::SubjektivError::Storage(error),
            )) => storage(error),
            // Authority loss, permanent SQL constraints, malformed data and
            // untyped Host unavailability never acquire a storage retry owner.
            _ => false,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ConsolidationRecoveryProgress {
    FastRetry,
    RetainedStorage,
    Blocked,
}

#[derive(Debug, PartialEq, Eq)]
enum ConsolidationRecovery {
    Settled,
    AdmissionRequired,
    Retained,
}

struct ConsolidationRecoveryOwner {
    progress: ConsolidationRecoveryProgress,
    passes: usize,
    error: ConsolidationRecoveryError,
    admission_deadline: tokio::time::Instant,
}

impl ConsolidationRecoveryOwner {
    fn next_action(&self) -> &'static str {
        match self.progress {
            ConsolidationRecoveryProgress::FastRetry => {
                "reconcile the same attempt after short storage backoff"
            }
            ConsolidationRecoveryProgress::RetainedStorage => {
                "recheck the original binding/attempt/input/grant and same domain operation with capped storage backoff"
            }
            ConsolidationRecoveryProgress::Blocked => {
                "resolve the recorded permanent storage or authority cause; no automatic execution or cleanup"
            }
        }
    }
}

pub(crate) struct LocalSubjectHost {
    writer: subjektiv::journal::JournalWriterBinding,
    self_weak: std::sync::Weak<Self>,
    journal_dispatch: Mutex<bool>,
    // Exact-attempt, process-local bounded recovery owners/diagnostics. The Job
    // grant and its unchanged input remain the durable obligation, not this map.
    consolidation_recovery:
        Mutex<std::collections::HashMap<(String, String, String), ConsolidationRecoveryOwner>>,
    consolidation_admissions:
        Mutex<std::collections::HashMap<(String, String, String), ConsolidationAdmission>>,
    #[cfg(test)]
    registration_before_attribution: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    catalog: StandaloneSubjects,
    binding: StandaloneSubjectBinding,
    worker_id: protocol::WorkerId,
    worker_key: String,
    language: String,
    live: AtomicBool,
    jobs: Mutex<Option<crate::jobs::StandaloneJobs>>,
}

impl LocalSubjectHost {
    fn ensure_live(&self) -> Result<(), SubjektivHostError> {
        if !self.live.load(Ordering::Acquire) {
            return Err(SubjektivHostError::Unavailable(
                "local Subject Host is closed".into(),
            ));
        }
        if !self
            .catalog
            .store
            .journal_writer_active(&self.writer)
            .map_err(journal::journal_error)?
        {
            return Err(SubjektivHostError::Unavailable(
                "Subject writer binding was released".into(),
            ));
        }
        Ok(())
    }
    fn body(&self, context: &SubjektivHostContext) -> Result<(), SubjektivHostError> {
        self.ensure_live()?;
        if context.worker_id != self.worker_key && context.worker_id != self.worker_id.to_string() {
            return Err(SubjektivHostError::InvalidArgument(
                "Worker is not bound to this Subject capability".into(),
            ));
        }
        if context
            .session_id
            .parse::<session_store::SessionId>()
            .is_err()
        {
            return Err(SubjektivHostError::InvalidArgument(
                "invalid committed Session identity".into(),
            ));
        }
        Ok(())
    }
    fn registration_authority(
        &self,
        context: &SubjektivHostContext,
    ) -> Result<(), SubjektivHostError> {
        if !self.live.load(Ordering::Acquire) {
            return Err(SubjektivHostError::SessionRegistration {
                cause: SessionRegistrationCause::denied(SessionPrincipal::Subject),
                source: None,
            });
        }
        if !self
            .catalog
            .store
            .journal_writer_active(&self.writer)
            .map_err(|error| {
                SubjektivHostError::session_registration(
                    SessionRegistrationCause::outcome_unknown(),
                    error,
                )
            })?
        {
            return Err(SubjektivHostError::SessionRegistration {
                cause: SessionRegistrationCause::binding_mismatch(),
                source: None,
            });
        }
        if context.worker_id != self.worker_key && context.worker_id != self.worker_id.to_string() {
            return Err(SubjektivHostError::SessionRegistration {
                cause: SessionRegistrationCause::binding_mismatch(),
                source: None,
            });
        }
        context
            .session_id
            .parse::<session_store::SessionId>()
            .map_err(|error| {
                SubjektivHostError::session_registration(
                    SessionRegistrationCause::invalid_response(),
                    error,
                )
            })?;
        self.registration_policy()
    }
    fn registration_policy(&self) -> Result<(), SubjektivHostError> {
        self.check_current_policy("session.record")
            .map_err(|error| {
                let cause = if matches!(error, SubjektivHostError::PermissionDenied(_)) {
                    SessionRegistrationCause::denied(SessionPrincipal::Subject)
                } else {
                    SessionRegistrationCause::outcome_unknown()
                };
                SubjektivHostError::session_registration(cause, error)
            })?;
        Ok(())
    }
    fn attribution(
        &self,
        context: &SubjektivHostContext,
        create: bool,
    ) -> Result<SubjectSessionAttribution, SubjektivHostError> {
        self.registration_authority(context)?;
        #[cfg(test)]
        if let Some(checkpoint) = self.registration_before_attribution.lock().unwrap().take() {
            checkpoint();
        }
        self.registration_policy()?;
        let store = &self.catalog.store;
        if let Some(record) = store
            .session_attribution(&context.session_id)
            .map_err(registration_domain_error)?
        {
            if record.subject_id != self.binding.subject_id
                || record.runtime_id != self.binding.scope_id
                || record.worker_id != self.worker_id.to_string()
            {
                return Err(SubjektivHostError::SessionRegistration {
                    cause: SessionRegistrationCause::binding_mismatch(),
                    source: None,
                });
            }
            self.registration_policy()?;
            store
                .bind_journal_session(&self.writer, record.clone())
                .map_err(registration_journal_error)?;
            return Ok(record);
        }
        if !create {
            return Err(SubjektivHostError::SessionRegistration {
                cause: SessionRegistrationCause::attribution_missing(),
                source: None,
            });
        }
        // The capability is bound before controller startup. The Worker supplies
        // the Session it owns; models cannot call this Host API or select one.
        let record = SubjectSessionAttribution::new(
            &self.binding.subject_id,
            &self.binding.scope_id,
            self.worker_id.to_string(),
            &context.session_id,
        )
        .map_err(registration_domain_error)?;
        self.registration_policy()?;
        let record = store
            .record_session_attribution(record)
            .map_err(registration_domain_error)?;
        store
            .bind_journal_session(&self.writer, record.clone())
            .map_err(registration_journal_error)?;
        Ok(record)
    }
}

fn registration_journal_error(error: subjektiv::journal::JournalError) -> SubjektivHostError {
    let cause = match &error {
        subjektiv::journal::JournalError::PermissionDenied(_) => {
            SessionRegistrationCause::binding_mismatch()
        }
        subjektiv::journal::JournalError::Subject(
            subjektiv::SubjektivError::SessionSubjectConflict { .. }
            | subjektiv::SubjektivError::SessionAttributionConflict { .. },
        ) => SessionRegistrationCause::binding_mismatch(),
        _ => SessionRegistrationCause::outcome_unknown(),
    };
    SubjektivHostError::session_registration(cause, error)
}

fn registration_domain_error(error: subjektiv::SubjektivError) -> SubjektivHostError {
    let cause = match &error {
        subjektiv::SubjektivError::SessionSubjectConflict { .. }
        | subjektiv::SubjektivError::SessionAttributionConflict { .. } => {
            SessionRegistrationCause::binding_mismatch()
        }
        _ => SessionRegistrationCause::outcome_unknown(),
    };
    SubjektivHostError::session_registration(cause, error)
}

fn domain_error(error: subjektiv::SubjektivError) -> SubjektivHostError {
    operation_error(subjektiv::api::subjektiv_store_error(error))
}
fn operation_error(error: subjektiv::api::OperationError) -> SubjektivHostError {
    use subjektiv::api::OperationError::*;
    match error {
        Conflict(message) => SubjektivHostError::Conflict {
            code: if message.contains("stale_cursor") {
                "stale_cursor"
            } else if message.contains("candidate_decision_conflict") {
                "candidate_decision_conflict"
            } else {
                "change_conflict"
            }
            .into(),
            message,
        },
        Store(message) => SubjektivHostError::Unavailable(message),
        PermissionDenied(message) => SubjektivHostError::PermissionDenied(message),
        other => SubjektivHostError::InvalidArgument(other.to_string()),
    }
}

fn private_dir(path: &Path, strict: bool) -> Result<(), SubjectError> {
    if !path.exists() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true).mode(0o700);
            match builder.create(path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e.into()),
            }
        }
        #[cfg(not(unix))]
        fs::create_dir_all(path)?;
    }
    validate_directory(path, strict)
}
fn validate_directory(path: &Path, strict: bool) -> Result<(), SubjectError> {
    reject_symlink_components(path)?;
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_dir() {
        return Err(SubjectError::InvalidScope(format!(
            "{} is not a directory",
            path.display()
        )));
    }
    validate_owner_mode(path, &meta, if strict { 0o077 } else { 0o022 })
}
fn validate_file(path: &Path) -> Result<(), SubjectError> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file() {
        return Err(SubjectError::InvalidScope(format!(
            "{} is not a regular private file",
            path.display()
        )));
    }
    validate_owner_mode(path, &meta, 0o077)
}
fn validate_owner_mode(path: &Path, meta: &fs::Metadata, mask: u32) -> Result<(), SubjectError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.uid() != unsafe { libc::geteuid() } || meta.mode() & mask != 0 {
            return Err(SubjectError::InvalidScope(format!(
                "{} must be owned by the operator and private/non-writable by others",
                path.display()
            )));
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (path, meta, mask);
        return Err(SubjectError::InvalidScope(
            "private local Subject storage is not supported on this platform".into(),
        ));
    }
    Ok(())
}
fn reject_symlink_components(path: &Path) -> Result<(), SubjectError> {
    let mut part = PathBuf::new();
    for component in path.components() {
        part.push(component);
        if fs::symlink_metadata(&part)?.file_type().is_symlink() {
            return Err(SubjectError::InvalidScope(
                "symlinked Subject storage is not authority".into(),
            ));
        }
    }
    Ok(())
}
fn private_file(path: &Path, create: bool) -> Result<File, SubjectError> {
    reject_symlink_components(
        path.parent()
            .ok_or_else(|| SubjectError::InvalidScope("missing parent".into()))?,
    )?;
    let mut options = OpenOptions::new();
    options
        .read(true)
        .write(true)
        .create(create)
        .truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let file = options.open(path)?;
    validate_file(path)?;
    Ok(file)
}
fn validate_tree(root: &Path) -> Result<(), SubjectError> {
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let meta = fs::symlink_metadata(entry.path())?;
        if meta.is_dir() {
            validate_directory(&entry.path(), true)?;
            validate_tree(&entry.path())?;
        } else {
            validate_file(&entry.path())?;
        }
    }
    Ok(())
}
fn protect_tree(root: &Path) -> Result<(), SubjectError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for entry in fs::read_dir(root)? {
            let entry = entry?;
            let meta = fs::symlink_metadata(entry.path())?;
            if meta.file_type().is_symlink() {
                return Err(SubjectError::InvalidScope("symlinked database".into()));
            }
            fs::set_permissions(
                entry.path(),
                fs::Permissions::from_mode(if meta.is_dir() { 0o700 } else { 0o600 }),
            )?;
            if meta.is_dir() {
                protect_tree(&entry.path())?;
            }
        }
    }
    Ok(())
}

impl StandaloneSubjects {
    pub(crate) fn scope_id(&self) -> &str {
        &self.scope_id
    }
}
impl LocalSubjectHost {
    pub(crate) fn bind_jobs(
        self: &Arc<Self>,
        jobs: crate::jobs::StandaloneJobs,
    ) -> Result<(), crate::StandaloneStartupError> {
        jobs.bind_domain(Arc::new(LocalDomainProvider(Arc::downgrade(self))))
            .map_err(|e| crate::StandaloneStartupError::Subject(e.to_string()))?;
        *self.jobs.lock().expect("Subject Job connection poisoned") = Some(jobs);
        Ok(())
    }
    fn jobs(&self) -> Result<crate::jobs::StandaloneJobs, SubjektivHostError> {
        self.ensure_live()?;
        self.jobs
            .lock()
            .expect("Subject Job connection poisoned")
            .clone()
            .ok_or_else(|| SubjektivHostError::Unavailable("Subject Job Host unavailable".into()))
    }
    pub(crate) fn recover_jobs(&self) {
        let Ok(jobs) = self.jobs() else {
            return;
        };
        if let Ok(results) = jobs.unacknowledged_results() {
            for result in results {
                if result
                    .domain_grant
                    .as_ref()
                    .and_then(|v| serde_json::from_value::<LocalConsolidationGrant>(v.clone()).ok())
                    .is_some_and(|g| g.binding == self.binding)
                {
                    // Acceptance already verified the immutable attempt/receipts.
                    // Delivery acknowledgement never replays the successful model.
                    let _ = jobs.acknowledge(&result.request.job_id);
                }
            }
        }
        // Restart reconciliation can leave a failed attempt with a saved domain
        // result. Pending alone lists only unstarted reservations, not those cuts.
        let candidates = jobs.pending().and_then(|mut pending| {
            pending.extend(jobs.unreleased_granted()?);
            Ok(pending)
        });
        match candidates {
            Ok(candidates) => {
                let mut seen = std::collections::HashSet::new();
                for job in candidates {
                    if job.request.purpose != "subjektiv_consolidation"
                        || !seen.insert(job.request.job_id.clone())
                        || !job
                            .domain_grant
                            .as_ref()
                            .and_then(|v| {
                                serde_json::from_value::<LocalConsolidationGrant>(v.clone()).ok()
                            })
                            .is_some_and(|g| g.binding == self.binding)
                    {
                        continue;
                    }
                    let admission_deadline = tokio::time::Instant::now()
                        + std::time::Duration::from_secs(u64::from(
                            job.request.limits.timeout_seconds,
                        ));
                    match self.recover_consolidation_job(&jobs, &job) {
                        Ok(ConsolidationRecovery::AdmissionRequired) => {
                            schedule_job(
                                jobs.clone(),
                                job,
                                self.self_weak.clone(),
                                Some(admission_deadline),
                            );
                        }
                        Ok(ConsolidationRecovery::Settled | ConsolidationRecovery::Retained) => {}
                        Err(error) => self.own_consolidation_recovery_until(
                            jobs.clone(),
                            job,
                            error,
                            admission_deadline,
                        ),
                    }
                }
            }
            Err(error) => eprintln!("standalone consolidation recovery lookup failed: {error}"),
        }
        self.recover_journals();
    }

    /// Recheck the actual writer store without erasing its typed storage cause.
    /// A released writer/closed Host is authority loss, not a transient outage.
    fn ensure_consolidation_live(&self) -> Result<(), ConsolidationRecoveryError> {
        if !self.live.load(Ordering::Acquire) {
            return Err(
                SubjektivHostError::Unavailable("local Subject Host is closed".into()).into(),
            );
        }
        if !self.catalog.store.journal_writer_active(&self.writer)? {
            return Err(SubjektivHostError::Unavailable(
                "Subject writer binding was released".into(),
            )
            .into());
        }
        Ok(())
    }

    /// Prefer a complete saved result. Otherwise close only this failed attempt's
    /// domain reservation, retaining unresolved work and the original failure.
    /// Neither path reruns the finalizer or proves prior execution shutdown.
    fn recover_consolidation_job(
        &self,
        jobs: &crate::jobs::StandaloneJobs,
        observed: &crate::jobs::JobSnapshot,
    ) -> Result<ConsolidationRecovery, ConsolidationRecoveryError> {
        self.ensure_consolidation_live()?;
        let current = jobs.get(&observed.request.job_id)?;
        if current.attempt.attempt_id != observed.attempt.attempt_id
            || current.input_digest != observed.input_digest
            || current.domain_grant != observed.domain_grant
        {
            return Err(SubjektivHostError::InvalidArgument(
                "consolidation recovery attempt/input/grant changed".into(),
            )
            .into());
        }
        if current.input_disposition != crate::jobs::JobInputDisposition::Available
            || current.state == crate::jobs::JobState::Cancelled
        {
            return Err(SubjektivHostError::InvalidArgument(
                "stopped or retired consolidation cannot be recovered".into(),
            )
            .into());
        }
        current
            .load_executable_request()
            .map_err(crate::jobs::JobServiceError::from)?;
        let grant = self.consolidation_grant(&current)?;
        if let Some(result) = subjektiv::job::lookup_result(
            &self.catalog.store,
            &grant.binding.subject_id,
            &grant.candidate_ids,
            &current.request.job_id,
            &current.attempt.attempt_id,
        )? {
            self.ensure_consolidation_live()?;
            let settled = jobs.accept_reconciled(&job::JobResultSubmission {
                job_id: current.request.job_id,
                attempt_id: current.attempt.attempt_id,
                input_digest: current.input_digest,
                result,
            })?;
            jobs.acknowledge(&settled.request.job_id)?;
            return Ok(ConsolidationRecovery::Settled);
        }
        if current.state != crate::jobs::JobState::Failed
            || current.attempt.state != crate::jobs::JobAttemptState::Failed
            || !current.executions_released()
        {
            return Ok(
                if current.state == crate::jobs::JobState::Pending
                    && current.attempt.state == crate::jobs::JobAttemptState::Reserved
                    && current.executions_released()
                {
                    ConsolidationRecovery::AdmissionRequired
                } else {
                    ConsolidationRecovery::Retained
                },
            );
        }
        // This inspection reads original candidate/disposition and preparation
        // records transactionally. Missing preparation is valid; stale preparation,
        // missing candidates, retired Subjects and malformed receipts are not.
        // Do NOT turn unresolved IDs into dispositions or fail a newer/ready surface.
        let _retained = subjektiv::job::inspect_abandoned_attempt(
            &self.catalog.store,
            &grant.binding.subject_id,
            &grant.candidate_ids,
            &current.request.job_id,
            &current.attempt.attempt_id,
        )?;
        // Stable reference to the original immutable grant/input and failed
        // attempt, not a hash of mutable pending-work projections. Later explicit
        // work can resolve retained candidates without invalidating exact replay.
        // The existing Job receipt is the closure; no parallel domain ledger.
        let reference = job::fingerprint(&(
            "consolidation-abandoned-v1",
            &grant.binding,
            &current.request.job_id,
            &current.attempt.attempt_id,
            &current.input_digest,
        ))
        .map_err(|error| SubjektivHostError::InvalidArgument(error.to_string()))?;
        self.ensure_consolidation_live()?;
        // Recheck the exact Host/grant before persistence. The service/store also
        // fence the current attempt and independently require ALL executions released.
        let checked = jobs.get(&current.request.job_id)?;
        if checked != current {
            return Err(SubjektivHostError::InvalidArgument(
                "consolidation changed during abandoned-attempt inspection".into(),
            )
            .into());
        }
        self.consolidation_grant(&checked)?;
        jobs.reconcile_granted_attempt(
            &current.request.job_id,
            &current.attempt.attempt_id,
            &format!("consolidation-abandoned-v1:{reference}"),
        )?;
        Ok(ConsolidationRecovery::Settled)
    }

    /// Retain only typed temporary storage failures of this exact operation.
    /// After eight fast passes the same owner uses capped backoff, not another
    /// execution budget or a healthy-other-store probe. Each pass rereads the
    /// current binding/attempt/input/grant/retirement and actual domain receipts.
    fn own_consolidation_recovery(
        &self,
        jobs: crate::jobs::StandaloneJobs,
        observed: crate::jobs::JobSnapshot,
        error: ConsolidationRecoveryError,
    ) {
        let admission_deadline = tokio::time::Instant::now()
            + std::time::Duration::from_secs(u64::from(observed.request.limits.timeout_seconds));
        self.own_consolidation_recovery_until(jobs, observed, error, admission_deadline);
    }

    fn own_consolidation_recovery_until(
        &self,
        jobs: crate::jobs::StandaloneJobs,
        observed: crate::jobs::JobSnapshot,
        error: ConsolidationRecoveryError,
        admission_deadline: tokio::time::Instant,
    ) {
        let key = (
            observed.request.job_id.clone(),
            observed.attempt.attempt_id.clone(),
            observed.input_digest.clone(),
        );
        let mut owners = self
            .consolidation_recovery
            .lock()
            .expect("consolidation recovery poisoned");
        if owners.contains_key(&key) {
            return; // Duplicate notifications cannot refill a budget or revive a blocked owner.
        }
        let Some(host) = self.self_weak.upgrade() else {
            return;
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let retry = error.retryable_read_or_storage();
        let owner = ConsolidationRecoveryOwner {
            progress: if retry {
                ConsolidationRecoveryProgress::FastRetry
            } else {
                ConsolidationRecoveryProgress::Blocked
            },
            passes: 1,
            error,
            admission_deadline,
        };
        let admission_deadline = owner.admission_deadline;
        eprintln!(
            "standalone consolidation Job {} reconciliation {:?} after {} passes: {}; next action: {}",
            key.0,
            owner.progress,
            owner.passes,
            owner.error,
            owner.next_action()
        );
        owners.insert(key.clone(), owner);
        if !retry {
            return;
        }
        runtime.spawn(async move {
            const FAST_PASSES: usize = 8;
            let mut pass = 1usize;
            let mut retained_delay = std::time::Duration::from_secs(1);
            loop {
                let delay = if pass < FAST_PASSES {
                    std::time::Duration::from_millis(100 << (pass - 1).min(5))
                } else {
                    let delay = retained_delay;
                    retained_delay = (retained_delay * 2).min(std::time::Duration::from_secs(30));
                    delay
                };
                tokio::select! {
                    biased;
                    _ = jobs.recovery_closed() => {
                        host.consolidation_recovery.lock().expect("consolidation recovery poisoned").remove(&key);
                        return;
                    }
                    _ = tokio::time::sleep(delay) => {}
                }
                pass = pass.saturating_add(1);
                let result = host.recover_consolidation_job(&jobs, &observed);
                let mut owners = host.consolidation_recovery.lock().expect("consolidation recovery poisoned");
                match result {
                    Ok(outcome) => {
                        owners.remove(&key);
                        drop(owners);
                        if outcome == ConsolidationRecovery::AdmissionRequired {
                            schedule_job(jobs.clone(), observed.clone(), host.self_weak.clone(), Some(admission_deadline));
                        }
                        host.wake_journals();
                        return;
                    }
                    Err(error) => {
                        let retry = error.retryable_read_or_storage();
                        let owner = owners.get_mut(&key).expect("retained consolidation owner");
                        owner.passes = pass;
                        owner.error = error;
                        owner.progress = if !retry { ConsolidationRecoveryProgress::Blocked }
                            else if pass < FAST_PASSES { ConsolidationRecoveryProgress::FastRetry }
                            else { ConsolidationRecoveryProgress::RetainedStorage };
                        if !retry || pass == FAST_PASSES {
                            eprintln!("standalone consolidation Job {} reconciliation {:?} after {} passes: {}; original input/receipts retained; next action: {}",
                                key.0, owner.progress, owner.passes, owner.error, owner.next_action());
                        }
                        if !retry { return; }
                    }
                }
            }
        });
    }

    fn consolidation_grant(
        &self,
        snapshot: &crate::jobs::JobSnapshot,
    ) -> Result<LocalConsolidationGrant, ConsolidationRecoveryError> {
        let grant: LocalConsolidationGrant =
            serde_json::from_value(snapshot.domain_grant.clone().ok_or_else(|| {
                SubjektivHostError::InvalidArgument("missing explicit Subject delegation".into())
            })?)
            .map_err(|error| SubjektivHostError::InvalidArgument(error.to_string()))?;
        if grant.binding != self.binding
            || snapshot.request.purpose != "subjektiv_consolidation"
            || snapshot.request.input
                != serde_json::json!({"subject_id":self.binding.subject_id,"candidate_ids":grant.candidate_ids})
        {
            return Err(SubjektivHostError::InvalidArgument(
                "persisted Job grant/input does not match local Subject capability".into(),
            )
            .into());
        }
        let subject = self
            .catalog
            .store
            .subject(&self.binding.subject_id)
            .map_err(subjektiv::api::subjektiv_store_error)?
            .ok_or_else(|| SubjektivHostError::Unavailable("Subject missing".into()))?;
        if subject.state != subjektiv::SubjectState::Active {
            return Err(SubjektivHostError::Unavailable("Subject is retired".into()).into());
        }
        Ok(grant)
    }
    fn validate_evidence(
        &self,
        session: &str,
        evidence: &mut [memory::extract::StagingEvidence],
        sources: &mut [memory::schema::SourceEvidenceRef],
    ) -> Result<(), SubjektivHostError> {
        if evidence.is_empty()
            || sources.is_empty()
            || evidence.len() > subjektiv::MAX_STAGING_ANCHORS
            || sources.len() > subjektiv::MAX_STAGING_ANCHORS
        {
            return Err(SubjektivHostError::InvalidArgument(
                "staging requires bounded committed public evidence".into(),
            ));
        }
        let index = crate::subjektiv_sessions::authorized_index(
            &self.catalog.state_root,
            &self.binding.scope_id,
            &self.binding.subject_id,
            &self.catalog.store,
            session,
        )?;
        let metadata = session_store::public_index::read_fs_session_evidence_index(
            &self
                .catalog
                .state_root
                .join(self.worker_id.to_string())
                .join("sessions"),
            session
                .parse()
                .map_err(|_| SubjektivHostError::InvalidArgument("invalid Session id".into()))?,
            session_store::SessionPublicIndexLimits {
                max_bytes: 8 * 1024 * 1024,
                max_entries: 20_000,
                max_segments: 64,
            },
        )
        .map_err(|e| {
            SubjektivHostError::Unavailable(format!("committed evidence metadata unavailable: {e}"))
        })?;
        if metadata.index.generation != index.generation {
            return Err(SubjektivHostError::Unavailable("committed Session changed while resolving evidence; retry from the committed capture".into()));
        }
        for anchor in evidence {
            let source = sources
                .iter_mut()
                .find(|source| source.evidence_id.as_deref() == Some(&anchor.id))
                .ok_or_else(|| {
                    SubjektivHostError::InvalidArgument("evidence pointer is missing".into())
                })?;
            if source.session_id.as_deref().is_some_and(|id| id != session) {
                return Err(SubjektivHostError::InvalidArgument(
                    "foreign Session evidence".into(),
                ));
            }
            let entry = index.segments.iter().filter(|seg|source.segment_id.as_deref() == Some(seg.segment_id.as_str()))
                .flat_map(|seg|&seg.entries).find(|entry|entry.entry_ref == anchor.id)
                .ok_or_else(|| if metadata.has_open_run {
                    SubjektivHostError::Conflict { code:"pending_commit".into(),message:"explicit evidence remains inside an open logical Run; retry after the append-only Run commit".into() }
                } else { SubjektivHostError::InvalidArgument("evidence is not an accessible committed public entry".into()) })?;
            if source.entry_range != anchor.entry_range
                || anchor.entry_range.is_none_or(|[a, b]| a > b)
            {
                return Err(SubjektivHostError::InvalidArgument(
                    "invalid committed evidence range".into(),
                ));
            }
            if !metadata
                .ranges
                .get(&(entry.segment_id.clone(), anchor.id.clone()))
                .is_some_and(|ranges| {
                    anchor
                        .entry_range
                        .is_some_and(|range| ranges.contains(&range))
                })
            {
                return Err(SubjektivHostError::InvalidArgument("evidence numeric range does not match either common committed producer projection".into()));
            }
            let kind = match entry.provenance {
                protocol::SessionEntryProvenance::HumanInput => {
                    memory::schema::EvidenceOriginKind::HumanInput
                }
                protocol::SessionEntryProvenance::WorkerInput => {
                    memory::schema::EvidenceOriginKind::WorkerInput
                }
                protocol::SessionEntryProvenance::FlowInstruction => {
                    memory::schema::EvidenceOriginKind::FlowInstruction
                }
                protocol::SessionEntryProvenance::BackendInstruction => {
                    memory::schema::EvidenceOriginKind::BackendInstruction
                }
                protocol::SessionEntryProvenance::ModelOutput => {
                    memory::schema::EvidenceOriginKind::ModelOutput
                }
                protocol::SessionEntryProvenance::ToolOutput => {
                    memory::schema::EvidenceOriginKind::ToolOutput
                }
                protocol::SessionEntryProvenance::DerivedSummary => {
                    memory::schema::EvidenceOriginKind::DerivedSummary
                }
                protocol::SessionEntryProvenance::LegacyUnknown => {
                    memory::schema::EvidenceOriginKind::LegacyUnknown
                }
            };
            let origin = memory::schema::EvidenceOrigin {
                kind,
                account_id: None,
                workspace_id: None,
                // Local storage scope is not a Runtime/control-plane identity.
                runtime_id: None,
                worker_id: Some(self.worker_id.to_string()),
                flow_selector: None,
                flow_definition_id: None,
                flow_definition_fingerprint: None,
            };
            anchor.origin = Some(origin.clone());
            source.origin = Some(origin);
            anchor.excerpt = Some(entry.compact_text.clone());
            anchor.summary = Some(entry.compact_text.clone());
            source.session_id = Some(session.into());
            source.summary = Some(entry.compact_text.clone());
        }
        if sources
            .iter()
            .any(|source| source.session_id.as_deref() != Some(session))
        {
            return Err(SubjektivHostError::InvalidArgument(
                "unresolved evidence source".into(),
            ));
        }
        Ok(())
    }
}
fn memory_operation_name(operation: &SubjektivMemoryBackendOperation) -> &'static str {
    use SubjektivMemoryBackendOperation::*;
    match operation {
        ResidentSummary(_) | ResidentContext(_) => "memory.resident.read",
        Query(_) => "memory.query",
        Read(_) => "memory.read",
        ListChanges(_) => "memory.changes.list",
        ValidateProposal(_) => "memory.proposal.validate",
        ReceiptStatus(_) => "memory.receipt.read",
        StageExplicit(_) => "memory.staging.write",
        ListCandidates(_) => "memory.staging.list",
        ReadCandidate(_) => "memory.staging.read",
        DecideCandidate(_) => "memory.candidate.decide",
        PrepareSurface(_) => "memory.surface.prepare",
        PublishSurface(_) => "memory.surface.publish",
        FailSurface(_) => "memory.surface.fail",
    }
}

impl LocalSubjectHost {
    fn session_with_diagnostics(
        &self,
        context: &SubjektivHostContext,
        operation: SubjektivSessionBackendOperation,
        out: &mut impl std::io::Write,
    ) -> Result<SubjektivSessionBackendResponse, SubjektivHostError> {
        let operation_name = match &operation {
            SubjektivSessionBackendOperation::List(_) => "session.list",
            SubjektivSessionBackendOperation::Search(_) => "session.search",
            SubjektivSessionBackendOperation::Read(_) => "session.read",
        };
        self.authorize_operation(context, operation_name)?;
        let response = crate::subjektiv_sessions::execute(
            &self.catalog.state_root,
            &self.binding.scope_id,
            &self.binding.subject_id,
            &self.catalog.store,
            operation,
        );
        self.authorize_operation(context, operation_name)?;
        Ok(response.unwrap_or_else(|error| error.response(out)))
    }
}

impl SubjektivHost for LocalSubjectHost {
    fn authorize_operation(
        &self,
        context: &SubjektivHostContext,
        operation: &str,
    ) -> Result<(), SubjektivHostError> {
        // An explicit operator connection issues this local body capability.
        // Revalidate its live writer on every access/supply, not Feature enablement.
        // Job decisions and Backend conversations are not local body capabilities.
        if operation == "session.record" {
            self.registration_authority(context)?;
        } else {
            self.body(context)?;
        }
        if matches!(
            operation,
            "memory.staging.list"
                | "memory.staging.read"
                | "memory.candidate.decide"
                | "memory.surface.prepare"
                | "memory.surface.publish"
                | "memory.surface.fail"
        ) || journal::JOURNAL_OPERATIONS.contains(&operation)
        {
            return Err(SubjektivHostError::PermissionDenied(
                "operation requires a limited Job, not the Subject body".into(),
            ));
        }
        self.authorize_current(operation)
    }

    fn memory_journal(
        &self,
        context: &SubjektivHostContext,
        request: subjektiv::journal::memory_links::MemoryJournalRequest,
    ) -> Result<subjektiv::journal::memory_links::MemoryJournalResponse, SubjektivHostError> {
        use subjektiv::journal::memory_links::MemoryJournalRequest;
        let operation = match &request {
            MemoryJournalRequest::Reconcile { .. } | MemoryJournalRequest::ReconcilePage { .. } => {
                "journal.memory.links.reconcile"
            }
            MemoryJournalRequest::Links { .. } | MemoryJournalRequest::LinksPage { .. } => {
                "journal.memory.links.read"
            }
            MemoryJournalRequest::Read { .. } => "journal.memory.read",
            MemoryJournalRequest::Related { .. } => "journal.memory.related.read",
        };
        self.authorize_operation(context, operation)?;
        let reader = subjektiv::journal::JournalHostContext::validated_reader(
            &self.catalog.store,
            &self.binding.subject_id,
        )
        .map_err(journal::journal_error)?;
        let response = self
            .catalog
            .store
            .execute_memory_journal_with_source_presence(&reader, request, |session| {
                crate::subjektiv_sessions::original_session_presence(
                    &self.catalog.state_root,
                    &self.binding.scope_id,
                    &self.binding.subject_id,
                    &self.catalog.store,
                    session,
                )
            })
            .map_err(journal::journal_error)?;
        self.authorize_operation(context, operation)?;
        Ok(response)
    }
    fn journal_startup_granted(&self) -> bool {
        self.live.load(Ordering::Acquire)
    }
    fn journal_startup_context(
        &self,
        context: &SubjektivHostContext,
    ) -> Result<subjektiv::journal::startup::JournalStartupSnapshot, SubjektivHostError> {
        self.authorize_operation(context, "journal.startup.read")?;
        let reader = subjektiv::journal::JournalHostContext::validated_reader(
            &self.catalog.store,
            &self.binding.subject_id,
        )
        .map_err(journal::journal_error)?;
        let predecessor = self
            .catalog
            .store
            .journal_predecessor_session(&self.writer)
            .map_err(journal::journal_error)?;
        let snapshot = self
            .catalog
            .store
            .journal_startup_snapshot(&reader, predecessor.as_deref())
            .map_err(journal::journal_error)?;
        self.authorize_operation(context, "journal.startup.read")?;
        Ok(snapshot)
    }
    fn journal_compaction_granted(&self) -> bool {
        self.live.load(Ordering::Acquire)
    }
    fn journal_compaction_context(
        &self,
        context: &SubjektivHostContext,
    ) -> Result<subjektiv::journal::startup::JournalStartupSnapshot, SubjektivHostError> {
        self.authorize_operation(context, "journal.compaction.read")?;
        let attribution = self
            .catalog
            .store
            .session_attribution(&context.session_id)
            .map_err(domain_error)?
            .filter(|attr| {
                attr.subject_id == self.binding.subject_id
                    && attr.runtime_id == self.binding.scope_id
                    && attr.worker_id == self.worker_id.to_string()
            })
            .ok_or_else(|| {
                SubjektivHostError::InvalidArgument(
                    "foreign or unattributed compaction Session".into(),
                )
            })?;
        let host = subjektiv::journal::JournalHostContext::validated_session(
            &self.catalog.store,
            attribution,
        )
        .map_err(journal::journal_error)?;
        if host.writer_binding_id() != Some(self.writer.binding_id.as_str()) {
            return Err(SubjektivHostError::InvalidArgument(
                "compaction writer lifetime mismatch".into(),
            ));
        }
        let snapshot = self
            .catalog
            .store
            .journal_compaction_snapshot(&host)
            .map_err(journal::journal_error)?;
        self.authorize_operation(context, "journal.compaction.read")?;
        Ok(snapshot)
    }
    fn journal_recording_granted(&self) -> bool {
        self.live.load(Ordering::Acquire)
    }
    fn request_journal_recording(
        &self,
        context: &SubjektivHostContext,
        _reason: subjektiv::journal::transport::JournalRecordingReason,
    ) -> Result<subjektiv::journal::transport::JournalRecordingResponse, SubjektivHostError> {
        self.authorize_operation(context, "journal.recording.request")?;
        let admitted = self.admit_journal(context)?;
        self.wake_journals();
        Ok(if admitted {
            subjektiv::journal::transport::JournalRecordingResponse::Accepted
        } else {
            subjektiv::journal::transport::JournalRecordingResponse::NoNewSources
        })
    }
    fn settings(&self) -> SubjektivHostSettings {
        SubjektivHostSettings {
            language: self.language.clone(),
        }
    }
    fn memory(
        &self,
        context: &SubjektivHostContext,
        mut operation: SubjektivMemoryBackendOperation,
    ) -> Result<SubjektivMemoryBackendResponse, SubjektivHostError> {
        let operation_name = memory_operation_name(&operation);
        self.authorize_operation(context, operation_name)?;
        let attribution =
            if let SubjektivMemoryBackendOperation::StageExplicit(input) = &mut operation {
                if input.session_id != context.session_id {
                    return Err(SubjektivHostError::InvalidArgument(
                        "explicit staging must use the connected committed Session".into(),
                    ));
                }
                let attribution = self.attribution(context, false)?;
                self.validate_evidence(
                    &context.session_id,
                    &mut input.evidence,
                    &mut input.source_refs,
                )?;
                Some(attribution)
            } else {
                None
            };
        let authority = subjektiv::api::HostOperationContext::validated_body(
            &self.catalog.store,
            &self.binding.subject_id,
            attribution,
        )
        .map_err(operation_error)?;
        self.authorize_operation(context, operation_name)?;
        let effect_store = self.memory_effect_store(operation_name)?;
        let response = subjektiv::api::execute(&effect_store, &authority, operation)
            .map_err(operation_error)?;
        self.authorize_operation(context, operation_name)?;
        Ok(response)
    }
    fn session(
        &self,
        context: &SubjektivHostContext,
        operation: SubjektivSessionBackendOperation,
    ) -> Result<SubjektivSessionBackendResponse, SubjektivHostError> {
        self.session_with_diagnostics(context, operation, &mut std::io::stderr())
    }
    fn stage_candidate(
        &self,
        context: &SubjektivHostContext,
        mut operation: memory::subject::MemoryStageCandidateOperation,
    ) -> Result<SubjektivStageCandidateResponse, SubjektivHostError> {
        self.authorize_operation(context, "memory.extract.commit")?;
        let attribution = self.attribution(context, false)?;
        self.validate_evidence(
            &context.session_id,
            &mut operation.evidence,
            &mut operation.source_refs,
        )?;
        if operation.candidate.kind == memory::extract::CandidateKind::Preference
            && operation.evidence.iter().any(|e| {
                e.origin
                    .as_ref()
                    .is_none_or(|o| o.kind != memory::schema::EvidenceOriginKind::HumanInput)
            })
        {
            return Err(SubjektivHostError::InvalidArgument(
                "preference requires HumanInput evidence".into(),
            ));
        }
        let record = memory::extract::StagingRecord::from_candidate(
            uuid::Uuid::now_v7().to_string(),
            operation.extract_run_id,
            operation.source,
            operation.candidate,
            operation.evidence,
            operation.source_refs,
        );
        self.authorize_operation(context, "memory.extract.commit")?;
        let (staged, _) = self
            .memory_effect_store("memory.extract.commit")?
            .stage_candidate_with_attribution(
                subjektiv::SubjectStagingRecord::attach(&self.binding.subject_id, record),
                attribution,
            )
            .map_err(domain_error)?;
        Ok(SubjektivStageCandidateResponse {
            staging_id: staged.id,
        })
    }
    fn record_session(
        &self,
        context: &SubjektivHostContext,
        create_if_missing: bool,
    ) -> Result<SubjektivRecordSessionResponse, SubjektivHostError> {
        self.registration_authority(context)?;
        let attribution = self.attribution(context, create_if_missing)?;
        self.reserve_journal_session(context, &attribution)?;
        Ok(SubjektivRecordSessionResponse {
            subject_id: attribution.subject_id,
            session_id: attribution.session_id,
        })
    }
    fn request_consolidation(
        &self,
        context: &SubjektivHostContext,
        operation: memory::subject::MemoryConsolidateStagingOperation,
    ) -> Result<memory::subject::MemoryConsolidationOutput, SubjektivHostError> {
        self.authorize_operation(context, "memory.consolidation.request")?;
        let jobs = self.jobs()?;
        if let Some(pending) = jobs
            .pending()
            .map_err(|e| SubjektivHostError::Unavailable(e.to_string()))?
            .into_iter()
            .find(|job| {
                job.domain_grant
                    .as_ref()
                    .and_then(|v| serde_json::from_value::<LocalConsolidationGrant>(v.clone()).ok())
                    .is_some_and(|g| g.binding == self.binding)
            })
        {
            schedule_job(jobs, pending, self.self_weak.clone(), None);
            let (count, bytes) = self
                .catalog
                .store
                .pending_staging_backlog(&self.binding.subject_id)
                .map_err(domain_error)?;
            return Ok(memory::subject::MemoryConsolidationOutput { status:"resumed_pending".into(),summary:"Resumed the existing immutable reserved Subject Job; prior execution receipts remain independently fenced".into(),candidate_count:count,total_bytes:bytes });
        }
        let (count, bytes) = self
            .catalog
            .store
            .pending_staging_backlog(&self.binding.subject_id)
            .map_err(domain_error)?;
        let surface = self
            .catalog
            .store
            .resident_surface(&self.binding.subject_id)
            .map_err(domain_error)?
            .availability;
        if !subjektiv::job::consolidation_required(count, bytes, operation.force, surface) {
            return Ok(memory::subject::MemoryConsolidationOutput {
                status: "skipped_below_threshold".into(),
                summary: "Subject backlog/surface is below the common consolidation threshold"
                    .into(),
                candidate_count: count,
                total_bytes: bytes,
            });
        }
        let ids = subjektiv::job::bounded_candidate_batch(
            self.catalog
                .store
                .pending_staging_candidates(&self.binding.subject_id, 100)
                .map_err(domain_error)?
                .into_iter()
                .map(|c| c.id),
            job::DEFAULT_MAX_RESULT_BYTES,
        )
        .map_err(operation_error)?;
        self.catalog
            .store
            .subject(&self.binding.subject_id)
            .map_err(domain_error)?
            .ok_or_else(|| SubjektivHostError::Unavailable("Subject missing".into()))?;
        let grant = LocalConsolidationGrant {
            binding: self.binding.clone(),
            candidate_ids: ids,
            operations: Some(self.freeze_operations(CONSOLIDATION_OPERATIONS)?),
        };
        let request=job::JobRequest {
            job_id:format!("subjektiv-consolidation:{}",uuid::Uuid::now_v7()),purpose:"subjektiv_consolidation".into(),
            input_ref:format!("subjektiv://{}/consolidation",self.binding.subject_id),
            input:serde_json::json!({"subject_id":self.binding.subject_id,"candidate_ids":grant.candidate_ids}),
            instruction:"Resolve ONLY candidate_ids with MemoryStagingList/Read, recall and MemoryApplyCandidate. Already resolved IDs are durable receipts; do not repeat them. Leave new candidates for a later Job. When the entire immutable batch has a disposition, call SubmitJobResult with result: {subject_id, candidate_ids}. The Host awaits clean-context surface generation and verifies actual receipts/outcome before accepting success; never supply surface claims.".into(),
            profile:"builtin:standalone-subjektiv-consolidation".into(),serialization_key:Some(format!("subjektiv:{}",self.binding.subject_id)),
            limits:job::JobLimits { timeout_seconds:600,..Default::default() },
        };
        let jobs = self.jobs()?;
        let snapshot = jobs
            .request_granted(
                request,
                serde_json::to_value(grant)
                    .map_err(|e| SubjektivHostError::Unavailable(e.to_string()))?,
            )
            .map_err(|e| SubjektivHostError::Unavailable(e.to_string()))?;
        schedule_job(jobs, snapshot, self.self_weak.clone(), None);
        Ok(memory::subject::MemoryConsolidationOutput { status:"started".into(),summary:"Requested a durable generic standalone consolidation Job; processing stops on Host shutdown".into(),candidate_count:count,total_bytes:bytes })
    }
}

const CONSOLIDATION_OPERATIONS: &[&str] = &[
    "memory.consolidation.supply",
    "memory.query",
    "memory.read",
    "memory.changes.list",
    "memory.staging.list",
    "memory.staging.read",
    "memory.candidate.decide",
    "memory.surface.prepare",
    "memory.surface.supply",
    "memory.surface.publish",
    "memory.surface.fail",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LocalConsolidationGrant {
    binding: StandaloneSubjectBinding,
    candidate_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    operations: Option<Vec<String>>,
}
struct LocalDomainProvider(std::sync::Weak<LocalSubjectHost>);
impl crate::jobs::JobDomainProvider for LocalDomainProvider {
    fn callbacks_use_attempt_fence(&self) -> bool {
        // Consolidation memory effects and Journal execute/finish hold the attempt gate.
        // Result finalizers are independently revoked and joined by the owned Job runner.
        true
    }

    fn grant(
        &self,
        snapshot: &crate::jobs::JobSnapshot,
        fence: Arc<dyn crate::jobs::JobAttemptFence>,
    ) -> Result<worker::job::JobFeatureGrant, crate::jobs::JobServiceError> {
        let host = self.0.upgrade().ok_or_else(|| {
            crate::jobs::JobServiceError::Configuration("Subject Host unavailable".into())
        })?;
        if snapshot.request.purpose == journal::PURPOSE {
            host.ensure_live()
                .map_err(|error| crate::jobs::JobServiceError::Configuration(error.to_string()))?;
            return journal::grant(host, snapshot, fence)
                .map_err(crate::jobs::JobServiceError::Configuration);
        }
        host.authorize_current("memory.consolidation.supply")
            .map_err(|error| crate::jobs::JobServiceError::Configuration(error.to_string()))?;
        host.ensure_consolidation_live()
            .map_err(ConsolidationRecoveryError::into_service)?;
        let grant = host
            .consolidation_grant(snapshot)
            .map_err(ConsolidationRecoveryError::into_service)?;
        let adapter = Arc::new(LocalConsolidationHost {
            host,
            grant,
            job_id: snapshot.request.job_id.clone(),
            attempt_id: snapshot.attempt.attempt_id.clone(),
            fence,
        });
        let connection = worker::subjektiv::SubjektivHostConnection::new(
            adapter.clone(),
            SubjektivHostContext {
                worker_id: format!("job:{}", snapshot.attempt.attempt_id),
                session_id: format!("job:{}", snapshot.attempt.attempt_id),
            },
        )
        .map_err(|error| crate::jobs::JobServiceError::Configuration(error.to_string()))?;
        let feature = worker::feature::builtin::memory::SubjektivConsolidationToolsFeature::new(
            connection.clone(),
        )
        .map_err(|error| crate::jobs::JobServiceError::Configuration(error.to_string()))?;
        Ok(worker::job::JobFeatureGrant {
            features: worker::feature::FeatureRegistryBuilder::new().with_module(feature),
            satisfied_requirements: vec!["feature.subjektiv"],
            input_authority: Some(adapter.clone()),
            finalizer: Some(Arc::new(LocalConsolidationFinalizer {
                adapter,
                connection,
            })),
        })
    }
}
struct LocalConsolidationHost {
    host: Arc<LocalSubjectHost>,
    grant: LocalConsolidationGrant,
    job_id: String,
    attempt_id: String,
    fence: Arc<dyn crate::jobs::JobAttemptFence>,
}
impl LocalConsolidationHost {
    fn live(&self) -> Result<(), SubjektivHostError> {
        self.host.ensure_live()?;
        self.fence
            .ensure_live()
            .map_err(SubjektivHostError::Unavailable)
    }
    fn denied<T>(&self) -> Result<T, SubjektivHostError> {
        Err(SubjektivHostError::InvalidArgument(
            "consolidation Job has no Subject body/extraction authority".into(),
        ))
    }
}
#[async_trait::async_trait]
impl worker::job::JobInputAuthority for LocalConsolidationHost {
    async fn authorize_supply(&self) -> Result<(), String> {
        let _effects = self.fence.enter()?;
        let attempt = format!("job:{}", self.attempt_id);
        self.authorize_operation(
            &SubjektivHostContext {
                worker_id: attempt.clone(),
                session_id: attempt,
            },
            "memory.consolidation.supply",
        )
        .map_err(|error| error.to_string())
    }
}

impl SubjektivHost for LocalConsolidationHost {
    fn authorize_operation(
        &self,
        context: &SubjektivHostContext,
        operation: &str,
    ) -> Result<(), SubjektivHostError> {
        self.live()?;
        let attempt = format!("job:{}", self.attempt_id);
        if context.worker_id != attempt || context.session_id != attempt {
            return Err(SubjektivHostError::PermissionDenied(
                "context is not bound to this local consolidation attempt".into(),
            ));
        }
        // Missing operations are the finite operation grant issued by the old
        // Host, not a shared-set reference. Explicit empty stays empty.
        if !CONSOLIDATION_OPERATIONS.contains(&operation)
            || self
                .grant
                .operations
                .as_ref()
                .is_some_and(|keys| !keys.iter().any(|key| key == operation))
        {
            return Err(SubjektivHostError::PermissionDenied(format!(
                "operation `{operation}` is not granted by the local consolidation attempt"
            )));
        }
        self.host.authorize_current(operation)
    }

    fn settings(&self) -> SubjektivHostSettings {
        self.host.settings()
    }
    fn consolidation_granted(&self) -> bool {
        true
    }
    fn memory(
        &self,
        context: &SubjektivHostContext,
        operation: SubjektivMemoryBackendOperation,
    ) -> Result<SubjektivMemoryBackendResponse, SubjektivHostError> {
        let _effects = self
            .fence
            .enter()
            .map_err(SubjektivHostError::Unavailable)?;
        let operation_name = memory_operation_name(&operation);
        self.authorize_operation(context, operation_name)?;
        let authority = subjektiv::api::HostOperationContext::validated_consolidation(
            &self.host.catalog.store,
            &self.grant.binding.subject_id,
            Some(self.grant.candidate_ids.clone()),
            Some(subjektiv::api::JobAttemptBinding {
                job_id: self.job_id.clone(),
                attempt_id: self.attempt_id.clone(),
            }),
        )
        .map_err(operation_error)?;
        let response = subjektiv::api::execute(
            &self.host.memory_effect_store(operation_name)?,
            &authority,
            operation,
        )
        .map_err(operation_error)?;
        self.authorize_operation(context, operation_name)?;
        Ok(response)
    }
    fn session(
        &self,
        _context: &SubjektivHostContext,
        _operation: SubjektivSessionBackendOperation,
    ) -> Result<SubjektivSessionBackendResponse, SubjektivHostError> {
        self.denied()
    }
    fn stage_candidate(
        &self,
        _: &SubjektivHostContext,
        _: memory::subject::MemoryStageCandidateOperation,
    ) -> Result<SubjektivStageCandidateResponse, SubjektivHostError> {
        self.denied()
    }
    fn record_session(
        &self,
        _: &SubjektivHostContext,
        _: bool,
    ) -> Result<SubjektivRecordSessionResponse, SubjektivHostError> {
        self.denied()
    }
    fn request_consolidation(
        &self,
        _: &SubjektivHostContext,
        _: memory::subject::MemoryConsolidateStagingOperation,
    ) -> Result<memory::subject::MemoryConsolidationOutput, SubjektivHostError> {
        self.denied()
    }
}
struct LocalConsolidationFinalizer {
    adapter: Arc<LocalConsolidationHost>,
    connection: worker::subjektiv::SubjektivHostConnection,
}
#[async_trait::async_trait]
impl worker::job::JobResultFinalizer for LocalConsolidationFinalizer {
    fn validate_profile(&self, manifest: &manifest::WorkerManifest) -> Result<(), String> {
        let config = &manifest.feature.subjektiv;
        if !config.profile.enabled
            || !config.profile.consolidation_tools
            || config.profile.extraction.enabled
            || config.workspace_settings.is_some()
        {
            return Err("local consolidation requires enabled decision policy without extraction or Backend settings".into());
        }
        Ok(())
    }
    async fn finalize(
        &self,
        result: serde_json::Value,
        manifest: manifest::WorkerManifest,
        client: Box<dyn agen::llm_client::LlmClient>,
        cancellation: worker::feature::background::BackgroundTaskCancellation,
    ) -> Result<serde_json::Value, agen::tool::ToolError> {
        use agen::tool::ToolError;
        self.adapter.live().map_err(ToolError::from)?;
        if result
            != serde_json::json!({"subject_id":self.adapter.grant.binding.subject_id,"candidate_ids":self.adapter.grant.candidate_ids})
        {
            return Err(ToolError::InvalidArgument("result must claim exactly the bound Subject/batch, without model surface/disposition assertions".into()));
        }
        for id in &self.adapter.grant.candidate_ids {
            if self
                .adapter
                .host
                .catalog
                .store
                .staging_resolution(&self.adapter.grant.binding.subject_id, id)
                .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?
                .is_none()
            {
                return Err(ToolError::InvalidArgument(format!(
                    "candidate {id} is unresolved"
                )));
            }
        }
        let prompts = worker::PromptCatalog::builtins_only()
            .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;
        let feature = worker::subjektiv::SubjektivSurfaceLifecycleFeature::for_host(
            self.connection.clone(),
            manifest,
            client,
            Arc::new(prompts.into()),
            worker::WorkerWorkspaceContext::no_workspace(),
        )
        .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;
        let surface = feature
            .complete_for_job(cancellation, None)
            .await
            .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;
        self.adapter.live().map_err(ToolError::from)?;
        let mut value = result;
        value
            .as_object_mut()
            .expect("checked object")
            .insert("surface".into(), surface);
        subjektiv::job::validate_result(
            &self.adapter.host.catalog.store,
            &self.adapter.grant.binding.subject_id,
            &self.adapter.grant.candidate_ids,
            &self.adapter.job_id,
            &self.adapter.attempt_id,
            &value,
        )
        .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;
        subjektiv::job::with_dispositions(
            &self.adapter.host.catalog.store,
            &self.adapter.grant.binding.subject_id,
            &self.adapter.grant.candidate_ids,
            &value,
        )
        .map_err(|e| ToolError::ExecutionFailed(e.to_string()))
    }
}

#[cfg(test)]
mod tests;

pub(crate) fn valid_subject_id(value: &str) -> bool {
    value
        .strip_prefix("subject-")
        .and_then(|id| uuid::Uuid::parse_str(id).ok())
        .is_some_and(|id| format!("subject-{id}") == value)
}
