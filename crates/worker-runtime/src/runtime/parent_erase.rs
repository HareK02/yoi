//! Retryable primary-source erasure. The cleanup inventory belongs to the
//! Runtime's existing retention control root, outside every erased payload.

use super::*;
use serde::{Deserialize, Serialize};
use session_store::retention::{SessionDeletionIntent, SessionRetentionStore};
use session_store::{SessionId, StoreError};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ParentErase {
    schema_version: u32,
    workspace_id: String,
    worker_id: WorkerId,
    session_id: SessionId,
    source: runtime_api::SessionPublicSource,
    children: Vec<SessionId>,
    original_owned: bool,
    copies: Vec<ParentCopy>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ParentCopy {
    name: String,
    manifest: Option<crate::retention::WorkerSessionArchiveManifest>,
}

fn invalid(message: impl Into<String>) -> RuntimeError {
    RuntimeError::InvalidRequest(message.into())
}

fn as_store(error: impl std::fmt::Display) -> StoreError {
    std::io::Error::other(error.to_string()).into()
}

fn checkpoint(root: &Path, worker: WorkerId, session: SessionId) -> PathBuf {
    root.join("retention/parent-source-erases")
        .join(worker.to_string())
        .join(format!("{session}.json"))
}

fn read_plan(path: &Path) -> Result<Option<ParentErase>, RuntimeError> {
    use std::io::Read;
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(invalid(format!("Read parent erase ownership: {error}"))),
    };
    let mut bytes = Vec::new();
    file.take(4 * 1024 * 1024 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| invalid(format!("Read parent erase ownership: {error}")))?;
    if bytes.len() > 4 * 1024 * 1024 {
        return Err(invalid("Parent erase ownership exceeds limit"));
    }
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|_| invalid("Corrupt parent erase ownership"))
}

