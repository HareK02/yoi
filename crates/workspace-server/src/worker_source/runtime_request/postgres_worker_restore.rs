//! PostgreSQL authority for the account Restore path. The Runtime Controller
//! owns the request/observation CAS, admitted preparation and durable receipt;
//! the catalog never infers execution from a receipt or rewrites one.

use server_api::authorization::CoreWorkerGrantSource;
use tokio_postgres::Transaction;
use worker_runtime::identity::RuntimeWorkerRef;

use super::{
    catalog::PostgresCatalog,
    managed_workdirs::lock_worker_workdirs_on,
    unavailable,
    workdir::{load_registry, require_access},
    worker_lifecycle::{lock_worker_authority, read_registry_record, require_launch_binding},
    worker_ticket::current_account_grant,
};
use crate::{
    Error, Result,
    store::{WorkdirRegistrySource, WorkerRegistryRecord, WorkspaceRuntimeBinding},
};

impl PostgresCatalog {
    /// The offline import does not transfer command ownership. The saved
    /// caller tuple only prevents a replay or an overlapping new request;
    /// even a settled tuple does not prove a Controller receipt exists.
    pub(crate) async fn account_restore_requires_legacy_reconciliation(
        &self,
        workspace: &str,
        worker: &RuntimeWorkerRef,
        request: &server_api::WorkerRestoreRequest,
    ) -> Result<bool> {
        self.pool()
            .transact(async |tx| {
                let row = tx
                    .query_one(
                        "SELECT (SELECT expected_token FROM legacy_worker_restore_intents
                     WHERE workspace_id=$1 AND runtime_id=$2 AND worker_id=$3 AND request_id=$4),
                    EXISTS (SELECT 1 FROM legacy_worker_restore_intents
                     WHERE workspace_id=$1 AND runtime_id=$2 AND worker_id=$3 AND NOT settled)",
                        &[
                            &workspace,
                            &worker.runtime_id,
                            &worker.worker_id,
                            &request.request_id,
                        ],
                    )
                    .await
                    .map_err(unavailable)?;
                let expected: Option<String> = row.try_get(0).map_err(unavailable)?;
                let pending: bool = row.try_get(1).map_err(unavailable)?;
                if expected
                    .as_ref()
                    .is_some_and(|expected| expected != &request.expected_observation_token)
                {
                    return Err(Error::RestoreObservationConflict);
                }
                Ok(expected.is_some() || pending)
            })
            .await
    }

    /// Resolve inside the exact selected Workspace Runtime. As in the SQLite
    /// route, a registry identity takes precedence over a Workspace Worker key.
    pub(crate) async fn resolve_account_restore_worker(
        &self,
        binding: &WorkspaceRuntimeBinding,
        account: &str,
        reference: &str,
    ) -> Result<RuntimeWorkerRef> {
        self.pool()
            .transact(async |tx| {
                let workspace = binding.workspace_id.as_str();
                let runtime = binding.runtime_id.as_str();
                require_access(tx, workspace, account).await?;
                require_launch_binding(tx, workspace, runtime, &binding.binding_id).await?;
                let row = tx
                    .query_opt(
                        "SELECT r.worker_id FROM worker_registry r
                         LEFT JOIN workspace_resource_keys k ON k.workspace_id=r.workspace_id
                           AND k.resource_kind='worker'
                           AND k.resource_id=upper(encode(convert_to(r.runtime_id, 'UTF8'), 'hex')
                               || ':' || encode(convert_to(r.worker_id, 'UTF8'), 'hex'))
                         WHERE r.workspace_id=$1 AND r.runtime_id=$2
                           AND (r.worker_id=$3 OR k.resource_key=$3)
                         ORDER BY (r.worker_id=$3) DESC LIMIT 1",
                        &[&workspace, &runtime, &reference],
                    )
                    .await
                    .map_err(unavailable)?
                    .ok_or_else(|| Error::UnknownWorker {
                        worker: RuntimeWorkerRef::new(runtime, reference),
                    })?;
                Ok(RuntimeWorkerRef::new(
                    runtime,
                    row.try_get::<_, String>(0).map_err(unavailable)?,
                ))
            })
            .await
    }

    /// Recheck current authority before reaching the Runtime owner, and again
    /// before disclosing a result. No Workdir readiness is required for receipt
    /// lookup; a receipt cannot create or reattach a resource.
    pub(crate) async fn account_restore_projection(
        &self,
        binding: &WorkspaceRuntimeBinding,
        account: &str,
        worker: &RuntimeWorkerRef,
    ) -> Result<(WorkerRegistryRecord, String)> {
        self.pool()
            .transact(async |tx| restore_authority_on(tx, binding, account, worker).await)
            .await
    }

    /// Build/check only logical references before admitting new work. Catalog
    /// locks are not held while calling Runtime: startup may call back into
    /// this catalog for Workdir use, which has its own live lifetime fence.
    pub(crate) async fn account_restore_workdirs(
        &self,
        binding: &WorkspaceRuntimeBinding,
        account: &str,
        worker: &RuntimeWorkerRef,
        planned: Option<&[runtime_api::LogicalWorkdirAttachment]>,
    ) -> Result<Vec<runtime_api::LogicalWorkdirAttachment>> {
        self.pool()
            .transact(async |tx| {
                restore_authority_on(tx, binding, account, worker).await?;
                let workspace = binding.workspace_id.as_str();
                let pending_removal: bool = tx
                    .query_one(
                        "SELECT EXISTS (SELECT 1 FROM worker_removal_operations
                            WHERE workspace_id=$1 AND runtime_id=$2 AND worker_id=$3
                              AND state IN ('executing','failed','succeeded'))
                          OR EXISTS (SELECT 1 FROM legacy_worker_removal_operations
                            WHERE workspace_id=$1 AND runtime_id=$2 AND worker_id=$3
                              AND state IN ('executing','failed','stale','succeeded'))
                          OR EXISTS (SELECT 1 FROM worker_tombstones
                            WHERE workspace_id=$1 AND runtime_id=$2 AND worker_id=$3)
                          OR EXISTS (SELECT 1 FROM worker_registry_projection_removals
                            WHERE workspace_id=$1 AND runtime_id=$2 AND worker_id=$3)",
                        &[&workspace, &worker.runtime_id, &worker.worker_id],
                    )
                    .await
                    .map_err(unavailable)?
                    .try_get(0)
                    .map_err(unavailable)?;
                if pending_removal {
                    return Err(Error::WorkdirAttachmentConflict(
                        "Worker has a durable removal execution".into(),
                    ));
                }
                let planned_ids = planned
                    .into_iter()
                    .flatten()
                    .map(|attachment| attachment.working_directory_id.as_str())
                    .collect::<Vec<_>>();
                let active = lock_worker_workdirs_on(tx, workspace, worker, &planned_ids).await?;
                let mut attachments = Vec::new();
                for link in active {
                    let record = load_registry(tx, workspace, &link.workdir_id)
                        .await?
                        .ok_or_else(|| {
                            Error::RegistryInconsistency(
                                "Worker Restore attachment has no Workdir registration".into(),
                            )
                        })?;
                    if matches!(record.source, WorkdirRegistrySource::WorkspaceConfig { .. }) {
                        continue;
                    }
                    let removing: bool = tx
                        .query_one(
                            "SELECT EXISTS (SELECT 1 FROM workdir_removal_operations
                                WHERE workspace_id=$1 AND workdir_id=$2 AND state='pending')",
                            &[&workspace, &link.workdir_id],
                        )
                        .await
                        .map_err(unavailable)?
                        .try_get(0)
                        .map_err(unavailable)?;
                    if removing {
                        return Err(Error::WorkdirAttachmentConflict(
                            "Workdir has current removal admission".into(),
                        ));
                    }
                    attachments.push(runtime_api::LogicalWorkdirAttachment {
                        alias: workdir::WorkdirAttachmentAlias::new(link.alias)
                            .map_err(|error| Error::InvalidInput(error.to_string()))?,
                        working_directory_id: link.workdir_id,
                        capabilities: link.capabilities,
                    });
                }
                // Do not overwrite a later attachment change using an earlier
                // owner's preparation. Compare mapping and scope, not row order.
                if let Some(planned) = planned
                    && (planned.len() != attachments.len()
                        || attachments
                            .iter()
                            .any(|attachment| !planned.contains(attachment)))
                {
                    return Err(Error::WorkdirAttachmentConflict(
                        "Worker Workdir links changed after Restore admission".into(),
                    ));
                }
                Ok(attachments)
            })
            .await
    }
}

