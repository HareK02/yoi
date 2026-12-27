//! Workspace Plugin catalog administration. Receipts retain the SQLite actor,
//! operation fingerprint, and result format. Storage does not admit a guest or
//! change configuration, plans, or retained pins as a side effect of an edit.

use std::path::PathBuf;

use chrono::{DateTime, Duration, Utc};
use server_api::{
    PluginAddArtifactRequest, PluginArtifact, PluginInstallRequest, PluginInstallation,
    PluginInstallationSummary, PluginListRequest, PluginListResponse, PluginOperationKind as Kind,
    PluginOperationResponse, PluginRevokeRequest, PluginUninstallRequest, PluginUploadResponse,
    RequestActor,
};
use tokio_postgres::{Row, Transaction};

use super::{catalog::PostgresCatalog, membership, unavailable};
use crate::plugin_catalog::{
    ACTOR_UPLOAD_BYTES, MAX_ACTOR_UPLOADS, MAX_ARTIFACTS, MAX_INSTALLATIONS, MAX_UPLOADS,
    PluginCatalogError, WORKSPACE_BYTES, bounded, check_installation_epoch, compare_data_schemas,
    decode, decode_catalog_artifact, encode, fail, id, kind_name, operation_fingerprint,
    prepare_upload, publish_blob, read_blob, validate_alias, validate_identity,
    validate_revocation,
};
use crate::{Error, Result};

impl PostgresCatalog {
    pub(crate) async fn plugin_upload(
        &self,
        workspace: &str,
        actor: &RequestActor,
        bytes: Vec<u8>,
    ) -> Result<PluginUploadResponse> {
        self.pool().transact(async |tx| {
            authorize(tx, workspace, actor, true).await?;
            let actor = actor_key(actor)?;
            let root = self.plugin_catalog_root()?;
            let (artifact, canonical) = tokio::task::spawn_blocking(move || prepare_upload(&bytes))
                .await.map_err(|_| PluginCatalogError::Unavailable)??;
            lock_catalog(tx, workspace).await?;
            let now = catalog_now(tx).await?;
            let size = i64::from(artifact.artifact_size);
            let row = tx.query_one(
                "SELECT count(*), count(*) FILTER (WHERE actor=$2),
                    coalesce(sum(artifact_size) FILTER (WHERE actor=$2),0)::bigint
                 FROM plugin_uploads WHERE workspace_id=$1 AND expires_at>$3",
                &[&workspace, &actor, &now.timestamp()],
            ).await.map_err(unavailable)?;
            if row.try_get::<_, i64>(0).map_err(unavailable)? >= MAX_UPLOADS
                || row.try_get::<_, i64>(1).map_err(unavailable)? >= MAX_ACTOR_UPLOADS
                || row.try_get::<_, i64>(2).map_err(unavailable)? > ACTOR_UPLOAD_BYTES - size
            {
                return fail(PluginCatalogError::Quota);
            }
            check_workspace_bytes(tx, workspace, now.timestamp(), size).await?;
            lock_blob(tx, &artifact.artifact_digest).await?;
            // If the waiter is canceled, the blocking job may still finish. It
            // can only publish canonical bytes (an orphan if no row commits).
            tokio::task::spawn_blocking(move || {
                publish_blob(&root, &canonical.artifact_digest, &canonical.bytes)?;
                sync_placement(&root)
            }).await.map_err(|_| PluginCatalogError::Unavailable)??;
            let upload_id = id("pu");
            let expires = now + Duration::hours(24);
            tx.execute(
                "INSERT INTO plugin_uploads(workspace_id,upload_id,actor,expires_at,artifact_digest,artifact_size,metadata_json)
                 VALUES($1,$2,$3,$4,$5,$6,$7)",
                &[&workspace, &upload_id, &actor, &expires.timestamp(), &artifact.artifact_digest, &size, &encode(&artifact)?],
            ).await.map_err(unavailable)?;
            Ok(PluginUploadResponse {
                upload_id,
                expires_at: expires.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                artifact,
            })
        }).await
    }

