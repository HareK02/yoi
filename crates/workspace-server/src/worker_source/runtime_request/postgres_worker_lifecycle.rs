//! Trusted persistence for account and signed Subject-assignment Worker launches.
//! These are storage boundaries, not request authentication or Runtime commands.

use std::sync::Arc;

use feature_permissions::PermissionAssignment;
use subjektiv::SubjektivStore;

use crate::server::catalog_workdir_worker::{
    ObservedWorkerWorkdir, PreparedWorkerWorkdir, verify_worker_workdir_startup_links,
};
use server_api::authorization::{
    CoreWorkerExecutionGrant, CoreWorkerGrantParent, CoreWorkerGrantSource,
    PermissionReferenceEncoding,
};
use tokio_postgres::{Row, Transaction};
use worker_runtime::{
    config_bundle::ConfigBundle,
    identity::{RuntimeWorkerRef, WorkerId},
};

use super::{catalog::PostgresCatalog, membership::workspace_access_in_transaction, unavailable};
use crate::{
    Error, Result,
    auth::now_rfc3339,
    config_source::WorkspaceConfigState,
    store::{
        WorkerCreateReservation, WorkerRegistryRecord, WorkerSingletonLease, validate_identifier,
        validate_worker_singleton_key,
    },
    worker_source::VerifiedRuntimeRequestSource,
};

// Serialize changes for the same Worker identity (including an absent row),
// not unrelated Workspaces or other Worker and Ticket writes. The singleton
// row CAS separately fences which new Worker takes the same key.
pub(super) async fn lock_worker_authority(
    tx: &impl tokio_postgres::GenericClient,
    workspace: &str,
    worker_id: &str,
) -> Result<()> {
    if tx
        .query_opt(
            "SELECT 1 FROM workspaces WHERE workspace_id=$1 AND state='active' FOR SHARE",
            &[&workspace],
        )
        .await
        .map_err(unavailable)?
        .is_none()
    {
        return Err(Error::WorkspacePermissionDenied(
            "Worker authority requires an active Workspace".into(),
        ));
    }
    tx.query_one(
        "SELECT pg_advisory_xact_lock(hashtextextended(jsonb_build_array('yoi-worker-lifecycle'::text, $1::text, $2::text)::text, 0))",
        &[&workspace, &worker_id],
    ).await.map_err(unavailable)?;
    Ok(())
}

impl PostgresCatalog {
    /// Read the saved launch ceiling and the current Profile inputs for a
    /// verified account Worker. This is not an attachment authorization.
    pub(crate) async fn read_current_workdir_profile_inputs(
        &self,
        workspace: &str,
        source: &VerifiedRuntimeRequestSource,
    ) -> Result<(
        CoreWorkerExecutionGrant,
        ConfigBundle,
        WorkspaceConfigState,
        String,
    )> {
        let worker = source.worker_id.as_deref().ok_or_else(launch_denied)?;
        let runtime = &source.runtime_id;
        self.pool()
            .transact(async |tx| {
                lock_worker_authority(tx, workspace, worker).await?;
                let allocation =
                    super::worker_ticket::current_catalog_worker_allocation(tx, workspace, source)
                        .await?
                        .ok_or_else(launch_denied)?;
                // Allocation authority alone can admit a reserved Worker. Require
                // its exact registration here, and bind the launch to the current
                // grant, not to a create response or a Runtime observation.
                let row = tx
                    .query_opt(
                        "SELECT b.caller_account_id, b.grant_id, g.grant_json,
                                b.config_bundle_json, w.created_at
                         FROM core_worker_launch_bindings b
                         JOIN core_worker_execution_grants g ON g.workspace_id=b.workspace_id
                           AND g.grant_id=b.grant_id AND g.creation_operation_id=b.operation_id
                           AND g.runtime_id=b.runtime_id AND g.worker_id=b.worker_id
                         JOIN worker_registry r ON r.workspace_id=b.workspace_id
                           AND r.runtime_id=b.runtime_id AND r.worker_id=b.worker_id
                         JOIN workspaces w ON w.workspace_id=b.workspace_id
                         WHERE b.workspace_id=$1 AND b.operation_id=$2
                           AND b.runtime_id=$3 AND b.worker_id=$4 AND g.revoked=0
                           AND b.caller_account_id IS NOT NULL
                           AND g.policy_id IS NULL AND g.policy_authorization_key IS NULL
                         FOR SHARE OF b, g, r",
                        &[&workspace, &allocation, runtime, &worker],
                    )
                    .await
                    .map_err(unavailable)?
                    .ok_or_else(launch_denied)?;
                let issuer: &str = row.try_get(0).map_err(unavailable)?;
                let grant_id: &str = row.try_get(1).map_err(unavailable)?;
                let grant: CoreWorkerExecutionGrant =
                    decode_launch(row.try_get(2).map_err(unavailable)?)?;
                if check_account_grant(&grant, issuer).is_err()
                    || grant.workspace_id != workspace
                    || grant.creation_operation_id != allocation
                    || grant.runtime_id != *runtime
                    || grant.worker_id != worker
                    || grant.grant_id != grant_id
                {
                    return Err(launch_denied());
                }
                let bundle: ConfigBundle = decode_launch(row.try_get(3).map_err(unavailable)?)?;
                if !bundle_matches_grant(&bundle, &grant) {
                    return Err(launch_denied());
                }
                let created_at = row.try_get(4).map_err(unavailable)?;
                let state = super::workspace_bootstrap::read_config(tx, workspace)
                    .await
                    .map_err(|error| match error {
                        Error::DbExecutorUnavailable => Error::DbExecutorUnavailable,
                        _ => Error::Store("Invalid or missing current Workspace config".into()),
                    })?;
                Ok((grant, bundle, state, created_at))
            })
            .await
    }

    /// Read completed legacy evidence only. ``None`` means the operation is not
    /// a legacy one, never that its previous execution is unknown or resumable.
    pub(crate) async fn read_legacy_worker_creation(
        &self,
        workspace: &str,
        issuer: &str,
        operation: &str,
        fingerprint: &str,
        runtime: &str,
        requested_singleton: Option<&str>,
    ) -> Result<Option<(WorkerRegistryRecord, String, Option<String>)>> {
        self.pool().transact(async |tx| {
            let row = tx.query_opt(
                "SELECT l.caller_fingerprint,l.worker_id,l.runtime_id,l.config_bundle_json
                   FROM legacy_core_worker_launch_bindings l
                  WHERE l.workspace_id=$1 AND l.operation_id=$2",
                &[&workspace, &operation],
            ).await.map_err(unavailable)?;
            let Some(row) = row else { return Ok(None) };
            require_launch_member(tx, workspace, issuer).await?;
            let worker_id: &str = row.try_get(1).map_err(unavailable)?;
            let saved_runtime: &str = row.try_get(2).map_err(unavailable)?;
            lock_worker_authority(tx, workspace, worker_id).await?;
            let evidence = tx.query_opt(
                "SELECT g.grant_id,g.grant_json,g.revoked,s.state,s.singleton_key,
                        r.display_name,r.profile,r.retention_state,r.transcript_ref,r.session_ref,
                        r.summary_ref,r.diagnostics_ref,r.created_at,r.updated_at,k.resource_key,
                        s.request_fingerprint
                   FROM worker_create_reservations s
                   JOIN core_worker_execution_grants g ON g.workspace_id=s.workspace_id
                        AND g.creation_operation_id=s.allocation_key
                        AND g.runtime_id=s.runtime_id AND g.worker_id=s.worker_id
              LEFT JOIN worker_registry r ON r.workspace_id=s.workspace_id
                        AND r.runtime_id=s.runtime_id AND r.worker_id=s.worker_id
              LEFT JOIN workspace_resource_keys k ON k.workspace_id=s.workspace_id
                        AND k.resource_kind='worker' AND k.resource_id=$5
                  WHERE s.workspace_id=$1 AND s.allocation_key=$2 AND s.runtime_id=$3 AND s.worker_id=$4
                    AND g.policy_id IS NULL AND g.policy_authorization_key IS NULL
                    AND (s.singleton_key IS NULL OR EXISTS (
                         SELECT 1 FROM worker_singleton_owners o WHERE o.workspace_id=s.workspace_id
                         AND o.singleton_key=s.singleton_key AND o.runtime_id=s.runtime_id
                         AND o.worker_id=s.worker_id AND o.generation=s.singleton_generation))
              FOR SHARE OF s,g",
                &[&workspace, &operation, &saved_runtime, &worker_id,
                  &crate::store::worker_resource_id(&RuntimeWorkerRef::new(saved_runtime, worker_id))],
            ).await.map_err(unavailable)?.ok_or_else(launch_denied)?;
            let grant: CoreWorkerExecutionGrant = decode_launch(evidence.try_get(1).map_err(unavailable)?)?;
            let bundle: ConfigBundle = decode_launch(row.try_get(3).map_err(unavailable)?)?;
            let grant_id: &str = evidence.try_get(0).map_err(unavailable)?;
            if check_account_grant(&grant, issuer).is_err()
                || grant.workspace_id != workspace || grant.creation_operation_id != operation
                || grant.worker_id != worker_id || grant.runtime_id != saved_runtime
                || grant.grant_id != grant_id || !bundle_matches_grant(&bundle, &grant)
                || evidence.try_get::<_, i32>(2).map_err(unavailable)? != 0
            {
                return Err(launch_denied());
            }
            if row.try_get::<_, &str>(0).map_err(unavailable)? != fingerprint || saved_runtime != runtime {
                return Err(conflict("Worker creation operation already bound to different input"));
            }
            // A reserved row can already have a registry entry and a public key.
            // They are not completion evidence and cannot enable dispatch.
            if evidence.try_get::<_, &str>(3).map_err(unavailable)? != "created" {
                return Err(conflict("Legacy Worker operation is not confirmed created; history cannot be resumed"));
            }
            let singleton: Option<String> = evidence.try_get(4).map_err(unavailable)?;
            if evidence.try_get::<_, Option<&str>>(15).map_err(unavailable)? != Some(fingerprint)
                || singleton.as_deref() != requested_singleton
            {
                return Err(conflict("Worker creation operation already bound to different input"));
            }
            let key: String = evidence.try_get::<_, Option<String>>(14).map_err(unavailable)?
                .ok_or_else(|| conflict("Legacy Worker operation has no retained resource key"))?;
            let record = WorkerRegistryRecord {
                workspace_id: workspace.into(),
                worker: RuntimeWorkerRef::new(saved_runtime, worker_id),
                display_name: evidence.try_get::<_, Option<String>>(5).map_err(unavailable)?
                    .ok_or_else(|| conflict("Legacy Worker operation has no retained registration"))?,
                profile: evidence.try_get(6).map_err(unavailable)?,
                retention_state: evidence.try_get(7).map_err(unavailable)?,
                transcript_ref: evidence.try_get(8).map_err(unavailable)?,
                session_ref: evidence.try_get(9).map_err(unavailable)?,
                summary_ref: evidence.try_get(10).map_err(unavailable)?,
                diagnostics_ref: evidence.try_get(11).map_err(unavailable)?,
                created_at: evidence.try_get(12).map_err(unavailable)?,
                updated_at: evidence.try_get(13).map_err(unavailable)?,
            };
            Ok(Some((record, key, singleton)))
        }).await
    }
}

