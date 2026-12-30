//! Trusted storage for Subject release and failed-create recovery. Host and
//! Runtime proof acquisition and Session registration remain in their existing
//! callers; an intent or receipt here is not an execution grant.
//!
//! Lock order: active Workspace share -> Worker advisory lock (Workspace +
//! Worker ID) -> exact singleton owner row when current ownership is required
//! -> intent write. The Worker lock also covers the reservation and registry
//! predicates; the owner row lock fences a successor's owner CAS. Operation
//! keys shared across different Workers are resolved by the table's unique key.

use tokio_postgres::{Row, Transaction};
use worker_runtime::identity::RuntimeWorkerRef;

use super::{catalog::PostgresCatalog, unavailable, worker_lifecycle::lock_worker_authority};
use crate::{Error, Result, store::WorkerSingletonLease};

fn conflict(message: &str) -> Error {
    Error::RepositoryConflict(message.into())
}

/// Exact identities known to the admitting transaction. A retained row fences
/// both pending and completed deletions; its presence never authorizes cleanup.
#[derive(Default)]
pub(super) struct LegacySubjectUse<'a> {
    pub(super) subject: Option<&'a str>,
    pub(super) singleton_key: Option<&'a str>,
    pub(super) worker: Option<&'a RuntimeWorkerRef>,
    pub(super) allocation_key: Option<&'a str>,
    pub(super) job_id: Option<&'a str>,
}

impl<'a> LegacySubjectUse<'a> {
    pub(super) fn for_subject(subject: &'a str) -> Self {
        Self {
            subject: Some(subject),
            ..Self::default()
        }
    }

    pub(super) fn for_lease(lease: &'a WorkerSingletonLease) -> Self {
        Self {
            singleton_key: Some(&lease.key),
            worker: Some(&lease.worker),
            ..Self::default()
        }
    }
}

/// Read only the retained import ledger in the transaction admitting the use.
/// Import runs offline; no writer creates/reopens these operations at runtime.
/// Keep the caller's existing live authority locks and propagate read failures.
pub(super) async fn require_unfenced_subject_use(
    tx: &impl tokio_postgres::GenericClient,
    workspace: &str,
    target: LegacySubjectUse<'_>,
) -> Result<()> {
    let singleton_subject = target.singleton_key.and_then(|key| {
        key.strip_prefix(crate::subjektiv::SUBJECT_WORKER_SINGLETON_PREFIX)
            .or_else(|| key.strip_prefix(crate::hosts::SUBJEKTIV_CONSOLIDATION_SINGLETON_PREFIX))
    });
    let (runtime, worker) = target.worker.map_or((None, None), |worker| {
        (
            Some(worker.runtime_id.as_str()),
            Some(worker.worker_id.as_str()),
        )
    });
    let fenced: bool = tx
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM legacy_subject_deletions d
                     WHERE d.workspace_id=$1 AND d.subject_id IN ($2,$3))
                 OR EXISTS (SELECT 1 FROM legacy_subject_deletion_workers w
                     WHERE w.workspace_id=$1 AND w.runtime_id=$4 AND w.worker_id=$5)
                 OR EXISTS (SELECT 1 FROM legacy_subject_deletion_allocations a
                     WHERE a.workspace_id=$1 AND a.allocation_key=$6)
                 OR EXISTS (SELECT 1 FROM legacy_subject_deletion_jobs j
                     WHERE j.workspace_id=$1 AND j.job_id=$7)
                 OR EXISTS (SELECT 1 FROM worker_create_reservations r
                     WHERE r.workspace_id=$1 AND r.runtime_id=$4 AND r.worker_id=$5
                       AND (EXISTS (SELECT 1 FROM legacy_subject_deletion_allocations a
                             WHERE a.workspace_id=r.workspace_id AND a.allocation_key=r.allocation_key)
                         OR EXISTS (SELECT 1 FROM legacy_subject_deletions d
                             WHERE d.workspace_id=r.workspace_id
                               AND r.singleton_key IN ('subjektiv:'||d.subject_id,
                                                       'subjektiv-consolidation:'||d.subject_id))))",
            &[&workspace, &target.subject, &singleton_subject, &runtime, &worker,
              &target.allocation_key, &target.job_id],
        )
        .await
        .map_err(unavailable)?
        .try_get(0)
        .map_err(unavailable)?;
    if fenced {
        return Err(Error::WorkspacePermissionDenied(
            "Subject deletion fences this operation".into(),
        ));
    }
    Ok(())
}

