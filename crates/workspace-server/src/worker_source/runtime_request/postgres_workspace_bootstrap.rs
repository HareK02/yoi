//! Workspace creation on the PostgreSQL catalog. The signing reservation
//! commits before private-material I/O; all visible bootstrap state commits as one.

use std::sync::Arc;

use server_api::{
    RepositoryObservedStatus, RepositorySource, RepositorySourceKind, WorkspaceCreateRequest,
};
use tokio_postgres::{Row, Transaction};
use uuid::Uuid;

use super::{
    catalog::{PostgresCatalog, read_workspace},
    membership::{lock_identities, workspace_access_in_transaction},
    unavailable,
};
use crate::{
    Error, Result,
    auth::auth_error,
    config_source::{
        WorkspaceConfigState, content_type_label, decode_materialized_state,
        initial_state_with_schema,
    },
    repository_source::repository_source_fingerprint,
    store::{
        RepositoryRecord, WorkspaceBootstrapRecord, WorkspaceSigningIdentityActivation,
        WorkspaceSigningIdentityProvisioningOperation,
    },
    workspace_catalog::{WorkspaceCreateIntent, WorkspaceCreateResult},
    workspace_signing_identity::{
        WorkspaceSigningMaterialStore, prepare_signing_material, workspace_create_reservation,
    },
};

impl PostgresCatalog {
    pub(crate) async fn create_workspace(
        &self,
        request: WorkspaceCreateRequest,
        owner_account_id: String,
        materials: Arc<dyn WorkspaceSigningMaterialStore>,
    ) -> Result<WorkspaceCreateResult> {
        let intent = WorkspaceCreateIntent::new(request, owner_account_id, None)?;
        let proposed = workspace_create_reservation(
            &intent.operation_key,
            &intent.fingerprint,
            &intent.proposed_workspace_id,
            &intent.owner_account_id,
        );
        let reservation = self
            .pool()
            .transact(async |tx| reserve(tx, &proposed).await)
            .await?;
        let reservation_key = reservation.operation_key.clone();
        let signing = tokio::task::spawn_blocking(move || {
            prepare_signing_material(materials.as_ref(), &reservation)
        })
        .await
        .map_err(|_| {
            Error::Store("Workspace signing material preparation did not finish".into())
        })??;
        let record = intent.into_bootstrap(&signing);
        self.pool()
            .transact(async |tx| bootstrap(tx, record, &signing, &reservation_key).await)
            .await
    }
}

async fn require_active_owner(tx: &Transaction<'_>, account: &str) -> Result<()> {
    lock_identities(tx, account, None).await?;
    let row = tx
        .query_opt(
            "SELECT a.kind, EXISTS (
                SELECT 1 FROM users u JOIN user_activations p USING (user_id)
                WHERE u.account_id = a.account_id
             ) FROM accounts a WHERE a.account_id = $1",
            &[&account],
        )
        .await
        .map_err(unavailable)?
        .ok_or_else(|| {
            Error::InvalidInput("Workspace owner must reference an existing user account".into())
        })?;
    if row.try_get::<_, &str>(0).map_err(unavailable)? != "user" {
        return Err(Error::InvalidInput(
            "Workspace owner must be a user account".into(),
        ));
    }
    if row.try_get::<_, bool>(1).map_err(unavailable)? {
        return Err(auth_error(
            "activation_required",
            "a pending account cannot own a Workspace",
        ));
    }
    Ok(())
}

const RESERVATION_SELECT: &str = "SELECT operation_key, request_fingerprint, operation_kind,
    workspace_id, key_id, private_material_ref, actor_account_id, state, created_at, completed_at
    FROM workspace_signing_identity_provisioning_operations WHERE operation_key = $1";

