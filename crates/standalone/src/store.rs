//! Worker records and process leases independent of the Runtime registry.
//!
//! Separates WorkerId and internal storage keys from display names, storing Session pointers,
//! cwd identity, and optional Subject bindings. Checks canonical cwd paths and available device/inode
//! identity, so replacements at the same path are not restore targets. Checks kernel locks against
//! saved lease evidence; owners with uncertain liveness are not reclaimed. Uncertain record commits
//! do not imply that execution stopped or leases were released.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use fs4::fs_std::FileExt;
use manifest::WorkerManifest;
use protocol::WorkerId;
use serde::{Deserialize, Serialize};
use session_store::{SegmentId, SessionId};
use thiserror::Error;
use uuid::Uuid;

const RECORD_FILE: &str = "record.json";
const COMMIT_MARKER: &str = "commit.pending";
const LEASE_FILE: &str = "lease.json";
const LEASE_LOCK_FILE: &str = "lease.lock";
const SESSIONS_DIR: &str = "sessions";
const WORKER_DIR: &str = "worker";
// Schema 3 retires disabled Workspace Memory execution snapshots on disk.
const SCHEMA_VERSION: u32 = 3;

mod listing;
mod memory_retirement;

pub use listing::StandaloneWorkerListEntry;

/// Read-only ownership evidence, deliberately not an executable Worker record.
/// Historical Session sources need their saved binding, not today's manifest codec.
#[derive(Debug, Deserialize)]
pub(crate) struct StandaloneSessionOwnership {
    schema_version: u32,
    pub worker_id: WorkerId,
    pub subject: Option<crate::subjektiv::StandaloneSubjectBinding>,
    // Validate the historical lifecycle representation without interpreting policy.
    #[serde(rename = "status")]
    _status: StandaloneWorkerStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StandaloneCwdIdentity {
    pub canonical_path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inode: Option<u64>,
}

impl StandaloneCwdIdentity {
    pub fn capture(path: impl AsRef<Path>) -> Result<Self, StandaloneStoreError> {
        let canonical_path =
            fs::canonicalize(path).map_err(StandaloneStoreError::CwdUnavailable)?;
        let metadata =
            fs::metadata(&canonical_path).map_err(StandaloneStoreError::CwdUnavailable)?;
        if !metadata.is_dir() {
            return Err(StandaloneStoreError::CwdNotDirectory);
        }
        #[cfg(unix)]
        let (device, inode) = {
            use std::os::unix::fs::MetadataExt;
            (Some(metadata.dev()), Some(metadata.ino()))
        };
        #[cfg(not(unix))]
        let (device, inode) = (None, None);
        Ok(Self {
            canonical_path,
            device,
            inode,
        })
    }

