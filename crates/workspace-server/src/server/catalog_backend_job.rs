//! The catalog dispatch stages for a trusted Job producer. The common runner
//! owns execution; a domain producer separately owns the bounded input and
//! immutable origin and rechecks its authority at each admission.
use super::*;
use crate::backend_job::{
    BackendJobRecord, MemoryJobOrigin, allocation_key, input_request, receipt_matches,
};
use crate::backend_job_host_effects::{JobHostEffects, JobHostOwner};
use crate::worker_source::PostgresCatalog;

#[cfg(test)]
pub(crate) use super::backend_job_profile::spawn_request as prepare_job_spawn_fixture;

/// RecoveryOwners was originally Workspace-local. Keep that boundary in the
/// catalog (attempt IDs are only unique within one Workspace).
#[derive(Default)]
pub(super) struct JobOwners {
    workspaces: Mutex<HashMap<String, Arc<backend_job_recovery::RecoveryOwners>>>,
}

impl JobOwners {
    pub(super) fn existing(
        &self,
        workspace: &str,
    ) -> Result<Option<Arc<backend_job_recovery::RecoveryOwners>>> {
        Ok(self
            .workspaces
            .lock()
            .map_err(|_| Error::Store("Job Workspace owners poisoned".into()))?
            .get(workspace)
            .cloned())
    }

    pub(super) async fn admit(
        &self,
        owner: &JobHostOwner,
    ) -> Result<(
        Arc<JobHostEffects>,
        crate::backend_job_host_effects::JobHostRequestLease,
    )> {
        let denied = || Error::WorkspacePermissionDenied("Backend Job Host is not admitted".into());
        let effects = self
            .existing(&owner.workspace_id)?
            .ok_or_else(denied)?
            .effects(owner)
            .map_err(|_| denied())?;
        let owner = owner.clone();
        let gate = effects.clone();
        let lease = tokio::task::spawn_blocking(move || gate.admit(&owner))
            .await
            .map_err(|_| Error::DbExecutorUnavailable)??;
        Ok((effects, lease))
    }

    pub(super) fn for_producer(
        &self,
        workspace: &str,
    ) -> Result<Arc<backend_job_recovery::RecoveryOwners>> {
        Ok(self
            .workspaces
            .lock()
            .map_err(|_| Error::Store("Job Workspace owners poisoned".into()))?
            .entry(workspace.into())
            .or_default()
            .clone())
    }
}

