//! Stores current Worker restoration data separately from Session history.
//!
//! [`WorkerAggregateStore`] handles metadata for one Runtime-selected Worker.
//! The active Segment, resolved manifest, and child/peer visibility are current
//! state, separate from state replayed from past conversation. Session model input
//! is restored from Segment-log initial history and appended records.
//!
//! Active-reference compare-and-swap replaces only a matching source Segment.
//! Updates preserve unrelated metadata and prevent stale compaction results from
//! overwriting newer references. Callers coordinate switching with append targets
//! and allocation.
//!
//! Child delegation/reclamation state is current restoration data; model-facing
//! child notifications are recorded separately in Session history. Peer registration
//! includes no delegated scope. Stored socket/callback locations are last-known
//! execution data, not proof of liveness.

use crate::{SegmentId, SessionId};
use error_contract::{DecodeFailure, WireDetails};
use protocol::startup_failure::StoredStartupFailureAttachment;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};

fn metadata_lock(path: &Path) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Weak<Mutex<()>>>>> = OnceLock::new();
    let mut locks = LOCKS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .expect("metadata lock registry poisoned");
    if let Some(lock) = locks.get(path).and_then(Weak::upgrade) {
        return lock;
    }
    let lock = Arc::new(Mutex::new(()));
    locks.insert(path.to_path_buf(), Arc::downgrade(&lock));
    lock
}

/// Errors from Worker metadata persistence.
#[derive(Debug, thiserror::Error)]
pub enum WorkerStoreError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("serialization error: {0}")]
    Serde(#[from] serde_json::Error),

    #[error("invalid worker name: {0}")]
    InvalidWorkerName(String),
}

/// Active Session/Segment pointer for a Worker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerActiveSegmentRef {
    pub session_id: SessionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub segment_id: Option<SegmentId>,
}

impl WorkerActiveSegmentRef {
    /// Create a reference whose active Segment is not known yet.
    pub fn pending_segment(session_id: SessionId) -> Self {
        Self {
            session_id,
            segment_id: None,
        }
    }

    /// Create a fully resolved active Session/Segment reference.
    pub fn active_segment(session_id: SessionId, segment_id: SegmentId) -> Self {
        Self {
            session_id,
            segment_id: Some(segment_id),
        }
    }
}

/// One delegated scope rule for a spawned child, kept local to avoid depending
/// on manifest scope types in durable Worker state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerSpawnedScopeRule {
    pub target: PathBuf,
    pub permission: String,
    pub recursive: bool,
    #[serde(default)]
    pub symlink_policy: protocol::SymlinkPolicy,
}

/// One child Worker spawned by this Worker and persisted with the spawner's
/// name-keyed Worker state. Runtime paths are last-known hints only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerSpawnedChild {
    pub worker_name: String,
    pub socket_path: PathBuf,
    pub scope_delegated: Vec<WorkerSpawnedScopeRule>,
    pub callback_address: PathBuf,
}

/// One child delegation that has been reclaimed. Kept as durable audit state so
/// restore can distinguish outstanding delegated scope from already-reclaimed
/// child state without consulting session logs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerReclaimedChild {
    pub worker_name: String,
    pub scope_delegated: Vec<WorkerSpawnedScopeRule>,
}

/// One peer Worker made visible by an explicit peer handshake.
///
/// Peer visibility is intentionally separate from spawned-child delegation: it
/// does not carry filesystem scope, callback ownership, output cursors, or
/// lifecycle-notification authority.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerPeer {
    pub worker_name: String,
}

/// Durable completion state for the Host-owned Subjektiv Session attribution
/// lifecycle. The Host writes `OutcomeUnknown` before sending the request, so a
/// process interruption or lost response remains explicitly recoverable by the
/// next Worker create/restore lifecycle instead of leaking into ordinary Runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum SubjektivSessionAttributionState {
    /// A lifecycle-created Session sent a create-if-missing request but the
    /// Host could not determine whether the Backend committed it.
    OutcomeUnknown {
        session_id: SessionId,
        diagnostic: String,
    },
    /// A legacy restored Session has no local lifecycle evidence. Recovery may
    /// verify an immutable Backend record but must never create one from current
    /// ownership.
    LegacyUnknown {
        session_id: SessionId,
        diagnostic: String,
    },
    Failed {
        session_id: SessionId,
        diagnostic: String,
    },
    Confirmed {
        session_id: SessionId,
        subject_id: String,
    },
}

impl SubjektivSessionAttributionState {
    pub fn session_id(&self) -> SessionId {
        match self {
            Self::OutcomeUnknown { session_id, .. }
            | Self::LegacyUnknown { session_id, .. }
            | Self::Failed { session_id, .. }
            | Self::Confirmed { session_id, .. } => *session_id,
        }
    }
}

/// Persistent metadata for a Worker name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerMetadata {
    pub worker_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active: Option<WorkerActiveSegmentRef>,
    /// Legacy local path hint retained for host/runtime compatibility. It is not
    /// Worker workspace identity or authority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_root: Option<PathBuf>,
    /// Path-free workspace identity supplied by the host/runtime boundary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub spawned_children: Vec<WorkerSpawnedChild>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reclaimed_children: Vec<WorkerReclaimedChild>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub peers: Vec<WorkerPeer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_manifest_snapshot: Option<serde_json::Value>,
    /// Host-owned completion evidence for Session-to-Subject attribution. Its
    /// absence is also the legacy representation and never grants visibility.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subjektiv_session_attribution: Option<SubjektivSessionAttributionState>,
    /// Projected startup cause bound to its Session and ownership observation.
    /// Pointer/ownership changes retain this evidence, but the read accessor
    /// rejects a stale binding before decoding. This is not execution state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub startup_failure: Option<SessionStartupFailure>,
}

/// Opaque cause and the exact local binding under which it was saved.
///
/// Only the CAS save path constructs this binding from its matched expectation.
/// Attribution is fingerprinted rather than copied: its existing diagnostics may
/// contain credentials or private paths and must not enter this new attachment.
/// The fingerprint is an equality fence, not encryption or ownership authority.
/// Deserialization merely restores evidence, not current ownership or authority;
/// consumers read it through `WorkerMetadata::decode_startup_failure`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SessionStartupFailure {
    Bound(StartupFailureBinding),
    /// Malformed or future binding representations remain alongside lifecycle metadata.
    Undecodable(serde_json::Value),
}

impl std::fmt::Debug for SessionStartupFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionStartupFailure")
            .finish_non_exhaustive()
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartupFailureBinding {
    version: u16,
    worker_name: String,
    session_id: SessionId,
    workspace_id: Option<String>,
    attribution_fingerprint: [u8; 32],
    attachment: StoredStartupFailureAttachment,
}

// The compact JSON serialization of this typed Option is the fingerprint input:
// None is `null`; Some retains every enum field in its declared Serialize order.
// There are no maps whose iteration order could vary. Changing that representation
// requires a new binding version. Version 1 uses SHA-256 over precisely these bytes.
// This enum and SessionId serialize infallibly
// to JSON; no caller-controlled Serialize implementation participates here.
fn attribution_fingerprint(attribution: &Option<SubjektivSessionAttributionState>) -> [u8; 32] {
    let encoded = serde_json::to_vec(attribution).expect("typed attribution serializes to JSON");
    Sha256::digest(encoded).into()
}

