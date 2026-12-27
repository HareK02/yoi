//! PostgreSQL Service delivery state is separate from Worker execution authority.
//! Signed Worker delivery is separate from human diagnostics and recovery.

use server_api::authorization::{OperationAuthorizationRequest, PermissionResource};
use server_api::{
    PluginHostErrorCode, PluginServiceDiagnostics, PluginServiceInvocationIdentity,
    PluginServiceLease, PluginServiceLifecycleObservation, PluginServiceRecoveryRequest,
    PluginTicketEventType, RequestActor, ServerRuntimeSource,
};
use tokio_postgres::Transaction;

use super::{
    catalog::PostgresCatalog, drive::BoundWorkerPolicyEffect, membership, unavailable, workdir,
};
use crate::{
    Result,
    plugin_host::{AdmittedPluginOperation, failure},
    plugin_service as service,
};

#[path = "postgres_plugin_service_delivery.rs"]
mod delivery;
pub(super) use delivery::{complete, lock_host_invocation, poll, selection};

impl PostgresCatalog {
    pub(crate) async fn release_plugin_service(
        &self,
        workspace: &str,
        source: &ServerRuntimeSource,
        lease: &PluginServiceLease,
    ) -> Result<()> {
        validate_lease(lease)?;
        let worker = source
            .worker_id
            .as_deref()
            .ok_or_else(|| failure(PluginHostErrorCode::Denied))?;
        self.pool()
            .transact(async |tx| {
                // Cleanup does not re-admit execution. The SQL owner locks and
                // rechecks the current binding and exact consumer owner, including
                // when replaying a recorded proof after rotation.
                tx.query_one(
                    "SELECT plugin_service_release($1,$2,$3,$4,$5,$6)",
                    &[
                        &workspace,
                        &lease.consumer_id,
                        &lease.lease_token,
                        &source.runtime_id,
                        &worker,
                        &source.authentication_binding_id,
                    ],
                )
                .await
                .map_err(owner_error)?;
                Ok(())
            })
            .await
    }