impl PostgresCatalog {
    /// The trusted launch caller has authenticated the issuer, resolved the
    /// assignment and Profile bundle, and frozen the Worker ID and fingerprints.
    /// `creation_operation_id` is also the allocation key, as for SQLite core
    /// launch. This binds the grant and optional lease before Runtime execution.
    /// A replacement needs the exact prior lease and confirmed terminal removal.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn reserve_account_worker(
        &self,
        issuer_account_id: &str,
        grant: &CoreWorkerExecutionGrant,
        request_fingerprint: &str,
        create_fingerprint: &str,
        singleton_key: Option<&str>,
        expected_owner: Option<&WorkerSingletonLease>,
    ) -> Result<WorkerCreateReservation> {
        let CoreWorkerGrantSource::Account { account_id } = &grant.source else {
            return Err(Error::InvalidInput(
                "PostgreSQL Worker launch supports only ordinary account-root grants".into(),
            ));
        };
        if account_id != issuer_account_id {
            return Err(Error::WorkspacePermissionDenied(
                "Worker grant issuer mismatch".into(),
            ));
        }
        if grant.reference_encoding != PermissionReferenceEncoding::FeatureSetsV2 {
            return Err(Error::InvalidInput(
                "Unsupported Worker permission encoding".into(),
            ));
        }
        validate_identifier("issuer_account_id", issuer_account_id)?;
        grant.validate().map_err(Error::InvalidInput)?;
        let worker_id = grant.worker_id.parse::<WorkerId>().map_err(|_| {
            Error::InvalidInput("Worker create binding requires a UUIDv7 Worker ID".into())
        })?;
        if worker_id.to_string() != grant.worker_id {
            return Err(Error::InvalidInput(
                "Worker ID must use canonical UUID spelling".into(),
            ));
        }
        validate_identifier("request_fingerprint", request_fingerprint)?;
        validate_identifier("create_fingerprint", create_fingerprint)?;
        if let Some(key) = singleton_key {
            validate_worker_singleton_key(key)?;
            if crate::hosts::is_reserved_internal_worker_singleton_key(key)
                || key.starts_with(crate::subjektiv::SUBJECT_WORKER_SINGLETON_PREFIX)
            {
                return Err(Error::InvalidInput(
                    "Backend-managed Worker singleton key".into(),
                ));
            }
        }
        if let Some(old) = expected_owner
            && (singleton_key != Some(old.key.as_str()) || old.worker.worker_id == grant.worker_id)
        {
            return Err(Error::InvalidInput(
                "Worker singleton replacement requires a matching key and a new Worker ID".into(),
            ));
        }
        let workspace = grant.workspace_id.as_str();
        let runtime = grant.runtime_id.as_str();
        let worker = RuntimeWorkerRef::new(runtime, grant.worker_id.as_str());
        let allocation = grant.creation_operation_id.as_str();

        let singleton = self
            .pool()
            .transact(async |tx| {
                lock_worker_authority(tx, workspace, &worker.worker_id).await?;
                if !workspace_access_in_transaction(tx, workspace, issuer_account_id).await? {
                    return Err(Error::WorkspacePermissionDenied(
                        "Workspace membership required".into(),
                    ));
                }
                super::subject_lifecycle::require_unfenced_subject_use(
                    tx,
                    workspace,
                    super::subject_lifecycle::LegacySubjectUse {
                        singleton_key,
                        worker: Some(&worker),
                        allocation_key: Some(allocation),
                        ..Default::default()
                    },
                )
                .await?;
                // Exact replay of a still-live binding, not a new grant issuance.
                let saved = tx.query_opt(
                "SELECT s.runtime_id,s.worker_id,s.request_fingerprint,s.create_fingerprint,
                        s.singleton_key,s.singleton_generation,g.grant_json
                 FROM worker_create_reservations s
                 LEFT JOIN core_worker_execution_grants g ON g.workspace_id=s.workspace_id
                   AND g.runtime_id=s.runtime_id AND g.worker_id=s.worker_id
                   AND g.creation_operation_id=s.allocation_key AND g.grant_id=$3
                   AND g.policy_id IS NULL AND g.policy_authorization_key IS NULL AND g.revoked=0
                 WHERE s.workspace_id=$1 AND s.allocation_key=$2",
                &[&workspace, &allocation, &grant.grant_id],
            ).await.map_err(unavailable)?;
                if let Some(row) = saved {
                    let saved_runtime: String = row.try_get(0).map_err(unavailable)?;
                    let saved_worker: String = row.try_get(1).map_err(unavailable)?;
                    let saved_request: Option<String> = row.try_get(2).map_err(unavailable)?;
                    let saved_fingerprint: String = row.try_get(3).map_err(unavailable)?;
                    let key: Option<String> = row.try_get(4).map_err(unavailable)?;
                    let generation: Option<i64> = row.try_get(5).map_err(unavailable)?;
                    let saved_grant: Option<String> = row.try_get(6).map_err(unavailable)?;
                    let saved_grant = saved_grant
                        .as_deref()
                        .map(serde_json::from_str::<CoreWorkerExecutionGrant>)
                        .transpose()
                        .map_err(|_| Error::Store("Invalid retained Core Worker grant".into()))?;
                    if saved_runtime != runtime
                        || saved_worker != grant.worker_id
                        || saved_request.as_deref() != Some(request_fingerprint)
                        || saved_fingerprint != create_fingerprint
                        || key.as_deref() != singleton_key
                        || saved_grant.as_ref() != Some(grant)
                    {
                        return Err(conflict("Worker allocation is already bound or revoked"));
                    }
                    require_current_create(tx, workspace, &worker, create_fingerprint).await?;
                    return match (key, generation) {
                        (None, None) => Ok(None),
                        (Some(key), Some(generation)) if generation > 0 => {
                            Ok(Some(WorkerSingletonLease {
                                key,
                                generation: generation as u64,
                                worker: worker.clone(),
                            }))
                        }
                        _ => Err(Error::Store(
                            "Invalid retained Worker singleton lease".into(),
                        )),
                    };
                }

                insert_worker_reservation(
                    tx,
                    grant,
                    &worker,
                    request_fingerprint,
                    create_fingerprint,
                    singleton_key,
                    expected_owner,
                )
                .await
            })
            .await?;
        Ok(WorkerCreateReservation {
            worker_id,
            create_fingerprint: create_fingerprint.to_owned(),
            subjektiv_memory_settings: None,
            feature_initialization: Default::default(),
            singleton,
        })
    }

    /// Persist a trusted Runtime creation observation for the exact live
    /// reservation. A delayed observation cannot revive a removed identity.
    pub(crate) async fn register_worker(
        &self,
        record: &WorkerRegistryRecord,
        create_fingerprint: &str,
    ) -> Result<()> {
        let workspace = record.workspace_id.as_str();
        let worker = &record.worker;
        self.pool()
            .transact(async |tx| {
                lock_worker_authority(tx, workspace, &worker.worker_id).await?;
                require_current_create(tx, workspace, worker, create_fingerprint).await?;
                upsert_registry(tx, record).await
            })
            .await
    }

    /// Complete creation after the Runtime observation has been registered.
    pub(crate) async fn complete_worker_create(
        &self,
        workspace: &str,
        worker: &RuntimeWorkerRef,
        create_fingerprint: &str,
    ) -> Result<()> {
        self.pool()
            .transact(async |tx| {
                lock_worker_authority(tx, workspace, &worker.worker_id).await?;
                require_current_create(tx, workspace, worker, create_fingerprint).await?;
                mark_create_completed(tx, workspace, worker).await
            })
            .await
    }

    /// Record confirmed terminal removal (including failed creation with no
    /// surviving Worker). Retain the reservation and singleton generation so
    /// the identity cannot be resurrected or the generation reused.
    #[cfg(test)]
    pub(crate) async fn remove_worker(
        &self,
        workspace: &str,
        worker: &RuntimeWorkerRef,
        create_fingerprint: &str,
    ) -> Result<()> {
        self.pool().transact(async |tx| {
            lock_worker_authority(tx, workspace, &worker.worker_id).await?;
            let matched = tx.execute(
                "UPDATE worker_create_reservations
                 SET state='removed',updated_at=CASE WHEN state='removed' THEN updated_at ELSE $5 END
                 WHERE workspace_id=$1 AND runtime_id=$2 AND worker_id=$3 AND create_fingerprint=$4
                   AND NOT EXISTS (SELECT 1 FROM legacy_core_worker_launch_bindings l
                       WHERE l.workspace_id=$1 AND l.runtime_id=$2 AND l.worker_id=$3)",
                &[&workspace, &worker.runtime_id, &worker.worker_id, &create_fingerprint, &now_rfc3339()],
            ).await.map_err(unavailable)?;
            if matched != 1 {
                return Err(conflict("Worker removal does not match its retained create binding"));
            }
            tx.execute(
                "DELETE FROM worker_registry WHERE workspace_id=$1 AND runtime_id=$2 AND worker_id=$3",
                &[&workspace, &worker.runtime_id, &worker.worker_id],
            ).await.map_err(unavailable)?;
            tx.execute(
                "UPDATE core_worker_execution_grants SET revoked=1
                 WHERE workspace_id=$1 AND runtime_id=$2 AND worker_id=$3 AND revoked=0",
                &[&workspace, &worker.runtime_id, &worker.worker_id],
            ).await.map_err(unavailable)?;
            Ok(())
        }).await
    }

    /// Owner-authorized revocation with the same receipt identity as SQLite.
    /// A removal does not manufacture an owner decision or its receipt.
    pub(crate) async fn revoke_core_worker_execution_grant(
        self: &Arc<Self>,
        workspace: &str,
        account: &str,
        grant_id: &str,
        operation_key: &str,
    ) -> Result<()> {
        if operation_key.trim().is_empty()
            || operation_key.len() > 256
            || operation_key.contains('\0')
            || grant_id.contains('\0')
        {
            return Err(Error::InvalidInput(
                "Invalid core grant revocation input".into(),
            ));
        }
        let catalog = self.clone();
        let account = account.to_owned();
        let grant_id = grant_id.to_owned();
        let operation_key = operation_key.to_owned();
        self.drive_authority_change(workspace.to_owned(), move |workspace| async move {
            catalog
                .revoke_core_grant_in_catalog(&workspace, &account, &grant_id, &operation_key)
                .await
        })
        .await
    }

    async fn revoke_core_grant_in_catalog(
        &self,
        workspace: &str,
        account: &str,
        grant_id: &str,
        operation_key: &str,
    ) -> Result<()> {
        self.pool().transact(async |tx| {
            self.require_drive_writer(tx).await?;
            if !workspace_access_in_transaction(tx, workspace, account).await?
                || tx.query_opt("SELECT 1 FROM workspaces WHERE workspace_id=$1 AND owner_account_id=$2 AND state='active' FOR SHARE", &[&workspace, &account])
                    .await.map_err(unavailable)?.is_none() {
                return Err(Error::WorkspacePermissionDenied("Workspace owner required to revoke a core Worker grant".into()));
            }
            let receipt = tx.query_opt(
                "SELECT actor_account_id,grant_id FROM core_worker_grant_revocations
                 WHERE workspace_id=$1 AND operation_key=$2",
                &[&workspace, &operation_key],
            ).await.map_err(unavailable)?;
            if let Some(receipt) = receipt {
                return match_revocation(&receipt, account, grant_id);
            }
            // Drive's final authority read takes a share lock on this grant.
            // It must wait if an unacknowledged PG COMMIT outlives the local fence.
            let changed = tx.execute(
                "UPDATE core_worker_execution_grants SET revoked=1 WHERE workspace_id=$1 AND grant_id=$2",
                &[&workspace, &grant_id],
            ).await.map_err(unavailable)?;
            if changed != 1 {
                return Err(Error::InvalidInput("Core Worker grant not found".into()));
            }
            if tx.execute(
                "INSERT INTO core_worker_grant_revocations (workspace_id, operation_key, actor_account_id, grant_id)
                 VALUES ($1,$2,$3,$4) ON CONFLICT (workspace_id, operation_key) DO NOTHING",
                &[&workspace, &operation_key, &account, &grant_id],
            ).await.map_err(unavailable)? == 0 {
                let receipt = tx.query_one(
                    "SELECT actor_account_id,grant_id FROM core_worker_grant_revocations
                     WHERE workspace_id=$1 AND operation_key=$2",
                    &[&workspace, &operation_key],
                ).await.map_err(unavailable)?;
                match_revocation(&receipt, account, grant_id)?;
            }
            Ok(())
        }).await
    }
}

