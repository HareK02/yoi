//! Storage for the existing repository Workdir removal workflow. Runtime and
//! provider calls, process liveness/orphan proof and proof of absence belong to
//! the caller, outside these transactions. Recovery claims authorize observation,
//! not redispatch. A lost commit acknowledgement must be reconciled by a read.
//!
//! Integration: all conflicting writers must use the same transaction-scoped
//! `workdir::lock_workdir`, including when there is no registry row. Preserve
//! their existing pending-removal checks under that lock, without acquiring a
//! Worker lifecycle lock in reverse order. A legacy managed-change row is not
//! current occupancy. The guards and completion checks below protect actual
//! links and reservations.
//! Before enabling writes, retain the SQLite INSERT/UPDATE fence against
//! Runtime removal in `pending` or `cleanup_pending` (SQLite enforces this in
//! triggers, not in the methods ported here). Runtime and repository removal,
//! registry import, and binding/attachment writers must keep their existing
//! reciprocal admission rules; this module does not replace those paths.
//!
//! SQL uses the v157 columns: text identities/timestamps, nullable BIGINT
//! attempt-owner fields and a native PostgreSQL boolean for `retryable`.
//! PostgreSQL also records operation origin. Only native operations may execute;
//! all pending rows still fence the Workdir, regardless of origin. Keep the
//! workspace-scoped operation key and the partial unique pending index on
//! (workspace_id, workdir_id). Operation history must survive registry deletion.

use chrono::Utc;
use tokio_postgres::{Row, Transaction, types::FromSql};

use super::{
    catalog::PostgresCatalog,
    unavailable,
    workdir::{lock_workdir, require_access, require_selected_runtime_on},
};
use crate::{
    Error,
    Result,
    store::{WorkdirRegistryRecord, WorkdirRegistrySource},
    // These backend-independent checks are currently private to SQLite. Expose
    // or extract them unchanged before mounting this module.
    workdir_removal::{
        WorkdirRemovalAttemptOwner, WorkdirRemovalDisposition, WorkdirRemovalGuard,
        WorkdirRemovalIntent, WorkdirRemovalOperation, WorkdirRemovalOperationState,
        WorkdirRemovalReservation, require_matching_materialization,
        require_operation_materialization, validate_failure_category, validate_intent,
    },
};

const COLUMNS: &str = "operation_id, request_fingerprint, workspace_id, workdir_id, runtime_id,
    repository_id, materialization_fingerprint, source_actor, reason, state,
    attempt_id, retryable, disposition, failure_category, attempt_owner_pid,
    attempt_owner_start_marker, created_at, updated_at, completed_at";

// Use the exact nullable attempt preimage (including an absent owner after an
// unknown outcome), never timestamps or retryable as a substitute for fencing.
const ATTEMPT_CAS: &str = "workspace_id=$1 AND operation_id=$2 AND request_fingerprint=$3
    AND operation_origin='postgres' AND state='pending' AND attempt_id IS NOT DISTINCT FROM $4
    AND attempt_owner_pid IS NOT DISTINCT FROM $5
    AND attempt_owner_start_marker IS NOT DISTINCT FROM $6";

#[derive(Clone, Copy)]
enum RemovalClaim<'a> {
    Request {
        account: &'a str,
    },
    Recovery {
        expected_owner: Option<WorkdirRemovalAttemptOwner>,
        expected_attempt_id: Option<&'a str>,
    },
}

impl PostgresCatalog {
    pub(crate) async fn get_workdir_removal_operation(
        &self,
        workspace: &str,
        operation_id: &str,
    ) -> Result<Option<WorkdirRemovalOperation>> {
        self.pool()
            .transact(async |tx| load_operation(tx, workspace, operation_id).await)
            .await
    }

    /// Call after authorizing the request and matching its exact saved input.
    /// Origin is not part of the receipt or the caller's intent.
    pub(crate) async fn workdir_removal_operation_is_native(
        &self,
        account: &str,
        operation: &WorkdirRemovalOperation,
    ) -> Result<bool> {
        self.pool()
            .transact(async |tx| {
                require_access(tx, &operation.workspace_id, account).await?;
                let (_, is_native) = require_operation(
                    tx,
                    &operation.workspace_id,
                    &operation.operation_id,
                    &operation.request_fingerprint,
                )
                .await?;
                Ok(is_native)
            })
            .await
    }

    /// Existing Workspace cleanup contract when no Runtime is selected. It
    /// can only observe an exact SQLite receipt; it cannot start a removal.
    pub(crate) async fn replay_imported_workdir_removal(
        &self,
        workspace: &str,
        account: &str,
        workdir: &str,
        reason: &str,
        request_id: &str,
        discard_partial: bool,
    ) -> Result<WorkdirRemovalOperation> {
        let actor = format!("account:{account}");
        let operation_id =
            crate::workdir_removal::workdir_removal_request_id(workspace, &actor, request_id)?;
        self.pool()
            .transact(async |tx| {
                require_access(tx, workspace, account).await?;
                let row = tx
                    .query_opt(
                        &format!(
                            "SELECT {COLUMNS} FROM workdir_removal_operations
                           WHERE workspace_id=$1 AND operation_id=$2 AND operation_origin='sqlite'"
                        ),
                        &[&workspace, &operation_id],
                    )
                    .await
                    .map_err(unavailable)?;
                if let Some(row) = row {
                    let operation = read_operation(&row)?;
                    if !operation.matches_request(workdir, &actor, reason, discard_partial) {
                        return Err(Error::WorkdirAttachmentConflict(
                            "Workdir removal request ID was reused with different input".into(),
                        ));
                    }
                    return Ok(operation);
                }
                if pending_workdir_removal_operation_on(tx, workspace, workdir)
                    .await?
                    .is_some()
                {
                    return Err(Error::WorkdirAttachmentConflict(
                        "Another Workdir removal is already pending".into(),
                    ));
                }
                Err(Error::WorkspacePermissionDenied(
                    "New Workdir removal requires the selected Workspace Runtime".into(),
                ))
            })
            .await
    }

