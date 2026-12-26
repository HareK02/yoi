//! Existing signed Memory callbacks for a catalog-bound consolidation attempt.
//! The saved Job narrows current Subject policy; it does not replace that policy.
use std::sync::Arc;

use server_api::{
    SubjektivMemoryBackendOperation as Operation, SubjektivMemoryBackendResponse,
    authorization::{PermissionResource, ScopedPermission},
};
use subjektiv::{
    api::{HostOperationContext, JobAttemptBinding},
    effect_admission::{SubjectEffectAdmission, SubjectEffectAuthority, SubjectEffectLease},
    subject_worker_singleton_key,
};
use tokio_postgres::GenericClient;
use worker_runtime::identity::RuntimeWorkerRef;

use super::{
    backend_jobs,
    catalog::PostgresCatalog,
    subject_lifecycle::{lock_subject_publication, subject_release_pending},
    subject_session::require_body_operation,
    unavailable,
    worker_lifecycle::lock_worker_authority,
    worker_ticket::current_worker_origin,
};
use crate::{
    Error, Result,
    backend_job::{
        BackendJobAttemptState, BackendJobState, allocation_key, runtime_run_id,
        validate_current_allocation_intent,
    },
    server::subject_authorization::CONSOLIDATION_OPERATIONS,
    worker_source::VerifiedRuntimeRequestSource,
};

fn denied() -> Error {
    Error::WorkspacePermissionDenied("Current Memory consolidation Job authority required".into())
}

#[derive(Debug, PartialEq, Eq)]
struct Scope {
    job_id: String,
    attempt_id: String,
    intent: String,
    subject: String,
    candidate_ids: Vec<String>,
    body_key: String,
    body_generation: u64,
}

