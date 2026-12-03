//! Records one Repository-backed Workdir removal request and its result.
//!
//! Caller-generated request identities distinguish an exact resend from a new explicit request;
//! reason text is audit input, never a replay key. Failed and completed records are terminal,
//! including legacy failed records marked retryable. Retryability only advises a new explicit
//! request after resolving its cause; it is not continuing authority to delete.
//!
//! Only one unresolved request per Workdir is allowed. Attempts are claimed transactionally and
//! fenced by process/start marker and attempt identity. Recovery observes uncertain external
//! effects but never reissues deletion. Confirmed absence and the matching materialization permit
//! registry removal and the saved result to commit together. Unconfirmed effects remain pending.
//! External Workdirs follow grant revocation, not this operation.

use chrono::Utc;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::store::{WorkdirRegistryRecord, WorkdirRegistrySource};
use crate::{Error, Result, SqliteWorkspaceStore};

const MAX_REASON_BYTES: usize = 500;
const MAX_ACTOR_BYTES: usize = 200;
const MAX_FAILURE_CATEGORY_BYTES: usize = 128;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorkdirRemovalOperationState {
    Pending,
    Failed,
    Completed,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorkdirRemovalDisposition {
    Removed,
    Retained,
    AttentionRequired,
}

impl WorkdirRemovalDisposition {
    fn as_str(self) -> &'static str {
        match self {
            Self::Removed => "removed",
            Self::Retained => "retained",
            Self::AttentionRequired => "attention_required",
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkdirRemovalAttemptOwner {
    pub process_id: u32,
    pub process_start_marker: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkdirRemovalIntent {
    pub operation_id: String,
    pub request_fingerprint: String,
    pub workspace_id: String,
    pub working_directory_id: String,
    pub runtime_id: String,
    pub repository_id: String,
    pub materialization_fingerprint: String,
    pub source_actor: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkdirRemovalOperation {
    pub operation_id: String,
    pub request_fingerprint: String,
    pub workspace_id: String,
    pub working_directory_id: String,
    pub runtime_id: String,
    pub repository_id: String,
    pub materialization_fingerprint: String,
    pub source_actor: String,
    pub reason: String,
    pub state: WorkdirRemovalOperationState,
    pub attempt_id: Option<String>,
    pub retryable: bool,
    pub disposition: Option<WorkdirRemovalDisposition>,
    pub failure_category: Option<String>,
    pub attempt_owner: Option<WorkdirRemovalAttemptOwner>,
    pub created_at: String,
    pub updated_at: String,
    pub completed_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkdirRemovalGuard {
    pub category: &'static str,
    pub detail: &'static str,
}

pub fn workdir_materialization_fingerprint(record: &WorkdirRegistryRecord) -> String {
    let bytes = serde_json::to_vec(&serde_json::json!([
        record.workspace_id,
        record.workdir_id,
        record.source,
        record.creation_selector,
        record.creation_ref,
        record.creation_tree,
    ]))
    .expect("Workdir materialization identity is serializable");
    hex_sha256(&bytes)
}

pub fn workdir_removal_request_id(
    workspace_id: &str,
    source_actor: &str,
    request_id: &str,
) -> Result<String> {
    validate_bounded("operation id", request_id, 256)?;
    let bytes = serde_json::to_vec(&(workspace_id, source_actor, request_id))
        .map_err(|error| Error::Store(error.to_string()))?;
    Ok(format!("wdr_{}", &hex_sha256(&bytes)[..32]))
}

pub fn workdir_removal_intent(
    record: &WorkdirRegistryRecord,
    source_actor: &str,
    reason: &str,
    request_id: &str,
) -> Result<WorkdirRemovalIntent> {
    validate_bounded("source actor", source_actor, MAX_ACTOR_BYTES)?;
    validate_bounded("reason", reason, MAX_REASON_BYTES)?;
    let materialization_fingerprint = workdir_materialization_fingerprint(record);
    let fingerprint_bytes = serde_json::to_vec(&serde_json::json!([
        record.workspace_id,
        record.workdir_id,
        record.source,
        materialization_fingerprint,
        source_actor,
        reason,
    ]))
    .map_err(|error| Error::Store(format!("Workdir removal fingerprint failed: {error}")))?;
    let request_fingerprint = hex_sha256(&fingerprint_bytes);
    let WorkdirRegistrySource::Repository {
        runtime_id,
        repository_id,
    } = &record.source
    else {
        return Err(Error::InvalidInput(
            "External Workdirs must be revoked through their grant authority".to_string(),
        ));
    };
    Ok(WorkdirRemovalIntent {
        operation_id: workdir_removal_request_id(&record.workspace_id, source_actor, request_id)?,
        request_fingerprint,
        workspace_id: record.workspace_id.clone(),
        working_directory_id: record.workdir_id.clone(),
        runtime_id: runtime_id.clone(),
        repository_id: repository_id.clone(),
        materialization_fingerprint,
        source_actor: source_actor.to_string(),
        reason: reason.to_string(),
    })
}

impl SqliteWorkspaceStore {
    pub fn reserve_workdir_removal_operation(
        &self,
        intent: &WorkdirRemovalIntent,
    ) -> Result<WorkdirRemovalOperation> {
        validate_intent(intent)?;
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if let Some(existing) = load_operation(&tx, &intent.workspace_id, &intent.operation_id)? {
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
                tx.commit()?;
                return Ok(existing);
            }
            crate::store::managed_workdirs::require_managed_workdir_admission_on(
                &tx,
                &intent.workspace_id,
                None,
                &[intent.working_directory_id.as_str()],
                None,
            )?;
            let pending_operation: Option<String> = tx
                .query_row(
                    "SELECT operation_id FROM workdir_removal_operations WHERE workspace_id=?1 AND workdir_id=?2 AND state='pending' LIMIT 1",
                    params![intent.workspace_id, intent.working_directory_id],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(pending_operation) = pending_operation {
                return Err(Error::WorkdirAttachmentConflict(format!(
                    "Workdir removal operation `{pending_operation}` is already pending"
                )));
            }
            let current = load_workdir_record(&tx, &intent.workspace_id, &intent.working_directory_id)?
                .ok_or_else(|| Error::InvalidInput(format!(
                    "Unknown Workdir `{}`",
                    intent.working_directory_id
                )))?;
            require_matching_materialization(intent, &current)?;
            let repository_exists: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM repositories WHERE workspace_id=?1 AND repository_id=?2)",
                params![intent.workspace_id, intent.repository_id],
                |row| row.get(0),
            )?;
            if !repository_exists {
                return Err(Error::RegistryInconsistency(
                    "Workdir Repository authority is missing".to_string(),
                ));
            }
            let now = Utc::now().to_rfc3339();
            tx.execute(
                r#"INSERT INTO workdir_removal_operations (
                    workspace_id, operation_id, request_fingerprint, workdir_id, runtime_id,
                    repository_id, materialization_fingerprint, source_actor, reason, state,
                    attempt_id, retryable, disposition, failure_category,
                    created_at, updated_at, completed_at
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'pending', NULL, 1, NULL, NULL, ?10, ?10, NULL)"#,
                params![
                    intent.workspace_id,
                    intent.operation_id,
                    intent.request_fingerprint,
                    intent.working_directory_id,
                    intent.runtime_id,
                    intent.repository_id,
                    intent.materialization_fingerprint,
                    intent.source_actor,
                    intent.reason,
                    now,
                ],
            )?;
            let operation = load_operation(&tx, &intent.workspace_id, &intent.operation_id)?
                .ok_or_else(|| Error::Store("reserved Workdir removal operation is missing".to_string()))?;
            tx.commit()?;
            Ok(operation)
        })
    }

    pub fn begin_workdir_removal_attempt(
        &self,
        workspace_id: &str,
        operation_id: &str,
        request_fingerprint: &str,
        owner: WorkdirRemovalAttemptOwner,
    ) -> Result<WorkdirRemovalOperation> {
        self.begin_workdir_removal_attempt_inner(
            workspace_id,
            operation_id,
            request_fingerprint,
            owner,
            None,
        )
    }

    pub fn reclaim_workdir_removal_attempt_for_recovery(
        &self,
        workspace_id: &str,
        operation_id: &str,
        request_fingerprint: &str,
        owner: WorkdirRemovalAttemptOwner,
        expected_prior_owner: Option<WorkdirRemovalAttemptOwner>,
        expected_attempt_id: Option<&str>,
    ) -> Result<WorkdirRemovalOperation> {
        self.begin_workdir_removal_attempt_inner(
            workspace_id,
            operation_id,
            request_fingerprint,
            owner,
            Some((expected_prior_owner, expected_attempt_id)),
        )
    }

    fn begin_workdir_removal_attempt_inner(
        &self,
        workspace_id: &str,
        operation_id: &str,
        request_fingerprint: &str,
        owner: WorkdirRemovalAttemptOwner,
        recovery_expected: Option<(Option<WorkdirRemovalAttemptOwner>, Option<&str>)>,
    ) -> Result<WorkdirRemovalOperation> {
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let operation =
                require_operation(&tx, workspace_id, operation_id, request_fingerprint)?;
            if operation.state != WorkdirRemovalOperationState::Pending {
                tx.commit()?;
                return Ok(operation);
            }
            if let Some((expected_owner, expected_attempt_id)) = recovery_expected {
                if operation.state != WorkdirRemovalOperationState::Pending
                    || operation.attempt_owner != expected_owner
                    || operation.attempt_id.as_deref() != expected_attempt_id
                {
                    return Err(Error::WorkdirAttachmentConflict(format!(
                        "Workdir removal operation `{operation_id}` changed after orphan proof"
                    )));
                }
            } else if operation.state == WorkdirRemovalOperationState::Pending
                && operation.attempt_id.is_some()
            {
                return Err(Error::WorkdirAttachmentConflict(format!(
                    "Workdir removal operation `{operation_id}` already has an active attempt"
                )));
            }
            crate::store::managed_workdirs::require_managed_workdir_admission_on(
                &tx,
                workspace_id,
                None,
                &[operation.working_directory_id.as_str()],
                None,
            )?;
            let now = Utc::now().to_rfc3339();
            tx.execute(
                "UPDATE workdir_removal_operations SET state='pending', attempt_id=?7, retryable=1, failure_category=NULL, disposition=NULL, attempt_owner_pid=?1, attempt_owner_start_marker=?2, updated_at=?3, completed_at=NULL WHERE workspace_id=?4 AND operation_id=?5 AND request_fingerprint=?6",
                params![
                    owner.process_id,
                    i64::try_from(owner.process_start_marker).map_err(|_| {
                        Error::InvalidInput(
                            "process start marker is out of SQLite range".to_string(),
                        )
                    })?,
                    now,
                    workspace_id,
                    operation_id,
                    request_fingerprint,
                    uuid::Uuid::now_v7().to_string(),
                ],
            )?;
            let operation =
                require_operation(&tx, workspace_id, operation_id, request_fingerprint)?;
            tx.commit()?;
            Ok(operation)
        })
    }

    pub fn workdir_removal_guards(
        &self,
        operation: &WorkdirRemovalOperation,
    ) -> Result<Vec<WorkdirRemovalGuard>> {
        self.with_conn(|conn| {
            let current = load_workdir_record(
                conn,
                &operation.workspace_id,
                &operation.working_directory_id,
            )?
            .ok_or_else(|| Error::InvalidInput(format!(
                "Unknown Workdir `{}`",
                operation.working_directory_id
            )))?;
            require_operation_materialization(operation, &current)?;
            let repository_exists: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM repositories WHERE workspace_id=?1 AND repository_id=?2)",
                params![operation.workspace_id, operation.repository_id],
                |row| row.get(0),
            )?;
            if !repository_exists {
                return Err(Error::RegistryInconsistency(
                    "Workdir Repository authority is missing".to_string(),
                ));
            }
            let active_attachment: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM worker_workdir_links WHERE workspace_id=?1 AND workdir_id=?2 AND unlinked_at IS NULL)",
                params![operation.workspace_id, operation.working_directory_id],
                |row| row.get(0),
            )?;
            let pending_attachment: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM worker_workdir_attachment_reservations WHERE workspace_id=?1 AND workdir_id=?2)",
                params![operation.workspace_id, operation.working_directory_id],
                |row| row.get(0),
            )?;
            let unfinished_work: bool = conn.query_row(
                r#"SELECT EXISTS(
                    SELECT 1 FROM worker_workdir_links AS link
                    JOIN ticket_active_worker_assignments AS current
                      ON current.workspace_id=link.workspace_id
                    JOIN ticket_worker_assignments AS assignment
                      ON assignment.workspace_id=current.workspace_id
                     AND assignment.ticket_id=current.ticket_id
                     AND assignment.role=current.role
                     AND assignment.assignment_id=current.assignment_id
                     AND assignment.runtime_id=link.runtime_id
                     AND assignment.worker_id=link.worker_id
                    WHERE link.workspace_id=?1 AND link.workdir_id=?2 AND link.unlinked_at IS NULL
                )"#,
                params![operation.workspace_id, operation.working_directory_id],
                |row| row.get(0),
            )?;
            let retention_hold: bool = conn.query_row(
                r#"SELECT EXISTS(
                    SELECT 1 FROM worker_workdir_links AS link
                    JOIN worker_registry AS worker
                      ON worker.workspace_id=link.workspace_id
                     AND worker.runtime_id=link.runtime_id
                     AND worker.worker_id=link.worker_id
                    WHERE link.workspace_id=?1 AND link.workdir_id=?2
                      AND link.unlinked_at IS NULL AND worker.retention_state='pinned'
                )"#,
                params![operation.workspace_id, operation.working_directory_id],
                |row| row.get(0),
            )?;
            let pending_materialization: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM workdir_create_operations WHERE workspace_id=?1 AND working_directory_id=?2 AND state='pending')",
                params![operation.workspace_id, operation.working_directory_id],
                |row| row.get(0),
            )?;
            let mut guards = Vec::new();
            if active_attachment {
                guards.push(WorkdirRemovalGuard {
                    category: "active_attachment",
                    detail: "Workdir has an active Worker attachment",
                });
            }
            if pending_attachment {
                guards.push(WorkdirRemovalGuard {
                    category: "pending_attachment",
                    detail: "Workdir has a pending Worker attachment reservation",
                });
            }
            if unfinished_work {
                guards.push(WorkdirRemovalGuard {
                    category: "unfinished_work",
                    detail: "Workdir is bound to a Worker with unfinished Ticket work",
                });
            }
            if retention_hold {
                guards.push(WorkdirRemovalGuard {
                    category: "retention_hold",
                    detail: "Workdir is bound to a retained Worker",
                });
            }
            if pending_materialization {
                guards.push(WorkdirRemovalGuard {
                    category: "materialization_pending",
                    detail: "Workdir materialization is still pending",
                });
            }
            Ok(guards)
        })
    }

    pub fn complete_workdir_removal_retained(
        &self,
        operation: &WorkdirRemovalOperation,
        disposition: WorkdirRemovalDisposition,
        category: &str,
    ) -> Result<WorkdirRemovalOperation> {
        validate_failure_category(category)?;
        if disposition == WorkdirRemovalDisposition::Removed {
            return Err(Error::InvalidInput(
                "retained completion cannot use removed disposition".to_string(),
            ));
        }
        // Retention describes this attempt's current blockers, not a permanent
        // ban. A subsequent normal request rechecks all live authority.
        self.finish_workdir_removal_operation(operation, disposition, true, Some(category), false)
    }

    pub fn fail_workdir_removal_operation(
        &self,
        operation: &WorkdirRemovalOperation,
        category: &str,
        retryable: bool,
    ) -> Result<WorkdirRemovalOperation> {
        validate_failure_category(category)?;
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let current = require_operation(
                &tx,
                &operation.workspace_id,
                &operation.operation_id,
                &operation.request_fingerprint,
            )?;
            if current.state != WorkdirRemovalOperationState::Pending {
                tx.commit()?;
                return Ok(current);
            }
            require_matching_attempt(operation, &current)?;
            let now = Utc::now().to_rfc3339();
            tx.execute(
                "UPDATE workdir_removal_operations SET state='failed', retryable=?1, disposition=?2, failure_category=?3, attempt_owner_pid=NULL, attempt_owner_start_marker=NULL, updated_at=?4 WHERE workspace_id=?5 AND operation_id=?6 AND request_fingerprint=?7",
                params![
                    retryable,
                    WorkdirRemovalDisposition::AttentionRequired.as_str(),
                    category,
                    now,
                    operation.workspace_id,
                    operation.operation_id,
                    operation.request_fingerprint,
                ],
            )?;
            let updated = require_operation(
                &tx,
                &operation.workspace_id,
                &operation.operation_id,
                &operation.request_fingerprint,
            )?;
            tx.commit()?;
            Ok(updated)
        })
    }

    /// Keep an uncertain external outcome for observation, not automatic re-execution.
    pub fn record_workdir_removal_unknown(
        &self,
        operation: &WorkdirRemovalOperation,
    ) -> Result<WorkdirRemovalOperation> {
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let current = require_operation(
                &tx,
                &operation.workspace_id,
                &operation.operation_id,
                &operation.request_fingerprint,
            )?;
            if current.state != WorkdirRemovalOperationState::Pending {
                tx.commit()?;
                return Ok(current);
            }
            require_matching_attempt(operation, &current)?;
            tx.execute(
                "UPDATE workdir_removal_operations SET retryable=0, disposition='attention_required', failure_category='provider_cleanup_outcome_unknown', attempt_owner_pid=NULL, attempt_owner_start_marker=NULL, updated_at=?1 WHERE workspace_id=?2 AND operation_id=?3",
                params![Utc::now().to_rfc3339(), operation.workspace_id, operation.operation_id],
            )?;
            let updated = require_operation(
                &tx,
                &operation.workspace_id,
                &operation.operation_id,
                &operation.request_fingerprint,
            )?;
            tx.commit()?;
            Ok(updated)
        })
    }

    pub fn commit_workdir_removal_removed(
        &self,
        operation: &WorkdirRemovalOperation,
    ) -> Result<WorkdirRemovalOperation> {
        self.finish_workdir_removal_operation(
            operation,
            WorkdirRemovalDisposition::Removed,
            false,
            None,
            true,
        )
    }

    fn finish_workdir_removal_operation(
        &self,
        operation: &WorkdirRemovalOperation,
        disposition: WorkdirRemovalDisposition,
        retryable: bool,
        category: Option<&str>,
        delete_registry: bool,
    ) -> Result<WorkdirRemovalOperation> {
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let current = require_operation(
                &tx,
                &operation.workspace_id,
                &operation.operation_id,
                &operation.request_fingerprint,
            )?;
            if current.state != WorkdirRemovalOperationState::Pending {
                tx.commit()?;
                return Ok(current);
            }
            require_matching_attempt(operation, &current)?;
            if delete_registry {
                crate::store::managed_workdirs::require_managed_workdir_admission_on(
                    &tx,
                    &operation.workspace_id,
                    None,
                    &[operation.working_directory_id.as_str()],
                    None,
                )?;
                let registry = load_workdir_record(
                    &tx,
                    &operation.workspace_id,
                    &operation.working_directory_id,
                )?;
                if let Some(registry) = registry {
                    require_operation_materialization(operation, &registry)?;
                    require_no_removal_blockers(
                        &tx,
                        &operation.workspace_id,
                        &operation.working_directory_id,
                    )?;
                    tx.execute(
                        "DELETE FROM workdir_registry WHERE workspace_id=?1 AND workdir_id=?2",
                        params![operation.workspace_id, operation.working_directory_id],
                    )?;
                } else {
                    let removed: bool = tx.query_row(
                        "SELECT EXISTS(SELECT 1 FROM workdir_removal_operations WHERE workspace_id=?1 AND workdir_id=?2 AND materialization_fingerprint=?3 AND state='completed' AND disposition='removed')",
                        params![operation.workspace_id, operation.working_directory_id, operation.materialization_fingerprint],
                        |row| row.get(0),
                    )?;
                    if !removed {
                        return Err(Error::RegistryInconsistency(
                            "Workdir registry disappeared without confirmed removal".to_string(),
                        ));
                    }
                }
            }
            let now = Utc::now().to_rfc3339();
            tx.execute(
                "UPDATE workdir_removal_operations SET state='completed', retryable=?1, disposition=?2, failure_category=?3, attempt_owner_pid=NULL, attempt_owner_start_marker=NULL, updated_at=?4, completed_at=?4 WHERE workspace_id=?5 AND operation_id=?6 AND request_fingerprint=?7",
                params![
                    retryable,
                    disposition.as_str(),
                    category,
                    now,
                    operation.workspace_id,
                    operation.operation_id,
                    operation.request_fingerprint,
                ],
            )?;
            let updated = require_operation(
                &tx,
                &operation.workspace_id,
                &operation.operation_id,
                &operation.request_fingerprint,
            )?;
            tx.commit()?;
            Ok(updated)
        })
    }

    pub fn completed_workdir_removal(
        &self,
        workspace_id: &str,
        working_directory_id: &str,
    ) -> Result<Option<WorkdirRemovalOperation>> {
        self.with_conn(|conn| {
            conn.query_row(
                &format!(
                    "{} WHERE workspace_id=?1 AND workdir_id=?2 AND state='completed' AND disposition='removed' ORDER BY completed_at DESC, operation_id DESC LIMIT 1",
                    operation_select_sql()
                ),
                params![workspace_id, working_directory_id],
                read_operation,
            )
            .optional()
            .map_err(Error::from)
        })
    }

    pub fn recoverable_workdir_removal_operations(
        &self,
        workspace_id: &str,
        limit: usize,
    ) -> Result<Vec<WorkdirRemovalOperation>> {
        self.with_conn(|conn| {
            let mut statement = conn.prepare(
                &format!(
                    "{} WHERE workspace_id=?1 AND state='pending' ORDER BY updated_at ASC, operation_id ASC LIMIT ?2",
                    operation_select_sql()
                ),
            )?;
            let rows = statement.query_map(params![workspace_id, limit as i64], read_operation)?;
            rows.collect::<std::result::Result<Vec<_>, _>>()
                .map_err(Error::from)
        })
    }

    pub fn get_workdir_removal_operation(
        &self,
        workspace_id: &str,
        operation_id: &str,
    ) -> Result<Option<WorkdirRemovalOperation>> {
        self.with_conn(|conn| load_operation(conn, workspace_id, operation_id))
    }
}

