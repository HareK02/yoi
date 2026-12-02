//! Target-Worker management over canonical Worker authority and Runtime receipts.
//!
//! The safe live-use reservation is deliberately a required Host seam. Existing
//! self-detach closes command sessions, and Runtime attachment-set replacement
//! revokes routes without reserving command/descendant use. Neither is a safe
//! implementation of management admission. There is no permissive fallback.
use super::*;
use crate::store::managed_workdirs::{ManagedWorkdirOperationRecord, ManagedWorkdirOperationStore};
use runtime_api::{
    WorkerWorkdirAttachmentsOperationOutcome as RuntimeOutcome,
    WorkerWorkdirAttachmentsOperationReceipt as RuntimeReceipt,
    WorkerWorkdirAttachmentsOperationRequest as RuntimeRequest,
};
use server_api::worker_workdirs::{
    ManagedWorkerWorkdirConnection as Connection, ManagedWorkerWorkdirInspectRequest as Inspect,
    ManagedWorkerWorkdirInspection as Inspection, ManagedWorkerWorkdirMutationRequest as Mutation,
    ManagedWorkerWorkdirOperation as Operation,
    ManagedWorkerWorkdirOperationState as OperationState,
};

/// A resource-use fence, not an ACL or a promise inferred from Worker state.
///
/// The Host adapter must reserve all actual routed/session/command/Internal
/// SubWorker use affected by this change, draining or rejecting busy use without
/// force-closing commands. It must also fence canonical link writers and new use
/// across Runtime uncertainty (including restart), using existing resource owners.
/// Do not implement this with an Idle check or an unfinished-Ticket check.
#[async_trait::async_trait]
pub(crate) trait ReservedManagedWorkdirChange: Send + Sync {
    fn runtime_request(&self) -> &RuntimeRequest;

    /// After the canonical link/checkpoint transaction, release only this exact
    /// admitted route. A lost acknowledgement leaves the durable Settling owner
    /// for exact recovery; never reapply or roll back the committed connection.
    async fn settle(
        &self,
        receipt: &RuntimeReceipt,
        connection: Option<&Connection>,
    ) -> ApiResult<()>;
}