    pub(crate) async fn plugin_install(
        &self,
        workspace: &str,
        actor: &RequestActor,
        request: &PluginInstallRequest,
    ) -> Result<PluginOperationResponse> {
        validate_alias(&request.alias)?;
        self.pool().transact(async |tx| {
            let op = Mutation::begin(tx, workspace, actor, Kind::Install, &request.operation_key).await?;
            let upload = op.upload(tx, &request.upload_id).await?;
            let artifact = &upload.artifact;
            let fingerprint = operation_fingerprint(&(request, &artifact.package_digest, &artifact.artifact_digest))?;
            if let Some(receipt) = op.replay(&fingerprint)? {
                return Ok(receipt);
            }
            let now = upload.require_live(tx).await?;
            let row = tx.query_one(
                "SELECT count(*), coalesce(bool_or(alias=$2),false) FROM plugin_installations
                 WHERE workspace_id=$1 AND NOT uninstalled",
                &[&workspace, &request.alias],
            ).await.map_err(unavailable)?;
            if row.try_get::<_, bool>(1).map_err(unavailable)? {
                return fail(PluginCatalogError::Conflict);
            }
            if row.try_get::<_, i64>(0).map_err(unavailable)? >= MAX_INSTALLATIONS {
                return fail(PluginCatalogError::Quota);
            }
            compare_data_schemas(artifact, [])?;
            check_workspace_bytes(tx, workspace, now, i64::from(artifact.artifact_size)).await?;
            self.verify_plugin_upload(tx, artifact).await?;
            let installation = id("pi");
            let operation = id("po");
            tx.execute(
                "INSERT INTO plugin_installations(workspace_id,installation_id,alias,package_id,last_operation)
                 VALUES($1,$2,$3,$4,$5)",
                &[&workspace, &installation, &request.alias, &artifact.package_id, &operation],
            ).await.map_err(unavailable)?;
            insert_artifact(tx, workspace, &installation, artifact).await?;
            op.save(tx, &installation, operation, &fingerprint).await
        }).await
    }

    pub(crate) async fn plugin_add_artifact(
        &self,
        workspace: &str,
        actor: &RequestActor,
        installation: &str,
        request: &PluginAddArtifactRequest,
    ) -> Result<PluginOperationResponse> {
        self.pool()
            .transact(async |tx| {
                let op = Mutation::begin(
                    tx,
                    workspace,
                    actor,
                    Kind::AddArtifact,
                    &request.operation_key,
                )
                .await?;
                let upload = op.upload(tx, &request.upload_id).await?;
                let artifact = &upload.artifact;
                let fingerprint = operation_fingerprint(&(
                    installation,
                    request,
                    &artifact.package_digest,
                    &artifact.artifact_digest,
                ))?;
                if let Some(receipt) = op.replay(&fingerprint)? {
                    return Ok(receipt);
                }
                let now = upload.require_live(tx).await?;
                let current = lock_live_installation(
                    tx,
                    workspace,
                    installation,
                    &request.expected_last_operation,
                )
                .await?;
                if current.package_id != artifact.package_id {
                    return fail(PluginCatalogError::Conflict);
                }
                let registered = load_artifacts(tx, workspace, &current).await?;
                compare_data_schemas(artifact, &registered)?;
                let existing = registered
                    .iter()
                    .find(|old| old.version == artifact.version);
                if let Some(old) = existing {
                    if old != artifact {
                        return fail(PluginCatalogError::Conflict);
                    }
                } else {
                    if registered.len() as i64 >= MAX_ARTIFACTS {
                        return fail(PluginCatalogError::Quota);
                    }
                    check_workspace_bytes(tx, workspace, now, i64::from(artifact.artifact_size))
                        .await?;
                }
                self.verify_plugin_upload(tx, artifact).await?;
                if existing.is_none() {
                    insert_artifact(tx, workspace, installation, artifact).await?;
                }
                op.save(tx, installation, id("po"), &fingerprint).await
            })
            .await
    }