fn require_matching_attempt(
    expected: &WorkdirRemovalOperation,
    current: &WorkdirRemovalOperation,
) -> Result<()> {
    if current.state != WorkdirRemovalOperationState::Pending
        || expected.attempt_id != current.attempt_id
        || expected.attempt_owner != current.attempt_owner
    {
        return Err(Error::WorkdirAttachmentConflict(format!(
            "Workdir removal operation `{}` execution attempt changed",
            expected.operation_id
        )));
    }
    Ok(())
}

fn require_no_removal_blockers(
    conn: &Connection,
    workspace_id: &str,
    workdir_id: &str,
) -> Result<()> {
    let blocked: bool = conn.query_row(
        r#"SELECT EXISTS(
            SELECT 1 FROM worker_workdir_links
             WHERE workspace_id=?1 AND workdir_id=?2 AND unlinked_at IS NULL
            UNION ALL
            SELECT 1 FROM worker_workdir_attachment_reservations
             WHERE workspace_id=?1 AND workdir_id=?2
            UNION ALL
            SELECT 1 FROM workdir_create_operations
             WHERE workspace_id=?1 AND working_directory_id=?2 AND state='pending'
        )"#,
        params![workspace_id, workdir_id],
        |row| row.get(0),
    )?;
    if blocked {
        return Err(Error::WorkdirAttachmentConflict(format!(
            "Workdir {workdir_id} acquired active attachment or materialization authority during removal"
        )));
    }
    Ok(())
}