fn require_subject_key(lease: &WorkerSingletonLease) -> Result<()> {
    if lease
        .key
        .starts_with(crate::subjektiv::SUBJECT_WORKER_SINGLETON_PREFIX)
    {
        Ok(())
    } else {
        Err(Error::InvalidInput("not a Subject singleton".into()))
    }
}

fn recovery_generation(lease: &WorkerSingletonLease) -> Result<i64> {
    i64::try_from(lease.generation)
        .map_err(|_| Error::InvalidInput("invalid singleton generation".into()))
}

/// Per-Subject Journal lifecycle gate. Acquire before native publication
/// or before taking Worker/owner locks for release or recovery. The key
/// is stable across generations; unrelated Subjects remain independent.
pub(super) async fn lock_subject_publication(
    tx: &impl tokio_postgres::GenericClient,
    workspace: &str,
    singleton_key: &str,
) -> Result<()> {
    tx.query_one(
        "SELECT pg_advisory_xact_lock(hashtextextended(jsonb_build_array('yoi-subject-publication'::text, $1::text, $2::text)::text, 0))",
        &[&workspace, &singleton_key],
    ).await.map_err(unavailable)?;
    Ok(())
}

/// Caller holds `lock_worker_authority` in this transaction. In particular,
/// Session registration must keep the fence for its existing publication check.
/// This deliberately does not check lease generation, binding, or proof.
/// Imported deletion fences reject the live use; they are not release intents.
pub(super) async fn subject_release_pending(
    tx: &impl tokio_postgres::GenericClient,
    workspace: &str,
    worker: &RuntimeWorkerRef,
) -> Result<bool> {
    require_unfenced_subject_use(
        tx,
        workspace,
        LegacySubjectUse {
            worker: Some(worker),
            ..LegacySubjectUse::default()
        },
    )
    .await?;
    tx.query_one(
        "SELECT EXISTS (SELECT 1 FROM subject_worker_releases
          WHERE workspace_id=$1 AND runtime_id=$2 AND worker_id=$3 AND cancelled=0 AND completed=0)
             OR EXISTS (SELECT 1 FROM subject_create_recoveries
          WHERE workspace_id=$1 AND runtime_id=$2 AND worker_id=$3 AND completed=0)",
        &[&workspace, &worker.runtime_id, &worker.worker_id],
    )
    .await
    .map_err(unavailable)?
    .try_get(0)
    .map_err(unavailable)
}

/// Only the release/recovery terms of the existing occupancy check. The caller
/// must still check the current owner, removed reservation, and any applicable
/// canonical removal/deletion evidence; this helper neither switches nor frees
/// the owner row. Use it under the same Worker and owner locks as the owner CAS.
pub(super) async fn completed_subject_lifecycle_intent(
    tx: &Transaction<'_>,
    workspace: &str,
    lease: &WorkerSingletonLease,
    create_fingerprint: &str,
) -> Result<bool> {
    let generation = recovery_generation(lease)?;
    tx.query_one(
        "SELECT EXISTS (SELECT 1 FROM subject_worker_releases
          WHERE workspace_id=$1 AND runtime_id=$2 AND worker_id=$3 AND singleton_key=$4
            AND singleton_generation=$5 AND completed=1)
             OR EXISTS (SELECT 1 FROM subject_create_recoveries
          WHERE workspace_id=$1 AND runtime_id=$2 AND worker_id=$3 AND singleton_key=$4
            AND singleton_generation=$5 AND create_fingerprint=$6 AND completed=1)",
        &[
            &workspace,
            &lease.worker.runtime_id,
            &lease.worker.worker_id,
            &lease.key,
            &generation,
            &create_fingerprint,
        ],
    )
    .await
    .map_err(unavailable)?
    .try_get(0)
    .map_err(unavailable)
}

