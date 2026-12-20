//! Worker operation admission based on Workspace registration.
//!
//! [`WorkspaceWorker`] fixes Runtime/Worker identity; it is not a lease guaranteeing a live
//! execution or authorization. Each operation rereads registration and revalidates the request's
//! Account or Worker control grant before delegating to Runtime. The controller determines actual
//! Idle/Busy state and input admission; catalog state alone cannot determine execution eligibility.
//!
//! # Caller and input boundaries
//!
//! The Server builds [`WorkerOperationContext`] from authentication results. Worker control locks
//! per grant and rechecks the same grant ID and permissions after waiting. Account requests reread
//! credentials, Account, and active Workspace, also checking browser session Origin. Test-only
//! Backend contexts do not exist in production.
//!
//! Worker control converts User input to UserIfIdle, never queuing Submit for a running Worker.
//! Notify requires separate permission. Normal input is denied to Backend Job Workers.
//! Only Runtime Accepted Stop closes the current Workdir session
//! and synchronizes attachments. WorkerRemove is a separate contract: it verifies a target-bound
//! proof, then rechecks grants and retention in the removal service.
//!
//! # Connections and results
//!
//! Dedicated and multiplexed WS use the same [`WorkspaceWorkerMethodSender`]. Connections check
//! observe; method sends check send_input and browser context. Successful sends mean transport
//! channel enqueue, not controller acknowledgment or durable Submit/Notify receipts.
//! Actual results arrive through the event stream. Connections bind to one execution and do not
//! implicitly reconnect or Restore into the next execution with the same Worker ID.
//!
//! Unary input lacks the WS Submit replay-key contract; unknown delivery outcomes remain diagnostic.
//! Restore observation tokens, controller command IDs, Submit/Notify request IDs, and cleanup plan
//! digests have separate verifying owners, not a shared success criterion or replay contract.
//! Internal SubWorkers are parent Worker sessions, outside this Workspace registry handle.
use super::*;
use crate::store::WorkerRetentionUpdate;

/// Caller authority supplied by authenticated Server adapters, never public JSON/identity hints.
/// The unchecked Backend variant exists only for lower-level regression fixtures.
#[derive(Clone)]
pub(crate) enum WorkerOperationContext {
    #[cfg(test)]
    Backend,
    WorkerControl {
        controller: RuntimeWorkerRef,
    },
    Browser {
        headers: HeaderMap,
        source: protocol::AuthenticatedInputSource,
    },
}

impl WorkerOperationContext {
    fn bind_stop_intent(
        &self,
        workspace: &str,
        request: &mut WorkerLifecycleRequest,
    ) -> ApiResult<()> {
        let Some(intent) = request.stop_intent.as_mut() else {
            return Ok(());
        };
        if intent.request_id.trim().is_empty()
            || intent.request_id.len() > 512
            || intent.request_id.chars().any(char::is_control)
        {
            return Err(Error::InvalidInput(
                "Stop request_id must be nonempty bounded text".into(),
            )
            .into());
        }
        let source = match self {
            Self::Browser { source, .. } => source.clone(),
            Self::WorkerControl { controller } => protocol::AuthenticatedInputSource::Worker {
                runtime_id: controller.runtime_id.clone(),
                worker_id: controller.worker_id.clone(),
            },
            #[cfg(test)]
            Self::Backend => return Ok(()),
        };
        let canonical = serde_json::to_vec(&(workspace, source.namespace(), &intent.request_id))
            .expect("stop identity contains only strings");
        let digest = Sha256::digest(canonical)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        intent.request_id = format!("runtime-stop:{digest}");
        Ok(())
    }

    fn bind_input(&self, request: &mut WorkerInputRequest) {
        // Public adapters cannot choose provenance or consume another input path's
        // receipt IDs. Bind these only after the current caller is authorized.
        request.source = match self {
            WorkerOperationContext::Browser { source, .. } => Some(source.clone()),
            WorkerOperationContext::WorkerControl { controller } => {
                Some(protocol::AuthenticatedInputSource::Worker {
                    runtime_id: controller.runtime_id.clone(),
                    worker_id: controller.worker_id.clone(),
                })
            }
            #[cfg(test)]
            WorkerOperationContext::Backend => request.source.clone(),
        };
        if let Some(source) = request.source.as_ref() {
            if let Some(client_id) = request.submission_request_id.take() {
                let path = match request.kind {
                    WorkerInputKind::Notify => "notify",
                    WorkerInputKind::User => "user",
                    WorkerInputKind::UserIfIdle => "user-if-idle",
                    WorkerInputKind::Compact => "compact",
                    WorkerInputKind::RegisterPeer => "register-peer",
                };
                // Fixed-size identity stays below the controller's request-ID ceiling
                // even for long Runtime/Account IDs. Tuple framing remains unambiguous.
                let canonical = serde_json::to_vec(&(source.namespace(), client_id))
                    .expect("input namespace contains only strings");
                let digest = sha2::Sha256::digest(canonical)
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect::<String>();
                request.submission_request_id = Some(format!("runtime-input:{path}:{digest}"));
            }
        }
    }

    pub(crate) async fn revalidate_connection(
        &self,
        api: &WorkspaceApi,
        action: bool,
    ) -> Result<()> {
        self.authorize_workspace_request(api, action)
            .await
            .map_err(|e| e.error)
    }

    pub(super) async fn authorize_workspace(&self, api: &WorkspaceApi) -> ApiResult<()> {
        self.authorize_workspace_request(api, true).await
    }

    /// Read-only snapshots revalidate the caller without requiring the Origin header
    /// that browsers omit on same-origin GETs. An explicit foreign Origin still fails.
    pub(super) async fn authorize_workspace_read(&self, api: &WorkspaceApi) -> ApiResult<()> {
        self.authorize_workspace_request(api, false).await
    }

