//! Only submission of a saved approval dispatches publication. Neither
//! attention comments nor a later branch read establish the original effect.
use super::*;
use merge_request::{MergeRequestError, MergeRequestStore, PublicationBinding};
use server_api::ReviewPublicationState;
use worker_runtime::catalog::{
    RepositoryPublicationBinding, RepositoryPublicationOutcome, RepositoryPublicationRequest,
    RepositoryPublicationResult,
};

pub(in crate::server) fn runtime_binding(
    b: &PublicationBinding,
) -> ApiResult<RepositoryPublicationBinding> {
    Ok(RepositoryPublicationBinding {
        workspace_id: b.workspace_id.clone(),
        merge_request_id: b.merge_request_id.clone(),
        operation_id: b.operation_id.clone(),
        repository_id: b.repository_id.clone(),
        repository_source_fingerprint: b.repository_source_fingerprint.clone(),
        target: b.target.clone(),
        source: b.source.clone(),
        approval_event_id: b.approval_event_id.clone(),
        owner_operation_id: b.owner_operation_id.clone(),
        worker: RuntimeWorkerRef::new(&b.worker.runtime_id, &b.worker.worker_id),
        working_directory_id: b.working_directory_id.clone(),
        connection_id: b.connection_id.clone(),
        alias: workdir::WorkdirAttachmentAlias::new(b.alias.clone())
            .map_err(|e| Error::InvalidInput(e.to_string()))?,
        target_before: b.target_before.clone(),
    })
}

fn request(
    api: &WorkspaceApi,
    binding: &PublicationBinding,
) -> ApiResult<RepositoryPublicationRequest> {
    let repository = api.require_configured_workspace_repository(&binding.repository_id)?;
    if repository.source_fingerprint != binding.repository_source_fingerprint {
        return Err(Error::WorkspacePermissionDenied(
            "publication Repository source changed".into(),
        )
        .into());
    }
    let projection = active_repository_access_projection(api, api.workspace_id())?;
    let mut request = working_directory_request_from_repository(&repository, Some(&binding.target));
    authorize_repository_materialization(
        api,
        &binding.worker.runtime_id,
        &binding.operation_id,
        &projection,
        &mut request,
    )?;
    Ok(RepositoryPublicationRequest {
        binding: runtime_binding(binding)?,
        repository: request.repository,
        materialization: request.materialization.ok_or_else(|| {
            Error::WorkspacePermissionDenied("publication Repository authority unavailable".into())
        })?,
    })
}

fn authorize_dispatch(api: &WorkspaceApi, b: &PublicationBinding) -> ApiResult<()> {
    let worker = RuntimeWorkerRef::new(&b.worker.runtime_id, &b.worker.worker_id);
    require_mr_operation(api, &worker, &b.merge_request_id, "merge_request.publish")?;
    let live = api
        .store
        .list_worker_workdir_links(api.workspace_id(), &worker)?
        .into_iter()
        .find(|l| {
            l.unlinked_at.is_none()
                && l.workdir_id == b.working_directory_id
                && l.alias == b.alias
                && l.connection_id == b.connection_id
        })
        .ok_or_else(|| {
            Error::WorkspacePermissionDenied("publication Workdir connection changed".into())
        })?;
    let record = api
        .store
        .get_workdir_registry(api.workspace_id(), &b.working_directory_id)?
        .ok_or_else(|| {
            Error::WorkspacePermissionDenied("publication Workdir is unavailable".into())
        })?;
    if !matches!(&record.source, WorkdirRegistrySource::Repository { runtime_id, repository_id } if runtime_id == &worker.runtime_id && repository_id == &b.repository_id)
    {
        return Err(Error::WorkspacePermissionDenied(
            "publication Workdir Repository mismatch".into(),
        )
        .into());
    }
    let capabilities = live
        .capabilities
        .intersection(workdir_source_capabilities(api, &record)?);
    if capabilities.intersection(workdir::WorkdirSessionCapabilities::COMMAND_ONLY)
        != workdir::WorkdirSessionCapabilities::COMMAND_ONLY
    {
        return Err(Error::WorkspacePermissionDenied(
            "publication requires command-capable Workdir".into(),
        )
        .into());
    }
    for operation in ["bash.execute", "filesystem.read", "filesystem.write"] {
        subject_authorization::authorize_scope(
            api,
            &worker,
            &server_api::authorization::OperationAuthorizationRequest {
                operation: operation.into(),
                resource: server_api::authorization::PermissionResource::Workdir {
                    working_directory_id: b.working_directory_id.clone(),
                    path: ".".into(),
                    recursive: true,
                },
            },
        )?
        .ok_or_else(|| {
            Error::WorkspacePermissionDenied(
                "publication requires explicit Workdir authority".into(),
            )
        })?;
    }
    Ok(())
}

