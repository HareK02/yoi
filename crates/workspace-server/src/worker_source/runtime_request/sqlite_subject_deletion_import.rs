//! Offline preservation of Subject deletion progress. No row converts a legacy
//! Worker receipt or a Subject domain deletion fence into new PG authority.

use super::{Connection, Kind, Result, Source, Table, reject};

pub(super) const TABLES: &[Table] = &[
    table!(legacy_subject_deletions, Source::Table("subject_deletions"); workspace_id Text, subject_id Text, operation_id Text, completed Flag, jobs_erased Flag),
    table!(legacy_subject_deletion_workers, Source::Table("subject_deletion_workers"); workspace_id Text, subject_id Text, runtime_id Text, worker_id Text, is_job Flag, prior_removal_operation_id Text, originals_absent Flag),
    table!(legacy_subject_deletion_removals, Source::Table("subject_deletion_removals"); workspace_id Text, subject_id Text, runtime_id Text, worker_id Text, operation_id Text, input_fingerprint Text, request_json Text, completed Flag, job_purge_receipt_json Text),
    table!(legacy_subject_deletion_jobs, Source::Table("subject_deletion_jobs"); workspace_id Text, subject_id Text, job_id Text),
    table!(legacy_subject_deletion_allocations, Source::Table("subject_deletion_allocations"); workspace_id Text, subject_id Text, allocation_key Text),
];