async fn authorize(
    tx: &impl GenericClient,
    catalog: &PostgresCatalog,
    workspace: &str,
    source: &VerifiedRuntimeRequestSource,
    operation: &str,
    allow_receipt: bool,
) -> Result<Option<Scope>> {
    let id = source.worker_id.as_deref().ok_or_else(denied)?;
    authorize_worker(
        tx,
        catalog,
        workspace,
        &RuntimeWorkerRef::new(&source.runtime_id, id),
        &source.authentication_binding_id,
        operation,
        if allow_receipt {
            MemoryAccess::Receipt
        } else {
            MemoryAccess::Live
        },
    )
    .await
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MemoryAccess {
    Live,
    Receipt,
    RecoverSavedDomainResult,
}

async fn authorize_worker(
    tx: &impl GenericClient,
    catalog: &PostgresCatalog,
    workspace: &str,
    worker: &RuntimeWorkerRef,
    runtime_binding: &str,
    operation: &str,
    access: MemoryAccess,
) -> Result<Option<Scope>> {
    let id = worker.worker_id.as_str();
    let Some(binding) = backend_jobs::read_worker_job_binding(tx, workspace, worker).await? else {
        return Ok(None);
    };
    if !CONSOLIDATION_OPERATIONS.contains(&operation) {
        return Err(denied());
    }
    lock_worker_authority(tx, workspace, id).await?;
    let launch =
        current_worker_origin(tx, workspace, &worker.runtime_id, id, runtime_binding, true).await?;
    if launch.singleton.is_some() || launch.allocation != allocation_key(&binding.attempt_id) {
        return Err(denied());
    }
    backend_jobs::read_job_inner(tx, workspace, &binding.job_id, true)
        .await?
        .ok_or_else(denied)?;
    let (job, attempt) = backend_jobs::read_current_job_attempt(tx, workspace, &binding.job_id)
        .await?
        .ok_or_else(denied)?;
    validate_current_allocation_intent(workspace, &job, &attempt)?;
    job.load_executable_request()?;
    let live = job.state == BackendJobState::Pending
        && attempt.state == BackendJobAttemptState::Dispatched;
    let saved = access == MemoryAccess::Receipt
        && matches!(
            job.state,
            BackendJobState::Finalizing | BackendJobState::Completed
        )
        && attempt.state == BackendJobAttemptState::Completed;
    let deadline = chrono::DateTime::parse_from_rfc3339(&attempt.deadline_at)
        .map_err(|_| Error::Store("Invalid consolidation attempt deadline".into()))?;
    if !(live || saved)
        || attempt.attempt_id != binding.attempt_id
        || attempt.worker.as_ref() != Some(worker)
        || attempt.runtime_run_id.as_deref() != Some(runtime_run_id(&attempt.attempt_id).as_str())
        || (access != MemoryAccess::RecoverSavedDomainResult && deadline <= chrono::Utc::now())
        || job.request.grants.subjektiv_journal.is_some()
    {
        return Err(denied());
    }
    let grant = job
        .request
        .grants
        .subjektiv_consolidation
        .as_ref()
        .ok_or_else(denied)?;
    let origin = job.request.source_worker.as_ref().ok_or_else(denied)?;
    if origin == worker {
        return Err(denied());
    }
    lock_worker_authority(tx, workspace, &origin.worker_id).await?;
    let origin_binding: String = tx.query_opt(
        "SELECT binding_id FROM workspace_runtime_bindings WHERE workspace_id=$1 AND runtime_id=$2 AND revoked_at IS NULL",
        &[&workspace, &origin.runtime_id],
    ).await.map_err(unavailable)?.ok_or_else(denied)?.try_get(0).map_err(unavailable)?;
    let lease = current_worker_origin(
        tx,
        workspace,
        &origin.runtime_id,
        &origin.worker_id,
        &origin_binding,
        true,
    )
    .await?
    .singleton
    .ok_or_else(denied)?;
    if lease.key
        != subject_worker_singleton_key(&grant.subject_id)
            .map_err(crate::server::subjektiv_store_error)?
        || subject_release_pending(tx, workspace, origin).await?
    {
        return Err(denied());
    }
    require_body_operation(
        tx,
        catalog,
        workspace,
        &grant.subject_id,
        &ScopedPermission {
            operation: operation.into(),
            resource: resource(workspace, &grant.subject_id),
        },
    )
    .await?;
    Ok(Some(Scope {
        job_id: binding.job_id,
        attempt_id: attempt.attempt_id,
        intent: job.intent_fingerprint,
        subject: grant.subject_id.clone(),
        candidate_ids: grant.candidate_ids.clone(),
        body_key: lease.key,
        body_generation: lease.generation,
    }))
}

fn resource(workspace: &str, subject: &str) -> PermissionResource {
    PermissionResource::Subject {
        workspace_id: workspace.into(),
        subject_id: subject.into(),
    }
}

struct Admission {
    catalog: Arc<PostgresCatalog>,
    runtime: tokio::runtime::Handle,
    workspace: String,
    source: VerifiedRuntimeRequestSource,
    operation: &'static str,
    expected: Scope,
}

impl Admission {
    async fn recheck(&self, tx: &impl GenericClient) -> Result<()> {
        if authorize(
            tx,
            &self.catalog,
            &self.workspace,
            &self.source,
            self.operation,
            false,
        )
        .await?
        .as_ref()
            != Some(&self.expected)
        {
            return Err(denied());
        }
        Ok(())
    }
}

impl SubjectEffectAuthority for Admission {
    fn enter<'a>(
        &'a self,
        _: &SubjectEffectAdmission<'_>,
    ) -> subjektiv::Result<Box<dyn 'a + SubjectEffectLease>> {
        // The native store has acquired its writer. Retain the current Job,
        // Worker, and policy locks through its transaction, not the HTTP waiter.
        let lease = self
            .runtime
            .block_on(
                self.catalog
                    .pool()
                    .retain_admission(async |tx| self.recheck(tx).await),
            )
            .map_err(|error| match error {
                Error::WorkspacePermissionDenied(_) => {
                    subjektiv::SubjektivError::AuthorizationDenied(error.to_string())
                }
                _ => feature_storage::FeatureStorageError::operation(
                    "Memory Job authority is unavailable",
                )
                .into(),
            })?;
        Ok(Box::new(lease))
    }
}

impl PostgresCatalog {
    pub(super) async fn authorize_memory_job_operation(
        &self,
        workspace: &str,
        source: &VerifiedRuntimeRequestSource,
        operation: &str,
    ) -> Result<Option<PermissionResource>> {
        self.pool()
            .transact(async |tx| {
                Ok(authorize(tx, self, workspace, source, operation, false)
                    .await?
                    .map(|scope| resource(workspace, &scope.subject)))
            })
            .await
    }