async fn read_reservation(
    tx: &Transaction<'_>,
    key: &str,
    lock: bool,
) -> Result<Option<WorkspaceSigningIdentityProvisioningOperation>> {
    let locked;
    let sql = if lock {
        locked = format!("{RESERVATION_SELECT} FOR UPDATE");
        locked.as_str()
    } else {
        RESERVATION_SELECT
    };
    tx.query_opt(sql, &[&key])
        .await
        .map_err(unavailable)?
        .map(|row| {
            Ok(WorkspaceSigningIdentityProvisioningOperation {
                operation_key: row.try_get(0)?,
                request_fingerprint: row.try_get(1)?,
                operation_kind: row.try_get(2)?,
                workspace_id: row.try_get(3)?,
                key_id: row.try_get(4)?,
                private_material_ref: row.try_get(5)?,
                actor_account_id: row.try_get(6)?,
                state: row.try_get(7)?,
                created_at: row.try_get(8)?,
                completed_at: row.try_get(9)?,
            })
        })
        .transpose()
        .map_err(unavailable)
}

async fn reserve(
    tx: &Transaction<'_>,
    proposed: &WorkspaceSigningIdentityProvisioningOperation,
) -> Result<WorkspaceSigningIdentityProvisioningOperation> {
    require_active_owner(tx, &proposed.actor_account_id).await?;
    if tx
        .execute(
            "INSERT INTO workspace_signing_identity_provisioning_operations (
             operation_key, request_fingerprint, operation_kind, workspace_id, key_id,
             private_material_ref, actor_account_id, state, created_at, completed_at
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, 'pending', $8, NULL)
         ON CONFLICT DO NOTHING",
            &[
                &proposed.operation_key,
                &proposed.request_fingerprint,
                &proposed.operation_kind,
                &proposed.workspace_id,
                &proposed.key_id,
                &proposed.private_material_ref,
                &proposed.actor_account_id,
                &proposed.created_at,
            ],
        )
        .await
        .map_err(unavailable)?
        == 1
    {
        return Ok(proposed.clone());
    }
    // A fresh READ COMMITTED snapshot sees the conflicting transaction's
    // committed reservation; never use this request's proposed UUID/key on retry.
    let existing = read_reservation(tx, &proposed.operation_key, false)
        .await?
        .ok_or_else(|| {
            Error::WorkspaceConfigConflict(
                "Workspace already has a signing identity provisioning operation".into(),
            )
        })?;
    if existing.request_fingerprint != proposed.request_fingerprint
        || existing.operation_kind != proposed.operation_kind
        || existing.actor_account_id != proposed.actor_account_id
    {
        return Err(Error::WorkspaceConfigConflict(
            "Workspace signing identity operation key was already used with different input".into(),
        ));
    }
    Ok(existing)
}

fn inconsistent_reservation() -> Error {
    Error::Store(
        "Workspace signing identity provisioning reservation is missing or inconsistent".into(),
    )
}