// Keep the same Subject -> registry -> Host lock order as service authority.
// Nested checks must not use the ordinary owners: another thread can hold their
// mutexes while waiting for our native writer. Independent query-only owners
// read current authority under these reservations; they cache no verdicts.
pub(super) fn with_validation_authority<T>(
    api: &WorkspaceApi,
    validate: impl FnOnce(&WorkspaceApi) -> ApiResult<T>,
) -> ApiResult<T> {
    let feature = api
        .feature_storage
        .open(&api.subjektiv_registration)
        .map_err(Error::from)?;
    feature.try_transaction::<_, Error>(|_| {
        let registry = api
            .permission_registry
            .read()
            .map_err(|_| Error::Config("current Feature declarations unavailable".into()))?;
        let catalog = Arc::new(api.config_store.transaction_query_reader()?);
        let subjects = crate::subjektiv::SubjektivStore::from_database(feature.query_reader()?)
            .map_err(subjektiv_store_error)?;
        let mut authority = api.clone();
        authority.store = catalog.clone();
        authority.config_store = catalog;
        authority.subject_authority_store = Some(subjects);
        authority.permission_registry = Arc::new(RwLock::new(registry.clone()));
        let result = validate(&authority);
        drop(registry);
        Ok(result)
    })?
}

/// Preserve Account-root completion without a Subject provider dependency.
/// This only selects reservation owners; admission must still recheck current
/// authority inside the completion writer, including on replay.
pub(super) fn with_completion_authority<T>(
    api: &WorkspaceApi,
    worker: &RuntimeWorkerRef,
    complete: impl FnOnce(&WorkspaceApi) -> ApiResult<T>,
) -> ApiResult<T> {
    if subject_authorization::has_subject_authority(api, worker)? {
        with_validation_authority(api, complete)
    } else {
        complete(api)
    }
}

// Keep reasons local and closed: raw Runtime and storage errors can contain
// credentials, internal paths or details about inaccessible resources.
pub(in crate::server) fn workdir_problem(error: ApiError) -> &'static str {
    match error.error {
        Error::RuntimeOperationFailed { code, .. } => match code.as_str() {
            "source_workdir_dirty" => "Not dispatched: source Workdir not confirmed clean",
            "source_workdir_ref_mismatch" => {
                "Not dispatched: source Workdir selector or HEAD mismatch"
            }
            "source_workdir_repository_mismatch" => {
                "Not dispatched: source Workdir repository mismatch"
            }
            _ => "Not dispatched: Workdir observation unavailable",
        },
        Error::MergeRequest(MergeRequestError::Conflict(reason)) => {
            match reason.split(':').next() {
                Some(
                    "merge_request_source_workdir_missing" | "source_workdir_repository_mismatch",
                ) => "Not dispatched: no usable source connection",
                Some("merge_request_source_connection_busy") => {
                    "Not dispatched: Workdir connection busy"
                }
                Some("merge_request_source_connection_changed") => {
                    "Not dispatched: Workdir connection changed"
                }
                Some("merge_request_source_connection_unconfirmed") => {
                    "Not dispatched: Workdir connection unconfirmed"
                }
                Some("merge_request_source_workdir_ambiguous") => {
                    "Not dispatched: ambiguous source Workdir"
                }
                Some("merge_request_source_workdir_identity_mismatch") => {
                    "Not dispatched: Workdir identity mismatch"
                }
                Some("merge_request_source_workdir_unavailable") => {
                    "Not dispatched: Workdir observation unavailable"
                }
                _ => "Not dispatched: Workdir unavailable",
            }
        }
        _ => "Not dispatched: Workdir unavailable",
    }
}

