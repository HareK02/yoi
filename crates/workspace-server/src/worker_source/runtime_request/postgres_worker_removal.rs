//! Persistence for the existing account cleanup workflow. The caller owns
//! request authentication, cleanup-plan validation and verified Runtime I/O.

use chrono::{DateTime, TimeDelta, Utc};
use futures::TryStreamExt as _;
use serde::{Serialize, de::DeserializeOwned};
use server_api::authorization::{
    CoreWorkerExecutionGrant, CoreWorkerGrantSource, PermissionReferenceEncoding,
};
use sha2::{Digest, Sha256};
use tokio_postgres::{Row, Transaction};
use worker_runtime::{
    identity::{RuntimeWorkerRef, WorkerId},
    retention::{
        DiagnosticsDisposition, SessionDisposition, WorkerRetentionExecutionResult,
        WorkerRetentionInventory,
    },
};

use super::{
    catalog::PostgresCatalog,
    membership::workspace_access_in_transaction,
    unavailable,
    worker_lifecycle::{lock_worker_authority, read_registry_record},
};
use crate::{
    Error, Result,
    retention::{
        ArchiveRetention, MetadataDisposition, PreparedWorkerRemoval, StoredWorkerRetentionPolicy,
        WorkerRemovalPlan, WorkerRemovalPlanIdentity, WorkerRemovalPlanRequest,
        WorkerRemovalPlanState, WorkerRetentionPolicy, archive_kind, archive_seconds, diag, meta,
        sess,
    },
    store::WorkerRegistryRecord,
};

const MAX_CLEANUP_WORKERS: usize = 500;

// A registered Worker, matching grant and completed reservation make up the
// launch evidence. The retained SQLite launch and its matching Account grant
// identify a Worker, not the caller or a Runtime key. Low-level reservations
// and orphan Runtime entries are not eligible.
const COHORT: &str = "SELECT r.workspace_id,r.runtime_id,r.worker_id,r.display_name,r.profile,
       r.retention_state,r.transcript_ref,r.session_ref,r.summary_ref,r.diagnostics_ref,
       r.created_at,r.updated_at,b.operation_id,g.grant_id,b.caller_account_id,
       g.grant_json,s.create_fingerprint,s.singleton_key,o.operation_id AS removal_operation,
       b.legacy_launch, (NOT b.legacy_launch AND b.caller_account_id IS NULL) AS unattributed_native,
       EXISTS (SELECT 1 FROM legacy_worker_removal_operations h
           WHERE h.workspace_id=r.workspace_id AND h.runtime_id=r.runtime_id AND h.worker_id=r.worker_id
             AND h.state IN ('executing','failed','stale','succeeded')) AS legacy_removal_fence
  FROM worker_registry r
  JOIN (
      SELECT workspace_id,runtime_id,worker_id,operation_id,grant_id,caller_account_id,FALSE AS legacy_launch
        FROM native_cleanup_launches
      UNION ALL
      SELECT workspace_id,runtime_id,worker_id,operation_id,NULL,NULL,TRUE
        FROM imported_cleanup_launches
  ) b USING (workspace_id,runtime_id,worker_id)
  JOIN worker_create_reservations s ON s.workspace_id=b.workspace_id AND s.allocation_key=b.operation_id
       AND s.runtime_id=b.runtime_id AND s.worker_id=b.worker_id
  JOIN core_worker_execution_grants g ON g.workspace_id=b.workspace_id AND (b.legacy_launch OR g.grant_id=b.grant_id)
       AND g.creation_operation_id=b.operation_id AND g.runtime_id=b.runtime_id AND g.worker_id=b.worker_id
  LEFT JOIN worker_removal_operations o ON o.workspace_id=r.workspace_id AND o.runtime_id=r.runtime_id
       AND o.worker_id=r.worker_id AND o.state='executing'
 WHERE r.workspace_id=$1 AND r.runtime_id=$2 AND s.state='created'
   AND s.create_fingerprint <> '' AND COALESCE(s.request_fingerprint,'') <> ''
   AND NOT EXISTS (SELECT 1 FROM worker_registry_projection_removals p
       WHERE (p.workspace_id,p.runtime_id,p.worker_id)=(r.workspace_id,r.runtime_id,r.worker_id))
   AND g.policy_id IS NULL AND g.policy_authorization_key IS NULL
   AND (s.singleton_key IS NULL OR EXISTS (
       SELECT 1 FROM worker_singleton_owners l WHERE l.workspace_id=r.workspace_id
       AND l.singleton_key=s.singleton_key AND l.generation=s.singleton_generation
       AND l.runtime_id=r.runtime_id AND l.worker_id=r.worker_id))";