impl SessionStartupFailure {
    fn from_expected(
        expected: &StartupFailureExpectation,
        attachment: &StoredStartupFailureAttachment,
    ) -> Self {
        Self::Bound(StartupFailureBinding {
            version: 1,
            worker_name: expected.worker_name.clone(),
            session_id: expected.session_id,
            workspace_id: expected.workspace_id.clone(),
            attribution_fingerprint: attribution_fingerprint(&expected.attribution),
            attachment: attachment.clone(),
        })
    }
}

impl StartupFailureBinding {
    fn binding_mismatch(&self, metadata: &WorkerMetadata) -> Option<StartupFailureBindingMismatch> {
        let mismatch = StartupFailureBindingMismatch {
            worker_name: self.worker_name != metadata.worker_name,
            session_id: Some(self.session_id)
                != metadata.active.as_ref().map(|active| active.session_id),
            workspace_id: self.workspace_id != metadata.workspace_id,
            attribution: self.attribution_fingerprint
                != attribution_fingerprint(&metadata.subjektiv_session_attribution),
        };
        (mismatch.worker_name
            || mismatch.session_id
            || mismatch.workspace_id
            || mismatch.attribution)
            .then_some(mismatch)
    }
}

/// Each `true` field identifies a binding that differs from current metadata.
/// Values and legacy diagnostic text are not copied into the diagnosis.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StartupFailureBindingMismatch {
    pub worker_name: bool,
    /// Also true when there is no longer an active Session.
    pub session_id: bool,
    pub workspace_id: bool,
    pub attribution: bool,
}

/// A current binding must match before the consumer's typed codec runs.
/// `Present` is only cause evidence, never execution or retry authorization.
pub enum StartupFailureRead<D> {
    Missing,
    /// Binding encoding is versioned independently of the domain error envelope.
    UnsupportedBindingVersion(u16),
    CorruptBinding,
    /// Retained cause belongs to a different Session/ownership observation.
    /// No cause decoding is attempted, even for unknown or corrupt attachments.
    Mismatch(StartupFailureBindingMismatch),
    /// Known, unsupported and corrupt causes remain distinct in the codec.
    Present(DecodeFailure<D>),
}

/// The observed ownership and cause values for one startup-cause write.
///
/// Segment movement within the same Session does not invalidate this expectation.
/// Attribution is compared in full, including legacy diagnostics, never inferred
/// from those diagnostics. The existing cause comparison includes its entire saved
/// binding, not just attachment bytes. A cause write changes neither attribution
/// nor ownership; it builds the new binding from this matched expectation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartupFailureExpectation {
    pub worker_name: String,
    pub workspace_id: Option<String>,
    pub session_id: SessionId,
    pub attribution: Option<SubjektivSessionAttributionState>,
    pub startup_failure: Option<SessionStartupFailure>,
}

impl StartupFailureExpectation {
    /// Capture an expectation only when metadata identifies an active Session.
    pub fn from_metadata(metadata: &WorkerMetadata) -> Option<Self> {
        Some(Self {
            worker_name: metadata.worker_name.clone(),
            workspace_id: metadata.workspace_id.clone(),
            session_id: metadata.active.as_ref()?.session_id,
            attribution: metadata.subjektiv_session_attribution.clone(),
            startup_failure: metadata.startup_failure.clone(),
        })
    }

    /// Compare the complete observation without adopting newer ownership or causes.
    pub fn matches(&self, metadata: &WorkerMetadata) -> bool {
        metadata.worker_name == self.worker_name
            && metadata.workspace_id == self.workspace_id
            && metadata.active.as_ref().map(|active| active.session_id) == Some(self.session_id)
            && metadata.subjektiv_session_attribution == self.attribution
            && metadata.startup_failure == self.startup_failure
    }
}

/// Local persistence evidence, never a replacement for the received startup cause.
#[derive(Debug)]
pub enum StartupFailureSaveResult {
    /// The attachment and containing directory were synced successfully.
    Persisted,
    /// The observed Session, ownership, attribution, or cause no longer matches.
    /// No write was attempted. Missing metadata is also a conflict, not creation.
    Conflict,
    /// This attempt did not publish metadata. The caller still owns its cause.
    NotSaved(WorkerStoreError),
    /// Publication may have happened; reconcile retained metadata before retrying.
    /// For the filesystem stores this means rename succeeded but directory sync failed.
    OutcomeUnknown(WorkerStoreError),
}

impl WorkerMetadata {
    /// Create Worker metadata for `worker_name`.
    pub fn new(worker_name: impl Into<String>, active: Option<WorkerActiveSegmentRef>) -> Self {
        Self {
            worker_name: worker_name.into(),
            active,
            workspace_root: None,
            workspace_id: None,
            spawned_children: Vec::new(),
            reclaimed_children: Vec::new(),
            peers: Vec::new(),
            resolved_manifest_snapshot: None,
            subjektiv_session_attribution: None,
            startup_failure: None,
        }
    }

    /// Absence is legacy/missing evidence, not a cause inferred from diagnostics.
    /// A retained cause whose Session or ownership observation no longer matches
    /// yields `Mismatch`, never `Missing` or a decoded cause for the new owner.
    /// Segment movement within the same Session does not invalidate the binding.
    /// Matched attachments use only the consumer's typed codec, preserving known,
    /// unsupported and corrupt results. No result authorizes execution or retry.
    pub fn decode_startup_failure<D: WireDetails>(&self) -> StartupFailureRead<D> {
        let Some(failure) = &self.startup_failure else {
            return StartupFailureRead::Missing;
        };
        #[derive(Deserialize)]
        struct BindingVersion {
            version: u16,
        }
        let failure = match failure {
            SessionStartupFailure::Bound(binding) if binding.version == 1 => binding,
            SessionStartupFailure::Bound(binding) => {
                return StartupFailureRead::UnsupportedBindingVersion(binding.version);
            }
            SessionStartupFailure::Undecodable(raw) => {
                return match serde_json::from_value::<BindingVersion>(raw.clone()) {
                    Ok(header) if header.version != 1 => {
                        StartupFailureRead::UnsupportedBindingVersion(header.version)
                    }
                    _ => StartupFailureRead::CorruptBinding,
                };
            }
        };
        if let Some(mismatch) = failure.binding_mismatch(self) {
            return StartupFailureRead::Mismatch(mismatch);
        }
        StartupFailureRead::Present(failure.attachment.decode())
    }

    pub fn with_workspace_root(mut self, workspace_root: PathBuf) -> Self {
        self.workspace_root = Some(workspace_root);
        self
    }

    pub fn with_workspace_id(mut self, workspace_id: impl Into<String>) -> Self {
        self.workspace_id = Some(workspace_id.into());
        self
    }
}

/// Sync persistence backend for Worker metadata.
pub trait WorkerMetadataStore: Send + Sync {
    /// Create or replace metadata for its `worker_name` key.
    fn write(&self, metadata: &WorkerMetadata) -> Result<(), WorkerStoreError>;

    /// Read metadata by Worker name. Returns `None` when no metadata exists.
    fn read_by_name(&self, worker_name: &str) -> Result<Option<WorkerMetadata>, WorkerStoreError>;

    /// List persisted Worker metadata keys.
    fn list_names(&self) -> Result<Vec<String>, WorkerStoreError>;

    /// Return the metadata root directory when this backend is path-backed.
    fn root_dir(&self) -> Option<PathBuf> {
        None
    }

    /// Delete metadata by Worker name. Missing metadata is a successful no-op.
    fn delete_by_name(&self, worker_name: &str) -> Result<(), WorkerStoreError>;