    pub(crate) async fn plugin_revoke(
        &self,
        workspace: &str,
        actor: &RequestActor,
        installation: &str,
        request: &PluginRevokeRequest,
    ) -> Result<PluginOperationResponse> {
        validate_revocation(request)?;
        self.pool().transact(async |tx| {
            let op = Mutation::begin(tx, workspace, actor, Kind::Revoke, &request.operation_key).await?;
            let fingerprint = operation_fingerprint(&(installation, request))?;
            if let Some(receipt) = op.replay(&fingerprint)? {
                return Ok(receipt);
            }
            lock_live_installation(tx, workspace, installation, &request.expected_last_operation).await?;
            let updated = tx.query_opt(
                "UPDATE plugin_artifacts SET revoked=TRUE,revocation_reason=$4
                 WHERE workspace_id=$1 AND installation_id=$2 AND artifact_digest=$3 AND NOT revoked
                 RETURNING 1",
                &[&workspace, &installation, &request.artifact_digest, &request.reason],
            ).await.map_err(unavailable)?;
            if updated.is_none() {
                let exists = tx.query_opt(
                    "SELECT 1 FROM plugin_artifacts WHERE workspace_id=$1 AND installation_id=$2 AND artifact_digest=$3",
                    &[&workspace, &installation, &request.artifact_digest],
                ).await.map_err(unavailable)?.is_some();
                return fail(if exists { PluginCatalogError::Conflict } else { PluginCatalogError::NotFound });
            }
            op.save(tx, installation, id("po"), &fingerprint).await
        }).await
    }

    pub(crate) async fn plugin_uninstall(
        &self,
        workspace: &str,
        actor: &RequestActor,
        installation: &str,
        request: &PluginUninstallRequest,
    ) -> Result<PluginOperationResponse> {
        self.pool().transact(async |tx| {
            let op = Mutation::begin(tx, workspace, actor, Kind::Uninstall, &request.operation_key).await?;
            let fingerprint = operation_fingerprint(&(installation, request))?;
            if let Some(receipt) = op.replay(&fingerprint)? {
                return Ok(receipt);
            }
            lock_live_installation(tx, workspace, installation, &request.expected_last_operation).await?;
            // This statement follows the installation lock in READ COMMITTED.
            // Config pin writers hold FOR SHARE on the same installation before
            // inserting; subsequent pin writers must follow the same order.
            if tx.query_one(
                "SELECT EXISTS(SELECT 1 FROM plugin_references WHERE workspace_id=$1 AND installation_id=$2)",
                &[&workspace, &installation],
            ).await.map_err(unavailable)?.try_get::<_, bool>(0).map_err(unavailable)? {
                return fail(PluginCatalogError::Referenced);
            }
            tx.execute(
                "UPDATE plugin_installations SET uninstalled=TRUE WHERE workspace_id=$1 AND installation_id=$2",
                &[&workspace, &installation],
            ).await.map_err(unavailable)?;
            op.save(tx, installation, id("po"), &fingerprint).await
        }).await
    }

    pub(crate) async fn plugin_show(
        &self,
        workspace: &str,
        actor: &RequestActor,
        installation: &str,
    ) -> Result<PluginInstallation> {
        self.pool()
            .transact(async |tx| {
                authorize(tx, workspace, actor, false).await?;
                let summary = installation_summary(tx, workspace, installation, false).await?;
                installation_snapshot(tx, workspace, summary).await
            })
            .await
    }

    pub(crate) async fn plugin_operation(
        &self,
        workspace: &str,
        actor: &RequestActor,
        operation: &str,
    ) -> Result<PluginOperationResponse> {
        self.pool()
            .transact(async |tx| {
                authorize(tx, workspace, actor, false).await?;
                operation_by_id(tx, workspace, operation)
                    .await?
                    .ok_or(PluginCatalogError::NotFound.into())
            })
            .await
    }

