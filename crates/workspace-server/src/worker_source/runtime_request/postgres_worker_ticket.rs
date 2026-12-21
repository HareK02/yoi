//! The verified proof is not a grant. Hold the current authority rows until
//! the same transaction has constructed the bounded parent-link result.

use server_api::authorization::{
    CoreWorkerExecutionGrant, CoreWorkerGrantSource, PermissionReferenceEncoding,
};
use ticket::{TicketError, TicketParentLink};
use tokio_postgres::Transaction;

use super::unavailable;
use crate::{
    Error, Result,
    worker_source::{PostgresCatalog, VerifiedRuntimeRequestSource},
};

fn denied() -> Error {
    Error::WorkspacePermissionDenied("Current account-root Worker authority required".into())
}

impl PostgresCatalog {
    /// Startup inspects the connection before registry publication. A current
    /// reserved lease is sufficient for this projection, but not for Drive.
    pub(crate) async fn read_worker_subject_connection(
        &self,
        workspace: &str,
        source: &VerifiedRuntimeRequestSource,
    ) -> Result<server_api::ResolvedWorkerConnection> {
        let deny = || Error::WorkspacePermissionDenied("Current Subject body required".into());
        let worker = source.worker_id.as_deref().ok_or_else(deny)?;
        self.pool()
            .transact(async |tx| {
                let origin = current_worker_origin(
                    tx,
                    workspace,
                    &source.runtime_id,
                    worker,
                    &source.authentication_binding_id,
                    false,
                )
                .await?;
                let lease = origin.singleton.ok_or_else(deny)?;
                crate::server::subjektiv_worker_initialization::subject_body_connection(
                    workspace, &lease.key,
                )
            })
            .await
    }

    pub(crate) async fn read_worker_ticket_parent(
        &self,
        workspace: &str,
        source: &VerifiedRuntimeRequestSource,
        ticket: &str,
    ) -> Result<TicketParentLink> {
        if ticket.contains('\0') {
            return Err(TicketError::NotFound(ticket.into()).into());
        }
        self.pool()
            .transact(async |tx| {
                let grant = current_account_grant(
                    tx,
                    workspace,
                    &source.runtime_id,
                    source.worker_id.as_deref().ok_or_else(denied)?,
                    &source.authentication_binding_id,
                    false,
                )
                .await?;
                let state = super::workspace_bootstrap::read_config(tx, workspace).await?;
                if !crate::server::account_grant_allows_operations(
                    workspace,
                    state,
                    &grant,
                    &["ticket.relation.read"],
                )? {
                    return Err(denied());
                }
                // This account-root grant is a key-only grant; it carries no
                // resource scope. The actual child and parent are selected in the
                // same Workspace in one bounded statement. Scoped/Subject grants
                // must not be substituted for an account-root grant.
                let row = tx
                    .query_opt(PARENT_SQL, &[&workspace, &ticket])
                    .await
                    .map_err(unavailable)?
                    .ok_or_else(|| TicketError::NotFound(ticket.to_owned()))?;
                let link: TicketParentLink =
                    serde_json::from_str(row.try_get(0).map_err(unavailable)?)
                        .map_err(|_| Error::Store("invalid stored Ticket parent link".into()))?;
                if link.observation.parent_ticket_id.as_deref()
                    != link.parent.as_ref().map(|parent| parent.id.as_str())
                {
                    return Err(Error::Store("incomplete stored Ticket parent link".into()));
                }
                Ok(link)
            })
            .await
    }
}

/// Current signed Worker origin, independently of the authority that owns an
/// operation. These records are pinned for the lifetime of the transaction.
pub(super) struct CurrentWorkerOrigin {
    pub(super) allocation: String,
    pub(super) singleton: Option<crate::store::WorkerSingletonLease>,
}

