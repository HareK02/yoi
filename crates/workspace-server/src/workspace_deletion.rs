use chrono::Utc;
use rusqlite::{OptionalExtension, params};
use server_api::{
    WORKSPACE_DELETION_MAX_BLOCKER_MESSAGE_BYTES, WORKSPACE_DELETION_MAX_BLOCKERS,
    WORKSPACE_DELETION_MAX_CHILD_OPERATION_IDS, WORKSPACE_DELETION_MAX_OPERATION_ID_BYTES,
    WORKSPACE_DELETION_MAX_RESOURCE_VALUE_BYTES, WORKSPACE_DELETION_MAX_UPDATED_AT_BYTES,
    WorkspaceDeletionBlocker, WorkspaceDeletionBlockerKind, WorkspaceDeletionOperationResponse,
    WorkspaceDeletionPreflightResponse, WorkspaceDeletionRequest, WorkspaceDeletionResourceCounts,
    WorkspaceDeletionState,
};
use sha2::{Digest, Sha256};

use crate::store::{SqliteWorkspaceStore, WorkspaceRecord};
use crate::{Error, Result};

/// Explicit domain-owned purge inventory. The deletion operation tombstone is intentionally
/// excluded so retries and audit remain available after the Workspace row is gone.
const WORKSPACE_DELETION_PURGE_TABLES: &[&str] = &[
    "plugin_service_recovery_audit",
    // Consumer deletion cascades its released proofs. Their retention guard stays
    // installed: deleting proofs directly while the consumer exists is forbidden.
    "plugin_service_consumers",
    "plugin_service_released_proofs",
    "plugin_service_retention",
    "typed_ticket_service_outbox",
    "plugin_data_receipts",
    "plugin_data_purges",
    "plugin_data_holders",
    "plugin_data_cells",
    "plugin_data_cursors",
    "plugin_effect_receipts",
    "plugin_invocations",
    "worker_plugin_launches",
    "plugin_execution_plans",
    "plugin_references",
    "plugin_operations",
    "plugin_uploads",
    "plugin_artifacts",
    "plugin_installations",
    "artifacts",
    "audit_events",
    "backend_job_reconciliation",
    "backend_job_execution_fences",
    "backend_job_recovery_probes",
    // Delivery receipts are owned by attempts and need no delete-guard bypass.
    "backend_job_result_handling",
    "backend_job_attempts",
    // The deferred current-child FK closes a cycle between inputs and children.
    // Remove the recording extension before its owning Jobs.
    "backend_job_recording_chunks",
    "backend_job_recording_children",
    "backend_job_recording_inputs",
    "backend_jobs",
    "backend_job_reference_migration_jobs",
    "backend_job_reference_migration_targets",
    "worker_create_operation_bindings",
    "core_worker_launch_bindings",
    "core_worker_grant_revocations",
    "core_worker_execution_grants",
    "worker_launch_policy_history",
    "worker_launch_policy_operations",
    "worker_launch_policies",
    "external_workdir_connection_observations",
    "external_workdir_grants",
    "external_workdir_cleanup_receipts",
    "flow_source_contents",
    "flow_sources",
    "merge_request_source_observations",
    "merge_request_publications",
    "ticket_implementation_results",
    "merge_request_review_grants",
    "merge_request_reviewer_child_sessions",
    "merge_request_thread_events",
    "merge_request_ticket_relations",
    "merge_requests",
    "ticket_objective_link_origins",
    "typed_ticket_resources",
    "ticket_objective_origins",
    "repositories",
    // Retained across Repository unregistration, not across Workspace deletion.
    "repository_unregistration_receipts",
    "runtime_removal_operations",
    "repository_secret_audit_events",
    "repository_secret_operations",
    "repository_secret_legacy_receipts",
    "repository_ssh_credential_keys",
    "repository_ssh_credentials",
    "repository_ssh_host_trust_keys",
    "repository_ssh_host_trusts",
    "server_secret_objects",
    "notification_job_targets",
    "notification_acknowledgements",
    "notification_requests",
    "notification_failures",
    "notification_decisions",
    "notification_sources",
    // Recipient-scoped changes are children of personal User notifications.
    "user_notification_changes",
    "user_notifications",
    "typed_ticket_case_history",
    "typed_ticket_case_metadata",
    "typed_ticket_legacy_workflow_snapshot",
    "typed_ticket_artifacts",
    "typed_ticket_event_attributes",
    "typed_ticket_event_references",
    "typed_ticket_content_changes",
    "typed_ticket_events",
    "typed_ticket_labels",
    "typed_ticket_raw_frontmatter",
    "typed_ticket_parent_operations",
    "typed_ticket_parent_links",
    "typed_ticket_relations",
    "typed_ticket_risk_flags",
    "typed_ticket_targets",
    "typed_ticket_tags",
    "typed_ticket_related_workers",
    "typed_tickets",
    "workdir_create_credential_candidates",
    "workdir_create_credential_retentions",
    "workdir_create_legacy_ssh_archives",
    "workdir_create_operations",
    "workdir_registry",
    "workdir_removal_operations",
    "worker_lifecycle_scan_offers",
    "worker_control_grants",
    // Snapshot children precede their fence parent and canonical Worker removal
    // receipts (subject_deletion_workers.prior_removal_operation_id).
    "subject_deletion_removals",
    "subject_deletion_allocations",
    "subject_deletion_jobs",
    "subject_deletion_workers",
    "subject_deletions",
    "subject_worker_releases",
    "subject_create_recoveries",
    "worker_create_reservations",
    "worker_diagnostics_archives",
    "worker_mutation_source_proof_jtis",
    "worker_orphan_diagnostics",
    "worker_registry",
    "worker_registry_observations",
    "worker_registry_projection_diagnostics",
    "worker_registry_projection_removals",
    "worker_removal_operations",
    "worker_restore_intents",
    "worker_retention_audit_events",
    "worker_session_archive_observe_grants",
    "worker_session_archives",
    "worker_singleton_owners",
    "worker_tombstones",
    "worker_workdir_attachment_reservations",
    "managed_worker_workdir_operations",
    "worker_workdir_links",
    "workspace_configuration_publication_observations",
    "workspace_configuration_receipts",
    "workspace_configuration_policies",
    "subject_permission_operations",
    "subject_permission_enrollments",
    "subject_permission_tombstones",
    "workspace_config_entries",
    "workspace_config_grants",
    "workspace_drive_grants",
    "workspace_config_tree_history",
    "workspace_config_trees",
    "workspace_create_operations",
    "workspace_tag_operations",
    "workspace_tags",
    "subjektiv_memory_settings",
    "workspace_resource_key_counters",
    "workspace_resource_keys",
    "workspace_runtime_binding_audit",
    "workspace_runtime_bindings",
    "workspace_runtime_binding_verification_archive",
    "workspace_runtime_verification_archive",
    "runtime_enrollments",
    // The high-water clock survives ordinary receipt pruning, not destruction
    // of its owning Workspace (the schema also cascades it on Workspace deletion).
    "runtime_enrollment_clock",
    "workspace_members",
    "workspace_membership_changes",
    "workspace_membership_operations",
    "workspace_signing_identities",
    "workspace_signing_identity_audit",
    "workspace_signing_identity_provisioning_operations",
    "workspace_worker_retention_policies",
    "workspace_worker_retention_policy_snapshots",
];

#[derive(Debug, Clone)]
pub struct WorkspaceDeletionReservation {
    pub operation: WorkspaceDeletionOperationResponse,
    pub replay: bool,
}

pub trait WorkspaceDeletionStore: Send + Sync {
    fn workspace_deletion_preflight(
        &self,
        actor_account_id: &str,
        workspace_id: &str,
    ) -> Result<WorkspaceDeletionPreflightResponse>;

    fn reserve_workspace_deletion(
        &self,
        actor_account_id: &str,
        workspace_id: &str,
        request: &WorkspaceDeletionRequest,
    ) -> Result<WorkspaceDeletionReservation>;

    fn workspace_deletion_operation(
        &self,
        actor_account_id: &str,
        operation_id: &str,
    ) -> Result<Option<WorkspaceDeletionOperationResponse>>;

    fn workspace_deletion_operation_for_recovery(
        &self,
        operation_id: &str,
    ) -> Result<Option<WorkspaceDeletionOperationResponse>>;

    fn resumable_workspace_deletion_operation_ids(&self) -> Result<Vec<String>>;

    fn append_workspace_deletion_child_operation(
        &self,
        operation_id: &str,
        child_operation_id: &str,
    ) -> Result<WorkspaceDeletionOperationResponse>;

    fn update_workspace_deletion_operation(
        &self,
        operation_id: &str,
        state: WorkspaceDeletionState,
        child_operation_ids: &[String],
        blockers: &[WorkspaceDeletionBlocker],
        failure_category: Option<&str>,
    ) -> Result<WorkspaceDeletionOperationResponse>;

    fn finalize_workspace_deletion(
        &self,
        operation_id: &str,
    ) -> Result<WorkspaceDeletionOperationResponse>;
}

impl WorkspaceDeletionStore for SqliteWorkspaceStore {
    fn workspace_deletion_preflight(
        &self,
        actor_account_id: &str,
        workspace_id: &str,
    ) -> Result<WorkspaceDeletionPreflightResponse> {
        self.with_conn(|conn| {
            let workspace = owner_workspace(conn, actor_account_id, workspace_id)?;
            let resources = resource_counts(conn, workspace_id)?;
            let accessible: u64 = conn.query_row(
                "SELECT COUNT(*) FROM workspaces WHERE owner_account_id = ?1",
                params![actor_account_id],
                |row| row.get(0),
            )?;
            let mut blockers = workspace_database_blockers(conn, workspace_id)?;
            if accessible <= 1 {
                blockers.push(WorkspaceDeletionBlocker {
                    kind: WorkspaceDeletionBlockerKind::LastAccessibleWorkspace,
                    resource_kind: None,
                    resource_key: None,
                    message: "You cannot delete your last accessible Workspace.".to_string(),
                });
            }
            if resources.workers.saturating_add(resources.workdirs)
                > WORKSPACE_DELETION_MAX_CHILD_OPERATION_IDS as u64
            {
                blockers.push(WorkspaceDeletionBlocker {
                    kind: WorkspaceDeletionBlockerKind::CleanupUnavailable,
                    resource_kind: None,
                    resource_key: None,
                    message:
                        "Workspace cleanup exceeds the supported durable child-operation bound."
                            .to_string(),
                });
            }
            bound_workspace_deletion_blockers(&mut blockers);
            Ok(WorkspaceDeletionPreflightResponse {
                workspace_id: workspace.workspace_id,
                display_name: workspace.display_name,
                expected_workspace_updated_at: workspace.updated_at,
                can_delete: blockers.is_empty(),
                resources,
                blockers,
            })
        })
    }

