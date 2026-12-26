//! Transaction-local External Workdir cleanup persistence. No provider or
//! Runtime I/O. The caller must roll back the transaction on any error.

use protocol::background_failure::BackgroundFailure;
use runtime_api::WorkerWorkdirAttachmentsOperationObservation;
use server_api::ExternalWorkdirGrantResponse;
use tokio_postgres::{Row, Transaction};
use worker_runtime::catalog::LogicalWorkdirAttachment;

use super::{
    catalog::PostgresCatalog, unavailable, workdir::lock_workdir,
    workdir_links::list_worker_workdir_links_on, worker_lifecycle::lock_worker_authority,
};
use crate::{
    Error, Result,
    grant_cleanup_operation::{
        CleanupAdmission, CleanupOperation, CleanupRequest, CleanupResourceSnapshot,
        CleanupResourceTarget, LoadedCleanupIntent, LoadedCleanupOperation, conflict,
        decode_intent, decode_resource_owner, encode_intent, legacy_observation_only,
        valid_request, validate_runtime_receipt,
    },
    hosts::RuntimeOperationStatus,
};

struct Grant {
    workdir: String,
    provider: String,
    generation: i64,
    status: String,
    state: String,
    raw: Option<String>,
    owner: Option<String>,
}

impl Grant {
    fn decode(row: Row) -> Result<Self> {
        Ok(Self {
            workdir: row.try_get(0).map_err(unavailable)?,
            provider: row.try_get(1).map_err(unavailable)?,
            generation: row.try_get(2).map_err(unavailable)?,
            status: row.try_get(3).map_err(unavailable)?,
            state: row.try_get(4).map_err(unavailable)?,
            raw: row.try_get(5).map_err(unavailable)?,
            owner: row.try_get(6).map_err(unavailable)?,
        })
    }

    fn generation(&self) -> Result<u64> {
        u64::try_from(self.generation)
            .ok()
            .filter(|g| *g != 0)
            .ok_or_else(conflict)
    }

    fn terminal(&self) -> bool {
        matches!(self.status.as_str(), "revoked" | "expired")
    }
}

async fn grant_for_update(tx: &Transaction<'_>, workspace: &str, grant: &str) -> Result<Grant> {
    grant_for_update_opt(tx, workspace, grant)
        .await?
        .ok_or_else(conflict)
}

async fn grant_for_update_opt(
    tx: &Transaction<'_>,
    workspace: &str,
    grant: &str,
) -> Result<Option<Grant>> {
    tx.query_opt(
        "SELECT workdir_id,provider_instance_id,generation,status,cleanup_state,
                cleanup_error,resource_owner FROM external_workdir_grants
         WHERE workspace_id=$1 AND grant_id=$2 FOR UPDATE",
        &[&workspace, &grant],
    )
    .await
    .map_err(unavailable)?
    .map(Grant::decode)
    .transpose()
}

/// Call only for a row changed from nonterminal to revoked/expired by this
/// top-level transaction, using the transition's `updated_at`. Not a legacy backfill.
/// The grant lock fences live attach via the owner trigger. Do not acquire a
/// Workdir advisory lock here: attach may already hold it and wait for the grant.
pub(super) async fn install_fresh_fence_intent(
    tx: &Transaction<'_>,
    workspace: &str,
    grant: &str,
    now: &str,
) -> Result<()> {
    // The timestamp is not proof of freshness. Require a version written by
    // this transaction as well; an old terminal row with coincidentally the
    // same timestamp cannot be turned into a new dispatch intent.
    let row = Grant::decode(
        tx.query_opt(
            "SELECT workdir_id,provider_instance_id,generation,status,cleanup_state,
                cleanup_error,resource_owner FROM external_workdir_grants
         WHERE workspace_id=$1 AND grant_id=$2 AND status IN ('revoked','expired')
           AND cleanup_state='pending' AND cleanup_error IS NULL AND updated_at=$3
           AND xmin=pg_current_xact_id_if_assigned()::xid FOR UPDATE",
            &[&workspace, &grant, &now],
        )
        .await
        .map_err(unavailable)?
        .ok_or_else(conflict)?,
    )?;
    // An unknown owner stays unknown; an attached locator survives link/Worker
    // deletion. Never infer never-attached from a missing link.
    let snapshot = owner_snapshot(tx, workspace, &row).await?;
    let raw = encode_intent(
        workspace,
        grant,
        &row.provider,
        row.generation()?,
        &row.workdir,
        snapshot,
    )?;
    save(tx, workspace, grant, &row, &raw, "pending", now).await
}

async fn save(
    tx: &Transaction<'_>,
    workspace: &str,
    grant: &str,
    row: &Grant,
    raw: &str,
    state: &str,
    now: &str,
) -> Result<()> {
    let changed = tx.execute(
        "UPDATE external_workdir_grants SET cleanup_error=$3,cleanup_state=$4,cleanup_updated_at=$5
         WHERE workspace_id=$1 AND grant_id=$2 AND workdir_id=$6 AND provider_instance_id=$7
           AND generation=$8 AND status=$9 AND status IN ('revoked','expired') AND cleanup_state=$10
           AND cleanup_error IS NOT DISTINCT FROM $11 AND resource_owner IS NOT DISTINCT FROM $12",
        &[&workspace, &grant, &raw, &state, &now, &row.workdir, &row.provider, &row.generation,
          &row.status, &row.state, &row.raw, &row.owner],
    ).await.map_err(unavailable)?;
    if changed != 1 {
        return Err(conflict());
    }
    Ok(())
}