    pub fn verify(&self) -> Result<PathBuf, StandaloneStoreError> {
        let current = Self::capture(&self.canonical_path)?;
        if current != *self {
            return Err(StandaloneStoreError::CwdIdentityMismatch);
        }
        Ok(current.canonical_path)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StandaloneWorkerStatus {
    Active,
    Stopped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StandaloneShutdownReason {
    UserExit,
    StartupFailed,
    ControllerError,
    ProcessInterrupted,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StandaloneWorkerRecord {
    pub schema_version: u32,
    pub worker_id: WorkerId,
    /// User-facing Worker name resolved from the profile.
    pub worker_name: String,
    /// Internal key used by the current name-keyed Worker store.
    pub storage_key: String,
    pub cwd: StandaloneCwdIdentity,
    pub manifest: WorkerManifest,
    /// Original explicit local Subject/storage binding; never inferred from policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<crate::subjektiv::StandaloneSubjectBinding>,
    pub active_session_id: SessionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_segment_id: Option<SegmentId>,
    pub status: StandaloneWorkerStatus,
    pub created_at_unix_ms: u64,
    pub updated_at_unix_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shutdown_reason: Option<StandaloneShutdownReason>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StandaloneListScope {
    CurrentCwd,
    All,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StaleLeasePolicy {
    Reject,
    Recover,
}

/// Source control outlives Worker relocation and physical Session pruning. Always derive this
/// from the Host state root, never from an individual live or retained Worker directory.
pub(crate) fn session_retention(
    state_root: &Path,
) -> session_store::retention::SessionRetentionStore {
    session_store::retention::SessionRetentionStore::new(
        state_root.join("retention/session-sources"),
    )
}

#[derive(Debug, Clone)]
pub struct StandaloneWorkerStore {
    root: PathBuf,
}

impl StandaloneWorkerStore {
    pub fn open(root: impl Into<PathBuf>) -> Result<Self, StandaloneStoreError> {
        let root = root.into();
        fs::create_dir_all(&root).map_err(StandaloneStoreError::Io)?;
        if !fs::metadata(&root)
            .map_err(StandaloneStoreError::Io)?
            .is_dir()
        {
            return Err(StandaloneStoreError::NotDirectory);
        }
        Ok(Self { root })
    }

    /// Observational constructor: never creates a missing root or repairs state.
    pub fn open_existing(root: impl Into<PathBuf>) -> Result<Self, StandaloneStoreError> {
        let root = root.into();
        let metadata = fs::symlink_metadata(&root).map_err(StandaloneStoreError::Io)?;
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            return Err(StandaloneStoreError::NotDirectory);
        }
        Ok(Self { root })
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn allocate(
        &self,
        cwd: impl AsRef<Path>,
        policy: StaleLeasePolicy,
    ) -> Result<StandaloneWorkerAllocation, StandaloneStoreError> {
        let worker_id = WorkerId::now_v7();
        let cwd = StandaloneCwdIdentity::capture(cwd)?;
        let dir = self.worker_dir(worker_id);
        fs::create_dir(&dir).map_err(StandaloneStoreError::Io)?;
        fs::create_dir(dir.join(SESSIONS_DIR)).map_err(StandaloneStoreError::Io)?;
        fs::create_dir(dir.join(WORKER_DIR)).map_err(StandaloneStoreError::Io)?;
        let lease = self.acquire_lease(worker_id, policy)?;
        Ok(StandaloneWorkerAllocation {
            worker_id,
            cwd,
            lease,
        })
    }

    pub fn commit_created(
        &self,
        allocation: &StandaloneWorkerAllocation,
        manifest: WorkerManifest,
        storage_key: String,
        active_session_id: SessionId,
        active_segment_id: Option<SegmentId>,
    ) -> Result<StandaloneWorkerRecord, StandaloneStoreError> {
        self.commit_created_connected(
            allocation,
            manifest,
            storage_key,
            active_session_id,
            active_segment_id,
            None,
        )
    }

    pub(crate) fn commit_created_connected(
        &self,
        allocation: &StandaloneWorkerAllocation,
        manifest: WorkerManifest,
        storage_key: String,
        active_session_id: SessionId,
        active_segment_id: Option<SegmentId>,
        subject: Option<crate::subjektiv::StandaloneSubjectBinding>,
    ) -> Result<StandaloneWorkerRecord, StandaloneStoreError> {
        let now = now_unix_ms()?;
        let record = StandaloneWorkerRecord {
            schema_version: SCHEMA_VERSION,
            worker_id: allocation.worker_id,
            worker_name: manifest.worker.name.clone(),
            storage_key,
            cwd: allocation.cwd.clone(),
            manifest,
            subject,
            active_session_id,
            active_segment_id,
            status: StandaloneWorkerStatus::Active,
            created_at_unix_ms: now,
            updated_at_unix_ms: now,
            shutdown_reason: None,
        };
        self.commit_record(None, &record)?;
        Ok(record)
    }

    pub fn load(&self, id: WorkerId) -> Result<StandaloneWorkerRecord, StandaloneStoreError> {
        let dir = self.worker_dir(id);
        if dir.join(COMMIT_MARKER).exists() {
            return Err(StandaloneStoreError::IncompleteCommit(id));
        }
        let bytes = fs::read(dir.join(RECORD_FILE)).map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                StandaloneStoreError::WorkerNotFound(id)
            } else {
                StandaloneStoreError::Io(error)
            }
        })?;
        let record = decode_worker_record(id, &bytes)?;
        if record.schema_version > SCHEMA_VERSION {
            return Err(StandaloneStoreError::NewerSchema {
                id,
                found: record.schema_version,
                supported: SCHEMA_VERSION,
            });
        }
        if !matches!(record.schema_version, 2 | SCHEMA_VERSION) || record.worker_id != id {
            return Err(StandaloneStoreError::InvalidRecord(id));
        }
        Ok(record)
    }

    /// Observational authorization projection for original/retained Session reads.
    /// No decoder fallback, migration, lease acquisition, archive or history write.
    pub(crate) fn load_session_ownership(
        &self,
        id: WorkerId,
    ) -> Result<StandaloneSessionOwnership, StandaloneStoreError> {
        let dir = self.worker_dir(id);
        match fs::symlink_metadata(&dir) {
            Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(StandaloneStoreError::WorkerNotFound(id));
            }
            Err(error) => return Err(StandaloneStoreError::Io(error)),
            _ => return Err(StandaloneStoreError::InvalidRecord(id)),
        }
        if dir.join(COMMIT_MARKER).exists() {
            return Err(StandaloneStoreError::IncompleteCommit(id));
        }
        let path = dir.join(RECORD_FILE);
        let meta = fs::symlink_metadata(&path).map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                StandaloneStoreError::WorkerNotFound(id)
            } else {
                StandaloneStoreError::Io(error)
            }
        })?;
        if !meta.is_file() || meta.file_type().is_symlink() {
            return Err(StandaloneStoreError::InvalidRecord(id));
        }
        let bytes = fs::read(path).map_err(StandaloneStoreError::Io)?;
        let ownership: StandaloneSessionOwnership = serde_json::from_slice(&bytes)
            .map_err(|source| StandaloneStoreError::CorruptRecord { id, source })?;
        if !matches!(ownership.schema_version, 1 | 2 | SCHEMA_VERSION)
            || ownership.worker_id != id
            || ownership.subject.as_ref().is_some_and(|binding| {
                binding.scope_id.trim().is_empty() || binding.subject_id.trim().is_empty()
            })
        {
            return Err(StandaloneStoreError::InvalidRecord(id));
        }
        Ok(ownership)
    }

