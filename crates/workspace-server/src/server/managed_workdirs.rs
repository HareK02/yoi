//! Manage current Worker connections with a live, source-bound Runtime exclusion.
//!
//! The catalog owns connection lifetimes; Runtime owns the live route. Dispatch
//! never creates a catalog operation row. Legacy rows are diagnostic only.
use super::*;
use crate::store::managed_workdirs::{ManagedWorkdirOperationRecord, ManagedWorkdirOperationStore};
use protocol::control_failure::RuntimeControlCause as Cause;
use runtime_api::{
    WorkerWorkdirAttachmentsOperationOutcome as RuntimeOutcome,
    WorkerWorkdirAttachmentsOperationReceipt as RuntimeReceipt,
    WorkerWorkdirAttachmentsOperationRequest as RuntimeRequest,
    WorkerWorkdirRouteSettlementDisposition as Disposition,
    WorkerWorkdirRouteSettlementRequest as Settlement,
};
use server_api::worker_workdirs::{
    ChangeCause, ChangeFailure, ChangeObservation as Observation, ChangeStage as Stage,
    CurrentConnectionObservation, ManagedWorkerWorkdirConnection as Connection,
    ManagedWorkerWorkdirInspectRequest as Inspect, ManagedWorkerWorkdirInspection as Inspection,
    ManagedWorkerWorkdirMutationRequest as Mutation, ManagedWorkerWorkdirOperation as Operation,
    ManagedWorkerWorkdirOperationState as OperationState, ParentFailure,
    RuntimeCheckpoint as Checkpoint,
};

/// This is a callback capability for a call in progress, not replay evidence.
/// The target Worker authenticates separately; knowing a request/connection ID
/// does not authorize a new source open. Only the originating dispatch owns it.
#[derive(Default)]
pub(super) struct ActiveChanges(Mutex<HashMap<RuntimeWorkerRef, Arc<ActiveChange>>>);

struct ActiveChange {
    context: WorkerOperationContext,
    request: Mutation,
    child: RuntimeRequest,
    preparation: tokio::sync::Mutex<()>,
}

struct ActiveDispatch {
    changes: Arc<ActiveChanges>,
    worker: RuntimeWorkerRef,
    call: Arc<ActiveChange>,
}

impl ActiveDispatch {
    fn begin(api: &WorkspaceApi, worker: &RuntimeWorkerRef, call: ActiveChange) -> ApiResult<Self> {
        let changes = active_changes(api);
        let call = Arc::new(call);
        {
            let mut current = changes
                .0
                .lock()
                .expect("managed Workdir dispatch lock poisoned");
            match current.entry(worker.clone()) {
                std::collections::hash_map::Entry::Vacant(slot) => {
                    slot.insert(call.clone());
                }
                std::collections::hash_map::Entry::Occupied(_) => {
                    return Err(dispatch_unavailable().into());
                }
            }
        }
        Ok(Self {
            changes,
            worker: worker.clone(),
            call,
        })
    }
}

impl Drop for ActiveDispatch {
    fn drop(&mut self) {
        let mut changes = self
            .changes
            .0
            .lock()
            .expect("managed Workdir dispatch lock poisoned");
        if changes
            .get(&self.worker)
            .is_some_and(|call| Arc::ptr_eq(call, &self.call))
        {
            changes.remove(&self.worker);
        }
    }
}

fn active_changes(api: &WorkspaceApi) -> Arc<ActiveChanges> {
    api.workdir_sessions
        .lock()
        .expect("Workdir session registry lock poisoned")
        .managed_changes
        .clone()
}

fn dispatch_unavailable() -> Error {
    Error::WorkdirAttachmentConflict("exact active managed Workdir dispatch is unavailable".into())
}

fn active_call(
    api: &WorkspaceApi,
    worker: &RuntimeWorkerRef,
    child: &RuntimeRequest,
) -> Result<Arc<ActiveChange>> {
    active_changes(api)
        .0
        .lock()
        .expect("managed Workdir dispatch lock poisoned")
        .get(worker)
        .filter(|call| call.child == *child)
        .cloned()
        .ok_or_else(dispatch_unavailable)
}

struct WorkspaceReservedWorkdirChange {
    api: WorkspaceApi,
    worker: RuntimeWorkerRef,
    alias: workdir::WorkdirAttachmentAlias,
    child: RuntimeRequest,
    previous: Option<Connection>,
}

fn desired_plan(
    request: &Mutation,
    current: &[WorkerWorkdirLinkRecord],
) -> ApiResult<Vec<runtime_api::LogicalWorkdirAttachment>> {
    let mut plan = current
        .iter()
        .filter(|link| link.unlinked_at.is_none() && link.alias != request.alias)
        .map(|link| {
            Ok(runtime_api::LogicalWorkdirAttachment {
                alias: workdir::WorkdirAttachmentAlias::new(link.alias.clone())
                    .map_err(|error| Error::RegistryInconsistency(error.to_string()))?,
                working_directory_id: link.workdir_id.clone(),
                capabilities: link.capabilities,
            })
        })
        .collect::<ApiResult<Vec<_>>>()?;
    if let Some(desired) = &request.desired {
        plan.push(runtime_api::LogicalWorkdirAttachment {
            alias: workdir::WorkdirAttachmentAlias::new(request.alias.clone())
                .map_err(|error| Error::InvalidInput(error.to_string()))?,
            working_directory_id: desired.working_directory_id.clone(),
            capabilities: desired.capabilities,
        });
    }
    plan.sort_by(|a, b| a.alias.cmp(&b.alias));
    Ok(plan)
}

impl WorkspaceReservedWorkdirChange {
    async fn plan(api: &WorkspaceApi, request: &Mutation, child_id: &str) -> ApiResult<Self> {
        let identity = RuntimeWorkerRef::new(&request.target.runtime_id, &request.target.worker_id);
        let alias = workdir::WorkdirAttachmentAlias::new(request.alias.clone())
            .map_err(|error| Error::InvalidInput(error.to_string()))?;
        let child = {
            let stage = api.clone();
            let worker = identity.clone();
            let mutation = request.clone();
            let (current, desired) = api
                .store
                .db_executor()
                .run(move || -> ApiResult<_> {
                    let links = stage
                        .store
                        .list_worker_workdir_links(stage.workspace_id(), &worker)?;
                    check_expected_connection(
                        &mutation,
                        links.iter().find(|link| {
                            link.unlinked_at.is_none() && link.alias == mutation.alias
                        }),
                    )?;
                    let mut current = mutation.clone();
                    current.desired = mutation.expected_connection.as_ref().map(|connection| {
                        server_api::worker_workdirs::ManagedWorkerWorkdirDesired {
                            working_directory_id: connection.working_directory_id.clone(),
                            capabilities: connection.capabilities,
                        }
                    });
                    Ok((
                        desired_plan(&current, &links)?,
                        desired_plan(&mutation, &links)?,
                    ))
                })
                .await?;
            // Backend-owned command handles are not necessarily visible through
            // the Controller's router. The existing session lock excludes starts.
            let busy = api
                .workdir_sessions
                .lock()
                .expect("Workdir session registry lock poisoned")
                .commands
                .iter()
                .any(|((worker, _), command)| {
                    worker == &identity
                        && command.attachment_alias == request.alias
                        && command.terminal_at.is_none()
                });
            if busy {
                return Err(Error::WorkdirAttachmentConflict(
                    "managed Workdir has an active Backend command".into(),
                )
                .into());
            }
            let stage = api.clone();
            let worker = identity.clone();
            let observed = api
                .host_executors
                .host()?
                .run(move || {
                    let attachments = current
                        .into_iter()
                        .map(|item| LogicalWorkdirAttachment {
                            alias: item.alias,
                            working_directory_id: item.working_directory_id,
                            capabilities: item.capabilities,
                        })
                        .collect();
                    stage
                        .runtime
                        .observe_managed_worker_workdir_attachments(&worker, attachments)
                        .map_err(RuntimeRegistryError::into_error)
                })
                .await?;
            if observed.result != Some(runtime_api::WorkerWorkdirAttachmentsMatch::Matching) {
                return Err(Error::WorkdirAttachmentConflict(
                    "Runtime attachment authority is not confirmed against canonical connections"
                        .into(),
                )
                .into());
            }
            RuntimeRequest {
                request_id: child_id.into(),
                expected_generation: observed.current_generation.ok_or_else(|| {
                    Error::WorkdirAttachmentConflict(
                        "Runtime attachment generation is unconfirmed".into(),
                    )
                })?,
                logical_workdir_attachments: desired,
            }
        };
        Ok(Self {
            api: api.clone(),
            worker: identity,
            alias,
            child,
            previous: request.expected_connection.clone(),
        })
    }

