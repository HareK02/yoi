//! Validate live uploads and replay evidence without rewriting legacy results.
use std::path::Path;

use rusqlite::{Connection, params};
use server_api::{
    PluginAddArtifactRequest, PluginArtifact, PluginInstallRequest, PluginOperationKind as Kind,
    PluginOperationResponse,
};

use super::{plugin_blob_root, reject};
use crate::{Error, Result, plugin_catalog as catalog};

fn invalid() -> Error {
    reject("inconsistent SQLite Plugin management evidence")
}

fn actor_pair(actor: &str) -> Result<(String, String)> {
    let identity: (String, String) = serde_json::from_str(actor).map_err(|_| invalid())?;
    if !catalog::bounded(actor, 512)
        || identity.0.is_empty()
        || identity.1.is_empty()
        || catalog::encode(&identity)? != actor
    {
        return Err(invalid());
    }
    Ok(identity)
}

pub(super) fn validate(conn: &Connection, data_root: Option<&Path>) -> Result<()> {
    let now = chrono::Utc::now().timestamp();
    let mut uploads = conn.prepare(
        "SELECT actor,artifact_digest,artifact_size,metadata_json,expires_at FROM main.plugin_uploads",
    )?;
    let mut rows = uploads.query([])?;
    let mut root = None;
    while let Some(row) = rows.next()? {
        let (account, user) = actor_pair(&row.get::<_, String>(0)?)?;
        let artifact: PluginArtifact =
            catalog::decode(&row.get::<_, String>(3)?).map_err(|_| invalid())?;
        if artifact.artifact_digest != row.get::<_, String>(1)?
            || !catalog::digest(&artifact.artifact_digest)
            || !catalog::digest(&artifact.package_digest)
            || i64::from(artifact.artifact_size) != row.get::<_, i64>(2)?
            || artifact.revoked
            || artifact.revocation_reason.is_some()
        {
            return Err(invalid());
        }
        if row.get::<_, i64>(4)? > now {
            if !conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM main.users WHERE account_id=?1 AND user_id=?2)",
                params![account, user],
                |r| r.get::<_, bool>(0),
            )? {
                return Err(reject(
                    "SQLite live Plugin upload actor is not a retained user",
                ));
            }
            if root.is_none() {
                root = Some(plugin_blob_root(data_root)?);
            }
            catalog::verify_saved_upload_bytes(root.as_deref().unwrap(), &artifact).map_err(
                |_| reject("SQLite live Plugin upload does not match verified original Host bytes"),
            )?;
        }
    }
    validate_artifacts(conn)?;
    validate_operations(conn)
}

fn validate_artifacts(conn: &Connection) -> Result<()> {
    let mut statement = conn.prepare(
        "SELECT a.metadata_json,a.revoked,a.revocation_reason,i.package_id,
                a.artifact_digest,a.package_digest,a.version,a.artifact_size
         FROM main.plugin_artifacts a LEFT JOIN main.plugin_installations i
           USING(workspace_id,installation_id)",
    )?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let invalid =
            || reject("SQLite Plugin artifact metadata disagrees with its catalog columns");
        let artifact =
            catalog::decode_catalog_artifact(&row.get::<_, String>(0)?, row.get(1)?, row.get(2)?)
                .map_err(|_| invalid())?;
        let installation_package = row.get::<_, Option<String>>(3)?.ok_or_else(invalid)?;
        catalog::validate_catalog_artifact_identity(
            &artifact,
            &installation_package,
            &row.get::<_, String>(4)?,
            &row.get::<_, String>(5)?,
            &row.get::<_, String>(6)?,
            row.get(7)?,
        )
        .map_err(|_| invalid())?;
    }
    Ok(())
}

