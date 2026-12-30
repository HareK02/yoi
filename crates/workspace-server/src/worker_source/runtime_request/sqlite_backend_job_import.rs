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
            // The source enforces a unique, positive attempt number per Job.
            // Count the complete original prefix, not just the surviving head.
            "SELECT EXISTS (SELECT 1 FROM main.backend_jobs j
              LEFT JOIN main.backend_job_recording_inputs r USING (workspace_id,job_id)
              WHERE r.job_id IS NULL AND j.current_attempt <> (
                  SELECT count(*) FROM main.backend_job_attempts a
                  WHERE (a.workspace_id,a.job_id)=(j.workspace_id,j.job_id)
                    AND a.attempt BETWEEN 1 AND j.current_attempt))",
            "SQLite Backend Job attempt history is incomplete",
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
            // The terminal attempt owns the result, even after a retry. A
            // decision may not exist yet if delivery preparation failed.
            "SELECT EXISTS (SELECT 1 FROM main.notification_sources s
              WHERE s.role='backend_job' AND (s.kind<>'backend_job_result' OR s.mr_owner_operation_id<>''
                OR s.actor IS NOT NULL OR s.event_index IS NOT NULL
                OR s.input_event_id IS NOT json_extract(s.facts_json,'$.backend_job.delivery_id')
                OR NOT EXISTS (SELECT 1 FROM main.backend_job_attempts a
                    JOIN main.backend_job_result_handling h USING(workspace_id,job_id,attempt_id)
                    WHERE a.workspace_id=s.workspace_id
                      AND a.job_id=json_extract(s.facts_json,'$.backend_job.job_id')
                      AND a.attempt_id=json_extract(s.facts_json,'$.backend_job.attempt_id')
                      AND a.state IN ('completed','failed')
                      AND a.result_digest IS json_extract(s.facts_json,'$.result_digest'))))",
            "SQLite Backend Job notification source does not bind its saved outcome",
        ),
        (
            "SELECT EXISTS (SELECT 1 FROM main.notification_sources s
                JOIN main.notification_decisions d ON d.source_sequence=s.sequence
                WHERE s.role='backend_job' AND d.delivery_id IS NOT s.input_event_id)",
            "SQLite Backend Job notification decision delivery ID does not match its source",
        ),
    ] {
        if conn.query_row(sql, [], |r| r.get::<_, bool>(0))? {
            return Err(reject(diagnostic));
        }
    }
    validate_delivery_evidence(conn)
}

fn validate_delivery_evidence(conn: &Connection) -> Result<()> {
    use crate::{backend_job::BackendJobRequest, store::TicketWorkerNotificationTarget};
    use worker_runtime::identity::RuntimeWorkerRef;

    // Preparation may stop before a decision; a request may stop before send
    // authorization or ACK. Read existing evidence without consulting current
    // Worker or binding authority, which may legitimately have disappeared.
    let mut stmt = conn.prepare(
        "SELECT d.disposition, r.content, r.target_json, t.target_json, a.target_json,
                j.request_json, json_extract(s.facts_json,'$.runtime_id'),
                json_extract(s.facts_json,'$.worker_id')
         FROM main.notification_sources s
         JOIN main.notification_decisions d ON d.source_sequence=s.sequence
         JOIN main.backend_jobs j ON j.workspace_id=s.workspace_id
              AND j.job_id=json_extract(s.facts_json,'$.backend_job.job_id')
         LEFT JOIN main.notification_requests r ON (r.workspace_id,r.delivery_id)=(d.workspace_id,d.delivery_id)
         LEFT JOIN main.notification_job_targets t ON (t.workspace_id,t.delivery_id)=(d.workspace_id,d.delivery_id)
         LEFT JOIN main.notification_acknowledgements a ON (a.workspace_id,a.delivery_id)=(d.workspace_id,d.delivery_id)
         WHERE s.role='backend_job'",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let disposition: String = row.get(0)?;
        let content: Option<String> = row.get(1)?;
        let request: Option<String> = row.get(2)?;
        let authorized: Option<String> = row.get(3)?;
        let ack: Option<String> = row.get(4)?;
        if (disposition == "deliver") != request.is_some() {
            return Err(reject(
                "SQLite Backend Job notification decision disagrees with saved request",
            ));
        }
        let Some(request) = request else { continue };
        let worker: RuntimeWorkerRef = serde_json::from_str(&request)
            .map_err(|_| reject("invalid saved SQLite Backend Job notification request target"))?;
        // The Job and captured source name the same fixed recipient as the
        // request; an internally consistent ACK chain cannot substitute it.
        let job_request: String = row.get(5)?;
        let job: BackendJobRequest = serde_json::from_str(&job_request)
            .map_err(|_| reject("invalid saved SQLite Backend Job request for notification"))?;
        let source_runtime: Option<String> = row.get(6)?;
        let source_worker: Option<String> = row.get(7)?;
        if job.notification_target.as_ref() != Some(&worker)
            || source_runtime.as_deref() != Some(worker.runtime_id.as_str())
            || source_worker.as_deref() != Some(worker.worker_id.as_str())
        {
            return Err(reject(
                "SQLite Backend Job notification request disagrees with its fixed recipient",
            ));
        }
        if content.is_none_or(|body| body.is_empty() || body.contains('\0')) {
            return Err(reject(
                "invalid saved SQLite Backend Job notification request content",
            ));
        }
        if let Some(raw) = authorized.as_deref() {
            let target: TicketWorkerNotificationTarget =
                serde_json::from_str(raw).map_err(|_| {
                    reject("invalid saved SQLite Backend Job notification authorized target")
                })?;
            if target.worker != worker || target.authentication_binding_id.is_empty() {
                return Err(reject(
                    "SQLite Backend Job notification authorized target disagrees with saved request",
                ));
            }
        }
        // The old ACK operation copies the authorization bytes verbatim.
        if ack.is_some() && ack != authorized {
            return Err(reject(
                "SQLite Backend Job notification ACK disagrees with saved authorized target",
            ));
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
