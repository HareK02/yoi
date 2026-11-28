//! Schema-130 boundary: discard obsolete Job execution records, not their output.
//!
//! The storage lifecycle owner must quiesce all external Server/Runtime writers
//! before invoking this migration, including writers from older binaries. A local
//! SQLite transaction does not revoke their authority. Removing rows is NOT
//! execution termination, writer revocation, Journal completion or external
//! resource release. This module never
//! contacts a Runtime or Feature store, nor fabricates cleanup/removal receipts.
//! Worker allocation/removal records and Subject erasure fences retain their own
//! owners. An external running resource must be quiesced by that owner before the
//! destructive boundary; a terminal Job/cleanup flag is not proof of quiescence.
use super::{Connection, Error, Result};

pub(super) const MIGRATION_NAME: &str =
    "Discard obsolete Backend Jobs and retain only the current contract";

pub(super) const OBSOLETE_TABLES: &[&str] = &[
    "backend_job_deliveries",
    "notification_job_legacy_receipts",
    "backend_job_delivery_pre_content_history",
    "backend_job_attempt_pre_content_history",
    "backend_job_pre_content_history",
    "backend_job_attempt_upgrade_history",
    "backend_job_upgrade_history",
    "backend_job_attempt_legacy_state_history",
    "backend_job_legacy_state_history",
];

pub(super) const OBSOLETE_LIVE_TRIGGERS: &[&str] = &[
    "notification_job_legacy_no_update",
    "notification_job_legacy_no_delete",
    "backend_job_pre_content_retire_with_owner",
    "backend_job_pre_content_no_input_restore",
    "backend_job_upgrade_no_resume",
    "backend_job_upgrade_no_attempt",
    "backend_job_upgrade_no_attempt_reparent",
    "backend_job_attempt_upgrade_no_resume",
    "backend_job_reconciliation_no_legacy",
];

const OLD_DISPOSITION: &str =
    "CHECK (input_disposition IN ('available','reclaimed','erased','invalidated'))";
const CURRENT_DISPOSITION: &str = "CHECK (input_disposition IN ('available','reclaimed','erased'))";

/// Current-schema postcondition; no old-row allow/deny marker or repair sweep.
pub(super) fn verify(conn: &Connection) -> Result<()> {
    for name in OBSOLETE_TABLES.iter().chain(OBSOLETE_LIVE_TRIGGERS) {
        let exists: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name=?1)",
            [name],
            |row| row.get(0),
        )?;
        if exists {
            return Err(Error::Store(format!(
                "obsolete Job schema object remains: {name}"
            )));
        }
    }
    let ddl: String = conn.query_row(
        "SELECT sql FROM sqlite_schema WHERE name='backend_jobs'",
        [],
        |row| row.get(0),
    )?;
    if ddl.contains(OLD_DISPOSITION) || ddl.matches(CURRENT_DISPOSITION).count() != 1 {
        return Err(Error::Store(
            "current Job input disposition CHECK missing".into(),
        ));
    }
    require_foreign_keys_clean(conn)
}

fn require_foreign_keys_clean(conn: &Connection) -> Result<()> {
    let violations: i64 =
        conn.query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |row| {
            row.get(0)
        })?;
    if violations != 0 {
        return Err(Error::Store(
            "current-only Backend Job migration found foreign-key violations".into(),
        ));
    }
    Ok(())
}