    pub(super) async fn run_memory_job_operation(
        self: &Arc<Self>,
        workspace: String,
        source: VerifiedRuntimeRequestSource,
        operation: Operation,
    ) -> Result<SubjektivMemoryBackendResponse> {
        let permission = match &operation {
            Operation::ListCandidates(_) => "memory.staging.list",
            Operation::ReadCandidate(_) => "memory.staging.read",
            Operation::DecideCandidate(_) => "memory.candidate.decide",
            Operation::PrepareSurface(_) => "memory.surface.prepare",
            Operation::PublishSurface(_) => "memory.surface.publish",
            Operation::FailSurface(_) => "memory.surface.fail",
            Operation::Query(_) => "memory.query",
            Operation::Read(_) => "memory.read",
            Operation::ListChanges(_) => "memory.changes.list",
            _ => return Err(denied()),
        };
        let expected = self
            .pool()
            .transact(async |tx| authorize(tx, self, &workspace, &source, permission, false).await)
            .await?
            .ok_or_else(denied)?;
        let runtime = tokio::runtime::Handle::current();
        let catalog = self.clone();
        self.native_subjects
            .as_ref()
            .ok_or(Error::DbExecutorUnavailable)?
            .executor()?
            .run(move || {
                let _publication =
                    runtime.block_on(catalog.pool().retain_admission(async |tx| {
                        lock_subject_publication(tx, &workspace, &expected.body_key).await
                    }))?;
                let store = catalog
                    .native_subjects
                    .as_ref()
                    .ok_or(Error::DbExecutorUnavailable)?
                    .open(&workspace)?;
                let admission = Arc::new(Admission {
                    catalog: catalog.clone(),
                    runtime,
                    workspace,
                    source,
                    operation: permission,
                    expected,
                });
                admission.runtime.block_on(
                    catalog
                        .pool()
                        .transact(async |tx| admission.recheck(tx).await),
                )?;
                let context = HostOperationContext::validated_consolidation(
                    &store,
                    &admission.expected.subject,
                    Some(admission.expected.candidate_ids.clone()),
                    Some(JobAttemptBinding {
                        job_id: admission.expected.job_id.clone(),
                        attempt_id: admission.expected.attempt_id.clone(),
                    }),
                )?;
                let response = subjektiv::api::execute(
                    &store.with_subject_effect_authority(admission.clone()),
                    &context,
                    operation,
                )?;
                admission.runtime.block_on(
                    catalog
                        .pool()
                        .transact(async |tx| admission.recheck(tx).await),
                )?;
                Ok(response)
            })
            .await
    }
}

/// Results still require the current origin and policy, but an exact saved
/// receipt is not a fresh permit for Memory or surface operations.
pub(super) async fn require_memory_receipt_authority(
    tx: &impl GenericClient,
    catalog: &PostgresCatalog,
    workspace: &str,
    source: &VerifiedRuntimeRequestSource,
    job: &crate::backend_job::BackendJobRecord,
    attempt: &crate::backend_job::BackendJobAttemptRecord,
) -> Result<()> {
    let scope = authorize(
        tx,
        catalog,
        workspace,
        source,
        "memory.consolidation.supply",
        true,
    )
    .await?
    .ok_or_else(denied)?;
    if scope.job_id != job.request.job_id
        || scope.attempt_id != attempt.attempt_id
        || scope.intent != job.intent_fingerprint
    {
        return Err(denied());
    }
    Ok(())
}

/// The normal producer starts from a registered, signed Subject body, never
/// from a caller-chosen subject, candidate ID batch, or Profile.
async fn producer_body(
    tx: &impl GenericClient,
    workspace: &str,
    source: &VerifiedRuntimeRequestSource,
) -> Result<(crate::store::WorkerSingletonLease, String)> {
    let worker_id = source.worker_id.as_deref().ok_or_else(denied)?;
    current_producer_body(
        tx,
        workspace,
        &source.runtime_id,
        worker_id,
        &source.authentication_binding_id,
    )
    .await
}