async fn owner_snapshot(
    tx: &Transaction<'_>,
    workspace: &str,
    row: &Grant,
) -> Result<Option<CleanupResourceSnapshot>> {
    let snapshot = decode_resource_owner(row.owner.as_deref())?;
    // For a known owner, a current link must be exactly the retained lifetime.
    // In particular, neither NULL nor a never-attached marker plus a link can
    // authorize cleanup. Read without row locks in this transaction: the link
    // owner's attach trigger takes the grant lock, not the other way around.
    let links = tx
        .query(
            "SELECT runtime_id,worker_id,alias,connection_id,unlinked_at IS NULL
         FROM worker_workdir_links WHERE workspace_id=$1 AND workdir_id=$2
           AND (unlinked_at IS NULL OR $3) LIMIT 2",
            &[
                &workspace,
                &row.workdir,
                &snapshot.as_ref().is_some_and(|s| s.target.is_none()),
            ],
        )
        .await
        .map_err(unavailable)?;
    for link in links {
        let target = snapshot
            .as_ref()
            .and_then(|s| s.target.as_ref())
            .ok_or_else(conflict)?;
        check_link(&link, target)?;
    }
    Ok(snapshot)
}

fn check_link(link: &Row, target: &CleanupResourceTarget) -> Result<()> {
    if link.try_get::<_, &str>(0).map_err(unavailable)? != target.worker.runtime_id
        || link.try_get::<_, &str>(1).map_err(unavailable)? != target.worker.worker_id
        || link.try_get::<_, &str>(2).map_err(unavailable)? != target.alias
        || link.try_get::<_, &str>(3).map_err(unavailable)? != target.connection_id
        || !link.try_get::<_, bool>(4).map_err(unavailable)?
    {
        return Err(conflict());
    }
    Ok(())
}

fn check_binding(row: &Grant, request: &CleanupRequest) -> Result<()> {
    if !row.terminal()
        || row.workdir != request.working_directory_id
        || row.provider != request.provider_instance_id
        || row.generation()? != request.grant_generation
    {
        return Err(conflict());
    }
    Ok(())
}

fn check_intent(
    row: &Grant,
    workspace: &str,
    grant: &str,
    intent: &LoadedCleanupIntent,
) -> Result<()> {
    if !row.terminal()
        || row.state != "pending"
        || !intent.matches_binding(
            workspace,
            grant,
            &row.provider,
            row.generation()?,
            &row.workdir,
        )
    {
        return Err(conflict());
    }
    Ok(())
}

/// Read only. A saved locator is diagnostic; compare it again under mutation
/// locks before authorizing release. Legacy category/failure data is not intent.
pub(super) async fn read_intent(
    tx: &Transaction<'_>,
    workspace: &str,
    grant: &str,
) -> Result<Option<LoadedCleanupIntent>> {
    let row = tx
        .query_opt(
            "SELECT workdir_id,provider_instance_id,generation,status,cleanup_state,
                cleanup_error,resource_owner FROM external_workdir_grants
         WHERE workspace_id=$1 AND grant_id=$2 AND cleanup_state='pending'",
            &[&workspace, &grant],
        )
        .await
        .map_err(unavailable)?;
    let Some(row) = row.map(Grant::decode).transpose()? else {
        return Ok(None);
    };
    let intent = decode_intent(row.raw.clone())?;
    if let Some(intent) = &intent {
        check_intent(&row, workspace, grant, intent)?;
    }
    Ok(intent)
}

pub(super) async fn append_intent_failures(
    tx: &Transaction<'_>,
    expected: &LoadedCleanupIntent,
    failures: &[BackgroundFailure],
    now: &str,
) -> Result<LoadedCleanupIntent> {
    let (workspace, grant, _) = expected.identity();
    let row = grant_for_update(tx, workspace, grant).await?;
    check_intent(&row, workspace, grant, expected)?;
    if row.raw.as_deref() != Some(expected.raw()) {
        return Err(conflict());
    }
    let saved = expected.with_failures(failures)?;
    save(tx, workspace, grant, &row, saved.raw(), "pending", now).await?;
    Ok(saved)
}

