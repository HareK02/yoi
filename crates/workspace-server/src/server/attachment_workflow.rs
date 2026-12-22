//! Ordinary Worker attachment ordering, independent of the saved stages.
//!
//! Keep the same per-Worker session fence from inspection through publication and
//! compensation. An uncertain primary outcome must not produce an inverse write.

use super::*;
use server_api::{
    CurrentWorkerWorkdirAttachmentResponse as Response,
    workdir_management_error::WorkdirAttachmentFailureStage as Stage,
};
use workdir::{
    WorkdirSessionCapabilities as Caps, WorkdirSessionEnvironment as Environment,
    management_failure::WorkdirManagementOperation as Op,
};

pub(super) type Fence = Arc<tokio::sync::OwnedMutexGuard<()>>;

#[async_trait::async_trait]
pub(super) trait AttachmentStages: Sync {
    type DetachAdmission: Send + Sync;

    fn workspace(&self) -> &str;
    fn admit_detach(&self, link: &WorkerWorkdirLinkRecord) -> Result<Self::DetachAdmission>;
    fn lock(&self, worker: &RuntimeWorkerRef) -> Arc<tokio::sync::Mutex<()>>;
    async fn import_observation(&self, worker: &RuntimeWorkerRef, fence: &Fence) -> ApiResult<()>;
    async fn inspect_attach(
        &self,
        worker: &RuntimeWorkerRef,
        alias: &str,
        id: &str,
        capabilities: Caps,
        fence: &Fence,
    ) -> Result<Option<(WorkerWorkdirLinkRecord, Caps)>>;
    async fn inspect_detach(
        &self,
        worker: &RuntimeWorkerRef,
        alias: &str,
        expected_connection: Option<&str>,
    ) -> Result<WorkerWorkdirLinkRecord>;
    async fn save_attach(
        &self,
        link: WorkerWorkdirLinkRecord,
        fence: &Fence,
    ) -> Result<WorkerWorkdirLinkRecord>;
    async fn save_detach(&self, link: &WorkerWorkdirLinkRecord, fence: &Fence) -> Result<()>;
    async fn restore(
        &self,
        link: &WorkerWorkdirLinkRecord,
        fence: &Fence,
        admission: &Self::DetachAdmission,
    ) -> Result<()>;
    async fn close_attachment(&self, worker: &RuntimeWorkerRef) -> Result<()>;
    async fn close_detached_sessions(
        &self,
        worker: &RuntimeWorkerRef,
        link: &WorkerWorkdirLinkRecord,
    ) -> Result<()>;
    async fn synchronize(&self, worker: &RuntimeWorkerRef, fence: &Fence) -> ApiResult<()>;
    async fn environment(
        &self,
        worker: &RuntimeWorkerRef,
        link: &WorkerWorkdirLinkRecord,
        caps: Caps,
        open_if_single: bool,
        fence: &Fence,
    ) -> Result<Environment>;
    async fn remaining_filesystem_links(
        &self,
        worker: &RuntimeWorkerRef,
    ) -> Result<Vec<WorkerWorkdirLinkRecord>>;
    async fn open_session(
        &self,
        worker: &RuntimeWorkerRef,
        link: &WorkerWorkdirLinkRecord,
        fence: &Fence,
    ) -> Result<()>;
    async fn refresh_session(&self, worker: &RuntimeWorkerRef, fence: &Fence) -> Result<()>;
    async fn refresh_projection(&self, worker: &RuntimeWorkerRef) -> Result<()>;
}

