//! Runtime key storage. The caller binds the authenticated actor; storage
//! checks current ownership in the mutation transaction. Revocation does not
//! imply physical removal. Registering a signer does not publish a live
//! Runtime or permit lifecycle dispatch.

use server_api::RequestActor;
use tokio_postgres::{Row, Transaction, error::SqlState};

use super::{PostgresProofStore, catalog::PostgresCatalog, unavailable};
use crate::{
    Error, Result,
    store::{
        RuntimeRemovalOperation, RuntimeRemovalOperationState, WorkspaceRuntimeAuthenticationMode,
        WorkspaceRuntimeBinding, WorkspaceRuntimeBindingAuditRecord,
        WorkspaceRuntimeBindingMutation, WorkspaceSigningIdentityRecord, new_runtime_binding_id,
        normalize_workspace_runtime_binding_key, validate_identifier, validate_non_empty,
        validate_runtime_base_url,
    },
};

use WorkspaceRuntimeBindingMutation as Mutation;

type MutationResult = (Mutation, WorkspaceRuntimeBinding);

impl PostgresProofStore {
    pub(in crate::worker_source::runtime_request) async fn put_workspace_runtime_binding_key(
        &self,
        proposed: WorkspaceRuntimeBinding,
        expected: Option<&str>,
        actor: &RequestActor,
    ) -> Result<MutationResult> {
        self.put_runtime_binding(proposed, expected, actor, None)
            .await
    }

    async fn put_runtime_binding(
        &self,
        mut proposed: WorkspaceRuntimeBinding,
        expected: Option<&str>,
        actor: &RequestActor,
        first_registration: Option<
            &dyn crate::workspace_signing_identity::WorkspaceSigningMaterialStore,
        >,
    ) -> Result<MutationResult> {
        validate_identifier("workspace_id", &proposed.workspace_id)?;
        validate_identifier("runtime_id", &proposed.runtime_id)?;
        validate_identifier("actor_account_id", &actor.account_id)?;
        validate_identifier("actor_user_id", &actor.user_id)?;
        validate_non_empty("runtime display_name", &proposed.display_name)?;
        validate_runtime_base_url(&proposed.base_url)?;
        validate_non_empty("updated_at", &proposed.updated_at)?;
        normalize_workspace_runtime_binding_key(&mut proposed)?;
        self.0
            .transact(async move |tx| {
                require_current_owner(tx, &proposed.workspace_id, actor).await?;
                if let Some(materials) = first_registration {
                    require_registration_signing_identity(tx, &proposed.workspace_id, materials)
                        .await?;
                }
                if self.0.catalog_identity.is_some() {
                    require_runtime_not_removing(tx, &proposed.runtime_id).await?;
                }
                put_binding(
                    tx,
                    proposed,
                    expected,
                    &actor.account_id,
                    first_registration.is_some(),
                )
                .await
            })
            .await
    }

    #[cfg(test)]
    pub(in crate::worker_source::runtime_request) async fn revoke_workspace_runtime_binding_key(
        &self,
        workspace: &str,
        runtime: &str,
        expected: &str,
        actor: &RequestActor,
        revoked_at: &str,
    ) -> Result<MutationResult> {
        self.revoke_binding(workspace, runtime, expected, actor, revoked_at, false)
            .await
    }