    async fn authorize_workspace_request(
        &self,
        api: &WorkspaceApi,
        require_origin: bool,
    ) -> ApiResult<()> {
        if let Self::Browser { headers, source } = self {
            let actor = resolve_actor(&ServerAuthApi::from(api), headers)
                .await?
                .ok_or_else(|| {
                    Error::WorkspacePermissionDenied(
                        "Worker connection credentials were revoked".into(),
                    )
                })?;
            if matches!(actor.auth_method, ActorAuthMethod::BrowserSession)
                && (require_origin || headers.contains_key(ORIGIN))
            {
                if !allowed_request_origin(&api.config, headers) {
                    return Err(Error::WorkspacePermissionDenied(
                        "cross-origin Worker mutation denied".into(),
                    )
                    .into());
                }
            }
            if authenticated_browser_input_source(&actor) != *source {
                return Err(Error::WorkspacePermissionDenied(
                    "Worker connection Account changed".into(),
                )
                .into());
            }
            require_workspace_member(api, api.workspace_id(), &actor).await?;
            if !api
                .store
                .get_workspace(api.workspace_id())
                .await?
                .is_some_and(|workspace| workspace.state == "active")
            {
                return Err(Error::WorkspacePermissionDenied(
                    "Workspace is not accepting Worker mutations".into(),
                )
                .into());
            }
        }
        Ok(())
    }
    pub(super) async fn from_request_async(
        api: &WorkspaceApi,
        context: &server_api::ServerRequestContext,
    ) -> std::result::Result<Self, server_api::RepositoryApiError> {
        let owned_api = api.clone();
        let context = context.clone();
        api.store
            .db_executor()
            .run(move || Ok::<_, Error>(Self::from_request(&owned_api, &context)))
            .await
            .map_err(|error| ApiError::from(error).into_repository_api_error())?
    }

    pub(super) fn from_request(
        api: &WorkspaceApi,
        context: &server_api::ServerRequestContext,
    ) -> std::result::Result<Self, server_api::RepositoryApiError> {
        if let Some(source) = context.runtime_source.as_ref() {
            // Check hints against middleware's verified subject without replaying its proof
            // or requiring the target Runtime to be online just to represent identity.
            current_worker_contract_headers(context)?;
            let controller = RuntimeWorkerRef::new(
                &source.runtime_id,
                source
                    .worker_id
                    .as_deref()
                    .expect("source binding required a Worker identity"),
            );
            if api
                .store
                .get_worker_registry(api.workspace_id(), &controller)
                .map_err(|error| ApiError::from(error).into_repository_api_error())?
                .is_none()
            {
                return Err(ApiError::from(Error::UnknownWorker { worker: controller })
                    .into_repository_api_error());
            }
            return Ok(Self::WorkerControl { controller });
        }
        let actor = context.actor.as_ref().ok_or_else(|| {
            ApiError::from(Error::WorkspacePermissionDenied(
                "authenticated Worker operation source required".into(),
            ))
            .into_repository_api_error()
        })?;
        let headers = contract_request_headers(context)?;
        Ok(Self::Browser {
            headers,
            source: authenticated_browser_input_source(actor),
        })
    }
}

/// A registry identity, not an authorization lease or a snapshot of live execution.
#[derive(Clone)]
pub(crate) struct WorkspaceWorker<Services = WorkspaceApi> {
    api: Services,
    removal: WorkerRemovalService,
    identity: RuntimeWorkerRef,
}

// The removal-only specialization keeps the installed embedded dispatcher from
// retaining WorkspaceApi -> Runtime -> dispatcher -> WorkspaceApi as a strong cycle.
// Both specializations resolve the same registry identity and call the same remove method.
impl<Services> WorkspaceWorker<Services> {
    fn resolve_with_services(
        api: Services,
        removal: WorkerRemovalService,
        runtime_id: &str,
        reference: &str,
    ) -> Result<Self> {
        let direct = RuntimeWorkerRef::new(runtime_id, reference);
        let identity = if let Some(record) = removal
            .store
            .get_worker_registry(&removal.workspace_id, &direct)?
        {
            record.worker
        } else {
            let worker = removal
                .store
                .resolve_worker_resource_reference(&removal.workspace_id, reference)?
                .filter(|worker| worker.runtime_id == runtime_id)
                .ok_or_else(|| Error::UnknownWorker {
                    worker: direct.clone(),
                })?;
            removal
                .store
                .get_worker_registry(&removal.workspace_id, &worker)?
                .ok_or_else(|| Error::UnknownWorker { worker: direct })?
                .worker
        };
        Ok(Self {
            api,
            removal,
            identity,
        })
    }
    pub(super) fn identity(&self) -> &RuntimeWorkerRef {
        &self.identity
    }

    fn current_record(&self) -> ApiResult<WorkerRegistryRecord> {
        self.removal
            .store
            .get_worker_registry(&self.removal.workspace_id, &self.identity)?
            .ok_or_else(|| {
                Error::UnknownWorker {
                    worker: self.identity.clone(),
                }
                .into()
            })
    }

    pub(super) async fn remove(
        &self,
        source: crate::worker_source::VerifiedWorkerMutationSource,
        reason: &str,
    ) -> std::result::Result<worker::WorkspaceResponse, String> {
        let removal = self.removal.clone();
        let identity = self.identity.clone();
        self.removal
            .store
            .db_executor()
            .run(move || {
                removal
                    .store
                    .get_worker_registry(&removal.workspace_id, &identity)?
                    .ok_or_else(|| Error::UnknownWorker { worker: identity })
                    .map(drop)
            })
            .await
            .map_err(|error| error.to_string())?;
        self.removal
            .execute_async(
                source,
                &self.identity.runtime_id,
                &self.identity.worker_id,
                reason,
            )
            .await
    }
}

