//! Host-issued storage for a Feature's external children, not Workdir authority.
//!
//! The Host selects and protects the namespace. The Feature owns registry decoding,
//! child IDs, saved reservations, and parent-limited management. Opaque registry
//! bytes and filesystem presence never attest those domain decisions. The Host
//! binds the parent retention control before issuing this capability. Child
//! handles retain that binding and the writer lease; no raw writable store escapes.
//! Runtime producer authority remains a separate Host responsibility.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::retention::{SessionRetentionGuard, SessionRetentionPin, SessionRetentionStore};
use crate::{
    CombinedStore, LogEntry, PasteArtifactLimits, SegmentId, SessionId, StartupFailureExpectation,
    StartupFailureSaveResult, Store, StoreError, TraceEntry, UploadedFileLimits,
    UploadedFileUploadContext, WorkerActiveSegmentRef, WorkerAggregateStore, WorkerMetadata,
    WorkerMetadataStore, WorkerSessionStore, WorkerStoreError, validate_worker_name,
};
use protocol::startup_failure::StoredStartupFailureAttachment;
use protocol::{PasteArtifactRef, UploadedFileRef};

const REGISTRY_FILE: &str = "registry.json";
const WRITER_LOCK_FILE: &str = ".writer.lock";
const MAX_REGISTRY_BYTES: usize = 4 * 1024 * 1024;

#[cfg(any(test, feature = "test-support"))]
type RegistryPublicationHook = Box<dyn FnOnce(&Path) -> io::Result<()> + Send>;

/// Errors retain the Session and aggregate stores' existing failure distinctions.
#[derive(Debug, thiserror::Error)]
pub enum FeatureExternalStorageError {
    #[error("external storage I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("external child Session error: {0}")]
    Session(#[from] StoreError),
    #[error("external child metadata error: {0}")]
    Metadata(#[from] WorkerStoreError),
}

/// One exclusive namespace writer, shared by clones until the last clone drops.
///
/// Child stores retain a clone, so their writers keep the lease even after the
/// manager drops. This grants no tool filesystem access. The advisory lock
/// assumes a Host-protected namespace, not hostile native writers replacing paths
/// after checks.
#[derive(Clone)]
pub struct FeatureExternalStorage {
    root: PathBuf,
    _writer: Arc<File>,
    // Serializes allocation and all wrapper mutations, including metadata snapshot
    // preparation. It is shared by independently reopened handles in this namespace.
    allocation_lock: Arc<Mutex<()>>,
    parent_retention: Option<(SessionRetentionStore, SessionId)>,
    #[cfg(any(test, feature = "test-support"))]
    after_temp_sync: Arc<Mutex<Option<RegistryPublicationHook>>>,
}

impl FeatureExternalStorage {
    /// Acquire the namespace writer without waiting for another process.
    /// Host-configured root symlinks are resolved once; internal slots reject links.
    pub fn open(namespace_root: impl Into<PathBuf>) -> io::Result<Self> {
        let root = namespace_root.into();
        fs::create_dir_all(&root)?;
        let root = fs::canonicalize(root)?;
        let lock_path = root.join(WRITER_LOCK_FILE);
        check_regular_file_if_present(&lock_path)?;
        let writer = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_path)?;
        if !fs4::fs_std::FileExt::try_lock_exclusive(&writer)? {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "external storage namespace already has a writer",
            ));
        }
        Ok(Self {
            root,
            _writer: Arc::new(writer),
            allocation_lock: Arc::new(Mutex::new(())),
            parent_retention: None,
            #[cfg(any(test, feature = "test-support"))]
            after_temp_sync: Arc::new(Mutex::new(None)),
        })
    }

    /// Recognize only this publisher's canonical PID/UUIDv7 temporary name.
    /// This is a storage-layout discriminator, never evidence of publication.
    /// Callers must separately reject symlinks and other non-regular entries.
    pub fn is_registry_publication_temporary_name(name: &str) -> bool {
        let Some((pid, id)) = name
            .strip_prefix(".registry.tmp-")
            .and_then(|s| s.split_once('-'))
        else {
            return false;
        };
        let Ok(number) = pid.parse::<u32>() else {
            return false;
        };
        let Ok(id_value) = uuid::Uuid::parse_str(id) else {
            return false;
        };
        number > 0
            && number.to_string() == pid
            && id_value.to_string() == id
            && id_value.get_version_num() == 7
            && id_value.get_variant() == uuid::Variant::RFC4122
    }

    /// Discard unpublished publisher files, never treating their bytes as registry
    /// authority. The retained writer lease and mutation lock exclude a current
    /// publisher; the parent retention guard excludes archive/erase publication.
    /// Validate all recognized entries before deleting any, without following links.
    pub fn reconcile_registry_publication(&self) -> io::Result<()> {
        let _mutation = self
            .allocation_lock
            .lock()
            .map_err(|_| io::Error::other("external storage mutation lock poisoned"))?;
        let _parent = self.lock_parent().map_err(retention_io_error)?;
        require_directory(&self.root)?;
        check_regular_file_if_present(&self.root.join(REGISTRY_FILE))?;
        let mut pending = Vec::new();
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            if entry
                .file_name()
                .to_str()
                .is_some_and(Self::is_registry_publication_temporary_name)
            {
                require_regular_file(&entry.path())?;
                pending.push(entry.path());
            }
        }
        for path in &pending {
            fs::remove_file(path)?;
        }
        if !pending.is_empty() {
            File::open(&self.root)?.sync_all()?;
        }
        Ok(())
    }

    /// Inject one interruption after real temporary bytes are synced, before
    /// rename. Returning an error deliberately leaves the real unpublished file;
    /// this models interruption, not the ordinary error path's cleanup attempt.
    #[cfg(any(test, feature = "test-support"))]
    pub fn after_registry_temp_sync(
        &self,
        hook: impl FnOnce(&Path) -> io::Result<()> + Send + 'static,
    ) -> io::Result<()> {
        *self
            .after_temp_sync
            .lock()
            .map_err(|_| io::Error::other("registry test hook lock poisoned"))? =
            Some(Box::new(hook));
        Ok(())
    }

    /// Bind the Host's durable parent fence and the child Session control store.
    /// The control root must outlive physical parent/child deletion. Bind before
    /// issuing clones or child handles; this does not retrofit previously issued
    /// unbound capabilities. Every deletion must use this same retention store.
    pub fn with_parent_retention(
        mut self,
        retention: SessionRetentionStore,
        parent_session: SessionId,
    ) -> Self {
        self.parent_retention = Some((retention, parent_session));
        self
    }

    fn lock_parent(&self) -> Result<Option<SessionRetentionGuard>, StoreError> {
        self.parent_retention
            .as_ref()
            .map(|(retention, parent)| retention.lock_live(*parent))
            .transpose()
    }

    fn lock_publication(
        &self,
        sessions: impl IntoIterator<Item = SessionId>,
    ) -> Result<Vec<SessionRetentionGuard>, StoreError> {
        let mut guards: Vec<_> = self.lock_parent()?.into_iter().collect();
        guards.extend(self.lock_children(sessions)?);
        Ok(guards)
    }

    // Caller holds the parent guard (or delegates that exact guard to a pin
    // operation). Never acquire the parent recursively for an aliased Session.
    fn lock_children(
        &self,
        sessions: impl IntoIterator<Item = SessionId>,
    ) -> Result<Vec<SessionRetentionGuard>, StoreError> {
        let mut guards = Vec::new();
        if let Some((retention, parent)) = &self.parent_retention {
            let sessions: std::collections::BTreeSet<_> = sessions.into_iter().collect();
            for session in sessions {
                if session != *parent {
                    guards.push(retention.lock_live(session)?);
                }
            }
        }
        Ok(guards)
    }

    /// Only an absent registry returns `None`. I/O errors and oversized files fail.
    /// Bytes are opaque, including their encoding; the Feature must reject corrupt
    /// or unsupported registry content rather than treating it as an empty registry.
    pub fn read_registry(&self) -> io::Result<Option<Vec<u8>>> {
        let path = self.root.join(REGISTRY_FILE);
        check_regular_file_if_present(&path)?;
        let file = match File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // A lost namespace is not an uninitialized registry.
                require_directory(&self.root)?;
                let children = self.root.join("children");
                match fs::symlink_metadata(&children) {
                    Ok(_) => {
                        require_directory(&children)?;
                        if fs::read_dir(children)?.next().transpose()?.is_some() {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "Feature registry is missing beside retained child material",
                            ));
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound => (),
                    Err(error) => return Err(error),
                }
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        let mut bytes = Vec::new();
        file.take(MAX_REGISTRY_BYTES as u64 + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() > MAX_REGISTRY_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "external storage registry exceeds 4 MiB",
            ));
        }
        Ok(Some(bytes))
    }

    /// Replace the registry as one complete file, syncing bytes before rename and
    /// the namespace afterward. An error after rename can leave the new complete
    /// bytes published; reread before deciding how to recover. No domain CAS is
    /// implied: the Feature must serialize its read/modify/publish operations.
    pub fn publish_registry(&self, bytes: &[u8]) -> io::Result<()> {
        let _mutation = self
            .allocation_lock
            .lock()
            .map_err(|_| io::Error::other("external storage mutation lock poisoned"))?;
        let _parent = self.lock_parent().map_err(retention_io_error)?;
        if bytes.len() > MAX_REGISTRY_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "external storage registry exceeds 4 MiB",
            ));
        }
        let path = self.root.join(REGISTRY_FILE);
        check_regular_file_if_present(&path)?;
        let temporary = self.root.join(format!(
            ".registry.tmp-{}-{}",
            std::process::id(),
            uuid::Uuid::now_v7()
        ));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        let prepared = file.write_all(bytes).and_then(|()| file.sync_all());
        drop(file);
        if let Err(error) = prepared {
            let _ = fs::remove_file(&temporary);
            return Err(error);
        }
        #[cfg(any(test, feature = "test-support"))]
        {
            let hook = self
                .after_temp_sync
                .lock()
                .map_err(|_| io::Error::other("registry test hook lock poisoned"))?
                .take();
            if let Some(hook) = hook {
                hook(&temporary)?;
            }
        }
        let result = (|| {
            fs::rename(&temporary, &path)?;
            File::open(&self.root)?.sync_all()
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        result
    }

    /// Open the fixed `children/<UUID>/{metadata.json,session/}` aggregate.
    ///
    /// `create` is only for a reservation already saved by the Feature. This
    /// neutral capability cannot verify that reservation. Creation admits only a
    /// missing or empty slot, or the exact unused `session/segments/` scaffold
    /// allocated here. It never replaces data and returns unseeded stores for the
    /// Worker's normal initial publication. The Feature must reject creation for
    /// any identity whose metadata/Session publication may already have started.
    ///
    /// Existing opens require matching metadata and a current Session manifest.
    /// They never create or migrate. Returned handles retain this capability and
    /// fence subsequent writes against the parent and all affected child Sessions.
    pub fn child_store(
        &self,
        child_id: uuid::Uuid,
        worker_name: &str,
        create: bool,
    ) -> Result<FeatureChildStore, FeatureExternalStorageError> {
        validate_worker_name(worker_name)?;
        let _guard = self
            .allocation_lock
            .lock()
            .map_err(|_| io::Error::other("external child allocation mutex poisoned"))?;
        let children = self.root.join("children");
        let root = children.join(child_id.to_string());
        if create {
            let _parent = self.lock_parent()?;
            create_directory(&children)?;
            create_directory(&root)?;
            require_unused_child_slot(&root)?;
            let metadata = WorkerAggregateStore::new(&root, worker_name)?;
            let session = WorkerSessionStore::new(root.join("session"))?;
            File::open(root.join("session"))?.sync_all()?;
            File::open(&root)?.sync_all()?;
            File::open(&children)?.sync_all()?;
            File::open(&self.root)?.sync_all()?;
            return Ok(FeatureChildStore {
                inner: CombinedStore::new(session, metadata),
                storage: self.clone(),
                observed_sessions: Arc::new(Mutex::new(std::collections::BTreeSet::new())),
            });
        }

        require_directory(&children)?;
        require_directory(&root)?;
        let metadata_store = WorkerAggregateStore::open_read_only(&root, worker_name)?;
        let metadata = read_metadata(&root, &metadata_store)?;
        require_directory(&root.join("session"))?;
        require_regular_file(&root.join("session/session.json"))?;
        let session = WorkerSessionStore::open_read_only(root.join("session"))?;
        if let Some(active) = metadata.active.as_ref()
            && Some(active.session_id) != session.session_id()?
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "external child metadata and Session manifest identities differ",
            )
            .into());
        }
        if let Some((retention, parent)) = &self.parent_retention {
            // Observation must not create even retention lock files.
            retention.ensure_live(*parent)?;
            if let Some(session_id) = session.session_id()? {
                retention.ensure_live(session_id)?;
            }
        }
        Ok(FeatureChildStore {
            inner: CombinedStore::new(session, metadata_store),
            storage: self.clone(),
            observed_sessions: Arc::new(Mutex::new(
                metadata
                    .active
                    .map(|active| active.session_id)
                    .into_iter()
                    .collect(),
            )),
        })
    }

    /// Inspect existing aggregate metadata without exposing a namespace path or
    /// requiring a materialized Session. Missing/corrupt metadata is an error,
    /// including for a child whose startup stopped before its first Session head.
    pub fn read_child_metadata(
        &self,
        child_id: uuid::Uuid,
        worker_name: &str,
    ) -> Result<WorkerMetadata, FeatureExternalStorageError> {
        let children = self.root.join("children");
        require_directory(&children)?;
        let root = children.join(child_id.to_string());
        require_directory(&root)?;
        let store = WorkerAggregateStore::open_read_only(&root, worker_name)?;
        read_metadata(&root, &store)
    }
}