    async fn revoke_binding(
        &self,
        workspace: &str,
        runtime: &str,
        expected: &str,
        actor: &RequestActor,
        revoked_at: &str,
        drive_fenced: bool,
    ) -> Result<MutationResult> {
        validate_identifier("workspace_id", workspace)?;
        validate_identifier("runtime_id", runtime)?;
        validate_identifier("actor_account_id", &actor.account_id)?;
        validate_identifier("actor_user_id", &actor.user_id)?;
        validate_non_empty("revoked_at", revoked_at)?;
        self.0
            .transact(async |tx| {
                if !drive_fenced && self.0.catalog_identity.is_some() {
                    super::drive::require_no_drive_placement(tx).await?;
                }
                require_current_owner(tx, workspace, actor).await?;
                if self.0.catalog_identity.is_some() {
                    require_runtime_not_removing(tx, runtime).await?;
                }
                let mut existing =
                    lock_binding(tx, workspace, runtime).await?.ok_or_else(|| {
                        Error::RuntimeBindingNotFound {
                            runtime_id: runtime.to_owned(),
                        }
                    })?;
                if expected != existing.binding_id {
                    return Err(generation_conflict(
                        Some(expected),
                        Some(&existing.binding_id),
                    ));
                }
                if existing.revoked_at.is_some() {
                    return Ok((Mutation::Unchanged, existing));
                }
                existing.binding_id = new_runtime_binding_id();
                existing.updated_at = revoked_at.to_owned();
                existing.revoked_at = Some(existing.updated_at.clone());
                tx.execute(
                    "UPDATE workspace_runtime_bindings SET revoked_at = $3, updated_at = $3,
                       binding_id = $4 WHERE workspace_id = $1 AND runtime_id = $2",
                    &[&workspace, &runtime, &revoked_at, &existing.binding_id],
                )
                .await
                .map_err(unavailable)?;
                audit(
                    tx,
                    &existing,
                    &actor.account_id,
                    Mutation::Revoked,
                    Some(&existing.public_key_fingerprint),
                )
                .await?;
                Ok((Mutation::Revoked, existing))
            })
            .await
    }
}

/// The Workspace scopes replay authority, not the imported Runtime-wide lease.
async fn require_runtime_not_removing(tx: &Transaction<'_>, runtime: &str) -> Result<()> {
    if tx
        .query_opt(
            "SELECT 1 FROM legacy_runtime_removal_operations
             WHERE runtime_id=$1 AND state IN ('pending', 'cleanup_pending')",
            &[&runtime],
        )
        .await
        .map_err(unavailable)?
        .is_some()
    {
        return Err(Error::RuntimeBindingConflict(
            "runtime_removal_in_progress".into(),
        ));
    }
    Ok(())
}

pub(super) async fn put_binding_in_transaction(
    tx: &Transaction<'_>,
    proposed: WorkspaceRuntimeBinding,
    expected: Option<&str>,
    actor: &str,
    first_registration: bool,
) -> Result<MutationResult> {
    require_runtime_not_removing(tx, &proposed.runtime_id).await?;
    put_binding(tx, proposed, expected, actor, first_registration).await
}

async fn put_binding(
    tx: &Transaction<'_>,
    mut proposed: WorkspaceRuntimeBinding,
    expected: Option<&str>,
    actor: &str,
    first_registration: bool,
) -> Result<MutationResult> {
    let existing = lock_binding(tx, &proposed.workspace_id, &proposed.runtime_id).await?;
    if let Some(existing) = existing {
        return admitted_existing_key(tx, existing, proposed, expected, actor, first_registration)
            .await;
    }
    if expected.is_some() {
        return Err(generation_conflict(expected, None));
    }
    proposed.binding_id = new_runtime_binding_id();
    proposed.revoked_at = None;
    let created = tx.execute(
                    "INSERT INTO workspace_runtime_bindings (
                       workspace_id, runtime_id, display_name, base_url, public_key,
                       public_key_fingerprint, binding_id, authentication_mode, created_at, updated_at
                     ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10) ON CONFLICT DO NOTHING",
                    &[&proposed.workspace_id, &proposed.runtime_id, &proposed.display_name,
                      &proposed.base_url, &proposed.public_key, &proposed.public_key_fingerprint,
                      &proposed.binding_id, &proposed.authentication_mode.as_str(),
                      &proposed.created_at, &proposed.updated_at],
                ).await.map_err(unavailable)?;
    if created == 1 {
        audit(tx, &proposed, actor, Mutation::Created, None).await?;
        return Ok((Mutation::Created, proposed));
    }
    // A conflicting insert was not applied. A fresh READ COMMITTED
    // statement can see the winner of the runtime-key conflict;
    // the same-value case still returns its generation, no audit.
    if let Some(existing) = lock_binding(tx, &proposed.workspace_id, &proposed.runtime_id).await? {
        return admitted_existing_key(tx, existing, proposed, expected, actor, first_registration)
            .await;
    }
    // The only other unique key is the Workspace fingerprint.
    Err(fingerprint_conflict(&proposed.public_key_fingerprint))
}