    fn reserve_workspace_deletion(
        &self,
        actor_account_id: &str,
        workspace_id: &str,
        request: &WorkspaceDeletionRequest,
    ) -> Result<WorkspaceDeletionReservation> {
        validate_operation_id(&request.operation_id)?;
        if request.expected_workspace_updated_at.len() > WORKSPACE_DELETION_MAX_UPDATED_AT_BYTES
            || request.confirmation.len() > server_api::WORKSPACE_DELETION_MAX_CONFIRMATION_BYTES
        {
            return Err(Error::InvalidInput(
                "Workspace deletion request exceeds bounded field limits".to_string(),
            ));
        }
        self.with_immediate_transaction(|tx| {
            if let Some(existing) = read_operation(tx, &request.operation_id)? {
                if existing.actor_account_id != actor_account_id {
                    return Err(Error::WorkspacePermissionDenied(
                        "Workspace deletion operation is not owned by the current account".to_string(),
                    ));
                }
                let expected_fingerprint = request_fingerprint(actor_account_id, workspace_id, request);
                if existing.request_fingerprint != expected_fingerprint {
                    return Err(Error::WorkspaceConfigConflict(
                        "Workspace deletion operation_id was reused with different intent".to_string(),
                    ));
                }
                return Ok(WorkspaceDeletionReservation {
                    operation: existing.response,
                    replay: true,
                });
            }

            let workspace = owner_workspace(tx, actor_account_id, workspace_id)?;
            if request.confirmation != workspace.display_name {
                return Err(Error::InvalidInput(
                    "confirmation must exactly match the displayed Workspace name".to_string(),
                ));
            }
            if workspace.updated_at != request.expected_workspace_updated_at {
                return Err(Error::WorkspaceConfigConflict(
                    "Workspace metadata changed; reload deletion impact before confirming".to_string(),
                ));
            }
            let accessible: u64 = tx.query_row(
                "SELECT COUNT(*) FROM workspaces WHERE owner_account_id = ?1",
                params![actor_account_id],
                |row| row.get(0),
            )?;
            if accessible <= 1 {
                return Err(Error::WorkspaceConfigConflict(
                    "last_accessible_workspace: create or retain another accessible Workspace first"
                        .to_string(),
                ));
            }
            if !workspace_database_blockers(tx, workspace_id)?.is_empty() {
                return Err(Error::WorkspaceConfigConflict(
                    "Workspace deletion preflight changed; reload current blockers".to_string(),
                ));
            }

            let resources = resource_counts(tx, workspace_id)?;
            let now = Utc::now().to_rfc3339();
            let fingerprint = request_fingerprint(actor_account_id, workspace_id, request);
            tx.execute(
                "INSERT INTO workspace_deletion_operations (
                    operation_id, request_fingerprint, workspace_id, workspace_display_name,
                    workspace_updated_at, owner_account_id, actor_account_id,
                    state, resource_counts_json,
                    child_operation_ids_json, blockers_json, failure_category,
                    created_at, updated_at, completed_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'queued', ?8, '[]', '[]', NULL, ?9, ?9, NULL)",
                params![
                    request.operation_id,
                    fingerprint,
                    workspace_id,
                    workspace.display_name,
                    request.expected_workspace_updated_at,
                    workspace.owner_account_id,
                    actor_account_id,
                    serde_json::to_string(&resources).map_err(|error| Error::Store(error.to_string()))?,
                    now,
                ],
            )?;
            let changed = tx.execute(
                "UPDATE workspaces SET state = 'deleting', updated_at = ?2
                 WHERE workspace_id = ?1 AND updated_at = ?3 AND state = 'active'",
                params![workspace_id, now, request.expected_workspace_updated_at],
            )?;
            if changed != 1 {
                return Err(Error::WorkspaceConfigConflict(
                    "Workspace lifecycle changed before deletion could be reserved".to_string(),
                ));
            }
            let operation = read_operation(tx, &request.operation_id)?
                .ok_or_else(|| Error::Store("reserved Workspace deletion operation disappeared".to_string()))?;
            Ok(WorkspaceDeletionReservation {
                operation: operation.response,
                replay: false,
            })
        })
    }

    fn workspace_deletion_operation(
        &self,
        actor_account_id: &str,
        operation_id: &str,
    ) -> Result<Option<WorkspaceDeletionOperationResponse>> {
        self.with_conn(|conn| {
            let Some(operation) = read_operation(conn, operation_id)? else {
                return Ok(None);
            };
            if operation.actor_account_id != actor_account_id {
                return Err(Error::WorkspacePermissionDenied(
                    "Workspace deletion operation is not owned by the current account".to_string(),
                ));
            }
            Ok(Some(operation.response))
        })
    }

    fn workspace_deletion_operation_for_recovery(
        &self,
        operation_id: &str,
    ) -> Result<Option<WorkspaceDeletionOperationResponse>> {
        self.with_conn(|conn| Ok(read_operation(conn, operation_id)?.map(|stored| stored.response)))
    }

    fn resumable_workspace_deletion_operation_ids(&self) -> Result<Vec<String>> {
        self.with_conn(|conn| {
            let mut statement = conn.prepare(
                "SELECT operation_id FROM workspace_deletion_operations
                 WHERE state IN ('queued', 'running') ORDER BY created_at, operation_id",
            )?;
            statement
                .query_map([], |row| row.get(0))?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(Into::into)
        })
    }

    fn append_workspace_deletion_child_operation(
        &self,
        operation_id: &str,
        child_operation_id: &str,
    ) -> Result<WorkspaceDeletionOperationResponse> {
        validate_operation_id(child_operation_id)?;
        self.with_immediate_transaction(|tx| {
            let operation = read_operation(tx, operation_id)?
                .ok_or_else(|| Error::InvalidInput("Workspace deletion operation".to_string()))?
                .response;
            if !operation
                .child_operation_ids
                .iter()
                .any(|existing| existing == child_operation_id)
            {
                let mut child_operation_ids = operation.child_operation_ids;
                child_operation_ids.push(child_operation_id.to_string());
                validate_operation_projection(&child_operation_ids, &operation.blockers)?;
                let now = Utc::now().to_rfc3339();
                tx.execute(
                    "UPDATE workspace_deletion_operations
                     SET child_operation_ids_json = ?2, updated_at = ?3
                     WHERE operation_id = ?1",
                    params![
                        operation_id,
                        serde_json::to_string(&child_operation_ids)
                            .map_err(|error| Error::Store(error.to_string()))?,
                        now,
                    ],
                )?;
            }
            Ok(read_operation(tx, operation_id)?
                .ok_or_else(|| {
                    Error::Store("Workspace deletion operation disappeared".to_string())
                })?
                .response)
        })
    }

    fn update_workspace_deletion_operation(
        &self,
        operation_id: &str,
        state: WorkspaceDeletionState,
        child_operation_ids: &[String],
        blockers: &[WorkspaceDeletionBlocker],
        failure_category: Option<&str>,
    ) -> Result<WorkspaceDeletionOperationResponse> {
        validate_operation_projection(child_operation_ids, blockers)?;
        self.with_immediate_transaction(|tx| {
            let current = read_operation(tx, operation_id)?
                .ok_or_else(|| Error::InvalidInput("Workspace deletion operation".to_string()))?
                .response;
            let mut merged_child_operation_ids = current.child_operation_ids;
            for child_operation_id in child_operation_ids {
                if !merged_child_operation_ids
                    .iter()
                    .any(|existing| existing == child_operation_id)
                {
                    merged_child_operation_ids.push(child_operation_id.clone());
                }
            }
            validate_operation_projection(&merged_child_operation_ids, blockers)?;
            let now = Utc::now().to_rfc3339();
            let completed_at =
                matches!(state, WorkspaceDeletionState::Succeeded).then_some(now.as_str());
            let changed = tx.execute(
                "UPDATE workspace_deletion_operations
                 SET state = ?2, child_operation_ids_json = ?3, blockers_json = ?4,
                     failure_category = ?5, updated_at = ?6, completed_at = ?7
                 WHERE operation_id = ?1",
                params![
                    operation_id,
                    deletion_state_label(state),
                    serde_json::to_string(&merged_child_operation_ids)
                        .map_err(|error| Error::Store(error.to_string()))?,
                    serde_json::to_string(blockers)
                        .map_err(|error| Error::Store(error.to_string()))?,
                    failure_category,
                    now,
                    completed_at,
                ],
            )?;
            if changed != 1 {
                return Err(Error::InvalidInput(
                    "Workspace deletion operation".to_string(),
                ));
            }
            Ok(read_operation(tx, operation_id)?
                .ok_or_else(|| {
                    Error::Store("Workspace deletion operation disappeared".to_string())
                })?
                .response)
        })
    }

    fn finalize_workspace_deletion(
        &self,
        operation_id: &str,
    ) -> Result<WorkspaceDeletionOperationResponse> {
        self.with_immediate_transaction(|tx| {
            tx.execute_batch("PRAGMA defer_foreign_keys = ON;")?;
            let operation = read_operation(tx, operation_id)?
                .ok_or_else(|| Error::InvalidInput("Workspace deletion operation".to_string()))?;
            if operation.response.state == WorkspaceDeletionState::Succeeded {
                return Ok(operation.response);
            }
            let workspace_id = operation.response.workspace_id.clone();

            // Service recovery audit, Ticket case judgments, Worker reports and their
            // operation receipts are immutable under ordinary domain operations,
            // including Ticket deletion and FK cascades. Only this owner-authorized
            // whole-Workspace purge may discard them.
            // SQLite transactional DDL holds the writer lock: no concurrent writer
            // can observe the suspended guards, and any error rolls back both
            // data and schema. Restore the exact schema-owned definitions before
            // commit; update guards remain installed throughout.
            let mut ticket_delete_guards = Vec::new();
            for (table, trigger) in [
                ("plugin_service_recovery_audit", "plugin_service_audit_retained"),
                ("plugin_data_receipts", "plugin_data_receipt_retained"),
                ("plugin_data_purges", "plugin_data_purge_retained"),
                ("plugin_effect_receipts", "plugin_effect_retained"),
                ("plugin_invocations", "plugin_invocation_retained"),
                ("worker_plugin_launches", "worker_plugin_launch_retained"),
                ("plugin_execution_plans", "plugin_plan_replay_retained"),
                ("notification_source_preparation_failures", "notification_source_preparation_failures_no_delete"),
                ("notification_job_targets", "notification_job_targets_no_delete"),
                ("merge_request_source_observations", "mr_source_observations_no_delete"),
                ("merge_request_publications", "merge_request_publication_no_delete"),
                ("ticket_implementation_results", "implementation_results_no_delete"),
                ("notification_sources", "notification_sources_no_delete"),
                ("notification_decisions", "notification_decisions_no_delete"),
                ("notification_requests", "notification_requests_no_delete"),
                ("notification_acknowledgements", "notification_acknowledgements_no_delete"),
                ("notification_failures", "notification_failures_no_delete"),
                ("ticket_objective_origins", "ticket_objective_origins_no_delete"),
                ("ticket_objective_link_origins", "ticket_objective_link_origins_no_delete"),
                ("typed_ticket_related_workers", "typed_ticket_related_workers_no_delete"),
                ("typed_ticket_case_history", "typed_ticket_case_history_no_delete"),
                ("typed_ticket_legacy_workflow_snapshot", "typed_ticket_legacy_workflow_no_delete"),
                ("workspace_configuration_publication_observations", "workspace_configuration_publication_no_delete"),
                ("workspace_configuration_receipts", "workspace_configuration_receipts_no_delete"),
                ("subject_permission_operations", "subject_permission_operations_no_delete"),
                ("subject_permission_enrollments", "subject_permission_enrollments_no_delete"),
            ] {
                let definition: String = tx.query_row(
                    "SELECT sql FROM sqlite_master WHERE type='trigger' AND name=?1 AND tbl_name=?2",
                    params![trigger, table],
                    |row| row.get(0),
                )?;
                tx.execute_batch(&format!("DROP TRIGGER \"{trigger}\";"))?;
                ticket_delete_guards.push(definition);
            }
            // Source-owned children have no Workspace column; purge them through
            // the authenticated parent's scope before removing the source graph.
            for table in ["notification_source_preparation_failures", "notification_source_offers"] {
                tx.execute(&format!("DELETE FROM {table} WHERE source_sequence IN (SELECT sequence FROM notification_sources WHERE workspace_id=?1)"),[&workspace_id])?;
            }
            for table in WORKSPACE_DELETION_PURGE_TABLES {
                tx.execute(
                    &format!("DELETE FROM \"{table}\" WHERE workspace_id = ?1"),
                    params![workspace_id],
                )?;
            }
            let deleted = tx.execute(
                "DELETE FROM workspaces WHERE workspace_id = ?1",
                params![workspace_id],
            )?;
            if deleted != 1 {
                return Err(Error::WorkspaceConfigConflict(
                    "Workspace disappeared before deletion finalized".to_string(),
                ));
            }
            for definition in ticket_delete_guards {
                tx.execute_batch(&definition)?;
            }
            let now = Utc::now().to_rfc3339();
            tx.execute(
                "UPDATE workspace_deletion_operations
                 SET state = 'succeeded', blockers_json = '[]', failure_category = NULL,
                     updated_at = ?2, completed_at = ?2
                 WHERE operation_id = ?1",
                params![operation_id, now],
            )?;
            let fk_failures: u64 =
                tx.query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |row| {
                    row.get(0)
                })?;
            if fk_failures != 0 {
                return Err(Error::Store(
                    "foreign key check failed while finalizing Workspace deletion".to_string(),
                ));
            }
            Ok(read_operation(tx, operation_id)?
                .ok_or_else(|| {
                    Error::Store("completed Workspace deletion operation disappeared".to_string())
                })?
                .response)
        })
    }
}

#[derive(Debug)]
struct StoredOperation {
    request_fingerprint: String,
    actor_account_id: String,
    response: WorkspaceDeletionOperationResponse,
}

fn read_operation(
    conn: &rusqlite::Connection,
    operation_id: &str,
) -> Result<Option<StoredOperation>> {
    conn.query_row(
        "SELECT request_fingerprint, actor_account_id, workspace_id, workspace_display_name,
                state, resource_counts_json, child_operation_ids_json,
                blockers_json, failure_category, created_at, updated_at, completed_at
         FROM workspace_deletion_operations WHERE operation_id = ?1",
        params![operation_id],
        |row| {
            let state: String = row.get(4)?;
            let resource_counts_json: String = row.get(5)?;
            let child_operation_ids_json: String = row.get(6)?;
            let blockers_json: String = row.get(7)?;
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                state,
                resource_counts_json,
                child_operation_ids_json,
                blockers_json,
                row.get::<_, Option<String>>(8)?,
                row.get::<_, String>(9)?,
                row.get::<_, String>(10)?,
                row.get::<_, Option<String>>(11)?,
            ))
        },
    )
    .optional()?
    .map(
        |(
            fingerprint,
            actor,
            workspace_id,
            display_name,
            state,
            resources,
            children,
            blockers,
            failure,
            created_at,
            updated_at,
            completed_at,
        )| {
            Ok(StoredOperation {
                request_fingerprint: fingerprint,
                actor_account_id: actor,
                response: WorkspaceDeletionOperationResponse {
                    operation_id: operation_id.to_string(),
                    workspace_id,
                    display_name,
                    state: parse_deletion_state(&state)?,
                    resources: serde_json::from_str(&resources)
                        .map_err(|error| Error::Store(error.to_string()))?,
                    child_operation_ids: serde_json::from_str(&children)
                        .map_err(|error| Error::Store(error.to_string()))?,
                    blockers: serde_json::from_str(&blockers)
                        .map_err(|error| Error::Store(error.to_string()))?,
                    failure_category: failure,
                    created_at,
                    updated_at,
                    completed_at,
                },
            })
        },
    )
    .transpose()
}