pub(in crate::server) fn observation_problem(
    error: ApiError,
    fallback: &'static str,
) -> &'static str {
    let Error::RuntimeOperationFailed { code, .. } = error.error else {
        return fallback;
    };
    match code.as_str() {
        "source_ref_not_found" => {
            "Not dispatched: provider did not return the requested source ref"
        }
        "repository_ref_not_found" => {
            "Not dispatched: provider did not return the requested target ref"
        }
        "source_ref_selector_invalid" => "Not dispatched: invalid source selector",
        "repository_ref_selector_invalid" => "Not dispatched: invalid target selector",
        "source_ref_provider_unavailable" => "Not dispatched: source provider unavailable",
        "repository_ref_provider_unavailable" | "repository_access_provider_unavailable" => {
            "Not dispatched: target provider unavailable"
        }
        "source_ref_provider_timeout" => "Not dispatched: source observation timed out",
        "repository_ref_provider_timeout" => "Not dispatched: target observation timed out",
        "source_ref_provider_auth_failed" => "Not dispatched: source authentication failed",
        "repository_ref_provider_auth_failed" => "Not dispatched: target authentication failed",
        "source_ref_response_invalid" => "Not dispatched: invalid source observation",
        "repository_ref_response_invalid" => "Not dispatched: invalid target observation",
        "source_ref_credential_expired" | "repository_access_credential_expired" => {
            "Not dispatched: repository credential expired"
        }
        "source_ref_credential_unavailable" | "repository_access_credential_unavailable" => {
            "Not dispatched: repository credential unavailable"
        }
        "source_ref_credential_invalid" | "repository_access_credential_invalid" => {
            "Not dispatched: invalid repository credential"
        }
        "source_ref_credential_unauthorized" | "repository_access_credential_unauthorized" => {
            "Not dispatched: repository credential not authorized"
        }
        "working_directory_repository_agent_failed" => {
            "Not dispatched: SSH agent preparation failed"
        }
        "working_directory_repository_agent_unavailable" => "Not dispatched: SSH agent unavailable",
        "working_directory_repository_access_setup_failed" => {
            "Not dispatched: repository access preparation failed"
        }
        "working_directory_repository_access_expired" => "Not dispatched: SSH access expired",
        "working_directory_repository_access_binding_mismatch" => {
            "Not dispatched: repository access binding mismatch"
        }
        "working_directory_repository_access_unavailable" => {
            "Not dispatched: repository access unavailable"
        }
        "working_directory_repository_access_denied" => "Not dispatched: repository access denied",
        "working_directory_repository_host_trust_failed" => {
            "Not dispatched: repository host trust check failed"
        }
        "working_directory_repository_authentication_failed" => {
            "Not dispatched: repository authentication failed"
        }
        "working_directory_repository_connection_failed" => {
            "Not dispatched: repository connection failed"
        }
        "working_directory_repository_limit_exceeded" => {
            "Not dispatched: Runtime object or storage limit exceeded"
        }
        "working_directory_remote_repository_access_required" => {
            "Not dispatched: repository access required"
        }
        "working_directory_remote_repository_host_trust_mismatch" => {
            "Not dispatched: repository host trust mismatch"
        }
        "working_directory_repository_materialization_authority_invalid" => {
            "Not dispatched: invalid repository materialization authority"
        }
        "working_directory_repository_materialization_authority_required" => {
            "Not dispatched: repository materialization authority required"
        }
        _ => fallback,
    }
}