/// Mirror the Host's active user-owner policy, not membership or the audit FK.
/// Check it before exposing even an unchanged binding or a CAS conflict. Take
/// shared locks in catalog order and keep them through binding/audit commit;
/// a different Runtime owned by the same actor can take those locks too.
pub(super) async fn require_current_owner(
    tx: &Transaction<'_>,
    workspace: &str,
    actor: &RequestActor,
) -> Result<()> {
    require_current_owner_for(
        tx,
        workspace,
        actor,
        "Runtime trust changes require the active Workspace owner account",
    )
    .await
}

pub(super) async fn require_current_owner_for(
    tx: &Transaction<'_>,
    workspace: &str,
    actor: &RequestActor,
    message: &str,
) -> Result<()> {
    let denied = || Error::WorkspacePermissionDenied(message.into());
    tx.query_opt(
        "SELECT 1 FROM workspaces
         WHERE workspace_id = $1 AND owner_account_id = $2 AND state = 'active' FOR SHARE",
        &[&workspace, &actor.account_id],
    )
    .await
    .map_err(unavailable)?
    .ok_or_else(denied)?;
    tx.query_opt(
        "SELECT 1 FROM accounts WHERE account_id = $1 AND kind = 'user' FOR SHARE",
        &[&actor.account_id],
    )
    .await
    .map_err(unavailable)?
    .ok_or_else(denied)?;
    tx.query_opt(
        "SELECT 1 FROM users WHERE user_id = $1 AND account_id = $2 FOR SHARE",
        &[&actor.user_id, &actor.account_id],
    )
    .await
    .map_err(unavailable)?
    .ok_or_else(denied)?;
    // A READ COMMITTED statement that waited for the user lock still has its
    // pre-wait snapshot for other rows. Read pending status in a new statement
    // after acquiring that lock, which also fences new issuance until commit.
    if tx
        .query_opt(
            "SELECT 1 FROM user_activations WHERE user_id = $1",
            &[&actor.user_id],
        )
        .await
        .map_err(unavailable)?
        .is_some()
    {
        return Err(denied());
    }
    Ok(())
}

async fn lock_binding(
    tx: &Transaction<'_>,
    workspace: &str,
    runtime: &str,
) -> Result<Option<WorkspaceRuntimeBinding>> {
    tx.query_opt(
        "SELECT workspace_id, runtime_id, display_name, base_url, public_key, public_key_fingerprint,
                binding_id, authentication_mode, created_at, updated_at, revoked_at
           FROM workspace_runtime_bindings WHERE workspace_id = $1 AND runtime_id = $2 FOR UPDATE",
        &[&workspace, &runtime],
    ).await.map_err(unavailable)?.map(read_binding).transpose()
}

pub(super) fn read_binding(row: Row) -> Result<WorkspaceRuntimeBinding> {
    let mode: &str = row.try_get(7).map_err(unavailable)?;
    Ok(WorkspaceRuntimeBinding {
        workspace_id: row.try_get(0).map_err(unavailable)?,
        runtime_id: row.try_get(1).map_err(unavailable)?,
        display_name: row.try_get(2).map_err(unavailable)?,
        base_url: row.try_get(3).map_err(unavailable)?,
        public_key: row.try_get(4).map_err(unavailable)?,
        public_key_fingerprint: row.try_get(5).map_err(unavailable)?,
        binding_id: row.try_get(6).map_err(unavailable)?,
        authentication_mode: match mode {
            "legacy_server_issuer" => WorkspaceRuntimeAuthenticationMode::LegacyServerIssuer,
            "workspace_identity" => WorkspaceRuntimeAuthenticationMode::WorkspaceIdentity,
            _ => return Err(Error::DbExecutorUnavailable),
        },
        created_at: row.try_get(8).map_err(unavailable)?,
        updated_at: row.try_get(9).map_err(unavailable)?,
        revoked_at: row.try_get(10).map_err(unavailable)?,
    })
}