/// Server-owned adapter for Runtime's independent embedded Tool dispatcher.
/// The proof was target-bound and verified before this synchronous transport seam.
pub(super) struct EmbeddedWorkspaceWorkerRemoveExecutor {
    removal: WorkerRemovalService,
}
impl EmbeddedWorkspaceWorkerRemoveExecutor {
    pub(super) fn new(api: &WorkspaceApi) -> Self {
        Self {
            removal: WorkerRemovalService::new(api),
        }
    }
}
impl crate::worker_source::VerifiedWorkerRemoveExecutor for EmbeddedWorkspaceWorkerRemoveExecutor {
    fn execute(
        &self,
        source: crate::worker_source::VerifiedWorkerMutationSource,
        target_runtime_id: &str,
        target_worker_id: &str,
        reason: &str,
    ) -> std::result::Result<worker::WorkspaceResponse, String> {
        let worker = match WorkspaceWorker::resolve_with_services(
            (),
            self.removal.clone(),
            target_runtime_id,
            target_worker_id,
        ) {
            Ok(worker) => worker,
            Err(Error::UnknownWorker { .. }) => {
                return Ok(worker_remove_error_response(
                    StatusCode::NOT_FOUND,
                    "unknown_worker",
                    "The target Worker is not known in this Workspace",
                ));
            }
            Err(error) => return Err(error.to_string()),
        };
        let reason = reason.to_owned();
        std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| error.to_string())?
                .block_on(worker.remove(source, &reason))
        })
        .join()
        .map_err(|_| "embedded WorkerRemove executor thread panicked".to_owned())?
    }
}

impl WorkspaceWorker {
    pub(crate) async fn resolve_async(
        api: &WorkspaceApi,
        runtime_id: &str,
        reference: &str,
    ) -> Result<Self> {
        let owned_api = api.clone();
        let runtime_id = runtime_id.to_owned();
        let reference = reference.to_owned();
        api.store
            .db_executor()
            .run(move || Self::resolve(&owned_api, &runtime_id, &reference))
            .await
    }

    pub(crate) fn resolve(api: &WorkspaceApi, runtime_id: &str, reference: &str) -> Result<Self> {
        Self::resolve_with_services(
            api.clone(),
            WorkerRemovalService::new(api),
            runtime_id,
            reference,
        )
    }

    pub(super) async fn authorize_operation(
        &self,
        context: &WorkerOperationContext,
        permission: &str,
    ) -> ApiResult<Option<tokio::sync::OwnedMutexGuard<()>>> {
        let worker = self.clone();
        let initial_context = context.clone();
        let permission = permission.to_owned();
        let initial_permission = permission.clone();
        let grant = self
            .api
            .store
            .db_executor()
            .run(move || -> ApiResult<Option<WorkerControlGrantRecord>> {
                worker.current_record()?;
                let WorkerOperationContext::WorkerControl { controller } = initial_context else {
                    return Ok(None);
                };
                if worker
                    .api
                    .store
                    .get_worker_registry(worker.api.workspace_id(), &controller)?
                    .is_none()
                {
                    return Err(Error::UnknownWorker { worker: controller }.into());
                }
                Ok(Some(authorize_known_worker_permission(
                    &worker.api,
                    worker.api.workspace_id(),
                    &controller,
                    &worker.identity,
                    &initial_permission,
                )?))
            })
            .await?;
        match context {
            #[cfg(test)]
            WorkerOperationContext::Backend => Ok(None),
            WorkerOperationContext::Browser { .. } => {
                context.authorize_workspace(&self.api).await?;
                Ok(None)
            }
            WorkerOperationContext::WorkerControl { controller } => {
                let grant = grant.expect("Worker control context resolved a grant");
                // Await admission outside the DB lane; the recheck owns the guard
                // until it finishes, even if its async waiter is cancelled.
                let guard = worker_control_lock(&self.api, &grant.grant_id)
                    .lock_owned()
                    .await;
                let worker = self.clone();
                let controller = controller.clone();
                self.api
                    .store
                    .db_executor()
                    .run(move || -> ApiResult<_> {
                        worker.current_record()?;
                        let current_grant = authorize_known_worker_permission(
                            &worker.api,
                            worker.api.workspace_id(),
                            &controller,
                            &worker.identity,
                            &permission,
                        )?;
                        if current_grant.grant_id != grant.grant_id {
                            return Err(Error::RepositoryConflict(
                                "Worker control grant changed while waiting for admission".into(),
                            )
                            .into());
                        }
                        Ok(Some(guard))
                    })
                    .await
            }
        }
    }

    pub(super) async fn restore(
        &self,
        context: &WorkerOperationContext,
        request: server_api::WorkerRestoreRequest,
    ) -> ApiResult<InternalWorkerRestoreResult> {
        let guard = self.authorize_operation(context, "restore").await?;
        let worker = self.clone();
        self.api
            .host_executors
            .host()?
            .run(move || {
                let _guard = guard;
                worker.restore_internal(request)
            })
            .await
    }

    /// Trusted Backend callers still supply an explicit observed intent. Runtime
    /// admission is shared with browser/Tool callers; this is not an unguarded launch.
    pub(super) fn restore_internal(
        &self,
        request: server_api::WorkerRestoreRequest,
    ) -> ApiResult<InternalWorkerRestoreResult> {
        self.current_record()?;
        self.api.restore_workspace_worker(&self.identity, request)
    }

    pub(super) async fn restore_current_subject(
        &self,
        context: &WorkerOperationContext,
        request: server_api::WorkerRestoreRequest,
        subject: String,
        expected: server_api::SubjectBodyRef,
    ) -> ApiResult<InternalWorkerRestoreResult> {
        let guard = self.authorize_operation(context, "restore").await?;
        let worker = self.clone();
        self.api
            .host_executors
            .host()?
            .run(move || {
                let _control = guard;
                worker.current_record()?;
                worker.api.restore_workspace_worker_with_subject(
                    &worker.identity,
                    request,
                    Some((&subject, &expected)),
                )
            })
            .await
    }

    pub(super) async fn stop_outcome_current_subject(
        &self,
        context: &WorkerOperationContext,
        mut request: WorkerLifecycleRequest,
        subject: String,
        expected: server_api::SubjectBodyRef,
    ) -> ApiResult<runtime_api::WorkerStopOutcome> {
        let control = self.authorize_operation(context, "stop").await?;
        context.bind_stop_intent(self.api.workspace_id(), &mut request)?;
        let worker = self.clone();
        self.api
            .host_executors
            .host()?
            .run(move || {
                let _control = control;
                {
                    let gate = subjektiv_journal::lifecycle_lock(&worker.api, &subject)?;
                    let _subject = gate
                        .lock()
                        .map_err(|_| Error::Store("Subject lifecycle lock poisoned".into()))?;
                    subject_body::require_expected(&worker.api, &subject, Some(&expected))?;
                }
                // Read-only receipt lookup may wait for an ongoing cleanup callback;
                // never retain the Subject gate while waiting for the Worker lock.
                worker
                    .api
                    .runtime
                    .worker_stop_outcome(&worker.identity, request)
                    .map_err(|error| error.into_error().into())
            })
            .await
    }

