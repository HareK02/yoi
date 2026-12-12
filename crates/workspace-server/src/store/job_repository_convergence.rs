//! Published schema-154 branches retain their original receipts. Only the missing
//! Job delivery or Repository removal shape is installed, in the same transaction
//! as the convergence receipt. Existing outcomes and removal evidence are not replayed.
use super::*;

pub(super) const MIGRATION_NAME: &str =
    "Job result delivery and Repository registration removal schema convergence";

// Select the published history, not permission to accept its physical schema.
// A schema-154 baseline needs shape disambiguation only before convergence;
// after 155 its baseline row is unchanged and both shapes are required.
pub(super) fn repository_first_history(conn: &Connection, current: i64) -> Result<bool> {
    let history = workspace_schema_migration_history(conn)?;
    if let Some((_, name)) = history.iter().find(|(version, _)| *version == 154) {
        if name == repository_unregistration::MIGRATION_NAME {
            return Ok(true);
        }
        if current == 154 && name == SCHEMA_BASELINE_NAME {
            let repository = table_exists(conn, "repository_unregistration_receipts")?;
            let results = table_exists(conn, "backend_job_result_handling")?;
            if repository == results {
                return Err(Error::Store("Ambiguous schema-154 baseline shape".into()));
            }
            return Ok(repository);
        }
    }
    Ok(false)
}

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    if !conn.is_autocommit() || current_schema_version(conn)? != 154 {
        return Err(Error::Store(
            "Job and Repository convergence requires schema 154".into(),
        ));
    }
    let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Exclusive)?;
    storage_formats::verify_history(&tx, 154)?;
    if repository_first_history(&tx, 154)? {
        backend_job_result_handling::install(&tx)?;
    } else {
        tx.execute_batch(repository_unregistration::SCHEMA)?;
    }
    tx.execute(
        "INSERT INTO __yoi_schema_migrations(version,name) VALUES(155,?1)",
        [MIGRATION_NAME],
    )?;
    storage_formats::verify_history(&tx, 155)?;
    tx.commit()?;
    Ok(())
}
