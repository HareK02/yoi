//! Admission checks for retained authority and history. A matching PG table
//! alone cannot supply missing companion state or authorize deferred effects.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use rusqlite::Connection;
use server_api::{
    PluginArtifact, PluginOperationResponse, WorkspaceDeletionBlocker,
    WorkspaceDeletionResourceCounts,
};

use super::{decode_worker_json as decode, reject};
use crate::{
    Result, ServerConfig,
    plugin_catalog::{
        self, ArtifactManifestCache, permissions::read_adopted_permission_declarations,
    },
    plugin_plan::{PlanPinState, decode_stored_plugin_plan},
    workdir_create_operations::read_workdir_create_operation,
    workspace_drive_host::reject_symlink_ancestors,
};

pub(super) fn validate(conn: &Connection, data_root: Option<&Path>) -> Result<()> {
    for (sql, reason) in [
        ("SELECT EXISTS(SELECT 1 FROM passkey_credentials p LEFT JOIN passkey_metadata m USING(credential_id)
            WHERE p.sign_count<0 OR m.credential_id IS NULL)",
         "SQLite passkey counter or saved metadata is missing or invalid"),
        ("SELECT EXISTS(SELECT 1 FROM user_activations WHERE failed_attempts NOT BETWEEN 0 AND 5)",
         "invalid SQLite activation attempt count"),
        ("SELECT EXISTS(SELECT 1 FROM workspace_deletion_operations d
           WHERE d.state<>'succeeded' OR coalesce(d.completed_at,'')='' OR d.failure_category IS NOT NULL
           OR EXISTS(SELECT 1 FROM workspaces w WHERE w.workspace_id=d.workspace_id))",
         "SQLite Workspace deletion is not consistent completed history"),
    ] {
        if conn.query_row(sql, [], |row| row.get::<_, bool>(0))? {
            return Err(reject(reason));
        }
    }
    let mut deletion = conn.prepare("SELECT resource_counts_json,child_operation_ids_json,blockers_json FROM workspace_deletion_operations")?;
    let mut rows = deletion.query([])?;
    while let Some(row) = rows.next()? {
        let _: WorkspaceDeletionResourceCounts = decode(
            &row.get::<_, String>(0)?,
            "workspace_deletion_operations.resource_counts_json",
        )?;
        let _: Vec<String> = decode(
            &row.get::<_, String>(1)?,
            "workspace_deletion_operations.child_operation_ids_json",
        )?;
        let blockers: Vec<WorkspaceDeletionBlocker> = decode(
            &row.get::<_, String>(2)?,
            "workspace_deletion_operations.blockers_json",
        )?;
        if !blockers.is_empty() {
            return Err(reject(
                "SQLite completed Workspace deletion retains blockers",
            ));
        }
    }
    validate_workdir_candidates(conn)?;
    validate_plugins(conn, data_root)
}

fn validate_workdir_candidates(conn: &Connection) -> Result<()> {
    let mut candidates = conn.prepare(
        "SELECT DISTINCT workspace_id,operation_id FROM workdir_create_credential_candidates",
    )?;
    let mut rows = candidates.query([])?;
    while let Some(row) = rows.next()? {
        let invalid = || {
            reject("SQLite Workdir credential candidates lack consistent completed SSH evidence")
        };
        let operation = read_workdir_create_operation(
            conn,
            &row.get::<_, String>(0)?,
            &row.get::<_, String>(1)?,
        )
        .ok()
        .flatten()
        .ok_or_else(invalid)?;
        // Only success released the SQLite key retentions. The general inventory
        // gate still rejects any surviving retention or legacy SSH archive.
        if operation.state != "succeeded"
            || operation.source_kind.as_deref() != Some("ssh")
            || operation.failure.is_some()
            || !matches!(
                operation.repository_access_mode.as_deref(),
                Some("read_only" | "read_write")
            )
            || [
                &operation.source_uri,
                &operation.source_fingerprint,
                &operation.host_trust_id,
                &operation.host_trust_fingerprint,
            ]
            .into_iter()
            .any(|s| s.as_deref().is_none_or(str::is_empty))
        {
            return Err(invalid());
        }
    }
    Ok(())
}