    /// Merge an update into one Worker's metadata, preserving unrelated fields.
    fn update_by_name<F>(
        &self,
        worker_name: &str,
        update: F,
    ) -> Result<WorkerMetadata, WorkerStoreError>
    where
        F: FnOnce(&mut WorkerMetadata),
    {
        let mut metadata = self
            .read_by_name(worker_name)?
            .unwrap_or_else(|| WorkerMetadata::new(worker_name, None));
        update(&mut metadata);
        metadata.worker_name = worker_name.to_string();
        self.write(&metadata)?;
        Ok(metadata)
    }

    /// Compare and swap the active Segment pointer while preserving unrelated metadata.
    /// Returns `false` without mutation when the durable pointer no longer matches.
    fn compare_and_swap_active(
        &self,
        worker_name: &str,
        expected: &WorkerActiveSegmentRef,
        replacement: WorkerActiveSegmentRef,
    ) -> Result<bool, WorkerStoreError> {
        let mut matched = false;
        self.update_by_name(worker_name, |metadata| {
            if metadata.active.as_ref() == Some(expected) {
                metadata.active = Some(replacement);
                matched = true;
            }
        })?;
        Ok(matched)
    }

    /// Persist a received cause only against the exact observed Session and owner.
    ///
    /// Implementations must serialize this comparison and publication with their
    /// other read/modify/write operations. The filesystem stores use the same
    /// process-local mutex as `update_by_name`; this is not a cross-process lock.
    /// Uncoordinated direct writes are outside that guarantee. A default backend
    /// refuses rather than offering a non-atomic read/write approximation.
    /// The borrowed attachment is never consumed or changed on any result.
    fn compare_and_swap_startup_failure(
        &self,
        _expected: &StartupFailureExpectation,
        _failure: &StoredStartupFailureAttachment,
    ) -> StartupFailureSaveResult {
        StartupFailureSaveResult::NotSaved(WorkerStoreError::Io(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "atomic startup failure persistence is unsupported by this backend",
        )))
    }

    /// Set the active pointer while preserving spawned children, workspace ownership, and manifest snapshot.
    fn set_active(
        &self,
        worker_name: &str,
        active: Option<WorkerActiveSegmentRef>,
        resolved_manifest_snapshot: Option<serde_json::Value>,
    ) -> Result<WorkerMetadata, WorkerStoreError> {
        self.set_active_with_workspace_root(worker_name, active, resolved_manifest_snapshot, None)
    }

    /// Set the active pointer and workspace ownership while preserving unrelated fields.
    fn set_active_with_workspace_context(
        &self,
        worker_name: &str,
        active: Option<WorkerActiveSegmentRef>,
        resolved_manifest_snapshot: Option<serde_json::Value>,
        workspace_id: Option<String>,
        workspace_root: Option<PathBuf>,
    ) -> Result<WorkerMetadata, WorkerStoreError> {
        self.update_by_name(worker_name, |metadata| {
            metadata.active = active;
            metadata.resolved_manifest_snapshot = resolved_manifest_snapshot;
            if let Some(workspace_id) = workspace_id {
                metadata.workspace_id = Some(workspace_id);
            }
            if let Some(workspace_root) = workspace_root {
                metadata.workspace_root = Some(workspace_root);
            }
        })
    }

    /// Set the active pointer and path-free workspace identity while preserving unrelated fields.
    fn set_active_with_workspace_id(
        &self,
        worker_name: &str,
        active: Option<WorkerActiveSegmentRef>,
        resolved_manifest_snapshot: Option<serde_json::Value>,
        workspace_id: Option<String>,
    ) -> Result<WorkerMetadata, WorkerStoreError> {
        self.update_by_name(worker_name, |metadata| {
            metadata.active = active;
            metadata.resolved_manifest_snapshot = resolved_manifest_snapshot;
            if let Some(workspace_id) = workspace_id {
                metadata.workspace_id = Some(workspace_id);
            }
        })
    }

    /// Set the active pointer and legacy local workspace-root hint while preserving unrelated fields.
    fn set_active_with_workspace_root(
        &self,
        worker_name: &str,
        active: Option<WorkerActiveSegmentRef>,
        resolved_manifest_snapshot: Option<serde_json::Value>,
        workspace_root: Option<PathBuf>,
    ) -> Result<WorkerMetadata, WorkerStoreError> {
        self.update_by_name(worker_name, |metadata| {
            metadata.active = active;
            metadata.resolved_manifest_snapshot = resolved_manifest_snapshot;
            if let Some(workspace_root) = workspace_root {
                metadata.workspace_root = Some(workspace_root);
            }
        })
    }

    /// Set spawned-child registry state while preserving active pointer and manifest snapshot.
    fn set_spawned_children(
        &self,
        worker_name: &str,
        children: Vec<WorkerSpawnedChild>,
    ) -> Result<WorkerMetadata, WorkerStoreError> {
        self.update_by_name(worker_name, |metadata| {
            metadata.spawned_children = children;
        })
    }

    /// Set peer visibility state while preserving active pointer, child state,
    /// and manifest snapshot.
    fn set_peers(
        &self,
        worker_name: &str,
        peers: Vec<WorkerPeer>,
    ) -> Result<WorkerMetadata, WorkerStoreError> {
        self.update_by_name(worker_name, |metadata| {
            metadata.peers = peers;
        })
    }

    /// Add one peer if absent while preserving every other metadata field.
    fn add_peer(
        &self,
        worker_name: &str,
        peer_name: &str,
    ) -> Result<WorkerMetadata, WorkerStoreError> {
        self.update_by_name(worker_name, |metadata| {
            if !metadata
                .peers
                .iter()
                .any(|peer| peer.worker_name == peer_name)
            {
                metadata.peers.push(WorkerPeer {
                    worker_name: peer_name.to_string(),
                });
                metadata
                    .peers
                    .sort_by(|a, b| a.worker_name.cmp(&b.worker_name));
            }
        })
    }

    /// Remove one peer while preserving every other metadata field.
    fn remove_peer(
        &self,
        worker_name: &str,
        peer_name: &str,
    ) -> Result<WorkerMetadata, WorkerStoreError> {
        self.update_by_name(worker_name, |metadata| {
            metadata.peers.retain(|peer| peer.worker_name != peer_name);
        })
    }

    /// Remove reclaimed child delegations from the outstanding set and record
    /// them in durable reclaim history.
    fn reclaim_spawned_children(
        &self,
        worker_name: &str,
        reclaimed: Vec<WorkerReclaimedChild>,
    ) -> Result<WorkerMetadata, WorkerStoreError> {
        self.update_by_name(worker_name, |metadata| {
            for reclaimed_child in &reclaimed {
                metadata
                    .spawned_children
                    .retain(|child| child.worker_name != reclaimed_child.worker_name);
            }
            metadata.reclaimed_children.extend(reclaimed);
        })
    }
}

/// Whether an atomic metadata replacement reached its publication point.
struct MetadataWriteFailure {
    published: bool,
    error: WorkerStoreError,
}

fn write_metadata_atomically(
    metadata: &WorkerMetadata,
    path: &Path,
) -> Result<(), MetadataWriteFailure> {
    write_metadata_with_directory_sync(metadata, path, |parent| {
        std::fs::File::open(parent)?.sync_all()
    })
}

