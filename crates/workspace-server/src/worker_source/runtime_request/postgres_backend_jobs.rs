//! Native catalog Job records. Callers own authorization and the transaction.
//! These storage helpers do not allocate Workers, start Jobs, or recover effects.

use tokio_postgres::{GenericClient, Row, Transaction};
use worker_runtime::identity::RuntimeWorkerRef;

use super::{
    backend_job_settlement::execution_finished,
    subject_lifecycle::{LegacySubjectUse, require_unfenced_subject_use},
    unavailable,
};
use crate::{
    Error, Result,
    backend_job::{
        BackendJobAttemptRecord, BackendJobAttemptState, BackendJobRecord, BackendJobRequest,
        BackendJobReservation, BackendJobState, BackendJobWorkerBinding, attempt_id,
        decode_attempt_row, decode_job_row,
    },
};

const JOB_COLUMNS: &str = "j.request_json, j.intent_fingerprint, j.state, j.current_attempt,
    j.result_json, j.result_digest, j.failure_category, j.failure_detail, j.created_at,
    j.updated_at, j.completed_at, j.input_digest, j.input_disposition, j.failure_cause";
const ATTEMPT_COLUMNS: &str = "a.attempt, a.input_digest, a.state, a.runtime_id, a.worker_id,
    a.runtime_run_id, a.dispatched_at, a.deadline_at, a.result_json, a.result_digest,
    a.failure_category, a.failure_detail, a.worker_cleanup_state,
    a.worker_cleanup_failure_category, a.worker_cleanup_failure_detail, a.worker_cleanup_updated_at,
    a.worker_cleanup_completed_at, a.created_at, a.updated_at, a.completed_at,
    a.allocation_precluded_at, a.failure_cause, a.worker_cleanup_failure_cause,
    a.result_application_disposition, a.result_application_recorded_at";
const CURRENT_JOIN: &str = "backend_jobs j JOIN backend_job_attempts a
    ON (a.workspace_id,a.job_id,a.attempt) = (j.workspace_id,j.job_id,j.current_attempt)";

fn job_record(row: &Row, workspace: &str, job_id: &str, start: usize) -> Result<BackendJobRecord> {
    let job = decode_job_row(
        workspace,
        (
            row.try_get(start).map_err(unavailable)?,
            row.try_get(start + 1).map_err(unavailable)?,
            row.try_get(start + 2).map_err(unavailable)?,
            row.try_get(start + 3).map_err(unavailable)?,
            row.try_get(start + 4).map_err(unavailable)?,
            row.try_get(start + 5).map_err(unavailable)?,
            row.try_get(start + 6).map_err(unavailable)?,
            row.try_get(start + 7).map_err(unavailable)?,
            row.try_get(start + 8).map_err(unavailable)?,
            row.try_get(start + 9).map_err(unavailable)?,
            row.try_get(start + 10).map_err(unavailable)?,
            row.try_get(start + 11).map_err(unavailable)?,
            row.try_get(start + 12).map_err(unavailable)?,
            row.try_get(start + 13).map_err(unavailable)?,
        ),
    )?;
    if job.request.job_id != job_id {
        return Err(Error::Store(
            "Backend Job request identity does not match its row".into(),
        ));
    }
    Ok(job)
}

fn attempt_record(row: &Row, workspace: &str, start: usize) -> Result<BackendJobAttemptRecord> {
    let job_id: &str = row.try_get(0).map_err(unavailable)?;
    let id: &str = row.try_get(1).map_err(unavailable)?;
    decode_attempt_row(
        workspace,
        job_id,
        id,
        (
            row.try_get(start).map_err(unavailable)?,
            row.try_get(start + 1).map_err(unavailable)?,
            row.try_get(start + 2).map_err(unavailable)?,
            row.try_get(start + 3).map_err(unavailable)?,
            row.try_get(start + 4).map_err(unavailable)?,
            row.try_get(start + 5).map_err(unavailable)?,
            row.try_get(start + 6).map_err(unavailable)?,
            row.try_get(start + 7).map_err(unavailable)?,
            row.try_get(start + 8).map_err(unavailable)?,
            row.try_get(start + 9).map_err(unavailable)?,
            row.try_get(start + 10).map_err(unavailable)?,
            row.try_get(start + 11).map_err(unavailable)?,
            row.try_get(start + 12).map_err(unavailable)?,
            row.try_get(start + 13).map_err(unavailable)?,
            row.try_get(start + 14).map_err(unavailable)?,
            row.try_get(start + 15).map_err(unavailable)?,
            row.try_get(start + 16).map_err(unavailable)?,
            row.try_get(start + 17).map_err(unavailable)?,
            row.try_get(start + 18).map_err(unavailable)?,
            row.try_get(start + 19).map_err(unavailable)?,
            row.try_get(start + 20).map_err(unavailable)?,
            row.try_get(start + 21).map_err(unavailable)?,
            row.try_get(start + 22).map_err(unavailable)?,
            row.try_get(start + 23).map_err(unavailable)?,
            row.try_get(start + 24).map_err(unavailable)?,
        ),
    )
}

