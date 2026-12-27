//! Release an already-fenced external grant without route or provider lifecycle effects.
use super::*;
use crate::{
    grant_cleanup_operation::{
        CleanupAdmission, CleanupRequest, CleanupResourceTarget, CleanupRuntimeTarget,
        LoadedCleanupIntent, LoadedCleanupOperation,
    },
    hosts::{RuntimeAttachmentObservation, RuntimeOperationResponse, RuntimeOperationStatus},
};
use protocol::control_failure::RuntimeControlCause;
use runtime_api::WorkerWorkdirAttachmentsMatch as Match;
use worker_runtime::catalog::LogicalWorkdirAttachment;

impl PostgresAttachmentHost {
    pub(in crate::server) async fn cleanup_external(
        &self,
        grant: &ExternalWorkdirGrantRecord,
    ) -> ApiResult<()> {
        if grant.workspace_id != self.binding.workspace_id
            || !matches!(grant.status.as_str(), "revoked" | "expired")
        {
            return Err(cleanup_conflict());
        }
        let workspace = &grant.workspace_id;
        let id = &grant.grant_id;
        let worker = match self
            .store
            .external_workdir_cleanup_operation(workspace, id)
            .await?
        {
            Some(owner) => owner
                .operation()
                .request
                .target
                .as_ref()
                .map(|t| t.worker.clone()),
            None => self
                .store
                .external_workdir_cleanup_intent(workspace, id)
                .await?
                .and_then(|intent| intent.resource_target().map(|t| t.worker.clone())),
        }
        .filter(|worker| worker.runtime_id == self.binding.runtime_id)
        .ok_or_else(cleanup_conflict)?;

        // Protect the admitted attempt even if the HTTP caller goes away. An
        // in-flight close, COMMIT, or apply must not outlive its Worker fence.
        let release = ExternalRelease {
            store: self.store.clone(),
            runtime: self.runtime.clone(),
            sessions: self.sessions.clone(),
            fence: Arc::new(self.worker_lock(&worker).lock_owned().await),
        };
        let grant = grant.clone();
        let result = tokio::spawn(async move { release.run(&grant, &worker).await }).await;
        self.prune_command_bindings();
        result.map_err(|_| Error::DbOperationOutcomeUnknown)?
    }
}

struct ExternalRelease {
    store: Arc<PostgresCatalog>,
    runtime: RuntimeRegistry,
    sessions: Arc<Mutex<WorkdirSessionRegistry>>,
    fence: Fence,
}

impl ExternalRelease {
    async fn run(
        &self,
        grant: &ExternalWorkdirGrantRecord,
        worker: &RuntimeWorkerRef,
    ) -> ApiResult<()> {
        let workspace = &grant.workspace_id;
        let id = &grant.grant_id;
        // Reread the preimage with the same fence as attach, detach and session use.
        let mut owner = match self
            .store
            .external_workdir_cleanup_operation(workspace, id)
            .await?
        {
            Some(owner) => owner,
            None => {
                let intent = self
                    .store
                    .external_workdir_cleanup_intent(workspace, id)
                    .await?
                    .ok_or_else(cleanup_conflict)?;
                let locator = intent
                    .resource_target()
                    .filter(|t| &t.worker == worker)
                    .ok_or_else(cleanup_conflict)?;
                self.admit_external_release(grant, &intent, locator, &self.fence)
                    .await?
            }
        };
        let op = owner.operation();
        let request = &op.request;
        if request.workspace_id != *workspace
            || request.grant_id != *id
            || request.working_directory_id != grant.workdir_id
            || request.provider_instance_id != grant.provider_instance_id
            || request.grant_generation != grant.generation
        {
            return Err(cleanup_conflict());
        }
        let target = request
            .target
            .as_ref()
            .filter(|t| &t.worker == worker)
            .ok_or_else(cleanup_conflict)?
            .clone();
        if !op.settled {
            if op.observation_only {
                return Err(cleanup_conflict());
            }
            if !op.release_confirmed {
                self.store
                    .validate_external_workdir_cleanup_release(&owner)
                    .await?;
                self.close_external_release_sessions(&target, &grant.workdir_id)
                    .await?;
                owner = self
                    .store
                    .confirm_external_workdir_cleanup_release(&owner, &cleanup_now())
                    .await?;
            }
            owner = self
                .release_external_runtime_attachment(owner, &target, &self.fence)
                .await?;
        }

        // A concurrent retirement is successful reentry only after a matching
        // settled owner was read. CAS retirement itself never removes an occupant.
        let Some(current) = self.store.get_external_workdir_grant(workspace, id).await? else {
            return Ok(());
        };
        let response =
            project_external_workdir_grant(&current, "completed".into(), Vec::new(), Vec::new())?;
        if !self
            .store
            .retire_external_workdir_registration(&owner, &response, &cleanup_now())
            .await?
        {
            return Err(cleanup_conflict());
        }
        Ok(())
    }