    pub(crate) async fn completed_workdir_removal(
        &self,
        workspace: &str,
        workdir: &str,
    ) -> Result<Option<WorkdirRemovalOperation>> {
        self.pool()
            .transact(async |tx| {
                tx.query_opt(
                    &format!(
                        "SELECT {COLUMNS} FROM workdir_removal_operations
                         WHERE workspace_id=$1 AND workdir_id=$2
                           AND state='completed' AND disposition='removed'
                         ORDER BY completed_at COLLATE \"C\" DESC NULLS LAST,
                                  operation_id COLLATE \"C\" DESC LIMIT 1"
                    ),
                    &[&workspace, &workdir],
                )
                .await
                .map_err(unavailable)?
                .as_ref()
                .map(read_operation)
                .transpose()
            })
            .await
    }

    pub(crate) async fn get_workdir_for_removal_recovery(
        &self,
        workspace: &str,
        workdir: &str,
    ) -> Result<Option<WorkdirRegistryRecord>> {
        self.pool()
            .transact(async |tx| super::workdir::load_registry(tx, workspace, workdir).await)
            .await
    }

    pub(crate) async fn recoverable_workdir_removal_operations(
        &self,
        workspace: &str,
        runtime: &str,
        limit: usize,
    ) -> Result<Vec<WorkdirRemovalOperation>> {
        let limit = i64::try_from(limit)
            .map_err(|_| Error::InvalidInput("Workdir removal limit is out of range".into()))?;
        self.pool()
            .transact(async |tx| {
                tx.query(
                    &format!(
                        "SELECT {COLUMNS} FROM workdir_removal_operations
                         WHERE workspace_id=$1 AND runtime_id=$2 AND state='pending'
                           AND operation_origin='postgres'
                         ORDER BY updated_at COLLATE \"C\" ASC, operation_id COLLATE \"C\" ASC
                         LIMIT $3"
                    ),
                    &[&workspace, &runtime, &limit],
                )
                .await
                .map_err(unavailable)?
                .iter()
                .map(read_operation)
                .collect()
            })
            .await
    }