    async fn activate(&self) -> ApiResult<crate::hosts::RuntimeOperationResponse> {
        let api = self.api.clone();
        let worker = self.worker.clone();
        let alias = self.alias.clone();
        let child = self.child.clone();
        Ok(self
            .api
            .host_executors
            .host()?
            .run(move || -> Result<_> {
                let observation = api
                    .runtime
                    .observe_worker_workdir_route(
                        &worker,
                        runtime_api::WorkerWorkdirRouteObservationRequest {
                            alias: alias.clone(),
                        },
                    )
                    .map_err(RuntimeRegistryError::into_error)?;
                let observed =
                    observation
                        .observation
                        .ok_or_else(|| Error::RuntimeControlFailed {
                            runtime_id: worker.runtime_id.clone(),
                            cause: observation.cause.unwrap_or(Cause::ResultUnavailable),
                        })?;
                api.runtime
                    .reserve_worker_workdir_change(
                        &worker,
                        runtime_api::WorkerWorkdirRouteReservationRequest {
                            request: child,
                            alias,
                            expected_route_generation: observed.route_generation,
                            expected_runtime_owner: observed.runtime_owner,
                        },
                    )
                    .map_err(RuntimeRegistryError::into_error)
            })
            .await?)
    }

    async fn settle(
        &self,
        receipt: &RuntimeReceipt,
        connection: Option<&Connection>,
    ) -> ApiResult<()> {
        if !valid_receipt(&self.worker, &self.child, receipt) {
            return Err(Error::WorkdirAttachmentConflict(
                "cannot settle a different Runtime receipt".into(),
            )
            .into());
        }
        // Drain only the retired canonical lifetime; never close all sessions by
        // alias/Workdir ID, which could target a replacement after uncertainty.
        if let Some(previous) = &self.previous
            && connection
                .as_ref()
                .is_none_or(|current| current.connection_id != previous.connection_id)
        {
            let observed = self.api.workdir_sessions.lock().expect("Workdir session registry lock poisoned")
                .observe_worker(&self.worker).into_iter().filter(|item| matches!(item,
                    RegisteredWorkdirSession::Prepared { binding, .. } if binding.connection_id == previous.connection_id))
                .collect::<Vec<_>>();
            close_observed_worker_workdir_sessions(&self.api.workdir_sessions, &observed)
                .await
                .map_err(|failure| Error::WorkdirSessionCloseFailed {
                    runtime_id: self.worker.runtime_id.clone(),
                    failure,
                })?;
            self.api
                .runtime
                .close_owned_workdir_sessions(&self.worker, Some(&previous.connection_id))
                .await
                .map_err(|error| Error::WorkdirSessionCloseFailed {
                    runtime_id: self.worker.runtime_id.clone(),
                    failure: crate::workdir_cleanup_failure::WorkdirCleanupFailure::SessionCloses(
                        vec![error],
                    ),
                })?;
        }
        close_current_worker_attachment_session_locked(&self.api, &self.worker).await?;
        self.release(Disposition::Applied {
            resulting_generation: receipt.resulting_generation.clone(),
        })
        .await
    }

    async fn close_unpublished_source(&self) {
        close_unpublished_source(&self.api, &self.worker, &self.child, self.alias.as_str()).await;
    }

    async fn cancel_unapplied(&self) -> ApiResult<()> {
        self.release(Disposition::Unapplied).await?;
        self.close_unpublished_source().await;
        Ok(())
    }

    async fn reconcile_reservation_failure(&self) {
        // The live permit is gone. Only an exact read may show absence or
        // authorize attempting cancellation; failed reads prove neither.
        match read_live_outcome(&self.api, &self.worker, &self.child).await {
            Some(RuntimeOutcome::ReservationPending) => {
                let _ = self.cancel_unapplied().await;
            }
            Some(RuntimeOutcome::Absent) => self.close_unpublished_source().await,
            _ => {}
        }
    }

    async fn observed_receipt(&self) -> Option<RuntimeReceipt> {
        match read_live_outcome(&self.api, &self.worker, &self.child).await {
            Some(RuntimeOutcome::Receipt { receipt })
                if valid_receipt(&self.worker, &self.child, &receipt) =>
            {
                Some(receipt)
            }
            _ => None,
        }
    }

    async fn reconcile_application_failure(&self) -> Option<RuntimeReceipt> {
        match read_live_outcome(&self.api, &self.worker, &self.child).await {
            Some(RuntimeOutcome::Receipt { receipt })
                if valid_receipt(&self.worker, &self.child, &receipt) =>
            {
                Some(receipt)
            }
            Some(RuntimeOutcome::ReservationPending) => {
                // Cancellation is an atomic pre-apply operation, not ordinary
                // settlement. A late Apply may win this race; its reservation
                // stays held until publication, which needs a fresh exact receipt.
                if self.cancel_unapplied().await.is_err() {
                    self.observed_receipt().await
                } else {
                    None
                }
            }
            Some(RuntimeOutcome::Absent) => {
                self.close_unpublished_source().await;
                None
            }
            _ => None,
        }
    }

    async fn release(&self, disposition: Disposition) -> ApiResult<()> {
        let api = self.api.clone();
        let worker = self.worker.clone();
        let request = Settlement {
            request: self.child.clone(),
            disposition,
        };
        let response = self
            .api
            .host_executors
            .host()?
            .run(move || {
                api.runtime
                    .settle_reserved_worker_workdir_change(&worker, request)
                    .map_err(RuntimeRegistryError::into_error)
            })
            .await?;
        if response.status != crate::hosts::RuntimeOperationStatus::Accepted {
            return Err(Error::RuntimeControlFailed {
                runtime_id: self.worker.runtime_id.clone(),
                cause: response.cause.unwrap_or(Cause::ResultUnavailable),
            }
            .into());
        }
        Ok(())
    }
}

