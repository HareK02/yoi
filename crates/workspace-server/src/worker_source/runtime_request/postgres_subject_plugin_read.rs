//! Read-only Plugin inputs to Subject authority. Neither a saved execution plan
//! nor package metadata substitutes for current owner-adopted declarations.

use std::{path::Path, sync::LazyLock};

use tokio_postgres::Transaction;

use super::unavailable;
use crate::{
    Error, Result,
    plugin_catalog::{
        ArtifactManifestCache, PluginCatalogError,
        permissions::{AdoptedPluginPermissionDeclarations, read_adopted_permission_declarations},
    },
    plugin_plan::{StoredPluginPlan, decode_stored_plugin_plan},
};

static MANIFEST_CACHE: LazyLock<ArtifactManifestCache> =
    LazyLock::new(ArtifactManifestCache::default);

/// Read the same config-selected live artifacts as SQLite, then verify the
/// bytes using the shared loader. Reconcile the returned projection into the
/// registry before evaluating permissions; a read/verification error denies
/// the current operation, rather than reusing an earlier projection.
pub(crate) async fn read_permission_declarations(
    tx: &impl tokio_postgres::GenericClient,
    artifact_root: &Path,
    workspace: &str,
) -> Result<AdoptedPluginPermissionDeclarations> {
    let rows = tx
        .query(
            "SELECT r.installation_id,r.artifact_digest,a.artifact_size
             FROM plugin_references r JOIN plugin_installations i USING(workspace_id,installation_id)
             JOIN plugin_artifacts a USING(workspace_id,installation_id,artifact_digest)
             WHERE r.workspace_id=$1 AND r.kind='config' AND r.owner='workspace-config'
             AND NOT i.uninstalled AND NOT a.revoked
             ORDER BY r.installation_id COLLATE \"C\",r.artifact_digest COLLATE \"C\"",
            &[&workspace],
        )
        .await
        .map_err(unavailable)?;
    let selected = rows
        .into_iter()
        .map(|row| {
            let size: i64 = row.try_get(2).map_err(unavailable)?;
            Ok((
                row.try_get::<_, String>(0).map_err(unavailable)?,
                row.try_get::<_, String>(1).map_err(unavailable)?,
                u64::try_from(size)
                    .map_err(|_| Error::PluginCatalog(PluginCatalogError::Invalid))?,
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    let root = artifact_root.to_owned();
    let workspace = workspace.to_owned();
    tokio::task::spawn_blocking(move || {
        read_adopted_permission_declarations(&MANIFEST_CACHE, &root, &workspace, selected)
    })
    .await
    .map_err(|_| Error::PluginCatalog(PluginCatalogError::Unavailable))?
}

/// Read a plan by exact saved identity, without consulting live configuration.
/// Released plans remain readable; reading never restores or admits them.
pub(crate) async fn load_plugin_plan(
    tx: &Transaction<'_>,
    workspace: &str,
    plan_id: &str,
) -> Result<StoredPluginPlan> {
    let row = tx
        .query_opt(
            "SELECT fingerprint,plan_json,pin_state FROM plugin_execution_plans
             WHERE workspace_id=$1 AND plan_id=$2",
            &[&workspace, &plan_id],
        )
        .await
        .map_err(unavailable)?;
    let row = row
        .map(|r| Ok((r.try_get(0)?, r.try_get(1)?, r.try_get(2)?)))
        .transpose()
        .map_err(unavailable)?;
    decode_stored_plugin_plan(workspace, plan_id, row)
}

/// `None` is no saved launch selection; `Some(None)` is a sealed empty
/// selection. A non-NULL selection with a missing plan is an error, not empty.
pub(crate) async fn load_worker_plugin_plan(
    tx: &Transaction<'_>,
    workspace: &str,
    runtime: &str,
    worker: &str,
) -> Result<Option<Option<StoredPluginPlan>>> {
    let row = tx
        .query_opt(
            "SELECT l.plan_id,p.plan_id IS NOT NULL,p.fingerprint,p.plan_json,p.pin_state
             FROM worker_plugin_launches l
             LEFT JOIN plugin_execution_plans p USING(workspace_id,plan_id)
             WHERE l.workspace_id=$1 AND l.runtime_id=$2 AND l.worker_id=$3",
            &[&workspace, &runtime, &worker],
        )
        .await
        .map_err(unavailable)?;
    let Some(row) = row else {
        return Ok(None);
    };
    let Some(plan_id) = row.try_get::<_, Option<String>>(0).map_err(unavailable)? else {
        return Ok(Some(None));
    };
    let fields = if row.try_get::<_, bool>(1).map_err(unavailable)? {
        Some((
            row.try_get(2).map_err(unavailable)?,
            row.try_get(3).map_err(unavailable)?,
            row.try_get(4).map_err(unavailable)?,
        ))
    } else {
        None
    };
    let plan = decode_stored_plugin_plan(workspace, &plan_id, fields)?;
    Ok(Some(Some(plan)))
}