/// Check the current lease, without authorizing execution or requiring a live
/// reservation. A removed reservation can still occupy a Subject singleton.
/// Caller already holds the Worker lock. FOR SHARE fences updates to the owner.
async fn require_current_lease(
    tx: &Transaction<'_>,
    workspace: &str,
    lease: &WorkerSingletonLease,
) -> Result<()> {
    let row = tx
        .query_opt(
            "SELECT runtime_id,worker_id,generation FROM worker_singleton_owners
          WHERE workspace_id=$1 AND singleton_key=$2 FOR SHARE",
            &[&workspace, &lease.key],
        )
        .await
        .map_err(unavailable)?;
    let current = if let Some(row) = row {
        let runtime: &str = row.try_get(0).map_err(unavailable)?;
        let worker: &str = row.try_get(1).map_err(unavailable)?;
        let generation: i64 = row.try_get(2).map_err(unavailable)?;
        if runtime == lease.worker.runtime_id
            && worker == lease.worker.worker_id
            && u64::try_from(generation).ok() == Some(lease.generation)
        {
            return Ok(());
        }
        format!("{runtime}:{worker} generation {generation}")
    } else {
        "no current owner".into()
    };
    Err(Error::RepositoryConflict(format!(
        "worker_singleton_fenced: Worker {}:{} generation {} no longer owns singleton key {:?}; current owner is {current}",
        lease.worker.runtime_id, lease.worker.worker_id, lease.generation, lease.key,
    )))
}

/// Eligibility is Backend evidence only. The caller still needs the exact
/// Runtime create-fence receipt and proof the Subject body was never published.
/// Caller holds the Worker lock, which stabilizes the registry absence check.
async fn recovery_candidate(
    tx: &Transaction<'_>,
    workspace: &str,
    lease: &WorkerSingletonLease,
) -> Result<Option<String>> {
    require_subject_key(lease)?;
    require_unfenced_subject_use(tx, workspace, LegacySubjectUse::for_lease(lease)).await?;
    let generation = recovery_generation(lease)?;
    tx.query_opt(
        "SELECT r.create_fingerprint FROM worker_create_reservations r
          JOIN worker_singleton_owners o ON o.workspace_id=r.workspace_id
            AND o.runtime_id=r.runtime_id AND o.worker_id=r.worker_id
            AND o.singleton_key=r.singleton_key AND o.generation=r.singleton_generation
         WHERE r.workspace_id=$1 AND r.runtime_id=$2 AND r.worker_id=$3
           AND r.singleton_key=$4 AND r.singleton_generation=$5 AND r.state='removed'
           AND NOT EXISTS (SELECT 1 FROM worker_registry w
             WHERE w.workspace_id=r.workspace_id AND w.runtime_id=r.runtime_id AND w.worker_id=r.worker_id)
         FOR SHARE OF o",
        &[&workspace, &lease.worker.runtime_id, &lease.worker.worker_id, &lease.key, &generation],
    ).await.map_err(unavailable)?
        .map(|row| row.try_get(0).map_err(unavailable))
        .transpose()
}

async fn saved_intent(
    tx: &Transaction<'_>,
    workspace: &str,
    operation: &str,
    release: bool,
) -> Result<Option<Row>> {
    let sql = if release {
        "SELECT runtime_id,worker_id,singleton_key,singleton_generation,binding_id,cancelled
           FROM subject_worker_releases WHERE workspace_id=$1 AND operation_id=$2"
    } else {
        "SELECT runtime_id,worker_id,singleton_key,singleton_generation,create_fingerprint,0
           FROM subject_create_recoveries WHERE workspace_id=$1 AND operation_id=$2"
    };
    tx.query_opt(sql, &[&workspace, &operation])
        .await
        .map_err(unavailable)
}

