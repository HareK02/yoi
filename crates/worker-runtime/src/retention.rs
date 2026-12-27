//! Runtime-owned execution of Backend-resolved Worker retention dispositions.
//!
//! This boundary deliberately accepts only stable ids and resolved dispositions.
//! Host paths and provider handles never cross it.

use crate::error::RuntimeError;
use crate::identity::WorkerId;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

mod frozen_archive;
#[cfg(test)]
mod pending_discovery_tests;
mod removal_timing;
pub(crate) use frozen_archive::RecordingScopePurpose;
pub(crate) use removal_timing::Stage as RemovalTiming;

const ARCHIVE_SCHEMA_VERSION: u32 = 1;
const OPERATION_SCHEMA_VERSION: u32 = 2;
const RETENTION_LOCK: &str = ".worker-retention.lock";
static NEXT_TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionDisposition {
    Archive,
    Purge,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticsDisposition {
    Purge,
    /// The Backend catalog owns the expiry. Runtime keeps only bounded stdout/stderr
    /// evidence and never mixes it into the Session archive.
    Retain,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerRetentionInventory {
    pub workspace_id: String,
    pub runtime_id: String,
    pub worker_id: WorkerId,
    pub session_id: Option<String>,
    pub segment_ids: Vec<String>,
    pub session_bytes: u64,
    pub diagnostics_bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RuntimeWorkerAggregateDiagnostic {
    worker_id: String,
    category: String,
    detail: String,
}

impl RuntimeWorkerAggregateDiagnostic {
    pub fn worker_id(&self) -> &str {
        &self.worker_id
    }

    pub fn category(&self) -> &str {
        &self.category
    }

    pub fn detail(&self) -> &str {
        &self.detail
    }
}

/// Opaque host-derived inventory snapshot. Callers can inspect but cannot
/// construct or alter the Runtime/Workspace scope used by reconciliation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct WorkerRetentionInventorySnapshot {
    workspace_id: String,
    runtime_id: String,
    workers: Vec<WorkerRetentionInventory>,
    diagnostics: Vec<RuntimeWorkerAggregateDiagnostic>,
}

impl WorkerRetentionInventorySnapshot {
    pub(crate) fn new(
        workspace_id: String,
        runtime_id: String,
        workers: Vec<WorkerRetentionInventory>,
        diagnostics: Vec<RuntimeWorkerAggregateDiagnostic>,
    ) -> Self {
        Self {
            workspace_id,
            runtime_id,
            workers,
            diagnostics,
        }
    }

    pub fn workspace_id(&self) -> &str {
        &self.workspace_id
    }

    pub fn runtime_id(&self) -> &str {
        &self.runtime_id
    }

    pub fn workers(&self) -> &[WorkerRetentionInventory] {
        &self.workers
    }

    pub fn diagnostics(&self) -> &[RuntimeWorkerAggregateDiagnostic] {
        &self.diagnostics
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerRetentionExecutionRequest {
    pub operation_id: String,
    pub input_fingerprint: String,
    pub archive_id: Option<String>,
    pub workspace_id: String,
    pub source_runtime_id: String,
    pub worker_id: WorkerId,
    pub source_created_at: String,
    pub removed_at: String,
    pub effective_profile: Option<String>,
    pub retention_class: Option<String>,
    pub policy_id: String,
    pub session_disposition: SessionDisposition,
    pub diagnostics_disposition: DiagnosticsDisposition,
}

pub use runtime_api::{WorkerRemovalFreeze, WorkerRemovalSessionMember};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerSessionArchiveManifest {
    pub schema_version: u32,
    pub archive_id: String,
    pub workspace_id: String,
    pub source_runtime_id: String,
    pub source_worker_id: WorkerId,
    pub source_session_id: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub retained_sessions: Vec<session_store::worker_sources::RetainedSessionBinding>,
    /// Older archives have no attested active lineage and cannot serve canonical scans.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_active_segment_id: Option<session_store::SegmentId>,
    pub segment_ids: Vec<String>,
    pub source_created_at: String,
    pub removed_at: String,
    pub archived_at_unix_seconds: u64,
    pub effective_profile: Option<String>,
    pub retention_class: Option<String>,
    pub content_checksum_sha256: String,
    pub content_bytes: u64,
    pub content_file_count: u64,
    pub policy_id: String,
    pub operation_id: String,
    pub input_fingerprint: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerRetentionExecutionResult {
    pub operation_id: String,
    pub input_fingerprint: String,
    pub worker_id: WorkerId,
    pub session_disposition: SessionDisposition,
    pub diagnostics_disposition: DiagnosticsDisposition,
    pub archive: Option<WorkerSessionArchiveManifest>,
    pub source_removed: bool,
    pub diagnostics_retained: bool,
}

pub(crate) trait WorkerRetentionProvider: Send + Sync {
    fn inventory(
        &self,
        workspace_id: &str,
        runtime_id: &str,
        worker_id: WorkerId,
    ) -> Result<WorkerRetentionInventory, RuntimeError>;

    fn execute(
        &self,
        request: &WorkerRetentionExecutionRequest,
    ) -> Result<WorkerRetentionExecutionResult, RuntimeError>;
}

pub use crate::session_retention::runtime_session_retention;

/// Prove the legitimate pre-publication state, rather than interpreting a missing
/// source as empty. A committed active pointer or any source file defeats this proof.
pub(crate) fn unmaterialized_session(
    worker_dir: &Path,
    workspace_id: &str,
) -> Result<Option<session_store::SessionId>, RuntimeError> {
    unmaterialized_session_for_owner(worker_dir, Some(workspace_id))
}

// Discovery may see a legitimate unassigned Worker before its first head. The
// expected owner comes from worker.json, not from the metadata being proved.
// Public retention inventory still requires a concrete Workspace above.
fn unmaterialized_session_for_owner(
    worker_dir: &Path,
    workspace_id: Option<&str>,
) -> Result<Option<session_store::SessionId>, RuntimeError> {
    let metadata_path = worker_dir.join("metadata.json");
    let bytes = match fs::read(&metadata_path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(RuntimeError::StoreIo {
                operation: "inspect pending Session",
                path: metadata_path,
                source,
            });
        }
    };
    let metadata: session_store::WorkerMetadata = serde_json::from_slice(&bytes)
        .map_err(|_| RuntimeError::InvalidRequest("Pending Session metadata is invalid".into()))?;
    if metadata.workspace_id.as_deref() != workspace_id {
        return Ok(None);
    }
    let Some(active) = metadata.active.filter(|active| active.segment_id.is_none()) else {
        return Ok(None);
    };
    let root = worker_dir.join("session");
    if collect_files(&root, "inspect pending Session")?.is_empty() {
        Ok(Some(active.session_id))
    } else {
        Ok(None)
    }
}

pub(crate) fn aggregate_session_id(
    worker_dir: &Path,
) -> Result<Option<session_store::SessionId>, RuntimeError> {
    let session_path = worker_dir.join("session/session.json");
    let saved = match fs::read(&session_path) {
        Ok(bytes) => {
            let manifest: CanonicalSessionManifest =
                serde_json::from_slice(&bytes).map_err(|_| {
                    RuntimeError::InvalidRequest("Retained Session manifest is invalid".into())
                })?;
            Some(
                manifest
                    .session_id
                    .parse::<session_store::SessionId>()
                    .map_err(|_| {
                        RuntimeError::InvalidRequest("Retained Session identity is invalid".into())
                    })?,
            )
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(source) => {
            return Err(RuntimeError::StoreIo {
                operation: "read retained Session identity",
                path: session_path,
                source,
            });
        }
    };
    let metadata_path = worker_dir.join("metadata.json");
    let active = match fs::read(&metadata_path) {
        Ok(bytes) => {
            let metadata: session_store::WorkerMetadata =
                serde_json::from_slice(&bytes).map_err(|_| {
                    RuntimeError::InvalidRequest("Retained Worker metadata is invalid".into())
                })?;
            metadata.active.map(|active| active.session_id)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(source) => {
            return Err(RuntimeError::StoreIo {
                operation: "read retained Session pointer",
                path: metadata_path,
                source,
            });
        }
    };
    if let (Some(saved), Some(active)) = (saved, active) {
        if saved != active {
            return Err(RuntimeError::InvalidRequest(
                "Retained Session manifest and active pointer disagree".into(),
            ));
        }
    }
    if saved.is_none() && active.is_none() {
        let session_dir = worker_dir.join("session");
        if session_dir.is_dir()
            && !collect_files(&session_dir, "inspect uninitialized Session")?.is_empty()
        {
            return Err(RuntimeError::InvalidRequest(
                "Session material has no retained identity".into(),
            ));
        }
    }
    Ok(saved.or(active))
}

pub(crate) fn erase_archive_primary(session_root: &Path) -> Result<(), std::io::Error> {
    let entries = match fs::read_dir(session_root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        if matches!(
            entry.file_name().to_str(),
            Some("retained-sessions" | "retained-session-bindings")
        ) {
            continue;
        }
        if entry.file_type()?.is_dir() {
            fs::remove_dir_all(entry.path())?;
        } else {
            fs::remove_file(entry.path())?;
        }
    }
    if fs::read_dir(session_root)?.next().is_none() {
        fs::remove_dir(session_root)?;
    }
    Ok(())
}

/// Called only while the common Session deletion lock is held. Include staged
/// archives from interrupted transfers: erasure must not leave a second original.
pub(crate) fn remove_archived_session_copies(
    runtime_root: &Path,
    session: session_store::SessionId,
) -> Result<(), session_store::StoreError> {
    let archives = runtime_root.join("archives/workers");
    let entries = match fs::read_dir(archives) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let session_root = entry.path().join("session");
        let owner = match fs::read(entry.path().join("manifest.json")) {
            Ok(bytes) => Some(serde_json::from_slice::<WorkerSessionArchiveManifest>(
                &bytes,
            )?),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        if let Some(owner) = owner {
            let external = archive_external_bindings(&entry.path(), &owner)
                .map_err(|error| std::io::Error::other(error.to_string()))?;
            for binding in external
                .iter()
                .filter(|binding| binding.session_id == Some(session))
            {
                erase_archived_diagnostics(runtime_root, &owner)?;
                match fs::remove_dir_all(binding.aggregate(&session_root)) {
                    Ok(()) => (),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
                    Err(error) => return Err(error.into()),
                }
            }
            if owner
                .retained_sessions
                .iter()
                .any(|binding| binding.session_id == session)
            {
                erase_archived_diagnostics(runtime_root, &owner)?;
                match fs::remove_dir_all(
                    session_root
                        .join("retained-sessions")
                        .join(session.to_string()),
                ) {
                    Ok(()) => (),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
                    Err(error) => return Err(error.into()),
                }
            }
            if owner.source_session_id == session.to_string() {
                erase_archived_diagnostics(runtime_root, &owner)?;
                match erase_archive_primary(&session_root) {
                    Ok(()) => (),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
                    Err(error) => return Err(error.into()),
                }
            }
            continue;
        }
        let bytes = match fs::read(session_root.join("session.json")) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        let manifest: CanonicalSessionManifest = serde_json::from_slice(&bytes)?;
        if manifest.session_id == session.to_string() {
            fs::remove_dir_all(&session_root)?;
        }
    }
    Ok(())
}

/// Erasure includes diagnostic originals of the same archived removal operation.
/// The immutable removal receipt is historical evidence and is never rewritten.
/// Staging names are bound to that exact operation; unrelated archives are untouched.
fn erase_archived_diagnostics(
    runtime_root: &Path,
    archive: &WorkerSessionArchiveManifest,
) -> Result<(), session_store::StoreError> {
    let invalid = || {
        session_store::StoreError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "Archived diagnostics erasure identity mismatch",
        ))
    };
    if archive.schema_version != ARCHIVE_SCHEMA_VERSION {
        return Err(invalid());
    }
    validate_id("operation_id", &archive.operation_id).map_err(|_| invalid())?;
    let receipt_path = runtime_root
        .join("retention/operations")
        .join(format!("{}.json", archive.operation_id));
    if let Some(receipt) = read_operation_receipt(&receipt_path).map_err(|_| invalid())? {
        if receipt.request.workspace_id != archive.workspace_id
            || receipt.request.source_runtime_id != archive.source_runtime_id
            || receipt.request.worker_id != archive.source_worker_id
            || receipt.request.operation_id != archive.operation_id
            || receipt.request.input_fingerprint != archive.input_fingerprint
            || receipt.request.archive_id.as_ref() != Some(&archive.archive_id)
            || receipt.result.archive.as_ref() != Some(archive)
        {
            return Err(invalid());
        }
    }
    erase_operation_diagnostics(
        runtime_root,
        &archive.workspace_id,
        &archive.source_runtime_id,
        archive.source_worker_id,
        &archive.operation_id,
        &archive.input_fingerprint,
    )
}

fn erase_removal_session_copies(
    runtime_root: &Path,
    archive: &WorkerSessionArchiveManifest,
    remove: &impl Fn(&Path) -> std::io::Result<()>,
) -> Result<(), session_store::StoreError> {
    let parent = runtime_root.join("archives/workers");
    let prefix = format!(".{}.tmp-", archive.archive_id);
    for entry in fs::read_dir(&parent)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name != archive.archive_id && !is_operation_staging(name, &prefix) {
            continue;
        }
        if !entry.file_type()?.is_dir() {
            return Err(std::io::Error::other("Removal archive source is not a directory").into());
        }
        let mut saved: WorkerSessionArchiveManifest =
            serde_json::from_slice(&fs::read(entry.path().join("manifest.json"))?)?;
        // Each interrupted attempt attests the same input, with its own time.
        saved.archived_at_unix_seconds = archive.archived_at_unix_seconds;
        if saved != *archive {
            return Err(std::io::Error::other("Removal archive copy identity mismatch").into());
        }
        validate_archive_layout(&entry.path())
            .map_err(|error| std::io::Error::other(error.to_string()))?;
        // This helper is only for explicit whole-Subject erasure of the exact
        // completed removal, not erasure of the primary Session in isolation.
        match remove(&entry.path().join("session")) {
            Ok(()) => (),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
            Err(error) => return Err(error.into()),
        }
        sync_directory(&entry.path(), "erase removal Session")
            .map_err(|error| std::io::Error::other(error.to_string()))?;
    }
    Ok(())
}

fn is_operation_staging(name: &str, prefix: &str) -> bool {
    name.strip_prefix(prefix).is_some_and(|suffix| {
        suffix.split_once('-').is_some_and(|(pid, sequence)| {
            !pid.is_empty()
                && !sequence.is_empty()
                && pid.bytes().all(|b| b.is_ascii_digit())
                && sequence.bytes().all(|b| b.is_ascii_digit())
        })
    })
}

fn erase_operation_diagnostics(
    runtime_root: &Path,
    workspace_id: &str,
    source_runtime_id: &str,
    worker_id: WorkerId,
    operation_id: &str,
    input_fingerprint: &str,
) -> Result<(), session_store::StoreError> {
    let invalid = || {
        session_store::StoreError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "Archived diagnostics erasure identity mismatch",
        ))
    };
    validate_id("operation_id", operation_id).map_err(|_| invalid())?;
    let parent = runtime_root.join("archives/diagnostics");
    let entries = match fs::read_dir(&parent) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let staging_prefix = format!(".{operation_id}.tmp-");
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let staged = is_operation_staging(name, &staging_prefix);
        if name != operation_id && !staged {
            continue;
        }
        if !entry.file_type()?.is_dir() {
            return Err(invalid());
        }
        let manifest = match fs::read(entry.path().join("manifest.json")) {
            Ok(bytes) => Some(serde_json::from_slice::<DiagnosticsArchiveManifest>(
                &bytes,
            )?),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && staged => None,
            Err(error) => return Err(error.into()),
        };
        if let Some(manifest) = manifest {
            if manifest.schema_version != ARCHIVE_SCHEMA_VERSION
                || manifest.workspace_id != workspace_id
                || manifest.source_runtime_id != source_runtime_id
                || manifest.source_worker_id != worker_id
                || manifest.operation_id != operation_id
                || manifest.input_fingerprint != input_fingerprint
            {
                return Err(invalid());
            }
        }
        fs::remove_dir_all(entry.path())?;
    }
    sync_directory(&parent, "erase archived Worker diagnostics").map_err(|_| invalid())?;
    Ok(())
}

pub(crate) fn retention_error(error: session_store::StoreError) -> RuntimeError {
    RuntimeError::InvalidRequest(format!("Session retention rejected operation: {error}"))
}