/// Live or retired operation evidence. Neither read nor exact begin reentry
/// acquires an effect owner. Retired results are immutable and never dispatch.
pub(super) async fn read(
    tx: &Transaction<'_>,
    workspace: &str,
    grant: &str,
) -> Result<Option<LoadedCleanupOperation>> {
    // One statement so a concurrent retirement cannot hide both representations.
    let row = tx
        .query_opt(
            "SELECT workdir_id,provider_instance_id,generation,status,cleanup_state,cleanup_error,
                resource_owner,NULL::text AS response_json
         FROM external_workdir_grants WHERE workspace_id=$1 AND grant_id=$2
         UNION ALL
         SELECT workdir_id,'',0::bigint,'','completed',cleanup_document,NULL,response_json
         FROM external_workdir_cleanup_receipts WHERE workspace_id=$1 AND grant_id=$2",
            &[&workspace, &grant],
        )
        .await
        .map_err(unavailable)?;
    let Some(row) = row else {
        return Ok(None);
    };
    let receipt: Option<String> = row.try_get(7).map_err(unavailable)?;
    let row = Grant::decode(row)?;
    if let Some(response_raw) = receipt {
        let (saved, _) = decode_retired_receipt(
            workspace,
            grant,
            &row.workdir,
            row.raw.ok_or_else(conflict)?,
            &response_raw,
        )?;
        return Ok(Some(saved));
    }
    if let Some(intent) = decode_intent(row.raw.clone())? {
        check_intent(&row, workspace, grant, &intent)?;
        return Ok(None);
    }
    if legacy_observation_only(row.raw.as_deref()) {
        return Ok(None);
    }
    let saved = LoadedCleanupOperation::decode(row.raw.clone().ok_or_else(conflict)?)?;
    let operation = saved.operation();
    let request = &operation.request;
    if request.workspace_id != workspace || request.grant_id != grant {
        return Err(conflict());
    }
    check_binding(&row, request)?;
    check_state(&row, operation)?;
    Ok(Some(saved))
}

fn decode_retired_receipt(
    workspace: &str,
    grant: &str,
    workdir: &str,
    raw: String,
    response_raw: &str,
) -> Result<(LoadedCleanupOperation, ExternalWorkdirGrantResponse)> {
    let saved = LoadedCleanupOperation::decode(raw)?;
    let response: ExternalWorkdirGrantResponse =
        serde_json::from_str(response_raw).map_err(|_| {
            Error::RegistryInconsistency("External cleanup receipt cannot be read".into())
        })?;
    if response.workspace_id != workspace
        || response.grant_id != grant
        || response.working_directory_id != workdir
    {
        return Err(conflict());
    }
    check_receipt_response(saved.operation(), &response)?;
    Ok((saved, response))
}

async fn reservations_exist(tx: &Transaction<'_>, workspace: &str, workdir: &str) -> Result<bool> {
    tx.query_one(
        "SELECT EXISTS (SELECT 1 FROM worker_workdir_attachment_reservations
                         WHERE workspace_id=$1 AND workdir_id=$2)",
        &[&workspace, &workdir],
    )
    .await
    .map_err(unavailable)?
    .try_get(0)
    .map_err(unavailable)
}

// Match the lock order of link/lifecycle writers. The caller's Host Worker
// fence must separately span any observe/close/dispatch interval; these PG
// locks protect the DB snapshot only and must not span Runtime I/O.
async fn lock_request(tx: &Transaction<'_>, request: &CleanupRequest) -> Result<Grant> {
    if let Some(target) = &request.target {
        lock_worker_authority(tx, &request.workspace_id, &target.worker.worker_id).await?;
    }
    lock_workdir(tx, &request.workspace_id, &request.working_directory_id).await?;
    let row = grant_for_update(tx, &request.workspace_id, &request.grant_id).await?;
    check_binding(&row, request)?;
    Ok(row)
}

async fn check_target(
    tx: &Transaction<'_>,
    row: &Grant,
    request: &CleanupRequest,
    active_allowed: bool,
) -> Result<()> {
    let workspace = &request.workspace_id;
    let workdir = &request.working_directory_id;
    if reservations_exist(tx, workspace, workdir).await? {
        return Err(conflict());
    }
    let owner = owner_snapshot(tx, workspace, row)
        .await?
        .ok_or_else(conflict)?;
    match (&request.target, &owner.target) {
        (None, None) => Ok(()), // owner_snapshot already checked all link history
        (Some(target), Some(owner))
            if target.worker == owner.worker
                && target.alias == owner.alias
                && target.connection_id == owner.connection_id =>
        {
            // An absent Workdir link is not authority to close a new session
            // occupying its old alias on a different Workdir.
            let active = tx.query_opt(
                "SELECT workdir_id,connection_id FROM worker_workdir_links
                 WHERE workspace_id=$1 AND runtime_id=$2 AND worker_id=$3 AND alias=$4 AND unlinked_at IS NULL",
                &[workspace, &target.worker.runtime_id, &target.worker.worker_id, &target.alias],
            ).await.map_err(unavailable)?;
            if let Some(active) = active {
                if !active_allowed
                    || active.try_get::<_, &str>(0).map_err(unavailable)? != workdir
                    || active.try_get::<_, &str>(1).map_err(unavailable)? != target.connection_id
                {
                    return Err(conflict());
                }
            }
            Ok(())
        }
        _ => Err(conflict()),
    }
}

fn check_state(row: &Grant, operation: &CleanupOperation) -> Result<()> {
    if row.state
        != if operation.settled {
            "completed"
        } else {
            "pending"
        }
    {
        return Err(conflict());
    }
    Ok(())
}