pub(super) async fn current_worker_origin(
    tx: &impl tokio_postgres::GenericClient,
    workspace: &str,
    runtime: &str,
    worker: &str,
    binding: &str,
    require_registered: bool,
) -> Result<CurrentWorkerOrigin> {
    tx.query_opt(
        "SELECT 1 FROM workspaces w JOIN workspace_runtime_bindings b USING (workspace_id)
         WHERE w.workspace_id=$1 AND w.state='active' AND b.runtime_id=$2
           AND b.binding_id=$3 AND b.revoked_at IS NULL
           AND b.authentication_mode='workspace_identity'
           AND NOT EXISTS (SELECT 1 FROM legacy_workspace_runtime_bindings l
               WHERE l.workspace_id=b.workspace_id AND l.runtime_id=b.runtime_id)
           AND NOT EXISTS (SELECT 1 FROM legacy_core_worker_launch_bindings l
               WHERE l.workspace_id=b.workspace_id AND l.runtime_id=b.runtime_id AND l.worker_id=$4)
         FOR SHARE OF w, b",
        &[&workspace, &runtime, &binding, &worker],
    )
    .await
    .map_err(unavailable)?
    .ok_or_else(denied)?;

    // Row locks fence updates and removals; the grant's immutable identity is
    // created along with the reservation by its writer. A live grant requires
    // that positive provenance even when a registry row exists.
    let reservation = tx
        .query_opt(
            "SELECT state, singleton_key, singleton_generation, allocation_key FROM worker_create_reservations
         WHERE workspace_id=$1 AND runtime_id=$2 AND worker_id=$3 FOR SHARE",
            &[&workspace, &runtime, &worker],
        )
        .await
        .map_err(unavailable)?;
    let registered = tx.query_opt(
        "SELECT 1 FROM worker_registry WHERE workspace_id=$1 AND runtime_id=$2 AND worker_id=$3 FOR SHARE",
        &[&workspace, &runtime, &worker],
    ).await.map_err(unavailable)?.is_some();
    let Some(reservation) = reservation else {
        return Err(denied());
    };
    let state: &str = reservation.try_get(0).map_err(unavailable)?;
    if state == "removed" || (!registered && state != "reserved") {
        return Err(denied());
    }
    if require_registered {
        if !registered || state != "created" || tx.query_one(
            "SELECT EXISTS (SELECT 1 FROM worker_removal_operations WHERE workspace_id=$1 AND runtime_id=$2 AND worker_id=$3 AND state IN ('executing','failed','succeeded'))
                OR EXISTS (SELECT 1 FROM worker_tombstones WHERE workspace_id=$1 AND runtime_id=$2 AND worker_id=$3)
                OR EXISTS (SELECT 1 FROM worker_registry_projection_removals WHERE workspace_id=$1 AND runtime_id=$2 AND worker_id=$3)",
            &[&workspace, &runtime, &worker],
        ).await.map_err(unavailable)?.try_get::<_, bool>(0).map_err(unavailable)? {
            return Err(denied());
        }
    }
    let key: Option<String> = reservation.try_get(1).map_err(unavailable)?;
    let generation: Option<i64> = reservation.try_get(2).map_err(unavailable)?;
    let allocation: String = reservation.try_get(3).map_err(unavailable)?;
    let singleton = match (key, generation) {
        (None, None) => None,
        (Some(key), Some(generation)) if generation > 0 => {
            tx.query_opt(
                "SELECT 1 FROM worker_singleton_owners
                 WHERE workspace_id=$1 AND singleton_key=$2 AND generation=$3
                   AND runtime_id=$4 AND worker_id=$5 FOR SHARE",
                &[&workspace, &key, &generation, &runtime, &worker],
            )
            .await
            .map_err(unavailable)?
            .ok_or_else(denied)?;
            Some(crate::store::WorkerSingletonLease {
                key,
                generation: generation as u64,
                worker: worker_runtime::identity::RuntimeWorkerRef::new(runtime, worker),
            })
        }
        _ => return Err(denied()),
    };
    Ok(CurrentWorkerOrigin {
        allocation,
        singleton,
    })
}

pub(super) async fn current_account_grant(
    tx: &Transaction<'_>,
    workspace: &str,
    runtime: &str,
    worker: &str,
    binding: &str,
    require_live_drive_worker: bool,
) -> Result<CoreWorkerExecutionGrant> {
    let origin = current_worker_origin(
        tx,
        workspace,
        runtime,
        worker,
        binding,
        require_live_drive_worker,
    )
    .await?;
    let grant = current_core_grant(tx, workspace, runtime, worker, &origin.allocation)
        .await?
        .ok_or_else(denied)?;
    if !matches!(grant.source, CoreWorkerGrantSource::Account { .. }) {
        return Err(denied());
    }
    Ok(grant)
}

/// Missing and revoked are intentionally distinct. A caller may resolve
/// Subject body ownership only in the absence of a core grant, never after a
/// core grant was denied. A returned grant still needs source/lineage checks.
pub(super) async fn current_core_grant(
    tx: &Transaction<'_>,
    workspace: &str,
    runtime: &str,
    worker: &str,
    allocation: &str,
) -> Result<Option<CoreWorkerExecutionGrant>> {
    let row = tx
        .query_opt(
            "SELECT grant_id, creation_operation_id, grant_json, revoked, policy_id, policy_authorization_key
             FROM core_worker_execution_grants
             WHERE workspace_id=$1 AND runtime_id=$2 AND worker_id=$3 FOR SHARE",
            &[&workspace, &runtime, &worker],
        )
        .await
        .map_err(unavailable)?;
    let Some(row) = row else {
        return Ok(None);
    };
    if row.try_get::<_, i32>(3).map_err(unavailable)? != 0
        || row
            .try_get::<_, Option<String>>(4)
            .map_err(unavailable)?
            .is_some()
        || row
            .try_get::<_, Option<String>>(5)
            .map_err(unavailable)?
            .is_some()
    {
        return Err(denied());
    }
    let id: &str = row.try_get(0).map_err(unavailable)?;
    let creation: &str = row.try_get(1).map_err(unavailable)?;
    let grant: CoreWorkerExecutionGrant =
        serde_json::from_str(row.try_get(2).map_err(unavailable)?)
            .map_err(|_| Error::Store("invalid stored Worker execution grant".into()))?;
    if grant.validate().is_err()
        || grant.workspace_id != workspace
        || grant.runtime_id != runtime
        || grant.worker_id != worker
        || grant.grant_id != id
        || grant.creation_operation_id != creation
        || allocation != creation
        || grant.reference_encoding != PermissionReferenceEncoding::FeatureSetsV2
        || matches!(grant.source, CoreWorkerGrantSource::LaunchPolicy { .. })
    {
        return Err(denied());
    }
    Ok(Some(grant))
}

const PARENT_SQL: &str = include_str!("postgres_ticket_parent.sql");