    pub(crate) async fn reserve_workdir_removal_operation(
        &self,
        account: &str,
        binding: &crate::store::WorkspaceRuntimeBinding,
        intent: &WorkdirRemovalIntent,
    ) -> Result<WorkdirRemovalReservation> {
        validate_intent(intent)?;
        self.pool()
            .transact(async |tx| {
                let workspace = intent.workspace_id.as_str();
                let workdir = intent.working_directory_id.as_str();
                let operation_id = intent.operation_id.as_str();
                // Do not pin membership while waiting for the Workdir. The
                // post-lock check serializes reservation with authority changes.
                lock_workdir(tx, workspace, workdir).await?;
                require_access(tx, workspace, account).await?;
                if binding.workspace_id != workspace || binding.runtime_id != intent.runtime_id {
                    return Err(Error::UnknownRuntime(intent.runtime_id.clone()));
                }
                require_selected_runtime_on(tx, binding).await?;
                if let Some(existing) = load_operation(tx, workspace, operation_id).await? {
                    return check_replay(intent, existing).map(WorkdirRemovalReservation::Observed);
                }
                if let Some(pending) = pending_workdir_removal_operation_on(tx, workspace, workdir).await? {
                    return Err(Error::WorkdirAttachmentConflict(format!(
                        "Workdir removal operation `{pending}` is already pending"
                    )));
                }
                let record = load_repository_workdir(tx, workspace, workdir)
                    .await?
                    .ok_or_else(|| unknown_workdir(workdir))?;
                require_matching_materialization(intent, &record)?;
                require_repository(tx, workspace, &intent.repository_id).await?;

                let now = Utc::now().to_rfc3339();
                let row = tx.query_opt(
                    &format!(
                        "INSERT INTO workdir_removal_operations (
                            workspace_id, operation_id, request_fingerprint, workdir_id, runtime_id,
                            repository_id, materialization_fingerprint, source_actor, reason, state,
                            attempt_id, retryable, disposition, failure_category, attempt_owner_pid,
                            attempt_owner_start_marker, created_at, updated_at, completed_at,
                            operation_origin
                         ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,'pending',NULL,TRUE,NULL,NULL,NULL,NULL,$10,$10,NULL,'postgres')
                         ON CONFLICT (workspace_id, operation_id) DO NOTHING RETURNING {COLUMNS}"
                    ),
                    &[&workspace, &operation_id, &intent.request_fingerprint, &workdir,
                      &intent.runtime_id, &intent.repository_id, &intent.materialization_fingerprint,
                      &intent.source_actor, &intent.reason, &now],
                ).await.map_err(unavailable)?;
                if let Some(row) = row {
                    return read_operation(&row).map(WorkdirRemovalReservation::Inserted);
                }
                // A conflicting reuse can race under a *different* Workdir lock.
                // Read the winning immutable intent in a new READ COMMITTED statement.
                let existing = load_operation(tx, workspace, operation_id)
                    .await?
                    .ok_or_else(|| Error::Store("reserved Workdir removal operation is missing".into()))?;
                check_replay(intent, existing).map(WorkdirRemovalReservation::Observed)
            })
            .await
    }

    pub(crate) async fn begin_workdir_removal_attempt(
        &self,
        account: &str,
        workspace: &str,
        operation_id: &str,
        request_fingerprint: &str,
        owner: WorkdirRemovalAttemptOwner,
    ) -> Result<WorkdirRemovalOperation> {
        self.claim_workdir_removal_attempt(
            workspace,
            operation_id,
            request_fingerprint,
            owner,
            RemovalClaim::Request { account },
        )
        .await
    }

    pub(crate) async fn reclaim_workdir_removal_attempt_for_recovery(
        &self,
        workspace: &str,
        operation_id: &str,
        request_fingerprint: &str,
        owner: WorkdirRemovalAttemptOwner,
        expected_prior_owner: Option<WorkdirRemovalAttemptOwner>,
        expected_attempt_id: Option<&str>,
    ) -> Result<WorkdirRemovalOperation> {
        self.claim_workdir_removal_attempt(
            workspace,
            operation_id,
            request_fingerprint,
            owner,
            RemovalClaim::Recovery {
                expected_owner: expected_prior_owner,
                expected_attempt_id,
            },
        )
        .await
    }

    async fn claim_workdir_removal_attempt(
        &self,
        workspace: &str,
        operation_id: &str,
        request_fingerprint: &str,
        owner: WorkdirRemovalAttemptOwner,
        claim: RemovalClaim<'_>,
    ) -> Result<WorkdirRemovalOperation> {
        self.pool()
            .transact(async |tx| {
                let (current, is_native) =
                    locked_operation(tx, workspace, operation_id, request_fingerprint).await?;
                if let RemovalClaim::Request { account } = claim {
                    require_access(tx, workspace, account).await?;
                }
                require_native_origin(is_native, operation_id)?;
                if current.state != WorkdirRemovalOperationState::Pending {
                    return Ok(current);
                }
                match claim {
                    RemovalClaim::Recovery {
                        expected_owner,
                        expected_attempt_id,
                    } => {
                        if current.attempt_owner != expected_owner
                            || current.attempt_id.as_deref() != expected_attempt_id
                        {
                            return Err(orphan_proof_changed(operation_id));
                        }
                    }
                    RemovalClaim::Request { .. } if current.attempt_id.is_some() => {
                        return Err(Error::WorkdirAttachmentConflict(format!(
                            "Workdir removal operation `{operation_id}` already has an active attempt"
                        )));
                    }
                    RemovalClaim::Request { .. } => {}
                }
                lock_workdir(tx, workspace, &current.working_directory_id).await?;
                let (prior_pid, prior_start) = owner_columns(current.attempt_owner)?;
                let (pid, start) = owner_columns(Some(owner))?;
                let attempt_id = uuid::Uuid::now_v7().to_string();
                let now = Utc::now().to_rfc3339();
                let row = tx
                    .query_opt(
                        &format!(
                            "UPDATE workdir_removal_operations SET attempt_id=$7, retryable=TRUE,
                            failure_category=NULL, disposition=NULL, attempt_owner_pid=$8,
                            attempt_owner_start_marker=$9, updated_at=$10, completed_at=NULL
                         WHERE {ATTEMPT_CAS} RETURNING {COLUMNS}"
                        ),
                        &[
                            &workspace,
                            &operation_id,
                            &request_fingerprint,
                            &current.attempt_id,
                            &prior_pid,
                            &prior_start,
                            &attempt_id,
                            &pid,
                            &start,
                            &now,
                        ],
                    )
                    .await
                    .map_err(unavailable)?
                    .ok_or_else(|| {
                        if matches!(claim, RemovalClaim::Recovery { .. }) {
                            orphan_proof_changed(operation_id)
                        } else {
                            attempt_changed(operation_id)
                        }
                    })?;
                read_operation(&row)
            })
            .await
    }

    pub(crate) async fn workdir_removal_guards(
        &self,
        account: &str,
        operation: &WorkdirRemovalOperation,
    ) -> Result<Vec<WorkdirRemovalGuard>> {
        self.pool()
            .transact(async |tx| {
                let workspace = operation.workspace_id.as_str();
                let workdir = operation.working_directory_id.as_str();
                require_account_removal_attempt(tx, account, operation).await?;
                let row = tx
                    .query_one(
                        "SELECT
                       EXISTS(SELECT 1 FROM worker_workdir_links
                         WHERE workspace_id=$1 AND workdir_id=$2 AND unlinked_at IS NULL),
                       EXISTS(SELECT 1 FROM worker_workdir_attachment_reservations
                         WHERE workspace_id=$1 AND workdir_id=$2),
                       EXISTS(SELECT 1 FROM worker_workdir_links AS link
                         JOIN worker_registry AS worker USING (workspace_id, runtime_id, worker_id)
                         WHERE link.workspace_id=$1 AND link.workdir_id=$2
                           AND link.unlinked_at IS NULL AND worker.retention_state='pinned'),
                       EXISTS(SELECT 1 FROM workdir_create_operations
                         WHERE workspace_id=$1 AND working_directory_id=$2 AND state='pending')",
                        &[&workspace, &workdir],
                    )
                    .await
                    .map_err(unavailable)?;
                let mut guards = Vec::new();
                for (index, (category, detail)) in [
                    (
                        "active_attachment",
                        "Workdir has an active Worker attachment",
                    ),
                    (
                        "pending_attachment",
                        "Workdir has a pending Worker attachment reservation",
                    ),
                    ("retention_hold", "Workdir is bound to a retained Worker"),
                    (
                        "materialization_pending",
                        "Workdir materialization is still pending",
                    ),
                ]
                .into_iter()
                .enumerate()
                {
                    if row.try_get::<_, bool>(index).map_err(unavailable)? {
                        guards.push(WorkdirRemovalGuard { category, detail });
                    }
                }
                Ok(guards)
            })
            .await
    }

    /// The successful transaction is dispatch admission, not evidence of a
    /// provider effect. Do not hold database locks over Runtime I/O.
    pub(crate) async fn authorize_workdir_removal_dispatch(
        &self,
        account: &str,
        binding: &crate::store::WorkspaceRuntimeBinding,
        operation: &WorkdirRemovalOperation,
    ) -> Result<()> {
        self.pool()
            .transact(async |tx| {
                require_account_removal_attempt(tx, account, operation).await?;
                if binding.workspace_id != operation.workspace_id
                    || binding.runtime_id != operation.runtime_id
                {
                    return Err(Error::UnknownRuntime(operation.runtime_id.clone()));
                }
                require_selected_runtime_on(tx, binding).await
            })
            .await
    }

    pub(crate) async fn complete_workdir_removal_retained(
        &self,
        operation: &WorkdirRemovalOperation,
        disposition: WorkdirRemovalDisposition,
        category: &str,
    ) -> Result<WorkdirRemovalOperation> {
        validate_failure_category(category)?;
        let disposition = match disposition {
            WorkdirRemovalDisposition::Retained => "retained",
            WorkdirRemovalDisposition::AttentionRequired => "attention_required",
            WorkdirRemovalDisposition::Removed => {
                return Err(Error::InvalidInput(
                    "retained completion cannot use removed disposition".into(),
                ));
            }
        };
        self.finish_workdir_removal(
            operation,
            AttemptOutcome::Retained {
                disposition,
                category,
            },
        )
        .await
    }

    pub(crate) async fn fail_workdir_removal_operation(
        &self,
        operation: &WorkdirRemovalOperation,
        category: &str,
        retryable: bool,
    ) -> Result<WorkdirRemovalOperation> {
        validate_failure_category(category)?;
        self.finish_workdir_removal(
            operation,
            AttemptOutcome::Failed {
                retryable,
                category,
            },
        )
        .await
    }

    pub(crate) async fn record_workdir_removal_unknown(
        &self,
        operation: &WorkdirRemovalOperation,
    ) -> Result<WorkdirRemovalOperation> {
        self.finish_workdir_removal(operation, AttemptOutcome::Unknown)
            .await
    }

    /// The caller has observed provider absence. Persist the deletion and
    /// confirmed result atomically, not the provider observation itself.
    pub(crate) async fn commit_workdir_removal_removed(
        &self,
        operation: &WorkdirRemovalOperation,
    ) -> Result<WorkdirRemovalOperation> {
        self.finish_workdir_removal(operation, AttemptOutcome::Removed)
            .await
    }

    async fn finish_workdir_removal(
        &self,
        operation: &WorkdirRemovalOperation,
        outcome: AttemptOutcome<'_>,
    ) -> Result<WorkdirRemovalOperation> {
        self.pool()
            .transact(async |tx| {
                let workspace = operation.workspace_id.as_str();
                let operation_id = operation.operation_id.as_str();
                let (current, is_native) =
                    locked_operation(tx, workspace, operation_id, &operation.request_fingerprint)
                        .await?;
                require_native_origin(is_native, operation_id)?;
                if current.state != WorkdirRemovalOperationState::Pending {
                    return Ok(current);
                }
                if current.attempt_id != operation.attempt_id
                    || current.attempt_owner != operation.attempt_owner
                {
                    return Err(attempt_changed(operation_id));
                }
                let (state, retryable, disposition, category) = match outcome {
                    AttemptOutcome::Unknown => (
                        "pending",
                        false,
                        "attention_required",
                        Some("provider_cleanup_outcome_unknown"),
                    ),
                    AttemptOutcome::Failed {
                        retryable,
                        category,
                    } => ("failed", retryable, "attention_required", Some(category)),
                    AttemptOutcome::Retained {
                        disposition,
                        category,
                    } => ("completed", true, disposition, Some(category)),
                    AttemptOutcome::Removed => {
                        delete_registry_for_completion(tx, &current).await?;
                        ("completed", false, "removed", None)
                    }
                };
                let (pid, start) = owner_columns(operation.attempt_owner)?;
                let now = Utc::now().to_rfc3339();
                let row = tx
                    .query_opt(
                        &format!(
                            "UPDATE workdir_removal_operations SET state=$7, retryable=$8,
                            disposition=$9, failure_category=$10, attempt_owner_pid=NULL,
                            attempt_owner_start_marker=NULL, updated_at=$11,
                            completed_at=CASE WHEN $7='completed' THEN $11 ELSE completed_at END
                         WHERE {ATTEMPT_CAS} RETURNING {COLUMNS}"
                        ),
                        &[
                            &workspace,
                            &operation_id,
                            &operation.request_fingerprint,
                            &operation.attempt_id,
                            &pid,
                            &start,
                            &state,
                            &retryable,
                            &disposition,
                            &category,
                            &now,
                        ],
                    )
                    .await
                    .map_err(unavailable)?
                    .ok_or_else(|| attempt_changed(operation_id))?;
                read_operation(&row)
            })
            .await
    }
}