// Keep the directory durability boundary explicit: a failure here follows rename,
// unlike failures writing/syncing the temporary file. Tests replace only this IO
// boundary, retaining the real serialization, temporary file and rename path.
fn write_metadata_with_directory_sync(
    metadata: &WorkerMetadata,
    path: &Path,
    sync_directory: impl FnOnce(&Path) -> std::io::Result<()>,
) -> Result<(), MetadataWriteFailure> {
    let mut published = false;
    let mut temp = None;
    let result = (|| -> Result<(), WorkerStoreError> {
        use std::io::Write;
        let mut content = serde_json::to_vec_pretty(metadata)?;
        content.push(b'\n');
        let parent = path.parent().expect("metadata path has parent");
        fs::create_dir_all(parent)?;
        let temporary_path = parent.join(format!(
            ".metadata.json.tmp-{}-{}",
            std::process::id(),
            uuid::Uuid::now_v7()
        ));
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary_path)?;
        temp = Some(temporary_path.clone());
        file.write_all(&content)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary_path, path)?;
        published = true;
        sync_directory(parent)?;
        Ok(())
    })();
    if result.is_err() {
        if let Some(temp) = temp {
            let _ = fs::remove_file(temp);
        }
    }
    result.map_err(|error| MetadataWriteFailure { published, error })
}

fn save_startup_failure_locked<S: WorkerMetadataStore>(
    store: &S,
    update_lock: &Mutex<()>,
    expected: &StartupFailureExpectation,
    failure: &StoredStartupFailureAttachment,
    publish: impl FnOnce(&WorkerMetadata) -> Result<(), MetadataWriteFailure>,
) -> StartupFailureSaveResult {
    let _guard = update_lock.lock().expect("metadata update lock poisoned");
    let mut metadata = match store.read_by_name(&expected.worker_name) {
        Ok(Some(metadata)) if expected.matches(&metadata) => metadata,
        Ok(_) => return StartupFailureSaveResult::Conflict,
        Err(error) => return StartupFailureSaveResult::NotSaved(error),
    };
    metadata.startup_failure = Some(SessionStartupFailure::from_expected(expected, failure));
    match publish(&metadata) {
        Ok(()) => StartupFailureSaveResult::Persisted,
        Err(MetadataWriteFailure {
            published: false,
            error,
        }) => StartupFailureSaveResult::NotSaved(error),
        Err(MetadataWriteFailure {
            published: true,
            error,
        }) => StartupFailureSaveResult::OutcomeUnknown(error),
    }
}

/// Metadata store for one canonical Worker aggregate.
///
/// The Worker key is fixed by Runtime authority and metadata lives directly at
/// `<worker-aggregate>/metadata.json`. This store cannot address another
/// Worker's global metadata root.
#[derive(Clone)]
pub struct WorkerAggregateStore {
    root: PathBuf,
    worker_name: String,
    update_lock: Arc<Mutex<()>>,
}

impl WorkerAggregateStore {
    pub fn new(
        root: impl Into<PathBuf>,
        worker_name: impl Into<String>,
    ) -> Result<Self, WorkerStoreError> {
        let root = root.into();
        let worker_name = worker_name.into();
        validate_worker_name(&worker_name)?;
        fs::create_dir_all(&root)?;
        Ok(Self {
            update_lock: metadata_lock(&root),
            root,
            worker_name,
        })
    }

    /// Open an existing aggregate without creating or rewriting retained files.
    pub fn open_read_only(
        root: impl Into<PathBuf>,
        worker_name: impl Into<String>,
    ) -> Result<Self, WorkerStoreError> {
        let root = root.into();
        let worker_name = worker_name.into();
        validate_worker_name(&worker_name)?;
        if !root.is_dir() {
            return Err(WorkerStoreError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "worker aggregate is not retained",
            )));
        }
        Ok(Self {
            update_lock: metadata_lock(&root),
            root,
            worker_name,
        })
    }

    pub fn read_read_only(&self) -> Result<Option<WorkerMetadata>, WorkerStoreError> {
        let content = match crate::read_without_atime(&self.metadata_path()) {
            Ok(content) => content,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let metadata: WorkerMetadata = serde_json::from_slice(&content)?;
        if metadata.worker_name != self.worker_name {
            return Err(WorkerStoreError::InvalidWorkerName(format!(
                "aggregate identity mismatch: expected `{}`, found `{}`",
                self.worker_name, metadata.worker_name
            )));
        }
        Ok(Some(metadata))
    }

    fn validate_name(&self, worker_name: &str) -> Result<(), WorkerStoreError> {
        validate_worker_name(worker_name)?;
        if worker_name == self.worker_name {
            Ok(())
        } else {
            Err(WorkerStoreError::InvalidWorkerName(format!(
                "aggregate owns `{}`; requested `{worker_name}`",
                self.worker_name
            )))
        }
    }

    fn metadata_path(&self) -> PathBuf {
        self.root.join("metadata.json")
    }
}

impl WorkerMetadataStore for WorkerAggregateStore {
    fn write(&self, metadata: &WorkerMetadata) -> Result<(), WorkerStoreError> {
        self.validate_name(&metadata.worker_name)?;
        write_metadata_atomically(metadata, &self.metadata_path()).map_err(|failure| failure.error)
    }

    fn read_by_name(&self, worker_name: &str) -> Result<Option<WorkerMetadata>, WorkerStoreError> {
        self.validate_name(worker_name)?;
        let content = match fs::read(self.metadata_path()) {
            Ok(content) => content,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let metadata: WorkerMetadata = serde_json::from_slice(&content)?;
        if metadata.worker_name != self.worker_name {
            return Err(WorkerStoreError::InvalidWorkerName(format!(
                "aggregate identity mismatch: expected `{}`, found `{}`",
                self.worker_name, metadata.worker_name
            )));
        }
        Ok(Some(metadata))
    }

    fn update_by_name<F>(
        &self,
        worker_name: &str,
        update: F,
    ) -> Result<WorkerMetadata, WorkerStoreError>
    where
        F: FnOnce(&mut WorkerMetadata),
    {
        let _guard = self
            .update_lock
            .lock()
            .expect("metadata update lock poisoned");
        let mut metadata = self
            .read_by_name(worker_name)?
            .unwrap_or_else(|| WorkerMetadata::new(worker_name, None));
        update(&mut metadata);
        self.write(&metadata)?;
        Ok(metadata)
    }

    fn compare_and_swap_startup_failure(
        &self,
        expected: &StartupFailureExpectation,
        failure: &StoredStartupFailureAttachment,
    ) -> StartupFailureSaveResult {
        save_startup_failure_locked(self, &self.update_lock, expected, failure, |metadata| {
            write_metadata_atomically(metadata, &self.metadata_path())
        })
    }

    fn compare_and_swap_active(
        &self,
        worker_name: &str,
        expected: &WorkerActiveSegmentRef,
        replacement: WorkerActiveSegmentRef,
    ) -> Result<bool, WorkerStoreError> {
        let _guard = self
            .update_lock
            .lock()
            .expect("metadata update lock poisoned");
        let Some(mut metadata) = self.read_by_name(worker_name)? else {
            return Ok(false);
        };
        if metadata.active.as_ref() != Some(expected) {
            return Ok(false);
        }
        metadata.active = Some(replacement);
        self.write(&metadata)?;
        Ok(true)
    }

    fn list_names(&self) -> Result<Vec<String>, WorkerStoreError> {
        Ok(if self.metadata_path().is_file() {
            vec![self.worker_name.clone()]
        } else {
            Vec::new()
        })
    }

    fn root_dir(&self) -> Option<PathBuf> {
        Some(self.root.clone())
    }

    fn delete_by_name(&self, worker_name: &str) -> Result<(), WorkerStoreError> {
        self.validate_name(worker_name)?;
        match fs::remove_file(self.metadata_path()) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }
}

/// Filesystem-backed Worker metadata store.
#[derive(Clone)]
pub struct FsWorkerStore {
    root: PathBuf,
    update_lock: Arc<Mutex<()>>,
}

impl FsWorkerStore {
    /// Create a store rooted at the Worker-state directory, usually `{data_dir}/workers`.
    pub fn new(root: impl Into<PathBuf>) -> Result<Self, WorkerStoreError> {
        let root = root.into();
        fs::create_dir_all(&root)?;
        Ok(Self {
            update_lock: metadata_lock(&root),
            root,
        })
    }

