//! PostgreSQL adapter for the existing signed Worker attachment workflow.
use super::{external_sharing::PostgresExternalSharing, *};
use crate::worker_source::{PostgresCatalog, VerifiedRuntimeRequestSource};
use attachment_workflow::{AttachmentStages, Fence};
use server_api::CurrentWorkerWorkdirAttachmentResponse as Response;
use std::{future::Future, sync::Weak};
use workdir::{
    WorkdirSessionCapabilities as Caps, WorkdirSessionEnvironment as Environment,
    http::ProviderWorkdirSourcePolicy,
    management_failure::{WorkdirManagementOperation as Op, WorkdirManagementReason as Reason},
};

mod external_cleanup;

type SessionLocks = Arc<Mutex<HashMap<RuntimeWorkerRef, Arc<tokio::sync::Mutex<()>>>>>;

#[derive(Clone)]
struct LiveExternal {
    grant: ExternalWorkdirGrantRecord,
    connection: Arc<ExternalProviderConnection>,
}

impl LiveExternal {
    fn require_available(&self) -> Result<()> {
        if self.connection.grant_id != self.grant.grant_id
            || self.connection.workdir_id != self.grant.workdir_id
            || self.connection.provider_instance_id != self.grant.provider_instance_id
            || self.connection.generation != self.grant.generation
            || self.connection.access_fenced.load(Ordering::Acquire)
            || self.connection.sender.is_closed()
            || self
                .connection
                .expires_at
                .is_some_and(|deadline| deadline <= Utc::now())
        {
            return Err(Error::WorkdirAttachmentConflict(
                "External Workdir provider lifetime is no longer available".into(),
            ));
        }
        Ok(())
    }

    fn capabilities(&self) -> Result<Caps> {
        Ok(external_workdir_capabilities(&self.grant.permissions)?
            .intersection(self.connection.capabilities))
    }
}

#[derive(Clone)]
struct AttachSource {
    kind: WorkdirRegistrySource,
    external: Option<LiveExternal>,
}

impl AttachSource {
    fn checked_grant(&self) -> Result<Option<&ExternalWorkdirGrantRecord>> {
        self.external
            .as_ref()
            .map(|external| {
                external.require_available()?;
                Ok(&external.grant)
            })
            .transpose()
    }
}

struct SessionBinding {
    record: WorkdirRegistryRecord,
    capabilities: Caps,
    external: Option<LiveExternal>,
}

struct CommandBinding {
    connection_id: String,
    external: Option<(
        Weak<ExternalProviderConnection>,
        ProviderWorkdirSourcePolicy,
    )>,
}

pub(super) struct PostgresAttachmentHost {
    store: Arc<PostgresCatalog>,
    external: Arc<PostgresExternalSharing>,
    binding: WorkspaceRuntimeBinding,
    runtime: RuntimeRegistry,
    sessions: Arc<Mutex<WorkdirSessionRegistry>>,
    locks: SessionLocks,
    command_bindings: Mutex<HashMap<(RuntimeWorkerRef, CommandHandle), CommandBinding>>,
    prompt_cache: crate::prompt_settings::WorkspacePromptProjectionCache,
}