fn saved_intent_matches(row: &Row, lease: &WorkerSingletonLease, value: &str) -> Result<bool> {
    Ok(
        row.try_get::<_, &str>(0).map_err(unavailable)? == lease.worker.runtime_id
            && row.try_get::<_, &str>(1).map_err(unavailable)? == lease.worker.worker_id
            && row.try_get::<_, &str>(2).map_err(unavailable)? == lease.key
            && u64::try_from(row.try_get::<_, i64>(3).map_err(unavailable)?).ok()
                == Some(lease.generation)
            && row.try_get::<_, &str>(4).map_err(unavailable)? == value
            && row.try_get::<_, i32>(5).map_err(unavailable)? == 0,
    )
}

// Includes completed receipts, but never cancelled rows. The lifecycle caller
// can test proof or completion without treating either as current ownership.
async fn active_release(
    tx: &Transaction<'_>,
    workspace: &str,
    lease: &WorkerSingletonLease,
    binding: &str,
    operation: &str,
) -> Result<Option<Row>> {
    tx.query_opt(
        "SELECT proof,completed FROM subject_worker_releases
          WHERE workspace_id=$1 AND runtime_id=$2 AND worker_id=$3 AND singleton_key=$4
            AND singleton_generation=$5 AND binding_id=$6 AND operation_id=$7 AND cancelled=0",
        &[
            &workspace,
            &lease.worker.runtime_id,
            &lease.worker.worker_id,
            &lease.key,
            &(lease.generation as i64),
            &binding,
            &operation,
        ],
    )
    .await
    .map_err(unavailable)
}

const DELETE_OWNER_REQUIRED: &str = "Subject deletion requires the active Workspace owner";

async fn retained_deletion_completion(
    tx: &Transaction<'_>,
    workspace: &str,
    actor: &server_api::RequestActor,
    subject: &str,
    operation: &str,
) -> Result<bool> {
    super::binding::require_current_owner_for(tx, workspace, actor, DELETE_OWNER_REQUIRED).await?;
    let row = tx
        .query_opt(
            "SELECT completed, jobs_erased FROM legacy_subject_deletions
             WHERE workspace_id=$1 AND subject_id=$2 AND operation_id=$3",
            &[&workspace, &subject, &operation],
        )
        .await
        .map_err(unavailable)?
        .ok_or_else(|| {
            conflict(
                "No exact retained Subject deletion; PostgreSQL does not start or resume deletion",
            )
        })?;
    Ok(row.try_get::<_, i32>(0).map_err(unavailable)? == 1
        && row.try_get::<_, i32>(1).map_err(unavailable)? == 1)
}

impl PostgresCatalog {
    /// Replay only an exact, retained deletion. The native Subject tombstone,
    /// not merely Backend cleanup or missing content, is authoritative for
    /// completion. Do not begin, finish, or resume an operation on this path.
    pub(crate) async fn replay_subject_deletion(
        self: &std::sync::Arc<Self>,
        workspace: &str,
        actor: &server_api::RequestActor,
        subject: &str,
        operation: &str,
    ) -> Result<server_api::SubjektivSubjectDeleteResponse> {
        if subject.is_empty()
            || operation.is_empty()
            || subject.contains('\0')
            || operation.contains('\0')
        {
            return Err(Error::InvalidInput(
                "invalid Subject deletion identity".into(),
            ));
        }
        self.pool()
            .transact(async |tx| {
                retained_deletion_completion(tx, workspace, actor, subject, operation).await
            })
            .await?;
        let placement = self
            .native_subjects
            .as_ref()
            .ok_or(Error::DbExecutorUnavailable)?;
        let catalog = self.clone();
        let workspace = workspace.to_owned();
        let account_actor = actor.clone();
        let subject = subject.to_owned();
        let operation = operation.to_owned();
        let runtime = tokio::runtime::Handle::current();
        placement
            .executor()?
            .run(move || {
                let placement = catalog
                    .native_subjects
                    .as_ref()
                    .ok_or(Error::DbExecutorUnavailable)?;
                placement.with_writer_fence(&workspace, |native| {
                    runtime.block_on(catalog.pool().transact(async |tx| {
                        let backend_complete = retained_deletion_completion(
                            tx,
                            &workspace,
                            &account_actor,
                            &subject,
                            &operation,
                        )
                        .await?;
                        let receipt = native
                            .subject_deletion(&subject)
                            .map_err(crate::server::subjektiv_store_error)?
                            .filter(|saved| {
                                saved.subject_id == subject && saved.operation_id == operation
                            })
                            .ok_or_else(|| {
                                conflict("No matching native Subject deletion receipt")
                            })?;
                        if receipt.completed && !backend_complete {
                            return Err(conflict(
                                "Native Subject completion contradicts retained Backend cleanup",
                            ));
                        }
                        Ok(server_api::SubjektivSubjectDeleteResponse {
                            subject_id: subject.clone(),
                            operation_id: operation.clone(),
                            completed: receipt.completed,
                            removal_lookup: None,
                        })
                    }))
                })
            })
            .await
    }

