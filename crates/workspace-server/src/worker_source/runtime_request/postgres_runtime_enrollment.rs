//! Runtime enrollment receipts share the current binding/audit transaction.

use chrono::Utc;
use server_api::{
    RequestActor, RuntimeEnrollment, RuntimeEnrollmentDecision, RuntimeEnrollmentIntent,
    RuntimeEnrollmentState, runtime_enrollment_id,
};
use tokio_postgres::{Row, Transaction};

use super::{
    binding::{
        active_signing_identity, put_binding_in_transaction, read_binding, require_current_owner,
    },
    catalog::PostgresCatalog,
    unavailable,
};
use crate::{
    Error, Result,
    store::{
        WorkspaceRuntimeBinding, WorkspaceSigningIdentityRecord,
        normalize_workspace_runtime_binding_key,
        runtime_enrollment_store::{
            RECEIPT_RETENTION, binding_matches_intent, enrollment_from_parts, validate_new_intent,
        },
        validate_identifier,
    },
    workspace_signing_identity::{WorkspaceSigningMaterialStore, validated_signing_key},
};

const ENROLLMENT: &str = "SELECT b.workspace_id,b.runtime_id,b.display_name,b.base_url,b.public_key,b.public_key_fingerprint,
    b.binding_id,b.authentication_mode,b.created_at,b.updated_at,b.revoked_at,
    e.enrollment_id,e.intent_json,e.state,e.binding_id
    FROM runtime_enrollments e LEFT JOIN workspace_runtime_bindings b ON
    b.workspace_id=e.workspace_id AND b.binding_id=e.binding_id AND b.revoked_at IS NULL
    AND NOT EXISTS (SELECT 1 FROM legacy_workspace_runtime_bindings l
       WHERE l.workspace_id=b.workspace_id AND l.runtime_id=b.runtime_id AND NOT l.reauthorized)
    AND NOT EXISTS (SELECT 1 FROM legacy_runtime_removal_operations r
       WHERE r.runtime_id=b.runtime_id AND r.state IN ('pending','cleanup_pending'))
    WHERE e.workspace_id=$1";

impl PostgresCatalog {
    pub(crate) async fn enrollment_identity(
        &self,
        workspace: &str,
        materials: &dyn WorkspaceSigningMaterialStore,
    ) -> Result<WorkspaceSigningIdentityRecord> {
        self.pool()
            .transact(async |tx| {
                require_workspace(tx, workspace).await?;
                let identity = active_signing_identity(tx, workspace).await?;
                validated_signing_key(materials, &identity)?;
                Ok(identity)
            })
            .await
    }

    pub(crate) async fn submit_runtime_enrollment(
        &self,
        intent: RuntimeEnrollmentIntent,
    ) -> Result<RuntimeEnrollment> {
        validate_identifier("workspace_id", &intent.workspace_id)?;
        let workspace = &intent.workspace_id;
        let id = runtime_enrollment_id(&intent);
        self.pool().transact(async |tx| {
            require_workspace(tx, workspace).await?;
            let now = maintain(tx, workspace, Utc::now().timestamp()).await?;
            require_signer(tx, &intent).await?;
            if let Some(saved) = read(tx, workspace, &id).await? {
                if saved.intent != intent { return Err(Error::InvalidInput("Runtime enrollment intent mismatch".into())); }
                return Ok(saved);
            }
            let expires = validate_new_intent(&intent, now)?;
            let row = tx.query_one("SELECT count(*) FILTER (WHERE state='pending'),count(*) FROM runtime_enrollments WHERE workspace_id=$1", &[workspace]).await.map_err(unavailable)?;
            let pending: i64 = row.try_get(0).map_err(unavailable)?;
            let mut retained: i64 = row.try_get(1).map_err(unavailable)?;
            if retained >= 1000 {
                let reclaimed = tx.execute("DELETE FROM runtime_enrollments WHERE workspace_id=$1 AND expires_at_unix<=$2", &[workspace,&now]).await.map_err(unavailable)?;
                retained -= reclaimed as i64;
            }
            if pending >= 100 || retained >= 1000 {
                return Err(Error::InvalidInput("Runtime enrollment storage limit reached".into()));
            }
            let json = serde_json::to_string(&intent).map_err(|error| Error::Store(error.to_string()))?;
            tx.execute("INSERT INTO runtime_enrollments(workspace_id,enrollment_id,intent_json,state,expires_at_unix) VALUES($1,$2,$3,'pending',$4)", &[workspace,&id,&json,&expires]).await.map_err(unavailable)?;
            read(tx, workspace, &id).await?.ok_or_else(inconsistent)
        }).await
    }

