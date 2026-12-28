//! Preflight for the legacy lifecycle delivery ledger.
//!
//! A prepared request without an exact saved acknowledgement can be at any
//! point between preparation and Runtime acceptance. In particular the Runtime
//! can have accepted it and evicted the receipt from its bounded window. Never
//! turn that case into an unaccepted delivery that can be replayed.
use super::{Connection, Result, reject};

/// No native acceptance source is wired to this importer yet. This check is
/// read-only, precedes target admission, and does not authorize importing any
/// other lifecycle records (those still face the inventory and role checks).
pub(super) fn reject_unproven_acceptances(conn: &Connection) -> Result<()> {
    let indeterminate = conn.query_row(
        "SELECT EXISTS (
             SELECT 1 FROM main.notification_requests r
             JOIN main.notification_decisions d USING (workspace_id, delivery_id)
             JOIN main.notification_sources s ON s.sequence = d.source_sequence
             WHERE s.role = 'worker_lifecycle'
               AND NOT EXISTS (
                   SELECT 1 FROM main.notification_acknowledgements a
                   WHERE a.workspace_id = r.workspace_id AND a.delivery_id = r.delivery_id
                     AND a.target_json = r.target_json
               )
         )",
        [],
        |row| row.get::<_, bool>(0),
    )?;
    if indeterminate {
        return Err(reject(
            "indeterminate Worker lifecycle delivery acceptance: prepared request has no verified receipt; will not resend or acknowledge",
        ));
    }
    Ok(())
}
