//! Job completion belongs to the resource owner, not the result callback.
//! Attempt outcomes remain immutable while Finalizing owns the unfinished release.
use super::*;

pub(super) const MIGRATION_NAME: &str = "Backend Job completion after owned resource release";
const OLD_STATE: &str = "CHECK (state IN ('pending', 'completed', 'failed'))";
const NEW_STATE: &str = "CHECK (state IN ('pending', 'finalizing', 'completed', 'failed'))";
const OLD_RESULT: &str = "CHECK ((state = 'completed') = (result_json IS NOT NULL))";
const NEW_RESULT: &str = "CHECK ((state = 'completed' AND result_json IS NOT NULL) OR (state = 'finalizing') OR (state IN ('pending','failed') AND result_json IS NULL))";

pub(super) fn current_schema(sql: &str) -> String {
    // Only the Job CHECK changes; attempt Completed continues to mean result accepted.
    sql.replacen(OLD_STATE, NEW_STATE, 1)
        .replacen(OLD_RESULT, NEW_RESULT, 1)
}

/// Caller owns the transaction. Cleanup completion confirms execution fencing;
/// do not require unavailable receipts again for already released historical owners.
/// Successful Journal input retires before completion, while failed input remains
/// the durable same-Job recovery responsibility rather than being silently discarded.
pub(super) fn settle(
    conn: &Connection,
    workspace: &str,
    id: &str,
    now: &str,
) -> Result<BackendJobRecord> {
    let job = read_backend_job(conn, workspace, id)?
        .ok_or_else(|| Error::Store("Finalizing Job disappeared".into()))?;
    if matches!(
        job.state,
        BackendJobState::Completed | BackendJobState::Failed
    ) {
        return Ok(job);
    }
    if job.state != BackendJobState::Finalizing {
        return Err(Error::RepositoryConflict(
            "Job outcome has not been accepted".into(),
        ));
    }
    let attempts = backend_job_recovery_store::history(conn, workspace, id)?;
    let current = attempts
        .iter()
        .find(|a| a.attempt == job.current_attempt)
        .ok_or_else(|| Error::Store("Finalizing attempt missing".into()))?;
    for attempt in &attempts {
        if !attempt.state.terminal()
            || attempt.worker_cleanup_state != Some(BackendJobWorkerCleanupState::Completed)
        {
            return Err(Error::RepositoryConflict(
                "Job execution, Host effects or resource release remains unconfirmed".into(),
            ));
        }
    }
    if current.state == BackendJobAttemptState::Completed
        && job.request.grants.subjektiv_journal.is_some()
        && job.input_disposition == crate::backend_job::JobInputDisposition::Available
    {
        return Err(Error::RepositoryConflict(
            "Journal input retirement remains owned by the Job".into(),
        ));
    }
    let state = match current.state {
        BackendJobAttemptState::Completed => BackendJobState::Completed,
        BackendJobAttemptState::Failed => BackendJobState::Failed,
        _ => {
            return Err(Error::RepositoryConflict(
                "Job result remains unresolved".into(),
            ));
        }
    };
    conn.execute("UPDATE backend_jobs SET state=?3,completed_at=?4,updated_at=?4 WHERE workspace_id=?1 AND job_id=?2 AND state='finalizing'", params![workspace,id,state.as_str(),now])?;
    if state == BackendJobState::Completed {
        notification_routing::jobs::capture(conn, workspace, id, &current.attempt_id)?;
    }
    read_backend_job(conn, workspace, id)?
        .ok_or_else(|| Error::Store("Completed Job disappeared".into()))
}

/// Store fixtures substitute external receipts, not the finalization transaction.
#[cfg(test)]
pub(super) fn record_fixture_fence(
    store: &SqliteWorkspaceStore,
    workspace: &str,
    attempt: &BackendJobAttemptRecord,
) {
    let host = crate::backend_job_host_effects::JobHostOwner::try_from(attempt).unwrap();
    let controller = serde_json::json!({
        "scope":"controller", "worker_ref":{"worker_id":attempt.worker.as_ref().unwrap().worker_id},
        "stop_operation_id":"019a4ea8-0000-7000-8000-000000000001",
        "execution_id":"019a4ea8-0000-7000-8000-000000000002",
        "shutdown_command_id":1,"submissions":[{"submission_request_id":attempt.runtime_run_id,"submission_id":"fixture-submission","disposition":"started"}],"feature_failures":[]
    });
    store
        .record_backend_job_execution_fence(
            workspace,
            attempt,
            &controller.to_string(),
            &serde_json::to_string(&host).unwrap(),
            "2026-11-04T00:00:00Z",
        )
        .unwrap();
}