async fn current_producer_body(
    tx: &impl GenericClient,
    workspace: &str,
    runtime_id: &str,
    worker_id: &str,
    binding_id: &str,
) -> Result<(crate::store::WorkerSingletonLease, String)> {
    lock_worker_authority(tx, workspace, worker_id).await?;
    let body = current_worker_origin(tx, workspace, runtime_id, worker_id, binding_id, true)
        .await?
        .singleton
        .ok_or_else(denied)?;
    let subject = crate::server::subjektiv_worker_initialization::subject_body_connection(
        workspace, &body.key,
    )?
    .subject_id
    .ok_or_else(denied)?;
    if subject_release_pending(tx, workspace, &body.worker).await? {
        return Err(denied());
    }
    Ok((body, subject))
}

async fn require_producer_operation(
    tx: &impl GenericClient,
    catalog: &PostgresCatalog,
    workspace: &str,
    subject: &str,
    operation: &str,
) -> Result<()> {
    require_body_operation(
        tx,
        catalog,
        workspace,
        subject,
        &ScopedPermission {
            operation: operation.into(),
            resource: resource(workspace, subject),
        },
    )
    .await
}

async fn legacy_consolidator_present(
    tx: &impl GenericClient,
    workspace: &str,
    subject: &str,
) -> Result<bool> {
    let key = format!(
        "{}{subject}",
        crate::hosts::SUBJEKTIV_CONSOLIDATION_SINGLETON_PREFIX
    );
    Ok(tx.query_opt("SELECT 1 FROM worker_singleton_owners WHERE workspace_id=$1 AND singleton_key=$2 FOR SHARE", &[&workspace, &key])
        .await.map_err(unavailable)?.is_some())
}

pub(super) async fn require_producer_request(
    tx: &impl GenericClient,
    catalog: &PostgresCatalog,
    workspace: &str,
    origin: &crate::backend_job::MemoryJobOrigin,
    request: &crate::backend_job::BackendJobRequest,
) -> Result<String> {
    let (body, subject) = current_producer_body(
        tx,
        workspace,
        &origin.body.worker.runtime_id,
        &origin.body.worker.worker_id,
        &origin.binding_id,
    )
    .await?;
    if body != origin.body
        || request.source_worker.as_ref() != Some(&body.worker)
        || request
            .grants
            .subjektiv_consolidation
            .as_ref()
            .map(|g| g.subject_id.as_str())
            != Some(subject.as_str())
        || request.grants.subjektiv_journal.is_some()
        || request.notification_target.is_some()
    {
        return Err(denied());
    }
    require_producer_operation(
        tx,
        catalog,
        workspace,
        &subject,
        "memory.consolidation.request",
    )
    .await?;
    require_producer_operation(
        tx,
        catalog,
        workspace,
        &subject,
        "memory.consolidation.supply",
    )
    .await?;
    if legacy_consolidator_present(tx, workspace, &subject).await? {
        return Err(Error::RepositoryConflict(
            "Legacy Memory consolidator still owns this Subject".into(),
        ));
    }
    Ok(subject)
}

impl PostgresCatalog {
    pub(super) async fn authorize_memory_producer_operation(
        &self,
        workspace: &str,
        source: &VerifiedRuntimeRequestSource,
    ) -> Result<PermissionResource> {
        self.pool()
            .transact(async |tx| {
                let (_, subject) = producer_body(tx, workspace, source).await?;
                require_producer_operation(
                    tx,
                    self,
                    workspace,
                    &subject,
                    "memory.consolidation.request",
                )
                .await?;
                Ok(resource(workspace, &subject))
            })
            .await
    }