    pub(super) async fn stop_current_subject(
        &self,
        context: &WorkerOperationContext,
        request: WorkerLifecycleRequest,
        subject: String,
        expected: server_api::SubjectBodyRef,
    ) -> ApiResult<WorkerLifecycleResult> {
        self.stop_impl(context, request, Some((subject, expected)))
            .await
    }

    pub(super) async fn stop(
        &self,
        context: &WorkerOperationContext,
        request: WorkerLifecycleRequest,
    ) -> ApiResult<WorkerLifecycleResult> {
        self.stop_impl(context, request, None).await
    }

    async fn stop_impl(
        &self,
        context: &WorkerOperationContext,
        mut request: WorkerLifecycleRequest,
        expected_subject: Option<(String, server_api::SubjectBodyRef)>,
    ) -> ApiResult<WorkerLifecycleResult> {
        let guard = self.authorize_operation(context, "stop").await?;
        context.bind_stop_intent(self.api.workspace_id(), &mut request)?;
        let worker = self.clone();
        // Once admitted, Runtime stop, session close and linked Workdir
        // publication have one owner. Never hand an accepted stop's guards
        // back to its cancellable waiter or acquire this Host lane again.
        run_host_workflow(self.api.host_executors.host()?, async move {
            let _control = guard;
            let mut expected_subject = expected_subject;
            if expected_subject.is_none() {
                if let Some(lease) = worker
                    .api
                    .store
                    .retained_worker_singleton_lease(worker.api.workspace_id(), &worker.identity)?
                {
                    if let Some(subject) = lease.key.strip_prefix(SUBJEKTIV_SINGLETON_PREFIX) {
                        expected_subject =
                            Some((subject.to_owned(), subject_body::reference(&lease)));
                    }
                }
            }
            if expected_subject.is_some() && request.stop_intent.is_none() {
                return Err(Error::InvalidInput(
                    "Subject body stop requires request identity and its observed Runtime token"
                        .into(),
                )
                .into());
            }
            // Observe concrete resource lifetimes under the existing session
            // fence, then release it before Runtime/cleanup can call back here.
            let (observed_sessions, observed_links) = {
                let _session = current_worker_session_lock(&worker.api, &worker.identity)
                    .lock_owned()
                    .await;
                let links = worker
                    .api
                    .store
                    .list_worker_workdir_links(worker.api.workspace_id(), &worker.identity)?;
                let sessions = worker
                    .api
                    .workdir_sessions
                    .lock()
                    .map_err(|_| Error::Store("Workdir session registry was poisoned".into()))?
                    .observe_worker(&worker.identity);
                (sessions, links)
            };
            if let Some((subject, expected)) = expected_subject.as_ref() {
                let gate = subjektiv_journal::lifecycle_lock(&worker.api, subject)?;
                let _subject = gate
                    .lock()
                    .map_err(|_| Error::Store("Subject lifecycle lock poisoned".into()))?;
                subject_body::require_expected(&worker.api, subject, Some(expected))?;
                worker
                    .api
                    .runtime
                    .coordinate_worker_stop(&worker.identity, request.clone())
                    .map_err(RuntimeRegistryError::into_error)?;
            }
            // Admission owns the exact pending stop before releasing the Subject
            // gate. Execution may call back into Session/Journal/Subject services.
            let mut result = worker
                .api
                .runtime
                .stop_worker(&worker.identity, request)
                .map_err(RuntimeRegistryError::into_error)?;
            if result
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == "stop_observation_conflict")
            {
                return Err(Error::WorkerLifecycleObservationStale.into());
            }
            if let Some(conflict) = result
                .diagnostics
                .iter()
                .find(|diagnostic| diagnostic.code == "stop_request_conflict")
            {
                return Err(Error::RepositoryConflict(conflict.message.clone()).into());
            }
            if result.state != InternalWorkerOperationState::Accepted || result.replayed {
                return Ok(result);
            }
            parse_runtime_worker_id_for_registry(&worker.identity.worker_id)?;
            let _session = current_worker_session_lock(&worker.api, &worker.identity)
                .lock_owned()
                .await;
            if let Err(failure) = close_observed_worker_workdir_sessions(
                &worker.api.workdir_sessions,
                &observed_sessions,
            )
            .await
            {
                // Runtime already accepted Stop. Cleanup is independent evidence,
                // not an outer failure or permission to issue another Stop.
                result.cleanup_failures.extend(failure.details());
                return Ok(result);
            }
            if let Err(error) = sync_linked_workdir_after_worker_stop(
                &worker.api,
                &worker.identity,
                &observed_links,
            ) {
                let failure =
                    crate::workdir_cleanup_failure::WorkdirCleanupFailure::AttachmentProjection(
                        Box::new(error.error),
                    );
                result.cleanup_failures.extend(failure.details());
            }
            Ok(result)
        })
        .await
    }

    /// Cancel receipts belong to the authenticated caller's namespace. A query
    /// uses the same target-bound authority but never dispatches a command.
    pub(super) async fn cancel_operation(
        &self,
        context: &WorkerOperationContext,
        mut request: runtime_api::WorkerCancelRequest,
        lookup_only: bool,
    ) -> ApiResult<runtime_api::WorkerCancelResult> {
        request
            .validate()
            .map_err(|message| Error::InvalidInput(message.into()))?;
        let guard = self
            .authorize_operation(context, if lookup_only { "observe" } else { "cancel" })
            .await?;
        let public_request_id = request.request_id.clone();
        let source = match context {
            WorkerOperationContext::Browser { source, .. } => source.namespace(),
            WorkerOperationContext::WorkerControl { controller } => {
                protocol::AuthenticatedInputSource::Worker {
                    runtime_id: controller.runtime_id.clone(),
                    worker_id: controller.worker_id.clone(),
                }
                .namespace()
            }
            #[cfg(test)]
            WorkerOperationContext::Backend => "backend-test".to_owned(),
        };
        let canonical = serde_json::to_vec(&(
            self.api.workspace_id(),
            source,
            &self.identity,
            &public_request_id,
        ))
        .expect("Cancel namespace contains serializable identities");
        let digest = Sha256::digest(canonical)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        request.request_id = format!("runtime-cancel:{digest}");
        let worker = self.clone();
        self.api
            .host_executors
            .host()?
            .run(move || -> ApiResult<_> {
                let _guard = guard;
                tracing::info!(
                    operation_ref = %request.request_id,
                    runtime_id = %worker.identity.runtime_id,
                    worker_id = %worker.identity.worker_id,
                    lookup_only,
                    "Worker Cancel request"
                );
                let expected_request_id = request.request_id.clone();
                let result = worker.api.runtime.cancel_worker_operation(
                    &worker.identity,
                    request,
                    lookup_only,
                );
                let mut result = result.map_err(|error| match error {
                    RuntimeRegistryError::RuntimeControlFailed {
                        runtime_id,
                        cause,
                        diagnostics,
                    } => ApiError::with_diagnostics(
                        Error::RuntimeControlFailed { runtime_id, cause },
                        diagnostics,
                    ),
                    other => other.into_error().into(),
                })?;
                if result.request_id != expected_request_id
                    || result.validate().is_err()
                    || (!lookup_only
                        && matches!(result.outcome, runtime_api::WorkerCancelOutcome::NotFound))
                {
                    return Err(Error::RuntimeControlFailed {
                        runtime_id: worker.identity.runtime_id.clone(),
                        cause: protocol::control_failure::RuntimeControlCause::InvalidResponse,
                    }
                    .into());
                }
                result.request_id = public_request_id;
                Ok(result)
            })
            .await
    }

    pub(super) async fn cancel(
        &self,
        context: &WorkerOperationContext,
        request: WorkerLifecycleRequest,
    ) -> ApiResult<WorkerLifecycleResult> {
        if request.stop_intent.is_some() {
            return Err(Error::InvalidInput("stop_intent is not valid for Cancel".into()).into());
        }
        let guard = self.authorize_operation(context, "cancel").await?;
        let worker = self.clone();
        self.api
            .host_executors
            .host()?
            .run(move || -> ApiResult<_> {
                let _guard = guard;
                Ok(worker
                    .api
                    .runtime
                    .cancel_worker(&worker.identity, request)
                    .map_err(|e| e.into_error())?)
            })
            .await
    }

    pub(super) async fn input(
        &self,
        context: &WorkerOperationContext,
        request: WorkerInputRequest,
    ) -> ApiResult<WorkerInputResult> {
        self.input_impl(context, request, None).await
    }

    pub(super) async fn input_current_subject(
        &self,
        context: &WorkerOperationContext,
        request: WorkerInputRequest,
        expected_subject: &str,
    ) -> ApiResult<WorkerInputResult> {
        self.input_impl(context, request, Some(expected_subject.to_owned()))
            .await
    }

    async fn input_impl(
        &self,
        context: &WorkerOperationContext,
        mut request: WorkerInputRequest,
        expected_subject: Option<String>,
    ) -> ApiResult<WorkerInputResult> {
        let permission = if request.kind == WorkerInputKind::Notify {
            "notify"
        } else {
            "send_input"
        };
        let guard = self.authorize_operation(context, permission).await?;
        let session_lock = current_worker_session_lock(&self.api, &self.identity);
        let session_guard = session_lock.lock_owned().await;
        self.ensure_interactive().await?;
        if matches!(context, WorkerOperationContext::WorkerControl { .. })
            && request.kind == WorkerInputKind::User
        {
            request.kind = WorkerInputKind::UserIfIdle;
        }
        context.bind_input(&mut request);
        let worker = self.clone();
        self.api
            .host_executors
            .host()?
            .run(move || -> ApiResult<_> {
                let (_control, _session) = (guard, session_guard);
                // Re-resolve while excluding Subject replacement through Runtime
                // admission. The DB read ends before Runtime I/O; a DB transaction
                // fence here would deadlock reentrant Host operations.
                let subject_gate = expected_subject
                    .as_deref()
                    .map(|subject| subjektiv_journal::lifecycle_lock(&worker.api, subject))
                    .transpose()?;
                let _subject_guard = subject_gate
                    .as_ref()
                    .map(|gate| {
                        gate.lock()
                            .map_err(|_| Error::Store("Subject lifecycle lock poisoned".into()))
                    })
                    .transpose()?;
                if let Some(subject) = expected_subject.as_deref() {
                    let key = crate::subjektiv::subject_worker_singleton_key(subject)
                        .map_err(|error| Error::InvalidInput(error.to_string()))?;
                    let owner = worker
                        .api
                        .store
                        .current_worker_singleton_owner(worker.api.workspace_id(), &key)?;
                    if !owner.is_some_and(|lease| lease.worker == worker.identity) {
                        return Err(Error::WorkspacePermissionDenied(
                            "chat input target is no longer the current Subject body".into(),
                        )
                        .into());
                    }
                }
                Ok(worker
                    .api
                    .runtime
                    .send_input(&worker.identity, request)
                    .map_err(|e| e.into_error())?)
            })
            .await
    }

    async fn ensure_interactive(&self) -> ApiResult<()> {
        let worker = self.clone();
        self.api
            .store
            .db_executor()
            .run(move || -> ApiResult<()> {
                if worker
                    .api
                    .store
                    .worker_registry_projection(worker.api.workspace_id(), &worker.identity)?
                    .and_then(|projection| projection.job)
                    .is_some()
                {
                    return Err(Error::InvalidInput("Backend Job Workers accept only their Backend-owned immutable input; Console is read-only".into()).into());
                }
                Ok(())
            })
            .await
    }

    pub(super) async fn set_pinned(
        &self,
        context: &WorkerOperationContext,
        pinned: bool,
    ) -> ApiResult<WorkerRetentionResponse> {
        let guard = self.authorize_operation(context, "pin").await?;
        let worker = self.clone();
        let controller = match context {
            WorkerOperationContext::WorkerControl { controller } => Some(controller.clone()),
            _ => None,
        };
        let result = self
            .api
            .store
            .db_executor()
            .run(move || -> ApiResult<WorkerRetentionResponse> {
                // Publication and its DB mutation are one owned stage. Accepted
                // work retains control admission through commit and publication.
                let _guard = guard;
                let retention_state = if pinned { "pinned" } else { "normal" };
                let update = worker
                    .api
                    .worker_projection
                    .publish_ordered(|| -> ApiResult<_> {
                        match worker.api.store.update_worker_retention(
                            worker.api.workspace_id(),
                            &worker.identity,
                            retention_state,
                            now_registry_timestamp().as_str(),
                        )? {
                            WorkerRetentionUpdate::Updated(commit) => Ok(((), commit)),
                            WorkerRetentionUpdate::WorkerMissing => Err(Error::UnknownWorker {
                                worker: worker.identity.clone(),
                            }
                            .into()),
                            WorkerRetentionUpdate::BlockedByRemoval => {
                                Err(Error::WorkerRetentionRemovalConflict.into())
                            }
                        }
                    });
                // Only disclose the classified refusal if current authority still
                // permits action on the target. Do not retry or re-read retention.
                if let Err(error) = &update
                    && matches!(error.error, Error::WorkerRetentionRemovalConflict)
                    && let Some(controller) = controller.as_ref()
                {
                    authorize_known_worker_permission(
                        &worker.api,
                        worker.api.workspace_id(),
                        controller,
                        &worker.identity,
                        "pin",
                    )?;
                }
                update?;
                Ok(WorkerRetentionResponse {
                    workspace_id: worker.api.workspace_id().to_owned(),
                    runtime_id: worker.identity.runtime_id.clone(),
                    worker_id: worker.identity.worker_id.clone(),
                    pinned,
                    retention_state: retention_state.into(),
                })
            })
            .await;
        if let Err(error) = &result
            && matches!(error.error, Error::WorkerRetentionRemovalConflict)
        {
            // Account admission is async; do not hold the DB lane across it.
            context.authorize_workspace(&self.api).await?;
        }
        result
    }

    /// The caller owns the full cleanup-plan digest check. The removal service
    /// rechecks live assignment/retention/use at its existing commit boundary.
    pub(super) async fn delete_from_plan(
        &self,
        context: &WorkerOperationContext,
        candidate: &CleanupWorkerCandidate,
        discard_unrecorded: bool,
    ) -> ApiResult<server_api::WorkerRemoveResponse> {
        if discard_unrecorded && matches!(context, WorkerOperationContext::WorkerControl { .. }) {
            return Err(Error::WorkspacePermissionDenied(
                "Discarding unrecorded history requires explicit browser cleanup confirmation"
                    .into(),
            )
            .into());
        }
        let _guard = self.authorize_operation(context, "remove").await?;
        if candidate.runtime_id != self.identity.runtime_id
            || candidate.runtime_worker_id != self.identity.worker_id
        {
            return Err(Error::InvalidInput(
                "cleanup candidate does not address the resolved Worker".into(),
            )
            .into());
        }
        WorkerRemovalService::new(&self.api)
            .execute_cleanup_removal(candidate, discard_unrecorded)
            .await
    }

    pub(crate) async fn connect_event_subscription(
        &self,
        context: &WorkerOperationContext,
        internal_session_id: Option<&str>,
    ) -> Result<WorkspaceWorkerEventConnection> {
        let _guard = self
            .authorize_operation(context, "observe")
            .await
            .map_err(|error| error.error)?;
        let selector = protocol::subscription::EventSubscriptionSelector::WorkerProtocol {
            worker_id: protocol::subscription::SubscriptionWorkerId::new(
                self.identity.worker_id.clone(),
            )
            .map_err(|error| Error::InvalidInput(error.to_string()))?,
            runtime_id: None,
            internal_session_id: internal_session_id.map(str::to_owned),
        };
        let mut subscription = self
            .api
            .runtime_subscription_broker()
            .subscribe(&self.identity.runtime_id, selector)
            .map_err(|error| Error::InvalidInput(error.to_string()))?;
        let (initial, lease) = tokio::time::timeout(WORKER_PROTOCOL_TRANSPORT_TIMEOUT, async {
            loop {
                match subscription.recv().await {
                    Some(crate::runtime_subscription::BrokerSubscriptionEvent::Snapshot {
                        snapshot:
                            protocol::subscription::SubscriptionSnapshot::WorkerProtocol {
                                events, ..
                            },
                        method_lease,
                    }) => break Ok((events, method_lease)),
                    Some(crate::runtime_subscription::BrokerSubscriptionEvent::Disconnected {
                        ..
                    }) => continue,
                    Some(crate::runtime_subscription::BrokerSubscriptionEvent::Rejected {
                        message,
                        ..
                    }) => break Err(Error::InvalidInput(message)),
                    _ => {
                        break Err(Error::InvalidInput(
                            "Worker subscription ended before its snapshot".into(),
                        ));
                    }
                }
            }
        })
        .await
        .map_err(|_| Error::InvalidInput("Worker subscription snapshot timed out".into()))??;
        let has_methods = internal_session_id.is_none();
        let connection = spawn_worker_protocol_pump(move |mut methods, events| async move {
            for event in initial {
                if let Err(reason) = enqueue_worker_protocol_event(&events, event) {
                    return reason;
                }
            }
            loop {
                tokio::select! {
                    update = subscription.recv() => match update {
                        Some(crate::runtime_subscription::BrokerSubscriptionEvent::Snapshot { snapshot: protocol::subscription::SubscriptionSnapshot::WorkerProtocol { events: replay, .. }, method_lease }) => {
                            if has_methods && method_lease != lease { return WorkerProtocolEnd::Disconnected; }
                            for event in replay {
                                if let Err(reason) = enqueue_worker_protocol_event(&events, event) { return reason; }
                            }
                        }
                        Some(crate::runtime_subscription::BrokerSubscriptionEvent::Event { payload: protocol::subscription::SubscriptionEventPayload::WorkerProtocol { event, .. } }) => {
                            if let Err(reason) = enqueue_worker_protocol_event(&events, event) { return reason; }
                        }
                        Some(crate::runtime_subscription::BrokerSubscriptionEvent::Rejected { message, .. }) => {
                            let _ = enqueue_worker_protocol_event(&events, protocol_error_event(message));
                            return WorkerProtocolEnd::Disconnected;
                        }
                        Some(crate::runtime_subscription::BrokerSubscriptionEvent::Closed { .. })
                        | Some(crate::runtime_subscription::BrokerSubscriptionEvent::Disconnected { .. })
                        | None => return WorkerProtocolEnd::Disconnected,
                        _ => return WorkerProtocolEnd::Disconnected,
                    },
                    method = methods.recv(), if has_methods => {
                        let Some(method) = method else { return WorkerProtocolEnd::Disconnected; };
                        if subscription.send_method(method).await.is_err() { return WorkerProtocolEnd::Disconnected; }
                    }
                }
            }
        });
        Ok(WorkspaceWorkerEventConnection {
            methods: internal_session_id.is_none().then(|| {
                WorkspaceWorkerMethodSender::new(
                    self.clone(),
                    connection.methods,
                    connection.termination.clone(),
                )
            }),
            events: connection.events,
            termination: connection.termination,
        })
    }

    pub(crate) async fn connect_protocol(
        &self,
        context: &WorkerOperationContext,
    ) -> Result<WorkspaceWorkerConnection> {
        let connection = self.connect_event_subscription(context, None).await?;
        Ok(WorkspaceWorkerConnection {
            sender: connection
                .methods
                .expect("root subscriptions have a method sender"),
            events: connection.events,
        })
    }
}