// Only the session created for this unpublished child is eligible. The old
// canonical connection may have the same alias or Workdir, but not this ID.
// In particular an unchanged connection must never be closed on refusal.
async fn close_unpublished_source(
    api: &WorkspaceApi,
    worker: &RuntimeWorkerRef,
    child: &RuntimeRequest,
    alias: &str,
) {
    let tentative = format!("connection:{}", child.request_id);
    let stage = api.clone();
    let identity = worker.clone();
    let expected_id = tentative.clone();
    let confirmed_unpublished = api
        .store
        .db_executor()
        .run(move || {
            let links = stage
                .store
                .list_worker_workdir_links(stage.workspace_id(), &identity)?;
            Ok::<_, Error>(!links.iter().any(|link| link.connection_id == expected_id))
        })
        .await;
    if !matches!(confirmed_unpublished, Ok(true)) {
        return;
    }
    let observed = {
        let sessions = api
            .workdir_sessions
            .lock()
            .expect("Workdir session registry lock poisoned");
        sessions
            .prepared
            .get(&(worker.clone(), tentative))
            .and_then(|(binding, source)| {
                (binding.child_id == child.request_id
                    && binding.expected_generation == child.expected_generation
                    && binding.alias == alias
                    && binding.worker_runtime_id == worker.runtime_id
                    && binding.worker_id == worker.worker_id)
                    .then(|| RegisteredWorkdirSession::Prepared {
                        worker: worker.clone(),
                        binding: binding.clone(),
                        source: source.clone(),
                    })
            })
    };
    if let Some(observed) = observed
        && close_observed_worker_workdir_sessions(&api.workdir_sessions, &[observed])
            .await
            .is_err()
    {
        // The close helper preserves unconfirmed handles for exact teardown.
        tracing::warn!("Unpublished managed Workdir session close unconfirmed");
    }
}

fn check_desired_authority(
    api: &WorkspaceApi,
    worker: &RuntimeWorkerRef,
    request: &Mutation,
) -> ApiResult<()> {
    if let Some(desired) = &request.desired {
        let registry = api
            .store
            .get_workdir_registry(api.workspace_id(), &desired.working_directory_id)?
            .ok_or_else(|| {
                Error::WorkdirAttachmentConflict("desired Workdir is not registered".into())
            })?;
        if registry.materialization_status != "present" {
            return Err(Error::WorkdirAttachmentConflict(
                "desired Workdir is not available".into(),
            )
            .into());
        }
        match &registry.source {
            WorkdirRegistrySource::WorkspaceConfig { .. } => {
                return Err(Error::WorkspacePermissionDenied(
                    "config grants use their grant-bound attachment operation".into(),
                )
                .into());
            }
            WorkdirRegistrySource::Repository { repository_id, .. } => {
                api.require_configured_workspace_repository(repository_id)?;
            }
            WorkdirRegistrySource::ExternalGrant { grant_id } => {
                let grant = api
                    .store
                    .get_external_workdir_grant(api.workspace_id(), grant_id)?
                    .ok_or_else(|| {
                        Error::WorkspacePermissionDenied(
                            "external Workdir grant unavailable".into(),
                        )
                    })?;
                let online = api
                    .external_workdir_providers
                    .lock()
                    .expect("External Workdir provider registry poisoned")
                    .connection(grant_id)
                    .is_some_and(|connection| {
                        connection.generation == grant.generation
                            && connection.provider_instance_id == grant.provider_instance_id
                            && connection.workdir_id == registry.workdir_id
                            && connection
                                .expires_at
                                .is_none_or(|expires_at| expires_at > Utc::now())
                    });
                if grant.status != "online" || external_workdir_grant_is_expired(&grant)? || !online
                {
                    return Err(Error::WorkspacePermissionDenied(
                        "external Workdir grant is offline, expired or revoked".into(),
                    )
                    .into());
                }
            }
        }
        let source_ceiling = worker_workdir_source_capabilities(api, worker, &registry)?;
        let ceiling = subject_authorization::workdir_connection_capabilities(
            api,
            worker,
            &registry.workdir_id,
            source_ceiling,
        )?;
        let profile = provider_source_policy::current(api, worker, desired.capabilities)?;
        if profile.capabilities != desired.capabilities {
            return Err(Error::WorkspacePermissionDenied(
                "desired capabilities exceed current launch/Profile ceiling".into(),
            )
            .into());
        }
        // This checks current target/source authority, not old link
        // capabilities. The Host also checks issued/delegated ceilings.
        if desired.capabilities.intersection(ceiling) != desired.capabilities {
            return Err(Error::WorkspacePermissionDenied(
                "desired capabilities exceed current Workdir resource ceilings".into(),
            )
            .into());
        }
    }
    Ok(())
}

fn validate_text(label: &str, value: &str) -> ApiResult<()> {
    if value.is_empty()
        || value.len() > 512
        || value.trim() != value
        || value.chars().any(char::is_control)
    {
        return Err(Error::InvalidInput(format!("{label} must be nonempty bounded text")).into());
    }
    Ok(())
}

fn validate_request(request: &Mutation) -> ApiResult<()> {
    validate_text("operation_id", &request.operation_id)?;
    validate_target_alias(&request.target, &request.alias)?;
    if let Some(expected) = &request.expected_connection {
        validate_text("connection_id", &expected.connection_id)?;
        validate_text("working_directory_id", &expected.working_directory_id)?;
    }
    if let Some(desired) = &request.desired {
        validate_text("working_directory_id", &desired.working_directory_id)?;
    }
    Ok(())
}

fn validate_target_alias(
    target: &server_api::worker_workdirs::ManagedWorkerWorkdirTarget,
    alias: &str,
) -> ApiResult<()> {
    validate_text("runtime_id", &target.runtime_id)?;
    validate_text("worker_id", &target.worker_id)?;
    workdir::WorkdirAttachmentAlias::new(alias.to_owned())
        .map_err(|error| Error::InvalidInput(error.to_string()))?;
    Ok(())
}

fn source_namespace(context: &WorkerOperationContext) -> String {
    let source = match context {
        WorkerOperationContext::Browser { source, .. } => source.clone(),
        WorkerOperationContext::WorkerControl { controller } => {
            protocol::AuthenticatedInputSource::Worker {
                runtime_id: controller.runtime_id.clone(),
                worker_id: controller.worker_id.clone(),
            }
        }
        #[cfg(test)]
        WorkerOperationContext::Backend => return "managed-workdir-test-backend".into(),
    };
    // Structured source identity avoids delimiter collisions between Runtime and
    // Worker IDs. No public request field can select this receipt partition.
    serde_json::to_string(&source).expect("authenticated source serializes")
}

fn operation_namespace(
    workspace: &str,
    context: &WorkerOperationContext,
    current_body_subject: Option<&str>,
) -> String {
    if let Some(subject) = current_body_subject {
        // The Subject owns the request across body replacement. The current
        // body's control/operation authority is still checked on every access.
        return serde_json::to_string(&("subject", workspace, subject))
            .expect("authenticated Subject namespace serializes");
    }
    source_namespace(context)
}

async fn management_source_namespace(
    api: &WorkspaceApi,
    context: &WorkerOperationContext,
) -> ApiResult<String> {
    let WorkerOperationContext::WorkerControl { controller } = context else {
        return Ok(source_namespace(context));
    };
    let stage = api.clone();
    let controller = controller.clone();
    let subject = api
        .store
        .db_executor()
        .run(move || {
            // Retained former bodies fail here, rather than falling through to the
            // ordinary Worker namespace after losing their singleton ownership.
            subject_authorization::current_body_subject(&stage, &controller)
                .map_err(|error| error.error)
        })
        .await?;
    Ok(operation_namespace(
        api.workspace_id(),
        context,
        subject.as_deref(),
    ))
}