    pub(crate) async fn prepare_memory_job(
        self: &Arc<Self>,
        workspace: String,
        source: VerifiedRuntimeRequestSource,
        force: bool,
    ) -> Result<crate::backend_job::MemoryJobPlan> {
        use crate::backend_job::{MemoryJobAction, MemoryJobOrigin, MemoryJobPlan};
        use crate::server::subjektiv_job;
        let (body, subject) = self
            .pool()
            .transact(async |tx| {
                let (body, subject) = producer_body(tx, &workspace, &source).await?;
                require_producer_operation(
                    tx,
                    self,
                    &workspace,
                    &subject,
                    "memory.consolidation.request",
                )
                .await?;
                Ok((body, subject))
            })
            .await?;
        let origin = MemoryJobOrigin {
            binding_id: source.authentication_binding_id.clone(),
            body,
        };
        let catalog = self.clone();
        let runtime = tokio::runtime::Handle::current();
        self.native_subjects.as_ref().ok_or(Error::DbExecutorUnavailable)?.executor()?.run(move || {
            let placement = catalog.native_subjects.as_ref().ok_or(Error::DbExecutorUnavailable)?;
            placement.with_writer_fence(&workspace, |store| {
                let lease = runtime.block_on(catalog.pool().retain_admission(async |tx| {
                    let (body, current) = producer_body(tx, &workspace, &source).await?;
                    if body != origin.body || current != subject { return Err(denied()); }
                    require_producer_operation(tx, &catalog, &workspace, &subject, "memory.consolidation.request").await
                }))?;
                let (candidate_count, total_bytes) = store.pending_staging_backlog(&subject).map_err(crate::server::subjektiv_store_error)?;
                let availability = store.resident_surface(&subject).map_err(crate::server::subjektiv_store_error)?.availability;
                let action = if !subjektiv::job::consolidation_required(candidate_count, total_bytes, force, availability) {
                    MemoryJobAction::Skip {
                        status: if candidate_count == 0 { "skipped_empty" } else { "skipped_below_threshold" },
                        summary: format!("Subject Memory staging backlog has {candidate_count} candidate(s), {total_bytes} byte(s); the surface is current."),
                    }
                } else {
                    let ids = subjektiv_job::bounded_candidate_batch(
                        store.pending_staging_candidates(&subject, subjektiv_job::CANDIDATE_BATCH_LIMIT).map_err(crate::server::subjektiv_store_error)?.into_iter().map(|c| c.id),
                        crate::backend_job::DEFAULT_MAX_RESULT_BYTES,
                    )?;
                    MemoryJobAction::Dispatch {
                        request: Box::new(subjektiv_job::consolidation_request(&subject, Some(origin.body.worker.clone()), ids)),
                        origin,
                    }
                };
                drop(lease);
                Ok(MemoryJobPlan { candidate_count, total_bytes, action })
            })
        }).await
    }

    /// Host admission is durable in the bound physical placement; the path is
    /// not a SQLite database and is never supplied by a Worker.
    pub(crate) fn job_host_storage(&self, workspace: &str) -> Result<std::path::PathBuf> {
        feature_permissions::WorkspaceId::parse(workspace)
            .map_err(|_| Error::InvalidInput("Invalid Job Host Workspace".into()))?;
        let placement = self
            .native_subjects
            .as_ref()
            .ok_or(Error::DbExecutorUnavailable)?;
        placement.host_placement().verify_directories()?;
        Ok(
            crate::server::ServerConfig::workspace_backend_data_root_for_data_dir(
                placement.host_data_root(),
                workspace,
            )
            .join("job-host"),
        )
    }
}

