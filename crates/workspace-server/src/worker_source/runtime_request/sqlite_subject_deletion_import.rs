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
    ] {
        if conn.query_row(sql, [], |row| row.get::<_, bool>(0))? {
            return Err(reject(reason));
        }
    }
    Ok(())
}