async fn admitted_existing_key(
    tx: &Transaction<'_>,
    existing: WorkspaceRuntimeBinding,
    proposed: WorkspaceRuntimeBinding,
    expected: Option<&str>,
    actor: &str,
    first_registration: bool,
) -> Result<MutationResult> {
    if first_registration
        && is_quarantined(tx, &existing.workspace_id, &existing.runtime_id).await?
    {
        return Err(Error::RuntimeBindingConflict(
            "Historical Runtime registration requires separate reauthorization".into(),
        ));
    }
    update_key(tx, existing, proposed, expected, actor).await
}

async fn is_quarantined(tx: &Transaction<'_>, workspace: &str, runtime: &str) -> Result<bool> {
    Ok(tx
        .query_opt(
            "SELECT 1 FROM legacy_workspace_runtime_bindings
        WHERE workspace_id=$1 AND runtime_id=$2 AND NOT reauthorized FOR UPDATE",
            &[&workspace, &runtime],
        )
        .await
        .map_err(unavailable)?
        .is_some())
}

async fn update_key(
    tx: &Transaction<'_>,
    existing: WorkspaceRuntimeBinding,
    mut proposed: WorkspaceRuntimeBinding,
    expected: Option<&str>,
    actor: &str,
) -> Result<MutationResult> {
    let actual = Some(existing.binding_id.as_str());
    if expected.is_some() && expected != actual {
        return Err(generation_conflict(expected, actual));
    }
    if existing.revoked_at.is_none()
        && existing.display_name == proposed.display_name
        && existing.base_url == proposed.base_url
        && existing.public_key == proposed.public_key
        && existing.public_key_fingerprint == proposed.public_key_fingerprint
        && existing.authentication_mode == proposed.authentication_mode
    {
        return Ok((Mutation::Unchanged, existing));
    }
    if expected != actual {
        return Err(generation_conflict(expected, actual));
    }
    let action = if existing.revoked_at.is_some() {
        Mutation::Reactivated
    } else {
        Mutation::Replaced
    };
    proposed.binding_id = new_runtime_binding_id();
    proposed.created_at = existing.created_at;
    proposed.revoked_at = None;
    tx.execute(
        "UPDATE workspace_runtime_bindings SET display_name = $3, base_url = $4, public_key = $5,
           public_key_fingerprint = $6, binding_id = $7, authentication_mode = $8,
           updated_at = $9, revoked_at = NULL WHERE workspace_id = $1 AND runtime_id = $2",
        &[
            &proposed.workspace_id,
            &proposed.runtime_id,
            &proposed.display_name,
            &proposed.base_url,
            &proposed.public_key,
            &proposed.public_key_fingerprint,
            &proposed.binding_id,
            &proposed.authentication_mode.as_str(),
            &proposed.updated_at,
        ],
    )
    .await
    .map_err(|err| match err.as_db_error() {
        Some(db)
            if *db.code() == SqlState::UNIQUE_VIOLATION
                && db.constraint() == Some("workspace_runtime_bindings_fingerprint_unique") =>
        {
            fingerprint_conflict(&proposed.public_key_fingerprint)
        }
        _ => unavailable(err),
    })?;
    audit(
        tx,
        &proposed,
        actor,
        action,
        Some(&existing.public_key_fingerprint),
    )
    .await?;
    Ok((action, proposed))
}

