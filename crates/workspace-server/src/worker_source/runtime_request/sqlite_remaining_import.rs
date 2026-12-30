//! Admission checks for retained authority and history. A matching PG table
//! alone cannot supply missing companion state or authorize deferred effects.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use rusqlite::Connection;
use server_api::{WorkspaceDeletionBlocker, WorkspaceDeletionResourceCounts};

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

#[path = "sqlite_plugin_management_import.rs"]
mod plugin_management;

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
    // An unbound pending SSH create is still outside this conversion. A
    // bound pending/failed create is admitted only with the complete saved
    // holds, never with inferred current keys. Source FK preflight confirms
    // that each hold names the exact candidate and key version.
    for (sql, reason) in [
        ("SELECT EXISTS(SELECT 1 FROM main.workdir_create_operations o
            WHERE o.state='pending' AND o.source_kind='ssh' AND NOT EXISTS
                (SELECT 1 FROM main.workdir_create_credential_retentions r
                 WHERE (r.workspace_id,r.operation_id)=(o.workspace_id,o.operation_id)))",
         "pending SQLite Repository SSH Workdir create has no retained key version"),
        ("SELECT EXISTS(SELECT 1 FROM main.workdir_create_credential_retentions r
            JOIN main.workdir_create_operations o USING(workspace_id,operation_id)
            WHERE o.state='succeeded' OR o.source_kind IS NOT 'ssh')",
         "SQLite Workdir credential retention has no unfinished SSH create"),
        ("SELECT EXISTS(SELECT 1 FROM main.workdir_create_credential_candidates c
            JOIN main.workdir_create_operations o USING(workspace_id,operation_id)
            WHERE o.state<>'succeeded' AND NOT EXISTS
                (SELECT 1 FROM main.workdir_create_credential_retentions r
                 WHERE (r.workspace_id,r.operation_id,r.ordinal)=(c.workspace_id,c.operation_id,c.ordinal)))",
         "SQLite unfinished Workdir candidate is missing its exact key retention"),
    ] {
        if conn.query_row(sql, [], |row| row.get::<_, bool>(0))? {
            return Err(reject(reason));
        }
    }
    let mut candidates = conn.prepare(
        "SELECT DISTINCT workspace_id,operation_id FROM workdir_create_credential_candidates",
    )?;
    let mut rows = candidates.query([])?;
    while let Some(row) = rows.next()? {
        let invalid =
            || reject("SQLite Workdir credential candidates lack consistent SSH evidence");
        let operation = read_workdir_create_operation(
            conn,
            &row.get::<_, String>(0)?,
            &row.get::<_, String>(1)?,
        )
        .ok()
        .flatten()
        .ok_or_else(invalid)?;
        // Legacy SSH archives are validated separately and cannot have live candidates.
        if operation.source_kind.as_deref() != Some("ssh")
            || (operation.state == "succeeded" && operation.failure.is_some())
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
    plugin_management::validate(conn, data_root)?;
    crate::plugin_receipt::archive::validate(conn).map_err(|_| {
        reject("inconsistent SQLite Plugin invocation ledger or HTTPS effect receipt")
    })?;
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
")?;
    let mut rows = artifacts.query([])?;
    let Some(mut row) = rows.next()? else {
        return Ok(());
    };
    let missing = || reject("SQLite Plugin artifacts require verified original Host bytes");
    let root = plugin_blob_root(data_root)?;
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

pub(super) fn plugin_blob_root(data_root: Option<&Path>) -> Result<std::path::PathBuf> {
    let missing = || reject("SQLite Plugin artifacts require verified original Host bytes");
    let root = ServerConfig::server_data_root_for_data_dir(data_root.ok_or_else(missing)?)
        .join("plugin-artifacts");
    reject_symlink_ancestors(&root.join("blobs")).map_err(|_| missing())?;
    Ok(root)
}
