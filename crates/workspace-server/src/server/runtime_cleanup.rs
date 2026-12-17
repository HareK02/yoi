//! Browser cleanup owns dispatch receipts, not a second removal state machine.
//! Only the insert winner can dispatch. An interrupted batch is never resumed:
//! each admitted target may have run; the untouched suffix has not. Bind the
//! exact child under the removal lock before effects, so a lost reply can be
//! reconciled without inferring success from absence or a newer operation.
use super::*;
use rusqlite::{OptionalExtension, params};
use server_api::{
    CleanupWorkdirCandidate, RuntimeCleanupExecutionResponse as Batch,
    RuntimeCleanupExecutionResult as Item,
};

#[derive(Clone)]
struct Receipt {
    store: Arc<crate::SqliteWorkspaceStore>,
    workspace: String,
    id: String,
    fingerprint: String,
}

impl Receipt {
    async fn authorize(
        api: &WorkspaceApi,
        runtime: &str,
        request: &ExecuteRuntimeCleanupRequest,
        context: &WorkerOperationContext,
    ) -> ApiResult<Self> {
        let source = match context {
            WorkerOperationContext::WorkerControl { .. } => return Err(Error::WorkspacePermissionDenied(
                "Worker control uses target-bound WorkerRemove authority, not aggregate cleanup".into(),
            ).into()),
            WorkerOperationContext::Browser { source, .. } => Some(source.namespace()),
            #[cfg(test)]
            WorkerOperationContext::Backend => None,
        };
        context.authorize_workspace(api).await?;
        if !uuid::Uuid::parse_str(&request.batch_id)
            .is_ok_and(|id| id.to_string() == request.batch_id)
        {
            return Err(Error::InvalidInput("Canonical cleanup batch UUID required".into()).into());
        }
        let bytes = serde_json::to_vec(&(api.workspace_id(), runtime, source, request))
            .expect("cleanup identity contains only strings");
        Ok(Self {
            store: api.config_store.clone(),
            workspace: api.workspace_id().to_owned(),
            id: request.batch_id.clone(),
            fingerprint: Sha256::digest(bytes)
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect(),
        })
    }

    async fn load(&self, api: &WorkspaceApi) -> ApiResult<Option<Batch>> {
        let key = self.clone();
        let api = api.clone();
        self.store.db_executor().run(move || -> Result<_> {
            let json: Option<String> = key.store.with_conn(|db| Ok(db.query_row(
                "SELECT receipt_json FROM runtime_cleanup_receipts WHERE workspace_id=? AND batch_id=? AND fingerprint=?",
                params![key.workspace,key.id,key.fingerprint], |row|row.get(0)).optional()?))?;
            let Some(json) = json else { return Ok(None) };
            let mut batch:Batch=serde_json::from_str(&json).map_err(|_| Error::Store("Invalid cleanup receipt".into()))?;
            for item in &mut batch.results {
                if matches!(item.status.as_str(), "unknown"|"waiting"|"held") && reconcile(&api,&batch.runtime_id,item).is_err() {
                    item.message.push_str(" Child observation unavailable.");
                }
            }
            Ok(Some(batch))
        }).await.map_err(Into::into)
    }

    async fn save(&self, batch: &Batch, reserve: bool) -> Result<bool> {
        let json = serde_json::to_string(batch)
            .map_err(|_| Error::Store("Invalid cleanup receipt".into()))?;
        let key = self.clone();
        self.store.db_executor().run(move || key.store.with_conn(|db| {
            let sql=if reserve {
                "INSERT INTO runtime_cleanup_receipts(workspace_id,batch_id,fingerprint,receipt_json) VALUES(?1,?2,?3,?4) ON CONFLICT(workspace_id,batch_id) DO NOTHING"
            } else {
                "UPDATE runtime_cleanup_receipts SET receipt_json=?4 WHERE workspace_id=?1 AND batch_id=?2 AND fingerprint=?3"
            };
            Ok(db.execute(sql,params![key.workspace,key.id,key.fingerprint,json])?==1)
        })).await
    }
}

#[derive(Clone)]
pub(super) struct ChildBinding {
    key: Receipt,
    index: usize,
    worker: RuntimeWorkerRef,
    operation: Arc<std::sync::OnceLock<String>>,
}