async fn bootstrap(
    tx: &Transaction<'_>,
    record: WorkspaceBootstrapRecord,
    signing: &WorkspaceSigningIdentityActivation,
    reservation_key: &str,
) -> Result<WorkspaceCreateResult> {
    let workspace = &record.workspace;
    // Hold this row until commit to serialize exact creates/replays; no I/O to
    // the material store happens under the lock.
    let reservation = read_reservation(tx, reservation_key, true)
        .await?
        .ok_or_else(inconsistent_reservation)?;
    if reservation.operation_kind != "workspace_create"
        || reservation.request_fingerprint != record.request_fingerprint
        || reservation.workspace_id != workspace.workspace_id
        || reservation.workspace_id != signing.workspace_id
        || reservation.actor_account_id != workspace.owner_account_id
        || reservation.key_id != signing.key_id
        || reservation.private_material_ref != signing.private_material_ref
    {
        return Err(inconsistent_reservation());
    }

    if let Some(row) = tx.query_opt(
        "SELECT request_fingerprint, workspace_id FROM workspace_create_operations WHERE operation_key = $1",
        &[&record.operation_key],
    ).await.map_err(unavailable)? {
        if row.try_get::<_, &str>(0).map_err(unavailable)? != record.request_fingerprint {
            return Err(Error::WorkspaceConfigConflict(
                "Workspace create operation key was already used with different input".into(),
            ));
        }
        if row.try_get::<_, &str>(1).map_err(unavailable)? != workspace.workspace_id {
            return Err(inconsistent_reservation());
        }
        // The reservation proves an exact request, not continuing access.
        // Replay returns current data; hold the Workspace and identity locks
        // from the authority check through the reads and commit.
        if !workspace_access_in_transaction(tx, &workspace.workspace_id, &reservation.actor_account_id)
            .await?
        {
            return Err(Error::WorkspacePermissionDenied("Workspace access required".into()));
        }
        if reservation.state != "completed" {
            return Err(Error::Store(
                "Workspace create replay lacks completed signing identity provisioning evidence".into(),
            ));
        }
        let persisted = tx.query_opt(
            "SELECT 1 FROM workspace_signing_identities WHERE workspace_id = $1 AND key_id = $2
             AND public_key = $3 AND public_key_fingerprint = $4 AND private_material_ref = $5
             AND state = 'active'",
            &[&signing.workspace_id, &signing.key_id, &signing.public_key,
              &signing.public_key_fingerprint, &signing.private_material_ref],
        ).await.map_err(unavailable)?;
        if persisted.is_none() {
            return Err(Error::Store(
                "Workspace create replay signing identity does not match persisted authority".into(),
            ));
        }
        validate_config(tx, &workspace.workspace_id).await?;
        let current = tx.query_one(
            "SELECT workspace_id, owner_account_id, display_name, state, created_at, updated_at
             FROM workspaces WHERE workspace_id = $1",
            &[&workspace.workspace_id],
        ).await.map_err(unavailable)?;
        let repository = match &record.repository {
            Some(initial) => read_repository(tx, &workspace.workspace_id, &initial.repository_key).await?,
            None => None,
        };
        return Ok(WorkspaceCreateResult {
            workspace: read_workspace(current)?,
            repository,
            request_fingerprint: record.request_fingerprint,
            replayed: true,
        });
    }

    // Recheck eligibility under locks after the independently durable reservation
    // and material creation; authority may have changed during their gap.
    require_active_owner(tx, &workspace.owner_account_id).await?;
    if tx.execute(
        "INSERT INTO workspaces (workspace_id, owner_account_id, display_name, state, created_at, updated_at)
         VALUES ($1, $2, $3, $4, $5, $6) ON CONFLICT (workspace_id) DO NOTHING",
        &[&workspace.workspace_id, &workspace.owner_account_id, &workspace.display_name,
          &workspace.state, &workspace.created_at, &workspace.updated_at],
    ).await.map_err(unavailable)? != 1 {
        return Err(Error::WorkspaceConfigConflict("Workspace identity already exists".into()));
    }
    super::worker_retention::seed_initial_policies(tx, Some(&workspace.workspace_id)).await?;
    tx.execute(
        "INSERT INTO subjektiv_memory_settings (workspace_id, language, created_at, updated_at)
         VALUES ($1, 'English', $2, $3)",
        &[
            &workspace.workspace_id,
            &workspace.created_at,
            &workspace.updated_at,
        ],
    )
    .await
    .map_err(unavailable)?;
    if let Some(repository) = &record.repository {
        insert_repository(tx, repository).await?;
    }
    insert_initial_config(tx, &workspace.workspace_id, &workspace.created_at).await?;
    tx.execute(
        "INSERT INTO workspace_resource_key_counters (workspace_id, resource_kind, next_sequence)
         VALUES ($1, 'ticket', 1), ($1, 'worker', 1)",
        &[&workspace.workspace_id],
    )
    .await
    .map_err(unavailable)?;
    validate_config(tx, &workspace.workspace_id).await?;
    tx.execute(
        "INSERT INTO workspace_signing_identities (
             workspace_id, key_id, algorithm, public_key, public_key_fingerprint,
             private_material_ref, state, created_at, provisioned_at, updated_at
         ) VALUES ($1, $2, 'ed25519', $3, $4, $5, 'active', $6, $7, $7)",
        &[
            &signing.workspace_id,
            &signing.key_id,
            &signing.public_key,
            &signing.public_key_fingerprint,
            &signing.private_material_ref,
            &workspace.created_at,
            &signing.provisioned_at,
        ],
    )
    .await
    .map_err(unavailable)?;
    tx.execute(
        "INSERT INTO workspace_signing_identity_audit (
             event_id, workspace_id, key_id, action, public_key_fingerprint, actor_account_id, created_at
         ) VALUES ($1, $2, $3, 'provisioned', $4, $5, $6)",
        &[&Uuid::now_v7().to_string(), &signing.workspace_id, &signing.key_id,
          &signing.public_key_fingerprint, &workspace.owner_account_id, &signing.provisioned_at],
    ).await.map_err(unavailable)?;
    if tx
        .execute(
            "UPDATE workspace_signing_identity_provisioning_operations
         SET state = 'completed', completed_at = $2 WHERE operation_key = $1 AND state = 'pending'",
            &[&reservation_key, &signing.provisioned_at],
        )
        .await
        .map_err(unavailable)?
        != 1
    {
        return Err(inconsistent_reservation());
    }
    tx.execute(
        "INSERT INTO workspace_create_operations (operation_key, request_fingerprint, workspace_id, created_at)
         VALUES ($1, $2, $3, $4)",
        &[&record.operation_key, &record.request_fingerprint, &workspace.workspace_id, &workspace.created_at],
    ).await.map_err(unavailable)?;
    Ok(WorkspaceCreateResult {
        workspace: record.workspace,
        repository: record.repository,
        request_fingerprint: record.request_fingerprint,
        replayed: false,
    })
}

