//! Retires Workspace Memory without rewriting immutable Worker create receipts.
//! The replacement binding seals generic reservation evidence, not Memory data.
use super::*;

pub(super) const MIGRATION_NAME: &str = "Retire Workspace Memory storage and launch settings";

// Shared only by the ordered owner inside its existing transaction.

pub(super) fn evidence_fingerprint(
    conn: &Connection,
    workspace: &str,
    worker: &RuntimeWorkerRef,
    request: &str,
    create: &str,
    initialization: &str,
) -> Result<String> {
    let plan = crate::plugin_plan::worker_launch_plan(
        conn,
        workspace,
        &worker.runtime_id,
        &worker.worker_id,
    )?;
    let language: Option<String> = conn.query_row("SELECT subjektiv_memory_language FROM worker_create_reservations WHERE workspace_id=?1 AND runtime_id=?2 AND worker_id=?3",params![workspace,worker.runtime_id,worker.worker_id],|r|r.get(0))?;
    Ok(feature_initialization::CreateEvidence {
        workspace,
        worker,
        request,
        create,
        initialization,
        memory_language: language.as_deref(),
        plugin_plan: plan.as_ref().map(|p| p.fingerprint.as_str()),
    }
    .fingerprint())
}
