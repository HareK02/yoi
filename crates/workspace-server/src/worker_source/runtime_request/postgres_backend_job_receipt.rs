//! Existing receipt operation on a catalog-backed current attempt. Read-only
//! lookup never opens the signed POST's independent Job Host admission gate.
use super::{
    backend_job_result, backend_jobs, catalog::PostgresCatalog, subject_memory_job,
    worker_lifecycle, worker_ticket,
};
use crate::{
    Error, Result,
    backend_job::{
        BackendJobAttemptRecord, BackendJobAttemptState, BackendJobRecord,
        BackendJobResultAcceptance, BackendJobResultSubmission, BackendJobState,
    },
    backend_job_host_effects::JobHostOwner,
    worker_source::VerifiedRuntimeRequestSource,
};
use std::sync::Arc;
use tokio_postgres::Transaction;
use worker_runtime::identity::RuntimeWorkerRef;

fn denied() -> Error {
    Error::WorkspacePermissionDenied("Backend Job receipt unavailable".into())
}

async fn authorized_attempt(
    tx: &Transaction<'_>,
    catalog: &PostgresCatalog,
    workspace: &str,
    source: &VerifiedRuntimeRequestSource,
) -> Result<(BackendJobRecord, BackendJobAttemptRecord)> {
    let worker = source.worker_id.as_deref().ok_or_else(denied)?;
    worker_lifecycle::lock_worker_authority(tx, workspace, worker).await?;
    worker_ticket::load_worker_origin(
        tx,
        workspace,
        &source.runtime_id,
        worker,
        &source.authentication_binding_id,
        true,
    )
    .await?
    .ok_or_else(denied)?;
    let worker = RuntimeWorkerRef::new(&source.runtime_id, worker);
    let (job, attempt) = backend_jobs::read_receipt_candidate(tx, workspace, &worker)
        .await?
        .ok_or_else(denied)?;
    if job.request.grants.subjektiv_journal.is_some() {
        super::journal_child::require_journal_receipt_authority(
            tx, catalog, workspace, source, &job, &attempt,
        )
        .await?;
    } else if !job.request.grants.is_empty() {
        subject_memory_job::require_memory_receipt_authority(
            tx, catalog, workspace, source, &job, &attempt,
        )
        .await?;
    }
    Ok((job, attempt))
}

impl PostgresCatalog {
    /// Select the original live Host owner from the verified Worker identity.
    /// This is only an admission lookup; each domain must still authorize the
    /// operation and recheck its current attempt at the native boundary.
    pub(crate) async fn live_job_host_owner(
        &self,
        workspace: &str,
        source: &VerifiedRuntimeRequestSource,
    ) -> Result<Option<JobHostOwner>> {
        let worker_id = source.worker_id.as_deref().ok_or_else(denied)?;
        let worker = RuntimeWorkerRef::new(&source.runtime_id, worker_id);
        self.pool()
            .transact(async |tx| {
                let Some(binding) =
                    backend_jobs::read_worker_job_binding(tx, workspace, &worker).await?
                else {
                    return Ok(None);
                };
                worker_lifecycle::lock_worker_authority(tx, workspace, worker_id).await?;
                worker_ticket::load_worker_origin(
                    tx,
                    workspace,
                    &source.runtime_id,
                    worker_id,
                    &source.authentication_binding_id,
                    true,
                )
                .await?
                .ok_or_else(denied)?;
                let (job, attempt) = backend_jobs::read_receipt_candidate(tx, workspace, &worker)
                    .await?
                    .ok_or_else(denied)?;
                if job.state != BackendJobState::Pending
                    || attempt.state != BackendJobAttemptState::Dispatched
                    || binding.job_id != attempt.job_id
                    || binding.attempt_id != attempt.attempt_id
                    || chrono::DateTime::parse_from_rfc3339(&attempt.deadline_at)
                        .map_or(true, |deadline| chrono::Utc::now() >= deadline)
                {
                    return Err(denied());
                }
                Ok(Some(JobHostOwner::try_from(&attempt)?))
            })
            .await
    }

    pub(crate) async fn with_backend_job_receipt<T: Send>(
        &self,
        workspace: &str,
        source: &VerifiedRuntimeRequestSource,
        project: impl FnOnce(BackendJobRecord, BackendJobAttemptRecord) -> Result<T> + Send,
    ) -> Result<T> {
        self.pool()
            .transact(async |tx| {
                let (job, attempt) = authorized_attempt(tx, self, workspace, source).await?;
                project(job, attempt)
            })
            .await
    }

