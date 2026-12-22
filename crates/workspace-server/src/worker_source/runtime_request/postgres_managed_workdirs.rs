//! Transaction locks for current Worker/Workdir attachment lifetimes.
//!
//! The persisted managed operation table is legacy history, not admission
//! authority. Current effects still use Worker and Workdir locks, exact link
//! lifetime checks, and real attachment/removal reservations at their write sites.

use tokio_postgres::Transaction;
use worker_runtime::identity::RuntimeWorkerRef;

use super::{
    workdir::lock_workdir, workdir_links::list_worker_workdir_links_on,
    worker_lifecycle::lock_worker_authority,
};
use crate::{Result, store::WorkerWorkdirLinkRecord};

/// Lock the full touched Workdir set in stable order. For a Worker-scoped
/// change, take its lifecycle lock before reading the current links and
/// calling this helper. Lock acquisition alone does not admit a write.
pub(super) async fn lock_workdirs_on(
    tx: &Transaction<'_>,
    workspace: &str,
    workdir_ids: &mut Vec<&str>,
) -> Result<()> {
    workdir_ids.sort_unstable();
    workdir_ids.dedup();
    for &id in workdir_ids.iter() {
        lock_workdir(tx, workspace, id).await?;
    }
    Ok(())
}

/// Read the current link set under the Worker lifecycle lock, then lock the
/// union of active and planned Workdirs through the caller's effect transaction.
/// Workdir-only writers must not later acquire a Worker lifecycle lock.
pub(super) async fn lock_worker_workdirs_on(
    tx: &Transaction<'_>,
    workspace: &str,
    worker: &RuntimeWorkerRef,
    planned_workdirs: &[&str],
) -> Result<Vec<WorkerWorkdirLinkRecord>> {
    lock_worker_authority(tx, workspace, &worker.worker_id).await?;
    let active = list_worker_workdir_links_on(tx, workspace, worker).await?;
    let mut touched = planned_workdirs.to_vec();
    touched.extend(active.iter().map(|link| link.workdir_id.as_str()));
    lock_workdirs_on(tx, workspace, &mut touched).await?;
    Ok(active)
}

// The Worker startup callers use the old name; preserve their lock order.
pub(super) use lock_worker_workdirs_on as require_managed_workdir_admission_for_worker;