    fn worker_dir(&self, worker_name: &str) -> Result<PathBuf, WorkerStoreError> {
        validate_worker_name(worker_name)?;
        Ok(self.root.join(worker_name))
    }

    fn metadata_path(&self, worker_name: &str) -> Result<PathBuf, WorkerStoreError> {
        Ok(self.worker_dir(worker_name)?.join("metadata.json"))
    }
}

impl WorkerMetadataStore for FsWorkerStore {
    fn write(&self, metadata: &WorkerMetadata) -> Result<(), WorkerStoreError> {
        let path = self.metadata_path(&metadata.worker_name)?;
        write_metadata_atomically(metadata, &path).map_err(|failure| failure.error)
    }

    fn read_by_name(&self, worker_name: &str) -> Result<Option<WorkerMetadata>, WorkerStoreError> {
        let path = self.metadata_path(worker_name)?;
        let content = match fs::read_to_string(path) {
            Ok(content) => content,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(WorkerStoreError::Io(err)),
        };
        Ok(Some(serde_json::from_str(&content)?))
    }

    fn update_by_name<F>(
        &self,
        worker_name: &str,
        update: F,
    ) -> Result<WorkerMetadata, WorkerStoreError>
    where
        F: FnOnce(&mut WorkerMetadata),
    {
        let _guard = self
            .update_lock
            .lock()
            .expect("metadata update lock poisoned");
        let mut metadata = self
            .read_by_name(worker_name)?
            .unwrap_or_else(|| WorkerMetadata::new(worker_name, None));
        update(&mut metadata);
        self.write(&metadata)?;
        Ok(metadata)
    }

    fn compare_and_swap_startup_failure(
        &self,
        expected: &StartupFailureExpectation,
        failure: &StoredStartupFailureAttachment,
    ) -> StartupFailureSaveResult {
        let path = match self.metadata_path(&expected.worker_name) {
            Ok(path) => path,
            Err(error) => return StartupFailureSaveResult::NotSaved(error),
        };
        save_startup_failure_locked(self, &self.update_lock, expected, failure, |metadata| {
            write_metadata_atomically(metadata, &path)
        })
    }

    fn compare_and_swap_active(
        &self,
        worker_name: &str,
        expected: &WorkerActiveSegmentRef,
        replacement: WorkerActiveSegmentRef,
    ) -> Result<bool, WorkerStoreError> {
        let _guard = self
            .update_lock
            .lock()
            .expect("metadata update lock poisoned");
        let Some(mut metadata) = self.read_by_name(worker_name)? else {
            return Ok(false);
        };
        if metadata.active.as_ref() != Some(expected) {
            return Ok(false);
        }
        metadata.active = Some(replacement);
        self.write(&metadata)?;
        Ok(true)
    }

    fn list_names(&self) -> Result<Vec<String>, WorkerStoreError> {
        let mut names = Vec::new();
        if !self.root.exists() {
            return Ok(names);
        }
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            if !entry.path().join("metadata.json").exists() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(ToOwned::to_owned) else {
                continue;
            };
            if validate_worker_name(&name).is_ok() {
                names.push(name);
            }
        }
        names.sort();
        Ok(names)
    }

    fn root_dir(&self) -> Option<PathBuf> {
        Some(self.root.clone())
    }

    fn delete_by_name(&self, worker_name: &str) -> Result<(), WorkerStoreError> {
        let path = self.metadata_path(worker_name)?;
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(WorkerStoreError::Io(err)),
        }
        if let Some(parent) = path.parent() {
            let _ = fs::remove_dir(parent);
        }
        Ok(())
    }
}

pub fn validate_worker_name(worker_name: &str) -> Result<(), WorkerStoreError> {
    if worker_name.is_empty()
        || worker_name == "."
        || worker_name == ".."
        || worker_name.contains('/')
        || worker_name.contains('\0')
    {
        return Err(WorkerStoreError::InvalidWorkerName(worker_name.to_string()));
    }
    Ok(())
}

/// Convenience composition for callers that want one handle carrying separate
/// session-log and Worker-state roots.
#[derive(Clone)]
pub struct CombinedStore<S, W> {
    pub session_store: S,
    pub worker_metadata_store: W,
}

impl<S, W> CombinedStore<S, W> {
    pub fn new(session_store: S, worker_metadata_store: W) -> Self {
        Self {
            session_store,
            worker_metadata_store,
        }
    }
}