fn match_revocation(row: &tokio_postgres::Row, account: &str, grant_id: &str) -> Result<()> {
    if row.try_get::<_, &str>(0).map_err(unavailable)? != account
        || row.try_get::<_, &str>(1).map_err(unavailable)? != grant_id
    {
        return Err(Error::InvalidInput(
            "Core grant revocation operation reused with different input".into(),
        ));
    }
    Ok(())
}

/// An observed lease is not authority to replace it. The update requires that
/// exact lease to still name a terminal predecessor.
async fn observe_singleton(
    tx: &Transaction<'_>,
    workspace: &str,
    key: &str,
) -> Result<Option<WorkerSingletonLease>> {
    let row = tx
        .query_opt(
            "SELECT runtime_id,worker_id,generation FROM worker_singleton_owners
         WHERE workspace_id=$1 AND singleton_key=$2",
            &[&workspace, &key],
        )
        .await
        .map_err(unavailable)?;
    row.map(|row| {
        let runtime: String = row.try_get(0).map_err(unavailable)?;
        let worker: String = row.try_get(1).map_err(unavailable)?;
        let generation: i64 = row.try_get(2).map_err(unavailable)?;
        Ok(WorkerSingletonLease {
            key: key.into(),
            worker: RuntimeWorkerRef::new(runtime, worker),
            generation: u64::try_from(generation)
                .map_err(|_| conflict("Invalid singleton generation"))?,
        })
    })
    .transpose()
}

// All callers already hold the new Worker fence. SQL CAS also states the full
// old owner identity and exact generation, and requires a terminal predecessor.
async fn claim_singleton(
    tx: &Transaction<'_>,
    workspace: &str,
    key: &str,
    worker: &RuntimeWorkerRef,
    expected: Option<&WorkerSingletonLease>,
    now: &str,
) -> Result<i64> {
    let (changed, generation) = if let Some(old) = expected {
        let previous = i64::try_from(old.generation)
            .ok()
            .filter(|g| *g > 0)
            .ok_or_else(|| conflict("Invalid singleton generation"))?;
        let generation = previous
            .checked_add(1)
            .ok_or_else(|| conflict("Worker singleton generation exhausted"))?;
        let changed = tx.execute(
            "UPDATE worker_singleton_owners o SET runtime_id=$6,worker_id=$7,generation=$8,updated_at=$9
             WHERE o.workspace_id=$1 AND o.singleton_key=$2 AND o.runtime_id=$3 AND o.worker_id=$4
               AND o.generation=$5
               AND EXISTS (SELECT 1 FROM worker_create_reservations s
                           WHERE s.workspace_id=o.workspace_id AND s.runtime_id=o.runtime_id
                             AND s.worker_id=o.worker_id AND s.singleton_key=o.singleton_key
                             AND s.singleton_generation=o.generation AND s.state='removed')
               AND NOT EXISTS (SELECT 1 FROM worker_registry r WHERE r.workspace_id=o.workspace_id
                               AND r.runtime_id=o.runtime_id AND r.worker_id=o.worker_id)
               AND NOT EXISTS (SELECT 1 FROM worker_singleton_owners owned
                               WHERE owned.workspace_id=o.workspace_id AND owned.worker_id=$7)",
            &[&workspace, &key, &old.worker.runtime_id, &old.worker.worker_id, &previous,
              &worker.runtime_id, &worker.worker_id, &generation, &now],
        ).await.map_err(unavailable)?;
        (changed, generation)
    } else {
        let changed = tx
            .execute(
                "INSERT INTO worker_singleton_owners
                 (workspace_id,singleton_key,runtime_id,worker_id,generation,created_at,updated_at)
             VALUES ($1,$2,$3,$4,1,$5,$5) ON CONFLICT DO NOTHING",
                &[
                    &workspace,
                    &key,
                    &worker.runtime_id,
                    &worker.worker_id,
                    &now,
                ],
            )
            .await
            .map_err(unavailable)?;
        (changed, 1)
    };
    if changed != 1 {
        return Err(conflict(
            "Worker singleton ownership changed or predecessor is not terminal",
        ));
    }
    Ok(generation)
}

async fn require_current_create(
    tx: &Transaction<'_>,
    workspace: &str,
    worker: &RuntimeWorkerRef,
    create_fingerprint: &str,
) -> Result<()> {
    if tx
        .query_opt(
            "SELECT 1 FROM worker_create_reservations s
         WHERE s.workspace_id=$1 AND s.runtime_id=$2 AND s.worker_id=$3 AND s.create_fingerprint=$4
           AND s.state IN ('reserved','created')
           AND NOT EXISTS (SELECT 1 FROM legacy_core_worker_launch_bindings l
               WHERE l.workspace_id=s.workspace_id AND l.operation_id=s.allocation_key)
           AND (s.singleton_key IS NULL OR EXISTS (
               SELECT 1 FROM worker_singleton_owners o WHERE o.workspace_id=s.workspace_id
               AND o.singleton_key=s.singleton_key AND o.runtime_id=s.runtime_id
               AND o.worker_id=s.worker_id AND o.generation=s.singleton_generation))",
            &[
                &workspace,
                &worker.runtime_id,
                &worker.worker_id,
                &create_fingerprint,
            ],
        )
        .await
        .map_err(unavailable)?
        .is_none()
    {
        return Err(conflict(
            "Worker create binding is missing, terminal, or fenced",
        ));
    }
    Ok(())
}

fn conflict(message: &str) -> Error {
    Error::RepositoryConflict(message.into())
}

#[derive(Debug, Clone)]
pub(crate) struct AccountWorkerLaunch {
    pub reservation: WorkerCreateReservation,
    pub grant: CoreWorkerExecutionGrant,
    pub bundle: ConfigBundle,
    saved_binding_id: Option<String>,
    pub request_fingerprint: String,
    failure_preimage: Option<String>,
    pub completed: Option<CompletedAccountWorkerLaunch>,
    pub external_startup_links: Vec<crate::store::WorkerWorkdirLinkRecord>,
}

#[derive(Debug, Clone)]
pub(crate) struct CompletedAccountWorkerLaunch {
    pub record: WorkerRegistryRecord,
    pub resource_key: String,
}

impl AccountWorkerLaunch {
    pub(crate) fn observed_failure(&self) -> Option<runtime_api::startup::WorkerCreateFailure> {
        decode_account_create_failure(self.failure_preimage.as_deref()?)
    }

    pub(crate) fn same_pending_attempt(&self, original: &Self) -> bool {
        self.completed.is_none()
            && self.grant.grant_id == original.grant.grant_id
            && self.grant.runtime_id == original.grant.runtime_id
            && self.grant.worker_id == original.grant.worker_id
            && self.reservation.create_fingerprint == original.reservation.create_fingerprint
            && self.reservation.singleton == original.reservation.singleton
            && self.saved_binding_id == original.saved_binding_id
            && self.failure_preimage == original.failure_preimage
    }

    pub(crate) fn can_reconcile(&self, binding_id: &str) -> bool {
        self.saved_binding_id.as_deref() == Some(binding_id)
            && self
                .observed_failure()
                .as_ref()
                .is_some_and(observed_reservation_finalize_failure)
    }
}

fn decode_account_create_failure(
    encoded: &str,
) -> Option<runtime_api::startup::WorkerCreateFailure> {
    use runtime_api::startup::{
        DecodeStoredWorkerCreateFailure, decode_stored_worker_create_failure,
    };
    match decode_stored_worker_create_failure(encoded) {
        DecodeStoredWorkerCreateFailure::Known(failure) => Some(failure),
        _ => None,
    }
}

// Only pre-upgrade PG rows can carry a generation. A new failure record
// is diagnostic evidence and cannot supply one.
fn observed_reservation_finalize_failure(
    failure: &runtime_api::startup::WorkerCreateFailure,
) -> bool {
    use runtime_api::startup::{CompensationOutcome, CreationAcceptance, FinalizeStage};
    let facts = failure.operation();
    facts.acceptance == CreationAcceptance::Accepted
        && facts.backend_compensation == Some(CompensationOutcome::Unknown)
        && facts.finalize.as_ref().is_some_and(|f| {
            matches!(
                f.stage,
                FinalizeStage::CreateReservation | FinalizeStage::WorkerRegistry
            )
        })
}

pub(crate) struct AccountWorkerFinalizeFailure {
    pub(crate) error: Error,
    pub(crate) stage: runtime_api::startup::FinalizeStage,
    /// A write failed inside the transaction body, before COMMIT was sent.
    pub(crate) write_failed_before_commit: bool,
}