fn job_and_attempt(
    row: &Row,
    workspace: &str,
) -> Result<(BackendJobRecord, BackendJobAttemptRecord)> {
    let attempt = attempt_record(row, workspace, 2 + 14)?;
    let job = job_record(row, workspace, &attempt.job_id, 2)?;
    if attempt.attempt_id != attempt_id(&attempt.job_id, job.current_attempt)
        || attempt.input_digest != job.input_digest
    {
        return Err(Error::Store(
            "Backend Job current attempt identity does not match its Job".into(),
        ));
    }
    Ok((job, attempt))
}

pub(super) async fn is_legacy_job(
    tx: &impl GenericClient,
    workspace: &str,
    job_id: &str,
) -> Result<bool> {
    tx.query_one(
        "SELECT yoi_catalog.is_legacy_backend_job($1,$2)",
        &[&workspace, &job_id],
    )
    .await
    .map_err(unavailable)?
    .try_get(0)
    .map_err(unavailable)
}

/// Historical reads deliberately do not apply this execution fence.
pub(super) async fn is_subject_job_fenced(
    tx: &impl GenericClient,
    workspace: &str,
    job_id: &str,
) -> Result<bool> {
    if job_id.contains('\0') {
        return Ok(true);
    }
    tx.query_one(
        "SELECT yoi_catalog.is_legacy_subject_job($1,$2,
            (SELECT request_json FROM backend_jobs WHERE workspace_id=$1 AND job_id=$2))",
        &[&workspace, &job_id],
    )
    .await
    .map_err(unavailable)?
    .try_get(0)
    .map_err(unavailable)
}

pub(super) async fn require_unfenced_job(
    tx: &impl GenericClient,
    workspace: &str,
    job_id: &str,
) -> Result<()> {
    if is_subject_job_fenced(tx, workspace, job_id).await? {
        return Err(Error::WorkspacePermissionDenied(
            "Subject deletion fences this Backend Job".into(),
        ));
    }
    Ok(())
}

async fn require_unfenced_job_request(
    tx: &impl GenericClient,
    workspace: &str,
    request: &BackendJobRequest,
    allocation_key: &str,
) -> Result<()> {
    let grants = &request.grants;
    require_unfenced_subject_use(
        tx,
        workspace,
        LegacySubjectUse {
            subject: grants
                .subjektiv_consolidation
                .as_ref()
                .map(|grant| grant.subject_id.as_str()),
            worker: request.source_worker.as_ref(),
            job_id: Some(&request.job_id),
            allocation_key: Some(allocation_key),
            ..LegacySubjectUse::default()
        },
    )
    .await?;
    if grants.subjektiv_journal.is_some() || request.notification_target.is_some() {
        require_unfenced_subject_use(
            tx,
            workspace,
            LegacySubjectUse {
                subject: grants
                    .subjektiv_journal
                    .as_ref()
                    .map(|grant| grant.subject_id.as_str()),
                worker: request.notification_target.as_ref(),
                ..LegacySubjectUse::default()
            },
        )
        .await?;
    }
    Ok(())
}

pub(super) async fn read_job_inner(
    tx: &impl GenericClient,
    workspace: &str,
    job_id: &str,
    lock: bool,
) -> Result<Option<BackendJobRecord>> {
    if job_id.contains('\0') {
        return Ok(None);
    }
    // Mutation callers must not obtain a lock as authorization to continue an
    // imported or Subject-fenced Job. Unlocked readers can still inspect evidence.
    let suffix = if lock {
        " AND NOT is_legacy_backend_job(j.workspace_id,j.job_id)
          AND NOT yoi_catalog.is_legacy_subject_job(j.workspace_id,j.job_id,j.request_json) FOR UPDATE"
    } else {
        ""
    };
    tx.query_opt(
        &format!("SELECT {JOB_COLUMNS} FROM backend_jobs j WHERE j.workspace_id=$1 AND j.job_id=$2{suffix}"),
        &[&workspace, &job_id],
    )
    .await
    .map_err(unavailable)?
    .as_ref()
    .map(|row| job_record(row, workspace, job_id, 0))
    .transpose()
}

pub(super) async fn read_job(
    tx: &Transaction<'_>,
    workspace: &str,
    job_id: &str,
) -> Result<Option<BackendJobRecord>> {
    read_job_inner(tx, workspace, job_id, false).await
}

pub(super) async fn read_attempt(
    tx: &Transaction<'_>,
    workspace: &str,
    job_id: &str,
    id: &str,
) -> Result<Option<BackendJobAttemptRecord>> {
    if job_id.contains('\0') || id.contains('\0') {
        return Ok(None);
    }
    tx.query_opt(
        &format!(
            "SELECT a.job_id,a.attempt_id,{ATTEMPT_COLUMNS} FROM backend_job_attempts a
          WHERE a.workspace_id=$1 AND a.job_id=$2 AND a.attempt_id=$3"
        ),
        &[&workspace, &job_id, &id],
    )
    .await
    .map_err(unavailable)?
    .as_ref()
    .map(|row| attempt_record(row, workspace, 2))
    .transpose()
}