pub(super) enum JobDispatch<'a> {
    NewMemory(&'a BackendJobRequest, &'a MemoryJobOrigin),
    ReservedMemory(BackendJobReservation, &'a MemoryJobOrigin),
    Journal(&'a Arc<PostgresCatalog>, BackendJobReservation),
    #[cfg(test)]
    Generic(&'a BackendJobRequest),
}

impl<'a> JobDispatch<'a> {
    fn request(&self) -> &BackendJobRequest {
        match self {
            Self::NewMemory(request, _) => request,
            Self::ReservedMemory(reservation, _) | Self::Journal(_, reservation) => {
                &reservation.job.request
            }
            #[cfg(test)]
            Self::Generic(request) => request,
        }
    }

    fn memory_origin(&self) -> Option<&'a MemoryJobOrigin> {
        match self {
            Self::NewMemory(_, origin) | Self::ReservedMemory(_, origin) => Some(origin),
            _ => None,
        }
    }
}

/// Native producer transport. Both the ordinary Workspace runner and this
/// path derive the same Job launch intent and restrict Profiles identically.
/// The caller owns authority for the input and host storage placement.
pub(super) async fn dispatch_native(
    catalog: &Arc<PostgresCatalog>,
    native: &super::catalog_worker_create::VerifiedWorkerRuntime,
    owners: &JobOwners,
    host_storage: &std::path::Path,
    cache: &crate::prompt_settings::WorkspacePromptProjectionCache,
    intent: JobDispatch<'_>,
) -> Result<BackendJobReservation> {
    use crate::hosts::WorkspaceWorkerRuntime as _;
    let workspace = native.binding.workspace_id.as_str();
    let (created_at, config) = catalog.read_job_launch_config(&native.binding).await?;
    crate::config_source::validate_current_evaluation(
        &config,
        builtin_workspace_config_schema_registry().compose()?,
    )?;
    let (profile, bundle) = super::backend_job_profile::resolve_job_profile(
        intent.request(),
        workspace,
        &created_at,
        &config,
        cache,
    )?;
    let origin = intent.memory_origin();
    dispatch(catalog, owners.for_producer(workspace)?, host_storage, workspace, intent,
        async |job, attempt, operation| {
            let mut spawn = super::backend_job_profile::spawn_request(workspace, job, attempt, profile, bundle)?;
            spawn.resolved_workspace_api = Some(worker_runtime::catalog::WorkspaceApiRef {
                workspace_id: workspace.into(), base_url: native.base_url.clone(),
            });
            let now = Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true);
            let create = catalog.reserve_job_worker(&native.binding, attempt, &operation, &spawn, origin, &config.projection_digest, &now).await?;
            let expected = RuntimeWorkerRef::new(&native.binding.runtime_id, create.worker_id.to_string());
            let fingerprint = create.create_fingerprint.clone();
            let result = native.runtime.spawn_remote_worker(create, spawn).await;
            let observed = result.worker.filter(|worker| {
                result.state == InternalWorkerOperationState::Accepted && worker.worker == expected
                    && worker.workspace.workspace_id.as_deref() == Some(workspace)
            }).ok_or_else(|| Error::RuntimeOperationFailed {
                runtime_id: native.binding.runtime_id.clone(), code: "job_worker_allocation_unconfirmed".into(),
                message: "Original Job allocation outcome is unconfirmed; read its receipt without replacing it".into(),
            })?;
            catalog.register_worker(&crate::store::WorkerRegistryRecord {
                workspace_id: workspace.into(), worker: observed.worker,
                display_name: observed.display_name, profile: observed.profile,
                retention_state: "normal".into(), transcript_ref: None, session_ref: None, summary_ref: None, diagnostics_ref: None,
                created_at: now.clone(), updated_at: now,
            }, &fingerprint).await?;
            catalog.complete_worker_create(workspace, &expected, &fingerprint).await?;
            Ok(expected)
        },
        async |worker, command| {
            let client = native.runtime.clone();
            let worker_id = worker.worker_id.clone();
            tokio::task::spawn_blocking(move || client.send_input(&worker_id, command)).await.map_err(|_| Error::DbExecutorUnavailable)
        },
        async |worker, command| {
            let client = native.runtime.clone();
            let worker_id = worker.worker_id.clone();
            tokio::task::spawn_blocking(move || client.reconcile_worker_input(&worker_id, command)).await
                .map_err(|_| Error::DbExecutorUnavailable)?.map_err(RuntimeRegistryError::into_error)
        },
    ).await
}

#[cfg(test)]
pub(crate) async fn dispatch_generic(
    catalog: &PostgresCatalog,
    owners: Arc<backend_job_recovery::RecoveryOwners>,
    host_storage: &std::path::Path,
    workspace: &str,
    request: &BackendJobRequest,
    allocate: impl AsyncFnOnce(
        &BackendJobRecord,
        &BackendJobAttemptRecord,
        WorkerControlOperation,
    ) -> Result<RuntimeWorkerRef>,
    submit: impl AsyncFnOnce(&RuntimeWorkerRef, WorkerInputRequest) -> Result<WorkerInputResult>,
    observe: impl AsyncFnOnce(&RuntimeWorkerRef, WorkerInputRequest) -> Result<WorkerInputResult>,
) -> Result<BackendJobReservation> {
    dispatch(
        catalog,
        owners,
        host_storage,
        workspace,
        JobDispatch::Generic(request),
        allocate,
        submit,
        observe,
    )
    .await
}

