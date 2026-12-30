//! Offline Job recovery/reference evidence. Copy the saved rows, not a recovery plan.

use rusqlite::Connection;

use super::{Kind, Source, Table, reject};
use crate::{Result, backend_job::MAX_JOB_FAILURE_BYTES};

// Import after the Job/attempt graph and its legacy markers. The captured
// reference-migration Job IDs do not refer to rows in the current Job graph.
// A saved physical identity (or NULL) must never authorize opening a Feature DB,
// draining its migration, or resolving a retired Job input_ref.
pub(super) const TABLES: &[Table] = &[
    table!(legacy_backend_job_reconciliation, Source::Table("backend_job_reconciliation");
        workspace_id Text, job_id Text, attempt_id Text, cause Text, detail Text,
        next_action Text, updated_at Text),
    table!(legacy_backend_job_recovery_probes, Source::Table("backend_job_recovery_probes");
        workspace_id Text, job_id Text, attempt_id Text, successful_writes Int),
    table!(legacy_backend_job_reference_migration_targets, Source::Table("backend_job_reference_migration_targets");
        workspace_id Text, physical_identity Text),
    table!(legacy_backend_job_reference_migration_jobs, Source::Table("backend_job_reference_migration_jobs");
        workspace_id Text, job_id Text),
];

pub(super) fn validate(conn: &Connection) -> Result<()> {
    // The writer rejects Unicode-whitespace-only labels and bounds UTF-8
    // bytes, beyond the SQLite CHECKs. Do not trim or truncate saved evidence.
    let mut stmt =
        conn.prepare("SELECT cause,detail,next_action FROM main.backend_job_reconciliation")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let cause: String = row.get(0)?;
        let detail: String = row.get(1)?;
        let next_action: String = row.get(2)?;
        if cause.trim().is_empty()
            || cause.len() > 128
            || detail.len() > MAX_JOB_FAILURE_BYTES
            || next_action.trim().is_empty()
            || next_action.len() > 512
        {
            return Err(reject(
                "invalid saved SQLite Backend Job reconciliation text",
            ));
        }
    }
    Ok(())
}