fn publish(
    api: &WorkspaceApi,
    store: &MergeRequestStore,
    mr_id: &str,
    operation_id: String,
    approval_event_id: &str,
) -> std::result::Result<ReviewPublicationState, &'static str> {
    let _publication = PublicationUse::for_mr(api.workspace_id(), mr_id)
        .map_err(|_| "Not dispatched: MR is busy")?;
    let mr = store
        .get_by_id(api.workspace_id(), mr_id)
        .map_err(|_| "Not dispatched: approval reread failed")?;
    if !matches!(
        mr.state,
        merge_request::MergeRequestState::Integration { .. }
    ) {
        return Ok(ReviewPublicationState::NotRequested);
    }
    let (owner, worker) = current_mr_worker(store, api.workspace_id(), mr_id)
        .map_err(|_| "Not dispatched: authority unavailable")?;
    require_mr_operation(api, &worker, mr_id, "merge_request.publish")
        .map_err(|_| "Not dispatched: authority unavailable")?;
    let approval = mr
        .thread
        .iter()
        .find_map(|event| match event {
            merge_request::MergeRequestThreadEvent::Review(review)
                if review.event_id == approval_event_id =>
            {
                Some(review)
            }
            _ => None,
        })
        .ok_or("Not dispatched: approval or MR conflict")?;
    let selector = mr
        .selector_from
        .as_deref()
        .ok_or("Not dispatched: source observation unavailable")?;
    let observed = observe_published_source_ref(
        api,
        api.workspace_id(),
        &worker.runtime_id,
        &mr.repository_id,
        selector,
    )
    .map_err(|error| {
        observation_problem(error, "Not dispatched: source observation unavailable")
    })?;
    if observed.resolved_ref != approval.subject_ref {
        return Err("Not dispatched: source changed");
    }
    let source_workdir = mr_source::resolve(
        api,
        &worker,
        &mr.repository_id,
        selector,
        &approval.subject_ref,
    )
    .map_err(workdir_problem)?;
    let link = source_workdir.link.clone();
    let target = observe_published_merge_ref(
        api,
        api.workspace_id(),
        &worker.runtime_id,
        &mr.repository_id,
        &mr.selector_to,
    )
    .map_err(|error| {
        observation_problem(error, "Not dispatched: target observation unavailable")
    })?;
    if target.source_fingerprint != observed.source_fingerprint {
        return Err("Not dispatched: repository mismatch");
    }
    let binding = PublicationBinding {
        workspace_id: api.workspace_id().into(),
        merge_request_id: mr_id.into(),
        operation_id,
        repository_id: mr.repository_id.clone(),
        repository_source_fingerprint: observed.source_fingerprint,
        target: target.selector,
        source: approval.subject_ref.clone(),
        approval_event_id: approval.event_id.clone(),
        owner_operation_id: owner.operation_id,
        worker: merge_request::WorkerIdentity {
            runtime_id: worker.runtime_id.clone(),
            worker_id: worker.worker_id.clone(),
        },
        working_directory_id: link.workdir_id,
        connection_id: link.connection_id,
        alias: link.alias,
        target_before: target.resolved_ref,
    };
    let runtime_request =
        request(api, &binding).map_err(|_| "Not dispatched: publication validation unavailable")?;
    let _target =
        PublicationUse::for_target(api.workspace_id(), &binding.repository_id, &binding.target)
            .map_err(|_| "Not dispatched: target lock unavailable")?;
    let digest = with_validation_authority(api, |authority| {
        store
            .validate_publication(&binding, |_| {
                authorize_dispatch(authority, &binding).map_err(|_| {
                    MergeRequestError::Unauthorized("publication authority unavailable".into())
                })
            })
            .map_err(Error::from)
            .map_err(Into::into)
    })
    .map_err(|failure| match failure.error {
        Error::WorkspacePermissionDenied(_)
        | Error::MergeRequest(MergeRequestError::Unauthorized(_)) => {
            "Not dispatched: authority unavailable"
        }
        Error::MergeRequest(MergeRequestError::Conflict(_) | MergeRequestError::NotReady(_)) => {
            "Not dispatched: approval or MR conflict"
        }
        _ => "Not dispatched: publication validation unavailable",
    })?;
    let expected = runtime_request.binding.clone();
    let result = api
        .runtime
        .publish_repository_source(&worker.runtime_id, runtime_request);
    confirm(&expected, result)?;
    // No diagnostic write or reread may gate or mask the canonical merge event.
    let event = store
        .record_confirmed_publication(&binding, &digest, Utc::now())
        .map_err(|error| match error {
            MergeRequestError::Conflict(_) | MergeRequestError::NotReady(_) => {
                "Target confirmed at approved source; merge recording conflict"
            }
            _ => "Target confirmed at approved source; merge recording failed",
        })?;
    Ok(ReviewPublicationState::Completed {
        merge_event_id: event.event_id,
    })
}