pub(super) fn validate(conn: &Connection) -> Result<()> {
    for (sql, reason) in [
        (
            "SELECT EXISTS(SELECT 1 FROM main.subject_deletions WHERE completed=1 AND jobs_erased<>1)",
            "SQLite Subject deletion completion lacks its Job erasure fence",
        ),
        (
            "SELECT EXISTS (
                SELECT 1 FROM main.subject_deletion_workers w
                LEFT JOIN main.worker_removal_operations r ON r.operation_id=w.prior_removal_operation_id
                WHERE w.prior_removal_operation_id IS NOT NULL AND
                    (r.state IS NOT 'succeeded' OR (r.workspace_id,r.runtime_id,r.worker_id)
                        IS NOT (w.workspace_id,w.runtime_id,w.worker_id)))",
            "SQLite Subject deletion prior removal is not the exact saved Worker success",
        ),
        (
            "SELECT EXISTS (
                SELECT 1 FROM main.subject_deletion_removals d
                LEFT JOIN main.subject_deletion_workers w USING (workspace_id,subject_id,runtime_id,worker_id)
                LEFT JOIN main.worker_removal_operations r ON r.operation_id=d.operation_id
                WHERE w.prior_removal_operation_id IS NOT NULL
                   OR (r.workspace_id,r.runtime_id,r.worker_id,r.input_fingerprint)
                        IS NOT (d.workspace_id,d.runtime_id,d.worker_id,d.input_fingerprint)
                   OR r.state NOT IN ('planned','executing','failed','succeeded')
                   OR (d.completed=1 AND r.state IS NOT 'succeeded')
                   OR json_type(d.request_json) IS NOT 'object'
                   OR (json_extract(d.request_json,'$.workspace_id'),json_extract(d.request_json,'$.source_runtime_id'),
                       json_extract(d.request_json,'$.worker_id'),json_extract(d.request_json,'$.operation_id'),
                       json_extract(d.request_json,'$.input_fingerprint'),json_extract(d.request_json,'$.archive_id'),
                       json_extract(d.request_json,'$.removed_at'),json_extract(d.request_json,'$.policy_id'),
                       json_extract(d.request_json,'$.session_disposition'),json_extract(d.request_json,'$.diagnostics_disposition'))
                       IS NOT (d.workspace_id,d.runtime_id,d.worker_id,d.operation_id,d.input_fingerprint,r.archive_id,
                               r.created_at,r.policy_id,r.session_disposition,r.diagnostics_disposition)
                   OR (d.completed=1 AND w.is_job=1 AND d.job_purge_receipt_json IS NULL)
                   OR (d.job_purge_receipt_json IS NOT NULL AND (
                        d.completed=0 OR json_type(d.job_purge_receipt_json) IS NOT 'object'
                        OR (json_extract(d.job_purge_receipt_json,'$.workspace_id'),
                            json_extract(d.job_purge_receipt_json,'$.worker_id'),
                            json_extract(d.job_purge_receipt_json,'$.operation_id'),
                            json_extract(d.job_purge_receipt_json,'$.input_fingerprint'))
                           IS NOT (d.workspace_id,d.worker_id,d.operation_id,d.input_fingerprint))))",
            "SQLite Subject deletion pinned request or receipt does not match retained Worker removal",
        ),
        // Mirror erase_subject_deleted_jobs, not the wider Job admission fence.
        // The archive's foreign_key_check already rejects Job dependents without
        // their Job and notification dependents without their source/decision.
        // The content-free identity ledgers are intentionally outside this scope.
        (
            "SELECT EXISTS (
                SELECT 1 FROM main.subject_deletions d
                JOIN main.subject_deletion_jobs j USING (workspace_id,subject_id)
                JOIN main.backend_jobs b ON b.workspace_id=j.workspace_id AND b.job_id=j.job_id
                WHERE d.jobs_erased=1)",
            "SQLite Subject deletion Job erasure contradicts a retained Backend Job body",
        ),
        (
            "SELECT EXISTS (
                SELECT 1 FROM main.subject_deletions d
                JOIN main.subject_deletion_jobs j USING (workspace_id,subject_id)
                JOIN main.notification_sources s ON s.workspace_id=j.workspace_id
                    AND j.job_id=json_extract(s.facts_json,'$.backend_job.job_id')
                WHERE d.jobs_erased=1 AND s.role='backend_job')",
            "SQLite Subject deletion Job erasure contradicts a retained Backend Job notification source",
        ),
        // Mirror require_worker_receipts: erasure gates Jobs, completion gates all Workers.
        // A pin takes priority over absence and later receipts; the check above validates its
        // exact operation, request and (for a completed Job pin) purge receipt.
        (
            "SELECT EXISTS (
                SELECT 1 FROM main.subject_deletions s
                JOIN main.subject_deletion_workers w USING (workspace_id,subject_id)
                JOIN main.subject_deletion_removals d USING (workspace_id,subject_id,runtime_id,worker_id)
                WHERE (s.completed=1 OR (s.jobs_erased=1 AND w.is_job=1)) AND d.completed<>1)",
            "SQLite Subject deletion progress has an incomplete pinned Worker removal receipt",
        ),
        // The earlier prior-receipt check already requires exact succeeded operation and
        // Worker identity. Only unpinned Workers with no saved absence or prior ID can use
        // a later canonical removal or create recovery.
        (
            "SELECT EXISTS (
                SELECT 1 FROM main.subject_deletions s
                JOIN main.subject_deletion_workers w USING (workspace_id,subject_id)
                WHERE (s.completed=1 OR (s.jobs_erased=1 AND w.is_job=1))
                  AND w.originals_absent=0 AND w.prior_removal_operation_id IS NULL
                  AND NOT EXISTS (
                    SELECT 1 FROM main.subject_deletion_removals d
                    WHERE (d.workspace_id,d.subject_id,d.runtime_id,d.worker_id)
                        = (w.workspace_id,w.subject_id,w.runtime_id,w.worker_id))
                  AND NOT EXISTS (
                    SELECT 1 FROM main.worker_removal_operations r
                    WHERE (r.workspace_id,r.runtime_id,r.worker_id)=(w.workspace_id,w.runtime_id,w.worker_id)
                      AND r.state='succeeded' AND r.metadata_disposition='tombstone'
                      AND ((w.is_job=1 AND r.session_disposition='purge' AND r.diagnostics_disposition='purge')
                        OR (w.is_job=0 AND r.session_disposition='archive'
                            AND r.archive_retention_kind='forever' AND r.diagnostics_disposition='retain')))
                  AND NOT (w.is_job=0 AND EXISTS (
                    SELECT 1 FROM main.subject_create_recoveries c
                    WHERE (c.workspace_id,c.runtime_id,c.worker_id)=(w.workspace_id,w.runtime_id,w.worker_id)
                      AND c.completed=1)))",
            "SQLite Subject deletion progress lacks canonical Worker removal/create recovery receipts",
        ),
    ] {
        if conn.query_row(sql, [], |row| row.get::<_, bool>(0))? {
            return Err(reject(reason));
        }
    }
    Ok(())
}
