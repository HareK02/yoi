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

#[cfg(test)]
mod tests {
    //! Real SQLite migration and rollback; synthetic execution rows do not claim
    //! Runtime termination. Server integration covers the actual cleanup owner.
    use super::*;

    fn seed(conn: &Connection) {
        conn.execute_batch("INSERT INTO accounts(account_id,kind,handle,display_name,created_at,updated_at) VALUES('owner','user','owner','Owner','1','1'); INSERT INTO workspaces(workspace_id,owner_account_id,display_name,state,created_at,updated_at) VALUES('w','owner','Workspace','active','1','1');").unwrap();
        for (id, state, cleanup) in [
            ("success", "completed", "completed"),
            ("failure", "failed", "completed"),
            ("release-success", "completed", "pending"),
            ("release-failure", "failed", "executing"),
        ] {
            let result = (state == "completed").then_some("{\"accepted\":true}");
            let request = serde_json::json!({"job_id":id,"purpose":"fixture","input_ref":"saved","input":{"retained":true},"instruction":"Use saved input","profile":"builtin:backend-job"});
            conn.execute("INSERT INTO backend_jobs(workspace_id,job_id,purpose,input_digest,input_ref,request_json,intent_fingerprint,state,current_attempt,result_json,result_digest,created_at,updated_at,completed_at) VALUES('w',?1,'fixture','digest','saved',?2,'intent',?3,1,?4,?5,'created','accepted','accepted')", params![id,request.to_string(),state,result,result.map(|_|"result-digest")]).unwrap();
            conn.execute("INSERT INTO backend_job_attempts(workspace_id,job_id,attempt_id,attempt,input_digest,state,deadline_at,result_json,result_digest,worker_cleanup_state,created_at,updated_at,completed_at) VALUES('w',?1,?1,1,'digest',?2,'deadline',?3,?4,?5,'created','accepted','accepted')", params![id,state,result,result.map(|_|"result-digest"),cleanup]).unwrap();
        }
    }

    fn finish_fixture_cleanup(
        store: &SqliteWorkspaceStore,
        attempt: &BackendJobAttemptRecord,
        owned: bool,
    ) -> Result<BackendJobAttemptRecord> {
        if owned {
            let history = store.list_backend_job_attempts("w", &attempt.job_id)?;
            store.finish_backend_job_worker_cleanup_owned(
                "w",
                &history,
                attempt,
                BackendJobWorkerCleanupState::Completed,
                None,
                None,
                "released",
            )
        } else {
            store.finish_backend_job_worker_cleanup(
                "w",
                &attempt.job_id,
                &attempt.attempt_id,
                BackendJobWorkerCleanupState::Completed,
                None,
                None,
                "released",
            )
        }
    }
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
