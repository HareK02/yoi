//! Cleanup is a single pass, not a resumable operation. Report the evidence
//! available in this response. Only the individual removals own durable state.
use super::*;
use server_api::{
    CleanupWorkdirCandidate, RuntimeCleanupExecutionResponse as Batch,
    RuntimeCleanupExecutionResult as Item,
};

pub(super) const WORKDIR_OBSERVATION_UNAVAILABLE: &str =
    "workspace_cleanup_runtime_observation_unavailable";
pub(super) const WORKER_REMOVAL_UNCONFIRMED: &str = "worker_removal_outcome_unconfirmed";
pub(super) const WORKER_COMMIT_UNCONFIRMED: &str = "worker_removal_commit_unconfirmed";
pub(super) const WORKER_COMMIT_MESSAGE: &str = "Runtime retention result received; Worker metadata commit unconfirmed. Do not repeat deletion.";
const PLAN_UNAVAILABLE: &str = "workspace_cleanup_plan_unavailable";

async fn plan(api: &WorkspaceApi, runtime: &str) -> ApiResult<RuntimeCleanupPlanResponse> {
    let owner = api.clone();
    let runtime = runtime.to_owned();
    api.host_executors
        .host()?
        .run(move || build_runtime_cleanup_plan(&owner, &runtime))
        .await
}

enum Target<'a> {
    Worker(&'a CleanupWorkerCandidate),
    Workdir(&'a CleanupWorkdirCandidate),
    Missing(&'a str),
}

fn selection<'a>(
    snapshot: &'a RuntimeCleanupPlanResponse,
    request: &'a ExecuteRuntimeCleanupRequest,
) -> ApiResult<Vec<Target<'a>>> {
    // Preserve plan order and the original de-duplication. Only IDs absent
    // from their requested kind are left after matching the two lists.
    let mut workers: std::collections::BTreeSet<_> = request
        .worker_target_ids
        .iter()
        .map(String::as_str)
        .collect();
    let mut workdirs: std::collections::BTreeSet<_> = request
        .workdir_target_ids
        .iter()
        .map(String::as_str)
        .collect();
    if !workers.is_disjoint(&workdirs) {
        return Err(Error::InvalidInput("Ambiguous cleanup target kind".into()).into());
    }
    let mut selected = Vec::new();
    for candidate in &snapshot.workers {
        if workers.remove(candidate.target_id.as_str()) {
            selected.push(Target::Worker(candidate));
        }
    }
    for candidate in &snapshot.workdirs {
        if workdirs.remove(candidate.target_id.as_str()) {
            selected.push(Target::Workdir(candidate));
        }
    }
    selected.extend(workers.into_iter().chain(workdirs).map(Target::Missing));
    Ok(selected)
}

impl Target<'_> {
    fn pending(&self) -> Item {
        let (target_id, action) = match self {
            Self::Worker(c) => (c.target_id.clone(), Some(c.action.clone())),
            Self::Workdir(c) => (c.target_id.clone(), Some(c.action.clone())),
            Self::Missing(id) => (id.to_string(), None),
        };
        Item {
            target_id,
            action,
            status: "not_started".into(),
            message: if matches!(self, Self::Missing(_)) {
                "Target absent from the verified plan"
            } else {
                "Not started"
            }
            .into(),
            removal: None,
        }
    }
}

// Explicit Send futures keep the adapter usable from the HTTP service.
type ActionFuture<'a> = std::pin::Pin<Box<dyn Future<Output = ApiResult<()>> + Send + 'a>>;

pub(super) async fn execute(
    api: &WorkspaceApi,
    runtime: &str,
    request: ExecuteRuntimeCleanupRequest,
    context: &WorkerOperationContext,
) -> ApiResult<Batch> {
    execute_with(
        runtime,
        &request,
        context,
        || context.authorize_workspace(api),
        || plan(api, runtime),
        &(api, context),
        |&(api, context), c, worker, discard, item| {
            Box::pin(remove_worker(api, context, c, worker, discard, item))
        },
        |&(api, _), c, item| Box::pin(remove_workdir(api, c, item)),
    )
    .await
}