impl<S, W> crate::Store for CombinedStore<S, W>
where
    S: crate::Store,
    W: Send + Sync,
{
    fn retain_session_before_publication(
        &self,
        session_id: SessionId,
        pin: crate::retention::SessionRetentionPin,
    ) -> Result<(), crate::StoreError> {
        self.session_store
            .retain_session_before_publication(session_id, pin)
    }

    fn append(
        &self,
        session_id: SessionId,
        segment_id: SegmentId,
        entry: &crate::LogEntry,
    ) -> Result<(), crate::StoreError> {
        self.session_store.append(session_id, segment_id, entry)
    }
    fn read_all(
        &self,
        session_id: SessionId,
        segment_id: SegmentId,
    ) -> Result<Vec<crate::LogEntry>, crate::StoreError> {
        self.session_store.read_all(session_id, segment_id)
    }
    fn read_all_bounded(
        &self,
        session_id: SessionId,
        segment_id: SegmentId,
        max_bytes: u64,
    ) -> Result<(Vec<crate::LogEntry>, u64), crate::StoreError> {
        self.session_store
            .read_all_bounded(session_id, segment_id, max_bytes)
    }

    fn list_sessions(&self) -> Result<Vec<SessionId>, crate::StoreError> {
        self.session_store.list_sessions()
    }
    fn list_segments(&self, session_id: SessionId) -> Result<Vec<SegmentId>, crate::StoreError> {
        self.session_store.list_segments(session_id)
    }
    fn lookup_session_of(
        &self,
        segment_id: SegmentId,
    ) -> Result<Option<SessionId>, crate::StoreError> {
        self.session_store.lookup_session_of(segment_id)
    }
    fn create_segment(
        &self,
        session_id: SessionId,
        segment_id: SegmentId,
        entries: &[crate::LogEntry],
    ) -> Result<(), crate::StoreError> {
        self.session_store
            .create_segment(session_id, segment_id, entries)
    }
    fn exists(
        &self,
        session_id: SessionId,
        segment_id: SegmentId,
    ) -> Result<bool, crate::StoreError> {
        self.session_store.exists(session_id, segment_id)
    }
    fn truncate(
        &self,
        session_id: SessionId,
        segment_id: SegmentId,
        entries_len: usize,
    ) -> Result<(), crate::StoreError> {
        self.session_store
            .truncate(session_id, segment_id, entries_len)
    }
    fn read_entry_count(
        &self,
        session_id: SessionId,
        segment_id: SegmentId,
    ) -> Result<usize, crate::StoreError> {
        self.session_store.read_entry_count(session_id, segment_id)
    }
    fn write_paste_artifact(
        &self,
        session_id: SessionId,
        source_entry_id: &str,
        content: &str,
        limits: crate::PasteArtifactLimits,
    ) -> Result<protocol::PasteArtifactRef, crate::StoreError> {
        self.session_store
            .write_paste_artifact(session_id, source_entry_id, content, limits)
    }
    fn read_paste_artifact(
        &self,
        session_id: SessionId,
        artifact_id: &str,
    ) -> Result<(protocol::PasteArtifactRef, String), crate::StoreError> {
        self.session_store
            .read_paste_artifact(session_id, artifact_id)
    }
    fn write_uploaded_file(
        &self,
        session_id: SessionId,
        file_name: &str,
        media_type: &str,
        content: &[u8],
        limits: crate::UploadedFileLimits,
    ) -> Result<protocol::UploadedFileRef, crate::StoreError> {
        self.session_store
            .write_uploaded_file(session_id, file_name, media_type, content, limits)
    }
    fn write_uploaded_file_with_context(
        &self,
        session_id: SessionId,
        file_name: &str,
        media_type: &str,
        content: &[u8],
        context: &crate::UploadedFileUploadContext,
        limits: crate::UploadedFileLimits,
    ) -> Result<protocol::UploadedFileRef, crate::StoreError> {
        self.session_store.write_uploaded_file_with_context(
            session_id, file_name, media_type, content, context, limits,
        )
    }
    fn read_uploaded_file(
        &self,
        session_id: SessionId,
        reference: &protocol::UploadedFileRef,
    ) -> Result<Vec<u8>, crate::StoreError> {
        self.session_store.read_uploaded_file(session_id, reference)
    }
    fn read_uploaded_file_by_id(
        &self,
        session_id: SessionId,
        artifact_id: &str,
    ) -> Result<(protocol::UploadedFileRef, Vec<u8>), crate::StoreError> {
        self.session_store
            .read_uploaded_file_by_id(session_id, artifact_id)
    }
    fn bind_uploaded_file(
        &self,
        session_id: SessionId,
        reference: &protocol::UploadedFileRef,
        source_entry_id: &str,
    ) -> Result<protocol::UploadedFileRef, crate::StoreError> {
        self.session_store
            .bind_uploaded_file(session_id, reference, source_entry_id)
    }
    fn pin_uploaded_file(
        &self,
        session_id: SessionId,
        reference: &protocol::UploadedFileRef,
        owner_id: &str,
    ) -> Result<(), crate::StoreError> {
        self.session_store
            .pin_uploaded_file(session_id, reference, owner_id)
    }
    fn release_uploaded_file_pin(
        &self,
        session_id: SessionId,
        artifact_id: &str,
        owner_id: &str,
    ) -> Result<(), crate::StoreError> {
        self.session_store
            .release_uploaded_file_pin(session_id, artifact_id, owner_id)
    }
    fn finalize_uploaded_file_binding(
        &self,
        session_id: SessionId,
        artifact_id: &str,
        source_entry_id: &str,
    ) -> Result<(), crate::StoreError> {
        self.session_store
            .finalize_uploaded_file_binding(session_id, artifact_id, source_entry_id)
    }
    fn reconcile_uploaded_file_pins(
        &self,
        session_id: SessionId,
        live_owner_ids: &[String],
    ) -> Result<u64, crate::StoreError> {
        self.session_store
            .reconcile_uploaded_file_pins(session_id, live_owner_ids)
    }
    fn delete_uploaded_file(
        &self,
        session_id: SessionId,
        artifact_id: &str,
    ) -> Result<bool, crate::StoreError> {
        self.session_store
            .delete_uploaded_file(session_id, artifact_id)
    }
    fn delete_uncommitted_uploaded_files(
        &self,
        session_id: SessionId,
    ) -> Result<u64, crate::StoreError> {
        self.session_store
            .delete_uncommitted_uploaded_files(session_id)
    }
    fn copy_committed_uploaded_files(
        &self,
        source_session_id: SessionId,
        target_session_id: SessionId,
    ) -> Result<u64, crate::StoreError> {
        self.session_store
            .copy_committed_uploaded_files(source_session_id, target_session_id)
    }
    fn append_trace(
        &self,
        session_id: SessionId,
        segment_id: SegmentId,
        entry: &crate::TraceEntry,
    ) -> Result<(), crate::StoreError> {
        self.session_store
            .append_trace(session_id, segment_id, entry)
    }
}