pub(crate) enum AccountWorkerFinalization<'a> {
    DispatchAccepted(&'a AccountWorkerLaunch),
    Reconcile(&'a AccountWorkerLaunch),
}

#[derive(Clone, Copy)]
enum LaunchCaller<'a> {
    Account(&'a str),
    SubjectAssignment {
        source: &'a VerifiedRuntimeRequestSource,
        native: &'a SubjektivStore,
    },
    // The signed destination Runtime is reading a frozen bundle, not acting as
    // the issuer. Its current binding is checked separately from grant lineage.
    SubjectCreateConfig(&'a SubjektivStore),
}

impl<'a> LaunchCaller<'a> {
    fn account(self) -> Option<&'a str> {
        match self {
            Self::Account(account) => Some(account),
            _ => None,
        }
    }
}

enum LaunchDraft<'a> {
    Account(&'a CoreWorkerExecutionGrant),
    SubjectAssignment {
        profile: &'a str,
        explicit: Option<&'a PermissionAssignment>,
    },
}

impl PostgresCatalog {
    // Do not hold a PG lease while waiting for the native writer. The owned
    // native executor keeps the writer through PG COMMIT even if the HTTP
    // waiter is canceled. This helper never dispatches anything to a Runtime.
    async fn with_native_launch<T: Send + 'static>(
        self: &Arc<Self>,
        workspace: &str,
        action: impl FnOnce(&Self, &tokio::runtime::Handle, &str, &SubjektivStore) -> Result<T>
        + Send
        + 'static,
    ) -> Result<T> {
        let executor = self
            .native_subjects
            .as_ref()
            .ok_or(Error::DbExecutorUnavailable)?
            .executor()?;
        let catalog = self.clone();
        let workspace = workspace.to_owned();
        let runtime = tokio::runtime::Handle::current();
        executor
            .run(move || {
                catalog
                    .native_subjects
                    .as_ref()
                    .ok_or(Error::DbExecutorUnavailable)?
                    .with_writer_fence(&workspace, |native| {
                        action(&catalog, &runtime, &workspace, native)
                    })
            })
            .await
    }

    /// Call before evaluating mutable Profile/default settings. A created reservation
    /// is historical acceptance, not permission to dispatch or register again.
    pub(crate) async fn load_account_worker_launch(
        &self,
        workspace: &str,
        issuer: &str,
        operation_id: &str,
        caller_fingerprint: &str,
        binding_id: &str,
    ) -> Result<Option<AccountWorkerLaunch>> {
        self.load_worker_launch(
            workspace,
            LaunchCaller::Account(issuer),
            operation_id,
            caller_fingerprint,
            binding_id,
        )
        .await
    }

    pub(crate) async fn load_subject_worker_launch(
        self: &Arc<Self>,
        workspace: &str,
        source: &VerifiedRuntimeRequestSource,
        operation_id: &str,
        caller_fingerprint: &str,
        binding_id: &str,
    ) -> Result<Option<AccountWorkerLaunch>> {
        self.probe_subject_launch_origin(workspace, source).await?;
        let (source, operation_id, caller_fingerprint, binding_id) = (
            source.clone(),
            operation_id.to_owned(),
            caller_fingerprint.to_owned(),
            binding_id.to_owned(),
        );
        self.with_native_launch(workspace, move |catalog, runtime, workspace, native| {
            runtime.block_on(catalog.load_worker_launch(
                workspace,
                LaunchCaller::SubjectAssignment {
                    source: &source,
                    native,
                },
                &operation_id,
                &caller_fingerprint,
                &binding_id,
            ))
        })
        .await
    }

    async fn probe_subject_launch_origin(
        &self,
        workspace: &str,
        source: &VerifiedRuntimeRequestSource,
    ) -> Result<()> {
        // Address only; ineligible sources cannot provision a native store.
        // Drop this transaction before taking the native writer, then reread.
        self.pool()
            .transact(async |tx| {
                signed_launch_origin(tx, workspace, source).await?;
                Ok(())
            })
            .await
    }

    async fn load_worker_launch(
        &self,
        workspace: &str,
        caller: LaunchCaller<'_>,
        operation_id: &str,
        caller_fingerprint: &str,
        binding_id: &str,
    ) -> Result<Option<AccountWorkerLaunch>> {
        self.pool()
            .transact(async |tx| {
                load_launch(
                    tx,
                    self,
                    workspace,
                    operation_id,
                    caller,
                    Some(caller_fingerprint),
                    binding_id,
                )
                .await
            })
            .await
    }

    /// The caller supplies the authenticated issuer and frozen request metadata.
    /// Drafts from the existing resolver have an empty Worker ID. Allocation is
    /// serialized by operation. Only the inserting transaction returns dispatch
    /// permission; existing reservations are reconciliation only.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn reserve_account_worker_launch(
        &self,
        issuer: &str,
        binding_id: &str,
        caller_fingerprint: &str,
        request_fingerprint: &str,
        create_fingerprint: &str,
        draft_grant: &CoreWorkerExecutionGrant,
        bundle: &ConfigBundle,
        singleton_key: Option<&str>,
        display_name: &str,
        workdirs: &[PreparedWorkerWorkdir],
    ) -> Result<(AccountWorkerLaunch, bool)> {
        self.reserve_worker_launch(
            LaunchCaller::Account(issuer),
            &draft_grant.workspace_id,
            &draft_grant.runtime_id,
            &draft_grant.creation_operation_id,
            binding_id,
            caller_fingerprint,
            request_fingerprint,
            create_fingerprint,
            LaunchDraft::Account(draft_grant),
            bundle,
            singleton_key,
            display_name,
            workdirs,
        )
        .await
    }

    /// Use the signed Worker's existing control operation and input fingerprint.
    /// Finish the ordinary post-registry spawn bindings. This transaction is
    /// separate from Runtime acceptance/compensation: a refused binding must
    /// not delete a Worker whose creation already committed.
    pub(crate) async fn persist_subject_spawn_control(
        self: &Arc<Self>,
        workspace: &str,
        source: &VerifiedRuntimeRequestSource,
        operation: &crate::hosts::WorkerControlOperation,
        public_operation: &str,
        binding_id: &str,
        expected_child: &RuntimeWorkerRef,
    ) -> Result<()> {
        self.probe_subject_launch_origin(workspace, source).await?;
        let (source, operation, public_operation, binding_id, expected_child) = (
            source.clone(),
            operation.clone(),
            public_operation.to_owned(),
            binding_id.to_owned(),
            expected_child.clone(),
        );
        self.with_native_launch(workspace, move |catalog, runtime, workspace, native| {
            runtime.block_on(catalog.pool().transact(async |tx| {
                let launch = load_launch(
                    tx,
                    catalog,
                    workspace,
                    &operation.operation_id,
                    LaunchCaller::SubjectAssignment {
                        source: &source,
                        native,
                    },
                    Some(&operation.input_fingerprint),
                    &binding_id,
                )
                .await?
                .ok_or_else(launch_denied)?;
                let child = launch.completed.ok_or_else(launch_denied)?.record.worker;
                if child != expected_child {
                    return Err(launch_denied());
                }
                let controller = RuntimeWorkerRef::new(
                    &source.runtime_id,
                    source.worker_id.as_deref().ok_or_else(launch_denied)?,
                );
                write_spawn_control(
                    tx,
                    workspace,
                    &child,
                    &controller,
                    "reply",
                    "execution_grant",
                    &format!("worker-reply:{}", operation.operation_id),
                    &["notify"],
                )
                .await?;
                write_spawn_control(
                    tx,
                    workspace,
                    &controller,
                    &child,
                    "spawned",
                    "worker_spawn",
                    &public_operation,
                    &[
                        "send_input",
                        "notify",
                        "cancel",
                        "stop",
                        "restore",
                        "remove",
                        "observe",
                        "workdir_connections",
                    ],
                )
                .await?;
                Ok(())
            }))
        })
        .await
    }

    /// A draft grant is resolved only on the insertion path, inside both fences.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn reserve_subject_worker_launch(
        self: &Arc<Self>,
        workspace: &str,
        source: &VerifiedRuntimeRequestSource,
        destination_runtime: &str,
        binding_id: &str,
        operation: &str,
        caller_fingerprint: &str,
        request_fingerprint: &str,
        create_fingerprint: &str,
        profile: &str,
        explicit: Option<&PermissionAssignment>,
        bundle: &ConfigBundle,
        singleton_key: Option<&str>,
        display_name: &str,
    ) -> Result<(AccountWorkerLaunch, bool)> {
        self.probe_subject_launch_origin(workspace, source).await?;
        let source = source.clone();
        let destination_runtime = destination_runtime.to_owned();
        let binding_id = binding_id.to_owned();
        let operation = operation.to_owned();
        let caller_fingerprint = caller_fingerprint.to_owned();
        let request_fingerprint = request_fingerprint.to_owned();
        let create_fingerprint = create_fingerprint.to_owned();
        let profile = profile.to_owned();
        let explicit = explicit.cloned();
        let bundle = bundle.clone();
        let singleton_key = singleton_key.map(str::to_owned);
        let display_name = display_name.to_owned();
        self.with_native_launch(workspace, move |catalog, runtime, workspace, native| {
            runtime.block_on(catalog.reserve_worker_launch(
                LaunchCaller::SubjectAssignment {
                    source: &source,
                    native,
                },
                workspace,
                &destination_runtime,
                &operation,
                &binding_id,
                &caller_fingerprint,
                &request_fingerprint,
                &create_fingerprint,
                LaunchDraft::SubjectAssignment {
                    profile: &profile,
                    explicit: explicit.as_ref(),
                },
                &bundle,
                singleton_key.as_deref(),
                &display_name,
                &[],
            ))
        })
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn reserve_worker_launch(
        &self,
        caller: LaunchCaller<'_>,
        workspace: &str,
        runtime: &str,
        operation: &str,
        binding_id: &str,
        caller_fingerprint: &str,
        request_fingerprint: &str,
        create_fingerprint: &str,
        draft: LaunchDraft<'_>,
        bundle: &ConfigBundle,
        singleton_key: Option<&str>,
        display_name: &str,
        workdirs: &[PreparedWorkerWorkdir],
    ) -> Result<(AccountWorkerLaunch, bool)> {
        validate_identifier("creation_operation_id", operation)?;
        validate_identifier("caller_fingerprint", caller_fingerprint)?;
        self.pool()
            .transact(async |tx| {
                if let Some(issuer) = caller.account() {
                    require_launch_member(tx, workspace, issuer).await?;
                }
                tx.query_one(
                    "SELECT pg_advisory_xact_lock(hashtextextended(jsonb_build_array(
                    'yoi-account-worker-launch'::text,$1::text,$2::text)::text,0))",
                    &[&workspace, &operation],
                )
                .await
                .map_err(unavailable)?;
                if let Some(saved) = load_launch(
                    tx,
                    self,
                    workspace,
                    operation,
                    caller,
                    Some(caller_fingerprint),
                    binding_id,
                )
                .await?
                {
                    if saved.grant.runtime_id != runtime
                        || saved
                            .reservation
                            .singleton
                            .as_ref()
                            .map(|lease| lease.key.as_str())
                            != singleton_key
                    {
                        return Err(conflict(
                            "Worker launch replay targets different Runtime or singleton",
                        ));
                    }
                    return Ok((saved, false));
                }

                validate_identifier("request_fingerprint", request_fingerprint)?;
                validate_identifier("create_fingerprint", create_fingerprint)?;
                let mut grant = match (caller, draft) {
                    (LaunchCaller::Account(_), LaunchDraft::Account(grant)) => grant.clone(),
                    (
                        LaunchCaller::SubjectAssignment { source, native },
                        LaunchDraft::SubjectAssignment { profile, explicit },
                    ) => {
                        super::subject_core_grant::prepare_subject_assignment(
                            tx,
                            self,
                            workspace,
                            source,
                            native,
                            explicit,
                            runtime,
                            profile,
                            &bundle.metadata.digest,
                            operation,
                        )
                        .await?
                    }
                    _ => return Err(launch_denied()),
                };
                let worker_id = if grant.worker_id.is_empty() {
                    WorkerId::now_v7()
                } else {
                    canonical_worker_id(&grant.worker_id)?
                };
                grant.worker_id = worker_id.to_string();
                match caller {
                    LaunchCaller::Account(issuer) => check_account_grant(&grant, issuer)?,
                    LaunchCaller::SubjectAssignment { .. } => {
                        grant.validate().map_err(Error::InvalidInput)?
                    }
                    LaunchCaller::SubjectCreateConfig(_) => return Err(launch_denied()),
                }
                if !bundle_matches_grant(bundle, &grant) {
                    return Err(Error::InvalidInput(
                        "Worker Profile bundle does not match grant".into(),
                    ));
                }
                if let Some(key) = singleton_key {
                    validate_worker_singleton_key(key)?;
                    if crate::hosts::is_reserved_internal_worker_singleton_key(key)
                        || key.starts_with(crate::subjektiv::SUBJECT_WORKER_SINGLETON_PREFIX)
                    {
                        return Err(Error::InvalidInput(
                            "Backend-managed Worker singleton key".into(),
                        ));
                    }
                }
                let worker = RuntimeWorkerRef::new(runtime, &grant.worker_id);
                lock_worker_authority(tx, workspace, &worker.worker_id).await?;
                require_launch_binding(tx, workspace, runtime, binding_id).await?;
                super::subject_lifecycle::require_unfenced_subject_use(
                    tx, workspace, super::subject_lifecycle::LegacySubjectUse {
                        singleton_key, worker: Some(&worker), allocation_key: Some(operation), ..Default::default()
                    },
                ).await?;
                let expected_owner = match singleton_key {
                    Some(key) => observe_singleton(tx, workspace, key).await?,
                    None => None,
                };
                let singleton = insert_worker_reservation(
                    tx,
                    &grant,
                    &worker,
                    request_fingerprint,
                    create_fingerprint,
                    singleton_key,
                    expected_owner.as_ref(),
                )
                .await?;
                let external_startup_links = if workdirs.is_empty() {
                    Vec::new()
                } else {
                    reserve_startup_workdirs(tx, &grant, &worker, display_name, workdirs).await?
                };
                let bundle_json = encode_launch(bundle)?;
                tx.execute(
                    "INSERT INTO core_worker_launch_bindings
                   (workspace_id,operation_id,caller_account_id,caller_fingerprint,runtime_id,
                    worker_id,grant_id,config_bundle_json)
                 VALUES ($1,$2,$3,$4,$5,$6,$7,$8)",
                    &[
                        &workspace,
                        &operation,
                        &caller.account(),
                        &caller_fingerprint,
                        &runtime,
                        &worker.worker_id,
                        &grant.grant_id,
                        &bundle_json,
                    ],
                )
                .await
                .map_err(unavailable)?;
                if !external_startup_links.is_empty() {
                    tx.execute("INSERT INTO external_workdir_worker_launch_links (workspace_id,operation_id,links_json) VALUES ($1,$2,$3)",
                        &[&workspace, &operation, &encode_launch(&external_startup_links)?]).await.map_err(unavailable)?;
                }
                Ok((
                    AccountWorkerLaunch {
                        reservation: WorkerCreateReservation {
                            worker_id,
                            create_fingerprint: create_fingerprint.to_owned(),
                            subjektiv_memory_settings: None,
                            feature_initialization: Default::default(),
                            singleton,
                        },
                        grant,
                        bundle: bundle.clone(),
                        saved_binding_id: None,
                        request_fingerprint: request_fingerprint.to_owned(),
                        failure_preimage: None,
                        completed: None,
                        external_startup_links,
                    },
                    true,
                ))
            })
            .await
    }

    /// Preserve diagnostic facts independently of an aborted or unacknowledged
    /// completion transaction. An earlier attempt cannot overwrite a newer
    /// observation or attach a failed result after completion has won.
    pub(crate) async fn save_account_worker_launch_failure(
        &self,
        launch: &AccountWorkerLaunch,
        attempt_binding_id: &str,
        encoded: &str,
        terminalized: bool,
    ) -> Result<bool> {
        self.save_worker_launch_failure(launch, attempt_binding_id, encoded, terminalized)
            .await
    }

    pub(crate) async fn save_worker_launch_failure(
        &self,
        launch: &AccountWorkerLaunch,
        attempt_binding_id: &str,
        encoded: &str,
        terminalized: bool,
    ) -> Result<bool> {
        let state = if terminalized { "removed" } else { "reserved" };
        let grant = &launch.grant;
        let previous = launch.failure_preimage.as_deref();
        crate::worker_create_failure_store::validate_create_failure_write(previous, encoded)?;
        if launch
            .saved_binding_id
            .as_deref()
            .is_some_and(|saved| saved != attempt_binding_id)
        {
            return Ok(false);
        }
        self.pool()
            .transact(async |tx| {
                lock_worker_authority(tx, &grant.workspace_id, &grant.worker_id).await?;
                let changed = tx
                    .execute(
                        "UPDATE worker_create_reservations s SET startup_failure_json=$8
                     FROM core_worker_launch_bindings b
                     WHERE s.workspace_id=$1 AND s.allocation_key=$2 AND s.runtime_id=$3
                       AND s.worker_id=$4 AND s.create_fingerprint=$5
                       AND s.startup_failure_json IS NOT DISTINCT FROM $6 AND s.state=$10
                       AND b.workspace_id=s.workspace_id AND b.operation_id=s.allocation_key
                       AND b.runtime_id=s.runtime_id AND b.worker_id=s.worker_id
                       AND b.runtime_binding_id IS NOT DISTINCT FROM $7 AND b.grant_id=$9",
                        &[
                            &grant.workspace_id,
                            &grant.creation_operation_id,
                            &grant.runtime_id,
                            &grant.worker_id,
                            &launch.reservation.create_fingerprint,
                            &previous,
                            &launch.saved_binding_id,
                            &encoded,
                            &grant.grant_id,
                            &state,
                        ],
                    )
                    .await
                    .map_err(unavailable)?;
                Ok(changed == 1)
            })
            .await
    }

    /// Only after the shared compensation path confirmed Runtime absence. The
    /// failed completion was atomic. Clear only the provisional startup
    /// registration, never a registration with a committed key. Keep the reserved ID and
    /// singleton generation as the terminal predecessor fence.
    pub(crate) async fn terminalize_compensated_account_worker_launch(
        &self,
        issuer: &str,
        caller_fingerprint: &str,
        binding_id: &str,
        attempt: &AccountWorkerLaunch,
    ) -> Result<()> {
        self.terminalize_compensated_worker_launch(
            LaunchCaller::Account(issuer),
            caller_fingerprint,
            binding_id,
            attempt,
        )
        .await
    }

    pub(crate) async fn terminalize_compensated_subject_worker_launch(
        self: &Arc<Self>,
        source: &VerifiedRuntimeRequestSource,
        caller_fingerprint: &str,
        binding_id: &str,
        attempt: &AccountWorkerLaunch,
    ) -> Result<()> {
        let workspace = &attempt.grant.workspace_id;
        self.probe_subject_launch_origin(workspace, source).await?;
        let (source, caller_fingerprint, binding_id, attempt) = (
            source.clone(),
            caller_fingerprint.to_owned(),
            binding_id.to_owned(),
            attempt.clone(),
        );
        self.with_native_launch(workspace, move |catalog, runtime, _, native| {
            runtime.block_on(catalog.terminalize_compensated_worker_launch(
                LaunchCaller::SubjectAssignment {
                    source: &source,
                    native,
                },
                &caller_fingerprint,
                &binding_id,
                &attempt,
            ))
        })
        .await
    }

    async fn terminalize_compensated_worker_launch(
        &self,
        caller: LaunchCaller<'_>,
        caller_fingerprint: &str,
        binding_id: &str,
        attempt: &AccountWorkerLaunch,
    ) -> Result<()> {
        let grant = &attempt.grant;
        let workspace = grant.workspace_id.as_str();
        let worker = RuntimeWorkerRef::new(&grant.runtime_id, &grant.worker_id);
        self.pool()
            .transact(async |tx| {
                let current = load_launch(
                    tx,
                    self,
                    workspace,
                    &grant.creation_operation_id,
                    caller,
                    Some(caller_fingerprint),
                    binding_id,
                )
                .await?
                .ok_or_else(launch_denied)?;
                if !current.same_pending_attempt(attempt) {
                    return Err(conflict("Worker allocation changed during compensation"));
                }
                // Startup links need a registry row before the Runtime is called.
                // After confirmed absence, clearing it releases those links, not
                // the repository Workdirs. A published key is never provisional.
                tx.execute(
                    "DELETE FROM worker_registry r
                     WHERE r.workspace_id=$1 AND r.runtime_id=$2 AND r.worker_id=$3
                       AND r.retention_state='normal'
                       AND EXISTS (SELECT 1 FROM worker_workdir_links l
                           WHERE l.workspace_id=r.workspace_id AND l.runtime_id=r.runtime_id
                             AND l.worker_id=r.worker_id)
                       AND NOT EXISTS (SELECT 1 FROM workspace_resource_keys k
                           WHERE k.workspace_id=$1 AND k.resource_kind='worker' AND k.resource_id=$4)",
                    &[&workspace, &grant.runtime_id, &grant.worker_id, &crate::store::worker_resource_id(&worker)],
                ).await.map_err(unavailable)?;
                let changed = tx
                    .execute(
                        "UPDATE worker_create_reservations s SET state='removed',updated_at=$4
                 WHERE s.workspace_id=$1 AND s.runtime_id=$2 AND s.worker_id=$3
                   AND s.state='reserved' AND NOT EXISTS (SELECT 1 FROM worker_registry r
                      WHERE r.workspace_id=$1 AND r.runtime_id=$2 AND r.worker_id=$3)
                   AND NOT EXISTS (SELECT 1 FROM workspace_resource_keys k
                      WHERE k.workspace_id=$1 AND k.resource_kind='worker' AND k.resource_id=$5)",
                        &[
                            &workspace,
                            &grant.runtime_id,
                            &grant.worker_id,
                            &now_rfc3339(),
                            &crate::store::worker_resource_id(&worker),
                        ],
                    )
                    .await
                    .map_err(unavailable)?;
                if changed != 1 {
                    return Err(conflict(
                        "Worker registry or resource key survived failed creation",
                    ));
                }
                tx.execute(
                    "UPDATE core_worker_execution_grants SET revoked=1
                 WHERE workspace_id=$1 AND grant_id=$2",
                    &[&workspace, &grant.grant_id],
                )
                .await
                .map_err(unavailable)?;
                Ok(())
            })
            .await
    }

    /// Only call on a confirmed Runtime response for this allocation. Return the
    /// newly committed resource key, or None if another finisher already won.
    pub(crate) async fn complete_account_worker_launch(
        &self,
        issuer: &str,
        operation_id: &str,
        caller_fingerprint: &str,
        binding_id: &str,
        record: &WorkerRegistryRecord,
        finalization: AccountWorkerFinalization<'_>,
        workdirs: Result<Vec<ObservedWorkerWorkdir>>,
    ) -> std::result::Result<Option<String>, AccountWorkerFinalizeFailure> {
        self.complete_worker_launch(
            LaunchCaller::Account(issuer),
            operation_id,
            caller_fingerprint,
            binding_id,
            record,
            finalization,
            workdirs,
        )
        .await
    }

    pub(crate) async fn complete_subject_worker_launch(
        self: &Arc<Self>,
        source: &VerifiedRuntimeRequestSource,
        operation_id: &str,
        caller_fingerprint: &str,
        binding_id: &str,
        record: &WorkerRegistryRecord,
        finalization: AccountWorkerFinalization<'_>,
        workdirs: Result<Vec<ObservedWorkerWorkdir>>,
    ) -> std::result::Result<Option<String>, AccountWorkerFinalizeFailure> {
        fn before_write(error: Error) -> AccountWorkerFinalizeFailure {
            AccountWorkerFinalizeFailure {
                error,
                stage: runtime_api::startup::FinalizeStage::CreateReservation,
                write_failed_before_commit: false,
            }
        }
        let workspace = record.workspace_id.clone();
        self.probe_subject_launch_origin(&workspace, source)
            .await
            .map_err(before_write)?;
        let (preimage, reconcile) = match finalization {
            AccountWorkerFinalization::DispatchAccepted(launch) => (launch.clone(), false),
            AccountWorkerFinalization::Reconcile(launch) => (launch.clone(), true),
        };
        let (source, operation_id, caller_fingerprint, binding_id, record) = (
            source.clone(),
            operation_id.to_owned(),
            caller_fingerprint.to_owned(),
            binding_id.to_owned(),
            record.clone(),
        );
        self.with_native_launch(&workspace, move |catalog, runtime, _, native| {
            Ok(runtime.block_on(catalog.complete_worker_launch(
                LaunchCaller::SubjectAssignment {
                    source: &source,
                    native,
                },
                &operation_id,
                &caller_fingerprint,
                &binding_id,
                &record,
                if reconcile {
                    AccountWorkerFinalization::Reconcile(&preimage)
                } else {
                    AccountWorkerFinalization::DispatchAccepted(&preimage)
                },
                workdirs,
            )))
        })
        .await
        .map_err(before_write)?
    }

    #[allow(clippy::too_many_arguments)]
    async fn complete_worker_launch(
        &self,
        caller: LaunchCaller<'_>,
        operation_id: &str,
        caller_fingerprint: &str,
        binding_id: &str,
        record: &WorkerRegistryRecord,
        finalization: AccountWorkerFinalization<'_>,
        workdirs: Result<Vec<ObservedWorkerWorkdir>>,
    ) -> std::result::Result<Option<String>, AccountWorkerFinalizeFailure> {
        let workspace = record.workspace_id.as_str();
        use runtime_api::startup::FinalizeStage;
        let mut stage = FinalizeStage::CreateReservation;
        let mut write_failed_before_commit = false;
        let result = self
            .pool()
            .transact(async |tx| {
                let launch = load_launch(
                    tx,
                    self,
                    workspace,
                    operation_id,
                    caller,
                    Some(caller_fingerprint),
                    binding_id,
                )
                .await?
                .ok_or_else(launch_denied)?;
                let preimage = match finalization {
                    AccountWorkerFinalization::DispatchAccepted(preimage)
                    | AccountWorkerFinalization::Reconcile(preimage) => preimage,
                };
                if launch.grant.grant_id != preimage.grant.grant_id
                    || launch.reservation.create_fingerprint
                        != preimage.reservation.create_fingerprint
                    || launch.grant.runtime_id != record.worker.runtime_id
                    || launch.grant.worker_id != record.worker.worker_id
                {
                    return Err(conflict(
                        "Runtime creation response does not match saved Worker allocation",
                    ));
                }
                if launch.completed.is_some() {
                    return Ok(None);
                }
                if matches!(finalization, AccountWorkerFinalization::Reconcile(_))
                    && (!launch.can_reconcile(binding_id)
                        || launch.failure_preimage != preimage.failure_preimage)
                {
                    return Err(conflict("Worker create recovery evidence changed"));
                }
                stage = FinalizeStage::WorkerRegistry;
                let result = async {
                    if launch.external_startup_links != preimage.external_startup_links {
                        return Err(conflict("External Workdir startup evidence changed"));
                    }
                    refresh_startup_workdirs(
                        tx,
                        record,
                        &workdirs?,
                        &launch.external_startup_links,
                    )
                    .await?;
                    let key = allocate_worker_key(tx, workspace, &record.worker).await?;
                    upsert_registry(tx, record).await?;
                    stage = FinalizeStage::CreateReservation;
                    mark_create_completed(tx, workspace, &record.worker).await?;
                    Ok(Some(key))
                }
                .await;
                write_failed_before_commit = result.is_err();
                result
            })
            .await;
        result.map_err(|error| AccountWorkerFinalizeFailure {
            error,
            stage,
            write_failed_before_commit,
        })
    }

    /// The create-config caller verifies a signed target binding `worker`,
    /// `profile`, and `expected` before calling this method. It can be signed
    /// by the allocated Runtime before the Worker itself exists. A Worker claim,
    /// if present, must match. Never substitute today's Profile/config.
    pub(crate) async fn read_account_worker_create_config(
        &self,
        workspace: &str,
        source: &crate::worker_source::VerifiedRuntimeRequestSource,
        worker: WorkerId,
        profile: &str,
        expected: &worker_runtime::catalog::ConfigBundleRef,
    ) -> Result<ConfigBundle> {
        let worker = worker.to_string();
        check_create_config_claim(source, &worker)?;
        self.pool()
            .transact(async |tx| {
                let (operation, issuer) =
                    read_create_config_address(tx, workspace, source, &worker).await?;
                let issuer = issuer.as_deref().ok_or_else(launch_denied)?;
                read_frozen_create_config(
                    tx,
                    self,
                    workspace,
                    source,
                    &worker,
                    profile,
                    expected,
                    &operation,
                    LaunchCaller::Account(issuer),
                )
                .await
            })
            .await
    }

    /// Signed create-config lookup for both account and Subject assignments.
    /// Keep the pre-upgrade account binding rules; a Subject reservation needs
    /// no saved Runtime binding, only the current proof and frozen launch evidence.
    pub(crate) async fn read_worker_create_config(
        self: &Arc<Self>,
        workspace: &str,
        source: &VerifiedRuntimeRequestSource,
        worker: WorkerId,
        profile: &str,
        expected: &worker_runtime::catalog::ConfigBundleRef,
    ) -> Result<ConfigBundle> {
        let worker_key = worker.to_string();
        check_create_config_claim(source, &worker_key)?;
        let account = self
            .pool()
            .transact(async |tx| {
                require_launch_binding(
                    tx,
                    workspace,
                    &source.runtime_id,
                    &source.authentication_binding_id,
                )
                .await?;
                let (_, issuer) =
                    read_create_config_address(tx, workspace, source, &worker_key).await?;
                Ok(issuer.is_some())
            })
            .await?;
        if account {
            return self
                .read_account_worker_create_config(workspace, source, worker, profile, expected)
                .await;
        }
        let (source, profile, expected) = (source.clone(), profile.to_owned(), expected.clone());
        self.with_native_launch(workspace, move |catalog, runtime, workspace, native| {
            runtime.block_on(catalog.pool().transact(async |tx| {
                let (operation, issuer) =
                    read_create_config_address(tx, workspace, &source, &worker_key).await?;
                if issuer.is_some() {
                    return Err(launch_denied());
                }
                read_frozen_create_config(
                    tx,
                    catalog,
                    workspace,
                    &source,
                    &worker_key,
                    &profile,
                    &expected,
                    &operation,
                    LaunchCaller::SubjectCreateConfig(native),
                )
                .await
            }))
        })
        .await
    }
}

