//! PostgreSQL adapter for the existing signed Worker attachment workflow.
use super::*;
use crate::worker_source::{PostgresCatalog, VerifiedRuntimeRequestSource};
use attachment_workflow::{AttachmentStages, Fence};
use server_api::CurrentWorkerWorkdirAttachmentResponse as Response;
use std::future::Future;
use workdir::{
    WorkdirSessionCapabilities as Caps, WorkdirSessionEnvironment as Environment,
    management_failure::{WorkdirManagementOperation as Op, WorkdirManagementReason as Reason},
};

type SessionLocks = Arc<Mutex<HashMap<RuntimeWorkerRef, Arc<tokio::sync::Mutex<()>>>>>;

pub(super) struct PostgresAttachmentHost {
    store: Arc<PostgresCatalog>,
    binding: WorkspaceRuntimeBinding,
    runtime: RuntimeRegistry,
    sessions: Arc<Mutex<WorkdirSessionRegistry>>,
    locks: SessionLocks,
    prompt_cache: crate::prompt_settings::WorkspacePromptProjectionCache,
}

impl PostgresAttachmentHost {
    pub(super) fn new(
        store: Arc<PostgresCatalog>,
        native: &catalog_worker_create::VerifiedWorkerRuntime,
    ) -> Self {
        Self {
            store,
            binding: native.binding.clone(),
            runtime: RuntimeRegistry::new(vec![Arc::new(native.runtime.clone())]),
            sessions: Default::default(),
            locks: Default::default(),
            prompt_cache: Default::default(),
        }
    }