/// The cleanup workflow owns preflight, selection and outcome reporting. The
/// adapter owns current account authorization and inventory, and must recheck
/// live blockers at durable removal admission. A verified plan is not a grant
/// or a receipt. Only call this from the existing account cleanup path, never
/// from target-bound Worker control.
pub(super) async fn execute_with<
    S: Sync,
    A: Future<Output = ApiResult<()>> + Send,
    O: Future<Output = ApiResult<RuntimeCleanupPlanResponse>> + Send,
>(
    runtime: &str,
    request: &ExecuteRuntimeCleanupRequest,
    context: &WorkerOperationContext,
    authorize: impl Fn() -> A + Send,
    observe: impl Fn() -> O + Send,
    adapter: &S,
    worker_action: impl for<'a> Fn(
        &'a S,
        &'a CleanupWorkerCandidate,
        &'a RuntimeWorkerRef,
        bool,
        &'a mut Item,
    ) -> ActionFuture<'a>
    + Send,
    workdir_action: impl for<'a> Fn(
        &'a S,
        &'a CleanupWorkdirCandidate,
        &'a mut Item,
    ) -> ActionFuture<'a>
    + Send,
) -> ApiResult<Batch> {
    if matches!(context, WorkerOperationContext::WorkerControl { .. }) {
        return Err(Error::WorkspacePermissionDenied(
            "Worker control uses target-bound WorkerRemove authority, not aggregate cleanup".into(),
        )
        .into());
    }
    authorize().await?;
    let snapshot = observe().await?;
    if request.expected_plan_digest != snapshot.digest {
        return Err(cleanup_api_error(
            runtime,
            "workspace_cleanup_plan_stale",
            "cleanup candidates or blockers changed; refresh the preview before executing",
        ));
    }
    dispatch(
        &snapshot,
        request,
        authorize,
        adapter,
        worker_action,
        workdir_action,
        observe(),
    )
    .await
}

async fn dispatch<S: Sync, A: Future<Output = ApiResult<()>> + Send>(
    snapshot: &RuntimeCleanupPlanResponse,
    request: &ExecuteRuntimeCleanupRequest,
    authorize: impl Fn() -> A + Send,
    adapter: &S,
    worker_action: impl for<'a> Fn(
        &'a S,
        &'a CleanupWorkerCandidate,
        &'a RuntimeWorkerRef,
        bool,
        &'a mut Item,
    ) -> ActionFuture<'a>
    + Send,
    workdir_action: impl for<'a> Fn(
        &'a S,
        &'a CleanupWorkdirCandidate,
        &'a mut Item,
    ) -> ActionFuture<'a>
    + Send,
    observe: impl Future<Output = ApiResult<RuntimeCleanupPlanResponse>>,
) -> ApiResult<Batch> {
    let targets = selection(snapshot, request)?;
    let discard_targets: HashSet<_> = request
        .confirm_unrecorded_discard_target_ids
        .iter()
        .map(String::as_str)
        .collect();
    if discard_targets.iter().any(|id| {
        !targets.iter().any(|target| {
            matches!(target, Target::Worker(c) if c.target_id == *id && c.action == CleanupTargetKind::WorkerDelete)
        })
    }) {
        return Err(cleanup_api_error(
            &snapshot.runtime_id,
            "workspace_cleanup_invalid_discard_confirmation",
            "Unrecorded-history discard must name a selected Worker in the current cleanup plan",
        ));
    }
    let mut results: Vec<_> = targets.iter().map(Target::pending).collect();
    for (target, item) in targets.iter().zip(&mut results) {
        let outcome = match target {
            Target::Worker(c) => match worker_target(c) {
                Ok(worker) => {
                    worker_action(
                        adapter,
                        c,
                        &worker,
                        discard_targets.contains(c.target_id.as_str()),
                        item,
                    )
                    .await
                }
                Err(error) => Err(error),
            },
            Target::Workdir(c) => {
                authorize().await?;
                workdir_action(adapter, c, item).await
            }
            Target::Missing(_) => continue,
        };
        if let Err(error) = outcome {
            // Preserve the existing one-target error contract, including
            // managed Workdir conflicts with typed stage and correlation.
            let item_outcome = matches!(
                &error.error,
                Error::RuntimeControlFailed {
                    cause: protocol::control_failure::RuntimeControlCause::RemovalHeld,
                    ..
                }
            ) || matches!(&error.error, Error::RuntimeOperationFailed {code,..} if code == WORKER_COMMIT_UNCONFIRMED || code == WORKER_REMOVAL_UNCONFIRMED);
            if targets.len() == 1 && !item_outcome {
                authorize().await?;
                if let Error::RuntimeControlFailed {
                    cause:
                        cause @ (protocol::control_failure::RuntimeControlCause::RemovalBlocked
                        | protocol::control_failure::RuntimeControlCause::RemovalNotStopped),
                    ..
                } = error.error
                {
                    let response = worker_remove_control_response(cause);
                    return Err(cleanup_api_error(
                        &snapshot.runtime_id,
                        "workspace_cleanup_worker_removal_rejected",
                        &response.body,
                    ));
                }
                return Err(error);
            }
            describe_failure(item, &error.error);
            break;
        }
    }
    authorize().await?;
    let (plan_after, mut diagnostics) = match observe.await {
        Ok(plan) => {
            let diagnostics = plan.diagnostics.clone();
            (Some(plan), diagnostics)
        }
        Err(error) => {
            let reason = match &error.error {
                Error::Store(_) => "storage unavailable",
                Error::RuntimeControlFailed { cause, .. } => cause.explanation(),
                _ => "inventory could not be rebuilt",
            };
            (
                None,
                vec![server_api::Diagnostic {
                    code: PLAN_UNAVAILABLE.into(),
                    severity: server_api::DiagnosticSeverity::Warning,
                    message: format!("Post-cleanup plan unavailable: {reason}"),
                }],
            )
        }
    };
    if targets.iter().any(|t| matches!(t, Target::Missing(_))) {
        diagnostics.push(server_api::Diagnostic {
            code: "workspace_cleanup_target_not_executed".into(),
            severity: server_api::DiagnosticSeverity::Warning,
            message: "Selected targets missing from the verified plan were not executed".into(),
        });
    }
    authorize().await?;
    Ok(Batch {
        workspace_id: snapshot.workspace_id.clone(),
        runtime_id: snapshot.runtime_id.clone(),
        executed_at: now_registry_timestamp(),
        results,
        plan_after,
        diagnostics,
    })
}