fn check_create_config_claim(source: &VerifiedRuntimeRequestSource, worker: &str) -> Result<()> {
    if source
        .worker_id
        .as_deref()
        .is_some_and(|claim| claim != worker)
    {
        return Err(launch_denied());
    }
    Ok(())
}

async fn read_create_config_address(
    tx: &Transaction<'_>,
    workspace: &str,
    source: &VerifiedRuntimeRequestSource,
    worker: &str,
) -> Result<(String, Option<String>)> {
    let row = tx
        .query_opt(
            "SELECT operation_id,caller_account_id FROM core_worker_launch_bindings
         WHERE workspace_id=$1 AND runtime_id=$2 AND worker_id=$3",
            &[&workspace, &source.runtime_id, &worker],
        )
        .await
        .map_err(unavailable)?
        .ok_or_else(launch_denied)?;
    Ok((
        row.try_get(0).map_err(unavailable)?,
        row.try_get(1).map_err(unavailable)?,
    ))
}

#[allow(clippy::too_many_arguments)]
async fn read_frozen_create_config(
    tx: &Transaction<'_>,
    catalog: &PostgresCatalog,
    workspace: &str,
    source: &VerifiedRuntimeRequestSource,
    worker: &str,
    profile: &str,
    expected: &worker_runtime::catalog::ConfigBundleRef,
    operation: &str,
    caller: LaunchCaller<'_>,
) -> Result<ConfigBundle> {
    let launch = load_launch(
        tx,
        catalog,
        workspace,
        operation,
        caller,
        None,
        &source.authentication_binding_id,
    )
    .await?
    .ok_or_else(launch_denied)?;
    if (caller.account().is_some()
        && launch.completed.is_none()
        && launch.saved_binding_id.as_deref() != Some(source.authentication_binding_id.as_str()))
        || launch.grant.runtime_id != source.runtime_id
        || launch.grant.worker_id != worker
        || launch.grant.profile != profile
        || launch.bundle.metadata.id != expected.id
        || launch.bundle.metadata.digest != expected.digest
    {
        return Err(launch_denied());
    }
    Ok(launch.bundle)
}