enum AttemptOutcome<'a> {
    Unknown,
    Failed {
        retryable: bool,
        category: &'a str,
    },
    Retained {
        disposition: &'static str,
        category: &'a str,
    },
    Removed,
}

/// For existing attachment/materialization admissions that check the durable
/// removal fence. All origins fence pending admissions, even when the operation
/// itself cannot execute. The caller holds the shared Workdir lock through its write.
pub(super) async fn pending_workdir_removal_operation_on(
    tx: &Transaction<'_>,
    workspace: &str,
    workdir: &str,
) -> Result<Option<String>> {
    tx.query_opt(
        "SELECT operation_id FROM workdir_removal_operations
         WHERE workspace_id=$1 AND workdir_id=$2 AND state='pending' LIMIT 1",
        &[&workspace, &workdir],
    )
    .await
    .map_err(unavailable)?
    .as_ref()
    .map(|row| get(row, "operation_id"))
    .transpose()
}

async fn delete_registry_for_completion(
    tx: &Transaction<'_>,
    operation: &WorkdirRemovalOperation,
) -> Result<()> {
    let workspace = operation.workspace_id.as_str();
    let workdir = operation.working_directory_id.as_str();
    lock_workdir(tx, workspace, workdir).await?;
    if let Some(record) = load_repository_workdir(tx, workspace, workdir).await? {
        require_operation_materialization(operation, &record)?;
        let blocked: bool = tx
            .query_one(
                "SELECT EXISTS(
                SELECT 1 FROM worker_workdir_links
                 WHERE workspace_id=$1 AND workdir_id=$2 AND unlinked_at IS NULL
                UNION ALL
                SELECT 1 FROM worker_workdir_attachment_reservations
                 WHERE workspace_id=$1 AND workdir_id=$2
                UNION ALL
                SELECT 1 FROM workdir_create_operations
                 WHERE workspace_id=$1 AND working_directory_id=$2 AND state='pending'
            )",
                &[&workspace, &workdir],
            )
            .await
            .map_err(unavailable)?
            .try_get(0)
            .map_err(unavailable)?;
        if blocked {
            return Err(Error::WorkdirAttachmentConflict(format!(
                "Workdir {workdir} acquired active attachment or materialization authority during removal"
            )));
        }
        tx.execute(
            "DELETE FROM workdir_registry WHERE workspace_id=$1 AND workdir_id=$2",
            &[&workspace, &workdir],
        )
        .await
        .map_err(unavailable)?;
    } else {
        let removed: bool = tx
            .query_one(
                "SELECT EXISTS(SELECT 1 FROM workdir_removal_operations
              WHERE workspace_id=$1 AND workdir_id=$2 AND materialization_fingerprint=$3
                AND state='completed' AND disposition='removed')",
                &[&workspace, &workdir, &operation.materialization_fingerprint],
            )
            .await
            .map_err(unavailable)?
            .try_get(0)
            .map_err(unavailable)?;
        if !removed {
            return Err(Error::RegistryInconsistency(
                "Workdir registry disappeared without confirmed removal".into(),
            ));
        }
    }
    Ok(())
}