async fn insert_repository(tx: &Transaction<'_>, repository: &RepositoryRecord) -> Result<()> {
    tx.execute(
        "INSERT INTO repositories (
             workspace_id, repository_id, repository_key, kind, provider, uri, source_kind,
             source_uri, default_ref, source_fingerprint, observed_status, observed_at, created_at, updated_at
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $6, $8, $9, $10, $11, $12, $13)",
        &[&repository.workspace_id, &repository.repository_id, &repository.repository_key,
          &repository.kind, &repository.provider, &repository.source.uri,
          &repository.source.kind.as_str(), &repository.default_ref, &repository.source_fingerprint,
          &repository.observed_status.as_str(), &repository.observed_at,
          &repository.created_at, &repository.updated_at],
    ).await.map_err(unavailable)?;
    Ok(())
}

pub(super) async fn read_repository(
    tx: &Transaction<'_>,
    workspace: &str,
    key: &str,
) -> Result<Option<RepositoryRecord>> {
    tx.query_opt(
        "SELECT workspace_id, repository_id, repository_key, kind, provider, source_kind, source_uri,
                default_ref, source_fingerprint, observed_status, observed_at, created_at, updated_at
         FROM repositories WHERE workspace_id = $1 AND repository_key = $2",
        &[&workspace, &key],
    ).await.map_err(unavailable)?
        .map(read_repository_row).transpose().map_err(unavailable)
}

fn read_repository_row(row: Row) -> std::result::Result<RepositoryRecord, tokio_postgres::Error> {
    let source_fingerprint = row.try_get(8)?;
    let mut source = RepositorySource {
        kind: RepositorySourceKind::parse(row.try_get::<_, &str>(5)?)
            .unwrap_or(RepositorySourceKind::Invalid),
        uri: row.try_get(6)?,
    };
    let mut observed_status = RepositoryObservedStatus::parse(row.try_get::<_, &str>(9)?)
        .unwrap_or(RepositoryObservedStatus::Invalid);
    if repository_source_fingerprint(&source) != source_fingerprint {
        source.kind = RepositorySourceKind::Invalid;
        observed_status = RepositoryObservedStatus::Invalid;
    }
    Ok(RepositoryRecord {
        workspace_id: row.try_get(0)?,
        repository_id: row.try_get(1)?,
        repository_key: row.try_get(2)?,
        kind: row.try_get(3)?,
        provider: row.try_get(4)?,
        source,
        default_ref: row.try_get(7)?,
        source_fingerprint,
        observed_status,
        observed_at: row.try_get(10)?,
        created_at: row.try_get(11)?,
        updated_at: row.try_get(12)?,
    })
}