#[allow(clippy::too_many_arguments)]
async fn write_spawn_control(
    tx: &Transaction<'_>,
    workspace: &str,
    controller: &RuntimeWorkerRef,
    child: &RuntimeWorkerRef,
    relation: &str,
    origin: &str,
    operation: &str,
    permissions: &[&str],
) -> Result<()> {
    let json = encode_launch(&permissions)?;
    let id = crate::auth::new_id("wcg");
    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    tx.execute("INSERT INTO worker_control_grants (workspace_id,grant_id,controller_runtime_id,controller_worker_id,
        subject_runtime_id,subject_worker_id,relation,origin,permissions_json,operation_id,created_at)
        VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11)
        ON CONFLICT (workspace_id,controller_runtime_id,controller_worker_id,operation_id) DO NOTHING",
        &[&workspace,&id,&controller.runtime_id,&controller.worker_id,&child.runtime_id,&child.worker_id,&relation,&origin,&json,&operation,&now])
        .await.map_err(unavailable)?;
    let row = tx.query_opt("SELECT subject_runtime_id,subject_worker_id,relation,origin,permissions_json
        FROM worker_control_grants WHERE workspace_id=$1 AND controller_runtime_id=$2 AND controller_worker_id=$3 AND operation_id=$4",
        &[&workspace,&controller.runtime_id,&controller.worker_id,&operation]).await.map_err(unavailable)?.ok_or_else(launch_denied)?;
    let expected = [
        child.runtime_id.as_str(),
        child.worker_id.as_str(),
        relation,
        origin,
    ];
    for (i, value) in expected.into_iter().enumerate() {
        if row.try_get::<_, &str>(i).map_err(unavailable)? != value {
            return Err(conflict(
                "Worker control operation was already used with different input",
            ));
        }
    }
    let saved: Vec<String> = decode_launch(row.try_get(4).map_err(unavailable)?)?;
    if saved
        .iter()
        .map(String::as_str)
        .ne(permissions.iter().copied())
    {
        return Err(conflict(
            "Worker control operation was already used with different input",
        ));
    }
    Ok(())
}

async fn require_launch_member(tx: &Transaction<'_>, workspace: &str, issuer: &str) -> Result<()> {
    if !workspace_access_in_transaction(tx, workspace, issuer).await? {
        return Err(launch_denied());
    }
    Ok(())
}

pub(super) async fn require_launch_binding(
    tx: &Transaction<'_>,
    workspace: &str,
    runtime: &str,
    binding_id: &str,
) -> Result<()> {
    tx.query_opt(
        "SELECT 1 FROM workspace_runtime_bindings WHERE workspace_id=$1 AND runtime_id=$2
           AND binding_id=$3 AND revoked_at IS NULL AND authentication_mode='workspace_identity'
           AND NOT EXISTS (SELECT 1 FROM legacy_workspace_runtime_bindings l
               WHERE l.workspace_id=$1 AND l.runtime_id=$2 AND NOT l.reauthorized)
         FOR SHARE",
        &[&workspace, &runtime, &binding_id],
    )
    .await
    .map_err(unavailable)?
    .ok_or_else(launch_denied)?;
    Ok(())
}