pub(super) async fn begin(
    tx: &Transaction<'_>,
    request: &CleanupRequest,
    failures: &[BackgroundFailure],
    now: &str,
) -> Result<CleanupAdmission> {
    if !valid_request(request) {
        return Err(Error::InvalidInput(
            "Invalid External cleanup request".into(),
        ));
    }
    let row = lock_request(tx, request).await?;
    let raw = row.raw.clone().ok_or_else(conflict)?;
    let Some(intent) = decode_intent(Some(raw.clone()))? else {
        let existing = LoadedCleanupOperation::decode(raw)?;
        check_state(&row, existing.operation())?;
        if existing.operation().request != *request {
            return Err(conflict());
        }
        return Ok(CleanupAdmission::Existing(existing));
    };
    check_intent(&row, &request.workspace_id, &request.grant_id, &intent)?;
    if !intent.resource_snapshot_known() {
        return Err(conflict());
    }
    // Match both the fence-time locator and the current durable owner before
    // admitting. Dormant/legacy grants cannot manufacture a fresh owner.
    match (intent.resource_target(), &request.target) {
        (None, None) => (),
        (Some(loc), Some(target))
            if loc.worker == target.worker
                && loc.alias == target.alias
                && loc.connection_id == target.connection_id =>
        {
            ()
        }
        _ => return Err(conflict()),
    }
    check_target(tx, &row, request, true).await?;
    let saved = intent.admit(request, failures)?;
    save(
        tx,
        &request.workspace_id,
        &request.grant_id,
        &row,
        saved.raw(),
        "pending",
        now,
    )
    .await?;
    Ok(CleanupAdmission::Admitted(saved))
}

async fn current_operation(
    tx: &Transaction<'_>,
    expected: &LoadedCleanupOperation,
) -> Result<Grant> {
    let operation = expected.operation();
    let row = lock_request(tx, &operation.request).await?;
    if row.raw.as_deref() != Some(expected.raw()) {
        return Err(conflict());
    }
    check_state(&row, operation)?;
    Ok(row)
}

async fn save_operation(
    tx: &Transaction<'_>,
    row: &Grant,
    operation: CleanupOperation,
    now: &str,
) -> Result<LoadedCleanupOperation> {
    let saved = LoadedCleanupOperation::encode(operation)?;
    let op = saved.operation();
    let request = &op.request;
    check_binding(row, request)?;
    save(
        tx,
        &request.workspace_id,
        &request.grant_id,
        row,
        saved.raw(),
        if op.settled { "completed" } else { "pending" },
        now,
    )
    .await?;
    Ok(saved)
}

async fn releasable(tx: &Transaction<'_>, expected: &LoadedCleanupOperation) -> Result<Grant> {
    let op = expected.operation();
    if op.release_confirmed || op.runtime_dispatched || op.settled {
        return Err(conflict());
    }
    let row = current_operation(tx, expected).await?;
    check_target(tx, &row, &op.request, true).await?;
    Ok(row)
}

/// Validates only the exact saved release target. The caller holds the existing
/// Worker effect guard and must release these DB locks before closing the session.
pub(super) async fn validate_release(
    tx: &Transaction<'_>,
    expected: &LoadedCleanupOperation,
) -> Result<()> {
    releasable(tx, expected).await.map(|_| ())
}

/// After confirmed close, atomically unlink only the frozen connection and
/// record release. The caller still holds the same Worker effect guard.
pub(super) async fn confirm_release(
    tx: &Transaction<'_>,
    expected: &LoadedCleanupOperation,
    now: &str,
) -> Result<LoadedCleanupOperation> {
    let row = releasable(tx, expected).await?;
    let mut op = expected.operation().clone();
    let request = &op.request;
    if let Some(target) = &request.target {
        tx.execute(
            "UPDATE worker_workdir_links SET unlinked_at=$7
             WHERE workspace_id=$1 AND workdir_id=$2 AND runtime_id=$3 AND worker_id=$4
               AND alias=$5 AND connection_id=$6 AND unlinked_at IS NULL",
            &[
                &request.workspace_id,
                &request.working_directory_id,
                &target.worker.runtime_id,
                &target.worker.worker_id,
                &target.alias,
                &target.connection_id,
                &now,
            ],
        )
        .await
        .map_err(unavailable)?;
    }
    // Zero affected rows alone is not proof of absence or of successful unlink.
    check_target(tx, &row, request, false).await?;
    op.release_confirmed = true;
    save_operation(tx, &row, op, now).await
}

async fn cleanup_attachments(
    tx: &Transaction<'_>,
    request: &CleanupRequest,
    exclude_released_workdir: bool,
) -> Result<Vec<LogicalWorkdirAttachment>> {
    let mut attachments = Vec::new();
    let Some(target) = &request.target else {
        return Ok(attachments);
    };
    let workspace = &request.workspace_id;
    for link in list_worker_workdir_links_on(tx, workspace, &target.worker).await? {
        if exclude_released_workdir && link.workdir_id == request.working_directory_id {
            continue;
        }
        let kind: String = tx
            .query_one(
                "SELECT source_kind FROM workdir_registry WHERE workspace_id=$1 AND workdir_id=$2",
                &[workspace, &link.workdir_id],
            )
            .await
            .map_err(unavailable)?
            .try_get(0)
            .map_err(unavailable)?;
        if kind != "workspace_config" {
            attachments.push(LogicalWorkdirAttachment {
                alias: workdir::WorkdirAttachmentAlias::new(link.alias).map_err(|_| conflict())?,
                working_directory_id: link.workdir_id,
                capabilities: link.capabilities,
            });
        }
    }
    attachments.sort_by(|a, b| a.alias.as_str().cmp(b.alias.as_str()));
    Ok(attachments)
}

