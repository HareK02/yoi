//! PostgreSQL Service delivery state is separate from Worker execution authority.
//! Signed Worker delivery is separate from human diagnostics and recovery.

use server_api::authorization::{OperationAuthorizationRequest, PermissionResource};
use server_api::{
    PluginHostErrorCode, PluginServiceDiagnostics, PluginServiceLease,
    PluginServiceRecoveryRequest, PluginTicketEventType, RequestActor, ServerRuntimeSource,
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
pub(super) use delivery::{complete, poll, selection};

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

    pub(crate) async fn plugin_service_diagnostics(
        &self,
        workspace: &str,
        actor: &RequestActor,
        consumer_id: &str,
    ) -> Result<PluginServiceDiagnostics> {
        self.pool()
            .transact(async |tx| {
                lock_actor(tx, workspace, actor, false).await?;
                diagnostics(tx, workspace, consumer_id).await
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
                diagnostics(tx, workspace, &request.consumer_id).await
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

async fn diagnostics(
    tx: &Transaction<'_>,
    workspace: &str,
    id: &str,
) -> Result<PluginServiceDiagnostics> {
    if !service::valid(id, 512) {
        return Err(failure(PluginHostErrorCode::InvalidInput));
    }
    let max = service::MAX_OUTCOME_BYTES as i32;
    let row = tx.query_opt(
        "SELECT c.pause_reason, c.attempt,
            CASE WHEN c.pause_reason='queue_full' THEN COALESCE(c.current_event_id,q.head) ELSE c.current_event_id END,
            c.lease_token IS NOT NULL AND c.lease_until_ms > plugin_service_now_ms(),
            CASE WHEN octet_length(c.last_outcome_json) > $3 THEN '' ELSE c.last_outcome_json END,
            q.depth
         FROM plugin_service_consumers c
         CROSS JOIN LATERAL (
             SELECT count(*) AS depth, (array_agg(o.event_id ORDER BY o.sequence))[1] AS head
             FROM plugin_service_queue(c.workspace_id,c.cursor,c.subscriptions_json::jsonb) o
         ) q
         WHERE c.workspace_id=$1 AND c.consumer_id=$2", &[&workspace, &id, &max])
        .await.map_err(unavailable)?.ok_or_else(|| failure(PluginHostErrorCode::NotFound))?;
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
