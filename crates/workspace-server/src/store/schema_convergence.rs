//! Converge published retained physical variants without replaying old upgrades.
//! Receipt-backed missing indexes and equivalent Workdir guards are the only
//! repairable differences; table data, Host FK variants and old receipts survive.
use super::*;

pub(super) const MIGRATION_NAME: &str = "Retained Server index and Workdir guard convergence";

pub(super) const INDEX_ORIGINS: [(&str, i64); 3] = [
    ("idx_worker_mutation_source_proof_jtis_expiry", 51),
    ("idx_worker_registry_workspace_runtime_worker", 75),
    ("ux_worker_workdir_attachment_reservation_id", 64),
];
pub(super) const WORKDIR_GUARDS: [&str; 2] = [
    "workdir_registry_insert_blocked_by_runtime_removal",
    "workdir_registry_update_blocked_by_runtime_removal",
];

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    if !conn.is_autocommit() || current_schema_version(conn)? != 147 {
        return Err(Error::Store(
            "Retained Server convergence requires schema 147 and its own transaction".into(),
        ));
    }
    let reference = storage_formats::current_reference()?;
    let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Exclusive)?;
    storage_formats::verify_history(&tx, 147)?;
    for (name, _) in INDEX_ORIGINS {
        let present: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name=?1)",
            [name],
            |row| row.get(0),
        )?;
        if !present {
            tx.execute_batch(&program(&reference, name)?)?;
        }
    }
    for name in WORKDIR_GUARDS {
        tx.execute_batch(&format!("DROP TRIGGER {name};"))?;
        tx.execute_batch(&program(&reference, name)?)?;
    }
    let violations: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_foreign_key_check)",
        [],
        |row| row.get(0),
    )?;
    if violations {
        return Err(Error::Store(
            "Retained Server convergence found foreign-key violations".into(),
        ));
    }
    tx.execute(
        "INSERT INTO __yoi_schema_migrations(version,name) VALUES(148,?1)",
        [MIGRATION_NAME],
    )?;
    storage_formats::verify_history(&tx, 148)?;
    tx.commit()?;
    Ok(())
}

fn program(reference: &Connection, name: &str) -> Result<String> {
    reference
        .query_row(
            "SELECT sql FROM sqlite_schema WHERE name=?1",
            [name],
            |row| row.get(0),
        )
        .map_err(Error::from)
}