/// An execution connection is bound to exactly the identity which created it. No caller
/// can pair a different target handle with a subscription's raw sending capability.
#[derive(Clone)]
pub(crate) struct WorkspaceWorkerMethodSender {
    worker: WorkspaceWorker,
    methods: tokio::sync::mpsc::Sender<protocol::Method>,
    pub(super) termination: WorkerProtocolTermination,
}
pub(crate) struct WorkspaceWorkerEventConnection {
    pub(crate) methods: Option<WorkspaceWorkerMethodSender>,
    pub(crate) events: tokio::sync::mpsc::Receiver<protocol::Event>,
    pub(crate) termination: WorkerProtocolTermination,
}
pub(crate) struct WorkspaceWorkerConnection {
    pub(crate) sender: WorkspaceWorkerMethodSender,
    pub(crate) events: tokio::sync::mpsc::Receiver<protocol::Event>,
}
impl WorkspaceWorkerMethodSender {
    pub(super) async fn authorize_delivery(
        &self,
        context: &WorkerOperationContext,
    ) -> ApiResult<()> {
        context.authorize_workspace_read(&self.worker.api).await
    }
    pub(crate) fn end_status(&self) -> tokio::sync::watch::Receiver<Option<WorkerProtocolEnd>> {
        self.termination.subscribe()
    }
    pub(super) fn new(
        worker: WorkspaceWorker,
        methods: tokio::sync::mpsc::Sender<protocol::Method>,
        termination: WorkerProtocolTermination,
    ) -> Self {
        Self {
            worker,
            methods,
            termination,
        }
    }
    pub(crate) async fn send(
        &self,
        context: &WorkerOperationContext,
        method: protocol::Method,
    ) -> Result<()> {
        match method {
            protocol::Method::Pause { command } => self.pause(context, command).await,
            protocol::Method::Resume { command } => self.resume(context, command).await,
            protocol::Method::Cancel { command } => self.cancel(context, command).await,
            protocol::Method::Compact { command } => self.compact(context, command).await,
            protocol::Method::Submit {
                submission_request_id,
                input,
            } => self.submit(context, submission_request_id, input).await,
            protocol::Method::Notify {
                notification_request_id,
                message,
            } => self.notify(context, notification_request_id, message).await,
            other => self.dispatch(context, other).await,
        }
    }
    async fn dispatch(
        &self,
        context: &WorkerOperationContext,
        method: protocol::Method,
    ) -> Result<()> {
        self.send_checked(context, method)
            .await
            .map_err(|error| error.error)
    }
    pub(crate) async fn pause(
        &self,
        context: &WorkerOperationContext,
        command: protocol::WorkerCommandEnvelope,
    ) -> Result<()> {
        self.dispatch(context, protocol::Method::Pause { command })
            .await
    }
    pub(crate) async fn resume(
        &self,
        context: &WorkerOperationContext,
        command: protocol::WorkerCommandEnvelope,
    ) -> Result<()> {
        self.dispatch(context, protocol::Method::Resume { command })
            .await
    }
    pub(crate) async fn cancel(
        &self,
        context: &WorkerOperationContext,
        command: protocol::WorkerCommandEnvelope,
    ) -> Result<()> {
        self.dispatch(context, protocol::Method::Cancel { command })
            .await
    }
    pub(crate) async fn compact(
        &self,
        context: &WorkerOperationContext,
        command: protocol::WorkerCommandEnvelope,
    ) -> Result<()> {
        self.dispatch(context, protocol::Method::Compact { command })
            .await
    }
    pub(crate) async fn submit(
        &self,
        context: &WorkerOperationContext,
        submission_request_id: String,
        input: Vec<protocol::Segment>,
    ) -> Result<()> {
        self.dispatch(
            context,
            protocol::Method::Submit {
                submission_request_id,
                input,
            },
        )
        .await
    }
    pub(crate) async fn notify(
        &self,
        context: &WorkerOperationContext,
        notification_request_id: String,
        message: String,
    ) -> Result<()> {
        self.dispatch(
            context,
            protocol::Method::Notify {
                notification_request_id,
                message,
            },
        )
        .await
    }