fn validate_intent(intent: &WorkdirRemovalIntent) -> Result<()> {
    for (label, value) in [
        ("operation id", intent.operation_id.as_str()),
        ("request fingerprint", intent.request_fingerprint.as_str()),
        ("Workspace id", intent.workspace_id.as_str()),
        ("Workdir id", intent.working_directory_id.as_str()),
        ("Runtime id", intent.runtime_id.as_str()),
        ("Repository id", intent.repository_id.as_str()),
        (
            "materialization fingerprint",
            intent.materialization_fingerprint.as_str(),
        ),
    ] {
        validate_bounded(label, value, 256)?;
    }
    validate_bounded("source actor", &intent.source_actor, MAX_ACTOR_BYTES)?;
    validate_bounded("reason", &intent.reason, MAX_REASON_BYTES)
}

fn validate_bounded(label: &str, value: &str, max: usize) -> Result<()> {
    if value.trim().is_empty() || value.len() > max || value.chars().any(char::is_control) {
        return Err(Error::InvalidInput(format!(
            "{label} must be non-empty and at most {max} bytes"
        )));
    }
    Ok(())
}

fn validate_failure_category(category: &str) -> Result<()> {
    if category.is_empty()
        || category.len() > MAX_FAILURE_CATEGORY_BYTES
        || !category
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
    {
        return Err(Error::InvalidInput(
            "Workdir removal failure category is invalid".to_string(),
        ));
    }
    Ok(())
}