fn cleanup_cohort(lock_target: bool) -> String {
    // PostgreSQL cannot lock a UNION relation. For admission/completion, lock
    // each matching base launch before combining the two sources, and lock
    // the other authority rows in the enclosing SELECT as before.
    let target = if lock_target {
        "AND worker_id=$3 FOR UPDATE"
    } else {
        ""
    };
    format!(
        "WITH native_cleanup_launches AS (
            SELECT workspace_id,runtime_id,worker_id,operation_id,grant_id,caller_account_id
              FROM core_worker_launch_bindings WHERE workspace_id=$1 AND runtime_id=$2 {target}
        ), imported_cleanup_launches AS (
            SELECT workspace_id,runtime_id,worker_id,operation_id
              FROM legacy_core_worker_launch_bindings WHERE workspace_id=$1 AND runtime_id=$2 {target}
        ) {COHORT}"
    )
}

fn bounded_account_cleanup_cohort() -> String {
    // A NULL issuer on a native launch is not evidence of delegation. Keep
    // those rows outside the Account size bound, but decode every one in the
    // same snapshot before returning a plan. Legacy launches still count and
    // must be validated as Account evidence, even though they lack an issuer.
    format!(
        "WITH launches AS NOT MATERIALIZED ({})
         SELECT * FROM launches WHERE unattributed_native
         UNION ALL
         (SELECT * FROM launches WHERE NOT unattributed_native ORDER BY worker_id LIMIT $3)
         ORDER BY worker_id",
        cleanup_cohort(false)
    )
}

fn invalid_launch() -> Error {
    Error::Store("Invalid ordinary Worker launch evidence".into())
}

struct Launch {
    worker: WorkerRegistryRecord,
    operation: String,
    grant: String,
    create_fingerprint: String,
    removal_operation: Option<String>,
    legacy_launch: bool,
    legacy_removal_fence: bool,
}

impl Launch {
    /// A well-formed native delegation is outside Account cleanup. Anything
    /// else in this cohort must meet the existing Account evidence contract.
    fn read(row: &Row) -> Result<Option<Self>> {
        let worker = read_registry_record(row)?;
        let operation: String = get(row, "operation_id")?;
        let grant_id: String = get(row, "grant_id")?;
        let issuer: Option<String> = get(row, "caller_account_id")?;
        let legacy_launch: bool = get(row, "legacy_launch")?;
        let grant: CoreWorkerExecutionGrant = decode(get(row, "grant_json")?)?;
        let key: Option<&str> = get(row, "singleton_key")?;
        if grant.reference_encoding != PermissionReferenceEncoding::FeatureSetsV2
            || grant.grant_id != grant_id
            || grant.creation_operation_id != operation
            || grant.workspace_id != worker.workspace_id
            || grant.runtime_id != worker.worker.runtime_id
            || grant.worker_id != worker.worker.worker_id
            || grant.validate().is_err()
            || !worker
                .worker
                .worker_id
                .parse::<WorkerId>()
                .is_ok_and(|id| id.to_string() == worker.worker.worker_id)
            || key.is_some_and(|key| {
                crate::hosts::is_reserved_internal_worker_singleton_key(key)
                    || key.starts_with(crate::subjektiv::SUBJECT_WORKER_SINGLETON_PREFIX)
            })
        {
            return Err(invalid_launch());
        }
        match &grant.source {
            CoreWorkerGrantSource::Account { account_id }
                if legacy_launch || issuer.as_ref() == Some(account_id) => {}
            CoreWorkerGrantSource::Delegation { .. } if !legacy_launch && issuer.is_none() => {
                return Ok(None);
            }
            _ => return Err(invalid_launch()),
        }
        Ok(Some(Self {
            worker,
            operation,
            grant: grant_id,
            create_fingerprint: get(row, "create_fingerprint")?,
            removal_operation: get(row, "removal_operation")?,
            legacy_launch,
            legacy_removal_fence: get(row, "legacy_removal_fence")?,
        }))
    }
}

pub(crate) struct AccountCleanupWorker {
    pub(crate) record: WorkerRegistryRecord,
    pub(crate) removal_operation: Option<String>,
    pub(crate) legacy_removal_fence: bool,
}

/// Whether this exact Account removal can still freeze before retention.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AccountRemovalAdmission {
    InitialFreeze,
    RetryFreeze,
    CompletedOnly,
}

impl AccountRemovalAdmission {
    pub(crate) fn needs_freeze(self) -> bool {
        self != Self::CompletedOnly
    }

    pub(crate) fn is_initial_freeze(self) -> bool {
        self == Self::InitialFreeze
    }
}

struct Removal {
    plan: WorkerRemovalPlan,
    binding: String,
    observation_fingerprint: String,
    completion_fingerprint: Option<String>,
    admission: AccountRemovalAdmission,
}