    async fn send_checked(
        &self,
        context: &WorkerOperationContext,
        method: protocol::Method,
    ) -> ApiResult<()> {
        let _guard = self
            .worker
            .authorize_operation(context, "send_input")
            .await?;
        let session_lock = current_worker_session_lock(&self.worker.api, &self.worker.identity);
        let _session_guard = session_lock.lock().await;
        self.worker.ensure_interactive().await?;
        context.authorize_workspace(&self.worker.api).await?;
        let WorkerOperationContext::Browser { source, .. } = context else {
            return Err(Error::WorkspacePermissionDenied(
                "Browser Worker protocol context required".into(),
            )
            .into());
        };
        let method = authorize_browser_worker_method(method, source)
            .map_err(|message| Error::InvalidInput(message.into()))?;
        // Session exclusion fences attach/stop only through admission, never delivery.
        let result = if self.termination.reason().is_some() {
            Err(tokio::sync::mpsc::error::TrySendError::Closed(method))
        } else {
            self.methods.try_send(method)
        };
        result.map_err(|error| {
            let (code, message) = match error {
                tokio::sync::mpsc::error::TrySendError::Full(_) => {
                    self.termination.terminate(WorkerProtocolEnd::MethodOverflow);
                    ("worker_protocol_overflow", "Worker method queue overflow; this method was not admitted. Earlier pending methods may have unknown delivery; reconnect with a fresh snapshot, no automatic retry")
                }
                tokio::sync::mpsc::error::TrySendError::Closed(_) =>
                    ("worker_protocol_closed", "Worker connection closed; pending delivery may be unknown; no implicit Restore or retry was performed"),
            };
            Error::RuntimeOperationFailed {
                runtime_id: self.worker.identity.runtime_id.clone(),
                code: code.into(), message: message.into(),
            }.into()
        })
    }
}