fn validate_operations(conn: &Connection) -> Result<()> {
    let mut operations = conn.prepare(
        "SELECT o.workspace_id,o.operation_id,o.actor,o.kind,o.operation_key,o.fingerprint,
                o.result_json,i.package_id
         FROM main.plugin_operations o LEFT JOIN main.plugin_installations i
            ON i.workspace_id=o.workspace_id
            AND i.installation_id=json_extract(o.result_json,'$.installation.installation_id')",
    )?;
    let mut rows = operations.query([])?;
    while let Some(row) = rows.next()? {
        let workspace: String = row.get(0)?;
        let operation: String = row.get(1)?;
        let actor: String = row.get(2)?;
        let key: String = row.get(4)?;
        let fingerprint: String = row.get(5)?;
        let receipt: PluginOperationResponse =
            catalog::decode(&row.get::<_, String>(6)?).map_err(|_| invalid())?;
        actor_pair(&actor)?;
        if operation != receipt.operation_id
            || operation != receipt.installation.last_operation
            || catalog::kind_name(receipt.kind) != row.get::<_, String>(3)?
            || !catalog::bounded(&key, 128)
            || !catalog::digest(&format!("sha256:{fingerprint}"))
            || row.get::<_, Option<String>>(7)?.as_deref() != Some(&receipt.installation.package_id)
        {
            return Err(invalid());
        }
        if matches!(receipt.kind, Kind::Install | Kind::AddArtifact)
            && !has_replay_upload(conn, &workspace, &actor, &key, &fingerprint, &receipt)?
        {
            return Err(reject(
                "SQLite Plugin operation is missing exact upload replay evidence",
            ));
        }
    }

    // Check the reverse link for every installation. Historical receipts are
    // snapshots of their own effects, not alternate claims about current state.
    let mut latest = conn.prepare(
        "SELECT i.workspace_id,i.installation_id,o.result_json
         FROM main.plugin_installations i LEFT JOIN main.plugin_operations o
           ON o.workspace_id=i.workspace_id AND o.operation_id=i.last_operation",
    )?;
    let mut rows = latest.query([])?;
    while let Some(row) = rows.next()? {
        let workspace: String = row.get(0)?;
        let installation: String = row.get(1)?;
        let current =
            catalog::load_installation(conn, &workspace, &installation).map_err(|_| invalid())?;
        let saved: PluginOperationResponse =
            catalog::decode(&row.get::<_, Option<String>>(2)?.ok_or_else(invalid)?)
                .map_err(|_| invalid())?;
        if saved.installation != current {
            return Err(invalid());
        }
    }
    Ok(())
}

/// Match the saved operation to retained immutable upload identities. For an
/// Add, the CAS token must be a retained operation on the same installation.
/// Do not assume UUID timestamp order encodes the actual commit order.
fn has_replay_upload(
    conn: &Connection,
    workspace: &str,
    actor: &str,
    key: &str,
    fingerprint: &str,
    receipt: &PluginOperationResponse,
) -> Result<bool> {
    let installation = &receipt.installation;
    if installation.uninstalled
        || (receipt.kind == Kind::Install && installation.artifacts.len() != 1)
    {
        return Ok(false);
    }
    let previous_operations = if receipt.kind == Kind::AddArtifact {
        conn.prepare(
            "SELECT operation_id FROM main.plugin_operations WHERE workspace_id=?1
             AND operation_id<>?2 AND kind<>'uninstall'
             AND json_extract(result_json,'$.installation.installation_id')=?3",
        )?
        .query_map(
            params![
                workspace,
                receipt.operation_id,
                installation.installation_id
            ],
            |row| row.get::<_, String>(0),
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?
    } else {
        Vec::new()
    };
    let mut uploads = conn.prepare_cached(
        "SELECT upload_id,metadata_json FROM main.plugin_uploads
         WHERE workspace_id=?1 AND actor=?2 AND artifact_digest=?3",
    )?;
    for artifact in installation.artifacts.iter().filter(|a| !a.revoked) {
        let digests = (&artifact.package_digest, &artifact.artifact_digest);
        let mut rows = uploads.query(params![workspace, actor, artifact.artifact_digest])?;
        while let Some(row) = rows.next()? {
            let upload_id: String = row.get(0)?;
            if catalog::decode::<PluginArtifact>(&row.get::<_, String>(1)?)
                .map_err(|_| invalid())?
                != *artifact
            {
                continue;
            }
            if receipt.kind == Kind::Install {
                let request = PluginInstallRequest {
                    upload_id,
                    alias: installation.alias.clone(),
                    operation_key: key.into(),
                };
                if catalog::operation_fingerprint(&(&request, digests.0, digests.1))? == fingerprint
                {
                    return Ok(true);
                }
            } else {
                let mut request = PluginAddArtifactRequest {
                    upload_id,
                    expected_last_operation: String::new(),
                    operation_key: key.into(),
                };
                for previous in &previous_operations {
                    request.expected_last_operation.clone_from(previous);
                    if catalog::operation_fingerprint(&(
                        &installation.installation_id,
                        &request,
                        digests.0,
                        digests.1,
                    ))? == fingerprint
                    {
                        return Ok(true);
                    }
                }
            }
        }
    }
    Ok(false)
}