impl Removal {
    fn read(row: &Row) -> Result<Self> {
        let workspace: String = get(row, "workspace_id")?;
        let policy = policy_fields(row, &workspace)?.into_current(get(row, "updated_at")?);
        let state: &str = get(row, "state")?;
        let plan = WorkerRemovalPlan {
            plan_id: get(row, "plan_id")?,
            operation_id: get(row, "operation_id")?,
            input_fingerprint: get(row, "input_fingerprint")?,
            workspace_id: workspace,
            worker: RuntimeWorkerRef::new(
                get::<String>(row, "runtime_id")?,
                get::<String>(row, "worker_id")?,
            ),
            worker_updated_at: get(row, "worker_updated_at")?,
            policy_id: policy.policy_id,
            policy_digest: policy.policy_digest,
            session_disposition: policy.session_disposition,
            metadata_disposition: policy.metadata_disposition,
            archive_retention: policy.archive_retention,
            diagnostics_disposition: policy.diagnostics_disposition,
            diagnostics_retention_seconds: policy.diagnostics_retention_seconds,
            archive_id: get(row, "archive_id")?,
            blockers: decode(get(row, "blockers_json")?)?,
            state: match state {
                "executing" => WorkerRemovalPlanState::Executing,
                "succeeded" => WorkerRemovalPlanState::Succeeded,
                _ => return Err(Error::Store("Invalid account Worker removal state".into())),
            },
            reason: get(row, "reason")?,
            created_at: get(row, "created_at")?,
            updated_at: get(row, "updated_at")?,
            failure_category: get(row, "failure_category")?,
        };
        if !plan.blockers.is_empty() || plan.failure_category.is_some() {
            return Err(Error::Store("Invalid retained Worker removal plan".into()));
        }
        Ok(Self {
            plan,
            binding: get(row, "runtime_binding_id")?,
            observation_fingerprint: get(row, "worker_observation_fingerprint")?,
            completion_fingerprint: get(row, "completion_fingerprint")?,
            admission: match get::<&str>(row, "dispatch_phase")? {
                "initial_freeze" => AccountRemovalAdmission::InitialFreeze,
                "retry_freeze" => AccountRemovalAdmission::RetryFreeze,
                "retention_claimed" | "legacy_completed_only" => {
                    AccountRemovalAdmission::CompletedOnly
                }
                _ => {
                    return Err(Error::Store(
                        "Invalid Account Worker removal dispatch phase".into(),
                    ));
                }
            },
        })
    }

    fn prepare(&self, worker: &WorkerRegistryRecord) -> Result<PreparedWorkerRemoval> {
        if worker.workspace_id != self.plan.workspace_id
            || worker.worker != self.plan.worker
            || worker.updated_at != self.plan.worker_updated_at
            || fingerprint(worker)? != self.observation_fingerprint
        {
            return Err(conflict(
                "Worker observation changed after removal admission",
            ));
        }
        let plan = self.plan.clone();
        let runtime_request = plan
            .freeze_runtime_request(worker.created_at.clone(), worker.profile.clone())
            .map_err(|_| Error::InvalidInput("Invalid Worker identity for removal".into()))?;
        Ok(PreparedWorkerRemoval {
            plan,
            runtime_request,
            prior_failure_category: None,
        })
    }
}

impl PostgresCatalog {
    pub(crate) async fn authorize_account_cleanup(
        &self,
        workspace: &str,
        account: &str,
        runtime: &str,
        binding: &str,
    ) -> Result<()> {
        self.pool()
            .transact(async |tx| {
                require_member(tx, workspace, account).await?;
                require_binding(tx, workspace, runtime, binding).await
            })
            .await
    }

    /// Current browser-accessible completed ordinary cohort, not authority to
    /// dispatch. Only retained executing removals appear as expected operations.
    pub(crate) async fn account_cleanup_workers(
        &self,
        workspace: &str,
        account: &str,
        runtime: &str,
        binding_id: &str,
    ) -> Result<Vec<AccountCleanupWorker>> {
        self.pool()
            .transact(async |tx| {
                require_member(tx, workspace, account).await?;
                require_binding(tx, workspace, runtime, binding_id).await?;
                let limit = (MAX_CLEANUP_WORKERS + 1) as i64;
                let parameters: [&(dyn tokio_postgres::types::ToSql + Sync); 3] =
                    [&workspace, &runtime, &limit];
                let rows = tx
                    .query_raw(&bounded_account_cleanup_cohort(), parameters)
                    .await
                    .map_err(unavailable)?;
                futures::pin_mut!(rows);
                let mut account_rows = Vec::new();
                while let Some(row) = rows.try_next().await.map_err(unavailable)? {
                    if get::<bool>(&row, "unattributed_native")? {
                        if Launch::read(&row)?.is_some() {
                            return Err(invalid_launch());
                        }
                    } else {
                        account_rows.push(row);
                    }
                }
                if account_rows.len() > MAX_CLEANUP_WORKERS {
                    return Err(conflict(
                        "Worker cleanup cohort exceeds the supported plan size",
                    ));
                }
                account_rows
                    .iter()
                    .map(|row| {
                        let launch = Launch::read(row)?.ok_or_else(invalid_launch)?;
                        Ok(AccountCleanupWorker {
                            record: launch.worker,
                            removal_operation: launch.removal_operation,
                            legacy_removal_fence: launch.legacy_removal_fence,
                        })
                    })
                    .collect()
            })
            .await
    }

