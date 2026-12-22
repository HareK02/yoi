//! Existing receipt operation on a catalog-backed current attempt. Read-only
//! lookup never opens the signed POST's independent Job Host admission gate.
use super::{
    backend_job_result, backend_jobs, catalog::PostgresCatalog, worker_lifecycle, worker_ticket,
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
use tokio_postgres::Transaction;
use worker_runtime::identity::RuntimeWorkerRef;

fn denied() -> Error {
    Error::WorkspacePermissionDenied("Backend Job receipt unavailable".into())
}

async fn authorized_attempt(
    tx: &Transaction<'_>,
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
    backend_jobs::read_owned_job_attempt(tx, workspace, &worker)
        .await?
        .ok_or_else(denied)
}

impl PostgresCatalog {
    pub(crate) async fn with_backend_job_receipt<T: Send>(
        &self,
        workspace: &str,
        source: &VerifiedRuntimeRequestSource,
        project: impl FnOnce(BackendJobRecord, BackendJobAttemptRecord) -> Result<T> + Send,
    ) -> Result<T> {
        self.pool()
            .transact(async |tx| {
                let (job, attempt) = authorized_attempt(tx, workspace, source).await?;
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
                let _job = backend_jobs::read_job_inner(tx, workspace, &expected.job_id, true)
                    .await?
                    .ok_or_else(denied)?;
                let (job, attempt) = authorized_attempt(tx, workspace, source).await?;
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
                )
                .await
            })
            .await
    }
}
