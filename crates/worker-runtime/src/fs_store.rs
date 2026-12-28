//! Filesystem persistence for the Runtime catalog and Worker aggregates.
//!
//! Atomically publishes settled Worker status, execution binding, and pending lifecycle operations
//! as one Worker record. Session content and metadata projections use separate stores;
//! sockets and run paths do not substitute for durable identity.
//!
//! Versioned conversion copies the Runtime tree into staging under the OS owner lock, validates
//! Worker record/metadata/Manifest identity consistency, then syncs and switches trees.
//! Partially converted trees are not opened as normal authority. Duplicate identities, existing
//! targets, missing Workspace bindings, and metadata identity mismatches are rejected, not guessed away.
//! After interruption, staging/backup and validation determine which tree to publish;
//! writes do not continue into an incomplete tree.
//!
//! Directories without Worker records are archived, not adopted into the normal catalog.
//! Archive target collisions are rejected; data of unknown ownership is never overwritten or deleted.
//! Symlinks/special files are rejected except recognizable stopped sockets. Preserving historical
//! data and deciding whether execution hints can migrate are separate judgments.

use crate::catalog::{
    ConfigBundleRef, CreateWorkerRequest, LogicalWorkdirAttachment, ProfileSelector, WorkerStatus,
    WorkingDirectoryAttachmentStatus,
};
use crate::config_bundle::ConfigBundle;
use crate::diagnostics::{DiagnosticSeverity, RuntimeDiagnostic};
use crate::error::RuntimeError;
use crate::execution::WorkerLifecycleOperationId;
use crate::identity::{
    LegacyWorkerIdentityMapping, WorkerId, WorkerRef, legacy_worker_identity_mapping_digest,
};
use crate::management::{RuntimeBackendKind, RuntimeStatus};
use crate::profile_archive::ProfileSourceArchiveRef;
use fs4::fs_std::FileExt;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};

#[cfg(feature = "test-support")]
#[path = "test_support.rs"]
pub mod test_support;

pub(crate) const SCHEMA_VERSION: u32 = 23;
const MEMORY_RETIREMENT_SCHEMA_VERSION: u32 = 21;
const FEATURE_INITIALIZATION_SCHEMA_VERSION: u32 = 22;

#[path = "fs_store_feature_initialization.rs"]
mod feature_initialization_migration;
#[cfg(test)]
#[path = "fs_store_feature_initialization_tests.rs"]
mod feature_initialization_migration_tests;

#[path = "fs_store_memory_retirement.rs"]
mod memory_retirement;
#[cfg(test)]
#[path = "fs_store_memory_retirement_tests.rs"]
mod memory_retirement_tests;
const RUNTIME_FILE: &str = "runtime.json";
const WORKERS_DIR: &str = "workers";
const ORPHANED_WORKERS_DIR: &str = "orphaned-workers";
const WORKER_FILE: &str = "worker.json";
const WORKER_METADATA_FILE: &str = "metadata.json";
const MAX_WORKER_RECORD_BYTES: u64 = 8 * 1024 * 1024;
const MAX_PERSISTED_WORKER_RECORDS: usize = 4096;

static NEXT_TMP_SEQUENCE: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub(crate) enum AtomicWriteFault {
    None = 0,
    BeforeRename = 1,
    AfterRename = 2,
}

impl AtomicWriteFault {
    fn take(slot: &AtomicU8) -> Self {
        match slot.swap(Self::None as u8, Ordering::AcqRel) {
            value if value == Self::BeforeRename as u8 => Self::BeforeRename,
            value if value == Self::AfterRename as u8 => Self::AfterRename,
            _ => Self::None,
        }
    }
}

/// Options for constructing a filesystem-backed Runtime store.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FsRuntimeStoreOptions {
    /// Root directory containing this Runtime's store data.
    pub root: PathBuf,
    pub runtime_id: String,
    pub display_name: Option<String>,
}

impl FsRuntimeStoreOptions {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            runtime_id: "local".to_string(),
            display_name: None,
        }
    }
    pub fn with_runtime_id(mut self, runtime_id: impl Into<String>) -> Self {
        self.runtime_id = runtime_id.into();
        self
    }
}

#[derive(Debug)]
struct RuntimeStoreOwnerLock {
    file: File,
}

impl Drop for RuntimeStoreOwnerLock {
    fn drop(&mut self) {
        let _ = FileExt::unlock(&self.file);
    }
}

/// Filesystem persistence boundary for one Worker Runtime state.
///
/// Authority is the Workspace-owned typed Worker identity. Legacy pod paths, socket
/// paths, and session paths are deliberately not part of the layout or lookup API.
#[derive(Clone, Debug)]
pub struct FsRuntimeStore {
    root: PathBuf,
    _owner_lock: Option<Arc<RuntimeStoreOwnerLock>>,
    worker_write_fault: Arc<AtomicU8>,
    #[cfg(test)]
    worker_reconcile_sync_fault: Arc<std::sync::atomic::AtomicBool>,
    #[cfg(test)]
    worker_reconcile_read_fault: Arc<std::sync::atomic::AtomicBool>,
    #[cfg(test)]
    worker_reconcile_counts: Arc<(
        std::sync::atomic::AtomicUsize,
        std::sync::atomic::AtomicUsize,
    )>,
}

impl PartialEq for FsRuntimeStore {
    fn eq(&self, other: &Self) -> bool {
        self.root == other.root
    }
}

impl Eq for FsRuntimeStore {}

impl FsRuntimeStore {
    pub fn migration_plan(
        options: &FsRuntimeStoreOptions,
    ) -> Result<FsRuntimeStoreMigrationPlan, RuntimeError> {
        let _owner_lock = acquire_runtime_store_owner_lock(&options.root)?;
        plan_runtime_store_migration(&options.root, &options.runtime_id).map(|(plan, _)| plan)
    }

    pub fn migrate(
        options: &FsRuntimeStoreOptions,
    ) -> Result<FsRuntimeStoreMigrationPlan, RuntimeError> {
        let _owner_lock = acquire_runtime_store_owner_lock(&options.root)?;
        recover_runtime_store_migration(&options.root)?;
        migrate_runtime_store(&options.root, &options.runtime_id)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn runtime_dir(&self) -> &Path {
        &self.root
    }

    #[cfg(test)]
    pub(crate) fn fail_next_worker_write(&self, fault: AtomicWriteFault) {
        self.worker_write_fault
            .store(fault as u8, Ordering::Release);
    }

    #[cfg(test)]
    pub(crate) fn fail_next_worker_reconcile_sync(&self) {
        self.worker_reconcile_sync_fault
            .store(true, Ordering::Release);
    }

    #[cfg(test)]
    pub(crate) fn fail_next_worker_reconcile_read(&self) {
        self.worker_reconcile_read_fault
            .store(true, Ordering::Release);
    }

    #[cfg(test)]
    pub(crate) fn test_worker_reconcile_counts(&self) -> (usize, usize) {
        (
            self.worker_reconcile_counts.0.load(Ordering::Acquire),
            self.worker_reconcile_counts.1.load(Ordering::Acquire),
        )
    }

    pub(crate) fn open_or_create(
        root: PathBuf,
        runtime_id: &str,
    ) -> Result<OpenedFsRuntimeStore, RuntimeError> {
        let parent = runtime_store_parent(&root)?;
        fs::create_dir_all(parent).map_err(|source| RuntimeError::StoreIo {
            operation: "create runtime store parent",
            path: parent.to_path_buf(),
            source,
        })?;
        let owner_lock = acquire_runtime_store_owner_lock(&root)?;
        recover_runtime_store_migration(&root)?;
        let root_existed = root.exists();
        if root_existed && !root.is_dir() {
            return Err(RuntimeError::StoreCorrupt {
                operation: "open runtime store",
                path: root,
                message: "runtime path exists but is not a directory".to_string(),
            });
        }

        if !root_existed {
            fs::create_dir_all(&root).map_err(|source| RuntimeError::StoreIo {
                operation: "create runtime store root",
                path: root.clone(),
                source,
            })?;
        }
        let snapshot_exists = root.join(RUNTIME_FILE).is_file();
        if root_existed && !snapshot_exists {
            validate_fresh_runtime_store_layout(&root)?;
        }

        if !snapshot_exists {
            let workers_dir = root.join(WORKERS_DIR);
            fs::create_dir_all(&workers_dir).map_err(|source| RuntimeError::StoreIo {
                operation: "create runtime store",
                path: workers_dir,
                source,
            })?;
        }

        if snapshot_exists {
            migrate_runtime_store(&root, runtime_id)?;
        }
        let store = Self {
            root,
            _owner_lock: Some(owner_lock),
            worker_write_fault: Arc::new(AtomicU8::new(AtomicWriteFault::None as u8)),
            #[cfg(test)]
            worker_reconcile_sync_fault: Default::default(),
            #[cfg(test)]
            worker_reconcile_read_fault: Default::default(),
            #[cfg(test)]
            worker_reconcile_counts: Default::default(),
        };
        let state = if snapshot_exists {
            Some(store.load_runtime_state()?)
        } else {
            None
        };
        Ok(OpenedFsRuntimeStore { store, state })
    }

    pub(crate) fn write_runtime_snapshot(
        &self,
        state: &PersistedRuntimeState,
    ) -> Result<(), RuntimeError> {
        let snapshot = RuntimeSnapshot::from_persisted(state);
        atomic_write_json(&self.runtime_path(), &snapshot, "write runtime snapshot")
    }

    /// Use the canonical pretty-JSON representation, including its final newline,
    /// to refuse writes that our bounded canonical reader could not reopen.
    pub(crate) fn validate_worker_record_size(
        &self,
        worker: &PersistedWorkerRecord,
    ) -> Result<(), RuntimeError> {
        let bytes = worker_record_serialized_size(worker)?;
        if bytes > MAX_WORKER_RECORD_BYTES {
            return Err(RuntimeError::InvalidRequest(format!(
                "Worker aggregate requires {bytes} bytes, exceeding canonical reader limit {MAX_WORKER_RECORD_BYTES}; retained lifecycle owners cannot be evicted"
            )));
        }
        Ok(())
    }

    pub(crate) fn preflight_cancel_result(
        &self,
        worker: &PersistedWorkerRecord,
    ) -> Result<(), RuntimeError> {
        // Reserve bounded room for a command acknowledgement as well as admission.
        // Oversized/unrecordable final evidence leaves the saved unknown intact.
        let bytes = worker_record_serialized_size(worker)?;
        if bytes.saturating_add(64 * 1024) > MAX_WORKER_RECORD_BYTES {
            return Err(RuntimeError::InvalidRequest(
                "Worker aggregate has no capacity for retained Cancel evidence".into(),
            ));
        }
        Ok(())
    }

    pub(crate) fn write_worker_record(
        &self,
        worker: &PersistedWorkerRecord,
    ) -> Result<(), RuntimeError> {
        self.ensure_worker_ref(&worker.worker_ref)?;
        self.validate_worker_record_size(worker)?;
        let worker_dir = self.worker_dir(&worker.worker_id);
        fs::create_dir_all(&worker_dir).map_err(|source| RuntimeError::StoreIo {
            operation: "create Worker store",
            path: worker_dir.clone(),
            source,
        })?;
        atomic_write_json_with_fault(
            &worker_dir.join(WORKER_FILE),
            &WorkerAggregateRecord::from_persisted(worker),
            "write Worker aggregate",
            AtomicWriteFault::take(&self.worker_write_fault),
        )?;
        Ok(())
    }

    /// Read one canonical aggregate without migration, cleanup, or tolerant
    /// startup enumeration. Reconciliation must not interpret an unreadable
    /// record as absent or replace it with an older in-memory projection.
    #[cfg(test)]
    pub(crate) fn read_worker_record(
        &self,
        worker_ref: &WorkerRef,
    ) -> Result<PersistedWorkerRecord, RuntimeError> {
        self.read_worker_record_file(worker_ref)
            .map(|(record, _)| record)
    }

    /// Reobserve and sync canonical authority after an uncertain aggregate write.
    ///
    /// The caller must hold the Worker operation lock; this store retains the
    /// Runtime owner lock. Sync the same file that was validated, then its directory
    /// and the directories owning newly created Worker paths. Read equality alone
    /// cannot discharge a failed post-rename sync. Any error leaves the caller's
    /// write outcome unresolved; this never writes an older memory projection.
    /// A returned record proves neither a matching operation nor live activation:
    /// the lifecycle owner must still compare request/operation, Stop and receipt.
    pub(crate) fn read_durable_worker_record(
        &self,
        worker_ref: &WorkerRef,
    ) -> Result<PersistedWorkerRecord, RuntimeError> {
        #[cfg(test)]
        self.worker_reconcile_counts
            .0
            .fetch_add(1, Ordering::AcqRel);
        self.read_durable_worker_record_with_sync(worker_ref, |file| {
            #[cfg(test)]
            self.worker_reconcile_counts
                .1
                .fetch_add(1, Ordering::AcqRel);
            #[cfg(test)]
            if self
                .worker_reconcile_sync_fault
                .swap(false, Ordering::AcqRel)
            {
                return Err(std::io::Error::other(
                    "injected reconciliation sync failure",
                ));
            }
            file.sync_all()
        })
    }

    /// Compare the entire typed aggregate, including request owner, receipt,
    /// attachments and Stop, after durability is confirmed under owner locks.
    pub(crate) fn reconcile_worker_record(
        &self,
        expected: &PersistedWorkerRecord,
    ) -> Result<(PersistedWorkerRecord, bool), RuntimeError> {
        let observed = self.read_durable_worker_record(&expected.worker_ref)?;
        let document = |record: &PersistedWorkerRecord| {
            serde_json::to_value(WorkerAggregateRecord::from_persisted(record))
                .map_err(|error| RuntimeError::InvalidRequest(error.to_string()))
        };
        let matches = document(&observed)? == document(expected)?;
        Ok((observed, matches))
    }

    fn read_durable_worker_record_with_sync(
        &self,
        worker_ref: &WorkerRef,
        mut sync: impl FnMut(&File) -> std::io::Result<()>,
    ) -> Result<PersistedWorkerRecord, RuntimeError> {
        if self._owner_lock.is_none() {
            return Err(RuntimeError::InvalidRequest(
                "Worker aggregate reconciliation requires the Runtime store owner lock".to_string(),
            ));
        }
        #[cfg(test)]
        if self
            .worker_reconcile_read_fault
            .swap(false, Ordering::AcqRel)
        {
            return Err(RuntimeError::StoreCommitOutcomeUnknown {
                operation: "read reconciled Worker aggregate",
                path: self.worker_dir(&worker_ref.worker_id).join(WORKER_FILE),
                source: std::io::Error::other("injected reconciliation read failure"),
            });
        }
        let (record, file) = self.read_worker_record_file(worker_ref)?;
        let worker_dir = self.worker_dir(&worker_ref.worker_id);
        let path = worker_dir.join(WORKER_FILE);
        let unknown = |source| RuntimeError::StoreCommitOutcomeUnknown {
            operation: "sync reconciled Worker aggregate",
            path: path.clone(),
            source,
        };
        sync(&file).map_err(&unknown)?;
        for directory in [worker_dir, self.root.join(WORKERS_DIR), self.root.clone()] {
            let file = File::open(directory).map_err(&unknown)?;
            sync(&file).map_err(&unknown)?;
        }
        Ok(record)
    }

    fn read_worker_record_file(
        &self,
        worker_ref: &WorkerRef,
    ) -> Result<(PersistedWorkerRecord, File), RuntimeError> {
        let worker_dir = self.worker_dir(&worker_ref.worker_id);
        for directory in [&self.root, &self.root.join(WORKERS_DIR), &worker_dir] {
            let metadata = fs::symlink_metadata(directory).map_err(|source| {
                if source.kind() == std::io::ErrorKind::NotFound {
                    RuntimeError::StoreMissing {
                        operation: "reconcile Worker aggregate",
                        path: directory.to_path_buf(),
                    }
                } else {
                    runtime_io_error("reconcile Worker aggregate", directory, source)
                }
            })?;
            if !metadata.file_type().is_dir() {
                return Err(RuntimeError::StoreCorrupt {
                    operation: "reconcile Worker aggregate",
                    path: directory.to_path_buf(),
                    message: "Worker aggregate directory is not a regular directory".to_string(),
                });
            }
        }
        let path = worker_dir.join(WORKER_FILE);
        let (aggregate, file): (WorkerAggregateRecord, File) =
            read_bounded_json_file(&path, "reconcile Worker aggregate")?;
        let record = aggregate.validate(&path)?;
        if record.worker_ref != *worker_ref || record.worker_id != worker_ref.worker_id {
            return Err(RuntimeError::StoreCorrupt {
                operation: "reconcile Worker aggregate",
                path,
                message: "Worker aggregate does not match the requested identity".to_string(),
            });
        }
        Ok((record, file))
    }

    pub(crate) fn delete_worker_record(&self, worker_id: &WorkerId) -> Result<(), RuntimeError> {
        self.delete_worker_record_with_intent(
            worker_id,
            session_store::retention::SessionDeletionIntent::Ordinary,
        )
    }

    pub(crate) fn delete_worker_record_with_intent(
        &self,
        worker_id: &WorkerId,
        intent: session_store::retention::SessionDeletionIntent,
    ) -> Result<(), RuntimeError> {
        let worker_dir = self.worker_dir(worker_id);
        if !worker_dir.exists() {
            return Ok(());
        }
        crate::retention::delete_worker_aggregate(&self.root, &worker_dir, intent)
    }

    pub(crate) fn load_runtime_state(&self) -> Result<PersistedRuntimeState, RuntimeError> {
        let runtime_path = self.runtime_path();
        let mut snapshot: RuntimeSnapshot = read_json(&runtime_path, "read runtime snapshot")?;
        snapshot.validate(&runtime_path)?;

        let workers_dir = self.root.join(WORKERS_DIR);
        if !workers_dir.exists() {
            return Err(RuntimeError::StoreMissing {
                operation: "read workers",
                path: workers_dir,
            });
        }
        if !workers_dir.is_dir() {
            return Err(RuntimeError::StoreCorrupt {
                operation: "read workers",
                path: workers_dir,
                message: "workers path exists but is not a directory".to_string(),
            });
        }

        let mut workers = BTreeMap::new();
        let mut worker_dirs = fs::read_dir(&workers_dir)
            .map_err(|source| RuntimeError::StoreIo {
                operation: "read workers",
                path: workers_dir.clone(),
                source,
            })?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|source| RuntimeError::StoreIo {
                operation: "read workers",
                path: workers_dir.clone(),
                source,
            })?;
        worker_dirs.sort_by_key(|entry| entry.path());

        if worker_dirs.len() > MAX_PERSISTED_WORKER_RECORDS {
            return Err(RuntimeError::StoreCorrupt {
                operation: "read Worker identities",
                path: workers_dir,
                message: format!(
                    "Worker record count {} exceeds limit {MAX_PERSISTED_WORKER_RECORDS}",
                    worker_dirs.len()
                ),
            });
        }

        for entry in worker_dirs {
            let path = entry.path();
            let is_directory = entry
                .file_type()
                .map(|file_type| file_type.is_dir() && !file_type.is_symlink())
                .unwrap_or(false);
            if !is_directory {
                record_worker_load_diagnostic(
                    &mut snapshot,
                    None,
                    "ignored invalid Worker store entry while loading Runtime store",
                );
                continue;
            }
            let aggregate_path = path.join(WORKER_FILE);
            let aggregate: WorkerAggregateRecord =
                match read_bounded_json(&aggregate_path, "read Worker aggregate") {
                    Ok(aggregate) => aggregate,
                    Err(_error) => {
                        record_worker_load_diagnostic(
                            &mut snapshot,
                            None,
                            "ignored corrupt Worker aggregate while loading Runtime store",
                        );
                        continue;
                    }
                };
            let worker_ref = aggregate.worker_ref.clone();
            let worker = match aggregate.validate(&aggregate_path) {
                Ok(worker) => worker,
                Err(_error) => {
                    record_worker_load_diagnostic(
                        &mut snapshot,
                        Some(worker_ref),
                        "ignored invalid Worker aggregate while loading Runtime store",
                    );
                    continue;
                }
            };
            if workers.insert(worker.worker_id.clone(), worker).is_some() {
                record_worker_load_diagnostic(
                    &mut snapshot,
                    None,
                    "ignored duplicate Worker identity while loading Runtime store",
                );
            }
        }

        Ok(snapshot.into_persisted(workers))
    }