fn directory_route(root: &Path, path: &Path) -> Result<(), StoreError> {
    let relative = path.strip_prefix(root).map_err(as_store)?;
    let mut current = root.to_path_buf();
    for part in relative.components() {
        if !matches!(part, std::path::Component::Normal(_)) {
            return Err(as_store("Invalid parent erase route"));
        }
        current.push(part);
        match std::fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.is_dir() => (),
            Ok(_) => return Err(as_store("Parent erase route is not a real directory")),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn remove_directory(
    root: &Path,
    path: &Path,
    remove: impl FnOnce(&Path) -> std::io::Result<()>,
) -> Result<(), StoreError> {
    directory_route(root, path)?;
    match remove(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn metadata_identity(root: &Path, workspace: &str) -> Result<Option<SessionId>, RuntimeError> {
    let bytes = match std::fs::read(root.join("metadata.json")) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(invalid(format!("Read parent identity: {error}"))),
    };
    let metadata: session_store::WorkerMetadata =
        serde_json::from_slice(&bytes).map_err(|_| invalid("Invalid parent identity"))?;
    if metadata.workspace_id.as_deref() != Some(workspace) {
        return Err(invalid("Parent erase Workspace changed"));
    }
    Ok(metadata.active.map(|active| active.session_id))
}

fn validate_plan(
    plan: &ParentErase,
    workspace: &str,
    worker: WorkerId,
    session: SessionId,
    source: &runtime_api::SessionPublicSource,
) -> Result<(), RuntimeError> {
    let mut sessions = std::collections::HashSet::new();
    sessions.insert(session);
    let mut copies = std::collections::HashSet::new();
    if plan.schema_version != 1
        || plan.workspace_id != workspace
        || plan.worker_id != worker
        || plan.session_id != session
        || &plan.source != source
        || plan.children.iter().any(|child| !sessions.insert(*child))
        || plan.copies.iter().any(|copy| {
            !valid_component(&copy.name)
                || !copies.insert(&copy.name)
                || copy.manifest.as_ref().is_some_and(|manifest| {
                    manifest.workspace_id != workspace
                        || manifest.source_worker_id != worker
                        || manifest.source_session_id != session.to_string()
                })
        })
    {
        return Err(invalid("Parent erase ownership mismatch"));
    }
    Ok(())
}

/// Cleanup evidence only, never admission to read, archive, publish or pin.
/// Its constructor requires the caller's exclusive owner publication lock.
pub(crate) struct ErasedParentCleanup {
    primary: SessionId,
    children: Vec<SessionId>,
}

impl ErasedParentCleanup {
    pub(crate) fn is_independent(&self, session: SessionId) -> bool {
        session != self.primary && !self.children.contains(&session)
    }
}

/// None leaves live or pending admission to the ordinary guarded lookup.
/// An erase fence alone is not cleanup ownership. Reuse the parent's one schema
/// and validator, and require cleanup to have finished before selecting siblings.
pub(crate) fn erased_parent_cleanup(
    root: &Path,
    workspace: &str,
    worker: WorkerId,
) -> Result<Option<ErasedParentCleanup>, RuntimeError> {
    let original = root.join("workers").join(worker.to_string());
    directory_route(root, &original).map_err(crate::retention::retention_error)?;
    let Some(primary) = crate::retention::aggregate_session_id(&original)? else {
        return Ok(None);
    };
    let retention = crate::retention::runtime_session_retention(root);
    match retention.ensure_live(primary) {
        Ok(()) => return Ok(None),
        Err(StoreError::SessionErased(id)) if id == primary => (),
        Err(error) => return Err(crate::retention::retention_error(error)),
    }
    regular_file(&original.join("metadata.json"))?;
    if metadata_identity(&original, workspace)? != Some(primary) {
        return Err(invalid("Parent cleanup identity changed"));
    }
    // Do not classify interrupted parent cleanup or replaced payload as empty.
    // The parent erase operation must resume its own checkpoint first.
    for path in [original.join("session"), original.join("external")] {
        match std::fs::symlink_metadata(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
            Err(error) => return Err(invalid(format!("Inspect parent cleanup: {error}"))),
            Ok(_) => return Err(invalid("Parent erase cleanup is incomplete")),
        }
    }
    if crate::retention::aggregate_session_id(&original)? != Some(primary) {
        return Err(invalid("Parent cleanup identity changed"));
    }
    let path = checkpoint(root, worker, primary);
    directory_route(
        root,
        path.parent()
            .ok_or_else(|| invalid("Missing erase route"))?,
    )
    .map_err(crate::retention::retention_error)?;
    regular_file(&path)?;
    let plan = read_plan(&path)?
        .ok_or_else(|| invalid("Erased parent has no cleanup ownership checkpoint"))?;
    validate_plan(
        &plan,
        workspace,
        worker,
        primary,
        &runtime_api::SessionPublicSource::Retained { worker_id: worker },
    )?;
    if !plan.original_owned {
        return Err(invalid(
            "Parent checkpoint does not own the retained source",
        ));
    }
    for child in &plan.children {
        match retention.ensure_live(*child) {
            Err(StoreError::SessionErased(id)) if id == *child => (),
            Err(error) => return Err(crate::retention::retention_error(error)),
            Ok(()) => return Err(invalid("Parent erase descendant is still live")),
        }
    }
    Ok(Some(ErasedParentCleanup {
        primary,
        children: plan.children,
    }))
}

fn regular_file(path: &Path) -> Result<(), RuntimeError> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_file() => Ok(()),
        Ok(_) => Err(invalid("Parent cleanup identity is not a regular file")),
        Err(error) => Err(invalid(format!("Read parent cleanup identity: {error}"))),
    }
}

fn valid_component(value: &str) -> bool {
    !value.is_empty()
        && value != "."
        && value != ".."
        && value.len() <= 255
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':'))
}

