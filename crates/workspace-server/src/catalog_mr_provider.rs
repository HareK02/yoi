//! PostgreSQL MR provider evidence. The caller owns request authorization, the
//! current Runtime binding and Repository/config snapshot, and the Workdir
//! connection fence. This adapter neither reads nor records MR state.

use super::{
    catalog_mr_routes::configured_repository, catalog_worker_create::VerifiedWorkerRuntime, *,
};
use crate::{
    hosts::WorkspaceWorkerRuntime,
    store::RepositoryRecord,
    worker_source::{
        ConfirmedCheckoutRejection, PublishedSourceCheck, SourceCheckout, SourceWorkdirs,
    },
};
use workdir::WorkdirSessionCapabilities;

fn require_runtime(native: &VerifiedWorkerRuntime, workspace_id: &str) -> ApiResult<()> {
    if native.binding.workspace_id != workspace_id
        || native.binding.runtime_id != native.runtime.runtime_id()
        || native.binding.revoked_at.is_some()
    {
        return Err(Error::WorkspacePermissionDenied(
            "MR evidence requires the selected Workspace Runtime".into(),
        )
        .into());
    }
    Ok(())
}

fn require_uncredentialed_repository(repository: &ConfiguredRepository) -> ApiResult<()> {
    match repository.source.kind {
        server_api::RepositorySourceKind::LocalPath
        | server_api::RepositorySourceKind::File
        | server_api::RepositorySourceKind::Https => Ok(()),
        // As on the PG Workdir path, a cached checkout is not SSH authority.
        server_api::RepositorySourceKind::Ssh => Err(settings_bad_request(
            "working_directory_remote_repository_access_required",
            "SSH Repository access authority is unavailable",
        )),
        server_api::RepositorySourceKind::Invalid => {
            Err(Error::InvalidInput("configured Repository source is invalid".into()).into())
        }
    }
}

/// Observe a published branch (or check a target's ancestry) on its actual
/// provider through the verified Runtime. `config_projection_digest` must
/// come from the caller's current PG Workspace config snapshot.
pub(super) async fn observe_published_ref(
    native: &VerifiedWorkerRuntime,
    workspace_id: &str,
    repository: &ConfiguredRepository,
    selector: &str,
    config_projection_digest: &str,
    required_ancestor: Option<&str>,
) -> ApiResult<RepositoryRefObservation> {
    require_runtime(native, workspace_id)?;
    let selector = crate::repositories::normalize_target_branch_selector(&repository.id, selector)
        .map_err(repository_merge_evidence_error)?;
    require_uncredentialed_repository(repository)?;
    if config_projection_digest.trim().is_empty() || repository.source_fingerprint.trim().is_empty()
    {
        return Err(
            Error::InvalidInput("Repository ref observation binding is incomplete".into()).into(),
        );
    }

    let working_request = working_directory_request_from_repository(repository, Some(&selector));
    let request = RepositoryRefObservationRequest {
        repository: working_request.repository,
        selector,
        required_ancestor: required_ancestor.map(str::to_owned),
        // Same uncredentialed context as PG Workdir materialization; no
        // Workdir creation reservation or SSH access is issued for a ref read.
        materialization: Some(RepositoryMaterializationContext {
            workspace_id: workspace_id.to_owned(),
            runtime_id: native.binding.runtime_id.clone(),
            operation_id: format!("repository-ref-observation-{}", Uuid::now_v7()),
            config_projection_digest: config_projection_digest.to_owned(),
            ssh: None,
        }),
    };
    let runtime = native.runtime.clone();
    let repository = repository.clone();
    RemoteWorkerRuntime::run_workdir_on_host(&HostExecutors::shared().host()?, move || {
        let selector = request.selector.clone();
        let required_ancestor = request.required_ancestor.clone();
        let observation = runtime.observe_repository_ref(request)?;
        require_ref_binding(&repository, &selector, &observation)?;
        // Runtime validates the Git reply. Also fail closed on a malformed
        // Runtime response rather than admitting a non-object ID as evidence.
        if !is_object_id(&observation.resolved_ref)
            || (observation.contained_commit.is_some()
                && observation.contained_commit != required_ancestor)
        {
            return Err(Error::RuntimeOperationFailed {
                runtime_id: runtime.runtime_id().to_owned(),
                code: "repository_ref_response_invalid".into(),
                message: "Runtime returned invalid Repository ref evidence".into(),
            }
            .into());
        }
        Ok(observation)
    })
    .await
}