/// A child aggregate whose clones retain the namespace lease and publication fences.
///
/// The underlying stores are deliberately private, with no `Deref`, conversion, or
/// raw-root accessor. Retention is applied here, not attached to the underlying
/// Session store: forwarding a mutation must not recursively acquire its locks.
#[derive(Clone)]
pub struct FeatureChildStore {
    inner: CombinedStore<WorkerSessionStore, WorkerAggregateStore>,
    storage: FeatureExternalStorage,
    // Pending Worker metadata can precede the Session manifest. Remember observed
    // bindings across clones so physical removal cannot erase the handle's fence.
    observed_sessions: Arc<Mutex<std::collections::BTreeSet<SessionId>>>,
}

impl FeatureChildStore {
    /// Inspect the already-bound Session identity without exposing a writable store.
    pub fn session_id(&self) -> Result<Option<SessionId>, StoreError> {
        self.inner.session_store.session_id()
    }

    fn observed_sessions(&self) -> Vec<SessionId> {
        self.observed_sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .copied()
            .collect()
    }

    fn remember_sessions(&self, sessions: impl IntoIterator<Item = SessionId>) {
        // No caller code runs under this mutex. Recovering poison preserves the
        // already-observed fences rather than dropping them after an unwind.
        self.observed_sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend(sessions);
    }