pub(in crate::server) fn confirm(
    expected: &RepositoryPublicationBinding,
    result: std::result::Result<
        RepositoryPublicationResult,
        crate::hosts::PublicationDispatchError,
    >,
) -> std::result::Result<(), &'static str> {
    use crate::hosts::PublicationDispatchError as Failure;
    let result = result.map_err(|error| match error {
        Failure::RuntimeUnavailable => "Not dispatched: Runtime unavailable",
        Failure::PreparationFailed => "Not dispatched: publication request preparation failed",
        Failure::AuthorizationFailed => "Not dispatched: Runtime authorization failed",
        Failure::BindingMismatch => "Publication unknown: response binding mismatch",
        Failure::ResponseUnavailable => "Publication unknown: response unavailable",
    })?;
    if result.binding != *expected {
        return Err("Publication unknown: response binding mismatch");
    }
    match result.outcome {
        RepositoryPublicationOutcome::Published { target_after, .. }
            if target_after == expected.source =>
        {
            Ok(())
        }
        RepositoryPublicationOutcome::Published { .. } => {
            Err("Publication unknown: target mismatch")
        }
        // Runtime reasons are free text, not safe to relay verbatim.
        RepositoryPublicationOutcome::NotPublished { reason } => Err(match reason.as_str() {
            "Git rejected the exact publication ref" => {
                "Not published: Git rejected the exact publication ref"
            }
            "publication is not a fast-forward from expected target" => {
                "Not published: fast-forward from expected target not established"
            }
            "publication target changed from expected before" => {
                "Not published: target changed before push"
            }
            "publication source HEAD changed from approved fixed commit" => {
                "Not published: source HEAD changed"
            }
            "publication source Workdir is not clean" => {
                "Not published: source Workdir is not clean"
            }
            "Current Repository credentials could not be resolved" => {
                "Not published: repository credential resolution failed"
            }
            "Publication preflight or required Worker/Workdir resource unavailable" => {
                "Not published: preflight or required Worker/Workdir resource unavailable"
            }
            "publication requires current Repository write access" => {
                "Not published: current repository write access required"
            }
            "publication Workdir materialization does not match Repository" => {
                "Not published: Workdir materialization mismatch"
            }
            "publication Git directory unavailable" => "Not published: Git directory unavailable",
            "publication Git directory differs from materialized checkout" => {
                "Not published: Git directory mismatch"
            }
            "publication Git root differs from materialized checkout" => {
                "Not published: Git root mismatch"
            }
            "publication target observation invalid" => "Not published: invalid target observation",
            "Repository provider did not return the requested ref" => {
                "Not published: provider did not return the requested ref"
            }
            "Repository provider operation failed" => "Not published: provider operation failed",
            "Repository provider rejected the operation-scoped authentication" => {
                "Not published: provider rejected authentication"
            }
            "Repository provider operation exceeded the Runtime time limit" => {
                "Not published: provider operation timed out"
            }
            "Repository provider operation could not be started" => {
                "Not published: provider operation could not start"
            }
            "Repository provider response could not be captured"
            | "Repository provider diagnostic could not be captured"
            | "Repository provider operation status could not be observed" => {
                "Not published: provider observation unavailable"
            }
            "Repository provider returned a non-UTF-8 ref observation" => {
                "Not published: invalid provider ref response"
            }
            "Git Repository exceeds Runtime object or storage limits" => {
                "Not published: Runtime object or storage limit exceeded"
            }
            "operation-scoped SSH credential and host-trust authority has expired" => {
                "Not published: SSH access expired"
            }
            "operation-scoped SSH credential or host-trust authority is invalid" => {
                "Not published: invalid SSH access"
            }
            "operation-scoped Repository access could not be prepared" => {
                "Not published: repository access preparation failed"
            }
            "Publication requires Repository write access" => {
                "Not published: current repository write access required"
            }
            "Repository SSH access authority does not match the requested Repository source"
            | "SSH Repository source does not match the operation-scoped host-trust authority" => {
                "Not published: repository access binding mismatch"
            }
            "A filesystem resource is busy or changed during removal. Release the resource and retry." => {
                "Not published: Workdir resource busy or changed"
            }
            "working directory working_directory is not active"
            | "working directory working_directory was not found"
            | "working directory working_directory record is invalid; backend-private path details were omitted" => {
                "Not published: Workdir binding unavailable"
            }
            "Runtime-managed Repository SSH agent could not be created" => {
                "Not published: SSH agent creation failed"
            }
            "Runtime-managed Repository SSH agent could not be started" => {
                "Not published: SSH agent startup failed"
            }
            "Runtime-managed Repository SSH agent is unavailable" => {
                "Not published: SSH agent unavailable"
            }
            "Runtime-managed Repository SSH agent rejected credential material" => {
                "Not published: SSH agent rejected credentials"
            }
            "Repository SSH access URI is invalid" => "Not published: invalid SSH access URI",
            "Repository SSH broker could not be prepared" => {
                "Not published: SSH broker preparation failed"
            }
            "Repository SSH broker client could not be resolved" => {
                "Not published: SSH broker client unavailable"
            }
            _ => "Not published: Runtime declined publication",
        }),
        RepositoryPublicationOutcome::Unknown {} => {
            Err("Publication unknown: provider could not confirm the outcome")
        }
    }
}

pub(super) fn advance(
    api: &WorkspaceApi,
    store: &MergeRequestStore,
    mr_id: &str,
    approval: &str,
) -> ReviewPublicationState {
    let operation = format!("mr-publication-{}", Uuid::now_v7());
    let reason = match publish(api, store, mr_id, operation.clone(), approval) {
        Ok(state) => return state,
        Err(reason) => reason,
    };
    let diagnostic = format!(
        "Automatic Git publication did not complete with confirmed MR evidence. Operation {operation}, approval {approval}: {reason}. Check ShowMergeRequest and provider evidence; do not repush or reapprove to check the outcome."
    );
    let comment_confirmed = store
        .record_publication_problem(api.workspace_id(), mr_id, &diagnostic, Utc::now())
        .is_ok();
    ReviewPublicationState::Unconfirmed {
        diagnostic,
        comment_confirmed,
    }
}

