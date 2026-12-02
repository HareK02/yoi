//! Workspace delivery/start guards at the selected Ticket Subject schema boundary.
//! Ticket owns its principal tables, domain guards and component ledger.
//! Historical principal evidence never grants delivery or execution authority.
use super::*;

pub(super) const LEGACY_DIAGNOSTIC: &str = "Legacy Orchestrator identity retained without a trustworthy historical Subject mapping; nonoperational, explicit authorized Subject assignment required. Saved history and receipts do not grant execution authority.";

const HOST_GUARDS: [&str; 2] = [
    "ticket_legacy_orchestrator_delivery_no_insert",
    "ticket_legacy_orchestrator_start_no_insert",
];

/// Composition verifies the selected Ticket boundary and installs host guards.
pub(super) fn install(conn: &Connection, current_ticket: bool) -> Result<()> {
    if conn.is_autocommit() {
        return Err(Error::Store(
            "Subject assignment migration requires a caller-owned transaction".into(),
        ));
    }
    ticket_worker_separation::verify_ticket_boundary(conn, current_ticket).map_err(|error| {
        Error::Store(format!(
            "Ticket Subject component composition failed: {error}"
        ))
    })?;
    conn.execute_batch(HOST_GUARDS_SQL)?;
    verify_boundary(conn, current_ticket)
}

pub(super) fn verify(conn: &Connection) -> Result<()> {
    verify_boundary(conn, true)
}

/// Read-only verification delegates the owning table/domain-guard contract to
/// Ticket at the selected boundary. Workspace verifies only its two complete
/// trigger definitions/targets, followed by host database integrity and FK
/// validation. No repair is performed.
pub(super) fn verify_boundary(conn: &Connection, current_ticket: bool) -> Result<()> {
    ticket_worker_separation::verify_ticket_boundary(conn, current_ticket).map_err(|error| {
        Error::Store(format!(
            "Ticket Subject schema verification failed: {error}"
        ))
    })?;
    let canonical = Connection::open_in_memory()?;
    canonical.execute_batch("CREATE TABLE ticket_assignment_deliveries(workspace_id TEXT,assignment_id TEXT);
        CREATE TABLE ticket_assignment_operation_fences(workspace_id TEXT,orchestrator_assignment_id TEXT);")?;
    canonical.execute_batch(HOST_GUARDS_SQL)?;
    for name in HOST_GUARDS {
        let expected = trigger_definition(&canonical, name)?;
        let actual = trigger_definition(conn, name)?;
        if actual != expected {
            return Err(Error::Store(format!(
                "Workspace Subject guard {name} differs from canonical SQL or target"
            )));
        }
    }
    let integrity: String = conn.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
    if integrity != "ok" {
        return Err(Error::Store(format!(
            "Workspace Subject migration integrity check failed: {integrity}"
        )));
    }
    let violations: i64 =
        conn.query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |row| {
            row.get(0)
        })?;
    if violations != 0 {
        return Err(Error::Store(
            "Workspace Subject migration foreign-key violation".into(),
        ));
    }
    Ok(())
}

fn trigger_definition(conn: &Connection, name: &str) -> Result<(String, String)> {
    conn.query_row(
        "SELECT tbl_name,sql FROM main.sqlite_schema WHERE type='trigger' AND name=?1",
        [name],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()?
    .ok_or_else(|| Error::Store(format!("Missing Workspace Subject guard {name}")))
}

pub(super) const HOST_GUARDS_SQL: &str = r#"
CREATE TRIGGER ticket_legacy_orchestrator_delivery_no_insert
BEFORE INSERT ON ticket_assignment_deliveries
WHEN EXISTS(SELECT 1 FROM ticket_worker_assignments a
 WHERE a.workspace_id=NEW.workspace_id AND a.assignment_id=NEW.assignment_id
 AND a.role='orchestrator' AND a.principal_kind!='subject')
BEGIN SELECT RAISE(ABORT,'Legacy Orchestrator responsibility is nonoperational'); END;
CREATE TRIGGER ticket_legacy_orchestrator_start_no_insert
BEFORE INSERT ON ticket_assignment_operation_fences
WHEN NOT EXISTS(SELECT 1 FROM ticket_worker_assignments a
 WHERE a.workspace_id=NEW.workspace_id AND a.assignment_id=NEW.orchestrator_assignment_id
 AND a.role='orchestrator' AND a.principal_kind='subject')
BEGIN SELECT RAISE(ABORT,'Ticket startup fence requires Subject responsibility'); END;
"#;