pub(super) async fn read_current_job_attempt(
    tx: &impl GenericClient,
    workspace: &str,
    job_id: &str,
) -> Result<Option<(BackendJobRecord, BackendJobAttemptRecord)>> {
    if job_id.contains('\0') {
        return Ok(None);
    }
    tx.query_opt(
        &format!(
            "SELECT a.job_id,a.attempt_id,{JOB_COLUMNS},{ATTEMPT_COLUMNS} FROM {CURRENT_JOIN}
          WHERE j.workspace_id=$1 AND j.job_id=$2"
        ),
        &[&workspace, &job_id],
    )
    .await
    .map_err(unavailable)?
    .as_ref()
    .map(|row| job_and_attempt(row, workspace))
    .transpose()
}

/// Observes the current generic pair for a caller-proved Worker in one statement,
/// including terminal results. This does not authorize the caller or check the
/// deadline or result receipt; those remain with the existing receipt handler.
pub(super) async fn read_owned_job_attempt(
    tx: &Transaction<'_>,
    workspace: &str,
    worker: &RuntimeWorkerRef,
) -> Result<Option<(BackendJobRecord, BackendJobAttemptRecord)>> {
    Ok(read_receipt_candidate(tx, workspace, worker)
        .await?
        .filter(|(job, _)| job.request.grants.is_empty()))
}

