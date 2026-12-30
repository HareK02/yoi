//! Recover already-fenced execution outcomes. Never infer termination or grant
//! permission to allocate from an absent Worker, a deadline or an accepted result.
use tokio_postgres::Transaction;

use super::{backend_jobs, catalog::PostgresCatalog, unavailable};
use crate::{
    Error, Result,
    backend_job::{
        BackendJobAttemptRecord, BackendJobAttemptState, BackendJobState,
        BackendJobWorkerCleanupState, JobResultApplicationDisposition, delivery_id,
        execution_evidence::{allocation_precluded, retained_fence_matches},
        job_notification_facts, result_digest, validate_current_allocation_intent,
    },
    store::no_recipient_decision,
};

pub(super) async fn execution_finished(
    tx: &Transaction<'_>,
    workspace: &str,
    history: &[BackendJobAttemptRecord],
    attempt: &BackendJobAttemptRecord,
) -> Result<bool> {
    if !attempt.state.terminal() {
        return Ok(false);
    }
    if attempt.worker_cleanup_state == Some(BackendJobWorkerCleanupState::Completed)
        || allocation_precluded(attempt)?
    {
        return Ok(true);
    }
    let Some(row) = tx
        .query_opt(
            "SELECT controller_json,host_json,history_json FROM backend_job_execution_fences
         WHERE workspace_id=$1 AND job_id=$2 AND attempt_id=$3",
            &[&workspace, &attempt.job_id, &attempt.attempt_id],
        )
        .await
        .map_err(unavailable)?
    else {
        return Ok(false);
    };
    retained_fence_matches(
        attempt,
        history,
        row.try_get(0).map_err(unavailable)?,
        row.try_get(1).map_err(unavailable)?,
        row.try_get(2).map_err(unavailable)?,
    )
}

/// The Job row lock serializes settlement with current-attempt transitions.
/// No lock or transaction crosses a Runtime call. A previously applied
/// domain outcome is immutable evidence, not authority to rerun the domain.
pub(super) async fn settle_fenced_backend_job(
    tx: &Transaction<'_>,
    workspace: &str,
    job_id: &str,
    now: &str,
) -> Result<bool> {
    let Some(job) = backend_jobs::read_job_inner(tx, workspace, job_id, true).await? else {
        return Ok(false);
    };
    if job.state != BackendJobState::Finalizing {
        return Ok(false);
    }
    let domain_applied = !job.request.grants.is_empty();
    let history = backend_jobs::list_backend_job_attempts(tx, workspace, job_id).await?;
    let current = history
        .iter()
        .find(|attempt| attempt.attempt == job.current_attempt)
        .ok_or_else(|| Error::Store("Finalizing Job has no current attempt".into()))?;
    if domain_applied {
        validate_current_allocation_intent(workspace, &job, current)?;
        // Failure and timeout do not have this success-only application receipt.
        if history.iter().any(|attempt| {
            attempt.state != BackendJobAttemptState::Completed
                || attempt.result_application_disposition
                    != Some(JobResultApplicationDisposition::Applied)
                || attempt.result_application_recorded_at.is_none()
        }) {
            return Ok(false);
        }
        for attempt in &history {
            let result = attempt
                .result
                .as_ref()
                .ok_or_else(|| Error::Store("Applied domain Job has no retained result".into()))?;
            let (digest, _) = result_digest(result, job.request.limits.max_result_bytes)?;
            if attempt.result_digest.as_deref() != Some(digest.as_str()) {
                return Err(Error::Store(
                    "Applied domain Job result digest disagrees".into(),
                ));
            }
        }
    }
    for attempt in &history {
        if !execution_finished(tx, workspace, &history, attempt).await? {
            return Ok(false);
        }
    }
    if current.result != job.result
        || current.result_digest != job.result_digest
        || history.iter().any(|a| a.input_digest != job.input_digest)
    {
        return Err(Error::Store(
            "Finalizing Job outcome disagrees with its attempt".into(),
        ));
    }
    let state = match current.state {
        BackendJobAttemptState::Completed => BackendJobState::Completed,
        BackendJobAttemptState::Failed => BackendJobState::Failed,
        _ => return Ok(false),
    };
    let changed = tx
        .execute(
            "UPDATE backend_jobs SET state=$3,completed_at=$4,updated_at=$4
         WHERE workspace_id=$1 AND job_id=$2 AND state='finalizing'",
            &[&workspace, &job_id, &state.as_str(), &now],
        )
        .await
        .map_err(unavailable)?;
    if changed != 1 {
        return Err(Error::Store(
            "Backend Job settlement compare-and-set failed".into(),
        ));
    }
    // The domain receiver has no additional effect for an applied result.
    // Its handling row is complete only once execution is also fenced.
    let handling = if domain_applied {
        "completed"
    } else {
        "pending"
    };
    for attempt in history {
        let id = delivery_id(job_id, &attempt.attempt_id);
        let facts = job_notification_facts(
            job_id,
            &attempt.attempt_id,
            &id,
            &job.request.purpose,
            &job.request.notification_target,
            attempt.result_digest.as_deref(),
        )
        .to_string();
        tx.execute(
            "INSERT INTO backend_job_result_handling(workspace_id,job_id,attempt_id,state,updated_at)
             VALUES ($1,$2,$3,$4,$5) ON CONFLICT DO NOTHING",
            &[&workspace,&job_id,&attempt.attempt_id,&handling,&now],
        ).await.map_err(unavailable)?;
        tx.execute(
            "INSERT INTO notification_sources(workspace_id,ticket_id,input_event_id,role,mr_owner_operation_id,kind,facts_json)
             VALUES ($1,NULL,$2,'backend_job','','backend_job_result',$3)
             ON CONFLICT (workspace_id,input_event_id) WHERE role='backend_job' DO NOTHING",
            &[&workspace,&id,&facts],
        ).await.map_err(unavailable)?;
        if job.request.notification_target.is_none() {
            suppress_unaddressed_result(tx, workspace, &id, &facts).await?;
        }
    }
    Ok(true)
}