    fn session_lock(&self, worker: &RuntimeWorkerRef) -> Arc<tokio::sync::Mutex<()>> {
        self.locks
            .lock()
            .expect("Workdir session lock registry poisoned")
            .entry(worker.clone())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    /// Fence the same connection lifetimes as the ordinary attach/detach workflow.
    /// Publication declines rather than waiting for an in-flight attachment change.
    pub(super) fn try_connection_use(
        &self,
        worker: &RuntimeWorkerRef,
    ) -> std::result::Result<Fence, tokio::sync::TryLockError> {
        self.session_lock(worker).try_lock_owned().map(Arc::new)
    }

    fn worker(
        &self,
        workspace: &str,
        source: &VerifiedRuntimeRequestSource,
    ) -> Result<RuntimeWorkerRef> {
        if workspace != self.binding.workspace_id
            || source.runtime_id != self.binding.runtime_id
            || source.authentication_binding_id != self.binding.binding_id
        {
            return Err(Error::WorkspacePermissionDenied(
                "Workdir request is outside the selected Workspace Runtime".into(),
            ));
        }
        let worker_id = source
            .worker_id
            .as_deref()
            .ok_or_else(|| Error::WorkerSourceIdentity("missing Runtime-bound Worker id".into()))?;
        Ok(RuntimeWorkerRef::new(&source.runtime_id, worker_id))
    }

    async fn observe(
        &self,
        worker: &RuntimeWorkerRef,
        fence: Option<&Fence>,
    ) -> Result<InternalWorkerSummary> {
        let runtime = self.runtime.clone();
        let worker = worker.clone();
        let workspace = self.binding.workspace_id.clone();
        let fence = fence.cloned();
        RemoteWorkerRuntime::run_workdir_on_host(&HostExecutors::shared().host()?, move || {
            let _fence = fence;
            observe_bound_workdir_worker(&runtime, &workspace, &worker)
        })
        .await
    }

    pub(super) async fn attach(
        &self,
        workspace: &str,
        source: VerifiedRuntimeRequestSource,
        input: server_api::CurrentWorkerWorkdirAttachRequest,
    ) -> ApiResult<Response> {
        let worker = self.worker(workspace, &source)?;
        self.observe(&worker, None).await?;
        let (alias, id) = ordinary_attachment_input(input.alias, input.working_directory_id)?;
        let record = self
            .store
            .lookup_self_workdir_attach_registry(workspace, &source, &worker, &id)
            .await?
            .ok_or_else(|| {
                ApiError::workdir_management_source(
                    Error::RuntimeOperationFailed {
                        runtime_id: worker.runtime_id.clone(),
                        code: "working_directory_not_found".into(),
                        message: format!("unknown Workdir `{id}`"),
                    },
                    Op::Attach,
                    Reason::AttachmentRegistryNotFound,
                )
            })?;
        validate_ordinary_attachment_materialization(&record)?;
        match &record.source {
            WorkdirRegistrySource::Repository { .. } => {}
            WorkdirRegistrySource::WorkspaceConfig { .. } => {
                return Err(ApiError::workdir_management_source(
                    Error::WorkspacePermissionDenied(
                        "Use the grant-bound Workspace config attachment operation".into(),
                    ),
                    Op::Attach,
                    Reason::AttachmentGrantBoundRequired,
                ));
            }
            WorkdirRegistrySource::ExternalGrant { .. } => {
                return Err(ApiError::workdir_management_source(
                    Error::RuntimeOperationFailed {
                        runtime_id: "external-workdir-provider".into(),
                        code: "external_workdir_unavailable".into(),
                        message: "External Workdir grant is unavailable".into(),
                    },
                    Op::Attach,
                    Reason::ExternalGrantUnavailable,
                ));
            }
        }
        attachment_workflow::attach(
            &RequestStages { host: self, source },
            &worker,
            alias.as_str(),
            &id,
            Caps::ALL,
        )
        .await
    }

    pub(super) async fn detach(
        &self,
        workspace: &str,
        source: VerifiedRuntimeRequestSource,
        alias: String,
        expected_connection: Option<String>,
    ) -> ApiResult<Response> {
        let worker = self.worker(workspace, &source)?;
        let alias = workdir::WorkdirAttachmentAlias::new(alias)
            .map_err(|error| Error::InvalidInput(error.to_string()))?;
        self.observe(&worker, None).await?;
        attachment_workflow::detach(
            &RequestStages { host: self, source },
            &worker,
            alias.as_str(),
            expected_connection.as_deref(),
        )
        .await
    }

    pub(super) async fn open_environment(
        &self,
        workspace: &str,
        source: VerifiedRuntimeRequestSource,
        request: workdir::workspace::WorkspaceWorkdirSessionOpenRequest,
    ) -> std::result::Result<Environment, InternalWorkdirOperationError> {
        let worker = self.worker(workspace, &source)?;
        let stages = RequestStages { host: self, source };
        let fence = Arc::new(stages.lock(&worker).lock_owned().await);
        let link = stages
            .connected_link(
                &worker,
                &request.target_workdir,
                &request.expected_connection_id,
                &fence,
            )
            .await?;
        Ok(stages.session(&worker, &link).await?.environment())
    }

    pub(super) async fn execute_operation(
        &self,
        workspace: &str,
        source: VerifiedRuntimeRequestSource,
        request: WorkspaceWorkdirSessionOperationRequest,
    ) -> std::result::Result<WorkdirSessionOperationResult, InternalWorkdirOperationError> {
        use WorkdirSessionOperation as Operation;
        use WorkdirSessionOperationResult as Outcome;
        let worker = self.worker(workspace, &source)?;
        let stages = RequestStages { host: self, source };
        let fence = Arc::new(stages.lock(&worker).lock_owned().await);
        let alias = &request.target_workdir;
        let link = stages
            .connected_link(&worker, alias, &request.expected_connection_id, &fence)
            .await?;
        stages
            .authorize_session_operation(&link, &request.operation)
            .await?;
        let sessions = &self.sessions;
        let command = |handle: &CommandHandle| {
            sessions
                .lock()
                .expect("Workdir session registry lock poisoned")
                .command(&worker, alias, handle)
                .ok_or_else(|| {
                    workdir_operation_transport_error(workdir::WorkdirError::UnknownCommand(
                        handle.0.clone(),
                    ))
                })
        };
        let result = match request.operation {
            Operation::CommandStart(request) => {
                require_workdir_command_capacity(sessions, &worker)?;
                let session = stages.session(&worker, &link).await?;
                let handle =
                    start_registered_workdir_command(sessions, &worker, alias, &session, request)
                        .await?;
                Outcome::CommandStart(handle)
            }
            Operation::CommandStatus(handle) => {
                let command = command(&handle)?;
                Outcome::CommandStatus(
                    command
                        .source
                        .command_status(command.provider_handle)
                        .await
                        .map_err(workdir_operation_transport_error)?,
                )
            }
            Operation::CommandOutput(mut request) => {
                let handle = request.handle.clone();
                let command = command(&handle)?;
                request.handle = command.provider_handle;
                let page = command
                    .source
                    .command_output(request)
                    .await
                    .map_err(workdir_operation_transport_error)?;
                if page.terminal.is_some() {
                    retire_terminal_workdir_command(sessions, &worker, &handle).await;
                }
                Outcome::CommandOutput(page)
            }
            Operation::CommandCancel(handle) => {
                let command = command(&handle)?;
                command
                    .source
                    .cancel_command(command.provider_handle)
                    .await
                    .map_err(workdir_operation_transport_error)?;
                Outcome::CommandCancel
            }
            operation => {
                let session = stages.session(&worker, &link).await?;
                execute_workdir_session_operation(&session, operation)
                    .await
                    .map_err(workdir_operation_transport_error)?
            }
        };
        Ok(result)
    }
}

struct RequestStages<'a> {
    host: &'a PostgresAttachmentHost,
    source: VerifiedRuntimeRequestSource,
}