/// A candidate is input for receipt authorization, not a domain grant.
pub(super) async fn read_receipt_candidate(
    tx: &Transaction<'_>,
    workspace: &str,
    worker: &RuntimeWorkerRef,
) -> Result<Option<(BackendJobRecord, BackendJobAttemptRecord)>> {
    tx.query_opt(
        &format!("SELECT a.job_id,a.attempt_id,{JOB_COLUMNS},{ATTEMPT_COLUMNS} FROM {CURRENT_JOIN}
          JOIN worker_registry r ON (r.workspace_id,r.runtime_id,r.worker_id)=(a.workspace_id,a.runtime_id,a.worker_id)
          WHERE j.workspace_id=$1 AND a.runtime_id=$2 AND a.worker_id=$3
            AND a.runtime_run_id IS NOT NULL AND a.input_digest=j.input_digest
            AND j.input_disposition='available' AND NOT is_legacy_backend_job(j.workspace_id,j.job_id)
            AND NOT yoi_catalog.is_legacy_subject_job(j.workspace_id,j.job_id,j.request_json)"),
        &[&workspace, &worker.runtime_id, &worker.worker_id],
    )
    .await
    .map_err(unavailable)?
    .as_ref()
    .map(|row| job_and_attempt(row, workspace))
    .transpose()
}

/// Historical association for registry projection only, not current ownership.
pub(super) async fn read_worker_job_binding(
    tx: &impl GenericClient,
    workspace: &str,
    worker: &RuntimeWorkerRef,
) -> Result<Option<BackendJobWorkerBinding>> {
    tx.query_opt(
        "SELECT a.job_id,a.attempt_id,j.purpose FROM backend_job_attempts a
         JOIN backend_jobs j USING (workspace_id,job_id)
         WHERE a.workspace_id=$1 AND a.runtime_id=$2 AND a.worker_id=$3",
        &[&workspace, &worker.runtime_id, &worker.worker_id],
    )
    .await
    .map_err(unavailable)?
    .map(|row| {
        Ok(BackendJobWorkerBinding {
            job_id: row.try_get(0).map_err(unavailable)?,
            attempt_id: row.try_get(1).map_err(unavailable)?,
            purpose: row.try_get(2).map_err(unavailable)?,
        })
    })
    .transpose()
}

pub(super) async fn list_backend_job_attempts(
    tx: &Transaction<'_>,
    workspace: &str,
    job_id: &str,
) -> Result<Vec<BackendJobAttemptRecord>> {
    if job_id.contains('\0') {
        return Ok(Vec::new());
    }
    tx.query(
        &format!(
            "SELECT a.job_id,a.attempt_id,{ATTEMPT_COLUMNS} FROM backend_job_attempts a
          WHERE a.workspace_id=$1 AND a.job_id=$2 ORDER BY a.attempt,a.attempt_id COLLATE \"C\""
        ),
        &[&workspace, &job_id],
    )
    .await
    .map_err(unavailable)?
    .iter()
    .map(|row| attempt_record(row, workspace, 2))
    .collect()
}

pub(super) async fn list_reserved_backend_job_attempts(
    tx: &Transaction<'_>,
    workspace: &str,
    limit: usize,
) -> Result<Vec<BackendJobAttemptRecord>> {
    let limit = i64::try_from(limit)
        .map_err(|_| Error::InvalidInput("Backend Job limit is out of range".into()))?;
    tx.query(
        &format!(
            "SELECT a.job_id,a.attempt_id,{ATTEMPT_COLUMNS} FROM {CURRENT_JOIN}
          WHERE a.workspace_id=$1 AND a.state='reserved' AND j.input_disposition='available'
            AND NOT is_legacy_backend_job(j.workspace_id,j.job_id)
            AND NOT yoi_catalog.is_legacy_subject_job(j.workspace_id,j.job_id,j.request_json)
          ORDER BY a.created_at COLLATE \"C\",a.attempt_id COLLATE \"C\" LIMIT $2"
        ),
        &[&workspace, &limit],
    )
    .await
    .map_err(unavailable)?
    .iter()
    .map(|row| attempt_record(row, workspace, 2))
    .collect()
}

pub(super) async fn read_memory_origin(
    tx: &Transaction<'_>,
    workspace: &str,
    job_id: &str,
) -> Result<Option<crate::backend_job::MemoryJobOrigin>> {
    let row = tx
        .query_opt(
            "SELECT memory_origin_json FROM backend_jobs WHERE workspace_id=$1 AND job_id=$2",
            &[&workspace, &job_id],
        )
        .await
        .map_err(unavailable)?;
    let Some(json) = row
        .map(|row| row.try_get::<_, Option<String>>(0))
        .transpose()
        .map_err(unavailable)?
        .flatten()
    else {
        return Ok(None);
    };
    serde_json::from_str(&json)
        .map(Some)
        .map_err(|_| Error::Store("Invalid saved Memory Job origin".into()))
}

pub(super) fn reserved_deadline_elapsed(
    attempt: &BackendJobAttemptRecord,
    now: &str,
) -> Result<bool> {
    let timestamp = |value| {
        chrono::DateTime::parse_from_rfc3339(value)
            .map_err(|_| Error::Store("Invalid Backend Job deadline or clock".into()))
    };
    Ok(timestamp(&attempt.deadline_at)? <= timestamp(now)?)
}

/// The caller holds the child Job row lock, which also guards the claim and
/// creation of its Runtime allocation reservation.
pub(super) async fn journal_attempt_unclaimed(
    tx: &Transaction<'_>,
    workspace: &str,
    attempt: &BackendJobAttemptRecord,
) -> Result<bool> {
    if attempt.attempt != 1
        || attempt.state != BackendJobAttemptState::Reserved
        || attempt.worker.is_some()
        || attempt.runtime_run_id.is_some()
        || attempt.dispatched_at.is_some()
        || attempt.allocation_precluded_at.is_some()
    {
        return Ok(false);
    }
    Ok(tx
        .query_opt(
            "SELECT 1 FROM worker_create_reservations WHERE workspace_id=$1 AND allocation_key=$2 LIMIT 1",
            &[&workspace, &crate::backend_job::allocation_key(&attempt.attempt_id)],
        )
        .await
        .map_err(unavailable)?
        .is_none())
}

pub(super) async fn expire_unsent_memory_job(
    tx: &Transaction<'_>,
    workspace: &str,
    id: &str,
    now: &str,
) -> Result<()> {
    // Lock the Job just as claim does before reading the current attempt.
    if read_job_inner(tx, workspace, id, true).await?.is_none() {
        return Ok(());
    }
    let Some((job, attempt)) = read_current_job_attempt(tx, workspace, id).await? else {
        return Ok(());
    };
    let Some(grant) = job.request.grants.subjektiv_consolidation.as_ref() else {
        return Ok(());
    };
    expire_unsent_job(
        tx,
        workspace,
        &job,
        &attempt,
        now,
        JobDomain::Memory(&grant.subject_id),
    )
    .await?;
    Ok(())
}

/// Record pre-allocation expiry for the exact current Reserved attempt. The
/// caller holds the Job row lock and proves any domain-specific parent link.
pub(super) async fn expire_unsent_job(
    tx: &Transaction<'_>,
    workspace: &str,
    job: &BackendJobRecord,
    attempt: &BackendJobAttemptRecord,
    now: &str,
    domain: JobDomain<'_>,
) -> Result<bool> {
    require_domain(&job.request, domain)?;
    let id = job.request.job_id.as_str();
    if job.state != BackendJobState::Pending
        || attempt.state != BackendJobAttemptState::Reserved
        || attempt.job_id != id
        || attempt.attempt != job.current_attempt
        || attempt.attempt_id != attempt_id(id, job.current_attempt)
        || attempt.input_digest != job.input_digest
        || !reserved_deadline_elapsed(attempt, now)?
    {
        return Ok(false);
    }
    let detail = match domain {
        JobDomain::Memory(_) => "Memory Job expired before dispatch",
        JobDomain::Journal => "Journal child expired before dispatch",
        JobDomain::Generic => return Ok(false),
    };
    fail_before_allocation(
        tx,
        workspace,
        job,
        attempt,
        now,
        "deadline_exceeded",
        detail,
    )
    .await
}

/// The caller holds the Job lock. This path is only for checked Reserved
/// expiry or the original native claim withdrawn inside this transaction.
async fn fail_before_allocation(
    tx: &Transaction<'_>,
    workspace: &str,
    job: &BackendJobRecord,
    attempt: &BackendJobAttemptRecord,
    now: &str,
    category: &str,
    detail: &str,
) -> Result<bool> {
    let id = job.request.job_id.as_str();
    let changed = tx.execute("UPDATE backend_job_attempts SET state='failed', allocation_precluded_at=$4,
           failure_category=$6,failure_detail=$7,completed_at=$4,updated_at=$4
         WHERE workspace_id=$1 AND job_id=$2 AND attempt_id=$3 AND state='reserved'
           AND runtime_id IS NULL AND worker_id IS NULL AND runtime_run_id IS NULL AND dispatched_at IS NULL
           AND allocation_precluded_at IS NULL
           AND NOT EXISTS (SELECT 1 FROM worker_create_reservations WHERE workspace_id=$1 AND allocation_key=$5)",
        &[&workspace,&id,&attempt.attempt_id,&now,&crate::backend_job::allocation_key(&attempt.attempt_id),&category,&detail]).await.map_err(unavailable)?;
    if changed != 1 {
        return Ok(false);
    }
    let changed = tx
        .execute(
            "UPDATE backend_jobs SET state='failed', failure_category=$6,
            failure_detail=$4, completed_at=$3,updated_at=$3
          WHERE workspace_id=$1 AND job_id=$2 AND state='pending' AND current_attempt=$5",
            &[
                &workspace,
                &id,
                &now,
                &detail,
                &i64::from(job.current_attempt),
                &category,
            ],
        )
        .await
        .map_err(unavailable)?;
    if changed != 1 {
        return Err(Error::Store(
            "Backend Job pre-allocation failure compare-and-set failed".into(),
        ));
    }
    Ok(true)
}

/// The original dispatch owner has affirmatively rejected this claim before
/// starting allocation. Absence of a create reservation is a CAS guard, not
/// evidence a recovery caller could use to withdraw a claim.
pub(super) async fn reject_unallocated_claim(
    tx: &Transaction<'_>,
    job: &BackendJobRecord,
    attempt: &BackendJobAttemptRecord,
    now: &str,
    domain: JobDomain<'_>,
) -> Result<()> {
    let workspace = &attempt.workspace_id;
    let conflict = || Error::RepositoryConflict("Backend Job pre-allocation claim changed".into());
    let detail = match domain {
        JobDomain::Journal => "Journal child rejected before Worker allocation",
        JobDomain::Memory(_) => "Memory Job rejected before Worker allocation",
        JobDomain::Generic => return Err(conflict()),
    };
    require_domain(&job.request, domain)?;
    let Some(current) = read_job_inner(tx, workspace, &attempt.job_id, true).await? else {
        return Err(conflict());
    };
    if current != *job
        || job.state != BackendJobState::Pending
        || attempt.state != BackendJobAttemptState::Dispatching
        || read_attempt(tx, workspace, &attempt.job_id, &attempt.attempt_id)
            .await?
            .as_ref()
            != Some(attempt)
    {
        return Err(conflict());
    }
    // The existing evidence guard allows preclusion only from Reserved. Both
    // updates are in one transaction under the Job lock; never publish a new
    // Reserved state or allow a scanner to claim it again.
    let changed = tx.execute(
        "UPDATE backend_job_attempts SET state='reserved'
         WHERE workspace_id=$1 AND job_id=$2 AND attempt_id=$3 AND state='dispatching'
           AND attempt=$4 AND input_digest=$5 AND updated_at=$6 AND deadline_at=$7
           AND runtime_id IS NULL AND worker_id IS NULL AND runtime_run_id IS NULL AND dispatched_at IS NULL
           AND allocation_precluded_at IS NULL AND completed_at IS NULL",
        &[&workspace,&attempt.job_id,&attempt.attempt_id,&i64::from(job.current_attempt),
          &job.input_digest,&attempt.updated_at,&attempt.deadline_at],
    ).await.map_err(unavailable)?;
    if changed != 1
        || !fail_before_allocation(
            tx,
            workspace,
            job,
            attempt,
            now,
            "execution_rejected",
            detail,
        )
        .await?
    {
        return Err(conflict());
    }
    Ok(())
}

async fn lock_namespace(
    tx: &Transaction<'_>,
    namespace: &str,
    workspace: &str,
    key: &str,
) -> Result<()> {
    tx.query_one(
        "SELECT pg_advisory_xact_lock(hashtextextended(jsonb_build_array($1::text,$2::text,$3::text)::text,0))",
        &[&namespace, &workspace, &key],
    )
    .await
    .map_err(unavailable)?;
    Ok(())
}

fn require_generic(request: &BackendJobRequest) -> Result<()> {
    if !request.grants.is_empty() {
        return Err(Error::WorkspacePermissionDenied(
            "Backend Job domain grant admission is not available for PostgreSQL storage".into(),
        ));
    }
    Ok(())
}

async fn resource_owner(
    tx: &Transaction<'_>,
    workspace: &str,
    key: &str,
) -> Result<Option<(BackendJobRecord, BackendJobAttemptRecord)>> {
    // As with settlement, mere existence of a fence row cannot release a
    // resource. Validate the exact retained binding for all prior attempts.
    let rows = tx
        .query(
            "SELECT job_id FROM backend_jobs WHERE workspace_id=$1 AND resource_key=$2
         ORDER BY created_at COLLATE \"C\",job_id COLLATE \"C\"",
            &[&workspace, &key],
        )
        .await
        .map_err(unavailable)?;
    for row in rows {
        let id: &str = row.try_get(0).map_err(unavailable)?;
        let (job, attempt) = read_current_job_attempt(tx, workspace, id)
            .await?
            .ok_or_else(|| Error::Store("Backend Job resource owner is missing".into()))?;
        if matches!(
            job.state,
            BackendJobState::Pending | BackendJobState::Finalizing
        ) || !history_finished(tx, workspace, id).await?
        {
            return Ok(Some((job, attempt)));
        }
    }
    Ok(None)
}

async fn history_finished(tx: &Transaction<'_>, workspace: &str, id: &str) -> Result<bool> {
    let history = list_backend_job_attempts(tx, workspace, id).await?;
    if history.is_empty() {
        return Err(Error::Store(
            "Backend Job attempt history is missing".into(),
        ));
    }
    for attempt in &history {
        if !execution_finished(tx, workspace, &history, attempt).await? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn deadline(now: &str, timeout_seconds: u32) -> Result<String> {
    Ok(chrono::DateTime::parse_from_rfc3339(now)
        .map_err(|e| Error::InvalidInput(format!("invalid Backend Job timestamp: {e}")))?
        .checked_add_signed(chrono::Duration::seconds(i64::from(timeout_seconds)))
        .ok_or_else(|| Error::InvalidInput("Backend Job deadline is out of range".into()))?
        .to_rfc3339())
}

/// Under READ COMMITTED, keyed transaction locks linearize same-ID replay and
/// keyed first creation; no Workspace-wide reservation lock is taken. Keep Job
/// ID before resource key if adding other operations that acquire both.
pub(super) async fn reserve_backend_job(
    tx: &Transaction<'_>,
    workspace: &str,
    request: &BackendJobRequest,
    now: &str,
) -> Result<BackendJobReservation> {
    reserve_for_domain(tx, workspace, request, now, JobDomain::Generic, None).await
}

#[derive(Clone, Copy)]
pub(super) enum JobDomain<'a> {
    Generic,
    Memory(&'a str),
    Journal,
}

fn require_domain(request: &BackendJobRequest, domain: JobDomain<'_>) -> Result<()> {
    let grants = &request.grants;
    let allowed = match domain {
        JobDomain::Generic => return require_generic(request),
        JobDomain::Memory(subject) => {
            grants.subjektiv_journal.is_none()
                && grants
                    .subjektiv_consolidation
                    .as_ref()
                    .is_some_and(|g| g.subject_id == subject)
        }
        JobDomain::Journal => {
            grants.subjektiv_journal.is_some() && grants.subjektiv_consolidation.is_none()
        }
    };
    if !allowed {
        return Err(Error::WorkspacePermissionDenied(
            "Backend Job differs from its authorized domain".into(),
        ));
    }
    Ok(())
}

/// The finite-input owner is responsible for the exact parent/link preimage.
pub(super) async fn reserve_journal_child(
    tx: &Transaction<'_>,
    workspace: &str,
    request: &BackendJobRequest,
    now: &str,
) -> Result<BackendJobReservation> {
    reserve_for_domain(tx, workspace, request, now, JobDomain::Journal, None).await
}

pub(super) async fn reserve_for_domain(
    tx: &Transaction<'_>,
    workspace: &str,
    request: &BackendJobRequest,
    now: &str,
    domain: JobDomain<'_>,
    memory_origin: Option<&crate::backend_job::MemoryJobOrigin>,
) -> Result<BackendJobReservation> {
    let fingerprint = request.fingerprint()?; // includes common request validation
    require_domain(request, domain)?;
    let request_json = serde_json::to_string(request)
        .map_err(|e| Error::InvalidInput(format!("serialize Backend Job request: {e}")))?;
    let memory_origin_json = memory_origin
        .map(serde_json::to_string)
        .transpose()
        .map_err(|_| Error::Store("Unable to retain Memory Job origin".into()))?;
    let deadline = deadline(now, request.limits.timeout_seconds)?;
    let job_id = request.job_id.as_str();
    let id = attempt_id(job_id, 1);
    lock_namespace(tx, "yoi-backend-job-id", workspace, job_id).await?;
    require_unfenced_job_request(
        tx,
        workspace,
        request,
        &crate::backend_job::allocation_key(&id),
    )
    .await?;
    require_unfenced_job(tx, workspace, job_id).await?;
    if let Some((job, attempt)) = read_current_job_attempt(tx, workspace, job_id).await? {
        require_domain(&job.request, domain)?;
        if job.intent_fingerprint != fingerprint {
            return Err(Error::InvalidInput(format!(
                "Backend Job id `{job_id}` was reused with different intent"
            )));
        }
        return Ok(BackendJobReservation {
            job,
            attempt,
            replayed: true,
            resource_reused: false,
        });
    }
    let resource_key = request.resource_key();
    if let Some(key) = &resource_key {
        lock_namespace(tx, "yoi-backend-job-resource", workspace, key).await?;
        if let Some((job, attempt)) = resource_owner(tx, workspace, key).await? {
            require_unfenced_job(tx, workspace, &job.request.job_id).await?;
            require_domain(&job.request, domain)?;
            return Ok(BackendJobReservation {
                job,
                attempt,
                replayed: false,
                resource_reused: true,
            });
        }
    }
    for (role, worker) in [
        ("source", &request.source_worker),
        ("notification target", &request.notification_target),
    ] {
        if let Some(worker) = worker
            && tx.query_opt(
                "SELECT 1 FROM worker_registry WHERE workspace_id=$1 AND runtime_id=$2 AND worker_id=$3 FOR KEY SHARE",
                &[&workspace, &worker.runtime_id, &worker.worker_id],
            ).await.map_err(unavailable)?.is_none()
        {
            return Err(Error::InvalidInput(format!("Backend Job {role} Worker does not belong to this Workspace")));
        }
    }
    let input_digest = request.input_digest()?;
    tx.execute(
        "INSERT INTO backend_jobs (workspace_id,job_id,purpose,input_digest,input_ref,request_json,intent_fingerprint,
             state,current_attempt,created_at,updated_at,resource_key,memory_origin_json)
         VALUES ($1,$2,$3,$4,$5,$6,$7,'pending',1,$8,$8,$9,$10)",
        &[&workspace,&job_id,&request.purpose,&input_digest,&request.input_ref,&request_json,&fingerprint,&now,&resource_key,&memory_origin_json],
    ).await.map_err(unavailable)?;
    tx.execute(
        "INSERT INTO backend_job_attempts (workspace_id,job_id,attempt_id,attempt,input_digest,state,deadline_at,created_at,updated_at)
         VALUES ($1,$2,$3,1,$4,'reserved',$5,$6,$6)",
        &[&workspace,&job_id,&id,&input_digest,&deadline,&now],
    ).await.map_err(unavailable)?;
    let (job, attempt) = read_current_job_attempt(tx, workspace, job_id)
        .await?
        .ok_or_else(|| Error::Store("reserved Backend Job or current attempt is missing".into()))?;
    Ok(BackendJobReservation {
        job,
        attempt,
        replayed: false,
        resource_reused: false,
    })
}

/// A storage-only CAS. Under READ COMMITTED every operation increasing the
/// number of dispatching/dispatched attempts must take the same Workspace slot
/// lock before observing the count. Do not hold it across Runtime I/O.
pub(super) async fn claim_backend_job_attempt_dispatch(
    tx: &Transaction<'_>,
    workspace: &str,
    job_id: &str,
    id: &str,
    now: &str,
) -> Result<(BackendJobReservation, bool)> {
    claim_for_domain(tx, workspace, job_id, id, now, JobDomain::Generic).await
}

pub(super) async fn claim_for_domain(
    tx: &Transaction<'_>,
    workspace: &str,
    job_id: &str,
    id: &str,
    now: &str,
    domain: JobDomain<'_>,
) -> Result<(BackendJobReservation, bool)> {
    lock_namespace(tx, "yoi-backend-job-dispatch", workspace, "").await?;
    let job = read_job_inner(tx, workspace, job_id, true)
        .await?
        .ok_or_else(|| Error::InvalidInput(format!("unknown Backend Job `{job_id}`")))?;
    require_domain(&job.request, domain)?;
    let request = job.load_executable_request()?;
    let attempt = read_attempt(tx, workspace, job_id, id)
        .await?
        .ok_or_else(|| Error::InvalidInput(format!("unknown Backend Job attempt `{id}`")))?;
    if attempt.state != BackendJobAttemptState::Reserved {
        return Ok((
            BackendJobReservation {
                job,
                attempt,
                replayed: true,
                resource_reused: false,
            },
            false,
        ));
    }
    if job.state != BackendJobState::Pending
        || attempt.attempt != job.current_attempt
        || attempt.attempt_id != attempt_id(job_id, job.current_attempt)
        || attempt.input_digest != job.input_digest
    {
        return Err(Error::InvalidInput(
            "Backend Job attempt is stale for dispatch".into(),
        ));
    }
    if matches!(domain, JobDomain::Memory(_)) && reserved_deadline_elapsed(&attempt, now)? {
        return Ok((
            BackendJobReservation {
                job,
                attempt,
                replayed: true,
                resource_reused: false,
            },
            false,
        ));
    }
    let active: i64 = tx.query_one(
        "SELECT count(*) FROM backend_job_attempts WHERE workspace_id=$1 AND state IN ('dispatching','dispatched')",
        &[&workspace],
    ).await.map_err(unavailable)?.try_get(0).map_err(unavailable)?;
    // Journal may have reached its deadline while waiting for the parent or
    // Workspace slot lock. Recheck the saved attempt before claiming it.
    if active >= i64::from(request.limits.max_concurrent_jobs)
        || (matches!(domain, JobDomain::Journal)
            && (!journal_attempt_unclaimed(tx, workspace, &attempt).await?
                || reserved_deadline_elapsed(&attempt, &chrono::Utc::now().to_rfc3339())?))
    {
        return Ok((
            BackendJobReservation {
                job,
                attempt,
                replayed: true,
                resource_reused: false,
            },
            false,
        ));
    }
    // Preserve the deadline from the original admission, even after slot waits.
    let changed = tx.execute(
        "UPDATE backend_job_attempts SET state='dispatching',updated_at=$4
         WHERE workspace_id=$1 AND job_id=$2 AND attempt_id=$3 AND state='reserved' AND worker_id IS NULL",
        &[&workspace,&job_id,&id,&now],
    ).await.map_err(unavailable)?;
    if changed != 1 {
        return Err(Error::Store(
            "Backend Job dispatch claim compare-and-set failed".into(),
        ));
    }
    let attempt = read_attempt(tx, workspace, job_id, id)
        .await?
        .ok_or_else(|| Error::Store("claimed Backend Job attempt disappeared".into()))?;
    Ok((
        BackendJobReservation {
            job,
            attempt,
            replayed: false,
            resource_reused: false,
        },
        true,
    ))
}

/// Explicit retry reservation only. Startup never calls it. The same resource
/// lock as first admission prevents a new intent from racing the successor.
pub(super) async fn reserve_backend_job_retry(
    tx: &Transaction<'_>,
    workspace: &str,
    id: &str,
    now: &str,
) -> Result<BackendJobReservation> {
    if id.contains('\0') {
        return Err(Error::InvalidInput("invalid Backend Job identity".into()));
    }
    lock_namespace(tx, "yoi-backend-job-id", workspace, id).await?;
    require_unfenced_job(tx, workspace, id).await?;
    let unknown = || Error::InvalidInput("unknown Backend Job".into());
    let observed = read_job(tx, workspace, id).await?.ok_or_else(unknown)?;
    require_generic(&observed.request)?;
    let key = observed.request.resource_key();
    if let Some(key) = &key {
        lock_namespace(tx, "yoi-backend-job-resource", workspace, key).await?;
    }
    let job = read_job_inner(tx, workspace, id, true)
        .await?
        .ok_or_else(unknown)?;
    require_generic(&job.request)?;
    job.load_executable_request()?;
    let previous = read_attempt(tx, workspace, id, &attempt_id(id, job.current_attempt))
        .await?
        .ok_or_else(|| Error::Store("Backend Job current attempt is missing".into()))?;
    crate::backend_job::require_failed_retry_owner(&job, &previous)?;
    if !history_finished(tx, workspace, id).await? {
        return Err(Error::InvalidInput(
            "Backend Job retry requires finished execution for every prior attempt".into(),
        ));
    }
    if let Some(key) = &key
        && let Some((owner, _)) = resource_owner(tx, workspace, key).await?
        && owner.request.job_id != id
    {
        return Err(Error::InvalidInput(
            "Backend Job retry resource is reserved by another Job".into(),
        ));
    }
    let next = crate::backend_job::next_retry_number(&job)?;
    let next_id = attempt_id(id, next);
    require_unfenced_job_request(
        tx,
        workspace,
        &job.request,
        &crate::backend_job::allocation_key(&next_id),
    )
    .await?;
    let deadline = deadline(now, job.request.limits.timeout_seconds)?;
    let changed = tx.execute(
        "UPDATE backend_jobs SET state='pending',current_attempt=$3,result_json=NULL,result_digest=NULL,
         failure_category=NULL,failure_detail=NULL,failure_cause=NULL,completed_at=NULL,updated_at=$4
         WHERE workspace_id=$1 AND job_id=$2 AND current_attempt=$5 AND state='failed'",
        &[&workspace,&id,&i64::from(next),&now,&i64::from(job.current_attempt)],
    ).await.map_err(unavailable)?;
    if changed != 1 {
        return Err(Error::Store(
            "Backend Job retry compare-and-set failed".into(),
        ));
    }
    tx.execute(
        "INSERT INTO backend_job_attempts(workspace_id,job_id,attempt_id,attempt,input_digest,state,deadline_at,created_at,updated_at)
         VALUES ($1,$2,$3,$4,$5,'reserved',$6,$7,$7)",
        &[&workspace,&id,&next_id,&i64::from(next),&job.input_digest,&deadline,&now],
    ).await.map_err(unavailable)?;
    let (job, attempt) = read_current_job_attempt(tx, workspace, id)
        .await?
        .ok_or_else(|| Error::Store("Backend Job retry history is missing".into()))?;
    Ok(BackendJobReservation {
        job,
        attempt,
        replayed: false,
        resource_reused: false,
    })
}