impl PostgresAttachmentHost {
    pub(super) fn new(
        store: Arc<PostgresCatalog>,
        native: &catalog_worker_create::VerifiedWorkerRuntime,
        external: Arc<PostgresExternalSharing>,
    ) -> Self {
        Self {
            store,
            external,
            binding: native.binding.clone(),
            runtime: RuntimeRegistry::new(vec![Arc::new(native.runtime.clone())]),
            sessions: Default::default(),
            locks: Default::default(),
            command_bindings: Default::default(),
            prompt_cache: Default::default(),
        }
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

    fn worker_lock(&self, worker: &RuntimeWorkerRef) -> Arc<tokio::sync::Mutex<()>> {
        self.locks
            .lock()
            .expect("Workdir session lock registry poisoned")
            .entry(worker.clone())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    /// Fence the same connection lifetimes as the ordinary attach/detach
    /// workflow (added by the merged develop host; delegates to worker_lock).
    pub(super) fn try_connection_use(
        &self,
        worker: &RuntimeWorkerRef,
    ) -> std::result::Result<Fence, tokio::sync::TryLockError> {
        self.worker_lock(worker).try_lock_owned().map(Arc::new)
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

    async fn live_external(&self, record: &WorkdirRegistryRecord) -> Result<Option<LiveExternal>> {
        let WorkdirRegistrySource::ExternalGrant { grant_id } = &record.source else {
            return Ok(None);
        };
        let (grant, connection) = self
            .external
            .connected(&record.workspace_id, grant_id, &record.workdir_id)
            .await?;
        let live = LiveExternal { grant, connection };
        live.require_available()?;
        Ok(Some(live))
    }

    fn remember_command(
        &self,
        worker: &RuntimeWorkerRef,
        handle: CommandHandle,
        binding: CommandBinding,
    ) {
        self.prune_command_bindings();
        self.command_bindings
            .lock()
            .expect("Workdir command bindings lock poisoned")
            .insert((worker.clone(), handle), binding);
    }

    fn prune_command_bindings(&self) {
        let sessions = self
            .sessions
            .lock()
            .expect("Workdir session registry lock poisoned");
        // The shared registry bounds terminal handles per Worker. Prune this
        // authority metadata with that registry, not with another retention policy.
        self.command_bindings
            .lock()
            .expect("Workdir command bindings lock poisoned")
            .retain(|key, _| sessions.commands.contains_key(key));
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
            WorkdirRegistrySource::ExternalGrant { .. } => {}
        }
        let external = self.live_external(&record).await.map_err(|error| {
            ApiError::workdir_management_source(error, Op::Attach, Reason::ExternalGrantUnavailable)
        })?;
        let capabilities = external
            .as_ref()
            .map(LiveExternal::capabilities)
            .transpose()?
            .unwrap_or(Caps::ALL);
        let stages = RequestStages {
            host: self,
            source,
            attach_source: Some(AttachSource {
                kind: record.source,
                external,
            }),
        };
        attachment_workflow::attach(&stages, &worker, alias.as_str(), &id, capabilities).await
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
            &RequestStages {
                host: self,
                source,
                attach_source: None,
            },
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
        let stages = RequestStages {
            host: self,
            source,
            attach_source: None,
        };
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
        let stages = RequestStages {
            host: self,
            source,
            attach_source: None,
        };
        let fence = Arc::new(stages.lock(&worker).lock_owned().await);
        let alias = &request.target_workdir;
        let link = stages
            .connected_link(&worker, alias, &request.expected_connection_id, &fence)
            .await?;
        let binding = stages.binding(&worker, &link).await?;
        stages
            .authorize_session_operation(&link, &binding.record.source, &request.operation)
            .await?;
        let sessions = &self.sessions;
        let command = |handle: &CommandHandle,
                       policy: Option<&ProviderWorkdirSourcePolicy>|
         -> std::result::Result<_, InternalWorkdirOperationError> {
            let missing = || {
                workdir_operation_transport_error(workdir::WorkdirError::UnknownCommand(
                    handle.0.clone(),
                ))
            };
            let command = sessions
                .lock()
                .expect("Workdir session registry lock poisoned")
                .command(&worker, alias, handle)
                .ok_or_else(missing)?;
            let bindings = self
                .command_bindings
                .lock()
                .expect("Workdir command bindings lock poisoned");
            let saved = bindings
                .get(&(worker.clone(), handle.clone()))
                .ok_or_else(missing)?;
            if saved.connection_id != link.connection_id {
                return Err(missing().into());
            }
            match (&saved.external, &binding.external) {
                (None, None) => {}
                (Some((previous, original_policy)), Some(current))
                    if previous.ptr_eq(&Arc::downgrade(&current.connection)) =>
                {
                    current.require_available()?;
                    if policy.is_some_and(|policy| policy != original_policy) {
                        return Err(Error::WorkspacePermissionDenied(
                            "External Workdir command output requires unchanged source scope"
                                .into(),
                        )
                        .into());
                    }
                }
                _ => return Err(missing().into()),
            }
            Ok(command)
        };
        let result = match request.operation {
            Operation::CommandStart(request) => {
                require_workdir_command_capacity(sessions, &worker)?;
                let policy = stages.source_policy(binding.capabilities).await?;
                let stamp = CommandBinding {
                    connection_id: link.connection_id.clone(),
                    external: binding
                        .external
                        .as_ref()
                        .map(|live| (Arc::downgrade(&live.connection), policy.clone())),
                };
                let session = stages.open_binding(&worker, &link, binding, policy).await?;
                let handle =
                    start_registered_workdir_command(sessions, &worker, alias, &session, request)
                        .await?;
                self.remember_command(&worker, handle.clone(), stamp);
                Outcome::CommandStart(handle)
            }
            Operation::CommandStatus(handle) => {
                let command = command(&handle, None)?;
                drop(fence);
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
                let policy = if binding.external.is_some() {
                    let policy = stages.source_policy(binding.capabilities).await?;
                    if !policy
                        .capabilities
                        .supports(workdir::WorkdirSessionCapability::Command)
                    {
                        return Err(Error::WorkspacePermissionDenied(
                            "The current Workdir source does not permit command output".into(),
                        )
                        .into());
                    }
                    Some(policy)
                } else {
                    None
                };
                let command = command(&handle, policy.as_ref())?;
                // Do not block cancellation behind a waiting output reader.
                // The saved handle holds only the exact prior session and provider.
                drop(fence);
                request.handle = command.provider_handle;
                let page = command
                    .source
                    .command_output(request)
                    .await
                    .map_err(workdir_operation_transport_error)?;
                if page.terminal.is_some() {
                    let _fence = stages.lock(&worker).lock_owned().await;
                    retire_terminal_workdir_command(sessions, &worker, &handle).await;
                    self.prune_command_bindings();
                }
                Outcome::CommandOutput(page)
            }
            Operation::CommandCancel(handle) => {
                let command = command(&handle, None)?;
                drop(fence);
                command
                    .source
                    .cancel_command(command.provider_handle)
                    .await
                    .map_err(workdir_operation_transport_error)?;
                Outcome::CommandCancel
            }
            operation => {
                let policy = stages.source_policy(binding.capabilities).await?;
                let session = stages.open_binding(&worker, &link, binding, policy).await?;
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
    attach_source: Option<AttachSource>,
}

impl RequestStages<'_> {
    fn prepared_attach(&self) -> Result<&AttachSource> {
        self.attach_source.as_ref().ok_or_else(|| {
            Error::WorkdirAttachmentConflict("Missing prepared Workdir attachment source".into())
        })
    }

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
        expected_source: &WorkdirRegistrySource,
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
                    |grant, config, record, current| {
                        if current.worker != link.worker
                            || current.alias != link.alias
                            || current.connection_id != link.connection_id
                            || &record.source != expected_source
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

    async fn binding(
        &self,
        worker: &RuntimeWorkerRef,
        link: &WorkerWorkdirLinkRecord,
    ) -> Result<SessionBinding> {
        let record = self
            .host
            .store
            .lookup_self_workdir_attach_registry(
                self.workspace(),
                &self.source,
                worker,
                &link.workdir_id,
            )
            .await?
            .ok_or_else(|| Error::RuntimeOperationFailed {
                runtime_id: worker.runtime_id.clone(),
                code: "working_directory_not_found".into(),
                message: format!(
                    "attached Workdir {} is not registered in this Workspace",
                    link.workdir_id
                ),
            })?;
        let external = self.host.live_external(&record).await?;
        let expected = self
            .attach_source
            .as_ref()
            .and_then(|source| source.external.as_ref())
            .filter(|prepared| prepared.grant.workdir_id == link.workdir_id);
        let external = if let Some(expected) = expected {
            if !external
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(&expected.connection, &current.connection))
            {
                return Err(Error::WorkdirAttachmentConflict(
                    "External Workdir provider lifetime changed during attachment".into(),
                ));
            }
            Some(expected.clone())
        } else {
            external
        };
        let (record, mut capabilities) = self
            .host
            .store
            .prepare_self_workdir_session(
                self.workspace(),
                &self.source,
                worker,
                link,
                &record.source,
                external.as_ref().map(|live| &live.grant),
            )
            .await?;
        if let Some(external) = &external {
            capabilities = capabilities.intersection(external.capabilities()?);
        }
        Ok(SessionBinding {
            record,
            capabilities,
            external,
        })
    }

    async fn source_policy(&self, capabilities: Caps) -> Result<ProviderWorkdirSourcePolicy> {
        let (grant, launch, state, created_at) = self
            .host
            .store
            .read_current_workdir_profile_inputs(self.workspace(), &self.source)
            .await?;
        let cache = self.host.prompt_cache.clone();
        HostExecutors::shared()
            .host()?
            .run(move || {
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
            .await
    }

    async fn session(
        &self,
        worker: &RuntimeWorkerRef,
        link: &WorkerWorkdirLinkRecord,
    ) -> Result<WorkdirSessionHandle> {
        let binding = self.binding(worker, link).await?;
        let policy = self.source_policy(binding.capabilities).await?;
        self.open_binding(worker, link, binding, policy).await
    }

    async fn open_binding(
        &self,
        worker: &RuntimeWorkerRef,
        link: &WorkerWorkdirLinkRecord,
        binding: SessionBinding,
        policy: ProviderWorkdirSourcePolicy,
    ) -> Result<WorkdirSessionHandle> {
        let capabilities = binding.capabilities.intersection(policy.capabilities);
        if let Some(external) = binding.external {
            self.close_attachment(worker).await?;
            // Closing the previous owner may await the provider. Recheck the
            // saved lifetime, source, and grant before registering a new source.
            let (_, current) = self
                .host
                .store
                .prepare_self_workdir_session(
                    self.workspace(),
                    &self.source,
                    worker,
                    link,
                    &binding.record.source,
                    Some(&external.grant),
                )
                .await?;
            external.require_available()?;
            if capabilities.intersection(current) != capabilities {
                return Err(Error::WorkdirAttachmentConflict(
                    "Workdir capabilities changed during session open".into(),
                ));
            }
            // Ordinary PG attachment cannot adopt a prepared spawn/managed
            // source. Always construct the broker from the checked live lifetime.
            let source: WorkdirSessionHandle = Arc::new(
                ExternalProviderWorkdirSession::new(
                    external.connection,
                    Some(ExternalProviderAuditContext {
                        store: ExternalProviderAuditStore::Postgres(self.host.store.clone()),
                        workspace_id: self.workspace().to_owned(),
                        actor_key: format!("{}:{}", worker.runtime_id, worker.worker_id),
                        attachment_alias: link.alias.clone(),
                    }),
                )
                .with_source_policy(policy),
            );
            let session =
                workdir::WorkdirToolBroker::with_capabilities(source, capabilities).tool_session();
            let replaced = self
                .host
                .sessions
                .lock()
                .expect("Workdir session registry lock poisoned")
                .insert_attachment(worker.clone(), session.clone());
            if let Some(replaced) = replaced {
                replaced
                    .close()
                    .await
                    .map_err(|error| Error::RuntimeOperationFailed {
                        runtime_id: worker.runtime_id.clone(),
                        code: "duplicate_workdir_session_close_failed".into(),
                        message: error.to_string(),
                    })?;
            }
            return Ok(session);
        }
        let WorkdirRegistrySource::Repository {
            runtime_id,
            repository_id,
        } = &binding.record.source
        else {
            return Err(Error::WorkspacePermissionDenied(
                "Workdir has no repository provider".into(),
            ));
        };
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
            runtime_id,
            &binding.record,
            capabilities,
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
        self.host.worker_lock(worker)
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
        let prepared = self.prepared_attach()?.clone();
        self.saved(fence, move |store, workspace, source| async move {
            let expected = prepared.checked_grant()?;
            store
                .inspect_self_workdir_attach(
                    &workspace,
                    &source,
                    &worker,
                    &alias,
                    &id,
                    caps,
                    &prepared.kind,
                    expected,
                )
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
        let prepared = self.prepared_attach()?.clone();
        self.saved(fence, |store, _, source| async move {
            let expected = prepared.checked_grant()?;
            store
                .save_self_workdir_attach(&source, &link, &prepared.kind, expected)
                .await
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
        let closed = close_worker_workdir_command_sessions_for_alias(
            &self.host.sessions,
            worker,
            &link.alias,
        )
        .await;
        self.host.prune_command_bindings();
        closed.map_err(|failure| Error::WorkdirSessionCloseFailed {
            runtime_id: worker.runtime_id.clone(),
            failure,
        })
    }

    async fn synchronize(&self, worker: &RuntimeWorkerRef, fence: &Fence) -> ApiResult<()> {
        let attachments = self
            .host
            .store
            .prepare_self_runtime_workdir_attachments(
                self.workspace(),
                &self.source,
                worker,
                self.attach_source
                    .as_ref()
                    .and_then(|source| source.external.as_ref())
                    .map(|live| &live.grant),
                external_workdir_capabilities,
            )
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
        if self
            .attach_source
            .as_ref()
            .is_some_and(|source| source.external.is_some())
        {
            let binding = self.binding(worker, link).await?;
            let policy = self.source_policy(binding.capabilities).await?;
            // The cached attachment environment is keyed by Workdir ID, not
            // provider generation. Advertise the current checked ceiling only.
            let mut environment = Environment::root(caps.intersection(policy.capabilities));
            environment.scope = Some(policy.allow);
            environment
                .restrictions
                .extend(policy.deny.iter().map(|rule| format!("Deny: {rule:?}")));
            environment.restrictions.push("Backend proxy: provider scope and availability are checked when each operation selects this attachment".into());
            return Ok(environment);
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