/// Hold every Session's retention lock in a stable order through physical
/// cleanup. Resuming an existing tombstone never broadens the original intent
/// to another Session; only explicit whole-owner erase may override its pins.
fn delete_sessions<T>(
    retention: &session_store::retention::SessionRetentionStore,
    sessions: &[session_store::SessionId],
    intent: session_store::retention::SessionDeletionIntent,
    remove: impl FnOnce() -> Result<T, session_store::StoreError>,
) -> Result<T, session_store::StoreError> {
    match sessions.split_first() {
        Some((session, rest)) => {
            let session_intent = match retention.ensure_live(*session) {
                Err(session_store::StoreError::SessionErased(_)) => {
                    session_store::retention::SessionDeletionIntent::ErasePermanently
                }
                Err(error) => return Err(error),
                Ok(()) => intent,
            };
            retention.delete(*session, session_intent, || {
                delete_sessions(retention, rest, intent, remove)
            })
        }
        None => remove(),
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum AdditionalEraseRoute {
    Retained,
    External {
        namespace: String,
        child_id: uuid::Uuid,
    },
}

impl AdditionalEraseRoute {
    fn path(
        &self,
        worker: &Path,
        session: session_store::SessionId,
    ) -> Result<PathBuf, RuntimeError> {
        let path = match self {
            Self::Retained => worker.join("retained-sessions").join(session.to_string()),
            Self::External {
                namespace,
                child_id,
            } => {
                validate_id("external namespace", namespace)?;
                worker
                    .join("external")
                    .join(namespace)
                    .join("children")
                    .join(child_id.to_string())
            }
        };
        // Saved identity replaces destroyed payload evidence, not path safety.
        // Reject replaced ancestors before remove_dir_all can traverse them.
        let parent = worker
            .parent()
            .ok_or_else(|| external_corrupt(worker, "erase owner route missing"))?;
        external_directory(parent)?;
        let mut current = parent.to_path_buf();
        for component in path
            .strip_prefix(parent)
            .map_err(|_| external_corrupt(worker, "erase route escaped owner"))?
            .components()
        {
            current.push(component.as_os_str());
            external_directory(&current)?;
        }
        Ok(path)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AdditionalEraseRecord {
    schema_version: u32,
    workspace_id: String,
    worker_id: WorkerId,
    session_id: session_store::SessionId,
    route: AdditionalEraseRoute,
}

/// Independent retained identities after a completed, owned primary erase.
/// Callers hold the owner publication lock; the proof does not authorize any
/// sibling's erasure or erase its pins. Each sibling still needs its own guard.
#[cfg(feature = "fs-store")]
fn erased_parent_retained_bindings(
    root: &Path,
    workspace: &str,
    worker: WorkerId,
    proof: &crate::runtime::ErasedParentCleanup,
) -> Result<Vec<session_store::worker_sources::RetainedSessionBinding>, RuntimeError> {
    let worker_root = root.join("workers").join(worker.to_string());
    let registry = worker_root.join("retained-session-bindings");
    if external_directory(&registry)? {
        for entry in external_entries(&registry)? {
            external_file(&entry.path())?;
        }
    }
    external_directory(&worker_root.join("retained-sessions"))?;
    let bindings = retained_bindings(root, &worker_root, workspace)?;
    let mut identities = BTreeSet::new();
    for binding in &bindings {
        if !proof.is_independent(binding.session_id) || !identities.insert(binding.session_id) {
            return Err(external_corrupt(
                &worker_root,
                "retained cleanup identity aliases parent or child",
            ));
        }
        AdditionalEraseRoute::Retained.path(&worker_root, binding.session_id)?;
    }
    Ok(bindings)
}

/// The caller holds the owner publication lock and rechecks current authority.
/// Only an erased Session may resume from saved ownership instead of payload
/// validation: partial removal can destroy the metadata which originally proved it.
#[cfg(feature = "fs-store")]
pub(crate) fn live_additional_erase_path(
    root: &Path,
    workspace: &str,
    worker: WorkerId,
    session: session_store::SessionId,
) -> Result<Option<PathBuf>, RuntimeError> {
    let record_path = root
        .join("retention/additional-erases")
        .join(worker.to_string())
        .join(format!("{session}.json"));
    let worker_root = root.join("workers").join(worker.to_string());
    let saved = match File::open(&record_path) {
        Ok(file) => {
            let mut bytes = Vec::new();
            file.take(65537)
                .read_to_end(&mut bytes)
                .map_err(|source| RuntimeError::StoreIo {
                    operation: "read additional Session erase ownership",
                    path: record_path.clone(),
                    source,
                })?;
            if bytes.len() > 65536 {
                return Err(external_corrupt(
                    &record_path,
                    "erase ownership record exceeds limit",
                ));
            }
            let record: AdditionalEraseRecord = serde_json::from_slice(&bytes)
                .map_err(|_| external_corrupt(&record_path, "invalid erase ownership record"))?;
            if record.schema_version != 1
                || record.workspace_id != workspace
                || record.worker_id != worker
                || record.session_id != session
            {
                return Err(external_corrupt(&record_path, "erase ownership mismatch"));
            }
            Some(record)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(source) => {
            return Err(RuntimeError::StoreIo {
                operation: "read additional Session erase ownership",
                path: record_path.clone(),
                source,
            });
        }
    };
    if let Some(record) = &saved {
        match runtime_session_retention(root).ensure_live(session) {
            Err(session_store::StoreError::SessionErased(_)) => {
                return record.route.path(&worker_root, session).map(Some);
            }
            Err(error) => return Err(retention_error(error)),
            Ok(()) => (),
        }
    }
    let binding = match crate::runtime::erased_parent_cleanup(root, workspace, worker)? {
        Some(proof) => {
            // Only a live, producer-bound independent sibling can start an erase.
            // An already-erased sibling must use its own saved checkpoint above.
            runtime_session_retention(root)
                .ensure_live(session)
                .map_err(retention_error)?;
            let binding = erased_parent_retained_bindings(root, workspace, worker, &proof)?
                .into_iter()
                .find(|binding| binding.session_id == session)
                .map(
                    |binding| crate::worker_backend::AdditionalSessionMaterialBinding::Retained {
                        root: worker_root.join("retained-sessions"),
                        segment: binding.active_segment_id,
                    },
                );
            if let Some(binding) = &binding {
                binding.verify(session).map_err(retention_error)?;
            }
            binding
        }
        None => crate::worker_backend::live_additional_session_material_binding(
            root,
            workspace,
            &crate::identity::WorkerRef::new(worker),
            session,
        )
        .map_err(|error| external_corrupt(&worker_root, &error.to_string()))?,
    };
    let Some(binding) = binding else {
        return Ok(None);
    };
    let selected = binding.source_path(session);
    let route = if selected
        == worker_root
            .join("retained-sessions")
            .join(session.to_string())
    {
        AdditionalEraseRoute::Retained
    } else {
        let relative = selected
            .strip_prefix(worker_root.join("external"))
            .map_err(|_| external_corrupt(&worker_root, "unmapped additional erase route"))?;
        let parts = relative.iter().collect::<Vec<_>>();
        if parts.len() != 3 || parts[1] != "children" {
            return Err(external_corrupt(
                &worker_root,
                "invalid external erase route",
            ));
        }
        let namespace = parts[0]
            .to_str()
            .ok_or_else(|| external_corrupt(&selected, "invalid erase namespace"))?
            .to_owned();
        let child_id = parts[2]
            .to_str()
            .and_then(|id| id.parse::<uuid::Uuid>().ok())
            .ok_or_else(|| external_corrupt(&selected, "invalid erase child identity"))?;
        let route = AdditionalEraseRoute::External {
            namespace,
            child_id,
        };
        if route.path(&worker_root, session)? != selected {
            return Err(external_corrupt(&selected, "noncanonical erase route"));
        }
        route
    };
    if saved.as_ref().is_some_and(|saved| saved.route != route) {
        return Err(external_corrupt(
            &record_path,
            "additional erase route changed",
        ));
    }
    if saved.is_none() {
        atomic_write_json(
            &record_path,
            &AdditionalEraseRecord {
                schema_version: 1,
                workspace_id: workspace.into(),
                worker_id: worker,
                session_id: session,
                route,
            },
            "save additional Session erase ownership",
        )?;
    }
    Ok(Some(selected))
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkerEraseRecord {
    schema_version: u32,
    worker_id: WorkerId,
    workspace_id: String,
    sessions: Vec<session_store::SessionId>,
}

fn worker_erase_record_path(root: &Path, worker: &Path) -> Result<PathBuf, RuntimeError> {
    let id: WorkerId = worker
        .file_name()
        .and_then(|id| id.to_str())
        .and_then(|id| id.parse().ok())
        .ok_or_else(|| external_corrupt(worker, "invalid Worker erase owner"))?;
    if worker != root.join("workers").join(id.to_string()) {
        return Err(external_corrupt(worker, "Worker erase route mismatch"));
    }
    Ok(root
        .join("retention/worker-erases")
        .join(format!("{id}.json")))
}

fn remove_worker_erase_sources(
    root: &Path,
    worker: &Path,
    sessions: &[session_store::SessionId],
    remove: impl FnOnce(&Path) -> std::io::Result<()>,
) -> Result<(), session_store::StoreError> {
    for session in sessions {
        remove_archived_session_copies(root, *session)?;
    }
    match remove(worker) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// Direct Worker deletion cannot bypass pins. Purge policy is not erase intent.
pub(crate) fn delete_worker_aggregate(
    runtime_root: &Path,
    worker_dir: &Path,
    intent: session_store::retention::SessionDeletionIntent,
) -> Result<(), RuntimeError> {
    delete_worker_aggregate_with_cleanup(runtime_root, worker_dir, intent, |path| {
        fs::remove_dir_all(path)
    })
}

fn delete_worker_aggregate_with_cleanup(
    runtime_root: &Path,
    worker_dir: &Path,
    intent: session_store::retention::SessionDeletionIntent,
    cleanup: impl FnOnce(&Path) -> std::io::Result<()>,
) -> Result<(), RuntimeError> {
    if intent == session_store::retention::SessionDeletionIntent::ErasePermanently {
        let path = worker_erase_record_path(runtime_root, worker_dir)?;
        let saved = match File::open(&path) {
            Ok(file) => {
                let mut bytes = Vec::new();
                file.take(65537).read_to_end(&mut bytes).map_err(|source| {
                    RuntimeError::StoreIo {
                        operation: "read Worker erase ownership",
                        path: path.clone(),
                        source,
                    }
                })?;
                if bytes.len() > 65536 {
                    return Err(external_corrupt(&path, "Worker erase record exceeds limit"));
                }
                Some(
                    serde_json::from_slice::<WorkerEraseRecord>(&bytes)
                        .map_err(|_| external_corrupt(&path, "invalid Worker erase record"))?,
                )
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(source) => {
                return Err(RuntimeError::StoreIo {
                    operation: "read Worker erase ownership",
                    path,
                    source,
                });
            }
        };
        if let Some(saved) = saved {
            if saved.schema_version != 1
                || saved.sessions.is_empty()
                || saved.sessions.len() > 1024
                || saved.workspace_id.is_empty()
                || worker_dir
                    .file_name()
                    .and_then(|id| id.to_str())
                    .and_then(|id| id.parse::<WorkerId>().ok())
                    != Some(saved.worker_id)
                || saved
                    .sessions
                    .iter()
                    .copied()
                    .collect::<BTreeSet<_>>()
                    .len()
                    != saved.sessions.len()
            {
                return Err(external_corrupt(&path, "Worker erase identity mismatch"));
            }
            // A saved checkpoint replaces only payload evidence already destroyed
            // by this erase. Current caller authority is still checked by Runtime.
            external_directory(&runtime_root.join("workers"))?;
            external_directory(worker_dir)?;
            let identity = worker_dir.join("worker.json");
            match fs::read(&identity) {
                Ok(bytes) => {
                    external_file(&identity)?;
                    let current: WorkerAggregateSnapshot =
                        serde_json::from_slice(&bytes).map_err(|_| {
                            external_corrupt(&identity, "invalid surviving Worker ownership")
                        })?;
                    if current.workspace_id.as_deref() != Some(saved.workspace_id.as_str()) {
                        return Err(external_corrupt(
                            &identity,
                            "Worker erase Workspace mismatch",
                        ));
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
                Err(source) => {
                    return Err(RuntimeError::StoreIo {
                        operation: "check Worker erase ownership",
                        path: identity,
                        source,
                    });
                }
            }
            let retention = runtime_session_retention(runtime_root);
            for session in &saved.sessions {
                match retention.ensure_live(*session) {
                    Err(session_store::StoreError::SessionErased(_)) => (),
                    Err(error) => return Err(retention_error(error)),
                    Ok(()) => {
                        return Err(external_corrupt(
                            &path,
                            "Worker erase checkpoint has live member",
                        ));
                    }
                }
            }
            return delete_sessions(&retention, &saved.sessions, intent, || {
                remove_worker_erase_sources(runtime_root, worker_dir, &saved.sessions, cleanup)
            })
            .map_err(retention_error);
        }
    }
    if !worker_dir.exists() {
        return Ok(());
    }
    let primary = aggregate_session_id(worker_dir)?;
    let retention = runtime_session_retention(runtime_root);
    let workspace = read_json::<WorkerAggregateSnapshot>(
        &worker_dir.join("worker.json"),
        "inspect retained Worker ownership",
    )?
    .workspace_id;
    // External publishers take the parent first. Inventory must be taken inside
    // that guard, not before it, or a newly published child could evade pins.
    let remove_children = || -> Result<(), session_store::StoreError> {
        let invalid = |error: RuntimeError| {
            session_store::StoreError::Io(std::io::Error::other(error.to_string()))
        };
        let mut sessions = match workspace.as_deref() {
            Some(workspace) => {
                let mut sessions = retained_bindings(runtime_root, worker_dir, workspace)
                    .map_err(invalid)?
                    .into_iter()
                    .map(|binding| binding.session_id)
                    .collect::<Vec<_>>();
                let external = external_session_bindings(worker_dir, workspace).map_err(invalid)?;
                if primary.is_none()
                    && external_directory(&worker_dir.join("external")).map_err(invalid)?
                {
                    return Err(invalid(external_corrupt(
                        worker_dir,
                        "external owner Session unavailable",
                    )));
                }
                sessions.extend(
                    external
                        .into_iter()
                        .filter_map(|binding| binding.session_id),
                );
                sessions
            }
            None if worker_dir.join("retained-sessions").exists()
                || external_directory(&worker_dir.join("external")).map_err(invalid)? =>
            {
                return Err(invalid(external_corrupt(
                    worker_dir,
                    "retained Session owner unavailable",
                )));
            }
            None => Vec::new(),
        };
        // Never recursively lock an aliased parent. External aliasing is rejected
        // during archive validation too, rather than treating it as another child.
        if sessions.iter().any(|session| Some(*session) == primary) {
            return Err(invalid(external_corrupt(
                worker_dir,
                "child Session aliases its parent",
            )));
        }
        sessions.sort();
        sessions.dedup();
        let remove = || -> Result<(), session_store::StoreError> {
            if intent == session_store::retention::SessionDeletionIntent::ErasePermanently {
                let all = primary
                    .iter()
                    .chain(sessions.iter())
                    .copied()
                    .collect::<Vec<_>>();
                if let (Some(workspace), Some(_)) = (workspace.as_deref(), primary) {
                    if all.len() > 1024 {
                        return Err(invalid(external_corrupt(
                            worker_dir,
                            "Worker erase membership exceeds limit",
                        )));
                    }
                    let path =
                        worker_erase_record_path(runtime_root, worker_dir).map_err(invalid)?;
                    let worker_id = worker_dir
                        .file_name()
                        .and_then(|id| id.to_str())
                        .and_then(|id| id.parse().ok())
                        .ok_or_else(|| {
                            invalid(external_corrupt(worker_dir, "Worker erase owner missing"))
                        })?;
                    // Every member's durable fence is established under the nested
                    // locks before saving membership and starting physical cleanup.
                    atomic_write_json(
                        &path,
                        &WorkerEraseRecord {
                            schema_version: 1,
                            worker_id,
                            workspace_id: workspace.into(),
                            sessions: all.clone(),
                        },
                        "save Worker erase ownership",
                    )
                    .map_err(invalid)?;
                }
                return remove_worker_erase_sources(runtime_root, worker_dir, &all, cleanup);
            }
            for session in primary.iter().chain(sessions.iter()) {
                match retention.ensure_live(*session) {
                    Err(session_store::StoreError::SessionErased(_)) => {
                        remove_archived_session_copies(runtime_root, *session)?;
                    }
                    result => result?,
                }
            }
            match cleanup(worker_dir) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error.into()),
            }
        };
        delete_sessions(&retention, &sessions, intent, remove)
    };
    delete_sessions(
        &retention,
        &primary.into_iter().collect::<Vec<_>>(),
        intent,
        remove_children,
    )
    .map_err(retention_error)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SubjectRemovalReceipt {
    Pending(WorkerRetentionExecutionRequest),
    Completed {
        request: WorkerRetentionExecutionRequest,
        receipt_sha256: String,
    },
}

#[derive(Clone, Copy)]
pub(crate) enum SubjectRemovalArchiveValidation {
    RetainedMaterial,
    ExplicitPurgeIdentity,
}

/// Filesystem provider for the canonical Runtime Worker aggregate.
#[derive(Clone, Debug)]
pub(crate) struct FsWorkerRetentionProvider {
    runtime_root: PathBuf,
}

impl FsWorkerRetentionProvider {
    pub(crate) fn new(runtime_root: impl Into<PathBuf>) -> Self {
        Self {
            runtime_root: runtime_root.into(),
        }
    }

    pub(crate) fn has_no_retention_receipt(
        &self,
        request: &WorkerRetentionExecutionRequest,
    ) -> Result<bool, RuntimeError> {
        validate_request(request)?;
        let receipt = read_operation_receipt(&self.operation_path(&request.operation_id)?)?;
        if let Some(receipt) = receipt {
            validate_receipt_request(&receipt, request)?;
            return Ok(false);
        }
        Ok(true)
    }

    pub(crate) fn completed_for(
        &self,
        request: &WorkerRetentionExecutionRequest,
    ) -> Result<Option<WorkerRetentionExecutionResult>, RuntimeError> {
        validate_request(request)?;
        let _lock = self.lock_operations()?;
        let path = self.operation_path(&request.operation_id)?;
        let Some(receipt) = self.normalized_receipt(&path)? else {
            return Ok(None);
        };
        validate_receipt_request(&receipt, request)?;
        Ok(receipt.result.source_removed.then_some(receipt.result))
    }

    fn lock_operations(&self) -> Result<File, RuntimeError> {
        let path = self.runtime_root.join(RETENTION_LOCK);
        let lock = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(&path)
            .map_err(|source| RuntimeError::StoreIo {
                operation: "lock Worker retention receipts",
                path: path.clone(),
                source,
            })?;
        lock.lock().map_err(|source| RuntimeError::StoreIo {
            operation: "lock Worker retention receipts",
            path,
            source,
        })?;
        Ok(lock)
    }

    // Only called while holding the retention lock. Normalize the operation,
    // not the removed execution: no Stop observations or identities are invented.
    fn normalized_receipt(
        &self,
        path: &Path,
    ) -> Result<Option<RetentionOperationReceipt>, RuntimeError> {
        let Some(mut receipt) = read_operation_receipt(path)? else {
            return Ok(None);
        };
        if path != self.operation_path(&receipt.request.operation_id)? {
            return Err(RuntimeError::InvalidRequest(
                "Removal receipt path identity mismatch".into(),
            ));
        }
        if receipt.result.source_removed {
            self.ensure_removal_source_absent(receipt.request.worker_id)?;
        }
        if let Some(archive) = &receipt.result.archive {
            self.validate_removal_archive(archive)?;
        }
        if receipt.schema_version != OPERATION_SCHEMA_VERSION {
            receipt.schema_version = OPERATION_SCHEMA_VERSION;
            atomic_write_json(path, &receipt, "normalize Worker retention receipt")?;
        }
        Ok(Some(receipt))
    }

    fn ensure_removal_source_absent(&self, worker_id: WorkerId) -> Result<(), RuntimeError> {
        match fs::symlink_metadata(self.worker_dir(worker_id)) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(source) => Err(RuntimeError::StoreIo {
                operation: "inspect completed removal source",
                path: self.worker_dir(worker_id),
                source,
            }),
            Ok(_) => Err(RuntimeError::InvalidRequest(
                "Completed removal conflicts with a present Worker aggregate".into(),
            )),
        }
    }

    // The immutable ingestion manifest is not proof that its material survives.
    // Use the migration-aware storage checksum unless every member was explicitly
    // erased under its own Session identity. Partial erasure cannot attest the
    // remaining bytes against a whole-archive checksum; leave it unresolved.
    fn validate_removal_archive(
        &self,
        archive: &WorkerSessionArchiveManifest,
    ) -> Result<(), RuntimeError> {
        let sessions = self.validate_removal_archive_identity(archive)?;
        let archive_dir = self.archive_dir(&archive.archive_id)?;
        let retention = runtime_session_retention(&self.runtime_root);
        let mut all_erased = true;
        for session in sessions {
            match retention.ensure_live(session) {
                Ok(()) => all_erased = false,
                Err(session_store::StoreError::SessionErased(id)) if id == session => (),
                Err(error) => return Err(retention_error(error)),
            }
        }
        if !all_erased {
            validate_existing_archive(&archive_dir, archive, false)?;
        }
        Ok(())
    }

    fn validate_removal_archive_identity(
        &self,
        archive: &WorkerSessionArchiveManifest,
    ) -> Result<Vec<session_store::SessionId>, RuntimeError> {
        let (saved, _) = self.session_archive_identity(&archive.archive_id)?;
        if saved != *archive {
            return Err(RuntimeError::InvalidRequest(
                "Removal archive receipt mismatch".into(),
            ));
        }
        let archive_dir = self.archive_dir(&archive.archive_id)?;
        // Even permanent erasure must not hide a contradictory storage identity.
        archive_storage(&archive_dir, archive)?;
        let primary = archive
            .source_session_id
            .parse::<session_store::SessionId>()
            .map_err(|_| RuntimeError::InvalidRequest("Invalid removal Session identity".into()))?;
        let mut sessions = vec![primary];
        for binding in &archive.retained_sessions {
            if binding.owner.workspace_id != archive.workspace_id
                || binding.owner.worker_id != archive.source_worker_id.to_string()
            {
                return Err(RuntimeError::InvalidRequest(
                    "Removal retained Session owner mismatch".into(),
                ));
            }
            sessions.push(binding.session_id);
        }
        sessions.extend(
            archive_external_bindings(&archive_dir, archive)?
                .into_iter()
                .filter_map(|binding| binding.session_id),
        );
        Ok(sessions)
    }

    // Subject erasure needs historical success, not a promise that the whole
    // ingestion payload survives an authorized partial erasure. Still reject
    // missing live members: erasing one Session never excuses losing a sibling.
    // This check is deliberately not used by completed_for or execute.
    fn validate_subject_removal_archive(
        &self,
        archive: &WorkerSessionArchiveManifest,
    ) -> Result<(), RuntimeError> {
        use session_store::Store;

        let sessions = self.validate_removal_archive_identity(archive)?;
        let retention = runtime_session_retention(&self.runtime_root);
        let mut live = Vec::new();
        for session in &sessions {
            match retention.ensure_live(*session) {
                Ok(()) => live.push(*session),
                Err(session_store::StoreError::SessionErased(id)) if id == *session => (),
                Err(error) => return Err(retention_error(error)),
            }
        }
        let archive_dir = self.archive_dir(&archive.archive_id)?;
        if live.len() == sessions.len() {
            validate_existing_archive(&archive_dir, archive, false)?;
            return Ok(());
        }
        let external = archive_external_bindings(&archive_dir, archive)?;
        for session in live {
            let external_binding = external
                .iter()
                .find(|binding| binding.session_id == Some(session));
            let binding = archive
                .retained_sessions
                .iter()
                .find(|b| b.session_id == session);
            let root = match (external_binding, binding) {
                (Some(external), _) => external
                    .aggregate(&archive_dir.join("session"))
                    .join("session"),
                (_, Some(_)) => archive_dir
                    .join("session/retained-sessions")
                    .join(session.to_string()),
                _ => archive_dir.join("session"),
            };
            if let Some(external) = external_binding.filter(|binding| !binding.materialized) {
                let aggregate = external.aggregate(&archive_dir.join("session"));
                external_file(&aggregate.join("metadata.json"))?;
                let metadata: session_store::WorkerMetadata = read_json(
                    &aggregate.join("metadata.json"),
                    "inspect pending removal Session",
                )?;
                if !external_directory(&root)?
                    || !collect_files(&root, "inspect pending removal Session")?.is_empty()
                    || metadata
                        .active
                        .as_ref()
                        .map(|active| (active.session_id, active.segment_id))
                        != Some((session, None))
                {
                    return Err(external_corrupt(
                        &aggregate,
                        "pending removal Session material mismatch",
                    ));
                }
                continue;
            }
            let identity: CanonicalSessionManifest =
                read_json(&root.join("session.json"), "inspect live removal Session")?;
            if identity.session_id != session.to_string() {
                return Err(RuntimeError::InvalidRequest(
                    "Removal Session identity mismatch".into(),
                ));
            }
            let store = session_store::WorkerSessionStore::open_read_only(&root)
                .map_err(retention_error)?;
            let segments = store.list_segments(session).map_err(retention_error)?;
            let active = external_binding
                .and_then(|binding| binding.active_segment_id)
                .or_else(|| binding.map(|b| b.active_segment_id))
                .or_else(|| {
                    (external_binding.is_none() && binding.is_none())
                        .then_some(archive.source_active_segment_id)
                        .flatten()
                });
            if segments.is_empty() || active.is_some_and(|id| !segments.contains(&id)) {
                return Err(retention_error(
                    session_store::StoreError::SessionSourceMissing(session),
                ));
            }
            for segment in segments {
                store.read_all(session, segment).map_err(retention_error)?;
            }
        }
        Ok(())
    }

    /// Caller holds the Worker operation lock and has verified the durable
    /// Subject deletion fence. Never execute/recover a missing or pending receipt
    /// here: the original canonical operation must have completed first.
    #[cfg(test)]
    pub(crate) fn purge_subject_job_removal(
        &self,
        request: &WorkerRetentionExecutionRequest,
    ) -> Result<(), RuntimeError> {
        self.purge_subject_job_removal_with_cleanup(request, |path| fs::remove_dir_all(path))
    }

    pub(crate) fn purge_subject_job_removal_with_cleanup(
        &self,
        request: &WorkerRetentionExecutionRequest,
        remove: impl Fn(&Path) -> std::io::Result<()>,
    ) -> Result<(), RuntimeError> {
        validate_request(request)?;
        let lock_path = self.runtime_root.join(RETENTION_LOCK);
        let lock = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(&lock_path)
            .map_err(|source| RuntimeError::StoreIo {
                operation: "lock Subject Job removal purge",
                path: lock_path.clone(),
                source,
            })?;
        lock.lock().map_err(|source| RuntimeError::StoreIo {
            operation: "lock Subject Job removal purge",
            path: lock_path,
            source,
        })?;
        // Explicit whole-Subject erasure owns the remaining copies, including
        // partially erased material. It validates historical identity, not current
        // preservation, and must never normalize or complete an unproven receipt.
        let receipt = read_operation_receipt(&self.operation_path(&request.operation_id)?)?
            .ok_or_else(|| {
                RuntimeError::InvalidRequest("Canonical removal receipt missing".into())
            })?;
        validate_receipt_request(&receipt, request)?;
        let result = &receipt.result;
        if !result.source_removed
            || result.worker_id != request.worker_id
            || result.session_disposition != request.session_disposition
            || result.diagnostics_disposition != request.diagnostics_disposition
            || result.diagnostics_retained
                != (request.diagnostics_disposition == DiagnosticsDisposition::Retain)
            || result.archive.is_some()
                != (request.session_disposition == SessionDisposition::Archive)
        {
            return Err(RuntimeError::InvalidRequest(
                "Canonical removal is not an exact successful receipt".into(),
            ));
        }
        self.ensure_removal_source_absent(request.worker_id)?;
        let mut sessions = if let Some(manifest) = &result.archive {
            self.validate_removal_archive_identity(manifest)?
        } else {
            Vec::new()
        };
        sessions.sort();
        sessions.dedup();
        let erase = || -> Result<(), session_store::StoreError> {
            erase_operation_diagnostics(
                &self.runtime_root,
                &request.workspace_id,
                &request.source_runtime_id,
                request.worker_id,
                &request.operation_id,
                &request.input_fingerprint,
            )?;
            if let Some(manifest) = &result.archive {
                erase_removal_session_copies(&self.runtime_root, manifest, &remove)?;
            }
            Ok(())
        };
        // Diagnostics-only old Purge operations have no archive Session IDs.
        // Their permanent Worker fence and immutable completed receipt still
        // prevent execution/re-publication under this provider's retention lock.
        // Archived operations fence every retained Session before erasing copies.
        delete_sessions(
            &runtime_session_retention(&self.runtime_root),
            &sessions,
            session_store::retention::SessionDeletionIntent::ErasePermanently,
            erase,
        )
        .map_err(retention_error)?;
        Ok(())
    }

    pub(crate) fn snapshot(
        &self,
        workspace_id: &str,
        runtime_id: &str,
    ) -> Result<WorkerRetentionInventorySnapshot, RuntimeError> {
        fs::create_dir_all(&self.runtime_root).map_err(|source| RuntimeError::StoreIo {
            operation: "prepare Worker retention inventory",
            path: self.runtime_root.clone(),
            source,
        })?;
        let lock_path = self.runtime_root.join(RETENTION_LOCK);
        let lock = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(&lock_path)
            .map_err(|source| RuntimeError::StoreIo {
                operation: "lock Worker retention inventory",
                path: lock_path.clone(),
                source,
            })?;
        lock.lock().map_err(|source| RuntimeError::StoreIo {
            operation: "lock Worker retention inventory",
            path: lock_path,
            source,
        })?;
        let workers_root = self.runtime_root.join("workers");
        if !workers_root.is_dir() {
            return Ok(WorkerRetentionInventorySnapshot::new(
                workspace_id.to_string(),
                runtime_id.to_string(),
                Vec::new(),
                Vec::new(),
            ));
        }
        let mut entries = fs::read_dir(&workers_root)
            .map_err(|source| RuntimeError::StoreIo {
                operation: "scan Worker retention inventory",
                path: workers_root.clone(),
                source,
            })?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|source| RuntimeError::StoreIo {
                operation: "scan Worker retention inventory",
                path: workers_root.clone(),
                source,
            })?;
        entries.sort_by_key(|entry| entry.file_name());
        let mut workers = Vec::new();
        let mut diagnostics = Vec::new();
        for entry in entries {
            let raw_id = entry.file_name().to_string_lossy().to_string();
            let bounded_id = bounded_diagnostic_id(&raw_id);
            let file_type = match entry.file_type() {
                Ok(file_type) => file_type,
                Err(_) => {
                    diagnostics.push(runtime_aggregate_diagnostic(
                        &bounded_id,
                        "aggregate_metadata_unreadable",
                    ));
                    continue;
                }
            };
            if !file_type.is_dir() || file_type.is_symlink() {
                diagnostics.push(runtime_aggregate_diagnostic(
                    &bounded_id,
                    "aggregate_entry_unsupported",
                ));
                continue;
            }
            let Ok(worker_id) = raw_id.parse::<WorkerId>() else {
                diagnostics.push(runtime_aggregate_diagnostic(
                    &bounded_id,
                    "aggregate_worker_id_invalid",
                ));
                continue;
            };
            let worker_dir = self.worker_dir(worker_id);
            let snapshot: WorkerAggregateSnapshot = match read_json(
                &worker_dir.join("worker.json"),
                "scan Worker retention inventory",
            ) {
                Ok(snapshot) => snapshot,
                Err(_) => {
                    diagnostics.push(runtime_aggregate_diagnostic(
                        &bounded_id,
                        "aggregate_worker_record_corrupt",
                    ));
                    continue;
                }
            };
            if snapshot.workspace_id.as_deref() != Some(workspace_id) {
                diagnostics.push(runtime_aggregate_diagnostic(
                    &bounded_id,
                    "aggregate_workspace_mismatch",
                ));
                continue;
            }
            match self.inventory(workspace_id, runtime_id, worker_id) {
                Ok(item) => workers.push(item),
                Err(_) => diagnostics.push(runtime_aggregate_diagnostic(
                    &bounded_id,
                    "aggregate_session_inventory_failed",
                )),
            }
        }
        workers.sort_by_key(|item| item.worker_id);
        diagnostics.sort_by(|left, right| {
            (&left.worker_id, &left.category).cmp(&(&right.worker_id, &right.category))
        });
        Ok(WorkerRetentionInventorySnapshot::new(
            workspace_id.to_string(),
            runtime_id.to_string(),
            workers,
            diagnostics,
        ))
    }

    /// Read an exact completed removal, normalizing legacy success once under
    /// its original operation. Shutdown is retained history, not a completion gate.
    /// The caller holds the Worker lock and permanent Subject deletion fence.
    #[cfg(test)]
    pub(crate) fn subject_completed_removal(
        &self,
        deletion: &runtime_api::SubjectDeleteWorkerRequest,
        runtime_id: &str,
        expected: Option<(&WorkerRetentionExecutionRequest, &str)>,
    ) -> Result<(WorkerRetentionExecutionRequest, String), RuntimeError> {
        match self.subject_removal_if_present(
            deletion,
            Some(runtime_id),
            expected,
            None,
            SubjectRemovalArchiveValidation::RetainedMaterial,
        )? {
            Some(SubjectRemovalReceipt::Completed {
                request,
                receipt_sha256,
            }) => Ok((request, receipt_sha256)),
            _ => Err(RuntimeError::InvalidRequest(
                "Missing or mismatched completed canonical removal receipt".into(),
            )),
        }
    }

    pub(crate) fn subject_removal_if_present(
        &self,
        deletion: &runtime_api::SubjectDeleteWorkerRequest,
        runtime_id: Option<&str>,
        expected: Option<(&WorkerRetentionExecutionRequest, &str)>,
        expected_pending: Option<&WorkerRetentionExecutionRequest>,
        archive_validation: SubjectRemovalArchiveValidation,
    ) -> Result<Option<SubjectRemovalReceipt>, RuntimeError> {
        let invalid = || {
            RuntimeError::InvalidRequest(
                "Missing or mismatched completed canonical removal receipt".into(),
            )
        };
        let missing = || {
            if expected.is_some() || expected_pending.is_some() {
                Err(invalid())
            } else {
                Ok(None)
            }
        };
        let _lock = self.lock_operations()?;
        let operations = self.runtime_root.join("retention/operations");
        let entries = match fs::read_dir(&operations) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return missing(),
            Err(source) => {
                return Err(RuntimeError::StoreIo {
                    operation: "read Subject removal history",
                    path: operations,
                    source,
                });
            }
        };
        // Discover first, before writing any normalization. Multiple removals of
        // one Worker ID are ambiguous generation history, not interchangeable successes.
        let mut found = None;
        for entry in entries {
            let path = entry
                .map_err(|source| RuntimeError::StoreIo {
                    operation: "read Subject removal history",
                    path: operations.clone(),
                    source,
                })?
                .path();
            if path.extension().and_then(|value| value.to_str()) != Some("json") {
                continue;
            }
            let receipt = read_operation_receipt(&path)?.ok_or_else(&invalid)?;
            if receipt.request.worker_id != deletion.worker_id {
                continue;
            }
            if found.is_some() {
                return Err(invalid());
            }
            let request = &receipt.request;
            let digest = receipt.identity_sha256()?;
            if path != self.operation_path(&request.operation_id)?
                || request.workspace_id != deletion.workspace_id
                || Some(request.source_runtime_id.as_str()) != runtime_id
                || expected.is_some_and(|(saved, hash)| {
                    saved != request || hash != digest || !receipt.result.source_removed
                })
                || expected_pending.is_some_and(|saved| saved != request)
                || receipt
                    .create_fingerprint
                    .as_deref()
                    .is_some_and(|saved| saved != deletion.create_fingerprint)
                || receipt
                    .shutdown
                    .as_ref()
                    .is_some_and(|saved| saved.create_fingerprint != deletion.create_fingerprint)
            {
                return Err(invalid());
            }
            found = Some((path, receipt.request, digest));
        }
        let Some((path, request, digest)) = found else {
            return missing();
        };
        // Legacy receipts predate create fingerprint retention. Their immutable
        // Workspace/Runtime/Worker identity and unique removal operation bind the
        // Backend-selected allocation; the Subject fence keeps exact fingerprint
        // retries exclusive. Do not claim a missing historical fingerprint was observed.
        let mut receipt = read_operation_receipt(&path)?.ok_or_else(invalid)?;
        self.ensure_removal_source_absent(request.worker_id)?;
        if let Some(archive) = &receipt.result.archive {
            self.validate_removal_archive_identity(archive)?;
        }
        if !receipt.result.source_removed {
            // A pending child can resume its original operation, but is neither
            // a completed removal nor authority for additional physical erasure.
            return Ok(Some(SubjectRemovalReceipt::Pending(request)));
        }
        if matches!(
            archive_validation,
            SubjectRemovalArchiveValidation::RetainedMaterial
        ) {
            if let Some(archive) = &receipt.result.archive {
                self.validate_subject_removal_archive(archive)?;
            }
        }
        if receipt.schema_version != OPERATION_SCHEMA_VERSION {
            receipt.schema_version = OPERATION_SCHEMA_VERSION;
            atomic_write_json(&path, &receipt, "normalize Subject removal receipt")?;
        }
        Ok(Some(SubjectRemovalReceipt::Completed {
            request,
            receipt_sha256: digest,
        }))
    }

    pub(crate) fn recover_after_source_removal(
        &self,
        request: &WorkerRetentionExecutionRequest,
    ) -> Result<WorkerRetentionExecutionResult, RuntimeError> {
        if self
            .worker_dir(request.worker_id)
            .try_exists()
            .map_err(|source| RuntimeError::StoreIo {
                operation: "inspect original removal source",
                path: self.worker_dir(request.worker_id),
                source,
            })?
        {
            return Err(RuntimeError::WorkerNotFound {
                worker_id: request.worker_id,
            });
        }
        self.execute(request)
    }

    fn worker_dir(&self, worker_id: WorkerId) -> PathBuf {
        self.runtime_root
            .join("workers")
            .join(worker_id.to_string())
    }

    fn operation_path(&self, operation_id: &str) -> Result<PathBuf, RuntimeError> {
        validate_id("operation_id", operation_id)?;
        Ok(self
            .runtime_root
            .join("retention")
            .join("operations")
            .join(format!("{operation_id}.json")))
    }

    fn archive_dir(&self, archive_id: &str) -> Result<PathBuf, RuntimeError> {
        validate_id("archive_id", archive_id)?;
        Ok(self
            .runtime_root
            .join("archives")
            .join("workers")
            .join(archive_id))
    }

    pub(crate) fn session_archive(
        &self,
        archive_id: &str,
    ) -> Result<(WorkerSessionArchiveManifest, PathBuf), RuntimeError> {
        let (manifest, session_root) = self.session_archive_contents(archive_id)?;
        session_store::WorkerSessionStore::open_read_only(&session_root).map_err(|_| {
            RuntimeError::StoreCorrupt {
                operation: "read Worker Session archive",
                path: session_root.clone(),
                message: "archive Session is unavailable in the current schema".into(),
            }
        })?;
        Ok((manifest, session_root))
    }

    /// Verify aggregate integrity without requiring a materialized primary.
    /// Each selected Session reader still admits only its own current schema;
    /// a pending parent must not make a materialized child unavailable.
    pub(crate) fn session_archive_contents(
        &self,
        archive_id: &str,
    ) -> Result<(WorkerSessionArchiveManifest, PathBuf), RuntimeError> {
        let (manifest, session_root) = self.session_archive_identity(archive_id)?;
        let archive_dir = self.archive_dir(archive_id)?;
        let manifest = validate_existing_archive(&archive_dir, &manifest, false)?;
        Ok((manifest, session_root))
    }

    pub(crate) fn session_archive_identity(
        &self,
        archive_id: &str,
    ) -> Result<(WorkerSessionArchiveManifest, PathBuf), RuntimeError> {
        let archive_dir = self.archive_dir(archive_id)?;
        let manifest: WorkerSessionArchiveManifest = read_json(
            &archive_dir.join("manifest.json"),
            "read Worker Session archive",
        )?;
        validate_archive_identity(&archive_dir, &manifest)?;
        Ok((manifest, archive_dir.join("session")))
    }

    fn diagnostics_dir(&self, operation_id: &str) -> Result<PathBuf, RuntimeError> {
        validate_id("operation_id", operation_id)?;
        Ok(self
            .runtime_root
            .join("archives")
            .join("diagnostics")
            .join(operation_id))
    }
}

impl WorkerRetentionProvider for FsWorkerRetentionProvider {
    fn inventory(
        &self,
        workspace_id: &str,
        runtime_id: &str,
        worker_id: WorkerId,
    ) -> Result<WorkerRetentionInventory, RuntimeError> {
        let worker_dir = self.worker_dir(worker_id);
        if !worker_dir.is_dir() {
            return Err(RuntimeError::WorkerNotFound { worker_id });
        }
        let worker: WorkerAggregateSnapshot = read_json(
            &worker_dir.join("worker.json"),
            "inventory Worker retention",
        )?;
        if worker.workspace_id.as_deref() != Some(workspace_id) {
            return Err(RuntimeError::WorkerNotFound { worker_id });
        }
        let retention = runtime_session_retention(&self.runtime_root);
        let primary = aggregate_session_id(&worker_dir)?;
        #[cfg(feature = "fs-store")]
        if let Some(primary) = primary {
            match retention.ensure_live(primary) {
                Ok(()) => (),
                Err(session_store::StoreError::SessionErased(id)) if id == primary => {
                    // Removal planning still needs the erased identity and remaining
                    // costs. This is cleanup metadata, never live read/Archive admission.
                    let owner = session_store::worker_sources::WorkerSessionSources::new(
                        &self.runtime_root,
                        session_store::worker_sources::WorkerSessionOwner {
                            workspace_id: workspace_id.into(),
                            worker_id: worker_id.to_string(),
                        },
                    )
                    .map_err(retention_error)?;
                    let _publication = owner.lock_exclusive().map_err(retention_error)?;
                    if aggregate_session_id(&worker_dir)? != Some(primary) {
                        return Err(external_corrupt(
                            &worker_dir,
                            "erased cleanup identity changed",
                        ));
                    }
                    let proof = crate::runtime::erased_parent_cleanup(
                        &self.runtime_root,
                        workspace_id,
                        worker_id,
                    )?
                    .ok_or_else(|| {
                        external_corrupt(&worker_dir, "erased cleanup identity changed")
                    })?;
                    let mut guards = Vec::new();
                    let mut bytes = 0_u64;
                    for binding in erased_parent_retained_bindings(
                        &self.runtime_root,
                        workspace_id,
                        worker_id,
                        &proof,
                    )? {
                        let path = worker_dir
                            .join("retained-sessions")
                            .join(binding.session_id.to_string());
                        match retention.lock_live(binding.session_id) {
                            Ok(guard) => {
                                guards.push(guard);
                                crate::worker_backend::AdditionalSessionMaterialBinding::Retained {
                                    root: worker_dir.join("retained-sessions"),
                                    segment: binding.active_segment_id,
                                }
                                .verify(binding.session_id)
                                .map_err(retention_error)?;
                            }
                            Err(session_store::StoreError::SessionErased(id))
                                if id == binding.session_id =>
                            {
                                if live_additional_erase_path(
                                    &self.runtime_root,
                                    workspace_id,
                                    worker_id,
                                    id,
                                )? != Some(path.clone())
                                {
                                    return Err(external_corrupt(
                                        &path,
                                        "sibling cleanup ownership missing",
                                    ));
                                }
                            }
                            Err(error) => return Err(retention_error(error)),
                        }
                        for (_, file) in collect_files(&path, "inventory erased Worker cleanup")? {
                            bytes = bytes.saturating_add(file_len(
                                &file,
                                "inventory erased Worker cleanup",
                            )?);
                        }
                    }
                    let diagnostics_bytes =
                        diagnostics_files(&worker_dir, "inventory Worker retention")?
                            .into_iter()
                            .try_fold(0_u64, |total, path| {
                                file_len(&path, "inventory Worker retention")
                                    .map(|size| total.saturating_add(size))
                            })?;
                    return Ok(WorkerRetentionInventory {
                        workspace_id: workspace_id.into(),
                        runtime_id: runtime_id.into(),
                        worker_id,
                        session_id: Some(primary.to_string()),
                        segment_ids: Vec::new(),
                        session_bytes: bytes,
                        diagnostics_bytes,
                    });
                }
                Err(error) => return Err(retention_error(error)),
            }
        }
        let _parent = primary
            .map(|session| retention.lock_live(session))
            .transpose()
            .map_err(retention_error)?;
        let external = external_session_bindings(&worker_dir, workspace_id)?;
        if primary.is_none() && external_directory(&worker_dir.join("external"))? {
            return Err(external_corrupt(
                &worker_dir,
                "external owner Session unavailable",
            ));
        }
        for binding in &external {
            if let Some(session) = binding.session_id {
                retention.ensure_live(session).map_err(retention_error)?;
            }
        }
        let external_bytes = collect_files(
            &worker_dir.join("external"),
            "inventory external Feature Sessions",
        )?
        .into_iter()
        .try_fold(0_u64, |total, (_, path)| {
            file_len(&path, "inventory external Feature Sessions")
                .map(|size| total.saturating_add(size))
        })?;
        let session_dir = worker_dir.join("session");
        let (session_id, segment_ids, session_bytes) =
            if unmaterialized_session(&worker_dir, workspace_id)?.is_some() {
                (None, Vec::new(), 0)
            } else if session_dir.is_dir() {
                let manifest: CanonicalSessionManifest = read_json(
                    &session_dir.join("session.json"),
                    "inventory Worker retention",
                )?;
                let files = collect_files(&session_dir, "inventory Worker retention")?;
                let mut segment_ids = BTreeSet::new();
                let mut bytes = 0_u64;
                for (relative, path) in files {
                    bytes = bytes.saturating_add(file_len(&path, "inventory Worker retention")?);
                    if let Some(name) = relative.file_name().and_then(|value| value.to_str()) {
                        let segment = name
                            .strip_suffix(".trace.jsonl")
                            .or_else(|| name.strip_suffix(".jsonl"));
                        if let Some(segment) = segment {
                            segment_ids.insert(segment.to_string());
                        }
                    }
                }
                (
                    Some(manifest.session_id),
                    segment_ids.into_iter().collect(),
                    bytes,
                )
            } else {
                (None, Vec::new(), 0)
            };
        let diagnostics_bytes = diagnostics_files(&worker_dir, "inventory Worker retention")?
            .into_iter()
            .try_fold(0_u64, |total, path| {
                file_len(&path, "inventory Worker retention").map(|size| total.saturating_add(size))
            })?;
        Ok(WorkerRetentionInventory {
            workspace_id: workspace_id.to_string(),
            runtime_id: runtime_id.to_string(),
            worker_id,
            session_id,
            segment_ids,
            session_bytes: session_bytes.saturating_add(external_bytes),
            diagnostics_bytes,
        })
    }

    fn execute(
        &self,
        request: &WorkerRetentionExecutionRequest,
    ) -> Result<WorkerRetentionExecutionResult, RuntimeError> {
        self.execute_with_shutdown(request, None)
    }
}

impl FsWorkerRetentionProvider {
    #[cfg(test)]
    pub(crate) fn commit_session_archive_fixture(
        &self,
        request: &WorkerRetentionExecutionRequest,
    ) -> Result<WorkerSessionArchiveManifest, RuntimeError> {
        // Storage fixtures have no concurrent publishers. Exercise the general
        // archiver without inventing a Runtime freeze or removal receipt.
        commit_session_archive(self, request, &self.worker_dir(request.worker_id))
    }

    // Optional termination retains submissions and diagnostics for the original
    // operation. Settled state, not this historical payload, authorizes removal.
    pub(crate) fn execute_with_shutdown(
        &self,
        request: &WorkerRetentionExecutionRequest,
        shutdown: Option<RetainedWorkerShutdown>,
    ) -> Result<WorkerRetentionExecutionResult, RuntimeError> {
        let _total = removal_timing::Stage::start(request, "runtime_storage_total");
        validate_request(request)?;
        fs::create_dir_all(&self.runtime_root).map_err(|source| RuntimeError::StoreIo {
            operation: "prepare Worker retention",
            path: self.runtime_root.clone(),
            source,
        })?;
        let lock_path = self.runtime_root.join(RETENTION_LOCK);
        let lock_wait = removal_timing::Stage::start(request, "retention_lock_wait");
        let lock = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(&lock_path)
            .map_err(|source| RuntimeError::StoreIo {
                operation: "lock Worker retention",
                path: lock_path.clone(),
                source,
            })?;
        lock.lock().map_err(|source| RuntimeError::StoreIo {
            operation: "lock Worker retention",
            path: lock_path,
            source,
        })?;
        drop(lock_wait);

        let receipt_check = removal_timing::Stage::start(request, "normalized_receipt");
        let pending = self.normalized_receipt(&self.operation_path(&request.operation_id)?)?;
        if let Some(receipt) = &pending {
            validate_receipt_request(receipt, request)?;
            if receipt.result.source_removed {
                return Ok(receipt.result.clone());
            }
            if receipt.shutdown.is_some()
                && shutdown.is_some()
                && self.worker_dir(request.worker_id).is_dir()
                && receipt.shutdown != shutdown
            {
                return Err(RuntimeError::InvalidRequest(
                    "Canonical removal original shutdown changed".into(),
                ));
            }
        }
        drop(receipt_check);

        let worker_dir = self.worker_dir(request.worker_id);
        if !worker_dir.is_dir() {
            if let Some(mut receipt) = pending {
                // A prior attempt durably committed all disposition evidence and
                // removed the aggregate, then stopped before finalizing its receipt.
                let removal = removal_timing::Stage::start(request, "remove_and_sync");
                sync_directory(
                    &self.runtime_root.join("workers"),
                    "recover removed Worker aggregate",
                )?;
                drop(removal);
                receipt.result.source_removed = true;
                let _receipt_write = removal_timing::Stage::start(request, "final_receipt_write");
                atomic_write_json(
                    &self.operation_path(&request.operation_id)?,
                    &receipt,
                    "recover Worker retention receipt",
                )?;
                return Ok(receipt.result);
            }
            return Err(RuntimeError::WorkerNotFound {
                worker_id: request.worker_id,
            });
        }
        let snapshot: WorkerAggregateSnapshot =
            read_json(&worker_dir.join("worker.json"), "execute Worker retention")?;
        if snapshot.workspace_id.as_deref() != Some(request.workspace_id.as_str()) {
            return Err(RuntimeError::WorkerNotFound {
                worker_id: request.worker_id,
            });
        }
        if pending
            .as_ref()
            .and_then(|receipt| receipt.create_fingerprint.as_ref())
            .is_some_and(|saved| snapshot.create_fingerprint().as_ref() != Some(saved))
        {
            return Err(RuntimeError::InvalidRequest(
                "Pending removal Worker generation changed".into(),
            ));
        }
        // A pending Purge may finish after explicit primary/sibling erasures.
        // This is not ordinary inventory or permission to create a new removal:
        // request/generation/shutdown checks above still bind the original receipt.
        #[cfg(feature = "fs-store")]
        let _cleanup_publication = if pending.is_some()
            && request.session_disposition == SessionDisposition::Purge
        {
            let owner = session_store::worker_sources::WorkerSessionSources::new(
                &self.runtime_root,
                session_store::worker_sources::WorkerSessionOwner {
                    workspace_id: request.workspace_id.clone(),
                    worker_id: request.worker_id.to_string(),
                },
            )
            .map_err(retention_error)?;
            let lock = owner.lock_exclusive().map_err(retention_error)?;
            if let Some(proof) = crate::runtime::erased_parent_cleanup(
                &self.runtime_root,
                &request.workspace_id,
                request.worker_id,
            )? {
                if pending
                    .as_ref()
                    .and_then(|receipt| receipt.shutdown.as_ref())
                    .is_none()
                {
                    return Err(RuntimeError::InvalidRequest(
                        "Erased-source continuation requires the original shutdown receipt".into(),
                    ));
                }
                for binding in erased_parent_retained_bindings(
                    &self.runtime_root,
                    &request.workspace_id,
                    request.worker_id,
                    &proof,
                )? {
                    match runtime_session_retention(&self.runtime_root)
                        .ensure_live(binding.session_id)
                    {
                        Ok(()) => (), // Ordinary aggregate deletion still checks this sibling's pins.
                        Err(session_store::StoreError::SessionErased(id))
                            if id == binding.session_id =>
                        {
                            // An erased sibling's own checkpoint, not the parent's,
                            // must account for its possibly destroyed original.
                            if live_additional_erase_path(
                                &self.runtime_root,
                                &request.workspace_id,
                                request.worker_id,
                                id,
                            )? != Some(worker_dir.join("retained-sessions").join(id.to_string()))
                            {
                                return Err(external_corrupt(
                                    &worker_dir,
                                    "sibling cleanup ownership missing",
                                ));
                            }
                        }
                        Err(error) => return Err(retention_error(error)),
                    }
                }
            }
            Some(lock)
        } else {
            None
        };
        // Transfer keeps the same Session pin/fence namespace. Hold its lock
        // across verified archive publication and aggregate removal. A policy
        // purge instead uses ordinary deletion and must reject outstanding pins.
        let retention = runtime_session_retention(&self.runtime_root);
        let transfer_guard = if request.session_disposition == SessionDisposition::Archive {
            let primary = aggregate_session_id(&worker_dir)?;
            let mut guards = primary
                .map(|session| retention.lock_live(session))
                .transpose()
                .map_err(retention_error)?
                .into_iter()
                .collect::<Vec<_>>();
            let external = external_session_bindings(&worker_dir, &request.workspace_id)?;
            if primary.is_none() && external_directory(&worker_dir.join("external"))? {
                return Err(external_corrupt(
                    &worker_dir,
                    "external owner Session unavailable",
                ));
            }
            let mut sessions =
                retained_bindings(&self.runtime_root, &worker_dir, &request.workspace_id)?
                    .into_iter()
                    .map(|binding| binding.session_id)
                    .collect::<Vec<_>>();
            sessions.extend(
                external
                    .into_iter()
                    .filter_map(|binding| binding.session_id),
            );
            if sessions.iter().any(|session| Some(*session) == primary) {
                return Err(external_corrupt(
                    &worker_dir,
                    "child Session aliases its parent",
                ));
            }
            sessions.sort();
            sessions.dedup();
            guards.extend(
                sessions
                    .into_iter()
                    .map(|session| retention.lock_live(session))
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(retention_error)?,
            );
            guards
        } else {
            Vec::new()
        };
        let archive = match request.session_disposition {
            SessionDisposition::Archive => {
                Some(commit_session_archive(self, request, &worker_dir)?)
            }
            SessionDisposition::Purge => None,
        };
        if let Some(manifest) = &archive {
            if let Some(active_segment) = manifest.source_active_segment_id {
                // We already hold the Session transfer lock. Do not reacquire it
                // through the external-retention constructor during verification.
                let _replay = removal_timing::Stage::start(request, "canonical_replay");
                let reader =
                    session_store::public_material::SessionPublicMaterialReader::open_worker(
                        &self.archive_dir(&manifest.archive_id)?.join("session"),
                        active_segment,
                        Default::default(),
                    )
                    .map_err(|error| {
                        RuntimeError::InvalidRequest(format!(
                            "Archived canonical source is unreadable: {error}"
                        ))
                    })?;
                if reader.session_id().to_string() != manifest.source_session_id {
                    return Err(RuntimeError::InvalidRequest(
                        "Archived canonical source identity mismatch".into(),
                    ));
                }
            }
        }
        let diagnostics_retained = match request.diagnostics_disposition {
            DiagnosticsDisposition::Purge => false,
            DiagnosticsDisposition::Retain => {
                commit_diagnostics_archive(self, request, &worker_dir)?;
                true
            }
        };

        let mut result = WorkerRetentionExecutionResult {
            operation_id: request.operation_id.clone(),
            input_fingerprint: request.input_fingerprint.clone(),
            worker_id: request.worker_id,
            session_disposition: request.session_disposition,
            diagnostics_disposition: request.diagnostics_disposition,
            archive,
            source_removed: false,
            diagnostics_retained,
        };
        let mut receipt = RetentionOperationReceipt {
            schema_version: OPERATION_SCHEMA_VERSION,
            request: request.clone(),
            result: result.clone(),
            // The original operation owns this fact. Do not retag a pending
            // removal with a later Stop, or enrich an older proofless receipt.
            create_fingerprint: match pending.as_ref() {
                Some(receipt) => receipt.create_fingerprint.clone(),
                None => snapshot.create_fingerprint(),
            },
            shutdown: match pending {
                Some(receipt) => receipt.shutdown,
                None => shutdown,
            },
        };
        validate_receipt_result(&receipt)?;
        // Pending receipt makes the delete/final-receipt crash window
        // recoverable without treating an uncommitted archive as completion.
        let pending_write = removal_timing::Stage::start(request, "pending_receipt_write");
        atomic_write_json(
            &self.operation_path(&request.operation_id)?,
            &receipt,
            "commit pending Worker retention receipt",
        )?;
        drop(pending_write);

        let removal = removal_timing::Stage::start(request, "remove_and_sync");
        match request.session_disposition {
            SessionDisposition::Archive => {
                // commit_session_archive already compared all original bytes.
                // The transfer lock remains held until removal has completed.
                fs::remove_dir_all(&worker_dir).map_err(|source| RuntimeError::StoreIo {
                    operation: "remove retained Worker aggregate",
                    path: worker_dir.clone(),
                    source,
                })?;
            }
            SessionDisposition::Purge => delete_worker_aggregate(
                &self.runtime_root,
                &worker_dir,
                session_store::retention::SessionDeletionIntent::Ordinary,
            )?,
        }
        drop(transfer_guard);
        sync_directory(
            worker_dir.parent().unwrap_or(&self.runtime_root),
            "remove retained Worker aggregate",
        )?;
        drop(removal);

        result.source_removed = true;
        receipt.result = result.clone();
        let _receipt_write = removal_timing::Stage::start(request, "final_receipt_write");
        atomic_write_json(
            &self.operation_path(&request.operation_id)?,
            &receipt,
            "commit Worker retention receipt",
        )?;
        Ok(result)
    }
}

#[derive(Deserialize)]
struct WorkerAggregateSnapshot {
    #[serde(default)]
    workspace_id: Option<String>,
    #[serde(default)]
    execution_state: serde_json::Value,
}

impl WorkerAggregateSnapshot {
    fn create_fingerprint(&self) -> Option<String> {
        self.execution_state
            .get("execution")?
            .get("request")?
            .get("create_fingerprint")?
            .as_str()
            .map(str::to_owned)
    }
}

#[derive(Deserialize)]
struct CanonicalSessionManifest {
    session_id: String,
}

/// Evidence destroyed with the canonical aggregate, retained only by its
/// existing removal operation. This is not a new Stop or an execution ledger.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RetainedWorkerShutdown {
    pub(crate) create_fingerprint: String,
    pub(crate) stop_operation_id: crate::execution::WorkerLifecycleOperationId,
    pub(crate) termination: crate::execution::WorkerExecutionTermination,
}

#[derive(Clone, Serialize, Deserialize)]
struct RetentionOperationReceipt {
    schema_version: u32,
    request: WorkerRetentionExecutionRequest,
    result: WorkerRetentionExecutionResult,
    // Historical termination is preserved, including accepted submissions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    shutdown: Option<RetainedWorkerShutdown>,
    // Older successful operations did not retain this fact. Absence is not a
    // failed Stop and must not be filled from a later deletion request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    create_fingerprint: Option<String>,
}

impl RetentionOperationReceipt {
    fn identity_sha256(&self) -> Result<String, RuntimeError> {
        // Existing Subject fences hashed schema-1 semantic JSON. Keep that
        // identity stable across normalization, including its original field order.
        let mut identity = self.clone();
        identity.schema_version = 1;
        let bytes = serde_json::to_vec(&identity)
            .map_err(|error| RuntimeError::InvalidRequest(error.to_string()))?;
        Ok(Sha256::digest(bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect())
    }
}

fn read_operation_receipt(path: &Path) -> Result<Option<RetentionOperationReceipt>, RuntimeError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_file() => (),
        Ok(_) => {
            return Err(RuntimeError::StoreCorrupt {
                operation: "read Worker retention receipt",
                path: path.to_path_buf(),
                message: "operation receipt is not a regular file".into(),
            });
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(RuntimeError::StoreIo {
                operation: "read Worker retention receipt",
                path: path.to_path_buf(),
                source,
            });
        }
    }
    let receipt: RetentionOperationReceipt = read_json(path, "read Worker retention receipt")?;
    if !matches!(receipt.schema_version, 1 | OPERATION_SCHEMA_VERSION) {
        return Err(RuntimeError::StoreCorrupt {
            operation: "read Worker retention receipt",
            path: path.to_path_buf(),
            message: format!(
                "unsupported operation receipt schema {}",
                receipt.schema_version
            ),
        });
    }
    validate_request(&receipt.request)?;
    validate_receipt_request(&receipt, &receipt.request)?;
    validate_receipt_result(&receipt)?;
    Ok(Some(receipt))
}

fn validate_receipt_result(receipt: &RetentionOperationReceipt) -> Result<(), RuntimeError> {
    let request = &receipt.request;
    let result = &receipt.result;
    let invalid = || {
        RuntimeError::InvalidRequest(
            "Canonical removal receipt has contradictory disposition or identity".into(),
        )
    };
    if result.worker_id != request.worker_id
        || result.session_disposition != request.session_disposition
        || result.diagnostics_disposition != request.diagnostics_disposition
        || result.diagnostics_retained
            != (request.diagnostics_disposition == DiagnosticsDisposition::Retain)
        || receipt
            .create_fingerprint
            .as_ref()
            .is_some_and(|value| value.trim().is_empty())
        || receipt.shutdown.as_ref().is_some_and(|saved| {
            saved.create_fingerprint.trim().is_empty()
                || saved.termination.worker_ref.worker_id != request.worker_id
                || saved.stop_operation_id != saved.termination.stop_operation_id
                || receipt
                    .create_fingerprint
                    .as_ref()
                    .is_some_and(|fp| fp != &saved.create_fingerprint)
        })
    {
        return Err(invalid());
    }
    match (&result.archive, request.session_disposition) {
        (None, SessionDisposition::Purge) => (),
        (Some(archive), SessionDisposition::Archive)
            if archive.schema_version == ARCHIVE_SCHEMA_VERSION
                && archive.workspace_id == request.workspace_id
                && archive.source_runtime_id == request.source_runtime_id
                && archive.source_worker_id == request.worker_id
                && archive.operation_id == request.operation_id
                && archive.input_fingerprint == request.input_fingerprint
                && Some(&archive.archive_id) == request.archive_id.as_ref()
                && archive.source_created_at == request.source_created_at
                && archive.removed_at == request.removed_at
                && archive.policy_id == request.policy_id
                && archive.effective_profile == request.effective_profile
                && archive.retention_class == request.retention_class =>
        {
            ()
        }
        _ => return Err(invalid()),
    }
    Ok(())
}

fn validate_receipt_request(
    receipt: &RetentionOperationReceipt,
    request: &WorkerRetentionExecutionRequest,
) -> Result<(), RuntimeError> {
    if &receipt.request != request
        || receipt.result.operation_id != request.operation_id
        || receipt.result.input_fingerprint != request.input_fingerprint
    {
        return Err(RuntimeError::InvalidRequest(format!(
            "retention operation {} was already used with different input",
            request.operation_id
        )));
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct DiagnosticsArchiveManifest {
    schema_version: u32,
    operation_id: String,
    workspace_id: String,
    source_runtime_id: String,
    source_worker_id: WorkerId,
    input_fingerprint: String,
    content_checksum_sha256: String,
    content_bytes: u64,
    content_file_count: u64,
}

fn runtime_aggregate_diagnostic(
    worker_id: &str,
    category: &str,
) -> RuntimeWorkerAggregateDiagnostic {
    RuntimeWorkerAggregateDiagnostic {
        worker_id: worker_id.to_string(),
        category: category.to_string(),
        detail: "Canonical Runtime Worker aggregate requires diagnostic reconciliation".to_string(),
    }
}

fn bounded_diagnostic_id(value: &str) -> String {
    let sanitized = value
        .chars()
        .take(64)
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.') {
                character
            } else {
                '_'
            }
        })
        .collect::<String>();
    if sanitized.is_empty() {
        "unknown".to_string()
    } else {
        sanitized
    }
}

pub(crate) fn validate_request(
    request: &WorkerRetentionExecutionRequest,
) -> Result<(), RuntimeError> {
    validate_id("operation_id", &request.operation_id)?;
    validate_id("workspace_id", &request.workspace_id)?;
    validate_id("source_runtime_id", &request.source_runtime_id)?;
    validate_id("policy_id", &request.policy_id)?;
    if request.input_fingerprint.trim().is_empty() {
        return Err(RuntimeError::InvalidRequest(
            "retention input fingerprint must not be empty".to_string(),
        ));
    }
    match (request.session_disposition, request.archive_id.as_deref()) {
        (SessionDisposition::Archive, Some(id)) => validate_id("archive_id", id),
        (SessionDisposition::Archive, None) => Err(RuntimeError::InvalidRequest(
            "archive disposition requires archive_id".to_string(),
        )),
        (SessionDisposition::Purge, None) => Ok(()),
        (SessionDisposition::Purge, Some(_)) => Err(RuntimeError::InvalidRequest(
            "purge disposition must not include archive_id".to_string(),
        )),
    }
}

fn validate_id(kind: &str, value: &str) -> Result<(), RuntimeError> {
    if value.is_empty()
        || value.len() > 160
        || value == "."
        || value == ".."
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':'))
    {
        return Err(RuntimeError::InvalidRequest(format!(
            "invalid retention {kind}"
        )));
    }
    Ok(())
}

fn retained_bindings(
    runtime_root: &Path,
    worker_dir: &Path,
    workspace: &str,
) -> Result<Vec<session_store::worker_sources::RetainedSessionBinding>, RuntimeError> {
    let worker = worker_dir
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| RuntimeError::InvalidRequest("Worker source identity unavailable".into()))?;
    session_store::worker_sources::WorkerSessionSources::new(
        runtime_root,
        session_store::worker_sources::WorkerSessionOwner {
            workspace_id: workspace.into(),
            worker_id: worker.into(),
        },
    )
    .map_err(retention_error)?
    .retained_bindings()
    .map_err(retention_error)
}