impl ChildBinding {
    pub(super) fn bind(&self, plan: &crate::retention::WorkerRemovalPlan) -> Result<()> {
        let key = &self.key;
        let path = format!("$.results[{}]", self.index);
        if key.workspace!=plan.workspace_id || self.worker!=plan.worker || !key.store.with_conn(|db| Ok(db.execute(
            "UPDATE runtime_cleanup_receipts SET receipt_json=json_set(receipt_json,?4||'.operation_id',?5)
             WHERE workspace_id=?1 AND batch_id=?2 AND fingerprint=?3
               AND json_extract(receipt_json,?4||'.status')='unknown'
               AND json_extract(receipt_json,?4||'.operation_id') IS NULL",
            params![key.workspace,key.id,key.fingerprint,path,plan.operation_id])?==1))? {
            return Err(Error::Store("Cleanup child binding changed".into()));
        }
        self.operation
            .set(plan.operation_id.clone())
            .map_err(|_| Error::Store("Cleanup child already bound".into()))
    }
}

fn reconcile(api: &WorkspaceApi, runtime: &str, item: &mut Item) -> Result<()> {
    let Some(id) = &item.operation_id else {
        return Ok(());
    };
    if item.action == Some(CleanupTargetKind::WorkerDelete) {
        let worker_id = item
            .target_id
            .strip_prefix(&format!("worker:{}:", encode_path_segment(runtime)))
            .ok_or_else(|| Error::Store("Invalid cleanup worker".into()))?;
        parse_runtime_worker_id_for_registry(worker_id).map_err(|e| e.error)?;
        let worker = RuntimeWorkerRef::new(runtime, worker_id);
        if let Some(plan) = api
            .config_store
            .recover_worker_removal_plan(api.workspace_id(), &worker)
            .map_err(|_| Error::Store("Cleanup child unavailable".into()))?
            && plan.operation_id == *id
        {
            if plan.state == crate::retention::WorkerRemovalPlanState::Succeeded {
                worker_result(item, None);
            } else if let Some(obs) = subjektiv_journal::removal_observation(api, &worker)?
                && obs.operation_id == *id
            {
                worker_result(item, Some(obs));
            }
        }
    } else if let Some(child) = api
        .config_store
        .get_workdir_removal_operation(api.workspace_id(), id)?
        && child.runtime_id == runtime
        && child.source_actor == format!("runtime-cleanup:{runtime}")
        && child.reason == format!("cleanup target {}", item.target_id)
        && item.target_id == format!("workdir:{}", child.working_directory_id)
        && child.disposition.is_some()
    {
        workdir_result(item, workdir_removal_response(&child));
    }
    Ok(())
}

pub(super) async fn lookup(
    api: &WorkspaceApi,
    runtime: &str,
    request: ExecuteRuntimeCleanupRequest,
    context: &WorkerOperationContext,
) -> ApiResult<Batch> {
    let key = Receipt::authorize(api, runtime, &request, context).await?;
    let saved = key.load(api).await?.ok_or_else(|| {
        cleanup_api_error(
            runtime,
            "workspace_cleanup_receipt_unavailable",
            "No matching cleanup receipt. Do not repeat the removal.",
        )
    })?;
    context.authorize_workspace(api).await?;
    Ok(saved)
}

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
    let workers = &request.worker_target_ids;
    let workdirs = &request.workdir_target_ids;
    if workers.len() + workdirs.len() > 1000
        || workers.iter().chain(workdirs).collect::<HashSet<_>>().len()
            != workers.len() + workdirs.len()
    {
        return Err(
            Error::InvalidInput("Expected at most 1000 distinct cleanup targets".into()).into(),
        );
    }
    let mut selected = Vec::new();
    for candidate in &snapshot.workers {
        if workers.contains(&candidate.target_id) {
            selected.push(Target::Worker(candidate));
        }
    }
    for candidate in &snapshot.workdirs {
        if workdirs.contains(&candidate.target_id) {
            selected.push(Target::Workdir(candidate));
        }
    }
    for id in workers
        .iter()
        .filter(|id| !snapshot.workers.iter().any(|c| c.target_id == **id))
        .chain(
            workdirs
                .iter()
                .filter(|id| !snapshot.workdirs.iter().any(|c| c.target_id == **id)),
        )
    {
        selected.push(Target::Missing(id));
    }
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
            operation_id: None,
        }
    }
}

pub(super) async fn execute(
    api: &WorkspaceApi,
    runtime: &str,
    request: ExecuteRuntimeCleanupRequest,
    context: &WorkerOperationContext,
) -> ApiResult<Batch> {
    let key = Receipt::authorize(api, runtime, &request, context).await?;
    if let Some(saved) = key.load(api).await? {
        context.authorize_workspace(api).await?;
        return Ok(saved);
    }
    let snapshot = plan(api, runtime).await?;
    dispatch(
        api,
        runtime,
        request,
        context,
        key,
        &snapshot,
        remove_worker,
        plan(api, runtime),
    )
    .await
}