fn check_expected_connection(
    request: &Mutation,
    observed: Option<&WorkerWorkdirLinkRecord>,
) -> ApiResult<()> {
    let observed = observed.map(|link| Connection {
        connection_id: link.connection_id.clone(),
        working_directory_id: link.workdir_id.clone(),
        capabilities: link.capabilities,
    });
    if request.expected_connection != observed {
        return Err(Error::WorkdirAttachmentConflict(
            "managed Workdir connection observation changed".into(),
        )
        .into());
    }
    Ok(())
}

async fn recheck_control(
    api: &WorkspaceApi,
    context: &WorkerOperationContext,
    identity: &RuntimeWorkerRef,
    permission: &str,
) -> ApiResult<()> {
    context
        .revalidate_connection(api, permission != "observe")
        .await?;
    if let WorkerOperationContext::WorkerControl { controller } = context {
        let stage = api.clone();
        let controller = controller.clone();
        let identity = identity.clone();
        let permission = permission.to_owned();
        api.store
            .db_executor()
            .run(move || {
                authorize_known_worker_permission(
                    &stage,
                    stage.workspace_id(),
                    &controller,
                    &identity,
                    &permission,
                )
                .map(drop)
            })
            .await?;
    }
    Ok(())
}

async fn target(api: &WorkspaceApi, request: &Mutation) -> ApiResult<WorkspaceWorker> {
    let worker =
        WorkspaceWorker::resolve_async(api, &request.target.runtime_id, &request.target.worker_id)
            .await?;
    // Management requests name an exact Worker, not an alias/resource-key lookup.
    if worker.identity()
        != &RuntimeWorkerRef::new(&request.target.runtime_id, &request.target.worker_id)
    {
        return Err(Error::InvalidInput(
            "target must name an exact Runtime/Worker identity".into(),
        )
        .into());
    }
    Ok(worker)
}