/// Read the post-release attachment set while the frozen link can still be
/// active. Admission and dispatch recheck ownership separately; this read
/// neither admits cleanup nor gives permission to close or dispatch.
async fn freeze_attachments(
    tx: &Transaction<'_>,
    intent: &LoadedCleanupIntent,
    request: &CleanupRequest,
) -> Result<Vec<LogicalWorkdirAttachment>> {
    let row = lock_request(tx, request).await?;
    let target = request.target.as_ref().ok_or_else(conflict)?;
    let locator = intent.resource_target().ok_or_else(conflict)?;
    if row.raw.as_deref() != Some(intent.raw())
        || target.worker != locator.worker
        || target.connection_id != locator.connection_id
        || target.alias != locator.alias
    {
        return Err(conflict());
    }
    check_intent(&row, &request.workspace_id, &request.grant_id, intent)?;
    check_target(tx, &row, request, true).await?;
    cleanup_attachments(tx, request, true).await
}

async fn check_attachments(
    tx: &Transaction<'_>,
    request: &CleanupRequest,
    attachments: &[LogicalWorkdirAttachment],
) -> Result<()> {
    let current = cleanup_attachments(tx, request, false).await?;
    let mut requested = attachments.to_vec();
    requested.sort_by(|a, b| a.alias.as_str().cmp(b.alias.as_str()));
    if current != requested {
        return Err(conflict());
    }
    Ok(())
}

/// A new, committed checkpoint is prerequisite to a first dispatch only. An
/// already-dispatched or settled preimage can never mark a new dispatch.
pub(super) async fn mark_runtime_dispatched(
    tx: &Transaction<'_>,
    expected: &LoadedCleanupOperation,
    now: &str,
) -> Result<LoadedCleanupOperation> {
    let mut op = expected.operation().clone();
    if op.observation_only
        || !op.release_confirmed
        || op.runtime_dispatched
        || op.settled
        || op.request.runtime_request().is_none()
    {
        return Err(conflict());
    }
    let row = current_operation(tx, expected).await?;
    check_target(tx, &row, &op.request, false).await?;
    let target = op.request.target.as_ref().ok_or_else(conflict)?;
    check_attachments(tx, &op.request, &target.logical_workdir_attachments).await?;
    op.runtime_dispatched = true;
    save_operation(tx, &row, op, now).await
}

pub(super) async fn record_runtime_observation(
    tx: &Transaction<'_>,
    expected: &LoadedCleanupOperation,
    status: RuntimeOperationStatus,
    failures: &[BackgroundFailure],
    now: &str,
) -> Result<LoadedCleanupOperation> {
    let mut op = expected.operation().clone();
    if !op.release_confirmed || !op.runtime_dispatched || op.runtime_status.is_some() || op.settled
    {
        return Err(conflict());
    }
    let row = current_operation(tx, expected).await?;
    op.runtime_status = Some(status);
    op.append_failures(failures);
    save_operation(tx, &row, op, now).await
}

pub(super) async fn append_failures(
    tx: &Transaction<'_>,
    expected: &LoadedCleanupOperation,
    failures: &[BackgroundFailure],
    now: &str,
) -> Result<LoadedCleanupOperation> {
    let mut op = expected.operation().clone();
    let row = current_operation(tx, expected).await?;
    op.append_failures(failures);
    save_operation(tx, &row, op, now).await
}

/// Only an undispatched request can change. The caller has the Worker effect
/// guard and obtained the supplied generation from its current exact Runtime.
pub(super) async fn refresh_runtime_request(
    tx: &Transaction<'_>,
    expected: &LoadedCleanupOperation,
    generation: &str,
    attachments: &[LogicalWorkdirAttachment],
    now: &str,
) -> Result<LoadedCleanupOperation> {
    let mut op = expected.operation().clone();
    if op.observation_only
        || op.runtime_dispatched
        || !op.release_confirmed
        || op.settled
        || generation.is_empty()
    {
        return Err(conflict());
    }
    let row = current_operation(tx, expected).await?;
    check_target(tx, &row, &op.request, false).await?;
    check_attachments(tx, &op.request, attachments).await?;
    let target = op.request.target.as_mut().ok_or_else(conflict)?;
    target.expected_generation = Some(generation.into());
    target.logical_workdir_attachments = attachments.to_vec();
    op.request.operation_id = uuid::Uuid::now_v7().to_string();
    save_operation(tx, &row, op, now).await
}

