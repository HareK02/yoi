//! Catalog half of original Job allocation recovery. A reservation is evidence
//! of the original intent, not proof that the Runtime accepted or stopped it.

use super::{backend_jobs, catalog::PostgresCatalog, feature_worker_launch, unavailable};
use crate::backend_job::{
    BackendJobAttemptState, BackendJobState, allocation_key, validate_current_allocation_intent,
};
use crate::{Error, Result};
use tokio_postgres::Transaction;
use worker_runtime::identity::{RuntimeWorkerRef, WorkerId};

#[derive(Debug, PartialEq, Eq)]
pub(super) struct OriginalJobAllocation {
    pub(super) worker: RuntimeWorkerRef,
    pub(super) create_fingerprint: String,
}

pub(super) async fn read_original_job_allocation(
    tx: &Transaction<'_>,
    workspace: &str,
    job_id: &str,
) -> Result<Option<OriginalJobAllocation>> {
    let Some((job, attempt)) =
        backend_jobs::read_current_job_attempt(tx, workspace, job_id).await?
    else {
        return Ok(None);
    };
    if job.state != BackendJobState::Pending
        || attempt.state != BackendJobAttemptState::Dispatching
        || attempt.worker.is_some()
        || attempt.runtime_run_id.is_some()
    {
        return Ok(None);
    }
    validate_current_allocation_intent(workspace, &job, &attempt)?;
    let key = allocation_key(&attempt.attempt_id);
    let Some(row) = tx
        .query_opt(
            "SELECT r.runtime_id,r.worker_id,r.create_fingerprint,r.state,r.singleton_key,r.singleton_generation,
                    w.retention_state
               FROM worker_create_reservations r LEFT JOIN worker_registry w
               USING (workspace_id,runtime_id,worker_id)
              WHERE r.workspace_id=$1 AND r.allocation_key=$2 FOR SHARE OF r",
            &[&workspace, &key],
        )
        .await
        .map_err(unavailable)?
    else {
        return Ok(None);
    };
    let state: &str = row.try_get(3).map_err(unavailable)?;
    let singleton: Option<&str> = row.try_get(4).map_err(unavailable)?;
    let generation: Option<i64> = row.try_get(5).map_err(unavailable)?;
    let retention: Option<&str> = row.try_get(6).map_err(unavailable)?;
    if !matches!(state, "reserved" | "created")
        || singleton.is_some()
        || generation.is_some()
        || retention.is_some_and(|state| state != "normal")
    {
        return Err(Error::RepositoryConflict(
            "Original Job allocation is not a retained dedicated Worker creation".into(),
        ));
    }
    // Same frozen create evidence as ordinary Worker admission, including
    // Profile initialization. Current defaults cannot reconstruct an old receipt.
    feature_worker_launch::saved_worker_feature_initialization(tx, workspace, &key)
        .await?
        .ok_or_else(|| Error::Store("Original Job Worker reservation disappeared".into()))?;
    let worker_id: &str = row.try_get(1).map_err(unavailable)?;
    let create: String = row.try_get(2).map_err(unavailable)?;
    let id = worker_id
        .parse::<WorkerId>()
        .map_err(|_| Error::Store("Invalid original Job Worker identity".into()))?;
    if id.to_string() != worker_id || create.is_empty() {
        return Err(Error::Store("Invalid original Job create evidence".into()));
    }
    Ok(Some(OriginalJobAllocation {
        worker: RuntimeWorkerRef::new(row.try_get::<_, &str>(0).map_err(unavailable)?, worker_id),
        create_fingerprint: create,
    }))
}

impl PostgresCatalog {
    /// Reopen the original catalog allocation for each current unknown attempt.
    /// No create, submit, stop, Host admission or attempt mutation occurs here.
    /// The normal Remote Runtime does not yet expose the exact Job receipt read.
    pub(crate) async fn observe_unconfirmed_job_allocations(&self, workspace: &str) -> Result<()> {
        const PAGE: i64 = 100;
        let mut after: Option<String> = None;
        loop {
            let ids: Vec<String> = self.pool().transact(async |tx| {
                tx.query(
                    "SELECT a.job_id FROM backend_job_attempts a JOIN backend_jobs j USING (workspace_id,job_id)
                      WHERE a.workspace_id=$1 AND a.attempt=j.current_attempt AND j.state='pending'
                        AND a.state='dispatching' AND a.worker_id IS NULL
                        AND ($2::text IS NULL OR a.job_id COLLATE \"C\" > $2)
                      ORDER BY a.job_id COLLATE \"C\" LIMIT $3",
                    &[&workspace, &after, &PAGE],
                ).await.map_err(unavailable)?.iter().map(|r| r.try_get(0).map_err(unavailable)).collect()
            }).await?;
            for id in &ids {
                let observed = self
                    .pool()
                    .transact(async |tx| read_original_job_allocation(tx, workspace, id).await)
                    .await;
                match observed {
                    Ok(Some(_)) => tracing::warn!(workspace, job_id=%id,
                        "Retained original Job allocation; exact Runtime receipt still required"),
                    Ok(None) => tracing::warn!(workspace, job_id=%id,
                        "No current Job allocation reservation observed; no replacement admitted"),
                    Err(
                        Error::Store(_) | Error::InvalidInput(_) | Error::RepositoryConflict(_),
                    ) => {
                        tracing::warn!(workspace, job_id=%id,
                            "Original Job allocation evidence does not agree; preserving attempt");
                    }
                    Err(error) => return Err(error),
                }
            }
            if ids.len() < PAGE as usize {
                return Ok(());
            }
            after = ids.into_iter().last();
        }
    }
}