    pub(crate) async fn load_runtime_enrollment(
        &self,
        workspace: &str,
        id: &str,
        authority: EnrollmentReader<'_>,
    ) -> Result<Option<RuntimeEnrollment>> {
        self.pool()
            .transact(async |tx| {
                match authority {
                    EnrollmentReader::Owner(actor) => {
                        require_current_owner(tx, workspace, actor).await?
                    }
                    EnrollmentReader::Signer(intent) => {
                        require_workspace(tx, workspace).await?;
                        maintain(tx, workspace, Utc::now().timestamp()).await?;
                        require_signer(tx, intent).await?;
                        return read(tx, workspace, id).await;
                    }
                }
                maintain(tx, workspace, Utc::now().timestamp()).await?;
                read(tx, workspace, id).await
            })
            .await
    }

    pub(crate) async fn list_runtime_enrollments(
        &self,
        workspace: &str,
        actor: &RequestActor,
    ) -> Result<Vec<RuntimeEnrollment>> {
        self.pool().transact(async |tx| {
            require_current_owner(tx, workspace, actor).await?;
            maintain(tx, workspace, Utc::now().timestamp()).await?;
            tx.query(&format!("{ENROLLMENT} AND e.state='pending' ORDER BY e.enrollment_id COLLATE \"C\" LIMIT 100"), &[&workspace]).await.map_err(unavailable)?.into_iter().map(decode).collect()
        }).await
    }

    pub(crate) async fn decide_runtime_enrollment(
        &self,
        workspace: &str,
        id: &str,
        actor: &RequestActor,
        decision: RuntimeEnrollmentDecision,
        binding: Option<WorkspaceRuntimeBinding>,
        materials: &dyn WorkspaceSigningMaterialStore,
    ) -> Result<RuntimeEnrollment> {
        self.pool().transact(async |tx| {
            require_current_owner(tx, workspace, actor).await?;
            // Lock the Workspace-local clock before signer and binding rows.
            // A rejection or terminal replay does not require signing material.
            maintain(tx, workspace, Utc::now().timestamp()).await?;
            let saved = read(tx, workspace, id).await?.ok_or_else(|| Error::InvalidRecordId(id.into()))?;
            if saved.state != RuntimeEnrollmentState::Pending { return Ok(saved); }
            let (state, binding_id) = match decision {
                RuntimeEnrollmentDecision::Reject => ("rejected", None),
                RuntimeEnrollmentDecision::Approve => {
                    let mut binding = binding.ok_or_else(|| Error::InvalidInput("Runtime enrollment approval requires its exact saved binding intent".into()))?;
                    let identity = active_signing_identity(tx, workspace).await?;
                    if identity.key_id != saved.intent.workspace_key_id { return Err(signer_changed()); }
                    validated_signing_key(materials, &identity)?;
                    normalize_workspace_runtime_binding_key(&mut binding)?;
                    if binding.revoked_at.is_some() || !binding_matches_intent(&binding, &saved.intent)? {
                        return Err(Error::InvalidInput("Runtime enrollment approval binding does not match saved intent".into()));
                    }
                    let (_, binding) = put_binding_in_transaction(tx, binding, None, &actor.account_id, true).await?;
                    ("approved", Some(binding.binding_id))
                }
            };
            tx.execute("UPDATE runtime_enrollments SET state=$3,binding_id=$4 WHERE workspace_id=$1 AND enrollment_id=$2", &[&workspace,&id,&state,&binding_id]).await.map_err(unavailable)?;
            read(tx, workspace, id).await?.ok_or_else(inconsistent)
        }).await
    }
}