    /// None is an expectation of absence, not a wildcard. Fresh planning needs
    /// positive Runtime inventory. A retained operation can repeat only the
    /// exact freeze, and only while retention was never claimed.
    pub(crate) async fn admit_account_worker_removal(
        self: &std::sync::Arc<Self>,
        account: &str,
        binding_id: &str,
        request: &WorkerRemovalPlanRequest,
        inventory: Option<&WorkerRetentionInventory>,
        expected_operation: Option<&str>,
    ) -> Result<(PreparedWorkerRemoval, AccountRemovalAdmission)> {
        let catalog = self.clone();
        let account = account.to_owned();
        let binding_id = binding_id.to_owned();
        let request = request.clone();
        let inventory = inventory.cloned();
        let expected_operation = expected_operation.map(str::to_owned);
        self.drive_authority_change(request.workspace_id.clone(), move |_| async move {
            catalog
                .admit_removal(
                    &account,
                    &binding_id,
                    &request,
                    inventory.as_ref(),
                    expected_operation.as_deref(),
                )
                .await
        })
        .await
    }

    async fn admit_removal(
        &self,
        account: &str,
        binding_id: &str,
        request: &WorkerRemovalPlanRequest,
        inventory: Option<&WorkerRetentionInventory>,
        expected_operation: Option<&str>,
    ) -> Result<(PreparedWorkerRemoval, AccountRemovalAdmission)> {
        let workspace = &request.workspace_id;
        let worker = &request.worker;
        if request.journal_erasure.is_some() {
            return Err(Error::InvalidInput(
                "Account cleanup cannot perform Journal erasure".into(),
            ));
        }
        self.pool().transact(async |tx| {
            self.require_drive_writer(tx).await?;
            require_member(tx, workspace, account).await?;
            lock_worker_authority(tx, workspace, &worker.worker_id).await?;
            require_binding(tx, workspace, &worker.runtime_id, binding_id).await?;
            let launch = load_launch(tx, workspace, worker).await?;
            require_unpinned(&launch.worker)?;
            if launch.legacy_removal_fence {
                return Err(conflict("Historical Worker removal may have had effects; a new removal is not allowed"));
            }
            let saved = load_removal(tx, workspace, worker).await?;
            if let Some(saved) = saved {
                if expected_operation != Some(saved.plan.operation_id.as_str()) || saved.binding != binding_id
                    || saved.plan.state != WorkerRemovalPlanState::Executing
                {
                    return Err(conflict("Retained Worker removal changed; refresh the cleanup plan"));
                }
                let prepared = saved.prepare(&launch.worker)?;
                let admission = if saved.admission.is_initial_freeze() {
                    // A retry may now send freeze. From this point even an
                    // explicit refusal cannot exclude another freeze in flight.
                    require_one(tx.execute(
                        "UPDATE worker_removal_operations SET dispatch_phase='retry_freeze'
                         WHERE operation_id=$1 AND state='executing' AND dispatch_phase='initial_freeze'",
                        &[&saved.plan.operation_id],
                    ).await.map_err(unavailable)?)?;
                    AccountRemovalAdmission::RetryFreeze
                } else {
                    saved.admission
                };
                return Ok((prepared, admission));
            }
            if expected_operation.is_some() {
                return Err(conflict("Retained Worker removal not found; refresh the cleanup plan"));
            }
            let inventory = inventory.ok_or_else(|| conflict("Fresh Worker removal requires verified Runtime inventory"))?;
            validate_inventory(request, inventory)?;
            let policy = lock_current_policy(tx, workspace).await?;
            let identity = WorkerRemovalPlanIdentity::derive(request, &launch.worker.updated_at, inventory, &policy, &[])?;
            let now = Utc::now().to_rfc3339();
            let observed = fingerprint(&launch.worker)?;
            tx.execute(
                "INSERT INTO worker_removal_operations(operation_id,plan_id,input_fingerprint,workspace_id,runtime_id,worker_id,
                worker_updated_at,policy_id,policy_digest,session_disposition,metadata_disposition,archive_retention_kind,
                archive_retention_seconds,diagnostics_disposition,diagnostics_retention_seconds,archive_id,blockers_json,state,
                reason,created_at,updated_at,runtime_binding_id,worker_observation_fingerprint,legacy_launch,dispatch_phase)
                VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,'[]','executing',$17,$18,$18,$19,$20,$21,'initial_freeze')",
                &[&identity.operation_id,&identity.plan_id,&identity.input_fingerprint,&workspace,&worker.runtime_id,&worker.worker_id,
                  &launch.worker.updated_at,&policy.policy_id,&policy.policy_digest,&sess(policy.session_disposition),
                  &meta(policy.metadata_disposition),&archive_kind(policy.archive_retention),
                  &storage_seconds(archive_seconds(policy.archive_retention))?,&diag(policy.diagnostics_disposition),
                  &storage_seconds(policy.diagnostics_retention_seconds)?,&identity.archive_id,&request.reason,&now,&binding_id,&observed,&launch.legacy_launch],
            ).await.map_err(unavailable)?;
            let saved = load_removal(tx, workspace, worker).await?.ok_or(Error::DbExecutorUnavailable)?;
            Ok((saved.prepare(&launch.worker)?, saved.admission))
        }).await
    }

    /// Only the first freeze caller may release on a definite pre-freeze
    /// refusal. A retry admission or a retention claim closes this path.
    pub(crate) async fn release_refused_account_worker_removal(
        self: &std::sync::Arc<Self>,
        account: &str,
        binding_id: &str,
        prepared: &PreparedWorkerRemoval,
    ) -> Result<()> {
        let catalog = self.clone();
        let account = account.to_owned();
        let binding_id = binding_id.to_owned();
        let prepared = prepared.clone();
        self.drive_authority_change(prepared.plan.workspace_id.clone(), move |_| async move {
            let plan = &prepared.plan;
            let workspace = &plan.workspace_id;
            let worker = &plan.worker;
            catalog
                .pool()
                .transact(async |tx| {
                    catalog.require_drive_writer(tx).await?;
                    require_member(tx, workspace, &account).await?;
                    lock_worker_authority(tx, workspace, &worker.worker_id).await?;
                    require_binding(tx, workspace, &worker.runtime_id, &binding_id).await?;
                    let launch = load_launch(tx, workspace, worker).await?;
                    let saved = load_removal(tx, workspace, worker)
                        .await?
                        .ok_or_else(|| conflict("Worker removal admission not found"))?;
                    if saved.binding != binding_id
                        || saved.plan.state != WorkerRemovalPlanState::Executing
                        || saved.completion_fingerprint.is_some()
                        || saved.prepare(&launch.worker)? != prepared
                    {
                        return Err(conflict("Worker removal preparation changed"));
                    }
                    if saved.admission.is_initial_freeze() {
                        require_one(
                            tx.execute(
                                "DELETE FROM worker_removal_operations WHERE operation_id=$1
                                 AND state='executing' AND dispatch_phase='initial_freeze'",
                                &[&plan.operation_id],
                            )
                            .await
                            .map_err(unavailable)?,
                        )?;
                    }
                    Ok(())
                })
                .await
        })
        .await
    }

    /// Claim the only possible retention send after exact freeze verification.
    /// Only a confirmed commit returning true gives permission to send. A
    /// later caller (or an uncertain commit) must use completed-only lookup.
    pub(crate) async fn claim_account_worker_retention(
        self: &std::sync::Arc<Self>,
        account: &str,
        binding_id: &str,
        prepared: &PreparedWorkerRemoval,
    ) -> Result<bool> {
        let catalog = self.clone();
        let account = account.to_owned();
        let binding_id = binding_id.to_owned();
        let prepared = prepared.clone();
        self.drive_authority_change(prepared.plan.workspace_id.clone(), move |_| async move {
            let plan = &prepared.plan;
            let workspace = &plan.workspace_id;
            let worker = &plan.worker;
            catalog
                .pool()
                .transact(async |tx| {
                    catalog.require_drive_writer(tx).await?;
                    require_member(tx, workspace, &account).await?;
                    lock_worker_authority(tx, workspace, &worker.worker_id).await?;
                    require_binding(tx, workspace, &worker.runtime_id, &binding_id).await?;
                    let saved = load_removal(tx, workspace, worker)
                        .await?
                        .ok_or_else(|| conflict("Worker removal admission not found"))?;
                    if saved.binding != binding_id || saved.plan.operation_id != plan.operation_id {
                        return Err(conflict("Worker removal preparation changed"));
                    }
                    if !saved.admission.needs_freeze() {
                        return Ok(false);
                    }
                    let launch = load_launch(tx, workspace, worker).await?;
                    require_unpinned(&launch.worker)?;
                    if saved.plan.state != WorkerRemovalPlanState::Executing
                        || saved.prepare(&launch.worker)? != prepared
                    {
                        return Err(conflict("Worker removal preparation changed"));
                    }
                    require_one(tx.execute(
                    "UPDATE worker_removal_operations SET dispatch_phase='retention_claimed'
                     WHERE operation_id=$1 AND state='executing'
                       AND dispatch_phase IN ('initial_freeze','retry_freeze')",
                    &[&plan.operation_id],
                ).await.map_err(unavailable)?)?;
                    Ok(true)
                })
                .await
        })
        .await
    }

    /// The caller must have obtained a verified terminal result from the bound
    /// Runtime. This is an atomic commit or exact replay, not a Runtime probe.
    pub(crate) async fn complete_account_worker_removal(
        self: &std::sync::Arc<Self>,
        account: &str,
        binding_id: &str,
        prepared: &PreparedWorkerRemoval,
        result: &WorkerRetentionExecutionResult,
    ) -> Result<()> {
        let catalog = self.clone();
        let account = account.to_owned();
        let binding_id = binding_id.to_owned();
        let prepared = prepared.clone();
        let result = result.clone();
        self.drive_authority_change(prepared.plan.workspace_id.clone(), move |_| async move {
            catalog
                .complete_removal(&account, &binding_id, &prepared, &result)
                .await
        })
        .await
    }

    async fn complete_removal(
        &self,
        account: &str,
        binding_id: &str,
        prepared: &PreparedWorkerRemoval,
        result: &WorkerRetentionExecutionResult,
    ) -> Result<()> {
        let plan = &prepared.plan;
        let workspace = &plan.workspace_id;
        let worker = &plan.worker;
        self.pool().transact(async |tx| {
            self.require_drive_writer(tx).await?;
            require_member(tx, workspace, account).await?;
            lock_worker_authority(tx, workspace, &worker.worker_id).await?;
            require_binding(tx, workspace, &worker.runtime_id, binding_id).await?;
            let saved = load_removal(tx, workspace, worker).await?.ok_or_else(|| conflict("Worker removal admission not found"))?;
            if saved.binding != binding_id || saved.plan.operation_id != plan.operation_id {
                return Err(conflict("Worker removal preparation changed"));
            }
            if saved.admission.needs_freeze() {
                return Err(conflict("Worker retention has not been claimed"));
            }
            saved.plan.check_runtime_result_binding(workspace, &plan.input_fingerprint, result)?;
            let receipt = fingerprint(&(prepared, result))?;
            if saved.plan.state == WorkerRemovalPlanState::Succeeded {
                return if saved.completion_fingerprint.as_deref() == Some(receipt.as_str()) {
                    Ok(())
                } else {
                    Err(conflict("Worker removal receipt differs from committed result"))
                };
            }
            let launch = load_launch(tx, workspace, worker).await?;
            require_unpinned(&launch.worker)?;
            if &saved.prepare(&launch.worker)? != prepared {
                return Err(conflict("Worker removal preparation changed"));
            }
            plan.check_runtime_source_removed(result)?;
            let now = Utc::now();
            let timestamp = now.to_rfc3339();
            write_retention(tx, plan, &launch.worker, result, now, &timestamp).await?;
            require_one(tx.execute("UPDATE worker_create_reservations SET state='removed',updated_at=$6
              WHERE workspace_id=$1 AND runtime_id=$2 AND worker_id=$3 AND allocation_key=$4 AND create_fingerprint=$5 AND state='created'",
                &[&workspace,&worker.runtime_id,&worker.worker_id,&launch.operation,&launch.create_fingerprint,&timestamp],
            ).await.map_err(unavailable)?)?;
            require_one(tx.execute("DELETE FROM worker_registry WHERE workspace_id=$1 AND runtime_id=$2 AND worker_id=$3
                 AND updated_at=$4 AND retention_state='normal'",
                &[&workspace,&worker.runtime_id,&worker.worker_id,&plan.worker_updated_at],
            ).await.map_err(unavailable)?)?;
            require_one(tx.execute("UPDATE core_worker_execution_grants SET revoked=1 WHERE workspace_id=$1 AND runtime_id=$2
                 AND worker_id=$3 AND grant_id=$4 AND creation_operation_id=$5",
                &[&workspace,&worker.runtime_id,&worker.worker_id,&launch.grant,&launch.operation],
            ).await.map_err(unavailable)?)?;
            if launch.legacy_launch {
                // Preserve the legacy projection boundary too. No retained
                // control or archive observation record grants live access.
                tx.execute("INSERT INTO worker_registry_projection_removals(workspace_id,runtime_id,worker_id) VALUES($1,$2,$3)",
                    &[&workspace,&worker.runtime_id,&worker.worker_id]).await.map_err(unavailable)?;
            }
            require_one(tx.execute("UPDATE worker_removal_operations SET state='succeeded',failure_category=NULL,updated_at=$2,completion_fingerprint=$3
                WHERE operation_id=$1 AND state='executing' AND completion_fingerprint IS NULL",
                &[&plan.operation_id,&timestamp,&receipt],
            ).await.map_err(unavailable)?)?;
            Ok(())
        }).await
    }
}