/// The authenticated Runtime ID accompanies its exact receipt observation. For
/// no target, only a provably never-attached grant and no observation are valid.
pub(super) async fn settle(
    tx: &Transaction<'_>,
    expected: &LoadedCleanupOperation,
    observation: Option<(&str, &WorkerWorkdirAttachmentsOperationObservation)>,
    now: &str,
) -> Result<LoadedCleanupOperation> {
    let mut op = expected.operation().clone();
    if !op.release_confirmed || op.settled {
        return Err(conflict());
    }
    let row = current_operation(tx, expected).await?;
    check_target(tx, &row, &op.request, false).await?;
    match (&op.request.target, observation) {
        (None, None) => (),
        (Some(target), Some((runtime, observed))) if runtime == target.worker.runtime_id => {
            validate_runtime_receipt(&op, observed)?;
            check_attachments(tx, &op.request, &target.logical_workdir_attachments).await?;
        }
        _ => return Err(conflict()),
    }
    op.settled = true;
    save_operation(tx, &row, op, now).await
}

/// The caller has confirmed provider/session release and current Runtime
/// resource absence under the Worker effect guard. Record present-state absence
/// without upgrading the historical dispatch observation into a receipt.
pub(super) async fn settle_resources(
    tx: &Transaction<'_>,
    expected: &LoadedCleanupOperation,
    attachments: &[LogicalWorkdirAttachment],
    now: &str,
) -> Result<LoadedCleanupOperation> {
    let mut op = expected.operation().clone();
    if !op.release_confirmed || op.settled {
        return Err(conflict());
    }
    let row = current_operation(tx, expected).await?;
    check_target(tx, &row, &op.request, false).await?;
    check_attachments(tx, &op.request, attachments).await?;
    op.resources_absent = true;
    op.settled = true;
    save_operation(tx, &row, op, now).await
}

fn check_receipt_response(
    operation: &CleanupOperation,
    response: &ExternalWorkdirGrantResponse,
) -> Result<()> {
    let request = &operation.request;
    if !operation.settled
        || !operation.release_confirmed
        || response.workspace_id != request.workspace_id
        || response.grant_id != request.grant_id
        || response.working_directory_id != request.working_directory_id
        || response.provider_instance_id != request.provider_instance_id
        || response.generation != request.grant_generation
        || !matches!(response.status.as_str(), "revoked" | "expired")
        || response.cleanup_state != "completed"
    {
        return Err(conflict());
    }
    Ok(())
}

/// Retire only the live, completed preimage. Never consume a reservation,
/// delete a provider resource, or overwrite a receipt on reentry.
/// `Ok(false)` means the registration remains occupied.
pub(super) async fn retire(
    tx: &Transaction<'_>,
    expected: &LoadedCleanupOperation,
    response: &ExternalWorkdirGrantResponse,
    now: &str,
) -> Result<bool> {
    let op = expected.operation();
    check_receipt_response(op, response)?;
    let request = &op.request;
    let workspace = &request.workspace_id;
    let grant = &request.grant_id;
    let workdir = &request.working_directory_id;
    let row = current_operation(tx, expected).await?;
    if row.status != response.status {
        return Err(conflict());
    }
    let occupied: bool = tx
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM worker_workdir_links
                        WHERE workspace_id=$1 AND workdir_id=$2 AND unlinked_at IS NULL)
             OR EXISTS (SELECT 1 FROM worker_workdir_attachment_reservations
                        WHERE workspace_id=$1 AND workdir_id=$2)",
            &[workspace, workdir],
        )
        .await
        .map_err(unavailable)?
        .try_get(0)
        .map_err(unavailable)?;
    if occupied {
        return Ok(false);
    }
    // The durable grant owner must still match settlement. A different
    // Workdir's alias now in use is immaterial to this registry-only deletion.
    let owner = owner_snapshot(tx, workspace, &row)
        .await?
        .ok_or_else(conflict)?;
    match (owner.target.as_ref(), request.target.as_ref()) {
        (None, None) => (),
        (Some(owner), Some(target))
            if owner.worker == target.worker
                && owner.alias == target.alias
                && owner.connection_id == target.connection_id =>
        {
            ()
        }
        _ => return Err(conflict()),
    }
    let response_raw = serde_json::to_string(response)
        .map_err(|_| Error::Store("External cleanup receipt encoding failed".into()))?;
    let inserted = tx.execute(
        "INSERT INTO external_workdir_cleanup_receipts
            (workspace_id,grant_id,workdir_id,created_by,cleanup_document,response_json,connection_history_json,retired_at)
         SELECT g.workspace_id,g.grant_id,g.workdir_id,g.created_by,g.cleanup_error,$3,
                COALESCE((SELECT json_agg(json_build_object(
                    'grant_generation',o.grant_generation,'connection_generation',o.connection_generation,
                    'closed_reason',o.closed_reason,'failures_json',o.failures_json,'observed_at',o.observed_at)
                    ORDER BY o.observation_id)::text FROM external_workdir_connection_observations o
                    WHERE o.workspace_id=g.workspace_id AND o.grant_id=g.grant_id), '[]'), $4
         FROM external_workdir_grants g
         WHERE g.workspace_id=$1 AND g.grant_id=$2 AND g.workdir_id=$5 AND g.provider_instance_id=$6
           AND g.generation=$7 AND g.status=$8 AND g.cleanup_state='completed' AND g.cleanup_error=$9
           AND g.resource_owner IS NOT DISTINCT FROM $10",
        &[workspace, grant, &response_raw, &now, workdir, &row.provider, &row.generation, &row.status,
          &expected.raw(), &row.owner],
    ).await.map_err(unavailable)?;
    if inserted != 1 {
        return Err(conflict());
    }
    let removed = tx.execute(
        "DELETE FROM workdir_registry r WHERE r.workspace_id=$1 AND r.workdir_id=$2
           AND r.source_kind='external_grant' AND r.external_grant_id=$3
           AND NOT EXISTS (SELECT 1 FROM worker_workdir_links l
                           WHERE l.workspace_id=r.workspace_id AND l.workdir_id=r.workdir_id AND l.unlinked_at IS NULL)
           AND NOT EXISTS (SELECT 1 FROM worker_workdir_attachment_reservations s
                           WHERE s.workspace_id=r.workspace_id AND s.workdir_id=r.workdir_id)",
        &[workspace, workdir, grant],
    ).await.map_err(unavailable)?;
    if removed != 1 {
        return Err(conflict());
    }
    Ok(true)
}