fn require_matching_materialization(
    intent: &WorkdirRemovalIntent,
    record: &WorkdirRegistryRecord,
) -> Result<()> {
    if intent.workspace_id != record.workspace_id
        || intent.working_directory_id != record.workdir_id
        || !matches!(&record.source, WorkdirRegistrySource::Repository { runtime_id, repository_id } if runtime_id == &intent.runtime_id && repository_id == &intent.repository_id)
        || intent.materialization_fingerprint != workdir_materialization_fingerprint(record)
    {
        return Err(Error::WorkdirAttachmentConflict(
            "Workdir authority changed before removal reservation".to_string(),
        ));
    }
    Ok(())
}

fn require_operation_materialization(
    operation: &WorkdirRemovalOperation,
    record: &WorkdirRegistryRecord,
) -> Result<()> {
    if operation.workspace_id != record.workspace_id
        || operation.working_directory_id != record.workdir_id
        || !matches!(&record.source, WorkdirRegistrySource::Repository { runtime_id, repository_id } if runtime_id == &operation.runtime_id && repository_id == &operation.repository_id)
        || operation.materialization_fingerprint != workdir_materialization_fingerprint(record)
    {
        return Err(Error::WorkdirAttachmentConflict(
            "Workdir authority changed after removal reservation".to_string(),
        ));
    }
    Ok(())
}