fn owner_workspace(
    conn: &rusqlite::Connection,
    actor_account_id: &str,
    workspace_id: &str,
) -> Result<WorkspaceRecord> {
    let workspace = conn
        .query_row(
            "SELECT workspace_id, owner_account_id, display_name, state, created_at, updated_at
             FROM workspaces WHERE workspace_id = ?1",
            params![workspace_id],
            |row| {
                Ok(WorkspaceRecord {
                    workspace_id: row.get(0)?,
                    owner_account_id: row.get(1)?,
                    display_name: row.get(2)?,
                    state: row.get(3)?,
                    created_at: row.get(4)?,
                    updated_at: row.get(5)?,
                })
            },
        )
        .optional()?
        .ok_or_else(|| Error::InvalidInput("Workspace".to_string()))?;
    if workspace.owner_account_id != actor_account_id {
        return Err(Error::WorkspacePermissionDenied(
            "Workspace owner permission is required".to_string(),
        ));
    }
    Ok(workspace)
}

pub(crate) fn bound_workspace_deletion_blockers(blockers: &mut Vec<WorkspaceDeletionBlocker>) {
    for blocker in blockers.iter_mut() {
        blocker.resource_kind = blocker
            .resource_kind
            .take()
            .map(|value| truncate_utf8(value, WORKSPACE_DELETION_MAX_RESOURCE_VALUE_BYTES));
        blocker.resource_key = blocker
            .resource_key
            .take()
            .map(|value| truncate_utf8(value, WORKSPACE_DELETION_MAX_RESOURCE_VALUE_BYTES));
        blocker.message = truncate_utf8(
            std::mem::take(&mut blocker.message),
            WORKSPACE_DELETION_MAX_BLOCKER_MESSAGE_BYTES,
        );
    }
    if blockers.len() > WORKSPACE_DELETION_MAX_BLOCKERS {
        blockers.truncate(WORKSPACE_DELETION_MAX_BLOCKERS - 1);
        blockers.push(WorkspaceDeletionBlocker {
            kind: WorkspaceDeletionBlockerKind::CleanupUnavailable,
            resource_kind: None,
            resource_key: None,
            message: "Additional deletion blockers exist; reduce Workspace resources and run preflight again."
                .to_string(),
        });
    }
}

fn truncate_utf8(mut value: String, max_bytes: usize) -> String {
    if value.len() <= max_bytes {
        return value;
    }
    let mut end = max_bytes;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    value.truncate(end);
    value
}

fn workspace_database_blockers(
    conn: &rusqlite::Connection,
    workspace_id: &str,
) -> Result<Vec<WorkspaceDeletionBlocker>> {
    let mut blockers = Vec::new();
    for (sql, kind, resource_kind, message) in [
        (
            "SELECT workdir_id FROM worker_workdir_links WHERE workspace_id = ?1 AND unlinked_at IS NULL",
            WorkspaceDeletionBlockerKind::WorkdirRemovalBlocked,
            "workdir",
            "Release this active Worker–Workdir attachment before deleting the Workspace.",
        ),
        (
            "SELECT workdir_id FROM worker_workdir_attachment_reservations WHERE workspace_id = ?1",
            WorkspaceDeletionBlockerKind::WorkdirRemovalBlocked,
            "workdir",
            "Wait for or cancel this pending Workdir attachment reservation.",
        ),
        (
            "SELECT display_name FROM worker_registry WHERE workspace_id = ?1 AND retention_state = 'pinned'",
            WorkspaceDeletionBlockerKind::RetentionHold,
            "worker",
            "Remove this Worker retention pin before deleting the Workspace.",
        ),
        (
            "SELECT workdir_id FROM workdir_registry WHERE workspace_id = ?1 AND COALESCE(cleanliness, '') != 'clean'",
            WorkspaceDeletionBlockerKind::DirtyWorkdir,
            "workdir",
            "Clean this Workdir and refresh unknown cleanliness before deleting the Workspace.",
        ),
    ] {
        for resource_key in query_resource_keys(conn, sql, workspace_id)? {
            blockers.push(WorkspaceDeletionBlocker {
                kind,
                resource_kind: Some(resource_kind.to_string()),
                resource_key: Some(resource_key),
                message: message.to_string(),
            });
        }
    }

    for (sql, kind, resource_kind, message) in [
        (
            "SELECT COUNT(*)
             FROM worker_create_reservations reservation
             WHERE reservation.workspace_id = ?1
               AND (
                    reservation.state = 'reserved'
                    OR (
                        reservation.state = 'created'
                        AND NOT EXISTS (
                            SELECT 1 FROM worker_registry worker
                            WHERE worker.workspace_id = reservation.workspace_id
                              AND worker.runtime_id = reservation.runtime_id
                              AND worker.worker_id = reservation.worker_id
                        )
                    )
               )",
            WorkspaceDeletionBlockerKind::CleanupUnavailable,
            "worker",
            "Reconcile pending or incompletely finalized Worker creation reservations.",
        ),
        (
            "SELECT COUNT(*) FROM worker_removal_operations WHERE workspace_id = ?1 AND state IN ('planned', 'blocked', 'executing', 'failed', 'stale')",
            WorkspaceDeletionBlockerKind::CleanupUnavailable,
            "worker",
            "Resolve pending or failed Worker removal operations first.",
        ),
        (
            "SELECT COUNT(*) FROM workdir_removal_operations WHERE workspace_id = ?1 AND state IN ('pending', 'failed')",
            WorkspaceDeletionBlockerKind::CleanupUnavailable,
            "workdir",
            "Resolve pending or failed Workdir removal operations first.",
        ),
        (
            "SELECT COUNT(*) FROM workdir_create_operations WHERE workspace_id = ?1 AND state = 'pending'",
            WorkspaceDeletionBlockerKind::CleanupUnavailable,
            "workdir",
            "Wait for pending Workdir creation operations to finish.",
        ),
    ] {
        let count: u64 = conn.query_row(sql, params![workspace_id], |row| row.get(0))?;
        if count != 0 {
            blockers.push(WorkspaceDeletionBlocker {
                kind,
                resource_kind: Some(resource_kind.to_string()),
                resource_key: None,
                message: format!("{message} ({count})"),
            });
        }
    }
    Ok(blockers)
}

fn query_resource_keys(
    conn: &rusqlite::Connection,
    sql: &str,
    workspace_id: &str,
) -> Result<Vec<String>> {
    let mut statement = conn.prepare(sql)?;
    statement
        .query_map(params![workspace_id], |row| row.get(0))?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(Into::into)
}

fn resource_counts(
    conn: &rusqlite::Connection,
    workspace_id: &str,
) -> Result<WorkspaceDeletionResourceCounts> {
    Ok(WorkspaceDeletionResourceCounts {
        workers: table_count(conn, "worker_registry", workspace_id)?,
        workdirs: table_count(conn, "workdir_registry", workspace_id)?,
        repositories: table_count(conn, "repositories", workspace_id)?,
        runtime_bindings: table_count(conn, "workspace_runtime_bindings", workspace_id)?,
        secrets: table_count(conn, "server_secret_objects", workspace_id)?,
        artifacts: table_count(conn, "artifacts", workspace_id)?,
    })
}

fn table_count(conn: &rusqlite::Connection, table: &str, workspace_id: &str) -> Result<u64> {
    conn.query_row(
        &format!("SELECT COUNT(*) FROM \"{table}\" WHERE workspace_id = ?1"),
        params![workspace_id],
        |row| row.get(0),
    )
    .map_err(Into::into)
}

fn validate_operation_projection(
    child_operation_ids: &[String],
    blockers: &[WorkspaceDeletionBlocker],
) -> Result<()> {
    let invalid_child_ids = child_operation_ids.len() > WORKSPACE_DELETION_MAX_CHILD_OPERATION_IDS
        || child_operation_ids
            .iter()
            .any(|value| value.len() > WORKSPACE_DELETION_MAX_OPERATION_ID_BYTES);
    let invalid_blockers =
        blockers.len() > WORKSPACE_DELETION_MAX_BLOCKERS
            || blockers.iter().any(|blocker| {
                blocker.message.len() > WORKSPACE_DELETION_MAX_BLOCKER_MESSAGE_BYTES
                    || blocker.resource_kind.as_ref().is_some_and(|value| {
                        value.len() > WORKSPACE_DELETION_MAX_RESOURCE_VALUE_BYTES
                    })
                    || blocker.resource_key.as_ref().is_some_and(|value| {
                        value.len() > WORKSPACE_DELETION_MAX_RESOURCE_VALUE_BYTES
                    })
            });
    if invalid_child_ids || invalid_blockers {
        return Err(Error::Store(
            "Workspace deletion operation projection exceeds bounded limits".to_string(),
        ));
    }
    Ok(())
}

fn validate_operation_id(operation_id: &str) -> Result<()> {
    if operation_id.is_empty()
        || operation_id.len() > WORKSPACE_DELETION_MAX_OPERATION_ID_BYTES
        || !operation_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(Error::InvalidInput("operation_id is invalid".to_string()));
    }
    Ok(())
}

fn request_fingerprint(
    actor_account_id: &str,
    workspace_id: &str,
    request: &WorkspaceDeletionRequest,
) -> String {
    let canonical = format!(
        "workspace-delete-v1\0{actor_account_id}\0{workspace_id}\0{}\0{}\0{}",
        request.operation_id, request.expected_workspace_updated_at, request.confirmation
    );
    encode_hex(&Sha256::digest(canonical.as_bytes()))
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        output.push(HEX[(byte >> 4) as usize] as char);
        output.push(HEX[(byte & 0x0f) as usize] as char);
    }
    output
}

fn deletion_state_label(state: WorkspaceDeletionState) -> &'static str {
    match state {
        WorkspaceDeletionState::Queued => "queued",
        WorkspaceDeletionState::Running => "running",
        WorkspaceDeletionState::Blocked => "blocked",
        WorkspaceDeletionState::Failed => "failed",
        WorkspaceDeletionState::Succeeded => "succeeded",
    }
}