async fn require_repository(tx: &Transaction<'_>, workspace: &str, repository: &str) -> Result<()> {
    let exists: bool = tx
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM repositories WHERE workspace_id=$1 AND repository_id=$2)",
            &[&workspace, &repository],
        )
        .await
        .map_err(unavailable)?
        .try_get(0)
        .map_err(unavailable)?;
    if !exists {
        return Err(Error::RegistryInconsistency(
            "Workdir Repository authority is missing".into(),
        ));
    }
    Ok(())
}

async fn load_repository_workdir(
    tx: &Transaction<'_>,
    workspace: &str,
    workdir: &str,
) -> Result<Option<WorkdirRegistryRecord>> {
    let Some(row) = tx
        .query_opt(
            "SELECT workspace_id, workdir_id, display_name, source_kind, runtime_id, repository_id,
                creation_selector, creation_ref, creation_tree, current_selector, current_ref,
                current_tree, observed_at_epoch_seconds, materialization_status, cleanliness,
                created_at, updated_at
         FROM workdir_registry WHERE workspace_id=$1 AND workdir_id=$2",
            &[&workspace, &workdir],
        )
        .await
        .map_err(unavailable)?
    else {
        return Ok(None);
    };
    if get::<&str>(&row, "source_kind")? != "repository" {
        return Err(Error::Store(
            "Invalid Workdir registry source for repository removal".into(),
        ));
    }
    Ok(Some(WorkdirRegistryRecord {
        workspace_id: get(&row, "workspace_id")?,
        workdir_id: get(&row, "workdir_id")?,
        display_name: get(&row, "display_name")?,
        source: WorkdirRegistrySource::Repository {
            runtime_id: get(&row, "runtime_id")?,
            repository_id: get(&row, "repository_id")?,
        },
        creation_selector: get(&row, "creation_selector")?,
        creation_ref: get(&row, "creation_ref")?,
        creation_tree: get(&row, "creation_tree")?,
        current_selector: get(&row, "current_selector")?,
        current_ref: get(&row, "current_ref")?,
        current_tree: get(&row, "current_tree")?,
        observed_at_epoch_seconds: get::<Option<i64>>(&row, "observed_at_epoch_seconds")?
            .map(|value| value as u64),
        materialization_status: get(&row, "materialization_status")?,
        cleanliness: get(&row, "cleanliness")?,
        created_at: get(&row, "created_at")?,
        updated_at: get(&row, "updated_at")?,
    }))
}

