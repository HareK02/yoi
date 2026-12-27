//! The Plugin execution fence spans Worker authority, the exact retained plan,
//! current installation and declarations, and the caller's saved effect.
//! A successful read alone does not authorize later ledger writes or dispatch.

use std::{
    future::Future,
    pin::Pin,
    sync::{Arc, LazyLock},
};

use server_api::{
    PluginConsumer, PluginHostErrorCode, PluginHostOperation, PluginServiceLease,
    PluginServiceRequest, PluginServiceResponse, PluginTicketAccess, PluginTicketEventType,
    ServerRuntimeSource,
    authorization::{OperationAuthorizationRequest, PermissionResource},
};
use tokio_postgres::Transaction;

use super::{
    catalog::PostgresCatalog,
    config_plugins,
    drive::BoundWorkerPolicyEffect,
    plugin_service, subject_plugin_read, subject_policy,
    ticket_store::{AmbiguousReference, resolve_ticket_id},
    unavailable, workspace_bootstrap,
};
use crate::{
    Error, Result,
    plugin_catalog::{ArtifactManifestCache, permissions::plugin_feature_id},
    plugin_host::{self as policy, AdmittedPluginOperation, failure},
    plugin_receipt::{InvocationRecord, postgres::InvocationLedger},
};

static MANIFESTS: LazyLock<ArtifactManifestCache> = LazyLock::new(ArtifactManifestCache::default);

fn denied() -> Error {
    failure(PluginHostErrorCode::Denied)
}

#[derive(Clone)]
pub(crate) struct PluginToolAdmission {
    pub(crate) plan_id: String,
    pub(crate) installation_id: String,
    pub(crate) tools: Vec<String>,
    pub(crate) operation: PluginHostOperation,
}

enum ServiceSelection {
    Named {
        plan_id: String,
        installation_id: String,
        service_name: String,
    },
    Retained(String),
}

impl PostgresCatalog {
    pub(crate) fn plugin_secret_data_root(&self) -> Result<&std::path::Path> {
        let placement = self
            .native_subjects
            .as_ref()
            .ok_or(Error::DbExecutorUnavailable)?;
        placement.host_placement().verify_directories()?;
        Ok(placement.host_data_root())
    }

    pub(crate) async fn plugin_runtime_endpoints(&self) -> Result<Vec<String>> {
        self.pool()
            .transact(async |tx| {
                // Include every Workspace and retired bindings, matching the
                // SQLite denylist. Registration after startup must not be missed.
                tx.query(
                    "SELECT DISTINCT base_url FROM workspace_runtime_bindings",
                    &[],
                )
                .await
                .map_err(unavailable)?
                .into_iter()
                .map(|row| row.try_get(0).map_err(unavailable))
                .collect()
            })
            .await
    }