    pub(crate) async fn retained_worker_singleton_lease(
        &self,
        workspace: &str,
        worker: &RuntimeWorkerRef,
    ) -> Result<Option<WorkerSingletonLease>> {
        self.pool()
            .transact(async |tx| {
                let row = tx
                    .query_opt(
                        "SELECT singleton_key,singleton_generation FROM worker_create_reservations
                  WHERE workspace_id=$1 AND runtime_id=$2 AND worker_id=$3",
                        &[&workspace, &worker.runtime_id, &worker.worker_id],
                    )
                    .await
                    .map_err(unavailable)?;
                let Some(row) = row else { return Ok(None) };
                let key: Option<String> = row.try_get(0).map_err(unavailable)?;
                let generation: Option<i64> = row.try_get(1).map_err(unavailable)?;
                match (key, generation) {
                    (None, None) => Ok(None),
                    (Some(key), Some(generation)) => Ok(Some(WorkerSingletonLease {
                        key,
                        generation: generation
                            .try_into()
                            .map_err(|_| Error::Store("invalid singleton generation".into()))?,
                        worker: worker.clone(),
                    })),
                    _ => Err(Error::Store("incomplete singleton lease".into())),
                }
            })
            .await
    }

    pub(crate) async fn subject_create_recovery_candidate(
        &self,
        workspace: &str,
        lease: &WorkerSingletonLease,
    ) -> Result<Option<String>> {
        self.pool()
            .transact(async |tx| {
                lock_worker_authority(tx, workspace, &lease.worker.worker_id).await?;
                recovery_candidate(tx, workspace, lease).await
            })
            .await
    }

    pub(crate) async fn prepare_subject_create_recovery(
        &self,
        workspace: &str,
        lease: &WorkerSingletonLease,
        operation: &str,
    ) -> Result<String> {
        if operation.trim().is_empty() || operation.len() > 512 {
            return Err(Error::InvalidInput(
                "invalid Subject create recovery operation".into(),
            ));
        }
        self.pool().transact(async |tx| {
            lock_subject_publication(tx, workspace, &lease.key).await?;
            lock_worker_authority(tx, workspace, &lease.worker.worker_id).await?;
            let fingerprint = recovery_candidate(tx, workspace, lease).await?.ok_or_else(||
                conflict("Subject create recovery requires the current removed reservation without a registry row"))?;
            let mismatch = || conflict("Subject create recovery operation was used with different input");
            if let Some(saved) = saved_intent(tx, workspace, operation, false).await? {
                return if saved_intent_matches(&saved, lease, &fingerprint)? {
                    Ok(fingerprint)
                } else { Err(mismatch()) };
            }
            let generation = recovery_generation(lease)?;
            if tx.query_opt(
                "SELECT 1 FROM subject_create_recoveries
                  WHERE workspace_id=$1 AND runtime_id=$2 AND worker_id=$3
                    AND singleton_key=$4 AND singleton_generation=$5",
                &[&workspace, &lease.worker.runtime_id, &lease.worker.worker_id, &lease.key, &generation],
            ).await.map_err(unavailable)?.is_some() {
                return Err(conflict("Subject create recovery already has a durable operation"));
            }
            // Same Worker is serialized above. A different Worker can claim this
            // operation meanwhile but cannot be an exact replay of this input.
            if tx.execute(
                "INSERT INTO subject_create_recoveries
                    (workspace_id,runtime_id,worker_id,singleton_key,singleton_generation,operation_id,create_fingerprint)
                 VALUES ($1,$2,$3,$4,$5,$6,$7) ON CONFLICT (workspace_id,operation_id) DO NOTHING",
                &[&workspace, &lease.worker.runtime_id, &lease.worker.worker_id, &lease.key,
                  &generation, &operation, &fingerprint],
            ).await.map_err(unavailable)? != 1 {
                return Err(mismatch());
            }
            Ok(fingerprint)
        }).await
    }