    fn publish<T>(
        &self,
        sessions: &[SessionId],
        publish: impl FnOnce(
            &CombinedStore<WorkerSessionStore, WorkerAggregateStore>,
        ) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        let _mutation = self
            .storage
            .allocation_lock
            .lock()
            .map_err(|_| io::Error::other("external child mutation mutex poisoned"))?;
        let _guards = self.storage.lock_publication(
            sessions
                .iter()
                .copied()
                .chain(self.session_id()?)
                .chain(self.observed_sessions()),
        )?;
        publish(&self.inner)
    }

    fn metadata_sessions(
        &self,
        worker_name: &str,
        additional: impl IntoIterator<Item = SessionId>,
    ) -> Result<Vec<SessionId>, WorkerStoreError> {
        let mut sessions: Vec<_> = additional.into_iter().collect();
        sessions.extend(self.session_id().map_err(metadata_retention_error)?);
        if let Some(metadata) = self.inner.read_by_name(worker_name)? {
            self.remember_sessions(metadata.active.map(|active| active.session_id));
        }
        sessions.extend(self.observed_sessions());
        Ok(sessions)
    }

    fn publish_metadata<T>(
        &self,
        worker_name: &str,
        additional: impl IntoIterator<Item = SessionId>,
        publish: impl FnOnce(
            &CombinedStore<WorkerSessionStore, WorkerAggregateStore>,
        ) -> Result<T, WorkerStoreError>,
    ) -> Result<T, WorkerStoreError> {
        let _mutation = self
            .storage
            .allocation_lock
            .lock()
            .map_err(|_| io::Error::other("external child mutation mutex poisoned"))?;
        let sessions = self.metadata_sessions(worker_name, additional)?;
        let _guards = self
            .storage
            .lock_publication(sessions.iter().copied())
            .map_err(metadata_retention_error)?;
        let result = publish(&self.inner);
        match self.inner.read_by_name(worker_name) {
            Ok(Some(metadata)) => {
                self.remember_sessions(metadata.active.map(|active| active.session_id))
            }
            Ok(None) => {}
            // A metadata publication with an unreadable outcome may have bound
            // any candidate. Preserve the conservative fences, not an empty set.
            Err(_) => self.remember_sessions(sessions),
        }
        result
    }
}

impl Store for FeatureChildStore {
    fn retain_session_before_publication(
        &self,
        session_id: SessionId,
        pin: SessionRetentionPin,
    ) -> Result<(), StoreError> {
        let _mutation = self
            .storage
            .allocation_lock
            .lock()
            .map_err(|_| io::Error::other("external child mutation mutex poisoned"))?;
        let (retention, parent) = self
            .storage
            .parent_retention
            .as_ref()
            .ok_or(StoreError::SessionRetentionUnsupported)?;
        // retain_before_publication itself holds the child's live guard. Do not
        // acquire that lock here too, including when parent == requested Session.
        let _parent = if *parent != session_id {
            self.storage.lock_parent()?
        } else {
            None
        };
        let _known = self.storage.lock_children(
            self.observed_sessions()
                .into_iter()
                .chain(self.session_id()?)
                .filter(|known| *known != session_id),
        )?;
        retention.retain_before_publication(session_id, pin)
    }

    fn append(
        &self,
        session_id: SessionId,
        segment_id: SegmentId,
        entry: &LogEntry,
    ) -> Result<(), StoreError> {
        self.publish(&[session_id], |store| {
            store.append(session_id, segment_id, entry)
        })
    }

    fn read_all(
        &self,
        session_id: SessionId,
        segment_id: SegmentId,
    ) -> Result<Vec<LogEntry>, StoreError> {
        self.inner.read_all(session_id, segment_id)
    }

    fn read_all_bounded(
        &self,
        session_id: SessionId,
        segment_id: SegmentId,
        max_bytes: u64,
    ) -> Result<(Vec<crate::LogEntry>, u64), crate::StoreError> {
        self.inner
            .read_all_bounded(session_id, segment_id, max_bytes)
    }

    fn list_sessions(&self) -> Result<Vec<SessionId>, StoreError> {
        self.inner.list_sessions()
    }

    fn list_segments(&self, session_id: SessionId) -> Result<Vec<SegmentId>, StoreError> {
        self.inner.list_segments(session_id)
    }

    fn lookup_session_of(&self, segment_id: SegmentId) -> Result<Option<SessionId>, StoreError> {
        self.inner.lookup_session_of(segment_id)
    }

    fn create_segment(
        &self,
        session_id: SessionId,
        segment_id: SegmentId,
        entries: &[LogEntry],
    ) -> Result<(), StoreError> {
        self.publish(&[session_id], |store| {
            store.create_segment(session_id, segment_id, entries)
        })
    }

    fn exists(&self, session_id: SessionId, segment_id: SegmentId) -> Result<bool, StoreError> {
        self.inner.exists(session_id, segment_id)
    }

    fn truncate(
        &self,
        session_id: SessionId,
        segment_id: SegmentId,
        entries_len: usize,
    ) -> Result<(), StoreError> {
        // Dispatch to the underlying default/override, not self.create_segment.
        self.publish(&[session_id], |store| {
            store.truncate(session_id, segment_id, entries_len)
        })
    }

    fn read_entry_count(
        &self,
        session_id: SessionId,
        segment_id: SegmentId,
    ) -> Result<usize, StoreError> {
        self.inner.read_entry_count(session_id, segment_id)
    }

    fn write_paste_artifact(
        &self,
        session_id: SessionId,
        source_entry_id: &str,
        content: &str,
        limits: PasteArtifactLimits,
    ) -> Result<PasteArtifactRef, StoreError> {
        self.publish(&[session_id], |store| {
            store.write_paste_artifact(session_id, source_entry_id, content, limits)
        })
    }

    fn read_paste_artifact(
        &self,
        session_id: SessionId,
        artifact_id: &str,
    ) -> Result<(PasteArtifactRef, String), StoreError> {
        self.inner.read_paste_artifact(session_id, artifact_id)
    }

    fn write_uploaded_file(
        &self,
        session_id: SessionId,
        file_name: &str,
        media_type: &str,
        content: &[u8],
        limits: UploadedFileLimits,
    ) -> Result<UploadedFileRef, StoreError> {
        self.publish(&[session_id], |store| {
            store.write_uploaded_file(session_id, file_name, media_type, content, limits)
        })
    }

    fn write_uploaded_file_with_context(
        &self,
        session_id: SessionId,
        file_name: &str,
        media_type: &str,
        content: &[u8],
        context: &UploadedFileUploadContext,
        limits: UploadedFileLimits,
    ) -> Result<UploadedFileRef, StoreError> {
        self.publish(&[session_id], |store| {
            store.write_uploaded_file_with_context(
                session_id, file_name, media_type, content, context, limits,
            )
        })
    }

    fn read_uploaded_file(
        &self,
        session_id: SessionId,
        reference: &UploadedFileRef,
    ) -> Result<Vec<u8>, StoreError> {
        self.inner.read_uploaded_file(session_id, reference)
    }

    fn read_uploaded_file_by_id(
        &self,
        session_id: SessionId,
        artifact_id: &str,
    ) -> Result<(UploadedFileRef, Vec<u8>), StoreError> {
        self.inner.read_uploaded_file_by_id(session_id, artifact_id)
    }

    fn bind_uploaded_file(
        &self,
        session_id: SessionId,
        reference: &UploadedFileRef,
        source_entry_id: &str,
    ) -> Result<UploadedFileRef, StoreError> {
        self.publish(&[session_id], |store| {
            store.bind_uploaded_file(session_id, reference, source_entry_id)
        })
    }

    fn pin_uploaded_file(
        &self,
        session_id: SessionId,
        reference: &UploadedFileRef,
        owner_id: &str,
    ) -> Result<(), StoreError> {
        self.publish(&[session_id], |store| {
            store.pin_uploaded_file(session_id, reference, owner_id)
        })
    }