    async fn admit_external_release(
        &self,
        grant: &ExternalWorkdirGrantRecord,
        intent: &LoadedCleanupIntent,
        locator: &CleanupResourceTarget,
        fence: &Fence,
    ) -> ApiResult<LoadedCleanupOperation> {
        let mut request = CleanupRequest {
            operation_id: Uuid::now_v7().to_string(),
            workspace_id: grant.workspace_id.clone(),
            grant_id: grant.grant_id.clone(),
            provider_instance_id: grant.provider_instance_id.clone(),
            grant_generation: grant.generation,
            working_directory_id: grant.workdir_id.clone(),
            target: Some(CleanupRuntimeTarget {
                worker: locator.worker.clone(),
                connection_id: locator.connection_id.clone(),
                alias: locator.alias.clone(),
                expected_generation: None,
                logical_workdir_attachments: Vec::new(),
            }),
        };
        let attachments = self
            .store
            .freeze_external_workdir_cleanup_attachments(intent, &request)
            .await?;
        let observed = self
            .observe_external_release_set(&locator.worker, &attachments, fence)
            .await?;
        let generation = observed_generation(&locator.worker, &observed)?;
        let target = request.target.as_mut().expect("attached cleanup request");
        target.expected_generation = generation.map(str::to_owned);
        target.logical_workdir_attachments = attachments;
        let admitted = self
            .store
            .begin_external_workdir_cleanup_operation(&request, &[], &cleanup_now())
            .await?;
        match admitted {
            CleanupAdmission::Admitted(owner) | CleanupAdmission::Existing(owner) => Ok(owner),
        }
    }

    async fn close_external_release_sessions(
        &self,
        target: &CleanupRuntimeTarget,
        workdir: &str,
    ) -> Result<()> {
        use crate::workdir_cleanup_failure::WorkdirCleanupFailure;
        let worker = &target.worker;
        let failed = |failure| Error::WorkdirSessionCloseFailed {
            runtime_id: worker.runtime_id.clone(),
            failure,
        };
        self.runtime
            .close_owned_workdir_sessions(worker, Some(&target.connection_id))
            .await
            .map_err(|error| failed(WorkdirCleanupFailure::SessionCloses(vec![error])))?;
        // The old alias can be reused. Only concrete sessions owned by this
        // Workdir can be closed; failed closes remain registered by the helper.
        let observed = self
            .sessions
            .lock()
            .map_err(|_| failed(WorkdirCleanupFailure::RegistryUnavailable))?
            .observe_worker(worker)
            .into_iter()
            .filter(|item| {
                let session = match item {
                    RegisteredWorkdirSession::Attachment { session, .. } => session,
                    RegisteredWorkdirSession::Command { session, .. } => &session.source,
                    RegisteredWorkdirSession::Retired { source, .. }
                    | RegisteredWorkdirSession::Prepared { source, .. } => source,
                };
                session.workdir().id().as_str() == workdir
            })
            .collect::<Vec<_>>();
        close_observed_worker_workdir_sessions(&self.sessions, &observed)
            .await
            .map_err(failed)
    }

    async fn observe_external_release_set(
        &self,
        worker: &RuntimeWorkerRef,
        attachments: &[LogicalWorkdirAttachment],
        fence: &Fence,
    ) -> Result<RuntimeAttachmentObservation> {
        let attachments = attachments.to_vec();
        self.external_release_runtime(worker, fence, move |runtime, worker| {
            runtime.observe_worker_workdir_attachments(worker, attachments)
        })
        .await
    }