impl PostgresCatalog {
    /// Only already persisted domain effects are recoverable. This does not
    /// make a Runtime request, invent a signed source, or open Host admission.
    pub(crate) async fn recover_unsent_memory_job_results(
        self: &Arc<Self>,
        workspace: &str,
    ) -> Result<()> {
        const PAGE: i64 = 100;
        let Some(native) = self.native_subjects.as_ref() else {
            return Ok(());
        };
        let mut after: Option<String> = None;
        loop {
            let ids: Vec<String> = self.pool().transact(async |tx| {
                tx.query(
                    "SELECT a.job_id FROM backend_job_attempts a JOIN backend_jobs j USING (workspace_id,job_id)
                      WHERE a.workspace_id=$1 AND a.attempt=j.current_attempt AND j.state='pending'
                        AND a.state='dispatched' AND a.worker_id IS NOT NULL AND a.runtime_run_id IS NOT NULL
                        AND j.input_disposition='available'
                        AND j.request_json::jsonb #> '{grants,subjektiv_consolidation}' IS NOT NULL
                        AND j.request_json::jsonb #> '{grants,subjektiv_journal}' IS NULL
                        AND ($2::text IS NULL OR a.job_id COLLATE \"C\" > $2)
                      ORDER BY a.job_id COLLATE \"C\" LIMIT $3", &[&workspace, &after, &PAGE],
                ).await.map_err(unavailable)?.iter().map(|r| r.try_get(0).map_err(unavailable)).collect()
            }).await?;
            for id in &ids {
                let runtime = tokio::runtime::Handle::current();
                let catalog = self.clone();
                let (owned_workspace, job_id) = (workspace.to_owned(), id.clone());
                let recovered = native
                    .executor()?
                    .run(move || {
                        let placement = catalog
                            .native_subjects
                            .as_ref()
                            .ok_or(Error::DbExecutorUnavailable)?;
                        placement.with_writer_fence(&owned_workspace, |store| {
                            runtime.block_on(catalog.pool().transact(async |tx| {
                                reconcile_unsent_result(
                                    tx,
                                    &catalog,
                                    store,
                                    &owned_workspace,
                                    &job_id,
                                )
                                .await
                            }))
                        })
                    })
                    .await;
                match recovered {
                    Ok(true) => {
                        tracing::info!(workspace, job_id=%id, "Reconciled saved Memory Job domain result without replay")
                    }
                    Ok(false) => {}
                    Err(
                        Error::WorkspacePermissionDenied(_)
                        | Error::InvalidInput(_)
                        | Error::RepositoryConflict(_),
                    ) => {
                        tracing::warn!(workspace, job_id=%id, "Saved Memory Job result or authority cannot be reconciled; preserving attempt");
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
}

async fn reconcile_unsent_result(
    tx: &tokio_postgres::Transaction<'_>,
    catalog: &PostgresCatalog,
    store: &subjektiv::SubjektivStore,
    workspace: &str,
    job_id: &str,
) -> Result<bool> {
    use crate::backend_job::BackendJobResultSubmission;
    let Some((job, attempt)) =
        backend_jobs::read_current_job_attempt(tx, workspace, job_id).await?
    else {
        return Ok(false);
    };
    if job.state != BackendJobState::Pending || attempt.state != BackendJobAttemptState::Dispatched
    {
        return Ok(false);
    }
    let owner = crate::backend_job_host_effects::JobHostOwner::try_from(&attempt)?;
    let Some(row) = tx.query_opt(
        "SELECT binding_id FROM workspace_runtime_bindings WHERE workspace_id=$1 AND runtime_id=$2 AND revoked_at IS NULL",
        &[&workspace,&owner.worker.runtime_id],
    ).await.map_err(unavailable)? else { return Ok(false); };
    let binding: &str = row.try_get(0).map_err(unavailable)?;
    let Some(scope) = authorize_worker(
        tx,
        catalog,
        workspace,
        &owner.worker,
        binding,
        "memory.consolidation.supply",
        MemoryAccess::RecoverSavedDomainResult,
    )
    .await?
    else {
        return Ok(false);
    };
    // authorize_worker holds the current Job row and its source/policy locks.
    if scope.job_id != job_id
        || scope.attempt_id != owner.attempt_id
        || scope.intent != job.intent_fingerprint
    {
        return Ok(false);
    }
    let result = match subjektiv::job::lookup_result(
        store,
        &scope.subject,
        &scope.candidate_ids,
        job_id,
        &scope.attempt_id,
    ) {
        Ok(Some(result)) => result,
        Ok(None) => return Ok(false),
        Err(subjektiv::api::OperationError::InvalidInput(_)) => {
            return Err(Error::RepositoryConflict(
                "Stale Memory domain outcome".into(),
            ));
        }
        Err(error) => return Err(error.into()),
    };
    let submission = BackendJobResultSubmission {
        job_id: job_id.into(),
        attempt_id: owner.attempt_id,
        input_digest: owner.input_digest,
        result,
    };
    super::backend_job_result::accept(
        tx,
        workspace,
        &owner.worker,
        &submission,
        &chrono::Utc::now().to_rfc3339(),
        Some(&scope.intent),
    )
    .await?;
    // Domain application and result acceptance are atomic, but neither proves
    // stop/Host drain. The regular fenced owner alone finalizes the Job.
    Ok(true)
}