/// Preserve the existing NoRecipient decision even on a Runtime-detached
/// restart. A Job with a fixed recipient needs the full delivery owner; it is
/// never treated as unaddressed. Match the entire immutable source preimage.
async fn suppress_unaddressed_result(
    tx: &Transaction<'_>,
    workspace: &str,
    id: &str,
    facts: &str,
) -> Result<()> {
    let (disposition, reason) = no_recipient_decision();
    let code = serde_json::to_value(reason).map_err(|e| Error::Store(e.to_string()))?;
    let code = code
        .as_str()
        .ok_or_else(|| Error::Store("Invalid Job routing reason".into()))?;
    tx.execute(
        "INSERT INTO notification_decisions(source_sequence,workspace_id,delivery_id,disposition,reason,purpose)
         SELECT sequence,workspace_id,input_event_id,$3,$4,'result'
         FROM notification_sources WHERE workspace_id=$1 AND input_event_id=$2
           AND role='backend_job' AND kind='backend_job_result' AND facts_json::jsonb=$5::text::jsonb
         ON CONFLICT (source_sequence) DO NOTHING",
        &[&workspace,&id,&disposition,&code,&facts],
    ).await.map_err(unavailable)?;
    Ok(())
}

impl PostgresCatalog {
    /// The restart read is bounded per transaction and does not revisit rows
    /// that remain uncertain. Errors abort startup, not just this Job's update.
    pub(crate) async fn recover_settleable_backend_jobs(&self, workspace: &str) -> Result<()> {
        const PAGE: i64 = 100;
        let mut after: Option<String> = None;
        loop {
            let jobs: Vec<String> = self.pool().transact(async |tx| {
                tx.query("SELECT job_id FROM backend_jobs WHERE workspace_id=$1 AND state='finalizing'
                    AND NOT is_legacy_backend_job(workspace_id,job_id)
                    AND NOT yoi_catalog.is_legacy_subject_job(workspace_id,job_id,request_json)
                    AND ($2::text IS NULL OR job_id COLLATE \"C\" > $2)
                    ORDER BY job_id COLLATE \"C\" LIMIT $3", &[&workspace,&after,&PAGE])
                    .await.map_err(unavailable)?.iter().map(|r| r.try_get(0).map_err(unavailable)).collect()
            }).await?;
            let now = chrono::Utc::now().to_rfc3339();
            for id in &jobs {
                self.pool()
                    .transact(async |tx| {
                        settle_fenced_backend_job(tx, workspace, id, &now)
                            .await
                            .map(|_| ())
                    })
                    .await?;
            }
            if jobs.len() < PAGE as usize {
                return Ok(());
            }
            after = jobs.into_iter().last();
        }
    }
}
