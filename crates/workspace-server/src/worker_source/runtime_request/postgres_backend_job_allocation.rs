//! Catalog half of original Job allocation recovery. A reservation is evidence
//! of the original intent, not proof that the Runtime accepted or stopped it.

use super::{
    backend_job_execution::bind_registered_worker,
    backend_jobs,
    catalog::PostgresCatalog,
    feature_worker_launch,
    subject_lifecycle::{LegacySubjectUse, require_unfenced_subject_use},
    unavailable,
};
use crate::backend_job::{
    BackendJobAttemptRecord, BackendJobAttemptState, BackendJobState, MemoryJobOrigin,
    allocation_key, validate_current_allocation_intent,
};
use crate::backend_job_host_effects::JobHostOwner;
use crate::hosts::{RemoteWorkerRuntime, WorkspaceWorkerRuntime};
use crate::store::WorkspaceRuntimeBinding;
use crate::{Error, Result};
use chrono::{SecondsFormat, Utc};
use tokio_postgres::Transaction;
use worker_runtime::catalog::BackendJobExecutionBinding;
use worker_runtime::identity::{RuntimeWorkerRef, WorkerId};

/// A changed projection is a definite refusal before the create INSERT. Other
/// conflicts (in particular an existing reservation) are not this evidence.
pub(crate) enum JobWorkerReservation {
    Reserved(crate::hosts::WorkerCreateBinding),
    ProjectionChanged,
}