async fn insert_initial_config(tx: &Transaction<'_>, workspace: &str, at: &str) -> Result<()> {
    let schema = crate::server::builtin_workspace_config_schema_registry().compose()?;
    let state = initial_state_with_schema(schema)?;
    let json_error = |e: serde_json::Error| Error::Store(e.to_string());
    let entrypoints = serde_json::to_string(&state.contract.entrypoints).map_err(json_error)?;
    let schema_bundle = serde_json::to_string(&state.contract.schema_bundle).map_err(json_error)?;
    let manifest = serde_json::to_string(&state.snapshot.entries).map_err(json_error)?;
    tx.execute(
        "INSERT INTO workspace_config_trees (
             workspace_id, content_digest, schema_version, entrypoints_json, decodal_version,
             import_policy_version, schema_bundle_json, toolchain_fingerprint, projection_digest, updated_at
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
        &[&workspace, &state.snapshot.digest, &i64::from(state.contract.schema_version), &entrypoints,
          &state.contract.decodal_version, &i64::from(state.contract.import_policy_version),
          &schema_bundle, &state.contract.fingerprint, &state.projection_digest, &at],
    ).await.map_err(unavailable)?;
    for entry in state.snapshot.entries.values() {
        tx.execute(
            "INSERT INTO workspace_config_entries (workspace_id, path, content_type, content, content_digest)
             VALUES ($1, $2, $3, $4, $5)",
            &[&workspace, &entry.path.as_str(), &content_type_label(entry.content_type),
              &entry.content, &entry.content_digest],
        ).await.map_err(unavailable)?;
    }
    tx.execute(
        "INSERT INTO workspace_config_tree_history (
             workspace_id, content_digest, toolchain_fingerprint, schema_bundle_json,
             projection_digest, manifest_json, created_at
         ) VALUES ($1, $2, $3, $4, $5, $6, $7)",
        &[
            &workspace,
            &state.snapshot.digest,
            &state.contract.fingerprint,
            &schema_bundle,
            &state.projection_digest,
            &manifest,
            &at,
        ],
    )
    .await
    .map_err(unavailable)?;
    Ok(())
}

async fn validate_config(tx: &Transaction<'_>, workspace: &str) -> Result<()> {
    read_config(tx, workspace).await.map(drop)
}

pub(super) async fn read_config(
    tx: &impl tokio_postgres::GenericClient,
    workspace: &str,
) -> Result<WorkspaceConfigState> {
    read_config_rows(tx, workspace, true).await
}

/// The caller already holds a repeatable-read, read-only snapshot.
pub(super) async fn read_config_snapshot(
    tx: &Transaction<'_>,
    workspace: &str,
) -> Result<WorkspaceConfigState> {
    read_config_rows(tx, workspace, false).await
}

async fn read_config_rows(
    tx: &impl tokio_postgres::GenericClient,
    workspace: &str,
    share_lock: bool,
) -> Result<WorkspaceConfigState> {
    const HEADER: &str = "SELECT content_digest, schema_version, entrypoints_json, decodal_version,
        import_policy_version, schema_bundle_json, toolchain_fingerprint, projection_digest
        FROM workspace_config_trees WHERE workspace_id = $1";
    let statement = if share_lock {
        format!("{HEADER} FOR SHARE")
    } else {
        HEADER.to_owned()
    };
    let row = tx
        .query_opt(&statement, &[&workspace])
        .await
        .map_err(unavailable)?
        .ok_or_else(|| Error::Store("Workspace config is missing".into()))?;
    let version = |index| -> Result<u32> {
        u32::try_from(row.try_get::<_, i64>(index).map_err(unavailable)?).map_err(|_| {
            Error::RegistryInconsistency("Workspace config version is out of range".into())
        })
    };
    let header = (
        row.try_get(0).map_err(unavailable)?,
        version(1_usize)?,
        row.try_get(2).map_err(unavailable)?,
        row.try_get(3).map_err(unavailable)?,
        version(4_usize)?,
        row.try_get(5).map_err(unavailable)?,
        row.try_get(6).map_err(unavailable)?,
        row.try_get(7).map_err(unavailable)?,
    );
    let entries = tx
        .query(
            "SELECT path, content_type, content, content_digest FROM workspace_config_entries
         WHERE workspace_id = $1 ORDER BY path COLLATE \"C\"",
            &[&workspace],
        )
        .await
        .map_err(unavailable)?
        .into_iter()
        .map(|r| Ok((r.try_get(0)?, r.try_get(1)?, r.try_get(2)?, r.try_get(3)?)))
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(unavailable)?;
    decode_materialized_state(workspace, header, entries)
}