pub(super) async fn attach(
    stages: &impl AttachmentStages,
    worker: &RuntimeWorkerRef,
    alias: &str,
    id: &str,
    capabilities: Caps,
) -> ApiResult<Response> {
    let fence = Arc::new(stages.lock(worker).lock_owned().await);
    stages.import_observation(worker, &fence).await?;
    if let Some((link, effective)) = stages
        .inspect_attach(worker, alias, id, capabilities, &fence)
        .await?
    {
        stages.synchronize(worker, &fence).await?;
        stages
            .refresh_projection(worker)
            .await
            .map_err(|error| ApiError::attachment_projection_failure(error, Op::Attach))?;
        let environment = stages
            .environment(worker, &link, effective, false, &fence)
            .await?;
        return Ok(Response {
            workspace_id: stages.workspace().into(),
            alias: link.alias,
            working_directory_id: id.into(),
            connection_id: link.connection_id,
            capabilities: effective,
            environment: Some(environment),
            attached: true,
            already_attached: true,
        });
    }
    stages.close_attachment(worker).await?;
    let link = stages
        .save_attach(
            WorkerWorkdirLinkRecord {
                connection_id: String::new(),
                workspace_id: stages.workspace().into(),
                worker: worker.clone(),
                workdir_id: id.into(),
                alias: alias.into(),
                capabilities,
                linked_at: Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true),
                unlinked_at: None,
            },
            &fence,
        )
        .await?;
    let undo = Compensation::DetachNewLink;
    if let Err(error) = stages.synchronize(worker, &fence).await {
        return Err(compensate(stages, worker, &link, &fence, undo, false, false, error).await);
    }
    let environment = match stages
        .environment(worker, &link, capabilities, true, &fence)
        .await
    {
        Ok(environment) => environment,
        Err(error) => {
            return Err(compensate(
                stages,
                worker,
                &link,
                &fence,
                undo,
                true,
                false,
                error.into(),
            )
            .await);
        }
    };
    if let Err(error) = stages.refresh_projection(worker).await {
        let error = ApiError::attachment_projection_failure(error, Op::Attach);
        return Err(compensate(stages, worker, &link, &fence, undo, true, true, error).await);
    }
    Ok(Response {
        workspace_id: stages.workspace().into(),
        alias: alias.into(),
        working_directory_id: id.into(),
        connection_id: link.connection_id,
        capabilities,
        environment: Some(environment),
        attached: true,
        already_attached: false,
    })
}

pub(super) async fn detach(
    stages: &impl AttachmentStages,
    worker: &RuntimeWorkerRef,
    alias: &str,
    expected_connection: Option<&str>,
) -> ApiResult<Response> {
    let fence = Arc::new(stages.lock(worker).lock_owned().await);
    let link = stages
        .inspect_detach(worker, alias, expected_connection)
        .await?;
    // Do not expose space freed by the unlink to competing writers while
    // this request may still restore the previous connection.
    let admission = stages.admit_detach(&link)?;
    stages.close_detached_sessions(worker, &link).await?;
    // Even unconditional HTTP requests condition the mutation on the inspected lifetime.
    stages.save_detach(&link, &fence).await?;
    let undo = Compensation::RestorePreviousLink(admission);
    if let Err(error) = stages.synchronize(worker, &fence).await {
        return Err(compensate(stages, worker, &link, &fence, undo, false, false, error).await);
    }
    let remaining = stages.remaining_filesystem_links(worker).await?;
    if remaining.len() == 1
        && let Err(error) = stages.open_session(worker, &remaining[0], &fence).await
    {
        return Err(compensate(
            stages,
            worker,
            &link,
            &fence,
            undo,
            true,
            false,
            error.into(),
        )
        .await);
    }
    if let Err(error) = stages.refresh_projection(worker).await {
        let error = ApiError::attachment_projection_failure(error, Op::Detach);
        return Err(compensate(stages, worker, &link, &fence, undo, true, true, error).await);
    }
    Ok(Response {
        workspace_id: stages.workspace().into(),
        alias: alias.into(),
        working_directory_id: link.workdir_id,
        connection_id: link.connection_id,
        capabilities: Caps::EMPTY,
        environment: None,
        attached: false,
        already_attached: false,
    })
}

pub(super) enum Compensation<Admission> {
    DetachNewLink,
    RestorePreviousLink(Admission),
}

pub(super) async fn compensate<S: AttachmentStages>(
    stages: &S,
    worker: &RuntimeWorkerRef,
    link: &WorkerWorkdirLinkRecord,
    fence: &Fence,
    action: Compensation<S::DetachAdmission>,
    synchronize_runtime: bool,
    refresh_session: bool,
    mut primary: ApiError,
) -> ApiError {
    if primary.attachment_outcome_unknown() {
        return primary;
    }
    let (stage, outcome) = match &action {
        Compensation::DetachNewLink => (
            Stage::DetachBackendLink,
            stages.save_detach(link, fence).await,
        ),
        Compensation::RestorePreviousLink(admission) => (
            Stage::RestoreBackendLink,
            stages.restore(link, fence, admission).await,
        ),
    };
    if let Err(error) = outcome {
        primary.attachment_failures.push((stage, error.into()));
        // Without a confirmed inverse write, do not publish an assumed set.
        return primary;
    }
    if synchronize_runtime && let Err(error) = stages.synchronize(worker, fence).await {
        primary
            .attachment_failures
            .push((Stage::SyncRuntimeAttachments, error));
        return primary;
    }
    if refresh_session && let Err(error) = stages.refresh_session(worker, fence).await {
        primary
            .attachment_failures
            .push((Stage::RefreshSession, error.into()));
    }
    primary
}