    pub(crate) async fn plugin_list(
        &self,
        workspace: &str,
        actor: &RequestActor,
        request: &PluginListRequest,
    ) -> Result<PluginListResponse> {
        let limit = request.limit.unwrap_or(50);
        if !(1..=100).contains(&limit) {
            return fail(PluginCatalogError::Invalid);
        }
        self.pool().transact(async |tx| {
            authorize(tx, workspace, actor, false).await?;
            let after = if let Some(cursor) = &request.cursor {
                operation_by_id(tx, workspace, cursor).await?
                    .ok_or(PluginCatalogError::Invalid)?.installation.installation_id
            } else {
                String::new()
            };
            let mut installations = tx.query(
                "SELECT installation_id,alias,package_id,last_operation,uninstalled
                 FROM plugin_installations WHERE workspace_id=$1 AND installation_id COLLATE \"C\">$2
                 ORDER BY installation_id COLLATE \"C\" LIMIT $3",
                &[&workspace, &after, &(i64::from(limit) + 1)],
            ).await.map_err(unavailable)?.iter().map(summary_from_row).collect::<Result<Vec<_>>>()?;
            let more = installations.len() > limit as usize;
            installations.truncate(limit as usize);
            let next_cursor = if more {
                let last = installations.last().ok_or(PluginCatalogError::Unavailable)?;
                let saved = operation_by_id(tx, workspace, &last.last_operation).await?
                    .ok_or(PluginCatalogError::Unavailable)?;
                if saved.installation.installation_id != last.installation_id {
                    return fail(PluginCatalogError::Unavailable);
                }
                Some(last.last_operation.clone())
            } else {
                None
            };
            Ok(PluginListResponse { installations, next_cursor })
        }).await
    }

    fn plugin_catalog_root(&self) -> Result<PathBuf> {
        let placement = self
            .native_subjects
            .as_ref()
            .ok_or(PluginCatalogError::Unavailable)?;
        placement.host_placement().verify_directories()?;
        let root = placement.plugin_artifact_root();
        crate::workspace_drive_host::reject_symlink_ancestors(&root.join("blobs"))
            .map_err(|_| PluginCatalogError::Unavailable)?;
        Ok(root)
    }

    async fn verify_plugin_upload(
        &self,
        tx: &Transaction<'_>,
        artifact: &PluginArtifact,
    ) -> Result<()> {
        let root = self.plugin_catalog_root()?;
        lock_blob(tx, &artifact.artifact_digest).await?;
        let artifact = artifact.clone();
        tokio::task::spawn_blocking(move || {
            let bytes = read_blob(
                &root,
                &artifact.artifact_digest,
                u64::from(artifact.artifact_size),
            )?;
            let (observed, _) =
                prepare_upload(&bytes).map_err(|_| PluginCatalogError::Unavailable)?;
            if observed != artifact {
                return fail(PluginCatalogError::Unavailable);
            }
            Ok(())
        })
        .await
        .map_err(|_| PluginCatalogError::Unavailable)?
    }
}

async fn authorize(
    tx: &Transaction<'_>,
    workspace: &str,
    actor: &RequestActor,
    manage: bool,
) -> Result<()> {
    // These existing helpers lock current Workspace and identity authority.
    // Shared locks allow independent writes; only catalog mutations take the
    // scoped catalog lock below. All authorization also applies to replay.
    if manage {
        membership::lock_workspace_settings_owner(tx, workspace, &actor.account_id, false).await?;
    } else if !membership::workspace_access_in_transaction(tx, workspace, &actor.account_id).await?
    {
        return Err(denied());
    }
    if tx
        .query_opt(
            "SELECT 1 FROM users WHERE account_id=$1 AND user_id=$2",
            &[&actor.account_id, &actor.user_id],
        )
        .await
        .map_err(unavailable)?
        .is_none()
    {
        return Err(denied());
    }
    Ok(())
}

fn denied() -> Error {
    Error::WorkspacePermissionDenied("Plugin catalog requires current Workspace access".into())
}

fn actor_key(actor: &RequestActor) -> Result<String> {
    let key = encode(&(&actor.account_id, &actor.user_id))?;
    if !bounded(&key, 512) {
        return fail(PluginCatalogError::Invalid);
    }
    Ok(key)
}

