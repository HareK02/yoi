//! Persistence backend abstraction.
//!
//! [`Store`] defines the sync interface for reading and writing segment logs
//! within a [`Session`](crate::SessionId). Implementations handle the
//! physical storage (filesystem, database, etc.).
//!
//! Sync (rather than async) is intentional: a segment log append is a single
//! `< 1 KiB` line on local fs and completes well below a millisecond. Going
//! through `tokio::fs` would force every caller — including `Engine`'s sync
//! `on_history_append` callback — to bridge sync → async via a channel +
//! drain task. Keeping the store sync lets the worker callback, Worker commit
//! paths, and `WorkerInterceptor` all share one direct `append_entry` call.

use crate::event_trace::TraceEntry;
use crate::segment_log::LogEntry;
use crate::{
    PasteArtifactLimits, SegmentId, SessionId, UploadedFileLimits, UploadedFileUploadContext,
};
use protocol::{PasteArtifactRef, UploadedFileRef};

/// Errors from the persistence store.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("serialization error: {0}")]
    Serde(#[from] serde_json::Error),

    #[error("invalid history input metadata: {0}")]
    InvalidInputMetadata(#[from] crate::InputMetadataError),

    #[error("segment not found: {0}")]
    NotFound(SegmentId),

    #[error("log corrupted at line {line}: {message}")]
    Corrupt { line: usize, message: String },

    #[error("session source is missing: {0}")]
    SessionSourceMissing(SessionId),

    #[error("session original material is retained by a durable consumer: {0}")]
    SessionPinned(SessionId),

    #[error("session was permanently erased: {0}")]
    SessionErased(SessionId),

    #[error("session source retention is unsupported by this store")]
    SessionRetentionUnsupported,

    #[error("bounded Session replay is unsupported by this store")]
    BoundedReadUnsupported,

    #[error("retained observation read limit exceeded")]
    ReadLimitExceeded,

    #[error("paste artifact storage is unavailable")]
    PasteArtifactUnsupported,

    #[error("paste artifact not found: {0}")]
    PasteArtifactNotFound(String),

    #[error("paste artifact integrity check failed: {0}")]
    PasteArtifactIntegrity(String),

    #[error("paste artifact size limit exceeded: {0}")]
    PasteArtifactLimit(String),

    #[error("uploaded file is too large")]
    ArtifactTooLarge,

    #[error("session artifact aggregate quota exceeded")]
    ArtifactQuotaExceeded,

    #[error("uploaded file reference integrity check failed")]
    ArtifactIntegrityMismatch,

    #[error("uploaded file name is invalid")]
    InvalidUploadedFileName,

    #[error("uploaded file media type is invalid")]
    InvalidUploadedFileMediaType,

    #[error("uploaded file is already committed to session history")]
    ArtifactAlreadyCommitted,

    #[error("artifact id is invalid")]
    InvalidArtifactId,

    #[error("artifact timestamp is invalid")]
    InvalidTimestamp,
}

/// Sync persistence backend for segment logs.
///
/// All methods take `&self` — implementations should use interior mutability
/// (e.g., append-mode file handles) when needed. Most read/write methods
/// take `(SessionId, SegmentId)` so segments can be physically grouped
/// per Session on disk (or per session_id in a DB).
pub trait Store: Send + Sync {
    /// Establish durable retention intent before the Host accepts public input.
    /// This does not attest source availability; it must use the same control store
    /// as publishers and physical deletion. Unsupported stores fail closed.
    fn retain_session_before_publication(
        &self,
        _session_id: SessionId,
        _pin: crate::retention::SessionRetentionPin,
    ) -> Result<(), StoreError> {
        Err(StoreError::SessionRetentionUnsupported)
    }

    /// Append a single log entry to the segment log.
    ///
    /// One committed line per successful call. Implementations must not expose
    /// a failed call's partial record as committed data on later reads.
    fn append(
        &self,
        session_id: SessionId,
        segment_id: SegmentId,
        entry: &LogEntry,
    ) -> Result<(), StoreError>;

    /// Read all log entries for a segment, in order.
    fn read_all(
        &self,
        session_id: SessionId,
        segment_id: SegmentId,
    ) -> Result<Vec<LogEntry>, StoreError>;

    /// Fix one saved segment under an actual read-all allocation budget. Stores
    /// without bounded I/O fail closed rather than loading first and checking later.
    fn read_all_bounded(
        &self,
        _session_id: SessionId,
        _segment_id: SegmentId,
        _max_bytes: u64,
    ) -> Result<(Vec<LogEntry>, u64), StoreError> {
        Err(StoreError::BoundedReadUnsupported)
    }

    /// List all session IDs, most recent first.
    fn list_sessions(&self) -> Result<Vec<SessionId>, StoreError>;

    /// List segment IDs belonging to `session_id`, most recent first.
    fn list_segments(&self, session_id: SessionId) -> Result<Vec<SegmentId>, StoreError>;

    /// Look up which session a given segment belongs to. Returns `None`
    /// when the segment is not known to any session. Implementations
    /// may scan storage; intended for shim entry points that receive a
    /// segment ID without its session ID (e.g. legacy `--session <UUID>`).
    fn lookup_session_of(&self, segment_id: SegmentId) -> Result<Option<SessionId>, StoreError>;

    /// Create or atomically replace a segment within `session_id` with all entries.
    ///
    /// Readers and crash recovery must observe either the previous complete log
    /// or the complete replacement, never a truncated prefix or partial record.
    /// Failure before replacement leaves the old log intact; an error after the
    /// atomic commit (for example a durability sync failure) may leave the complete
    /// replacement. Filesystem implementations must sync replacement bytes before
    /// rename and the containing directory afterward before reporting success.
    fn create_segment(
        &self,
        session_id: SessionId,
        segment_id: SegmentId,
        entries: &[LogEntry],
    ) -> Result<(), StoreError>;

    /// Check if a segment exists.
    fn exists(&self, session_id: SessionId, segment_id: SegmentId) -> Result<bool, StoreError>;

    /// Truncate a segment log to `entries_len` entries.
    ///
    /// Used by Worker's submit-time empty-turn rollback after it has proven
    /// that no LLM output from the accepted turn was materialized. The
    /// default implementation rewrites the retained prefix through
    /// `create_segment`, matching the append-only logical model while still
    /// allowing concrete stores to provide a more direct truncate.
    fn truncate(
        &self,
        session_id: SessionId,
        segment_id: SegmentId,
        entries_len: usize,
    ) -> Result<(), StoreError> {
        let mut entries = self.read_all(session_id, segment_id)?;
        if entries_len > entries.len() {
            return Err(StoreError::Corrupt {
                line: entries_len,
                message: format!(
                    "cannot truncate segment {segment_id} to {entries_len} entries; only {} entries stored",
                    entries.len()
                ),
            });
        }
        entries.truncate(entries_len);
        self.create_segment(session_id, segment_id, &entries)
    }

    /// Count entries currently stored for a segment.
    ///
    /// Used by `ensure_head_or_fork` to detect concurrent writers:
    /// if the on-disk count exceeds the writer's own append tally,
    /// another process has extended the log.
    fn read_entry_count(
        &self,
        session_id: SessionId,
        segment_id: SegmentId,
    ) -> Result<usize, StoreError>;

    /// Store a large paste before its reference is committed to history.
    fn write_paste_artifact(
        &self,
        _session_id: SessionId,
        _source_entry_id: &str,
        _content: &str,
        _limits: PasteArtifactLimits,
    ) -> Result<PasteArtifactRef, StoreError> {
        Err(StoreError::PasteArtifactUnsupported)
    }

    /// Read and verify one artifact owned by `session_id`.
    fn read_paste_artifact(
        &self,
        _session_id: SessionId,
        _artifact_id: &str,
    ) -> Result<(PasteArtifactRef, String), StoreError> {
        Err(StoreError::PasteArtifactUnsupported)
    }

    /// Persist a client-local file before a submission references it.
    fn write_uploaded_file(
        &self,
        _session_id: SessionId,
        _file_name: &str,
        _media_type: &str,
        _content: &[u8],
        _limits: UploadedFileLimits,
    ) -> Result<UploadedFileRef, StoreError> {
        Err(StoreError::PasteArtifactUnsupported)
    }

    fn write_uploaded_file_with_context(
        &self,
        session_id: SessionId,
        file_name: &str,
        media_type: &str,
        content: &[u8],
        _context: &UploadedFileUploadContext,
        limits: UploadedFileLimits,
    ) -> Result<UploadedFileRef, StoreError> {
        self.write_uploaded_file(session_id, file_name, media_type, content, limits)
    }

    /// Read and integrity-check an uploaded file owned by `session_id`.
    fn read_uploaded_file(
        &self,
        _session_id: SessionId,
        _reference: &UploadedFileRef,
    ) -> Result<Vec<u8>, StoreError> {
        Err(StoreError::PasteArtifactUnsupported)
    }

    fn read_uploaded_file_by_id(
        &self,
        _session_id: SessionId,
        _artifact_id: &str,
    ) -> Result<(UploadedFileRef, Vec<u8>), StoreError> {
        Err(StoreError::PasteArtifactUnsupported)
    }

    fn bind_uploaded_file(
        &self,
        _session_id: SessionId,
        _reference: &UploadedFileRef,
        _source_entry_id: &str,
    ) -> Result<UploadedFileRef, StoreError> {
        Err(StoreError::PasteArtifactUnsupported)
    }

    /// Retain an uploaded file while a durable pending operation owns it.
    fn pin_uploaded_file(
        &self,
        _session_id: SessionId,
        _reference: &UploadedFileRef,
        _owner_id: &str,
    ) -> Result<(), StoreError> {
        Err(StoreError::PasteArtifactUnsupported)
    }

    /// Release a pending-operation pin without changing committed ownership.
    fn release_uploaded_file_pin(
        &self,
        _session_id: SessionId,
        _artifact_id: &str,
        _owner_id: &str,
    ) -> Result<(), StoreError> {
        Err(StoreError::PasteArtifactUnsupported)
    }

    /// Complete the pending-to-history handoff after the history entry commits.
    fn finalize_uploaded_file_binding(
        &self,
        _session_id: SessionId,
        _artifact_id: &str,
        _source_entry_id: &str,
    ) -> Result<(), StoreError> {
        Err(StoreError::PasteArtifactUnsupported)
    }

    /// Clear pending-operation pins that have no owner in restored durable
    /// Worker Session state. This repairs an interrupted pin-before-checkpoint
    /// acceptance without disturbing live queue owners or committed history.
    fn reconcile_uploaded_file_pins(
        &self,
        _session_id: SessionId,
        _live_owner_ids: &[String],
    ) -> Result<u64, StoreError> {
        Ok(0)
    }

    /// Delete an uncommitted uploaded file owned by `session_id`.
    fn delete_uploaded_file(
        &self,
        _session_id: SessionId,
        _artifact_id: &str,
    ) -> Result<bool, StoreError> {
        Err(StoreError::PasteArtifactUnsupported)
    }

    fn delete_uncommitted_uploaded_files(&self, _session_id: SessionId) -> Result<u64, StoreError> {
        Ok(0)
    }

    fn copy_committed_uploaded_files(
        &self,
        _source_session_id: SessionId,
        _target_session_id: SessionId,
    ) -> Result<u64, StoreError> {
        Ok(0)
    }

    /// Append a trace entry to the debug event trace file.
    fn append_trace(
        &self,
        session_id: SessionId,
        segment_id: SegmentId,
        entry: &TraceEntry,
    ) -> Result<(), StoreError>;
}