#[cfg(test)]
mod input_binding_tests {
    use super::*;

    fn notify(client_id: &str) -> WorkerInputRequest {
        WorkerInputRequest {
            kind: WorkerInputKind::Notify,
            content: "message".into(),
            source: Some(protocol::AuthenticatedInputSource::Backend {
                operation_id: "forged-source".into(),
            }),
            submission_request_id: Some(client_id.into()),
            segments: None,
        }
    }

    #[test]
    fn stop_identity_is_bound_to_authenticated_account_and_workspace_without_replacing_the_observation()
     {
        let context = |account: &str| WorkerOperationContext::Browser {
            headers: HeaderMap::new(),
            source: protocol::AuthenticatedInputSource::Account {
                account_id: account.into(),
            },
        };
        let request = || WorkerLifecycleRequest {
            stop_intent: Some(runtime_api::WorkerStopIntent {
                request_id: "same-request".into(),
                expected_observation_token: "observed-lifecycle".into(),
            }),
            ..Default::default()
        };
        let mut first = request();
        context("account-a")
            .bind_stop_intent("workspace-a", &mut first)
            .unwrap();
        let mut retry = request();
        context("account-a")
            .bind_stop_intent("workspace-a", &mut retry)
            .unwrap();
        assert_eq!(first, retry);
        assert_eq!(
            first
                .stop_intent
                .as_ref()
                .unwrap()
                .expected_observation_token,
            "observed-lifecycle"
        );
        for (account, workspace) in [("account-b", "workspace-a"), ("account-a", "workspace-b")] {
            let mut other = request();
            context(account)
                .bind_stop_intent(workspace, &mut other)
                .unwrap();
            assert_ne!(
                first.stop_intent.as_ref().unwrap().request_id,
                other.stop_intent.as_ref().unwrap().request_id
            );
        }
        let mut empty = request();
        empty.stop_intent.as_mut().unwrap().request_id.clear();
        assert!(
            context("account-a")
                .bind_stop_intent("workspace-a", &mut empty)
                .is_err()
        );
    }