async fn require_member(tx: &Transaction<'_>, workspace: &str, account: &str) -> Result<()> {
    if !workspace_access_in_transaction(tx, workspace, account).await? {
        return Err(Error::WorkspacePermissionDenied(
            "Active Workspace membership required for Worker cleanup".into(),
        ));
    }
    Ok(())
}

async fn require_binding(
    tx: &Transaction<'_>,
    workspace: &str,
    runtime: &str,
    binding_id: &str,
) -> Result<()> {
    tx.query_opt(
        "SELECT 1 FROM workspace_runtime_bindings WHERE workspace_id=$1 AND runtime_id=$2
        AND binding_id=$3 AND revoked_at IS NULL AND authentication_mode='workspace_identity'
        AND NOT EXISTS (SELECT 1 FROM legacy_workspace_runtime_bindings l
          WHERE l.workspace_id=$1 AND l.runtime_id=$2 AND NOT l.reauthorized) FOR SHARE",
        &[&workspace, &runtime, &binding_id],
    )
    .await
    .map_err(unavailable)?
    .ok_or_else(|| {
        Error::WorkspacePermissionDenied(
            "Active Runtime binding required for Worker cleanup".into(),
        )
    })?;
    Ok(())
}

async fn load_launch(
    tx: &Transaction<'_>,
    workspace: &str,
    worker: &RuntimeWorkerRef,
) -> Result<Launch> {
    let row = tx
        .query_opt(
            &format!(
                "{} AND r.worker_id=$3 FOR UPDATE OF r,s,g",
                cleanup_cohort(true)
            ),
            &[&workspace, &worker.runtime_id, &worker.worker_id],
        )
        .await
        .map_err(unavailable)?;
    let launch = row.as_ref().map(Launch::read).transpose()?.flatten();
    launch.ok_or_else(|| {
        conflict("Worker is not a completed ordinary launch in the current Runtime binding")
    })
}

