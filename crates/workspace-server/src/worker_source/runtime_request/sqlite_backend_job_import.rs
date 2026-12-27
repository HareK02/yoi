//! Validate the old Job graph before projecting it into native PG history.
//! Import never claims, dispatches, finalizes or routes a retained Job.

use rusqlite::Connection;
use tokio_postgres::Transaction;

use super::{reject, unavailable};
use crate::Result;

pub(super) fn validate(conn: &Connection) -> Result<()> {
    for (sql, diagnostic) in [
        (
            "SELECT EXISTS (SELECT 1 FROM main.backend_jobs j
              LEFT JOIN main.backend_job_recording_inputs r USING (workspace_id,job_id)
              WHERE (r.job_id IS NULL AND NOT EXISTS (
                  SELECT 1 FROM main.backend_job_attempts a WHERE (a.workspace_id,a.job_id,a.attempt)=(j.workspace_id,j.job_id,j.current_attempt)))
                 OR (r.job_id IS NOT NULL AND (j.current_attempt<>1 OR EXISTS (
                  SELECT 1 FROM main.backend_job_attempts a WHERE (a.workspace_id,a.job_id)=(j.workspace_id,j.job_id)))) )",
            "SQLite Backend Job current attempt or recording Host does not match its history",
        ),
        (
            "SELECT EXISTS (SELECT 1 FROM main.backend_job_attempts a JOIN main.backend_jobs j USING(workspace_id,job_id)
                WHERE a.attempt > j.current_attempt OR a.input_digest<>j.input_digest
                    OR (a.attempt=j.current_attempt AND j.state='completed'
                        AND (a.state<>'completed' OR a.result_digest IS NOT j.result_digest
                             OR a.result_json IS NOT j.result_json)))",
            "SQLite Backend Job attempt identity or committed outcome disagrees with its Job",
        ),
        (
            // Match the old Reserved -> Failed evidence constraints. Import
            // preserves the exact timestamp, never generates proof from a failed state.
            "SELECT EXISTS (SELECT 1 FROM main.backend_job_attempts a WHERE a.allocation_precluded_at IS NOT NULL
              AND (a.state<>'failed' OR a.runtime_id IS NOT NULL OR a.worker_id IS NOT NULL
                   OR a.runtime_run_id IS NOT NULL OR a.dispatched_at IS NOT NULL
                   OR a.allocation_precluded_at IS NOT a.completed_at
                   OR COALESCE(trim(a.failure_category),'')=''))",
            "invalid saved SQLite Backend Job allocation preclusion",
        ),
        (
            "SELECT EXISTS (SELECT 1 FROM main.notification_sources s
              WHERE s.role='backend_job' AND (s.kind<>'backend_job_result' OR s.mr_owner_operation_id<>''
                OR s.actor IS NOT NULL OR s.event_index IS NOT NULL
                OR s.input_event_id IS NOT json_extract(s.facts_json,'$.backend_job.delivery_id')
                OR NOT EXISTS (SELECT 1 FROM main.backend_jobs j JOIN main.backend_job_attempts a USING(workspace_id,job_id)
                    JOIN main.backend_job_result_handling h USING(workspace_id,job_id,attempt_id)
                    WHERE j.workspace_id=s.workspace_id
                      AND j.job_id=json_extract(s.facts_json,'$.backend_job.job_id')
                      AND a.attempt_id=json_extract(s.facts_json,'$.backend_job.attempt_id')
                      AND j.state='completed' AND a.state='completed' AND a.attempt=j.current_attempt
                      AND a.result_digest IS json_extract(s.facts_json,'$.result_digest'))))",
            "SQLite Backend Job notification source does not bind its saved outcome",
        ),
    ] {
        if conn.query_row(sql, [], |r| r.get::<_, bool>(0))? {
            return Err(reject(diagnostic));
        }
    }
    Ok(())
}

pub(super) async fn reconcile_native_columns(tx: &Transaction<'_>) -> Result<()> {
    // Memory origin is new authority-bound evidence; it cannot be recovered
    // from the SQLite request. Generated Worker/Host columns are verified by
    // comparing the discriminator and native constraints, not synthesizing a
    // dummy Worker attempt.
    let matches: bool = tx
        .query_one(
            "SELECT NOT EXISTS (SELECT 1 FROM yoi_catalog.backend_jobs j
                WHERE j.memory_origin_json IS NOT NULL
                   OR j.recording_host <> EXISTS (SELECT 1 FROM yoi_catalog.backend_job_recording_inputs r
                       WHERE (r.workspace_id,r.job_id)=(j.workspace_id,j.job_id)))",
            &[],
        )
        .await
        .map_err(unavailable)?
        .try_get(0)
        .map_err(unavailable)?;
    if !matches {
        return Err(reject("PostgreSQL comparison mismatch in native Job shape"));
    }
    Ok(())
}