    fn ensure_worker_ref(&self, _worker_ref: &WorkerRef) -> Result<(), RuntimeError> {
        Ok(())
    }

    fn runtime_path(&self) -> PathBuf {
        self.root.join(RUNTIME_FILE)
    }

    pub(crate) fn worker_originals_absent(
        &self,
        worker_id: WorkerId,
    ) -> Result<bool, RuntimeError> {
        let path = self.worker_dir(&worker_id);
        match fs::symlink_metadata(&path) {
            Ok(_) => Ok(false),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(true),
            Err(source) => Err(RuntimeError::StoreIo {
                operation: "confirm Subject Worker original absence",
                path,
                source,
            }),
        }
    }

    fn worker_dir(&self, worker_id: &WorkerId) -> PathBuf {
        self.root.join(WORKERS_DIR).join(worker_id.to_string())
    }
}

fn validate_fresh_runtime_store_layout(root: &Path) -> Result<(), RuntimeError> {
    let entries = fs::read_dir(root).map_err(|source| RuntimeError::StoreIo {
        operation: "inspect uninitialized runtime store",
        path: root.to_path_buf(),
        source,
    })?;
    for entry in entries {
        let entry = entry.map_err(|source| RuntimeError::StoreIo {
            operation: "inspect uninitialized runtime store",
            path: root.to_path_buf(),
            source,
        })?;
        let file_type = entry.file_type().map_err(|source| RuntimeError::StoreIo {
            operation: "inspect uninitialized runtime store entry",
            path: entry.path(),
            source,
        })?;
        let name = entry.file_name();
        let enrollment_receipt = name.to_str().is_some_and(|name| {
            name.strip_prefix("enrollment-")
                .and_then(|name| name.strip_suffix(".json"))
                .is_some_and(|digest| {
                    digest.len() == 64
                        && digest
                            .bytes()
                            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
                })
        });
        // Local auth setup can precede the first Runtime start. These sidecars
        // are not a Runtime snapshot or Worker authority; never consume them as one.
        if file_type.is_file()
            && (name == "auth.toml" || name == "auth-command.lock" || enrollment_receipt)
        {
            continue;
        }
        return Err(RuntimeError::StoreCorrupt {
            operation: "open runtime store",
            path: root.to_path_buf(),
            message: format!(
                "unexpected persistence `{}` exists without a Runtime snapshot",
                entry.file_name().to_string_lossy()
            ),
        });
    }
    Ok(())
}

#[path = "fs_store_lifecycle_receipts.rs"]
mod lifecycle_receipts;
pub use lifecycle_receipts::{FencedLifecycleReceiptSource, LifecycleSessionReceipt};

fn runtime_store_owner_lock_path(root: &Path) -> Result<PathBuf, RuntimeError> {
    let root_parent = runtime_store_parent(root)?;
    let parent = fs::canonicalize(root_parent).map_err(|source| RuntimeError::StoreIo {
        operation: "resolve runtime store owner lock parent",
        path: root_parent.to_path_buf(),
        source,
    })?;
    let name = root.file_name().ok_or_else(|| RuntimeError::StoreCorrupt {
        operation: "resolve runtime store owner lock",
        path: root.to_path_buf(),
        message: "runtime store root has no file name".to_string(),
    })?;
    let mut lock_name = std::ffi::OsString::from(".");
    lock_name.push(name);
    lock_name.push(".runtime-owner.lock");
    Ok(parent.join(lock_name))
}

fn acquire_runtime_store_owner_lock(
    root: &Path,
) -> Result<Arc<RuntimeStoreOwnerLock>, RuntimeError> {
    let lock_path = runtime_store_owner_lock_path(root)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|source| RuntimeError::StoreIo {
            operation: "open runtime store owner lock",
            path: root.to_path_buf(),
            source,
        })?;
    match file.try_lock_exclusive() {
        Ok(true) => Ok(Arc::new(RuntimeStoreOwnerLock { file })),
        Ok(false) => Err(RuntimeError::RuntimeStoreAlreadyOpen {
            path: root.to_path_buf(),
        }),
        Err(source) if source.kind() == std::io::ErrorKind::WouldBlock => {
            Err(RuntimeError::RuntimeStoreAlreadyOpen {
                path: root.to_path_buf(),
            })
        }
        Err(source) => Err(RuntimeError::StoreIo {
            operation: "acquire runtime store owner lock",
            path: root.to_path_buf(),
            source,
        }),
    }
}

#[derive(Debug)]
pub(crate) struct OpenedFsRuntimeStore {
    pub(crate) store: FsRuntimeStore,
    pub(crate) state: Option<PersistedRuntimeState>,
}