/// Manual recovery records only a provider-confirmed result. It deliberately does
/// not use Workdir commands, publication dispatch, or the old Subject-only gate.
pub(super) fn complete(
    api: &WorkspaceApi,
    worker: &RuntimeWorkerRef,
    mr_id: &str,
    request: server_api::CompleteMergeRequestRequest,
) -> ApiResult<merge_request::MergeEvent> {
    for value in [
        &request.operation_id,
        &request.expected_owner_operation_id,
        &request.approval_event_id,
        &request.expected_source_ref,
    ] {
        if value.trim().is_empty() || value.len() > 200 || value.chars().any(char::is_control) {
            return Err(Error::InvalidInput(
                "completion expectations must be nonempty, bounded identifiers".into(),
            )
            .into());
        }
    }
    require_mr_operation(api, worker, mr_id, "merge_request.complete")?;
    require_mr_operation(api, worker, mr_id, "merge_request.read")?;
    let store = merge_request_store(api, api.workspace_id())?;
    let mr = store.get_by_id(api.workspace_id(), mr_id)?;
    // Check ownership before any provider access as well as under the writer lock.
    let (owner, assigned) = current_mr_worker(&store, api.workspace_id(), mr_id)?;
    if assigned != *worker || owner.operation_id != request.expected_owner_operation_id {
        return Err(
            Error::WorkspacePermissionDenied("completion MR ownership changed".into()).into(),
        );
    }
    let approval = mr
        .thread
        .iter()
        .find_map(|event| match event {
            merge_request::MergeRequestThreadEvent::Review(review)
                if review.event_id == request.approval_event_id =>
            {
                Some(review)
            }
            _ => None,
        })
        .ok_or_else(|| {
            Error::InvalidInput("completion approval was not found on this MR".into())
        })?;
    let replay = mr.thread.iter().find_map(|event| match event {
        merge_request::MergeRequestThreadEvent::Merge(event)
            if event.operation_id == request.operation_id =>
        {
            Some(event)
        }
        _ => None,
    });
    let (target_before, target_after) = if let Some(event) = replay {
        (
            event.target_ref_before.clone(),
            event.target_ref_after.clone(),
        )
    } else {
        if !matches!(
            mr.state,
            merge_request::MergeRequestState::Integration { .. }
        ) {
            return Err(merge_request::MergeRequestError::NotReady(
                "MR is not in integration".into(),
            )
            .into());
        }
        let selector = mr
            .selector_from
            .as_deref()
            .ok_or_else(|| Error::InvalidInput("MR source requires repair".into()))?;
        let source = observe_published_source_ref(
            api,
            api.workspace_id(),
            &worker.runtime_id,
            &mr.repository_id,
            selector,
        )?;
        let target = observe_published_ref_with_ancestor(
            api,
            api.workspace_id(),
            &worker.runtime_id,
            &mr.repository_id,
            &mr.selector_to,
            Some(&request.expected_source_ref),
        )?;
        if source.resolved_ref != request.expected_source_ref
            || target.contained_commit.as_deref() != Some(request.expected_source_ref.as_str())
            || target.repository_id != mr.repository_id
            || source.source_fingerprint != target.source_fingerprint
        {
            return Err(merge_request::MergeRequestError::NotReady(
                "provider did not confirm that the MR target contains the approved source".into(),
            )
            .into());
        }
        (target.resolved_ref.clone(), target.resolved_ref)
    };
    // Provider observations stay outside authority reservations. Subject-backed
    // admission uses independent readers under reservations through MR commit;
    // every path rechecks current policy and ownership, including exact replay.
    let result = with_completion_authority(api, worker, |authority| {
        let admit = |conn: &rusqlite::Connection, current: &merge_request::MergeRequest| {
            require_mr_operation(authority, worker, mr_id, "merge_request.complete")
                .and_then(|_| require_mr_operation(authority, worker, mr_id, "merge_request.read"))
                .map_err(|e| merge_request::MergeRequestError::Unauthorized(e.error.to_string()))?;
            if !current.current_worker().is_some_and(|owner| {
                owner.operation_id == request.expected_owner_operation_id
                    && owner.worker.as_ref().is_some_and(|w| {
                        w.runtime_id == worker.runtime_id && w.worker_id == worker.worker_id
                    })
            }) {
                return Err(merge_request::MergeRequestError::Unauthorized(
                    "completion requires the current MR Worker and observed ownership operation"
                        .into(),
                ));
            }
            if !current.state.is_completed() {
                validate_completion_source(conn, current, &request.expected_source_ref)?;
            }
            Ok(())
        };
        store
            .record_verified_completion(
                &merge_request::ConfirmedMergeRequestPublication {
                    workspace_id: api.workspace_id().into(),
                    merge_request_id: mr_id.into(),
                    operation_id: request.operation_id.clone(),
                    repository_id: mr.repository_id.clone(),
                    target: mr.selector_to.clone(),
                    source: request.expected_source_ref.clone(),
                    approval_event_id: request.approval_event_id.clone(),
                    owner_operation_id: request.expected_owner_operation_id.clone(),
                    worker: merge_request::WorkerIdentity {
                        runtime_id: worker.runtime_id.clone(),
                        worker_id: worker.worker_id.clone(),
                    },
                    target_before,
                    target_after,
                },
                &approval.ticket_content_digest,
                Utc::now(),
                admit,
            )
            .map_err(Error::from)
            .map_err(Into::into)
    });
    result
}