/// The caller already obtained the terminal projection through its own authority
/// path. The PG preimages, not that projection, prove there are no resources.
async fn retire_never_attached_on(
    tx: &Transaction<'_>,
    terminal: &ExternalWorkdirGrantResponse,
    now: &str,
) -> Result<bool> {
    if !matches!(terminal.status.as_str(), "revoked" | "expired")
        || !matches!(terminal.cleanup_state.as_str(), "pending" | "completed")
    {
        return Ok(false);
    }
    let workspace = &terminal.workspace_id;
    let grant = &terminal.grant_id;
    let workdir = &terminal.working_directory_id;
    let mut response = terminal.clone();
    response.cleanup_state = "completed".into();

    lock_workdir(tx, workspace, workdir).await?;
    let Some(row) = grant_for_update_opt(tx, workspace, grant).await? else {
        // Only a verified receipt can turn an absent live row into a successful
        // reconciliation. Never synthesize evidence or recreate registrations.
        let Some(row) = tx.query_opt(
            "SELECT workdir_id, cleanup_document, response_json FROM external_workdir_cleanup_receipts
             WHERE workspace_id=$1 AND grant_id=$2",
            &[workspace, grant],
        ).await.map_err(unavailable)? else {
            return Ok(false);
        };
        let (_, retired) = decode_retired_receipt(
            workspace,
            grant,
            row.try_get(0).map_err(unavailable)?,
            row.try_get(1).map_err(unavailable)?,
            row.try_get(2).map_err(unavailable)?,
        )?;
        return Ok(retired.working_directory_id == *workdir
            && retired.status == terminal.status
            && retired.provider_instance_id == terminal.provider_instance_id
            && retired.generation == terminal.generation);
    };
    if row.status != terminal.status
        || row.workdir != *workdir
        || row.provider != terminal.provider_instance_id
        || row.generation()? != terminal.generation
    {
        return Err(conflict());
    }
    if !decode_resource_owner(row.owner.as_deref())?.is_some_and(|owner| owner.target.is_none())
        || reservations_exist(tx, workspace, workdir).await?
    {
        return Ok(false);
    }
    let has_history: bool = tx.query_one(
        "SELECT EXISTS (SELECT 1 FROM worker_workdir_links WHERE workspace_id=$1 AND workdir_id=$2)",
        &[workspace, workdir],
    ).await.map_err(unavailable)?.try_get(0).map_err(unavailable)?;
    if has_history || legacy_observation_only(row.raw.as_deref()) {
        return Ok(false);
    }
    let raw = row.raw.clone().ok_or_else(conflict)?;
    let mut op = if let Some(intent) = decode_intent(Some(raw.clone()))? {
        check_intent(&row, workspace, grant, &intent)?;
        if !intent.resource_snapshot_known() || intent.resource_target().is_some() {
            return Ok(false);
        }
        let request = CleanupRequest {
            operation_id: uuid::Uuid::now_v7().to_string(),
            workspace_id: workspace.clone(),
            grant_id: grant.clone(),
            provider_instance_id: row.provider.clone(),
            grant_generation: row.generation()?,
            working_directory_id: workdir.clone(),
            target: None,
        };
        intent.admit(&request, &[])?.operation().clone()
    } else {
        let saved = LoadedCleanupOperation::decode(raw)?;
        let op = saved.operation();
        check_binding(&row, &op.request)?;
        check_state(&row, op)?;
        if op.request.workspace_id != *workspace || op.request.grant_id != *grant {
            return Err(conflict());
        }
        if op.request.target.is_some() || op.observation_only || op.runtime_dispatched {
            return Ok(false);
        }
        if op.settled {
            return retire(tx, &saved, &response, now).await;
        }
        op.clone()
    };

    // No separate confirmation/checkpoint or Runtime receipt is needed: both
    // the fence snapshot and the locked current state prove never attached.
    op.release_confirmed = true;
    op.resources_absent = true;
    op.settled = true;
    let settled = save_operation(tx, &row, op, now).await?;
    if !retire(tx, &settled, &response, now).await? {
        // Do not commit a partial settlement if any retirement check changes.
        return Err(conflict());
    }
    Ok(true)
}