fn worker_target(c: &CleanupWorkerCandidate) -> ApiResult<RuntimeWorkerRef> {
    if let Some(reason) = &c.blocking_reason {
        return Err(cleanup_api_error(
            &c.runtime_id,
            "workspace_cleanup_worker_blocked",
            reason,
        ));
    }
    if c.pinned {
        return Err(cleanup_api_error(
            &c.runtime_id,
            "workspace_cleanup_worker_pinned",
            "pinned Worker/history cannot be deleted",
        ));
    }
    parse_runtime_worker_id_for_registry(&c.runtime_worker_id)?;
    Ok(RuntimeWorkerRef::new(&c.runtime_id, &c.runtime_worker_id))
}

async fn remove_worker(
    api: &WorkspaceApi,
    context: &WorkerOperationContext,
    c: &CleanupWorkerCandidate,
    worker: &RuntimeWorkerRef,
    discard_unrecorded: bool,
    item: &mut Item,
) -> ApiResult<()> {
    let result = WorkspaceWorker::resolve_async(api, &worker.runtime_id, &worker.worker_id)
        .await?
        .delete_from_plan(context, c, discard_unrecorded)
        .await?;
    if result.runtime_id != worker.runtime_id
        || result.worker_id != worker.worker_id
        || matches!((&c.removal_operation_id,&result.operation_id),(Some(expected),Some(actual)) if expected!=actual)
    {
        return Err(Error::RuntimeControlFailed {
            runtime_id: c.runtime_id.clone(),
            cause: protocol::control_failure::RuntimeControlCause::InvalidResponse,
        }
        .into());
    }
    if result.removed {
        api.workdir_session_locks
            .lock()
            .expect("Workdir session lock registry poisoned")
            .remove(worker);
    } else if result.observation().is_none() {
        return Err(Error::Store("Missing Worker removal observation".into()).into());
    }
    worker_result(item, result.observation());
    Ok(())
}