#[derive(Clone, Debug)]
pub(crate) struct PersistedRuntimeState {
    pub(crate) subject_delete_worker_fences:
        BTreeMap<WorkerId, crate::runtime::SubjectDeleteWorkerFence>,
    pub(crate) subject_create_recovery_fences:
        BTreeMap<WorkerId, crate::runtime::SubjectCreateRecoveryFence>,
    pub(crate) subject_releases: Vec<(
        runtime_api::SubjectReleaseRequest,
        runtime_api::SubjectReleaseState,
    )>,
    pub(crate) display_name: Option<String>,
    pub(crate) status: RuntimeStatus,
    pub(crate) next_diagnostic_id: u64,
    pub(crate) workers: BTreeMap<WorkerId, PersistedWorkerRecord>,
    pub(crate) workspace_owners: BTreeMap<String, String>,
    pub(crate) diagnostics: Vec<RuntimeDiagnostic>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PersistedWorkerExecutionBinding {}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PersistedWorkerExecution {
    pub(crate) request: CreateWorkerRequest,
    pub(crate) binding: Option<PersistedWorkerExecutionBinding>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PersistedWorkerRestoreMode {
    Automatic,
    Explicit,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PersistedWorkerRestoreOperation {
    pub(crate) operation_id: WorkerLifecycleOperationId,
    pub(crate) mode: PersistedWorkerRestoreMode,
    pub(crate) commit: crate::runtime::RestoreCommitFact,
    pub(crate) source_repair_possible: bool,
    pub(crate) request: CreateWorkerRequest,
    pub(crate) binding: Option<PersistedWorkerExecutionBinding>,
    pub(crate) last_settled_status: WorkerStatus,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "operation", content = "intent", rename_all = "snake_case")]
pub(crate) enum PersistedWorkerLifecycleOperation {
    Create(PersistedWorkerCreateOperation),
    Restore(PersistedWorkerRestoreOperation),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PersistedWorkerCreateOperation {
    // Legacy interrupted Create had no operation identity. Never invent one.
    pub(crate) operation_id: Option<WorkerLifecycleOperationId>,
    pub(crate) request: Option<CreateWorkerRequest>,
    pub(crate) binding: Option<PersistedWorkerExecutionBinding>,
}

// A saved admission precedes execution ownership. Legacy aggregates could store
// it beside a settled status, including when their restore specification was lost.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PersistedWorkerRestoreAdmission {
    pub(crate) operation_id: WorkerLifecycleOperationId,
    pub(crate) execution: Option<PersistedWorkerExecution>,
}

// Released aggregates could save an execution projection or terminal receipt
// before clearing their active Restore marker. Neither fact proves current live
// readiness. Recovery may only replay that receipt or attest the SAME operation;
// it must never construct/reclaim a candidate as an uncommitted admission.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PersistedWorkerRestoreFinalization {
    pub(crate) operation_id: WorkerLifecycleOperationId,
    pub(crate) execution: Option<PersistedWorkerExecution>,
    pub(crate) evidence: RestoreFinalizationEvidence,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RestoreFinalizationEvidence {
    ReceiptStored,
    LegacyAggregatePublished,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", content = "execution", rename_all = "snake_case")]
pub(crate) enum PersistedWorkerExecutionState {
    NotStarted(Option<PersistedWorkerExecution>),
    Runnable(PersistedWorkerExecution),
    RestoreAdmitted(PersistedWorkerRestoreAdmission),
    RestoreFinalization(PersistedWorkerRestoreFinalization),
    Stopped(Option<PersistedWorkerExecution>),
    /// Explicit no-auto-restore intent; neither termination proof nor a pending Stop.
    Suspended(Option<PersistedWorkerExecution>),
    ReconciliationRequired(PersistedWorkerLifecycleOperation),
}

#[derive(Clone, Debug)]
pub(crate) struct PersistedWorkerRecord {
    pub(crate) cancel_results: BTreeMap<String, crate::runtime::CancelRequestResult>,
    pub(crate) workdir_attachments_guard: crate::runtime::WorkdirAttachmentsGuard,
    pub(crate) restore_guard: crate::runtime::RestoreGuard,
    pub(crate) worker_ref: WorkerRef,
    pub(crate) worker_id: WorkerId,
    pub(crate) profile: ProfileSelector,
    pub(crate) display_name: Option<String>,
    pub(crate) profile_source: ProfileSourceArchiveRef,
    pub(crate) config_bundle: Option<ConfigBundleRef>,
    pub(crate) created_at_ms: Option<u64>,
    pub(crate) status: WorkerStatus,
    pub(crate) last_finished_submission_request_id: Option<String>,
    pub(crate) execution_state: PersistedWorkerExecutionState,
    pub(crate) workspace_id: Option<String>,
    pub(crate) workdir_attachments: Vec<WorkingDirectoryAttachmentStatus>,
    pub(crate) logical_workdir_attachments: Vec<LogicalWorkdirAttachment>,
}

fn runtime_io_error(operation: &'static str, path: &Path, source: std::io::Error) -> RuntimeError {
    RuntimeError::StoreIo {
        operation,
        path: path.to_path_buf(),
        source,
    }
}

fn runtime_store_corrupt(path: &Path, message: String) -> RuntimeError {
    RuntimeError::StoreCorrupt {
        operation: "migrate Worker identity",
        path: path.to_path_buf(),
        message,
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsRuntimeStoreMigrationPlan {
    pub current_schema_version: u32,
    pub target_schema_version: u32,
    pub migration_required: bool,
    pub worker_count: usize,
    pub archived_orphan_worker_count: usize,
    pub migrated_worker_aggregate_count: usize,
    pub migrated_diagnostic_worker_ref_count: usize,
    pub cleared_diagnostic_worker_ref_count: usize,
    pub mapping_digest: String,
    pub mappings: Vec<LegacyWorkerIdentityMapping>,
    pub excluded_ephemeral_paths: Vec<String>,
}

#[derive(Clone, Debug)]
struct PlannedRuntimeWorkerMigration {
    worker_id: WorkerId,
    source_dir: PathBuf,
    workspace_id: Option<String>,
}

fn plan_runtime_store_migration(
    root: &Path,
    _runtime_id: &str,
) -> Result<
    (
        FsRuntimeStoreMigrationPlan,
        Vec<PlannedRuntimeWorkerMigration>,
    ),
    RuntimeError,
> {
    let runtime_path = root.join(RUNTIME_FILE);
    let bytes =
        fs::read(&runtime_path).map_err(|error| runtime_io_error("read", &runtime_path, error))?;
    let document: serde_json::Value = serde_json::from_slice(&bytes).map_err(|error| {
        runtime_store_corrupt(
            &runtime_path,
            format!("decode Runtime state {}: {error}", runtime_path.display()),
        )
    })?;
    let schema_version = document
        .get("schema_version")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| {
            runtime_store_corrupt(
                &runtime_path,
                "Runtime state is missing schema_version".to_string(),
            )
        })?;
    let current_schema_version = u32::try_from(schema_version).map_err(|_| {
        runtime_store_corrupt(
            &runtime_path,
            format!("Runtime store schema version {schema_version} is out of range"),
        )
    })?;
    let staging = migration_sibling(root, "schema-v13-staging")?;
    let backup = migration_sibling(root, "pre-schema-v13-backup")?;
    if staging.exists() || backup.exists() {
        return Err(runtime_store_corrupt(
            root,
            format!(
                "unfinished Runtime migration artifact exists (staging={}, backup={})",
                staging.display(),
                backup.display()
            ),
        ));
    }
    if current_schema_version == SCHEMA_VERSION {
        // Runtime and Session schemas evolve independently. Probe only through
        // Session Store's non-mutating current-schema admission boundary; any
        // conversion still runs on the existing owner-locked staging tree.
        let migration_required = crate::retention::sessions_require_migration(root)?;
        let excluded_ephemeral_paths = if migration_required {
            runtime_tree_exclusions(root)?
        } else {
            Vec::new()
        };
        let archived_orphan_worker_count = if migration_required {
            orphaned_worker_directories(root)?.len()
        } else {
            0
        };
        let plan = FsRuntimeStoreMigrationPlan {
            current_schema_version,
            target_schema_version: SCHEMA_VERSION,
            migration_required,
            worker_count: 0,
            archived_orphan_worker_count,
            migrated_worker_aggregate_count: 0,
            migrated_diagnostic_worker_ref_count: 0,
            cleared_diagnostic_worker_ref_count: 0,
            mapping_digest: legacy_worker_identity_mapping_digest(&[]),
            mappings: Vec::new(),
            excluded_ephemeral_paths,
        };
        return Ok((plan, Vec::new()));
    }
    if !matches!(
        current_schema_version,
        MEMORY_RETIREMENT_SCHEMA_VERSION | FEATURE_INITIALIZATION_SCHEMA_VERSION
    ) {
        return Err(runtime_store_corrupt(
            &runtime_path,
            format!(
                "unsupported Runtime store schema version {schema_version}; expected {MEMORY_RETIREMENT_SCHEMA_VERSION}, {FEATURE_INITIALIZATION_SCHEMA_VERSION}, or {SCHEMA_VERSION}"
            ),
        ));
    }
    let excluded_ephemeral_paths = runtime_tree_exclusions(root)?;

    let workers_dir = root.join(WORKERS_DIR);
    let mut entries = fs::read_dir(&workers_dir)
        .map_err(|error| runtime_io_error("read workers", &workers_dir, error))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| runtime_io_error("read workers", &workers_dir, error))?;
    entries.sort_by_key(|entry| entry.file_name());
    let mut planned = Vec::with_capacity(entries.len());
    let mut archived_orphan_worker_count = 0;
    let mut target_ids = std::collections::BTreeSet::new();
    for entry in entries {
        let source_dir = entry.path();
        if !source_dir.is_dir() {
            return Err(runtime_store_corrupt(
                &source_dir,
                "workers directory contains a non-directory entry".to_string(),
            ));
        }
        let name = entry.file_name();
        let name = name.to_str().ok_or_else(|| {
            runtime_store_corrupt(&source_dir, "Worker directory is not UTF-8".to_string())
        })?;
        let snapshot_path = source_dir.join(WORKER_FILE);
        if !snapshot_path
            .try_exists()
            .map_err(|source| RuntimeError::StoreIo {
                operation: "inspect Worker record",
                path: snapshot_path.clone(),
                source,
            })?
        {
            archived_orphan_worker_count += 1;
            continue;
        }
        let worker_id = name.parse::<WorkerId>().map_err(|_| {
            runtime_store_corrupt(
                &source_dir,
                format!("Worker directory name must be a UUIDv7, found {name}"),
            )
        })?;
        if !target_ids.insert(worker_id) {
            return Err(runtime_store_corrupt(
                &snapshot_path,
                format!("Worker identity maps to duplicate target {worker_id}"),
            ));
        }
        let target_dir = workers_dir.join(worker_id.to_string());
        if target_dir.exists() && target_dir != source_dir {
            return Err(runtime_store_corrupt(
                &target_dir,
                format!("target Worker directory {worker_id} already exists"),
            ));
        }
        planned.push(PlannedRuntimeWorkerMigration {
            worker_id,
            source_dir,
            workspace_id: None,
        });
    }
    let mappings = Vec::new();
    let mut migrated_worker_aggregate_count = 0;
    for worker in &mut planned {
        let snapshot_path = worker.source_dir.join(WORKER_FILE);
        let snapshot: serde_json::Value = read_json(&snapshot_path, "read Worker record")?;
        let migrated = migrate_worker_record(snapshot, current_schema_version, &snapshot_path)?;
        if migrated.worker_id != worker.worker_id {
            return Err(runtime_store_corrupt(
                &snapshot_path,
                format!(
                    "Worker identity {} does not match directory identity {}",
                    migrated.worker_id, worker.worker_id
                ),
            ));
        }
        worker.workspace_id = worker.workspace_id.clone().or(migrated.workspace_id);

        let metadata_path = worker.source_dir.join(WORKER_METADATA_FILE);
        if metadata_path.is_file() {
            let metadata: serde_json::Value =
                read_json(&metadata_path, "read Worker aggregate metadata")?;
            let (_, migrated) =
                migrate_worker_aggregate_document(metadata, worker, &metadata_path)?;
            migrated_worker_aggregate_count += usize::from(migrated);
        }
    }
    let (_, diagnostic_refs) = migrate_runtime_document(document, &runtime_path)?;
    let plan = FsRuntimeStoreMigrationPlan {
        current_schema_version,
        target_schema_version: SCHEMA_VERSION,
        migration_required: true,
        worker_count: planned.len(),
        archived_orphan_worker_count,
        migrated_worker_aggregate_count,
        migrated_diagnostic_worker_ref_count: diagnostic_refs.migrated,
        cleared_diagnostic_worker_ref_count: diagnostic_refs.cleared,
        mapping_digest: legacy_worker_identity_mapping_digest(&mappings),
        mappings,
        excluded_ephemeral_paths,
    };
    Ok((plan, planned))
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct DiagnosticWorkerRefMigrationCounts {
    migrated: usize,
    cleared: usize,
}

fn migrate_worker_record(
    mut document: serde_json::Value,
    source_schema_version: u32,
    identity_path: &Path,
) -> Result<WorkerAggregateRecord, RuntimeError> {
    if !matches!(
        source_schema_version,
        MEMORY_RETIREMENT_SCHEMA_VERSION | FEATURE_INITIALIZATION_SCHEMA_VERSION
    ) || document
        .get("schema_version")
        .and_then(serde_json::Value::as_u64)
        != Some(u64::from(source_schema_version))
    {
        return Err(runtime_store_corrupt(
            identity_path,
            "Worker schema does not match supported Runtime migration source".into(),
        ));
    }
    if source_schema_version == MEMORY_RETIREMENT_SCHEMA_VERSION {
        feature_initialization_migration::migrate(&mut document, identity_path)?;
    }
    // Neither supported historical schema retained cancellation admission evidence.
    // Missing results are absence, not reconstructed successes or failures.
    if document.get("cancel_results").is_some() {
        return Err(runtime_store_corrupt(
            identity_path,
            "Historical Worker has unexpected Cancel evidence".into(),
        ));
    }
    document["cancel_results"] = serde_json::json!({});
    document["schema_version"] = serde_json::Value::from(SCHEMA_VERSION);
    let aggregate: WorkerAggregateRecord = serde_json::from_value(document)
        .map_err(|error| runtime_store_corrupt(identity_path, error.to_string()))?;
    aggregate.clone().validate(identity_path)?;
    Ok(aggregate)
}

fn runtime_worker_name(worker_id: WorkerId) -> String {
    format!("worker-runtime-{worker_id}")
}

fn migrate_worker_aggregate_document(
    mut document: serde_json::Value,
    worker: &PlannedRuntimeWorkerMigration,
    metadata_path: &Path,
) -> Result<(serde_json::Value, bool), RuntimeError> {
    let expected_name = runtime_worker_name(worker.worker_id);
    let metadata = document.as_object_mut().ok_or_else(|| {
        runtime_store_corrupt(
            metadata_path,
            "Worker aggregate metadata must be an object".to_string(),
        )
    })?;
    let actual_name = metadata
        .get("worker_name")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| {
            runtime_store_corrupt(
                metadata_path,
                "Worker aggregate metadata is missing worker_name".to_string(),
            )
        })?
        .to_string();
    let mut migrated = false;
    if actual_name != expected_name {
        return Err(runtime_store_corrupt(
            metadata_path,
            "Worker aggregate identity does not match its Worker UUID".into(),
        ));
    }

    if let Some(snapshot) = metadata
        .get_mut("resolved_manifest_snapshot")
        .filter(|snapshot| !snapshot.is_null())
    {
        let original_snapshot = snapshot.clone();
        match memory_retirement::retire_disabled_memory(snapshot) {
            memory_retirement::Retirement::Disabled => migrated = true,
            memory_retirement::Retirement::Unavailable(_) => {
                // Keep unavailable policy intact. It is never converted to an executable
                // current Manifest; the normal reader rejects it and Runtime records a
                // specific diagnostic without changing lifecycle/request history.
                let saved_name = snapshot
                    .get("manifest")
                    .unwrap_or(snapshot)
                    .pointer("/worker/name")
                    .and_then(serde_json::Value::as_str);
                if saved_name != Some(actual_name.as_str()) {
                    return Err(runtime_store_corrupt(
                        metadata_path,
                        "retired Worker manifest identity does not match metadata".into(),
                    ));
                }
                return Ok((document, migrated));
            }
            memory_retirement::Retirement::Unchanged => {}
        }
        let mut manifest = manifest::read_persisted_worker_manifest_snapshot(snapshot.clone())
            .map_err(|error| {
                runtime_store_corrupt(
                    metadata_path,
                    format!("decode Worker aggregate resolved manifest snapshot: {error}"),
                )
            })?;
        if manifest.worker.name != actual_name {
            return Err(runtime_store_corrupt(
                metadata_path,
                format!(
                    "Worker aggregate manifest identity {} does not match metadata identity {actual_name}",
                    manifest.worker.name
                ),
            ));
        }
        manifest.worker.name = expected_name.clone();
        *snapshot =
            manifest::write_persisted_worker_manifest_snapshot(&manifest).map_err(|error| {
                runtime_store_corrupt(
                    metadata_path,
                    format!("encode migrated Worker aggregate resolved manifest: {error}"),
                )
            })?;
        migrated |= *snapshot != original_snapshot;
    }
    metadata.insert(
        "worker_name".to_string(),
        serde_json::Value::String(expected_name.clone()),
    );

    let metadata: session_store::WorkerMetadata = serde_json::from_value(document.clone())
        .map_err(|error| {
            runtime_store_corrupt(
                metadata_path,
                format!("decode migrated Worker aggregate metadata: {error}"),
            )
        })?;
    if metadata.worker_name != expected_name {
        return Err(runtime_store_corrupt(
            metadata_path,
            "migrated Worker aggregate identity does not match its Worker UUID".to_string(),
        ));
    }
    if let Some(snapshot) = metadata.resolved_manifest_snapshot {
        let manifest =
            manifest::read_persisted_worker_manifest_snapshot(snapshot).map_err(|error| {
                runtime_store_corrupt(
                    metadata_path,
                    format!("decode migrated Worker aggregate resolved manifest: {error}"),
                )
            })?;
        if manifest.worker.name != expected_name {
            return Err(runtime_store_corrupt(
                metadata_path,
                "migrated Worker aggregate manifest identity does not match its Worker UUID"
                    .to_string(),
            ));
        }
    }
    Ok((document, migrated))
}

fn migrate_runtime_document(
    mut document: serde_json::Value,
    runtime_path: &Path,
) -> Result<(serde_json::Value, DiagnosticWorkerRefMigrationCounts), RuntimeError> {
    let object = document.as_object_mut().ok_or_else(|| {
        runtime_store_corrupt(runtime_path, "Runtime snapshot must be an object".into())
    })?;
    object.insert(
        "schema_version".into(),
        serde_json::Value::from(SCHEMA_VERSION),
    );
    let snapshot: RuntimeSnapshot = serde_json::from_value(document.clone()).map_err(|error| {
        runtime_store_corrupt(
            runtime_path,
            format!("decode migrated Runtime snapshot: {error}"),
        )
    })?;
    snapshot.validate(runtime_path)?;
    Ok((document, DiagnosticWorkerRefMigrationCounts::default()))
}

fn runtime_store_parent(root: &Path) -> Result<&Path, RuntimeError> {
    let parent = root.parent().ok_or_else(|| {
        runtime_store_corrupt(
            root,
            "Runtime store root has no parent directory".to_string(),
        )
    })?;
    Ok(if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    })
}

fn migration_sibling(root: &Path, suffix: &str) -> Result<PathBuf, RuntimeError> {
    let parent = runtime_store_parent(root)?;
    let name = root
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            runtime_store_corrupt(root, "Runtime store root name is not UTF-8".to_string())
        })?;
    Ok(parent.join(format!(".{name}.{suffix}")))
}

fn migration_directory_exists(path: &Path) -> Result<bool, RuntimeError> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(source) => {
            return Err(RuntimeError::StoreIo {
                operation: "inspect Runtime migration artifact",
                path: path.to_path_buf(),
                source,
            });
        }
    };
    if !metadata.file_type().is_dir() || metadata.file_type().is_symlink() {
        return Err(runtime_store_corrupt(
            path,
            "Runtime migration artifact is not a regular directory".to_string(),
        ));
    }
    Ok(true)
}

fn validate_current_runtime_store(root: &Path) -> Result<(), RuntimeError> {
    let store = FsRuntimeStore {
        root: root.to_path_buf(),
        _owner_lock: None,
        worker_write_fault: Arc::new(AtomicU8::new(AtomicWriteFault::None as u8)),
        #[cfg(test)]
        worker_reconcile_sync_fault: Default::default(),
        #[cfg(test)]
        worker_reconcile_read_fault: Default::default(),
        #[cfg(test)]
        worker_reconcile_counts: Default::default(),
    };
    store.load_runtime_state().map(|_| ())
}

fn validate_completed_migration_staging(root: &Path) -> Result<(), RuntimeError> {
    let store = FsRuntimeStore {
        root: root.to_path_buf(),
        _owner_lock: None,
        worker_write_fault: Arc::new(AtomicU8::new(AtomicWriteFault::None as u8)),
        #[cfg(test)]
        worker_reconcile_sync_fault: Default::default(),
        #[cfg(test)]
        worker_reconcile_read_fault: Default::default(),
        #[cfg(test)]
        worker_reconcile_counts: Default::default(),
    };
    let state = store.load_runtime_state()?;
    if state
        .diagnostics
        .iter()
        .any(|diagnostic| diagnostic.code == "worker_record_unavailable")
    {
        return Err(runtime_store_corrupt(
            root,
            "migrated Runtime store contains unavailable Worker records".to_string(),
        ));
    }
    Ok(())
}

fn remove_runtime_migration_directory(path: &Path) -> Result<(), RuntimeError> {
    if !migration_directory_exists(path)? {
        return Ok(());
    }
    fs::remove_dir_all(path)
        .map_err(|source| runtime_io_error("remove Runtime migration artifact", path, source))
}

fn recover_runtime_store_migration(root: &Path) -> Result<(), RuntimeError> {
    for suffix in [
        "schema-v9-staging",
        "pre-schema-v9-backup",
        "schema-v10-staging",
        "pre-schema-v10-backup",
        "schema-v11-staging",
        "pre-schema-v11-backup",
        "schema-v12-staging",
        "pre-schema-v12-backup",
    ] {
        let earlier = migration_sibling(root, suffix)?;
        if earlier.exists() {
            return Err(runtime_store_corrupt(root, "unfinished earlier Runtime migration requires explicit recovery before schema-v13 startup".into()));
        }
    }
    let staging = migration_sibling(root, "schema-v13-staging")?;
    let backup = migration_sibling(root, "pre-schema-v13-backup")?;
    let root_exists = migration_directory_exists(root)?;
    let staging_exists = migration_directory_exists(&staging)?;
    let backup_exists = migration_directory_exists(&backup)?;
    let parent = runtime_store_parent(root)?;

    if root_exists {
        if staging_exists {
            remove_runtime_migration_directory(&staging)?;
            sync_directory(parent, "recover Runtime migration")?;
        }
        if backup_exists {
            validate_current_runtime_store(root)?;
            remove_runtime_migration_directory(&backup)?;
            sync_directory(parent, "recover Runtime migration")?;
        }
        return Ok(());
    }

    if staging_exists {
        match validate_completed_migration_staging(&staging) {
            Ok(()) => {
                fs::rename(&staging, root).map_err(|source| {
                    runtime_io_error("activate recovered Runtime migration", &staging, source)
                })?;
                sync_directory(parent, "recover Runtime migration")?;
                if backup_exists {
                    remove_runtime_migration_directory(&backup)?;
                    sync_directory(parent, "recover Runtime migration")?;
                }
                return Ok(());
            }
            Err(_staging_error) if backup_exists => {
                remove_runtime_migration_directory(&staging)?;
                fs::rename(&backup, root).map_err(|source| {
                    runtime_io_error("restore Runtime migration backup", &backup, source)
                })?;
                sync_directory(parent, "recover Runtime migration")?;
                return Ok(());
            }
            Err(staging_error) => return Err(staging_error),
        }
    }

    if backup_exists {
        fs::rename(&backup, root).map_err(|source| {
            runtime_io_error("restore Runtime migration backup", &backup, source)
        })?;
        sync_directory(parent, "recover Runtime migration")?;
    }
    Ok(())
}