// The initial observation only supplies the child address. Reread the saved
// reservation, binding and grant after taking the child Worker lock.
async fn load_launch(
    tx: &Transaction<'_>,
    catalog: &PostgresCatalog,
    workspace: &str,
    operation: &str,
    caller: LaunchCaller<'_>,
    caller_fingerprint: Option<&str>,
    current_binding: &str,
) -> Result<Option<AccountWorkerLaunch>> {
    let issuer = caller.account();
    if let Some(issuer) = issuer {
        require_launch_member(tx, workspace, issuer).await?;
    }
    let Some(address) = tx
        .query_opt(
            "SELECT caller_account_id,caller_fingerprint,runtime_id,worker_id
         FROM core_worker_launch_bindings WHERE workspace_id=$1 AND operation_id=$2",
            &[&workspace, &operation],
        )
        .await
        .map_err(unavailable)?
    else {
        return Ok(None);
    };
    let owner: Option<&str> = address.try_get(0).map_err(unavailable)?;
    let fingerprint: &str = address.try_get(1).map_err(unavailable)?;
    let runtime: &str = address.try_get(2).map_err(unavailable)?;
    let worker_id: &str = address.try_get(3).map_err(unavailable)?;
    if owner != issuer {
        return Err(launch_denied());
    }
    if issuer.is_some() && caller_fingerprint.is_some_and(|expected| expected != fingerprint) {
        return Err(conflict(
            "Worker creation operation already bound to different input",
        ));
    }
    lock_worker_authority(tx, workspace, worker_id).await?;
    super::subject_lifecycle::require_unfenced_subject_use(
        tx,
        workspace,
        super::subject_lifecycle::LegacySubjectUse {
            worker: Some(&RuntimeWorkerRef::new(runtime, worker_id)),
            allocation_key: Some(operation),
            ..Default::default()
        },
    )
    .await?;
    require_launch_binding(tx, workspace, runtime, current_binding).await?;
    let row = tx.query_opt(
        "SELECT b.config_bundle_json,b.grant_id,g.grant_json,
                s.request_fingerprint,s.create_fingerprint,s.singleton_key,s.singleton_generation,s.state,
                s.startup_failure_json,b.runtime_binding_id
         FROM core_worker_launch_bindings b
         JOIN worker_create_reservations s ON s.workspace_id=b.workspace_id
           AND s.allocation_key=b.operation_id AND s.runtime_id=b.runtime_id AND s.worker_id=b.worker_id
         JOIN core_worker_execution_grants g ON g.workspace_id=b.workspace_id AND g.grant_id=b.grant_id
           AND g.creation_operation_id=b.operation_id AND g.runtime_id=b.runtime_id AND g.worker_id=b.worker_id
         WHERE b.workspace_id=$1 AND b.operation_id=$2 AND b.runtime_id=$3 AND b.worker_id=$4
           AND b.caller_account_id IS NOT DISTINCT FROM $5 AND b.caller_fingerprint=$6
           AND s.state IN ('reserved','created') AND g.revoked=0
           AND g.policy_id IS NULL AND g.policy_authorization_key IS NULL
         FOR SHARE OF g",
        &[&workspace, &operation, &runtime, &worker_id, &issuer, &fingerprint],
    ).await.map_err(unavailable)?.ok_or_else(launch_denied)?;
    let bundle: ConfigBundle = decode_launch(row.try_get(0).map_err(unavailable)?)?;
    let grant_id: &str = row.try_get(1).map_err(unavailable)?;
    let grant: CoreWorkerExecutionGrant = decode_launch(row.try_get(2).map_err(unavailable)?)?;
    if grant.workspace_id != workspace
        || grant.creation_operation_id != operation
        || grant.runtime_id != runtime
        || grant.worker_id != worker_id
        || grant.grant_id != grant_id
        || !bundle_matches_grant(&bundle, &grant)
    {
        return Err(launch_denied());
    }
    match caller {
        LaunchCaller::Account(issuer) => {
            check_account_grant(&grant, issuer).map_err(|_| launch_denied())?;
        }
        LaunchCaller::SubjectAssignment { source, native } => {
            require_saved_launch_parent(tx, workspace, source, native, &grant).await?;
            require_launch_continuity(tx, catalog, workspace, native, &grant).await?;
            if caller_fingerprint.is_some_and(|expected| expected != fingerprint) {
                return Err(conflict(
                    "Worker creation operation already bound to different input",
                ));
            }
        }
        LaunchCaller::SubjectCreateConfig(native) => {
            require_launch_continuity(tx, catalog, workspace, native, &grant).await?;
        }
    }
    let request_fingerprint: String = row
        .try_get::<_, Option<String>>(3)
        .map_err(unavailable)?
        .filter(|value| !value.is_empty())
        .ok_or_else(launch_denied)?;
    let create_fingerprint: String = row.try_get(4).map_err(unavailable)?;
    let worker = RuntimeWorkerRef::new(runtime, worker_id);
    require_current_create(tx, workspace, &worker, &create_fingerprint).await?;
    // Pre-upgrade reservations keep their generation fence. Unbound ones
    // can expose diagnostics, not reconcile without explicit evidence.
    let saved_binding_id: Option<String> = row.try_get(9).map_err(unavailable)?;
    let completed = match row.try_get::<_, &str>(7).map_err(unavailable)? {
        "reserved"
            if saved_binding_id
                .as_deref()
                .is_none_or(|id| id == current_binding) =>
        {
            None
        }
        "created" => Some(read_completed_worker(tx, workspace, &worker).await?),
        _ => return Err(launch_denied()),
    };
    let singleton = match (
        row.try_get::<_, Option<String>>(5).map_err(unavailable)?,
        row.try_get::<_, Option<i64>>(6).map_err(unavailable)?,
    ) {
        (None, None) => None,
        (Some(key), Some(generation)) if generation > 0 => Some(WorkerSingletonLease {
            key,
            generation: generation as u64,
            worker,
        }),
        _ => return Err(launch_denied()),
    };
    let external_startup_links = match tx.query_opt(
        "SELECT links_json FROM external_workdir_worker_launch_links WHERE workspace_id=$1 AND operation_id=$2",
        &[&workspace, &operation],
    ).await.map_err(unavailable)? {
        Some(row) => serde_json::from_str(row.try_get(0).map_err(unavailable)?).map_err(|_| launch_denied())?,
        None => Vec::new(),
    };
    Ok(Some(AccountWorkerLaunch {
        reservation: WorkerCreateReservation {
            worker_id: canonical_worker_id(worker_id)?,
            create_fingerprint,
            subjektiv_memory_settings: None,
            feature_initialization: Default::default(),
            singleton,
        },
        grant,
        bundle,
        saved_binding_id,
        request_fingerprint,
        failure_preimage: row.try_get(8).map_err(unavailable)?,
        completed,
        external_startup_links,
    }))
}

enum SignedLaunchOrigin {
    Body(String),
    Delegation(String),
}

async fn require_saved_launch_parent(
    tx: &Transaction<'_>,
    workspace: &str,
    source: &VerifiedRuntimeRequestSource,
    native: &SubjektivStore,
    grant: &CoreWorkerExecutionGrant,
) -> Result<()> {
    let worker = source.worker_id.as_deref().ok_or_else(launch_denied)?;
    let runtime = source.runtime_id.as_str();
    let CoreWorkerGrantSource::Delegation { parent } = &grant.source else {
        return Err(launch_denied());
    };
    // Match the saved immediate parent before taking the issuer's Worker
    // lock. An unrelated signed Worker cannot authorize or probe this replay.
    match parent {
        CoreWorkerGrantParent::SubjectBody {
            subject_id,
            runtime_id,
            worker_id,
            ..
        } if runtime == runtime_id && worker == worker_id => {
            if !matches!(signed_launch_origin(tx, workspace, source).await?,
                SignedLaunchOrigin::Body(subject) if &subject == subject_id)
                || native
                    .worker_execution_grant(runtime, worker)
                    .map_err(crate::server::subjektiv_store_error)?
                    .is_some()
            {
                return Err(launch_denied());
            }
        }
        CoreWorkerGrantParent::WorkerGrant {
            grant_id,
            runtime_id,
            worker_id,
        } if runtime == runtime_id && worker == worker_id => {
            if !matches!(signed_launch_origin(tx, workspace, source).await?,
                SignedLaunchOrigin::Delegation(id) if &id == grant_id)
            {
                return Err(launch_denied());
            }
        }
        _ => return Err(launch_denied()),
    }
    Ok(())
}

async fn signed_launch_origin(
    tx: &Transaction<'_>,
    workspace: &str,
    source: &VerifiedRuntimeRequestSource,
) -> Result<SignedLaunchOrigin> {
    let worker = source.worker_id.as_deref().ok_or_else(launch_denied)?;
    let runtime = source.runtime_id.as_str();
    lock_worker_authority(tx, workspace, worker).await?;
    let origin = super::worker_ticket::current_worker_origin(
        tx,
        workspace,
        runtime,
        worker,
        &source.authentication_binding_id,
        false,
    )
    .await?;
    if let Some(grant) =
        super::worker_ticket::current_core_grant(tx, workspace, runtime, worker, &origin.allocation)
            .await?
    {
        // Validate the source family; policy evaluation belongs to the grant
        // helper under the native writer, not this addressing check.
        super::subject_core_grant::delegated_origin_subject(tx, workspace, &grant).await?;
        return Ok(SignedLaunchOrigin::Delegation(grant.grant_id));
    }
    let lease = origin.singleton.ok_or_else(launch_denied)?;
    if super::subject_lifecycle::subject_release_pending(tx, workspace, &lease.worker).await? {
        return Err(launch_denied());
    }
    let subject = crate::server::subjektiv_worker_initialization::subject_body_connection(
        workspace, &lease.key,
    )?
    .subject_id
    .ok_or_else(launch_denied)?;
    Ok(SignedLaunchOrigin::Body(subject))
}

async fn require_launch_continuity(
    tx: &Transaction<'_>,
    catalog: &PostgresCatalog,
    workspace: &str,
    native: &SubjektivStore,
    grant: &CoreWorkerExecutionGrant,
) -> Result<()> {
    // This is continuity of issuance, not admission of a new operation by
    // the child. The helper rejects a discontinuous Subject create policy or
    // an issuer that lost worker.create. The child itself need not get that key.
    super::subject_core_grant::delegated_key_allowed(
        tx,
        catalog,
        workspace,
        native,
        grant,
        "worker.create",
    )
    .await?;
    Ok(())
}

fn canonical_worker_id(value: &str) -> Result<WorkerId> {
    let id = value.parse::<WorkerId>().map_err(|_| {
        Error::InvalidInput("Worker create binding requires a UUIDv7 Worker ID".into())
    })?;
    if id.to_string() != value {
        return Err(Error::InvalidInput(
            "Worker ID must use canonical UUID spelling".into(),
        ));
    }
    Ok(id)
}

fn check_account_grant(grant: &CoreWorkerExecutionGrant, issuer: &str) -> Result<()> {
    if !matches!(&grant.source, CoreWorkerGrantSource::Account { account_id } if account_id == issuer)
        || grant.reference_encoding != PermissionReferenceEncoding::FeatureSetsV2
    {
        return Err(launch_denied());
    }
    grant.validate().map_err(Error::InvalidInput)
}

fn bundle_matches_grant(bundle: &ConfigBundle, grant: &CoreWorkerExecutionGrant) -> bool {
    use worker_runtime::catalog::ProfileSelector;
    let selector = if grant.profile.starts_with("builtin:") {
        ProfileSelector::Builtin(grant.profile.clone())
    } else if grant.profile.starts_with("project:") {
        ProfileSelector::Named(grant.profile.clone())
    } else {
        return false;
    };
    bundle.metadata.workspace_id == grant.workspace_id
        && bundle.metadata.digest == grant.profile_digest
        && bundle.computed_digest() == grant.profile_digest
        && bundle.contains_profile(&selector)
}

async fn read_completed_worker(
    tx: &Transaction<'_>,
    workspace: &str,
    worker: &RuntimeWorkerRef,
) -> Result<CompletedAccountWorkerLaunch> {
    let row = tx
        .query_opt(
            "SELECT r.*, k.resource_key FROM worker_registry r JOIN workspace_resource_keys k USING (workspace_id)
         WHERE r.workspace_id=$1 AND r.runtime_id=$2 AND r.worker_id=$3
           AND k.resource_kind='worker' AND k.resource_id=$4 FOR SHARE OF r,k",
            &[
                &workspace,
                &worker.runtime_id,
                &worker.worker_id,
                &crate::store::worker_resource_id(worker),
            ],
        )
        .await
        .map_err(unavailable)?
        .ok_or_else(|| Error::Store("Completed Worker has no registry or resource key".into()))?;
    Ok(CompletedAccountWorkerLaunch {
        record: read_registry_record(&row)?,
        resource_key: row.try_get("resource_key").map_err(unavailable)?,
    })
}