async fn audit(
    tx: &Transaction<'_>,
    binding: &WorkspaceRuntimeBinding,
    actor: &str,
    action: Mutation,
    old: Option<&str>,
) -> Result<()> {
    let (action, new) = match action {
        Mutation::Created => ("created", Some(binding.public_key_fingerprint.as_str())),
        Mutation::Replaced => ("replaced", Some(binding.public_key_fingerprint.as_str())),
        Mutation::Reactivated => ("reactivated", Some(binding.public_key_fingerprint.as_str())),
        Mutation::Revoked => ("revoked", None),
        Mutation::Unchanged => return Ok(()),
    };
    tx.execute(
        "INSERT INTO workspace_runtime_binding_audit
           (workspace_id, runtime_id, actor_account_id, action, old_fingerprint, new_fingerprint, binding_id, at)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8)",
        &[&binding.workspace_id, &binding.runtime_id, &actor, &action, &old, &new,
          &binding.binding_id, &binding.updated_at],
    ).await.map_err(unavailable)?;
    Ok(())
}

fn generation_conflict(expected: Option<&str>, actual: Option<&str>) -> Error {
    Error::RuntimeBindingIdConflict {
        expected: expected.map(str::to_owned),
        actual: actual.map(str::to_owned),
    }
}

fn fingerprint_conflict(fingerprint: &str) -> Error {
    Error::RuntimeBindingFingerprintConflict {
        fingerprint: fingerprint.to_owned(),
    }
}

async fn require_registration_signing_identity(
    tx: &Transaction<'_>,
    workspace: &str,
    materials: &dyn crate::workspace_signing_identity::WorkspaceSigningMaterialStore,
) -> Result<()> {
    let identity = active_signing_identity(tx, workspace).await?;
    crate::workspace_signing_identity::validated_signing_key(materials, &identity)?;
    Ok(())
}

pub(super) async fn active_signing_identity(
    tx: &Transaction<'_>,
    workspace: &str,
) -> Result<WorkspaceSigningIdentityRecord> {
    let row = tx
        .query_opt(
            "SELECT key_id,algorithm,public_key,public_key_fingerprint,private_material_ref,
        state,created_at,provisioned_at,updated_at FROM workspace_signing_identities
        WHERE workspace_id=$1 AND state='active' FOR SHARE",
            &[&workspace],
        )
        .await
        .map_err(unavailable)?
        .ok_or_else(|| {
            Error::InvalidInput(
                "An active Workspace signing identity is required before registering a Runtime"
                    .into(),
            )
        })?;
    Ok(WorkspaceSigningIdentityRecord {
        workspace_id: workspace.into(),
        key_id: row.try_get(0).map_err(unavailable)?,
        algorithm: row.try_get(1).map_err(unavailable)?,
        public_key: row.try_get(2).map_err(unavailable)?,
        public_key_fingerprint: row.try_get(3).map_err(unavailable)?,
        private_material_ref: row.try_get(4).map_err(unavailable)?,
        state: row.try_get(5).map_err(unavailable)?,
        created_at: row.try_get(6).map_err(unavailable)?,
        provisioned_at: row.try_get(7).map_err(unavailable)?,
        updated_at: row.try_get(8).map_err(unavailable)?,
    })
}