impl RequestStages<'_> {
    async fn saved<T: Send + 'static, F: Future<Output = Result<T>> + Send + 'static>(
        &self,
        fence: &Fence,
        run: impl FnOnce(Arc<PostgresCatalog>, String, VerifiedRuntimeRequestSource) -> F
        + Send
        + 'static,
    ) -> Result<T> {
        let fence = fence.clone();
        let store = self.host.store.clone();
        let workspace = self.workspace().to_owned();
        let source = self.source.clone();
        // A caller dropping the HTTP response cannot cancel an admitted COMMIT
        // and release the fence ahead of its result. No detached retries.
        tokio::spawn(async move {
            let _fence = fence;
            run(store, workspace, source).await
        })
        .await
        .map_err(|_| Error::DbOperationOutcomeUnknown)?
    }

    async fn connected_link(
        &self,
        worker: &RuntimeWorkerRef,
        alias: &str,
        expected: &str,
        fence: &Fence,
    ) -> std::result::Result<WorkerWorkdirLinkRecord, InternalWorkdirOperationError> {
        for imported in [false, true] {
            if let Some(link) = self
                .remaining_filesystem_links(worker)
                .await?
                .into_iter()
                .find(|link| link.alias == alias)
            {
                require_workdir_connection(&link, expected)?;
                return Ok(link);
            }
            if !imported {
                self.import_observation(worker, fence).await?;
            }
        }
        Err(Error::WorkdirAttachmentConflict(format!(
            "Worker has no Workdir attachment alias `{alias}`"
        ))
        .into())
    }

    async fn authorize_session_operation(
        &self,
        link: &WorkerWorkdirLinkRecord,
        operation: &WorkdirSessionOperation,
    ) -> std::result::Result<(), InternalWorkdirOperationError> {
        use workdir::authorization::HostAuthorizationVerification;
        let failure = |error| {
            workdir_operation_transport_error(
                subject_authorization::authorization_failure(
                    &error,
                    HostAuthorizationVerification::RequestVerified,
                )
                .into_workdir_error(),
            )
        };
        let permissions = workdir_authorization::operation_permissions(&link.workdir_id, operation)
            .map_err(failure)?;
        for permission in permissions {
            self.host
                .store
                .with_current_account_workdir_authority(
                    self.workspace(),
                    &self.source,
                    &link.workdir_id,
                    &permission.operation,
                    |grant, config, _, current| {
                        if current.worker != link.worker
                            || current.alias != link.alias
                            || current.connection_id != link.connection_id
                            || !account_grant_allows_operation(
                                self.workspace(),
                                config,
                                &grant,
                                &permission.operation,
                            )?
                        {
                            return Err(Error::WorkspacePermissionDenied(
                                "Current Workdir attachment and operation grant required".into(),
                            ));
                        }
                        Ok(())
                    },
                )
                .await
                .map_err(|error| failure(error.into()))?;
        }
        Ok(())
    }

    async fn session(
        &self,
        worker: &RuntimeWorkerRef,
        link: &WorkerWorkdirLinkRecord,
    ) -> Result<WorkdirSessionHandle> {
        let (record, capabilities) = self
            .host
            .store
            .prepare_self_workdir_session(self.workspace(), &self.source, worker, link)
            .await?;
        let (provider, repository_id) = match &record.source {
            WorkdirRegistrySource::Repository {
                runtime_id,
                repository_id,
            } => (runtime_id, repository_id),
            _ => {
                return Err(Error::WorkspacePermissionDenied(
                    "Workdir has no repository provider".into(),
                ));
            }
        };
        let (grant, launch, state, created_at) = self
            .host
            .store
            .read_current_workdir_profile_inputs(self.workspace(), &self.source)
            .await?;
        let cache = self.host.prompt_cache.clone();
        let policy = HostExecutors::shared()
            .host()?
            .run(move || -> Result<_> {
                postgres_attachment_policy::current(
                    &grant,
                    &launch,
                    &state,
                    &created_at,
                    &cache,
                    capabilities,
                )
                .map_err(|error| error.error)
            })
            .await?;
        self.host
            .store
            .require_self_workdir_repository_without_ssh(
                self.workspace(),
                &self.source,
                repository_id,
            )
            .await?;
        self.close_attachment(worker).await?;
        open_and_register_repository_session(
            &self.host.runtime,
            &self.host.sessions,
            worker,
            link,
            provider,
            &record,
            capabilities.intersection(policy.capabilities),
            policy,
        )
        .await
    }
}

