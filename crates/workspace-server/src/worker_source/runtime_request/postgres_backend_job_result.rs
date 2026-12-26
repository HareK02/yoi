//! Record a validated Job result in the caller's transaction. The endpoint owns
//! authorization and deadline checks; acceptance is not execution finalization.

use tokio_postgres::Transaction;
use worker_runtime::identity::RuntimeWorkerRef;

use super::{backend_jobs, unavailable};
use crate::{
    Error, Result,
    backend_job::{
        BackendJobResultAcceptance, BackendJobResultSubmission, ResultAcceptancePlan,
        plan_result_acceptance,
    },
};

/// The caller must roll back on error. Current-attempt transitions serialize on
/// the Job row; read the submitted attempt only after acquiring that lock.
pub(super) async fn accept(
    tx: &Transaction<'_>,
    workspace: &str,
    source_worker: &RuntimeWorkerRef,
    submission: &BackendJobResultSubmission,
    now: &str,
    applied_intent: Option<&str>,
) -> Result<BackendJobResultAcceptance> {
    let job_id = submission.job_id.as_str();
    let attempt_id = submission.attempt_id.as_str();
    let job = backend_jobs::read_job_inner(tx, workspace, job_id, true)
        .await?
        .ok_or_else(|| Error::InvalidInput(format!("unknown Backend Job `{job_id}`")))?;
    let domain_applied = match applied_intent {
        Some(intent)
            if intent == job.intent_fingerprint
                && (job.request.grants.subjektiv_consolidation.is_some()
                    ^ job.request.grants.subjektiv_journal.is_some()) =>
        {
            true
        }
        None if job.request.grants.is_empty() => false,
        _ => {
            return Err(Error::WorkspacePermissionDenied(
                "Backend Job has no matching domain validation".into(),
            ));
        }
    };
    let attempt = backend_jobs::read_attempt(tx, workspace, job_id, attempt_id)
        .await?
        .ok_or_else(|| {
            Error::InvalidInput(format!("unknown Backend Job attempt `{attempt_id}`"))
        })?;
    let (digest, result_json) =
        match plan_result_acceptance(&job, &attempt, source_worker, submission)? {
            ResultAcceptancePlan::Replay => {
                return Ok(BackendJobResultAcceptance {
                    job,
                    attempt,
                    replayed: true,
                });
            }
            ResultAcceptancePlan::Accept {
                digest,
                result_json,
            } => (digest, result_json),
        };

    let current_attempt = i64::from(job.current_attempt);
    let cas_failed = || Error::Store("Backend Job result acceptance compare-and-set failed".into());
    let application = domain_applied.then_some("applied");
    let application_at = domain_applied.then_some(now);
    let attempt_changed = tx
        .execute(
            "UPDATE backend_job_attempts SET state='completed',result_json=$4,result_digest=$5,
             failure_category=NULL,failure_detail=NULL,failure_cause=NULL,
             worker_cleanup_state='pending',worker_cleanup_failure_category=NULL,
             worker_cleanup_failure_detail=NULL,worker_cleanup_failure_cause=NULL,
             worker_cleanup_updated_at=$6,worker_cleanup_completed_at=NULL,completed_at=$6,updated_at=$6,
             result_application_disposition=$12,result_application_recorded_at=$13
             WHERE workspace_id=$1 AND job_id=$2 AND attempt_id=$3 AND state='dispatched'
               AND attempt=$7 AND input_digest=$8 AND runtime_id=$9 AND worker_id=$10 AND runtime_run_id=$11
               AND result_application_disposition IS NULL",
            &[
                &workspace,
                &job_id,
                &attempt_id,
                &result_json,
                &digest,
                &now,
                &current_attempt,
                &submission.input_digest,
                &source_worker.runtime_id,
                &source_worker.worker_id,
                &attempt.runtime_run_id,
                &application,
                &application_at,
            ],
        )
        .await
        .map_err(unavailable)?;
    if attempt_changed != 1 {
        return Err(cas_failed());
    }
    let job_changed = tx
        .execute(
            "UPDATE backend_jobs SET state='finalizing',result_json=$3,result_digest=$4,
             failure_category=NULL,failure_detail=NULL,failure_cause=NULL,completed_at=NULL,updated_at=$5
             WHERE workspace_id=$1 AND job_id=$2 AND state='pending'
               AND current_attempt=$6 AND input_digest=$7",
            &[
                &workspace,
                &job_id,
                &result_json,
                &digest,
                &now,
                &current_attempt,
                &submission.input_digest,
            ],
        )
        .await
        .map_err(unavailable)?;
    if job_changed != 1 {
        return Err(cas_failed());
    }
    let (job, attempt) = backend_jobs::read_current_job_attempt(tx, workspace, job_id)
        .await?
        .ok_or_else(|| {
            Error::Store("accepted Backend Job or current attempt disappeared".into())
        })?;
    Ok(BackendJobResultAcceptance {
        job,
        attempt,
        replayed: false,
    })
}