pub(crate) fn reattach_capabilities(
    existing: &WorkerWorkdirLinkRecord,
    worker: &RuntimeWorkerRef,
    requested: Caps,
) -> Result<Caps> {
    if existing.worker != *worker {
        return Err(Error::WorkdirOccupied {
            workdir_id: existing.workdir_id.clone(),
            runtime_id: existing.worker.runtime_id.clone(),
            worker_id: existing.worker.worker_id.clone(),
        });
    }
    Ok(existing.capabilities.intersection(requested))
}

pub(crate) fn require_available_alias(
    links: impl IntoIterator<Item = WorkerWorkdirLinkRecord>,
    worker: &RuntimeWorkerRef,
    alias: &str,
) -> Result<()> {
    if let Some(existing) = links
        .into_iter()
        .find(|link| link.unlinked_at.is_none() && link.alias == alias)
    {
        return Err(Error::WorkdirAttachmentConflict(format!(
            "Worker {}:{} attachment alias '{}' is already bound to Workdir {}",
            worker.runtime_id, worker.worker_id, alias, existing.workdir_id
        )));
    }
    Ok(())
}

pub(crate) fn select_detach_link(
    links: impl IntoIterator<Item = WorkerWorkdirLinkRecord>,
    worker: &RuntimeWorkerRef,
    alias: &str,
    expected_connection: Option<&str>,
) -> Result<WorkerWorkdirLinkRecord> {
    let link = links
        .into_iter()
        .find(|link| link.unlinked_at.is_none() && link.alias == alias)
        .ok_or_else(|| {
            Error::WorkdirAttachmentConflict(format!(
                "Worker {}:{} has no Workdir attachment `{alias}`",
                worker.runtime_id, worker.worker_id
            ))
        })?;
    if expected_connection.is_some_and(|id| id != link.connection_id) {
        return Err(Error::WorkdirAttachmentConflict(format!(
            "Workdir attachment `{alias}` connection changed during detach"
        )));
    }
    Ok(link)
}

#[async_trait::async_trait]
impl AttachmentStages for WorkspaceApi {
    type DetachAdmission = Arc<crate::store::managed_workdirs::WorkdirConnectionAdmission>;

    fn admit_detach(&self, link: &WorkerWorkdirLinkRecord) -> Result<Self::DetachAdmission> {
        self.config_store
            .try_admit_workdir_connections(&link.workspace_id, [link.workdir_id.as_str()])
            .map(Arc::new)
    }

    fn workspace(&self) -> &str {
        self.workspace_id()
    }

    fn lock(&self, worker: &RuntimeWorkerRef) -> Arc<tokio::sync::Mutex<()>> {
        current_worker_session_lock(self, worker)
    }

    async fn import_observation(&self, worker: &RuntimeWorkerRef, fence: &Fence) -> ApiResult<()> {
        import_current_worker_workdir_observation(self, worker, Some(fence)).await
    }

    async fn inspect_attach(
        &self,
        worker: &RuntimeWorkerRef,
        alias: &str,
        id: &str,
        capabilities: Caps,
        fence: &Fence,
    ) -> Result<Option<(WorkerWorkdirLinkRecord, Caps)>> {
        let worker = worker.clone();
        let alias = alias.to_owned();
        let id = id.to_owned();
        run_worker_workdir_db_stage_locked(self, fence, move |api| {
            let existing = api
                .store
                .list_workdir_worker_links(api.workspace_id(), &id)?
                .into_iter()
                .next();
            if let Some(existing) = existing {
                let effective = reattach_capabilities(&existing, &worker, capabilities)?;
                if effective != existing.capabilities {
                    let mut attenuated = existing.clone();
                    attenuated.capabilities = effective;
                    api.store.attach_worker_workdir(&attenuated)?;
                }
                return Ok(Some((existing, effective)));
            }
            require_available_alias(
                api.store
                    .list_worker_workdir_links(api.workspace_id(), &worker)?,
                &worker,
                &alias,
            )?;
            Ok(None)
        })
        .await
    }