    pub fn list(
        &self,
        cwd: impl AsRef<Path>,
        scope: StandaloneListScope,
        limit: usize,
    ) -> Result<Vec<StandaloneWorkerListEntry>, StandaloneStoreError> {
        let current_cwd = (scope == StandaloneListScope::CurrentCwd)
            .then(|| StandaloneCwdIdentity::capture(cwd))
            .transpose()?;
        let mut records = Vec::new();
        for entry in fs::read_dir(&self.root).map_err(StandaloneStoreError::Io)? {
            let entry = entry.map_err(StandaloneStoreError::Io)?;
            if !entry
                .file_type()
                .map_err(StandaloneStoreError::Io)?
                .is_dir()
            {
                continue;
            }
            let Ok(id) = entry.file_name().to_string_lossy().parse() else {
                continue;
            };
            let record = self.load_list_entry(id)?;
            if current_cwd.as_ref().is_none_or(|cwd| &record.cwd == cwd) {
                records.push(record);
            }
        }
        records.sort_by(|left, right| {
            right
                .updated_at_unix_ms
                .cmp(&left.updated_at_unix_ms)
                .then_with(|| right.worker_id.to_string().cmp(&left.worker_id.to_string()))
        });
        records.truncate(limit);
        Ok(records)
    }

    pub fn acquire_lease(
        &self,
        id: WorkerId,
        policy: StaleLeasePolicy,
    ) -> Result<StandaloneWorkerLease, StandaloneStoreError> {
        let dir = self.worker_dir(id);
        let path = dir.join(LEASE_FILE);
        let _guard = LeaseMutationGuard::acquire(&dir)?;
        let lease = LeaseRecord::current()?;
        loop {
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(mut file) => {
                    serde_json::to_writer(&mut file, &lease).map_err(StandaloneStoreError::Json)?;
                    file.write_all(b"\n").map_err(StandaloneStoreError::Io)?;
                    file.sync_all().map_err(StandaloneStoreError::Io)?;
                    sync_directory(&dir)?;
                    return Ok(StandaloneWorkerLease {
                        path,
                        lease_id: lease.lease_id,
                        released: false,
                    });
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    let existing = read_lease(&path, id)?;
                    match existing.liveness() {
                        LeaseLiveness::Live => {
                            return Err(StandaloneStoreError::WorkerLeased(id));
                        }
                        LeaseLiveness::Unknown => {
                            return Err(StandaloneStoreError::LeaseLivenessUnknown(id));
                        }
                        LeaseLiveness::Stale => {}
                    }
                    if policy == StaleLeasePolicy::Reject {
                        return Err(StandaloneStoreError::StaleLease(id));
                    }
                    fs::remove_file(&path).map_err(StandaloneStoreError::Io)?;
                    sync_directory(&dir)?;
                }
                Err(error) => return Err(StandaloneStoreError::Io(error)),
            }
        }
    }

    pub fn update_active_pointer(
        &self,
        record: &StandaloneWorkerRecord,
        active_session_id: SessionId,
        active_segment_id: Option<SegmentId>,
    ) -> Result<StandaloneWorkerRecord, StandaloneStoreError> {
        let mut next = record.clone();
        next.updated_at_unix_ms = now_unix_ms()?;
        next.active_session_id = active_session_id;
        next.active_segment_id = active_segment_id;
        next.status = StandaloneWorkerStatus::Active;
        next.shutdown_reason = None;
        self.commit_record(Some(record), &next)?;
        Ok(next)
    }

    pub fn mark_stopped(
        &self,
        record: &StandaloneWorkerRecord,
        active_session_id: SessionId,
        active_segment_id: Option<SegmentId>,
        reason: StandaloneShutdownReason,
    ) -> Result<StandaloneWorkerRecord, StandaloneStoreError> {
        let mut next = record.clone();
        next.updated_at_unix_ms = now_unix_ms()?;
        next.active_session_id = active_session_id;
        next.active_segment_id = active_segment_id;
        next.status = StandaloneWorkerStatus::Stopped;
        next.shutdown_reason = Some(reason);
        self.commit_record(Some(record), &next)?;
        Ok(next)
    }

    pub fn delete(&self, id: WorkerId) -> Result<(), StandaloneStoreError> {
        let record = match self.load(id) {
            Err(StandaloneStoreError::WorkerNotFound(_)) => {
                let retained_root = self.root.join("subjektiv").join("retained-workers");
                let retained =
                    Self::open_existing(retained_root).and_then(|store| store.load(id))?;
                if retained.status == StandaloneWorkerStatus::Stopped && retained.subject.is_some()
                {
                    return Ok(());
                }
                return Err(StandaloneStoreError::InvalidRecord(id));
            }
            result => result?,
        };
        if record.status != StandaloneWorkerStatus::Stopped {
            return Err(StandaloneStoreError::DeleteActive(id));
        }
        let worker_dir = self.worker_dir(id);
        let _guard = LeaseMutationGuard::acquire(&worker_dir)?;
        let lease_path = worker_dir.join(LEASE_FILE);
        if lease_path.exists() {
            let lease = read_lease(&lease_path, id)?;
            return Err(match lease.liveness() {
                LeaseLiveness::Live => StandaloneStoreError::WorkerLeased(id),
                LeaseLiveness::Stale => StandaloneStoreError::StaleLease(id),
                LeaseLiveness::Unknown => StandaloneStoreError::LeaseLivenessUnknown(id),
            });
        }
        crate::subjektiv::prepare_worker_deletion(&self.root, &record)?;
        fs::remove_dir_all(self.worker_dir(id)).map_err(StandaloneStoreError::Io)?;
        sync_directory(&self.root)
    }

    #[must_use]
    pub fn sessions_dir(&self, id: WorkerId) -> PathBuf {
        self.worker_dir(id).join(SESSIONS_DIR)
    }

    #[must_use]
    pub fn worker_metadata_dir(&self, id: WorkerId) -> PathBuf {
        self.worker_dir(id).join(WORKER_DIR)
    }

    /// Host-owned namespace moves and is deleted with the Worker aggregate, not
    /// with a controller generation or the operator's working directory.
    pub(crate) fn sub_worker_storage(
        &self,
        id: WorkerId,
        parent_session: SessionId,
    ) -> std::io::Result<session_store::external_storage::FeatureExternalStorage> {
        session_store::external_storage::FeatureExternalStorage::open(
            self.worker_dir(id).join("external/builtin.sub-worker"),
        )
        .map(|storage| storage.with_parent_retention(session_retention(&self.root), parent_session))
    }

    #[must_use]
    pub(crate) fn jobs_path(&self, id: WorkerId) -> PathBuf {
        self.worker_dir(id).join("jobs.sqlite3")
    }

    pub(crate) fn runtime_dir(&self, id: WorkerId) -> PathBuf {
        self.worker_dir(id).join("runtime")
    }

    pub(crate) fn abandon_allocation(
        &self,
        allocation: StandaloneWorkerAllocation,
    ) -> Result<(), StandaloneStoreError> {
        let worker_id = allocation.worker_id;
        allocation.lease.release()?;
        fs::remove_dir_all(self.worker_dir(worker_id)).map_err(StandaloneStoreError::Io)?;
        sync_directory(&self.root)
    }

    fn commit_record(
        &self,
        expected_record: Option<&StandaloneWorkerRecord>,
        next: &StandaloneWorkerRecord,
    ) -> Result<(), StandaloneStoreError> {
        let dir = self.worker_dir(next.worker_id);
        let marker = dir.join(COMMIT_MARKER);
        let mut marker_file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&marker)
            .map_err(|error| {
                if error.kind() == io::ErrorKind::AlreadyExists {
                    StandaloneStoreError::IncompleteCommit(next.worker_id)
                } else {
                    StandaloneStoreError::Io(error)
                }
            })?;
        writeln!(marker_file, "{}", next.worker_id).map_err(StandaloneStoreError::Io)?;
        marker_file.sync_all().map_err(StandaloneStoreError::Io)?;
        sync_directory(&dir)?;

        if let Some(expected) = expected_record {
            let current = self.load_record_while_committing(next.worker_id)?;
            // The create-new commit marker excludes other writers across this
            // comparison and replacement. Compare the observed metadata itself,
            // including its manifest, pointer and lifecycle state, not a counter.
            // Before replacing the file, reject an update based on metadata from
            // before another writer stopped/resumed the Worker or changed its
            // session pointer. Those changes may share a timestamp; arrival-order
            // wins would silently restore an old lifecycle/pointer.
            if serde_json::to_value(&current).map_err(StandaloneStoreError::Json)?
                != serde_json::to_value(expected).map_err(StandaloneStoreError::Json)?
            {
                fs::remove_file(&marker).map_err(StandaloneStoreError::Io)?;
                sync_directory(&dir)?;
                return Err(StandaloneStoreError::MetadataChanged(next.worker_id));
            }
        }

        let temporary = dir.join(format!("record.{}.tmp", Uuid::now_v7()));
        let result = (|| {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temporary)
                .map_err(StandaloneStoreError::Io)?;
            write_worker_record(&mut file, next)?;
            file.write_all(b"\n").map_err(StandaloneStoreError::Io)?;
            file.sync_all().map_err(StandaloneStoreError::Io)?;
            fs::rename(&temporary, dir.join(RECORD_FILE)).map_err(StandaloneStoreError::Io)?;
            sync_directory(&dir)?;
            fs::remove_file(&marker).map_err(StandaloneStoreError::Io)?;
            sync_directory(&dir)
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        result
    }

    fn load_record_while_committing(
        &self,
        id: WorkerId,
    ) -> Result<StandaloneWorkerRecord, StandaloneStoreError> {
        let bytes =
            fs::read(self.worker_dir(id).join(RECORD_FILE)).map_err(StandaloneStoreError::Io)?;
        decode_worker_record(id, &bytes)
    }

    fn worker_dir(&self, id: WorkerId) -> PathBuf {
        self.root.join(id.to_string())
    }
}

