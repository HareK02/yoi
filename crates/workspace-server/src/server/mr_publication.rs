//! A saved approval can cause one attempt, not a queue. Store the provider
//! observation before trying completion. Neither attention comments nor a later
//! read of the branch determine whether the original operation took effect.
use super::*;
use merge_request::PublicationBinding;
use merge_request::{
    MergeRequestError, MergeRequestStore, PublicationEffect as Effect, PublicationRecordError,
    PublicationRefusal as Refusal,
};
use worker_runtime::catalog::{
    RepositoryPublicationBinding, RepositoryPublicationOutcome, RepositoryPublicationRequest,
    RepositoryPublicationResult,
};

fn runtime_binding(b: &PublicationBinding) -> ApiResult<RepositoryPublicationBinding> {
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

struct Dispatch {
    binding: PublicationBinding,
    digest: String,
    request: RepositoryPublicationRequest,
    _target: TargetUse,
    // Keep attachment changes excluded across target observation, validation
    // and the entire Runtime call, including unknown or rejected replies.
    _source: mr_source::SourceWorkdir,
}

fn prepare(
    api: &WorkspaceApi,
    store: &MergeRequestStore,
    mr_id: &str,
    operation_id: String,
    approval_event_id: &str,
) -> std::result::Result<Dispatch, Refusal> {
    let mr = store
        .get_by_id(api.workspace_id(), mr_id)
        .map_err(|_| Refusal::ApprovalReadFailed)?;
    let (owner, worker) = current_mr_worker(store, api.workspace_id(), mr_id)
        .map_err(|_| Refusal::AuthorityDenied)?;
    require_mr_operation(api, &worker, mr_id, "merge_request.publish")
        .map_err(|_| Refusal::AuthorityDenied)?;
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
        .ok_or(Refusal::ApprovalConflict)?;
    let selector = mr
        .selector_from
        .as_deref()
        .ok_or(Refusal::SourceUnavailable)?;
    let observed = observe_published_source_ref(
        api,
        api.workspace_id(),
        &worker.runtime_id,
        &mr.repository_id,
        selector,
    )
    .map_err(|_| Refusal::SourceUnavailable)?;
    if observed.resolved_ref != approval.subject_ref {
        return Err(Refusal::SourceChanged);
    }
    let source_workdir = mr_source::resolve(
        api,
        &worker,
        &mr.repository_id,
        selector,
        &approval.subject_ref,
    )
    .map_err(|_| Refusal::WorkdirUnavailable)?;
    let link = source_workdir.link.clone();
    let target = observe_published_merge_ref(
        api,
        api.workspace_id(),
        &worker.runtime_id,
        &mr.repository_id,
        &mr.selector_to,
    )
    .map_err(|_| Refusal::TargetUnavailable)?;
    if target.source_fingerprint != observed.source_fingerprint {
        return Err(Refusal::RepositoryMismatch);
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
    let runtime_request = request(api, &binding).map_err(|_| Refusal::AdmissionUnavailable)?;
    let guard = TargetUse::acquire(api.workspace_id(), &binding.repository_id, &binding.target)
        .map_err(|_| Refusal::TargetBusy)?;
    let digest = with_validation_authority(api, |authority| {
        store
            .admit_publication(&binding, |_| {
                authorize_dispatch(authority, &binding).map_err(|_| {
                    MergeRequestError::Unauthorized("publication authority unavailable".into())
                })
            })
            .map_err(Error::from)
            .map_err(Into::into)
    })
    .map_err(|failure| match failure.error {
        Error::WorkspacePermissionDenied(_)
        | Error::MergeRequest(MergeRequestError::Unauthorized(_)) => Refusal::AuthorityDenied,
        Error::MergeRequest(MergeRequestError::Conflict(_) | MergeRequestError::NotReady(_)) => {
            Refusal::ApprovalConflict
        }
        _ => Refusal::AdmissionUnavailable,
    })?;
    Ok(Dispatch {
        binding,
        digest,
        request: runtime_request,
        _target: guard,
        _source: source_workdir,
    })
}

fn classify(
    expected: &RepositoryPublicationBinding,
    result: std::result::Result<RepositoryPublicationResult, crate::hosts::RuntimeRegistryError>,
) -> Effect {
    use crate::hosts::RuntimeRegistryError;
    let result = match result {
        Err(RuntimeRegistryError::RuntimeOperationFailed { code, .. })
            if code == "repository_publication_result_mismatch" =>
        {
            return Effect::BindingMismatch;
        }
        Err(_) => return Effect::ResponseUnavailable,
        Ok(result) if result.binding != *expected => return Effect::BindingMismatch,
        Ok(result) => result,
    };
    match result.outcome {
        RepositoryPublicationOutcome::Published {
            target_after,
            observed_at_epoch_seconds,
        } if target_after == expected.source => Effect::Published {
            observed_at_epoch_seconds: (observed_at_epoch_seconds <= 9_007_199_254_740_991)
                .then_some(observed_at_epoch_seconds),
        },
        RepositoryPublicationOutcome::Published { .. } => Effect::TargetMismatch,
        RepositoryPublicationOutcome::NotPublished { .. } => Effect::NotPublished,
        RepositoryPublicationOutcome::Unknown {} => Effect::ProviderUnknown,
    }
}

pub(super) fn advance(
    api: &WorkspaceApi,
    store: &MergeRequestStore,
    mr_id: &str,
    approval: &str,
) -> ApiResult<server_api::ReviewPublicationState> {
    let workspace = api.workspace_id();
    use server_api::ReviewPublicationState;
    let Some(operation) = store.start_automatic_publication(workspace, mr_id, approval)? else {
        return Ok(ReviewPublicationState::NotRequested);
    };
    let dispatch = prepare(api, store, mr_id, operation.clone(), approval);
    let effect = match dispatch.as_ref() {
        Err(reason) => Effect::NotDispatched { reason: *reason },
        Ok(d) => classify(
            &d.request.binding,
            api.runtime
                .publish_repository_source(&d.binding.worker.runtime_id, d.request.clone()),
        ),
    };
    // Report only closed categories and Backend IDs. Runtime messages, bindings
    // and SQLite errors can include paths, credentials or inaccessible resources.
    let mut diagnostic = format!(
        "Automatic Git publication did not complete with confirmed MR evidence. Operation {operation}, approval {approval}: {effect:?}."
    );
    if store
        .save_publication_effect(workspace, &operation, effect)
        .is_err()
    {
        diagnostic.push_str(" Provider evidence write unconfirmed; completion not attempted.");
    } else if let (Effect::Published { .. }, Ok(d)) = (effect, dispatch) {
        match store.record_confirmed_publication(&d.binding, &d.digest, Utc::now()) {
            Ok(event) => {
                return Ok(ReviewPublicationState::Completed {
                    merge_event_id: event.event_id,
                });
            }
            Err(error) => {
                let cause = match error {
                    MergeRequestError::Conflict(_) | MergeRequestError::NotReady(_) => {
                        PublicationRecordError::Conflict
                    }
                    _ => PublicationRecordError::Storage,
                };
                diagnostic.push_str(&format!(
                    " Provider confirmed the target. Merge recording error: {cause:?}."
                ));
                if store
                    .publication_record_error(workspace, &operation, cause)
                    .is_err()
                {
                    diagnostic.push_str(" Record diagnostic write unconfirmed.");
                }
            }
        }
    }
    diagnostic.push_str(" No automatic retry. Check ShowMergeRequest and provider evidence; do not repush or reapprove to check the outcome.");
    if store
        .record_publication_comment(workspace, mr_id, &diagnostic, Utc::now(), operation.clone())
        .is_err()
    {
        store.publication_comment_error(workspace, &operation)?;
    }
    Ok(ReviewPublicationState::Unconfirmed)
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
            // A manual completion must not masquerade as the outcome of a saved
            // automatic attempt, even when the approved source is identical.
            if conn.query_row("SELECT EXISTS(SELECT 1 FROM merge_request_automatic_publications WHERE workspace_id=?1 AND merge_request_id=?2 AND operation_id=?3)", rusqlite::params![api.workspace_id(),mr_id,request.operation_id], |row|row.get::<_,bool>(0))? {return Err(merge_request::MergeRequestError::Conflict("automatic publication operation cannot be reused for manual completion".into()));}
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
struct TargetUse((String, String, String));
static TARGETS: std::sync::Mutex<Option<std::collections::HashSet<(String, String, String)>>> =
    std::sync::Mutex::new(None);
impl TargetUse {
    fn acquire(workspace: &str, repository: &str, target: &str) -> ApiResult<Self> {
        let key = (workspace.into(), repository.into(), target.into());
        let mut targets = TARGETS
            .lock()
            .map_err(|_| Error::InvalidInput("publication safety lock unavailable".into()))?;
        if !targets
            .get_or_insert_with(Default::default)
            .insert(key.clone())
        {
            return Err(Error::InvalidInput("another publication is currently using this Repository target; inspect the current MR and remote before retrying".into()).into());
        }
        Ok(Self(key))
    }
}
impl Drop for TargetUse {
    fn drop(&mut self) {
        if let Ok(mut targets) = TARGETS.lock() {
            if let Some(targets) = targets.as_mut() {
                targets.remove(&self.0);
            }
        }
    }
}

pub(super) fn approval_id(event: &merge_request::MergeRequestThreadEvent) -> Option<&str> {
    match event {
        merge_request::MergeRequestThreadEvent::Review(review)
            if review.decision == merge_request::ReviewDecision::Approve =>
        {
            Some(&review.event_id)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
        let mut foreign = reply("approved");
        foreign.binding.target = "refs/heads/other".into();
        assert_eq!(classify(&binding, Ok(foreign)), Effect::BindingMismatch);
        assert_eq!(
            classify(&binding, Ok(reply("other"))),
            Effect::TargetMismatch
        );
        for (code, expected) in [
            (
                "repository_publication_result_mismatch",
                Effect::BindingMismatch,
            ),
            ("transport_failed", Effect::ResponseUnavailable),
        ] {
            assert_eq!(
                classify(
                    &binding,
                    Err(crate::hosts::RuntimeRegistryError::RuntimeOperationFailed {
                        runtime_id: "runtime".into(),
                        code: code.into(),
                        message: "private".into()
                    })
                ),
                expected
            );
        }
    }
}