/// Host inventory only: namespace and child slots are storage routes, not Feature
/// registry state or spawn authority. In particular grandchildren occupy ordinary
/// slots in the same namespace. Never allocate an identity while inspecting them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ExternalSessionBinding {
    pub(crate) namespace: String,
    pub(crate) child_id: uuid::Uuid,
    pub(crate) session_id: Option<session_store::SessionId>,
    pub(crate) active_segment_id: Option<session_store::SegmentId>,
    pub(crate) materialized: bool,
}

impl ExternalSessionBinding {
    pub(crate) fn aggregate(&self, owner: &Path) -> PathBuf {
        owner
            .join("external")
            .join(&self.namespace)
            .join("children")
            .join(self.child_id.to_string())
    }
}

fn external_corrupt(path: &Path, message: &str) -> RuntimeError {
    RuntimeError::StoreCorrupt {
        operation: "inventory external Feature Sessions",
        path: path.to_path_buf(),
        message: message.into(),
    }
}

/// Unlike Path::is_dir, absence is the only empty case; links and wrong types
/// must not turn an existing external source into a successful omission.
fn external_directory(path: &Path) -> Result<bool, RuntimeError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_dir() => Ok(true),
        Ok(_) => Err(external_corrupt(
            path,
            "external source is not a real directory",
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(source) => Err(RuntimeError::StoreIo {
            operation: "inventory external Feature Sessions",
            path: path.to_path_buf(),
            source,
        }),
    }
}