fn require_ref_binding(
    repository: &ConfiguredRepository,
    selector: &str,
    observation: &RepositoryRefObservation,
) -> ApiResult<()> {
    if observation.repository_id != repository.id
        || observation.selector != selector
        || observation.source_fingerprint != repository.source_fingerprint
    {
        return Err(
            Error::InvalidInput("Repository ref observation binding mismatch".into()).into(),
        );
    }
    Ok(())
}

fn is_object_id(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Source observation has the legacy source-specific provider diagnostics.
/// Unlike the SQLite wrapper this does not persist the observation.
pub(super) async fn observe_published_source_ref(
    native: &VerifiedWorkerRuntime,
    workspace_id: &str,
    repository: &ConfiguredRepository,
    selector: &str,
    config_projection_digest: &str,
) -> ApiResult<RepositoryRefObservation> {
    observe_published_ref(
        native,
        workspace_id,
        repository,
        selector,
        config_projection_digest,
        None,
    )
    .await
    .map_err(remap_source_ref_error)
}

fn conflict(message: &str) -> ApiError {
    Error::MergeRequest(merge_request::MergeRequestError::Conflict(message.into())).into()
}

fn current_worker(
    runtime: &RemoteWorkerRuntime,
    workspace_id: &str,
    worker: &RuntimeWorkerRef,
) -> ApiResult<InternalWorkerSummary> {
    let detail = runtime
        .worker(&worker.worker_id)
        .into_worker(&worker.runtime_id, &worker.worker_id)
        .map_err(RuntimeRegistryError::into_error)?;
    if detail.worker != *worker || detail.workspace.workspace_id.as_deref() != Some(workspace_id) {
        return Err(Error::WorkspacePermissionDenied(
            "MR source Worker identity or Workspace mismatch".into(),
        )
        .into());
    }
    Ok(detail)
}

pub(super) async fn require_assignment_target(
    native: &VerifiedWorkerRuntime,
    workspace: &str,
    worker: RuntimeWorkerRef,
) -> ApiResult<()> {
    require_runtime(native, workspace)?;
    if worker.runtime_id != native.binding.runtime_id || !safe_runtime_segment(&worker.worker_id) {
        return Err(Error::WorkspacePermissionDenied(
            "MR Worker does not belong to the selected Runtime".into(),
        )
        .into());
    }
    let runtime = native.runtime.clone();
    let workspace = workspace.to_owned();
    RemoteWorkerRuntime::run_workdir_on_host(&HostExecutors::shared().host()?, move || {
        current_worker(&runtime, &workspace, &worker).map(|_| ())
    })
    .await
}

fn local_matches(detail: &InternalWorkerSummary, link: &WorkerWorkdirLinkRecord) -> bool {
    detail.workdir_attachments.iter().any(|attachment| {
        attachment.alias.as_str() == link.alias
            && attachment.working_directory.summary.working_directory_id == link.workdir_id
    })
}

fn logical_generation(
    runtime: &RemoteWorkerRuntime,
    worker: &RuntimeWorkerRef,
    plan: &[LogicalWorkdirAttachment],
) -> ApiResult<String> {
    let observed = runtime.observe_worker_workdir_attachments(&worker.worker_id, plan.to_vec());
    if observed.result != Some(runtime_api::WorkerWorkdirAttachmentsMatch::Matching) {
        return Err(conflict(
            "merge_request_source_connection_unconfirmed: current Runtime logical connections do not match Backend links",
        ));
    }
    observed
        .current_generation
        .filter(|generation| !generation.trim().is_empty())
        .ok_or_else(|| conflict("merge_request_source_connection_unconfirmed: Runtime connection generation is unavailable"))
}

/// Shared OPEN and formal review source check. A Workdir business refusal
/// does not negate the published ref; an unconfirmed check returns no evidence.
/// Without Workdirs this is only a linked-subject provider read.
pub(super) async fn observe_source_checkout(
    native: &VerifiedWorkerRuntime,
    record: RepositoryRecord,
    config_digest: &str,
    worker: &RuntimeWorkerRef,
    selector: &str,
    workdirs: Option<SourceWorkdirs>,
) -> ApiResult<PublishedSourceCheck> {
    if worker.runtime_id != native.binding.runtime_id {
        return Err(
            Error::WorkspacePermissionDenied("Coder Runtime is not available".into()).into(),
        );
    }
    let workspace = record.workspace_id.clone();
    let repository = configured_repository(record);
    let observation =
        observe_published_source_ref(native, &workspace, &repository, selector, config_digest)
            .await?;
    let checkout = if let Some(workdirs) = workdirs {
        check_worker_workdir_source(
            native,
            &workspace,
            worker,
            &repository,
            selector,
            &observation,
            workdirs,
        )
        .await?
        .map(|_| ())
    } else {
        Ok(())
    };
    Ok(PublishedSourceCheck {
        subject_ref: observation.resolved_ref,
        checkout,
    })
}

/// Pass all active link/registry rows under the caller's connection fence and
/// current filesystem.read authority. This adapter does not acquire authority.
async fn check_worker_workdir_source(
    native: &VerifiedWorkerRuntime,
    workspace_id: &str,
    worker: &RuntimeWorkerRef,
    repository: &ConfiguredRepository,
    selector: &str,
    source: &RepositoryRefObservation,
    links: SourceWorkdirs,
) -> ApiResult<SourceCheckout<WorkerWorkdirLinkRecord>> {
    require_runtime(native, workspace_id)?;
    if worker.runtime_id != native.binding.runtime_id || !safe_runtime_segment(&worker.worker_id) {
        return Err(Error::WorkspacePermissionDenied(
            "MR source Worker does not belong to the selected Runtime".into(),
        )
        .into());
    }
    require_uncredentialed_repository(repository)?;
    let selector = crate::repositories::normalize_target_branch_selector(&repository.id, selector)
        .map_err(repository_merge_evidence_error)?;
    require_ref_binding(repository, &selector, source)?;
    if !is_object_id(&source.resolved_ref) {
        return Err(
            Error::InvalidInput("MR source observation has no valid Git object ID".into()).into(),
        );
    }
    let workspace_id = workspace_id.to_owned();
    let worker = worker.clone();
    let repository_id = repository.id.clone();
    let resolved_ref = source.resolved_ref.clone();
    let runtime = native.runtime.clone();
    RemoteWorkerRuntime::run_workdir_on_host(&HostExecutors::shared().host()?, move || {
        resolve_source(
            &runtime,
            &workspace_id,
            &worker,
            &repository_id,
            &selector,
            &resolved_ref,
            &links,
            None,
        )
        .map(|checked| checked.map(|(link, _)| link))
    })
    .await
}

// The remote worker and Workdir detail clients address IDs in URL path segments.
fn safe_runtime_segment(id: &str) -> bool {
    !id.is_empty()
        && !matches!(id, "." | "..")
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~'))
}

fn resolve_source(
    runtime: &RemoteWorkerRuntime,
    workspace_id: &str,
    worker: &RuntimeWorkerRef,
    repository_id: &str,
    selector: &str,
    resolved_ref: &str,
    links: &[(WorkerWorkdirLinkRecord, WorkdirRegistryRecord)],
    complete_plan: Option<Vec<LogicalWorkdirAttachment>>,
) -> ApiResult<
    SourceCheckout<(
        WorkerWorkdirLinkRecord,
        worker_runtime::catalog::WorkingDirectorySummary,
    )>,
> {
    let detail = current_worker(runtime, workspace_id, worker)?;
    if links.is_empty() {
        return Err(conflict(
            "merge_request_source_workdir_missing: current Coder has no attached Workdir",
        ));
    }
    let mut plan = Vec::new();
    let mut candidates = Vec::new();
    for (link, record) in links {
        if link.workspace_id != workspace_id
            || link.worker != *worker
            || link.unlinked_at.is_some()
            || link.connection_id.trim().is_empty()
            || record.workspace_id != workspace_id
            || record.workdir_id != link.workdir_id
        {
            return Err(conflict("merge_request_source_workdir_identity_mismatch"));
        }
        if !matches!(
            &record.source,
            WorkdirRegistrySource::WorkspaceConfig { .. }
        ) {
            plan.push(LogicalWorkdirAttachment {
                alias: workdir::WorkdirAttachmentAlias::new(link.alias.clone())
                    .map_err(|e| Error::InvalidInput(e.to_string()))?,
                working_directory_id: link.workdir_id.clone(),
                capabilities: link.capabilities,
            });
        }
        if matches!(&record.source, WorkdirRegistrySource::Repository { runtime_id, repository_id: id }
            if runtime_id == &worker.runtime_id && id == repository_id)
            && record.materialization_status == "present"
        {
            if link
                .capabilities
                .intersection(WorkdirSessionCapabilities::READ_ONLY)
                != WorkdirSessionCapabilities::READ_ONLY
            {
                return Err(Error::WorkspacePermissionDenied(
                    "MR source requires current readable Workdir authority".into(),
                )
                .into());
            }
            if !safe_runtime_segment(&link.workdir_id) {
                return Err(Error::InvalidInput("invalid Working directory ID".into()).into());
            }
            candidates.push((link, local_matches(&detail, link)));
        }
    }

    let plan = complete_plan.unwrap_or(plan);
    let generation = if candidates.iter().any(|(_, local)| !local) {
        Some(logical_generation(runtime, worker, &plan)?)
    } else {
        None
    };
    let mut selected = None;
    let mut last_diagnostic = None;
    let mut all_checkouts_observed = true;
    for (link, _) in &candidates {
        let reply = runtime.working_directory(&link.workdir_id);
        let observed = reply
            .working_directory
            .filter(|observed| reply.state == InternalWorkerOperationState::Accepted
                && observed.summary.status == WorkingDirectoryStatusKind::Active)
            .ok_or_else(|| conflict("merge_request_source_workdir_unavailable: attached Workdir could not be observed"))?;
        if observed.summary.working_directory_id != link.workdir_id {
            return Err(conflict("merge_request_source_workdir_identity_mismatch"));
        }
        match validate_assigned_workdir_source(
            &observed.summary,
            repository_id,
            selector,
            resolved_ref,
        ) {
            Ok(()) => {
                if selected.replace((*link, observed.summary)).is_some() {
                    return Err(conflict(
                        "merge_request_source_workdir_ambiguous: multiple exact-source connections",
                    ));
                }
            }
            Err(diagnostic) => {
                all_checkouts_observed &= checkout_facts_observed(&observed.summary, repository_id);
                last_diagnostic = Some(diagnostic);
            }
        }
    }

    if candidates.is_empty() {
        return Err(conflict(
            "source_workdir_repository_mismatch: no available connection for this Repository and Runtime",
        ));
    }
    if let Some(generation) = generation {
        if logical_generation(runtime, worker, &plan)? != generation {
            return Err(conflict(
                "merge_request_source_connection_changed: Runtime connection lifetime changed",
            ));
        }
    }
    let after = current_worker(runtime, workspace_id, worker)?;
    if candidates
        .iter()
        .any(|(link, local)| *local && !local_matches(&after, link))
    {
        return Err(conflict(
            "merge_request_source_connection_changed: local attachment changed",
        ));
    }
    if let Some(link) = selected {
        return Ok(Ok((link.0.clone(), link.1)));
    }
    let diagnostic = last_diagnostic.ok_or_else(|| {
        conflict("source_workdir_repository_mismatch: no available connection for this Repository and Runtime")
    })?;
    if !all_checkouts_observed {
        return Err(Error::RuntimeOperationFailed {
            runtime_id: worker.runtime_id.clone(),
            code: diagnostic.code,
            message: diagnostic.message,
        }
        .into());
    }
    Ok(Err(ConfirmedCheckoutRejection {
        runtime_id: worker.runtime_id.clone(),
        diagnostic,
    }))
}

/// A negative business decision needs the same repository and actual checkout
/// facts. A diagnostic string alone also covers missing/unknown observations.
fn checkout_facts_observed(
    checkout: &worker_runtime::catalog::WorkingDirectorySummary,
    repository: &str,
) -> bool {
    checkout.repository_id == repository
        && checkout.observed_at_epoch_seconds.is_some()
        && matches!(checkout.cleanliness.as_deref(), Some("clean" | "dirty"))
        && checkout.current_ref.as_deref().is_some_and(is_object_id)
        && checkout
            .current_selector
            .as_deref()
            .is_some_and(|selector| {
                crate::repositories::normalize_target_branch_selector(repository, selector).is_ok()
            })
}

pub(super) fn publication_request(
    native: &VerifiedWorkerRuntime,
    repository: &ConfiguredRepository,
    binding: &merge_request::PublicationBinding,
    config_digest: String,
) -> ApiResult<worker_runtime::catalog::RepositoryPublicationRequest> {
    require_runtime(native, &binding.workspace_id)?;
    require_uncredentialed_repository(repository)?;
    if binding.worker.runtime_id != native.binding.runtime_id
        || repository.id != binding.repository_id
        || repository.source_fingerprint != binding.repository_source_fingerprint
        || config_digest.is_empty()
    {
        return Err(Error::WorkspacePermissionDenied(
            "Repository publication binding mismatch".into(),
        )
        .into());
    }
    let working = working_directory_request_from_repository(repository, Some(&binding.target));
    Ok(worker_runtime::catalog::RepositoryPublicationRequest {
        binding: mr_publication::runtime_binding(binding)?,
        repository: working.repository,
        materialization: RepositoryMaterializationContext {
            workspace_id: binding.workspace_id.clone(),
            runtime_id: binding.worker.runtime_id.clone(),
            operation_id: binding.operation_id.clone(),
            config_projection_digest: config_digest,
            ssh: None,
        },
    })
}

pub(super) async fn dispatch_publication(
    native: &VerifiedWorkerRuntime,
    request: worker_runtime::catalog::RepositoryPublicationRequest,
) -> std::result::Result<(), &'static str> {
    let runtime = native.runtime.clone();
    let expected = request.binding.clone();
    let host = HostExecutors::shared()
        .host()
        .map_err(|_| "Not dispatched: Runtime executor unavailable")?;
    let result: ApiResult<_> = RemoteWorkerRuntime::run_workdir_on_host(&host, move || {
        Ok(mr_publication::confirm(
            &expected,
            runtime.publish_repository_source(request),
        ))
    })
    .await;
    result.map_err(|_| "Publication unknown: executor response unavailable")?
}