    /// The return value is available only after the catalog's commit is
    /// acknowledged. The callback owns its effect, but may not call a provider.
    pub(crate) async fn with_plugin_tool_authority<T: Send + 'static>(
        self: &Arc<Self>,
        workspace: String,
        source: ServerRuntimeSource,
        selection: PluginToolAdmission,
        preparing: bool,
        effect: impl for<'a, 'client> FnOnce(
            &'a Transaction<'client>,
            AdmittedPluginOperation,
        )
            -> Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>
        + Send
        + 'static,
    ) -> Result<T> {
        let catalog = self.clone();
        self.with_worker_policy_effect_for(
            workspace,
            source,
            true,
            preparing,
            denied,
            move |tx, origin| {
                Box::pin(async move {
                    let origin = origin.bind(tx, denied).await?;
                    let admitted = admit(tx, &origin, &catalog, selection, false, None).await?;
                    effect(tx, admitted).await
                })
            },
        )
        .await
    }
    /// Ticket Data must authorize the resolved object inside the same Worker
    /// and invocation fence, including when the operation only replays a receipt.
    pub(crate) async fn with_plugin_ticket_invocation_authority<T: Send + 'static>(
        self: &Arc<Self>,
        workspace: String,
        source: ServerRuntimeSource,
        invocation_id: String,
        service_lease: Option<PluginServiceLease>,
        ticket: (String, PluginTicketAccess),
        effect: impl for<'a, 'client> FnOnce(
            &'a Transaction<'client>,
            InvocationRecord,
            AdmittedPluginOperation,
            String,
        )
            -> Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>
        + Send
        + 'static,
    ) -> Result<T> {
        self.with_bound_plugin_invocation(
            workspace,
            source,
            invocation_id,
            service_lease,
            PluginHostOperation::Admit,
            false,
            Some(ticket),
            move |tx, record, admitted, ticket_id| {
                Box::pin(async move {
                    effect(tx, record, admitted, ticket_id.ok_or_else(denied)?).await
                })
            },
        )
        .await
    }

    pub(crate) async fn acquire_plugin_service(
        self: &Arc<Self>,
        workspace: String,
        source: ServerRuntimeSource,
        plan_id: String,
        installation_id: String,
        service_name: String,
    ) -> Result<PluginServiceLease> {
        self.with_plugin_service_authority(
            workspace,
            source,
            ServiceSelection::Named {
                plan_id,
                installation_id,
                service_name,
            },
            PluginHostOperation::Admit,
            false,
            |tx, _origin, admitted, name, subscriptions| {
                Box::pin(async move {
                    // Only the opaque lease is returned. Neither current nor queued
                    // Ticket evidence is part of Acquire, including on archive restore.
                    plugin_service::acquire(tx, &admitted, &name, &subscriptions).await
                })
            },
        )
        .await
    }

    pub(crate) async fn check_plugin_service_lifecycle(
        self: &Arc<Self>,
        workspace: String,
        source: ServerRuntimeSource,
        plan_id: String,
        installation_id: String,
        service_name: String,
        operation: PluginHostOperation,
    ) -> Result<()> {
        self.with_plugin_service_authority(
            workspace,
            source,
            ServiceSelection::Named {
                plan_id,
                installation_id,
                service_name,
            },
            operation,
            true,
            |_, _, _, _, _| Box::pin(async { Ok(()) }),
        )
        .await
    }

    pub(crate) async fn worker_plugin_service_diagnostics(
        self: &Arc<Self>,
        workspace: String,
        source: ServerRuntimeSource,
        id: String,
    ) -> Result<server_api::PluginServiceDiagnostics> {
        self.with_plugin_service_authority(
            workspace,
            source,
            ServiceSelection::Retained(id.clone()),
            PluginHostOperation::Admit,
            false,
            move |tx, _, admitted, name, kinds| {
                Box::pin(async move {
                    plugin_service::worker_diagnostics(tx, &admitted, &name, &kinds, &id).await
                })
            },
        )
        .await
    }

    pub(crate) async fn run_plugin_service_delivery(
        self: &Arc<Self>,
        workspace: String,
        source: ServerRuntimeSource,
        request: PluginServiceRequest,
    ) -> Result<PluginServiceResponse> {
        let lease = match &request {
            PluginServiceRequest::Poll { lease } | PluginServiceRequest::Complete { lease, .. } => {
                lease.clone()
            }
            _ => return Err(failure(PluginHostErrorCode::Unsupported)),
        };
        self.with_plugin_service_authority(
            workspace,
            source,
            ServiceSelection::Retained(lease.consumer_id),
            PluginHostOperation::Admit,
            false,
            move |tx, origin, admitted, name, kinds| {
                Box::pin(async move {
                    match request {
                        PluginServiceRequest::Poll { lease } => {
                            plugin_service::poll(&origin, &admitted, &name, &kinds, &lease).await
                        }
                        PluginServiceRequest::Complete {
                            lease,
                            event_id,
                            result,
                            failure,
                        } => {
                            plugin_service::complete(
                                tx,
                                &admitted,
                                &name,
                                &kinds,
                                &lease,
                                &event_id,
                                result,
                                failure.as_ref(),
                            )
                            .await?;
                            Ok(Some(PluginServiceResponse::Completed))
                        }
                        _ => unreachable!("delivery request selected above"),
                    }
                })
            },
        )
        .await?
        .ok_or_else(|| failure(PluginHostErrorCode::Conflict))
    }

    /// Bind current execution authority before touching consumer state. Leased
    /// selection is only a lookup; delivery must still fence the live row.
    async fn with_plugin_service_authority<T: Send + 'static>(
        self: &Arc<Self>,
        workspace: String,
        source: ServerRuntimeSource,
        service: ServiceSelection,
        operation: PluginHostOperation,
        preparing: bool,
        effect: impl for<'a, 'client> FnOnce(
            &'a Transaction<'client>,
            BoundWorkerPolicyEffect<'a, 'client>,
            AdmittedPluginOperation,
            String,
            Vec<PluginTicketEventType>,
        )
            -> Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>
        + Send
        + 'static,
    ) -> Result<T> {
        let catalog = self.clone();
        self.with_worker_policy_effect_for(
            workspace,
            source,
            true,
            preparing,
            denied,
            move |tx, origin| {
                Box::pin(async move {
                    let origin = origin.bind(tx, denied).await?;
                    let (plan_id, installation_id, service_name) = match service {
                        ServiceSelection::Named {
                            plan_id,
                            installation_id,
                            service_name,
                        } => (plan_id, installation_id, service_name),
                        ServiceSelection::Retained(id) => {
                            plugin_service::selection(&origin, &id).await?
                        }
                    };
                    let selection = PluginToolAdmission {
                        plan_id,
                        installation_id,
                        tools: Vec::new(),
                        operation,
                    };
                    let admitted =
                        admit(tx, &origin, &catalog, selection, false, Some(&service_name)).await?;
                    let subscriptions = service_subscriptions(&admitted, &service_name)?;
                    effect(tx, origin, admitted, service_name, subscriptions).await
                })
            },
        )
        .await
    }

    /// Resolve the consumer from the canonical ledger. Neither a caller-provided
    /// Tool name nor an invocation ID alone carries execution authority.
    pub(crate) async fn with_plugin_invocation_authority<T: Send + 'static>(
        self: &Arc<Self>,
        workspace: String,
        source: ServerRuntimeSource,
        invocation_id: String,
        service_lease: Option<PluginServiceLease>,
        operation: PluginHostOperation,
        require_publish: bool,
        effect: impl for<'a, 'client> FnOnce(
            &'a Transaction<'client>,
            InvocationRecord,
            AdmittedPluginOperation,
        )
            -> Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>
        + Send
        + 'static,
    ) -> Result<T> {
        self.with_bound_plugin_invocation(
            workspace,
            source,
            invocation_id,
            service_lease,
            operation,
            require_publish,
            None,
            move |tx, record, admitted, _| effect(tx, record, admitted),
        )
        .await
    }

    async fn with_bound_plugin_invocation<T: Send + 'static>(
        self: &Arc<Self>,
        workspace: String,
        source: ServerRuntimeSource,
        invocation_id: String,
        service_lease: Option<PluginServiceLease>,
        operation: PluginHostOperation,
        require_publish: bool,
        ticket: Option<(String, PluginTicketAccess)>,
        effect: impl for<'a, 'client> FnOnce(
            &'a Transaction<'client>,
            InvocationRecord,
            AdmittedPluginOperation,
            Option<String>,
        )
            -> Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>
        + Send
        + 'static,
    ) -> Result<T> {
        let catalog = self.clone();
        self.with_worker_policy_effect_for(
            workspace,
            source,
            true,
            false,
            denied,
            move |tx, origin| {
                Box::pin(async move {
                    let origin = origin.bind(tx, denied).await?;
                    if let Some(lease) = service_lease {
                        let (plan_id, installation_id, name) =
                            plugin_service::selection(&origin, &lease.consumer_id).await?;
                        let selection = PluginToolAdmission {
                            plan_id,
                            installation_id,
                            tools: vec![],
                            operation,
                        };
                        let admitted = admit(
                            tx,
                            &origin,
                            &catalog,
                            selection,
                            require_publish,
                            Some(&name),
                        )
                        .await?;
                        let kinds = service_subscriptions(&admitted, &name)?;
                        // Poll locks the Ticket before the consumer and ledger.
                        // A Data effect must not invert that order.
                        let ticket_id = match &ticket {
                            Some((selector, access)) => {
                                Some(authorize_ticket(tx, &origin, selector, *access).await?)
                            }
                            None => None,
                        };
                        let record = plugin_service::lock_host_invocation(
                            tx,
                            &admitted,
                            &name,
                            &kinds,
                            &lease,
                            &invocation_id,
                        )
                        .await?;
                        return effect(tx, record, admitted, ticket_id).await;
                    }
                    let ledger = InvocationLedger::new(tx).await?;
                    let record = ledger.lookup(origin.workspace(), &invocation_id).await?;
                    let worker = origin.worker();
                    if record.execution.runtime_id != worker.runtime_id
                        || record.execution.worker_id != worker.worker_id
                    {
                        return Err(denied());
                    }
                    let PluginConsumer::ToolCall { tool_name, .. } = &record.consumer else {
                        // Service operations have a distinct retained lease authority.
                        return Err(denied());
                    };
                    let selection = PluginToolAdmission {
                        plan_id: record.plan_id.clone(),
                        installation_id: record.installation_id.clone(),
                        tools: vec![tool_name.clone()],
                        operation,
                    };
                    let admitted =
                        admit(tx, &origin, &catalog, selection, require_publish, None).await?;
                    if record.execution != *admitted.plan.plan.execution() {
                        return Err(denied());
                    }
                    // Lock invocation after Worker, config, pinned artifact and
                    // reference. All ledger/Data effects must use this order.
                    let current = ledger.lock_record(&record).await?;
                    let ticket_id = match &ticket {
                        Some((selector, access)) => {
                            Some(authorize_ticket(tx, &origin, selector, *access).await?)
                        }
                        None => None,
                    };
                    effect(tx, current, admitted, ticket_id).await
                })
            },
        )
        .await
    }
}