async fn lock_catalog(tx: &Transaction<'_>, workspace: &str) -> Result<()> {
    // Serializes cap/alias decisions and receipt creation, including absent
    // rows. Other Workspaces and non-catalog writers do not take this lock.
    tx.query_one(
        "SELECT pg_advisory_xact_lock(hashtextextended(jsonb_build_array('yoi-plugin-catalog'::text,$1::text)::text,0))",
        &[&workspace],
    ).await.map_err(unavailable)?;
    Ok(())
}

async fn lock_blob(tx: &Transaction<'_>, artifact_digest: &str) -> Result<()> {
    // Blob placement is content-addressed across Workspaces. A future PG
    // collector must take this same lock, recheck retention in a fresh
    // statement, and not take installation row locks while holding it.
    tx.query_one(
        "SELECT pg_advisory_xact_lock(hashtextextended(jsonb_build_array('yoi-plugin-blob'::text,$1::text)::text,0))",
        &[&artifact_digest],
    ).await.map_err(unavailable)?;
    Ok(())
}

fn sync_placement(root: &std::path::Path) -> Result<()> {
    // All three directories can have just been created by the first upload.
    // Fsync bottom up, including the existing host root, before saving a row.
    let blobs = root.join("blobs");
    for path in blobs.ancestors().take(4) {
        std::fs::File::open(path)
            .and_then(|directory| directory.sync_all())
            .map_err(|_| PluginCatalogError::Unavailable)?;
    }
    Ok(())
}

async fn catalog_now(tx: &Transaction<'_>) -> Result<DateTime<Utc>> {
    // After the workspace lock, use one database clock across plural writers.
    let seconds = tx
        .query_one(
            "SELECT floor(extract(epoch FROM clock_timestamp()))::bigint",
            &[],
        )
        .await
        .map_err(unavailable)?
        .try_get(0)
        .map_err(unavailable)?;
    DateTime::from_timestamp(seconds, 0).ok_or(PluginCatalogError::Unavailable.into())
}

async fn check_workspace_bytes(
    tx: &Transaction<'_>,
    workspace: &str,
    now: i64,
    additional: i64,
) -> Result<()> {
    let bytes = tx
        .query_one(
            "SELECT ((SELECT coalesce(sum(a.artifact_size),0) FROM plugin_artifacts a
                   JOIN plugin_installations i USING(workspace_id,installation_id)
                   WHERE a.workspace_id=$1 AND NOT i.uninstalled)
                 + (SELECT coalesce(sum(artifact_size),0) FROM plugin_uploads
                   WHERE workspace_id=$1 AND expires_at>$2))::bigint",
            &[&workspace, &now],
        )
        .await
        .map_err(unavailable)?
        .try_get::<_, i64>(0)
        .map_err(unavailable)?;
    if bytes > WORKSPACE_BYTES - additional {
        return fail(PluginCatalogError::Quota);
    }
    Ok(())
}

struct Upload {
    artifact: PluginArtifact,
    expires: i64,
}

impl Upload {
    async fn require_live(&self, tx: &Transaction<'_>) -> Result<i64> {
        let now = catalog_now(tx).await?.timestamp();
        if self.expires <= now {
            return fail(PluginCatalogError::NotFound);
        }
        Ok(now)
    }
}

struct Mutation<'a> {
    workspace: &'a str,
    actor: String,
    kind: Kind,
    key: &'a str,
    saved: Option<Row>,
}

impl<'a> Mutation<'a> {
    async fn begin(
        tx: &Transaction<'_>,
        workspace: &'a str,
        actor: &RequestActor,
        kind: Kind,
        key: &'a str,
    ) -> Result<Self> {
        authorize(tx, workspace, actor, true).await?;
        let actor = actor_key(actor)?;
        validate_identity(&actor, key)?;
        lock_catalog(tx, workspace).await?;
        let saved = tx
            .query_opt(
                "SELECT operation_id,kind,result_json,fingerprint FROM plugin_operations
             WHERE workspace_id=$1 AND actor=$2 AND kind=$3 AND operation_key=$4",
                &[&workspace, &actor, &kind_name(kind), &key],
            )
            .await
            .map_err(unavailable)?;
        Ok(Self {
            workspace,
            actor,
            kind,
            key,
            saved,
        })
    }