#[derive(Debug)]
pub struct StandaloneWorkerAllocation {
    worker_id: WorkerId,
    cwd: StandaloneCwdIdentity,
    lease: StandaloneWorkerLease,
}

impl StandaloneWorkerAllocation {
    #[must_use]
    pub fn worker_id(&self) -> WorkerId {
        self.worker_id
    }

    #[must_use]
    pub fn cwd(&self) -> &StandaloneCwdIdentity {
        &self.cwd
    }

    pub(crate) fn lease(&self) -> &StandaloneWorkerLease {
        &self.lease
    }

    pub fn into_lease(self) -> StandaloneWorkerLease {
        self.lease
    }
}

#[derive(Debug)]
pub struct StandaloneWorkerLease {
    path: PathBuf,
    lease_id: Uuid,
    released: bool,
}

impl StandaloneWorkerLease {
    /// Revalidate this already-held lease before Job recovery. This neither acquires a lease
    /// nor proves any previous execution or Host effect has ended.
    pub(crate) fn verify_current_id(&self) -> Result<Uuid, StandaloneStoreError> {
        if self.released {
            return Err(StandaloneStoreError::LeaseOwnershipLost);
        }
        let parent = self.path.parent().expect("lease parent");
        let _guard = LeaseMutationGuard::acquire(parent)?;
        self.verify_current_locked()
    }