impl JobWorkerReservation {
    pub(crate) fn projection_changed_error() -> Error {
        Error::RepositoryConflict("Workspace Job Profile changed before allocation".into())
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct OriginalJobAllocation {
    pub(super) worker: RuntimeWorkerRef,
    pub(super) create_fingerprint: String,
    binding: BackendJobExecutionBinding,
    created_at: String,
    frozen_profile: Option<String>,
}

pub(super) async fn read_original_job_allocation(
    tx: &Transaction<'_>,
    workspace: &str,
    job_id: &str,
) -> Result<Option<OriginalJobAllocation>> {
    if backend_jobs::is_subject_job_fenced(tx, workspace, job_id).await?
        || backend_jobs::is_legacy_job(tx, workspace, job_id).await?
    {
        return Ok(None);
    }
    let Some((job, attempt)) =
        backend_jobs::read_current_job_attempt(tx, workspace, job_id).await?
    else {
        return Ok(None);
    };
    if job.state != BackendJobState::Pending
        || attempt.state != BackendJobAttemptState::Dispatching
        || attempt.worker.is_some()
        || attempt.runtime_run_id.is_some()
    {
        return Ok(None);
    }
    validate_current_allocation_intent(workspace, &job, &attempt)?;
    let key = allocation_key(&attempt.attempt_id);
    let Some(row) = tx
        .query_opt(
            "SELECT r.runtime_id,r.worker_id,r.create_fingerprint,r.state,r.singleton_key,r.singleton_generation,
                    w.retention_state,r.created_at,r.request_fingerprint
               FROM worker_create_reservations r LEFT JOIN worker_registry w
               USING (workspace_id,runtime_id,worker_id)
              WHERE r.workspace_id=$1 AND r.allocation_key=$2 FOR SHARE OF r",
            &[&workspace, &key],
        )
        .await
        .map_err(unavailable)?
    else {
        return Ok(None);
    };
    let state: &str = row.try_get(3).map_err(unavailable)?;
    let singleton: Option<&str> = row.try_get(4).map_err(unavailable)?;
    let generation: Option<i64> = row.try_get(5).map_err(unavailable)?;
    let retention: Option<&str> = row.try_get(6).map_err(unavailable)?;
    if !matches!(state, "reserved" | "created")
        || singleton.is_some()
        || generation.is_some()
        || retention.is_some_and(|state| state != "normal")
    {
        return Err(Error::RepositoryConflict(
            "Original Job allocation is not a retained dedicated Worker creation".into(),
        ));
    }
    // Same frozen create evidence as ordinary Worker admission, including
    // Profile initialization. Current defaults cannot reconstruct an old receipt.
    feature_worker_launch::saved_worker_feature_initialization(tx, workspace, &key)
        .await?
        .ok_or_else(|| Error::Store("Original Job Worker reservation disappeared".into()))?;
    let worker_id: &str = row.try_get(1).map_err(unavailable)?;
    let create: String = row.try_get(2).map_err(unavailable)?;
    let id = worker_id
        .parse::<WorkerId>()
        .map_err(|_| Error::Store("Invalid original Job Worker identity".into()))?;
    if id.to_string() != worker_id || create.is_empty() {
        return Err(Error::Store("Invalid original Job create evidence".into()));
    }
    let worker = RuntimeWorkerRef::new(row.try_get::<_, &str>(0).map_err(unavailable)?, worker_id);
    // Only native reservations carrying the exact Job intent and frozen bundle
    // can be registered by a read-only Runtime receipt after a lost create reply.
    let request: Option<&str> = row.try_get(8).map_err(unavailable)?;
    let frozen_profile = if request == Some(job.intent_fingerprint.as_str()) {
        feature_worker_launch::bound_feature_worker_profile(tx, workspace, &worker)
            .await?
            .filter(|saved| saved.allocation_key == key)
            .map(|saved| saved.profile)
    } else {
        None
    };
    Ok(Some(OriginalJobAllocation {
        worker,
        frozen_profile,
        created_at: row.try_get(7).map_err(unavailable)?,
        create_fingerprint: create,
        binding: BackendJobExecutionBinding {
            job_id: attempt.job_id,
            attempt_id: attempt.attempt_id,
            input_digest: Some(attempt.input_digest),
            subjektiv_consolidation: job.request.grants.subjektiv_consolidation.is_some(),
            subjektiv_journal: job.request.grants.subjektiv_journal.is_some(),
        },
    }))
}

impl PostgresCatalog {
    /// Read only the selected Workspace's shared configuration for a trusted
    /// Job producer. The create reservation rechecks this preimage at admission.
    pub(crate) async fn read_job_launch_config(
        &self,
        selected: &WorkspaceRuntimeBinding,
    ) -> Result<(String, crate::config_source::WorkspaceConfigState)> {
        self.pool()
            .transact(async |tx| {
                let workspace = selected.workspace_id.as_str();
                let created_at = require_current_job_launch_workspace(tx, selected).await?;
                Ok((
                    created_at,
                    super::workspace_bootstrap::read_config(tx, workspace).await?,
                ))
            })
            .await
    }

    /// Reserve exactly once for the already claimed attempt. A failed or unknown
    /// commit grants no create authority to the caller. A subsequent observation
    /// can only reconcile the existing Runtime receipt, not reissue this Worker.
    #[cfg(test)]
    pub(crate) async fn reserve_generic_job_worker(
        &self,
        selected: &WorkspaceRuntimeBinding,
        expected: &BackendJobAttemptRecord,
        operation: &crate::hosts::WorkerControlOperation,
        spawn: &crate::hosts::WorkerSpawnRequest,
        config_projection: &str,
        now: &str,
    ) -> Result<crate::hosts::WorkerCreateBinding> {
        self.reserve_job_worker(
            selected,
            expected,
            operation,
            spawn,
            None,
            config_projection,
            now,
        )
        .await
        .and_then(|outcome| match outcome {
            JobWorkerReservation::Reserved(binding) => Ok(binding),
            JobWorkerReservation::ProjectionChanged => {
                Err(JobWorkerReservation::projection_changed_error())
            }
        })
    }

    pub(crate) async fn reserve_job_worker(
        &self,
        selected: &WorkspaceRuntimeBinding,
        expected: &BackendJobAttemptRecord,
        operation: &crate::hosts::WorkerControlOperation,
        spawn: &crate::hosts::WorkerSpawnRequest,
        origin: Option<&MemoryJobOrigin>,
        config_projection: &str,
        now: &str,
    ) -> Result<JobWorkerReservation> {
        let workspace = selected.workspace_id.as_str();
        let worker_id = WorkerId::now_v7();
        let worker = RuntimeWorkerRef::new(&selected.runtime_id, worker_id.to_string());
        let create =
            crate::hosts::worker_spawn_create_fingerprint(spawn).map_err(Error::InvalidInput)?;
        let bundle = spawn
            .resolved_config_bundle
            .as_ref()
            .filter(|bundle| bundle.metadata.workspace_id == workspace)
            .ok_or_else(|| {
                Error::InvalidInput("Job create requires its frozen Workspace Profile".into())
            })?;
        let bundle_json = serde_json::to_string(bundle)
            .map_err(|_| Error::Store("Cannot encode Job Profile bundle".into()))?;
        let profile = match &spawn.profile {
            worker_runtime::catalog::ProfileSelector::Builtin(profile)
            | worker_runtime::catalog::ProfileSelector::Named(profile) => profile.as_str(),
        };
        self.pool().transact(async |tx| {
            require_current_job_launch_workspace(tx, selected).await?;
            backend_jobs::require_unfenced_job(tx, workspace, &expected.job_id).await?;
            require_unfenced_subject_use(tx, workspace, LegacySubjectUse {
                worker: Some(&worker),
                allocation_key: Some(&operation.operation_id),
                ..LegacySubjectUse::default()
            }).await?;
            let domain_intent = if let Some(origin) = origin {
                let saved = backend_jobs::read_job_inner(tx, workspace, &expected.job_id, false).await?
                    .ok_or_else(|| Error::RepositoryConflict("Memory Job create owner missing".into()))?;
                super::subject_memory_job::require_producer_request(tx, self, workspace, origin, &saved.request).await?;
                Some(saved.intent_fingerprint)
            } else {
                let saved = backend_jobs::read_job_inner(tx, workspace, &expected.job_id, false).await?
                    .ok_or_else(|| Error::RepositoryConflict("Job create owner missing".into()))?;
                if saved.request.grants.subjektiv_journal.is_some() {
                    let parent = super::journal_producer::require_linked_child(tx, self, workspace, &saved.request).await?;
                    super::backend_job_execution::require_journal_job_input_policy(
                        tx, self, workspace, &parent.scope.subject_id,
                    ).await?;
                    Some(saved.intent_fingerprint)
                } else { None }
            };
            let Some(job) = backend_jobs::read_job_inner(tx, workspace, &expected.job_id, true).await? else {
                return Err(Error::RepositoryConflict("Job create owner missing".into()));
            };
            let current = backend_jobs::read_attempt(tx, workspace, &expected.job_id, &expected.attempt_id).await?;
            validate_current_allocation_intent(workspace, &job, expected)?;
            let frozen_job = matches!(&spawn.intent, crate::hosts::WorkerSpawnIntent::BackendJob {
                job_id, attempt_id, purpose, input_digest, subjektiv_consolidation, subjektiv_journal,
            } if job_id == &expected.job_id && attempt_id == &expected.attempt_id && purpose == &job.request.purpose
                && input_digest == &expected.input_digest && *subjektiv_consolidation == job.request.grants.subjektiv_consolidation.is_some()
                && *subjektiv_journal == job.request.grants.subjektiv_journal.is_some());
            let domain_ok = match domain_intent {
                Some(intent) => intent == job.intent_fingerprint,
                None => job.request.grants.is_empty(),
            };
            if job.state != BackendJobState::Pending || !domain_ok
                || !frozen_job || current.as_ref() != Some(expected)
                || expected.state != BackendJobAttemptState::Dispatching || expected.worker.is_some() || expected.runtime_run_id.is_some()
                || operation.operation_id != allocation_key(&expected.attempt_id)
                || operation.input_fingerprint != job.intent_fingerprint
                || spawn.resolved_control_operation.as_ref() != Some(operation)
            {
                return Err(Error::RepositoryConflict("Job create no longer owns the exact dispatch claim".into()));
            }
            job.load_executable_request()?;
            let projection = tx.query_opt("SELECT 1 FROM workspace_config_trees WHERE workspace_id=$1 AND projection_digest=$2 FOR SHARE", &[&workspace, &config_projection]).await.map_err(unavailable)?;
            if projection.is_none() {
                return Ok(JobWorkerReservation::ProjectionChanged);
            }
            super::worker_lifecycle::lock_worker_authority(tx, workspace, &worker.worker_id).await?;
            // Dedicated Jobs never inherit singleton or core grants. For Memory,
            // the canonical frozen connection comes from the bounded Job grant.
            let expected_initialization = match job.request.grants.subjektiv_consolidation.as_ref() {
                Some(grant) => crate::server::subjektiv_worker_initialization::consolidation_connection(workspace, grant.subject_id.clone())?,
                None => Default::default(),
            };
            if spawn.resolved_feature_initialization != expected_initialization || spawn.singleton_key.is_some()
                || spawn.resolved_core_execution_grant.is_some() || spawn.resolved_execution_grant.is_some()
            {
                return Err(Error::WorkspacePermissionDenied("Job launch differs from its exact dedicated authority".into()));
            }
            let canonical = serde_json::to_string(&expected_initialization)
                .map_err(|_| Error::Store("Cannot encode Job Feature initialization".into()))?;
            let evidence = crate::store::feature_initialization::CreateEvidence {
                workspace, worker: &worker, request: &operation.input_fingerprint,
                create: &create, initialization: &canonical, memory_language: None, plugin_plan: None,
            }.fingerprint();
            let inserted = tx.execute("INSERT INTO worker_create_reservations
                (workspace_id,allocation_key,runtime_id,worker_id,create_fingerprint,state,created_at,updated_at,request_fingerprint,initialization_binding,feature_initialization_json)
                VALUES ($1,$2,$3,$4,$5,'reserved',$6,$6,$7,$8,$9) ON CONFLICT DO NOTHING",
                &[&workspace,&operation.operation_id,&worker.runtime_id,&worker.worker_id,&create,&now,&operation.input_fingerprint,&evidence,&canonical]).await.map_err(unavailable)?;
            if inserted != 1 {
                return Err(Error::RepositoryConflict("Existing Job Worker allocation requires receipt reconciliation".into()));
            }
            tx.execute("INSERT INTO worker_create_operation_bindings(workspace_id,operation_id,caller_fingerprint,allocation_key,profile,config_bundle_json)
                VALUES ($1,$2,$3,$2,$4,$5)",
                &[&workspace,&operation.operation_id,&operation.input_fingerprint,&profile,&bundle_json]).await.map_err(unavailable)?;
            tx.execute("INSERT INTO worker_plugin_launches(workspace_id,runtime_id,worker_id,plan_id) VALUES ($1,$2,$3,NULL)",
                &[&workspace,&worker.runtime_id,&worker.worker_id]).await.map_err(unavailable)?;
            Ok(JobWorkerReservation::Reserved(crate::hosts::WorkerCreateBinding { worker_id, create_fingerprint: create, plugin_execution: None }))
        }).await
    }

    /// Look up original allocation receipts before binding a recovered Worker.
    /// Runtime operations are read-only and always outside the PG transaction.
    /// The original submit remains unknown: never reopen Host admission or send it.
    pub(crate) async fn observe_unconfirmed_job_allocations(
        &self,
        workspace: &str,
        runtime: Option<(&WorkspaceRuntimeBinding, &RemoteWorkerRuntime)>,
    ) -> Result<()> {
        const PAGE: i64 = 100;
        let mut after: Option<String> = None;
        loop {
            let ids: Vec<String> = self.pool().transact(async |tx| {
                tx.query(
                    "SELECT a.job_id FROM backend_job_attempts a JOIN backend_jobs j USING (workspace_id,job_id)
                      WHERE a.workspace_id=$1 AND a.attempt=j.current_attempt AND j.state='pending'
                        AND a.state='dispatching' AND a.worker_id IS NULL
                        AND NOT is_legacy_backend_job(j.workspace_id,j.job_id)
                        AND NOT yoi_catalog.is_legacy_subject_job(j.workspace_id,j.job_id,j.request_json)
                        AND ($2::text IS NULL OR a.job_id COLLATE \"C\" > $2)
                      ORDER BY a.job_id COLLATE \"C\" LIMIT $3",
                    &[&workspace, &after, &PAGE],
                ).await.map_err(unavailable)?.iter().map(|r| r.try_get(0).map_err(unavailable)).collect()
            }).await?;
            for id in &ids {
                let observed = self
                    .pool()
                    .transact(async |tx| read_original_job_allocation(tx, workspace, id).await)
                    .await;
                match observed {
                    Ok(Some(allocation)) => {
                        let Some((selected, runtime)) = runtime.filter(|(selected, _)| {
                            selected.workspace_id == workspace
                                && selected.runtime_id == allocation.worker.runtime_id
                        }) else {
                            tracing::warn!(workspace, job_id=%id, "Original Job Runtime not selected; preserving attempt");
                            continue;
                        };
                        let client = runtime.clone();
                        let request_worker = allocation.worker.worker_id.clone();
                        let fingerprint = allocation.create_fingerprint.clone();
                        let binding = allocation.binding.clone();
                        let receipt = tokio::task::spawn_blocking(move || {
                            client.lookup_job_worker_creation(
                                &request_worker,
                                &fingerprint,
                                &binding,
                            )
                        })
                        .await;
                        let Ok(Ok(Some(observed))) = receipt else {
                            tracing::warn!(workspace, job_id=%id, "Exact original Job Worker receipt unconfirmed; preserving attempt");
                            continue;
                        };
                        if observed.worker != allocation.worker
                            || observed.workspace.workspace_id.as_deref() != Some(workspace)
                        {
                            tracing::warn!(workspace, job_id=%id, "Original Job Worker receipt scope disagrees; preserving attempt");
                            continue;
                        }
                        match self
                            .bind_recovered_job_allocation(
                                workspace,
                                selected,
                                id,
                                &allocation,
                                &observed,
                            )
                            .await
                        {
                            Ok(true) => {
                                tracing::info!(workspace, job_id=%id, "Bound original Job allocation without replaying input")
                            }
                            Ok(false)
                            | Err(
                                Error::Store(_)
                                | Error::RepositoryConflict(_)
                                | Error::WorkspacePermissionDenied(_)
                                | Error::InvalidInput(_),
                            ) => {
                                tracing::warn!(workspace, job_id=%id, "Original Job receipt no longer matches an admitted catalog allocation; preserving attempt");
                            }
                            Err(error) => return Err(error),
                        }
                    }
                    Ok(None) => tracing::warn!(workspace, job_id=%id,
                        "No current Job allocation reservation observed; no replacement admitted"),
                    Err(
                        Error::Store(_) | Error::InvalidInput(_) | Error::RepositoryConflict(_),
                    ) => {
                        tracing::warn!(workspace, job_id=%id,
                            "Original Job allocation evidence does not agree; preserving attempt");
                    }
                    Err(error) => return Err(error),
                }
            }
            if ids.len() < PAGE as usize {
                return Ok(());
            }
            after = ids.into_iter().last();
        }
    }

    async fn bind_recovered_job_allocation(
        &self,
        workspace: &str,
        selected: &WorkspaceRuntimeBinding,
        job_id: &str,
        allocation: &OriginalJobAllocation,
        observed: &crate::hosts::InternalWorkerSummary,
    ) -> Result<bool> {
        self.pool()
            .transact(async |tx| {
                require_current_job_launch_workspace(tx, selected).await?;
                if backend_jobs::is_subject_job_fenced(tx, workspace, job_id).await? {
                    return Ok(false);
                }
                let Some(saved) = backend_jobs::read_job_inner(tx, workspace, job_id, false).await? else {
                    return Ok(false);
                };
                saved.load_executable_request()?;
                let domain_job = match (&saved.request.grants.subjektiv_consolidation, &saved.request.grants.subjektiv_journal) {
                    (None, None) => false,
                    (Some(_), None) => {
                        let Some(origin) = backend_jobs::read_memory_origin(tx, workspace, job_id).await? else {
                            return Ok(false);
                        };
                        super::subject_memory_job::require_producer_request(tx, self, workspace, &origin, &saved.request).await?;
                        true
                    }
                    (None, Some(_)) => {
                        // Retain the finite parent and its current-child link
                        // before taking the child lock, as in ordinary dispatch.
                        super::journal_producer::require_linked_child(tx, self, workspace, &saved.request).await?;
                        true
                    }
                    (Some(_), Some(_)) => return Ok(false),
                };
                if domain_job && allocation.frozen_profile.is_none() {
                    return Ok(false);
                }
                super::worker_lifecycle::lock_worker_authority(tx, workspace, &allocation.worker.worker_id).await?;
                let Some(job) = backend_jobs::read_job_inner(tx, workspace, job_id, true).await? else {
                    return Ok(false);
                };
                if job != saved { return Ok(false); }
                if selected.workspace_id != workspace
                    || selected.runtime_id != allocation.worker.runtime_id
                    || read_original_job_allocation(tx, workspace, job_id)
                        .await?
                        .as_ref()
                        != Some(allocation)
                {
                    return Ok(false);
                }
                let now = Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true);
                if let Some(profile) = &allocation.frozen_profile {
                    let registered = tx.query_opt("SELECT 1 FROM worker_registry WHERE workspace_id=$1 AND runtime_id=$2 AND worker_id=$3 FOR SHARE", &[
                        &workspace, &allocation.worker.runtime_id, &allocation.worker.worker_id,
                    ]).await.map_err(unavailable)?;
                    if registered.is_none() {
                        super::worker_lifecycle::upsert_registry(tx, &crate::store::WorkerRegistryRecord {
                            workspace_id: workspace.into(), worker: allocation.worker.clone(),
                            display_name: observed.display_name.clone(), profile: Some(profile.clone()),
                            retention_state: "normal".into(), transcript_ref: None, session_ref: None,
                            summary_ref: None, diagnostics_ref: None, created_at: allocation.created_at.clone(),
                            updated_at: now.clone(),
                        }).await?;
                    }
                    super::worker_lifecycle::mark_create_completed(tx, workspace, &allocation.worker).await?;
                }
                let attempt_id = &allocation.binding.attempt_id;
                if domain_job {
                    // The creation receipt proves a Worker, not input delivery.
                    // Keep Dispatching and no run ID so domain handlers cannot
                    // mistake this observation for a live execution admission.
                    let changed = tx.execute("UPDATE backend_job_attempts SET runtime_id=$4,worker_id=$5,updated_at=$6
                         WHERE workspace_id=$1 AND job_id=$2 AND attempt_id=$3 AND state='dispatching'
                           AND runtime_id IS NULL AND worker_id IS NULL AND runtime_run_id IS NULL AND dispatched_at IS NULL",
                        &[&workspace,&job_id,&attempt_id,&allocation.worker.runtime_id,&allocation.worker.worker_id,&now],
                    ).await.map_err(unavailable)?;
                    if changed != 1 { return Err(Error::RepositoryConflict("Job allocation observation changed".into())); }
                    return Ok(true);
                }
                let owner = JobHostOwner {
                    workspace_id: workspace.into(),
                    job_id: job_id.into(),
                    attempt_id: attempt_id.clone(),
                    input_digest: job.input_digest,
                    worker: allocation.worker.clone(),
                    runtime_run_id: crate::backend_job::runtime_run_id(attempt_id),
                };
                bind_registered_worker(
                    tx,
                    &owner,
                    &now,
                )
                .await?;
                Ok(true)
            })
            .await
    }
}

async fn require_current_job_launch_workspace(
    tx: &Transaction<'_>,
    selected: &WorkspaceRuntimeBinding,
) -> Result<String> {
    let workspace = &selected.workspace_id;
    super::worker_lifecycle::require_launch_binding(
        tx,
        workspace,
        &selected.runtime_id,
        &selected.binding_id,
    )
    .await?;
    tx.query_opt(
        "SELECT created_at FROM workspaces WHERE workspace_id=$1 AND state='active' FOR SHARE",
        &[&workspace],
    )
    .await
    .map_err(unavailable)?
    .ok_or_else(|| Error::WorkspacePermissionDenied("Active Job Workspace required".into()))?
    .try_get(0)
    .map_err(unavailable)
}

/// A Runtime-config fetch is Runtime-scoped (no Worker yet). A hidden Job
/// Profile is supplied only from matching in-flight create evidence for this
/// Runtime. Do not expose it as a generally selectable Workspace Profile or
/// recompute a saved launch from possibly changed configuration.
pub(super) async fn read_domain_launch_bundle(
    tx: &Transaction<'_>,
    workspace: &str,
    runtime: &str,
    profile: &str,
) -> Result<Option<worker_runtime::config_bundle::ConfigBundle>> {
    let grant = match profile {
        crate::server::subjektiv_job::CONSOLIDATION_PROFILE => "subjektiv_consolidation",
        "builtin:subjektiv-journal-recording" => "subjektiv_journal",
        _ => return Ok(None),
    };
    let prefix = allocation_key("");
    let rows = tx.query(
        "SELECT DISTINCT b.config_bundle_json FROM worker_create_reservations r
           JOIN worker_create_operation_bindings b USING (workspace_id,allocation_key)
           JOIN backend_job_attempts a ON a.workspace_id=r.workspace_id AND r.allocation_key=$4 || a.attempt_id
           JOIN backend_jobs j ON j.workspace_id=a.workspace_id AND j.job_id=a.job_id AND j.current_attempt=a.attempt
          WHERE r.workspace_id=$1 AND r.runtime_id=$2 AND b.profile=$3 AND r.state='reserved'
            AND r.singleton_key IS NULL AND j.state='pending' AND a.state='dispatching' AND a.worker_id IS NULL
            AND NOT is_legacy_backend_job(j.workspace_id,j.job_id)
            AND NOT yoi_catalog.is_legacy_subject_job(j.workspace_id,j.job_id,j.request_json)
            AND r.request_fingerprint=j.intent_fingerprint AND b.caller_fingerprint=j.intent_fingerprint
            AND j.request_json::jsonb #> ARRAY['grants', $5::text] IS NOT NULL
          LIMIT 2", &[&workspace,&runtime,&profile,&prefix,&grant],
    ).await.map_err(unavailable)?;
    match rows.as_slice() {
        [] => Ok(None),
        [row] => {
            let raw: &str = row.try_get(0).map_err(unavailable)?;
            let bundle: worker_runtime::config_bundle::ConfigBundle = serde_json::from_str(raw)
                .map_err(|_| Error::Store("Invalid frozen Memory Job Profile bundle".into()))?;
            if bundle.metadata.workspace_id != workspace
                || bundle.computed_digest() != bundle.metadata.digest
            {
                return Err(Error::Store(
                    "Frozen Memory Job Profile bundle disagrees with its scope or digest".into(),
                ));
            }
            Ok(Some(bundle))
        }
        // The existing fetch selector does not identify a Worker pre-create.
        // Conflicting saved bundle preimages are not a basis to choose one.
        _ => Err(Error::RepositoryConflict(
            "Conflicting frozen Memory Job Profile bundles".into(),
        )),
    }
}