pub(super) fn worker_result(
    item: &mut Item,
    removal: Option<server_api::WorkerRemovalObservation>,
) {
    item.status = match removal.as_ref().map(|o| o.state) {
        None => "deleted",
        Some(server_api::WorkerRemovalState::Held) => "held",
        Some(_) => "waiting",
    }
    .into();
    item.message = if removal.is_none() {
        "Worker deleted from Runtime and Backend registry"
    } else {
        "Removal intent retained; source release awaits confirmed execution termination and history handoff"
    }.into();
    item.removal = removal;
}

async fn remove_workdir(
    api: &WorkspaceApi,
    c: &CleanupWorkdirCandidate,
    item: &mut Item,
) -> ApiResult<()> {
    if let Some(reason) = &c.blocking_reason {
        return Err(cleanup_api_error(
            &c.runtime_id,
            "workspace_cleanup_workdir_blocked",
            reason,
        ));
    }
    match c.action {
        CleanupTargetKind::WorkerDelete => {
            return Err(cleanup_api_error(
                &c.runtime_id,
                "workspace_cleanup_invalid_target_kind",
                "Invalid Workdir action",
            ));
        }
        CleanupTargetKind::WorkdirDirtyDiscard => {
            item.status = "retained".into();
            item.message =
                "Dirty or unknown Workdir retained; forced deletion is not supported".into();
        }
        CleanupTargetKind::WorkdirCleanCleanup | CleanupTargetKind::WorkdirRecordDelete => {
            let owner = api.clone();
            let c = c.clone();
            let result = api
                .host_executors
                .host()?
                .run(move || {
                    remove_bound_workdir(
                        &owner,
                        &c,
                        &format!("runtime-cleanup:{}", c.runtime_id),
                        &uuid::Uuid::now_v7().to_string(),
                        owner.runtime.as_ref(),
                    )
                })
                .await?;
            workdir_result(item, result);
        }
    }
    Ok(())
}

const PROVIDER_CONFIRMED: &str = "workspace_cleanup_workdir_absent_metadata_unconfirmed";
const RESERVATION_DENIED: &str = "workspace_cleanup_workdir_reservation_denied";

/// A cleanup child must be reserved against the current materialization. The
/// standalone DELETE route may answer from an older completion by Workdir ID;
/// that is not evidence of success for this batch's distinct request.
fn remove_bound_workdir(
    api: &WorkspaceApi,
    c: &CleanupWorkdirCandidate,
    actor: &str,
    request_id: &str,
    provider: &dyn WorkdirRemovalRuntimeProvider,
) -> Result<WorkingDirectoryRemovalResponse> {
    let lock = workdir_removal_execution_lock(api, &c.workdir_id)?;
    let _guard = lock
        .lock()
        .map_err(|_| Error::Store("Workdir removal lock was poisoned".into()))?;
    let denied = || Error::RuntimeOperationFailed {
        runtime_id: c.runtime_id.clone(),
        code: RESERVATION_DENIED.into(),
        message: "Cleanup target is absent, changed, or reserved by another request".into(),
    };
    let record = api
        .config_store
        .get_workdir_registry(api.workspace_id(), &c.workdir_id)?
        .ok_or_else(denied)?;
    let intent = workdir_removal_intent(
        &record,
        actor,
        &format!("cleanup target {}", c.target_id),
        request_id,
    )?;
    if intent.runtime_id != c.runtime_id
        || intent.working_directory_id != c.workdir_id
        || !api
            .store
            .get_repository(api.workspace_id(), &intent.repository_id)?
            .is_some_and(|repo| repo.repository_key == c.repository_key)
    {
        return Err(denied());
    }
    // Reservation validates the request and the materialization under the writer lock.
    let child = api
        .config_store
        .reserve_workdir_removal_operation(&intent)
        .map_err(|err| match err {
            Error::WorkdirAttachmentConflict(_) | Error::InvalidInput(_) => denied(),
            other => other,
        })?;
    if child.operation_id != intent.operation_id
        || child.request_fingerprint != intent.request_fingerprint
    {
        return Err(denied());
    }
    run_workdir_removal(api, child, false, provider, |child| {
        api.config_store.commit_workdir_removal_removed(child).map_err(|_| {
            Error::RuntimeOperationFailed {
                runtime_id: c.runtime_id.clone(),
                code: PROVIDER_CONFIRMED.into(),
                message: format!("Provider confirmed absence; Backend metadata commit unconfirmed for operation {}.",child.operation_id),
            }
        })
    }).map(|child| workdir_removal_response(&child))
}

