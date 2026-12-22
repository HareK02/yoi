//! Read an accepted Job receipt for its currently bound Worker. No dispatch,
//! result application, or reconciliation mutation may occur in this path.

use super::{backend_jobs, catalog::PostgresCatalog, worker_lifecycle, worker_ticket};
use crate::{
    Error, Result,
    backend_job::{BackendJobAttemptRecord, BackendJobRecord},
    worker_source::VerifiedRuntimeRequestSource,
};

impl PostgresCatalog {
    pub(crate) async fn with_backend_job_receipt<T: Send>(
        &self,
        workspace: &str,
        source: &VerifiedRuntimeRequestSource,
        project: impl FnOnce(BackendJobRecord, BackendJobAttemptRecord) -> Result<T> + Send,
    ) -> Result<T> {
        let denied = || Error::WorkspacePermissionDenied("Backend Job receipt unavailable".into());
        let worker = source.worker_id.as_deref().ok_or_else(denied)?;
        self.pool()
            .transact(async |tx| {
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
                let worker =
                    worker_runtime::identity::RuntimeWorkerRef::new(&source.runtime_id, worker);
                let (job, attempt) = backend_jobs::read_owned_job_attempt(tx, workspace, &worker)
                    .await?
                    .ok_or_else(denied)?;
                project(job, attempt)
            })
            .await
    }
}