    async fn upload(&self, tx: &Transaction<'_>, upload: &str) -> Result<Upload> {
        // Do not delete expired upload rows: their immutable identity is part
        // of the exact legacy install/add fingerprint even after blob GC.
        let row = tx
            .query_opt(
                "SELECT metadata_json,expires_at,artifact_digest,artifact_size FROM plugin_uploads
             WHERE workspace_id=$1 AND actor=$2 AND upload_id=$3",
                &[&self.workspace, &self.actor, &upload],
            )
            .await
            .map_err(unavailable)?
            .ok_or(if self.saved.is_some() {
                PluginCatalogError::Conflict
            } else {
                PluginCatalogError::NotFound
            })?;
        let artifact: PluginArtifact = decode(row.try_get(0).map_err(unavailable)?)?;
        if artifact.artifact_digest != row.try_get::<_, &str>(2).map_err(unavailable)?
            || i64::from(artifact.artifact_size) != row.try_get::<_, i64>(3).map_err(unavailable)?
            || artifact.revoked
            || artifact.revocation_reason.is_some()
        {
            return fail(PluginCatalogError::Unavailable);
        }
        Ok(Upload {
            artifact,
            expires: row.try_get(1).map_err(unavailable)?,
        })
    }

    fn replay(&self, fingerprint: &str) -> Result<Option<PluginOperationResponse>> {
        let Some(row) = &self.saved else {
            return Ok(None);
        };
        if row.try_get::<_, &str>(3).map_err(unavailable)? != fingerprint {
            return fail(PluginCatalogError::Conflict);
        }
        receipt_from_row(row).map(Some)
    }

    async fn save(
        self,
        tx: &Transaction<'_>,
        installation: &str,
        operation: String,
        fingerprint: &str,
    ) -> Result<PluginOperationResponse> {
        let row = tx.query_one(
            "UPDATE plugin_installations SET last_operation=$3 WHERE workspace_id=$1 AND installation_id=$2
             RETURNING installation_id,alias,package_id,last_operation,uninstalled",
            &[&self.workspace, &installation, &operation],
        ).await.map_err(unavailable)?;
        let result = PluginOperationResponse {
            operation_id: operation,
            kind: self.kind,
            installation: installation_snapshot(tx, self.workspace, summary_from_row(&row)?)
                .await?,
        };
        tx.execute(
            "INSERT INTO plugin_operations(workspace_id,operation_id,actor,kind,operation_key,fingerprint,result_json)
             VALUES($1,$2,$3,$4,$5,$6,$7)",
            &[&self.workspace,&result.operation_id,&self.actor,&kind_name(self.kind),&self.key,&fingerprint,&encode(&result)?],
        ).await.map_err(unavailable)?;
        Ok(result)
    }
}

async fn operation_by_id(
    tx: &Transaction<'_>,
    workspace: &str,
    operation: &str,
) -> Result<Option<PluginOperationResponse>> {
    tx.query_opt(
        "SELECT operation_id,kind,result_json FROM plugin_operations WHERE workspace_id=$1 AND operation_id=$2",
        &[&workspace,&operation],
    ).await.map_err(unavailable)?.as_ref().map(receipt_from_row).transpose()
}

fn receipt_from_row(row: &Row) -> Result<PluginOperationResponse> {
    let receipt: PluginOperationResponse = decode(row.try_get(2).map_err(unavailable)?)?;
    if receipt.operation_id != row.try_get::<_, &str>(0).map_err(unavailable)?
        || kind_name(receipt.kind) != row.try_get::<_, &str>(1).map_err(unavailable)?
        || receipt.installation.last_operation != receipt.operation_id
    {
        return fail(PluginCatalogError::Unavailable);
    }
    Ok(receipt)
}