    pub(crate) async fn observe_plugin_service_lifecycle(
        &self,
        workspace: &str,
        source: &ServerRuntimeSource,
        lease: &PluginServiceLease,
        observation: &PluginServiceLifecycleObservation,
    ) -> Result<()> {
        validate_lease(lease)?;
        let denied = || failure(PluginHostErrorCode::Denied);
        let conflict = || failure(PluginHostErrorCode::Conflict);
        let worker = source.worker_id.as_deref().ok_or_else(denied)?;
        self.pool().transact(async |tx| {
            // Match the Release binding fence; lifecycle evidence deliberately
            // remains writable after guest grants have been revoked.
            tx.query_opt(
                "SELECT 1 FROM workspaces w JOIN workspace_runtime_bindings b USING (workspace_id)
                 WHERE w.workspace_id=$1 AND w.state='active' AND b.runtime_id=$2
                   AND b.binding_id=$3 AND b.revoked_at IS NULL AND b.authentication_mode='workspace_identity'
                   AND NOT EXISTS (SELECT 1 FROM legacy_workspace_runtime_bindings l
                       WHERE l.workspace_id=$1 AND l.runtime_id=$2 AND NOT l.reauthorized)
                 FOR SHARE OF w,b",
                &[&workspace, &source.runtime_id, &source.authentication_binding_id],
            ).await.map_err(unavailable)?.ok_or_else(denied)?;
            let row = tx.query_opt(
                "SELECT c.lease_token,
                    c.current_event_id,c.invocation_id,c.attempt,
                    CASE WHEN octet_length(c.last_outcome_json)>$5 THEN '' ELSE c.last_outcome_json END
                 FROM plugin_service_consumers c
                 WHERE (c.workspace_id,c.consumer_id,c.runtime_id,c.worker_id)=($1,$2,$3,$4) FOR UPDATE OF c",
                &[&workspace, &lease.consumer_id, &source.runtime_id, &worker, &(service::MAX_OUTCOME_BYTES as i32)],
            ).await.map_err(unavailable)?.ok_or_else(denied)?;
            let token: Option<String> = row.try_get(0).map_err(unavailable)?;
            // Read the latest proof in a separate statement *after* locking the
            // row: a concurrent release may have committed while the lock waited.
            let token = match token {
                Some(token) => Some(token),
                None => tx.query_opt(
                    "SELECT lease_token FROM plugin_service_released_proofs WHERE workspace_id=$1 AND consumer_id=$2
                     ORDER BY release_sequence DESC LIMIT 1",
                    &[&workspace, &lease.consumer_id],
                ).await.map_err(unavailable)?.map(|row| row.try_get(0).map_err(unavailable)).transpose()?,
            };
            if token.as_ref() != Some(&lease.lease_token) {
                return Err(conflict());
            }
            let event: Option<String> = row.try_get(1).map_err(unavailable)?;
            let invocation: Option<String> = row.try_get(2).map_err(unavailable)?;
            let attempt = u32::try_from(row.try_get::<_, i32>(3).map_err(unavailable)?)
                .map_err(|_| failure(PluginHostErrorCode::Unavailable))?;
            let current = event.zip(invocation).map(|(event_id, invocation_id)| PluginServiceInvocationIdentity {
                event_id, invocation_id, attempt,
            });
            if let Some(identity) = observation.invocation() {
                if identity.attempt == 0 || i32::try_from(identity.attempt).is_err()
                    || !service::valid(&identity.event_id, 1024) || !service::valid(&identity.invocation_id, 1024) {
                    return Err(conflict());
                }
                tx.query_opt(
                    "SELECT 1 FROM plugin_service_delivery_attempts WHERE workspace_id=$1 AND consumer_id=$2
                     AND event_id=$3 AND invocation_id=$4 AND attempt=$5 AND lease_digest=sha256(convert_to($6,'UTF8'))",
                    &[&workspace, &lease.consumer_id, &identity.event_id, &identity.invocation_id,
                      &(identity.attempt as i32), &lease.lease_token],
                ).await.map_err(unavailable)?.ok_or_else(conflict)?;
            }
            let evidence = service::encode_lifecycle_observation(row.try_get(4).map_err(unavailable)?, current.as_ref(), lease, observation)?;
            tx.execute("UPDATE plugin_service_consumers SET last_outcome_json=$3 WHERE workspace_id=$1 AND consumer_id=$2",
                &[&workspace, &lease.consumer_id, &evidence]).await.map_err(unavailable)?;
            Ok(())
        }).await
    }

    pub(crate) async fn plugin_service_diagnostics(
        &self,
        workspace: &str,
        actor: &RequestActor,
        consumer_id: &str,
    ) -> Result<PluginServiceDiagnostics> {
        self.pool()
            .transact(async |tx| {
                // Only the same authority that can recover may identify a
                // head that was never disclosed to the Service.
                let can_recover = match lock_actor(tx, workspace, actor, true).await {
                    Ok(()) => true,
                    Err(crate::Error::WorkspacePermissionDenied(_)) => {
                        lock_actor(tx, workspace, actor, false).await?;
                        false
                    }
                    Err(e) => return Err(e),
                };
                diagnostics(tx, workspace, consumer_id, can_recover).await
            })
            .await
    }

    pub(crate) async fn recover_plugin_service(
        &self,
        workspace: &str,
        actor: &RequestActor,
        request: &PluginServiceRecoveryRequest,
    ) -> Result<PluginServiceDiagnostics> {
        self.pool()
            .transact(async |tx| {
                lock_actor(tx, workspace, actor, true).await?;
                recover(tx, workspace, actor, request).await?;
                // The established HTTP contract returns current diagnostics, not a
                // stored response snapshot. An exact replay never reapplies writes.
                diagnostics(tx, workspace, &request.consumer_id, true).await
            })
            .await
    }
}