pub(crate) enum EnrollmentReader<'a> {
    Owner(&'a RequestActor),
    Signer(&'a RuntimeEnrollmentIntent),
}

async fn require_workspace(tx: &Transaction<'_>, workspace: &str) -> Result<()> {
    let state: String = tx
        .query_opt(
            "SELECT state FROM workspaces WHERE workspace_id=$1 FOR SHARE",
            &[&workspace],
        )
        .await
        .map_err(unavailable)?
        .ok_or_else(|| Error::InvalidRecordId(workspace.into()))?
        .try_get(0)
        .map_err(unavailable)?;
    if state != "active" {
        return Err(ticket::TicketError::Conflict(
            "Workspace is deleting and no longer accepts requests".into(),
        )
        .into());
    }
    Ok(())
}

fn signer_changed() -> Error {
    Error::InvalidInput(
        "Runtime enrollment Workspace signing identity is no longer current and active".into(),
    )
}

async fn require_signer(tx: &Transaction<'_>, intent: &RuntimeEnrollmentIntent) -> Result<()> {
    tx.query_opt("SELECT 1 FROM workspace_signing_identities WHERE workspace_id=$1 AND key_id=$2 AND state='active' FOR SHARE", &[&intent.workspace_id,&intent.workspace_key_id]).await.map_err(unavailable)?.ok_or_else(signer_changed)?;
    Ok(())
}

async fn maintain(tx: &Transaction<'_>, workspace: &str, now: i64) -> Result<i64> {
    // This row is the Workspace-local serialization point for limits and expiry.
    let now: i64 = tx.query_one("INSERT INTO runtime_enrollment_clock AS clock(workspace_id,observed_at_unix) VALUES ($1,$2)
       ON CONFLICT(workspace_id) DO UPDATE SET observed_at_unix=GREATEST(clock.observed_at_unix,excluded.observed_at_unix)
       RETURNING observed_at_unix", &[&workspace,&now]).await.map_err(unavailable)?.try_get(0).map_err(unavailable)?;
    tx.execute("UPDATE runtime_enrollments SET state='expired' WHERE workspace_id=$1 AND state='pending' AND expires_at_unix<=$2", &[&workspace,&now]).await.map_err(unavailable)?;
    tx.execute(
        "DELETE FROM runtime_enrollments WHERE workspace_id=$1 AND expires_at_unix<=$2",
        &[&workspace, &now.saturating_sub(RECEIPT_RETENTION)],
    )
    .await
    .map_err(unavailable)?;
    Ok(now)
}

async fn read(
    tx: &Transaction<'_>,
    workspace: &str,
    id: &str,
) -> Result<Option<RuntimeEnrollment>> {
    tx.query_opt(
        &format!("{ENROLLMENT} AND e.enrollment_id=$2"),
        &[&workspace, &id],
    )
    .await
    .map_err(unavailable)?
    .map(decode)
    .transpose()
}
fn decode(row: Row) -> Result<RuntimeEnrollment> {
    let id: String = row.try_get(11).map_err(unavailable)?;
    let json: String = row.try_get(12).map_err(unavailable)?;
    let state: String = row.try_get(13).map_err(unavailable)?;
    let binding_id = row.try_get(14).map_err(unavailable)?;
    let binding = if row
        .try_get::<_, Option<&str>>(0)
        .map_err(unavailable)?
        .is_some()
    {
        Some(read_binding(row)?)
    } else {
        None
    };
    enrollment_from_parts(&id, &json, &state, binding_id, binding)
}
fn inconsistent() -> Error {
    Error::Store("saved Runtime enrollment missing".into())
}