    /// Call only after the Host verifies the typed receipt. A completed replay
    /// does not revalidate occupancy or grant authority over a successor.
    pub(crate) async fn complete_subject_create_recovery(
        &self,
        workspace: &str,
        lease: &WorkerSingletonLease,
        operation: &str,
        create_fingerprint: &str,
    ) -> Result<()> {
        let generation = recovery_generation(lease)?;
        self.pool().transact(async |tx| {
            lock_subject_publication(tx, workspace, &lease.key).await?;
            lock_worker_authority(tx, workspace, &lease.worker.worker_id).await?;
            let params: &[&(dyn tokio_postgres::types::ToSql + Sync)] = &[
                &workspace, &lease.worker.runtime_id, &lease.worker.worker_id, &lease.key,
                &generation, &operation, &create_fingerprint,
            ];
            let row = tx.query_opt(
                "SELECT completed FROM subject_create_recoveries
                  WHERE workspace_id=$1 AND runtime_id=$2 AND worker_id=$3 AND singleton_key=$4
                    AND singleton_generation=$5 AND operation_id=$6 AND create_fingerprint=$7",
                params,
            ).await.map_err(unavailable)?.ok_or_else(|| conflict("Subject create recovery intent absent or mismatched"))?;
            if row.try_get::<_, i32>(0).map_err(unavailable)? == 1 {
                return Ok(());
            }
            if recovery_candidate(tx, workspace, lease).await?.as_deref() != Some(create_fingerprint) {
                return Err(conflict("Subject create recovery reservation or singleton ownership changed"));
            }
            if tx.execute(
                "UPDATE subject_create_recoveries SET completed=1
                  WHERE workspace_id=$1 AND runtime_id=$2 AND worker_id=$3 AND singleton_key=$4
                    AND singleton_generation=$5 AND operation_id=$6 AND create_fingerprint=$7 AND completed=0",
                params,
            ).await.map_err(unavailable)? != 1 {
                return Err(conflict("Subject create recovery completion lost its exact intent"));
            }
            Ok(())
        }).await
    }

    pub(crate) async fn retained_subject_release_operation(
        &self,
        workspace: &str,
        lease: &WorkerSingletonLease,
        binding: &str,
    ) -> Result<Option<String>> {
        self.pool().transact(async |tx| {
            // Like SQLite, this retained lookup does not require a current key
            // or exclude completed releases.
            tx.query_opt(
                "SELECT operation_id FROM subject_worker_releases
                  WHERE workspace_id=$1 AND worker_id=$2 AND runtime_id=$3 AND singleton_generation=$4
                    AND binding_id=$5 AND cancelled=0",
                &[&workspace, &lease.worker.worker_id, &lease.worker.runtime_id,
                  &(lease.generation as i64), &binding],
            ).await.map_err(unavailable)?
                .map(|row| row.try_get(0).map_err(unavailable))
                .transpose()
        }).await
    }

    pub(crate) async fn require_subject_release_intent(
        &self,
        workspace: &str,
        lease: &WorkerSingletonLease,
        binding: &str,
        operation: &str,
    ) -> Result<()> {
        self.pool()
            .transact(async |tx| {
                require_unfenced_subject_use(tx, workspace, LegacySubjectUse::for_lease(lease))
                    .await?;
                active_release(tx, workspace, lease, binding, operation)
                    .await?
                    .ok_or_else(|| {
                        conflict("Subject release intent absent, cancelled or mismatched")
                    })?;
                Ok(())
            })
            .await
    }

