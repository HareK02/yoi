//! Job transactions used by the ordinary dispatch/result owners. Remote calls
//! have no transaction-local retries and never run while a DB lock is held.
use super::{backend_job_settlement, backend_jobs, catalog::PostgresCatalog, unavailable};
use crate::backend_job::{
    BackendJobAttemptRecord, BackendJobAttemptState, BackendJobRequest, BackendJobReservation,
    BackendJobState, MemoryJobOrigin,
    execution_evidence::{ExecutionBinding, validate_fence},
};
use crate::backend_job_host_effects::{JobHostDrain, JobHostOwner};
use crate::{Error, Result};
use tokio_postgres::Transaction;
use worker_runtime::identity::RuntimeWorkerRef;

/// Both initial dispatch and receipt reconciliation bind only a Worker whose
/// registration has already committed. Neither operation publishes input here.
pub(super) async fn bind_registered_worker(
    tx: &Transaction<'_>,
    owner: &JobHostOwner,
    now: &str,
) -> Result<()> {
    let JobHostOwner {
        workspace_id,
        job_id,
        attempt_id,
        worker,
        runtime_run_id,
        ..
    } = owner;
    let registered = tx
        .query_opt(
            "SELECT 1 FROM worker_registry WHERE workspace_id=$1 AND runtime_id=$2 AND worker_id=$3
         AND retention_state='normal' FOR SHARE",
            &[workspace_id, &worker.runtime_id, &worker.worker_id],
        )
        .await
        .map_err(unavailable)?;
    if registered.is_none() {
        return Err(Error::WorkspacePermissionDenied(
            "Backend Job Worker not registered".into(),
        ));
    }
    let changed = tx.execute(
        "UPDATE backend_job_attempts SET state='dispatched',runtime_id=$4,worker_id=$5,runtime_run_id=$6,dispatched_at=$7,updated_at=$7
         WHERE workspace_id=$1 AND job_id=$2 AND attempt_id=$3 AND state='dispatching' AND worker_id IS NULL AND runtime_run_id IS NULL",
        &[workspace_id,job_id,attempt_id,&worker.runtime_id,&worker.worker_id,runtime_run_id,&now],
    ).await.map_err(unavailable)?;
    if changed != 1 {
        return Err(Error::RepositoryConflict(
            "Backend Job binding changed".into(),
        ));
    }
    Ok(())
}

impl PostgresCatalog {
    pub(crate) async fn reserve_generic_job(
        &self,
        workspace: &str,
        request: &BackendJobRequest,
        now: &str,
    ) -> Result<BackendJobReservation> {
        self.pool()
            .transact(async |tx| {
                // Claim in a separate transaction below: taking the Workspace slot
                // after the reservation locks a Job in the opposite order.
                backend_jobs::reserve_backend_job(tx, workspace, request, now).await
            })
            .await
    }

    pub(crate) async fn claim_generic_job(
        &self,
        workspace: &str,
        reserved: BackendJobReservation,
        now: &str,
    ) -> Result<(BackendJobReservation, bool)> {
        if reserved.resource_reused || reserved.attempt.state != BackendJobAttemptState::Reserved {
            return Ok((reserved, false));
        }
        self.pool()
            .transact(async |tx| {
                backend_jobs::claim_backend_job_attempt_dispatch(
                    tx,
                    workspace,
                    &reserved.attempt.job_id,
                    &reserved.attempt.attempt_id,
                    now,
                )
                .await
            })
            .await
    }

    pub(crate) async fn reserve_memory_job(
        &self,
        workspace: &str,
        request: &BackendJobRequest,
        origin: &MemoryJobOrigin,
        now: &str,
    ) -> Result<BackendJobReservation> {
        self.pool()
            .transact(async |tx| {
                let subject = super::subject_memory_job::require_producer_request(
                    tx, self, workspace, origin, request,
                )
                .await?;
                backend_jobs::reserve_for_domain(
                    tx,
                    workspace,
                    request,
                    now,
                    backend_jobs::JobDomain::Memory(&subject),
                    Some(origin),
                )
                .await
            })
            .await
    }

    pub(crate) async fn claim_memory_job(
        &self,
        workspace: &str,
        reserved: BackendJobReservation,
        origin: &MemoryJobOrigin,
        now: &str,
    ) -> Result<(BackendJobReservation, bool)> {
        if reserved.resource_reused || reserved.attempt.state != BackendJobAttemptState::Reserved {
            return Ok((reserved, false));
        }
        self.pool()
            .transact(async |tx| {
                let subject = super::subject_memory_job::require_producer_request(
                    tx,
                    self,
                    workspace,
                    origin,
                    &reserved.job.request,
                )
                .await?;
                if backend_jobs::read_memory_origin(tx, workspace, &reserved.attempt.job_id)
                    .await?
                    .as_ref()
                    != Some(origin)
                {
                    return Err(Error::WorkspacePermissionDenied(
                        "Saved Memory Job origin changed".into(),
                    ));
                }
                backend_jobs::claim_for_domain(
                    tx,
                    workspace,
                    &reserved.attempt.job_id,
                    &reserved.attempt.attempt_id,
                    now,
                    backend_jobs::JobDomain::Memory(&subject),
                )
                .await
            })
            .await
    }

