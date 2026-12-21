//! The verified proof is not a grant. Hold the current authority rows until
//! the same transaction has constructed the bounded parent-link result.

use feature_permissions::PermissionKey;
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
    Error::WorkspacePermissionDenied("Current account Worker authority required".into())
}

impl PostgresCatalog {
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
                // Current registration plus a live account grant is enough for
                // this read. A saved creation receipt is not a read credential.
                let allocation = current_catalog_worker_allocation(tx, workspace, source).await?;
                let grant = load_account_grant(
                    tx,
                    workspace,
                    source,
                    "ticket.relation.read",
                    allocation.as_deref(),
                )
                .await?;
                let state = super::workspace_bootstrap::read_config(tx, workspace).await?;
                if !crate::server::account_grant_allows_ticket_relation(workspace, state, &grant)? {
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

impl PostgresCatalog {
    pub(crate) async fn with_current_account_workdir_authority<T: Send>(
        &self,
        workspace: &str,
        source: &VerifiedRuntimeRequestSource,
        workdir: &str,
        operation: &str,
        check: impl FnOnce(
            CoreWorkerExecutionGrant,
            crate::config_source::WorkspaceConfigState,
            crate::store::WorkdirRegistryRecord,
            crate::store::WorkerWorkdirLinkRecord,
        ) -> Result<T>
        + Send,
    ) -> Result<T> {
        let denied = || {
            Error::WorkspacePermissionDenied(
                "Current Worker grant and Workdir attachment required".into(),
            )
        };
        let worker = source.worker_id.as_deref().ok_or_else(denied)?;
        crate::store::validate_identifier("working_directory_id", workdir)?;
        self.pool()
            .transact(async move |tx| {
                super::worker_lifecycle::lock_worker_authority(tx, workspace, worker).await?;
                let grant = current_account_grant(tx, workspace, source, operation).await?;
                super::workdir::lock_workdir(tx, workspace, workdir).await?;
                let config = super::workspace_bootstrap::read_config(tx, workspace).await?;
                let registry = super::workdir::load_registry(tx, workspace, workdir)
                    .await?
                    .ok_or_else(denied)?;
                let link = super::workdir_links::active_workdir_link_on(tx, workspace, workdir)
                    .await?
                    .ok_or_else(denied)?;
                check(grant, config, registry, link)
            })
            .await
    }
}

/// Current signed Worker membership is distinct from an operation grant.
pub(super) async fn current_catalog_worker_allocation(
    tx: &Transaction<'_>,
    workspace: &str,
    source: &VerifiedRuntimeRequestSource,
) -> Result<Option<String>> {
    let runtime = &source.runtime_id;
    let worker = source.worker_id.as_deref().ok_or_else(denied)?;
    tx.query_opt(
        "SELECT 1 FROM workspaces w JOIN workspace_runtime_bindings b USING (workspace_id)
         WHERE w.workspace_id=$1 AND w.state='active' AND b.runtime_id=$2
           AND b.binding_id=$3 AND b.revoked_at IS NULL
           AND b.authentication_mode='workspace_identity'
           AND NOT EXISTS (SELECT 1 FROM legacy_workspace_runtime_bindings l
               WHERE l.workspace_id=b.workspace_id AND l.runtime_id=b.runtime_id AND NOT l.reauthorized)
           AND NOT EXISTS (SELECT 1 FROM legacy_core_worker_launch_bindings l
               WHERE l.workspace_id=b.workspace_id AND l.runtime_id=b.runtime_id AND l.worker_id=$4)
         FOR SHARE OF w, b",
        &[
            &workspace,
            runtime,
            &source.authentication_binding_id,
            &worker,
        ],
    )
    .await
    .map_err(unavailable)?
    .ok_or_else(denied)?;

    // Row locks fence updates and removals. Registration can stand on its
    // own; when a reservation exists its removal and generation still matter.
    let reservation = tx
        .query_opt(
            "SELECT state, singleton_key, singleton_generation, allocation_key FROM worker_create_reservations
         WHERE workspace_id=$1 AND runtime_id=$2 AND worker_id=$3 FOR SHARE",
            &[&workspace, runtime, &worker],
        )
        .await
        .map_err(unavailable)?;
    let registered = tx.query_opt(
        "SELECT 1 FROM worker_registry WHERE workspace_id=$1 AND runtime_id=$2 AND worker_id=$3 FOR SHARE",
        &[&workspace, runtime, &worker],
    ).await.map_err(unavailable)?.is_some();
    let Some(reservation) = reservation else {
        return if registered { Ok(None) } else { Err(denied()) };
    };
    let state: &str = reservation.try_get(0).map_err(unavailable)?;
    if state == "removed" || (!registered && state != "reserved") {
        return Err(denied());
    }
    let key: Option<&str> = reservation.try_get(1).map_err(unavailable)?;
    let generation: Option<i64> = reservation.try_get(2).map_err(unavailable)?;
    let allocation: &str = reservation.try_get(3).map_err(unavailable)?;
    match (key, generation) {
        (None, None) => (),
        (Some(key), Some(generation)) => {
            tx.query_opt(
                "SELECT 1 FROM worker_singleton_owners
                 WHERE workspace_id=$1 AND singleton_key=$2 AND generation=$3
                   AND runtime_id=$4 AND worker_id=$5 FOR SHARE",
                &[&workspace, &key, &generation, runtime, &worker],
            )
            .await
            .map_err(unavailable)?
            .ok_or_else(denied)?;
        }
        _ => return Err(denied()),
    }
    Ok(Some(allocation.to_owned()))
}

async fn current_account_grant(
    tx: &Transaction<'_>,
    workspace: &str,
    source: &VerifiedRuntimeRequestSource,
    operation: &str,
) -> Result<CoreWorkerExecutionGrant> {
    let allocation = current_catalog_worker_allocation(tx, workspace, source)
        .await?
        .ok_or_else(denied)?;
    load_account_grant(tx, workspace, source, operation, Some(&allocation)).await
}

async fn load_account_grant(
    tx: &Transaction<'_>,
    workspace: &str,
    source: &VerifiedRuntimeRequestSource,
    operation: &str,
    expected_allocation: Option<&str>,
) -> Result<CoreWorkerExecutionGrant> {
    let runtime = &source.runtime_id;
    let worker = source.worker_id.as_deref().ok_or_else(denied)?;
    let row = tx
        .query_opt(
            "SELECT grant_id, creation_operation_id, grant_json FROM core_worker_execution_grants
         WHERE workspace_id=$1 AND runtime_id=$2 AND worker_id=$3 AND revoked=0
           AND policy_id IS NULL AND policy_authorization_key IS NULL FOR SHARE",
            &[&workspace, runtime, &worker],
        )
        .await
        .map_err(unavailable)?
        .ok_or_else(denied)?;
    let id: &str = row.try_get(0).map_err(unavailable)?;
    let creation: &str = row.try_get(1).map_err(unavailable)?;
    let grant: CoreWorkerExecutionGrant =
        serde_json::from_str(row.try_get(2).map_err(unavailable)?)
            .map_err(|_| Error::Store("invalid stored Worker execution grant".into()))?;
    if grant.validate().is_err()
        || grant.workspace_id != workspace
        || grant.runtime_id != *runtime
        || grant.worker_id != worker
        || grant.grant_id != id
        || grant.creation_operation_id != creation
        || expected_allocation.is_some_and(|allocation| allocation != creation)
        || grant.reference_encoding != PermissionReferenceEncoding::FeatureSetsV2
        || !matches!(grant.source, CoreWorkerGrantSource::Account { .. })
        || !grant.bounds_operation(&PermissionKey::parse(operation).map_err(Error::InvalidInput)?)
    {
        return Err(denied());
    }
    Ok(grant)
}

const PARENT_SQL: &str = include_str!("postgres_ticket_parent.sql");

impl PostgresCatalog {
    pub(crate) async fn authorize_account_workdir_attach(
        &self,
        workspace: &str,
        source: &VerifiedRuntimeRequestSource,
    ) -> Result<()> {
        let worker = source.worker_id.as_deref().ok_or_else(denied)?;
        self.pool()
            .transact(async |tx| {
                super::worker_lifecycle::lock_worker_authority(tx, workspace, worker).await?;
                require_account_workdir_operation(tx, workspace, source, "workdir.attach").await
            })
            .await
    }

    pub(crate) async fn authorize_account_workdir_detach(
        &self,
        workspace: &str,
        source: &VerifiedRuntimeRequestSource,
        alias: &str,
        expected_connection: Option<&str>,
    ) -> Result<String> {
        let worker = source.worker_id.as_deref().ok_or_else(denied)?;
        let alias = workdir::WorkdirAttachmentAlias::new(alias).map_err(|_| denied())?;
        self.pool()
            .transact(async |tx| {
                super::worker_lifecycle::lock_worker_authority(tx, workspace, worker).await?;
                require_account_workdir_operation(tx, workspace, source, "workdir.detach").await?;
                let worker =
                    worker_runtime::identity::RuntimeWorkerRef::new(&source.runtime_id, worker);
                let links =
                    super::workdir_links::list_worker_workdir_links_on(tx, workspace, &worker)
                        .await?;
                links
                    .into_iter()
                    .find(|link| {
                        link.alias == alias.as_str()
                            && !link.connection_id.is_empty()
                            && expected_connection.is_none_or(|id| id == link.connection_id)
                    })
                    .map(|link| link.connection_id)
                    .ok_or_else(denied)
            })
            .await
    }

    pub(crate) async fn authorize_account_workdir_attachment_read(
        &self,
        workspace: &str,
        source: &VerifiedRuntimeRequestSource,
        connection_id: &str,
    ) -> Result<()> {
        let worker = source.worker_id.as_deref().ok_or_else(denied)?;
        self.pool()
            .transact(async |tx| {
                super::worker_lifecycle::lock_worker_authority(tx, workspace, worker).await?;
                require_account_workdir_operation(tx, workspace, source, "workdir.attachment.read")
                    .await?;
                let worker =
                    worker_runtime::identity::RuntimeWorkerRef::new(&source.runtime_id, worker);
                if !super::workdir_links::list_worker_workdir_links_on(tx, workspace, &worker)
                    .await?
                    .iter()
                    .any(|link| link.connection_id == connection_id)
                {
                    return Err(denied());
                }
                Ok(())
            })
            .await
    }
}

async fn require_account_workdir_operation(
    tx: &Transaction<'_>,
    workspace: &str,
    source: &VerifiedRuntimeRequestSource,
    operation: &str,
) -> Result<()> {
    let grant = current_account_grant(tx, workspace, source, operation).await?;
    let config = super::workspace_bootstrap::read_config(tx, workspace).await?;
    if !crate::server::account_grant_allows_operation(workspace, config, &grant, operation)? {
        return Err(denied());
    }
    Ok(())
}