async fn dispatch(
    api: &WorkspaceApi,
    runtime: &str,
    request: ExecuteRuntimeCleanupRequest,
    context: &WorkerOperationContext,
    key: Receipt,
    snapshot: &RuntimeCleanupPlanResponse,
    worker_action: impl AsyncFn(
        &WorkspaceApi,
        &WorkerOperationContext,
        &CleanupWorkerCandidate,
        ChildBinding,
        &mut Item,
    ) -> ApiResult<()>,
    observe: impl Future<Output = ApiResult<RuntimeCleanupPlanResponse>>,
) -> ApiResult<Batch> {
    let targets = selection(snapshot, &request)?;
    let stale = request.expected_plan_digest != snapshot.digest;
    let mut batch = Batch {
        batch_id: key.id.clone(),
        workspace_id: key.workspace.clone(),
        runtime_id: runtime.to_owned(),
        executed_at: now_registry_timestamp(),
        results: targets.iter().map(Target::pending).collect(),
        batch_error: Some("execution_incomplete".into()),
        plan_after: None,
        plan_after_error: Some("not_observed".into()),
        diagnostics: vec![],
    };
    if stale {
        batch.batch_error = Some("workspace_cleanup_plan_stale".into());
        for row in &mut batch.results {
            row.action = None;
            row.message = "Preview changed before admission".into();
        }
    }
    context.authorize_workspace(api).await?;
    if !key.save(&batch, true).await? {
        return lookup(api, runtime, request, context).await;
    }
    if stale {
        return Err(cleanup_api_error(
            runtime,
            "workspace_cleanup_plan_stale",
            "cleanup candidates or blockers changed; refresh the preview before executing",
        ));
    }
    let mut failure = None;
    for (index, target) in targets.iter().enumerate() {
        if matches!(target, Target::Missing(_)) {
            batch.batch_error = Some("workspace_cleanup_target_not_executed".into());
            break;
        }
        context.authorize_workspace(api).await?;
        let mut item = batch.results[index].clone();
        item.status = "unknown".into();
        item.message = "Removal outcome unconfirmed; do not resend".into();
        let request_id = format!("{}:{index}", key.id);
        let requester = format!("runtime-cleanup:{runtime}");
        if matches!(
            item.action,
            Some(CleanupTargetKind::WorkdirCleanCleanup | CleanupTargetKind::WorkdirRecordDelete)
        ) {
            item.operation_id = Some(crate::workdir_removal::workdir_removal_request_id(
                &key.workspace,
                &requester,
                &request_id,
            )?);
        }
        let previous = std::mem::replace(&mut batch.results[index], item);
        if !matches!(key.save(&batch, false).await, Ok(true)) {
            batch.results[index] = previous;
            batch.batch_error = Some("receipt_unavailable".into());
            context.authorize_workspace(api).await?;
            return Ok(batch);
        }
        let item = &mut batch.results[index];
        let outcome = match target {
            Target::Worker(candidate) => {
                let binding = ChildBinding {
                    key: key.clone(),
                    index,
                    worker: RuntimeWorkerRef::new(runtime, &candidate.runtime_worker_id),
                    operation: Default::default(),
                };
                let result = worker_action(api, context, candidate, binding.clone(), item).await;
                item.operation_id = binding.operation.get().cloned();
                result
            }
            Target::Workdir(candidate) => {
                remove_workdir(api, candidate, requester, request_id, item).await
            }
            Target::Missing(_) => unreachable!(),
        };
        if let Err(error) = outcome {
            describe_failure(item, &error.error);
            batch.batch_error = Some("target_failed".into());
            failure = Some(error);
            break;
        }
        // Do not wait for the next target's authorization or an inventory read
        // before checkpointing a returned result (including a local retention).
        if index + 1 < targets.len() && !matches!(key.save(&batch, false).await, Ok(true)) {
            batch.batch_error = Some("receipt_unavailable".into());
            context.authorize_workspace(api).await?;
            return Ok(batch);
        }
    }
    if batch.batch_error.as_deref() == Some("execution_incomplete") {
        batch.batch_error = batch
            .results
            .iter()
            .any(|i| matches!(i.status.as_str(), "attention_required" | "unknown"))
            .then(|| "target_attention_required".to_owned());
    }
    if !matches!(key.save(&batch, false).await, Ok(true)) {
        batch.batch_error = Some("receipt_unavailable".into());
        context.authorize_workspace(api).await?;
        return Ok(batch);
    }
    context.authorize_workspace(api).await?;
    // Keep the original single-target Problem Details and logging contracts.
    // The same request also has a read-only receipt, even for these failures.
    if batch.results.len() == 1
        && let Some(error) = failure
    {
        if let Error::RuntimeControlFailed {
            cause:
                cause @ (protocol::control_failure::RuntimeControlCause::RemovalBlocked
                | protocol::control_failure::RuntimeControlCause::RemovalNotStopped),
            ..
        } = error.error
        {
            let response = worker_remove_control_response(cause);
            return Err(cleanup_api_error(
                runtime,
                "workspace_cleanup_worker_removal_rejected",
                &response.body,
            ));
        }
        return Err(error);
    }
    let observation = observe.await;
    finish_observation(&key, &mut batch, observation).await;
    context.authorize_workspace(api).await?;
    Ok(batch)
}