fn summary_from_row(row: &Row) -> Result<PluginInstallationSummary> {
    Ok(PluginInstallationSummary {
        installation_id: row.try_get(0).map_err(unavailable)?,
        alias: row.try_get(1).map_err(unavailable)?,
        package_id: row.try_get(2).map_err(unavailable)?,
        last_operation: row.try_get(3).map_err(unavailable)?,
        uninstalled: row.try_get(4).map_err(unavailable)?,
    })
}

async fn installation_summary(
    tx: &Transaction<'_>,
    workspace: &str,
    installation: &str,
    for_write: bool,
) -> Result<PluginInstallationSummary> {
    // A writer conflicts with the existing config pin guard; a reader holds
    // the lock across both queries that build the installation snapshot.
    let lock = if for_write {
        "FOR NO KEY UPDATE"
    } else {
        "FOR SHARE"
    };
    let row = tx
        .query_opt(
            &format!(
                "SELECT installation_id,alias,package_id,last_operation,uninstalled
                  FROM plugin_installations WHERE workspace_id=$1 AND installation_id=$2 {lock}"
            ),
            &[&workspace, &installation],
        )
        .await
        .map_err(unavailable)?
        .ok_or(PluginCatalogError::NotFound)?;
    summary_from_row(&row)
}

async fn lock_live_installation(
    tx: &Transaction<'_>,
    workspace: &str,
    installation: &str,
    expected: &str,
) -> Result<PluginInstallationSummary> {
    let current = installation_summary(tx, workspace, installation, true).await?;
    check_installation_epoch(current.uninstalled, &current.last_operation, expected)?;
    Ok(current)
}

async fn load_artifacts(
    tx: &Transaction<'_>,
    workspace: &str,
    current: &PluginInstallationSummary,
) -> Result<Vec<PluginArtifact>> {
    tx.query(
        "SELECT metadata_json,revoked,revocation_reason,artifact_digest,package_digest,version,artifact_size
         FROM plugin_artifacts WHERE workspace_id=$1 AND installation_id=$2
         ORDER BY artifact_digest COLLATE \"C\"",
        &[&workspace,&current.installation_id],
    ).await.map_err(unavailable)?.iter().map(|row| {
        let artifact = decode_catalog_artifact(
            row.try_get(0).map_err(unavailable)?, row.try_get(1).map_err(unavailable)?, row.try_get(2).map_err(unavailable)?,
        )?;
        if artifact.package_id != current.package_id
            || artifact.artifact_digest != row.try_get::<_, &str>(3).map_err(unavailable)?
            || artifact.package_digest != row.try_get::<_, &str>(4).map_err(unavailable)?
            || artifact.version != row.try_get::<_, &str>(5).map_err(unavailable)?
            || i64::from(artifact.artifact_size) != row.try_get::<_, i64>(6).map_err(unavailable)?
        {
            return fail(PluginCatalogError::Unavailable);
        }
        Ok(artifact)
    }).collect()
}

async fn installation_snapshot(
    tx: &Transaction<'_>,
    workspace: &str,
    current: PluginInstallationSummary,
) -> Result<PluginInstallation> {
    let artifacts = load_artifacts(tx, workspace, &current).await?;
    Ok(PluginInstallation {
        installation_id: current.installation_id,
        alias: current.alias,
        package_id: current.package_id,
        last_operation: current.last_operation,
        uninstalled: current.uninstalled,
        artifacts,
    })
}

async fn insert_artifact(
    tx: &Transaction<'_>,
    workspace: &str,
    installation: &str,
    artifact: &PluginArtifact,
) -> Result<()> {
    tx.execute(
        "INSERT INTO plugin_artifacts(workspace_id,installation_id,artifact_digest,package_digest,version,artifact_size,metadata_json)
         VALUES($1,$2,$3,$4,$5,$6,$7)",
        &[&workspace,&installation,&artifact.artifact_digest,&artifact.package_digest,&artifact.version,&i64::from(artifact.artifact_size),&encode(artifact)?],
    ).await.map_err(unavailable)?;
    Ok(())
}

#[cfg(all(test, feature = "postgres-catalog-validation"))]
#[path = "postgres_plugin_catalog_tests.rs"]
mod tests;