fn prepare_plan(
    root: &Path,
    workspace: &str,
    worker: WorkerId,
    session: SessionId,
    source: &runtime_api::SessionPublicSource,
) -> Result<ParentErase, RuntimeError> {
    let original = root.join("workers").join(worker.to_string());
    directory_route(root, &original).map_err(crate::retention::retention_error)?;
    let original_owned = metadata_identity(&original, workspace)? == Some(session);
    let mut children = Vec::new();
    if original_owned {
        children.extend(
            crate::retention::external_session_bindings(&original, workspace)?
                .into_iter()
                .filter_map(|binding| binding.session_id),
        );
    }
    let mut copies = Vec::new();
    let archives = root.join("archives/workers");
    directory_route(root, &archives).map_err(crate::retention::retention_error)?;
    let entries = match std::fs::read_dir(&archives) {
        Ok(entries) => Some(entries),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(invalid(format!("Read archive sources: {error}"))),
    };
    for entry in entries.into_iter().flatten() {
        let entry = entry.map_err(|error| invalid(error.to_string()))?;
        if !entry
            .file_type()
            .map_err(|error| invalid(error.to_string()))?
            .is_dir()
        {
            continue;
        }
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| invalid("Invalid archive name"))?;
        if !valid_component(&name) {
            return Err(invalid("Invalid archive erase route"));
        }
        let manifest = match std::fs::read(entry.path().join("manifest.json")) {
            Ok(bytes) => {
                let manifest: crate::retention::WorkerSessionArchiveManifest =
                    serde_json::from_slice(&bytes)
                        .map_err(|_| invalid("Invalid archive identity"))?;
                if manifest.source_session_id != session.to_string() {
                    continue;
                }
                if manifest.workspace_id != workspace || manifest.source_worker_id != worker {
                    return Err(invalid("Parent archive ownership mismatch"));
                }
                children.extend(
                    crate::retention::archive_external_bindings(&entry.path(), &manifest)?
                        .into_iter()
                        .filter_map(|binding| binding.session_id),
                );
                Some(manifest)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let bytes = match std::fs::read(entry.path().join("session/session.json")) {
                    Ok(bytes) => bytes,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(invalid(error.to_string())),
                };
                #[derive(Deserialize)]
                struct Identity {
                    session_id: String,
                }
                let identity: Identity = serde_json::from_slice(&bytes)
                    .map_err(|_| invalid("Invalid staged archive identity"))?;
                if identity.session_id != session.to_string() {
                    continue;
                }
                children.extend(
                    crate::retention::external_session_bindings(
                        &entry.path().join("session"),
                        workspace,
                    )?
                    .into_iter()
                    .filter_map(|binding| binding.session_id),
                );
                None
            }
            Err(error) => return Err(invalid(error.to_string())),
        };
        copies.push(ParentCopy { name, manifest });
    }
    children.sort();
    children.dedup();
    let plan = ParentErase {
        schema_version: 1,
        workspace_id: workspace.into(),
        worker_id: worker,
        session_id: session,
        source: source.clone(),
        children,
        original_owned,
        copies,
    };
    validate_plan(&plan, workspace, worker, session, source)?;
    Ok(plan)
}

fn delete_descendants(
    retention: &SessionRetentionStore,
    sessions: &[SessionId],
    remove: impl FnOnce() -> Result<(), StoreError>,
) -> Result<(), StoreError> {
    match sessions.split_first() {
        Some((child, rest)) => {
            retention.delete(*child, SessionDeletionIntent::ErasePermanently, || {
                delete_descendants(retention, rest, remove)
            })
        }
        None => remove(),
    }
}

fn execute_plan(
    root: &Path,
    plan: &ParentErase,
    remove: impl Fn(&Path) -> std::io::Result<()>,
) -> Result<(), StoreError> {
    failpoint(FailurePoint::ParentFenced)?;
    let retention = crate::retention::runtime_session_retention(root);
    delete_descendants(&retention, &plan.children, || {
        let original = root.join("workers").join(plan.worker_id.to_string());
        directory_route(root, &original)?;
        let original_owned = plan.original_owned
            && metadata_identity(&original, &plan.workspace_id).map_err(as_store)?
                == Some(plan.session_id);
        if original_owned {
            // The fault seam deliberately tears a child aggregate, not an empty fixture.
            partial_cleanup_failpoint(root, &original)?;
        }
        for child in &plan.children {
            crate::retention::remove_archived_session_copies(root, *child)?;
        }
        crate::retention::remove_archived_session_copies(root, plan.session_id)?;
        for copy in &plan.copies {
            let archive = root.join("archives/workers").join(&copy.name);
            directory_route(root, &archive)?;
            match std::fs::read(archive.join("manifest.json")) {
                Ok(bytes) => {
                    let current: crate::retention::WorkerSessionArchiveManifest =
                        serde_json::from_slice(&bytes)?;
                    if copy.manifest.as_ref() != Some(&current) {
                        return Err(as_store("Parent archive was replaced"));
                    }
                }
                Err(error)
                    if error.kind() == std::io::ErrorKind::NotFound && copy.manifest.is_none() =>
                {
                    if let Ok(bytes) = std::fs::read(archive.join("session/session.json")) {
                        let identity: serde_json::Value = serde_json::from_slice(&bytes)?;
                        if identity.get("session_id").and_then(|value| value.as_str())
                            != Some(plan.session_id.to_string().as_str())
                        {
                            return Err(as_store("Parent archive was replaced"));
                        }
                    }
                }
                Err(error) => return Err(error.into()),
            }
            crate::retention::erase_archive_primary(&archive.join("session"))?;
        }
        if original_owned {
            remove_directory(root, &original.join("external"), |path| {
                std::fs::remove_dir_all(path)
            })?;
            remove_directory(root, &original.join("session"), &remove)?;
        }
        Ok(())
    })
}

