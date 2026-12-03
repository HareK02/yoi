//! Management-only provider boundary: identity, environment, close, and deterministic terminal
//! command status. No filesystem or HTTP execution is implemented; content tests use Local sessions.
use super::*;
use workdir::*;

#[derive(Debug, Default)]
pub(in crate::feature::builtin::manage_workdir) struct LocalOpener;
impl WorkdirAttachmentSessionOpener for LocalOpener {
    fn open(
        &self,
        request: WorkdirAttachmentSessionRequest,
    ) -> Result<WorkdirSessionHandle, WorkdirError> {
        if request
            .expected_connection_id
            .as_deref()
            .is_none_or(str::is_empty)
            || request.environment.is_none()
        {
            return Err(WorkdirError::InvalidArgument(
                "management opener requires an exact connection and provider environment".into(),
            ));
        }
        Ok(Arc::new(ManagementSession::new(request)))
    }
}
pub(in crate::feature::builtin::manage_workdir) fn router() -> Arc<WorkdirSessionRouter> {
    Arc::new(WorkdirSessionRouter::new().with_attachment_opener(Arc::new(LocalOpener)))
}
pub(in crate::feature::builtin::manage_workdir) fn session(
    id: &str,
    capabilities: WorkdirSessionCapabilities,
) -> WorkdirSessionHandle {
    Arc::new(ManagementSession::new(WorkdirAttachmentSessionRequest {
        alias: WorkdirAttachmentAlias::new("fixture").unwrap(),
        working_directory_id: id.into(),
        expected_connection_id: Some("fixture-connection".into()),
        capabilities,
        environment: Some(WorkdirSessionEnvironment::root(capabilities)),
    }))
}
#[derive(Debug)]
pub(in crate::feature::builtin::manage_workdir) struct ManagementSession {
    workdir: Workdir,
    connection_id: Option<String>,
    environment: WorkdirSessionEnvironment,
    pub(in crate::feature::builtin::manage_workdir) status_calls: AtomicUsize,
}
impl ManagementSession {
    pub(in crate::feature::builtin::manage_workdir) fn new(
        request: WorkdirAttachmentSessionRequest,
    ) -> Self {
        let mut environment = request
            .environment
            .expect("management fixture requires provider-authored environment");
        environment.capabilities = environment.capabilities.intersection(request.capabilities);
        Self {
            workdir: Workdir::new(request.working_directory_id),
            connection_id: request.expected_connection_id,
            environment,
            status_calls: AtomicUsize::new(0),
        }
    }
}
#[async_trait]
impl WorkdirSession for ManagementSession {
    fn workdir(&self) -> &Workdir {
        &self.workdir
    }
    fn capabilities(&self) -> WorkdirSessionCapabilities {
        self.environment.capabilities
    }
    fn attachment_connection_id(&self) -> Option<&str> {
        self.connection_id.as_deref()
    }
    fn environment(&self) -> WorkdirSessionEnvironment {
        self.environment.clone()
    }
    async fn stat(&self, _: StatRequest) -> Result<StatResult, WorkdirError> {
        panic!("management fixture cannot stat")
    }
    async fn read(&self, _: ReadRequest) -> Result<ReadResult, WorkdirError> {
        panic!("management fixture cannot read")
    }
    async fn write(&self, _: WriteRequest) -> Result<WriteResult, WorkdirError> {
        panic!("management fixture cannot write")
    }
    async fn edit(&self, _: EditRequest) -> Result<EditResult, WorkdirError> {
        panic!("management fixture cannot edit")
    }
    async fn list(&self, _: ListRequest) -> Result<ListResult, WorkdirError> {
        panic!("management fixture cannot list")
    }
    async fn glob(&self, _: GlobRequest) -> Result<GlobResult, WorkdirError> {
        panic!("management fixture cannot glob")
    }
    async fn grep(&self, _: GrepRequest) -> Result<GrepResult, WorkdirError> {
        panic!("management fixture cannot grep")
    }
    async fn checkout_execute(
        &self,
        request: CheckoutRequest,
    ) -> Result<CheckoutResult, WorkdirError> {
        let capability = request.operation.capability();
        if !self.capabilities().supports(capability) {
            return Err(WorkdirError::Unsupported(capability));
        }
        panic!("management fixture cannot execute checkout")
    }
    async fn start_command(&self, _: CommandRequest) -> Result<CommandHandle, WorkdirError> {
        Ok(CommandHandle("fixture-command".into()))
    }
    async fn command_status(&self, _: CommandHandle) -> Result<CommandStatus, WorkdirError> {
        self.status_calls.fetch_add(1, Ordering::SeqCst);
        Ok(CommandStatus::Completed)
    }
    async fn command_output(&self, _: CommandOutputRequest) -> Result<CommandOutput, WorkdirError> {
        panic!("management fixture cannot output commands")
    }
    async fn cancel_command(&self, _: CommandHandle) -> Result<(), WorkdirError> {
        panic!("management fixture cannot cancel commands")
    }
    async fn close(&self) -> Result<(), WorkdirError> {
        Ok(())
    }
}
