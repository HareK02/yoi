//! Connection evidence and checkout evidence are independent. Managed links are
//! current Backend authority; Runtime logical observation confirms their current
//! projection, while provider status re-reads Git rather than trusting the catalog.
use super::*;

pub(super) struct SourceWorkdir {
    pub link: WorkerWorkdirLinkRecord,
    // Attachment changes use this same lock. Keep the lifetime through admission
    // or publication dispatch, not just through the first catalog read.
    _connection_use: tokio::sync::OwnedMutexGuard<()>,
}

fn conflict(message: &str) -> ApiError {
    Error::MergeRequest(merge_request::MergeRequestError::Conflict(message.into())).into()
}

fn check_worker(
    api: &WorkspaceApi,
    worker: &RuntimeWorkerRef,
) -> ApiResult<crate::hosts::InternalWorkerSummary> {
    let detail = api
        .runtime
        .worker(worker)
        .map_err(RuntimeRegistryError::into_error)?;
    if detail.worker != *worker
        || detail.workspace.workspace_id.as_deref() != Some(api.workspace_id())
    {
        return Err(Error::WorkspacePermissionDenied(
            "MR source Worker identity or Workspace mismatch".into(),
        )
        .into());
    }
    Ok(detail)
}

fn check_authority(
    api: &WorkspaceApi,
    worker: &RuntimeWorkerRef,
    link: &WorkerWorkdirLinkRecord,
    record: &WorkdirRegistryRecord,
) -> ApiResult<()> {
    use workdir::WorkdirSessionCapabilities as Caps;
    let effective = effective_worker_workdir_capabilities(api, worker, record, link.capabilities)?;
    let effective = subject_authorization::workdir_connection_capabilities(
        api,
        worker,
        &link.workdir_id,
        effective,
    )?;
    let policy = provider_source_policy::current(api, worker, effective)?;
    if policy.capabilities.intersection(Caps::READ_ONLY) != Caps::READ_ONLY {
        return Err(Error::WorkspacePermissionDenied(
            "MR source requires current readable Workdir authority".into(),
        )
        .into());
    }
    subject_authorization::authorize_scope(
        api,
        worker,
        &server_api::authorization::OperationAuthorizationRequest {
            operation: "filesystem.read".into(),
            resource: server_api::authorization::PermissionResource::Workdir {
                working_directory_id: link.workdir_id.clone(),
                path: ".".into(),
                recursive: true,
            },
        },
    )?
    .ok_or_else(|| {
        Error::WorkspacePermissionDenied("MR source read authority unavailable".into())
    })?;
    Ok(())
}

fn local_matches(
    detail: &crate::hosts::InternalWorkerSummary,
    link: &WorkerWorkdirLinkRecord,
) -> bool {
    detail.workdir_attachments.iter().any(|a| {
        a.alias.as_str() == link.alias
            && a.working_directory.summary.working_directory_id == link.workdir_id
    })
}

fn logical_generation(
    api: &WorkspaceApi,
    worker: &RuntimeWorkerRef,
    plan: &[LogicalWorkdirAttachment],
) -> ApiResult<String> {
    let observed = api
        .runtime
        .observe_worker_workdir_attachments(worker, plan.to_vec())
        .map_err(RuntimeRegistryError::into_error)?;
    if observed.result != Some(runtime_api::WorkerWorkdirAttachmentsMatch::Matching) {
        return Err(conflict(
            "merge_request_source_connection_unconfirmed: current Runtime logical connections do not match Backend links",
        ));
    }
    observed.current_generation.ok_or_else(|| conflict("merge_request_source_connection_unconfirmed: Runtime connection generation is unavailable"))
}