    // Do not mount this writer for Drive-enabled Subject releases until it can
    // order the pending intent against Drive publication. Taking the exclusive
    // Workspace effect lease before waiting on the publication gate is unsafe:
    // Session registration holds that gate while acquiring shared native leases.
    pub(crate) async fn reserve_subject_release(
        &self,
        workspace: &str,
        lease: &WorkerSingletonLease,
        binding: &str,
        operation: &str,
    ) -> Result<()> {
        if binding.trim().is_empty()
            || operation.trim().is_empty()
            || binding.len() > 512
            || operation.len() > 512
        {
            return Err(Error::InvalidInput(
                "invalid Subject release identity".into(),
            ));
        }
        self.pool().transact(async |tx| {
            lock_subject_publication(tx, workspace, &lease.key).await?;
            lock_worker_authority(tx, workspace, &lease.worker.worker_id).await?;
            require_unfenced_subject_use(tx, workspace, LegacySubjectUse::for_lease(lease)).await?;
            let mismatch = || conflict("release operation mismatched or terminally cancelled; use a new operation");
            if let Some(saved) = saved_intent(tx, workspace, operation, true).await? {
                return if saved_intent_matches(&saved, lease, binding)? { Ok(()) } else { Err(mismatch()) };
            }
            require_current_lease(tx, workspace, lease).await?;
            if tx.query_opt(
                "SELECT 1 FROM subject_worker_releases WHERE workspace_id=$1 AND worker_id=$2 AND cancelled=0",
                &[&workspace, &lease.worker.worker_id],
            ).await.map_err(unavailable)?.is_some() {
                return Err(conflict("another Subject release intent is active"));
            }
            if tx.execute(
                "INSERT INTO subject_worker_releases
                    (workspace_id,runtime_id,worker_id,singleton_key,singleton_generation,binding_id,operation_id)
                 VALUES ($1,$2,$3,$4,$5,$6,$7) ON CONFLICT (workspace_id,operation_id) DO NOTHING",
                &[&workspace, &lease.worker.runtime_id, &lease.worker.worker_id, &lease.key,
                  &(lease.generation as i64), &binding, &operation],
            ).await.map_err(unavailable)? != 1 {
                return Err(mismatch());
            }
            Ok(())
        }).await
    }

    pub(crate) async fn cancel_subject_release(
        &self,
        workspace: &str,
        lease: &WorkerSingletonLease,
        binding: &str,
        operation: &str,
    ) -> Result<()> {
        self.pool()
            .transact(async |tx| {
                lock_subject_publication(tx, workspace, &lease.key).await?;
                lock_worker_authority(tx, workspace, &lease.worker.worker_id).await?;
                require_unfenced_subject_use(tx, workspace, LegacySubjectUse::for_lease(lease))
                    .await?;
                require_current_lease(tx, workspace, lease).await?;
                if tx
                    .execute(
                        "UPDATE subject_worker_releases SET cancelled=1
                  WHERE workspace_id=$1 AND runtime_id=$2 AND worker_id=$3 AND singleton_key=$4
                    AND singleton_generation=$5 AND binding_id=$6 AND operation_id=$7
                    AND proof IS NULL AND completed=0 AND cancelled=0",
                        &[
                            &workspace,
                            &lease.worker.runtime_id,
                            &lease.worker.worker_id,
                            &lease.key,
                            &(lease.generation as i64),
                            &binding,
                            &operation,
                        ],
                    )
                    .await
                    .map_err(unavailable)?
                    != 1
                {
                    return Err(conflict(
                        "cannot confirm cancellation of different or committed Subject release",
                    ));
                }
                Ok(())
            })
            .await
    }