pub(super) async fn observe_publication(
    native: VerifiedWorkerRuntime,
    input: crate::worker_source::CatalogPublicationObservation,
) -> std::result::Result<
    crate::worker_source::CatalogPublicationEvidence,
    crate::worker_source::CatalogPublicationNoDispatch,
> {
    use crate::worker_source::{
        CatalogPublicationEvidence, CatalogPublicationNoDispatch as Failure,
    };
    let ws = &input.workspace_id;
    require_runtime(&native, ws).map_err(|_| Failure::AuthorityUnavailable)?;
    if input.worker.runtime_id != native.binding.runtime_id
        || !safe_runtime_segment(&input.worker.worker_id)
    {
        return Err(Failure::AuthorityUnavailable);
    }
    let repository = super::catalog_mr_routes::configured_repository(input.repository);
    let source = observe_published_source_ref(
        &native,
        ws,
        &repository,
        &input.source_selector,
        &input.config_digest,
    )
    .await
    .map_err(|e| {
        Failure::Provider(mr_publication::observation_problem(
            e,
            "Not dispatched: source observation unavailable",
        ))
    })?;
    if source.resolved_ref != input.approved_source {
        // The Runtime reply already passed the ref and Repository binding
        // checks. Return it for fenced recording without admitting dispatch.
        return Ok(CatalogPublicationEvidence::source_moved(source));
    }
    let runtime = native.runtime.clone();
    let workspace = ws.clone();
    let repository_id = repository.id.clone();
    let host = HostExecutors::shared()
        .host()
        .map_err(|_| Failure::ValidationUnavailable)?;
    let (link, checkout) = RemoteWorkerRuntime::run_workdir_on_host(&host, move || {
        resolve_source(
            &runtime,
            &workspace,
            &input.worker,
            &repository_id,
            &input.source_selector,
            &input.approved_source,
            &input.workdirs,
            Some(input.logical_attachments),
        )
    })
    .await
    .and_then(|checked| checked.map_err(|mismatch| mismatch.into_error().into()))
    .map_err(|e| Failure::Provider(mr_publication::workdir_problem(e)))?;
    let target = observe_published_ref(
        &native,
        ws,
        &repository,
        &input.target,
        &input.config_digest,
        None,
    )
    .await
    .map_err(|e| {
        Failure::Provider(mr_publication::observation_problem(
            e,
            "Not dispatched: target observation unavailable",
        ))
    })?;
    Ok(CatalogPublicationEvidence::with_checkout(
        source, target, link, checkout,
    ))
}