impl Runtime {
    pub(super) fn erase_parent_source_scoped(
        &self,
        scope: &RuntimeWorkspaceScope,
        source: &runtime_api::SessionPublicSource,
        expected_session: &str,
        intent: SessionDeletionIntent,
    ) -> Result<bool, RuntimeError> {
        if intent != SessionDeletionIntent::ErasePermanently {
            return Ok(false);
        }
        let session: SessionId = expected_session
            .parse()
            .map_err(|_| invalid("Invalid Session identity"))?;
        let (selected, manifest) =
            self.resolve_session_public_source_with_validation(scope, source, false)?;
        let worker = match source {
            runtime_api::SessionPublicSource::Retained { worker_id } => *worker_id,
            runtime_api::SessionPublicSource::Archived { .. } => {
                manifest
                    .as_ref()
                    .ok_or_else(|| invalid("Archive identity missing"))?
                    .source_worker_id
            }
        };
        let operation = self.worker_operation_lock(worker)?;
        let _operation = operation.lock().map_err(|_| RuntimeError::StatePoisoned)?;
        let root = {
            let mut state = self.lock()?;
            state.ensure_workspace_owner(scope, false)?;
            if let Some(current) = state.workers.get(&worker) {
                if current.workspace_id.as_deref() != Some(scope.workspace_id.as_str())
                    || !current.is_settled_inactive()
                    || current.has_pending_lifecycle_operation()
                {
                    return Err(invalid(
                        "Session deletion requires a stopped, settled source Worker",
                    ));
                }
            }
            state
                .fs_store()
                .ok_or_else(|| invalid("Session erasure requires storage"))?
                .runtime_dir()
                .to_path_buf()
        };
        let owner = session_store::worker_sources::WorkerSessionSources::new(
            &root,
            session_store::worker_sources::WorkerSessionOwner {
                workspace_id: scope.workspace_id.clone(),
                worker_id: worker.to_string(),
            },
        )
        .map_err(crate::retention::retention_error)?;
        let _publication = owner
            .lock_exclusive()
            .map_err(crate::retention::retention_error)?;
        let path = checkpoint(&root, worker, session);
        let saved = read_plan(&path)?;
        if let Some(saved) = &saved {
            validate_plan(saved, &scope.workspace_id, worker, session, source)?;
        }
        let retention = crate::retention::runtime_session_retention(&root);
        let erased = matches!(retention.ensure_live(session), Err(StoreError::SessionErased(id)) if id == session);
        if !erased || saved.is_none() {
            let selected_session = match &manifest {
                Some(manifest) => manifest.source_session_id.parse().ok(),
                None => crate::retention::aggregate_session_id(
                    selected
                        .parent()
                        .ok_or_else(|| invalid("Parent source root missing"))?,
                )?,
            };
            if selected_session != Some(session) {
                return Ok(false);
            }
        }
        retention
            .delete_prepared(
                session,
                intent,
                |erased| {
                    if erased {
                        return saved.ok_or_else(|| {
                            as_store("Erased parent has no cleanup ownership checkpoint")
                        });
                    }
                    let plan = prepare_plan(&root, &scope.workspace_id, worker, session, source)
                        .map_err(as_store)?;
                    crate::retention::atomic_write_json(
                        &path,
                        &plan,
                        "save parent Session erase ownership",
                    )
                    .map_err(as_store)?;
                    Ok(plan)
                },
                |plan| execute_plan(&root, &plan, |path| self.remove_erased_directory(path)),
            )
            .map_err(crate::retention::retention_error)?;
        Ok(true)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum FailurePoint {
    ParentFenced,
    PartialChild,
}

#[cfg(test)]
thread_local! { static FAILURE: std::cell::Cell<Option<FailurePoint>> = const { std::cell::Cell::new(None) }; }

#[cfg(test)]
pub(super) fn inject_failure(point: FailurePoint) {
    FAILURE.with(|value| value.set(Some(point)));
}

fn failpoint(point: FailurePoint) -> Result<(), StoreError> {
    #[cfg(test)]
    if FAILURE.with(|value| value.get() == Some(point)) {
        FAILURE.with(|value| value.set(None));
        return Err(as_store("injected parent erase interruption"));
    }
    let _ = point;
    Ok(())
}

fn partial_cleanup_failpoint(root: &Path, original: &Path) -> Result<(), StoreError> {
    #[cfg(test)]
    if FAILURE.with(|value| value.get() == Some(FailurePoint::PartialChild)) {
        let namespace = original.join("external/builtin.sub-worker/children");
        let child = std::fs::read_dir(namespace)?
            .next()
            .ok_or_else(|| as_store("Missing child fault fixture"))??;
        directory_route(root, &child.path())?;
        std::fs::remove_file(child.path().join("metadata.json"))?;
        return failpoint(FailurePoint::PartialChild);
    }
    let _ = (root, original);
    Ok(())
}