    /// Caller holds the lease mutation guard until its storage operation ends.
    fn verify_current_locked(&self) -> Result<Uuid, StandaloneStoreError> {
        if self.released {
            return Err(StandaloneStoreError::LeaseOwnershipLost);
        }
        let metadata = fs::symlink_metadata(&self.path).map_err(StandaloneStoreError::Io)?;
        if !metadata.is_file() || metadata.file_type().is_symlink() {
            return Err(StandaloneStoreError::LeaseOwnershipLost);
        }
        let bytes = fs::read(&self.path).map_err(StandaloneStoreError::Io)?;
        let current: LeaseRecord =
            serde_json::from_slice(&bytes).map_err(StandaloneStoreError::Json)?;
        if current.lease_id != self.lease_id
            || current.pid != std::process::id()
            || current.liveness() != LeaseLiveness::Live
        {
            return Err(StandaloneStoreError::LeaseOwnershipLost);
        }
        Ok(current.lease_id)
    }

    pub fn release(mut self) -> Result<(), StandaloneStoreError> {
        self.release_inner()
    }

    pub(crate) fn retain(mut self) {
        self.released = true;
    }

    fn release_inner(&mut self) -> Result<(), StandaloneStoreError> {
        if self.released {
            return Ok(());
        }
        if self.path.exists() {
            let parent = self.path.parent().expect("lease parent");
            let _guard = LeaseMutationGuard::acquire(parent)?;
            let bytes = fs::read(&self.path).map_err(StandaloneStoreError::Io)?;
            let current: LeaseRecord =
                serde_json::from_slice(&bytes).map_err(StandaloneStoreError::Json)?;
            if current.lease_id != self.lease_id {
                return Err(StandaloneStoreError::LeaseOwnershipLost);
            }
            fs::remove_file(&self.path).map_err(StandaloneStoreError::Io)?;
            sync_directory(self.path.parent().expect("lease parent"))?;
        }
        self.released = true;
        Ok(())
    }
}

impl Drop for StandaloneWorkerLease {
    fn drop(&mut self) {
        let _ = self.release_inner();
    }
}

struct LeaseMutationGuard {
    file: File,
}

impl LeaseMutationGuard {
    fn acquire(dir: &Path) -> Result<Self, StandaloneStoreError> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join(LEASE_LOCK_FILE))
            .map_err(StandaloneStoreError::Io)?;
        file.lock_exclusive().map_err(StandaloneStoreError::Io)?;
        Ok(Self { file })
    }
}

