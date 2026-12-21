//! Trusted persistence for ordinary account-root Worker launches. The caller
//! supplies authenticated provenance and already resolved launch evidence;
//! these methods are not request authentication or Runtime lifecycle commands.

use server_api::authorization::{
    CoreWorkerExecutionGrant, CoreWorkerGrantSource, PermissionReferenceEncoding,
};
use tokio_postgres::Transaction;
use worker_runtime::identity::{RuntimeWorkerRef, WorkerId};

use super::{catalog::PostgresCatalog, membership::workspace_access_in_transaction, unavailable};
use crate::{
    Error, Result,
    auth::now_rfc3339,
    store::{
        WorkerCreateReservation, WorkerRegistryRecord, WorkerSingletonLease, validate_identifier,
        validate_worker_singleton_key,
    },
};

// Serialize changes for the same Worker identity (including an absent row),
// not unrelated Workspaces or other Worker and Ticket writes. The singleton
// row CAS separately fences which new Worker takes the same key.
async fn lock_worker_authority(
    tx: &Transaction<'_>,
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
        let grant_json = serde_json::to_string(grant)
            .map_err(|_| Error::Store("Core Worker grant could not be encoded".into()))?;

        let singleton = self.pool().transact(async |tx| {
            lock_worker_authority(tx, workspace, &worker.worker_id).await?;
            if !workspace_access_in_transaction(tx, workspace, issuer_account_id).await? {
                return Err(Error::WorkspacePermissionDenied("Workspace membership required".into()));
            }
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
                let saved_grant = saved_grant.as_deref()
                    .map(serde_json::from_str::<CoreWorkerExecutionGrant>).transpose()
                    .map_err(|_| Error::Store("Invalid retained Core Worker grant".into()))?;
                if saved_runtime != runtime || saved_worker != grant.worker_id
                    || saved_request.as_deref() != Some(request_fingerprint)
                    || saved_fingerprint != create_fingerprint || key.as_deref() != singleton_key
                    || saved_grant.as_ref() != Some(grant)
                {
                    return Err(conflict("Worker allocation is already bound or revoked"));
                }
                require_current_create(tx, workspace, &worker, create_fingerprint).await?;
                return match (key, generation) {
                    (None, None) => Ok(None),
                    (Some(key), Some(generation)) if generation > 0 => Ok(Some(WorkerSingletonLease {
                        key, generation: generation as u64, worker: worker.clone(),
                    })),
                    _ => Err(Error::Store("Invalid retained Worker singleton lease".into())),
                };
            }

            let now = now_rfc3339();
            let singleton_generation = match singleton_key {
                Some(key) => Some(claim_singleton(tx, workspace, key, &worker, expected_owner, &now).await?),
                None => None,
            };
            let inserted = tx.execute(
                "INSERT INTO worker_create_reservations (
                    workspace_id,allocation_key,runtime_id,worker_id,request_fingerprint,
                    create_fingerprint,state,created_at,updated_at,singleton_key,singleton_generation,
                    feature_initialization_json
                 ) VALUES ($1,$2,$3,$4,$5,$6,'reserved',$7,$7,$8,$9,'[]') ON CONFLICT DO NOTHING",
                &[&workspace, &allocation, &runtime, &grant.worker_id, &request_fingerprint,
                  &create_fingerprint, &now, &singleton_key, &singleton_generation],
            ).await.map_err(unavailable)?;
            if inserted != 1 {
                return Err(conflict("Worker allocation or identity already used"));
            }
            let inserted = tx.execute(
                "INSERT INTO core_worker_execution_grants (
                    workspace_id,grant_id,creation_operation_id,runtime_id,worker_id,grant_json
                 ) VALUES ($1,$2,$3,$4,$5,$6) ON CONFLICT DO NOTHING",
                &[&workspace, &grant.grant_id, &allocation, &runtime, &grant.worker_id, &grant_json],
            ).await.map_err(unavailable)?;
            if inserted != 1 {
                return Err(conflict("Core Worker grant identity or operation already bound"));
            }
            Ok(singleton_key.zip(singleton_generation).map(|(key, generation)| WorkerSingletonLease {
                key: key.to_owned(), generation: generation as u64, worker: worker.clone(),
            }))
        }).await?;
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
        self.pool().transact(async |tx| {
            lock_worker_authority(tx, workspace, &worker.worker_id).await?;
            require_current_create(tx, workspace, worker, create_fingerprint).await?;
            let changed = tx.execute(
                "UPDATE worker_create_reservations s
                 SET state='created',updated_at=CASE WHEN state='reserved' THEN $4 ELSE updated_at END
                 WHERE s.workspace_id=$1 AND s.runtime_id=$2 AND s.worker_id=$3
                   AND s.state IN ('reserved','created')
                   AND EXISTS (SELECT 1 FROM worker_registry r WHERE r.workspace_id=s.workspace_id
                               AND r.runtime_id=s.runtime_id AND r.worker_id=s.worker_id)",
                &[&workspace, &worker.runtime_id, &worker.worker_id, &now_rfc3339()],
            ).await.map_err(unavailable)?;
            if changed != 1 {
                return Err(conflict("Worker is not registered for create completion"));
            }
            Ok(())
        }).await
    }

    /// Record confirmed terminal removal (including failed creation with no
    /// surviving Worker). Retain the reservation and singleton generation so
    /// the identity cannot be resurrected or the generation reused.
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
                 WHERE workspace_id=$1 AND runtime_id=$2 AND worker_id=$3 AND create_fingerprint=$4",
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
        &self,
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
        self.pool().transact(async |tx| {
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