fn runtime_ephemeral_socket(root: &Path, path: &Path) -> Result<bool, RuntimeError> {
    let relative = path.strip_prefix(root).map_err(|_| {
        runtime_store_corrupt(
            path,
            format!("Runtime migration path escaped root {}", root.display()),
        )
    })?;
    let components = relative
        .components()
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    let known_path = components.len() == 5
        && components[0] == WORKERS_DIR
        && (components[1].parse::<u64>().is_ok() || WorkerId::parse(&components[1]).is_some())
        && components[2] == "runs"
        && components[3].parse::<u64>().is_ok()
        && components[4] == "worker.sock";
    if !known_path {
        return Ok(false);
    }
    #[cfg(unix)]
    {
        match std::os::unix::net::UnixStream::connect(path) {
            Ok(_) => Err(runtime_store_corrupt(
                path,
                "Runtime migration found an active Worker socket; stop the legacy Runtime and Worker before migrating"
                    .to_string(),
            )),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
                ) => Ok(true),
            Err(error) => Err(runtime_store_corrupt(
                path,
                format!("Runtime migration could not verify Worker socket liveness: {error}"),
            )),
        }
    }
    #[cfg(not(unix))]
    Ok(false)
}

fn collect_runtime_tree_exclusions(
    root: &Path,
    source: &Path,
    excluded: &mut Vec<String>,
) -> Result<(), RuntimeError> {
    let entries = fs::read_dir(source)
        .map_err(|error| runtime_io_error("read migration source", source, error))?;
    for entry in entries {
        let entry =
            entry.map_err(|error| runtime_io_error("read migration source", source, error))?;
        let source_path = entry.path();
        let file_type = entry
            .file_type()
            .map_err(|error| runtime_io_error("inspect migration source", &source_path, error))?;
        if file_type.is_dir() {
            collect_runtime_tree_exclusions(root, &source_path, excluded)?;
        } else if file_type.is_file() {
        } else if runtime_ephemeral_socket(root, &source_path)? {
            excluded.push(
                source_path
                    .strip_prefix(root)
                    .expect("validated Runtime migration path")
                    .to_string_lossy()
                    .into_owned(),
            );
        } else {
            return Err(runtime_store_corrupt(
                &source_path,
                "Runtime migration refuses unknown symlinks and special files".to_string(),
            ));
        }
    }
    Ok(())
}

fn runtime_tree_exclusions(root: &Path) -> Result<Vec<String>, RuntimeError> {
    let mut excluded = Vec::new();
    collect_runtime_tree_exclusions(root, root, &mut excluded)?;
    excluded.sort();
    Ok(excluded)
}

fn copy_runtime_tree(root: &Path, source: &Path, target: &Path) -> Result<(), RuntimeError> {
    fs::create_dir(target)
        .map_err(|error| runtime_io_error("create migration staging", target, error))?;
    let mut entries = fs::read_dir(source)
        .map_err(|error| runtime_io_error("read migration source", source, error))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| runtime_io_error("read migration source", source, error))?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let source_path = entry.path();
        let target_path = target.join(entry.file_name());
        let file_type = entry
            .file_type()
            .map_err(|error| runtime_io_error("inspect migration source", &source_path, error))?;
        if file_type.is_dir() {
            copy_runtime_tree(root, &source_path, &target_path)?;
        } else if file_type.is_file() {
            fs::copy(&source_path, &target_path)
                .map_err(|error| runtime_io_error("copy migration source", &source_path, error))?;
        } else if runtime_ephemeral_socket(root, &source_path)? {
            continue;
        } else {
            return Err(runtime_store_corrupt(
                &source_path,
                "Runtime migration refuses unknown symlinks and special files".to_string(),
            ));
        }
    }
    Ok(())
}

fn sync_runtime_tree(path: &Path) -> Result<(), RuntimeError> {
    let metadata = fs::symlink_metadata(path)
        .map_err(|source| runtime_io_error("sync Runtime migration tree", path, source))?;
    if metadata.file_type().is_file() {
        return File::open(path)
            .and_then(|file| file.sync_all())
            .map_err(|source| runtime_io_error("sync Runtime migration file", path, source));
    }
    if !metadata.file_type().is_dir() || metadata.file_type().is_symlink() {
        return Err(runtime_store_corrupt(
            path,
            "Runtime migration sync refuses symlinks and special files".to_string(),
        ));
    }
    let mut entries = fs::read_dir(path)
        .map_err(|source| runtime_io_error("read Runtime migration tree", path, source))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|source| runtime_io_error("read Runtime migration tree", path, source))?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        sync_runtime_tree(&entry.path())?;
    }
    sync_directory(path, "sync Runtime migration directory")
}

fn migrate_runtime_store(
    root: &Path,
    runtime_id: &str,
) -> Result<FsRuntimeStoreMigrationPlan, RuntimeError> {
    let (plan, _) = plan_runtime_store_migration(root, runtime_id)?;
    publish_runtime_store_migration(
        root,
        plan,
        |staging| migrate_runtime_store_in_place(staging, runtime_id),
        validate_completed_migration_staging,
    )
}

// Keep schema conversion/admission separate from the existing tree publication
// transaction, so an appended step uses the same rollback and durability path.
fn publish_runtime_store_migration(
    root: &Path,
    plan: FsRuntimeStoreMigrationPlan,
    migrate_staging: impl FnOnce(&Path) -> Result<FsRuntimeStoreMigrationPlan, RuntimeError>,
    validate_staging: impl FnOnce(&Path) -> Result<(), RuntimeError>,
) -> Result<FsRuntimeStoreMigrationPlan, RuntimeError> {
    if !plan.migration_required {
        return Ok(plan);
    }
    let staging = migration_sibling(root, "schema-v13-staging")?;
    let backup = migration_sibling(root, "pre-schema-v13-backup")?;
    if staging.exists() || backup.exists() {
        return Err(runtime_store_corrupt(
            root,
            format!(
                "unfinished Runtime migration artifact exists (staging={}, backup={}); recover or remove it before retrying",
                staging.display(),
                backup.display()
            ),
        ));
    }
    if let Err(error) = copy_runtime_tree(root, root, &staging) {
        let _ = fs::remove_dir_all(&staging);
        return Err(error);
    }
    let staged_plan = match migrate_staging(&staging) {
        Ok(plan) => plan,
        Err(error) => {
            let _ = fs::remove_dir_all(&staging);
            return Err(error);
        }
    };
    if let Err(error) = validate_staging(&staging) {
        let _ = fs::remove_dir_all(&staging);
        return Err(error);
    }
    sync_runtime_tree(&staging)?;
    let parent = runtime_store_parent(root)?;
    fs::rename(root, &backup)
        .map_err(|error| runtime_io_error("backup runtime store", root, error))?;
    sync_directory(parent, "backup runtime store")?;
    if let Err(error) = fs::rename(&staging, root) {
        let rollback = fs::rename(&backup, root)
            .and_then(|()| File::open(parent).and_then(|directory| directory.sync_all()));
        return match rollback {
            Ok(()) => Err(runtime_io_error(
                "activate migrated runtime store",
                &staging,
                error,
            )),
            Err(rollback_error) => Err(runtime_store_corrupt(
                root,
                format!(
                    "activate migrated Runtime store failed: {error}; rollback failed: {rollback_error}; backup remains at {}",
                    backup.display()
                ),
            )),
        };
    }
    sync_directory(parent, "activate migrated runtime store")?;
    fs::remove_dir_all(&backup)
        .map_err(|error| runtime_io_error("remove runtime migration backup", &backup, error))?;
    sync_directory(parent, "remove runtime migration backup")?;
    debug_assert_eq!(plan.mapping_digest, staged_plan.mapping_digest);
    Ok(plan)
}

fn orphaned_worker_directories(
    root: &Path,
) -> Result<Vec<(std::ffi::OsString, PathBuf)>, RuntimeError> {
    let workers_dir = root.join(WORKERS_DIR);
    let mut orphaned = fs::read_dir(&workers_dir)
        .map_err(|source| runtime_io_error("read Worker records", &workers_dir, source))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|source| runtime_io_error("read Worker records", &workers_dir, source))?
        .into_iter()
        .filter_map(|entry| {
            let path = entry.path();
            (!path.join(WORKER_FILE).is_file()).then_some((entry.file_name(), path))
        })
        .collect::<Vec<_>>();
    orphaned.sort_by(|(left, _), (right, _)| left.cmp(right));
    Ok(orphaned)
}

fn archive_orphaned_worker_directories(root: &Path) -> Result<usize, RuntimeError> {
    let orphaned = orphaned_worker_directories(root)?;
    if orphaned.is_empty() {
        return Ok(0);
    }

    let archive_dir = root.join(ORPHANED_WORKERS_DIR);
    fs::create_dir_all(&archive_dir).map_err(|source| {
        runtime_io_error("create orphaned Worker archive", &archive_dir, source)
    })?;
    for (name, source_dir) in &orphaned {
        let target_dir = archive_dir.join(name);
        if target_dir.exists() {
            return Err(runtime_store_corrupt(
                &target_dir,
                format!(
                    "orphaned Worker archive target already exists for {}",
                    source_dir.display()
                ),
            ));
        }
        fs::rename(source_dir, &target_dir).map_err(|source| {
            runtime_io_error("archive orphaned Worker directory", source_dir, source)
        })?;
    }
    Ok(orphaned.len())
}