impl PostgresCatalog {
    /// Fence the protected read with the verified binding generation and
    /// current Workspace activity. Share the row locks with other readers.
    pub(crate) async fn read_runtime_config(
        &self,
        workspace: &str,
        source: &crate::worker_source::VerifiedRuntimeRequestSource,
        profile: &str,
    ) -> Result<(
        String,
        WorkspaceConfigState,
        Option<worker_runtime::config_bundle::ConfigBundle>,
    )> {
        self.pool()
            .transact(async |tx| {
                let row = tx
                    .query_opt(
                        "SELECT w.created_at, b.base_url FROM workspaces w
                 JOIN workspace_runtime_bindings b USING (workspace_id)
                 WHERE w.workspace_id = $1 AND w.state = 'active' AND b.runtime_id = $2
                   AND b.binding_id = $3 AND b.revoked_at IS NULL
                   AND b.authentication_mode = 'workspace_identity'
                   AND NOT EXISTS (SELECT 1 FROM legacy_workspace_runtime_bindings l
                       WHERE l.workspace_id=b.workspace_id AND l.runtime_id=b.runtime_id AND NOT l.reauthorized)
                 FOR SHARE OF b, w",
                        &[
                            &workspace,
                            &source.runtime_id,
                            &source.authentication_binding_id,
                        ],
                    )
                    .await
                    .map_err(unavailable)?
                    .ok_or_else(|| {
                        Error::WorkspacePermissionDenied(
                            "Current Runtime binding and active Workspace required".into(),
                        )
                    })?;
                if self.pool().local_runtime_bindings_only {
                    let origin: &str = row.try_get(1).map_err(unavailable)?;
                    if !super::admits_local_runtime_binding(&source.runtime_id, origin, "workspace_identity") {
                        return Err(Error::WorkspacePermissionDenied(
                            "Current local Runtime binding required".into(),
                        ));
                    }
                }
                let created_at = row.try_get(0).map_err(unavailable)?;
                let frozen = super::backend_job_allocation::read_domain_launch_bundle(tx, workspace, &source.runtime_id, profile).await?;
                Ok((created_at, read_config(tx, workspace).await?, frozen))
            })
            .await
    }
}

impl PostgresCatalog {
    pub(crate) async fn read_subject_worker_launch_config(
        self: &std::sync::Arc<Self>,
        workspace: &str,
        source: &crate::worker_source::VerifiedRuntimeRequestSource,
    ) -> Result<(String, WorkspaceConfigState)> {
        self.require_subject_create_authority(workspace, source)
            .await?;
        self.pool().transact(async |tx| {
            let row = tx.query_opt("SELECT created_at FROM workspaces WHERE workspace_id=$1 AND state='active' FOR SHARE", &[&workspace]).await.map_err(unavailable)?
                .ok_or_else(|| Error::WorkspacePermissionDenied("Active Workspace required".into()))?;
            Ok((row.try_get(0).map_err(unavailable)?, read_config(tx, workspace).await?))
        }).await
    }

    pub(crate) async fn read_account_worker_launch_config(
        &self,
        workspace: &str,
        issuer: &str,
    ) -> Result<(String, WorkspaceConfigState)> {
        self.pool().transact(async |tx| {
            if !super::membership::workspace_access_in_transaction(tx, workspace, issuer).await? {
                return Err(Error::WorkspacePermissionDenied("Workspace membership required".into()));
            }
            let row = tx.query_opt(
                "SELECT created_at FROM workspaces WHERE workspace_id=$1 AND state='active' FOR SHARE",
                &[&workspace],
            ).await.map_err(unavailable)?.ok_or_else(||
                Error::WorkspacePermissionDenied("Active Workspace required".into()))?;
            let created_at = row.try_get(0).map_err(unavailable)?;
            Ok((created_at, read_config(tx, workspace).await?))
        }).await
    }
}