impl<S, W> WorkerMetadataStore for CombinedStore<S, W>
where
    S: Send + Sync,
    W: WorkerMetadataStore,
{
    fn write(&self, metadata: &WorkerMetadata) -> Result<(), WorkerStoreError> {
        self.worker_metadata_store.write(metadata)
    }
    fn read_by_name(&self, worker_name: &str) -> Result<Option<WorkerMetadata>, WorkerStoreError> {
        self.worker_metadata_store.read_by_name(worker_name)
    }
    fn update_by_name<F>(
        &self,
        worker_name: &str,
        update: F,
    ) -> Result<WorkerMetadata, WorkerStoreError>
    where
        F: FnOnce(&mut WorkerMetadata),
    {
        self.worker_metadata_store
            .update_by_name(worker_name, update)
    }
    fn compare_and_swap_startup_failure(
        &self,
        expected: &StartupFailureExpectation,
        failure: &StoredStartupFailureAttachment,
    ) -> StartupFailureSaveResult {
        self.worker_metadata_store
            .compare_and_swap_startup_failure(expected, failure)
    }

    fn compare_and_swap_active(
        &self,
        worker_name: &str,
        expected: &WorkerActiveSegmentRef,
        replacement: WorkerActiveSegmentRef,
    ) -> Result<bool, WorkerStoreError> {
        self.worker_metadata_store
            .compare_and_swap_active(worker_name, expected, replacement)
    }
    fn list_names(&self) -> Result<Vec<String>, WorkerStoreError> {
        self.worker_metadata_store.list_names()
    }
    fn root_dir(&self) -> Option<PathBuf> {
        self.worker_metadata_store.root_dir()
    }
    fn delete_by_name(&self, worker_name: &str) -> Result<(), WorkerStoreError> {
        self.worker_metadata_store.delete_by_name(worker_name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LogEntry, Store};

    #[test]
    fn worker_metadata_manifest_snapshot_roundtrips() {
        let mut metadata = WorkerMetadata::new(
            "profile-worker",
            Some(WorkerActiveSegmentRef::pending_segment(
                crate::new_session_id(),
            )),
        );
        metadata.resolved_manifest_snapshot = Some(serde_json::json!({
            "worker": { "name": "profile-worker" },
            "profile": { "source": { "kind": "path", "path": "/profiles/coder.toml" } }
        }));

        let json = serde_json::to_string(&metadata).unwrap();
        let restored: WorkerMetadata = serde_json::from_str(&json).unwrap();

        assert_eq!(restored, metadata);
    }

    #[test]
    fn subjektiv_attribution_state_roundtrips_and_active_updates_preserve_it() {
        let tmp = tempfile::TempDir::new().unwrap();
        let store = FsWorkerStore::new(tmp.path()).unwrap();
        let session_id = crate::new_session_id();
        store
            .write(&WorkerMetadata::new(
                "subject-worker",
                Some(WorkerActiveSegmentRef::pending_segment(session_id)),
            ))
            .unwrap();
        store
            .update_by_name("subject-worker", |metadata| {
                metadata.subjektiv_session_attribution =
                    Some(SubjektivSessionAttributionState::OutcomeUnknown {
                        session_id,
                        diagnostic: "request interrupted".to_string(),
                    });
            })
            .unwrap();
        store
            .set_active(
                "subject-worker",
                Some(WorkerActiveSegmentRef::active_segment(
                    session_id,
                    crate::new_segment_id(),
                )),
                None,
            )
            .unwrap();

        let restored = store.read_by_name("subject-worker").unwrap().unwrap();
        assert!(matches!(
            restored.subjektiv_session_attribution,
            Some(SubjektivSessionAttributionState::OutcomeUnknown {
                session_id: stored_session_id,
                ref diagnostic,
            }) if stored_session_id == session_id && diagnostic == "request interrupted"
        ));
    }

    #[test]
    fn generic_active_update_does_not_interpret_host_attribution() {
        let tmp = tempfile::TempDir::new().unwrap();
        let store = FsWorkerStore::new(tmp.path()).unwrap();
        let old_session_id = crate::new_session_id();
        let new_session_id = crate::new_session_id();
        store
            .write(&WorkerMetadata::new(
                "subject-worker",
                Some(WorkerActiveSegmentRef::pending_segment(old_session_id)),
            ))
            .unwrap();
        store
            .update_by_name("subject-worker", |metadata| {
                metadata.subjektiv_session_attribution =
                    Some(SubjektivSessionAttributionState::Confirmed {
                        session_id: old_session_id,
                        subject_id: "subject-1".to_string(),
                    });
            })
            .unwrap();

        store
            .set_active(
                "subject-worker",
                Some(WorkerActiveSegmentRef::pending_segment(new_session_id)),
                None,
            )
            .unwrap();

        let restored = store.read_by_name("subject-worker").unwrap().unwrap();
        assert_eq!(
            restored.active,
            Some(WorkerActiveSegmentRef::pending_segment(new_session_id))
        );
        assert!(
            matches!(restored.subjektiv_session_attribution, Some(SubjektivSessionAttributionState::Confirmed { session_id, .. }) if session_id == old_session_id)
        );
    }

    #[test]
    fn spawned_scope_rule_defaults_resolved_and_roundtrips_logical_policy() {
        let legacy: WorkerSpawnedScopeRule = serde_json::from_value(serde_json::json!({
            "target": "/workspace/src",
            "permission": "read",
            "recursive": true
        }))
        .unwrap();
        assert_eq!(legacy.symlink_policy, protocol::SymlinkPolicy::Resolved);

        let logical = WorkerSpawnedScopeRule {
            symlink_policy: protocol::SymlinkPolicy::Logical,
            ..legacy
        };
        let restored: WorkerSpawnedScopeRule =
            serde_json::from_value(serde_json::to_value(&logical).unwrap()).unwrap();
        assert_eq!(restored, logical);
    }

    #[test]
    fn worker_aggregate_store_writes_one_fixed_metadata_identity() {
        let tmp = tempfile::tempdir().unwrap();
        let store = WorkerAggregateStore::new(tmp.path(), "worker-runtime-7").unwrap();
        let metadata = WorkerMetadata::new("worker-runtime-7", None);
        store.write(&metadata).unwrap();

        assert!(tmp.path().join("metadata.json").is_file());
        assert_eq!(store.list_names().unwrap(), vec!["worker-runtime-7"]);
        assert_eq!(
            store
                .read_by_name("worker-runtime-7")
                .unwrap()
                .unwrap()
                .worker_name,
            "worker-runtime-7"
        );
        let error = store.read_by_name("worker-runtime-8").unwrap_err();
        assert!(error.to_string().contains("aggregate owns"));
    }

    #[test]
    fn fs_store_writes_under_worker_state_root_only() {
        let tmp = tempfile::TempDir::new().unwrap();
        let session_root = tmp.path().join("sessions");
        let worker_root = tmp.path().join("workers");
        fs::create_dir_all(&session_root).unwrap();
        let store = FsWorkerStore::new(&worker_root).unwrap();
        store
            .write(&WorkerMetadata::new(
                "agent",
                Some(WorkerActiveSegmentRef::pending_segment(
                    crate::new_session_id(),
                )),
            ))
            .unwrap();

        assert!(worker_root.join("agent/metadata.json").exists());
        assert!(!session_root.join("workers/agent/metadata.json").exists());
    }

    #[test]
    fn active_updates_preserve_children_and_manifest_snapshot() {
        let tmp = tempfile::TempDir::new().unwrap();
        let store = FsWorkerStore::new(tmp.path()).unwrap();
        let mut metadata = WorkerMetadata::new("agent", None);
        metadata.spawned_children.push(WorkerSpawnedChild {
            worker_name: "child".into(),
            socket_path: std::path::Path::new("/tmp/child.sock").into(),
            scope_delegated: vec![],
            callback_address: std::path::Path::new("/tmp/parent.sock").into(),
        });
        metadata.resolved_manifest_snapshot = Some(serde_json::json!({"worker":{"name":"agent"}}));
        store.write(&metadata).unwrap();

        let snapshot = serde_json::json!({"worker":{"name":"updated"}});
        store
            .set_active(
                "agent",
                Some(WorkerActiveSegmentRef::active_segment(
                    crate::new_session_id(),
                    crate::new_segment_id(),
                )),
                Some(snapshot.clone()),
            )
            .unwrap();
        let restored = store.read_by_name("agent").unwrap().unwrap();
        assert_eq!(restored.spawned_children.len(), 1);
        assert_eq!(restored.resolved_manifest_snapshot, Some(snapshot));
    }

    #[test]
    fn child_updates_preserve_active_and_manifest_snapshot() {
        let tmp = tempfile::TempDir::new().unwrap();
        let store = FsWorkerStore::new(tmp.path()).unwrap();
        let active = WorkerActiveSegmentRef::active_segment(
            crate::new_session_id(),
            crate::new_segment_id(),
        );
        let snapshot = serde_json::json!({"worker":{"name":"agent"}});
        store
            .set_active("agent", Some(active.clone()), Some(snapshot.clone()))
            .unwrap();
        store
            .set_spawned_children(
                "agent",
                vec![WorkerSpawnedChild {
                    worker_name: "child".into(),
                    socket_path: std::path::Path::new("/tmp/child.sock").into(),
                    scope_delegated: vec![],
                    callback_address: std::path::Path::new("/tmp/parent.sock").into(),
                }],
            )
            .unwrap();
        let restored = store.read_by_name("agent").unwrap().unwrap();
        assert_eq!(restored.active, Some(active));
        assert_eq!(restored.resolved_manifest_snapshot, Some(snapshot));
    }

    #[test]
    fn peer_updates_preserve_active_children_and_manifest_snapshot() {
        let tmp = tempfile::TempDir::new().unwrap();
        let store = FsWorkerStore::new(tmp.path()).unwrap();
        let active = WorkerActiveSegmentRef::active_segment(
            crate::new_session_id(),
            crate::new_segment_id(),
        );
        let snapshot = serde_json::json!({"worker":{"name":"agent"}});
        store
            .set_active("agent", Some(active.clone()), Some(snapshot.clone()))
            .unwrap();
        store
            .set_spawned_children(
                "agent",
                vec![WorkerSpawnedChild {
                    worker_name: "child".into(),
                    socket_path: std::path::Path::new("/tmp/child.sock").into(),
                    scope_delegated: vec![],
                    callback_address: std::path::Path::new("/tmp/parent.sock").into(),
                }],
            )
            .unwrap();
        store.add_peer("agent", "peer-b").unwrap();
        store.add_peer("agent", "peer-a").unwrap();
        store.add_peer("agent", "peer-a").unwrap();

        let restored = store.read_by_name("agent").unwrap().unwrap();
        assert_eq!(restored.active, Some(active));
        assert_eq!(restored.spawned_children.len(), 1);
        assert_eq!(restored.resolved_manifest_snapshot, Some(snapshot));
        assert_eq!(
            restored
                .peers
                .iter()
                .map(|peer| peer.worker_name.as_str())
                .collect::<Vec<_>>(),
            vec!["peer-a", "peer-b"]
        );

        store.remove_peer("agent", "peer-a").unwrap();
        let restored = store.read_by_name("agent").unwrap().unwrap();
        assert_eq!(restored.peers.len(), 1);
        assert_eq!(restored.peers[0].worker_name, "peer-b");
    }

    #[test]
    fn reclaim_children_removes_outstanding_and_records_history() {
        let tmp = tempfile::TempDir::new().unwrap();
        let store = FsWorkerStore::new(tmp.path()).unwrap();
        let scope = WorkerSpawnedScopeRule {
            target: std::path::Path::new("/tmp/delegated").into(),
            permission: "write".into(),
            recursive: true,
            symlink_policy: Default::default(),
        };
        store
            .set_spawned_children(
                "agent",
                vec![WorkerSpawnedChild {
                    worker_name: "child".into(),
                    socket_path: std::path::Path::new("/tmp/child.sock").into(),
                    scope_delegated: vec![scope.clone()],
                    callback_address: std::path::Path::new("/tmp/parent.sock").into(),
                }],
            )
            .unwrap();

        store
            .reclaim_spawned_children(
                "agent",
                vec![WorkerReclaimedChild {
                    worker_name: "child".into(),
                    scope_delegated: vec![scope.clone()],
                }],
            )
            .unwrap();
        let restored = store.read_by_name("agent").unwrap().unwrap();
        assert!(restored.spawned_children.is_empty());
        assert_eq!(restored.reclaimed_children.len(), 1);
        assert_eq!(restored.reclaimed_children[0].scope_delegated, vec![scope]);
    }

    #[test]
    fn staged_segment_is_invisible_until_cas_and_reopen_selects_committed_history() {
        let temp = tempfile::tempdir().unwrap();
        let sessions = temp.path().join("sessions");
        let workers = temp.path().join("workers");
        let open = || {
            CombinedStore::new(
                crate::FsStore::new(&sessions).unwrap(),
                FsWorkerStore::new(&workers).unwrap(),
            )
        };
        let store = open();
        let session_id = crate::new_session_id();
        let old_segment_id = crate::new_segment_id();
        let new_segment_id = crate::new_segment_id();
        let entry = |label: &str| LogEntry::Extension {
            ts: 1,
            domain: label.into(),
            payload: serde_json::json!({}),
        };
        store
            .create_segment(session_id, old_segment_id, &[entry("old-history")])
            .unwrap();
        store
            .write(&WorkerMetadata::new(
                "agent",
                Some(WorkerActiveSegmentRef::active_segment(
                    session_id,
                    old_segment_id,
                )),
            ))
            .unwrap();
        store
            .create_segment(session_id, new_segment_id, &[entry("new-history")])
            .unwrap();
        drop(store);

        let reopened = open();
        assert_eq!(
            reopened
                .read_by_name("agent")
                .unwrap()
                .unwrap()
                .active
                .unwrap()
                .segment_id,
            Some(old_segment_id)
        );
        assert!(
            reopened
                .compare_and_swap_active(
                    "agent",
                    &WorkerActiveSegmentRef::active_segment(session_id, old_segment_id),
                    WorkerActiveSegmentRef::active_segment(session_id, new_segment_id),
                )
                .unwrap()
        );
        drop(reopened);

        let reopened = open();
        assert_eq!(
            reopened
                .read_by_name("agent")
                .unwrap()
                .unwrap()
                .active
                .unwrap()
                .segment_id,
            Some(new_segment_id)
        );
        assert!(matches!(
            reopened.read_all(session_id, new_segment_id).unwrap().as_slice(),
            [LogEntry::Extension { domain, .. }] if domain == "new-history"
        ));
    }

    #[test]
    fn aggregate_store_uses_expected_old_segment_cas() {
        let temp = tempfile::tempdir().unwrap();
        let store = WorkerAggregateStore::new(temp.path(), "agent").unwrap();
        let session_id = crate::new_session_id();
        let old = WorkerActiveSegmentRef::active_segment(session_id, crate::new_segment_id());
        store
            .write(&WorkerMetadata::new("agent", Some(old.clone())))
            .unwrap();
        assert!(
            store
                .compare_and_swap_active(
                    "agent",
                    &old,
                    WorkerActiveSegmentRef::active_segment(session_id, crate::new_segment_id()),
                )
                .unwrap()
        );
        assert!(
            !store
                .compare_and_swap_active(
                    "agent",
                    &old,
                    WorkerActiveSegmentRef::active_segment(session_id, crate::new_segment_id()),
                )
                .unwrap()
        );
    }

    #[test]
    fn combined_store_delegates_atomic_active_segment_cas() {
        let temp = tempfile::tempdir().unwrap();
        let metadata = FsWorkerStore::new(temp.path().join("workers")).unwrap();
        let store = CombinedStore::new(
            crate::FsStore::new(temp.path().join("sessions")).unwrap(),
            metadata,
        );
        let session_id = crate::new_session_id();
        let old = WorkerActiveSegmentRef::active_segment(session_id, crate::new_segment_id());
        store
            .write(&WorkerMetadata::new("agent", Some(old.clone())))
            .unwrap();
        let barrier = Arc::new(std::sync::Barrier::new(3));
        let handles = [crate::new_segment_id(), crate::new_segment_id()].map(|segment_id| {
            let store = store.clone();
            let old = old.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                store
                    .compare_and_swap_active(
                        "agent",
                        &old,
                        WorkerActiveSegmentRef::active_segment(session_id, segment_id),
                    )
                    .unwrap()
            })
        });
        barrier.wait();
        assert_eq!(
            handles
                .into_iter()
                .map(|handle| handle.join().unwrap())
                .filter(|won| *won)
                .count(),
            1
        );
    }

    #[test]
    fn active_segment_cas_allows_exactly_one_concurrent_winner() {
        let temp = tempfile::tempdir().unwrap();
        let store = FsWorkerStore::new(temp.path()).unwrap();
        let session_id = crate::new_session_id();
        let old = WorkerActiveSegmentRef::active_segment(session_id, crate::new_segment_id());
        store
            .write(&WorkerMetadata::new("agent", Some(old.clone())))
            .unwrap();
        let barrier = Arc::new(std::sync::Barrier::new(3));
        let handles = [crate::new_segment_id(), crate::new_segment_id()].map(|segment_id| {
            let store = store.clone();
            let old = old.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                store
                    .compare_and_swap_active(
                        "agent",
                        &old,
                        WorkerActiveSegmentRef::active_segment(session_id, segment_id),
                    )
                    .unwrap()
            })
        });
        barrier.wait();
        let winners = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .filter(|won| *won)
            .count();
        assert_eq!(winners, 1);
    }
}

#[cfg(test)]
#[path = "startup_failure_tests.rs"]
mod startup_failure_tests;