pub(super) async fn acquire(
    tx: &Transaction<'_>,
    admitted: &AdmittedPluginOperation,
    service_name: &str,
    subscriptions: &[PluginTicketEventType],
) -> Result<PluginServiceLease> {
    let plan = &admitted.plan;
    let workspace = plan.plan.workspace_id();
    let execution = plan.plan.execution();
    let installation = admitted.pin.installation_id();
    let kinds = serde_json::to_string(subscriptions)
        .map_err(|_| failure(PluginHostErrorCode::Unavailable))?;
    let row = tx
        .query_one(
            "SELECT consumer_id,lease_token FROM plugin_service_acquire($1,$2,$3,$4,$5,$6,$7)",
            &[
                &workspace,
                &execution.runtime_id,
                &execution.worker_id,
                &installation,
                &plan.plan_id,
                &service_name,
                &kinds,
            ],
        )
        .await
        .map_err(owner_error)?;
    Ok(PluginServiceLease {
        consumer_id: row.try_get(0).map_err(unavailable)?,
        lease_token: row.try_get(1).map_err(unavailable)?,
    })
}

fn validate_lease(lease: &PluginServiceLease) -> Result<()> {
    if !service::valid(&lease.consumer_id, 512) || !service::valid(&lease.lease_token, 512) {
        return Err(failure(PluginHostErrorCode::InvalidInput));
    }
    Ok(())
}

async fn lock_actor(
    tx: &Transaction<'_>,
    workspace: &str,
    actor: &RequestActor,
    manage: bool,
) -> Result<()> {
    if manage {
        membership::lock_workspace_settings_owner(tx, workspace, &actor.account_id, false).await?;
    } else {
        workdir::require_access(tx, workspace, &actor.account_id).await?;
    }
    // Identity rows were locked by the preceding catalog owner checks. Only the
    // exact authenticated User/Account pair may use the management result.
    tx.query_opt(
        "SELECT 1 FROM users WHERE account_id=$1 AND user_id=$2",
        &[&actor.account_id, &actor.user_id],
    )
    .await
    .map_err(unavailable)?
    .ok_or_else(|| failure(PluginHostErrorCode::Denied))?;
    Ok(())
}

async fn recover(
    tx: &Transaction<'_>,
    workspace: &str,
    actor: &RequestActor,
    request: &PluginServiceRecoveryRequest,
) -> Result<()> {
    let invalid = || failure(PluginHostErrorCode::InvalidInput);
    // Same authenticated identity and canonical encoding as the SQLite route.
    let actor =
        serde_json::to_string(&(&actor.account_id, &actor.user_id)).map_err(|_| invalid())?;
    if !service::valid(&request.consumer_id, 512)
        || !service::valid(&request.operation_key, 128)
        || !service::valid(&actor, 512)
        || !service::valid(&request.reason, 1024)
    {
        return Err(invalid());
    }
    let fp = service::recovery_fingerprint(
        &request.consumer_id,
        request.expected_pause,
        &request.action,
        &actor,
        &request.reason,
    )?;
    let expected = serde_json::to_value(request.expected_pause).map_err(|_| invalid())?;
    let expected = expected.as_str().ok_or_else(invalid)?;
    let action = serde_json::to_string(&request.action).map_err(|_| invalid())?;
    tx.query_one(
        "SELECT plugin_service_recover($1,$2,$3,$4,$5,$6,$7,$8)",
        &[
            &workspace,
            &request.consumer_id,
            &expected,
            &action,
            &request.operation_key,
            &fp,
            &actor,
            &request.reason,
        ],
    )
    .await
    .map_err(owner_error)?;
    Ok(())
}