    async fn release_external_runtime_attachment(
        &self,
        mut owner: LoadedCleanupOperation,
        target: &CleanupRuntimeTarget,
        fence: &Fence,
    ) -> ApiResult<LoadedCleanupOperation> {
        let worker = &target.worker;
        let mut dispatch_error = None;
        if !owner.operation().runtime_dispatched {
            let attachments = &target.logical_workdir_attachments;
            let observed = self
                .observe_external_release_set(worker, attachments, fence)
                .await?;
            let generation = observed_generation(worker, &observed)?;
            if generation.is_none() || observed.result == Some(Match::Matching) {
                return Ok(self
                    .store
                    .settle_external_workdir_cleanup_resources(&owner, attachments, &cleanup_now())
                    .await?);
            }
            if generation != target.expected_generation.as_deref() {
                // Don't send a frozen replacement over a newer Runtime state.
                return Err(external_grant_failure::attributed(
                    Error::WorkdirAttachmentConflict("Runtime attachment generation changed before External Workdir release dispatch".into()),
                    Reason::GrantCleanupOutcomeUnknown,
                ));
            }
            let request = owner
                .operation()
                .request
                .runtime_request()
                .ok_or_else(cleanup_conflict)?;
            // Only a newly committed checkpoint admits an apply. Even a lost
            // checkpoint response or failed apply leaves observation-only reentry.
            owner = self
                .store
                .mark_external_workdir_cleanup_runtime_dispatched(&owner, &cleanup_now())
                .await?;
            let status = match self
                .external_release_runtime(worker, fence, move |runtime, worker| {
                    runtime.apply_worker_workdir_attachments_operation(worker, request)
                })
                .await
            {
                Ok(applied) => {
                    let status = applied.response.status;
                    if status != RuntimeOperationStatus::Accepted {
                        dispatch_error = Some(sync_failed(worker, applied.response));
                    }
                    status
                }
                Err(error) => {
                    dispatch_error = Some(error.into());
                    RuntimeOperationStatus::Unknown
                }
            };
            let failures = dispatch_error
                .as_ref()
                .map(|error| {
                    external_grant_failure::stored_error(
                        error,
                        Reason::GrantAttachmentReleaseFailed,
                    )
                })
                .unwrap_or_default();
            owner = self
                .store
                .record_external_workdir_cleanup_runtime_observation(
                    &owner,
                    status,
                    &failures,
                    &cleanup_now(),
                )
                .await
                .map_err(|error| with_dispatch_error(dispatch_error.take(), error.into()))?;
        }

        // The immediate apply response is diagnostic, not release proof. Query
        // only the original operation and let PG validate its still-current receipt.
        let result: ApiResult<_> = async {
            let request = owner
                .operation()
                .request
                .runtime_request()
                .ok_or_else(cleanup_conflict)?;
            let observed = self
                .external_release_runtime(worker, fence, move |runtime, worker| {
                    runtime.observe_worker_workdir_attachments_operation(worker, request)
                })
                .await?;
            let proof = observed
                .observation
                .ok_or_else(|| unknown_runtime(worker, observed.cause))?;
            Ok(self
                .store
                .settle_external_workdir_cleanup_operation(
                    &owner,
                    Some((&worker.runtime_id, &proof)),
                    &cleanup_now(),
                )
                .await?)
        }
        .await;
        result.map_err(|error| with_dispatch_error(dispatch_error, error))
    }

    async fn external_release_runtime<T: Send + 'static>(
        &self,
        worker: &RuntimeWorkerRef,
        fence: &Fence,
        operation: impl FnOnce(
            &RuntimeRegistry,
            &RuntimeWorkerRef,
        ) -> std::result::Result<T, RuntimeRegistryError>
        + Send
        + 'static,
    ) -> Result<T> {
        let runtime = self.runtime.clone();
        let worker = worker.clone();
        let fence = fence.clone();
        RemoteWorkerRuntime::run_workdir_on_host(&HostExecutors::shared().host()?, move || {
            let _fence = fence;
            operation(&runtime, &worker).map_err(RuntimeRegistryError::into_error)
        })
        .await
    }
}

fn observed_generation<'a>(
    worker: &RuntimeWorkerRef,
    observed: &'a RuntimeAttachmentObservation,
) -> ApiResult<Option<&'a str>> {
    match (observed.result.as_ref(), observed.cause) {
        (None, Some(RuntimeControlCause::WorkerMissing))
            if observed.current_generation.is_none() =>
        {
            Ok(None)
        }
        (Some(Match::Matching | Match::Different), None) => observed
            .current_generation
            .as_deref()
            .filter(|generation| !generation.trim().is_empty())
            .map(Some)
            .ok_or_else(|| unknown_runtime(worker, observed.cause)),
        _ => Err(unknown_runtime(worker, observed.cause)),
    }
}

fn cleanup_now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true)
}

fn cleanup_conflict() -> ApiError {
    external_grant_failure::attributed(
        Error::WorkdirAttachmentConflict(
            "No matching, releasable attached External Workdir cleanup owner".into(),
        ),
        Reason::GrantAttachmentReleaseFailed,
    )
}

fn unknown_runtime(worker: &RuntimeWorkerRef, cause: Option<RuntimeControlCause>) -> ApiError {
    sync_failed(
        worker,
        RuntimeOperationResponse {
            status: RuntimeOperationStatus::Unknown,
            cause,
            worker: None,
            diagnostics: Vec::new(),
        },
    )
}

fn sync_failed(worker: &RuntimeWorkerRef, response: RuntimeOperationResponse) -> ApiError {
    Error::WorkdirAttachmentSyncFailed {
        runtime_id: worker.runtime_id.clone(),
        observation: Box::new(response),
    }
    .into()
}

fn with_dispatch_error(dispatch: Option<ApiError>, followup: ApiError) -> ApiError {
    match dispatch {
        Some(error) => external_grant_failure::combine(error, followup),
        None => followup,
    }
}
