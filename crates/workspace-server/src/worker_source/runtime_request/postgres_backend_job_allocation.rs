//! Catalog half of original Job allocation recovery. A reservation is evidence
//! of the original intent, not proof that the Runtime accepted or stopped it.

use super::{
    backend_job_execution::bind_registered_worker, backend_jobs, catalog::PostgresCatalog,
    feature_worker_launch, unavailable,
};
use crate::backend_job::{
    BackendJobAttemptState, BackendJobState, allocation_key, validate_current_allocation_intent,
};
use crate::backend_job_host_effects::JobHostOwner;
use crate::hosts::{RemoteWorkerRuntime, WorkspaceWorkerRuntime};
use crate::store::WorkspaceRuntimeBinding;
use crate::{Error, Result};
use chrono::{SecondsFormat, Utc};
use tokio_postgres::Transaction;
use worker_runtime::catalog::BackendJobExecutionBinding;
use worker_runtime::identity::{RuntimeWorkerRef, WorkerId};

#[derive(Debug, PartialEq, Eq)]
pub(super) struct OriginalJobAllocation {
    pub(super) worker: RuntimeWorkerRef,
    pub(super) create_fingerprint: String,
    binding: BackendJobExecutionBinding,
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
        binding: BackendJobExecutionBinding {
            job_id: attempt.job_id,
            attempt_id: attempt.attempt_id,
            input_digest: Some(attempt.input_digest),
            subjektiv_consolidation: job.request.grants.subjektiv_consolidation.is_some(),
            subjektiv_journal: job.request.grants.subjektiv_journal.is_some(),
        },
    }))
}

impl PostgresCatalog {
    /// Look up original allocation receipts before binding a recovered Worker.
    /// Runtime operations are read-only and always outside the PG transaction.
    /// The original submit remains unknown: never reopen Host admission or send it.
    pub(crate) async fn observe_unconfirmed_job_allocations(
        &self,
        workspace: &str,
        runtime: Option<(&WorkspaceRuntimeBinding, &RemoteWorkerRuntime)>,
    ) -> Result<()> {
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
                    Ok(Some(allocation)) => {
                        let Some((selected, runtime)) = runtime.filter(|(selected, _)| {
                            selected.workspace_id == workspace
                                && selected.runtime_id == allocation.worker.runtime_id
                        }) else {
                            tracing::warn!(workspace, job_id=%id, "Original Job Runtime not selected; preserving attempt");
                            continue;
                        };
                        let client = runtime.clone();
                        let request_worker = allocation.worker.worker_id.clone();
                        let fingerprint = allocation.create_fingerprint.clone();
                        let binding = allocation.binding.clone();
                        let receipt = tokio::task::spawn_blocking(move || {
                            client.lookup_job_worker_creation(
                                &request_worker,
                                &fingerprint,
                                &binding,
                            )
                        })
                        .await;
                        if !matches!(receipt, Ok(Ok(Some(ref worker))) if worker.worker == allocation.worker)
                        {
                            tracing::warn!(workspace, job_id=%id, "Exact original Job Worker receipt unconfirmed; preserving attempt");
                            continue;
                        }
                        match self
                            .bind_recovered_generic_job(workspace, selected, id, &allocation)
                            .await
                        {
                            Ok(true) => {
                                tracing::info!(workspace, job_id=%id, "Bound original Job allocation without replaying input")
                            }
                            Ok(false)
                            | Err(
                                Error::Store(_)
                                | Error::RepositoryConflict(_)
                                | Error::WorkspacePermissionDenied(_)
                                | Error::InvalidInput(_),
                            ) => {
                                tracing::warn!(workspace, job_id=%id, "Original Job receipt no longer matches an admitted catalog allocation; preserving attempt");
                            }
                            Err(error) => return Err(error),
                        }
                    }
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

    async fn bind_recovered_generic_job(
        &self,
        workspace: &str,
        selected: &WorkspaceRuntimeBinding,
        job_id: &str,
        allocation: &OriginalJobAllocation,
    ) -> Result<bool> {
        self.pool()
            .transact(async |tx| {
                let Some(job) = backend_jobs::read_job_inner(tx, workspace, job_id, true).await?
                else {
                    return Ok(false);
                };
                // Admission and policy for Subject-specific grants stay with the
                // producer owner; this continuation only binds generic Jobs.
                if !job.request.grants.is_empty() || job.load_executable_request().is_err() {
                    return Ok(false);
                }
                if selected.workspace_id != workspace
                    || selected.runtime_id != allocation.worker.runtime_id
                    || read_original_job_allocation(tx, workspace, job_id)
                        .await?
                        .as_ref()
                        != Some(allocation)
                {
                    return Ok(false);
                }
                super::worker_lifecycle::require_launch_binding(
                    tx,
                    workspace,
                    &selected.runtime_id,
                    &selected.binding_id,
                )
                .await?;
                let attempt_id = &allocation.binding.attempt_id;
                let owner = JobHostOwner {
                    workspace_id: workspace.into(),
                    job_id: job_id.into(),
                    attempt_id: attempt_id.clone(),
                    input_digest: job.input_digest,
                    worker: allocation.worker.clone(),
                    runtime_run_id: crate::backend_job::runtime_run_id(attempt_id),
                };
                bind_registered_worker(
                    tx,
                    &owner,
                    &Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true),
                )
                .await?;
                Ok(true)
            })
            .await
    }
}