    fn release_uploaded_file_pin(
        &self,
        session_id: SessionId,
        artifact_id: &str,
        owner_id: &str,
    ) -> Result<(), StoreError> {
        self.publish(&[session_id], |store| {
            store.release_uploaded_file_pin(session_id, artifact_id, owner_id)
        })
    }

    fn finalize_uploaded_file_binding(
        &self,
        session_id: SessionId,
        artifact_id: &str,
        source_entry_id: &str,
    ) -> Result<(), StoreError> {
        self.publish(&[session_id], |store| {
            store.finalize_uploaded_file_binding(session_id, artifact_id, source_entry_id)
        })
    }

    fn reconcile_uploaded_file_pins(
        &self,
        session_id: SessionId,
        live_owner_ids: &[String],
    ) -> Result<u64, StoreError> {
        self.publish(&[session_id], |store| {
            store.reconcile_uploaded_file_pins(session_id, live_owner_ids)
        })
    }

    fn delete_uploaded_file(
        &self,
        session_id: SessionId,
        artifact_id: &str,
    ) -> Result<bool, StoreError> {
        self.publish(&[session_id], |store| {
            store.delete_uploaded_file(session_id, artifact_id)
        })
    }

    fn delete_uncommitted_uploaded_files(&self, session_id: SessionId) -> Result<u64, StoreError> {
        self.publish(&[session_id], |store| {
            store.delete_uncommitted_uploaded_files(session_id)
        })
    }

    fn copy_committed_uploaded_files(
        &self,
        source_session_id: SessionId,
        target_session_id: SessionId,
    ) -> Result<u64, StoreError> {
        self.publish(&[source_session_id, target_session_id], |store| {
            store.copy_committed_uploaded_files(source_session_id, target_session_id)
        })
    }

    fn append_trace(
        &self,
        session_id: SessionId,
        segment_id: SegmentId,
        entry: &TraceEntry,
    ) -> Result<(), StoreError> {
        self.publish(&[session_id], |store| {
            store.append_trace(session_id, segment_id, entry)
        })
    }
}

impl WorkerMetadataStore for FeatureChildStore {
    fn write(&self, metadata: &WorkerMetadata) -> Result<(), WorkerStoreError> {
        self.publish_metadata(
            &metadata.worker_name,
            metadata.active.as_ref().map(|active| active.session_id),
            |store| store.write(metadata),
        )
    }

    fn read_by_name(&self, worker_name: &str) -> Result<Option<WorkerMetadata>, WorkerStoreError> {
        self.inner.read_by_name(worker_name)
    }

    fn list_names(&self) -> Result<Vec<String>, WorkerStoreError> {
        self.inner.list_names()
    }

    fn root_dir(&self) -> Option<PathBuf> {
        // Exposing a path would offer an unfenced write path around this wrapper.
        None
    }

    fn delete_by_name(&self, worker_name: &str) -> Result<(), WorkerStoreError> {
        self.publish_metadata(worker_name, [], |store| store.delete_by_name(worker_name))
    }

    fn update_by_name<F>(
        &self,
        worker_name: &str,
        update: F,
    ) -> Result<WorkerMetadata, WorkerStoreError>
    where
        F: FnOnce(&mut WorkerMetadata),
    {
        let _mutation = self
            .storage
            .allocation_lock
            .lock()
            .map_err(|_| io::Error::other("external child mutation mutex poisoned"))?;
        let _parent = self
            .storage
            .lock_parent()
            .map_err(metadata_retention_error)?;
        let mut candidate = self
            .inner
            .read_by_name(worker_name)?
            .unwrap_or_else(|| WorkerMetadata::new(worker_name, None));
        let mut sessions = self.metadata_sessions(worker_name, [])?;
        // Evaluate exactly once before publication so a new pending Session can
        // be fenced too. All wrapper mutations share the namespace mutex, so
        // nothing can change this snapshot before the underlying atomic update.
        update(&mut candidate);
        sessions.extend(candidate.active.as_ref().map(|active| active.session_id));
        let _guards = self
            .storage
            .lock_children(sessions.iter().copied())
            .map_err(metadata_retention_error)?;
        let result = self
            .inner
            .update_by_name(worker_name, |metadata| *metadata = candidate);
        match &result {
            Ok(metadata) => {
                self.remember_sessions(metadata.active.as_ref().map(|active| active.session_id))
            }
            // Underlying write errors may follow rename. These Sessions were
            // all successfully fenced before invoking the atomic update.
            Err(_) => self.remember_sessions(sessions),
        }
        result
    }

    fn compare_and_swap_active(
        &self,
        worker_name: &str,
        expected: &WorkerActiveSegmentRef,
        replacement: WorkerActiveSegmentRef,
    ) -> Result<bool, WorkerStoreError> {
        self.publish_metadata(
            worker_name,
            [expected.session_id, replacement.session_id],
            |store| store.compare_and_swap_active(worker_name, expected, replacement),
        )
    }

    fn compare_and_swap_startup_failure(
        &self,
        expected: &StartupFailureExpectation,
        failure: &StoredStartupFailureAttachment,
    ) -> StartupFailureSaveResult {
        match self.publish_metadata(&expected.worker_name, [expected.session_id], |store| {
            Ok(store.compare_and_swap_startup_failure(expected, failure))
        }) {
            Ok(result) => result,
            Err(error) => StartupFailureSaveResult::NotSaved(error),
        }
    }

    // Convenience mutators deliberately use the trait defaults, which dispatch
    // through the fenced, serialized update_by_name above exactly once.
}

fn retention_io_error(error: StoreError) -> io::Error {
    let kind = if matches!(&error, StoreError::SessionErased(_)) {
        io::ErrorKind::PermissionDenied
    } else {
        io::ErrorKind::Other
    };
    io::Error::new(kind, error)
}

fn metadata_retention_error(error: StoreError) -> WorkerStoreError {
    WorkerStoreError::Io(retention_io_error(error))
}

fn read_metadata(
    root: &Path,
    store: &WorkerAggregateStore,
) -> Result<WorkerMetadata, FeatureExternalStorageError> {
    require_regular_file(&root.join("metadata.json"))?;
    store.read_read_only()?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "external child metadata is missing",
        )
        .into()
    })
}

// Allocation and wrapper writes share the same mutex and namespace writer lease.
// Only the allocator's empty scaffold (including an empty directory prefix) is
// reusable: no metadata, manifest, Segment, temporary file, unknown entry or link
// can be mistaken for unused allocation.
fn require_unused_child_slot(root: &Path) -> io::Result<()> {
    let entries = fs::read_dir(root)?.collect::<io::Result<Vec<_>>>()?;
    if entries.is_empty() {
        return Ok(());
    }
    let occupied = || {
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            "external child slot contains data; refusing to replace existing data",
        )
    };
    if entries.len() != 1 || entries[0].file_name() != "session" {
        return Err(occupied());
    }
    let session = root.join("session");
    require_directory(&session)?;
    let entries = fs::read_dir(&session)?.collect::<io::Result<Vec<_>>>()?;
    if entries.is_empty() {
        return Ok(());
    }
    if entries.len() != 1 || entries[0].file_name() != "segments" {
        return Err(occupied());
    }
    let segments = session.join("segments");
    require_directory(&segments)?;
    if fs::read_dir(segments)?.next().transpose()?.is_some() {
        return Err(occupied());
    }
    Ok(())
}

fn require_directory(path: &Path) -> io::Result<()> {
    if !fs::symlink_metadata(path)?.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "external storage slot is not a plain directory",
        ));
    }
    Ok(())
}

fn create_directory(path: &Path) -> io::Result<()> {
    match fs::create_dir(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => require_directory(path),
        Err(error) => Err(error),
    }
}