    pub(crate) async fn subject_release_proven(
        &self,
        workspace: &str,
        lease: &WorkerSingletonLease,
        binding: &str,
        operation: &str,
    ) -> Result<bool> {
        self.pool()
            .transact(async |tx| {
                let Some(row) = active_release(tx, workspace, lease, binding, operation).await?
                else {
                    return Ok(false);
                };
                Ok(row
                    .try_get::<_, Option<&str>>(0)
                    .map_err(unavailable)?
                    .is_some())
            })
            .await
    }

    pub(crate) async fn confirm_subject_release_proof(
        &self,
        workspace: &str,
        lease: &WorkerSingletonLease,
        binding: &str,
        operation: &str,
        erased: bool,
    ) -> Result<()> {
        let proof = if erased {
            "erased"
        } else {
            "runtime_disconnected"
        };
        self.pool()
            .transact(async |tx| {
                lock_subject_publication(tx, workspace, &lease.key).await?;
                lock_worker_authority(tx, workspace, &lease.worker.worker_id).await?;
                require_unfenced_subject_use(tx, workspace, LegacySubjectUse::for_lease(lease))
                    .await?;
                if tx
                    .execute(
                        "UPDATE subject_worker_releases SET proof=$8
                  WHERE workspace_id=$1 AND runtime_id=$2 AND worker_id=$3 AND singleton_key=$4
                    AND singleton_generation=$5 AND binding_id=$6 AND operation_id=$7
                    AND cancelled=0 AND (proof IS NULL OR proof=$8)",
                        &[
                            &workspace,
                            &lease.worker.runtime_id,
                            &lease.worker.worker_id,
                            &lease.key,
                            &(lease.generation as i64),
                            &binding,
                            &operation,
                            &proof,
                        ],
                    )
                    .await
                    .map_err(unavailable)?
                    != 1
                {
                    return Err(conflict(
                        "Subject release proof does not match active intent",
                    ));
                }
                Ok(())
            })
            .await
    }

    pub(crate) async fn release_subject_singleton(
        &self,
        workspace: &str,
        lease: &WorkerSingletonLease,
        binding: &str,
        operation: &str,
    ) -> Result<()> {
        self.pool()
            .transact(async |tx| {
                lock_subject_publication(tx, workspace, &lease.key).await?;
                lock_worker_authority(tx, workspace, &lease.worker.worker_id).await?;
                let row = active_release(tx, workspace, lease, binding, operation)
                    .await?
                    .ok_or_else(|| {
                        conflict("Subject release intent absent, cancelled or mismatched")
                    })?;
                require_subject_key(lease)?;
                if row
                    .try_get::<_, Option<&str>>(0)
                    .map_err(unavailable)?
                    .is_none()
                {
                    return Err(conflict(
                        "Subject release lacks confirmed proof; retain occupancy",
                    ));
                }
                if row.try_get::<_, i32>(1).map_err(unavailable)? == 1 {
                    return Ok(());
                }
                require_unfenced_subject_use(tx, workspace, LegacySubjectUse::for_lease(lease))
                    .await?;
                require_current_lease(tx, workspace, lease).await?;
                if tx
                    .execute(
                        "UPDATE subject_worker_releases SET completed=1
                  WHERE workspace_id=$1 AND operation_id=$2 AND cancelled=0 AND completed=0",
                        &[&workspace, &operation],
                    )
                    .await
                    .map_err(unavailable)?
                    != 1
                {
                    return Err(conflict(
                        "Subject release intent absent, cancelled or mismatched",
                    ));
                }
                if tx
                    .execute(
                        "UPDATE worker_create_reservations SET state='removed',updated_at=$6
                  WHERE workspace_id=$1 AND runtime_id=$2 AND worker_id=$3 AND singleton_key=$4
                    AND singleton_generation=$5 AND state IN ('reserved','created','removed')",
                        &[
                            &workspace,
                            &lease.worker.runtime_id,
                            &lease.worker.worker_id,
                            &lease.key,
                            &(lease.generation as i64),
                            &chrono::Utc::now().to_rfc3339(),
                        ],
                    )
                    .await
                    .map_err(unavailable)?
                    != 1
                {
                    return Err(conflict("Subject owner changed before release"));
                }
                Ok(())
            })
            .await
    }
}