impl PostgresCatalog {
    /// Return only the imported receipt; even a pending or failed receipt must
    /// not reserve, dispatch, continue, or complete a Runtime removal.
    pub(crate) async fn replay_legacy_runtime_removal(
        &self,
        workspace: &str,
        runtime: &str,
        actor: &RequestActor,
        operation_id: &str,
        expected_binding_id: &str,
    ) -> Result<RuntimeRemovalOperation> {
        self.pool()
            .transact(async |tx| {
                require_current_owner_for(
                    tx,
                    workspace,
                    actor,
                    "Runtime removal requires the active Workspace owner account",
                )
                .await?;
                let row = tx
                    .query_opt(
                        "SELECT runtime_id, request_fingerprint, expected_binding_id, config_digest,
                                state, failure_category, binding_removed, runtime_registration_removed,
                                created_at, updated_at, completed_at
                         FROM legacy_runtime_removal_operations
                         WHERE workspace_id=$1 AND operation_id=$2",
                        &[&workspace, &operation_id],
                    )
                    .await
                    .map_err(unavailable)?
                    .ok_or_else(|| Error::InvalidRecordId(operation_id.into()))?;
                let stored_runtime: &str = row.try_get(0).map_err(unavailable)?;
                let fingerprint: String = row.try_get(1).map_err(unavailable)?;
                let stored_binding: &str = row.try_get(2).map_err(unavailable)?;
                let expected_fingerprint =
                    crate::server::runtime_removal_fingerprint(workspace, runtime, expected_binding_id);
                if stored_runtime != runtime
                    || stored_binding != expected_binding_id
                    || fingerprint != expected_fingerprint
                {
                    return Err(Error::RuntimeBindingConflict(
                        "runtime_removal_operation_id_reused".into(),
                    ));
                }
                let state: &str = row.try_get(4).map_err(unavailable)?;
                let state = match state {
                    "pending" => RuntimeRemovalOperationState::Pending,
                    "cleanup_pending" => RuntimeRemovalOperationState::CleanupPending,
                    "succeeded" => RuntimeRemovalOperationState::Succeeded,
                    "failed" => RuntimeRemovalOperationState::Failed,
                    _ => return Err(Error::DbExecutorUnavailable),
                };
                Ok(RuntimeRemovalOperation {
                    operation_id: operation_id.into(),
                    workspace_id: workspace.into(),
                    runtime_id: stored_runtime.into(),
                    request_fingerprint: fingerprint,
                    expected_binding_id: stored_binding.into(),
                    config_digest: row.try_get(3).map_err(unavailable)?,
                    state,
                    failure_category: row.try_get(5).map_err(unavailable)?,
                    binding_removed: row.try_get::<_, i32>(6).map_err(unavailable)? == 1,
                    runtime_registration_removed: row.try_get::<_, Option<i32>>(7)
                        .map_err(unavailable)?.map(|removed| removed == 1),
                    created_at: row.try_get(8).map_err(unavailable)?,
                    updated_at: row.try_get(9).map_err(unavailable)?,
                    completed_at: row.try_get(10).map_err(unavailable)?,
                })
            })
            .await
    }

    /// Admit an initial owner registration (or an unchanged observation).
    /// No rotation, reactivation or imported-key replacement is implied.
    pub(crate) async fn register_local_runtime_key(
        &self,
        proposed: WorkspaceRuntimeBinding,
        actor: &RequestActor,
        materials: &dyn crate::workspace_signing_identity::WorkspaceSigningMaterialStore,
    ) -> Result<MutationResult> {
        if !super::admits_local_runtime_binding(
            &proposed.runtime_id,
            &proposed.base_url,
            proposed.authentication_mode.as_str(),
        ) {
            return Err(Error::InvalidInput(
                "A local Workspace Runtime registration is required".into(),
            ));
        }
        self.authority()
            .put_runtime_binding(proposed, None, actor, Some(materials))
            .await
    }