// The provider and SQLite cannot commit together. Fence newer source evidence
// already known to Backend under the same writer transaction as completion.
pub(super) fn validate_completion_source(
    conn: &rusqlite::Connection,
    mr: &merge_request::MergeRequest,
    expected: &str,
) -> std::result::Result<(), merge_request::MergeRequestError> {
    use rusqlite::OptionalExtension;
    let current: Option<String> = conn.query_row(
        "SELECT subject_ref FROM merge_request_source_observations WHERE workspace_id=?1 AND merge_request_id=?2 ORDER BY sequence DESC LIMIT 1",
        rusqlite::params![mr.workspace_id, mr.merge_request_id],
        |row| row.get(0),
    ).optional()?;
    if current.as_deref() != Some(expected) {
        return Err(merge_request::MergeRequestError::NotReady(
            "MR source evidence changed during completion verification".into(),
        ));
    }
    Ok(())
}

// A guard exists only while the attempt runs; response loss never retains it.
// Normal non-force Git updates also protect against external publishers.
#[derive(Clone, PartialEq, Eq, Hash)]
enum PublicationResource {
    MergeRequest(String, String),
    Target(String, String, String),
}

pub(in crate::server) struct PublicationUse(PublicationResource);
static IN_USE: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashSet<PublicationResource>>,
> = std::sync::LazyLock::new(Default::default);

impl PublicationUse {
    pub(in crate::server) fn for_mr(workspace: &str, id: &str) -> Result<Self> {
        Self::acquire(
            PublicationResource::MergeRequest(workspace.into(), id.into()),
            "Publication or cancellation is in progress for this Merge Request",
        )
    }

    pub(in crate::server) fn for_target(
        workspace: &str,
        repository: &str,
        target: &str,
    ) -> Result<Self> {
        Self::acquire(
            PublicationResource::Target(workspace.into(), repository.into(), target.into()),
            "another publication is currently using this Repository target; inspect the current MR and remote before retrying",
        )
    }