fn validate_plugins(conn: &Connection, data_root: Option<&Path>) -> Result<()> {
    validate_plugin_management(conn)?;
    let invalid = || reject("inconsistent SQLite Plugin plan or retained references");
    let mut actual = BTreeSet::new();
    let mut references = conn.prepare(
        "SELECT workspace_id,owner,kind,installation_id,artifact_digest
        FROM plugin_references WHERE kind IN ('pending','active','restorable')",
    )?;
    let mut rows = references.query([])?;
    while let Some(row) = rows.next()? {
        actual.insert((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, String>(4)?,
        ));
    }
    let mut plans = conn.prepare(
        "SELECT workspace_id,plan_id,fingerprint,plan_json,pin_state FROM plugin_execution_plans",
    )?;
    let mut rows = plans.query([])?;
    while let Some(row) = rows.next()? {
        let ws: String = row.get(0)?;
        let id: String = row.get(1)?;
        let plan =
            decode_stored_plugin_plan(&ws, &id, Some((row.get(2)?, row.get(3)?, row.get(4)?)))
                .map_err(|_| invalid())?;
        let kind = match plan.pin_state {
            PlanPinState::Pending => {
                return Err(reject(
                    "pending SQLite Plugin execution cannot be resumed by the importer",
                ));
            }
            PlanPinState::Active => "active",
            PlanPinState::Restorable => "restorable",
            PlanPinState::Released => continue,
        };
        for pin in plan.plan.plugins() {
            if !actual.remove(&(
                ws.clone(),
                id.clone(),
                kind.to_owned(),
                pin.installation_id().to_owned(),
                pin.artifact_digest().to_owned(),
            )) {
                return Err(invalid());
            }
        }
    }
    if !actual.is_empty() {
        return Err(invalid());
    }

    // Installed artifacts remain on the same Host, including revoked ones;
    // old GC can legitimately have removed bytes of uninstalled artifacts.
    let mut artifacts = conn.prepare("SELECT DISTINCT a.artifact_digest,a.artifact_size
        FROM plugin_artifacts a JOIN plugin_installations i USING(workspace_id,installation_id)
        WHERE NOT i.uninstalled OR EXISTS(SELECT 1 FROM plugin_references r
           WHERE (r.workspace_id,r.installation_id,r.artifact_digest)=(a.workspace_id,a.installation_id,a.artifact_digest))
        UNION SELECT artifact_digest,artifact_size FROM plugin_uploads WHERE expires_at>?1")?;
    let mut rows = artifacts.query([chrono::Utc::now().timestamp()])?;
    let Some(mut row) = rows.next()? else {
        return Ok(());
    };
    let missing = || reject("SQLite Plugin artifacts require verified original Host bytes");
    let root = ServerConfig::server_data_root_for_data_dir(data_root.ok_or_else(missing)?)
        .join("plugin-artifacts");
    reject_symlink_ancestors(&root.join("blobs")).map_err(|_| missing())?;
    loop {
        let size = u64::try_from(row.get::<_, i64>(1)?).map_err(|_| missing())?;
        plugin_catalog::read_blob(&root, &row.get::<_, String>(0)?, size).map_err(|_| missing())?;
        let Some(next) = rows.next()? else {
            break;
        };
        row = next;
    }
    let mut selected = conn.prepare("SELECT r.workspace_id,r.installation_id,r.artifact_digest,a.artifact_size
         FROM plugin_references r JOIN plugin_installations i USING(workspace_id,installation_id)
         JOIN plugin_artifacts a USING(workspace_id,installation_id,artifact_digest)
         WHERE r.kind='config' AND r.owner='workspace-config' AND NOT i.uninstalled AND NOT a.revoked")?;
    let mut rows = selected.query([])?;
    let mut workspaces = BTreeMap::<String, Vec<(String, String, u64)>>::new();
    while let Some(row) = rows.next()? {
        workspaces.entry(row.get(0)?).or_default().push((
            row.get(1)?,
            row.get(2)?,
            u64::try_from(row.get::<_, i64>(3)?).map_err(|_| missing())?,
        ));
    }
    let cache = ArtifactManifestCache::default();
    for (workspace, selected) in workspaces {
        read_adopted_permission_declarations(&cache, &root, &workspace, selected)
            .map_err(|_| missing())?;
    }
    Ok(())
}

// Never reserialize history or infer an operation fingerprint from current state.
fn validate_plugin_management(conn: &Connection) -> Result<()> {
    let invalid = || reject("inconsistent SQLite Plugin management evidence");
    let actor_valid = |actor: &str| {
        plugin_catalog::bounded(actor, 512)
            && serde_json::from_str::<(String, String)>(actor).is_ok_and(|identity| {
                !identity.0.is_empty()
                    && !identity.1.is_empty()
                    && serde_json::to_string(&identity).is_ok_and(|canonical| canonical == actor)
            })
    };
    let mut uploads = conn.prepare(
        "SELECT actor,artifact_digest,artifact_size,metadata_json FROM main.plugin_uploads",
    )?;
    let mut rows = uploads.query([])?;
    while let Some(row) = rows.next()? {
        let artifact: PluginArtifact =
            plugin_catalog::decode(&row.get::<_, String>(3)?).map_err(|_| invalid())?;
        if !actor_valid(&row.get::<_, String>(0)?)
            || artifact.artifact_digest != row.get::<_, String>(1)?
            || !plugin_catalog::digest(&artifact.package_digest)
            || i64::from(artifact.artifact_size) != row.get::<_, i64>(2)?
            || artifact.revoked
            || artifact.revocation_reason.is_some()
        {
            return Err(invalid());
        }
    }
    let mut operations = conn.prepare(
        "SELECT o.operation_id,o.actor,o.kind,o.operation_key,o.result_json,i.package_id
         FROM main.plugin_operations o LEFT JOIN main.plugin_installations i
            ON i.workspace_id=o.workspace_id
            AND i.installation_id=json_extract(o.result_json,'$.installation.installation_id')",
    )?;
    let mut rows = operations.query([])?;
    while let Some(row) = rows.next()? {
        let operation: String = row.get(0)?;
        let receipt: PluginOperationResponse =
            plugin_catalog::decode(&row.get::<_, String>(4)?).map_err(|_| invalid())?;
        if operation != receipt.operation_id
            || operation != receipt.installation.last_operation
            || !actor_valid(&row.get::<_, String>(1)?)
            || plugin_catalog::kind_name(receipt.kind) != row.get::<_, String>(2)?
            || !plugin_catalog::bounded(&row.get::<_, String>(3)?, 128)
            || row.get::<_, Option<String>>(5)?.as_deref() != Some(&receipt.installation.package_id)
        {
            return Err(invalid());
        }
    }
    Ok(())
}