async fn load_removal(
    tx: &Transaction<'_>,
    workspace: &str,
    worker: &RuntimeWorkerRef,
) -> Result<Option<Removal>> {
    let row = tx
        .query_opt(
            "SELECT * FROM worker_removal_operations WHERE workspace_id=$1 AND runtime_id=$2
        AND worker_id=$3 FOR UPDATE",
            &[&workspace, &worker.runtime_id, &worker.worker_id],
        )
        .await
        .map_err(unavailable)?;
    row.as_ref().map(Removal::read).transpose()
}

async fn lock_current_policy(
    tx: &Transaction<'_>,
    workspace: &str,
) -> Result<WorkerRetentionPolicy> {
    let row = tx.query_opt("SELECT s.policy_id,s.policy_digest,s.session_disposition,s.metadata_disposition,
        s.archive_retention_kind,s.archive_retention_seconds,s.diagnostics_disposition,s.diagnostics_retention_seconds,
        s.created_at,p.updated_at FROM workspace_worker_retention_policies p
        JOIN workspace_worker_retention_policy_snapshots s USING (workspace_id,policy_id,policy_digest)
        WHERE p.workspace_id=$1 FOR SHARE OF p,s", &[&workspace]).await.map_err(unavailable)?
        .ok_or_else(|| conflict("Worker retention policy is unavailable"))?;
    Ok(policy_fields(&row, workspace)?.into_current(get(&row, "updated_at")?))
}

fn policy_fields(
    row: &Row,
    workspace: &str,
) -> Result<crate::retention::WorkerRetentionPolicySnapshot> {
    StoredWorkerRetentionPolicy {
        workspace,
        policy_id: get(row, "policy_id")?,
        policy_digest: get(row, "policy_digest")?,
        session_disposition: get(row, "session_disposition")?,
        metadata_disposition: get(row, "metadata_disposition")?,
        archive_retention_kind: get(row, "archive_retention_kind")?,
        archive_retention_seconds: get(row, "archive_retention_seconds")?,
        diagnostics_disposition: get(row, "diagnostics_disposition")?,
        diagnostics_retention_seconds: get(row, "diagnostics_retention_seconds")?,
        created_at: get(row, "created_at")?,
    }
    .decode()
    .map_err(|_| Error::Store("Invalid Worker removal retention fields".into()))
}

fn validate_inventory(
    request: &WorkerRemovalPlanRequest,
    inventory: &WorkerRetentionInventory,
) -> Result<()> {
    if request.workspace_id != inventory.workspace_id
        || request.worker.runtime_id != inventory.runtime_id
        || request.worker.worker_id != inventory.worker_id.to_string()
    {
        return Err(Error::InvalidInput(
            "Runtime inventory does not match Worker cleanup target".into(),
        ));
    }
    if request.reason.trim().is_empty()
        || request.reason.len() > 2000
        || request.reason.contains('\0')
    {
        return Err(Error::InvalidInput("Invalid Worker removal reason".into()));
    }
    Ok(())
}

fn require_unpinned(worker: &WorkerRegistryRecord) -> Result<()> {
    if worker.retention_state != "normal" {
        return Err(conflict("Pinned Worker cannot be removed"));
    }
    Ok(())
}

async fn write_retention(
    tx: &Transaction<'_>,
    plan: &WorkerRemovalPlan,
    worker: &WorkerRegistryRecord,
    result: &WorkerRetentionExecutionResult,
    now: DateTime<Utc>,
    timestamp: &str,
) -> Result<()> {
    let workspace = &plan.workspace_id;
    let runtime = &plan.worker.runtime_id;
    let worker_id = &plan.worker.worker_id;
    let operation = &plan.operation_id;
    let policy = &plan.policy_id;
    let digest = &plan.policy_digest;
    if let Some(archive) = &result.archive {
        plan.check_runtime_archive_manifest(archive)?;
        let bytes: i64 = archive
            .content_bytes
            .try_into()
            .map_err(|_| Error::InvalidInput("Invalid archive size".into()))?;
        let expires = match plan.archive_retention {
            ArchiveRetention::Forever => None,
            ArchiveRetention::ForSeconds { seconds } => Some(deadline(now, seconds)?),
        };
        tx.execute("INSERT INTO worker_session_archives(archive_id,workspace_id,runtime_id,worker_id,session_id,
            checksum_sha256,content_bytes,policy_id,policy_digest,operation_id,committed_at,expires_at)
            VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12)",
            &[&archive.archive_id,&workspace,&runtime,&worker_id,&archive.source_session_id,
              &archive.content_checksum_sha256,&bytes,&policy,&digest,&operation,&timestamp,&expires],
        ).await.map_err(unavailable)?;
    } else if plan.session_disposition == SessionDisposition::Archive {
        return Err(Error::InvalidInput("archive manifest missing".into()));
    }
    match (plan.diagnostics_disposition, result.diagnostics_retained) {
        (DiagnosticsDisposition::Purge, false) => {}
        (DiagnosticsDisposition::Retain, true) => {
            let expires = deadline(
                now,
                plan.diagnostics_retention_seconds.ok_or_else(|| {
                    Error::InvalidInput("diagnostics retention deadline missing".into())
                })?,
            )?;
            tx.execute("INSERT INTO worker_diagnostics_archives(operation_id,workspace_id,runtime_id,worker_id,
                policy_id,policy_digest,committed_at,expires_at) VALUES($1,$2,$3,$4,$5,$6,$7,$8)",
                &[&operation,&workspace,&runtime,&worker_id,&policy,&digest,&timestamp,&expires],
            ).await.map_err(unavailable)?;
        }
        (DiagnosticsDisposition::Purge, true) => {
            return Err(Error::InvalidInput(
                "Runtime retained diagnostics for purge disposition".into(),
            ));
        }
        (DiagnosticsDisposition::Retain, false) => {
            return Err(Error::InvalidInput(
                "Runtime did not retain diagnostics".into(),
            ));
        }
    }
    if plan.metadata_disposition == MetadataDisposition::Tombstone {
        tx.execute(
            "INSERT INTO worker_tombstones(workspace_id,runtime_id,worker_id,display_name,profile,
            worker_created_at,removed_at,archive_id,policy_id,policy_digest,operation_id)
            VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11)",
            &[
                &workspace,
                &runtime,
                &worker_id,
                &worker.display_name,
                &worker.profile,
                &worker.created_at,
                &timestamp,
                &plan.archive_id,
                &policy,
                &digest,
                &operation,
            ],
        )
        .await
        .map_err(unavailable)?;
    }
    let event_digest = Sha256::digest(operation.as_bytes());
    let suffix: String = event_digest[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let event_id = format!("wre_{suffix}");
    let detail = format!(
        "runtime_id={runtime} worker_id={worker_id} session={} metadata={} diagnostics={}",
        sess(plan.session_disposition),
        meta(plan.metadata_disposition),
        diag(plan.diagnostics_disposition)
    );
    tx.execute("INSERT INTO worker_retention_audit_events(event_id,operation_id,workspace_id,event_kind,detail,created_at)
        VALUES($1,$2,$3,'worker_removed',$4,$5)", &[&event_id,&operation,&workspace,&detail,&timestamp],
    ).await.map_err(unavailable)?;
    Ok(())
}