fn parse_deletion_state(value: &str) -> Result<WorkspaceDeletionState> {
    match value {
        "queued" => Ok(WorkspaceDeletionState::Queued),
        "running" => Ok(WorkspaceDeletionState::Running),
        "blocked" => Ok(WorkspaceDeletionState::Blocked),
        "failed" => Ok(WorkspaceDeletionState::Failed),
        "succeeded" => Ok(WorkspaceDeletionState::Succeeded),
        other => Err(Error::Store(format!(
            "invalid Workspace deletion state `{other}`"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::ControlPlaneStore;
    use std::collections::BTreeSet;
    use tempfile::tempdir;

    fn setup() -> (SqliteWorkspaceStore, String, String) {
        seed_workspaces(SqliteWorkspaceStore::in_memory_for_test().expect("store"))
    }

    fn seed_workspaces(store: SqliteWorkspaceStore) -> (SqliteWorkspaceStore, String, String) {
        store.with_conn(|conn| {
            let now = Utc::now().to_rfc3339();
            conn.execute(
                "INSERT INTO accounts (account_id, kind, handle, display_name, created_at, updated_at)
                 VALUES ('owner', 'user', 'owner', 'Owner', ?1, ?1)",
                params![now],
            )?;
            for (id, name) in [("workspace-a", "Alpha"), ("workspace-b", "Beta")] {
                conn.execute(
                    "INSERT INTO workspaces (workspace_id, owner_account_id, display_name, state, created_at, updated_at)
                     VALUES (?1, 'owner', ?2, 'active', ?3, ?3)",
                    params![id, name, now],
                )?;
            }
            Ok(())
        }).expect("fixtures");
        (store, "owner".to_string(), "workspace-a".to_string())
    }

    #[test]
    fn explicit_purge_inventory_covers_every_workspace_scoped_table() {
        let (store, _, _) = setup();
        store
            .with_conn(|conn| {
                let mut statement = conn.prepare(
                    "SELECT name FROM sqlite_master
                     WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
                )?;
                let tables = statement
                    .query_map([], |row| row.get::<_, String>(0))?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                drop(statement);
                let mut scoped = BTreeSet::new();
                for table in tables {
                    let escaped = table.replace('"', "\"\"");
                    let mut info = conn.prepare(&format!("PRAGMA table_info(\"{escaped}\")"))?;
                    let columns = info
                        .query_map([], |row| row.get::<_, String>(1))?
                        .collect::<std::result::Result<Vec<_>, _>>()?;
                    if columns.iter().any(|column| column == "workspace_id") {
                        scoped.insert(table);
                    }
                }
                let expected = WORKSPACE_DELETION_PURGE_TABLES
                    .iter()
                    .copied()
                    .chain(["workspace_deletion_operations", "workspaces"])
                    .map(str::to_string)
                    .collect::<BTreeSet<_>>();
                assert_eq!(scoped, expected);
                Ok(())
            })
            .expect("purge inventory");
    }

    #[test]
    fn removal_lookup_parent_blocker_survives_readback() {
        let (store, owner, id) = setup();
        let worker = worker_runtime::identity::RuntimeWorkerRef::new(
            "runtime-a",
            protocol::WorkerId::now_v7().to_string(),
        );
        store
            .upsert_worker_registry(&crate::store::WorkerRegistryRecord {
                workspace_id: id.clone(),
                worker: worker.clone(),
                display_name: "not-a-stable-key".into(),
                profile: None,
                retention_state: "normal".into(),
                transcript_ref: None,
                session_ref: None,
                summary_ref: None,
                diagnostics_ref: None,
                created_at: "1".into(),
                updated_at: "1".into(),
            })
            .unwrap();
        let key = store.worker_resource_key(&id, &worker).unwrap().unwrap();
        assert_ne!(key, "not-a-stable-key");
        let preflight = store.workspace_deletion_preflight(&owner, &id).unwrap();
        assert!(preflight.can_delete);
        let op = store
            .reserve_workspace_deletion(
                &owner,
                &id,
                &WorkspaceDeletionRequest {
                    operation_id: "lookup-parent".into(),
                    expected_workspace_updated_at: preflight.expected_workspace_updated_at,
                    confirmation: preflight.display_name,
                },
            )
            .unwrap()
            .operation;
        let lookup = protocol::control_failure::RemovalLookup::new(
            protocol::control_failure::RuntimeControlCause::TimedOut,
        );
        let blocker =
            crate::server::workspace_removal_lookup_blocker(&store, &id, &worker, lookup).unwrap();
        store
            .update_workspace_deletion_operation(
                &op.operation_id,
                WorkspaceDeletionState::Blocked,
                &[],
                &[blocker],
                Some("cleanup_unavailable"),
            )
            .unwrap();
        let saved = store
            .workspace_deletion_operation_for_recovery(&op.operation_id)
            .unwrap()
            .unwrap();
        assert_eq!(saved.state, WorkspaceDeletionState::Blocked);
        let b = &saved.blockers[0];
        assert_eq!(b.kind, WorkspaceDeletionBlockerKind::CleanupUnavailable);
        assert_eq!(b.resource_key.as_deref(), Some(key.as_str()));
        assert!(b.message.contains("target lookup (timed_out)"));
        assert!(b.message.contains(&lookup.correlation.to_string()));
    }

    #[test]
    fn workspace_purge_erases_launch_authority_and_publication_evidence_atomically() {
        let (store, owner, workspace_id) = setup();
        let tables = [
            "merge_request_publications",
            "backend_job_reference_migration_jobs",
            "backend_job_reference_migration_targets",
            "core_worker_launch_bindings",
            "core_worker_grant_revocations",
            "core_worker_execution_grants",
            "worker_launch_policy_history",
            "worker_launch_policy_operations",
            "worker_launch_policies",
        ];
        store.with_conn(|conn| {
            let history_guard: String = conn.query_row(
                "SELECT sql FROM sqlite_master WHERE type='trigger' AND name='merge_request_publication_history_no_insert'",
                [], |row| row.get(0),
            )?;
            conn.execute_batch("DROP TRIGGER merge_request_publication_history_no_insert")?;
            for workspace in ["workspace-a", "workspace-b"] {
                conn.execute("INSERT INTO repositories(workspace_id,repository_id,repository_key,kind,provider,uri,created_at,updated_at,source_kind,source_uri,source_fingerprint) VALUES(?1,?1,'main','git','git','file:///main','1','1','file','file:///main','sha256:fixture')", [workspace])?;
                conn.execute("INSERT INTO merge_requests(workspace_id,merge_request_id,repository_id,selector_from,selector_to,state,created_at,updated_at) VALUES(?1,'mr',?1,'source','main','{\"kind\":\"implementation\"}','1','1')", [workspace])?;
                conn.execute("INSERT INTO merge_request_publications VALUES(?1,'publication','mr',?1,'refs/heads/main','approval',1,'{}')", [workspace])?;
                assert!(conn.execute("DELETE FROM merge_request_publications WHERE workspace_id=?1", [workspace]).is_err());
                conn.execute("INSERT INTO worker_launch_policies VALUES(?1,'policy',1,'active','{}','policy-operation')", [workspace])?;
                conn.execute("INSERT INTO worker_launch_policy_history VALUES(?1,'policy','policy-operation',1,'{}')", [workspace])?;
                conn.execute("INSERT INTO worker_launch_policy_operations VALUES(?1,'policy-operation','owner','{}','{}')", [workspace])?;
                conn.execute("INSERT INTO core_worker_execution_grants VALUES(?1,'grant','creation','runtime','worker','{}','policy',1,0)", [workspace])?;
                conn.execute("INSERT INTO core_worker_grant_revocations VALUES(?1,'revoke','owner','grant')", [workspace])?;
                conn.execute("INSERT INTO core_worker_launch_bindings VALUES(?1,'creation','fingerprint','runtime','worker','{}')", [workspace])?;
                conn.execute("INSERT INTO backend_job_reference_migration_targets VALUES(?1,'physical')", [workspace])?;
                conn.execute("INSERT INTO backend_job_reference_migration_jobs VALUES(?1,'legacy-job')", [workspace])?;
            }
            conn.execute_batch(&history_guard)?;
            assert!(conn.execute("INSERT INTO merge_request_publications VALUES('workspace-a','new-publication','mr','workspace-a','refs/heads/main','approval',1,'{}')", []).is_err());
            Ok(())
        }).unwrap();
        let counts = |workspace: &str| {
            store
                .with_conn(|conn| {
                    tables
                        .iter()
                        .map(|table| {
                            conn.query_row(
                                &format!("SELECT COUNT(*) FROM {table} WHERE workspace_id=?1"),
                                [workspace],
                                |row| row.get::<_, i64>(0),
                            )
                            .map_err(Error::from)
                        })
                        .collect::<Result<Vec<_>>>()
                })
                .unwrap()
        };
        assert_eq!(counts("workspace-a"), vec![1; tables.len()]);
        assert_eq!(counts("workspace-b"), vec![1; tables.len()]);
        let preflight = store
            .workspace_deletion_preflight(&owner, &workspace_id)
            .unwrap();
        let operation = store
            .reserve_workspace_deletion(
                &owner,
                &workspace_id,
                &WorkspaceDeletionRequest {
                    operation_id: "delete-launch-authority".into(),
                    expected_workspace_updated_at: preflight.expected_workspace_updated_at,
                    confirmation: "Alpha".into(),
                },
            )
            .unwrap()
            .operation;
        store.with_conn(|conn| {
            conn.execute_batch("CREATE TRIGGER fail_launch_authority_purge BEFORE DELETE ON workspaces BEGIN SELECT RAISE(ABORT,'injected launch authority purge failure'); END;")?;
            Ok(())
        }).unwrap();
        assert!(
            store
                .finalize_workspace_deletion(&operation.operation_id)
                .unwrap_err()
                .to_string()
                .contains("injected launch authority purge failure")
        );
        assert_eq!(counts("workspace-a"), vec![1; tables.len()]);
        assert_eq!(counts("workspace-b"), vec![1; tables.len()]);
        store
            .with_conn(|conn| {
                conn.execute_batch("DROP TRIGGER fail_launch_authority_purge;")?;
                Ok(())
            })
            .unwrap();
        let completed = store
            .finalize_workspace_deletion(&operation.operation_id)
            .unwrap();
        assert_eq!(completed.state, WorkspaceDeletionState::Succeeded);
        assert_eq!(counts("workspace-a"), vec![0; tables.len()]);
        assert_eq!(counts("workspace-b"), vec![1; tables.len()]);
        assert_eq!(
            store
                .finalize_workspace_deletion(&operation.operation_id)
                .unwrap(),
            completed
        );
        store
            .with_conn(|conn| {
                assert_eq!(
                    conn.query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |row| {
                        row.get::<_, i64>(0)
                    })?,
                    0
                );
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn workspace_purge_erases_recording_membership_and_enrollment_data_atomically() {
        let (store, owner, workspace_id) = setup();
        let tables = [
            "backend_job_result_handling",
            "repository_unregistration_receipts",
            "user_notification_changes",
            "user_notifications",
            "backend_job_recording_children",
            "backend_job_recording_chunks",
            "backend_job_recording_inputs",
            "runtime_enrollment_clock",
            "runtime_enrollments",
            "workspace_members",
            "workspace_membership_changes",
            "workspace_membership_operations",
            "external_workdir_cleanup_receipts",
        ];
        // Schema-valid payloads exercise the real purge/FK boundary, not enrollment
        // admission, Job execution or external cleanup. Retired receipts have no live
        // registrations. The current-child link closes the recording cycle.
        store.with_conn(|conn| {
            conn.execute("INSERT INTO accounts(account_id,kind,handle,display_name,created_at,updated_at) VALUES('member','user','member','Member','1','1')", [])?;
            for (workspace, clock) in [("workspace-a", 2000000000_i64), ("workspace-b", 2100000000_i64)] {
                for job in ["host", "child"] {
                    conn.execute("INSERT INTO backend_jobs(workspace_id,job_id,purpose,input_digest,input_ref,request_json,intent_fingerprint,state,current_attempt,created_at,updated_at) VALUES(?1,?2,'finite_recording','digest','saved:input','{}','fingerprint','failed',1,'1','1')", params![workspace,job])?;
                }
                conn.execute("INSERT INTO backend_job_attempts(workspace_id,job_id,attempt_id,attempt,input_digest,state,deadline_at,created_at,updated_at) VALUES(?1,'host','original-attempt',1,'digest','failed','1','1','1')", [workspace])?;
                conn.execute("INSERT INTO backend_job_result_handling(workspace_id,job_id,attempt_id,state,updated_at) VALUES(?1,'host','original-attempt','completed','2')", [workspace])?;
                conn.execute("INSERT INTO repository_unregistration_receipts(workspace_id,operation_key,repository_key,registration_id,registration_json,unregistered_by_account_id,unregistered_at) VALUES(?1,'unregister','main','retired-repo','{}','owner','2')", [workspace])?;
                conn.execute("INSERT INTO user_notifications(workspace_id,account_id,source_domain,source_event_id,target_json,at) VALUES(?1,'member','fixture','same-event','{}','1')", [workspace])?;
                conn.execute("UPDATE user_notifications SET read_at='2' WHERE workspace_id=?1", [workspace])?;
                conn.execute("INSERT INTO backend_job_recording_inputs VALUES(?1,'host','{}',?2,1,2,NULL)", params![workspace,"a".repeat(64)])?;
                conn.execute("INSERT INTO backend_job_recording_chunks VALUES(?1,'host',0,'{}',?2)", params![workspace,"b".repeat(64)])?;
                conn.execute("INSERT INTO backend_job_recording_children VALUES(?1,'host','child')", [workspace])?;
                conn.execute("UPDATE backend_job_recording_inputs SET current_child_job_id='child' WHERE workspace_id=?1", [workspace])?;
                conn.execute("INSERT INTO runtime_enrollment_clock VALUES(?1,?2)", params![workspace,clock])?;
                for (id, state, binding) in [("pending", "pending", None), ("terminal", "approved", Some("retained-binding"))] {
                    conn.execute("INSERT INTO runtime_enrollments VALUES(?1,?2,?3,'{}',?4,?5)", params![workspace,id,clock+60,state,binding])?;
                }
                conn.execute("INSERT INTO workspace_members VALUES(?1,'member','membership')", [workspace])?;
                conn.execute("INSERT INTO workspace_membership_changes VALUES(?1,'membership')", [workspace])?;
                conn.execute("INSERT INTO workspace_membership_operations VALUES(?1,'membership','owner','{}','{}','1')", [workspace])?;
                conn.execute("INSERT INTO external_workdir_cleanup_receipts(workspace_id,grant_id,workdir_id,created_by,cleanup_document,response_json,connection_history_json,retired_at) VALUES(?1,'retired-grant','retired-workdir','owner','{}','{}','[]','1')", [workspace])?;
            }
            assert_eq!(conn.query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |row| row.get::<_,i64>(0))?, 0);
            Ok(())
        }).unwrap();
        let rows = |workspace: &str| {
            store
                .with_conn(|conn| {
                    tables
                        .iter()
                        .map(|table| {
                            let mut statement = conn.prepare(&format!(
                                "SELECT * FROM {table} WHERE workspace_id=?1 ORDER BY rowid"
                            ))?;
                            Ok(statement
                                .query_map([workspace], |row| {
                                    (0..row.as_ref().column_count())
                                        .map(|column| row.get::<_, rusqlite::types::Value>(column))
                                        .collect::<rusqlite::Result<Vec<_>>>()
                                })?
                                .collect::<rusqlite::Result<Vec<_>>>()?)
                        })
                        .collect::<Result<Vec<_>>>()
                })
                .unwrap()
        };
        let guards = || {
            store
                .with_conn(|conn| {
                    Ok(conn
                        .prepare(
                            "SELECT name,sql FROM sqlite_master WHERE type='trigger' ORDER BY name",
                        )?
                        .query_map([], |row| {
                            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                        })?
                        .collect::<rusqlite::Result<Vec<_>>>()?)
                })
                .unwrap()
        };
        let shared_accounts = || {
            store
                .with_conn(|conn| {
                    Ok(conn
                        .prepare("SELECT * FROM accounts ORDER BY account_id")?
                        .query_map([], |row| {
                            (0..row.as_ref().column_count())
                                .map(|column| row.get::<_, rusqlite::types::Value>(column))
                                .collect::<rusqlite::Result<Vec<_>>>()
                        })?
                        .collect::<rusqlite::Result<Vec<_>>>()?)
                })
                .unwrap()
        };
        let accounts_before = shared_accounts();
        let before = rows(&workspace_id);
        let other = rows("workspace-b");
        let original_guards = guards();
        assert!(before.iter().all(|rows| !rows.is_empty()));
        let preflight = store
            .workspace_deletion_preflight(&owner, &workspace_id)
            .unwrap();
        let request = WorkspaceDeletionRequest {
            operation_id: "delete-recording-membership-enrollment".into(),
            expected_workspace_updated_at: preflight.expected_workspace_updated_at,
            confirmation: "Alpha".into(),
        };
        assert!(matches!(
            store.reserve_workspace_deletion("member", &workspace_id, &request),
            Err(Error::WorkspacePermissionDenied(_))
        ));
        assert_eq!(rows(&workspace_id), before);
        let reserved = store
            .reserve_workspace_deletion(&owner, &workspace_id, &request)
            .unwrap()
            .operation;
        store.with_conn(|conn| {
            conn.execute_batch("CREATE TRIGGER fail_scoped_extension_purge BEFORE DELETE ON workspaces BEGIN SELECT RAISE(ABORT,'injected scoped extension purge failure'); END;")?;
            Ok(())
        }).unwrap();
        assert!(
            store
                .finalize_workspace_deletion(&reserved.operation_id)
                .unwrap_err()
                .to_string()
                .contains("injected scoped extension purge failure")
        );
        assert_eq!(rows(&workspace_id), before);
        assert_eq!(rows("workspace-b"), other);
        assert_eq!(shared_accounts(), accounts_before);
        assert_eq!(
            store
                .workspace_deletion_operation(&owner, &reserved.operation_id)
                .unwrap(),
            Some(reserved.clone())
        );
        store
            .with_conn(|conn| {
                conn.execute_batch("DROP TRIGGER fail_scoped_extension_purge;")?;
                Ok(())
            })
            .unwrap();
        assert_eq!(guards(), original_guards);
        let completed = store
            .finalize_workspace_deletion(&reserved.operation_id)
            .unwrap();
        assert_eq!(completed.state, WorkspaceDeletionState::Succeeded);
        assert!(rows(&workspace_id).iter().all(Vec::is_empty));
        assert_eq!(rows("workspace-b"), other);
        assert_eq!(shared_accounts(), accounts_before);
        assert_eq!(guards(), original_guards);
        assert_eq!(
            store
                .finalize_workspace_deletion(&reserved.operation_id)
                .unwrap(),
            completed
        );
        assert_eq!(
            store
                .workspace_deletion_operation(&owner, &reserved.operation_id)
                .unwrap(),
            Some(completed)
        );
        assert!(matches!(
            store.workspace_deletion_operation("member", &reserved.operation_id),
            Err(Error::WorkspacePermissionDenied(_))
        ));
        store.with_conn(|conn| {
            assert_eq!(conn.query_row("SELECT COUNT(*) FROM workspaces WHERE workspace_id=?1", [&workspace_id], |row| row.get::<_,i64>(0))?, 0);
            assert_eq!(conn.query_row("SELECT COUNT(*) FROM accounts WHERE account_id IN ('owner','member')", [], |row| row.get::<_,i64>(0))?, 2);
            assert_eq!(conn.query_row("SELECT COUNT(*) FROM backend_jobs WHERE workspace_id=?1", [&workspace_id], |row| row.get::<_,i64>(0))?, 0);
            assert_eq!(conn.query_row("SELECT COUNT(*) FROM backend_jobs WHERE workspace_id='workspace-b'", [], |row| row.get::<_,i64>(0))?, 2);
            assert_eq!(conn.query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |row| row.get::<_,i64>(0))?, 0);
            assert!(conn.execute("UPDATE backend_job_recording_chunks SET capture_json='[]' WHERE workspace_id='workspace-b'", []).is_err());
            assert!(conn.execute("UPDATE runtime_enrollments SET state='rejected',binding_id=NULL WHERE workspace_id='workspace-b' AND state='approved'", []).is_err());
            Ok(())
        }).unwrap();
    }

    #[test]
    fn subject_permission_tables_are_in_workspace_purge_inventory() {
        let (store, _, _) = setup();
        store
            .with_conn(|conn| {
                for table in [
                    "subject_permission_operations",
                    "subject_permission_enrollments",
                    "subject_permission_tombstones",
                ] {
                    assert!(WORKSPACE_DELETION_PURGE_TABLES.contains(&table));
                    assert_eq!(
                        conn.query_row(
                            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
                            [table],
                            |row| row.get::<_, i64>(0)
                        )?,
                        1
                    );
                }
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn workspace_purge_erases_subject_permission_data_and_restores_guards_after_rollback_and_commit()
     {
        use server_api::authorization::{
            CurrentSubjectPolicy, PermissionReferenceEncoding, SubjectPolicySource,
        };
        use server_api::subject_policy::{
            SubjectPermissionPolicyAction, SubjectPermissionPolicyMutation,
            SubjectPermissionPolicyMutationResponse,
        };

        let (store, owner, workspace_id) = setup();
        let tables = [
            "workspace_configuration_policies",
            "subject_permission_operations",
            "subject_permission_enrollments",
            "subject_permission_tombstones",
        ];
        // Deletion-boundary fixtures retain native enrollment and historical full
        // responses, without invoking native lifecycle or owner API setup.
        store.with_conn(|conn| {
            for workspace in ["workspace-a", "workspace-b"] {
                for subject in ["active-subject", "removed-subject"] {
                    let policy = CurrentSubjectPolicy {
                        change_id: format!("creation-{subject}"),
                        execution: Default::default(),
                        delegation: Default::default(),
                        legacy_constraints: None,
                        reference_encoding: PermissionReferenceEncoding::FeatureSetsV2,
                    };
                    let enrollment = SubjectPolicySource::Feature(policy.clone());
                    let removed = subject == "removed-subject";
                    let request = SubjectPermissionPolicyMutation {
                        operation_id: format!("operation-{subject}"),
                        expected_change_id: Some(policy.change_id.clone()),
                        action: if removed { SubjectPermissionPolicyAction::Remove } else {
                            SubjectPermissionPolicyAction::Replace { execution: policy.execution.clone(), delegation: policy.delegation.clone() }
                        },
                    };
                    let mut current = policy;
                    current.change_id = format!("owner-{subject}");
                    let response = SubjectPermissionPolicyMutationResponse {
                        change_id: Some(current.change_id.clone()),
                        policy: (!removed).then_some(current.clone()),
                    };
                    if removed {
                        conn.execute("INSERT INTO subject_permission_tombstones(workspace_id,subject_id,change_id) VALUES(?1,?2,?3)", params![workspace, subject, current.change_id])?;
                    } else {
                        let saved = crate::policy_config::AdoptedSubjectPolicy::from_current(subject, &current);
                        conn.execute("INSERT INTO workspace_configuration_policies(workspace_id,subject_id,policy_json) VALUES(?1,?2,?3)", params![workspace, subject, serde_json::to_string(&saved).unwrap()])?;
                    }
                    conn.execute("INSERT INTO subject_permission_operations(workspace_id,operation_id,subject_id,account_id,request_json,result_json) VALUES(?1,?2,?3,'owner',?4,?5)", params![workspace, request.operation_id, subject, serde_json::to_string(&request).unwrap(), serde_json::to_string(&response).unwrap()])?;
                    conn.execute("INSERT INTO subject_permission_enrollments(workspace_id,subject_id,source_json) VALUES(?1,?2,?3)", params![workspace, subject, serde_json::to_string(&enrollment).unwrap()])?;
                }
            }
            Ok(())
        }).unwrap();
        let rows = |workspace: &str| -> Vec<Vec<Vec<String>>> {
            store
                .with_conn(|conn| {
                    tables
                        .iter()
                        .map(|table| {
                            let mut statement = conn.prepare(&format!(
                                "SELECT * FROM {table} WHERE workspace_id=?1 ORDER BY subject_id"
                            ))?;
                            let rows = statement
                                .query_map([workspace], |row| {
                                    (0..row.as_ref().column_count())
                                        .map(|column| row.get(column))
                                        .collect::<rusqlite::Result<Vec<String>>>()
                                })?
                                .collect::<rusqlite::Result<Vec<_>>>()?;
                            Ok(rows)
                        })
                        .collect()
                })
                .unwrap()
        };
        let guards = || -> Vec<(String, String)> {
            store.with_conn(|conn| {
                Ok(conn.prepare("SELECT name,sql FROM sqlite_master WHERE type='trigger' AND tbl_name IN ('subject_permission_operations','subject_permission_enrollments') ORDER BY name")?
                    .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                    .collect::<rusqlite::Result<Vec<_>>>()?)
            }).unwrap()
        };
        let assert_immutable = |workspace: &str| {
            store
                .with_conn(|conn| {
                    for table in [
                        "subject_permission_operations",
                        "subject_permission_enrollments",
                    ] {
                        for sql in [
                            format!("DELETE FROM {table} WHERE workspace_id=?1"),
                            format!(
                                "UPDATE {table} SET subject_id=subject_id WHERE workspace_id=?1"
                            ),
                        ] {
                            let error = conn.execute(&sql, [workspace]).unwrap_err();
                            assert!(error.to_string().contains("Subject permission"), "{error}");
                        }
                    }
                    Ok(())
                })
                .unwrap();
        };
        let target_before = rows("workspace-a");
        let other_before = rows("workspace-b");
        let guards_before = guards();
        assert_eq!(guards_before.len(), 4);
        assert_immutable("workspace-a");
        assert_immutable("workspace-b");
        let preflight = store
            .workspace_deletion_preflight(&owner, &workspace_id)
            .unwrap();
        let operation = store
            .reserve_workspace_deletion(
                &owner,
                &workspace_id,
                &WorkspaceDeletionRequest {
                    operation_id: "delete-subject-policies".into(),
                    expected_workspace_updated_at: preflight.expected_workspace_updated_at,
                    confirmation: "Alpha".into(),
                },
            )
            .unwrap()
            .operation;
        store.with_conn(|conn| {
            conn.execute_batch("CREATE TRIGGER fail_subject_policy_workspace_purge BEFORE DELETE ON workspaces
                BEGIN
                    SELECT CASE WHEN (SELECT COUNT(*) FROM sqlite_master WHERE type='trigger' AND name IN ('subject_permission_operations_no_update','subject_permission_enrollments_no_update')) != 2
                        THEN RAISE(ABORT,'policy update guards were suspended') END;
                    SELECT RAISE(ABORT,'injected subject policy purge failure');
                END;")?;
            Ok(())
        }).unwrap();
        assert!(
            store
                .finalize_workspace_deletion(&operation.operation_id)
                .unwrap_err()
                .to_string()
                .contains("injected subject policy purge failure")
        );
        assert_eq!(rows("workspace-a"), target_before);
        assert_eq!(rows("workspace-b"), other_before);
        assert_eq!(guards(), guards_before);
        assert_immutable("workspace-a");
        assert_immutable("workspace-b");
        store
            .with_conn(|conn| {
                conn.execute_batch("DROP TRIGGER fail_subject_policy_workspace_purge;")?;
                Ok(())
            })
            .unwrap();
        let completed = store
            .finalize_workspace_deletion(&operation.operation_id)
            .unwrap();
        assert_eq!(completed.state, WorkspaceDeletionState::Succeeded);
        assert!(rows("workspace-a").iter().all(Vec::is_empty));
        assert_eq!(rows("workspace-b"), other_before);
        assert_eq!(guards(), guards_before);
        assert_immutable("workspace-b");
        assert_eq!(
            store
                .finalize_workspace_deletion(&operation.operation_id)
                .unwrap(),
            completed
        );
        assert_eq!(rows("workspace-b"), other_before);
        assert_eq!(guards(), guards_before);
    }

    #[test]
    fn workspace_purge_preserves_other_cases_and_restores_immutability_after_commit_or_rollback() {
        use ticket::TicketBackend;

        for inject_failure in [false, true] {
            let dir = tempdir().expect("tempdir");
            let path = dir.path().join("server.db");
            let (store, owner, workspace_id) =
                seed_workspaces(SqliteWorkspaceStore::open_for_test(&path).expect("store"));
            for workspace in ["workspace-a", "workspace-b"] {
                let backend = ticket::SqliteTicketBackend::open_verified(&path, workspace).unwrap();
                let initial = backend
                    .create_with_snapshot(ticket::NewTicket::new("Case evidence"))
                    .unwrap()
                    .1;
                let initial = backend
                    .edit_item(
                        initial.meta.id.clone().into(),
                        ticket::TicketItemEdit {
                            title: Some("Changed case evidence".into()),
                            ..Default::default()
                        },
                    )
                    .unwrap();
                backend
                    .update_case(
                        &initial.meta.id,
                        ticket::TicketCaseUpdate {
                            expected_content_digest: ticket::ticket_content_digest(&initial),
                            expected_state: initial.meta.workflow_state,
                            expected_closure_operation_key: initial.closure_operation_key,
                            operation_key: "close".into(),
                            action: ticket::TicketCaseAction::Close {
                                reason: ticket::TicketClosureReason::Completed,
                            },
                            explanation: "Requested result satisfied".into(),
                            references: vec![],
                            author: Some("owner".into()),
                        },
                    )
                    .unwrap();
                // Seed only the opaque retained snapshot for the deletion boundary;
                // migration and legacy phase interpretation are tested by the store.
                let snapshot = ticket::TicketLegacyWorkflowSnapshot {
                    workflow_state: "closed".into(),
                    workflow_state_explicit: true,
                    status: "closed".into(),
                    queued_by: None,
                    queued_at: None,
                    resolution: None,
                };
                store
                    .with_conn(|conn| {
                        conn.execute(
                            "INSERT INTO typed_ticket_legacy_workflow_snapshot
                        (workspace_id,ticket_id,snapshot_json) VALUES (?1,?2,?3)",
                            params![
                                workspace,
                                initial.meta.id,
                                serde_json::to_string(&snapshot).unwrap()
                            ],
                        )?;
                        // A result supplies an independent, durable notification source.
                        let result = server_api::TicketImplementationResultRequest {
                            operation_key: "result-operation".into(),
                            kind: server_api::TicketImplementationResultKind::Result,
                            body: "Retained result".into(),
                            merge_request: None,
                        };
                        conn.execute(
                            "INSERT INTO ticket_implementation_results(workspace_id,ticket_id,operation_key,result_id,runtime_id,worker_id,request_json,created_at)
                             VALUES(?1,?2,?3,'result','runtime','child',?4,'2026-01-01T00:00:00Z')",
                            params![workspace, initial.meta.id, result.operation_key, serde_json::to_string(&result).unwrap()],
                        )?;
                        conn.execute("INSERT INTO notification_source_preparation_failures(source_sequence,code) SELECT sequence,'source_lookup_failed' FROM notification_sources WHERE workspace_id=?1 LIMIT 1",[workspace])?;
                        conn.execute("INSERT INTO notification_source_offers(source_sequence,last_offered) SELECT sequence,1 FROM notification_sources WHERE workspace_id=?1 LIMIT 1",[workspace])?;
                        let policy = crate::policy_config::AdoptedSubjectPolicy {
                            reference_encoding: server_api::authorization::PermissionReferenceEncoding::FeatureSetsV2,
                            source: crate::policy_config::SubjectAssignmentSource {
                                subject_id: "retained-subject".into(),
                                execution: Default::default(),
                                delegation: Default::default(),
                            },
                            change_id: "retained-policy-change".into(),
                            legacy_constraints: None,
                        };
                        // Populate schema151 evidence and operation receipts, not just its table inventory.
                        conn.execute("INSERT INTO typed_ticket_related_workers(workspace_id,record_id,ticket_id,runtime_id,worker_id,actor,at,provenance_json,operation_key,input_json,source_context_json) VALUES(?1,'related',?2,'runtime','child','owner','1',?3,'related-operation','{}','{}')", params![workspace, initial.meta.id, r#"{"kind":"added","operation_key":"related-operation"}"#])?;
                        conn.execute("INSERT INTO managed_worker_workdir_operations VALUES(?1,'managed-operation','owner','{}','{}','{}')", [workspace])?;
                        conn.execute("INSERT INTO workspace_configuration_policies VALUES(?1,'retained-subject',?2)", params![workspace, serde_json::to_string(&policy).unwrap()])?;
                        conn.execute("INSERT INTO workspace_configuration_receipts VALUES(?1,'adopt','fingerprint','{}')", [workspace])?;
                        conn.execute("INSERT INTO workspace_configuration_publication_observations(workspace_id,operation_id,stage,runtime_id,outcome) VALUES(?1,'adopt','dispatch','','observed')", [workspace])?;
                        Ok(())
                    })
                    .unwrap();
            }
            let assert_immutable = |workspace: &str| {
                store.with_conn(|conn| {
                    for table in [
                        "typed_ticket_related_workers",
                        "typed_ticket_case_history",
                        "typed_ticket_legacy_workflow_snapshot",
                        "ticket_implementation_results",
                    ] {
                        assert!(conn.execute(&format!("DELETE FROM {table} WHERE workspace_id=?1"), [workspace]).is_err());
                        assert!(conn.execute(&format!("UPDATE {table} SET ticket_id=ticket_id WHERE workspace_id=?1"), [workspace]).is_err());
                    }
                    for (table, column) in [
                        ("workspace_configuration_publication_observations", "stage"),
                        ("workspace_configuration_receipts", "request_fingerprint"),
                    ] {
                        assert!(conn.execute(&format!("DELETE FROM {table} WHERE workspace_id=?1"), [workspace]).is_err());
                        assert!(conn.execute(&format!("UPDATE {table} SET {column}={column} WHERE workspace_id=?1"), [workspace]).is_err());
                    }
                    assert!(conn.execute("DELETE FROM notification_source_preparation_failures WHERE source_sequence IN (SELECT sequence FROM notification_sources WHERE workspace_id=?1)",[workspace]).is_err());
                    assert_eq!(conn.query_row("SELECT COUNT(*) FROM notification_source_preparation_failures p JOIN notification_sources s ON s.sequence=p.source_sequence WHERE s.workspace_id=?1",[workspace],|r|r.get::<_,i64>(0))?,1);
                    assert!(conn.execute("DELETE FROM typed_tickets WHERE workspace_id=?1", [workspace]).is_err(),
                        "ordinary Ticket deletion must not cascade away case evidence");
                    Ok(())
                }).unwrap();
            };
            let related_guards = || {
                store.with_conn(|conn| {
                    let mut statement = conn.prepare("SELECT name, sql FROM sqlite_master WHERE type='trigger' AND tbl_name='typed_ticket_related_workers' ORDER BY name")?;
                    Ok(statement.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?.collect::<std::result::Result<Vec<_>, _>>()?)
                }).unwrap()
            };
            let original_guards = related_guards();
            assert_eq!(original_guards.len(), 3);
            assert_immutable("workspace-a");
            assert_immutable("workspace-b");
            let preflight = store
                .workspace_deletion_preflight(&owner, &workspace_id)
                .unwrap();
            let operation = store
                .reserve_workspace_deletion(
                    &owner,
                    &workspace_id,
                    &WorkspaceDeletionRequest {
                        operation_id: "delete-cases".into(),
                        expected_workspace_updated_at: preflight.expected_workspace_updated_at,
                        confirmation: "Alpha".into(),
                    },
                )
                .unwrap()
                .operation;
            let tables = [
                "typed_ticket_related_workers",
                "managed_worker_workdir_operations",
                "workspace_configuration_publication_observations",
                "workspace_configuration_policies",
                "workspace_configuration_receipts",
                "typed_ticket_case_history",
                "typed_ticket_case_metadata",
                "typed_ticket_legacy_workflow_snapshot",
                "ticket_implementation_results",
            ];
            let other_before: Vec<Vec<rusqlite::types::Value>> = store
                .with_conn(|conn| {
                    tables
                        .iter()
                        .map(|table| {
                            conn.query_row(
                                &format!("SELECT * FROM {table} WHERE workspace_id='workspace-b'"),
                                [],
                                |row| {
                                    (0..row.as_ref().column_count())
                                        .map(|column| row.get::<_, rusqlite::types::Value>(column))
                                        .collect::<std::result::Result<Vec<_>, _>>()
                                },
                            )
                            .map_err(Into::into)
                        })
                        .collect()
                })
                .unwrap();
            if inject_failure {
                store
                    .with_conn(|conn| {
                        conn.execute_batch(
                            "CREATE TRIGGER reject_workspace_purge BEFORE DELETE ON workspaces
                        BEGIN SELECT RAISE(ABORT, 'injected purge failure'); END;",
                        )?;
                        Ok(())
                    })
                    .unwrap();
                assert!(
                    store
                        .finalize_workspace_deletion(&operation.operation_id)
                        .is_err()
                );
                assert_eq!(
                    related_guards(),
                    original_guards,
                    "rollback restores exact immutable guards"
                );
                assert_immutable("workspace-a");
                assert_immutable("workspace-b");
                store
                    .with_conn(|conn| {
                        for table in tables {
                            let count: i64 = conn.query_row(
                                &format!(
                                    "SELECT COUNT(*) FROM {table} WHERE workspace_id='workspace-a'"
                                ),
                                [],
                                |row| row.get(0),
                            )?;
                            assert_eq!(count, 1, "rollback must restore {table}");
                        }
                        conn.execute_batch("DROP TRIGGER reject_workspace_purge;")?;
                        Ok(())
                    })
                    .unwrap();
                assert_ne!(
                    store
                        .workspace_deletion_operation_for_recovery(&operation.operation_id)
                        .unwrap()
                        .unwrap()
                        .state,
                    WorkspaceDeletionState::Succeeded
                );
            }
            let completed = store
                .finalize_workspace_deletion(&operation.operation_id)
                .unwrap();
            assert_eq!(completed.state, WorkspaceDeletionState::Succeeded);
            assert_eq!(
                store
                    .finalize_workspace_deletion(&operation.operation_id)
                    .unwrap(),
                completed
            );
            assert_eq!(
                related_guards(),
                original_guards,
                "commit restores exact immutable guards"
            );
            assert_immutable("workspace-b");
            store
                .with_conn(|conn| {
                    assert_eq!(
                        conn.query_row(
                            "SELECT COUNT(*) FROM pragma_foreign_key_check",
                            [],
                            |row| row.get::<_, i64>(0)
                        )?,
                        0
                    );
                    for (table, before) in tables.iter().zip(&other_before) {
                        let count: i64 = conn.query_row(
                            &format!(
                                "SELECT COUNT(*) FROM {table} WHERE workspace_id='workspace-a'"
                            ),
                            [],
                            |row| row.get(0),
                        )?;
                        assert_eq!(count, 0, "purge must remove {table}");
                        let after: Vec<rusqlite::types::Value> = conn.query_row(
                            &format!("SELECT * FROM {table} WHERE workspace_id='workspace-b'"),
                            [],
                            |row| {
                                (0..row.as_ref().column_count())
                                    .map(|column| row.get::<_, rusqlite::types::Value>(column))
                                    .collect::<std::result::Result<Vec<_>, _>>()
                            },
                        )?;
                        assert_eq!(
                            &after, before,
                            "other Workspace {table} evidence must remain unchanged"
                        );
                    }
                    Ok(())
                })
                .unwrap();
        }
    }

    #[test]
    fn workspace_purge_removes_plugin_references_and_catalog_without_cross_workspace_loss() {
        let position = |table| {
            WORKSPACE_DELETION_PURGE_TABLES
                .iter()
                .position(|name| *name == table)
                .unwrap()
        };
        assert!(position("plugin_service_recovery_audit") < position("plugin_service_consumers"));
        assert!(position("plugin_service_consumers") < position("plugin_service_released_proofs"));
        assert!(position("plugin_service_consumers") < position("plugin_execution_plans"));
        assert!(position("plugin_service_consumers") < position("plugin_installations"));
        let (store, owner, workspace_id) = setup();
        for workspace in ["workspace-a", "workspace-b"] {
            store.with_conn(|conn| {
                let digest = format!("sha256:{}", "a".repeat(64));
                conn.execute("INSERT INTO plugin_installations VALUES(?1,'installation','alias','package','operation',0)", [workspace])?;
                conn.execute("INSERT INTO plugin_artifacts VALUES(?1,'installation',?2,?2,'1',1,'{}',0,NULL)", params![workspace,digest])?;
                conn.execute("INSERT INTO plugin_uploads VALUES(?1,'upload','actor',9999999999,?2,1,'{}')", params![workspace,digest])?;
                conn.execute("INSERT INTO plugin_operations VALUES(?1,'operation','actor','install','key',?2,'{}')", params![workspace,"f".repeat(64)])?;
                for kind in ["config","pending","active","restorable"] {
                    conn.execute("INSERT INTO plugin_references VALUES(?1,?2,'owner','installation',?3)", params![workspace,kind,digest])?;
                }
                conn.execute("INSERT INTO plugin_execution_plans VALUES(?1,'plan','actor','create',?2,'{}','active')", params![workspace,digest])?;
                conn.execute("INSERT INTO plugin_invocations(workspace_id,invocation_id,plan_id,plan_fingerprint,installation_id,runtime_id,worker_id,execution_json,consumer_key,consumer_json,created_at_ms,expires_at_ms) VALUES(?1,'invocation','plan',?2,'installation','runtime','worker','{}','[\"tool_call\",\"call\"]','{}',1,1000)", params![workspace,digest])?;
                conn.execute("INSERT INTO plugin_effect_receipts(workspace_id,invocation_id,effect_key,fingerprint,admitted_at_ms,state,error_json) VALUES(?1,'invocation','key',?2,2,'pending',?3)", params![workspace,digest,r#"{"code":"indeterminate","effect":"indeterminate","diagnostic_id":"safe"}"#])?;
                conn.execute("INSERT INTO plugin_service_consumers(workspace_id,consumer_id,runtime_id,worker_id,installation_id,plan_id,service_name,subscriptions_json,cursor) VALUES(?1,'consumer','runtime','worker','installation','plan','service','[\"changed\",\"deleted\"]',1)", [workspace])?;
                conn.execute("INSERT INTO plugin_service_released_proofs(workspace_id,consumer_id,lease_token,released_at_ms) VALUES(?1,'consumer','released-token',2)", [workspace])?;
                conn.execute("INSERT INTO plugin_service_recovery_audit(workspace_id,operation_key,consumer_id,fingerprint,actor,reason,action_json,at_ms) VALUES(?1,'recovery','consumer','fingerprint','owner','Explicit recovery','{}',3)", [workspace])?;
                conn.execute("INSERT INTO plugin_service_retention(workspace_id,removed_through) VALUES(?1,1)", [workspace])?;
                conn.execute("INSERT INTO typed_ticket_service_outbox(event_id,workspace_id,ticket_id,event_type,occurred_at,domain_event_ref,content_digest,correlation_id,causation_id) VALUES(?1,?2,'deleted-ticket','deleted','2026-01-01T00:00:00Z','deleted-ticket:0',?3,'correlation','causation')", params![if workspace == "workspace-a" { "a".repeat(32) } else { "b".repeat(32) },workspace,"c".repeat(64)])?;
                for table in ["plugin_effect_receipts", "plugin_invocations", "plugin_execution_plans"] {
                    assert!(conn.execute(&format!("DELETE FROM {table} WHERE workspace_id=?1"), [workspace]).is_err());
                }
                Ok(())
            }).unwrap();
        }
        let counts = |workspace: &str| {
            store
                .with_conn(|conn| {
                    [
                        "plugin_service_recovery_audit",
                        "plugin_service_consumers",
                        "plugin_service_released_proofs",
                        "plugin_service_retention",
                        "typed_ticket_service_outbox",
                        "plugin_effect_receipts",
                        "plugin_invocations",
                        "plugin_execution_plans",
                        "plugin_references",
                        "plugin_operations",
                        "plugin_uploads",
                        "plugin_artifacts",
                        "plugin_installations",
                    ]
                    .map(|table| {
                        Ok(conn.query_row(
                            &format!("SELECT count(*) FROM {table} WHERE workspace_id=?1"),
                            [workspace],
                            |r| r.get::<_, i64>(0),
                        )?)
                    })
                    .into_iter()
                    .collect::<Result<Vec<_>>>()
                })
                .unwrap()
        };
        let service_rows = |workspace: &str| {
            store
                .with_conn(|conn| {
                    [
                        "plugin_service_recovery_audit",
                        "plugin_service_consumers",
                        "plugin_service_released_proofs",
                        "plugin_service_retention",
                        "typed_ticket_service_outbox",
                    ]
                    .map(|table| {
                        let mut statement = conn.prepare(&format!(
                            "SELECT * FROM {table} WHERE workspace_id=?1 ORDER BY 1"
                        ))?;
                        let columns = statement.column_count();
                        let rows = statement
                            .query_map([workspace], |row| {
                                (0..columns)
                                    .map(|index| row.get::<_, rusqlite::types::Value>(index))
                                    .collect::<rusqlite::Result<Vec<_>>>()
                            })?
                            .collect::<rusqlite::Result<Vec<_>>>()?;
                        Ok(rows)
                    })
                    .into_iter()
                    .collect::<Result<Vec<_>>>()
                })
                .unwrap()
        };
        let service_guards = || {
            store
                .with_conn(|conn| {
                    let mut statement = conn.prepare(
                        "SELECT name,sql FROM sqlite_schema WHERE type='trigger'
                         AND tbl_name IN ('plugin_service_consumers',
                             'plugin_service_released_proofs','plugin_service_recovery_audit')
                         ORDER BY name",
                    )?;
                    let guards = statement
                        .query_map([], |row| {
                            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                        })?
                        .collect::<rusqlite::Result<Vec<_>>>()?;
                    Ok(guards)
                })
                .unwrap()
        };
        let assert_service_retained = |workspace: &str| {
            store
                .with_conn(|conn| {
                    for (table, column) in [
                        ("plugin_service_recovery_audit", "actor"),
                        ("plugin_service_released_proofs", "released_at_ms"),
                    ] {
                        assert!(
                            conn.execute(
                                &format!("DELETE FROM {table} WHERE workspace_id=?1"),
                                [workspace],
                            )
                            .is_err(),
                            "ordinary deletion must retain {table}"
                        );
                        assert!(
                            conn.execute(
                                &format!(
                                    "UPDATE {table} SET {column}={column} WHERE workspace_id=?1"
                                ),
                                [workspace],
                            )
                            .is_err(),
                            "ordinary updates must not rewrite {table}"
                        );
                    }
                    Ok(())
                })
                .unwrap();
        };
        let guards_before = service_guards();
        let target_service_before = service_rows("workspace-a");
        let other_service_before = service_rows("workspace-b");
        assert_service_retained("workspace-a");
        assert_service_retained("workspace-b");
        let other = counts("workspace-b");
        assert_eq!(
            counts("workspace-a"),
            vec![1, 1, 1, 1, 1, 1, 1, 1, 4, 1, 1, 1, 1]
        );
        let preflight = store
            .workspace_deletion_preflight(&owner, &workspace_id)
            .unwrap();
        let operation = store
            .reserve_workspace_deletion(
                &owner,
                &workspace_id,
                &WorkspaceDeletionRequest {
                    operation_id: "purge-plugins".into(),
                    expected_workspace_updated_at: preflight.expected_workspace_updated_at,
                    confirmation: "Alpha".into(),
                },
            )
            .unwrap()
            .operation;
        store.with_conn(|conn| {
            conn.execute_batch("CREATE TRIGGER plugin_purge_failure BEFORE DELETE ON workspaces WHEN OLD.workspace_id='workspace-a' BEGIN SELECT RAISE(ABORT,'injected purge failure'); END;")?;
            Ok(())
        }).unwrap();
        let error = store
            .finalize_workspace_deletion(&operation.operation_id)
            .unwrap_err();
        assert!(
            error.to_string().contains("injected purge failure"),
            "{error}"
        );
        assert_eq!(
            counts("workspace-a"),
            vec![1, 1, 1, 1, 1, 1, 1, 1, 4, 1, 1, 1, 1]
        );
        assert_eq!(counts("workspace-b"), other);
        assert_eq!(service_rows("workspace-a"), target_service_before);
        assert_eq!(service_rows("workspace-b"), other_service_before);
        assert_eq!(service_guards(), guards_before);
        assert_service_retained("workspace-a");
        assert_service_retained("workspace-b");
        store
            .with_conn(|conn| {
                crate::plugin_host::verify_receipt_schema(conn)?;
                conn.execute_batch("DROP TRIGGER plugin_purge_failure")?;
                Ok(())
            })
            .unwrap();
        let completed = store
            .finalize_workspace_deletion(&operation.operation_id)
            .unwrap();
        assert_eq!(completed.state, WorkspaceDeletionState::Succeeded);
        assert_eq!(
            store
                .finalize_workspace_deletion(&operation.operation_id)
                .unwrap(),
            completed
        );
        assert_eq!(counts("workspace-a"), vec![0; 13]);
        assert_eq!(counts("workspace-b"), other);
        assert_eq!(service_rows("workspace-b"), other_service_before);
        assert_eq!(service_guards(), guards_before);
        assert_service_retained("workspace-b");
        store
            .with_conn(|conn| {
                crate::plugin_host::verify_receipt_schema(conn)?;
                assert_eq!(
                    conn.query_row("PRAGMA integrity_check", [], |row| row.get::<_, String>(0))?,
                    "ok"
                );
                assert!(
                    conn.execute(
                        "DELETE FROM plugin_effect_receipts WHERE workspace_id='workspace-b'",
                        []
                    )
                    .is_err()
                );
                assert_eq!(
                    conn.query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| r
                        .get::<_, i64>(
                        0
                    ))?,
                    0
                );
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn workspace_purge_removes_subject_deletion_snapshots_and_preserves_other_workspace() {
        let (store, owner, workspace_id) = setup();
        let tables = [
            "subject_deletion_removals",
            "subject_deletion_allocations",
            "subject_deletion_jobs",
            "subject_deletion_workers",
            "subject_deletions",
            "worker_removal_operations",
        ];
        // Check the explicit FK ordering as well as execution (the purge defers FKs).
        let position = |table| {
            WORKSPACE_DELETION_PURGE_TABLES
                .iter()
                .position(|name| *name == table)
                .unwrap()
        };
        for child in &tables[..4] {
            assert!(position(*child) < position("subject_deletions"));
        }
        assert!(position("subject_deletion_removals") < position("subject_deletion_workers"));
        assert!(position("subject_deletion_removals") < position("worker_removal_operations"));
        assert!(position("subject_deletion_workers") < position("worker_removal_operations"));
        for workspace in ["workspace-a", "workspace-b"] {
            store.with_conn(|conn| {
                conn.execute("INSERT INTO worker_removal_operations(
                    operation_id,plan_id,input_fingerprint,workspace_id,runtime_id,worker_id,
                    worker_updated_at,policy_id,policy_digest,session_disposition,metadata_disposition,
                    archive_retention_kind,diagnostics_disposition,blockers_json,state,reason,created_at,updated_at)
                    VALUES(?1,?1,'fingerprint',?1,'runtime','worker','1','policy','digest',
                        'purge','purge','forever','purge','[]','executing','removed','1','1')", [workspace])?;
                conn.execute("INSERT INTO subject_deletions(workspace_id,subject_id,operation_id,completed,jobs_erased)
                    VALUES(?1,'subject','subject-delete',1,1)", [workspace])?;
                conn.execute("INSERT INTO subject_deletion_workers(workspace_id,subject_id,runtime_id,worker_id,is_job,prior_removal_operation_id,originals_absent)
                    VALUES(?1,'subject','runtime','worker',1,NULL,0)", [workspace])?;
                conn.execute("INSERT INTO subject_deletion_removals(workspace_id,subject_id,runtime_id,worker_id,operation_id,input_fingerprint,request_json)
                    VALUES(?1,'subject','runtime','worker',?1,'fingerprint',json_object('operation_id',?1,'input_fingerprint','fingerprint'))", [workspace])?;
                // Settle canonical removal so Workspace deletion's independent
                // preflight is unblocked; the reconciliation row still needs purge.
                conn.execute("UPDATE worker_removal_operations SET state='succeeded' WHERE operation_id=?1", [workspace])?;
                conn.execute("INSERT INTO subject_deletion_jobs VALUES(?1,'subject','job')", [workspace])?;
                conn.execute("INSERT INTO subject_deletion_allocations VALUES(?1,'subject','allocation')", [workspace])?;
                Ok(())
            }).unwrap();
        }
        let rows = |workspace: &str| {
            store
                .with_conn(|conn| {
                    tables
                        .iter()
                        .map(|table| {
                            let mut statement = conn
                                .prepare(&format!("SELECT * FROM {table} WHERE workspace_id=?1"))?;
                            let count = statement.column_count();
                            Ok(statement
                                .query_map([workspace], |row| {
                                    (0..count)
                                        .map(|index| row.get::<_, rusqlite::types::Value>(index))
                                        .collect::<rusqlite::Result<Vec<_>>>()
                                })?
                                .collect::<rusqlite::Result<Vec<_>>>()?)
                        })
                        .collect::<Result<Vec<_>>>()
                })
                .unwrap()
        };
        let before = rows("workspace-a");
        let other = rows("workspace-b");
        assert!(before.iter().all(|table| table.len() == 1));
        let preflight = store
            .workspace_deletion_preflight(&owner, &workspace_id)
            .unwrap();
        let operation = store
            .reserve_workspace_deletion(
                &owner,
                &workspace_id,
                &WorkspaceDeletionRequest {
                    operation_id: "purge-subject-snapshots".into(),
                    expected_workspace_updated_at: preflight.expected_workspace_updated_at,
                    confirmation: "Alpha".into(),
                },
            )
            .unwrap()
            .operation;
        store
            .with_conn(|conn| {
                conn.execute_batch(
                    "CREATE TRIGGER reject_subject_snapshot_purge BEFORE DELETE ON workspaces
                BEGIN SELECT RAISE(ABORT,'injected purge failure'); END;",
                )?;
                Ok(())
            })
            .unwrap();
        assert!(
            store
                .finalize_workspace_deletion(&operation.operation_id)
                .is_err()
        );
        assert_eq!(
            rows("workspace-a"),
            before,
            "rollback restores snapshots and canonical receipt"
        );
        assert_eq!(rows("workspace-b"), other);
        store
            .with_conn(|conn| {
                conn.execute_batch("DROP TRIGGER reject_subject_snapshot_purge")?;
                Ok(())
            })
            .unwrap();
        let completed = store
            .finalize_workspace_deletion(&operation.operation_id)
            .unwrap();
        assert_eq!(completed.state, WorkspaceDeletionState::Succeeded);
        assert!(rows("workspace-a").iter().all(|table| table.is_empty()));
        assert_eq!(rows("workspace-b"), other);
        assert_eq!(
            store
                .finalize_workspace_deletion(&operation.operation_id)
                .unwrap(),
            completed
        );
        store
            .with_conn(|conn| {
                assert_eq!(
                    conn.query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |row| {
                        row.get::<_, i64>(0)
                    })?,
                    0
                );
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn deletion_is_idempotent_and_removes_workspace_scoped_rows() {
        let (store, owner, workspace_id) = setup();
        store
            .with_conn(|conn| {
                conn.execute(
                    "INSERT INTO worker_mutation_source_proof_jtis (
                        workspace_id, runtime_id, jti, expires_at, consumed_at
                     ) VALUES (?1, 'runtime-a', 'jti-a', 1, '1')",
                    params![workspace_id],
                )?;
                for (workspace, grant, workdir, revoked) in [
                    (workspace_id.as_str(), "config-active", "config-active-wd", 0),
                    (workspace_id.as_str(), "config-revoked", "config-revoked-wd", 1),
                    ("workspace-b", "other-config", "other-config-wd", 0),
                ] {
                    conn.execute(
                        "INSERT INTO workspace_config_grants (workspace_id,grant_id,runtime_id,worker_id,workdir_id,access,revoked,created_by,created_at)
                         VALUES (?1,?2,'runtime-a','worker-a',?3,'read_only',?4,'owner','1')",
                        params![workspace, grant, workdir, revoked],
                    )?;
                }
                Ok(())
            })
            .expect("non-FK scoped audit fixture");
        let preflight = store
            .workspace_deletion_preflight(&owner, &workspace_id)
            .expect("preflight");
        let request = WorkspaceDeletionRequest {
            operation_id: "delete-workspace-a".to_string(),
            expected_workspace_updated_at: preflight.expected_workspace_updated_at,
            confirmation: "Alpha".to_string(),
        };
        let first = store
            .reserve_workspace_deletion(&owner, &workspace_id, &request)
            .expect("reserve");
        assert!(!first.replay);
        assert_eq!(
            store
                .resumable_workspace_deletion_operation_ids()
                .expect("resumable operations"),
            vec![request.operation_id.clone()]
        );
        let replay = store
            .reserve_workspace_deletion(&owner, &workspace_id, &request)
            .expect("replay");
        assert!(replay.replay);
        assert!(matches!(
            store.update_workspace_deletion_operation(
                &request.operation_id,
                WorkspaceDeletionState::Running,
                &vec!["child".to_string(); WORKSPACE_DELETION_MAX_CHILD_OPERATION_IDS + 1],
                &[],
                None,
            ),
            Err(Error::Store(_))
        ));
        let with_child = store
            .append_workspace_deletion_child_operation(&request.operation_id, "child-operation-1")
            .expect("append child operation");
        assert_eq!(
            with_child.child_operation_ids,
            vec!["child-operation-1".to_string()]
        );
        let duplicate = store
            .append_workspace_deletion_child_operation(&request.operation_id, "child-operation-1")
            .expect("append child operation replay");
        assert_eq!(
            duplicate.child_operation_ids,
            with_child.child_operation_ids
        );
        let stale_failure_update = store
            .update_workspace_deletion_operation(
                &request.operation_id,
                WorkspaceDeletionState::Blocked,
                &[],
                &[],
                Some("retryable_failure"),
            )
            .expect("stale failure update");
        assert_eq!(
            stale_failure_update.child_operation_ids,
            with_child.child_operation_ids
        );
        let completed = store
            .finalize_workspace_deletion(&request.operation_id)
            .expect("finalize");
        assert_eq!(completed.state, WorkspaceDeletionState::Succeeded);
        assert_eq!(
            completed.child_operation_ids,
            vec!["child-operation-1".to_string()]
        );
        let replayed = store
            .finalize_workspace_deletion(&request.operation_id)
            .expect("finalize replay");
        assert_eq!(completed, replayed);
        assert!(
            store
                .resumable_workspace_deletion_operation_ids()
                .expect("terminal operations")
                .is_empty()
        );
        let workspace_count: u64 = store
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM workspaces WHERE workspace_id = ?1",
                    params![workspace_id],
                    |row| row.get(0),
                )
                .map_err(Into::into)
            })
            .expect("read");
        assert_eq!(workspace_count, 0);
        let proof_count: u64 = store
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM worker_mutation_source_proof_jtis WHERE workspace_id = ?1",
                    params![workspace_id],
                    |row| row.get(0),
                )
                .map_err(Into::into)
            })
            .expect("scoped audit read");
        assert_eq!(proof_count, 0);
        let grants = store
            .with_conn(|conn| {
                let mut statement = conn.prepare(
                    "SELECT workspace_id,grant_id FROM workspace_config_grants ORDER BY grant_id",
                )?;
                statement
                    .query_map([], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })?
                    .collect::<std::result::Result<Vec<_>, _>>()
                    .map_err(Error::from)
            })
            .expect("config grants purge is Workspace-scoped, including revoked history");
        assert_eq!(
            grants,
            vec![("workspace-b".to_string(), "other-config".to_string())]
        );
    }

    #[test]
    fn owner_confirmation_and_updated_at_are_required_before_reservation() {
        let (store, owner, workspace_id) = setup();
        store.with_conn(|conn| {
            conn.execute(
                "INSERT INTO accounts (account_id, kind, handle, display_name, created_at, updated_at)
                 VALUES ('other', 'user', 'other', 'Other', '1', '1')",
                [],
            )?;
            Ok(())
        }).expect("other account");
        assert!(matches!(
            store.workspace_deletion_preflight("other", &workspace_id),
            Err(Error::WorkspacePermissionDenied(_))
        ));

        let preflight = store
            .workspace_deletion_preflight(&owner, &workspace_id)
            .expect("preflight");
        let mut request = WorkspaceDeletionRequest {
            operation_id: "delete-alpha-guarded".to_string(),
            expected_workspace_updated_at: "stale".to_string(),
            confirmation: "Alpha".to_string(),
        };
        assert!(matches!(
            store.reserve_workspace_deletion(&owner, &workspace_id, &request),
            Err(Error::WorkspaceConfigConflict(_))
        ));
        let mut other_operation = request.clone();
        other_operation.operation_id = "delete-alpha-other-operation".to_string();
        assert_ne!(
            request_fingerprint(&owner, &workspace_id, &request),
            request_fingerprint(&owner, &workspace_id, &other_operation)
        );
        request.expected_workspace_updated_at = preflight.expected_workspace_updated_at;
        request.confirmation = "delete Alpha".to_string();
        assert!(matches!(
            store.reserve_workspace_deletion(&owner, &workspace_id, &request),
            Err(Error::InvalidInput(_))
        ));
    }

    #[test]
    fn incomplete_worker_create_and_pending_workdir_create_block_without_orphans() {
        let (store, owner, workspace_id) = setup();
        let source = server_api::RepositorySource {
            kind: server_api::RepositorySourceKind::LocalPath,
            uri: "/repo/pending".into(),
        };
        store
            .upsert_repository(&crate::store::RepositoryRecord {
                workspace_id: workspace_id.clone(),
                repository_id: "repository-pending".into(),
                repository_key: "main".into(),
                kind: "git".into(),
                provider: Some("git".into()),
                source_fingerprint: crate::repository_source::repository_source_fingerprint(
                    &source,
                ),
                source,
                default_ref: Some("develop".into()),
                observed_status: server_api::RepositoryObservedStatus::Unverified,
                observed_at: None,
                created_at: "1".into(),
                updated_at: "1".into(),
            })
            .expect("registered Repository for pending Workdir create");
        store
            .with_conn(|conn| {
                conn.execute(
                    "INSERT INTO worker_create_reservations (
                        workspace_id, allocation_key, worker_id, runtime_id,
                        create_fingerprint, state, created_at, updated_at
                     ) VALUES (?1, 'allocation', 'worker-pending', 'runtime-a',
                               'fingerprint', 'created', '1', '1')",
                    params![workspace_id],
                )?;
                conn.execute(
                    "INSERT INTO workdir_create_operations (
                        workspace_id, operation_id, request_fingerprint, repository_id,
                        selector, requested_runtime_id, resolved_runtime_id,
                        config_projection_digest, working_directory_id, state, created_at, updated_at
                     ) VALUES (
                        ?1, 'workdir-create', 'fingerprint', 'repository-pending',
                        'develop', 'runtime-a', 'runtime-a',
                        'projection', 'workdir-pending', 'pending', '1', '1'
                     )",
                    params![workspace_id],
                )?;
                Ok(())
            })
            .expect("pending creation fixtures");
        let preflight = store
            .workspace_deletion_preflight(&owner, &workspace_id)
            .expect("preflight");
        assert!(!preflight.can_delete);
        assert!(
            preflight
                .blockers
                .iter()
                .any(|blocker| blocker.message.contains("Worker creation reservations"))
        );
        assert!(
            preflight
                .blockers
                .iter()
                .any(|blocker| blocker.message.contains("Workdir creation operations"))
        );
        let request = WorkspaceDeletionRequest {
            operation_id: "delete-with-pending-creates".to_string(),
            expected_workspace_updated_at: preflight.expected_workspace_updated_at,
            confirmation: "Alpha".to_string(),
        };
        assert!(matches!(
            store.reserve_workspace_deletion(&owner, &workspace_id, &request),
            Err(Error::WorkspaceConfigConflict(_))
        ));
        assert!(
            store
                .workspace_deletion_operation_for_recovery(&request.operation_id)
                .expect("operation lookup")
                .is_none()
        );

        store
            .with_conn(|conn| {
                conn.execute(
                    "INSERT INTO worker_registry (
                        workspace_id, runtime_id, worker_id, display_name,
                        created_at, updated_at, retention_state
                     ) VALUES (?1, 'runtime-a', 'worker-pending', 'Created worker', '1', '1', 'normal')",
                    params![workspace_id],
                )?;
                Ok(())
            })
            .expect("finalized worker creation");
        store
            .finish_workdir_create_operation(
                &workspace_id,
                "workdir-create",
                "fingerprint",
                false,
                Some("materialization did not create a Workdir"),
                "2",
            )
            .expect("terminalized Workdir creation without materialization");
        let reconciled = store
            .workspace_deletion_preflight(&owner, &workspace_id)
            .expect("reconciled preflight");
        assert!(
            !reconciled
                .blockers
                .iter()
                .any(|blocker| blocker.message.contains("Worker creation reservations"))
        );
        assert!(
            !reconciled
                .blockers
                .iter()
                .any(|blocker| blocker.message.contains("Workdir creation operations"))
        );
        assert_eq!(reconciled.resources.workdirs, 0);
    }

    #[test]
    fn worker_registry_removal_terminalizes_created_reservation() {
        let (store, owner, workspace_id) = setup();
        store
            .with_conn(|conn| {
                conn.execute(
                    "INSERT INTO worker_create_reservations (
                        workspace_id, allocation_key, worker_id, runtime_id,
                        create_fingerprint, state, created_at, updated_at
                     ) VALUES (?1, 'allocation', 'worker-created', 'runtime-a',
                               'fingerprint', 'created', '1', '1')",
                    params![workspace_id],
                )?;
                conn.execute(
                    "INSERT INTO worker_registry (
                        workspace_id, runtime_id, worker_id, display_name,
                        created_at, updated_at, retention_state
                     ) VALUES (?1, 'runtime-a', 'worker-created', 'Created worker', '1', '1', 'normal')",
                    params![workspace_id],
                )?;
                Ok(())
            })
            .expect("created worker fixture");
        let before = store
            .workspace_deletion_preflight(&owner, &workspace_id)
            .expect("preflight before removal");
        assert!(
            !before
                .blockers
                .iter()
                .any(|blocker| blocker.message.contains("Worker creation reservations"))
        );

        assert!(
            !store
                .delete_worker_registry(
                    &workspace_id,
                    &worker_runtime::identity::RuntimeWorkerRef {
                        runtime_id: "runtime-a".to_string(),
                        worker_id: "worker-created".to_string(),
                    },
                )
                .expect("remove worker registry")
                .changes
                .is_empty()
        );
        let state: String = store
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT state FROM worker_create_reservations
                     WHERE workspace_id = ?1 AND allocation_key = 'allocation'",
                    params![workspace_id],
                    |row| row.get(0),
                )
                .map_err(Into::into)
            })
            .expect("reservation state");
        assert_eq!(state, "removed");
        let after = store
            .workspace_deletion_preflight(&owner, &workspace_id)
            .expect("preflight after removal");
        assert!(
            !after
                .blockers
                .iter()
                .any(|blocker| blocker.message.contains("Worker creation reservations"))
        );
    }

    #[test]
    fn pinned_worker_blocks_preflight_before_operation_reservation() {
        let (store, owner, workspace_id) = setup();
        store
            .with_conn(|conn| {
                conn.execute(
                    "INSERT INTO worker_registry (
                        workspace_id, runtime_id, worker_id, display_name,
                        created_at, updated_at, retention_state
                     ) VALUES (?1, 'runtime-a', 'worker-a', 'Pinned worker', '1', '1', 'pinned')",
                    params![workspace_id],
                )?;
                Ok(())
            })
            .expect("worker");
        let preflight = store
            .workspace_deletion_preflight(&owner, &workspace_id)
            .expect("preflight");
        assert!(!preflight.can_delete);
        assert!(preflight.blockers.iter().any(|blocker| {
            blocker.kind == WorkspaceDeletionBlockerKind::RetentionHold
                && blocker.resource_key.as_deref() == Some("Pinned worker")
        }));
        let request = WorkspaceDeletionRequest {
            operation_id: "delete-pinned".to_string(),
            expected_workspace_updated_at: preflight.expected_workspace_updated_at,
            confirmation: "Alpha".to_string(),
        };
        assert!(matches!(
            store.reserve_workspace_deletion(&owner, &workspace_id, &request),
            Err(Error::WorkspaceConfigConflict(_))
        ));
    }

    #[test]
    fn preflight_counts_complete_inventory_and_bounds_blocker_projection() {
        let (store, owner, workspace_id) = setup();
        store
            .with_conn(|conn| {
                conn.execute(
                    "WITH RECURSIVE seq(value) AS (
                        SELECT 1 UNION ALL SELECT value + 1 FROM seq WHERE value < 10001
                     )
                     INSERT INTO worker_registry (
                        workspace_id, runtime_id, worker_id, display_name,
                        created_at, updated_at, retention_state
                     )
                     SELECT ?1, 'runtime-a', 'worker-' || value, 'Pinned ' || value,
                            '1', '1', 'pinned'
                     FROM seq",
                    params![workspace_id],
                )?;
                Ok(())
            })
            .expect("worker inventory");
        let preflight = store
            .workspace_deletion_preflight(&owner, &workspace_id)
            .expect("preflight");
        assert_eq!(preflight.resources.workers, 10_001);
        assert_eq!(preflight.blockers.len(), WORKSPACE_DELETION_MAX_BLOCKERS);
        assert!(preflight.blockers.iter().any(|blocker| {
            blocker
                .message
                .contains("Additional deletion blockers exist")
        }));
    }

    #[test]
    fn last_accessible_workspace_and_updated_at_conflicts_fail_closed() {
        let (store, owner, workspace_id) = setup();
        let other = "workspace-b";
        let preflight = store
            .workspace_deletion_preflight(&owner, other)
            .expect("preflight");
        store
            .finalize_workspace_deletion(
                &store
                    .reserve_workspace_deletion(
                        &owner,
                        other,
                        &WorkspaceDeletionRequest {
                            operation_id: "delete-beta".to_string(),
                            expected_workspace_updated_at: preflight.expected_workspace_updated_at,
                            confirmation: "Beta".to_string(),
                        },
                    )
                    .expect("reserve")
                    .operation
                    .operation_id,
            )
            .expect("delete beta");
        let blocked = store
            .workspace_deletion_preflight(&owner, &workspace_id)
            .expect("blocked");
        assert!(!blocked.can_delete);
        assert_eq!(
            blocked.blockers[0].kind,
            WorkspaceDeletionBlockerKind::LastAccessibleWorkspace
        );
    }
}