#[async_trait::async_trait]
impl AttachmentStages for RequestStages<'_> {
    type DetachAdmission = ();

    fn admit_detach(&self, _link: &WorkerWorkdirLinkRecord) -> Result<Self::DetachAdmission> {
        // The SQLite managed Change path is not dispatched against this catalog.
        Ok(())
    }

    fn workspace(&self) -> &str {
        &self.host.binding.workspace_id
    }

    fn lock(&self, worker: &RuntimeWorkerRef) -> Arc<tokio::sync::Mutex<()>> {
        self.host.session_lock(worker)
    }

    async fn import_observation(&self, worker: &RuntimeWorkerRef, fence: &Fence) -> ApiResult<()> {
        if !self
            .host
            .store
            .self_workdir_link_history_exists(self.workspace(), &self.source, worker)
            .await?
        {
            let observed = self.host.observe(worker, Some(fence)).await?;
            if !observed.workdir_attachments.is_empty() {
                let records = observed
                    .workdir_attachments
                    .into_iter()
                    .map(|attachment| {
                        (
                            repository_workdir_record_from_observation(
                                self.workspace(),
                                &worker.runtime_id,
                                &attachment.working_directory.summary,
                            ),
                            attachment.alias,
                        )
                    })
                    .collect::<Vec<_>>();
                let worker = worker.clone();
                self.saved(fence, move |store, workspace, source| async move {
                    store
                        .import_self_workdir_observation(&workspace, &source, &worker, &records)
                        .await
                })
                .await?;
            }
        }
        Ok(())
    }

    async fn inspect_attach(
        &self,
        worker: &RuntimeWorkerRef,
        alias: &str,
        id: &str,
        caps: Caps,
        fence: &Fence,
    ) -> Result<Option<(WorkerWorkdirLinkRecord, Caps)>> {
        let (worker, alias, id) = (worker.clone(), alias.to_owned(), id.to_owned());
        self.saved(fence, move |store, workspace, source| async move {
            store
                .inspect_self_workdir_attach(&workspace, &source, &worker, &alias, &id, caps)
                .await
        })
        .await
    }

    async fn inspect_detach(
        &self,
        worker: &RuntimeWorkerRef,
        alias: &str,
        expected_connection: Option<&str>,
    ) -> Result<WorkerWorkdirLinkRecord> {
        self.host
            .store
            .inspect_self_workdir_detach(
                self.workspace(),
                &self.source,
                worker,
                alias,
                expected_connection,
            )
            .await
    }

    async fn save_attach(
        &self,
        link: WorkerWorkdirLinkRecord,
        fence: &Fence,
    ) -> Result<WorkerWorkdirLinkRecord> {
        self.saved(fence, |store, _, source| async move {
            store.save_self_workdir_attach(&source, &link).await
        })
        .await
    }

    async fn save_detach(&self, link: &WorkerWorkdirLinkRecord, fence: &Fence) -> Result<()> {
        let link = link.clone();
        self.saved(fence, |store, _, source| async move {
            store
                .save_self_workdir_detach(
                    &source,
                    &link,
                    &Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
                )
                .await
        })
        .await
    }

    async fn restore(
        &self,
        link: &WorkerWorkdirLinkRecord,
        fence: &Fence,
        _admission: &Self::DetachAdmission,
    ) -> Result<()> {
        let link = link.clone();
        self.saved(fence, async move |store, _, source| {
            store.restore_self_workdir_link(&source, &link).await
        })
        .await
    }

    async fn close_attachment(&self, worker: &RuntimeWorkerRef) -> Result<()> {
        close_worker_attachment_session_in(&self.host.sessions, worker).await
    }

    async fn close_detached_sessions(
        &self,
        worker: &RuntimeWorkerRef,
        link: &WorkerWorkdirLinkRecord,
    ) -> Result<()> {
        self.host
            .runtime
            .close_owned_workdir_sessions(worker, Some(&link.connection_id))
            .await
            .map_err(|error| Error::WorkdirSessionCloseFailed {
                runtime_id: worker.runtime_id.clone(),
                failure: crate::workdir_cleanup_failure::WorkdirCleanupFailure::SessionCloses(
                    vec![error],
                ),
            })?;
        self.close_attachment(worker).await?;
        close_worker_workdir_command_sessions_for_alias(&self.host.sessions, worker, &link.alias)
            .await
            .map_err(|failure| Error::WorkdirSessionCloseFailed {
                runtime_id: worker.runtime_id.clone(),
                failure,
            })
    }

    async fn synchronize(&self, worker: &RuntimeWorkerRef, fence: &Fence) -> ApiResult<()> {
        let attachments = self
            .host
            .store
            .prepare_self_runtime_workdir_attachments(self.workspace(), &self.source, worker, None)
            .await?;
        let fence = fence.clone();
        let runtime = self.host.runtime.clone();
        let worker = worker.clone();
        RemoteWorkerRuntime::run_workdir_on_host(&HostExecutors::shared().host()?, move || {
            let _fence = fence;
            replace_runtime_worker_workdir_attachments(&runtime, &worker, attachments)
        })
        .await
    }

    async fn environment(
        &self,
        worker: &RuntimeWorkerRef,
        link: &WorkerWorkdirLinkRecord,
        caps: Caps,
        open_if_single: bool,
        _fence: &Fence,
    ) -> Result<Environment> {
        if open_if_single && self.remaining_filesystem_links(worker).await?.len() == 1 {
            return Ok(self.session(worker, link).await?.environment());
        }
        Ok(cached_attachment_environment(
            &self.host.sessions,
            worker,
            link,
            caps,
        ))
    }

    async fn remaining_filesystem_links(
        &self,
        worker: &RuntimeWorkerRef,
    ) -> Result<Vec<WorkerWorkdirLinkRecord>> {
        self.host
            .store
            .list_self_active_filesystem_workdir_links(self.workspace(), &self.source, worker)
            .await
    }

    async fn open_session(
        &self,
        worker: &RuntimeWorkerRef,
        link: &WorkerWorkdirLinkRecord,
        _fence: &Fence,
    ) -> Result<()> {
        self.session(worker, link).await.map(|_| ())
    }

    async fn refresh_session(&self, worker: &RuntimeWorkerRef, fence: &Fence) -> Result<()> {
        self.close_attachment(worker).await?;
        let remaining = self.remaining_filesystem_links(worker).await?;
        if let [link] = remaining.as_slice() {
            self.open_session(worker, link, fence).await?;
        }
        Ok(())
    }

    async fn refresh_projection(&self, worker: &RuntimeWorkerRef) -> Result<()> {
        // In the isolated catalog attachment/inventory readers derive the view
        // from PG on demand. Verify their authoritative projection inputs; no
        // SQLite-only subscription journal is cast as a successful publication.
        self.host
            .store
            .self_workdir_projection_inputs(self.workspace(), &self.source, worker)
            .await
            .map(|_| ())
    }
}