    /// Read destination and signer metadata from one current snapshot. The
    /// expected binding includes its endpoint, trust key and generation.
    pub(crate) async fn outbound_runtime_signing_identity(
        &self,
        expected: &WorkspaceRuntimeBinding,
    ) -> Result<Option<WorkspaceSigningIdentityRecord>> {
        if expected.authentication_mode != WorkspaceRuntimeAuthenticationMode::WorkspaceIdentity
            || expected.revoked_at.is_some()
        {
            return Ok(None);
        }
        self.pool().transact(async |tx| {
            let row = tx.query_opt(
                "SELECT b.workspace_id,b.runtime_id,b.display_name,b.base_url,b.public_key,
                        b.public_key_fingerprint,b.binding_id,b.authentication_mode,
                        b.created_at,b.updated_at,b.revoked_at,
                        i.key_id,i.algorithm,i.public_key,i.public_key_fingerprint,
                        i.private_material_ref,i.state,i.created_at,i.provisioned_at,i.updated_at
                   FROM workspace_runtime_bindings b
                   JOIN workspaces w ON w.workspace_id=b.workspace_id AND w.state='active'
                   JOIN workspace_signing_identities i ON i.workspace_id=b.workspace_id AND i.state='active'
                  WHERE b.workspace_id=$1 AND b.runtime_id=$2 AND b.revoked_at IS NULL
                    AND NOT EXISTS (SELECT 1 FROM legacy_runtime_removal_operations r
                      WHERE r.runtime_id=b.runtime_id AND r.state IN ('pending', 'cleanup_pending'))
                    AND NOT EXISTS (SELECT 1 FROM legacy_workspace_runtime_bindings l
                      WHERE l.workspace_id=b.workspace_id AND l.runtime_id=b.runtime_id AND NOT l.reauthorized)",
                &[&expected.workspace_id, &expected.runtime_id],
            ).await.map_err(unavailable)?;
            let Some(row) = row else { return Ok(None) };
            let identity = WorkspaceSigningIdentityRecord {
                workspace_id: row.try_get(0).map_err(unavailable)?,
                key_id: row.try_get(11).map_err(unavailable)?,
                algorithm: row.try_get(12).map_err(unavailable)?,
                public_key: row.try_get(13).map_err(unavailable)?,
                public_key_fingerprint: row.try_get(14).map_err(unavailable)?,
                private_material_ref: row.try_get(15).map_err(unavailable)?,
                state: row.try_get(16).map_err(unavailable)?,
                created_at: row.try_get(17).map_err(unavailable)?,
                provisioned_at: row.try_get(18).map_err(unavailable)?,
                updated_at: row.try_get(19).map_err(unavailable)?,
            };
            Ok((read_binding(row)? == *expected).then_some(identity))
        }).await
    }