fn migrate_runtime_store_in_place(
    root: &Path,
    runtime_id: &str,
) -> Result<FsRuntimeStoreMigrationPlan, RuntimeError> {
    let (plan, planned_workers) = plan_runtime_store_migration(root, runtime_id)?;
    if !plan.migration_required {
        return Ok(plan);
    }
    if plan.current_schema_version == SCHEMA_VERSION {
        // Session-only migration: do not reserialize Runtime/Worker identity,
        // Restore guards, recovery fences, or retained execution receipts.
        // As in a Runtime schema migration, retain orphan trees outside the
        // Worker catalog before validating the completed staging tree.
        let archived = archive_orphaned_worker_directories(root)?;
        if archived != plan.archived_orphan_worker_count {
            return Err(runtime_store_corrupt(
                root,
                "orphan count changed during Session migration".into(),
            ));
        }
        crate::retention::migrate_staged_sessions(root)?;
        return Ok(plan);
    }
    let runtime_path = root.join(RUNTIME_FILE);
    let bytes =
        fs::read(&runtime_path).map_err(|error| runtime_io_error("read", &runtime_path, error))?;
    let document: serde_json::Value = serde_json::from_slice(&bytes).map_err(|error| {
        runtime_store_corrupt(
            &runtime_path,
            format!("decode Runtime state {}: {error}", runtime_path.display()),
        )
    })?;

    let mut retired_workers = Vec::new();
    let mut unresolved_subject_workers = Vec::new();
    for planned_worker in &planned_workers {
        let source_dir = &planned_worker.source_dir;
        let source_snapshot_path = source_dir.join(WORKER_FILE);
        let bytes = fs::read(&source_snapshot_path)
            .map_err(|error| runtime_io_error("read", &source_snapshot_path, error))?;
        let snapshot: serde_json::Value = serde_json::from_slice(&bytes).map_err(|error| {
            runtime_store_corrupt(
                &source_snapshot_path,
                format!(
                    "decode Worker record {}: {error}",
                    source_snapshot_path.display()
                ),
            )
        })?;
        let aggregate =
            migrate_worker_record(snapshot, plan.current_schema_version, &source_snapshot_path)?;
        if feature_initialization_migration::has_unresolved_connection(&aggregate) {
            unresolved_subject_workers.push(aggregate.worker_ref.clone());
        }
        let migrated = aggregate.clone().validate(&source_snapshot_path)?;
        let bytes = worker_record_serialized_size(&migrated)?;
        if bytes > MAX_WORKER_RECORD_BYTES {
            return Err(runtime_store_corrupt(
                &source_snapshot_path,
                format!(
                    "migrated Worker aggregate exceeds canonical reader limit {MAX_WORKER_RECORD_BYTES}; retained owners cannot be evicted"
                ),
            ));
        }
        let metadata_path = source_dir.join(WORKER_METADATA_FILE);
        let metadata = if metadata_path.is_file() {
            let metadata: serde_json::Value =
                read_json(&metadata_path, "read Worker aggregate metadata")?;
            if let Some(reason) =
                memory_retirement::unavailable_reason(&metadata, &aggregate.profile)
            {
                retired_workers.push((aggregate.worker_ref.clone(), reason));
            }
            Some(migrate_worker_aggregate_document(
                metadata,
                planned_worker,
                &metadata_path,
            )?)
        } else {
            if memory_retirement::legacy_profile(&aggregate.profile) {
                retired_workers.push((
                    aggregate.worker_ref.clone(),
                    "removed Workspace Memory profile",
                ));
            }
            None
        };

        let worker_id_text = planned_worker.worker_id.to_string();
        let migrated_dir = root.join("workers").join(&worker_id_text);
        if source_dir != &migrated_dir {
            fs::rename(source_dir, &migrated_dir)
                .map_err(|error| runtime_io_error("rename", source_dir, error))?;
        }
        let migrated_aggregate_path = migrated_dir.join(WORKER_FILE);
        atomic_write_json(
            &migrated_aggregate_path,
            &aggregate,
            "migrate Worker aggregate",
        )?;
        if let Some((metadata, changed)) = metadata
            && changed
        {
            atomic_write_json(
                &migrated_dir.join(WORKER_METADATA_FILE),
                &metadata,
                "migrate Worker aggregate identity",
            )?;
        }
    }

    let archived_orphan_worker_count = archive_orphaned_worker_directories(root)?;
    if archived_orphan_worker_count != plan.archived_orphan_worker_count {
        return Err(runtime_store_corrupt(
            root,
            format!(
                "archived {archived_orphan_worker_count} orphaned Worker directories; migration plan expected {}",
                plan.archived_orphan_worker_count
            ),
        ));
    }
    // A Runtime schema bump says nothing about the retained Session schema.
    // Session Store owns its supported versioned conversions.
    crate::retention::migrate_staged_sessions(root)?;
    let (mut document, _) = migrate_runtime_document(document, &runtime_path)?;
    memory_retirement::record_unavailable_workers(&mut document, retired_workers, &runtime_path)?;
    feature_initialization_migration::record_unavailable_workers(
        &mut document,
        unresolved_subject_workers,
        &runtime_path,
    )?;
    atomic_write_json(
        &runtime_path,
        &document,
        "migrate Runtime Worker identities",
    )?;
    Ok(plan)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct RuntimeSnapshot {
    subject_delete_worker_fences: BTreeMap<WorkerId, crate::runtime::SubjectDeleteWorkerFence>,
    #[serde(default)]
    subject_create_recovery_fences: BTreeMap<WorkerId, crate::runtime::SubjectCreateRecoveryFence>,
    #[serde(default)]
    subject_releases: Vec<(
        runtime_api::SubjectReleaseRequest,
        runtime_api::SubjectReleaseState,
    )>,
    schema_version: u32,
    display_name: Option<String>,
    backend: RuntimeBackendKind,
    status: RuntimeStatus,
    next_diagnostic_id: u64,
    #[serde(default)]
    config_bundles: BTreeMap<String, ConfigBundle>,
    #[serde(default)]
    workspace_owners: BTreeMap<String, String>,
    diagnostics: Vec<RuntimeDiagnostic>,
}

fn record_worker_load_diagnostic(
    snapshot: &mut RuntimeSnapshot,
    worker_ref: Option<WorkerRef>,
    message: impl Into<String>,
) {
    let id = snapshot.next_diagnostic_id;
    snapshot.next_diagnostic_id = snapshot.next_diagnostic_id.saturating_add(1);
    snapshot.diagnostics.push(RuntimeDiagnostic {
        id,
        worker_ref,
        severity: DiagnosticSeverity::Warning,
        code: "worker_record_unavailable".to_string(),
        message: message.into(),
    });
}

impl RuntimeSnapshot {
    fn from_persisted(state: &PersistedRuntimeState) -> Self {
        Self {
            subject_delete_worker_fences: state.subject_delete_worker_fences.clone(),
            subject_create_recovery_fences: state.subject_create_recovery_fences.clone(),
            subject_releases: state.subject_releases.clone(),
            schema_version: SCHEMA_VERSION,
            display_name: state.display_name.clone(),
            backend: RuntimeBackendKind::FsStore,
            status: state.status,
            next_diagnostic_id: state.next_diagnostic_id,
            config_bundles: BTreeMap::new(),
            workspace_owners: state.workspace_owners.clone(),
            diagnostics: state.diagnostics.clone(),
        }
    }

    fn validate(&self, path: &Path) -> Result<(), RuntimeError> {
        if self.schema_version != SCHEMA_VERSION {
            return Err(RuntimeError::StoreCorrupt {
                operation: "read runtime snapshot",
                path: path.to_path_buf(),
                message: format!(
                    "unsupported schema version {}, expected {}",
                    self.schema_version, SCHEMA_VERSION
                ),
            });
        }
        for (worker_id, fence) in &self.subject_delete_worker_fences {
            let request = &fence.request;
            let response_matches = fence.response.as_ref().is_none_or(|response| {
                response.worker_id == request.worker_id
                    && response.workspace_id == request.workspace_id
                    && response.create_fingerprint == request.create_fingerprint
                    && response.operation_id == request.operation_id
            });
            if *worker_id != request.worker_id
                || request.workspace_id.trim().is_empty()
                || request.create_fingerprint.trim().is_empty()
                || request.create_fingerprint.len() > 512
                || request.operation_id.trim().is_empty()
                || request.operation_id.len() > 512
                || self
                    .workspace_owners
                    .get(&request.workspace_id)
                    .is_none_or(|owner| owner.trim().is_empty())
                || !response_matches
            {
                return Err(RuntimeError::StoreCorrupt {
                    operation: "read Subject delete Worker fence",
                    path: path.to_path_buf(),
                    message: "invalid deletion identity, receipt or Workspace owner".into(),
                });
            }
        }
        for (worker_id, fence) in &self.subject_create_recovery_fences {
            let request = &fence.request;
            let response_matches = fence.response.as_ref().is_none_or(|response| {
                response.worker_id == request.worker_id
                    && response.workspace_id == request.workspace_id
                    && response.create_fingerprint == request.create_fingerprint
                    && response.operation_id == request.operation_id
            });
            if *worker_id != request.worker_id
                || request.workspace_id.trim().is_empty()
                || request.create_fingerprint.trim().is_empty()
                || request.create_fingerprint.len() > 512
                || request.operation_id.trim().is_empty()
                || request.operation_id.len() > 512
                || self
                    .workspace_owners
                    .get(&request.workspace_id)
                    .is_none_or(|owner| owner.trim().is_empty())
                || !response_matches
            {
                return Err(RuntimeError::StoreCorrupt {
                    operation: "read Subject create recovery fence",
                    path: path.to_path_buf(),
                    message: "invalid recovery identity, receipt or Workspace owner".into(),
                });
            }
        }
        if self.backend != RuntimeBackendKind::FsStore {
            return Err(RuntimeError::StoreCorrupt {
                operation: "read runtime snapshot",
                path: path.to_path_buf(),
                message: format!("runtime snapshot backend is {:?}", self.backend),
            });
        }
        Ok(())
    }

    fn into_persisted(
        self,
        workers: BTreeMap<WorkerId, PersistedWorkerRecord>,
    ) -> PersistedRuntimeState {
        PersistedRuntimeState {
            subject_delete_worker_fences: self.subject_delete_worker_fences,
            subject_create_recovery_fences: self.subject_create_recovery_fences,
            subject_releases: self.subject_releases,
            display_name: self.display_name,
            status: self.status,
            next_diagnostic_id: self.next_diagnostic_id,
            workers,
            workspace_owners: self.workspace_owners,
            diagnostics: self.diagnostics,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkerAggregateRecord {
    cancel_results: BTreeMap<String, crate::runtime::CancelRequestResult>,
    workdir_attachments_guard: crate::runtime::WorkdirAttachmentsGuard,
    #[serde(default)]
    restore_guard: crate::runtime::RestoreGuard,
    schema_version: u32,
    worker_ref: WorkerRef,
    worker_id: WorkerId,
    profile: ProfileSelector,
    display_name: Option<String>,
    profile_source: ProfileSourceArchiveRef,
    config_bundle: Option<ConfigBundleRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    created_at_ms: Option<u64>,
    status: WorkerStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_finished_submission_request_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    workdir_attachments: Vec<WorkingDirectoryAttachmentStatus>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    logical_workdir_attachments: Vec<LogicalWorkdirAttachment>,
    execution_state: PersistedWorkerExecutionState,
}

impl WorkerAggregateRecord {
    fn from_persisted(worker: &PersistedWorkerRecord) -> Self {
        let execution_state = worker.execution_state.clone();
        Self {
            cancel_results: worker.cancel_results.clone(),
            schema_version: SCHEMA_VERSION,
            workdir_attachments_guard: worker.workdir_attachments_guard.clone(),
            restore_guard: worker.restore_guard.clone(),
            worker_ref: worker.worker_ref.clone(),
            worker_id: worker.worker_id,
            profile: worker.profile.clone(),
            display_name: worker.display_name.clone(),
            profile_source: worker.profile_source.clone(),
            config_bundle: worker.config_bundle.clone(),
            created_at_ms: worker.created_at_ms,
            status: worker.status,
            last_finished_submission_request_id: worker.last_finished_submission_request_id.clone(),
            workspace_id: worker.workspace_id.clone(),
            workdir_attachments: worker.workdir_attachments.clone(),
            logical_workdir_attachments: worker.logical_workdir_attachments.clone(),
            execution_state,
        }
    }

    fn validate(self, path: &Path) -> Result<PersistedWorkerRecord, RuntimeError> {
        self.workdir_attachments_guard
            .validate(&self.worker_ref, &self.workspace_id)
            .map_err(|error| runtime_store_corrupt(path, error.to_string()))?;
        crate::runtime::cancel::validate_cancel_results(&self.cancel_results)
            .map_err(|error| runtime_store_corrupt(path, error.to_string()))?;
        let cancel_results = self.cancel_results;
        let workdir_attachments_guard = self.workdir_attachments_guard;
        let restore_guard = self.restore_guard;
        let last_finished_submission_request_id = self.last_finished_submission_request_id;
        let identity = WorkerIdentityRecord {
            schema_version: self.schema_version,
            worker_ref: self.worker_ref,
            worker_id: self.worker_id,
            profile: self.profile,
            display_name: self.display_name,
            profile_source: self.profile_source,
            config_bundle: self.config_bundle,
            created_at_ms: self.created_at_ms,
            status: self.status,
            workspace_id: self.workspace_id,
            workdir_attachments: self.workdir_attachments,
            logical_workdir_attachments: self.logical_workdir_attachments,
        };
        identity.validate_for_schema(path, SCHEMA_VERSION)?;
        let execution_state = self.execution_state;
        let active_evidence = restore_guard
            .active_lifecycle_evidence()
            .map_err(|error| runtime_store_corrupt(path, error.to_string()))?;
        let active_owner = active_evidence.as_ref().map(|owner| owner.operation_id);
        let operation_id = match &execution_state {
            PersistedWorkerExecutionState::RestoreFinalization(finalization) => {
                Some(finalization.operation_id)
            }
            PersistedWorkerExecutionState::RestoreAdmitted(admission) => {
                Some(admission.operation_id)
            }
            PersistedWorkerExecutionState::ReconciliationRequired(
                PersistedWorkerLifecycleOperation::Restore(restore),
            ) => Some(restore.operation_id),
            _ => None,
        };
        if active_owner.is_some() && active_owner != operation_id {
            return Err(runtime_store_corrupt(
                path,
                "active Restore admission differs from lifecycle operation".into(),
            ));
        }
        let active_receipt = active_evidence
            .as_ref()
            .is_some_and(|owner| owner.receipt_stored);
        let finalization = match &execution_state {
            PersistedWorkerExecutionState::RestoreFinalization(finalization) => Some(finalization),
            _ => None,
        };
        if active_receipt
            && finalization.is_none_or(|finalization| {
                finalization.evidence != RestoreFinalizationEvidence::ReceiptStored
            })
        {
            return Err(runtime_store_corrupt(
                path,
                "settled Restore marker requires receipt-only finalization recovery".into(),
            ));
        }
        let mismatch = || {
            runtime_store_corrupt(
                path,
                "Worker lifecycle conflicts with identity status".into(),
            )
        };
        let validate_request =
            |request: &CreateWorkerRequest| validate_execution_identity(request, &identity, path);
        let validate_restore =
            |restore: &PersistedWorkerRestoreOperation| -> Result<(), RuntimeError> {
                if restore.mode == PersistedWorkerRestoreMode::Automatic
                    && !restore.last_settled_status.is_active()
                {
                    return Err(runtime_store_corrupt(
                        path,
                        "automatic Restore requires a runnable settled Worker".into(),
                    ));
                }
                let mut request = restore.request.clone();
                if request.workspace_api.is_none()
                    && let Some(api) = restore_guard
                        .pending_preparation(restore.operation_id)
                        .and_then(|preparation| preparation.workspace_api.as_ref())
                {
                    request.workspace_api = Some(
                        serde_json::from_value(
                            serde_json::to_value(api)
                                .map_err(|error| runtime_store_corrupt(path, error.to_string()))?,
                        )
                        .map_err(|error| runtime_store_corrupt(path, error.to_string()))?,
                    );
                }
                validate_request(&request)?;
                if restore.last_settled_status.is_active() && restore.binding.is_none() {
                    return Err(runtime_store_corrupt(
                        path,
                        "runnable Restore requires a binding".into(),
                    ));
                }
                Ok(())
            };
        if let Some(finalization) = finalization {
            if active_owner != Some(finalization.operation_id) {
                return Err(runtime_store_corrupt(
                    path,
                    "Restore finalization has no matching owner".into(),
                ));
            }
            match finalization.evidence {
                RestoreFinalizationEvidence::ReceiptStored if !active_receipt => {
                    return Err(runtime_store_corrupt(
                        path,
                        "receipt finalization lost its historical receipt".into(),
                    ));
                }
                RestoreFinalizationEvidence::LegacyAggregatePublished
                    if active_receipt
                        || !identity.status.is_active()
                        || finalization
                            .execution
                            .as_ref()
                            .is_none_or(|e| e.binding.is_none())
                        || active_evidence
                            .as_ref()
                            .is_none_or(|owner| !owner.execution_started) =>
                {
                    return Err(runtime_store_corrupt(
                        path,
                        "legacy finalization lacks published aggregate evidence".into(),
                    ));
                }
                _ => {}
            }
            if let Some(execution) = &finalization.execution {
                validate_request(&execution.request)?;
            }
        }
        match &execution_state {
            PersistedWorkerExecutionState::RestoreFinalization(_) => {}
            PersistedWorkerExecutionState::Runnable(execution) => {
                if !identity.status.is_active() || execution.binding.is_none() {
                    return Err(mismatch());
                }
                validate_request(&execution.request)?;
            }
            PersistedWorkerExecutionState::NotStarted(execution) => {
                if identity.status != WorkerStatus::Stopped
                    || execution.as_ref().is_some_and(|e| e.binding.is_some())
                {
                    return Err(mismatch());
                }
                if let Some(execution) = execution {
                    validate_request(&execution.request)?;
                }
            }
            PersistedWorkerExecutionState::Stopped(execution) => {
                if identity.status != WorkerStatus::Stopped {
                    return Err(mismatch());
                }
                if let Some(execution) = execution {
                    validate_request(&execution.request)?;
                }
            }
            PersistedWorkerExecutionState::Suspended(execution) => {
                // Status is the last settled observation, not evidence of shutdown.
                if !restore_guard.automatic_restore_suppressed() {
                    return Err(runtime_store_corrupt(
                        path,
                        "Suspended execution requires explicit automatic-restore suppression"
                            .into(),
                    ));
                }
                if let Some(execution) = execution {
                    validate_request(&execution.request)?;
                }
            }
            PersistedWorkerExecutionState::RestoreAdmitted(admission) => {
                if active_owner != Some(admission.operation_id) {
                    return Err(runtime_store_corrupt(
                        path,
                        "Restore admission has no matching owner".into(),
                    ));
                }
                if let Some(execution) = &admission.execution {
                    validate_request(&execution.request)?;
                }
            }
            PersistedWorkerExecutionState::ReconciliationRequired(operation) => match operation {
                PersistedWorkerLifecycleOperation::Create(create) => {
                    if create.request.is_none() && create.binding.is_some() {
                        return Err(runtime_store_corrupt(
                            path,
                            "metadata-free Create cannot carry a binding".into(),
                        ));
                    }
                    if let Some(request) = &create.request {
                        validate_request(request)?;
                    }
                }
                PersistedWorkerLifecycleOperation::Restore(restore) => {
                    if identity.status != restore.last_settled_status {
                        return Err(mismatch());
                    }
                    validate_restore(restore)?;
                }
            },
        }
        let mut persisted = identity.into_persisted(execution_state);
        persisted.cancel_results = cancel_results;
        persisted.workdir_attachments_guard = workdir_attachments_guard;
        persisted.restore_guard = restore_guard;
        persisted.last_finished_submission_request_id = last_finished_submission_request_id;
        Ok(persisted)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkerIdentityRecord {
    schema_version: u32,
    worker_ref: WorkerRef,
    worker_id: WorkerId,
    profile: ProfileSelector,
    display_name: Option<String>,
    profile_source: ProfileSourceArchiveRef,
    config_bundle: Option<ConfigBundleRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    created_at_ms: Option<u64>,
    status: WorkerStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    workdir_attachments: Vec<WorkingDirectoryAttachmentStatus>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    logical_workdir_attachments: Vec<LogicalWorkdirAttachment>,
}

impl WorkerIdentityRecord {
    fn validate_for_schema(&self, path: &Path, expected_schema: u32) -> Result<(), RuntimeError> {
        if self.schema_version != expected_schema {
            return Err(RuntimeError::StoreCorrupt {
                operation: "read Worker identity",
                path: path.to_path_buf(),
                message: format!(
                    "unsupported schema version {}, expected {}",
                    self.schema_version, expected_schema
                ),
            });
        }
        if self.worker_ref.worker_id != self.worker_id {
            return Err(RuntimeError::StoreCorrupt {
                operation: "read Worker identity",
                path: path.to_path_buf(),
                message: format!(
                    "worker_ref id {} does not match worker_id {}",
                    self.worker_ref.worker_id, self.worker_id
                ),
            });
        }
        let expected_name = self.worker_id.to_string();
        if path
            .parent()
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
            != Some(expected_name.as_str())
        {
            return Err(RuntimeError::StoreCorrupt {
                operation: "read Worker identity",
                path: path.to_path_buf(),
                message: format!(
                    "Worker identity location does not match worker_id {}",
                    self.worker_id
                ),
            });
        }
        Ok(())
    }

    fn into_persisted(
        self,
        execution_state: PersistedWorkerExecutionState,
    ) -> PersistedWorkerRecord {
        PersistedWorkerRecord {
            cancel_results: BTreeMap::new(),
            workdir_attachments_guard: crate::runtime::WorkdirAttachmentsGuard::default(),
            restore_guard: crate::runtime::RestoreGuard::default(),
            worker_ref: self.worker_ref,
            worker_id: self.worker_id,
            profile: self.profile,
            display_name: self.display_name,
            profile_source: self.profile_source,
            config_bundle: self.config_bundle,
            created_at_ms: self.created_at_ms,
            status: self.status,
            last_finished_submission_request_id: None,
            execution_state,
            workspace_id: self.workspace_id,
            workdir_attachments: self.workdir_attachments,
            logical_workdir_attachments: self.logical_workdir_attachments,
        }
    }
}

fn validate_execution_identity(
    request: &CreateWorkerRequest,
    identity: &WorkerIdentityRecord,
    path: &Path,
) -> Result<(), RuntimeError> {
    let request_workspace_id = request
        .workspace_api
        .as_ref()
        .map(|api| api.workspace_id.as_str());
    if identity.workspace_id.as_deref() != request_workspace_id
        || request.worker_id != identity.worker_id
        || request.profile != identity.profile
        || request.display_name != identity.display_name
        || request.profile_source.reference() != identity.profile_source
        || request.config_bundle != identity.config_bundle
    {
        return Err(runtime_store_corrupt(
            path,
            "Worker execution request does not match persisted Worker identity".into(),
        ));
    }
    Ok(())
}

fn read_bounded_json<T>(path: &Path, operation: &'static str) -> Result<T, RuntimeError>
where
    T: for<'de> Deserialize<'de>,
{
    read_bounded_json_file(path, operation).map(|(value, _)| value)
}

// Keep the validated file open so reconciliation syncs the observed authority,
// not a separately reopened projection. The Runtime owner and Worker locks
// exclude cooperating writers throughout the read and sync.
fn read_bounded_json_file<T>(
    path: &Path,
    operation: &'static str,
) -> Result<(T, File), RuntimeError>
where
    T: for<'de> Deserialize<'de>,
{
    let metadata = fs::symlink_metadata(path).map_err(|source| match source.kind() {
        std::io::ErrorKind::NotFound => RuntimeError::StoreMissing {
            operation,
            path: path.to_path_buf(),
        },
        _ => RuntimeError::StoreIo {
            operation,
            path: path.to_path_buf(),
            source,
        },
    })?;
    if !metadata.file_type().is_file() || metadata.file_type().is_symlink() {
        return Err(RuntimeError::StoreCorrupt {
            operation,
            path: path.to_path_buf(),
            message: "record is not a regular file".to_string(),
        });
    }
    if metadata.len() > MAX_WORKER_RECORD_BYTES {
        return Err(RuntimeError::StoreCorrupt {
            operation,
            path: path.to_path_buf(),
            message: format!(
                "record size {} exceeds limit {MAX_WORKER_RECORD_BYTES}",
                metadata.len()
            ),
        });
    }
    let mut file = File::open(path).map_err(|source| RuntimeError::StoreIo {
        operation,
        path: path.to_path_buf(),
        source,
    })?;
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    (&mut file)
        .take(MAX_WORKER_RECORD_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|source| RuntimeError::StoreIo {
            operation,
            path: path.to_path_buf(),
            source,
        })?;
    if bytes.len() as u64 > MAX_WORKER_RECORD_BYTES {
        return Err(RuntimeError::StoreCorrupt {
            operation,
            path: path.to_path_buf(),
            message: format!("record exceeds limit {MAX_WORKER_RECORD_BYTES} while reading"),
        });
    }
    let value = serde_json::from_slice(&bytes).map_err(|source| RuntimeError::StoreCorrupt {
        operation,
        path: path.to_path_buf(),
        message: source.to_string(),
    })?;
    Ok((value, file))
}

fn read_json<T>(path: &Path, operation: &'static str) -> Result<T, RuntimeError>
where
    T: for<'de> Deserialize<'de>,
{
    let file = File::open(path).map_err(|source| match source.kind() {
        std::io::ErrorKind::NotFound => RuntimeError::StoreMissing {
            operation,
            path: path.to_path_buf(),
        },
        _ => RuntimeError::StoreIo {
            operation,
            path: path.to_path_buf(),
            source,
        },
    })?;
    serde_json::from_reader(BufReader::new(file)).map_err(|source| RuntimeError::StoreCorrupt {
        operation,
        path: path.to_path_buf(),
        message: source.to_string(),
    })
}

// Count rather than allocate a second aggregate-sized buffer during admission.
// This is the same serializer and trailing newline as atomic_write_json_with_fault.
fn worker_record_serialized_size(worker: &PersistedWorkerRecord) -> Result<u64, RuntimeError> {
    struct ByteCount(u64);
    impl Write for ByteCount {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self
                .0
                .checked_add(bytes.len() as u64)
                .ok_or_else(|| std::io::Error::other("Worker aggregate size overflow"))?;
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut count = ByteCount(0);
    serde_json::to_writer_pretty(&mut count, &WorkerAggregateRecord::from_persisted(worker))
        .map_err(|error| {
            RuntimeError::InvalidRequest(format!("serialize Worker aggregate: {error}"))
        })?;
    count
        .write_all(b"\n")
        .map_err(|error| RuntimeError::InvalidRequest(error.to_string()))?;
    Ok(count.0)
}

// Batch serializer writes without an aggregate-sized allocation. Drain explicitly
// before the caller's newline and durability barriers; Drop must never retry a
// failed write or emit buffered bytes while unwinding a serializer panic.
fn write_pretty_json_buffered<W: Write, T: Serialize>(
    writer: W,
    value: &T,
) -> Result<(), serde_json::Error> {
    struct DiscardOnDrop<W: Write>(Option<BufWriter<W>>);
    impl<W: Write> Drop for DiscardOnDrop<W> {
        fn drop(&mut self) {
            if let Some(writer) = self.0.take() {
                let _ = writer.into_parts();
            }
        }
    }
    let mut buffer = DiscardOnDrop(Some(BufWriter::with_capacity(8 * 1024, writer)));
    let serialized = serde_json::to_writer_pretty(
        buffer
            .0
            .as_mut()
            .expect("buffer is present until serialization returns"),
        value,
    );
    let writer = buffer.0.take().expect("buffer is taken only once");
    if let Err(error) = serialized {
        let _ = writer.into_parts();
        return Err(error);
    }
    match writer.into_inner() {
        Ok(_) => Ok(()),
        Err(error) => {
            let (error, writer) = error.into_parts();
            let _ = writer.into_parts();
            Err(serde_json::Error::io(error))
        }
    }
}

fn atomic_write_json<T>(path: &Path, value: &T, operation: &'static str) -> Result<(), RuntimeError>
where
    T: Serialize,
{
    atomic_write_json_with_fault(path, value, operation, AtomicWriteFault::None)
}

fn atomic_write_json_with_fault<T>(
    path: &Path,
    value: &T,
    operation: &'static str,
    fault: AtomicWriteFault,
) -> Result<(), RuntimeError>
where
    T: Serialize,
{
    let parent = path.parent().ok_or_else(|| RuntimeError::StoreCorrupt {
        operation,
        path: path.to_path_buf(),
        message: "path has no parent directory".to_string(),
    })?;
    fs::create_dir_all(parent).map_err(|source| RuntimeError::StoreIo {
        operation,
        path: parent.to_path_buf(),
        source,
    })?;

    let tmp_path = tmp_path_for(path);
    let write_result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
            .map_err(|source| RuntimeError::StoreIo {
                operation,
                path: tmp_path.clone(),
                source,
            })?;
        write_pretty_json_buffered(&mut file, value).map_err(|source| {
            RuntimeError::StoreCorrupt {
                operation,
                path: tmp_path.clone(),
                message: format!("serialize json: {source}"),
            }
        })?;
        file.write_all(b"\n")
            .map_err(|source| RuntimeError::StoreIo {
                operation,
                path: tmp_path.clone(),
                source,
            })?;
        file.sync_all().map_err(|source| RuntimeError::StoreIo {
            operation,
            path: tmp_path.clone(),
            source,
        })?;
        drop(file);
        if fault == AtomicWriteFault::BeforeRename {
            return Err(RuntimeError::StoreIo {
                operation,
                path: path.to_path_buf(),
                source: std::io::Error::other("injected failure before atomic rename"),
            });
        }
        fs::rename(&tmp_path, path).map_err(|source| RuntimeError::StoreIo {
            operation,
            path: path.to_path_buf(),
            source,
        })?;
        if fault == AtomicWriteFault::AfterRename {
            return Err(RuntimeError::StoreCommitOutcomeUnknown {
                operation,
                path: path.to_path_buf(),
                source: std::io::Error::other("injected failure after atomic rename"),
            });
        }
        File::open(parent)
            .and_then(|directory| directory.sync_all())
            .map_err(|source| RuntimeError::StoreCommitOutcomeUnknown {
                operation,
                path: path.to_path_buf(),
                source,
            })
    })();

    if write_result.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_result
}

fn tmp_path_for(path: &Path) -> PathBuf {
    let sequence = NEXT_TMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("store");
    path.with_file_name(format!(
        ".{file_name}.tmp-{}-{sequence}",
        std::process::id()
    ))
}

fn sync_directory(path: &Path, operation: &'static str) -> Result<(), RuntimeError> {
    File::open(path)
        .and_then(|file| file.sync_all())
        .map_err(|source| RuntimeError::StoreIo {
            operation,
            path: path.to_path_buf(),
            source,
        })
}

#[cfg(test)]
#[path = "fs_store_future_tests.rs"]
mod future_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct JsonWriteProbe {
        bytes: Vec<u8>,
        writes: usize,
        flushes: usize,
        fail_after: Option<usize>,
    }
    impl Write for JsonWriteProbe {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.writes += 1;
            let limit = self.fail_after.unwrap_or(usize::MAX);
            if self.bytes.len() >= limit {
                return Err(std::io::Error::other("injected partial JSON write"));
            }
            let len = bytes.len().min(limit - self.bytes.len());
            self.bytes.extend_from_slice(&bytes[..len]);
            Ok(len)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            self.flushes += 1;
            Ok(())
        }
    }

    struct IncompleteJson {
        panic: bool,
    }
    impl Serialize for IncompleteJson {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            use serde::ser::{Error, SerializeSeq};
            let mut sequence = serializer.serialize_seq(Some(2))?;
            sequence.serialize_element("unpublished partial JSON")?;
            if self.panic {
                panic!("injected serializer panic");
            }
            Err(S::Error::custom("injected serializer failure"))
        }
    }

    #[test]
    fn buffered_json_preserves_bytes_and_batches_small_serializer_writes() {
        let value = serde_json::json!({"escaped": "日本語\\\"\n".repeat(12000), "nested": [true, null, 17]});
        let mut direct = JsonWriteProbe::default();
        serde_json::to_writer_pretty(&mut direct, &value).unwrap();
        let mut buffered = JsonWriteProbe::default();
        write_pretty_json_buffered(&mut buffered, &value).unwrap();
        assert_eq!(buffered.bytes, direct.bytes);
        assert!(buffered.writes < direct.writes / 20);
        assert_eq!(buffered.flushes, 0, "draining must not add a file flush");
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("record.json");
        atomic_write_json(&path, &value, "write buffered fixture").unwrap();
        direct.bytes.push(b'\n');
        assert_eq!(fs::read(&path).unwrap(), direct.bytes);
    }

    #[test]
    fn buffered_json_write_failures_do_not_retry_in_drop() {
        // Small payload fails while draining; large payload fails in serialization.
        for value in [
            serde_json::json!("short payload for drain"),
            serde_json::json!("\\\"\n".repeat(12000)),
        ] {
            let mut writer = JsonWriteProbe {
                fail_after: Some(7),
                ..Default::default()
            };
            let error = write_pretty_json_buffered(&mut writer, &value).unwrap_err();
            assert!(error.is_io());
            assert_eq!(writer.bytes.len(), 7);
            assert_eq!(
                writer.writes, 2,
                "one short write and one error; no Drop retry"
            );
            assert_eq!(writer.flushes, 0);
        }
    }

    #[test]
    fn buffered_json_serialization_failure_preserves_canonical_and_discards_partial_bytes() {
        for panic in [false, true] {
            let mut writer = JsonWriteProbe::default();
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                write_pretty_json_buffered(&mut writer, &IncompleteJson { panic })
            }));
            if panic {
                assert!(result.is_err());
            } else {
                assert!(result.unwrap().is_err());
            }
            assert!(writer.bytes.is_empty());
            assert_eq!((writer.writes, writer.flushes), (0, 0));
        }
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("record.json");
        atomic_write_json(&path, &serde_json::json!({"old": true}), "seed JSON").unwrap();
        let before = fs::read(&path).unwrap();
        assert!(matches!(
            atomic_write_json(&path, &IncompleteJson { panic: false }, "replace JSON"),
            Err(RuntimeError::StoreCorrupt { .. })
        ));
        assert_eq!(fs::read(&path).unwrap(), before);
        assert_eq!(
            fs::read_dir(temp.path()).unwrap().count(),
            1,
            "failed temporary must be removed"
        );
    }

    pub(super) fn write_current_session(root: &Path, session: session_store::SessionId) {
        use session_store::Store;
        let store = session_store::WorkerSessionStore::new(root).unwrap();
        store
            .create_segment(
                session,
                session_store::new_segment_id(),
                &[session_store::LogEntry::AnnotatedSegmentStart {
                    ts: 1,
                    session_id: session,
                    system_prompt: None,
                    config: Default::default(),
                    history: vec![],
                    forked_from: None,
                    compacted_from: None,
                }],
            )
            .unwrap();
    }

    pub(super) fn write_empty_schema_v21_store(root: &Path) {
        fs::create_dir_all(root.join(WORKERS_DIR)).unwrap();
        fs::write(
            root.join(RUNTIME_FILE),
            serde_json::to_vec_pretty(&serde_json::json!({
                "schema_version": MEMORY_RETIREMENT_SCHEMA_VERSION,
                "display_name": "test-runtime",
                "backend": "fs_store",
                "status": "running",
                "next_diagnostic_id": 1,
                "subject_delete_worker_fences": {},
                "subject_create_recovery_fences": {},
                "config_bundles": {},
                "workspace_owners": {},
                "assignments": [],
                "execution": [],
                "diagnostics": []
            }))
            .unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn unsupported_runtime_generations_and_corruption_are_refused_without_rewrite() {
        for version in (0..MEMORY_RETIREMENT_SCHEMA_VERSION).chain([SCHEMA_VERSION + 1, u32::MAX]) {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().join("runtime");
            write_empty_schema_v21_store(&root);
            let path = root.join(RUNTIME_FILE);
            let mut document: serde_json::Value = read_json(&path, "fixture").unwrap();
            document["schema_version"] = serde_json::json!(version);
            fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
            let before = fs::read(&path).unwrap();
            let evidence = root.join("events.jsonl");
            fs::write(&evidence, b"unsupported input evidence").unwrap();
            let options = FsRuntimeStoreOptions::new(&root).with_runtime_id("test-runtime");
            assert!(
                FsRuntimeStore::migration_plan(&options).is_err(),
                "accepted {version}"
            );
            assert!(FsRuntimeStore::open_or_create(root.clone(), "test-runtime").is_err());
            assert_eq!(fs::read(&path).unwrap(), before);
            assert_eq!(fs::read(&evidence).unwrap(), b"unsupported input evidence");
            assert!(
                !migration_sibling(&root, "schema-v13-staging")
                    .unwrap()
                    .exists()
            );
        }
        for corrupt in [b"{broken".as_slice(), b"{}", b"{\"schema_version\":\"22\"}"] {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().join("runtime");
            fs::create_dir(&root).unwrap();
            fs::write(root.join(RUNTIME_FILE), corrupt).unwrap();
            assert!(FsRuntimeStore::open_or_create(root.clone(), "test-runtime").is_err());
            assert_eq!(fs::read(root.join(RUNTIME_FILE)).unwrap(), corrupt);
            assert!(!root.join(WORKERS_DIR).exists());
        }
    }

    fn stored_schema_version(root: &Path) -> u64 {
        let document: serde_json::Value =
            serde_json::from_slice(&fs::read(root.join(RUNTIME_FILE)).unwrap()).unwrap();
        document["schema_version"].as_u64().unwrap()
    }

    #[test]
    fn auth_initialized_directory_without_snapshot_is_a_fresh_store() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("runtime");
        fs::create_dir_all(&root).unwrap();
        let receipt = format!("enrollment-{}.json", "a".repeat(64));
        let sidecars = ["auth.toml", "auth-command.lock", receipt.as_str()];
        for name in sidecars {
            fs::write(root.join(name), b"fixture auth material").unwrap();
        }

        let opened = FsRuntimeStore::open_or_create(root.clone(), "runtime-test").unwrap();

        assert!(opened.state.is_none());
        assert!(root.join(WORKERS_DIR).is_dir());
        for name in sidecars {
            assert_eq!(fs::read(root.join(name)).unwrap(), b"fixture auth material");
        }
    }

    #[test]
    fn snapshotless_directory_rejects_non_auth_persistence() {
        for unexpected in [
            "events.jsonl".to_owned(),
            "unknown.json".to_owned(),
            "auth-command.lock.old".to_owned(),
            format!("enrollment-{}.json", "a".repeat(63)),
            format!("enrollment-{}.json", "A".repeat(64)),
        ] {
            let parent = tempfile::tempdir().unwrap();
            let root = parent.path().join("runtime");
            fs::create_dir_all(&root).unwrap();
            fs::write(root.join("auth.toml"), b"fixture auth material").unwrap();
            fs::write(root.join(&unexpected), b"must remain").unwrap();

            let error = FsRuntimeStore::open_or_create(root.clone(), "runtime-test").unwrap_err();

            assert!(matches!(
                error,
                RuntimeError::StoreCorrupt { path, .. } if path == root
            ));
            assert_eq!(fs::read(root.join(&unexpected)).unwrap(), b"must remain");
            assert!(!root.join(WORKERS_DIR).exists());
        }
    }

    #[test]
    fn orphan_archive_without_runtime_snapshot_is_rejected() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("runtime");
        fs::create_dir_all(root.join(ORPHANED_WORKERS_DIR).join("worker-a")).unwrap();

        let error = FsRuntimeStore::open_or_create(root.clone(), "runtime-test").unwrap_err();

        assert!(matches!(
            error,
            RuntimeError::StoreCorrupt { path, .. } if path == root
        ));
        assert!(root.join(ORPHANED_WORKERS_DIR).join("worker-a").is_dir());
    }

    #[test]
    fn worker_records_without_runtime_snapshot_are_rejected() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("runtime");
        fs::create_dir_all(root.join(WORKERS_DIR).join("orphan")).unwrap();

        let error = FsRuntimeStore::open_or_create(root.clone(), "runtime-test").unwrap_err();

        assert!(matches!(
            error,
            RuntimeError::StoreCorrupt { path, .. } if path == root
        ));
    }

    #[test]
    fn runtime_store_owner_lock_child_probe() {
        let Some(root) = std::env::var_os("YOI_TEST_RUNTIME_STORE_LOCK_ROOT") else {
            return;
        };
        let root = PathBuf::from(root);
        if std::env::var_os("YOI_TEST_RUNTIME_STORE_LOCK_EXIT_WITHOUT_DROP").is_some() {
            let _store = FsRuntimeStore::open_or_create(root, "runtime-test").unwrap();
            std::process::exit(0);
        }
        assert!(matches!(
            FsRuntimeStore::open_or_create(root, "runtime-test").unwrap_err(),
            RuntimeError::RuntimeStoreAlreadyOpen { .. }
        ));
    }

    #[test]
    fn runtime_store_owner_lock_is_released_when_process_exits_without_drop() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("crashed-runtime-store");
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("fs_store::tests::runtime_store_owner_lock_child_probe")
            .arg("--exact")
            .env("YOI_TEST_RUNTIME_STORE_LOCK_ROOT", &root)
            .env("YOI_TEST_RUNTIME_STORE_LOCK_EXIT_WITHOUT_DROP", "1")
            .output()
            .unwrap();
        assert!(
            child.status.success(),
            "process-exit lock probe failed: {}",
            String::from_utf8_lossy(&child.stderr)
        );
        acquire_runtime_store_owner_lock(&root).unwrap();
    }

    #[test]
    fn second_runtime_store_open_conflicts_before_store_mutation() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("runtime-store");
        let first = FsRuntimeStore::open_or_create(root.clone(), "runtime-test").unwrap();
        let legacy_events = root.join("events.jsonl");
        fs::write(&legacy_events, b"must remain").unwrap();

        let error = FsRuntimeStore::open_or_create(root.clone(), "runtime-test").unwrap_err();

        assert!(matches!(
            error,
            RuntimeError::RuntimeStoreAlreadyOpen { path } if path == root
        ));
        assert_eq!(fs::read(&legacy_events).unwrap(), b"must remain");
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("fs_store::tests::runtime_store_owner_lock_child_probe")
            .arg("--exact")
            .env("YOI_TEST_RUNTIME_STORE_LOCK_ROOT", &root)
            .output()
            .unwrap();
        assert!(
            child.status.success(),
            "cross-process lock probe failed: {}",
            String::from_utf8_lossy(&child.stderr)
        );
        assert!(fs::read_dir(&root).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .contains("owner.lock")
        }));

        let retained_clone = first.store.clone();
        drop(first);
        assert!(matches!(
            FsRuntimeStore::open_or_create(root.clone(), "runtime-test").unwrap_err(),
            RuntimeError::RuntimeStoreAlreadyOpen { .. }
        ));
        drop(retained_clone);
        fs::remove_dir_all(&root).unwrap();
        FsRuntimeStore::open_or_create(root, "runtime-test").unwrap();
    }

    fn current_worker_document(worker_id: WorkerId) -> serde_json::Value {
        let request: CreateWorkerRequest = serde_json::from_value(serde_json::json!({
            "worker_id": worker_id,
            "create_fingerprint": "test-create",
            "profile": { "kind": "builtin", "value": "builtin:coder" },
            "profile_source": { "kind": "workspace_config", "archive": {
                "id": "archive-1", "digest": "sha256:archive", "size_bytes": 0,
                "source_graph": { "source_count": 0, "total_source_bytes": 0,
                    "entrypoints": {}, "import_count": 0 }
            }}
        }))
        .unwrap();
        serde_json::json!({
            "schema_version": SCHEMA_VERSION,
            "cancel_results": {},
            "worker_ref": {"worker_id": worker_id}, "worker_id": worker_id,
            "profile": request.profile, "display_name": null,
            "profile_source": request.profile_source.reference(), "config_bundle": null,
            "status": "running", "workdir_attachments_guard": crate::runtime::WorkdirAttachmentsGuard::default(),
            "restore_guard": crate::runtime::RestoreGuard::default(),
            "execution_state": {"state":"runnable", "execution":{"request":request,"binding":{}}}
        })
    }

    #[test]
    fn current_attachment_claim_without_capabilities_defaults_to_read_only() {
        let worker_id = WorkerId::now_v7();
        let mut request =
            current_worker_document(worker_id)["execution_state"]["execution"]["request"].clone();
        request["workdir_attachments"] = serde_json::json!([{
            "alias": "docs",
            "working_directory_id": "wd-docs"
        }]);
        let execution: PersistedWorkerExecution = serde_json::from_value(serde_json::json!({
            "request": request,
            "binding": {}
        }))
        .unwrap();

        assert_eq!(
            execution.request.workdir_attachments[0].capabilities,
            workdir::WorkdirSessionCapabilities::READ_ONLY
        );
        let serialized = serde_json::to_value(execution).unwrap();
        assert_eq!(
            serialized["request"]["workdir_attachments"][0]["capabilities"],
            serde_json::to_value(workdir::WorkdirSessionCapabilities::READ_ONLY).unwrap()
        );
    }

    #[test]
    fn worker_identity_round_trips_logical_workdir_attachments() {
        let worker_id = WorkerId::now_v7();
        let identity: WorkerIdentityRecord = serde_json::from_value(serde_json::json!({
            "schema_version": SCHEMA_VERSION,
            "worker_ref": { "worker_id": worker_id },
            "worker_id": worker_id,
            "profile": { "kind": "builtin", "value": "builtin:coder" },
            "display_name": null,
            "profile_source": {
                "id": "archive-1",
                "digest": "sha256:archive",
                "size_bytes": 0,
                "source_graph": {
                    "source_count": 0,
                    "total_source_bytes": 0,
                    "entrypoints": {},
                    "import_count": 0
                }
            },
            "config_bundle": null,
            "status": "stopped",
            "logical_workdir_attachments": [{
                "alias": "checkout",
                "working_directory_id": "remote-workdir"
            }]
        }))
        .unwrap();
        let persisted = identity.into_persisted(PersistedWorkerExecutionState::Stopped(None));
        assert_eq!(
            persisted.logical_workdir_attachments,
            [LogicalWorkdirAttachment {
                alias: workdir::WorkdirAttachmentAlias::new("checkout").unwrap(),
                working_directory_id: "remote-workdir".to_string(),
                capabilities: workdir::WorkdirSessionCapabilities::READ_ONLY,
            }]
        );
    }

    #[test]
    fn startup_recovers_staging_created_before_source_backup() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("runtime-store");
        write_empty_schema_v21_store(&root);
        let staging = migration_sibling(&root, "schema-v13-staging").unwrap();
        fs::create_dir_all(&staging).unwrap();
        fs::write(staging.join("partial"), b"partial").unwrap();
        let store = FsRuntimeStore::open_or_create(root.clone(), "test-runtime").unwrap();

        store.store.load_runtime_state().unwrap();
        assert_eq!(stored_schema_version(&root), u64::from(SCHEMA_VERSION));
        assert!(!staging.exists());
    }

    #[test]
    fn startup_restores_backup_when_source_was_renamed_before_activation() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("runtime-store");
        write_empty_schema_v21_store(&root);
        let backup = migration_sibling(&root, "pre-schema-v13-backup").unwrap();
        fs::rename(&root, &backup).unwrap();
        let store = FsRuntimeStore::open_or_create(root.clone(), "test-runtime").unwrap();

        store.store.load_runtime_state().unwrap();
        assert_eq!(stored_schema_version(&root), u64::from(SCHEMA_VERSION));
        assert!(!backup.exists());
    }

    #[test]
    fn startup_promotes_valid_staging_after_source_backup() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("runtime-store");
        write_empty_schema_v21_store(&root);
        let staging = migration_sibling(&root, "schema-v13-staging").unwrap();
        copy_runtime_tree(&root, &root, &staging).unwrap();
        migrate_runtime_store_in_place(&staging, "test-runtime").unwrap();
        let backup = migration_sibling(&root, "pre-schema-v13-backup").unwrap();
        fs::rename(&root, &backup).unwrap();
        let store = FsRuntimeStore::open_or_create(root.clone(), "test-runtime").unwrap();

        store.store.load_runtime_state().unwrap();
        assert_eq!(stored_schema_version(&root), u64::from(SCHEMA_VERSION));
        assert!(!staging.exists());
        assert!(!backup.exists());
    }

    #[test]
    fn startup_restores_backup_when_staging_is_incomplete() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("runtime-store");
        write_empty_schema_v21_store(&root);
        let staging = migration_sibling(&root, "schema-v13-staging").unwrap();
        fs::create_dir_all(&staging).unwrap();
        fs::write(staging.join(RUNTIME_FILE), b"{\"schema_version\":8}").unwrap();
        let backup = migration_sibling(&root, "pre-schema-v13-backup").unwrap();
        fs::rename(&root, &backup).unwrap();

        let store = FsRuntimeStore::open_or_create(root.clone(), "test-runtime").unwrap();

        store.store.load_runtime_state().unwrap();
        assert_eq!(stored_schema_version(&root), u64::from(SCHEMA_VERSION));
        assert!(!staging.exists());
        assert!(!backup.exists());
    }

    #[test]
    fn startup_removes_backup_left_after_activation() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("runtime-store");
        write_empty_schema_v21_store(&root);
        migrate_runtime_store_in_place(&root, "test-runtime").unwrap();
        let backup = migration_sibling(&root, "pre-schema-v13-backup").unwrap();
        write_empty_schema_v21_store(&backup);
        let store = FsRuntimeStore::open_or_create(root.clone(), "test-runtime").unwrap();

        store.store.load_runtime_state().unwrap();
        assert!(!backup.exists());
    }

    #[test]
    fn earlier_migration_backup_cannot_be_mistaken_for_a_fresh_runtime() {
        for suffix in [
            "pre-schema-v9-backup",
            "pre-schema-v10-backup",
            "schema-v11-staging",
            "pre-schema-v11-backup",
            "schema-v12-staging",
            "pre-schema-v12-backup",
        ] {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().join("runtime-store");
            let backup = migration_sibling(&root, suffix).unwrap();
            write_empty_schema_v21_store(&backup);
            let error = FsRuntimeStore::open_or_create(root.clone(), "test-runtime").unwrap_err();
            assert!(error.to_string().contains("explicit recovery"));
            assert!(!root.exists());
            assert!(backup.join(RUNTIME_FILE).exists());
        }
    }

    #[test]
    fn bounded_worker_record_read_rejects_oversize_before_parse() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join(WORKER_FILE);
        File::create(&path)
            .unwrap()
            .set_len(MAX_WORKER_RECORD_BYTES + 1)
            .unwrap();

        let error =
            read_bounded_json::<serde_json::Value>(&path, "read Worker identity").unwrap_err();

        assert!(matches!(error, RuntimeError::StoreCorrupt { .. }));
        assert!(error.to_string().contains("exceeds limit"));
    }

    #[test]
    fn canonical_worker_writer_enforces_reader_byte_limit_including_final_newline() {
        let (_temp, store, mut worker, path) = canonical_worker_store();
        worker.execution_state = PersistedWorkerExecutionState::Stopped(None);
        worker.status = WorkerStatus::Stopped;
        worker.display_name = Some(String::new());
        let base = worker_record_serialized_size(&worker).unwrap();
        worker.display_name = Some("x".repeat((MAX_WORKER_RECORD_BYTES - base) as usize));
        store.write_worker_record(&worker).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().len(), MAX_WORKER_RECORD_BYTES);
        assert_eq!(
            worker_record_serialized_size(&worker).unwrap(),
            MAX_WORKER_RECORD_BYTES
        );
        store.read_worker_record(&worker.worker_ref).unwrap();
        let before = fs::read(&path).unwrap();
        worker.display_name.as_mut().unwrap().push('x');
        assert_eq!(
            worker_record_serialized_size(&worker).unwrap(),
            MAX_WORKER_RECORD_BYTES + 1
        );
        assert!(
            matches!(store.write_worker_record(&worker), Err(RuntimeError::InvalidRequest(message)) if message.contains("canonical reader limit"))
        );
        assert_eq!(fs::read(&path).unwrap(), before);
        assert_eq!(
            store
                .read_worker_record(&worker.worker_ref)
                .unwrap()
                .display_name
                .unwrap()
                .len(),
            (MAX_WORKER_RECORD_BYTES - base) as usize
        );
    }

    #[test]
    fn worker_aggregate_write_distinguishes_pre_and_post_rename_failures() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("runtime-store");
        let opened = FsRuntimeStore::open_or_create(root.clone(), "test-runtime").unwrap();
        let worker_id = WorkerId::now_v7();
        let aggregate_path = root
            .join(WORKERS_DIR)
            .join(worker_id.to_string())
            .join(WORKER_FILE);
        let mut worker =
            serde_json::from_value::<WorkerAggregateRecord>(current_worker_document(worker_id))
                .unwrap()
                .validate(&aggregate_path)
                .unwrap();

        opened
            .store
            .fail_next_worker_write(AtomicWriteFault::BeforeRename);
        let error = opened.store.write_worker_record(&worker).unwrap_err();
        assert!(matches!(error, RuntimeError::StoreIo { .. }));
        assert!(!aggregate_path.exists());
        assert!(opened.store.read_worker_record(&worker.worker_ref).is_err());

        worker.created_at_ms = Some(1);
        opened.store.write_worker_record(&worker).unwrap();
        worker.created_at_ms = Some(2);
        opened
            .store
            .fail_next_worker_write(AtomicWriteFault::AfterRename);
        let error = opened.store.write_worker_record(&worker).unwrap_err();
        assert!(matches!(
            error,
            RuntimeError::StoreCommitOutcomeUnknown { .. }
        ));
        let committed: WorkerAggregateRecord =
            read_bounded_json(&aggregate_path, "read test Worker aggregate").unwrap();
        assert_eq!(committed.created_at_ms, Some(2));
        let before = fs::read(&aggregate_path).unwrap();
        assert_eq!(
            opened
                .store
                .read_worker_record(&worker.worker_ref)
                .unwrap()
                .created_at_ms,
            Some(2),
            "unknown write must be reconciled from the canonical record"
        );
        assert_eq!(fs::read(&aggregate_path).unwrap(), before);
        assert!(!aggregate_path.with_file_name("execution.json").exists());
    }

    #[test]
    fn canonical_worker_read_rejects_unreadable_or_wrong_identity_without_repair() {
        let temp = tempfile::tempdir().unwrap();
        let opened =
            FsRuntimeStore::open_or_create(temp.path().join("runtime-store"), "test-runtime")
                .unwrap();
        let requested = WorkerRef::new(WorkerId::now_v7());
        let path = opened
            .store
            .worker_dir(&requested.worker_id)
            .join(WORKER_FILE);
        assert!(opened.store.read_worker_record(&requested).is_err());
        assert!(!path.exists());
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let foreign = WorkerId::now_v7();
        let foreign_record = current_worker_document(foreign);
        let documents = [
            b"not-json".to_vec(),
            serde_json::to_vec(&foreign_record).unwrap(),
        ];
        for document in documents {
            fs::write(&path, &document).unwrap();
            assert!(opened.store.read_worker_record(&requested).is_err());
            assert_eq!(fs::read(&path).unwrap(), document);
        }
        File::create(&path)
            .unwrap()
            .set_len(MAX_WORKER_RECORD_BYTES + 1)
            .unwrap();
        assert!(opened.store.read_worker_record(&requested).is_err());
        assert_eq!(
            fs::metadata(&path).unwrap().len(),
            MAX_WORKER_RECORD_BYTES + 1
        );
    }

    include!("subject_delete_store_tests.rs");
    include!("lifecycle_store_tests.rs");
    include!("receipt_state_sequence_tests.rs");

    // Freeze the legacy input explicitly rather than asking the current writer
    // to emit old schema. Migration expectations remain current documents.

    pub(super) fn canonical_worker_store() -> (
        tempfile::TempDir,
        FsRuntimeStore,
        PersistedWorkerRecord,
        PathBuf,
    ) {
        let temp = tempfile::tempdir().unwrap();
        let opened =
            FsRuntimeStore::open_or_create(temp.path().join("runtime-store"), "test-runtime")
                .unwrap();
        let worker_id = WorkerId::now_v7();
        let path = opened.store.worker_dir(&worker_id).join(WORKER_FILE);
        let aggregate: WorkerAggregateRecord =
            serde_json::from_value(current_worker_document(worker_id)).unwrap();
        let mut worker = aggregate.validate(&path).unwrap();
        worker.created_at_ms = Some(1);
        opened.store.write_worker_record(&worker).unwrap();
        (temp, opened.store, worker, path)
    }

    #[test]
    fn retained_worker_migration_adds_only_empty_cancel_evidence_and_preserves_identity() {
        for source in [
            MEMORY_RETIREMENT_SCHEMA_VERSION,
            FEATURE_INITIALIZATION_SCHEMA_VERSION,
        ] {
            let (_temp, store, worker, path) = canonical_worker_store();
            let root = store.root.clone();
            let mut old: serde_json::Value =
                read_json(&path, "read retained Worker fixture").unwrap();
            old["schema_version"] = serde_json::json!(source);
            old.as_object_mut().unwrap().remove("cancel_results");
            atomic_write_json(&path, &old, "write retained Worker fixture").unwrap();
            write_empty_schema_v21_store(&root);
            let mut runtime: serde_json::Value =
                read_json(&root.join(RUNTIME_FILE), "read retained Runtime fixture").unwrap();
            runtime["schema_version"] = serde_json::json!(source);
            atomic_write_json(
                &root.join(RUNTIME_FILE),
                &runtime,
                "write retained Runtime fixture",
            )
            .unwrap();
            let before = fs::read(&path).unwrap();
            drop(store);
            let options = FsRuntimeStoreOptions::new(&root).with_runtime_id("test-runtime");
            assert!(
                FsRuntimeStore::migration_plan(&options)
                    .unwrap()
                    .migration_required
            );
            assert_eq!(fs::read(&path).unwrap(), before);
            let opened = FsRuntimeStore::open_or_create(root.clone(), "test-runtime").unwrap();
            let migrated = opened.store.read_worker_record(&worker.worker_ref).unwrap();
            assert!(migrated.cancel_results.is_empty());
            let after: serde_json::Value = read_json(&path, "read migrated Worker").unwrap();
            old["schema_version"] = serde_json::json!(SCHEMA_VERSION);
            old["cancel_results"] = serde_json::json!({});
            assert_eq!(after, old);
            // Both migration and a fresh current writer converge on the same
            // strict aggregate, including absent historical cancellation proof.
            assert_eq!(
                serde_json::to_value(WorkerAggregateRecord::from_persisted(&migrated)).unwrap(),
                after
            );
            drop(opened);
            let once = fs::read(&path).unwrap();
            let reopened = FsRuntimeStore::open_or_create(root, "test-runtime").unwrap();
            assert_eq!(fs::read(&path).unwrap(), once);
            assert!(
                reopened
                    .store
                    .read_worker_record(&worker.worker_ref)
                    .unwrap()
                    .cancel_results
                    .is_empty()
            );
        }
    }

    #[test]
    fn current_cancel_evidence_requires_map_identity_bounds_and_admission_invariants() {
        for invalid in [
            "missing_map",
            "not_found",
            "identity",
            "accepted_without_command",
            "control_reason",
        ] {
            let (_temp, store, worker, path) = canonical_worker_store();
            let mut document: serde_json::Value = read_json(&path, "read Cancel fixture").unwrap();
            document["cancel_results"] = serde_json::json!({"cancel-a": {
                "request": {"request_id":"cancel-a", "expected_observation_token":"observed", "reason":null},
                "outcome": {"state":"already_stopped"}
            }});
            match invalid {
                "missing_map" => {
                    document.as_object_mut().unwrap().remove("cancel_results");
                }
                "not_found" => {
                    document["cancel_results"]["cancel-a"]["outcome"] =
                        serde_json::json!({"state":"not_found"})
                }
                "identity" => {
                    document["cancel_results"]["cancel-a"]["request"]["request_id"] =
                        serde_json::json!("different-key")
                }
                "accepted_without_command" => {
                    document["cancel_results"]["cancel-a"]["outcome"] =
                        serde_json::json!({"state":"accepted", "command":null})
                }
                "control_reason" => {
                    document["cancel_results"]["cancel-a"]["request"]["reason"] =
                        serde_json::json!("invalid\nreason")
                }
                _ => unreachable!(),
            }
            let bytes = serde_json::to_vec(&document).unwrap();
            fs::write(&path, &bytes).unwrap();
            assert!(
                store.read_worker_record(&worker.worker_ref).is_err(),
                "accepted {invalid}"
            );
            assert_eq!(fs::read(&path).unwrap(), bytes);
        }
    }

    #[test]
    fn historical_cancel_evidence_is_rejected_without_rewriting_the_source_tree() {
        let (_temp, store, _worker, path) = canonical_worker_store();
        let root = store.root.clone();
        let mut document: serde_json::Value = read_json(&path, "read fixture").unwrap();
        document["schema_version"] = serde_json::json!(FEATURE_INITIALIZATION_SCHEMA_VERSION);
        // Even an empty field was not part of this historical contract.
        atomic_write_json(&path, &document, "write invalid historical evidence").unwrap();
        write_empty_schema_v21_store(&root);
        let mut runtime: serde_json::Value =
            read_json(&root.join(RUNTIME_FILE), "read fixture").unwrap();
        runtime["schema_version"] = serde_json::json!(FEATURE_INITIALIZATION_SCHEMA_VERSION);
        atomic_write_json(&root.join(RUNTIME_FILE), &runtime, "write fixture").unwrap();
        let worker_before = fs::read(&path).unwrap();
        let runtime_before = fs::read(root.join(RUNTIME_FILE)).unwrap();
        drop(store);
        assert!(FsRuntimeStore::open_or_create(root.clone(), "test-runtime").is_err());
        assert_eq!(fs::read(&path).unwrap(), worker_before);
        assert_eq!(fs::read(root.join(RUNTIME_FILE)).unwrap(), runtime_before);
    }

    #[test]
    fn legacy_attached_execution_metadata_is_rejected_without_dropping_its_connection_or_history() {
        let (_temp, store, worker, path) = canonical_worker_store();
        let history_path = path.parent().unwrap().join("session/history.json");
        fs::create_dir_all(history_path.parent().unwrap()).unwrap();
        let history = b"[{\"role\":\"user\",\"content\":\"retained history\"}]\n";
        fs::write(&history_path, history).unwrap();
        let mut document: serde_json::Value =
            read_json(&path, "read initialization fixture").unwrap();
        let request = document["execution_state"]["execution"]["request"]
            .as_object_mut()
            .unwrap();
        request.remove("feature_initialization");
        request.insert("subjektiv_attached".into(), serde_json::json!(true));
        let bytes = serde_json::to_vec(&document).unwrap();
        fs::write(&path, &bytes).unwrap();
        // This fixture owns an aggregate, not a complete Runtime snapshot. Read
        // through the real aggregate decoder without an unrelated root preflight.
        let error = store.read_worker_record(&worker.worker_ref).unwrap_err();
        assert!(error.to_string().contains("subjektiv_attached"), "{error}");
        assert_eq!(fs::read(&history_path).unwrap(), history);
        assert_eq!(
            fs::read(&path).unwrap(),
            bytes,
            "failed legacy decode must not rewrite saved connection metadata"
        );
    }

    // Frozen legacy Stop documents exercise the real migration/writer/open path,
    // not a current enum capable of serializing the removed operation.

    #[test]
    fn current_suspended_requires_suppression_and_valid_identity_but_not_shutdown() {
        let (_temp, store, mut worker, path) = canonical_worker_store();
        let PersistedWorkerExecutionState::Runnable(execution) = worker.execution_state.clone()
        else {
            panic!("fixture")
        };
        worker.execution_state = PersistedWorkerExecutionState::Suspended(Some(execution));
        assert!(
            WorkerAggregateRecord::from_persisted(&worker)
                .validate(&path)
                .is_err()
        );
        let mut document =
            serde_json::to_value(WorkerAggregateRecord::from_persisted(&worker)).unwrap();
        document["restore_guard"]["automatic_restore_suppressed"] = serde_json::json!(true);
        let aggregate: WorkerAggregateRecord = serde_json::from_value(document.clone()).unwrap();
        let saved = aggregate.validate(&path).unwrap();
        store.write_worker_record(&saved).unwrap();
        assert_eq!(
            store.read_worker_record(&worker.worker_ref).unwrap().status,
            worker.status
        );
        assert!(document["restore_guard"]["execution_termination"].is_null());
        document["execution_state"]["execution"]["request"]["worker_id"] =
            serde_json::json!(WorkerId::now_v7());
        assert!(
            serde_json::from_value::<WorkerAggregateRecord>(document)
                .unwrap()
                .validate(&path)
                .is_err()
        );
    }

    #[test]
    fn uncertain_worker_write_sync_failure_stays_unknown_until_sync_recovers() {
        // Real filesystem aggregate/rename/read/validation; substitute only a
        // failing file/directory sync syscall, never the reconciliation owner.
        let (_temp, store, mut worker, path) = canonical_worker_store();
        worker.created_at_ms = Some(2);
        store.fail_next_worker_write(AtomicWriteFault::AfterRename);
        assert!(matches!(
            store.write_worker_record(&worker),
            Err(RuntimeError::StoreCommitOutcomeUnknown { .. })
        ));
        let bytes = fs::read(&path).unwrap();
        assert_eq!(
            store
                .read_worker_record(&worker.worker_ref)
                .unwrap()
                .created_at_ms,
            Some(2)
        );
        // The readable replacement is not a durability confirmation. Inject
        // failure at the file and at each directory owning its canonical path.
        for fail_at in 0..4 {
            let mut sync_count = 0;
            let result = store.read_durable_worker_record_with_sync(&worker.worker_ref, |file| {
                let index = sync_count;
                sync_count += 1;
                if index == fail_at {
                    Err(std::io::Error::other(
                        "injected reconciliation sync failure",
                    ))
                } else {
                    file.sync_all()
                }
            });
            assert!(matches!(
                result,
                Err(RuntimeError::StoreCommitOutcomeUnknown { .. })
            ));
            assert_eq!(fs::read(&path).unwrap(), bytes);
        }
        let reconciled = store
            .read_durable_worker_record(&worker.worker_ref)
            .unwrap();
        assert_eq!(reconciled.created_at_ms, Some(2));
        assert_eq!(reconciled.execution_state, worker.execution_state);
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }

    #[test]
    fn pre_rename_failure_durable_reread_preserves_old_canonical_record() {
        let (_temp, store, mut worker, path) = canonical_worker_store();
        let bytes = fs::read(&path).unwrap();
        worker.created_at_ms = Some(2);
        store.fail_next_worker_write(AtomicWriteFault::BeforeRename);
        assert!(matches!(
            store.write_worker_record(&worker),
            Err(RuntimeError::StoreIo { .. })
        ));
        let reconciled = store
            .read_durable_worker_record(&worker.worker_ref)
            .unwrap();
        assert_eq!(reconciled.created_at_ms, Some(1));
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }

    #[test]
    fn durable_worker_reread_rejects_invalid_authority_before_sync_without_repair() {
        let (_temp, store, worker, path) = canonical_worker_store();
        let bytes = fs::read(&path).unwrap();
        let foreign = WorkerId::now_v7();
        let foreign_record = current_worker_document(foreign);
        for document in [
            b"not-json".to_vec(),
            serde_json::to_vec(&foreign_record).unwrap(),
        ] {
            fs::write(&path, &document).unwrap();
            assert!(matches!(
                store.read_durable_worker_record_with_sync(&worker.worker_ref, |_| {
                    panic!("invalid authority must not reach durability confirmation")
                }),
                Err(RuntimeError::StoreCorrupt { .. })
            ));
            assert_eq!(fs::read(&path).unwrap(), document);
        }
        File::create(&path)
            .unwrap()
            .set_len(MAX_WORKER_RECORD_BYTES + 1)
            .unwrap();
        assert!(matches!(
            store.read_durable_worker_record_with_sync(&worker.worker_ref, |_| {
                panic!("oversized authority must not reach durability confirmation")
            }),
            Err(RuntimeError::StoreCorrupt { .. })
        ));
        assert_eq!(
            fs::metadata(&path).unwrap().len(),
            MAX_WORKER_RECORD_BYTES + 1
        );
        fs::remove_file(&path).unwrap();
        assert!(matches!(
            store.read_durable_worker_record_with_sync(&worker.worker_ref, |_| {
                panic!("missing authority must not reach durability confirmation")
            }),
            Err(RuntimeError::StoreMissing { .. })
        ));
        assert!(!path.exists());
        fs::write(&path, &bytes).unwrap();
        assert!(store.read_durable_worker_record(&worker.worker_ref).is_ok());
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }

    #[cfg(unix)]
    #[test]
    fn canonical_worker_reread_rejects_symlinked_worker_directory() {
        let (_temp, store, worker, path) = canonical_worker_store();
        let worker_dir = path.parent().unwrap();
        let retained_dir = worker_dir.with_extension("retained");
        fs::rename(worker_dir, &retained_dir).unwrap();
        std::os::unix::fs::symlink(&retained_dir, worker_dir).unwrap();
        let bytes = fs::read(retained_dir.join(WORKER_FILE)).unwrap();
        assert!(matches!(
            store.read_worker_record(&worker.worker_ref),
            Err(RuntimeError::StoreCorrupt { .. })
        ));
        assert!(matches!(
            store.read_durable_worker_record(&worker.worker_ref),
            Err(RuntimeError::StoreCorrupt { .. })
        ));
        assert_eq!(fs::read(retained_dir.join(WORKER_FILE)).unwrap(), bytes);
    }
}