async fn authorize_ticket(
    tx: &Transaction<'_>,
    origin: &BoundWorkerPolicyEffect<'_, '_>,
    selector: &str,
    access: PluginTicketAccess,
) -> Result<String> {
    let hidden = || failure(PluginHostErrorCode::NotFound);
    if !crate::plugin_data::valid(selector, 512) {
        return Err(hidden());
    }
    let workspace = origin.workspace();
    let map_missing = |error| match error {
        Error::Ticket(ticket::TicketError::NotFound(_)) => hidden(),
        other => other,
    };
    let ticket_id = resolve_ticket_id(tx, workspace, selector, AmbiguousReference::HideAsNotFound)
        .await
        .map_err(map_missing)?;
    let request = OperationAuthorizationRequest {
        operation: match access {
            PluginTicketAccess::Read => "ticket.read",
            PluginTicketAccess::ExtensionWrite => "ticket.extension.write",
        }
        .into(),
        resource: PermissionResource::Ticket {
            workspace_id: workspace.into(),
            ticket_id: ticket_id.clone(),
        },
    };
    request.validate().map_err(|_| hidden())?;
    origin
        .require_validated(&[request])
        .await
        .map_err(|error| match error {
            Error::WorkspacePermissionDenied(_) => hidden(),
            Error::PluginHost(ref denial) if denial.code == PluginHostErrorCode::Denied => hidden(),
            other => other,
        })?;
    // Editors take a conflicting lock on this row before changing the title,
    // initial post or targets; data operations share the row with one another.
    if tx
        .query_opt(
            "SELECT 1 FROM typed_tickets t JOIN workspaces w USING(workspace_id)
         WHERE t.workspace_id=$1 AND t.ticket_id=$2 AND w.state='active' FOR SHARE OF t,w",
            &[&workspace, &ticket_id],
        )
        .await
        .map_err(unavailable)?
        .is_none()
        || resolve_ticket_id(tx, workspace, selector, AmbiguousReference::HideAsNotFound)
            .await
            .map_err(map_missing)?
            != ticket_id
    {
        return Err(hidden());
    }
    Ok(ticket_id)
}