pub(super) const WORKDIR_OBSERVATION_UNAVAILABLE: &str =
    "workspace_cleanup_runtime_observation_unavailable";

async fn finish_observation(
    key: &Receipt,
    batch: &mut Batch,
    observation: ApiResult<RuntimeCleanupPlanResponse>,
) {
    // A receipt must not replay an old inventory as if it were current.
    batch.plan_after_error = match &observation {
        Ok(snapshot) => snapshot
            .diagnostics
            .iter()
            .any(|d| d.code == WORKDIR_OBSERVATION_UNAVAILABLE)
            .then(|| WORKDIR_OBSERVATION_UNAVAILABLE.into()),
        Err(err) => Some(
            match &err.error {
                Error::Store(_) => "cleanup_plan_store_unavailable",
                Error::RuntimeControlFailed { cause, .. } => cause.reason(),
                _ => "cleanup_plan_unavailable",
            }
            .into(),
        ),
    };
    if !matches!(key.save(batch, false).await, Ok(true)) {
        batch.batch_error = Some("observation_receipt_unavailable".into());
    }
    if let Ok(plan) = observation {
        batch.diagnostics = plan.diagnostics.clone();
        batch.plan_after = Some(plan);
    }
}

async fn remove_worker(
    api: &WorkspaceApi,
    context: &WorkerOperationContext,
    c: &CleanupWorkerCandidate,
    child: ChildBinding,
    item: &mut Item,
) -> ApiResult<()> {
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
    let worker = child.worker.clone();
    let result = WorkspaceWorker::resolve_async(api, &worker.runtime_id, &worker.worker_id)
        .await?
        .delete_cleanup_target(context, c, Some(child))
        .await?;
    if result.removed {
        api.workdir_session_locks
            .lock()
            .expect("Workdir session lock registry poisoned")
            .remove(&worker);
    } else if result.observation().is_none() {
        return Err(Error::Store("Missing Worker removal observation".into()).into());
    }
    worker_result(item, result.observation());
    Ok(())
}

fn worker_result(item: &mut Item, removal: Option<server_api::WorkerRemovalObservation>) {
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
    requester: String,
    request_id: String,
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
                        &requester,
                        &request_id,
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
    // The store checks the materialization fingerprint, request and all
    // authority guards in the reservation transaction, including on replay.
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
    run_workdir_removal(api,child,false,provider,|child| {
        api.config_store.commit_workdir_removal_removed(child).map_err(|_|Error::RuntimeOperationFailed{
            runtime_id:c.runtime_id.clone(), code:PROVIDER_CONFIRMED.into(),
            message:"Provider confirmed absence; Backend metadata commit is unconfirmed. Check the original operation.".into(),
        })
    }).map(|child|workdir_removal_response(&child))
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
            matches!(cause, Cause::RemovalBlocked | Cause::RemovalNotStopped),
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
            (
                matches!(
                    reason,
                    "worker_not_found"
                        | "worker_removal_operation_changed"
                        | "worker_removal_conflict"
                        | "invalid_worker_remove"
                        | "journal_handoff_incomplete"
                ),
                reason.to_string(),
            )
        }
        Error::RuntimeOperationFailed { code, message, .. } if code == PROVIDER_CONFIRMED => {
            (false, format!("{code}: {message}"))
        }
        Error::RuntimeOperationFailed { code, .. }
            if code == RESERVATION_DENIED || code == "workspace_cleanup_workdir_blocked" =>
        {
            item.operation_id = None;
            (true, code.clone())
        }
        Error::RuntimeOperationFailed { code, .. } if code.starts_with("workspace_cleanup_") => (
            code != "workspace_cleanup_worker_removal_failed",
            code.clone(),
        ),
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