    pub(crate) async fn next_unsent_memory_jobs(
        &self,
        workspace: &str,
        after: Option<&str>,
    ) -> Result<Vec<String>> {
        self.pool()
            .transact(async |tx| {
                tx.query(
                    "SELECT j.job_id FROM backend_jobs j JOIN backend_job_attempts a
              ON (a.workspace_id,a.job_id,a.attempt)=(j.workspace_id,j.job_id,j.current_attempt)
              WHERE j.workspace_id=$1 AND j.state='pending' AND a.state='reserved'
                AND j.input_disposition='available' AND j.memory_origin_json IS NOT NULL
                AND ($2::text IS NULL OR j.job_id COLLATE \"C\" > $2)
              ORDER BY j.job_id COLLATE \"C\" LIMIT 100",
                    &[&workspace, &after],
                )
                .await
                .map_err(unavailable)?
                .iter()
                .map(|row| row.try_get(0).map_err(unavailable))
                .collect()
            })
            .await
    }

    pub(crate) async fn read_unsent_memory_job(
        &self,
        workspace: &str,
        job_id: &str,
        now: &str,
    ) -> Result<Option<(BackendJobReservation, MemoryJobOrigin)>> {
        self.pool()
            .transact(async |tx| {
                let Some((job, attempt)) =
                    backend_jobs::read_current_job_attempt(tx, workspace, job_id).await?
                else {
                    return Ok(None);
                };
                if job.state != BackendJobState::Pending
                    || attempt.state != BackendJobAttemptState::Reserved
                {
                    return Ok(None);
                }
                let Some(origin) = backend_jobs::read_memory_origin(tx, workspace, job_id).await?
                else {
                    return Ok(None);
                };
                if backend_jobs::reserved_deadline_elapsed(&attempt, now)? {
                    backend_jobs::expire_unsent_memory_job(tx, workspace, job_id, now).await?;
                    return Ok(None);
                }
                job.load_executable_request()?;
                Ok(Some((
                    BackendJobReservation {
                        job,
                        attempt,
                        replayed: true,
                        resource_reused: false,
                    },
                    origin,
                )))
            })
            .await
    }

    pub(crate) async fn claim_journal_job(
        &self,
        workspace: &str,
        reserved: BackendJobReservation,
        now: &str,
    ) -> Result<(BackendJobReservation, bool)> {
        self.pool()
            .transact(async |tx| {
                super::journal_producer::require_linked_child(
                    tx,
                    self,
                    workspace,
                    &reserved.job.request,
                )
                .await?;
                if chrono::DateTime::parse_from_rfc3339(&reserved.attempt.deadline_at)
                    .map_err(|_| Error::Store("Invalid Journal Job deadline".into()))?
                    <= chrono::Utc::now()
                {
                    return Err(Error::RepositoryConflict(
                        "Reserved Journal child deadline elapsed".into(),
                    ));
                }
                backend_jobs::claim_for_domain(
                    tx,
                    workspace,
                    &reserved.attempt.job_id,
                    &reserved.attempt.attempt_id,
                    now,
                    backend_jobs::JobDomain::Journal,
                )
                .await
            })
            .await
    }

    /// Only the original allocation owner calls this, with the exact registered
    /// Worker and deterministic run ID; a stale claim may not be rebound.
    pub(crate) async fn bind_job_owner(
        &self,
        owner: &JobHostOwner,
        origin: Option<&MemoryJobOrigin>,
        now: &str,
    ) -> Result<BackendJobAttemptRecord> {
        let JobHostOwner {
            workspace_id,
            job_id,
            attempt_id,
            input_digest,
            worker,
            runtime_run_id,
        } = owner;
        self.pool()
            .transact(async |tx| {
                let domain_intent = if let Some(origin) = origin {
                    let saved = backend_jobs::read_job_inner(tx, workspace_id, job_id, false)
                        .await?
                        .ok_or_else(|| Error::Store("Allocated Memory Job is missing".into()))?;
                    super::subject_memory_job::require_producer_request(
                        tx,
                        self,
                        workspace_id,
                        origin,
                        &saved.request,
                    )
                    .await?;
                    Some(saved.intent_fingerprint)
                } else {
                    let saved = backend_jobs::read_job_inner(tx, workspace_id, job_id, false)
                        .await?
                        .ok_or_else(|| Error::Store("Allocated Job is missing".into()))?;
                    if saved.request.grants.subjektiv_journal.is_some() {
                        super::journal_producer::require_linked_child(
                            tx,
                            self,
                            workspace_id,
                            &saved.request,
                        )
                        .await?;
                        Some(saved.intent_fingerprint)
                    } else {
                        None
                    }
                };
                let job = backend_jobs::read_job_inner(tx, workspace_id, job_id, true)
                    .await?
                    .ok_or_else(|| Error::Store("Allocated Backend Job is missing".into()))?;
                let attempt = backend_jobs::read_attempt(tx, workspace_id, job_id, attempt_id)
                    .await?
                    .ok_or_else(|| {
                        Error::Store("Allocated Backend Job attempt is missing".into())
                    })?;
                let domain_ok = match domain_intent {
                    Some(intent) => intent == job.intent_fingerprint,
                    None => job.request.grants.is_empty(),
                };
                if !domain_ok
                    || job.state != BackendJobState::Pending
                    || attempt.state != BackendJobAttemptState::Dispatching
                    || attempt.worker.is_some()
                    || attempt.attempt != job.current_attempt
                    || job.input_digest != *input_digest
                    || attempt.input_digest != *input_digest
                    || *runtime_run_id != crate::backend_job::runtime_run_id(attempt_id)
                {
                    return Err(Error::RepositoryConflict(
                        "Backend Job allocation owner changed".into(),
                    ));
                }
                job.load_executable_request()?;
                bind_registered_worker(tx, owner, now).await?;
                backend_jobs::read_attempt(tx, workspace_id, job_id, attempt_id)
                    .await?
                    .ok_or_else(|| Error::Store("Bound Backend Job attempt disappeared".into()))
            })
            .await
    }

    /// Only a retained Host drain and independently observed controller evidence
    /// can connect ordinary accepted results to the common finalization owner.
    pub(crate) async fn settle_generic_job_with_drain(
        &self,
        expected: &BackendJobAttemptRecord,
        drain: &JobHostDrain,
        controller: &worker_runtime::execution::WorkerExecutionTermination,
        now: &str,
    ) -> Result<bool> {
        let workspace = &expected.workspace_id;
        let job_id = &expected.job_id;
        let host = serde_json::to_string(drain.owner())
            .map_err(|_| Error::Store("Cannot encode Host drain".into()))?;
        let controller = serde_json::to_string(controller)
            .map_err(|_| Error::Store("Cannot encode Controller evidence".into()))?;
        validate_fence(expected, &controller, &host)?;
        self.pool().transact(async |tx| {
            let job = backend_jobs::read_job_inner(tx, workspace, job_id, true).await?
                .ok_or_else(|| Error::Store("Backend Job missing for fence".into()))?;
            let history = backend_jobs::list_backend_job_attempts(tx,workspace,job_id).await?;
            if !job.request.grants.is_empty() || !matches!(job.state, BackendJobState::Finalizing | BackendJobState::Completed | BackendJobState::Failed)
                || !expected.state.terminal() || !history.contains(expected)
                || job.input_digest != expected.input_digest
            {
                return Err(Error::RepositoryConflict("Backend Job retained fence owner changed".into()));
            }
            let bindings = history.iter().map(ExecutionBinding::from).collect::<Vec<_>>();
            let history_json = serde_json::to_string(&bindings).map_err(|_| Error::Store("Cannot encode fence history".into()))?;
            tx.execute("INSERT INTO backend_job_execution_fences(workspace_id,job_id,attempt_id,owner_json,history_json,controller_json,host_json,recorded_at)
                VALUES ($1,$2,$3,$4,$5,$6,$4,$7) ON CONFLICT DO NOTHING",
                &[&workspace,&job_id,&expected.attempt_id,&host,&history_json,&controller,&now]).await.map_err(unavailable)?;
            backend_job_settlement::settle_fenced_backend_job(tx, workspace, job_id, now).await
        }).await
    }

    /// Catalog-only observation for an already bound request, not allocation or
    /// replay of an uncertain outbound call.
    pub(crate) async fn observe_bound_generic_job(
        &self,
        workspace: &str,
        worker: &RuntimeWorkerRef,
    ) -> Result<
        Option<(
            crate::backend_job::BackendJobRecord,
            BackendJobAttemptRecord,
        )>,
    > {
        self.pool()
            .transact(async |tx| backend_jobs::read_owned_job_attempt(tx, workspace, worker).await)
            .await
    }
}
