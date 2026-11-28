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
use rusqlite::TransactionBehavior;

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

const NOTIFICATION_DELETE_GUARDS: &[&str] = &[
    "notification_sources_no_delete",
    "notification_decisions_no_delete",
    "notification_requests_no_delete",
    "notification_acknowledgements_no_delete",
    "notification_failures_no_delete",
    "notification_job_targets_no_delete",
    "notification_job_legacy_no_delete",
    "notification_source_preparation_failures_no_delete",
];

const OLD_DISPOSITION: &str =
    "CHECK (input_disposition IN ('available','reclaimed','erased','invalidated'))";
const CURRENT_DISPOSITION: &str = "CHECK (input_disposition IN ('available','reclaimed','erased'))";

/// Ordered owner entrypoint, never an ordinary open/recovery repair. The receipt,
/// row removal, DDL and temporarily removed immutable guards commit atomically.

fn rebuild_job_input_contract(conn: &Connection) -> Result<()> {
    let ddl: String = conn.query_row(
        "SELECT sql FROM sqlite_schema WHERE name='backend_jobs' AND type='table'",
        [],
        |row| row.get(0),
    )?;
    if ddl.matches(OLD_DISPOSITION).count() != 1 {
        return Err(Error::Store(
            "unrecognized retained Job input disposition CHECK".into(),
        ));
    }
    let programs = conn.prepare("SELECT name,sql FROM sqlite_schema WHERE tbl_name='backend_jobs' AND type IN ('index','trigger') AND sql IS NOT NULL ORDER BY type,name")?
        .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    // Same name, all physical columns and bytes, no ALTER RENAME FK rewriting.
    // Copy before restoring INSERT guards: retained Subject erasure fences must
    // not reject their own already-stored rows during a physical rebuild.
    conn.execute_batch("CREATE TEMP TABLE __yoi_current_jobs AS SELECT * FROM backend_jobs; DROP TABLE backend_jobs;")?;
    conn.execute_batch(&ddl.replacen(OLD_DISPOSITION, CURRENT_DISPOSITION, 1))?;
    conn.execute_batch("INSERT INTO backend_jobs SELECT * FROM temp.__yoi_current_jobs; DROP TABLE temp.__yoi_current_jobs;")?;
    for (name, sql) in programs {
        if name != "backend_job_identity_immutable" && name != "backend_job_input_retirement" {
            conn.execute_batch(&sql)?;
        }
    }
    conn.execute_batch(crate::backend_job::INPUT_RETENTION_TRIGGERS)?;
    Ok(())
}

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

#[cfg(test)]
#[path = "backend_job_current_tests.rs"]
mod tests;