    fn acquire(key: PublicationResource, conflict: &str) -> Result<Self> {
        let mut resources = IN_USE
            .lock()
            .map_err(|_| Error::InvalidInput("publication safety lock unavailable".into()))?;
        if !resources.insert(key.clone()) {
            return Err(MergeRequestError::Conflict(conflict.into()).into());
        }
        Ok(Self(key))
    }
}
impl Drop for PublicationUse {
    fn drop(&mut self) {
        if let Ok(mut resources) = IN_USE.lock() {
            resources.remove(&self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn missing_ref_reply_is_distinct_from_unavailability_without_disclosing_unknown_details() {
        for (code, expected) in [
            (
                "working_directory_repository_agent_failed",
                "Not dispatched: SSH agent preparation failed",
            ),
            (
                "working_directory_repository_agent_unavailable",
                "Not dispatched: SSH agent unavailable",
            ),
            (
                "working_directory_repository_access_setup_failed",
                "Not dispatched: repository access preparation failed",
            ),
            (
                "working_directory_repository_access_expired",
                "Not dispatched: SSH access expired",
            ),
            (
                "working_directory_repository_agent_failed:private",
                "unconfirmed",
            ),
            (
                "source_ref_not_found",
                "Not dispatched: provider did not return the requested source ref",
            ),
            (
                "repository_ref_not_found",
                "Not dispatched: provider did not return the requested target ref",
            ),
            (
                "source_ref_provider_unavailable",
                "Not dispatched: source provider unavailable",
            ),
            (
                "repository_ref_provider_unavailable",
                "Not dispatched: target provider unavailable",
            ),
            ("repository_ref_not_found:private", "unconfirmed"),
        ] {
            let error = Error::RuntimeOperationFailed {
                runtime_id: "private".into(),
                code: code.into(),
                message: "private".into(),
            };
            assert_eq!(observation_problem(error.into(), "unconfirmed"), expected);
        }
    }

    #[test]
    fn unavailable_workdir_does_not_disclose_unrecognized_codes_or_messages() {
        for code in [
            "merge_request_source_workdir_missing",
            "source_workdir_repository_mismatch",
        ] {
            let conflict = MergeRequestError::Conflict(format!("{code}: private"));
            assert_eq!(
                workdir_problem(conflict.into()),
                "Not dispatched: no usable source connection"
            );
        }
        let unknown = MergeRequestError::Conflict("private".into());
        assert_eq!(
            workdir_problem(unknown.into()),
            "Not dispatched: Workdir unavailable"
        );
        let error = Error::RuntimeOperationFailed {
            runtime_id: "private".into(),
            code: "source_workdir_dirty-private".into(),
            message: "private".into(),
        };
        assert_eq!(
            workdir_problem(error.into()),
            "Not dispatched: Workdir observation unavailable"
        );
        assert_eq!(
            workdir_problem(Error::WorkspacePermissionDenied("private".into()).into()),
            "Not dispatched: Workdir unavailable"
        );
    }

    #[test]
    fn lost_reply_wrong_binding_and_wrong_target_never_confirm_the_publication() {
        let binding = RepositoryPublicationBinding {
            workspace_id: "W".into(),
            merge_request_id: "MR".into(),
            operation_id: "attempt".into(),
            repository_id: "R".into(),
            repository_source_fingerprint: "private".into(),
            target: "refs/heads/main".into(),
            source: "approved".into(),
            approval_event_id: "approval".into(),
            owner_operation_id: "owner".into(),
            worker: RuntimeWorkerRef::new("runtime", "worker"),
            working_directory_id: "workdir".into(),
            connection_id: "private".into(),
            alias: workdir::WorkdirAttachmentAlias::new("source").unwrap(),
            target_before: "base".into(),
        };
        let reply = |target: &str| RepositoryPublicationResult {
            binding: binding.clone(),
            outcome: RepositoryPublicationOutcome::Published {
                target_after: target.into(),
                observed_at_epoch_seconds: 42,
            },
        };
        for (reason, expected) in [
            (
                "Runtime-managed Repository SSH agent could not be created",
                "Not published: SSH agent creation failed",
            ),
            (
                "Runtime-managed Repository SSH agent could not be started",
                "Not published: SSH agent startup failed",
            ),
            (
                "Runtime-managed Repository SSH agent is unavailable",
                "Not published: SSH agent unavailable",
            ),
            (
                "Runtime-managed Repository SSH agent rejected credential material",
                "Not published: SSH agent rejected credentials",
            ),
            (
                "Runtime-managed Repository SSH agent could not be started: private",
                "Not published: Runtime declined publication",
            ),
            (
                "Git Repository exceeds Runtime object or storage limits",
                "Not published: Runtime object or storage limit exceeded",
            ),
            (
                "operation-scoped SSH credential and host-trust authority has expired",
                "Not published: SSH access expired",
            ),
            (
                "operation-scoped SSH credential or host-trust authority is invalid",
                "Not published: invalid SSH access",
            ),
            (
                "operation-scoped Repository access could not be prepared",
                "Not published: repository access preparation failed",
            ),
            (
                "operation-scoped Repository access could not be prepared: private",
                "Not published: Runtime declined publication",
            ),
            (
                "Repository provider did not return the requested ref",
                "Not published: provider did not return the requested ref",
            ),
            (
                "Repository provider operation failed",
                "Not published: provider operation failed",
            ),
            (
                "Repository provider did not return the requested ref: private",
                "Not published: Runtime declined publication",
            ),
            (
                "Current Repository credentials could not be resolved",
                "Not published: repository credential resolution failed",
            ),
            (
                "Publication preflight or required Worker/Workdir resource unavailable",
                "Not published: preflight or required Worker/Workdir resource unavailable",
            ),
            (
                "publication requires current Repository write access",
                "Not published: current repository write access required",
            ),
            (
                "publication is not a fast-forward from expected target",
                "Not published: fast-forward from expected target not established",
            ),
            (
                "publication target changed from expected before",
                "Not published: target changed before push",
            ),
            (
                "publication target changed from expected before: private-canary",
                "Not published: Runtime declined publication",
            ),
        ] {
            let rejected = RepositoryPublicationResult {
                binding: binding.clone(),
                outcome: RepositoryPublicationOutcome::NotPublished {
                    reason: reason.into(),
                },
            };
            assert_eq!(confirm(&binding, Ok(rejected)), Err(expected));
        }
        let mut foreign = reply("approved");
        foreign.binding.target = "refs/heads/other".into();
        assert_eq!(
            confirm(&binding, Ok(foreign)),
            Err("Publication unknown: response binding mismatch")
        );
        assert_eq!(
            confirm(&binding, Ok(reply("other"))),
            Err("Publication unknown: target mismatch")
        );
        use crate::hosts::PublicationDispatchError as Failure;
        for (failure, expected) in [
            (
                Failure::RuntimeUnavailable,
                "Not dispatched: Runtime unavailable",
            ),
            (
                Failure::PreparationFailed,
                "Not dispatched: publication request preparation failed",
            ),
            (
                Failure::AuthorizationFailed,
                "Not dispatched: Runtime authorization failed",
            ),
            (
                Failure::BindingMismatch,
                "Publication unknown: response binding mismatch",
            ),
            (
                Failure::ResponseUnavailable,
                "Publication unknown: response unavailable",
            ),
        ] {
            assert_eq!(confirm(&binding, Err(failure)), Err(expected));
        }
    }
}