async fn admit(
    tx: &Transaction<'_>,
    origin: &BoundWorkerPolicyEffect<'_, '_>,
    catalog: &PostgresCatalog,
    selection: PluginToolAdmission,
    require_publish: bool,
    service: Option<&str>,
) -> Result<AdmittedPluginOperation> {
    let PluginToolAdmission {
        plan_id,
        installation_id,
        tools,
        operation,
    } = selection;
    let workspace = origin.workspace();
    let resource = PermissionResource::PluginInstallation {
        workspace_id: workspace.into(),
        installation_id: installation_id.clone(),
    };
    let require = |operation: String| {
        let request = OperationAuthorizationRequest {
            operation,
            resource: resource.clone(),
        };
        request
            .validate()
            .map_err(|_| failure(PluginHostErrorCode::InvalidInput))?;
        Ok::<_, Error>(request)
    };
    let mut operations = vec![require(policy::operation_name(&operation).into())?];
    if require_publish {
        operations.push(require(
            policy::operation_name(&PluginHostOperation::Publish).into(),
        )?);
    }
    if service.is_some() {
        operations.push(require("plugin.service.consume".into())?);
    }
    if plan_id.is_empty() || plan_id.len() > 512 || plan_id.chars().any(char::is_control) {
        return Err(failure(PluginHostErrorCode::InvalidInput));
    }
    let subject = origin.require_validated(&operations).await?;
    let execution = origin.plugin_identity(subject.as_deref())?;
    // Match Config adoption's lock order: config first, then installation and
    // artifact. Keep the loaded snapshot through binding digest verification.
    let config = workspace_bootstrap::read_config(tx, workspace).await?;
    if service.is_some() {
        // A retained plan may still be readable after it stops being the
        // Worker's selected plan. Do not admit or replay under it.
        tx.query_opt(
            "SELECT 1 FROM worker_plugin_launches
             WHERE (workspace_id,runtime_id,worker_id,plan_id)=($1,$2,$3,$4) FOR SHARE",
            &[
                &workspace,
                &execution.runtime_id,
                &execution.worker_id,
                &plan_id,
            ],
        )
        .await
        .map_err(unavailable)?
        .ok_or_else(denied)?;
    }
    let plan = subject_plugin_read::lock_plugin_plan(tx, workspace, &plan_id).await?;
    let pin = policy::select_pin(&plan, &execution, &installation_id, &tools, service)?;
    let reference_kind = policy::retained_reference_kind(&plan)?;
    let artifact = config_plugins::admit_current_artifact(
        tx,
        workspace,
        &installation_id,
        pin.package_digest(),
        pin.artifact_digest(),
        None,
    )
    .await?;
    if !pin.matches_artifact(&artifact)?
        || tx
            .query_opt(
                "SELECT 1 FROM plugin_references WHERE workspace_id=$1 AND kind=$2 AND owner=$3
         AND installation_id=$4 AND artifact_digest=$5 FOR SHARE",
                &[
                    &workspace,
                    &reference_kind,
                    &plan_id,
                    &installation_id,
                    &pin.artifact_digest(),
                ],
            )
            .await
            .map_err(unavailable)?
            .is_none()
    {
        return Err(denied());
    }
    let placement = catalog
        .native_subjects
        .as_ref()
        .ok_or(Error::DbExecutorUnavailable)?;
    placement.host_placement().verify_directories()?;
    let root = placement.plugin_artifact_root();
    crate::workspace_drive_host::reject_symlink_ancestors(&root.join("blobs"))?;
    let digest = artifact.artifact_digest.clone();
    let size = u64::from(artifact.artifact_size);
    let manifest = tokio::task::spawn_blocking(move || MANIFESTS.read(&root, &digest, size))
        .await
        .map_err(|_| Error::DbExecutorUnavailable)??;
    // A plan pins the catalog projection, but permissions are loaded from
    // verified bytes. Missing manifest entries must not become unkeyed tools.
    let permissions: Vec<_> = if let Some(name) = service {
        let mut entries = manifest.services.iter().filter(|entry| entry.name == name);
        let entry = entries.next().ok_or_else(denied)?;
        if entries.next().is_some() {
            return Err(denied());
        }
        let metadata = artifact
            .services
            .iter()
            .find(|entry| entry.name == name)
            .ok_or_else(denied)?;
        // Service subscriptions come from the verified Artifact, not the caller
        // or a retained consumer. Catalog metadata must agree with those bytes.
        let verified = serde_json::to_value(&entry.subscriptions).map_err(|_| denied())?;
        let projected = serde_json::to_value(&metadata.subscriptions).map_err(|_| denied())?;
        if verified != projected {
            return Err(denied());
        }
        entry.permission.iter().collect()
    } else {
        if !tools
            .iter()
            .all(|tool| manifest.tools.iter().any(|entry| &entry.name == tool))
        {
            return Err(denied());
        }
        manifest
            .tools
            .iter()
            .filter(|entry| tools.contains(&entry.name))
            .filter_map(|entry| entry.permission.as_ref())
            .collect()
    };
    if !permissions.is_empty() {
        // The package identifies an entry key but never issues that key. An
        // obsolete declaration cannot be used merely because its plan survives.
        let registry = subject_policy::permission_registry(tx, placement, workspace).await?;
        let feature = plugin_feature_id(&installation_id, pin.artifact_digest())?;
        let mut requests = Vec::new();
        for key in permissions {
            if registry
                .namespace_handle(&feature, &key.namespace())
                .is_none()
            {
                return Err(denied());
            }
            requests.push(require(key.to_string())?);
        }
        origin.require_plugin_entries(&requests, &registry).await?;
    }
    let (required, selected) = policy::binding_requirements(&pin, &operation)?;
    let publication_bindings = if require_publish {
        policy::binding_requirements(&pin, &PluginHostOperation::Publish)?.0
    } else {
        &[]
    };
    for reference in required.iter().chain(publication_bindings) {
        policy::binding_from_state(config.clone(), reference)?;
    }
    let binding = selected
        .map(|reference| policy::binding_from_state(config, reference))
        .transpose()?;
    Ok(AdmittedPluginOperation {
        plan,
        pin,
        binding,
        data_collections: artifact.data_collections,
        services: artifact.services,
    })
}

fn service_subscriptions(
    admitted: &AdmittedPluginOperation,
    name: &str,
) -> Result<Vec<PluginTicketEventType>> {
    admitted
        .services
        .iter()
        .find(|entry| entry.name == name)
        .ok_or_else(denied)?
        .subscriptions
        .iter()
        .map(|kind| match kind.as_str() {
            "ticket_changed" => Ok(PluginTicketEventType::Changed),
            "ticket_deleted" => Ok(PluginTicketEventType::Deleted),
            _ => Err(denied()),
        })
        .collect()
}
