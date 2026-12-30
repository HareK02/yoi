//! Scoped read of the original stopped Runtime, without activating a Worker.
use super::*;
use crate::execution::WorkerExecutionTerminationScope;
use session_store::{
    SegmentId, SessionId, WorkerSessionStore, worker_metadata::WorkerAggregateStore,
};

const MAX_AUTH_BYTES: u64 = 1024 * 1024;
const MAX_SEGMENT_BYTES: u64 = 16 * 1024 * 1024;

/// Offline-only source. The caller must establish physical ownership of the
/// original Runtime store (not an archive, clone, or replacement directory),
/// stop the old Host, and exclude non-cooperating writers. A logical identity
/// match by itself does not prove that this is the physical original.
/// This guard prevents cooperative Runtime start and identity mutation while
/// held. Keep it alive across admission, transaction commit and verification.
pub struct FencedLifecycleReceiptSource {
    root: PathBuf,
    runtime_id: String,
    public_key: String,
    _runtime_lock: RuntimeStoreOwnerLock,
    _auth_lock: RuntimeStoreOwnerLock,
}

/// Identifies the exact active ledger that supplied a positive receipt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LifecycleSessionReceipt {
    pub session_id: SessionId,
    pub segment_id: SegmentId,
}

fn indeterminate() -> RuntimeError {
    RuntimeError::InvalidRequest("indeterminate retained lifecycle delivery acceptance".into())
}

fn original_directory(path: &Path) -> Result<(), RuntimeError> {
    if !path.is_absolute()
        || fs::canonicalize(path).ok().as_deref() != Some(path)
        || !fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
    {
        return Err(indeterminate());
    }
    Ok(())
}

fn open_original_file(path: &Path) -> Result<File, RuntimeError> {
    original_directory(path.parent().ok_or_else(indeterminate)?)?;
    if !fs::symlink_metadata(path).is_ok_and(|m| m.is_file()) {
        return Err(indeterminate());
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NOATIME);
    }
    let file = options.open(path).map_err(|_| indeterminate())?;
    if !file.metadata().is_ok_and(|m| m.is_file()) {
        return Err(indeterminate());
    }
    Ok(file)
}

fn hold_existing_lock(path: &Path) -> Result<RuntimeStoreOwnerLock, RuntimeError> {
    let file = open_original_file(path)?;
    if !FileExt::try_lock_shared(&file).map_err(|_| indeterminate())? {
        return Err(indeterminate());
    }
    Ok(RuntimeStoreOwnerLock { file })
}

#[derive(Deserialize)]
struct PublicIdentityFile {
    identity: PublicIdentity,
}

#[derive(Deserialize)]
struct PublicIdentity {
    identity_id: String,
    public_key: String,
}

impl FencedLifecycleReceiptSource {
    /// Acquire the existing lock files without creating or restoring anything.
    /// Only a local Runtime with canonical Workspace-identity material is
    /// supported. Embedded and unavailable remote Runtime stores are not
    /// silently substituted for it.
    pub fn open_original(root: &Path) -> Result<Self, RuntimeError> {
        original_directory(root)?;
        let runtime_lock = hold_existing_lock(&runtime_store_owner_lock_path(root)?)?;
        let auth_lock = hold_existing_lock(&root.join("auth-command.lock"))?;
        let mut bytes = Vec::new();
        open_original_file(&root.join("auth.toml"))?
            .take(MAX_AUTH_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| indeterminate())?;
        if bytes.len() as u64 > MAX_AUTH_BYTES {
            return Err(indeterminate());
        }
        let text = std::str::from_utf8(&bytes).map_err(|_| indeterminate())?;
        let PublicIdentityFile { identity } = toml::from_str(text).map_err(|_| indeterminate())?;
        if identity.identity_id.is_empty() || identity.public_key.is_empty() {
            return Err(indeterminate());
        }
        let snapshot_path = root.join(RUNTIME_FILE);
        let (snapshot, _): (RuntimeSnapshot, File) =
            read_bounded_json_file(&snapshot_path, "read fenced Runtime snapshot")?;
        snapshot.validate(&snapshot_path)?;
        Ok(Self {
            root: root.into(),
            runtime_id: identity.identity_id,
            public_key: identity.public_key,
            _runtime_lock: runtime_lock,
            _auth_lock: auth_lock,
        })
    }