    /// Reconnect only a historical binding through the existing owner CAS.
    /// The caller is the offline (no attached Runtime) product route; the
    /// next startup still requires exact, explicit loopback configuration.
    pub(crate) async fn replace_imported_runtime_key(
        &self,
        mut proposed: WorkspaceRuntimeBinding,
        expected: &str,
        actor: &RequestActor,
        materials: &dyn crate::workspace_signing_identity::WorkspaceSigningMaterialStore,
    ) -> Result<WorkspaceRuntimeBinding> {
        normalize_workspace_runtime_binding_key(&mut proposed)?;
        self.pool().transact(async move |tx| {
            let workspace = proposed.workspace_id.as_str();
            let runtime = proposed.runtime_id.as_str();
            require_current_owner(tx, workspace, actor).await?;
            require_runtime_not_removing(tx, runtime).await?;
            // Serialize this cold-registration workflow across Workspaces: the
            // isolated Server can start with at most one currently trusted source.
            tx.query_one("SELECT 1 FROM catalog_identity WHERE singleton FOR UPDATE", &[])
                .await.map_err(unavailable)?;
            let existing = lock_binding(tx, workspace, runtime).await?
                .ok_or_else(|| Error::RuntimeBindingNotFound { runtime_id: runtime.into() })?;
            if existing.binding_id != expected {
                return Err(generation_conflict(Some(expected), Some(&existing.binding_id)));
            }
            let quarantined = is_quarantined(tx, workspace, runtime).await?;
            if !quarantined || existing.authentication_mode != WorkspaceRuntimeAuthenticationMode::WorkspaceIdentity
                || proposed.authentication_mode != WorkspaceRuntimeAuthenticationMode::WorkspaceIdentity
                || existing.public_key_fingerprint == proposed.public_key_fingerprint
            {
                return Err(Error::RuntimeBindingConflict("A new key for the same quarantined Runtime registration is required".into()));
            }
            let already_connected: bool = tx.query_one("SELECT EXISTS(
                SELECT 1 FROM workspace_runtime_bindings b JOIN workspaces w USING (workspace_id)
                WHERE w.state='active' AND b.revoked_at IS NULL AND b.authentication_mode='workspace_identity'
                AND NOT EXISTS (SELECT 1 FROM legacy_runtime_removal_operations r
                  WHERE r.runtime_id=b.runtime_id AND r.state IN ('pending', 'cleanup_pending'))
                AND NOT EXISTS (SELECT 1 FROM legacy_workspace_runtime_bindings l
                  WHERE (l.workspace_id,l.runtime_id)=(b.workspace_id,b.runtime_id) AND NOT l.reauthorized))", &[])
                .await.map_err(unavailable)?.try_get(0).map_err(unavailable)?;
            if already_connected {
                return Err(Error::RuntimeBindingConflict("The isolated catalog supports one trusted Runtime source".into()));
            }
            require_registration_signing_identity(tx, workspace, materials).await?;
            let (_, binding) = update_key(tx, existing, proposed, Some(expected), &actor.account_id).await?;
            tx.execute("UPDATE legacy_workspace_runtime_bindings SET reauthorized=TRUE
                WHERE workspace_id=$1 AND runtime_id=$2 AND NOT reauthorized", &[&binding.workspace_id, &binding.runtime_id])
                .await.map_err(unavailable)?;
            Ok(binding)
        }).await
    }

    pub(crate) async fn revoke_runtime_trust(
        self: &std::sync::Arc<Self>,
        workspace: &str,
        runtime: &str,
        actor: &RequestActor,
        expected_binding_id: &str,
    ) -> Result<(
        WorkspaceRuntimeBinding,
        Vec<server_api::RuntimeTrustAuditEntry>,
    )> {
        let catalog = self.clone();
        let runtime_id = runtime.to_owned();
        let actor_owned = actor.clone();
        let expected = expected_binding_id.to_owned();
        let fenced = self.drive.is_some();
        let (_, revoked) = self
            .drive_authority_change(workspace.to_owned(), move |workspace| async move {
                catalog
                    .authority()
                    .revoke_binding(
                        &workspace,
                        &runtime_id,
                        &expected,
                        &actor_owned,
                        &crate::auth::now_rfc3339(),
                        fenced,
                    )
                    .await
            })
            .await?;
        // Observing the acknowledged generation and its audit is separate from
        // the committed decision. A failed read must not claim a rollback.
        self.pool()
            .transact(async |tx| {
                require_current_owner(tx, workspace, actor).await?;
                let binding = lock_binding(tx, workspace, runtime)
                    .await?
                    .filter(|current| {
                        current.binding_id == revoked.binding_id && current.revoked_at.is_some()
                    })
                    .ok_or(crate::RuntimeMutationFollowUpFailure::RevocationObservation)?;
                let audit = tx.query(
                "SELECT actor_account_id,action,old_fingerprint,new_fingerprint,binding_id,at
                 FROM workspace_runtime_binding_audit WHERE workspace_id=$1 AND runtime_id=$2
                 ORDER BY at COLLATE \"C\" DESC,binding_id COLLATE \"C\" DESC LIMIT 20",
                &[&workspace, &runtime],
            ).await.map_err(unavailable)?;
                let audit = audit
                    .into_iter()
                    .map(|row| {
                        crate::server::project_runtime_trust_audit(
                            WorkspaceRuntimeBindingAuditRecord {
                                workspace_id: workspace.into(),
                                runtime_id: runtime.into(),
                                actor_account_id: row.try_get(0).map_err(unavailable)?,
                                action: row.try_get(1).map_err(unavailable)?,
                                old_fingerprint: row.try_get(2).map_err(unavailable)?,
                                new_fingerprint: row.try_get(3).map_err(unavailable)?,
                                binding_id: row.try_get(4).map_err(unavailable)?,
                                at: row.try_get(5).map_err(unavailable)?,
                            },
                        )
                    })
                    .collect::<Result<Vec<_>>>()?;
                Ok((binding, audit))
            })
            .await
            .map_err(|_| crate::RuntimeMutationFollowUpFailure::RevocationObservation.into())
    }

    pub(crate) async fn observe_runtime_trust_for_owner(
        &self,
        workspace: &str,
        runtime: &str,
        actor: &RequestActor,
    ) -> Result<Option<WorkspaceRuntimeBinding>> {
        self.pool()
            .transact(async |tx| {
                require_current_owner(tx, workspace, actor).await?;
                lock_binding(tx, workspace, runtime).await
            })
            .await
    }
}
