//! Existing catalog identities and config pins, using the same Plugin settings
//! planner as the SQLite path. No package upload or guest execution here.

use std::collections::BTreeMap;
use std::path::PathBuf;

use manifest::plugin::{self, PluginPackageLimits, PluginSourceKind};
use server_api::PluginArtifact;
use tokio_postgres::Transaction;

use super::unavailable;
use crate::plugin_catalog::{self, PluginCatalogError};
use crate::plugin_settings::{
    self as settings, CONFIG_OWNER, PluginEnablement, ResolvedPluginSettings,
};
use crate::{Error, Result, config_source::EvaluatedConfigCandidate};

async fn artifact_for_enablement(
    tx: &Transaction<'_>,
    workspace: &str,
    enabled: &PluginEnablement,
) -> Result<PluginArtifact> {
    admit_current_artifact(
        tx,
        workspace,
        &enabled.installation_id,
        &enabled.package_digest,
        &enabled.artifact_digest,
        Some(&enabled.expected_last_operation),
    )
    .await
}

pub(super) async fn admit_current_artifact(
    tx: &Transaction<'_>,
    workspace: &str,
    installation_id: &str,
    package_digest: &str,
    artifact_digest: &str,
    expected_operation: Option<&str>,
) -> Result<PluginArtifact> {
    // Lock installation before its artifact so uninstall/operation changes and
    // revocation cannot pass validation and race publication of a config pin.
    let installation = tx
        .query_opt(
            "SELECT uninstalled,last_operation,package_id FROM plugin_installations
         WHERE workspace_id=$1 AND installation_id=$2 FOR SHARE",
            &[&workspace, &installation_id],
        )
        .await
        .map_err(unavailable)?
        .ok_or(PluginCatalogError::NotFound)?;
    let last_operation: String = installation.try_get(1).map_err(unavailable)?;
    let uninstalled = installation.try_get(0).map_err(unavailable)?;
    plugin_catalog::check_installation_epoch(
        uninstalled,
        &last_operation,
        expected_operation.unwrap_or(&last_operation),
    )?;
    let row = tx.query_opt(
        "SELECT metadata_json,revoked,revocation_reason,package_digest,artifact_size,version
         FROM plugin_artifacts WHERE workspace_id=$1 AND installation_id=$2 AND artifact_digest=$3 FOR SHARE",
        &[&workspace,&installation_id,&artifact_digest],
    ).await.map_err(unavailable)?.ok_or(PluginCatalogError::NotFound)?;
    let artifact = plugin_catalog::decode_catalog_artifact(
        row.try_get(0).map_err(unavailable)?,
        row.try_get(1).map_err(unavailable)?,
        row.try_get(2).map_err(unavailable)?,
    )?;
    if artifact.artifact_digest != artifact_digest
        || artifact.package_id != installation.try_get::<_, &str>(2).map_err(unavailable)?
        || artifact.package_digest != row.try_get::<_, &str>(3).map_err(unavailable)?
        || i64::from(artifact.artifact_size) != row.try_get::<_, i64>(4).map_err(unavailable)?
        || artifact.version != row.try_get::<_, &str>(5).map_err(unavailable)?
    {
        return Err(PluginCatalogError::Unavailable.into());
    }
    plugin_catalog::check_artifact_admission(artifact, package_digest)
}

pub(super) async fn evaluate_candidate(
    tx: &Transaction<'_>,
    workspace: &str,
    artifact_root: Option<PathBuf>,
    mut candidate: EvaluatedConfigCandidate,
) -> Result<(EvaluatedConfigCandidate, ResolvedPluginSettings)> {
    let bundle = candidate.contract.schema_bundle.clone();
    let snapshot = candidate.snapshot.clone();
    let bootstrap =
        tokio::task::spawn_blocking(move || settings::prepare_catalog_config(&snapshot, bundle))
            .await
            .map_err(|_| Error::DbExecutorUnavailable)??;
    let mut artifacts = BTreeMap::new();
    for enabled in bootstrap.settings.enabled.values() {
        let artifact = artifact_for_enablement(tx, workspace, enabled).await?;
        artifacts.insert(enabled.installation_id.clone(), artifact);
    }
    tokio::task::spawn_blocking(move || {
        if !artifacts.is_empty() {
            // Use the existing artifact placement and package codec. Joining
            // metadata is not evidence that the admitted bytes match it.
            let root = artifact_root.ok_or(PluginCatalogError::Unavailable)?;
            let limits = PluginPackageLimits::default();
            for artifact in artifacts.values() {
                let bytes = plugin_catalog::read_blob(
                    &root,
                    &artifact.artifact_digest,
                    u64::from(artifact.artifact_size),
                )?;
                let package =
                    plugin::read_plugin_package_bytes(&bytes, PluginSourceKind::Explicit, &limits)
                        .map_err(|_| PluginCatalogError::Invalid)?;
                let canonical = plugin::pack_plugin_package(&package, &limits)
                    .map_err(|_| PluginCatalogError::Invalid)?;
                if plugin_catalog::artifact_metadata(&package, &canonical)? != *artifact {
                    return Err(PluginCatalogError::Unavailable.into());
                }
            }
        }
        let (contract, evaluation, resolved) =
            settings::finish_catalog_config(&candidate.snapshot, bootstrap, |enabled| {
                artifacts
                    .remove(&enabled.installation_id)
                    .ok_or_else(|| PluginCatalogError::Unavailable.into())
            })?;
        candidate.contract = contract;
        candidate.evaluation = evaluation;
        Ok((candidate, resolved))
    })
    .await
    .map_err(|_| Error::DbExecutorUnavailable)?
}

/// Same owner-scoped config references as the declaration reader. The caller
/// holds the configuration writer and all selected catalog row locks.
pub(super) async fn sync_references(
    tx: &Transaction<'_>,
    workspace: &str,
    resolved: &ResolvedPluginSettings,
) -> Result<()> {
    tx.execute(
        "DELETE FROM plugin_references WHERE workspace_id=$1 AND kind='config' AND owner=$2",
        &[&workspace, &CONFIG_OWNER],
    )
    .await
    .map_err(unavailable)?;
    for enabled in resolved.settings.enabled.values() {
        tx.execute("INSERT INTO plugin_references(workspace_id,kind,owner,installation_id,artifact_digest) VALUES($1,'config',$2,$3,$4)",
            &[&workspace,&CONFIG_OWNER,&enabled.installation_id,&enabled.artifact_digest]).await.map_err(unavailable)?;
    }
    Ok(())
}