fn external_entries(path: &Path) -> Result<Vec<fs::DirEntry>, RuntimeError> {
    let mut entries = fs::read_dir(path)
        .and_then(|entries| entries.collect::<Result<Vec<_>, _>>())
        .map_err(|source| RuntimeError::StoreIo {
            operation: "inventory external Feature Sessions",
            path: path.to_path_buf(),
            source,
        })?;
    entries.sort_by_key(|entry| entry.file_name());
    Ok(entries)
}

fn external_file(path: &Path) -> Result<(), RuntimeError> {
    let metadata = fs::symlink_metadata(path).map_err(|source| RuntimeError::StoreIo {
        operation: "inventory external Feature Sessions",
        path: path.to_path_buf(),
        source,
    })?;
    if !metadata.file_type().is_file() {
        return Err(external_corrupt(
            path,
            "external material is not a regular file",
        ));
    }
    Ok(())
}

/// Read existing generic slots only. Live callers must hold the root Session's
/// retention guard (before child guards), or the exclusive private migration tree
/// lock. Do not acquire the namespace writer lease: running Feature handles own
/// it, and their publications are serialized by that same parent Session guard.
pub(crate) fn external_session_bindings(
    owner: &Path,
    workspace: &str,
) -> Result<Vec<ExternalSessionBinding>, RuntimeError> {
    external_session_bindings_for(owner, workspace, ExternalInventoryPurpose::Retention)
}

#[derive(Clone, Copy)]
enum ExternalInventoryPurpose {
    Retention,
    MigrationDiscovery,
}

fn external_session_bindings_for(
    owner: &Path,
    workspace: &str,
    purpose: ExternalInventoryPurpose,
) -> Result<Vec<ExternalSessionBinding>, RuntimeError> {
    let external = owner.join("external");
    if !external_directory(&external)? {
        return Ok(Vec::new());
    }
    if matches!(purpose, ExternalInventoryPurpose::Retention) {
        // Retention/erase must account for every byte, including damaged children.
        collect_files(&external, "inventory external Feature Sessions")?;
    }
    let mut bindings = Vec::new();
    let mut identities = BTreeSet::new();
    for namespace in external_entries(&external)? {
        let path = namespace.path();
        let name = namespace
            .file_name()
            .into_string()
            .map_err(|_| external_corrupt(&path, "external namespace is not UTF-8"))?;
        validate_id("external namespace", &name)?;
        if !external_directory(&path)? {
            return Err(external_corrupt(&path, "external namespace disappeared"));
        }
        for entry in external_entries(&path)? {
            match entry.file_name().to_str() {
                Some("registry.json" | ".writer.lock") => external_file(&entry.path())?,
                Some(name) if session_store::external_storage::FeatureExternalStorage::is_registry_publication_temporary_name(name) => {
                    // These bytes are not registry authority. Inventory preserves
                    // them; only a new Feature owner reconciles under its writer
                    // lease and parent fence. Never accept a link or arbitrary prefix.
                    external_file(&entry.path())?;
                }
                Some("children") if external_directory(&entry.path())? => (),
                _ => {
                    return Err(external_corrupt(
                        &entry.path(),
                        "unmapped external namespace material",
                    ));
                }
            }
        }
        let children = path.join("children");
        if !external_directory(&children)? {
            continue;
        }
        let slots = external_entries(&children)?;
        if !slots.is_empty() {
            // Registry bytes remain opaque. Its absence is not an empty registry.
            external_file(&path.join("registry.json"))?;
        }
        for slot in slots {
            let aggregate = slot.path();
            let child_id = slot
                .file_name()
                .to_str()
                .and_then(|id| id.parse::<uuid::Uuid>().ok())
                .filter(|id| slot.file_name().to_str() == Some(id.to_string().as_str()))
                .ok_or_else(|| external_corrupt(&aggregate, "invalid external child slot"))?;
            let binding = match external_child_binding(
                &aggregate, &name, child_id, workspace, purpose,
            ) {
                Ok(binding) => binding,
                Err(error) => match purpose {
                    ExternalInventoryPurpose::Retention => return Err(error),
                    ExternalInventoryPurpose::MigrationDiscovery => {
                        // Owner, namespace and stable slot validation above is not
                        // deferred. Only this child's metadata/Session material failed.
                        // Preserve bytes/identity for Feature-owned local recovery.
                        tracing::warn!(
                            namespace = %name,
                            child_id = %child_id,
                            code = "external_child_migration_unavailable",
                            "External child material is unavailable; deferring to Feature recovery"
                        );
                        continue;
                    }
                },
            };
            if let Some(id) = binding.session_id {
                if !identities.insert(id) {
                    return Err(external_corrupt(
                        &aggregate,
                        "duplicate external Session identity",
                    ));
                }
            }
            bindings.push(binding);
        }
    }
    Ok(bindings)
}

// Retention needs the child's identity and file topology to account for every
// byte and enforce Session fences. Log decoding belongs to migration discovery,
// where an unreadable child must be excluded from conversion.
fn external_child_binding(
    aggregate: &Path,
    namespace: &str,
    child_id: uuid::Uuid,
    workspace: &str,
    purpose: ExternalInventoryPurpose,
) -> Result<ExternalSessionBinding, RuntimeError> {
    // Refuse a link before walking or reading any child-owned material.
    if !external_directory(aggregate)? {
        return Err(external_corrupt(
            aggregate,
            "external child slot disappeared",
        ));
    }
    for entry in external_entries(aggregate)? {
        match entry.file_name().to_str() {
            Some("metadata.json") => external_file(&entry.path())?,
            Some("session") if external_directory(&entry.path())? => (),
            _ => {
                return Err(external_corrupt(
                    &entry.path(),
                    "unmapped external child material",
                ));
            }
        }
    }
    collect_files(aggregate, "inventory external child material")?;
    external_file(&aggregate.join("metadata.json"))?;
    let metadata: session_store::WorkerMetadata = read_json(
        &aggregate.join("metadata.json"),
        "inventory external child metadata",
    )?;
    session_store::validate_worker_name(&metadata.worker_name)
        .map_err(|_| external_corrupt(aggregate, "invalid external child metadata name"))?;
    if metadata
        .workspace_id
        .as_deref()
        .is_some_and(|id| id != workspace)
    {
        return Err(external_corrupt(
            &aggregate,
            "external child workspace mismatch",
        ));
    }
    let session_root = aggregate.join("session");
    if !external_directory(&session_root)? {
        return Err(external_corrupt(
            &session_root,
            "external child Session directory missing",
        ));
    }
    let material = collect_files(&session_root, "inventory external child Session")?;
    let manifest_path = session_root.join("session.json");
    let materialized = material
        .iter()
        .any(|(relative, _)| relative == Path::new("session.json"));
    let session_id = if materialized {
        external_file(&manifest_path)?;
        let manifest: CanonicalSessionManifest =
            read_json(&manifest_path, "inventory external child Session")?;
        let id = manifest
            .session_id
            .parse::<session_store::SessionId>()
            .map_err(|_| external_corrupt(&manifest_path, "invalid external Session identity"))?;
        if metadata
            .active
            .as_ref()
            .is_some_and(|active| active.session_id != id)
        {
            return Err(external_corrupt(
                &manifest_path,
                "external metadata and Session disagree",
            ));
        }
        if !external_directory(&session_root.join("segments"))?
            || !material.iter().any(|(relative, _)| {
                relative.parent() == Some(Path::new("segments"))
                    && relative
                        .file_name()
                        .and_then(|name| name.to_str())
                        .and_then(|name| name.strip_suffix(".jsonl"))
                        .is_some_and(|id| id.parse::<session_store::SegmentId>().is_ok())
            })
        {
            return Err(external_corrupt(
                &session_root,
                "materialized external Session has no Segments",
            ));
        }
        if let Some(segment) = metadata
            .active
            .as_ref()
            .and_then(|active| active.segment_id)
        {
            external_file(
                &session_root
                    .join("segments")
                    .join(format!("{segment}.jsonl")),
            )?;
        }
        if matches!(purpose, ExternalInventoryPurpose::MigrationDiscovery) {
            validate_external_child_history_for_migration(&session_root, &material)?;
        }
        Some(id)
    } else {
        if !material.is_empty()
            || metadata
                .active
                .as_ref()
                .is_some_and(|active| active.segment_id.is_some())
        {
            return Err(external_corrupt(
                &session_root,
                "external Session material or active Segment has no manifest",
            ));
        }
        metadata.active.as_ref().map(|active| active.session_id)
    };
    Ok(ExternalSessionBinding {
        namespace: namespace.to_owned(),
        child_id,
        session_id,
        materialized,
        active_segment_id: metadata.active.and_then(|active| active.segment_id),
    })
}

fn validate_external_child_history_for_migration(
    session_root: &Path,
    material: &[(PathBuf, PathBuf)],
) -> Result<(), RuntimeError> {
    use std::io::BufRead;

    session_store::WorkerSessionStore::validate_migration(session_root).map_err(retention_error)?;
    let traces = material.iter().filter(|(relative, _)| {
        relative
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.ends_with(".trace.jsonl"))
    });
    for (_, path) in traces {
        let trace_io = |source| RuntimeError::StoreIo {
            operation: "validate external Session trace",
            path: path.clone(),
            source,
        };
        let reader = std::io::BufReader::new(File::open(path).map_err(trace_io)?);
        for line in reader.lines() {
            serde_json::from_str::<session_store::TraceEntry>(&line.map_err(trace_io)?)
                .map_err(|_| external_corrupt(path, "corrupt external Session trace"))?;
        }
    }
    Ok(())
}