/// Required integration seam for resource owners not exposed by RuntimeRegistry.
/// No implementation is installed by this module. In particular, a generic
/// session-close callback must not be used as a reservation implementation.
#[async_trait::async_trait]
pub(crate) trait ManagedWorkdirChangeHost: Send + Sync {
    /// Called while holding the target's existing Backend session lock and
    /// canonical control-grant admission. Recheck the authenticated context,
    /// current Subject management continuation, target grant/delegation/provider
    /// ceilings, Ticket resource targets and exact connection observation here.
    /// Scope/cwd and inherited/provider deny rules must survive on use/Restore;
    /// this operation cannot replace them with root/unrestricted environment.
    ///
    /// For a new request, return a Runtime generation CAS request using child_id.
    /// For reconciliation, reserve the *saved* child request unchanged. A saved
    /// receipt may be historical; do not overwrite a newer connection lifetime.
    async fn reserve(
        &self,
        api: &WorkspaceApi,
        context: &WorkerOperationContext,
        request: &Mutation,
        child_id: &str,
        saved: Option<&ManagedWorkdirOperationRecord>,
    ) -> ApiResult<Box<dyn ReservedManagedWorkdirChange>>;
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

fn child_operation_id(workspace: &str, source: &str, operation: &str) -> String {
    let bytes = serde_json::to_vec(&(workspace, source, operation)).expect("string tuple");
    let digest = Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    format!("managed-workdir:{digest}")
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
    let session_guard = Arc::new(
        current_worker_session_lock(api, &identity)
            .lock_owned()
            .await,
    );
    recheck_control(api, context, &identity, "observe").await?;
    let stage = api.clone();
    let alias = request.alias.clone();
    let held = session_guard.clone();
    let (connection, effective) = api
        .store
        .db_executor()
        .run(move || -> ApiResult<_> {
            let _held = held;
            let link = stage
                .store
                .list_worker_workdir_links(stage.workspace_id(), &identity)?
                .into_iter()
                .find(|link| link.unlinked_at.is_none() && link.alias == alias);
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

enum RuntimeEvidence {
    Receipt(RuntimeReceipt),
    Rejected(crate::hosts::RuntimeOperationResponse),
    Unconfirmed,
}

fn dispatch_evidence(
    response: crate::hosts::RuntimeAttachmentOperationResponse,
) -> RuntimeEvidence {
    use crate::hosts::RuntimeOperationStatus;
    match (response.response.status, response.receipt) {
        (RuntimeOperationStatus::Accepted, Some(receipt)) => RuntimeEvidence::Receipt(receipt),
        (RuntimeOperationStatus::Rejected | RuntimeOperationStatus::Unsupported, None) => {
            RuntimeEvidence::Rejected(response.response)
        }
        _ => RuntimeEvidence::Unconfirmed,
    }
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

fn connection_matches(request: &Mutation, result: &Option<Connection>) -> bool {
    match (&request.desired, result) {
        (None, None) => true,
        (Some(desired), Some(result)) => {
            !result.connection_id.trim().is_empty()
                && result.working_directory_id == desired.working_directory_id
                && result.capabilities == desired.capabilities
                && request.expected_connection.as_ref().is_none_or(|expected| {
                    (expected.working_directory_id == desired.working_directory_id
                        && expected.capabilities == desired.capabilities)
                        || expected.connection_id != result.connection_id
                })
        }
        _ => false,
    }
}

/// The caller supplies the required safe Host adapter. There is intentionally no
/// convenience overload falling back to self-attach/detach or force-close.
/// Exact retries only observe the saved Runtime child; they never resend it.
pub(crate) async fn mutate_managed_worker_workdir(
    api: WorkspaceApi,
    context: WorkerOperationContext,
    journal: Arc<dyn ManagedWorkdirOperationStore>,
    host: Arc<dyn ManagedWorkdirChangeHost>,
    request: Mutation,
) -> ApiResult<Operation> {
    validate_request(&request)?;
    // An accepted execution retains admission/session/use guards even if the HTTP
    // waiter disconnects. Task cancellation is not an abort or compensation API.
    tokio::spawn(async move {
        let worker = target(&api, &request).await?;
        let authorization = Arc::new(
            worker
                .authorize_operation(&context, "workdir_connections")
                .await?,
        );
        let session_guard = Arc::new(
            current_worker_session_lock(&api, worker.identity())
                .lock_owned()
                .await,
        );
        let source = management_source_namespace(&api, &context).await?;
        let existing = lookup(&api, journal.clone(), source.clone(), request.clone()).await?;
        if let Some(record) = &existing {
            if matches!(
                record.operation.state,
                OperationState::Applied { .. } | OperationState::Failed { .. }
            ) {
                return Ok(record.operation.clone());
            }
        }
        let child_id = child_operation_id(api.workspace_id(), &source, &request.operation_id);
        let reservation: Arc<dyn ReservedManagedWorkdirChange> = Arc::from(
            host.reserve(&api, &context, &request, &child_id, existing.as_ref())
                .await?,
        );
        recheck_control(&api, &context, worker.identity(), "workdir_connections").await?;
        if existing.is_none() {
            let stage = api.clone();
            let desired_request = request.clone();
            let identity = worker.identity().clone();
            api.store
                .db_executor()
                .run(move || -> ApiResult<()> {
                    let links = stage
                        .store
                        .list_worker_workdir_links(stage.workspace_id(), &identity)?;
                    check_expected_connection(
                        &desired_request,
                        links.iter().find(|link| {
                            link.unlinked_at.is_none() && link.alias == desired_request.alias
                        }),
                    )?;
                    if let Some(desired) = &desired_request.desired {
                        let registry = stage
                            .store
                            .get_workdir_registry(
                                stage.workspace_id(),
                                &desired.working_directory_id,
                            )?
                            .ok_or_else(|| {
                                Error::WorkdirAttachmentConflict(
                                    "desired Workdir is not registered".into(),
                                )
                            })?;
                        if registry.materialization_status != "present" {
                            return Err(Error::WorkdirAttachmentConflict(
                                "desired Workdir is not available".into(),
                            )
                            .into());
                        }
                        let ceiling =
                            ticket_target_capabilities_for_workdir(&stage, &identity, &registry)?;
                        // This checks current target/source authority, not old link
                        // capabilities. The Host also checks issued/delegated ceilings.
                        if desired.capabilities.intersection(ceiling) != desired.capabilities {
                            return Err(Error::WorkspacePermissionDenied(
                                "desired capabilities exceed current Workdir resource ceilings"
                                    .into(),
                            )
                            .into());
                        }
                    }
                    Ok(())
                })
                .await?;
        }
        let child = reservation.runtime_request().clone();
        validate_child(&request, &child_id, &child)?;
        let (mut record, fresh) = if let Some(record) = existing {
            if record.runtime_request != child {
                return Err(Error::WorkdirAttachmentConflict(
                    "saved Runtime request changed during reconciliation".into(),
                )
                .into());
            }
            (record, false)
        } else {
            let record = ManagedWorkdirOperationRecord {
                operation: Operation {
                    workspace_id: api.workspace_id().to_owned(),
                    request: request.clone(),
                    state: OperationState::Accepted,
                },
                source_namespace: source,
                runtime_request: child.clone(),
            };
            let saved = record.clone();
            let store = journal.clone();
            let fresh = api
                .store
                .db_executor()
                .run(move || store.accept_managed_workdir_operation(&saved))
                .await?;
            if !fresh {
                // Another process accepted it. Reread rather than treating our
                // freshly generated plan/connection ID as that process's owner.
                return Ok(lookup(
                    &api,
                    journal.clone(),
                    record.source_namespace.clone(),
                    request.clone(),
                )
                .await?
                .ok_or_else(|| Error::Store("accepted managed operation disappeared".into()))?
                .operation);
            }
            (record, true)
        };
        if fresh {
            let saved = record.clone();
            let store = journal.clone();
            record = api
                .store
                .db_executor()
                .run(move || {
                    store.compare_replace_managed_workdir_operation(
                        &saved,
                        OperationState::Unknown {
                            reason: "runtime_dispatch_not_yet_confirmed".into(),
                        },
                    )
                })
                .await?;
        }
        let stage = api.clone();
        let identity = worker.identity().clone();
        let runtime_child = child.clone();
        let resource_fence = reservation.clone();
        let admitted = authorization.clone();
        let held = session_guard.clone();
        let runtime_receipt = api
            .host_executors
            .host()?
            .run(move || -> Result<RuntimeEvidence> {
                let _held = held;
                let _resource_fence = resource_fence;
                let _admitted = admitted;
                if fresh {
                    let result = stage
                        .runtime
                        .apply_reserved_worker_workdir_change(&identity, runtime_child)
                        .map_err(RuntimeRegistryError::into_error)?;
                    Ok(dispatch_evidence(result))
                } else {
                    let observed = stage
                        .runtime
                        .observe_worker_workdir_attachments_operation(&identity, runtime_child)
                        .map_err(RuntimeRegistryError::into_error)?;
                    Ok(observed
                        .observation
                        .map(|observation| match observation.result {
                            RuntimeOutcome::Receipt { receipt } => {
                                RuntimeEvidence::Receipt(receipt)
                            }
                            RuntimeOutcome::Absent
                            | RuntimeOutcome::Conflict
                            | RuntimeOutcome::Unconfirmed => RuntimeEvidence::Unconfirmed,
                        })
                        .unwrap_or(RuntimeEvidence::Unconfirmed))
                }
            })
            .await;
        let receipt = match runtime_receipt {
            Ok(RuntimeEvidence::Receipt(receipt))
                if valid_receipt(worker.identity(), &child, &receipt) =>
            {
                receipt
            }
            Ok(RuntimeEvidence::Rejected(response)) if fresh => {
                let saved = record.clone();
                let store = journal.clone();
                return Ok(api
                    .store
                    .db_executor()
                    .run(move || store.reject_managed_workdir_operation(&saved, &response))
                    .await?
                    .operation);
            }
            _ => return Ok(record.operation), // Unknown/Accepted is not Failed.
        };
        // An Accepted row found after a crash is reconciled without dispatch. A
        // receipt can settle it, but absence still cannot authorize a send.
        if matches!(record.operation.state, OperationState::Accepted) {
            let saved = record.clone();
            let store = journal.clone();
            record = api
                .store
                .db_executor()
                .run(move || {
                    store.compare_replace_managed_workdir_operation(
                        &saved,
                        OperationState::Unknown {
                            reason: "runtime_receipt_observed".into(),
                        },
                    )
                })
                .await?;
        }
        if recheck_control(&api, &context, worker.identity(), "workdir_connections")
            .await
            .is_err()
        {
            return Ok(record.operation);
        }
        let store = journal.clone();
        let saved = record.clone();
        let routed_worker = worker.identity().clone();
        let runtime_proof = receipt.clone();
        let committed_at = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
        let committed = match api
            .store
            .db_executor()
            .run(move || {
                store.commit_managed_workdir_operation(
                    &saved,
                    &routed_worker,
                    &runtime_proof,
                    &committed_at,
                )
            })
            .await
        {
            Ok(committed) => committed,
            // The link commit may itself be uncertain. Do not release the route
            // or infer rejection; exact replay reads the atomic checkpoint.
            Err(_) => return Ok(record.operation),
        };
        let connection = match &committed.operation.state {
            OperationState::Applied { .. } => return Ok(committed.operation),
            OperationState::Settling { connection } if connection_matches(&request, connection) => {
                connection.clone()
            }
            _ => return Ok(record.operation),
        };
        if recheck_control(&api, &context, worker.identity(), "workdir_connections")
            .await
            .is_err()
            || reservation
                .settle(&receipt, connection.as_ref())
                .await
                .is_err()
        {
            return Ok(committed.operation);
        }
        let store = journal.clone();
        let settled = api
            .store
            .db_executor()
            .run(move || {
                store.compare_replace_managed_workdir_operation(
                    &committed,
                    OperationState::Applied { connection },
                )
            })
            .await?;
        Ok(settled.operation)
    })
    .await
    .map_err(|error| Error::Store(format!("managed Workdir task outcome unknown: {error}")))?
}

#[cfg(test)]
#[path = "managed_workdirs_tests.rs"]
mod tests;