/// The catalog owns connection lifetimes and the Runtime owns the routing set.
/// A matching read of both is needed to report current state, including absence.
/// The caller holds the Worker session lock and checks current observation scope.
async fn read_current_links(
    api: &WorkspaceApi,
    worker: &RuntimeWorkerRef,
) -> ApiResult<Vec<WorkerWorkdirLinkRecord>> {
    async fn catalog_links(
        api: &WorkspaceApi,
        worker: &RuntimeWorkerRef,
    ) -> ApiResult<Vec<WorkerWorkdirLinkRecord>> {
        let stage = api.clone();
        let worker = worker.clone();
        let mut links = api
            .store
            .db_executor()
            .run(move || {
                stage
                    .store
                    .list_worker_workdir_links(stage.workspace_id(), &worker)
            })
            .await?;
        links.sort_by(|left, right| left.alias.cmp(&right.alias));
        Ok(links)
    }

    let links = catalog_links(api, worker).await?;
    let expectation = links
        .iter()
        .map(|link| {
            Ok(LogicalWorkdirAttachment {
                alias: workdir::WorkdirAttachmentAlias::new(link.alias.clone())
                    .map_err(|error| Error::RegistryInconsistency(error.to_string()))?,
                working_directory_id: link.workdir_id.clone(),
                capabilities: link.capabilities,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let observed_worker = worker.clone();
    let registry = api.runtime.clone();
    let runtime = api
        .host_executors
        .host()?
        .run(move || {
            registry
                .observe_managed_worker_workdir_attachments(&observed_worker, expectation)
                .map_err(RuntimeRegistryError::into_error)
        })
        .await?;
    match runtime.result {
        Some(runtime_api::WorkerWorkdirAttachmentsMatch::Matching)
            if runtime
                .current_generation
                .as_ref()
                .is_some_and(|generation| !generation.trim().is_empty()) => {}
        Some(runtime_api::WorkerWorkdirAttachmentsMatch::Different) => {
            return Err(Error::WorkdirAttachmentConflict(
                "current Runtime attachments differ from the catalog connections".into(),
            )
            .into());
        }
        _ => {
            return Err(Error::RuntimeControlFailed {
                runtime_id: worker.runtime_id.clone(),
                cause: runtime.cause.unwrap_or(Cause::ResultUnavailable),
            }
            .into());
        }
    }
    let current = catalog_links(api, worker).await?;
    if links != current {
        return Err(Error::WorkdirAttachmentConflict(
            "catalog connections changed during Runtime observation".into(),
        )
        .into());
    }
    Ok(current)
}

pub(crate) async fn inspect_managed_worker_workdir(
    api: &WorkspaceApi,
    context: &WorkerOperationContext,
    request: Inspect,
) -> ApiResult<Inspection> {
    validate_target_alias(&request.target, &request.alias)?;
    let worker =
        WorkspaceWorker::resolve_async(api, &request.target.runtime_id, &request.target.worker_id)
            .await?;
    let _authorization = worker.authorize_operation(context, "observe").await?;
    let identity = worker.identity().clone();
    if identity != RuntimeWorkerRef::new(&request.target.runtime_id, &request.target.worker_id) {
        return Err(Error::InvalidInput(
            "target must name an exact Runtime/Worker identity".into(),
        )
        .into());
    }
    let _session_guard = current_worker_session_lock(api, &identity)
        .lock_owned()
        .await;
    recheck_control(api, context, &identity, "observe").await?;
    let current = read_current_links(api, &identity).await;
    recheck_control(api, context, &identity, "observe").await?;
    let link = current?
        .into_iter()
        .find(|link| link.alias == request.alias);
    let stage = api.clone();
    let (connection, effective) = api
        .store
        .db_executor()
        .run(move || -> ApiResult<_> {
            let Some(link) = link else {
                return Ok((None, None));
            };
            let registry = stage
                .store
                .get_workdir_registry(stage.workspace_id(), &link.workdir_id)?
                .ok_or_else(|| Error::RegistryInconsistency("attachment Workdir missing".into()))?;
            let effective = effective_worker_workdir_capabilities(
                &stage,
                &identity,
                &registry,
                link.capabilities,
            )?;
            Ok((
                Some(Connection {
                    connection_id: link.connection_id,
                    working_directory_id: link.workdir_id,
                    capabilities: link.capabilities,
                }),
                Some(effective),
            ))
        })
        .await?;
    let environment = connection.as_ref().and_then(|connection| {
        api.workdir_sessions
            .lock()
            .expect("Workdir session registry lock poisoned")
            .attachments
            .get(worker.identity())
            .filter(|session| session.workdir().id().as_str() == connection.working_directory_id)
            .map(|session| {
                let mut environment = session.environment();
                environment.capabilities = environment
                    .capabilities
                    .intersection(effective.expect("connection has effective capabilities"));
                environment
            })
    });
    Ok(Inspection {
        workspace_id: api.workspace_id().to_owned(),
        target: request.target,
        alias: request.alias,
        connection,
        environment,
    })
}

async fn lookup(
    api: &WorkspaceApi,
    journal: Arc<dyn ManagedWorkdirOperationStore>,
    source: String,
    request: Mutation,
) -> ApiResult<Option<ManagedWorkdirOperationRecord>> {
    let workspace = api.workspace_id().to_owned();
    Ok(api
        .store
        .db_executor()
        .run(move || journal.managed_workdir_operation(&workspace, &source, &request))
        .await?)
}

/// Pure journal lookup: does not open a provider, dispatch, reconcile a projection,
/// or infer failure from an absent receipt. None means no accepted parent record.
pub(crate) async fn managed_worker_workdir_status(
    api: &WorkspaceApi,
    context: &WorkerOperationContext,
    journal: Arc<dyn ManagedWorkdirOperationStore>,
    request: Mutation,
) -> ApiResult<Option<Operation>> {
    validate_request(&request)?;
    let worker = target(api, &request).await?;
    let _authorization = worker
        .authorize_operation(context, "workdir_connections")
        .await?;
    let source = management_source_namespace(api, context).await?;
    Ok(lookup(api, journal, source, request)
        .await?
        .map(|record| record.operation))
}

fn validate_child(request: &Mutation, child_id: &str, child: &RuntimeRequest) -> ApiResult<()> {
    if child.request_id != child_id || child.expected_generation.trim().is_empty() {
        return Err(Error::InvalidInput(
            "Host returned an invalid attachment operation identity".into(),
        )
        .into());
    }
    let matching = child
        .logical_workdir_attachments
        .iter()
        .filter(|attachment| attachment.alias.as_str() == request.alias)
        .collect::<Vec<_>>();
    let valid = match &request.desired {
        None => matching.is_empty(),
        Some(desired) => {
            matching.len() == 1
                && matching[0].working_directory_id == desired.working_directory_id
                && matching[0].capabilities == desired.capabilities
        }
    };
    if !valid {
        return Err(Error::InvalidInput(
            "Host attachment plan does not match the requested connection".into(),
        )
        .into());
    }
    Ok(())
}

// Report the last confirmed facts in this response. Diagnostics are never
// journal transitions: a lost response does not leave a new retry checkpoint.
fn interrupted(
    mut operation: Operation,
    stage: Stage,
    cause: ChangeCause,
    confirmed: Option<Checkpoint>,
) -> ApiResult<Operation> {
    operation.failure = Some(ChangeFailure {
        stage,
        cause,
        confirmed,
    });
    Ok(operation)
}

fn failure_cause(error: &Error) -> Cause {
    match error {
        Error::RuntimeControlFailed { cause, .. } => *cause,
        Error::WorkspacePermissionDenied(_)
        | Error::InvalidInput(_)
        | Error::RepositoryConflict(_) => Cause::AuthorizationFailed,
        Error::UnknownRuntime(_) => Cause::RuntimeMissing,
        Error::Store(_) => Cause::StoreUnavailable,
        Error::WorkdirAttachmentConflict(_) => Cause::ExecutionRejected,
        Error::WorkdirSessionCloseFailed { .. } => Cause::WorkingDirectoryFailed,
        _ => Cause::ResultUnavailable,
    }
}

fn parent_failure(error: &Error, rejection: Option<Cause>) -> ChangeCause {
    let parent = match error {
        Error::Sqlite(_) | Error::Store(_) => ParentFailure::StoreError,
        Error::WorkdirAttachmentConflict(_) | Error::WorkdirOccupied { .. } => {
            ParentFailure::Conflict
        }
        _ => ParentFailure::CommitUnconfirmed,
    };
    ChangeCause::Parent { parent, rejection }
}

fn valid_receipt(
    worker: &RuntimeWorkerRef,
    child: &RuntimeRequest,
    receipt: &RuntimeReceipt,
) -> bool {
    receipt.worker_ref.worker_id.to_string() == worker.worker_id
        && receipt.request == *child
        && !receipt.resulting_generation.trim().is_empty()
        && receipt.resulting_generation != child.expected_generation
}

/// Dispatch once under the target's session guard, then separately observe the
/// Runtime and catalog. The spawned task keeps the guard even if the waiter goes
/// away. A readback never dispatches Apply again.
pub(crate) async fn mutate_managed_worker_workdir(
    api: WorkspaceApi,
    context: WorkerOperationContext,
    _history: Arc<dyn ManagedWorkdirOperationStore>,
    request: Mutation,
) -> ApiResult<Operation> {
    validate_request(&request)?;
    let responder = api.clone();
    let caller = context.clone();
    let mut operation = tokio::spawn(async move {
        let worker = target(&api, &request).await?;
        let _authorization = worker
            .authorize_operation(&context, "workdir_connections")
            .await?;
        let identity = worker.identity();
        let _session_guard = current_worker_session_lock(&api, identity)
            .lock_owned()
            .await;
        recheck_control(&api, &context, identity, "workdir_connections").await?;
        let child_id = uuid::Uuid::now_v7().to_string();
        let reservation = WorkspaceReservedWorkdirChange::plan(&api, &request, &child_id).await?;
        let child = reservation.child.clone();
        validate_child(&request, &child_id, &child)?;
        check_live_change(&api, &context, identity, &request).await?;
        let mut operation = Operation {
            workspace_id: api.workspace_id().to_owned(),
            request: request.clone(),
            state: OperationState::Unknown {
                reason: "application_unconfirmed".into(),
            },
            failure: None,
            runtime_observation: None,
            current_connection: None,
        };
        // Fence both the previous and prospective Workdir until publication
        // and settlement finish. Ordinary attach/reserve and Workdir removal
        // use the same admission at the SQLite writer; none can win between
        // the final checks and the canonical link commit.
        let workdirs = request
            .expected_connection
            .iter()
            .map(|old| old.working_directory_id.as_str())
            .chain(
                request
                    .desired
                    .iter()
                    .map(|new| new.working_directory_id.as_str()),
            );
        let _admission = match api
            .config_store
            .try_admit_workdir_connections(api.workspace_id(), workdirs)
        {
            Ok(admission) => admission,
            Err(error) => {
                operation.state = OperationState::Failed {
                    reason: "connection_admission_refused".into(),
                };
                return interrupted(
                    operation,
                    Stage::ResourceRecheck,
                    ChangeCause::Control(failure_cause(&error)),
                    None,
                );
            }
        };
        let activation = {
            // The callback permit is scoped to source preparation during this
            // dispatch. A late callback cannot use a saved request to reopen it.
            let _dispatch = ActiveDispatch::begin(
                &api,
                identity,
                ActiveChange {
                    context: context.clone(),
                    request: request.clone(),
                    child: child.clone(),
                    preparation: Default::default(),
                },
            )?;
            reservation.activate().await
        };
        use crate::hosts::RuntimeOperationStatus as Status;
        match activation {
            Ok(ref response) if response.status == Status::Accepted => {}
            Err(ref error) => {
                reservation.reconcile_reservation_failure().await;
                return interrupted(
                    operation,
                    Stage::Reservation,
                    ChangeCause::Control(failure_cause(&error.error)),
                    None,
                );
            }
            Ok(response) => {
                let known = matches!(response.status, Status::Rejected | Status::Unsupported);
                if known {
                    operation.state = OperationState::Failed {
                        reason: "reservation_rejected".into(),
                    };
                }
                if known {
                    reservation.close_unpublished_source().await;
                } else {
                    reservation.reconcile_reservation_failure().await;
                }
                return interrupted(
                    operation,
                    Stage::Reservation,
                    ChangeCause::Control(response.cause.unwrap_or(if known {
                        Cause::ExecutionRejected
                    } else {
                        Cause::ResultUnavailable
                    })),
                    known.then_some(Checkpoint::ReservationRejected),
                );
            }
        }
        if let Err(error) = check_live_change(&api, &context, identity, &request).await {
            // No Apply was sent; releasing the exact unapplied lease cannot
            // apply or revert a route. Failure does not release by assumption.
            let _ = reservation.cancel_unapplied().await;
            return interrupted(
                operation,
                Stage::ResourceRecheck,
                ChangeCause::Control(failure_cause(&error.error)),
                Some(Checkpoint::Reserved),
            );
        }
        let runtime = api.runtime.clone();
        let routed_worker = identity.clone();
        let dispatched = child.clone();
        let reply = api
            .host_executors
            .host()?
            .run(move || {
                runtime
                    .apply_reserved_worker_workdir_change(&routed_worker, dispatched)
                    .map_err(RuntimeRegistryError::into_error)
            })
            .await;
        let (receipt, failure) = match reply {
            Ok(response) => match (response.response.status, response.receipt) {
                (Status::Accepted, Some(receipt)) if valid_receipt(identity, &child, &receipt) => {
                    (Some(receipt), None)
                }
                (Status::Rejected | Status::Unsupported, None) => {
                    operation.state = OperationState::Failed {
                        reason: "application_rejected".into(),
                    };
                    (
                        None,
                        Some(response.response.cause.unwrap_or(Cause::ExecutionRejected)),
                    )
                }
                _ => (
                    None,
                    Some(response.response.cause.unwrap_or(Cause::InvalidResponse)),
                ),
            },
            Err(error) => (None, Some(failure_cause(&error))),
        };
        let receipt = match receipt {
            Some(receipt) => Some(receipt),
            None => reservation.reconcile_application_failure().await,
        };
        let Some(receipt) = receipt else {
            return interrupted(
                operation,
                Stage::Application,
                ChangeCause::Control(failure.unwrap_or(Cause::ResultUnavailable)),
                Some(Checkpoint::Reserved),
            );
        };
        let applied = Some(Checkpoint::AppliedReleaseUnconfirmed);
        // Authenticate again before publishing the new connection identity.
        if let Err(error) = check_live_change(&api, &context, identity, &request).await {
            return interrupted(
                operation,
                Stage::ResourceRecheck,
                ChangeCause::Control(failure_cause(&error.error)),
                applied,
            );
        }
        let store = api.config_store.clone();
        let workspace = api.workspace_id().to_owned();
        let routed_worker = identity.clone();
        let mutation = request.clone();
        let runtime_proof = receipt.clone();
        let committed_at = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
        let connection = match api
            .store
            .db_executor()
            .run(move || {
                store.commit_live_managed_workdir_change(
                    &workspace,
                    &routed_worker,
                    &mutation,
                    &runtime_proof,
                    &committed_at,
                )
            })
            .await
        {
            Ok(connection) => connection,
            Err(error) => {
                return interrupted(
                    operation,
                    Stage::LinkCommit,
                    parent_failure(&error, None),
                    applied,
                );
            }
        };
        operation.state = OperationState::Settling {
            connection: connection.clone(),
        };
        if let Err(error) = reservation.settle(&receipt, connection.as_ref()).await {
            let stage = if matches!(error.error, Error::WorkdirSessionCloseFailed { .. }) {
                Stage::SessionClose
            } else {
                Stage::Settlement
            };
            return interrupted(
                operation,
                stage,
                ChangeCause::Control(failure_cause(&error.error)),
                applied,
            );
        }
        operation.state = OperationState::Applied { connection };
        if let Some(cause) = failure {
            return interrupted(
                operation,
                Stage::Application,
                ChangeCause::Control(cause),
                Some(Checkpoint::AppliedReleaseConfirmed),
            );
        }
        Ok(operation)
    })
    .await
    .map_err(|error| Error::Store(format!("managed Workdir task outcome unknown: {error}")))??;
    let target = &operation.request.target;
    let worker = RuntimeWorkerRef::new(&target.runtime_id, &target.worker_id);
    let _session_guard = current_worker_session_lock(&responder, &worker)
        .lock_owned()
        .await;
    recheck_control(&responder, &caller, &worker, "workdir_connections").await?;
    let current = read_current_links(&responder, &worker).await;
    recheck_control(&responder, &caller, &worker, "workdir_connections").await?;
    operation.current_connection = Some(match current {
        Ok(links) => CurrentConnectionObservation::Confirmed {
            connection: links
                .into_iter()
                .find(|link| link.alias == operation.request.alias)
                .map(|link| Connection {
                    connection_id: link.connection_id,
                    working_directory_id: link.workdir_id,
                    capabilities: link.capabilities,
                }),
        },
        Err(error) => CurrentConnectionObservation::Unconfirmed {
            cause: failure_cause(&error.error),
        },
    });
    Ok(operation)
}

async fn check_live_change(
    api: &WorkspaceApi,
    context: &WorkerOperationContext,
    worker: &RuntimeWorkerRef,
    request: &Mutation,
) -> ApiResult<()> {
    recheck_control(api, context, worker, "workdir_connections").await?;
    let stage = api.clone();
    let worker = worker.clone();
    let request = request.clone();
    api.store
        .db_executor()
        .run(move || -> ApiResult<()> {
            stage.config_store.check_live_managed_workdir_change(
                stage.workspace_id(),
                &worker,
                &request,
            )?;
            check_desired_authority(&stage, &worker, &request)?;
            Ok(())
        })
        .await
}

async fn read_live_outcome(
    api: &WorkspaceApi,
    worker: &RuntimeWorkerRef,
    child: &RuntimeRequest,
) -> Option<RuntimeOutcome> {
    let routed_worker = worker.clone();
    let exact = child.clone();
    let runtime = api.runtime.clone();
    let observed = api
        .host_executors
        .host()
        .ok()?
        .run(move || {
            runtime
                .observe_worker_workdir_attachments_operation(&routed_worker, exact)
                .map_err(RuntimeRegistryError::into_error)
        })
        .await
        .ok()?
        .observation?;
    if observed.worker_ref.worker_id.to_string() != worker.worker_id || observed.request != *child {
        return None;
    }
    Some(observed.result)
}

/// Open a source only for the exact currently dispatched child, with a fresh
/// check of the originating caller, target lifetime and source restrictions.
pub(super) async fn prepare_runtime_source(
    State(api): State<WorkspaceApi>,
    AxumPath(path): AxumPath<ScopedWorkspacePath>,
    headers: HeaderMap,
    Json(request): Json<server_api::worker_workdirs::ManagedWorkerWorkdirSourceRequest>,
) -> ApiResult<Json<Option<server_api::worker_workdirs::ManagedWorkerWorkdirPreparedSource>>> {
    validate_workspace_scope(&api, &path.workspace_id)?;
    let stage = api.clone();
    let worker = api
        .host_executors
        .host()?
        .run(move || current_worker_identity(&stage, stage.workspace_id(), &headers))
        .await?;
    let call = active_call(&api, &worker, &request.child)?;
    let _preparation = call.preparation.lock().await;
    if !Arc::ptr_eq(&active_call(&api, &worker, &request.child)?, &call) {
        return Err(dispatch_unavailable().into());
    }
    check_live_change(&api, &call.context, &worker, &call.request).await?;
    if !request.prepare_source {
        if !Arc::ptr_eq(&active_call(&api, &worker, &request.child)?, &call) {
            return Err(dispatch_unavailable().into());
        }
        return Ok(Json(None));
    }
    let stage = api.clone();
    let target = worker.clone();
    let opening = call.clone();
    let (registry, binding) = api
        .store
        .db_executor()
        .run(move || {
            let connection = opening
                .request
                .prepared_connection(&opening.child.request_id)
                .ok_or_else(|| Error::InvalidInput("disconnect has no source to prepare".into()))?;
            let registry = stage
                .store
                .get_workdir_registry(stage.workspace_id(), &connection.working_directory_id)?
                .ok_or_else(|| {
                    Error::WorkdirAttachmentConflict("prepared Workdir disappeared".into())
                })?;
            let binding = workdir::http::PreparedWorkdirSessionBinding {
                operation_id: opening.request.operation_id.clone(),
                child_id: opening.child.request_id.clone(),
                expected_generation: opening.child.expected_generation.clone(),
                worker_runtime_id: target.runtime_id.clone(),
                worker_id: target.worker_id.clone(),
                alias: opening.request.alias.clone(),
                connection_id: connection.connection_id,
                working_directory_id: connection.working_directory_id,
                capabilities: connection.capabilities,
                source_policy: provider_source_policy::current(
                    &stage,
                    &target,
                    connection.capabilities,
                )?,
            };
            Ok::<_, ApiError>((registry, binding))
        })
        .await?;
    let key = (worker.clone(), binding.connection_id.clone());
    let cached = api
        .workdir_sessions
        .lock()
        .expect("Workdir session registry lock poisoned")
        .prepared
        .get(&key)
        .map(|(current, source)| (current.clone(), source.clone()));
    let (source, opened) = if let Some((current, source)) = cached {
        if current != binding {
            return Err(Error::WorkdirAttachmentConflict(
                "prepared source lifetime conflicts".into(),
            )
            .into());
        }
        (source, false)
    } else {
        let source = prepare_provider_source(&api, &worker, &binding, &registry).await?;
        // Callbacks for this child are serialized. Retain the new handle across
        // the checks below so cancellation cannot lose ownership of a resource.
        api.workdir_sessions
            .lock()
            .expect("Workdir session registry lock poisoned")
            .prepared
            .insert(key, (binding.clone(), source.clone()));
        (source, true)
    };
    let stage = api.clone();
    let target = worker.clone();
    let expected_policy = binding.source_policy.clone();
    let validation = async {
        check_live_change(&api, &call.context, &worker, &call.request).await?;
        api.store
            .db_executor()
            .run(move || {
                let now =
                    provider_source_policy::current(&stage, &target, expected_policy.capabilities)?;
                if now != expected_policy {
                    return Err(Error::WorkspacePermissionDenied(
                        "prepared Profile changed during source open".into(),
                    )
                    .into());
                }
                Ok::<(), ApiError>(())
            })
            .await?;
        if !Arc::ptr_eq(&active_call(&api, &worker, &request.child)?, &call) {
            return Err(dispatch_unavailable().into());
        }
        Ok::<(), ApiError>(())
    }
    .await;
    if let Err(error) = validation {
        if opened {
            // This source was never returned to the Controller. Cached handles
            // might already back an admitted route and must not be closed here.
            close_unpublished_source(&api, &worker, &call.child, &call.request.alias).await;
        }
        return Err(error);
    }
    Ok(Json(Some(
        server_api::worker_workdirs::ManagedWorkerWorkdirPreparedSource {
            workspace_id: api.workspace_id().to_owned(),
            target: call.request.target.clone(),
            runtime_child_id: call.child.request_id.clone(),
            alias: binding.alias,
            previous_connection: call.request.expected_connection.clone(),
            connection: Connection {
                connection_id: binding.connection_id,
                working_directory_id: binding.working_directory_id,
                capabilities: binding.capabilities,
            },
            environment: source.environment(),
        },
    )))
}

async fn prepare_provider_source(
    api: &WorkspaceApi,
    worker: &RuntimeWorkerRef,
    binding: &workdir::http::PreparedWorkdirSessionBinding,
    registry: &WorkdirRegistryRecord,
) -> ApiResult<WorkdirSessionHandle> {
    let source = match &registry.source {
        WorkdirRegistrySource::Repository {
            runtime_id,
            repository_id,
        } => {
            let stage = api.clone();
            let repository_id = repository_id.clone();
            let repository = api
                .store
                .db_executor()
                .run(move || {
                    stage
                        .require_configured_workspace_repository(&repository_id)
                        .map_err(|error| error.error)
                })
                .await?;
            if repository.source.kind == server_api::RepositorySourceKind::Ssh {
                let stage = api.clone();
                let provider = runtime_id.clone();
                let workdir_id = binding.working_directory_id.clone();
                let operation_id = binding.child_id.clone();
                let access = api
                    .store
                    .db_executor()
                    .run(move || {
                        repository_access_request_for_workdir(
                            &stage,
                            &provider,
                            &workdir_id,
                            &operation_id,
                        )
                        .map_err(|error| error.error)?
                        .ok_or_else(|| {
                            Error::WorkspacePermissionDenied(
                                "prepared Repository source requires current SSH access".into(),
                            )
                        })
                    })
                    .await?;
                let stage = api.clone();
                let provider = runtime_id.clone();
                api.host_executors
                    .host()?
                    .run(move || {
                        stage
                            .runtime
                            .authorize_working_directory_repository_access(&provider, access)
                            .map_err(RuntimeRegistryError::into_error)
                    })
                    .await?;
            }
            api.runtime
                .open_prepared_workdir_session(runtime_id, binding.clone())
                .await
                .map_err(RuntimeRegistryError::into_error)?
        }
        WorkdirRegistrySource::ExternalGrant { grant_id } => {
            let grant = api
                .store
                .get_external_workdir_grant(api.workspace_id(), grant_id)?
                .ok_or_else(|| {
                    Error::WorkspacePermissionDenied("prepared provider grant missing".into())
                })?;
            let connection = api
                .external_workdir_providers
                .lock()
                .expect("External provider registry poisoned")
                .connection(grant_id)
                .ok_or_else(|| {
                    Error::WorkspacePermissionDenied("prepared provider offline".into())
                })?;
            if grant.status != "online"
                || external_workdir_grant_is_expired(&grant)?
                || connection.generation != grant.generation
                || connection.provider_instance_id != grant.provider_instance_id
                || connection.workdir_id != binding.working_directory_id
            {
                return Err(Error::WorkspacePermissionDenied(
                    "prepared provider source changed".into(),
                )
                .into());
            }
            Arc::new(
                ExternalProviderWorkdirSession::new(
                    connection,
                    Some(ExternalProviderAuditContext {
                        store: ExternalProviderAuditStore::Sqlite(api.store.clone()),
                        workspace_id: api.workspace_id().to_owned(),
                        actor_key: format!("{}:{}", worker.runtime_id, worker.worker_id),
                        attachment_alias: binding.alias.clone(),
                    }),
                )
                .with_source_policy(binding.source_policy.clone()),
            ) as WorkdirSessionHandle
        }
        WorkdirRegistrySource::WorkspaceConfig { .. } => {
            return Err(Error::WorkspacePermissionDenied(
                "config has no prepared filesystem source".into(),
            )
            .into());
        }
    };
    Ok(workdir::WorkdirToolBroker::with_capabilities(
        source,
        binding
            .capabilities
            .intersection(binding.source_policy.capabilities),
    )
    .tool_session())
}

async fn public_context(
    api: &WorkspaceApi,
    workspace: &str,
    context: &server_api::ServerRequestContext,
) -> ApiResult<WorkerOperationContext> {
    validate_workspace_scope(api, workspace)?;
    let headers = current_worker_contract_headers(context).map_err(|_| {
        Error::WorkspacePermissionDenied("verified Runtime Worker source is required".into())
    })?;
    let source = authenticate_worker_mutation_source_owned(api, workspace, &headers).await?;
    Ok(WorkerOperationContext::WorkerControl {
        controller: RuntimeWorkerRef::new(source.runtime_id, source.worker_id),
    })
}

pub(super) async fn inspect_public(
    api: WorkspaceApi,
    workspace: String,
    context: server_api::ServerRequestContext,
    request: Inspect,
) -> ApiResult<Inspection> {
    let context = public_context(&api, &workspace, &context).await?;
    inspect_managed_worker_workdir(&api, &context, request).await
}

pub(super) async fn change_public(
    api: WorkspaceApi,
    workspace: String,
    context: server_api::ServerRequestContext,
    request: Mutation,
) -> ApiResult<Operation> {
    let context = public_context(&api, &workspace, &context).await?;
    let journal = api.config_store.clone();
    mutate_managed_worker_workdir(api, context, journal, request).await
}

pub(super) async fn evidence_public(
    api: WorkspaceApi,
    workspace: String,
    context: server_api::ServerRequestContext,
    request: server_api::worker_workdirs::WorkdirEvidenceRequest,
) -> ApiResult<server_api::worker_workdirs::WorkdirEvidence> {
    let context = public_context(&api, &workspace, &context).await?;
    read_evidence(&api, &context, request).await
}

// The registry, control grant and saved source suffice after Stop. A live
// Controller, provider or current connection cannot attest a past result.
pub(super) async fn read_evidence(
    api: &WorkspaceApi,
    context: &WorkerOperationContext,
    request: server_api::worker_workdirs::WorkdirEvidenceRequest,
) -> ApiResult<server_api::worker_workdirs::WorkdirEvidence> {
    use server_api::worker_workdirs::WorkdirEvidenceRequest;
    match &request {
        WorkdirEvidenceRequest::Change {
            change_operation_id,
            ..
        } => validate_text("change_operation_id", change_operation_id)?,
        WorkdirEvidenceRequest::Removal {
            removal_operation_id,
            correlation,
            ..
        } => {
            validate_text("removal_operation_id", removal_operation_id)?;
            if let Some(id) = correlation {
                validate_text("correlation", id)?;
            }
        }
    }
    let target = request.target();
    let identity = RuntimeWorkerRef::new(&target.runtime_id, &target.worker_id);
    let worker = WorkspaceWorker::resolve_async(api, &target.runtime_id, &target.worker_id).await?;
    if worker.identity() != &identity {
        return Err(Error::UnknownWorker { worker: identity }.into());
    }
    // Only at control admission, InvalidInput means a missing grant permission
    // and RepositoryConflict can mean the grant changed while waiting. Neither
    // may distinguish this target from a miss. Keep storage/config errors intact.
    let conceal_denial = |error: ApiError| match &error.error {
        Error::RuntimeControlFailed {
            cause: protocol::control_failure::RuntimeControlCause::AuthorizationFailed,
            ..
        }
        | Error::WorkspacePermissionDenied(_)
        | Error::InvalidInput(_)
        | Error::RepositoryConflict(_)
        | Error::UnknownWorker { .. } => Error::UnknownWorker {
            worker: identity.clone(),
        }
        .into(),
        _ => error,
    };
    let _guard = worker
        .authorize_operation(context, "workdir_connections")
        .await
        .map_err(conceal_denial)?;
    if matches!(&request, WorkdirEvidenceRequest::Removal { .. }) {
        recheck_control(api, context, &identity, "remove")
            .await
            .map_err(conceal_denial)?;
    }
    let source = management_source_namespace(api, context).await?;
    let store = api.config_store.clone();
    let workspace = api.workspace_id().to_owned();
    let removal = matches!(&request, WorkdirEvidenceRequest::Removal { .. });
    let (mut evidence, record) = api
        .store
        .db_executor()
        .run(move || store.workdir_evidence(&workspace, &source, &request))
        .await?;
    if !removal
        && let Some(change) = &mut evidence.change
        && change.checkpoint == server_api::worker_workdirs::ChangeCheckpoint::ApplicationUnknown
    {
        change.runtime_observation = Some(match record {
            Some(record) => observe_child(api, &identity, record).await,
            None => Observation::InvalidSavedChild,
        });
        recheck_control(api, context, &identity, "workdir_connections")
            .await
            .map_err(conceal_denial)?;
    }
    Ok(evidence)
}

fn legacy_child_operation_id(workspace: &str, source: &str, operation: &str) -> String {
    let bytes = serde_json::to_vec(&(workspace, source, operation)).expect("string tuple");
    let digest = Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    format!("managed-workdir:{digest}")
}

// Only the saved child may be observed. No plan reconstruction, live route,
// provider, projection write or settlement is involved.
async fn observe_child(
    api: &WorkspaceApi,
    worker: &RuntimeWorkerRef,
    record: ManagedWorkdirOperationRecord,
) -> Observation {
    let child_id = legacy_child_operation_id(
        api.workspace_id(),
        &record.source_namespace,
        &record.operation.request.operation_id,
    );
    if validate_child(
        &record.operation.request,
        &child_id,
        &record.runtime_request,
    )
    .is_err()
    {
        return Observation::InvalidSavedChild;
    }
    let stage = api.clone();
    let identity = worker.clone();
    let child = record.runtime_request;
    let Ok(host) = api.host_executors.host() else {
        return Observation::Unavailable {
            cause: Cause::ClientSetupFailed,
        };
    };
    let observed = match host
        .run(move || {
            stage
                .runtime
                .observe_worker_workdir_attachments_operation(&identity, child.clone())
                .map_err(RuntimeRegistryError::into_error)
                .map(|r| (r, child))
        })
        .await
    {
        Ok(pair) => pair,
        Err(error) => {
            return Observation::Unavailable {
                cause: failure_cause(&error),
            };
        }
    };
    let (response, child) = observed;
    let Some(observed) = response.observation else {
        return Observation::Unavailable {
            cause: response.cause.unwrap_or(Cause::ResultUnavailable),
        };
    };
    if observed.worker_ref.worker_id.to_string() != worker.worker_id || observed.request != child {
        return Observation::Unavailable {
            cause: Cause::InvalidResponse,
        };
    }
    project_outcome(worker, &child, observed.result)
}
fn project_outcome(
    worker: &RuntimeWorkerRef,
    child: &RuntimeRequest,
    result: RuntimeOutcome,
) -> Observation {
    let checkpoint = match result {
        RuntimeOutcome::ReservationRejected => Checkpoint::ReservationRejected,
        RuntimeOutcome::ReservationPending => return Observation::AdmissionPending,
        RuntimeOutcome::Receipt { receipt } if valid_receipt(worker, child, &receipt) => {
            Checkpoint::AppliedReleaseUnconfirmed
        }
        RuntimeOutcome::Settled { receipt } if valid_receipt(worker, child, &receipt) => {
            Checkpoint::AppliedReleaseConfirmed
        }
        RuntimeOutcome::Conflict => return Observation::RequestConflict,
        RuntimeOutcome::Absent => return Observation::NoMatchingReceipt,
        RuntimeOutcome::Unconfirmed => {
            return Observation::Unavailable {
                cause: Cause::ResultUnavailable,
            };
        }
        _ => {
            return Observation::Unavailable {
                cause: Cause::InvalidResponse,
            };
        }
    };
    Observation::Confirmed { checkpoint }
}

pub(super) async fn status_public(
    api: WorkspaceApi,
    workspace: String,
    context: server_api::ServerRequestContext,
    request: Mutation,
) -> ApiResult<Option<Operation>> {
    let context = public_context(&api, &workspace, &context).await?;
    managed_worker_workdir_status(&api, &context, api.config_store.clone(), request).await
}

#[cfg(test)]
#[path = "managed_workdirs_tests.rs"]
mod tests;
