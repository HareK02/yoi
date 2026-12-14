//! Final cutover of pre-157 Workspace assignment storage. The host must detach
//! notification and runtime edges before the Ticket component removes identities.
use super::*;

pub(super) const MIGRATION_NAME: &str = "Retire Ticket handling, assignment inputs and delivery";

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Exclusive)?;
    if current_schema_version(&tx)? != 156 {
        return Err(Error::Store(
            "Ticket retirement requires Workspace schema 156".into(),
        ));
    }
    storage_formats::verify_history(&tx, 156)?;
    retire_assignment_routing::migrate(&tx)?;
    tx.execute_batch(
        "DROP VIEW ticket_active_worker_assignments;
        DROP TRIGGER ticket_terminal_releases_work;
        DROP TRIGGER ticket_assignment_delivery_origin_insert;
        DROP TRIGGER ticket_terminal_assignment_releases_work_insert;
        DROP TRIGGER ticket_terminal_assignment_releases_work_update;
        DROP TRIGGER ticket_active_worker_role_insert;
        DROP TRIGGER ticket_active_worker_role_update;
        DROP TRIGGER ticket_active_worker_principal_insert;
        DROP TRIGGER ticket_active_worker_principal_update;
        DROP TRIGGER ticket_assignment_ticket_parent_tombstone;
        DROP TRIGGER ticket_assignment_worker_parent_tombstone_delete;
        DROP TRIGGER ticket_assignment_worker_parent_tombstone_move;
        DROP TABLE ticket_assignment_delivery_acknowledgements;
        DROP TABLE ticket_assignment_delivery_requests;
        DROP TABLE ticket_assignment_deliveries;
        DROP TABLE ticket_assignment_content_inputs;
        DROP TABLE ticket_assignment_delivery_origins;
        DROP TABLE ticket_assignment_operation_fences;
        DROP TABLE ticket_assignment_ticket_tombstones;
        DROP TABLE ticket_assignment_worker_tombstones;
        DROP TABLE ticket_assignment_work_releases;",
    )?;
    ticket::migrate_sqlite_ticket_schema_in_transaction(&tx)
        .map_err(|e| Error::Store(format!("Ticket retirement failed: {e}")))?;
    tx.execute(
        "INSERT INTO __yoi_schema_migrations(version,name) VALUES(157,?1)",
        [MIGRATION_NAME],
    )?;
    storage_formats::verify_history(&tx, 157)?;
    tx.commit()?;
    Ok(())
}