/// The producer must authorize and prepare the frozen Profile before admission.
/// `allocate` must return the accepted, catalog-registered Worker for the exact
/// existing create operation; a status or an unbound lookup is not acceptance.
/// The one-shot closures are external effects, never invoked inside a DB transaction.
async fn dispatch(
    catalog: &PostgresCatalog,
    owners: Arc<backend_job_recovery::RecoveryOwners>,
    host_storage: &std::path::Path,
    workspace: &str,
    intent: JobDispatch<'_>,
    allocate: impl AsyncFnOnce(
        &BackendJobRecord,
        &BackendJobAttemptRecord,
        WorkerControlOperation,
    ) -> Result<RuntimeWorkerRef>,
    submit: impl AsyncFnOnce(&RuntimeWorkerRef, WorkerInputRequest) -> Result<WorkerInputResult>,
    observe: impl AsyncFnOnce(&RuntimeWorkerRef, WorkerInputRequest) -> Result<WorkerInputResult>,
) -> Result<BackendJobReservation> {
    let now = || Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true);
    let journal = match &intent {
        JobDispatch::Journal(catalog, _) => Some(*catalog),
        _ => None,
    };
    let origin = intent.memory_origin();
    let (mut reserved, claimed) = match intent {
        JobDispatch::Journal(_, child) => {
            catalog.claim_journal_job(workspace, child, &now()).await?
        }
        JobDispatch::NewMemory(request, origin) => {
            let reserved = catalog
                .reserve_memory_job(workspace, request, origin, &now())
                .await?;
            catalog
                .claim_memory_job(workspace, reserved, origin, &now())
                .await?
        }
        JobDispatch::ReservedMemory(reserved, origin) => {
            catalog
                .claim_memory_job(workspace, reserved, origin, &now())
                .await?
        }
        #[cfg(test)]
        JobDispatch::Generic(request) => {
            let reserved = catalog
                .reserve_generic_job(workspace, request, &now())
                .await?;
            catalog
                .claim_generic_job(workspace, reserved, &now())
                .await?
        }
    };
    if !claimed {
        // An earlier dispatch (including one that lost its response) owns it.
        // The caller can use the existing read-only receipt observations.
        return Ok(reserved);
    }
    if let Some(catalog) = journal {
        catalog
            .prepare_journal_child(workspace.into(), reserved.clone())
            .await?;
    }
    let request = reserved.job.load_executable_request()?;
    let content = request.worker_input(&reserved.attempt.attempt_id)?;
    let operation = WorkerControlOperation {
        operation_id: allocation_key(&reserved.attempt.attempt_id),
        input_fingerprint: reserved.job.intent_fingerprint.clone(),
    };
    let worker = allocate(&reserved.job, &reserved.attempt, operation).await?;
    let owner = JobHostOwner {
        workspace_id: workspace.into(),
        job_id: reserved.attempt.job_id.clone(),
        attempt_id: reserved.attempt.attempt_id.clone(),
        input_digest: reserved.attempt.input_digest.clone(),
        worker,
        runtime_run_id: crate::backend_job::runtime_run_id(&reserved.attempt.attempt_id),
    };
    let path = host_storage.to_owned();
    let (registered, job_owner) = (owners.clone(), owner.clone());
    tokio::task::spawn_blocking(move || registered.initially_admit(job_owner, &path))
        .await
        .map_err(|_| Error::DbExecutorUnavailable)??;
    let attempt_id = reserved.attempt.attempt_id.clone();
    let deliver = async || {
        let attempt = match catalog.bind_job_owner(&owner, origin, &now()).await {
            Ok(attempt) => attempt,
            Err(error) => {
                // A lost binding response is not permission to supply input. The
                // owner remains represented by its durable admission resource.
                owners.close_host_admission(&owner)?;
                return Err(error);
            }
        };
        if !owners.claim_initial_submission(&owner)? {
            return Err(Error::RepositoryConflict(
                "Backend Job submission already owned".into(),
            ));
        }
        let command = input_request(&attempt, content);
        let received = match submit(&owner.worker, command.clone()).await {
            Ok(received) if receipt_matches(&attempt, &received) => received,
            _ => {
                // Read the original receipt; never send a second Submit.
                let observed = observe(&owner.worker, command).await;
                observed
                    .ok()
                    .filter(|r| receipt_matches(&attempt, r))
                    .ok_or_else(|| {
                        Error::RepositoryConflict(
                            "Backend Job submission receipt unconfirmed".into(),
                        )
                    })?
            }
        };
        reserved.attempt = attempt;
        if let Some(catalog) = journal {
            catalog
                .attest_journal_child_delivery(workspace.into(), reserved.clone(), received)
                .await?;
        }
        Ok(reserved)
    };
    if let Some(journal) = journal {
        journal
            .with_journal_child_dispatch_gate(workspace, &attempt_id, deliver)
            .await
    } else {
        deliver().await
    }
}

/// Process a controller termination observation for the already-owned attempt.
/// The retained writer lock is proof of drain, not a request to re-run or stop.
#[allow(dead_code)] // Hook for the catalog controller cleanup owner.
pub(crate) async fn finish_generic(
    catalog: &PostgresCatalog,
    host_storage: &std::path::Path,
    attempt: BackendJobAttemptRecord,
    controller: &worker_runtime::execution::WorkerExecutionTermination,
) -> Result<bool> {
    let path = host_storage.to_owned();
    let copy = attempt.clone();
    let drain =
        tokio::task::spawn_blocking(move || JobHostEffects::try_fence_retained(&path, &copy))
            .await
            .map_err(|_| Error::DbExecutorUnavailable)??;
    catalog
        .settle_generic_job_with_drain(&attempt, &drain, controller, &Utc::now().to_rfc3339())
        .await
}