async fn load_operation(
    tx: &Transaction<'_>,
    workspace: &str,
    operation_id: &str,
) -> Result<Option<WorkdirRemovalOperation>> {
    load_operation_row(tx, workspace, operation_id)
        .await?
        .as_ref()
        .map(read_operation)
        .transpose()
}

async fn load_operation_row(
    tx: &Transaction<'_>,
    workspace: &str,
    operation_id: &str,
) -> Result<Option<Row>> {
    tx.query_opt(
        &format!(
            "SELECT {COLUMNS}, operation_origin FROM workdir_removal_operations
                  WHERE workspace_id=$1 AND operation_id=$2"
        ),
        &[&workspace, &operation_id],
    )
    .await
    .map_err(unavailable)
}

async fn require_operation(
    tx: &Transaction<'_>,
    workspace: &str,
    operation_id: &str,
    fingerprint: &str,
) -> Result<(WorkdirRemovalOperation, bool)> {
    let row = load_operation_row(tx, workspace, operation_id)
        .await?
        .ok_or_else(|| {
            Error::InvalidInput(format!(
                "Unknown Workdir removal operation `{operation_id}`"
            ))
        })?;
    let operation = read_operation(&row)?;
    if operation.request_fingerprint != fingerprint {
        return Err(Error::WorkdirAttachmentConflict(format!(
            "Workdir removal operation `{operation_id}` fingerprint mismatch"
        )));
    }
    let is_native = get::<&str>(&row, "operation_origin")? == "postgres";
    Ok((operation, is_native))
}

async fn locked_operation(
    tx: &Transaction<'_>,
    workspace: &str,
    operation_id: &str,
    fingerprint: &str,
) -> Result<(WorkdirRemovalOperation, bool)> {
    // Derive the lock from immutable persisted intent, not the caller's copy.
    // The first read is only for routing; only the post-lock observation can
    // authorize a CAS. Operations are never recycled or rewritten to new intent.
    let (observed, _) = require_operation(tx, workspace, operation_id, fingerprint).await?;
    lock_workdir(tx, workspace, &observed.working_directory_id).await?;
    require_operation(tx, workspace, operation_id, fingerprint).await
}

async fn require_account_removal_attempt(
    tx: &Transaction<'_>,
    account: &str,
    operation: &WorkdirRemovalOperation,
) -> Result<()> {
    let workspace = operation.workspace_id.as_str();
    let operation_id = operation.operation_id.as_str();
    // Use the persisted Workdir to take the resource lock before checking
    // current membership. Audit actor and attempt ownership are not membership.
    let (current, is_native) =
        locked_operation(tx, workspace, operation_id, &operation.request_fingerprint).await?;
    require_access(tx, workspace, account).await?;
    require_native_origin(is_native, operation_id)?;
    if current.state != WorkdirRemovalOperationState::Pending
        || current.attempt_id.is_none()
        || current.attempt_owner.is_none()
        || &current != operation
    {
        return Err(attempt_changed(operation_id));
    }
    let workdir = current.working_directory_id.as_str();
    let record = load_repository_workdir(tx, workspace, workdir)
        .await?
        .ok_or_else(|| unknown_workdir(workdir))?;
    require_operation_materialization(&current, &record)?;
    require_repository(tx, workspace, &current.repository_id).await
}

fn check_replay(
    intent: &WorkdirRemovalIntent,
    existing: WorkdirRemovalOperation,
) -> Result<WorkdirRemovalOperation> {
    if existing.request_fingerprint != intent.request_fingerprint
        || existing.working_directory_id != intent.working_directory_id
        || existing.runtime_id != intent.runtime_id
        || existing.repository_id != intent.repository_id
        || existing.materialization_fingerprint != intent.materialization_fingerprint
        || existing.source_actor != intent.source_actor
        || existing.reason != intent.reason
    {
        return Err(Error::WorkdirAttachmentConflict(format!(
            "Workdir removal operation `{}` was reused with different intent",
            intent.operation_id
        )));
    }
    Ok(existing)
}

fn owner_columns(owner: Option<WorkdirRemovalAttemptOwner>) -> Result<(Option<i64>, Option<i64>)> {
    match owner {
        None => Ok((None, None)),
        Some(owner) => Ok((
            Some(i64::from(owner.process_id)),
            Some(i64::try_from(owner.process_start_marker).map_err(|_| {
                Error::InvalidInput("process start marker is out of PostgreSQL BIGINT range".into())
            })?),
        )),
    }
}