impl Drop for LeaseMutationGuard {
    fn drop(&mut self) {
        let _ = FileExt::unlock(&self.file);
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct LeaseRecord {
    lease_id: Uuid,
    pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    process_start_marker: Option<u64>,
    acquired_at_unix_ms: u64,
}

impl LeaseRecord {
    fn current() -> Result<Self, StandaloneStoreError> {
        Ok(Self {
            lease_id: Uuid::now_v7(),
            pid: std::process::id(),
            process_start_marker: match observe_process(std::process::id()) {
                ProcessObservation::Running { start_marker } => Some(start_marker),
                ProcessObservation::Missing | ProcessObservation::Unobservable => None,
            },
            acquired_at_unix_ms: now_unix_ms()?,
        })
    }

    fn liveness(&self) -> LeaseLiveness {
        classify_lease_liveness(self.process_start_marker, observe_process(self.pid))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LeaseLiveness {
    Live,
    Stale,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProcessObservation {
    Running { start_marker: u64 },
    Missing,
    Unobservable,
}

fn classify_lease_liveness(
    recorded_start_marker: Option<u64>,
    observation: ProcessObservation,
) -> LeaseLiveness {
    match (recorded_start_marker, observation) {
        (Some(recorded), ProcessObservation::Running { start_marker })
            if recorded == start_marker =>
        {
            LeaseLiveness::Live
        }
        (Some(_), ProcessObservation::Running { .. }) | (_, ProcessObservation::Missing) => {
            LeaseLiveness::Stale
        }
        (None, ProcessObservation::Running { .. }) | (_, ProcessObservation::Unobservable) => {
            LeaseLiveness::Unknown
        }
    }
}

fn read_lease(path: &Path, id: WorkerId) -> Result<LeaseRecord, StandaloneStoreError> {
    let bytes = fs::read(path).map_err(StandaloneStoreError::Io)?;
    serde_json::from_slice(&bytes)
        .map_err(|source| StandaloneStoreError::CorruptLease { id, source })
}

#[cfg(target_os = "linux")]
fn observe_process(pid: u32) -> ProcessObservation {
    let stat = match fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return if pid != std::process::id() && linux_proc_is_observable() {
                ProcessObservation::Missing
            } else {
                ProcessObservation::Unobservable
            };
        }
        Err(_) => return ProcessObservation::Unobservable,
    };
    parse_linux_process_start_marker(&stat)
        .map(|start_marker| ProcessObservation::Running { start_marker })
        .unwrap_or(ProcessObservation::Unobservable)
}

#[cfg(target_os = "linux")]
fn linux_proc_is_observable() -> bool {
    fs::read_to_string("/proc/self/stat")
        .ok()
        .and_then(|stat| parse_linux_process_start_marker(&stat))
        .is_some()
}

#[cfg(target_os = "linux")]
fn parse_linux_process_start_marker(stat: &str) -> Option<u64> {
    let (_, tail) = stat.rsplit_once(") ")?;
    tail.split_whitespace().nth(19)?.parse().ok()
}

#[cfg(not(target_os = "linux"))]
fn observe_process(pid: u32) -> ProcessObservation {
    if pid == std::process::id() {
        ProcessObservation::Running { start_marker: 0 }
    } else {
        ProcessObservation::Unobservable
    }
}

fn decode_worker_record(
    id: WorkerId,
    bytes: &[u8],
) -> Result<StandaloneWorkerRecord, StandaloneStoreError> {
    let decode = || -> Result<StandaloneWorkerRecord, serde_json::Error> {
        let mut snapshot: serde_json::Value = serde_json::from_slice(bytes)?;
        let object = snapshot.as_object_mut().ok_or_else(|| {
            serde_json::Error::io(io::Error::new(
                io::ErrorKind::InvalidData,
                "standalone Worker record must be an object",
            ))
        })?;
        // Frozen schema-1 adapter: the counter was not domain data. Preserve
        // every metadata field and use content comparison for future writes.
        if object
            .get("schema_version")
            .and_then(serde_json::Value::as_u64)
            == Some(1)
        {
            object.remove("revision");
            object.insert(
                "schema_version".to_string(),
                serde_json::json!(SCHEMA_VERSION),
            );
        }
        let persisted_manifest = object.remove("manifest").ok_or_else(|| {
            serde_json::Error::io(io::Error::new(
                io::ErrorKind::InvalidData,
                "standalone Worker record is missing manifest",
            ))
        })?;
        let manifest = manifest::read_persisted_worker_manifest_snapshot(persisted_manifest)?;
        object.insert("manifest".to_string(), serde_json::to_value(manifest)?);
        serde_json::from_value(snapshot)
    };
    decode().map_err(|source| StandaloneStoreError::CorruptRecord { id, source })
}

fn write_worker_record(
    writer: &mut impl Write,
    record: &StandaloneWorkerRecord,
) -> Result<(), StandaloneStoreError> {
    let mut snapshot = serde_json::to_value(record).map_err(StandaloneStoreError::Json)?;
    let object = snapshot.as_object_mut().ok_or_else(|| {
        StandaloneStoreError::Json(serde_json::Error::io(io::Error::new(
            io::ErrorKind::InvalidData,
            "standalone Worker record must be an object",
        )))
    })?;
    object.insert(
        "manifest".to_string(),
        manifest::write_persisted_worker_manifest_snapshot(&record.manifest)
            .map_err(StandaloneStoreError::Json)?,
    );
    serde_json::to_writer_pretty(writer, &snapshot).map_err(StandaloneStoreError::Json)
}

fn now_unix_ms() -> Result<u64, StandaloneStoreError> {
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| StandaloneStoreError::Clock)?;
    u64::try_from(duration.as_millis()).map_err(|_| StandaloneStoreError::Clock)
}

fn sync_directory(path: &Path) -> Result<(), StandaloneStoreError> {
    File::open(path)
        .and_then(|file| file.sync_all())
        .map_err(StandaloneStoreError::Io)
}

#[derive(Debug, Error)]
pub enum StandaloneStoreError {
    #[error("standalone state path is not a directory")]
    NotDirectory,
    #[error("standalone cwd is unavailable")]
    CwdUnavailable(#[source] io::Error),
    #[error("standalone cwd is not a directory")]
    CwdNotDirectory,
    #[error("standalone cwd identity no longer matches the persisted Worker")]
    CwdIdentityMismatch,
    #[error("standalone Worker {0} was not found")]
    WorkerNotFound(WorkerId),
    #[error("standalone Worker {0} has an incomplete metadata commit")]
    IncompleteCommit(WorkerId),
    #[error("standalone Worker {0} has invalid metadata")]
    InvalidRecord(WorkerId),
    #[error("standalone Worker {id} is unavailable: {reason}")]
    WorkspaceMemoryRetirement { id: WorkerId, reason: &'static str },
    #[error("standalone Worker {id} metadata is corrupt")]
    CorruptRecord {
        id: WorkerId,
        #[source]
        source: serde_json::Error,
    },
    #[error("standalone Worker {id} lease is corrupt")]
    CorruptLease {
        id: WorkerId,
        #[source]
        source: serde_json::Error,
    },
    #[error("standalone Worker {id} uses schema {found}, newer than supported schema {supported}")]
    NewerSchema {
        id: WorkerId,
        found: u32,
        supported: u32,
    },
    #[error("standalone Worker {0} is already active")]
    WorkerLeased(WorkerId),
    #[error("standalone Worker {0} lease liveness cannot be proven; recovery is rejected")]
    LeaseLivenessUnknown(WorkerId),
    #[error("standalone Worker {0} has a stale lease; explicit recovery is required")]
    StaleLease(WorkerId),
    #[error("standalone Worker lease ownership changed")]
    LeaseOwnershipLost,
    #[error("standalone Worker {0} must be stopped before deletion")]
    DeleteActive(WorkerId),
    #[error("Journal deletion handoff/retention is unconfirmed: {0}")]
    JournalRetention(String),
    #[error("standalone Worker {0} metadata changed since it was read")]
    MetadataChanged(WorkerId),
    #[error("system clock is before the Unix epoch or out of range")]
    Clock,
    #[error("standalone metadata serialization failed")]
    Json(#[source] serde_json::Error),
    #[error("standalone state I/O failed")]
    Io(#[source] io::Error),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_manifest() -> WorkerManifest {
        WorkerManifest::from_toml(
            r#"
[worker]
name = "standalone-test"

[model]
scheme = "anthropic"
model_id = "claude-sonnet-4-20250514"

[engine]

[[scope.allow]]
target = "/tmp"
permission = "write"
"#,
        )
        .unwrap()
    }

    #[test]
    fn standalone_record_roundtrip_uses_current_manifest_envelope() {
        let worker_id = "01a05782-d5dd-78f1-b9cd-ce37535bdb9d".parse().unwrap();
        let manifest = test_manifest();
        let record = StandaloneWorkerRecord {
            schema_version: SCHEMA_VERSION,
            worker_id,
            worker_name: manifest.worker.name.clone(),
            storage_key: "standalone-test".to_string(),
            cwd: StandaloneCwdIdentity {
                canonical_path: PathBuf::from("/tmp"),
                device: None,
                inode: None,
            },
            manifest,
            subject: None,
            active_session_id: "01a05782-d5dd-78f1-b9cd-ce37535bdb9e".parse().unwrap(),
            active_segment_id: None,
            status: StandaloneWorkerStatus::Stopped,
            created_at_unix_ms: 1,
            updated_at_unix_ms: 2,
            shutdown_reason: None,
        };
        let mut serialized = Vec::new();
        write_worker_record(&mut serialized, &record).unwrap();
        let decoded = decode_worker_record(worker_id, &serialized).unwrap();

        let mut persisted = Vec::new();
        write_worker_record(&mut persisted, &decoded).unwrap();
        let persisted: serde_json::Value = serde_json::from_slice(&persisted).unwrap();
        let current_manifest =
            manifest::write_persisted_worker_manifest_snapshot(&decoded.manifest).unwrap();
        assert_eq!(
            persisted["manifest"]["schema_version"],
            current_manifest["schema_version"]
        );
        assert_eq!(persisted["manifest"], current_manifest);
    }

    #[test]
    fn lease_verification_is_read_only_and_rejects_replacement_or_changed_process_identity() {
        let root = tempfile::tempdir().unwrap();
        let store = StandaloneWorkerStore::open(root.path().join("workers")).unwrap();
        let allocation = store
            .allocate(root.path(), StaleLeasePolicy::Reject)
            .unwrap();
        let lease = allocation.lease();
        let original = fs::read(&lease.path).unwrap();
        assert_eq!(lease.verify_current_id().unwrap(), lease.lease_id);
        assert_eq!(fs::read(&lease.path).unwrap(), original);

        let mut record: LeaseRecord = serde_json::from_slice(&original).unwrap();
        record.lease_id = Uuid::now_v7();
        let successor = serde_json::to_vec(&record).unwrap();
        fs::write(&lease.path, &successor).unwrap();
        assert!(matches!(
            lease.verify_current_id(),
            Err(StandaloneStoreError::LeaseOwnershipLost)
        ));
        assert_eq!(fs::read(&lease.path).unwrap(), successor);

        record.lease_id = lease.lease_id;
        record.pid = std::process::id().wrapping_add(1);
        fs::write(&lease.path, serde_json::to_vec(&record).unwrap()).unwrap();
        assert!(matches!(
            lease.verify_current_id(),
            Err(StandaloneStoreError::LeaseOwnershipLost)
        ));
        record.pid = std::process::id();
        record.process_start_marker = record
            .process_start_marker
            .map(|marker| marker.wrapping_add(1));
        fs::write(&lease.path, serde_json::to_vec(&record).unwrap()).unwrap();
        assert!(matches!(
            lease.verify_current_id(),
            Err(StandaloneStoreError::LeaseOwnershipLost)
        ));
        fs::write(&lease.path, original).unwrap();
        assert_eq!(lease.verify_current_id().unwrap(), lease.lease_id);
    }

    #[test]
    fn metadata_write_compares_observed_content_even_with_equal_timestamps() {
        let root = tempfile::tempdir().unwrap();
        let store = StandaloneWorkerStore::open(root.path().join("workers")).unwrap();
        let allocation = store
            .allocate(root.path(), StaleLeasePolicy::Reject)
            .unwrap();
        let record = store
            .commit_created(
                &allocation,
                test_manifest(),
                "metadata-test".into(),
                session_store::new_session_id(),
                None,
            )
            .unwrap();
        // Simulate another committed pointer change in the same clock tick.
        let mut changed = record.clone();
        changed.active_session_id = session_store::new_session_id();
        store.commit_record(Some(&record), &changed).unwrap();
        assert!(matches!(
            store.mark_stopped(
                &record,
                record.active_session_id,
                None,
                StandaloneShutdownReason::UserExit
            ),
            Err(StandaloneStoreError::MetadataChanged(_))
        ));
        assert_eq!(
            store.load(record.worker_id).unwrap().active_session_id,
            changed.active_session_id
        );
        assert!(
            !store
                .worker_dir(record.worker_id)
                .join(COMMIT_MARKER)
                .exists()
        );
        let stopped = store
            .mark_stopped(
                &changed,
                changed.active_session_id,
                None,
                StandaloneShutdownReason::UserExit,
            )
            .unwrap();
        assert_eq!(stopped.status, StandaloneWorkerStatus::Stopped);
    }

    #[test]
    fn schema_one_metadata_preserves_content_without_an_update_counter() {
        let root = tempfile::tempdir().unwrap();
        let store = StandaloneWorkerStore::open(root.path().join("workers")).unwrap();
        let allocation = store
            .allocate(root.path(), StaleLeasePolicy::Reject)
            .unwrap();
        let record = store
            .commit_created_connected(
                &allocation,
                test_manifest(),
                "migration-test".into(),
                session_store::new_session_id(),
                None,
                Some(crate::subjektiv::StandaloneSubjectBinding {
                    scope_id: "local-scope".into(),
                    subject_id: "local-subject".into(),
                }),
            )
            .unwrap();
        let record = store
            .mark_stopped(
                &record,
                record.active_session_id,
                Some(session_store::new_segment_id()),
                StandaloneShutdownReason::UserExit,
            )
            .unwrap();
        let mut persisted = Vec::new();
        write_worker_record(&mut persisted, &record).unwrap();
        let mut legacy: serde_json::Value = serde_json::from_slice(&persisted).unwrap();
        legacy["schema_version"] = serde_json::json!(1);
        legacy["revision"] = serde_json::json!(42);
        let legacy_bytes = serde_json::to_vec(&legacy).unwrap();
        fs::write(
            store.worker_dir(record.worker_id).join(RECORD_FILE),
            &legacy_bytes,
        )
        .unwrap();
        let migrated = store.load(record.worker_id).unwrap();
        assert_eq!(
            serde_json::to_value(&migrated).unwrap(),
            serde_json::to_value(&record).unwrap()
        );
        let mut encoded = Vec::new();
        write_worker_record(&mut encoded, &migrated).unwrap();
        let saved: serde_json::Value = serde_json::from_slice(&encoded).unwrap();
        assert!(saved.get("revision").is_none());
        assert_eq!(saved["schema_version"], SCHEMA_VERSION);
        let resumed = store
            .update_active_pointer(
                &migrated,
                migrated.active_session_id,
                migrated.active_segment_id,
            )
            .unwrap();
        let disk: serde_json::Value = serde_json::from_slice(
            &fs::read(store.worker_dir(record.worker_id).join(RECORD_FILE)).unwrap(),
        )
        .unwrap();
        assert!(disk.get("revision").is_none());
        assert_eq!(disk["schema_version"], SCHEMA_VERSION);
        assert_eq!(resumed.subject, record.subject);
        assert_eq!(resumed.active_segment_id, record.active_segment_id);
    }

    #[test]
    fn lease_liveness_requires_positive_live_or_stale_evidence() {
        assert_eq!(
            classify_lease_liveness(Some(41), ProcessObservation::Running { start_marker: 41 }),
            LeaseLiveness::Live
        );
        assert_eq!(
            classify_lease_liveness(Some(41), ProcessObservation::Running { start_marker: 42 }),
            LeaseLiveness::Stale
        );
        assert_eq!(
            classify_lease_liveness(Some(41), ProcessObservation::Missing),
            LeaseLiveness::Stale
        );
        assert_eq!(
            classify_lease_liveness(None, ProcessObservation::Running { start_marker: 41 }),
            LeaseLiveness::Unknown
        );
        assert_eq!(
            classify_lease_liveness(Some(41), ProcessObservation::Unobservable),
            LeaseLiveness::Unknown
        );
        assert_eq!(
            classify_lease_liveness(None, ProcessObservation::Unobservable),
            LeaseLiveness::Unknown
        );
    }
}
