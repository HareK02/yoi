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
    let worker = RuntimeWorkerRef::new(&source.runtime_id, id);
    let Some(binding) = backend_jobs::read_worker_job_binding(tx, workspace, &worker).await? else {
        return Ok(None);
    };
    if !CONSOLIDATION_OPERATIONS.contains(&operation) {
        return Err(denied());
    }
    lock_worker_authority(tx, workspace, id).await?;
    let launch = current_worker_origin(
        tx,
        workspace,
        &source.runtime_id,
        id,
        &source.authentication_binding_id,
        true,
    )
    .await?;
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
    let saved = allow_receipt
        && matches!(
            job.state,
            BackendJobState::Finalizing | BackendJobState::Completed
        )
        && attempt.state == BackendJobAttemptState::Completed;
    if !(live || saved)
        || attempt.attempt_id != binding.attempt_id
        || attempt.worker.as_ref() != Some(&worker)
        || attempt.runtime_run_id.as_deref() != Some(runtime_run_id(&attempt.attempt_id).as_str())
        || chrono::DateTime::parse_from_rfc3339(&attempt.deadline_at)
            .map_err(|_| Error::Store("Invalid consolidation attempt deadline".into()))?
            <= chrono::Utc::now()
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
    if origin == &worker {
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