pub(super) fn read_registry_record(row: &Row) -> Result<WorkerRegistryRecord> {
    Ok(WorkerRegistryRecord {
        workspace_id: row.try_get("workspace_id").map_err(unavailable)?,
        worker: RuntimeWorkerRef::new(
            row.try_get::<_, &str>("runtime_id").map_err(unavailable)?,
            row.try_get::<_, &str>("worker_id").map_err(unavailable)?,
        ),
        display_name: row.try_get("display_name").map_err(unavailable)?,
        profile: row.try_get("profile").map_err(unavailable)?,
        retention_state: row.try_get("retention_state").map_err(unavailable)?,
        transcript_ref: row.try_get("transcript_ref").map_err(unavailable)?,
        session_ref: row.try_get("session_ref").map_err(unavailable)?,
        summary_ref: row.try_get("summary_ref").map_err(unavailable)?,
        diagnostics_ref: row.try_get("diagnostics_ref").map_err(unavailable)?,
        created_at: row.try_get("created_at").map_err(unavailable)?,
        updated_at: row.try_get("updated_at").map_err(unavailable)?,
    })
}

pub(super) async fn allocate_worker_key(
    tx: &Transaction<'_>,
    workspace: &str,
    worker: &RuntimeWorkerRef,
) -> Result<String> {
    let id = crate::store::worker_resource_id(worker);
    if let Some(row) = tx
        .query_opt(
            "SELECT resource_key FROM workspace_resource_keys
         WHERE workspace_id=$1 AND resource_kind='worker' AND resource_id=$2",
            &[&workspace, &id],
        )
        .await
        .map_err(unavailable)?
    {
        return row.try_get(0).map_err(unavailable);
    }
    let row = tx
        .query_one(
            "INSERT INTO workspace_resource_key_counters (workspace_id,resource_kind,next_sequence)
         VALUES ($1,'worker',2)
         ON CONFLICT (workspace_id,resource_kind) DO UPDATE
         SET next_sequence=workspace_resource_key_counters.next_sequence+1
         RETURNING next_sequence-1",
            &[&workspace],
        )
        .await
        .map_err(unavailable)?;
    let sequence: i64 = row.try_get(0).map_err(unavailable)?;
    let key = format!("W-{sequence}");
    tx.execute(
        "INSERT INTO workspace_resource_keys (workspace_id,resource_kind,resource_id,sequence,resource_key,allocated_at)
         VALUES ($1,'worker',$2,$3,$4,$5)",
        &[&workspace, &id, &sequence, &key, &now_rfc3339()],
    ).await.map_err(unavailable)?;
    Ok(key)
}

fn encode_launch(value: &impl serde::Serialize) -> Result<String> {
    serde_json::to_string(value)
        .map_err(|_| Error::Store("Worker launch evidence could not be encoded".into()))
}

fn decode_launch<T: serde::de::DeserializeOwned>(raw: &str) -> Result<T> {
    serde_json::from_str(raw)
        .map_err(|_| Error::Store("Invalid saved Worker launch evidence".into()))
}

fn launch_denied() -> Error {
    Error::WorkspacePermissionDenied("Current account-root Worker launch authority required".into())
}

async fn insert_worker_reservation(
    tx: &Transaction<'_>,
    grant: &CoreWorkerExecutionGrant,
    worker: &RuntimeWorkerRef,
    request_fingerprint: &str,
    create_fingerprint: &str,
    singleton_key: Option<&str>,
    expected_owner: Option<&WorkerSingletonLease>,
) -> Result<Option<WorkerSingletonLease>> {
    let workspace = grant.workspace_id.as_str();
    let runtime = grant.runtime_id.as_str();
    let allocation = grant.creation_operation_id.as_str();
    let grant_json = encode_launch(grant)?;
    let now = now_rfc3339();
    let singleton_generation = match singleton_key {
        Some(key) => Some(claim_singleton(tx, workspace, key, worker, expected_owner, &now).await?),
        None => None,
    };
    let inserted = tx
        .execute(
            "INSERT INTO worker_create_reservations (
            workspace_id,allocation_key,runtime_id,worker_id,request_fingerprint,
            create_fingerprint,state,created_at,updated_at,singleton_key,singleton_generation,
            feature_initialization_json
         ) VALUES ($1,$2,$3,$4,$5,$6,'reserved',$7,$7,$8,$9,'[]') ON CONFLICT DO NOTHING",
            &[
                &workspace,
                &allocation,
                &runtime,
                &grant.worker_id,
                &request_fingerprint,
                &create_fingerprint,
                &now,
                &singleton_key,
                &singleton_generation,
            ],
        )
        .await
        .map_err(unavailable)?;
    if inserted != 1 {
        return Err(conflict("Worker allocation or identity already used"));
    }
    let inserted = tx
        .execute(
            "INSERT INTO core_worker_execution_grants (
            workspace_id,grant_id,creation_operation_id,runtime_id,worker_id,grant_json
         ) VALUES ($1,$2,$3,$4,$5,$6) ON CONFLICT DO NOTHING",
            &[
                &workspace,
                &grant.grant_id,
                &allocation,
                &runtime,
                &grant.worker_id,
                &grant_json,
            ],
        )
        .await
        .map_err(unavailable)?;
    if inserted != 1 {
        return Err(conflict(
            "Core Worker grant identity or operation already bound",
        ));
    }
    Ok(singleton_key
        .zip(singleton_generation)
        .map(|(key, generation)| WorkerSingletonLease {
            key: key.to_owned(),
            generation: generation as u64,
            worker: worker.clone(),
        }))
}

pub(super) async fn upsert_registry(
    tx: &Transaction<'_>,
    record: &WorkerRegistryRecord,
) -> Result<()> {
    let workspace = record.workspace_id.as_str();
    let worker = &record.worker;
    tx.execute(
        "INSERT INTO worker_registry (
        workspace_id,runtime_id,worker_id,display_name,profile,retention_state,
        transcript_ref,session_ref,summary_ref,diagnostics_ref,created_at,updated_at
     ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12)
     ON CONFLICT(workspace_id,runtime_id,worker_id) DO UPDATE SET
        display_name=excluded.display_name,profile=excluded.profile,
        retention_state=CASE WHEN worker_registry.retention_state='pinned' THEN 'pinned'
                             ELSE excluded.retention_state END,
        transcript_ref=excluded.transcript_ref,session_ref=excluded.session_ref,
        summary_ref=excluded.summary_ref,diagnostics_ref=excluded.diagnostics_ref,
        updated_at=excluded.updated_at",
        &[
            &workspace,
            &worker.runtime_id,
            &worker.worker_id,
            &record.display_name,
            &record.profile,
            &record.retention_state,
            &record.transcript_ref,
            &record.session_ref,
            &record.summary_ref,
            &record.diagnostics_ref,
            &record.created_at,
            &record.updated_at,
        ],
    )
    .await
    .map_err(unavailable)?;
    Ok(())
}

pub(super) async fn mark_create_completed(
    tx: &Transaction<'_>,
    workspace: &str,
    worker: &RuntimeWorkerRef,
) -> Result<()> {
    let changed = tx
        .execute(
            "UPDATE worker_create_reservations s
         SET state='created',updated_at=CASE WHEN state='reserved' THEN $4 ELSE updated_at END
         WHERE s.workspace_id=$1 AND s.runtime_id=$2 AND s.worker_id=$3
           AND s.state IN ('reserved','created')
           AND EXISTS (SELECT 1 FROM worker_registry r WHERE r.workspace_id=s.workspace_id
                       AND r.runtime_id=s.runtime_id AND r.worker_id=s.worker_id)",
            &[
                &workspace,
                &worker.runtime_id,
                &worker.worker_id,
                &now_rfc3339(),
            ],
        )
        .await
        .map_err(unavailable)?;
    if changed != 1 {
        return Err(conflict("Worker is not registered for create completion"));
    }
    Ok(())
}

// The startup Worker row and its links become visible atomically with allocation.
// A rejected reservation leaves neither registration nor occupancy behind.
async fn reserve_startup_workdirs(
    tx: &Transaction<'_>,
    grant: &CoreWorkerExecutionGrant,
    worker: &RuntimeWorkerRef,
    display_name: &str,
    workdirs: &[PreparedWorkerWorkdir],
) -> Result<Vec<crate::store::WorkerWorkdirLinkRecord>> {
    let workspace = grant.workspace_id.as_str();
    let mut external_links = Vec::new();
    // Membership is checked before taking the Workdir keys used by revoke and attach.
    for item in workdirs {
        super::workdir_links::require_external_creator_on(tx, workspace, item.external_grant())
            .await?;
    }
    let ids: Vec<_> = workdirs
        .iter()
        .map(PreparedWorkerWorkdir::workdir_id)
        .collect();
    super::managed_workdirs::require_managed_workdir_admission_for_worker(
        tx, workspace, worker, &ids,
    )
    .await?;
    let at = now_rfc3339();
    let record = WorkerRegistryRecord {
        workspace_id: workspace.into(),
        worker: worker.clone(),
        display_name: display_name.into(),
        profile: Some(grant.profile.clone()),
        retention_state: "normal".into(),
        transcript_ref: None,
        session_ref: None,
        summary_ref: None,
        diagnostics_ref: None,
        created_at: at.clone(),
        updated_at: at,
    };
    upsert_registry(tx, &record).await?;
    for item in workdirs {
        let id = item.workdir_id();
        let current = super::workdir::load_registry(tx, workspace, id)
            .await?
            .ok_or_else(|| {
                Error::WorkdirAttachmentConflict("Workdir was removed before Worker startup".into())
            })?;
        if let Some(external) = item.external_grant() {
            let grant_id = current
                .source
                .external_grant_id()
                .ok_or_else(|| conflict("External Workdir source changed"))?;
            super::workdir_links::require_live_external_binding_on(
                tx, &current, grant_id, external,
            )
            .await?;
        } else {
            let key = item
                .repository_key()
                .ok_or_else(|| conflict("Missing repository Workdir source"))?;
            let repository = super::workspace_bootstrap::read_repository(tx, workspace, key)
                .await?
                .ok_or_else(|| Error::UnknownRepository(key.into()))?;
            item.revalidate(&record, &current, &repository)?;
        }
        let reservation_id = uuid::Uuid::now_v7().to_string();
        super::workdir_links::reserve_worker_workdir_attachment_on(
            tx,
            workspace,
            id,
            &reservation_id,
            &record.created_at,
        )
        .await?;
        let link = super::workdir_links::finalize_reserved_worker_workdir_attachment_on(
            tx,
            &item.startup_link(&record),
            &reservation_id,
        )
        .await?;
        if item.external_grant().is_some() {
            external_links.push(link);
        }
    }
    Ok(external_links)
}

async fn refresh_startup_workdirs(
    tx: &Transaction<'_>,
    worker: &WorkerRegistryRecord,
    workdirs: &[ObservedWorkerWorkdir],
    external: &[crate::store::WorkerWorkdirLinkRecord],
) -> Result<()> {
    let workspace = worker.workspace_id.as_str();
    let ids: Vec<_> = workdirs
        .iter()
        .map(ObservedWorkerWorkdir::workdir_id)
        .chain(external.iter().map(|link| link.workdir_id.as_str()))
        .collect();
    let links = super::managed_workdirs::require_managed_workdir_admission_for_worker(
        tx,
        workspace,
        &worker.worker,
        &ids,
    )
    .await?;
    verify_worker_workdir_startup_links(worker, workdirs, &links, external)?;
    for item in workdirs {
        let current = super::workdir::load_registry(tx, workspace, item.workdir_id())
            .await?
            .ok_or_else(|| {
                Error::WorkdirAttachmentConflict("Workdir was removed during Worker startup".into())
            })?;
        super::workdir::upsert_registry_on(tx, &item.registry_update(&current)?).await?;
    }
    Ok(())
}
