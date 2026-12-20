//! Common Job completion waits for execution and Host effects, not management
//! removal or consumer-specific retirement. Attempt outcomes remain immutable.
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

/// Caller owns the transaction. A saved cleanup completion is an existing
/// execution checkpoint; otherwise require the exact Controller/Host fence.
/// Management removal and consumer input retirement keep their own responsibilities.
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
        capture_attempt_results(conn, workspace, id, now)?;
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
        if !backend_job_recovery_store::execution_finished(conn, workspace, attempt)? {
            return Err(Error::RepositoryConflict(
                "Job execution or Host effects remain unconfirmed".into(),
            ));
        }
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
    capture_attempt_results(conn, workspace, id, now)?;

    read_backend_job(conn, workspace, id)?
        .ok_or_else(|| Error::Store("Completed Job disappeared".into()))
}

// Receiver responsibility follows immutable attempt identity, including older
// terminal attempts after retry. Duplicate settlement never resets handling.
fn capture_attempt_results(conn: &Connection, workspace: &str, job: &str, now: &str) -> Result<()> {
    // Deletion can fence a Job before settlement finishes. Keep result
    // bookkeeping, but do not try to create notifications for that Job.
    let deletion_owned: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM subject_deletion_jobs WHERE workspace_id=?1 AND job_id=?2)",
        params![workspace, job],
        |row| row.get(0),
    )?;
    for attempt in backend_job_recovery_store::history(conn, workspace, job)? {
        if attempt.state.terminal() {
            backend_job_result_handling::capture(conn, workspace, job, &attempt.attempt_id, now)?;
            if !deletion_owned {
                notification_routing::jobs::capture(conn, workspace, job, &attempt.attempt_id)?;
            }
        }
    }
    Ok(())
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