    async fn inspect_detach(
        &self,
        worker: &RuntimeWorkerRef,
        alias: &str,
        expected_connection: Option<&str>,
    ) -> Result<WorkerWorkdirLinkRecord> {
        let api = self.clone();
        let worker = worker.clone();
        let alias = alias.to_owned();
        let expected_connection = expected_connection.map(str::to_owned);
        self.store
            .db_executor()
            .run(move || {
                select_detach_link(
                    api.store
                        .list_worker_workdir_links(api.workspace_id(), &worker)?,
                    &worker,
                    &alias,
                    expected_connection.as_deref(),
                )
            })
            .await
    }

    async fn save_attach(
        &self,
        link: WorkerWorkdirLinkRecord,
        fence: &Fence,
    ) -> Result<WorkerWorkdirLinkRecord> {
        run_worker_workdir_db_stage_locked(self, fence, move |api| {
            api.store.attach_worker_workdir(&link)
        })
        .await
    }

    async fn save_detach(&self, link: &WorkerWorkdirLinkRecord, fence: &Fence) -> Result<()> {
        let link = link.clone();
        run_worker_workdir_db_stage_locked(self, fence, move |api| {
            api.store
                .detach_worker_workdir_connection(
                    api.workspace_id(),
                    &link.worker,
                    &link.alias,
                    &link.connection_id,
                    &Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
                )
                .map(|_| ())
        })
        .await
    }

    async fn restore(
        &self,
        link: &WorkerWorkdirLinkRecord,
        fence: &Fence,
        admission: &Self::DetachAdmission,
    ) -> Result<()> {
        let link = link.clone();
        let admission = admission.clone();
        run_worker_workdir_db_stage_locked(self, fence, move |api| {
            // A queued restore can outlive its HTTP waiter. Keep the Workdir
            // claim alongside the Worker fence until the write finishes.
            let _admission = admission;
            api.store.restore_worker_workdir_connection(&link)
        })
        .await
    }

    async fn close_attachment(&self, worker: &RuntimeWorkerRef) -> Result<()> {
        close_current_worker_attachment_session_locked(self, worker).await
    }

    async fn close_detached_sessions(
        &self,
        worker: &RuntimeWorkerRef,
        link: &WorkerWorkdirLinkRecord,
    ) -> Result<()> {
        self.runtime
            .close_owned_workdir_sessions(worker, Some(&link.connection_id))
            .await
            .map_err(|error| Error::WorkdirSessionCloseFailed {
                runtime_id: worker.runtime_id.clone(),
                failure: crate::workdir_cleanup_failure::WorkdirCleanupFailure::SessionCloses(
                    vec![error],
                ),
            })?;
        close_current_worker_attachment_session_locked(self, worker).await?;
        close_current_worker_command_sessions_for_alias_locked(self, worker, &link.alias).await
    }

    async fn synchronize(&self, worker: &RuntimeWorkerRef, fence: &Fence) -> ApiResult<()> {
        sync_runtime_worker_workdir_attachments_locked(self, worker, fence).await
    }

    async fn environment(
        &self,
        worker: &RuntimeWorkerRef,
        link: &WorkerWorkdirLinkRecord,
        capabilities: Caps,
        open_if_single: bool,
        fence: &Fence,
    ) -> Result<Environment> {
        current_worker_attachment_environment_locked(
            self,
            worker,
            link,
            capabilities,
            open_if_single,
            fence,
        )
        .await
    }

    async fn remaining_filesystem_links(
        &self,
        worker: &RuntimeWorkerRef,
    ) -> Result<Vec<WorkerWorkdirLinkRecord>> {
        let api = self.clone();
        let worker = worker.clone();
        self.store
            .db_executor()
            .run(move || active_filesystem_workdir_links(&api, &worker))
            .await
    }

    async fn open_session(
        &self,
        worker: &RuntimeWorkerRef,
        link: &WorkerWorkdirLinkRecord,
        fence: &Fence,
    ) -> Result<()> {
        open_current_worker_workdir_session_locked(self, worker, link, fence)
            .await
            .map(|_| ())
    }

    async fn refresh_session(&self, worker: &RuntimeWorkerRef, fence: &Fence) -> Result<()> {
        refresh_current_worker_session_locked(self, worker, fence).await
    }

    async fn refresh_projection(&self, worker: &RuntimeWorkerRef) -> Result<()> {
        self.worker_projection.refresh_async(worker).await
    }
}