fn read_operation(row: &Row) -> Result<WorkdirRemovalOperation> {
    let state = match get::<&str>(row, "state")? {
        "pending" => WorkdirRemovalOperationState::Pending,
        "failed" => WorkdirRemovalOperationState::Failed,
        "completed" => WorkdirRemovalOperationState::Completed,
        _ => return Err(Error::Store("Invalid Workdir removal state".into())),
    };
    let disposition = match get::<Option<&str>>(row, "disposition")? {
        None => None,
        Some("removed") => Some(WorkdirRemovalDisposition::Removed),
        Some("retained") => Some(WorkdirRemovalDisposition::Retained),
        Some("attention_required") => Some(WorkdirRemovalDisposition::AttentionRequired),
        Some(_) => return Err(Error::Store("Invalid Workdir removal disposition".into())),
    };
    let attempt_owner = match (
        get::<Option<i64>>(row, "attempt_owner_pid")?,
        get::<Option<i64>>(row, "attempt_owner_start_marker")?,
    ) {
        (None, None) => None,
        (Some(pid), Some(start)) => Some(WorkdirRemovalAttemptOwner {
            process_id: pid
                .try_into()
                .map_err(|_| Error::Store("Invalid Workdir removal PID".into()))?,
            process_start_marker: start
                .try_into()
                .map_err(|_| Error::Store("Invalid Workdir removal process start marker".into()))?,
        }),
        _ => {
            return Err(Error::Store(
                "Incomplete Workdir removal attempt owner".into(),
            ));
        }
    };
    Ok(WorkdirRemovalOperation {
        operation_id: get(row, "operation_id")?,
        request_fingerprint: get(row, "request_fingerprint")?,
        workspace_id: get(row, "workspace_id")?,
        working_directory_id: get(row, "workdir_id")?,
        runtime_id: get(row, "runtime_id")?,
        repository_id: get(row, "repository_id")?,
        materialization_fingerprint: get(row, "materialization_fingerprint")?,
        source_actor: get(row, "source_actor")?,
        reason: get(row, "reason")?,
        state,
        attempt_id: get(row, "attempt_id")?,
        retryable: get(row, "retryable")?,
        disposition,
        failure_category: get(row, "failure_category")?,
        attempt_owner,
        created_at: get(row, "created_at")?,
        updated_at: get(row, "updated_at")?,
        completed_at: get(row, "completed_at")?,
    })
}

fn get<'a, T: FromSql<'a>>(row: &'a Row, column: &str) -> Result<T> {
    row.try_get(column).map_err(unavailable)
}

fn unknown_workdir(workdir: &str) -> Error {
    Error::InvalidInput(format!("Unknown Workdir `{workdir}`"))
}

fn require_native_origin(is_native: bool, operation_id: &str) -> Result<()> {
    if !is_native {
        return Err(Error::WorkdirAttachmentConflict(format!(
            "Workdir removal operation `{operation_id}` is not a native PostgreSQL operation"
        )));
    }
    Ok(())
}

fn attempt_changed(operation_id: &str) -> Error {
    Error::WorkdirAttachmentConflict(format!(
        "Workdir removal operation `{operation_id}` execution attempt changed"
    ))
}

fn orphan_proof_changed(operation_id: &str) -> Error {
    Error::WorkdirAttachmentConflict(format!(
        "Workdir removal operation `{operation_id}` changed after orphan proof"
    ))
}

#[cfg(test)]
#[path = "pg_fixture.rs"]
mod pg_fixture;

#[cfg(test)]
mod tests {
    use tokio_postgres::{NoTls, config::Host};

    use super::*;
    use workdir::WorkdirSessionCapabilities;
    use worker_runtime::identity::RuntimeWorkerRef;

    use crate::store::WorkerWorkdirLinkRecord;
    use crate::workdir_removal::workdir_materialization_fingerprint;
    use crate::worker_source::runtime_request::{CatalogEndpoint, OpenCatalog};