pub(super) fn resolve(
    api: &WorkspaceApi,
    worker: &RuntimeWorkerRef,
    repository: &str,
    selector: &str,
    head: &str,
) -> ApiResult<SourceWorkdir> {
    let connection_use = current_worker_session_lock(api, worker)
        .try_lock_owned()
        .map_err(|_| {
            conflict("merge_request_source_connection_busy: Worker connections are changing")
        })?;
    let detail = check_worker(api, worker)?;
    // This read also fences pending managed operations; inspection alone does not.
    let links = api
        .store
        .list_worker_workdir_links_for_binding(api.workspace_id(), worker)?;
    if links.is_empty() {
        return Err(conflict(
            "merge_request_source_workdir_missing: current Coder has no attached Workdir",
        ));
    }
    let mut plan = Vec::new();
    let mut candidates = Vec::new();
    for link in &links {
        let record = api
            .store
            .get_workdir_registry(api.workspace_id(), &link.workdir_id)?
            .ok_or_else(|| conflict("MR source attachment Workdir is unavailable"))?;
        if !matches!(record.source, WorkdirRegistrySource::WorkspaceConfig { .. }) {
            plan.push(LogicalWorkdirAttachment {
                alias: workdir::WorkdirAttachmentAlias::new(link.alias.clone())
                    .map_err(|e| Error::InvalidInput(e.to_string()))?,
                working_directory_id: link.workdir_id.clone(),
                capabilities: link.capabilities,
            });
        }
        if matches!(&record.source, WorkdirRegistrySource::Repository { runtime_id, repository_id } if runtime_id == &worker.runtime_id && repository_id == repository)
            && record.materialization_status == "present"
        {
            candidates.push((link, record));
        }
    }
    let mut selected = None;
    let mut generation = None;
    let mut last_diagnostic = None;
    for (link, record) in candidates {
        check_authority(api, worker, link, &record)?;
        if !local_matches(&detail, link) && generation.is_none() {
            generation = Some(logical_generation(api, worker, &plan)?);
        }
        let observed = api.runtime.working_directory(&worker.runtime_id, &link.workdir_id)
            .map_err(RuntimeRegistryError::into_error)?.working_directory
            .ok_or_else(|| conflict("merge_request_source_workdir_unavailable: attached Workdir could not be observed"))?;
        if observed.summary.working_directory_id != link.workdir_id {
            return Err(conflict("merge_request_source_workdir_identity_mismatch"));
        }
        match validate_assigned_workdir_source(&observed.summary, repository, selector, head) {
            Ok(()) => {
                if selected.is_some() {
                    return Err(conflict(
                        "merge_request_source_workdir_ambiguous: multiple exact-source connections",
                    ));
                }
                selected = Some(link.clone());
            }
            Err(diagnostic) => last_diagnostic = Some(diagnostic),
        }
    }
    let link = selected.ok_or_else(|| {
        if let Some(diagnostic) = last_diagnostic {
            ApiError::from(Error::RuntimeOperationFailed { runtime_id: worker.runtime_id.clone(), code: diagnostic.code, message: diagnostic.message })
        } else {
            conflict("source_workdir_repository_mismatch: no available connection for this Repository and Runtime")
        }
    })?;
    if let Some(generation) = generation {
        if logical_generation(api, worker, &plan)? != generation {
            return Err(conflict(
                "merge_request_source_connection_changed: Runtime connection lifetime changed",
            ));
        }
    } else if !local_matches(&check_worker(api, worker)?, &link) {
        return Err(conflict(
            "merge_request_source_connection_changed: local attachment changed",
        ));
    }
    check_authority(
        api,
        worker,
        &link,
        &api.store
            .get_workdir_registry(api.workspace_id(), &link.workdir_id)?
            .ok_or_else(|| conflict("MR source Workdir disappeared"))?,
    )?;
    if api
        .store
        .list_worker_workdir_links_for_binding(api.workspace_id(), worker)?
        != links
    {
        return Err(conflict(
            "merge_request_source_connection_changed: Backend connection lifetime changed",
        ));
    }
    Ok(SourceWorkdir {
        link,
        _connection_use: connection_use,
    })
}

impl SourceWorkdir {
    pub(super) fn require_current_on(
        &self,
        tx: &rusqlite::Connection,
    ) -> std::result::Result<(), merge_request::MergeRequestError> {
        let links = crate::store::list_worker_workdir_links_on(
            tx,
            &self.link.workspace_id,
            &self.link.worker,
        )
        .map_err(|e| merge_request::MergeRequestError::Unauthorized(e.to_string()))?;
        if !links.contains(&self.link) {
            return Err(merge_request::MergeRequestError::Unauthorized(
                "MR source connection changed before admission".into(),
            ));
        }
        Ok(())
    }
}
