//! The Plugin execution fence spans Worker authority, the exact retained plan,
//! current installation and declarations, and the caller's saved effect.
//! A successful read alone does not authorize later ledger writes or dispatch.

use std::{
    future::Future,
    pin::Pin,
    sync::{Arc, LazyLock},
};

use server_api::{
    PluginHostErrorCode, PluginHostOperation, ServerRuntimeSource,
    authorization::{OperationAuthorizationRequest, PermissionResource},
};
use tokio_postgres::Transaction;

use super::{
    catalog::PostgresCatalog, config_plugins, drive::BoundWorkerPolicyEffect, subject_plugin_read,
    subject_policy, unavailable, workspace_bootstrap,
};
use crate::{
    Error, Result,
    plugin_catalog::{ArtifactManifestCache, permissions::plugin_feature_id},
    plugin_host::{self as policy, AdmittedPluginOperation, failure},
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

impl PostgresCatalog {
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
                    let admitted = admit(tx, &origin, &catalog, selection).await?;
                    effect(tx, admitted).await
                })
            },
        )
        .await
    }
}

async fn admit(
    tx: &Transaction<'_>,
    origin: &BoundWorkerPolicyEffect<'_, '_>,
    catalog: &PostgresCatalog,
    selection: PluginToolAdmission,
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
    let op = require(policy::operation_name(&operation).into())?;
    if plan_id.is_empty() || plan_id.len() > 512 || plan_id.chars().any(char::is_control) {
        return Err(failure(PluginHostErrorCode::InvalidInput));
    }
    let subject = origin.require_validated(&[op]).await?;
    let execution = origin.plugin_identity(subject.as_deref())?;
    // Match Config adoption's lock order: config first, then installation and
    // artifact. Keep the loaded snapshot through binding digest verification.
    let config = workspace_bootstrap::read_config(tx, workspace).await?;
    let plan = subject_plugin_read::lock_plugin_plan(tx, workspace, &plan_id).await?;
    let pin = policy::select_pin(&plan, &execution, &installation_id, &tools, None)?;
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
    if !tools
        .iter()
        .all(|tool| manifest.tools.iter().any(|entry| &entry.name == tool))
    {
        return Err(denied());
    }
    let permissions: Vec<_> = manifest
        .tools
        .iter()
        .filter(|entry| tools.contains(&entry.name))
        .filter_map(|entry| entry.permission.as_ref())
        .collect();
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
    for reference in required {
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