    #[tokio::test]
    #[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
    async fn legacy_managed_unknown_is_not_a_workdir_removal_fence() {
        use super::super::{binding::read_binding, workdir_links};

        let mut fixture = pg_fixture::PgFixture::start().await;
        let config = fixture.config();
        let [Host::Unix(socket_dir)] = config.get_hosts() else {
            panic!("fixture requires a private socket");
        };
        let catalog = PostgresCatalog::open(
            CatalogEndpoint {
                socket_dir,
                port: config.get_ports()[0],
                database: config.get_dbname().unwrap(),
                user: config.get_user().unwrap(),
                catalog_id: uuid::Uuid::from_u128(1),
            },
            OpenCatalog::InitializeEmpty,
        )
        .await
        .unwrap();
        let (db, connection) = config.connect(NoTls).await.unwrap();
        let driver = tokio::spawn(connection);
        // Seed the row shape left by SQLite import, not a new managed mutation.
        let unknown = r#"{"state":"unknown","reason":"response lost"}"#;
        db.batch_execute(r#"
            SET search_path TO yoi_catalog;
            INSERT INTO accounts VALUES ('owner','user','owner','Owner','t0','t0');
            INSERT INTO workspaces VALUES ('workspace','Fixture','active','t0','t0','owner');
            INSERT INTO worker_registry (workspace_id,runtime_id,worker_id,display_name,
                retention_state,created_at,updated_at)
                VALUES ('workspace','runtime','worker','Worker','normal','t0','t0');
            INSERT INTO workspace_runtime_bindings VALUES
                ('workspace','runtime','Runtime','http://127.0.0.1:1','pk','fp','binding',
                 'workspace_identity','t0','t0',NULL);
            INSERT INTO repositories (workspace_id,repository_id,repository_key,kind,uri,
                created_at,updated_at,source_kind,source_uri,source_fingerprint)
                VALUES ('workspace','repo','repo','git','https://example.invalid/repo','t0','t0',
                        'https','https://example.invalid/repo','repo-fingerprint');
            INSERT INTO workdir_registry (workspace_id,workdir_id,source_kind,runtime_id,
                repository_id,materialization_status,cleanliness,created_at,updated_at)
                VALUES ('workspace','workdir','repository','runtime','repo','present','clean','t0','t0');
        "#).await.unwrap();
        db.execute(r#"INSERT INTO managed_worker_workdir_operations VALUES
            ('workspace','old-change','account:owner',
             '{"operation_id":"old-change","target":{"runtime_id":"runtime","worker_id":"worker"},"alias":"main","expected_connection":null,"desired":{"working_directory_id":"workdir","capabilities":"read_only"}}',
             '{"request_id":"child","expected_generation":"g0","logical_workdir_attachments":[{"alias":"main","working_directory_id":"workdir","capabilities":"read_only"}]}', $1)"#,
            &[&unknown],
        ).await.unwrap();
        let binding = read_binding(
            db.query_one("SELECT * FROM workspace_runtime_bindings", &[])
                .await
                .unwrap(),
        )
        .unwrap();
        let record = catalog
            .pool()
            .transact(async |tx| load_repository_workdir(tx, "workspace", "workdir").await)
            .await
            .unwrap()
            .unwrap();
        let intent = WorkdirRemovalIntent {
            workspace_id: "workspace".into(),
            working_directory_id: "workdir".into(),
            operation_id: "remove".into(),
            request_fingerprint: "remove-fingerprint".into(),
            runtime_id: "runtime".into(),
            repository_id: "repo".into(),
            materialization_fingerprint: workdir_materialization_fingerprint(&record),
            source_actor: "owner".into(),
            reason: "fixture cleanup".into(),
        };
        let link = WorkerWorkdirLinkRecord {
            workspace_id: "workspace".into(),
            worker: RuntimeWorkerRef::new("runtime", "worker"),
            workdir_id: "workdir".into(),
            alias: "main".into(),
            capabilities: WorkdirSessionCapabilities::READ_ONLY,
            linked_at: "t0".into(),
            unlinked_at: None,
            connection_id: String::new(),
        };
        catalog
            .pool()
            .transact(async |tx| {
                let current = workdir_links::attach_worker_workdir_on(tx, &link).await?;
                assert!(matches!(
                    workdir_links::detach_worker_workdir_connection_on(
                        tx,
                        "workspace",
                        &link.worker,
                        "main",
                        "stale",
                        "t1",
                    )
                    .await,
                    Err(Error::WorkdirAttachmentConflict(_))
                ));
                workdir_links::detach_worker_workdir_connection_on(
                    tx,
                    "workspace",
                    &link.worker,
                    "main",
                    &current.connection_id,
                    "t1",
                )
                .await?;
                Ok(())
            })
            .await
            .unwrap();
        catalog
            .pool()
            .transact(async |tx| {
                workdir_links::reserve_worker_workdir_attachment_on(
                    tx,
                    "workspace",
                    "workdir",
                    "current",
                    "t1",
                )
                .await?;
                workdir_links::release_worker_workdir_attachment_reservation_on(
                    tx,
                    "workspace",
                    "workdir",
                    "stale",
                )
                .await
            })
            .await
            .unwrap();
        assert!(matches!(
            catalog
                .reserve_workdir_removal_operation("owner", &binding, &intent)
                .await
                .unwrap(),
            WorkdirRemovalReservation::Inserted(_)
        ));
        let attempt = catalog
            .begin_workdir_removal_attempt(
                "owner",
                "workspace",
                "remove",
                "remove-fingerprint",
                WorkdirRemovalAttemptOwner {
                    process_id: 1,
                    process_start_marker: 1,
                },
            )
            .await
            .unwrap();
        let guards = catalog
            .workdir_removal_guards("owner", &attempt)
            .await
            .unwrap();
        assert_eq!(guards.len(), 1);
        assert_eq!(guards[0].category, "pending_attachment");
        assert!(matches!(
            catalog.commit_workdir_removal_removed(&attempt).await,
            Err(Error::WorkdirAttachmentConflict(_))
        ));
        catalog
            .pool()
            .transact(async |tx| {
                workdir_links::release_worker_workdir_attachment_reservation_on(
                    tx,
                    "workspace",
                    "workdir",
                    "current",
                )
                .await
            })
            .await
            .unwrap();
        assert!(
            catalog
                .workdir_removal_guards("owner", &attempt)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(matches!(
            catalog
                .pool()
                .transact(async |tx| {
                    workdir_links::reserve_worker_workdir_attachment_on(
                        tx,
                        "workspace",
                        "workdir",
                        "late",
                        "t2",
                    )
                    .await
                })
                .await,
            Err(Error::WorkdirAttachmentConflict(_))
        ));
        // The test models the caller supplying provider-absence evidence here.
        let removed = catalog
            .commit_workdir_removal_removed(&attempt)
            .await
            .unwrap();
        assert_eq!(
            removed.disposition,
            Some(WorkdirRemovalDisposition::Removed)
        );
        let row = db.query_one("SELECT state_json,
            EXISTS(SELECT 1 FROM workdir_registry WHERE workspace_id='workspace' AND workdir_id='workdir')
            FROM managed_worker_workdir_operations WHERE operation_id='old-change'", &[]).await.unwrap();
        assert_eq!(row.get::<_, String>(0), unknown);
        assert!(!row.get::<_, bool>(1));
        drop(catalog);
        drop(db);
        driver.abort();
        fixture.stop();
    }
}