fn commit_session_archive(
    provider: &FsWorkerRetentionProvider,
    request: &WorkerRetentionExecutionRequest,
    worker_dir: &Path,
) -> Result<WorkerSessionArchiveManifest, RuntimeError> {
    let archive_id = request.archive_id.as_deref().ok_or_else(|| {
        RuntimeError::InvalidRequest("archive disposition requires archive_id".to_string())
    })?;
    let session_dir = worker_dir.join("session");
    let pending = unmaterialized_session(worker_dir, &request.workspace_id)?;
    let session: CanonicalSessionManifest = if let Some(session) = pending {
        CanonicalSessionManifest {
            session_id: session.to_string(),
        }
    } else {
        read_json(&session_dir.join("session.json"), "archive Worker Session")?
    };
    let mut source_files = collect_files(&session_dir, "archive Worker Session")?;
    let retained_sessions = retained_bindings(
        provider.runtime_root.as_path(),
        worker_dir,
        &request.workspace_id,
    )?;
    for (relative, path) in collect_files(
        &worker_dir.join("retained-sessions"),
        "archive retained Sessions",
    )? {
        source_files.push((PathBuf::from("retained-sessions").join(relative), path));
    }
    for (relative, path) in collect_files(
        &worker_dir.join("retained-session-bindings"),
        "archive retained Session ownership",
    )? {
        source_files.push((
            PathBuf::from("retained-session-bindings").join(relative),
            path,
        ));
    }
    let external_sessions = external_directory(&worker_dir.join("external"))?
        .then(|| external_session_bindings(worker_dir, &request.workspace_id))
        .transpose()?;
    if external_directory(&session_dir.join("external"))? {
        return Err(external_corrupt(
            &session_dir,
            "external material is not at its aggregate route",
        ));
    }
    for (relative, path) in collect_files(
        &worker_dir.join("external"),
        "archive external Feature Sessions",
    )? {
        source_files.push((PathBuf::from("external").join(relative), path));
    }
    source_files.sort_by(|a, b| a.0.cmp(&b.0));
    let (checksum, bytes, count) = {
        let _checksum = removal_timing::Stage::start(request, "source_checksum");
        checksum_files(&source_files, "archive Worker Session")?
    };
    let mut segment_ids = BTreeSet::new();
    for (relative, _) in &source_files {
        if let Some(name) = relative.file_name().and_then(|name| name.to_str()) {
            if let Some(segment) = name
                .strip_suffix(".trace.jsonl")
                .or_else(|| name.strip_suffix(".jsonl"))
            {
                segment_ids.insert(segment.to_string());
            }
        }
    }
    let manifest = WorkerSessionArchiveManifest {
        schema_version: ARCHIVE_SCHEMA_VERSION,
        archive_id: archive_id.to_string(),
        workspace_id: request.workspace_id.clone(),
        source_runtime_id: request.source_runtime_id.clone(),
        source_worker_id: request.worker_id,
        source_active_segment_id: if worker_dir.join("metadata.json").is_file() {
            let metadata: session_store::WorkerMetadata = read_json(
                &worker_dir.join("metadata.json"),
                "archive active Session pointer",
            )?;
            let active = metadata.active.ok_or_else(|| {
                RuntimeError::InvalidRequest("Worker has no active Session pointer".into())
            })?;
            if active.session_id.to_string() != session.session_id
                || metadata.workspace_id.as_deref() != Some(&request.workspace_id)
            {
                return Err(RuntimeError::InvalidRequest(
                    "Archive Session pointer scope mismatch".into(),
                ));
            }
            active.segment_id
        } else {
            None
        },
        source_session_id: session.session_id,
        retained_sessions,
        segment_ids: segment_ids.into_iter().collect(),
        source_created_at: request.source_created_at.clone(),
        removed_at: request.removed_at.clone(),
        archived_at_unix_seconds: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs(),
        effective_profile: request.effective_profile.clone(),
        retention_class: request.retention_class.clone(),
        content_checksum_sha256: checksum,
        content_bytes: bytes,
        content_file_count: count,
        policy_id: request.policy_id.clone(),
        operation_id: request.operation_id.clone(),
        input_fingerprint: request.input_fingerprint.clone(),
    };
    let archive_dir = provider.archive_dir(archive_id)?;
    if archive_dir.exists() {
        let _checksum = removal_timing::Stage::start(request, "archive_checksum");
        return validate_existing_archive(&archive_dir, &manifest, true);
    }
    let parent = archive_dir
        .parent()
        .ok_or_else(|| RuntimeError::StoreCorrupt {
            operation: "archive Worker Session",
            path: archive_dir.clone(),
            message: "archive target has no parent".to_string(),
        })?;
    fs::create_dir_all(parent).map_err(|source| RuntimeError::StoreIo {
        operation: "archive Worker Session",
        path: parent.to_path_buf(),
        source,
    })?;
    let staging = temporary_path(&archive_dir);
    let result = (|| {
        fs::create_dir(&staging).map_err(|source| RuntimeError::StoreIo {
            operation: "archive Worker Session",
            path: staging.clone(),
            source,
        })?;
        // Persist source ownership before copying any original bytes. An
        // interrupted staging tree remains attributable to explicit erasure.
        atomic_write_json(
            &staging.join("manifest.json"),
            &manifest,
            "archive Worker Session",
        )?;
        if let Some(bindings) = &external_sessions {
            atomic_write_json(
                &staging.join(ARCHIVE_STORAGE_FILE),
                &MigratedArchiveStorage {
                    schema_version: 1,
                    ingestion: manifest.clone(),
                    checksum_sha256: manifest.content_checksum_sha256.clone(),
                    bytes: manifest.content_bytes,
                    file_count: manifest.content_file_count,
                    external_sessions: Some(bindings.clone()),
                },
                "archive external Session inventory",
            )?;
        }
        let target_session = staging.join("session");
        fs::create_dir(&target_session).map_err(|source| RuntimeError::StoreIo {
            operation: "archive Worker Session",
            path: target_session.clone(),
            source,
        })?;
        if external_sessions.is_some() {
            copy_external_directories(
                &worker_dir.join("external"),
                &target_session.join("external"),
            )?;
        }
        copy_files(&source_files, &target_session, "archive Worker Session")?;
        sync_tree(&staging, "archive Worker Session")?;
        fs::rename(&staging, &archive_dir).map_err(|source| RuntimeError::StoreIo {
            operation: "archive Worker Session",
            path: archive_dir.clone(),
            source,
        })?;
        sync_directory(parent, "archive Worker Session")?;
        let _checksum = removal_timing::Stage::start(request, "archive_checksum");
        validate_existing_archive(&archive_dir, &manifest, true)
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(&staging);
    }
    result
}

// The public archive manifest is an immutable ingestion receipt also retained by
// Backend. Schema migration replaces the payload, not that receipt. This local
// storage attestation binds the new bytes to the exact verified ingestion receipt.
// It is published only with the entire staged Runtime tree, never by a reader.
#[derive(Serialize, Deserialize)]
struct MigratedArchiveStorage {
    schema_version: u32,
    ingestion: WorkerSessionArchiveManifest,
    checksum_sha256: String,
    bytes: u64,
    file_count: u64,
    /// Host routes are separate from retained_sessions, whose canonical reader
    /// only resolves session/retained-sessions/<SessionId>. Some(empty) attests
    /// an external tree without materialized children; None is the legacy form.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    external_sessions: Option<Vec<ExternalSessionBinding>>,
}

const ARCHIVE_STORAGE_FILE: &str = "session-storage.json";

fn archive_storage(
    archive_dir: &Path,
    ingestion: &WorkerSessionArchiveManifest,
) -> Result<Option<MigratedArchiveStorage>, RuntimeError> {
    let path = archive_dir.join(ARCHIVE_STORAGE_FILE);
    match fs::read(&path) {
        Ok(bytes) => {
            let storage: MigratedArchiveStorage =
                serde_json::from_slice(&bytes).map_err(|error| RuntimeError::StoreCorrupt {
                    operation: "read migrated archive storage",
                    path: path.clone(),
                    message: error.to_string(),
                })?;
            if storage.schema_version != 1 || &storage.ingestion != ingestion {
                return Err(RuntimeError::StoreCorrupt {
                    operation: "read migrated archive storage",
                    path,
                    message: "archive storage attestation does not match ingestion receipt".into(),
                });
            }
            let mut routes = BTreeSet::new();
            let mut sessions = BTreeSet::new();
            let primary = ingestion
                .source_session_id
                .parse::<session_store::SessionId>()
                .map_err(|_| external_corrupt(&path, "invalid archive primary identity"))?;
            sessions.insert(primary);
            sessions.extend(
                ingestion
                    .retained_sessions
                    .iter()
                    .map(|binding| binding.session_id),
            );
            for binding in storage.external_sessions.iter().flatten() {
                validate_id("external namespace", &binding.namespace)?;
                if !routes.insert((binding.namespace.clone(), binding.child_id))
                    || binding.session_id.is_some_and(|id| !sessions.insert(id))
                    || (binding.session_id.is_none() && binding.active_segment_id.is_some())
                    || (binding.materialized && binding.session_id.is_none())
                    || (!binding.materialized && binding.active_segment_id.is_some())
                {
                    return Err(external_corrupt(
                        &path,
                        "contradictory external archive inventory",
                    ));
                }
            }
            Ok(Some(storage))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(RuntimeError::StoreIo {
            operation: "read migrated archive storage",
            path,
            source,
        }),
    }
}

fn validate_archive_layout(archive_dir: &Path) -> Result<(), RuntimeError> {
    for entry in external_entries(archive_dir)? {
        match entry.file_name().to_str() {
            Some("manifest.json" | "session-storage.json") => external_file(&entry.path())?,
            Some("session") if external_directory(&entry.path())? => (),
            _ => {
                return Err(external_corrupt(
                    &entry.path(),
                    "unmapped Worker archive material",
                ));
            }
        }
    }
    Ok(())
}

/// Identity survives payload erasure in the existing storage attestation. Raw
/// external bytes in an old/unmapped archive are never silently adopted or lost.
pub(crate) fn archive_external_bindings(
    archive_dir: &Path,
    manifest: &WorkerSessionArchiveManifest,
) -> Result<Vec<ExternalSessionBinding>, RuntimeError> {
    validate_archive_layout(archive_dir)?;
    let has_external = external_directory(&archive_dir.join("session/external"))?;
    // Erasure of legacy primary bytes must not depend on an unrelated migration
    // attestation; normal archive access validates that attestation separately.
    if !has_external {
        match fs::read(archive_dir.join(ARCHIVE_STORAGE_FILE)) {
            Ok(bytes) => {
                let storage: MigratedArchiveStorage =
                    serde_json::from_slice(&bytes).map_err(|_| {
                        external_corrupt(archive_dir, "invalid archive storage inventory")
                    })?;
                if storage.external_sessions.is_none() {
                    return Ok(Vec::new());
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(source) => {
                return Err(RuntimeError::StoreIo {
                    operation: "read archive external inventory",
                    path: archive_dir.to_path_buf(),
                    source,
                });
            }
        }
    }
    let storage = archive_storage(archive_dir, manifest)?;
    match storage.and_then(|storage| storage.external_sessions) {
        Some(bindings) => Ok(bindings),
        None if has_external => Err(external_corrupt(
            archive_dir,
            "archive external material has no Host inventory",
        )),
        None => Ok(Vec::new()),
    }
}

// Share discovery and erasure fencing between Runtime preflight and staging.
// Unreadable archives are retained but excluded before any conversion writes;
// one historical archive must not block the live Runtime's startup. Session
// Store owns conversion admission, including the current resource limits.
fn for_each_live_session(
    root: &Path,
    mut visit: impl FnMut(&Path, bool) -> Result<(), RuntimeError>,
) -> Result<(), RuntimeError> {
    for directory in ["workers", "orphaned-workers", "archives/workers"] {
        let directory = root.join(directory);
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(source) => {
                return Err(RuntimeError::StoreIo {
                    operation: "enumerate Session migration",
                    path: directory,
                    source,
                });
            }
        };
        for entry in entries {
            let entry = entry.map_err(|source| RuntimeError::StoreIo {
                operation: "enumerate Session migration",
                path: directory.clone(),
                source,
            })?;
            let aggregate = entry.path();
            let session = aggregate.join("session");
            let is_archive = directory == root.join("archives/workers");
            let identity = (|| {
                if !session
                    .join("session.json")
                    .try_exists()
                    .map_err(|source| RuntimeError::StoreIo {
                        operation: "inspect Session migration",
                        path: session.clone(),
                        source,
                    })?
                {
                    return if is_archive {
                        let manifest: WorkerSessionArchiveManifest = read_json(
                            &aggregate.join("manifest.json"),
                            "read pending archive migration identity",
                        )?;
                        validate_archive_identity(&aggregate, &manifest)?;
                        if manifest.source_active_segment_id.is_some() {
                            return Err(external_corrupt(
                                &aggregate,
                                "archive primary Session manifest missing",
                            ));
                        }
                        manifest.source_session_id.parse().map(Some).map_err(|_| {
                            external_corrupt(&aggregate, "archive Session identity is invalid")
                        })
                    } else {
                        aggregate_session_id(&aggregate)
                    };
                }
                let identity: CanonicalSessionManifest = read_json(
                    &session.join("session.json"),
                    "read Session migration identity",
                )?;
                identity.session_id.parse().map(Some).map_err(|_| {
                    RuntimeError::InvalidRequest("Session migration identity is invalid".into())
                })
            })();
            let session_id = match identity {
                Ok(session_id) => session_id,
                Err(error) if is_archive => {
                    warn_unavailable_archive(
                        &aggregate,
                        ArchiveMigrationFailure::runtime("session_identity", &error),
                    );
                    continue;
                }
                Err(error) => return Err(error),
            };
            if let Some(session_id) = session_id {
                match runtime_session_retention(root).ensure_live(session_id) {
                    Ok(()) => {}
                    // Retention-ledger failures are not archive-local.
                    Err(session_store::StoreError::SessionErased(_)) => continue,
                    Err(error) => return Err(retention_error(error)),
                }
            } else if is_archive {
                continue;
            }
            if is_archive {
                if let Err(failure) = validate_archive_migration(&aggregate) {
                    warn_unavailable_archive(&aggregate, failure);
                    continue;
                }
            }
            // Publication failures still abort the outer staging transaction.
            visit(&aggregate, is_archive)?;
        }
    }
    Ok(())
}

struct ArchiveMigrationFailure {
    stage: &'static str,
    reason: &'static str,
}

impl ArchiveMigrationFailure {
    fn runtime(stage: &'static str, error: &RuntimeError) -> Self {
        let reason = match error {
            RuntimeError::StoreIo { source, .. } => safe_io_reason(source),
            RuntimeError::StoreCorrupt { message, .. } => match message.as_str() {
                "archive manifest identity mismatch" => "archive_identity_mismatch",
                "archive id collision or manifest mismatch" => "archive_manifest_mismatch",
                "archive checksum or content summary mismatch" => "archive_checksum_mismatch",
                "archive storage attestation does not match ingestion receipt" => {
                    "archive_storage_attestation_mismatch"
                }
                _ => "invalid_stored_data",
            },
            RuntimeError::InvalidRequest(_) => "invalid_identity",
            _ => "archive_validation_failed",
        };
        Self { stage, reason }
    }

    fn conversion(error: session_store::StoreError) -> Self {
        use session_store::StoreError;
        let reason = match error {
            StoreError::Io(error) => safe_io_reason(&error),
            StoreError::Serde(_) => "invalid_session_manifest",
            StoreError::Corrupt { message, .. }
                if message.starts_with("unsupported Worker Session schema version ") =>
            {
                "unsupported_session_schema"
            }
            StoreError::Corrupt { .. } => "invalid_session_log",
            StoreError::InvalidInputMetadata(_) => "invalid_input_metadata",
            StoreError::ReadLimitExceeded => "read_limit_exceeded",
            _ => "session_conversion_failed",
        };
        Self {
            stage: "session_conversion",
            reason,
        }
    }
}

fn safe_io_reason(error: &std::io::Error) -> &'static str {
    match error.kind() {
        std::io::ErrorKind::NotFound => "not_found",
        std::io::ErrorKind::PermissionDenied => "permission_denied",
        std::io::ErrorKind::InvalidData => "invalid_data",
        _ => "io_error",
    }
}

fn validate_archive_migration(aggregate: &Path) -> Result<(), ArchiveMigrationFailure> {
    validate_archive_layout(aggregate)
        .map_err(|error| ArchiveMigrationFailure::runtime("archive_layout", &error))?;
    let session = aggregate.join("session");
    // Current archives need no conversion. Their payload integrity is checked
    // on access, not by scanning every retained byte during Runtime startup.
    if session_store::WorkerSessionStore::open_read_only(&session).is_ok()
        && !external_directory(&session.join("external"))
            .map_err(|error| ArchiveMigrationFailure::runtime("external_inventory", &error))?
    {
        return Ok(());
    }
    let manifest: WorkerSessionArchiveManifest = read_json(
        &aggregate.join("manifest.json"),
        "read archive before Session migration",
    )
    .map_err(|error| ArchiveMigrationFailure::runtime("archive_manifest", &error))?;
    validate_existing_archive(aggregate, &manifest, false)
        .map_err(|error| ArchiveMigrationFailure::runtime("archive_integrity", &error))?;
    if session.join("session.json").exists() {
        session_store::WorkerSessionStore::validate_migration(&session)
            .map_err(ArchiveMigrationFailure::conversion)?;
    } else if manifest.source_active_segment_id.is_some() {
        return Err(ArchiveMigrationFailure {
            stage: "session_identity",
            reason: "not_found",
        });
    }
    Ok(())
}

fn warn_unavailable_archive(aggregate: &Path, failure: ArchiveMigrationFailure) {
    let archive_id = aggregate.file_name().unwrap_or_default().to_string_lossy();
    tracing::warn!(
        archive_id = %bounded_diagnostic_id(&archive_id),
        code = "session_archive_unavailable",
        stage = failure.stage,
        reason = failure.reason,
        "Retained Session archive could not be admitted for migration; original bytes retained"
    );
}

/// Read-only admission probe. Only convertible archives request a staged pass;
/// unreadable originals remain available for archive-local diagnostics/recovery.
/// Never create a writable Session store or rewrite archive attestations here.
fn migration_session_roots(
    root: &Path,
    aggregate: &Path,
    is_archive: bool,
) -> Result<Vec<PathBuf>, RuntimeError> {
    let primary = aggregate.join("session");
    let mut sessions = Vec::new();
    if primary
        .join("session.json")
        .try_exists()
        .map_err(|source| RuntimeError::StoreIo {
            operation: "inspect primary Session migration",
            path: primary.clone(),
            source,
        })?
    {
        sessions.push(primary);
    } else if !is_archive {
        // A pending primary is not a materialized migration target, but its
        // aggregate can still own historical materialized external Sessions.
        let identity = aggregate_session_id(aggregate)?;
        if let Some(identity) = identity {
            let owner: WorkerAggregateSnapshot = read_json(
                &aggregate.join("worker.json"),
                "read pending migration owner",
            )?;
            if unmaterialized_session_for_owner(aggregate, owner.workspace_id.as_deref())?
                != Some(identity)
            {
                return Err(external_corrupt(
                    aggregate,
                    "primary Session manifest missing",
                ));
            }
            runtime_session_retention(root)
                .ensure_live(identity)
                .map_err(retention_error)?;
        } else if external_directory(&aggregate.join("external"))? {
            return Err(external_corrupt(
                aggregate,
                "external owner Session unavailable",
            ));
        }
    }
    let owner = if is_archive {
        aggregate.join("session")
    } else {
        aggregate.to_path_buf()
    };
    if !external_directory(&owner.join("external"))? {
        return Ok(sessions);
    }
    let workspace = if is_archive {
        read_json::<WorkerSessionArchiveManifest>(
            &aggregate.join("manifest.json"),
            "read external archive owner",
        )?
        .workspace_id
    } else {
        read_json::<WorkerAggregateSnapshot>(
            &aggregate.join("worker.json"),
            "read external Session owner",
        )?
        .workspace_id
        .ok_or_else(|| external_corrupt(aggregate, "external Session owner unavailable"))?
    };
    for binding in external_session_bindings_for(
        &owner,
        &workspace,
        ExternalInventoryPurpose::MigrationDiscovery,
    )? {
        if let Some(session) = binding.session_id {
            match runtime_session_retention(root).ensure_live(session) {
                Ok(()) => {}
                // Fenced descendants are not conversion targets. Ledger failures
                // still abort admission, as they do for the primary Session.
                Err(session_store::StoreError::SessionErased(_)) => continue,
                Err(error) => return Err(retention_error(error)),
            }
        }
        let session = binding.aggregate(&owner).join("session");
        if session.join("session.json").is_file() {
            sessions.push(session);
        }
    }
    Ok(sessions)
}

pub(crate) fn sessions_require_migration(root: &Path) -> Result<bool, RuntimeError> {
    let mut required = false;
    for_each_live_session(root, |aggregate, is_archive| {
        for session in migration_session_roots(root, aggregate, is_archive)? {
            required |= session_store::WorkerSessionStore::open_read_only(session).is_err();
        }
        Ok(())
    })?;
    Ok(required)
}

/// Called only on the private Runtime migration staging tree under its owner
/// lock. Failure discards the whole tree, including manifests and attestations.
pub(crate) fn migrate_staged_sessions(root: &Path) -> Result<(), RuntimeError> {
    for_each_live_session(root, |aggregate, is_archive| {
        let session = aggregate.join("session");
        let migrations = migration_session_roots(root, aggregate, is_archive)?
            .into_iter()
            .filter(|session| session_store::WorkerSessionStore::open_read_only(session).is_err())
            .collect::<Vec<_>>();
        // A current parent can still contain a historical external child.
        if migrations.is_empty() {
            return Ok(());
        }
        let archive = if is_archive {
            let manifest: WorkerSessionArchiveManifest = read_json(
                &aggregate.join("manifest.json"),
                "read archive before Session migration",
            )?;
            Some(validate_existing_archive(aggregate, &manifest, false)?)
        } else {
            None
        };
        let external_sessions = archive
            .as_ref()
            .map(|ingestion| {
                archive_storage(aggregate, ingestion)
                    .map(|storage| storage.and_then(|storage| storage.external_sessions))
            })
            .transpose()?
            .flatten();
        for session in migrations {
            session_store::WorkerSessionStore::new(&session).map_err(|error| {
                RuntimeError::StoreCorrupt {
                    operation: "migrate Session schema",
                    path: session.clone(),
                    message: error.to_string(),
                }
            })?;
        }
        if let Some(ingestion) = archive {
            let (checksum_sha256, bytes, file_count) = checksum_files(
                &collect_files(&session, "migrate archive storage")?,
                "migrate archive storage",
            )?;
            atomic_write_json(
                &aggregate.join(ARCHIVE_STORAGE_FILE),
                &MigratedArchiveStorage {
                    schema_version: 1,
                    ingestion,
                    checksum_sha256,
                    bytes,
                    file_count,
                    external_sessions,
                },
                "commit migrated archive storage",
            )?;
        }
        Ok(())
    })
}

fn validate_archive_identity(
    archive_dir: &Path,
    manifest: &WorkerSessionArchiveManifest,
) -> Result<(), RuntimeError> {
    validate_archive_layout(archive_dir)?;
    if manifest.schema_version != ARCHIVE_SCHEMA_VERSION
        || archive_dir.file_name().and_then(|name| name.to_str()) != Some(&manifest.archive_id)
    {
        return Err(RuntimeError::StoreCorrupt {
            operation: "read Worker Session archive",
            path: archive_dir.join("manifest.json"),
            message: "archive manifest identity mismatch".into(),
        });
    }
    Ok(())
}

fn validate_existing_archive(
    archive_dir: &Path,
    expected: &WorkerSessionArchiveManifest,
    require_current_source: bool,
) -> Result<WorkerSessionArchiveManifest, RuntimeError> {
    let existing: WorkerSessionArchiveManifest = read_json(
        &archive_dir.join("manifest.json"),
        "verify Worker Session archive",
    )?;
    validate_archive_identity(archive_dir, &existing)?;
    let storage = archive_storage(archive_dir, &existing)?;
    let mut comparable_expected = expected.clone();
    comparable_expected.archived_at_unix_seconds = existing.archived_at_unix_seconds;
    let mut current = existing.clone();
    if let Some(storage) = &storage {
        current.content_checksum_sha256 = storage.checksum_sha256.clone();
        current.content_bytes = storage.bytes;
        current.content_file_count = storage.file_count;
    }
    // Reads use the original receipt; a retry with a migrated live source uses
    // the current storage summary. All other identity/policy fields must agree.
    let expected_manifest = if require_current_source {
        &current
    } else {
        &existing
    };
    if expected_manifest != &comparable_expected {
        return Err(RuntimeError::StoreCorrupt {
            operation: "verify Worker Session archive",
            path: archive_dir.join("manifest.json"),
            message: "archive id collision or manifest mismatch".to_string(),
        });
    }
    let files = collect_files(
        &archive_dir.join("session"),
        "verify Worker Session archive",
    )?;
    let (checksum, bytes, count) = checksum_files(&files, "verify Worker Session archive")?;
    if checksum != current.content_checksum_sha256
        || bytes != current.content_bytes
        || count != current.content_file_count
    {
        return Err(RuntimeError::StoreCorrupt {
            operation: "verify Worker Session archive",
            path: archive_dir.to_path_buf(),
            message: "archive checksum or content summary mismatch".to_string(),
        });
    }
    let external = archive_external_bindings(archive_dir, &existing)?;
    let observed = external_session_bindings(&archive_dir.join("session"), &existing.workspace_id)?;
    if observed != external {
        return Err(external_corrupt(
            archive_dir,
            "archive external inventory does not match retained material",
        ));
    }
    Ok(existing)
}

fn commit_diagnostics_archive(
    provider: &FsWorkerRetentionProvider,
    request: &WorkerRetentionExecutionRequest,
    worker_dir: &Path,
) -> Result<(), RuntimeError> {
    let files = diagnostics_files(worker_dir, "archive Worker diagnostics")?;
    let target = provider.diagnostics_dir(&request.operation_id)?;
    if target.exists() {
        validate_existing_diagnostics_archive(&target, request)?;
        return Ok(());
    }
    let parent = target.parent().ok_or_else(|| RuntimeError::StoreCorrupt {
        operation: "archive Worker diagnostics",
        path: target.clone(),
        message: "diagnostics archive target has no parent".to_string(),
    })?;
    fs::create_dir_all(parent).map_err(|source| RuntimeError::StoreIo {
        operation: "archive Worker diagnostics",
        path: parent.to_path_buf(),
        source,
    })?;
    let staging = temporary_path(&target);
    let result = (|| {
        fs::create_dir(&staging).map_err(|source| RuntimeError::StoreIo {
            operation: "archive Worker diagnostics",
            path: staging.clone(),
            source,
        })?;
        let source_files = files
            .iter()
            .map(|path| {
                let relative =
                    path.strip_prefix(worker_dir)
                        .map_err(|_| RuntimeError::StoreCorrupt {
                            operation: "archive Worker diagnostics",
                            path: path.clone(),
                            message: "diagnostics path escaped Worker aggregate".to_string(),
                        })?;
                Ok((relative.to_path_buf(), path.clone()))
            })
            .collect::<Result<Vec<_>, RuntimeError>>()?;
        copy_files(&source_files, &staging, "archive Worker diagnostics")?;
        let (checksum, bytes, count) = checksum_files(&source_files, "archive Worker diagnostics")?;
        let manifest = DiagnosticsArchiveManifest {
            schema_version: ARCHIVE_SCHEMA_VERSION,
            operation_id: request.operation_id.clone(),
            workspace_id: request.workspace_id.clone(),
            source_runtime_id: request.source_runtime_id.clone(),
            source_worker_id: request.worker_id,
            input_fingerprint: request.input_fingerprint.clone(),
            content_checksum_sha256: checksum,
            content_bytes: bytes,
            content_file_count: count,
        };
        atomic_write_json(
            &staging.join("manifest.json"),
            &manifest,
            "archive Worker diagnostics",
        )?;
        sync_tree(&staging, "archive Worker diagnostics")?;
        fs::rename(&staging, &target).map_err(|source| RuntimeError::StoreIo {
            operation: "archive Worker diagnostics",
            path: target.clone(),
            source,
        })?;
        sync_directory(parent, "archive Worker diagnostics")?;
        validate_existing_diagnostics_archive(&target, request)
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(&staging);
    }
    result
}

fn validate_existing_diagnostics_archive(
    target: &Path,
    request: &WorkerRetentionExecutionRequest,
) -> Result<(), RuntimeError> {
    let manifest: DiagnosticsArchiveManifest = read_json(
        &target.join("manifest.json"),
        "verify Worker diagnostics archive",
    )?;
    if manifest.schema_version != ARCHIVE_SCHEMA_VERSION
        || manifest.operation_id != request.operation_id
        || manifest.workspace_id != request.workspace_id
        || manifest.source_runtime_id != request.source_runtime_id
        || manifest.source_worker_id != request.worker_id
        || manifest.input_fingerprint != request.input_fingerprint
    {
        return Err(RuntimeError::InvalidRequest(format!(
            "diagnostics archive operation {} does not match the retention request",
            request.operation_id
        )));
    }
    let mut files = collect_files(target, "verify Worker diagnostics archive")?;
    files.retain(|(relative, _)| relative != Path::new("manifest.json"));
    let (checksum, bytes, count) = checksum_files(&files, "verify Worker diagnostics archive")?;
    if checksum != manifest.content_checksum_sha256
        || bytes != manifest.content_bytes
        || count != manifest.content_file_count
    {
        return Err(RuntimeError::StoreCorrupt {
            operation: "verify Worker diagnostics archive",
            path: target.to_path_buf(),
            message: "diagnostics archive checksum or content summary mismatch".to_string(),
        });
    }
    Ok(())
}

fn diagnostics_files(
    worker_dir: &Path,
    operation: &'static str,
) -> Result<Vec<PathBuf>, RuntimeError> {
    let runs = worker_dir.join("runs");
    if !runs.is_dir() {
        return Ok(Vec::new());
    }
    let mut files = Vec::new();
    for (_, path) in collect_files(&runs, operation)? {
        let name = path.file_name().and_then(|name| name.to_str());
        if matches!(name, Some("worker.out.log" | "worker.err.log")) {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

fn collect_files(
    root: &Path,
    operation: &'static str,
) -> Result<Vec<(PathBuf, PathBuf)>, RuntimeError> {
    fn visit(
        root: &Path,
        current: &Path,
        operation: &'static str,
        files: &mut Vec<(PathBuf, PathBuf)>,
    ) -> Result<(), RuntimeError> {
        let mut entries = fs::read_dir(current)
            .map_err(|source| RuntimeError::StoreIo {
                operation,
                path: current.to_path_buf(),
                source,
            })?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|source| RuntimeError::StoreIo {
                operation,
                path: current.to_path_buf(),
                source,
            })?;
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let path = entry.path();
            let file_type = entry.file_type().map_err(|source| RuntimeError::StoreIo {
                operation,
                path: path.clone(),
                source,
            })?;
            if file_type.is_symlink() {
                return Err(RuntimeError::StoreCorrupt {
                    operation,
                    path,
                    message: "symlinks are not allowed in retained Worker evidence".to_string(),
                });
            }
            if file_type.is_dir() {
                visit(root, &path, operation, files)?;
            } else if file_type.is_file() {
                let relative = path
                    .strip_prefix(root)
                    .map_err(|_| RuntimeError::StoreCorrupt {
                        operation,
                        path: path.clone(),
                        message: "retention source escaped its aggregate root".to_string(),
                    })?
                    .to_path_buf();
                files.push((relative, path));
            } else {
                return Err(RuntimeError::StoreCorrupt {
                    operation,
                    path,
                    message: "unsupported retained Worker evidence entry".to_string(),
                });
            }
        }
        Ok(())
    }
    match fs::symlink_metadata(root) {
        Ok(metadata) if metadata.file_type().is_dir() => (),
        Ok(_) => {
            return Err(RuntimeError::StoreCorrupt {
                operation,
                path: root.to_path_buf(),
                message: "retention source is not a real directory".into(),
            });
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(source) => {
            return Err(RuntimeError::StoreIo {
                operation,
                path: root.to_path_buf(),
                source,
            });
        }
    }
    let mut files = Vec::new();
    visit(root, root, operation, &mut files)?;
    files.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(files)
}

fn checksum_files(
    files: &[(PathBuf, PathBuf)],
    operation: &'static str,
) -> Result<(String, u64, u64), RuntimeError> {
    let mut hasher = Sha256::new();
    let mut total = 0_u64;
    for (relative, path) in files {
        let relative = relative.to_string_lossy();
        hasher.update((relative.len() as u64).to_be_bytes());
        hasher.update(relative.as_bytes());
        let mut file = File::open(path).map_err(|source| RuntimeError::StoreIo {
            operation,
            path: path.clone(),
            source,
        })?;
        let length = file_len(path, operation)?;
        hasher.update(length.to_be_bytes());
        let mut buffer = [0_u8; 8192];
        loop {
            let read = file
                .read(&mut buffer)
                .map_err(|source| RuntimeError::StoreIo {
                    operation,
                    path: path.clone(),
                    source,
                })?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
        }
        total = total.saturating_add(length);
    }
    let digest = hasher.finalize();
    let checksum = digest
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    Ok((checksum, total, files.len() as u64))
}

// Preserve empty pending Session directories as well as files; their absence is
// otherwise indistinguishable from a damaged child slot on archive validation.
fn copy_external_directories(source: &Path, target: &Path) -> Result<(), RuntimeError> {
    fs::create_dir_all(target).map_err(|source| RuntimeError::StoreIo {
        operation: "archive external directories",
        path: target.to_path_buf(),
        source,
    })?;
    for entry in external_entries(source)? {
        let kind = entry.file_type().map_err(|source| RuntimeError::StoreIo {
            operation: "archive external directories",
            path: entry.path(),
            source,
        })?;
        if kind.is_dir() {
            copy_external_directories(&entry.path(), &target.join(entry.file_name()))?;
        } else if !kind.is_file() {
            return Err(external_corrupt(
                &entry.path(),
                "unsupported external copy source",
            ));
        }
    }
    Ok(())
}

fn copy_files(
    files: &[(PathBuf, PathBuf)],
    target_root: &Path,
    operation: &'static str,
) -> Result<(), RuntimeError> {
    for (relative, source_path) in files {
        let target = target_root.join(relative);
        let parent = target.parent().ok_or_else(|| RuntimeError::StoreCorrupt {
            operation,
            path: target.clone(),
            message: "retention copy target has no parent".to_string(),
        })?;
        fs::create_dir_all(parent).map_err(|source| RuntimeError::StoreIo {
            operation,
            path: parent.to_path_buf(),
            source,
        })?;
        let bytes = fs::read(source_path).map_err(|source| RuntimeError::StoreIo {
            operation,
            path: source_path.clone(),
            source,
        })?;
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)
            .map_err(|source| RuntimeError::StoreIo {
                operation,
                path: target.clone(),
                source,
            })?;
        file.write_all(&bytes)
            .and_then(|_| file.sync_all())
            .map_err(|source| RuntimeError::StoreIo {
                operation,
                path: target,
                source,
            })?;
    }
    Ok(())
}

pub(crate) fn atomic_write_json<T: Serialize>(
    path: &Path,
    value: &T,
    operation: &'static str,
) -> Result<(), RuntimeError> {
    let parent = path.parent().ok_or_else(|| RuntimeError::StoreCorrupt {
        operation,
        path: path.to_path_buf(),
        message: "retention record has no parent".to_string(),
    })?;
    fs::create_dir_all(parent).map_err(|source| RuntimeError::StoreIo {
        operation,
        path: parent.to_path_buf(),
        source,
    })?;
    let temporary = temporary_path(path);
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
            .map_err(|source| RuntimeError::StoreIo {
                operation,
                path: temporary.clone(),
                source,
            })?;
        serde_json::to_writer_pretty(&mut file, value).map_err(|source| {
            RuntimeError::StoreCorrupt {
                operation,
                path: temporary.clone(),
                message: source.to_string(),
            }
        })?;
        file.write_all(b"\n")
            .and_then(|_| file.sync_all())
            .map_err(|source| RuntimeError::StoreIo {
                operation,
                path: temporary.clone(),
                source,
            })?;
        drop(file);
        fs::rename(&temporary, path).map_err(|source| RuntimeError::StoreIo {
            operation,
            path: path.to_path_buf(),
            source,
        })?;
        sync_directory(parent, operation)
    })();
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result
}

fn read_json<T: for<'de> Deserialize<'de>>(
    path: &Path,
    operation: &'static str,
) -> Result<T, RuntimeError> {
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
    serde_json::from_reader(file).map_err(|source| RuntimeError::StoreCorrupt {
        operation,
        path: path.to_path_buf(),
        message: source.to_string(),
    })
}

fn sync_tree(path: &Path, operation: &'static str) -> Result<(), RuntimeError> {
    let mut directories = vec![path.to_path_buf()];
    let mut index = 0;
    while index < directories.len() {
        let current = directories[index].clone();
        index += 1;
        for entry in fs::read_dir(&current).map_err(|source| RuntimeError::StoreIo {
            operation,
            path: current.clone(),
            source,
        })? {
            let entry = entry.map_err(|source| RuntimeError::StoreIo {
                operation,
                path: current.clone(),
                source,
            })?;
            if entry.path().is_dir() {
                directories.push(entry.path());
            }
        }
    }
    for directory in directories.into_iter().rev() {
        sync_directory(&directory, operation)?;
    }
    Ok(())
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

fn file_len(path: &Path, operation: &'static str) -> Result<u64, RuntimeError> {
    fs::metadata(path)
        .map(|metadata| metadata.len())
        .map_err(|source| RuntimeError::StoreIo {
            operation,
            path: path.to_path_buf(),
            source,
        })
}

fn temporary_path(path: &Path) -> PathBuf {
    let sequence = NEXT_TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("retention");
    path.with_file_name(format!(".{name}.tmp-{}-{sequence}", std::process::id()))
}

#[cfg(all(test, feature = "fs-store"))]
#[path = "retention/legacy_removal_tests.rs"]
mod legacy_removal_tests;

#[cfg(all(test, feature = "fs-store"))]
#[path = "retention/runtime_v5_tests.rs"]
mod runtime_v5_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};

    pub(super) fn write_json(path: &Path, value: &impl Serialize) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, serde_json::to_vec_pretty(value).unwrap()).unwrap();
    }

    fn source(root: &Path, worker_id: WorkerId) {
        let worker = root.join("workers").join(worker_id.to_string());
        write_json(
            &worker.join("worker.json"),
            &serde_json::json!({
                "workspace_id": "workspace-a"
            }),
        );
        write_json(
            &worker.join("session/session.json"),
            &serde_json::json!({"schema_version": 1, "session_id": "00000000-0000-4000-8000-000000000001"}),
        );
        fs::create_dir_all(worker.join("session/segments")).unwrap();
        fs::write(worker.join("session/segments/segment-a.jsonl"), b"one\n").unwrap();
        fs::create_dir_all(worker.join("runs/attempt-a")).unwrap();
        fs::write(
            worker.join("runs/attempt-a/worker.out.log"),
            b"diagnostic\n",
        )
        .unwrap();
        fs::write(worker.join("runs/attempt-a/worker.sock"), b"not retained").unwrap();
    }

    pub(super) fn request(
        worker_id: WorkerId,
        disposition: SessionDisposition,
    ) -> WorkerRetentionExecutionRequest {
        WorkerRetentionExecutionRequest {
            operation_id: "operation-a".to_string(),
            input_fingerprint: "fingerprint-a".to_string(),
            archive_id: (disposition == SessionDisposition::Archive)
                .then(|| "archive-a".to_string()),
            workspace_id: "workspace-a".to_string(),
            source_runtime_id: "runtime-a".to_string(),
            worker_id,
            source_created_at: "2026-01-01T00:00:00Z".to_string(),
            removed_at: "2026-01-02T00:00:00Z".to_string(),
            effective_profile: Some("builtin:coder".to_string()),
            retention_class: None,
            policy_id: "policy-a".to_string(),
            session_disposition: disposition,
            diagnostics_disposition: DiagnosticsDisposition::Purge,
        }
    }

    fn seed_external_test_session(
        store: &impl session_store::Store,
        session: session_store::SessionId,
        segment: session_store::SegmentId,
    ) {
        store
            .create_segment(
                session,
                segment,
                &[session_store::LogEntry::AnnotatedSegmentStart {
                    ts: 1,
                    session_id: session,
                    system_prompt: None,
                    config: Default::default(),
                    history: Vec::new(),
                    forked_from: None,
                    compacted_from: None,
                }],
            )
            .unwrap();
    }

    /// Use the actual Host capability and child publication wrappers, not a mock
    /// registry decoder. Both descendants deliberately occupy flat sibling slots.
    fn external_source(
        root: &Path,
        worker: WorkerId,
    ) -> (session_store::SessionId, Vec<ExternalSessionBinding>) {
        use session_store::WorkerMetadataStore;
        let aggregate = root.join("workers").join(worker.to_string());
        write_json(
            &aggregate.join("worker.json"),
            &serde_json::json!({"workspace_id": "workspace-a"}),
        );
        let parent = session_store::new_session_id();
        let segment = session_store::new_segment_id();
        let store = session_store::WorkerSessionStore::new(aggregate.join("session")).unwrap();
        seed_external_test_session(&store, parent, segment);
        let mut metadata = session_store::WorkerMetadata::new(
            worker.to_string(),
            Some(session_store::WorkerActiveSegmentRef::active_segment(
                parent, segment,
            )),
        );
        metadata.workspace_id = Some("workspace-a".into());
        write_json(&aggregate.join("metadata.json"), &metadata);
        let namespace = "builtin.sub-worker";
        let storage = session_store::external_storage::FeatureExternalStorage::open(
            aggregate.join("external").join(namespace),
        )
        .unwrap()
        .with_parent_retention(runtime_session_retention(root), parent);
        // Opaque, intentionally not JSON: Host retention must not decode Feature state.
        storage
            .publish_registry(b"\xffopaque Feature registry\n")
            .unwrap();
        let mut bindings = Vec::new();
        for name in ["child", "grandchild"] {
            let child_id = uuid::Uuid::now_v7();
            let session = session_store::new_session_id();
            let segment = session_store::new_segment_id();
            let store = storage.child_store(child_id, name, true).unwrap();
            seed_external_test_session(&store, session, session_store::new_segment_id());
            seed_external_test_session(&store, session, segment);
            let mut metadata = session_store::WorkerMetadata::new(
                name,
                Some(session_store::WorkerActiveSegmentRef::active_segment(
                    session, segment,
                )),
            );
            metadata.workspace_id = Some("workspace-a".into());
            store.write(&metadata).unwrap();
            bindings.push(ExternalSessionBinding {
                namespace: namespace.into(),
                child_id,
                session_id: Some(session),
                active_segment_id: Some(segment),
                materialized: true,
            });
        }
        bindings.sort_by_key(|binding| binding.child_id);
        (parent, bindings)
    }

    #[test]
    fn external_inventory_rejects_temp_lookalikes_and_nonregular_publisher_names() {
        for kind in ["unknown", "bad-pid", "bad-uuid", "directory", "symlink"] {
            let temp = tempfile::tempdir().unwrap();
            let worker = WorkerId::now_v7();
            external_source(temp.path(), worker);
            let aggregate = temp.path().join("workers").join(worker.to_string());
            let namespace = aggregate.join("external/builtin.sub-worker");
            let id = uuid::Uuid::now_v7();
            let name = match kind {
                "unknown" => "unmapped.swp".to_owned(),
                "bad-pid" => format!(".registry.tmp-01-{id}"),
                "bad-uuid" => format!(".registry.tmp-1-{}", uuid::Uuid::nil()),
                _ => format!(".registry.tmp-1-{id}"),
            };
            let path = namespace.join(name);
            let outside = temp.path().join("outside");
            fs::write(&outside, b"must remain unchanged").unwrap();
            match kind {
                "directory" => fs::create_dir(&path).unwrap(),
                "symlink" => {
                    #[cfg(unix)]
                    std::os::unix::fs::symlink(&outside, &path).unwrap();
                    #[cfg(not(unix))]
                    continue;
                }
                _ => fs::write(&path, b"unmapped bytes").unwrap(),
            }
            let canonical = fs::read(namespace.join("registry.json")).unwrap();
            for purpose in [
                ExternalInventoryPurpose::Retention,
                ExternalInventoryPurpose::MigrationDiscovery,
            ] {
                assert!(
                    external_session_bindings_for(&aggregate, "workspace-a", purpose).is_err(),
                    "{kind}"
                );
                assert_eq!(
                    fs::read(namespace.join("registry.json")).unwrap(),
                    canonical
                );
                assert_eq!(fs::read(&outside).unwrap(), b"must remain unchanged");
                assert!(fs::symlink_metadata(&path).is_ok());
            }
        }
    }

    #[test]
    fn external_archive_preserves_actual_unpublished_registry_temp_without_promotion() {
        let temp = tempfile::tempdir().unwrap();
        let worker = WorkerId::now_v7();
        let (_, bindings) = external_source(temp.path(), worker);
        let provider = FsWorkerRetentionProvider::new(temp.path());
        let aggregate = provider.worker_dir(worker);
        let namespace = aggregate.join("external/builtin.sub-worker");
        let storage =
            session_store::external_storage::FeatureExternalStorage::open(&namespace).unwrap();
        let canonical = storage.read_registry().unwrap().unwrap();
        let observed = std::sync::Arc::new(std::sync::Mutex::new(None));
        let captured = observed.clone();
        storage
            .after_registry_temp_sync(move |path| {
                *captured.lock().unwrap() = Some(path.to_path_buf());
                Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "actual publisher post-sync fault",
                ))
            })
            .unwrap();
        assert!(
            storage
                .publish_registry(b"unpublished, never canonical")
                .is_err()
        );
        let temporary = observed.lock().unwrap().take().unwrap();
        let relative = temporary
            .strip_prefix(aggregate.join("external"))
            .unwrap()
            .to_path_buf();
        assert_eq!(
            fs::read(namespace.join("registry.json")).unwrap(),
            canonical
        );
        drop(storage);
        assert_eq!(
            external_session_bindings(&aggregate, "workspace-a").unwrap(),
            bindings
        );
        let result = provider
            .execute(&request(worker, SessionDisposition::Archive))
            .unwrap();
        let archive = provider.archive_dir("archive-a").unwrap();
        assert_eq!(
            archive_external_bindings(&archive, result.archive.as_ref().unwrap()).unwrap(),
            bindings
        );
        assert_eq!(
            fs::read(archive.join("session/external").join(relative)).unwrap(),
            b"unpublished, never canonical"
        );
        assert_eq!(
            fs::read(archive.join("session/external/builtin.sub-worker/registry.json")).unwrap(),
            canonical
        );
    }

    #[test]
    fn worker_retention_archives_unreadable_child_logs_as_stored() {
        for suffix in [".jsonl", ".trace.jsonl"] {
            let temp = tempfile::tempdir().unwrap();
            let worker = WorkerId::now_v7();
            let (parent, children) = external_source(temp.path(), worker);
            let provider = FsWorkerRetentionProvider::new(temp.path());
            let aggregate = provider.worker_dir(worker);
            let child = &children[0];
            let log = child
                .aggregate(&aggregate)
                .join("session/segments")
                .join(format!("{}{suffix}", child.active_segment_id.unwrap()));
            let bytes = b"unreadable child log\n";
            fs::write(&log, bytes).unwrap();

            let inventory = provider
                .inventory("workspace-a", "runtime-a", worker)
                .unwrap();
            assert_eq!(inventory.session_id, Some(parent.to_string()));
            assert_eq!(
                external_session_bindings_for(
                    &aggregate,
                    "workspace-a",
                    ExternalInventoryPurpose::MigrationDiscovery,
                )
                .unwrap(),
                children[1..],
            );

            let relative = log.strip_prefix(&aggregate).unwrap();
            let result = provider
                .execute(&request(worker, SessionDisposition::Archive))
                .unwrap();
            let archive = provider.archive_dir("archive-a").unwrap();
            assert!(result.source_removed);
            assert_eq!(
                fs::read(archive.join("session").join(relative)).unwrap(),
                bytes
            );
        }
    }

    #[test]
    fn external_parent_archive_preserves_child_grandchild_and_opaque_bytes() {
        let temp = tempfile::tempdir().unwrap();
        let worker = WorkerId::now_v7();
        let (_, bindings) = external_source(temp.path(), worker);
        let provider = FsWorkerRetentionProvider::new(temp.path());
        let aggregate = provider.worker_dir(worker);
        let originals = collect_files(&aggregate.join("external"), "test")
            .unwrap()
            .into_iter()
            .map(|(relative, path)| (relative, fs::read(path).unwrap()))
            .collect::<Vec<_>>();
        let inventory = provider
            .inventory("workspace-a", "runtime-a", worker)
            .unwrap();
        let external_bytes = originals
            .iter()
            .map(|(_, bytes)| bytes.len() as u64)
            .sum::<u64>();
        assert!(inventory.session_bytes > external_bytes);
        let request = request(worker, SessionDisposition::Archive);
        let result = provider.execute(&request).unwrap();
        let manifest = result.archive.as_ref().unwrap();
        assert!(manifest.retained_sessions.is_empty());
        let archive = provider.archive_dir("archive-a").unwrap();
        assert_eq!(
            archive_external_bindings(&archive, manifest).unwrap(),
            bindings
        );
        for (relative, bytes) in originals {
            assert_eq!(
                fs::read(archive.join("session/external").join(relative)).unwrap(),
                bytes
            );
        }
        assert!(!aggregate.exists());
        assert_eq!(provider.execute(&request).unwrap(), result);
        // Child bytes participate in the same whole-archive checksum as the parent.
        let child = &bindings[0];
        fs::write(
            child
                .aggregate(&archive.join("session"))
                .join("session/segments")
                .join(format!("{}.jsonl", child.active_segment_id.unwrap())),
            b"tampered\n",
        )
        .unwrap();
        assert!(provider.session_archive("archive-a").is_err());
        assert!(provider.completed_for(&request).is_err());
    }

    #[test]
    fn external_child_and_grandchild_pins_block_ordinary_parent_purge() {
        use session_store::retention::{SessionDeletionIntent, SessionRetentionPin};
        for pinned_child in 0..2 {
            let temp = tempfile::tempdir().unwrap();
            let worker = WorkerId::now_v7();
            let (_, bindings) = external_source(temp.path(), worker);
            let provider = FsWorkerRetentionProvider::new(temp.path());
            let aggregate = provider.worker_dir(worker);
            let pinned = bindings[pinned_child].session_id.unwrap();
            let retention = runtime_session_retention(temp.path());
            let pin = SessionRetentionPin(uuid::Uuid::now_v7());
            retention.pin(pinned, pin, || Ok(true)).unwrap();
            assert!(
                delete_worker_aggregate(temp.path(), &aggregate, SessionDeletionIntent::Ordinary)
                    .is_err()
            );
            assert!(
                provider
                    .execute(&request(worker, SessionDisposition::Purge))
                    .is_err()
            );
            assert!(aggregate.join("external").exists());
            assert_eq!(retention.pins(pinned).unwrap(), [pin]);
            // Transfer is not destruction: a pinned child can move intact to an archive.
            let mut archive_request = request(worker, SessionDisposition::Archive);
            archive_request.operation_id = "archive-pinned".into();
            assert!(provider.execute(&archive_request).unwrap().source_removed);
            assert_eq!(retention.pins(pinned).unwrap(), [pin]);
        }
    }

    #[test]
    fn whole_worker_erase_retries_partial_cleanup_from_exact_fenced_membership() {
        use session_store::retention::SessionDeletionIntent;
        for missing in [
            "metadata.json",
            "session/session.json",
            "active_segment",
            "worker.json",
        ] {
            let temp = tempfile::tempdir().unwrap();
            let worker = WorkerId::now_v7();
            let (parent, children) = external_source(temp.path(), worker);
            let aggregate = temp.path().join("workers").join(worker.to_string());
            let child = children[0].aggregate(&aggregate);
            let damaged = match missing {
                "worker.json" => aggregate.join("worker.json"),
                "active_segment" => child
                    .join("session/segments")
                    .join(format!("{}.jsonl", children[0].active_segment_id.unwrap())),
                path => child.join(path),
            };
            assert!(
                delete_worker_aggregate_with_cleanup(
                    temp.path(),
                    &aggregate,
                    SessionDeletionIntent::ErasePermanently,
                    |_| {
                        fs::remove_file(&damaged)?;
                        Err(std::io::Error::other("injected partial Worker cleanup"))
                    }
                )
                .is_err()
            );
            let record = worker_erase_record_path(temp.path(), &aggregate).unwrap();
            assert!(record.is_file());
            let retention = runtime_session_retention(temp.path());
            for session in
                std::iter::once(parent).chain(children.iter().filter_map(|child| child.session_id))
            {
                assert!(
                    matches!(retention.ensure_live(session), Err(session_store::StoreError::SessionErased(id)) if id == session)
                );
            }
            let other = temp
                .path()
                .join("workers")
                .join(WorkerId::now_v7().to_string());
            fs::create_dir_all(&other).unwrap();
            fs::write(other.join("sentinel"), b"unrelated").unwrap();
            let other_record = worker_erase_record_path(temp.path(), &other).unwrap();
            fs::copy(&record, other_record).unwrap();
            assert!(
                delete_worker_aggregate(
                    temp.path(),
                    &other,
                    SessionDeletionIntent::ErasePermanently
                )
                .is_err()
            );
            assert!(other.join("sentinel").is_file());
            if missing != "worker.json" {
                write_json(
                    &aggregate.join("worker.json"),
                    &serde_json::json!({"workspace_id":"wrong-workspace"}),
                );
                assert!(
                    delete_worker_aggregate(
                        temp.path(),
                        &aggregate,
                        SessionDeletionIntent::ErasePermanently
                    )
                    .is_err()
                );
                write_json(
                    &aggregate.join("worker.json"),
                    &serde_json::json!({"workspace_id":"workspace-a"}),
                );
            }
            delete_worker_aggregate(
                temp.path(),
                &aggregate,
                SessionDeletionIntent::ErasePermanently,
            )
            .unwrap();
            assert!(!aggregate.exists());
            delete_worker_aggregate(
                temp.path(),
                &aggregate,
                SessionDeletionIntent::ErasePermanently,
            )
            .unwrap();
            assert!(
                matches!(retention.lock_live(parent), Err(session_store::StoreError::SessionErased(id)) if id == parent)
            );
        }
    }

    #[test]
    fn external_whole_parent_erase_removes_originals_and_interrupted_archive_copies() {
        use session_store::retention::{SessionDeletionIntent, SessionRetentionPin};
        let temp = tempfile::tempdir().unwrap();
        let worker = WorkerId::now_v7();
        let (parent, bindings) = external_source(temp.path(), worker);
        let provider = FsWorkerRetentionProvider::new(temp.path());
        let aggregate = provider.worker_dir(worker);
        let storage = session_store::external_storage::FeatureExternalStorage::open(
            aggregate.join("external/builtin.sub-worker"),
        )
        .unwrap()
        .with_parent_retention(runtime_session_retention(temp.path()), parent);
        let child_metadata: session_store::WorkerMetadata = read_json(
            &bindings[0].aggregate(&aggregate).join("metadata.json"),
            "test",
        )
        .unwrap();
        let stale_child = storage
            .child_store(bindings[0].child_id, &child_metadata.worker_name, false)
            .unwrap();
        // Model the crash window after archive publication but before source removal.
        let manifest = commit_session_archive(
            &provider,
            &request(worker, SessionDisposition::Archive),
            &aggregate,
        )
        .unwrap();
        let archive = provider.archive_dir("archive-a").unwrap();
        let staging = archive.with_file_name(format!(".archive-a.tmp-{}-777", std::process::id()));
        fs::create_dir(&staging).unwrap();
        copy_files(&collect_files(&archive, "test").unwrap(), &staging, "test").unwrap();
        let retention = runtime_session_retention(temp.path());
        for session in bindings.iter().filter_map(|binding| binding.session_id) {
            retention
                .pin(session, SessionRetentionPin(uuid::Uuid::now_v7()), || {
                    Ok(true)
                })
                .unwrap();
        }
        delete_worker_aggregate(
            temp.path(),
            &aggregate,
            SessionDeletionIntent::ErasePermanently,
        )
        .unwrap();
        assert!(!aggregate.exists());
        use session_store::Store;
        assert!(
            matches!(stale_child.append(bindings[0].session_id.unwrap(), bindings[0].active_segment_id.unwrap(),
            &session_store::LogEntry::TurnEnd { ts: 2, turn_count: 1 }),
            Err(session_store::StoreError::SessionErased(id)) if id == parent)
        );
        assert!(!aggregate.exists());
        for copy in [&archive, &staging] {
            assert!(!copy.join("session/external").exists());
            assert!(!copy.join("session/session.json").exists());
            // The immutable route/identity attestation remains for erasure recovery.
            assert_eq!(
                archive_external_bindings(copy, &manifest).unwrap(),
                bindings
            );
        }
        for session in
            std::iter::once(parent).chain(bindings.iter().filter_map(|binding| binding.session_id))
        {
            assert!(
                matches!(retention.ensure_live(session), Err(session_store::StoreError::SessionErased(id)) if id == session)
            );
        }
    }

    #[test]
    fn erasing_archived_parent_alone_also_erases_external_subtree() {
        use session_store::retention::SessionDeletionIntent;
        let temp = tempfile::tempdir().unwrap();
        let worker = WorkerId::now_v7();
        let (parent, _) = external_source(temp.path(), worker);
        let provider = FsWorkerRetentionProvider::new(temp.path());
        provider
            .execute(&request(worker, SessionDisposition::Archive))
            .unwrap();
        runtime_session_retention(temp.path())
            .delete(parent, SessionDeletionIntent::ErasePermanently, || {
                remove_archived_session_copies(temp.path(), parent)
            })
            .unwrap();
        assert!(
            !provider
                .archive_dir("archive-a")
                .unwrap()
                .join("session/external")
                .exists()
        );
    }

    #[test]
    fn external_pending_slots_keep_observed_ids_without_inventing_sessions() {
        use session_store::WorkerMetadataStore;
        let temp = tempfile::tempdir().unwrap();
        let worker = WorkerId::now_v7();
        let (parent, _) = external_source(temp.path(), worker);
        let provider = FsWorkerRetentionProvider::new(temp.path());
        let aggregate = provider.worker_dir(worker);
        let storage = session_store::external_storage::FeatureExternalStorage::open(
            aggregate.join("external/builtin.sub-worker"),
        )
        .unwrap()
        .with_parent_retention(runtime_session_retention(temp.path()), parent);
        let pending = session_store::new_session_id();
        let mut slots = Vec::new();
        for (name, active) in [
            (
                "pending",
                Some(session_store::WorkerActiveSegmentRef::pending_segment(
                    pending,
                )),
            ),
            ("unseeded", None),
        ] {
            let child_id = uuid::Uuid::now_v7();
            let child = storage.child_store(child_id, name, true).unwrap();
            child
                .write(&session_store::WorkerMetadata::new(name, active))
                .unwrap();
            slots.push(child_id);
        }
        drop(storage);
        let observed = external_session_bindings(&aggregate, "workspace-a").unwrap();
        assert_eq!(
            observed
                .iter()
                .find(|binding| binding.child_id == slots[0])
                .unwrap()
                .session_id,
            Some(pending)
        );
        assert_eq!(
            observed
                .iter()
                .find(|binding| binding.child_id == slots[1])
                .unwrap()
                .session_id,
            None
        );
        let manifest = provider
            .execute(&request(worker, SessionDisposition::Archive))
            .unwrap()
            .archive
            .unwrap();
        let archive = provider.archive_dir("archive-a").unwrap();
        assert_eq!(
            archive_external_bindings(&archive, &manifest).unwrap(),
            observed
        );
        for id in slots {
            let slot = archive
                .join("session/external/builtin.sub-worker/children")
                .join(id.to_string());
            assert!(slot.join("session/segments").is_dir());
            assert!(!slot.join("session/session.json").exists());
        }
        assert!(provider.session_archive("archive-a").is_ok());
    }

    #[test]
    fn external_ownership_or_layout_errors_block_archive_and_purge() {
        use session_store::retention::SessionDeletionIntent;
        for case in [
            "metadata_missing",
            "metadata_corrupt",
            "manifest_missing",
            "manifest_corrupt",
            "active_segment_missing",
            "identity_mismatch",
            "registry_missing",
            "unmapped",
            "namespace_file",
        ] {
            let temp = tempfile::tempdir().unwrap();
            let worker = WorkerId::now_v7();
            let (_, bindings) = external_source(temp.path(), worker);
            let provider = FsWorkerRetentionProvider::new(temp.path());
            let aggregate = provider.worker_dir(worker);
            let child = bindings[0].aggregate(&aggregate);
            let segment = child
                .join("session/segments")
                .join(format!("{}.jsonl", bindings[0].active_segment_id.unwrap()));
            match case {
                "metadata_missing" => fs::remove_file(child.join("metadata.json")).unwrap(),
                "metadata_corrupt" => fs::write(child.join("metadata.json"), b"not JSON").unwrap(),
                "manifest_missing" => fs::remove_file(child.join("session/session.json")).unwrap(),
                "manifest_corrupt" => {
                    fs::write(child.join("session/session.json"), b"not JSON").unwrap()
                }
                "active_segment_missing" => fs::remove_file(segment).unwrap(),
                "identity_mismatch" => {
                    let path = child.join("metadata.json");
                    let mut metadata: session_store::WorkerMetadata =
                        read_json(&path, "test").unwrap();
                    metadata.active.as_mut().unwrap().session_id = session_store::new_session_id();
                    write_json(&path, &metadata);
                }
                "registry_missing" => {
                    fs::remove_file(aggregate.join("external/builtin.sub-worker/registry.json"))
                        .unwrap()
                }
                "unmapped" => fs::write(
                    aggregate.join("external/builtin.sub-worker/unmapped.json"),
                    b"unknown",
                )
                .unwrap(),
                "namespace_file" => {
                    fs::write(aggregate.join("external/unmapped-feature"), b"unknown").unwrap()
                }
                _ => unreachable!(),
            }
            let before =
                checksum_files(&collect_files(&aggregate, "test").unwrap(), "test").unwrap();
            assert!(
                provider
                    .inventory("workspace-a", "runtime-a", worker)
                    .is_err(),
                "{case}"
            );
            assert!(
                provider
                    .execute(&request(worker, SessionDisposition::Archive))
                    .is_err(),
                "{case}"
            );
            assert!(
                delete_worker_aggregate(temp.path(), &aggregate, SessionDeletionIntent::Ordinary)
                    .is_err(),
                "{case}"
            );
            assert_eq!(
                checksum_files(&collect_files(&aggregate, "test").unwrap(), "test").unwrap(),
                before,
                "{case}"
            );
            assert!(
                !provider.archive_dir("archive-a").unwrap().exists(),
                "{case}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn external_symlinks_are_not_followed_or_treated_as_absent() {
        use std::os::unix::fs::symlink;
        for route in [
            "external",
            "external/builtin.sub-worker",
            "metadata",
            "session",
        ] {
            let temp = tempfile::tempdir().unwrap();
            let outside = tempfile::tempdir().unwrap();
            let worker = WorkerId::now_v7();
            let (_, bindings) = external_source(temp.path(), worker);
            let provider = FsWorkerRetentionProvider::new(temp.path());
            let aggregate = provider.worker_dir(worker);
            let path = match route {
                "metadata" => bindings[0].aggregate(&aggregate).join("metadata.json"),
                "session" => bindings[0].aggregate(&aggregate).join("session"),
                _ => aggregate.join(route),
            };
            if path.is_dir() {
                fs::remove_dir_all(&path).unwrap();
            } else {
                fs::remove_file(&path).unwrap();
            }
            symlink(outside.path().join("missing"), &path).unwrap();
            assert!(
                provider
                    .execute(&request(worker, SessionDisposition::Archive))
                    .is_err(),
                "{route}"
            );
            assert!(aggregate.exists());
            assert!(fs::read_dir(outside.path()).unwrap().next().is_none());
        }
    }

    #[cfg(feature = "fs-store")]
    #[test]
    fn damaged_child_metadata_is_deferred_on_migration_and_blocks_retention() {
        use crate::fs_store::{FsRuntimeStore, SCHEMA_VERSION};
        // Generic Host inventory/migration boundary, not ordinary Spawn coverage.
        // The controller/Feature connection is covered by worker_backend regressions.
        for (relative, missing) in [
            ("metadata.json", false),
            ("metadata.json", true),
            ("session/session.json", false),
            ("session/session.json", true),
            ("active_log", true),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().join("runtime");
            let (worker, _, _) = super::runtime_v5_tests::runtime_fixture(&root, SCHEMA_VERSION);
            drop(FsRuntimeStore::open_or_create(root.clone(), "runtime-a").unwrap());
            let aggregate = root.join("workers").join(worker.to_string());
            let scratch = tempfile::tempdir().unwrap();
            let (_, children) = external_source(scratch.path(), worker);
            let external = scratch
                .path()
                .join("workers")
                .join(worker.to_string())
                .join("external");
            fs::create_dir_all(aggregate.join("external")).unwrap();
            copy_files(
                &collect_files(&external, "test").unwrap(),
                &aggregate.join("external"),
                "test",
            )
            .unwrap();
            let damaged = if relative == "active_log" {
                children[0]
                    .aggregate(&aggregate)
                    .join("session/segments")
                    .join(format!("{}.jsonl", children[0].active_segment_id.unwrap()))
            } else {
                children[0].aggregate(&aggregate).join(relative)
            };
            if missing {
                fs::remove_file(&damaged).unwrap();
            } else {
                fs::write(&damaged, b"invalid child bytes\n").unwrap();
            }
            let original = fs::read(&damaged).ok();
            let healthy = children[1].aggregate(&aggregate).join("session");
            let marker = healthy.join("session.json");
            let mut historical: serde_json::Value = read_json(&marker, "test").unwrap();
            historical["schema_version"] = serde_json::json!(5);
            write_json(&marker, &historical);
            assert!(external_session_bindings(&aggregate, "workspace-a").is_err());
            assert!(sessions_require_migration(&root).unwrap());
            drop(FsRuntimeStore::open_or_create(root.clone(), "runtime-a").unwrap());
            session_store::WorkerSessionStore::open_read_only(&healthy).unwrap();
            assert_eq!(fs::read(&damaged).ok(), original);
            assert!(!sessions_require_migration(&root).unwrap());
            assert!(external_session_bindings(&aggregate, "workspace-a").is_err());
            let provider = FsWorkerRetentionProvider::new(&root);
            assert!(
                commit_session_archive(
                    &provider,
                    &request(worker, SessionDisposition::Archive),
                    &aggregate
                )
                .is_err()
            );
            assert!(aggregate.exists());
            assert_eq!(fs::read(&damaged).ok(), original);
        }
    }

    #[cfg(feature = "fs-store")]
    #[test]
    fn pending_primary_migrates_external_child_through_runtime_staging() {
        use crate::fs_store::{FsRuntimeStore, FsRuntimeStoreOptions, SCHEMA_VERSION};
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("runtime");
        let (worker, parent, _) = super::runtime_v5_tests::runtime_fixture(&root, SCHEMA_VERSION);
        let aggregate = root.join("workers").join(worker.to_string());
        let scratch = tempfile::tempdir().unwrap();
        let (_, children) = external_source(scratch.path(), worker);
        let external = scratch
            .path()
            .join("workers")
            .join(worker.to_string())
            .join("external");
        fs::create_dir_all(aggregate.join("external")).unwrap();
        copy_files(
            &collect_files(&external, "test").unwrap(),
            &aggregate.join("external"),
            "test",
        )
        .unwrap();
        fs::remove_dir_all(aggregate.join("session")).unwrap();
        let mut metadata: session_store::WorkerMetadata =
            read_json(&aggregate.join("metadata.json"), "test").unwrap();
        metadata.active = Some(session_store::WorkerActiveSegmentRef::pending_segment(
            parent,
        ));
        write_json(&aggregate.join("metadata.json"), &metadata);
        let pending_before = serde_json::to_value(&metadata).unwrap();
        let child = children[0].aggregate(&aggregate).join("session");
        let marker = child.join("session.json");
        let mut historical: serde_json::Value = read_json(&marker, "test").unwrap();
        historical["schema_version"] = serde_json::json!(5);
        write_json(&marker, &historical);
        let segment = children[0].active_segment_id.unwrap();
        let log = child.join("segments").join(format!("{segment}.jsonl"));
        let original = fs::read(&log).unwrap();
        let options = FsRuntimeStoreOptions::new(&root).with_runtime_id("runtime-a");
        assert!(
            FsRuntimeStore::migration_plan(&options)
                .unwrap()
                .migration_required
        );
        assert_eq!(
            fs::read(&marker).unwrap(),
            serde_json::to_vec_pretty(&historical).unwrap()
        );
        FsRuntimeStore::migrate(&options).unwrap();
        let store = session_store::WorkerSessionStore::open_read_only(&child).unwrap();
        use session_store::Store;
        assert_eq!(
            store
                .read_all_read_only(children[0].session_id.unwrap(), segment)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(fs::read(log).unwrap(), original);
        let pending_after: session_store::WorkerMetadata =
            read_json(&aggregate.join("metadata.json"), "test").unwrap();
        assert_eq!(serde_json::to_value(pending_after).unwrap(), pending_before);
        assert!(!aggregate.join("session/session.json").exists());
        assert!(
            !FsRuntimeStore::migration_plan(&options)
                .unwrap()
                .migration_required
        );
        FsRuntimeStore::migrate(&options).unwrap();
        assert!(!aggregate.join("session/session.json").exists());
    }

    #[cfg(feature = "fs-store")]
    #[test]
    fn pending_primary_archive_migrates_external_child_without_materializing_parent() {
        use crate::fs_store::{FsRuntimeStore, FsRuntimeStoreOptions, SCHEMA_VERSION};
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("runtime");
        let (worker, parent, _) = super::runtime_v5_tests::runtime_fixture(&root, SCHEMA_VERSION);
        let aggregate = root.join("workers").join(worker.to_string());
        let scratch = tempfile::tempdir().unwrap();
        let (_, children) = external_source(scratch.path(), worker);
        let external = scratch
            .path()
            .join("workers")
            .join(worker.to_string())
            .join("external");
        fs::create_dir_all(aggregate.join("external")).unwrap();
        copy_files(
            &collect_files(&external, "test").unwrap(),
            &aggregate.join("external"),
            "test",
        )
        .unwrap();
        fs::remove_dir_all(aggregate.join("session")).unwrap();
        let mut metadata: session_store::WorkerMetadata =
            read_json(&aggregate.join("metadata.json"), "test").unwrap();
        metadata.active = Some(session_store::WorkerActiveSegmentRef::pending_segment(
            parent,
        ));
        write_json(&aggregate.join("metadata.json"), &metadata);
        let marker = children[0]
            .aggregate(&aggregate)
            .join("session/session.json");
        let mut historical: serde_json::Value = read_json(&marker, "test").unwrap();
        historical["schema_version"] = serde_json::json!(5);
        write_json(&marker, &historical);
        let provider = FsWorkerRetentionProvider::new(&root);
        let request = request(worker, SessionDisposition::Archive);
        let manifest = commit_session_archive(&provider, &request, &aggregate).unwrap();
        assert!(manifest.source_active_segment_id.is_none());
        // Only the archive contains the historical child; the live owner stays pending.
        fs::remove_dir_all(aggregate.join("external")).unwrap();
        let archive = provider.archive_dir("archive-a").unwrap();
        let archive_manifest = fs::read(archive.join("manifest.json")).unwrap();
        let child = children[0]
            .aggregate(&archive.join("session"))
            .join("session");
        let segment = children[0].active_segment_id.unwrap();
        let log = child.join("segments").join(format!("{segment}.jsonl"));
        let committed = fs::read(&log).unwrap();
        assert!(session_store::WorkerSessionStore::open_read_only(&child).is_err());
        let options = FsRuntimeStoreOptions::new(&root).with_runtime_id("runtime-a");
        assert!(
            FsRuntimeStore::migration_plan(&options)
                .unwrap()
                .migration_required
        );
        FsRuntimeStore::migrate(&options).unwrap();
        let store = session_store::WorkerSessionStore::open_read_only(&child).unwrap();
        assert_eq!(
            store
                .read_all_read_only(children[0].session_id.unwrap(), segment)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(fs::read(log).unwrap(), committed);
        assert_eq!(
            fs::read(archive.join("manifest.json")).unwrap(),
            archive_manifest
        );
        assert!(!archive.join("session/session.json").exists());
        assert!(!aggregate.join("session/session.json").exists());
        provider.session_archive_contents("archive-a").unwrap();
        assert!(
            !FsRuntimeStore::migration_plan(&options)
                .unwrap()
                .migration_required
        );
        FsRuntimeStore::migrate(&options).unwrap();
        assert!(!archive.join("session/session.json").exists());
    }

    #[test]
    fn external_migration_does_not_hide_missing_or_malformed_primary() {
        for malformed in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let worker = WorkerId::now_v7();
            external_source(temp.path(), worker);
            let manifest = temp
                .path()
                .join("workers")
                .join(worker.to_string())
                .join("session/session.json");
            if malformed {
                fs::write(&manifest, b"invalid JSON").unwrap();
            } else {
                fs::remove_file(&manifest).unwrap();
            }
            assert!(sessions_require_migration(temp.path()).is_err());
            assert!(migrate_staged_sessions(temp.path()).is_err());
        }
    }

    #[cfg(feature = "fs-store")]
    #[test]
    fn live_additional_erase_resumes_exact_partial_tree_without_adopting_corruption() {
        use session_store::retention::SessionDeletionIntent;
        for missing in ["metadata.json", "session/session.json", "active_segment"] {
            let temp = tempfile::tempdir().unwrap();
            let worker = WorkerId::now_v7();
            let (parent, children) = external_source(temp.path(), worker);
            let aggregate = temp.path().join("workers").join(worker.to_string());
            let mut metadata: session_store::WorkerMetadata =
                read_json(&aggregate.join("metadata.json"), "test").unwrap();
            metadata.worker_name = format!("worker-runtime-{worker}");
            write_json(&aggregate.join("metadata.json"), &metadata);
            let child_metadata: session_store::WorkerMetadata = read_json(
                &children[0].aggregate(&aggregate).join("metadata.json"),
                "test",
            )
            .unwrap();
            let storage = session_store::external_storage::FeatureExternalStorage::open(
                aggregate.join("external/builtin.sub-worker"),
            )
            .unwrap()
            .with_parent_retention(runtime_session_retention(temp.path()), parent);
            let stale_child = storage
                .child_store(children[0].child_id, &child_metadata.worker_name, false)
                .unwrap();
            let session = children[0].session_id.unwrap();
            let selected = {
                let owner = session_store::worker_sources::WorkerSessionSources::new(
                    temp.path(),
                    session_store::worker_sources::WorkerSessionOwner {
                        workspace_id: "workspace-a".into(),
                        worker_id: worker.to_string(),
                    },
                )
                .unwrap();
                let _publication = owner.lock_exclusive().unwrap();
                live_additional_erase_path(temp.path(), "workspace-a", worker, session)
                    .unwrap()
                    .unwrap()
            };
            assert_eq!(selected, children[0].aggregate(&aggregate));
            let damaged = if missing == "active_segment" {
                selected
                    .join("session/segments")
                    .join(format!("{}.jsonl", children[0].active_segment_id.unwrap()))
            } else {
                selected.join(missing)
            };
            let retention = runtime_session_retention(temp.path());
            let result: Result<(), session_store::StoreError> =
                retention.delete(session, SessionDeletionIntent::ErasePermanently, || {
                    fs::remove_file(&damaged)?;
                    Err(std::io::Error::other("injected partial directory cleanup failure").into())
                });
            assert!(result.is_err());
            assert!(external_session_bindings(&aggregate, "workspace-a").is_err());
            assert!(
                live_additional_erase_path(temp.path(), "other-workspace", worker, session)
                    .is_err()
            );
            let record = temp
                .path()
                .join("retention/additional-erases")
                .join(worker.to_string())
                .join(format!("{session}.json"));
            let other_worker = WorkerId::now_v7();
            let wrong_record = temp
                .path()
                .join("retention/additional-erases")
                .join(other_worker.to_string())
                .join(format!("{session}.json"));
            fs::create_dir_all(wrong_record.parent().unwrap()).unwrap();
            fs::copy(&record, &wrong_record).unwrap();
            assert!(
                live_additional_erase_path(temp.path(), "workspace-a", other_worker, session)
                    .is_err()
            );
            let resumed = live_additional_erase_path(temp.path(), "workspace-a", worker, session)
                .unwrap()
                .unwrap();
            assert_eq!(resumed, selected);
            retention
                .delete(session, SessionDeletionIntent::ErasePermanently, || {
                    fs::remove_dir_all(&resumed)?;
                    Ok(())
                })
                .unwrap();
            assert!(!selected.exists());
            use session_store::Store;
            assert!(
                matches!(stale_child.append(session, children[0].active_segment_id.unwrap(),
                &session_store::LogEntry::TurnEnd { ts: 2, turn_count: 1 }),
                Err(session_store::StoreError::SessionErased(id)) if id == session)
            );
            assert!(!selected.exists());
            assert!(children[1].aggregate(&aggregate).exists());
            assert!(
                matches!(retention.lock_live(session), Err(session_store::StoreError::SessionErased(id)) if id == session)
            );
            assert!(
                live_additional_erase_path(temp.path(), "workspace-a", worker, session)
                    .unwrap()
                    .is_some()
            );
        }
    }

    #[cfg(feature = "fs-store")]
    #[test]
    fn additional_erase_requires_valid_payload_until_erasure_is_durable() {
        for checkpointed in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let worker = WorkerId::now_v7();
            let (_, children) = external_source(temp.path(), worker);
            let aggregate = temp.path().join("workers").join(worker.to_string());
            let mut metadata: session_store::WorkerMetadata =
                read_json(&aggregate.join("metadata.json"), "test").unwrap();
            metadata.worker_name = format!("worker-runtime-{worker}");
            write_json(&aggregate.join("metadata.json"), &metadata);
            if checkpointed {
                assert!(
                    live_additional_erase_path(
                        temp.path(),
                        "workspace-a",
                        worker,
                        children[0].session_id.unwrap()
                    )
                    .unwrap()
                    .is_some()
                );
            }
            fs::remove_file(children[0].aggregate(&aggregate).join("metadata.json")).unwrap();
            assert!(
                live_additional_erase_path(
                    temp.path(),
                    "workspace-a",
                    worker,
                    children[0].session_id.unwrap()
                )
                .is_err()
            );
            assert_eq!(
                temp.path().join("retention/additional-erases").exists(),
                checkpointed
            );
        }
    }

    #[test]
    fn external_child_only_migration_updates_storage_not_ingestion_identity() {
        let temp = tempfile::tempdir().unwrap();
        let worker = WorkerId::now_v7();
        let (_, bindings) = external_source(temp.path(), worker);
        let provider = FsWorkerRetentionProvider::new(temp.path());
        let aggregate = provider.worker_dir(worker);
        let child_manifest = bindings[0]
            .aggregate(&aggregate)
            .join("session/session.json");
        let mut historical: serde_json::Value = read_json(&child_manifest, "test").unwrap();
        historical["schema_version"] = serde_json::json!(5);
        write_json(&child_manifest, &historical);
        assert!(sessions_require_migration(temp.path()).unwrap());
        let request = request(worker, SessionDisposition::Archive);
        provider.execute(&request).unwrap();
        let archive = provider.archive_dir("archive-a").unwrap();
        let ingestion = fs::read(archive.join("manifest.json")).unwrap();
        assert!(sessions_require_migration(temp.path()).unwrap());
        migrate_staged_sessions(temp.path()).unwrap();
        assert!(!sessions_require_migration(temp.path()).unwrap());
        assert_eq!(fs::read(archive.join("manifest.json")).unwrap(), ingestion);
        let (manifest, _) = provider.session_archive("archive-a").unwrap();
        assert_eq!(
            archive_external_bindings(&archive, &manifest).unwrap(),
            bindings
        );
        assert_eq!(
            provider.execute(&request).unwrap().archive.as_ref(),
            Some(&manifest)
        );
    }

    #[test]
    fn archive_external_bytes_without_host_mapping_are_rejected() {
        let temp = tempfile::tempdir().unwrap();
        let worker = WorkerId::now_v7();
        external_source(temp.path(), worker);
        let provider = FsWorkerRetentionProvider::new(temp.path());
        provider
            .execute(&request(worker, SessionDisposition::Archive))
            .unwrap();
        let archive = provider.archive_dir("archive-a").unwrap();
        // Removing the initial attestation leaves the same valid ingestion checksum;
        // a checksum alone must not authorize dropping unmapped child identities.
        fs::remove_file(archive.join(ARCHIVE_STORAGE_FILE)).unwrap();
        assert!(provider.session_archive("archive-a").is_err());
        assert!(validate_archive_migration(&archive).is_err());
    }

    fn retained_compacted_source(root: &Path, worker_id: WorkerId) -> session_store::SegmentId {
        use session_store::{
            LogEntry, LoggedContentPart, LoggedHistoryEntry, LoggedItem, LoggedRole,
            LoggedSessionHistoryEntryId, LoggedSessionHistoryMetadata, LoggedSessionHistoryOrigin,
            Store,
        };
        let worker = root.join("workers").join(worker_id.to_string());
        write_json(
            &worker.join("worker.json"),
            &serde_json::json!({"workspace_id": "workspace-a"}),
        );
        let store = session_store::WorkerSessionStore::new(worker.join("session")).unwrap();
        let session_id = session_store::new_session_id();
        let parent = session_store::new_segment_id();
        let compact = session_store::new_segment_id();
        let original = LoggedHistoryEntry {
            item: LoggedItem::Message {
                role: LoggedRole::User,
                content: vec![LoggedContentPart::Text {
                    text: "request".into(),
                }],
            },
            metadata: LoggedSessionHistoryMetadata {
                input_metadata: None,
                entry_id: LoggedSessionHistoryEntryId("original".into()),
                origin: LoggedSessionHistoryOrigin::LocalHumanInput,
                derivation: None,
            },
        };
        let summary = LoggedHistoryEntry {
            item: LoggedItem::Message {
                role: LoggedRole::System,
                content: vec![LoggedContentPart::Text {
                    text: "[Compacted context summary]\n\nsummary".into(),
                }],
            },
            metadata: LoggedSessionHistoryMetadata {
                input_metadata: None,
                entry_id: LoggedSessionHistoryEntryId("summary".into()),
                origin: LoggedSessionHistoryOrigin::CompactionSummary,
                derivation: Some(session_store::LoggedHistoryDerivation {
                    sources: vec![original.metadata.entry_id.clone()],
                }),
            },
        };
        for (id, history, compacted_from) in [
            (parent, vec![original], None),
            (
                compact,
                vec![summary],
                Some(session_store::SegmentOrigin {
                    segment_id: parent,
                    at_turn_index: 0,
                }),
            ),
        ] {
            store
                .create_segment(
                    session_id,
                    id,
                    &[LogEntry::AnnotatedSegmentStart {
                        ts: 1,
                        session_id,
                        system_prompt: None,
                        config: Default::default(),
                        history,
                        forked_from: None,
                        compacted_from,
                    }],
                )
                .unwrap();
        }
        let mut metadata = session_store::WorkerMetadata::new(
            worker_id.to_string(),
            Some(session_store::WorkerActiveSegmentRef::active_segment(
                session_id, compact,
            )),
        );
        metadata.workspace_id = Some("workspace-a".into());
        write_json(&worker.join("metadata.json"), &metadata);
        write_json(
            &worker.join("session/session.json"),
            &serde_json::json!({"schema_version": 4, "session_id": session_id}),
        );
        compact
    }

    #[test]
    fn archive_removal_preserves_history_larger_than_256_mib_and_replays_receipt() {
        use session_store::{
            LogEntry, LoggedContentPart, LoggedHistoryEntry, LoggedItem, LoggedRole,
            LoggedSessionHistoryEntryId, LoggedSessionHistoryMetadata, LoggedSessionHistoryOrigin,
            Store,
        };

        let temp = tempfile::tempdir().unwrap();
        let worker = WorkerId::now_v7();
        let worker_dir = temp.path().join("workers").join(worker.to_string());
        write_json(
            &worker_dir.join("worker.json"),
            &serde_json::json!({"workspace_id": "workspace-a"}),
        );
        let session = session_store::new_session_id();
        let segment = session_store::new_segment_id();
        let store = session_store::WorkerSessionStore::new(worker_dir.join("session")).unwrap();
        {
            let mut entries = vec![LogEntry::AnnotatedSegmentStart {
                ts: 1,
                session_id: session,
                system_prompt: None,
                config: Default::default(),
                history: Vec::new(),
                forked_from: None,
                compacted_from: None,
            }];
            // Keep every individually decodable record and the >256 MiB lifetime
            // boundary. Append validation belongs to session-store; seeding this
            // archive fixture need not repeatedly parse every preceding prefix.
            let text = "x".repeat(1024 * 1024);
            entries.extend((0..257).map(|index| LogEntry::AnnotatedUserInput {
                ts: index + 2,
                segments: Vec::new(),
                extensions: Vec::new(),
                history: vec![LoggedHistoryEntry {
                    item: LoggedItem::Message {
                        role: LoggedRole::User,
                        content: vec![LoggedContentPart::Text { text: text.clone() }],
                    },
                    metadata: LoggedSessionHistoryMetadata {
                        input_metadata: None,
                        entry_id: LoggedSessionHistoryEntryId(format!("input-{index}")),
                        origin: LoggedSessionHistoryOrigin::LocalHumanInput,
                        derivation: None,
                    },
                }],
            }));
            store.create_segment(session, segment, &entries).unwrap();
        }
        let mut metadata = session_store::WorkerMetadata::new(
            worker.to_string(),
            Some(session_store::WorkerActiveSegmentRef::active_segment(
                session, segment,
            )),
        );
        metadata.workspace_id = Some("workspace-a".into());
        write_json(&worker_dir.join("metadata.json"), &metadata);
        let segment_path = format!("session/segments/{segment}.jsonl");
        let source_bytes = fs::metadata(worker_dir.join(&segment_path)).unwrap().len();
        assert!(source_bytes > 256 * 1024 * 1024);

        let provider = FsWorkerRetentionProvider::new(temp.path());
        let request = request(worker, SessionDisposition::Archive);
        let result = provider.execute(&request).unwrap();
        assert!(result.source_removed);
        assert!(!worker_dir.exists());
        let archive = provider.archive_dir("archive-a").unwrap();
        assert_eq!(
            fs::metadata(archive.join(&segment_path)).unwrap().len(),
            source_bytes
        );
        let reader = session_store::public_material::SessionPublicMaterialReader::open_worker(
            &archive.join("session"),
            segment,
            Default::default(),
        )
        .unwrap();
        assert_eq!(reader.session_id(), session);
        assert_eq!(reader.descriptors().len(), 257);
        let retry = provider.execute(&request).unwrap();
        assert!(retry.source_removed);
        assert_eq!(retry.archive, result.archive);
        assert_eq!(retry.operation_id, result.operation_id);
    }

    #[test]
    fn session_migration_repairs_failed_archive_and_preserves_ingestion_receipt_on_retry() {
        let temp = tempfile::tempdir().unwrap();
        let worker = WorkerId::now_v7();
        let compact = retained_compacted_source(temp.path(), worker);
        let provider = FsWorkerRetentionProvider::new(temp.path());
        let request = request(worker, SessionDisposition::Archive);
        assert!(
            provider
                .execute(&request)
                .unwrap_err()
                .to_string()
                .contains("Archived canonical source is unreadable")
        );
        let archive_dir = provider.archive_dir("archive-a").unwrap();
        let original_manifest = fs::read(archive_dir.join("manifest.json")).unwrap();
        // Production invokes this only in the private tree before atomic switch.
        migrate_staged_sessions(temp.path()).unwrap();
        assert_eq!(
            fs::read(archive_dir.join("manifest.json")).unwrap(),
            original_manifest
        );
        let (manifest, session_root) = provider.session_archive("archive-a").unwrap();
        let reader = session_store::public_material::SessionPublicMaterialReader::open_worker(
            &session_root,
            compact,
            Default::default(),
        )
        .unwrap();
        assert_eq!(reader.descriptors().len(), 1);
        let once = fs::read(archive_dir.join(ARCHIVE_STORAGE_FILE)).unwrap();
        migrate_staged_sessions(temp.path()).unwrap();
        assert_eq!(
            fs::read(archive_dir.join(ARCHIVE_STORAGE_FILE)).unwrap(),
            once
        );
        let result = provider.execute(&request).unwrap();
        assert!(result.source_removed);
        assert_eq!(result.archive.as_ref(), Some(&manifest));
        assert_eq!(provider.execute(&request).unwrap(), result);
        assert!(!provider.worker_dir(worker).exists());
        // Both historical receipt and rewritten payload remain verified.
        fs::write(
            session_root
                .join("segments")
                .join(format!("{compact}.jsonl")),
            b"tampered",
        )
        .unwrap();
        assert!(provider.session_archive("archive-a").is_err());
        let receipt_path = provider.operation_path(&request.operation_id).unwrap();
        let receipt = fs::read(&receipt_path).unwrap();
        assert!(provider.execute(&request).is_err());
        assert_eq!(fs::read(&receipt_path).unwrap(), receipt);
    }

    #[test]
    fn session_migration_and_receipt_normalization_preserve_completed_identity() {
        let temp = tempfile::tempdir().unwrap();
        let worker = WorkerId::now_v7();
        let _compact = retained_compacted_source(temp.path(), worker);
        let provider = FsWorkerRetentionProvider::new(temp.path());
        let request = request(worker, SessionDisposition::Archive);
        // Frozen schema-v4 completed-operation fixture: the old Runtime had
        // already accepted this payload and removed its live source.
        let archive =
            commit_session_archive(&provider, &request, &provider.worker_dir(worker)).unwrap();
        let completed = WorkerRetentionExecutionResult {
            operation_id: request.operation_id.clone(),
            input_fingerprint: request.input_fingerprint.clone(),
            worker_id: worker,
            session_disposition: SessionDisposition::Archive,
            diagnostics_disposition: DiagnosticsDisposition::Purge,
            archive: Some(archive),
            source_removed: true,
            diagnostics_retained: false,
        };
        write_json(
            &provider.operation_path(&request.operation_id).unwrap(),
            &RetentionOperationReceipt {
                schema_version: 1,
                request: request.clone(),
                result: completed.clone(),
                shutdown: None,
                create_fingerprint: None,
            },
        );
        fs::remove_dir_all(provider.worker_dir(worker)).unwrap();
        let receipt = fs::read(provider.operation_path(&request.operation_id).unwrap()).unwrap();
        let identity =
            read_operation_receipt(&provider.operation_path(&request.operation_id).unwrap())
                .unwrap()
                .unwrap()
                .identity_sha256()
                .unwrap();
        migrate_staged_sessions(temp.path()).unwrap();
        let (manifest, root) = provider.session_archive("archive-a").unwrap();
        assert_eq!(completed.archive.as_ref(), Some(&manifest));
        assert_eq!(
            fs::read(provider.operation_path(&request.operation_id).unwrap()).unwrap(),
            receipt
        );
        assert_eq!(provider.execute(&request).unwrap(), completed);
        let normalized =
            read_operation_receipt(&provider.operation_path(&request.operation_id).unwrap())
                .unwrap()
                .unwrap();
        assert_eq!(normalized.schema_version, OPERATION_SCHEMA_VERSION);
        assert_eq!(normalized.identity_sha256().unwrap(), identity);
        let receipt = fs::read(provider.operation_path(&request.operation_id).unwrap()).unwrap();
        assert!(session_store::WorkerSessionStore::open_read_only(&root).is_ok());
        let storage_path = provider
            .archive_dir("archive-a")
            .unwrap()
            .join(ARCHIVE_STORAGE_FILE);
        let mut storage: MigratedArchiveStorage = read_json(&storage_path, "test").unwrap();
        storage.ingestion.archive_id = "another-archive".into();
        write_json(&storage_path, &storage);
        assert!(provider.session_archive("archive-a").is_err());
        assert!(provider.completed_for(&request).is_err());
        assert!(provider.execute(&request).is_err());
        let receipt_path = provider.operation_path(&request.operation_id).unwrap();
        assert_eq!(fs::read(&receipt_path).unwrap(), receipt);
        // A legacy operation schema must not be rewritten around a contradictory
        // migration attestation, even when the Session was explicitly erased.
        let mut legacy = read_operation_receipt(&receipt_path).unwrap().unwrap();
        legacy.schema_version = 1;
        write_json(&receipt_path, &legacy);
        let before = fs::read(&receipt_path).unwrap();
        let session = manifest.source_session_id.parse().unwrap();
        runtime_session_retention(temp.path())
            .delete(
                session,
                session_store::retention::SessionDeletionIntent::ErasePermanently,
                || remove_archived_session_copies(temp.path(), session),
            )
            .unwrap();
        assert!(provider.execute(&request).is_err());
        assert_eq!(fs::read(&receipt_path).unwrap(), before);
    }

    #[test]
    fn session_migration_preserves_corrupt_archive_without_blocking_other_sessions() {
        let temp = tempfile::tempdir().unwrap();
        let worker = WorkerId::now_v7();
        let compact = retained_compacted_source(temp.path(), worker);
        let provider = FsWorkerRetentionProvider::new(temp.path());
        let request = request(worker, SessionDisposition::Archive);
        assert!(provider.execute(&request).is_err());
        let archive = provider.archive_dir("archive-a").unwrap();
        let path = archive
            .join("session/segments")
            .join(format!("{compact}.jsonl"));
        fs::write(&path, b"corrupt\n").unwrap();
        migrate_staged_sessions(temp.path()).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"corrupt\n");
        assert!(!archive.join(ARCHIVE_STORAGE_FILE).exists());
    }

    #[cfg(feature = "fs-store")]
    #[test]
    fn archive_admission_logs_safe_causes_and_startup_preserves_original_bytes() {
        // Exercise FsRuntimeStore startup, real archive admission and Session conversion;
        // only the tracing sink is substituted, and all storage is temporary.
        #[derive(Clone)]
        struct Capture(Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Capture {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        use crate::fs_store::FsRuntimeStore;
        const PRIVATE: &str = "private-session-content-token=/private/host/session";
        for (case, stage, reason) in [
            ("identity_json", "session_identity", "invalid_stored_data"),
            ("identity_value", "session_identity", "invalid_identity"),
            ("manifest_json", "archive_manifest", "invalid_stored_data"),
            (
                "manifest_identity",
                "archive_integrity",
                "archive_identity_mismatch",
            ),
            ("storage_json", "archive_integrity", "invalid_stored_data"),
            ("checksum", "archive_integrity", "archive_checksum_mismatch"),
            ("schema", "session_conversion", "unsupported_session_schema"),
            ("log", "session_conversion", "invalid_session_log"),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().join("private-runtime-root");
            drop(
                crate::Runtime::with_fs_store(
                    crate::fs_store::FsRuntimeStoreOptions::new(&root).with_runtime_id("runtime-a"),
                )
                .unwrap(),
            );
            let worker = WorkerId::now_v7();
            let segment = retained_compacted_source(&root, worker);
            let provider = FsWorkerRetentionProvider::new(&root);
            let worker_dir = provider.worker_dir(worker);
            let log = worker_dir
                .join("session/segments")
                .join(format!("{segment}.jsonl"));
            if case == "log" {
                fs::write(&log, format!("{{\"type\":\"{PRIVATE}\"}}\n")).unwrap();
            } else if case == "schema" {
                let path = worker_dir.join("session/session.json");
                let mut manifest: serde_json::Value = read_json(&path, "test").unwrap();
                manifest["schema_version"] = serde_json::json!(999);
                write_json(&path, &manifest);
            }
            commit_session_archive(
                &provider,
                &request(worker, SessionDisposition::Archive),
                &worker_dir,
            )
            .unwrap();
            fs::remove_dir_all(worker_dir).unwrap();
            let archive = provider.archive_dir("archive-a").unwrap();
            match case {
                "identity_json" => write_json(
                    &archive.join("session/session.json"),
                    &serde_json::json!({"session_id": [PRIVATE]}),
                ),
                "identity_value" => write_json(
                    &archive.join("session/session.json"),
                    &serde_json::json!({"session_id": PRIVATE}),
                ),
                "manifest_json" => write_json(
                    &archive.join("manifest.json"),
                    &serde_json::json!({"schema_version": PRIVATE}),
                ),
                "manifest_identity" => {
                    let path = archive.join("manifest.json");
                    let mut manifest: WorkerSessionArchiveManifest =
                        read_json(&path, "test").unwrap();
                    manifest.archive_id = PRIVATE.into();
                    write_json(&path, &manifest);
                }
                "storage_json" => write_json(
                    &archive.join(ARCHIVE_STORAGE_FILE),
                    &serde_json::json!({"schema_version": PRIVATE}),
                ),
                "checksum" => fs::write(
                    archive
                        .join("session/segments")
                        .join(format!("{segment}.jsonl")),
                    PRIVATE,
                )
                .unwrap(),
                _ => {}
            }
            let snapshot = || {
                collect_files(&archive, "test")
                    .unwrap()
                    .into_iter()
                    .map(|(relative, path)| (relative, fs::read(path).unwrap()))
                    .collect::<Vec<_>>()
            };
            let before = snapshot();
            for _ in 0..2 {
                let output = Arc::new(std::sync::Mutex::new(Vec::new()));
                let writer = Capture(output.clone());
                let subscriber = tracing_subscriber::fmt()
                    .with_ansi(false)
                    .without_time()
                    .with_writer(move || writer.clone())
                    .finish();
                tracing::subscriber::with_default(subscriber, || {
                    tracing::callsite::rebuild_interest_cache();
                    drop(FsRuntimeStore::open_or_create(root.clone(), "runtime-a").unwrap());
                });
                let log = String::from_utf8(output.lock().unwrap().clone()).unwrap();
                assert!(log.contains("session_archive_unavailable"), "{case}: {log}");
                assert!(log.contains("archive_id=archive-a"), "{case}: {log}");
                assert!(log.contains(&format!("stage=\"{stage}\"")), "{case}: {log}");
                assert!(
                    log.contains(&format!("reason=\"{reason}\"")),
                    "{case}: {log}"
                );
                assert!(log.contains("original bytes retained"), "{case}: {log}");
                assert!(!log.contains("private-session-content"), "{case}: {log}");
                assert!(!log.contains("/private"), "{case}: {log}");
                assert!(!log.contains("private-runtime-root"), "{case}: {log}");
                assert_eq!(snapshot(), before, "{case}");
                assert!(!archive.join(ARCHIVE_STORAGE_FILE).exists() || case == "storage_json");
            }
        }
    }

    #[test]
    fn session_migration_does_not_read_or_upgrade_erased_originals() {
        let temp = tempfile::tempdir().unwrap();
        let worker = WorkerId::now_v7();
        let compact = retained_compacted_source(temp.path(), worker);
        let session = temp
            .path()
            .join("workers")
            .join(worker.to_string())
            .join("session");
        let manifest = fs::read(session.join("session.json")).unwrap();
        let identity: CanonicalSessionManifest = serde_json::from_slice(&manifest).unwrap();
        let id = identity.session_id.parse().unwrap();
        let retention = runtime_session_retention(temp.path());
        retention
            .delete(
                id,
                session_store::retention::SessionDeletionIntent::ErasePermanently,
                || Ok(()),
            )
            .unwrap();
        let path = session.join("segments").join(format!("{compact}.jsonl"));
        fs::write(&path, b"unreadable fenced content\n").unwrap();
        migrate_staged_sessions(temp.path()).unwrap();
        assert_eq!(fs::read(session.join("session.json")).unwrap(), manifest);
        assert_eq!(fs::read(path).unwrap(), b"unreadable fenced content\n");
        assert!(matches!(
            retention.ensure_live(id),
            Err(session_store::StoreError::SessionErased(_))
        ));
    }

    #[cfg(feature = "fs-store")]
    #[test]
    fn startup_migrates_large_archive_inputs_and_preserves_ingestion_receipt() {
        use session_store::Store;

        let temp = tempfile::tempdir().unwrap();
        let options =
            crate::fs_store::FsRuntimeStoreOptions::new(temp.path()).with_runtime_id("runtime-a");
        drop(crate::Runtime::with_fs_store(options.clone()).unwrap());
        let worker = WorkerId::now_v7();
        let segment = retained_compacted_source(temp.path(), worker);
        let provider = FsWorkerRetentionProvider::new(temp.path());
        let worker_dir = provider.worker_dir(worker);
        let log = worker_dir
            .join("session/segments")
            .join(format!("{segment}.jsonl"));
        let body = "retained summary ".repeat(32 * 1024);
        let mut legacy: serde_json::Value = serde_json::from_str(
            include_str!("retention/fixtures/system-input-v4.jsonl")
                .lines()
                .nth(1)
                .unwrap(),
        )
        .unwrap();
        legacy["entry"]["item"] = serde_json::json!({
            "kind": "resident_summary_refresh", "body": body
        });
        let mut bytes = fs::read_to_string(&log).unwrap();
        bytes.push_str(&format!("{legacy}\n"));
        fs::write(&log, bytes).unwrap();
        let manifest = commit_session_archive(
            &provider,
            &request(worker, SessionDisposition::Archive),
            &worker_dir,
        )
        .unwrap();
        fs::remove_dir_all(worker_dir).unwrap();
        for _ in 0..2 {
            drop(crate::Runtime::with_fs_store(options.clone()).unwrap());
            let (retained, session_root) = provider.session_archive("archive-a").unwrap();
            assert_eq!(retained, manifest);
            let store = session_store::WorkerSessionStore::open_read_only(&session_root).unwrap();
            let entries = store
                .read_all(manifest.source_session_id.parse().unwrap(), segment)
                .unwrap();
            let session_store::LogEntry::AnnotatedSystemItem { entry, .. } =
                entries.last().unwrap()
            else {
                panic!()
            };
            assert_eq!(entry.item.history_text(), body);
            assert_eq!(
                entry
                    .metadata
                    .input_metadata
                    .as_ref()
                    .unwrap()
                    .public_item()
                    .unwrap()
                    .body,
                body
            );
        }
    }

    #[test]
    fn archive_is_verified_before_source_removal_and_retry_converges() {
        let temp = tempfile::tempdir().unwrap();
        let worker_id = WorkerId::from_legacy_u64(7);
        source(temp.path(), worker_id);
        let provider = FsWorkerRetentionProvider::new(temp.path());
        let request = request(worker_id, SessionDisposition::Archive);

        let first = provider.execute(&request).unwrap();
        assert!(first.source_removed);
        let archive = first.archive.as_ref().unwrap();
        assert_eq!(
            archive.source_session_id,
            "00000000-0000-4000-8000-000000000001"
        );
        assert_eq!(archive.segment_ids, vec!["segment-a"]);
        assert!(!temp.path().join(format!("workers/{worker_id}")).exists());
        assert!(
            temp.path()
                .join("archives/workers/archive-a/session/segments/segment-a.jsonl")
                .is_file()
        );
        assert!(!temp.path().join("archives/workers/archive-a/runs").exists());

        let retry = provider.execute(&request).unwrap();
        assert_eq!(retry, first);
        assert_eq!(
            fs::read_dir(temp.path().join("archives/workers"))
                .unwrap()
                .count(),
            1
        );
    }

    #[test]
    fn archive_failure_keeps_live_source_for_retry() {
        let temp = tempfile::tempdir().unwrap();
        let worker_id = WorkerId::from_legacy_u64(8);
        source(temp.path(), worker_id);
        let collision = temp.path().join("archives/workers/archive-a");
        fs::create_dir_all(&collision).unwrap();
        fs::write(collision.join("manifest.json"), b"not-json").unwrap();
        let provider = FsWorkerRetentionProvider::new(temp.path());

        assert!(
            provider
                .execute(&request(worker_id, SessionDisposition::Archive))
                .is_err()
        );
        assert!(
            temp.path()
                .join(format!("workers/{worker_id}/session"))
                .is_dir()
        );
        assert!(
            !temp
                .path()
                .join("retention/operations/operation-a.json")
                .exists()
        );
    }

    #[test]
    fn target_inventory_and_execute_reject_cross_workspace_aggregate() {
        let temp = tempfile::tempdir().unwrap();
        let worker_id = WorkerId::from_legacy_u64(16);
        source(temp.path(), worker_id);
        let provider = FsWorkerRetentionProvider::new(temp.path());
        assert!(matches!(
            provider.inventory("other-workspace", "runtime-a", worker_id),
            Err(RuntimeError::WorkerNotFound { .. })
        ));
        let mut request = request(worker_id, SessionDisposition::Purge);
        request.workspace_id = "other-workspace".to_string();
        assert!(matches!(
            provider.execute(&request),
            Err(RuntimeError::WorkerNotFound { .. })
        ));
        assert!(
            temp.path()
                .join(format!("workers/{worker_id}/session"))
                .is_dir()
        );
        assert!(
            !temp
                .path()
                .join("retention/operations/operation-a.json")
                .exists()
        );

        request.workspace_id = "workspace-a".to_string();
        provider.execute(&request).unwrap();
        request.workspace_id = "other-workspace".to_string();
        assert!(provider.execute(&request).is_err());
    }

    #[test]
    fn purge_removes_worker_aggregate() {
        let temp = tempfile::tempdir().unwrap();
        let provider = FsWorkerRetentionProvider::new(temp.path());
        let worker_id = WorkerId::from_legacy_u64(9);
        source(temp.path(), worker_id);
        let mut current = request(worker_id, SessionDisposition::Purge);
        current.operation_id = "operation-current".to_string();
        current.input_fingerprint = "fingerprint-current".to_string();
        let result = provider.execute(&current).unwrap();
        assert!(result.archive.is_none());
        assert!(!temp.path().join(format!("workers/{worker_id}")).exists());
        assert!(
            temp.path()
                .join("retention/operations/operation-current.json")
                .is_file()
        );
    }

    #[test]
    fn pending_receipt_recovers_delete_to_receipt_crash_window() {
        let temp = tempfile::tempdir().unwrap();
        let worker_id = WorkerId::from_legacy_u64(11);
        source(temp.path(), worker_id);
        let provider = FsWorkerRetentionProvider::new(temp.path());
        let request = request(worker_id, SessionDisposition::Archive);
        let completed = provider.execute(&request).unwrap();
        let receipt_path = temp.path().join("retention/operations/operation-a.json");
        let mut receipt: RetentionOperationReceipt =
            serde_json::from_slice(&fs::read(&receipt_path).unwrap()).unwrap();
        receipt.result.source_removed = false;
        fs::write(&receipt_path, serde_json::to_vec_pretty(&receipt).unwrap()).unwrap();

        let recovered = provider.execute(&request).unwrap();
        assert_eq!(recovered, completed);
        assert!(provider.completed_for(&request).unwrap().is_some());
    }

    #[test]
    fn provider_snapshot_scans_aggregate_storage_independent_of_runtime_catalog() {
        let temp = tempfile::tempdir().unwrap();
        source(temp.path(), WorkerId::from_legacy_u64(13));
        let other_worker = WorkerId::from_legacy_u64(14);
        source(temp.path(), other_worker);
        write_json(
            &temp
                .path()
                .join("workers")
                .join(other_worker.to_string())
                .join("worker.json"),
            &serde_json::json!({
                "workspace_id": "other-workspace"
            }),
        );
        fs::create_dir_all(temp.path().join("workers/not-a-worker")).unwrap();
        fs::write(
            temp.path().join("workers/not-a-worker/worker.json"),
            b"not-json",
        )
        .unwrap();
        let corrupt_worker = WorkerId::from_legacy_u64(15);
        let corrupt_worker_dir = temp.path().join("workers").join(corrupt_worker.to_string());
        fs::create_dir_all(&corrupt_worker_dir).unwrap();
        fs::write(corrupt_worker_dir.join("worker.json"), b"not-json").unwrap();
        let provider = FsWorkerRetentionProvider::new(temp.path());

        let snapshot = provider.snapshot("workspace-a", "runtime-a").unwrap();
        assert_eq!(snapshot.workers().len(), 1);
        assert_eq!(
            snapshot.workers()[0].worker_id,
            WorkerId::from_legacy_u64(13)
        );
        assert!(snapshot.diagnostics().iter().any(|diagnostic| {
            diagnostic.worker_id() == other_worker.to_string()
                && diagnostic.category() == "aggregate_workspace_mismatch"
        }));
        assert!(snapshot.diagnostics().iter().any(|diagnostic| {
            diagnostic.worker_id() == "not-a-worker"
                && diagnostic.category() == "aggregate_worker_id_invalid"
        }));
        assert!(snapshot.diagnostics().iter().any(|diagnostic| {
            diagnostic.worker_id() == corrupt_worker.to_string()
                && diagnostic.category() == "aggregate_worker_record_corrupt"
        }));
    }

    #[test]
    fn diagnostics_retry_rejects_corrupt_existing_archive_before_source_delete() {
        let temp = tempfile::tempdir().unwrap();
        let worker_id = WorkerId::from_legacy_u64(12);
        source(temp.path(), worker_id);
        let provider = FsWorkerRetentionProvider::new(temp.path());
        let mut request = request(worker_id, SessionDisposition::Archive);
        request.diagnostics_disposition = DiagnosticsDisposition::Retain;
        provider.execute(&request).unwrap();

        let receipt_path = temp.path().join("retention/operations/operation-a.json");
        let mut receipt: RetentionOperationReceipt =
            serde_json::from_slice(&fs::read(&receipt_path).unwrap()).unwrap();
        receipt.result.source_removed = false;
        fs::write(&receipt_path, serde_json::to_vec_pretty(&receipt).unwrap()).unwrap();
        source(temp.path(), worker_id);
        fs::write(
            temp.path()
                .join("archives/diagnostics/operation-a/runs/attempt-a/worker.out.log"),
            b"corrupt\n",
        )
        .unwrap();

        assert!(provider.execute(&request).is_err());
        assert!(
            temp.path()
                .join(format!("workers/{worker_id}/session"))
                .is_dir()
        );
        assert!(provider.completed_for(&request).unwrap().is_none());
    }

    #[test]
    fn concurrent_retry_produces_one_archive() {
        let temp = tempfile::tempdir().unwrap();
        let worker_id = WorkerId::from_legacy_u64(10);
        source(temp.path(), worker_id);
        let provider = Arc::new(FsWorkerRetentionProvider::new(temp.path()));
        let request = Arc::new(request(worker_id, SessionDisposition::Archive));
        let barrier = Arc::new(Barrier::new(3));
        let handles = (0..2)
            .map(|_| {
                let provider = provider.clone();
                let request = request.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    provider.execute(&request)
                })
            })
            .collect::<Vec<_>>();
        barrier.wait();
        let results = handles
            .into_iter()
            .map(|handle| handle.join().unwrap().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(results[0], results[1]);
        assert_eq!(
            fs::read_dir(temp.path().join("archives/workers"))
                .unwrap()
                .count(),
            1
        );
    }
}