fn workdir_result(item: &mut Item, result: WorkingDirectoryRemovalResponse) {
    let (status, message) = match result.disposition {
        WorkingDirectoryRemovalDisposition::Removed => (
            "deleted",
            "Workdir removed through the durable Backend operation",
        ),
        WorkingDirectoryRemovalDisposition::Retained => (
            "retained",
            "Workdir retained after live authority revalidation",
        ),
        WorkingDirectoryRemovalDisposition::AttentionRequired
            if result.failure_category.as_deref() == Some("provider_cleanup_outcome_unknown") =>
        {
            ("unknown", "Removal outcome unconfirmed")
        }
        WorkingDirectoryRemovalDisposition::AttentionRequired => {
            ("attention_required", "Workdir removal requires attention")
        }
    };
    item.status = status.into();
    item.message = result.failure_category.as_deref().map_or_else(
        || message.to_owned(),
        |code| format!("{code}: {}", workdir_removal_failure_guidance(code)),
    );
}

fn describe_failure(item: &mut Item, error: &Error) {
    use protocol::control_failure::{RemovalConflictStage, RuntimeControlCause as Cause};
    let (rejected, message) = match error {
        Error::RemovalAttempt(attempt) => (
            attempt.stage == RemovalConflictStage::Prepare,
            format!(
                "{} ({}): {}",
                attempt.cause.reason(),
                attempt.stage.as_str(),
                attempt.explanation().unwrap_or_default()
            ),
        ),
        Error::RemovalLookup(lookup) => (
            false,
            format!(
                "target_lookup: {}. {} Support reference: {}",
                lookup.cause.reason(),
                lookup.cause.explanation(),
                lookup.correlation
            ),
        ),
        Error::RuntimeControlFailed { cause, .. } => (
            matches!(
                cause,
                Cause::RemovalHeld | Cause::RemovalBlocked | Cause::RemovalNotStopped
            ),
            format!("{}: {}", cause.reason(), cause.explanation()),
        ),
        Error::RuntimeOperationFailed { code, message, .. }
            if code == "workspace_cleanup_worker_removal_rejected" =>
        {
            let body = serde_json::from_str::<serde_json::Value>(message).unwrap_or_default();
            let reason = body["code"]
                .as_str()
                .filter(|s| s.len() < 100 && s.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'))
                .unwrap_or("worker_removal_unconfirmed");
            match reason {
                "retention_inventory_unavailable" => (
                    true,
                    format!(
                        "{reason}: This attempt stopped before deletion. Retention inventory could not be loaded."
                    ),
                ),
                "worker_not_found"
                | "worker_removal_operation_changed"
                | "worker_removal_conflict"
                | "invalid_worker_remove"
                | "journal_handoff_incomplete" => (true, reason.to_string()),
                _ => (false, reason.to_string()),
            }
        }
        Error::RuntimeOperationFailed { code, message, .. }
            if code == PROVIDER_CONFIRMED
                || code == WORKER_COMMIT_UNCONFIRMED
                || code == WORKER_REMOVAL_UNCONFIRMED =>
        {
            (false, format!("{code}: {message}"))
        }
        Error::RuntimeOperationFailed { code, .. }
            if code == RESERVATION_DENIED || code == "workspace_cleanup_workdir_blocked" =>
        {
            (true, code.clone())
        }
        Error::RuntimeOperationFailed { code, .. }
            if matches!(
                code.as_str(),
                "workspace_cleanup_worker_blocked"
                    | "workspace_cleanup_worker_pinned"
                    | "workspace_cleanup_invalid_target_kind"
                    | "workspace_cleanup_worker_removal_failed"
            ) =>
        {
            (
                code != "workspace_cleanup_worker_removal_failed",
                code.clone(),
            )
        }
        Error::WorkdirAttachmentConflict(_) => (false, "workdir_attachment_conflict".into()),
        Error::WorkspacePermissionDenied(_) => (true, "permission_denied".into()),
        Error::UnknownWorker { .. } => (true, "worker_not_found".into()),
        Error::Store(_) => (false, "storage_unavailable".into()),
        _ => (false, "removal_outcome_unconfirmed".into()),
    };
    item.message = message;
    item.status = if rejected { "rejected" } else { "unknown" }.into();
}

#[cfg(test)]
mod tests;