impl PostgresCatalog {
    /// Internal, already-authorized cleanup. Commits no writes when returning
    /// false, including missing/unknown owners, attachments and reservations.
    pub(crate) async fn retire_never_attached_external_workdir(
        &self,
        terminal: &ExternalWorkdirGrantResponse,
        now: &str,
    ) -> Result<bool> {
        self.pool()
            .transact(async |tx| retire_never_attached_on(tx, terminal, now).await)
            .await
    }

    pub(crate) async fn external_workdir_cleanup_intent(
        &self,
        workspace: &str,
        grant: &str,
    ) -> Result<Option<LoadedCleanupIntent>> {
        self.pool()
            .transact(async |tx| read_intent(tx, workspace, grant).await)
            .await
    }

    pub(crate) async fn external_workdir_cleanup_operation(
        &self,
        workspace: &str,
        grant: &str,
    ) -> Result<Option<LoadedCleanupOperation>> {
        self.pool()
            .transact(async |tx| read(tx, workspace, grant).await)
            .await
    }

    pub(crate) async fn append_external_workdir_cleanup_intent_failures(
        &self,
        expected: &LoadedCleanupIntent,
        failures: &[BackgroundFailure],
        now: &str,
    ) -> Result<LoadedCleanupIntent> {
        self.pool()
            .transact(async |tx| append_intent_failures(tx, expected, failures, now).await)
            .await
    }

    pub(crate) async fn freeze_external_workdir_cleanup_attachments(
        &self,
        intent: &LoadedCleanupIntent,
        request: &CleanupRequest,
    ) -> Result<Vec<LogicalWorkdirAttachment>> {
        self.pool()
            .transact(async |tx| freeze_attachments(tx, intent, request).await)
            .await
    }

    pub(crate) async fn begin_external_workdir_cleanup_operation(
        &self,
        request: &CleanupRequest,
        failures: &[BackgroundFailure],
        now: &str,
    ) -> Result<CleanupAdmission> {
        self.pool()
            .transact(async |tx| begin(tx, request, failures, now).await)
            .await
    }

    pub(crate) async fn validate_external_workdir_cleanup_release(
        &self,
        expected: &LoadedCleanupOperation,
    ) -> Result<()> {
        self.pool()
            .transact(async |tx| validate_release(tx, expected).await)
            .await
    }

    pub(crate) async fn confirm_external_workdir_cleanup_release(
        &self,
        expected: &LoadedCleanupOperation,
        now: &str,
    ) -> Result<LoadedCleanupOperation> {
        self.pool()
            .transact(async |tx| confirm_release(tx, expected, now).await)
            .await
    }

    pub(crate) async fn mark_external_workdir_cleanup_runtime_dispatched(
        &self,
        expected: &LoadedCleanupOperation,
        now: &str,
    ) -> Result<LoadedCleanupOperation> {
        self.pool()
            .transact(async |tx| mark_runtime_dispatched(tx, expected, now).await)
            .await
    }

    pub(crate) async fn record_external_workdir_cleanup_runtime_observation(
        &self,
        expected: &LoadedCleanupOperation,
        status: RuntimeOperationStatus,
        failures: &[BackgroundFailure],
        now: &str,
    ) -> Result<LoadedCleanupOperation> {
        self.pool()
            .transact(async |tx| {
                record_runtime_observation(tx, expected, status, failures, now).await
            })
            .await
    }

    pub(crate) async fn append_external_workdir_cleanup_failures(
        &self,
        expected: &LoadedCleanupOperation,
        failures: &[BackgroundFailure],
        now: &str,
    ) -> Result<LoadedCleanupOperation> {
        self.pool()
            .transact(async |tx| append_failures(tx, expected, failures, now).await)
            .await
    }

    pub(crate) async fn refresh_external_workdir_cleanup_runtime_request(
        &self,
        expected: &LoadedCleanupOperation,
        generation: &str,
        attachments: &[LogicalWorkdirAttachment],
        now: &str,
    ) -> Result<LoadedCleanupOperation> {
        self.pool()
            .transact(async |tx| {
                refresh_runtime_request(tx, expected, generation, attachments, now).await
            })
            .await
    }

    pub(crate) async fn settle_external_workdir_cleanup_operation(
        &self,
        expected: &LoadedCleanupOperation,
        observation: Option<(&str, &WorkerWorkdirAttachmentsOperationObservation)>,
        now: &str,
    ) -> Result<LoadedCleanupOperation> {
        self.pool()
            .transact(async |tx| settle(tx, expected, observation, now).await)
            .await
    }

    pub(crate) async fn settle_external_workdir_cleanup_resources(
        &self,
        expected: &LoadedCleanupOperation,
        attachments: &[LogicalWorkdirAttachment],
        now: &str,
    ) -> Result<LoadedCleanupOperation> {
        self.pool()
            .transact(async |tx| settle_resources(tx, expected, attachments, now).await)
            .await
    }

    pub(crate) async fn retire_external_workdir_registration(
        &self,
        expected: &LoadedCleanupOperation,
        response: &ExternalWorkdirGrantResponse,
        now: &str,
    ) -> Result<bool> {
        self.pool()
            .transact(async |tx| retire(tx, expected, response, now).await)
            .await
    }
}