    pub fn matches_identity(&self, runtime_id: &str, public_key: &str) -> bool {
        self.runtime_id == runtime_id && self.public_key == public_key
    }

    /// Resolve the already prepared delivery against the exact Workspace,
    /// Runtime identity/key, Worker, and its retained active Session. Callers
    /// must additionally compare the saved request's old binding generation
    /// against the authoritative old Workspace binding. No input is accepted
    /// here; missing, evicted, malformed or wrong-body evidence all fail closed.
    pub fn verify_acceptance(
        &self,
        workspace_id: &str,
        runtime_id: &str,
        public_key: &str,
        worker_id: WorkerId,
        delivery_id: &str,
        body: &str,
    ) -> Result<LifecycleSessionReceipt, RuntimeError> {
        if !self.matches_identity(runtime_id, public_key) {
            return Err(indeterminate());
        }
        let worker_ref = WorkerRef::new(worker_id);
        let aggregate = self.root.join(WORKERS_DIR).join(worker_id.to_string());
        original_directory(&aggregate)?;
        let path = aggregate.join(WORKER_FILE);
        let (record, _): (WorkerAggregateRecord, File) =
            read_bounded_json_file(&path, "read fenced Worker aggregate")?;
        let record = record.validate(&path)?;
        if record.worker_ref != worker_ref
            || record.workspace_id.as_deref() != Some(workspace_id)
            || !matches!(
                record.execution_state,
                PersistedWorkerExecutionState::Stopped(Some(_))
            )
            || record.restore_guard.active_lifecycle_evidence()?.is_some()
            || !record
                .restore_guard
                .historical_termination()
                .is_some_and(|termination| {
                    termination.scope == WorkerExecutionTerminationScope::Controller
                        && termination
                            .confirms_scope_shutdown(&worker_ref, termination.stop_operation_id)
                })
        {
            return Err(indeterminate());
        }
        let metadata = WorkerAggregateStore::open_read_only(
            &aggregate,
            crate::worker_backend::ProfileRuntimeWorkerFactory::runtime_worker_name_for_ref(
                &worker_ref,
            ),
        )
        .and_then(|store| store.read_read_only())
        .map_err(|_| indeterminate())?
        .filter(|metadata| metadata.workspace_id.as_deref() == Some(workspace_id))
        .ok_or_else(indeterminate)?;
        let pointer = metadata.active.ok_or_else(indeterminate)?;
        let session_id = pointer.session_id;
        let segment_id = pointer.segment_id.ok_or_else(indeterminate)?;
        let session_root = aggregate.join("session");
        original_directory(&session_root.join("segments"))?;
        // With the original native writers fenced the retention check is a
        // read only check; do not manufacture a lock directory in the source.
        crate::session_retention::runtime_session_retention(&self.root)
            .ensure_live(session_id)
            .map_err(|_| indeterminate())?;
        let (entries, _) = WorkerSessionStore::open_read_only(&session_root)
            .and_then(|store| {
                store.read_all_read_only_bounded(session_id, segment_id, MAX_SEGMENT_BYTES)
            })
            .map_err(|_| indeterminate())?;
        let restored = session_store::collect_state(&entries);
        if restored.session_id != Some(session_id)
            || worker::retained_backend_notification_acceptance(&restored, delivery_id, body)
                != worker::RetainedNotificationAcceptance::Matched
        {
            return Err(indeterminate());
        }
        Ok(LifecycleSessionReceipt {
            session_id,
            segment_id,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lifecycle_fence_refuses_live_runtime_and_excludes_reopen() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap().join("runtime");
        fs::create_dir(&root).unwrap();
        let live = acquire_runtime_store_owner_lock(&root).unwrap();
        assert!(hold_existing_lock(&runtime_store_owner_lock_path(&root).unwrap()).is_err());
        drop(live);
        let held = hold_existing_lock(&runtime_store_owner_lock_path(&root).unwrap()).unwrap();
        assert!(matches!(
            acquire_runtime_store_owner_lock(&root),
            Err(RuntimeError::RuntimeStoreAlreadyOpen { .. })
        ));
        drop(held);
        assert!(acquire_runtime_store_owner_lock(&root).is_ok());
    }
}