    #[test]
    fn generic_input_binds_caller_source_and_isolates_client_ids_from_chat_and_other_paths() {
        let browser = |id: &str| WorkerOperationContext::Browser {
            headers: HeaderMap::new(),
            source: protocol::AuthenticatedInputSource::Account {
                account_id: id.into(),
            },
        };
        let context = browser("account-a");
        let raw_id = "chat-message:stored-message-uuid";
        let mut request = notify(raw_id);
        context.bind_input(&mut request);
        assert_eq!(
            request.source,
            Some(protocol::AuthenticatedInputSource::Account {
                account_id: "account-a".into(),
            })
        );
        let bounded = request.submission_request_id.as_deref().unwrap();
        assert!(bounded.starts_with("runtime-input:notify:"));
        assert!(bounded.len() < 128);
        assert_ne!(bounded, raw_id);
        let mut retry = notify(raw_id);
        context.bind_input(&mut retry);
        assert_eq!(retry.submission_request_id, request.submission_request_id);
        let mut other = notify(raw_id);
        browser("account-b").bind_input(&mut other);
        assert_ne!(other.submission_request_id, request.submission_request_id);
        let mut submit = notify(raw_id);
        submit.kind = WorkerInputKind::User;
        context.bind_input(&mut submit);
        assert_ne!(submit.submission_request_id, request.submission_request_id);
        // JSON tuple framing keeps delimiter/quote characters unambiguous.
        let mut delimiter = notify("a\",\"b");
        context.bind_input(&mut delimiter);
        assert_ne!(
            delimiter.submission_request_id,
            request.submission_request_id
        );
        let mut no_client_id = notify(raw_id);
        no_client_id.submission_request_id = None;
        context.bind_input(&mut no_client_id);
        assert!(no_client_id.submission_request_id.is_none());
    }

    #[test]
    fn worker_control_provenance_is_the_authenticated_controller_not_a_body_or_source_claim() {
        let context = WorkerOperationContext::WorkerControl {
            controller: RuntimeWorkerRef::new("controller-runtime", "controller-worker"),
        };
        let mut request = notify("same-id");
        request.content = r#"{"source":{"kind":"account","account_id":"spoofed"}}"#.into();
        context.bind_input(&mut request);
        assert_eq!(
            request.source,
            Some(protocol::AuthenticatedInputSource::Worker {
                runtime_id: "controller-runtime".into(),
                worker_id: "controller-worker".into(),
            })
        );
        assert!(
            request
                .submission_request_id
                .as_deref()
                .unwrap()
                .starts_with("runtime-input:notify:")
        );
        assert!(request.submission_request_id.as_ref().unwrap().len() < 128);
    }
}