fn load_workdir_record(
    conn: &Connection,
    workspace_id: &str,
    workdir_id: &str,
) -> Result<Option<WorkdirRegistryRecord>> {
    conn.query_row(
        r#"SELECT workspace_id, workdir_id, display_name, source_kind, runtime_id, repository_id,
                  creation_selector, creation_ref, creation_tree,
                  current_selector, current_ref, current_tree, observed_at_epoch_seconds,
                  materialization_status, cleanliness, created_at, updated_at
           FROM workdir_registry WHERE workspace_id=?1 AND workdir_id=?2"#,
        params![workspace_id, workdir_id],
        |row| {
            Ok(WorkdirRegistryRecord {
                workspace_id: row.get(0)?,
                workdir_id: row.get(1)?,
                display_name: row.get(2)?,
                source: match row.get::<_, String>(3)?.as_str() {
                    "repository" => WorkdirRegistrySource::Repository {
                        runtime_id: row.get(4)?,
                        repository_id: row.get(5)?,
                    },
                    _ => {
                        return Err(rusqlite::Error::InvalidColumnType(
                            3,
                            "source_kind".to_string(),
                            rusqlite::types::Type::Text,
                        ));
                    }
                },
                creation_selector: row.get(6)?,
                creation_ref: row.get(7)?,
                creation_tree: row.get(8)?,
                current_selector: row.get(9)?,
                current_ref: row.get(10)?,
                current_tree: row.get(11)?,
                observed_at_epoch_seconds: row.get::<_, Option<i64>>(12)?.map(|value| value as u64),
                materialization_status: row.get(13)?,
                cleanliness: row.get(14)?,
                created_at: row.get(15)?,
                updated_at: row.get(16)?,
            })
        },
    )
    .optional()
    .map_err(Error::from)
}

fn require_operation(
    conn: &Connection,
    workspace_id: &str,
    operation_id: &str,
    request_fingerprint: &str,
) -> Result<WorkdirRemovalOperation> {
    let operation = load_operation(conn, workspace_id, operation_id)?.ok_or_else(|| {
        Error::InvalidInput(format!(
            "Unknown Workdir removal operation `{operation_id}`"
        ))
    })?;
    if operation.request_fingerprint != request_fingerprint {
        return Err(Error::WorkdirAttachmentConflict(format!(
            "Workdir removal operation `{operation_id}` fingerprint mismatch"
        )));
    }
    Ok(operation)
}

fn load_operation(
    conn: &Connection,
    workspace_id: &str,
    operation_id: &str,
) -> Result<Option<WorkdirRemovalOperation>> {
    conn.query_row(
        &format!(
            "{} WHERE workspace_id=?1 AND operation_id=?2",
            operation_select_sql()
        ),
        params![workspace_id, operation_id],
        read_operation,
    )
    .optional()
    .map_err(Error::from)
}

fn operation_select_sql() -> &'static str {
    r#"SELECT operation_id, request_fingerprint, workspace_id, workdir_id, runtime_id,
              repository_id, materialization_fingerprint, source_actor, reason, state,
              attempt_id, retryable, disposition, failure_category,
              attempt_owner_pid, attempt_owner_start_marker,
              created_at, updated_at, completed_at
       FROM workdir_removal_operations"#
}

fn read_operation(row: &rusqlite::Row<'_>) -> rusqlite::Result<WorkdirRemovalOperation> {
    let state = parse_state(&row.get::<_, String>(9)?)?;
    let disposition = row
        .get::<_, Option<String>>(12)?
        .map(|value| parse_disposition(&value))
        .transpose()?;
    let attempt_id = row.get::<_, Option<String>>(10)?;
    let attempt_owner_pid = row.get::<_, Option<i64>>(14)?;
    let attempt_owner_start_marker = row.get::<_, Option<i64>>(15)?;
    let attempt_owner = match (attempt_owner_pid, attempt_owner_start_marker) {
        (None, None) => None,
        (Some(process_id), Some(process_start_marker)) => Some(WorkdirRemovalAttemptOwner {
            process_id: process_id
                .try_into()
                .map_err(|_| rusqlite::Error::IntegralValueOutOfRange(14, process_id))?,
            process_start_marker: process_start_marker
                .try_into()
                .map_err(|_| rusqlite::Error::IntegralValueOutOfRange(15, process_start_marker))?,
        }),
        _ => {
            return Err(rusqlite::Error::FromSqlConversionFailure(
                14,
                rusqlite::types::Type::Integer,
                "incomplete Workdir removal attempt owner".into(),
            ));
        }
    };
    Ok(WorkdirRemovalOperation {
        operation_id: row.get(0)?,
        request_fingerprint: row.get(1)?,
        workspace_id: row.get(2)?,
        working_directory_id: row.get(3)?,
        runtime_id: row.get(4)?,
        repository_id: row.get(5)?,
        materialization_fingerprint: row.get(6)?,
        source_actor: row.get(7)?,
        reason: row.get(8)?,
        state,
        attempt_id,
        retryable: row.get(11)?,
        disposition,
        failure_category: row.get(13)?,
        attempt_owner,
        created_at: row.get(16)?,
        updated_at: row.get(17)?,
        completed_at: row.get(18)?,
    })
}

fn parse_state(value: &str) -> rusqlite::Result<WorkdirRemovalOperationState> {
    match value {
        "pending" => Ok(WorkdirRemovalOperationState::Pending),
        "failed" => Ok(WorkdirRemovalOperationState::Failed),
        "completed" => Ok(WorkdirRemovalOperationState::Completed),
        _ => Err(invalid_enum(9, value)),
    }
}

fn parse_disposition(value: &str) -> rusqlite::Result<WorkdirRemovalDisposition> {
    match value {
        "removed" => Ok(WorkdirRemovalDisposition::Removed),
        "retained" => Ok(WorkdirRemovalDisposition::Retained),
        "attention_required" => Ok(WorkdirRemovalDisposition::AttentionRequired),
        _ => Err(invalid_enum(12, value)),
    }
}

fn invalid_enum(column: usize, value: &str) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        column,
        rusqlite::types::Type::Text,
        format!("invalid Workdir removal value `{value}`").into(),
    )
}