fn deadline(now: DateTime<Utc>, seconds: u64) -> Result<String> {
    let duration = i64::try_from(seconds).ok().and_then(TimeDelta::try_seconds);
    duration
        .and_then(|duration| now.checked_add_signed(duration))
        .map(|value| value.to_rfc3339())
        .ok_or_else(|| Error::InvalidInput("retention deadline overflow".into()))
}

fn storage_seconds(value: Option<u64>) -> Result<Option<i64>> {
    value
        .map(i64::try_from)
        .transpose()
        .map_err(|_| Error::InvalidInput("retention deadline overflow".into()))
}

fn get<'a, T: tokio_postgres::types::FromSql<'a>>(row: &'a Row, column: &str) -> Result<T> {
    row.try_get(column).map_err(unavailable)
}

// Bind exact replay and the registry preimage without retaining another copy
// of source metadata when the removal policy requires metadata Purge.
fn fingerprint<T: Serialize>(value: &T) -> Result<String> {
    let bytes = serde_json::to_vec(value)
        .map_err(|_| Error::Store("Worker removal evidence could not be encoded".into()))?;
    Ok(Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

fn decode<T: DeserializeOwned>(value: &str) -> Result<T> {
    serde_json::from_str(value)
        .map_err(|_| Error::Store("Invalid stored Worker removal evidence".into()))
}

fn require_one(changed: u64) -> Result<()> {
    if changed != 1 {
        return Err(conflict("Worker removal fence changed before completion"));
    }
    Ok(())
}

fn conflict(message: &str) -> Error {
    Error::RepositoryConflict(message.into())
}