fn require_regular_file(path: &Path) -> io::Result<()> {
    if !fs::symlink_metadata(path)?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "external storage slot is not a regular file",
        ));
    }
    Ok(())
}

fn check_regular_file_if_present(path: &Path) -> io::Result<()> {
    match require_regular_file(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

#[cfg(test)]
mod tests {
    // Real temporary filesystem + production Session/aggregate stores. Existing
    // reads use their no-atime contract and therefore require Linux/Android.
    use super::*;
    #[cfg(any(target_os = "linux", target_os = "android"))]
    use crate::{Store, WorkerActiveSegmentRef, WorkerMetadataStore};

    #[test]
    fn unpublished_registry_temporary_is_discarded_without_promoting_or_crossing_owner() {
        let owner = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let storage = FeatureExternalStorage::open(owner.path()).unwrap();
        let foreign = FeatureExternalStorage::open(other.path()).unwrap();
        for store in [&storage, &foreign] {
            store.publish_registry(b"canonical").unwrap();
        }
        let mut remnants = Vec::new();
        for store in [&storage, &foreign] {
            let observed = Arc::new(Mutex::new(None));
            let record = observed.clone();
            store
                .after_registry_temp_sync(move |path| {
                    assert_eq!(fs::read(path)?, b"unpublished");
                    *record.lock().unwrap() = Some(path.to_path_buf());
                    Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "post-sync interruption",
                    ))
                })
                .unwrap();
            assert_eq!(
                store.publish_registry(b"unpublished").unwrap_err().kind(),
                io::ErrorKind::Interrupted
            );
            remnants.push(observed.lock().unwrap().take().unwrap());
            assert_eq!(store.read_registry().unwrap().unwrap(), b"canonical");
        }
        assert_eq!(
            FeatureExternalStorage::open(owner.path())
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        drop(storage);
        let recovered = FeatureExternalStorage::open(owner.path()).unwrap();
        recovered.reconcile_registry_publication().unwrap();
        recovered.reconcile_registry_publication().unwrap();
        assert!(!remnants[0].exists());
        assert_eq!(fs::read(&remnants[1]).unwrap(), b"unpublished");
        assert_eq!(recovered.read_registry().unwrap().unwrap(), b"canonical");
        assert_eq!(foreign.read_registry().unwrap().unwrap(), b"canonical");
    }

    #[test]
    fn registry_temporary_names_and_reconciliation_never_admit_prefix_lookalikes() {
        let owner = tempfile::tempdir().unwrap();
        let storage = FeatureExternalStorage::open(owner.path()).unwrap();
        let id = uuid::Uuid::now_v7();
        let genuine = format!(".registry.tmp-{}-{id}", std::process::id());
        assert!(FeatureExternalStorage::is_registry_publication_temporary_name(&genuine));
        let wrong_version = uuid::Uuid::nil();
        for name in [
            "other".to_owned(),
            ".registry.tmp-".to_owned(),
            format!(".registry.tmp-0-{id}"),
            format!(".registry.tmp-01-{id}"),
            format!(".registry.tmp--1-{id}"),
            format!(".registry.tmp-1-{wrong_version}"),
            format!("{genuine}.extra"),
            format!("../{genuine}"),
        ] {
            assert!(
                !FeatureExternalStorage::is_registry_publication_temporary_name(&name),
                "{name}"
            );
            if !name.contains('/') {
                fs::write(owner.path().join(&name), b"unmapped").unwrap();
            }
        }
        storage
            .publish_registry(b"corrupt domain registry remains opaque")
            .unwrap();
        storage.reconcile_registry_publication().unwrap();
        assert_eq!(
            storage.read_registry().unwrap().unwrap(),
            b"corrupt domain registry remains opaque"
        );
        assert!(owner.path().join(format!("{genuine}.extra")).is_file());
        fs::create_dir(owner.path().join(&genuine)).unwrap();
        assert!(storage.reconcile_registry_publication().is_err());
        assert!(owner.path().join(&genuine).is_dir());
        #[cfg(unix)]
        {
            fs::remove_dir(owner.path().join(&genuine)).unwrap();
            let outside = tempfile::NamedTempFile::new().unwrap();
            fs::write(outside.path(), b"outside").unwrap();
            std::os::unix::fs::symlink(outside.path(), owner.path().join(&genuine)).unwrap();
            assert!(storage.reconcile_registry_publication().is_err());
            assert!(
                fs::symlink_metadata(owner.path().join(&genuine))
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            assert_eq!(fs::read(outside.path()).unwrap(), b"outside");
        }
    }

    #[test]
    fn erased_parent_blocks_registry_temporary_reconciliation_before_mutation() {
        let fixture = FencedChild::new();
        fixture.storage.publish_registry(b"canonical").unwrap();
        let captured = Arc::new(Mutex::new(None));
        let observed = captured.clone();
        fixture
            .storage
            .after_registry_temp_sync(move |path| {
                *observed.lock().unwrap() = Some(path.to_path_buf());
                Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "post-sync interruption",
                ))
            })
            .unwrap();
        assert!(fixture.storage.publish_registry(b"unpublished").is_err());
        let temporary = captured.lock().unwrap().take().unwrap();
        fixture
            .retention
            .delete(
                fixture.parent,
                crate::retention::SessionDeletionIntent::ErasePermanently,
                || Ok(()),
            )
            .unwrap();
        assert!(fixture.storage.reconcile_registry_publication().is_err());
        assert_eq!(fs::read(temporary).unwrap(), b"unpublished");
        assert_eq!(
            fixture.storage.read_registry().unwrap().unwrap(),
            b"canonical"
        );
    }

    #[test]
    fn registry_publication_replaces_complete_bytes_and_survives_reopen() {
        let temp = tempfile::tempdir().unwrap();
        let storage = FeatureExternalStorage::open(temp.path()).unwrap();
        assert_eq!(storage.read_registry().unwrap(), None);
        let first = b"first opaque registry";
        let second = b"different complete registry bytes";
        storage.publish_registry(first).unwrap();
        let mut previous = File::open(temp.path().join(REGISTRY_FILE)).unwrap();
        storage.publish_registry(second).unwrap();
        let mut previous_bytes = Vec::new();
        previous.read_to_end(&mut previous_bytes).unwrap();
        assert_eq!(previous_bytes, first);
        assert_eq!(storage.read_registry().unwrap().unwrap(), second);
        drop(previous);
        drop(storage);
        let reopened = FeatureExternalStorage::open(temp.path()).unwrap();
        assert_eq!(reopened.read_registry().unwrap().unwrap(), second);
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 2);
    }

    #[test]
    fn writer_conflicts_until_last_capability_clone_drops() {
        let temp = tempfile::tempdir().unwrap();
        let storage = FeatureExternalStorage::open(temp.path()).unwrap();
        let clone = storage.clone();
        assert_eq!(
            FeatureExternalStorage::open(temp.path())
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        drop(storage);
        assert_eq!(
            FeatureExternalStorage::open(temp.path())
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        clone.publish_registry(b"still locked").unwrap();
        drop(clone);
        assert!(FeatureExternalStorage::open(temp.path()).is_ok());
    }

    #[test]
    fn child_clones_keep_namespace_writer_lease_after_manager_drops() {
        let temp = tempfile::tempdir().unwrap();
        let storage = FeatureExternalStorage::open(temp.path()).unwrap();
        let child = storage
            .child_store(uuid::Uuid::now_v7(), "child", true)
            .unwrap();
        let clone = child.clone();
        drop(storage);
        drop(child);
        assert_eq!(
            FeatureExternalStorage::open(temp.path())
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        clone
            .create_segment(crate::new_session_id(), crate::new_segment_id(), &[])
            .unwrap();
        drop(clone);
        assert!(FeatureExternalStorage::open(temp.path()).is_ok());
    }

    struct FencedChild {
        temp: tempfile::TempDir,
        storage: FeatureExternalStorage,
        retention: SessionRetentionStore,
        parent: SessionId,
        session: SessionId,
        segment: SegmentId,
        child: FeatureChildStore,
    }

    impl FencedChild {
        fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let retention = SessionRetentionStore::new(temp.path().join("controls"));
            let parent = crate::new_session_id();
            let storage = FeatureExternalStorage::open(temp.path().join("namespace"))
                .unwrap()
                .with_parent_retention(retention.clone(), parent);
            let child = storage
                .child_store(uuid::Uuid::now_v7(), "child", true)
                .unwrap();
            let session = crate::new_session_id();
            let segment = crate::new_segment_id();
            child.create_segment(session, segment, &[]).unwrap();
            child
                .write(&WorkerMetadata::new(
                    "child",
                    Some(WorkerActiveSegmentRef::active_segment(session, segment)),
                ))
                .unwrap();
            Self {
                temp,
                storage,
                retention,
                parent,
                session,
                segment,
                child,
            }
        }
    }

    fn startup_attachment() -> StoredStartupFailureAttachment {
        use error_contract::{FailureFacts, Storage, project_failure};
        use protocol::startup_failure::{RuntimeStartupCause, RuntimeStartupReason, StartupStage};
        let facts = FailureFacts::new(RuntimeStartupCause {
            stage: StartupStage::Binding,
            reason: RuntimeStartupReason::StartupFailed,
        })
        .unwrap();
        StoredStartupFailureAttachment::from_projected(
            &project_failure::<Storage, _>(&facts, &()).unwrap(),
        )
        .unwrap()
    }

    #[test]
    fn erased_parent_rejects_all_late_publications_without_recreating_namespace() {
        let fixture = FencedChild::new();
        let child = fixture.child.clone();
        let metadata = child.read_by_name("child").unwrap().unwrap();
        let expected = StartupFailureExpectation::from_metadata(&metadata).unwrap();
        let reference = child
            .write_uploaded_file(
                fixture.session,
                "note.txt",
                "text/plain",
                b"kept",
                UploadedFileLimits::default(),
            )
            .unwrap();
        let trace = TraceEntry {
            ts: 1,
            turn: 1,
            llm_call: None,
            payload: crate::TracePayload::Lifecycle {
                label: "test".into(),
                data: serde_json::Value::Null,
            },
        };
        let context = UploadedFileUploadContext {
            upload_id: "upload".into(),
            principal_id: "principal".into(),
            workspace_id: "workspace".into(),
            runtime_id: "runtime".into(),
            worker_id: "worker".into(),
        };
        let namespace = fixture.temp.path().join("namespace");
        fixture
            .retention
            .delete(
                fixture.parent,
                crate::retention::SessionDeletionIntent::ErasePermanently,
                || {
                    fs::remove_dir_all(&namespace)?;
                    Ok(())
                },
            )
            .unwrap();
        let session = fixture.session;
        let segment = fixture.segment;
        let mutations = [
            child.retain_session_before_publication(
                session,
                SessionRetentionPin(uuid::Uuid::now_v7()),
            ),
            child.append(
                session,
                segment,
                &LogEntry::TurnEnd {
                    ts: 1,
                    turn_count: 1,
                },
            ),
            child.create_segment(session, crate::new_segment_id(), &[]),
            child.truncate(session, segment, 0),
            child
                .write_paste_artifact(session, "entry", "paste", PasteArtifactLimits::default())
                .map(|_| ()),
            child
                .write_uploaded_file(
                    session,
                    "x.txt",
                    "text/plain",
                    b"x",
                    UploadedFileLimits::default(),
                )
                .map(|_| ()),
            child
                .write_uploaded_file_with_context(
                    session,
                    "x.txt",
                    "text/plain",
                    b"x",
                    &context,
                    UploadedFileLimits::default(),
                )
                .map(|_| ()),
            child
                .bind_uploaded_file(session, &reference, "entry")
                .map(|_| ()),
            child.pin_uploaded_file(session, &reference, "owner"),
            child.release_uploaded_file_pin(session, &reference.artifact_id, "owner"),
            child.finalize_uploaded_file_binding(session, &reference.artifact_id, "entry"),
            child.reconcile_uploaded_file_pins(session, &[]).map(|_| ()),
            child
                .delete_uploaded_file(session, &reference.artifact_id)
                .map(|_| ()),
            child.delete_uncommitted_uploaded_files(session).map(|_| ()),
            child
                .copy_committed_uploaded_files(session, session)
                .map(|_| ()),
            child.append_trace(session, segment, &trace),
        ];
        for result in mutations {
            assert!(matches!(result, Err(StoreError::SessionErased(id)) if id == fixture.parent));
        }
        for result in [
            child.write(&metadata),
            child
                .update_by_name("child", |_| {
                    panic!("erased parent must reject before update callback")
                })
                .map(|_| ()),
            child
                .compare_and_swap_active(
                    "child",
                    metadata.active.as_ref().unwrap(),
                    WorkerActiveSegmentRef::pending_segment(session),
                )
                .map(|_| ()),
            child.delete_by_name("child"),
        ] {
            assert!(matches!(result, Err(WorkerStoreError::Io(error))
                if error.kind() == io::ErrorKind::PermissionDenied));
        }
        assert!(matches!(
            child.compare_and_swap_startup_failure(&expected, &startup_attachment()),
            StartupFailureSaveResult::NotSaved(WorkerStoreError::Io(error))
                if error.kind() == io::ErrorKind::PermissionDenied
        ));
        assert_eq!(
            fixture
                .storage
                .publish_registry(b"late")
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        assert!(matches!(
            fixture.storage.child_store(uuid::Uuid::now_v7(), "new-child", true),
            Err(FeatureExternalStorageError::Session(StoreError::SessionErased(id))) if id == fixture.parent
        ));
        assert!(!namespace.exists());
    }

    #[test]
    fn child_erasure_fences_session_and_metadata_without_erasing_parent() {
        let fixture = FencedChild::new();
        fixture
            .retention
            .delete(
                fixture.session,
                crate::retention::SessionDeletionIntent::ErasePermanently,
                || Ok(()),
            )
            .unwrap();
        assert!(matches!(
            fixture.child.create_segment(fixture.session, fixture.segment, &[]),
            Err(StoreError::SessionErased(id)) if id == fixture.session
        ));
        assert!(
            fixture
                .child
                .update_by_name("child", |value| value.peers.clear())
                .is_err()
        );
        assert!(fixture.child.delete_by_name("child").is_err());
        fixture
            .storage
            .publish_registry(b"parent still live")
            .unwrap();
        assert_eq!(
            fixture.storage.read_registry().unwrap().unwrap(),
            b"parent still live"
        );
    }

    #[test]
    fn pending_metadata_cannot_bind_an_erased_child_session() {
        let fixture = FencedChild::new();
        let child = fixture
            .storage
            .child_store(uuid::Uuid::now_v7(), "pending", true)
            .unwrap();
        let erased = crate::new_session_id();
        fixture
            .retention
            .delete(
                erased,
                crate::retention::SessionDeletionIntent::ErasePermanently,
                || Ok(()),
            )
            .unwrap();
        let metadata = WorkerMetadata::new(
            "pending",
            Some(WorkerActiveSegmentRef::pending_segment(erased)),
        );
        assert!(child.write(&metadata).is_err());
        assert!(
            child
                .update_by_name("pending", |value| value.active = metadata.active.clone())
                .is_err()
        );
        assert!(child.read_by_name("pending").unwrap().is_none());
        assert!(child.session_id().unwrap().is_none());
    }

    #[test]
    fn pending_child_handle_remembers_erasure_after_metadata_is_physically_removed() {
        let fixture = FencedChild::new();
        let child = fixture
            .storage
            .child_store(uuid::Uuid::now_v7(), "pending", true)
            .unwrap();
        let session = crate::new_session_id();
        child
            .write(&WorkerMetadata::new(
                "pending",
                Some(WorkerActiveSegmentRef::pending_segment(session)),
            ))
            .unwrap();
        let root = child.inner.worker_metadata_store.root_dir().unwrap();
        fixture
            .retention
            .delete(
                session,
                crate::retention::SessionDeletionIntent::ErasePermanently,
                || {
                    fs::remove_dir_all(&root)?;
                    Ok(())
                },
            )
            .unwrap();
        let clone = child.clone();
        drop(child);
        assert!(clone.write(&WorkerMetadata::new("pending", None)).is_err());
        assert!(
            clone
                .update_by_name("pending", |value| value.active = None)
                .is_err()
        );
        assert!(
            clone
                .create_segment(crate::new_session_id(), crate::new_segment_id(), &[])
                .is_err()
        );
        assert!(!root.exists());
    }

    #[test]
    fn forwarded_publication_holds_both_retention_locks_and_deduplicates_aliases() {
        let fixture = FencedChild::new();
        fixture
            .child
            .publish(&[fixture.session, fixture.session], |inner| {
                for session in [fixture.parent, fixture.session] {
                    let probe = OpenOptions::new().read(true).write(true).open(
                        fixture
                            .temp
                            .path()
                            .join("controls")
                            .join(format!("{session}.lock")),
                    )?;
                    assert!(!fs4::fs_std::FileExt::try_lock_exclusive(&probe)?);
                }
                inner.create_segment(fixture.session, fixture.segment, &[])
            })
            .unwrap();
        // The same Session ID in both roles must not self-deadlock on pinning or
        // ordinary publication. No underlying Session retention lock is nested.
        let alias = fixture
            .storage
            .child_store(uuid::Uuid::now_v7(), "alias", true)
            .unwrap();
        alias
            .retain_session_before_publication(
                fixture.parent,
                SessionRetentionPin(uuid::Uuid::now_v7()),
            )
            .unwrap();
        alias
            .create_segment(fixture.parent, crate::new_segment_id(), &[])
            .unwrap();
    }

    #[test]
    fn wrapper_forwards_artifacts_trace_and_atomic_metadata_operations() {
        let fixture = FencedChild::new();
        let child = &fixture.child;
        let paste = child
            .write_paste_artifact(
                fixture.session,
                "entry",
                "paste bytes",
                PasteArtifactLimits::default(),
            )
            .unwrap();
        assert_eq!(
            child
                .read_paste_artifact(fixture.session, &paste.artifact_id)
                .unwrap()
                .1,
            "paste bytes"
        );
        let uploaded = child
            .write_uploaded_file(
                fixture.session,
                "note.txt",
                "text/plain",
                b"uploaded bytes",
                UploadedFileLimits::default(),
            )
            .unwrap();
        assert_eq!(
            child
                .read_uploaded_file(fixture.session, &uploaded)
                .unwrap(),
            b"uploaded bytes"
        );
        assert_eq!(
            child
                .read_uploaded_file_by_id(fixture.session, &uploaded.artifact_id)
                .unwrap()
                .1,
            b"uploaded bytes"
        );
        child
            .pin_uploaded_file(fixture.session, &uploaded, "owner")
            .unwrap();
        child
            .release_uploaded_file_pin(fixture.session, &uploaded.artifact_id, "owner")
            .unwrap();
        child
            .bind_uploaded_file(fixture.session, &uploaded, "entry")
            .unwrap();
        child
            .finalize_uploaded_file_binding(fixture.session, &uploaded.artifact_id, "entry")
            .unwrap();
        child
            .reconcile_uploaded_file_pins(fixture.session, &[])
            .unwrap();
        child
            .append_trace(
                fixture.session,
                fixture.segment,
                &TraceEntry {
                    ts: 1,
                    turn: 1,
                    llm_call: None,
                    payload: crate::TracePayload::Lifecycle {
                        label: "published".into(),
                        data: serde_json::Value::Null,
                    },
                },
            )
            .unwrap();
        child
            .append(
                fixture.session,
                fixture.segment,
                &LogEntry::TurnEnd {
                    ts: 1,
                    turn_count: 1,
                },
            )
            .unwrap();
        assert_eq!(
            child
                .read_entry_count(fixture.session, fixture.segment)
                .unwrap(),
            1
        );
        child.truncate(fixture.session, fixture.segment, 0).unwrap();
        assert!(
            child
                .read_all(fixture.session, fixture.segment)
                .unwrap()
                .is_empty()
        );
        child
            .update_by_name("child", |value| {
                value.workspace_id = Some("preserved".into())
            })
            .unwrap();
        let original = child.read_by_name("child").unwrap().unwrap();
        let expected = StartupFailureExpectation::from_metadata(&original).unwrap();
        assert!(matches!(
            child.compare_and_swap_startup_failure(&expected, &startup_attachment()),
            StartupFailureSaveResult::Persisted
        ));
        assert!(matches!(
            child.compare_and_swap_startup_failure(&expected, &startup_attachment()),
            StartupFailureSaveResult::Conflict
        ));
        let barrier = Arc::new(std::sync::Barrier::new(3));
        let threads = [0, 1].map(|_| {
            let child = FeatureChildStore::clone(child);
            let barrier = barrier.clone();
            let active = original.active.clone().unwrap();
            std::thread::spawn(move || {
                barrier.wait();
                child
                    .compare_and_swap_active(
                        "child",
                        &active,
                        WorkerActiveSegmentRef::active_segment(
                            active.session_id,
                            crate::new_segment_id(),
                        ),
                    )
                    .unwrap()
            })
        });
        barrier.wait();
        let wins = threads.map(|thread| thread.join().unwrap());
        assert_eq!(wins.into_iter().filter(|won| *won).count(), 1);
        assert_eq!(
            child
                .read_by_name("child")
                .unwrap()
                .unwrap()
                .workspace_id
                .as_deref(),
            Some("preserved")
        );
        assert!(child.root_dir().is_none());
    }

    #[test]
    fn registry_limit_applies_to_reads_and_preserves_previous_publication() {
        let temp = tempfile::tempdir().unwrap();
        let storage = FeatureExternalStorage::open(temp.path()).unwrap();
        let exact = vec![b'x'; MAX_REGISTRY_BYTES];
        storage.publish_registry(&exact).unwrap();
        assert_eq!(storage.read_registry().unwrap().unwrap(), exact);
        let oversized = vec![b'y'; MAX_REGISTRY_BYTES + 1];
        assert_eq!(
            storage.publish_registry(&oversized).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(storage.read_registry().unwrap().unwrap(), exact);
        fs::write(temp.path().join(REGISTRY_FILE), oversized).unwrap();
        assert_eq!(
            storage.read_registry().unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn registry_io_failure_is_not_an_absent_registry() {
        let temp = tempfile::tempdir().unwrap();
        let storage = FeatureExternalStorage::open(temp.path()).unwrap();
        fs::create_dir(temp.path().join(REGISTRY_FILE)).unwrap();
        assert_eq!(
            storage.read_registry().unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert!(storage.publish_registry(b"replacement").is_err());
        assert!(temp.path().join(REGISTRY_FILE).is_dir());
    }

    #[test]
    fn child_creation_refuses_nonempty_data_without_replacement() {
        let temp = tempfile::tempdir().unwrap();
        let storage = FeatureExternalStorage::open(temp.path()).unwrap();
        let id = uuid::Uuid::now_v7();
        let root = temp.path().join("children").join(id.to_string());
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("unexpected"), b"preserve").unwrap();
        assert!(matches!(
            storage.child_store(id, "child", true),
            Err(FeatureExternalStorageError::Io(error))
                if error.kind() == io::ErrorKind::AlreadyExists
        ));
        assert_eq!(fs::read(root.join("unexpected")).unwrap(), b"preserve");
        assert_eq!(fs::read_dir(root).unwrap().count(), 1);
    }

    #[test]
    fn unused_allocator_scaffold_reopens_but_any_publication_or_unknown_entry_is_preserved() {
        let temp = tempfile::tempdir().unwrap();
        let id = uuid::Uuid::now_v7();
        let storage = FeatureExternalStorage::open(temp.path()).unwrap();
        let child = storage.child_store(id, "child", true).unwrap();
        assert!(child.session_id().unwrap().is_none());
        drop(child);
        drop(storage);
        let storage = FeatureExternalStorage::open(temp.path()).unwrap();
        let child = storage.child_store(id, "child", true).unwrap();
        assert!(child.session_id().unwrap().is_none());
        let root = temp.path().join("children").join(id.to_string());
        drop(child);
        fs::remove_dir(root.join("session/segments")).unwrap();
        let child = storage.child_store(id, "child", true).unwrap();
        assert!(
            child.session_id().unwrap().is_none(),
            "an empty allocation prefix has no published Session"
        );
        drop(child);
        for relative in [
            "metadata.json",
            "session/session.json",
            "session/segments/committed.jsonl",
            "unknown",
            "session/unknown",
        ] {
            let path = root.join(relative);
            fs::write(&path, b"preserve").unwrap();
            assert!(
                storage.child_store(id, "child", true).is_err(),
                "{relative}"
            );
            assert_eq!(fs::read(&path).unwrap(), b"preserve");
            fs::remove_file(path).unwrap();
        }
        #[cfg(unix)]
        {
            let segments = root.join("session/segments");
            fs::remove_dir(&segments).unwrap();
            let outside = temp.path().join("outside");
            fs::create_dir(&outside).unwrap();
            std::os::unix::fs::symlink(&outside, &segments).unwrap();
            assert!(storage.child_store(id, "child", true).is_err());
            assert_eq!(fs::read_dir(outside).unwrap().count(), 0);
            assert!(fs::symlink_metadata(segments).unwrap().is_symlink());
        }
    }

    #[test]
    fn unknown_child_existing_open_does_not_allocate_directories() {
        let temp = tempfile::tempdir().unwrap();
        let storage = FeatureExternalStorage::open(temp.path()).unwrap();
        assert!(
            storage
                .child_store(uuid::Uuid::now_v7(), "child", false)
                .is_err()
        );
        assert!(!temp.path().join("children").exists());
        assert!(
            storage
                .child_store(uuid::Uuid::now_v7(), "../escape", true)
                .is_err()
        );
        assert!(!temp.path().join("children").exists());
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn known_child_missing_session_is_not_recreated() {
        let temp = tempfile::tempdir().unwrap();
        let storage = FeatureExternalStorage::open(temp.path()).unwrap();
        let id = uuid::Uuid::now_v7();
        let root = temp.path().join("children").join(id.to_string());
        let metadata = WorkerMetadata::new("child", None);
        WorkerAggregateStore::new(&root, "child")
            .unwrap()
            .write(&metadata)
            .unwrap();
        assert_eq!(storage.read_child_metadata(id, "child").unwrap(), metadata);
        assert!(storage.child_store(id, "child", false).is_err());
        assert!(!root.join("session").exists());
        fs::create_dir(root.join("session")).unwrap();
        assert!(storage.child_store(id, "child", false).is_err());
        assert_eq!(fs::read_dir(root.join("session")).unwrap().count(), 0);
        assert!(storage.child_store(id, "child", true).is_err());
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn child_reopens_same_session_and_rejects_wrong_metadata_identity() {
        let temp = tempfile::tempdir().unwrap();
        let storage = FeatureExternalStorage::open(temp.path()).unwrap();
        let id = uuid::Uuid::now_v7();
        let store = storage.child_store(id, "child", true).unwrap();
        let session = crate::new_session_id();
        let segment = crate::new_segment_id();
        store.create_segment(session, segment, &[]).unwrap();
        let metadata = WorkerMetadata::new(
            "child",
            Some(WorkerActiveSegmentRef::active_segment(session, segment)),
        );
        store.write(&metadata).unwrap();
        drop(store);
        drop(storage);
        let reopened = FeatureExternalStorage::open(temp.path()).unwrap();
        let store = reopened.child_store(id, "child", false).unwrap();
        assert_eq!(store.session_id().unwrap(), Some(session));
        assert_eq!(store.read_by_name("child").unwrap(), Some(metadata));
        assert!(store.exists(session, segment).unwrap());
        assert!(reopened.child_store(id, "other-child", false).is_err());
        assert!(reopened.child_store(id, "child", true).is_err());
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn existing_child_requires_metadata_and_matching_session_identity() {
        let temp = tempfile::tempdir().unwrap();
        let storage = FeatureExternalStorage::open(temp.path()).unwrap();
        let id = uuid::Uuid::now_v7();
        let store = storage.child_store(id, "child", true).unwrap();
        let session = crate::new_session_id();
        store
            .create_segment(session, crate::new_segment_id(), &[])
            .unwrap();
        let root = temp.path().join("children").join(id.to_string());
        assert!(storage.child_store(id, "child", false).is_err());
        assert!(!root.join("metadata.json").exists());
        let metadata = WorkerMetadata::new(
            "child",
            Some(WorkerActiveSegmentRef::pending_segment(
                crate::new_session_id(),
            )),
        );
        store.write(&metadata).unwrap();
        assert!(matches!(
            storage.child_store(id, "child", false),
            Err(FeatureExternalStorageError::Io(error))
                if error.kind() == io::ErrorKind::InvalidData
        ));
        assert_eq!(storage.read_child_metadata(id, "child").unwrap(), metadata);
        assert_eq!(store.session_id().unwrap(), Some(session));
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn corrupt_metadata_and_old_session_schema_fail_without_migration() {
        let temp = tempfile::tempdir().unwrap();
        let storage = FeatureExternalStorage::open(temp.path()).unwrap();
        let id = uuid::Uuid::now_v7();
        let store = storage.child_store(id, "child", true).unwrap();
        let session = crate::new_session_id();
        let segment = crate::new_segment_id();
        store.create_segment(session, segment, &[]).unwrap();
        store.write(&WorkerMetadata::new("child", None)).unwrap();
        let root = temp.path().join("children").join(id.to_string());
        let metadata_path = root.join("metadata.json");
        let metadata_bytes = fs::read(&metadata_path).unwrap();
        fs::write(&metadata_path, b"{broken").unwrap();
        assert!(matches!(
            storage.child_store(id, "child", false),
            Err(FeatureExternalStorageError::Metadata(
                WorkerStoreError::Serde(_)
            ))
        ));
        assert_eq!(fs::read(&metadata_path).unwrap(), b"{broken");
        fs::write(&metadata_path, metadata_bytes).unwrap();
        let manifest_path = root.join("session/session.json");
        let mut manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
        manifest["schema_version"] = serde_json::json!(1);
        let old_bytes = serde_json::to_vec(&manifest).unwrap();
        fs::write(&manifest_path, &old_bytes).unwrap();
        assert!(matches!(
            storage.child_store(id, "child", false),
            Err(FeatureExternalStorageError::Session(
                StoreError::Corrupt { .. }
            ))
        ));
        assert_eq!(fs::read(manifest_path).unwrap(), old_bytes);
        assert_eq!(
            fs::read(
                root.join("session/segments")
                    .join(format!("{segment}.jsonl"))
            )
            .unwrap(),
            b""
        );
    }
}