fn hex_sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{AccountRecord, ControlPlaneStore, RepositoryRecord, WorkspaceRecord};
    use server_api::{RepositoryObservedStatus, RepositorySource, RepositorySourceKind};

    fn attempt_owner() -> WorkdirRemovalAttemptOwner {
        WorkdirRemovalAttemptOwner {
            process_id: 100,
            process_start_marker: 200,
        }
    }

    async fn seeded_store() -> (SqliteWorkspaceStore, WorkdirRegistryRecord) {
        let store = SqliteWorkspaceStore::in_memory_fixture().unwrap();
        store
            .upsert_account(&AccountRecord {
                account_id: "account-a".to_string(),
                kind: "user".to_string(),
                handle: "owner".to_string(),
                display_name: "Owner".to_string(),
                created_at: "1".to_string(),
                updated_at: "1".to_string(),
            })
            .unwrap();
        store
            .upsert_workspace(&WorkspaceRecord {
                workspace_id: "workspace-a".to_string(),
                owner_account_id: "account-a".to_string(),
                display_name: "Workspace A".to_string(),
                state: "active".to_string(),
                created_at: "1".to_string(),
                updated_at: "1".to_string(),
            })
            .await
            .unwrap();
        store
            .upsert_repository(&RepositoryRecord {
                workspace_id: "workspace-a".to_string(),
                repository_id: "repository-a".to_string(),
                repository_key: "repository-a".to_string(),
                kind: "git".to_string(),
                provider: Some("local".to_string()),
                source: RepositorySource {
                    kind: RepositorySourceKind::LocalPath,
                    uri: "/repository-a".to_string(),
                },
                default_ref: Some("develop".to_string()),
                source_fingerprint: "source-a".to_string(),
                observed_status: RepositoryObservedStatus::Unverified,
                observed_at: None,
                created_at: "1".to_string(),
                updated_at: "1".to_string(),
            })
            .unwrap();
        let workdir = WorkdirRegistryRecord {
            workspace_id: "workspace-a".to_string(),
            workdir_id: "workdir-a".to_string(),
            display_name: None,
            source: WorkdirRegistrySource::Repository {
                runtime_id: "runtime-a".to_string(),
                repository_id: "repository-a".to_string(),
            },
            creation_selector: Some("refs/heads/develop".to_string()),
            creation_ref: Some("abc".to_string()),
            creation_tree: Some("tree-a".to_string()),
            current_selector: Some("refs/heads/work".to_string()),
            current_ref: Some("def".to_string()),
            current_tree: Some("tree-b".to_string()),
            observed_at_epoch_seconds: Some(1),
            materialization_status: "present".to_string(),
            cleanliness: "clean".to_string(),
            created_at: "1".to_string(),
            updated_at: "1".to_string(),
        };
        store.upsert_workdir_registry(&workdir).unwrap();
        (store, workdir)
    }

    #[tokio::test]
    async fn exact_replay_reuses_operation_and_conflicting_intent_fails() {
        let (store, workdir) = seeded_store().await;
        let intent = workdir_removal_intent(
            &workdir,
            "worker:W-1",
            "remove stale Workdir",
            "test-removal-request",
        )
        .unwrap();
        let first = store.reserve_workdir_removal_operation(&intent).unwrap();
        let replay = store.reserve_workdir_removal_operation(&intent).unwrap();
        assert_eq!(replay, first);

        let mut conflict = intent.clone();
        conflict.reason = "different intent".to_string();
        conflict.request_fingerprint = "f".repeat(64);
        let error = store
            .reserve_workdir_removal_operation(&conflict)
            .unwrap_err();
        assert!(matches!(error, Error::WorkdirAttachmentConflict(_)));
    }

    #[tokio::test]
    async fn failed_request_is_terminal_and_new_request_has_independent_result() {
        let (store, workdir) = seeded_store().await;
        let intent = workdir_removal_intent(
            &workdir,
            "workspace-api",
            "remove clean Workdir",
            "test-removal-request",
        )
        .unwrap();
        let reserved = store.reserve_workdir_removal_operation(&intent).unwrap();
        let first = store
            .begin_workdir_removal_attempt(
                &reserved.workspace_id,
                &reserved.operation_id,
                &reserved.request_fingerprint,
                attempt_owner(),
            )
            .unwrap();
        assert!(first.attempt_id.is_some());
        let failed = store
            .fail_workdir_removal_operation(&first, "runtime_unavailable", true)
            .unwrap();
        assert_eq!(failed.state, WorkdirRemovalOperationState::Failed);
        let retry = store
            .begin_workdir_removal_attempt(
                &failed.workspace_id,
                &failed.operation_id,
                &failed.request_fingerprint,
                attempt_owner(),
            )
            .unwrap();
        assert_eq!(retry, failed);
        assert!(
            store
                .recoverable_workdir_removal_operations("workspace-a", 100)
                .unwrap()
                .is_empty()
        );
        let next_intent = workdir_removal_intent(
            &workdir,
            "workspace-api",
            "remove clean Workdir",
            "new-request",
        )
        .unwrap();
        let next = store
            .reserve_workdir_removal_operation(&next_intent)
            .unwrap();
        let retry = store
            .begin_workdir_removal_attempt(
                &next.workspace_id,
                &next.operation_id,
                &next.request_fingerprint,
                attempt_owner(),
            )
            .unwrap();
        assert_ne!(retry.operation_id, failed.operation_id);
        let completed = store.commit_workdir_removal_removed(&retry).unwrap();
        assert_eq!(
            completed.disposition,
            Some(WorkdirRemovalDisposition::Removed)
        );
        assert!(
            store
                .get_workdir_registry("workspace-a", "workdir-a")
                .unwrap()
                .is_none()
        );
        let replay = store
            .begin_workdir_removal_attempt(
                &completed.workspace_id,
                &completed.operation_id,
                &completed.request_fingerprint,
                attempt_owner(),
            )
            .unwrap();
        assert_eq!(replay, completed);
    }

    #[tokio::test]
    async fn recovery_and_completion_are_fenced_by_attempt_identity() {
        let (store, workdir) = seeded_store().await;
        let intent = workdir_removal_intent(
            &workdir,
            "workspace-api",
            "remove Workdir",
            "test-removal-request",
        )
        .unwrap();
        let reserved = store.reserve_workdir_removal_operation(&intent).unwrap();
        let first = store
            .begin_workdir_removal_attempt(
                &reserved.workspace_id,
                &reserved.operation_id,
                &reserved.request_fingerprint,
                attempt_owner(),
            )
            .unwrap();
        let recovered = store
            .reclaim_workdir_removal_attempt_for_recovery(
                &first.workspace_id,
                &first.operation_id,
                &first.request_fingerprint,
                attempt_owner(),
                first.attempt_owner,
                first.attempt_id.as_deref(),
            )
            .unwrap();
        assert_ne!(first.attempt_id, recovered.attempt_id);
        assert!(matches!(
            store.reclaim_workdir_removal_attempt_for_recovery(
                &first.workspace_id,
                &first.operation_id,
                &first.request_fingerprint,
                attempt_owner(),
                first.attempt_owner,
                first.attempt_id.as_deref(),
            ),
            Err(Error::WorkdirAttachmentConflict(_))
        ));
        assert!(matches!(
            store.fail_workdir_removal_operation(&first, "late_failure", true),
            Err(Error::WorkdirAttachmentConflict(_))
        ));
        assert!(matches!(
            store.commit_workdir_removal_removed(&first),
            Err(Error::WorkdirAttachmentConflict(_))
        ));
        assert!(
            store
                .get_workdir_registry("workspace-a", "workdir-a")
                .unwrap()
                .is_some()
        );
        store.commit_workdir_removal_removed(&recovered).unwrap();
    }

    #[tokio::test]
    async fn concurrent_claims_invoke_the_simulated_provider_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Barrier};

        let (store, workdir) = seeded_store().await;
        let intent = workdir_removal_intent(
            &workdir,
            "workspace-api",
            "remove clean Workdir",
            "test-removal-request",
        )
        .unwrap();
        let operation = store.reserve_workdir_removal_operation(&intent).unwrap();
        let barrier = Arc::new(Barrier::new(3));
        let provider_calls = Arc::new(AtomicUsize::new(0));
        let mut callers = Vec::new();
        for _ in 0..2 {
            let store = store.clone();
            let operation = operation.clone();
            let barrier = barrier.clone();
            let provider_calls = provider_calls.clone();
            callers.push(std::thread::spawn(move || {
                barrier.wait();
                let claim = store.begin_workdir_removal_attempt(
                    &operation.workspace_id,
                    &operation.operation_id,
                    &operation.request_fingerprint,
                    attempt_owner(),
                );
                if claim.is_ok() {
                    provider_calls.fetch_add(1, Ordering::SeqCst);
                }
                claim
            }));
        }
        barrier.wait();
        let results = callers
            .into_iter()
            .map(|caller| caller.join().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
        assert_eq!(
            results
                .iter()
                .filter(|result| matches!(result, Err(Error::WorkdirAttachmentConflict(_))))
                .count(),
            1
        );
        assert_eq!(provider_calls.load(Ordering::SeqCst), 1);

        let claimed = results.into_iter().find_map(|result| result.ok()).unwrap();
        let completed = store.commit_workdir_removal_removed(&claimed).unwrap();
        assert_eq!(
            completed.disposition,
            Some(WorkdirRemovalDisposition::Removed)
        );
    }

    #[tokio::test]
    async fn failed_workdir_create_retry_cannot_start_after_removal_claim() {
        use crate::store::WorkdirCreateOperationRecord;

        let (store, workdir) = seeded_store().await;
        let create = WorkdirCreateOperationRecord {
            workspace_id: "workspace-a".to_string(),
            operation_id: "create-a".to_string(),
            request_fingerprint: "create-fingerprint".to_string(),
            repository_id: "repository-a".to_string(),
            selector: Some("develop".to_string()),
            requested_runtime_id: Some("runtime-a".to_string()),
            resolved_runtime_id: "runtime-a".to_string(),
            config_projection_digest: "projection-a".to_string(),
            source_kind: Some("local_path".to_string()),
            source_uri: Some("/repository-a".to_string()),
            source_fingerprint: Some("source-a".to_string()),
            credential_id: None,
            credential_fingerprint: None,
            host_trust_id: None,
            host_trust_fingerprint: None,
            repository_access_mode: None,
            credential_candidates: Vec::new(),
            working_directory_id: "workdir-a".to_string(),
            state: "pending".to_string(),
            failure: None,
            created_at: "1".to_string(),
            updated_at: "1".to_string(),
        };
        store.reserve_workdir_create_operation(&create).unwrap();
        store
            .finish_workdir_create_operation(
                "workspace-a",
                "create-a",
                "create-fingerprint",
                false,
                Some("provider failed"),
                "2",
            )
            .unwrap();
        let intent = workdir_removal_intent(
            &workdir,
            "workspace-api",
            "remove clean Workdir",
            "test-removal-request",
        )
        .unwrap();
        store.reserve_workdir_removal_operation(&intent).unwrap();

        let error = store
            .begin_failed_workdir_create_retry("workspace-a", "create-a", "create-fingerprint", "3")
            .unwrap_err();
        assert!(matches!(error, Error::WorkdirAttachmentConflict(_)));
        let create = store
            .load_workdir_create_operation("workspace-a", "create-a")
            .unwrap()
            .unwrap();
        assert_eq!(create.state, "failed");
    }

    #[tokio::test]
    async fn pending_removal_fences_new_attachment_and_retry_rereads_live_reservation() {
        let (store, workdir) = seeded_store().await;
        let intent = workdir_removal_intent(
            &workdir,
            "workspace-api",
            "remove clean Workdir",
            "test-removal-request",
        )
        .unwrap();
        let pending = store.reserve_workdir_removal_operation(&intent).unwrap();

        let error = store
            .reserve_worker_workdir_attachment("workspace-a", "workdir-a", "reservation-a", "2")
            .unwrap_err();
        assert!(matches!(error, Error::WorkdirAttachmentConflict(_)));

        let failed = store
            .fail_workdir_removal_operation(&pending, "provider_unavailable", true)
            .unwrap();
        store
            .reserve_worker_workdir_attachment("workspace-a", "workdir-a", "reservation-b", "3")
            .unwrap();
        let next_intent = workdir_removal_intent(
            &workdir,
            "workspace-api",
            "remove clean Workdir",
            "new-request",
        )
        .unwrap();
        let next = store
            .reserve_workdir_removal_operation(&next_intent)
            .unwrap();
        assert_ne!(next.operation_id, failed.operation_id);
        let retry = store
            .begin_workdir_removal_attempt(
                &next.workspace_id,
                &next.operation_id,
                &next.request_fingerprint,
                attempt_owner(),
            )
            .unwrap();
        let guards = store.workdir_removal_guards(&retry).unwrap();
        assert!(
            guards
                .iter()
                .any(|guard| guard.category == "pending_attachment")
        );
        let retained = store
            .complete_workdir_removal_retained(
                &retry,
                WorkdirRemovalDisposition::Retained,
                "blocked_by_live_authority",
            )
            .unwrap();
        assert_eq!(
            retained.disposition,
            Some(WorkdirRemovalDisposition::Retained)
        );
    }

    #[tokio::test]
    async fn terminal_assignments_release_unfinished_work_guard_but_not_attachment_or_hold() {
        let (store, workdir) = seeded_store().await;
        store
                .with_conn(|conn| {
                    conn.execute(
                        "INSERT INTO worker_registry (
                            workspace_id, runtime_id, worker_id, display_name, retention_state,
                            created_at, updated_at
                         ) VALUES ('workspace-a', 'runtime-a', 'worker-a', 'Worker A', 'pinned', '1', '1')",
                        [],
                    )?;
                    conn.execute(
                        "INSERT INTO worker_workdir_links (
                            workspace_id, runtime_id, worker_id, workdir_id, alias, capabilities, linked_at
                         ) VALUES ('workspace-a', 'runtime-a', 'worker-a', 'workdir-a', 'main', 'read_write', '1')",
                        [],
                    )?;
                    conn.execute(
                        "INSERT INTO typed_tickets (
                            workspace_id, ticket_id, slug, title, status, kind, priority,
                            workflow_state, workflow_state_explicit
                         ) VALUES ('workspace-a', 'ticket-a', 'ticket-a', 'Ticket A', 'open',
                                   'task', 'normal', 'open', 1)",
                        [],
                    )?;
                    conn.execute(
                        "INSERT INTO typed_ticket_events(workspace_id,ticket_id,event_index,event_ref,kind,body) VALUES('workspace-a','ticket-a',-1,'ticket-a:-1','comment','')",
                        [],
                    )?;
                    conn.execute(
                        "INSERT INTO ticket_worker_assignments (
                            workspace_id, ticket_id, assignment_id, runtime_id, worker_id,
                            assigned_by, assigned_at
                         ) VALUES ('workspace-a', 'ticket-a', 'assignment-a', 'runtime-a', 'worker-a', 'test', '1')",
                        [],
                    )?;
                    conn.execute(
                        "INSERT INTO ticket_current_worker_assignments (
                            workspace_id, ticket_id, assignment_id, runtime_id, worker_id, updated_at
                         ) VALUES ('workspace-a', 'ticket-a', 'assignment-a', 'runtime-a', 'worker-a', '1')",
                        [],
                    )?;
                    Ok(())
                })
                .unwrap();
        let intent = workdir_removal_intent(
            &workdir,
            "workspace-api",
            "remove Workdir",
            "test-removal-request",
        )
        .unwrap();
        let operation = store.reserve_workdir_removal_operation(&intent).unwrap();
        let categories = |guards: Vec<WorkdirRemovalGuard>| {
            guards
                .into_iter()
                .map(|guard| guard.category)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            categories(store.workdir_removal_guards(&operation).unwrap()),
            vec!["active_attachment", "unfinished_work", "retention_hold"]
        );
        store
            .with_conn(|conn| {
                conn.execute(
                    "UPDATE typed_tickets SET status='closed', workflow_state='closed'
                         WHERE workspace_id='workspace-a' AND ticket_id='ticket-a'",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        assert_eq!(
            categories(store.workdir_removal_guards(&operation).unwrap()),
            vec!["active_attachment", "retention_hold"]
        );
        store
            .with_conn(|conn| {
                conn.execute(
                    "UPDATE typed_tickets SET status='open', workflow_state='open'
                         WHERE workspace_id='workspace-a' AND ticket_id='ticket-a'",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        assert_eq!(
            categories(store.workdir_removal_guards(&operation).unwrap()),
            vec!["active_attachment", "retention_hold"],
            "reopening must not restore unfinished work on the retained assignment"
        );
        assert!(matches!(
            store.commit_workdir_removal_removed(&operation),
            Err(Error::WorkdirAttachmentConflict(_))
        ));
        assert!(
            store
                .get_workdir_registry("workspace-a", "workdir-a")
                .unwrap()
                .is_some()
        );
        store
                .with_conn(|conn| {
                    conn.execute(
                        "UPDATE worker_registry SET retention_state='normal'
                         WHERE workspace_id='workspace-a' AND runtime_id='runtime-a' AND worker_id='worker-a'",
                        [],
                    )?;
                    Ok(())
                })
                .unwrap();
        assert_eq!(
            categories(store.workdir_removal_guards(&operation).unwrap()),
            vec!["active_attachment"]
        );
        assert!(matches!(
            store.commit_workdir_removal_removed(&operation),
            Err(Error::WorkdirAttachmentConflict(_))
        ));
        store
            .with_conn(|conn| {
                conn.execute(
                    "UPDATE worker_workdir_links SET unlinked_at='2'
                         WHERE workspace_id='workspace-a' AND workdir_id='workdir-a'",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        assert!(store.workdir_removal_guards(&operation).unwrap().is_empty());
        let completed = store.commit_workdir_removal_removed(&operation).unwrap();
        assert_eq!(
            completed.disposition,
            Some(WorkdirRemovalDisposition::Removed)
        );
        assert!(
            store
                .get_workdir_registry("workspace-a", "workdir-a")
                .unwrap()
                .is_none()
        );
        let retained: i64 = store
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM ticket_current_worker_assignments
                         WHERE workspace_id='workspace-a' AND assignment_id='assignment-a'",
                    [],
                    |row| row.get(0),
                )
                .map_err(Error::from)
            })
            .unwrap();
        assert_eq!(retained, 1);
        let released: i64 = store
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM ticket_assignment_work_releases
                    WHERE workspace_id='workspace-a' AND assignment_id='assignment-a'",
                    [],
                    |row| row.get(0),
                )
                .map_err(Error::from)
            })
            .unwrap();
        assert_eq!(
            released, 1,
            "reopening and cleanup must preserve the work release"
        );
    }

    #[tokio::test]
    async fn retained_completion_keeps_registry_and_is_auditable() {
        let (store, workdir) = seeded_store().await;
        let intent = workdir_removal_intent(
            &workdir,
            "workspace-api",
            "inspect dirty Workdir",
            "test-removal-request",
        )
        .unwrap();
        let operation = store.reserve_workdir_removal_operation(&intent).unwrap();
        let retained = store
            .complete_workdir_removal_retained(
                &operation,
                WorkdirRemovalDisposition::Retained,
                "dirty_or_unknown",
            )
            .unwrap();
        assert_eq!(retained.state, WorkdirRemovalOperationState::Completed);
        assert_eq!(
            retained.failure_category.as_deref(),
            Some("dirty_or_unknown")
        );
        assert!(
            store
                .get_workdir_registry("workspace-a", "workdir-a")
                .unwrap()
                .is_some()
        );

        let retry = store
            .begin_workdir_removal_attempt(
                &retained.workspace_id,
                &retained.operation_id,
                &retained.request_fingerprint,
                attempt_owner(),
            )
            .unwrap();
        assert_eq!(retry, retained);
        assert!(
            store
                .recoverable_workdir_removal_operations("workspace-a", 100)
                .unwrap()
                .is_empty()
        );
    }
}