pub(super) async fn worker_diagnostics(
    tx: &Transaction<'_>,
    admitted: &AdmittedPluginOperation,
    name: &str,
    kinds: &[PluginTicketEventType],
    id: &str,
) -> Result<PluginServiceDiagnostics> {
    let plan = &admitted.plan;
    let w = plan.plan.workspace_id();
    let worker = plan.plan.execution();
    let subscriptions =
        serde_json::to_string(kinds).map_err(|_| failure(PluginHostErrorCode::Unavailable))?;
    tx.query_opt(
        "SELECT 1 FROM plugin_service_consumers WHERE workspace_id=$1 AND consumer_id=$2
         AND runtime_id=$3 AND worker_id=$4 AND plan_id=$5 AND installation_id=$6
         AND service_name=$7 AND subscriptions_json::jsonb=$8::text::jsonb FOR SHARE",
        &[
            &w,
            &id,
            &worker.runtime_id,
            &worker.worker_id,
            &plan.plan_id,
            &admitted.pin.installation_id(),
            &name,
            &subscriptions,
        ],
    )
    .await
    .map_err(unavailable)?
    .ok_or_else(|| failure(PluginHostErrorCode::Denied))?;
    diagnostics(tx, w, id, false).await
}

async fn diagnostics(
    tx: &Transaction<'_>,
    workspace: &str,
    id: &str,
    can_recover: bool,
) -> Result<PluginServiceDiagnostics> {
    if !service::valid(id, 512) {
        return Err(failure(PluginHostErrorCode::InvalidInput));
    }
    let max = service::MAX_OUTCOME_BYTES as i32;
    let row = tx
        .query_opt(
            "SELECT c.pause_reason, c.attempt,
            CASE WHEN $4 AND c.blocked_event_id IS NOT NULL THEN c.blocked_event_id
                 WHEN c.pause_reason='queue_full' THEN COALESCE(c.current_event_id,q.head)
                 ELSE c.current_event_id END,
            c.lease_token IS NOT NULL AND c.lease_until_ms > plugin_service_now_ms(),
            CASE WHEN octet_length(c.last_outcome_json) > $3 THEN '' ELSE c.last_outcome_json END,
            q.depth
         FROM plugin_service_consumers c
         CROSS JOIN LATERAL (
             SELECT count(*) AS depth, (array_agg(o.event_id ORDER BY o.sequence))[1] AS head
             FROM plugin_service_queue(c.workspace_id,c.cursor,c.subscriptions_json::jsonb) o
         ) q
         WHERE c.workspace_id=$1 AND c.consumer_id=$2",
            &[&workspace, &id, &max, &can_recover],
        )
        .await
        .map_err(unavailable)?
        .ok_or_else(|| failure(PluginHostErrorCode::NotFound))?;
    let pause_reason = row
        .try_get::<_, Option<String>>(0)
        .map_err(unavailable)?
        .map(|s| serde_json::from_value(serde_json::Value::String(s)))
        .transpose()
        .map_err(|_| failure(PluginHostErrorCode::Unavailable))?;
    let (last_outcome, last_lifecycle) =
        service::evidence_diagnostics(row.try_get(4).map_err(unavailable)?);
    Ok(PluginServiceDiagnostics {
        consumer_id: id.to_owned(),
        pause_reason,
        attempt: u32::try_from(row.try_get::<_, i32>(1).map_err(unavailable)?)
            .map_err(|_| failure(PluginHostErrorCode::Unavailable))?,
        current_event_id: row.try_get(2).map_err(unavailable)?,
        lease_active: row.try_get(3).map_err(unavailable)?,
        queued: u32::try_from(row.try_get::<_, i64>(5).map_err(unavailable)?)
            .map_err(|_| failure(PluginHostErrorCode::Unavailable))?,
        last_outcome,
        last_lifecycle,
    })
}

fn owner_error(error: tokio_postgres::Error) -> crate::Error {
    let code = match error.code().map(|c| c.code()) {
        Some("YS400") => PluginHostErrorCode::InvalidInput,
        Some("YS403") => PluginHostErrorCode::Denied,
        Some("YS404") => PluginHostErrorCode::NotFound,
        Some("YS409") => PluginHostErrorCode::Conflict,
        Some("YS429") => PluginHostErrorCode::QuotaExceeded,
        Some("YS503") => PluginHostErrorCode::Unavailable,
        _ => return unavailable(error),
    };
    failure(code)
}