async fn restore_authority_on(
    tx: &Transaction<'_>,
    binding: &WorkspaceRuntimeBinding,
    account: &str,
    worker: &RuntimeWorkerRef,
) -> Result<(WorkerRegistryRecord, String)> {
    if binding.runtime_id != worker.runtime_id {
        return Err(Error::UnknownRuntime(worker.runtime_id.clone()));
    }
    let workspace = binding.workspace_id.as_str();
    require_access(tx, workspace, account).await?;
    lock_worker_authority(tx, workspace, &worker.worker_id).await?;
    let grant = current_account_grant(
        tx,
        workspace,
        &worker.runtime_id,
        &worker.worker_id,
        &binding.binding_id,
        false,
    )
    .await?;
    // This bounded path covers completed native Account launches. Imported
    // legacy or Subject provenance is not interchangeable with this authority.
    // The issuer proves the target's launch; the requesting account separately
    // needs current workspace access, as for the existing account route.
    let CoreWorkerGrantSource::Account { account_id: issuer } = &grant.source else {
        return Err(Error::WorkspacePermissionDenied(
            "Account Worker required".into(),
        ));
    };
    let row = tx
        .query_opt(
            "SELECT r.*, k.resource_key FROM worker_registry r
             JOIN worker_create_reservations s USING (workspace_id, runtime_id, worker_id)
             JOIN core_worker_launch_bindings b USING (workspace_id, runtime_id, worker_id)
             JOIN workspace_resource_keys k ON k.workspace_id=r.workspace_id
                AND k.resource_kind='worker' AND k.resource_id=$4
             WHERE r.workspace_id=$1 AND r.runtime_id=$2 AND r.worker_id=$3
               AND b.operation_id=s.allocation_key AND b.grant_id=$5
               AND b.caller_account_id=$6
               AND s.state='created' AND s.singleton_key IS NULL
             FOR SHARE OF r,s,b,k",
            &[
                &workspace,
                &worker.runtime_id,
                &worker.worker_id,
                &crate::store::worker_resource_id(worker),
                &grant.grant_id,
                &issuer,
            ],
        )
        .await
        .map_err(unavailable)?
        .ok_or_else(|| {
            Error::WorkspacePermissionDenied(
                "Restore requires a completed native Account Worker".into(),
            )
        })?;
    let key = row.try_get("resource_key").map_err(unavailable)?;
    Ok((read_registry_record(&row)?, key))
}