    pub(crate) async fn accept_generic_job_result(
        &self,
        workspace: &str,
        source: &VerifiedRuntimeRequestSource,
        expected: &JobHostOwner,
        submission: &BackendJobResultSubmission,
    ) -> Result<BackendJobResultAcceptance> {
        self.pool()
            .transact(async |tx| {
                let worker = source.worker_id.as_deref().ok_or_else(denied)?;
                worker_lifecycle::lock_worker_authority(tx, workspace, worker).await?;
                backend_jobs::read_job_inner(tx, workspace, &expected.job_id, true)
                    .await?
                    .ok_or_else(denied)?;
                let (job, attempt) = authorized_attempt(tx, self, workspace, source).await?;
                let deadline = chrono::DateTime::parse_from_rfc3339(&attempt.deadline_at)
                    .map_err(|_| denied())?;
                let now = chrono::Utc::now();
                if JobHostOwner::try_from(&attempt)? != *expected
                    || job.state != BackendJobState::Pending
                    || attempt.state != BackendJobAttemptState::Dispatched
                    || now >= deadline
                    || submission.job_id != expected.job_id
                    || submission.attempt_id != expected.attempt_id
                {
                    return Err(denied());
                }
                backend_job_result::accept(
                    tx,
                    workspace,
                    &expected.worker,
                    submission,
                    &now.to_rfc3339(),
                    None,
                )
                .await
            })
            .await
    }
}

impl PostgresCatalog {
    /// Keep the native store fenced from the receipt check through the PG
    /// acceptance CAS. Nothing is generated, changed, or replayed in Memory.
    pub(crate) async fn accept_memory_job_result(
        self: &Arc<Self>,
        expected: JobHostOwner,
        source: VerifiedRuntimeRequestSource,
        mut submission: BackendJobResultSubmission,
    ) -> Result<crate::backend_job::CatalogMemoryResult> {
        use crate::backend_job::CatalogMemoryResult as Outcome;
        let workspace = expected.workspace_id.clone();
        let (job, attempt) = self
            .pool()
            .transact(async |tx| authorized_attempt(tx, self, &workspace, &source).await)
            .await?;
        check_live_submission(&job, &attempt, &expected, &submission)?;
        let grant = job
            .request
            .grants
            .subjektiv_consolidation
            .ok_or_else(denied)?;
        if submission.result["subject_id"] != grant.subject_id
            || submission.result["candidate_ids"] != serde_json::json!(grant.candidate_ids)
        {
            return Ok(Outcome::Correctable {
                rebuild_surface: false,
            });
        }
        let runtime = tokio::runtime::Handle::current();
        let catalog = self.clone();
        self.native_subjects
            .as_ref()
            .ok_or(Error::DbExecutorUnavailable)?
            .executor()?
            .run(move || {
                let placement = catalog
                    .native_subjects
                    .as_ref()
                    .ok_or(Error::DbExecutorUnavailable)?;
                placement.with_writer_fence(&workspace, |store| {
                    let value = &submission.result;
                    match subjektiv::job::validate_result(
                        store,
                        &grant.subject_id,
                        &grant.candidate_ids,
                        &attempt.job_id,
                        &attempt.attempt_id,
                        value,
                    ) {
                        Ok(()) => {}
                        Err(subjektiv::api::OperationError::InvalidInput(_)) => {
                            return Ok(Outcome::Correctable {
                                rebuild_surface: true,
                            });
                        }
                        Err(error) => return Err(error.into()),
                    }
                    submission.result = subjektiv::job::with_dispositions(
                        store,
                        &grant.subject_id,
                        &grant.candidate_ids,
                        value,
                    )?;
                    runtime.block_on(catalog.pool().transact(async |tx| {
                        let (current, live) =
                            authorized_attempt(tx, &catalog, &workspace, &source).await?;
                        if current.intent_fingerprint != job.intent_fingerprint || live != attempt {
                            return Err(denied());
                        }
                        check_live_submission(&current, &live, &expected, &submission)?;
                        let now = chrono::Utc::now().to_rfc3339();
                        let accepted = backend_job_result::accept(
                            tx,
                            &workspace,
                            &expected.worker,
                            &submission,
                            &now,
                            Some(&job.intent_fingerprint),
                        )
                        .await?;
                        Ok(Outcome::Accepted(Box::new(accepted)))
                    }))
                })
            })
            .await
    }
}

fn check_live_submission(
    job: &BackendJobRecord,
    attempt: &BackendJobAttemptRecord,
    expected: &JobHostOwner,
    submission: &BackendJobResultSubmission,
) -> Result<()> {
    let deadline =
        chrono::DateTime::parse_from_rfc3339(&attempt.deadline_at).map_err(|_| denied())?;
    if JobHostOwner::try_from(attempt)? != *expected
        || job.state != BackendJobState::Pending
        || attempt.state != BackendJobAttemptState::Dispatched
        || chrono::Utc::now() >= deadline
        || submission.job_id != expected.job_id
        || submission.attempt_id != expected.attempt_id
        || submission.input_digest != expected.input_digest
    {
        return Err(denied());
    }
    Ok(())
}
