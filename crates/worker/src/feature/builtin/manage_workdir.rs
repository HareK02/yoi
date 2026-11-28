//! Workspace-authority Workdir lifecycle tools for embedded Orchestrators.
//!
//! The model-visible contract contains only stable Workspace, Runtime,
//! repository, selector, and Workdir identities. Repository paths, Runtime
//! endpoints, credentials, materializer handles, and operation sessions stay
//! behind [`WorkspaceClient`].

mod lifecycle_error;
pub(crate) mod permission_declaration;

pub mod wip;
use lifecycle_error::LifecycleError;
use server_api::workdir_management_error::WorkdirManagementCause;
use workdir::management_failure::WorkdirManagementOperation;

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use agen::tool::{Tool, ToolDefinition, ToolError, ToolExecutionContext, ToolMeta, ToolOutput};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::json;
use workdir::http::{WorkdirSessionOperation, WorkdirSessionOperationResult};
use workdir::workspace::WorkspaceWorkdirSessionOperationRequest;
use workdir::{
    CommandHandle, CommandOutput, CommandOutputRequest, CommandRequest, CommandStatus, EditRequest,
    EditResult, GlobRequest, GlobResult, GrepRequest, GrepResult, ListRequest, ListResult,
    ReadBytesRequest, ReadBytesResult, ReadRequest, ReadResult, StatRequest, StatResult, Workdir,
    WorkdirError, WorkdirScopeAuthorizationRequest, WorkdirScopeOverlapRequest, WorkdirSession,
    WorkdirSessionCapabilities, WorkdirSessionHandle, WriteRequest, WriteResult,
};

use server_api::authorization::PermissionResource;
use server_api::{
    WorkingDirectoryCreateRequest as WorkdirCreateRequest,
    WorkingDirectoryCreateResponse as WorkdirCreateResponse,
    WorkingDirectoryListResponse as WorkdirListResponse,
    WorkingDirectoryRemovalRequest as WorkdirRemovalRequest,
    WorkingDirectoryRemovalResponse as WorkdirRemovalResponse,
};

use crate::feature::{
    FeatureDescriptor, FeatureInstallContext, FeatureInstallError, FeatureModule, ToolContribution,
    ToolDeclaration,
};
use crate::worker::{
    WorkspaceClient, WorkspaceClientError, WorkspaceRequest, WorkspaceRequestMethod,
    WorkspaceResponse,
};

const FEATURE_ID: &str = "manage-workdir";
const FEATURE_NAME: &str = "Manage Workdir";
const FEATURE_DESCRIPTION: &str =
    "Workspace-authority tools for listing, materializing, and deleting persistent Workdirs.";

const LIST_TOOL: &str = "WorkdirList";
const CREATE_TOOL: &str = "WorkdirCreate";
const ATTACH_TOOL: &str = "WorkdirAttach";
const DETACH_TOOL: &str = "WorkdirDetach";
const DELETE_TOOL: &str = "WorkdirDelete";

const LIST_DESCRIPTION: &str = "List persistent Workdirs in the current Workspace through Backend Workspace API authority. The result contains safe summaries and diagnostics, never host paths or Runtime connection details.";
const CREATE_DESCRIPTION: &str = "Materialize a persistent Workdir with an optional human-facing display name on a selected Runtime from a Workspace repository and optional selector. The display name is independent of attachment aliases. This does not change this Worker's attachment; use WorkdirAttach explicitly after creation.";
const ATTACH_DESCRIPTION: &str = "Attach one existing Workdir to this Worker under a stable Worker-local alias. The Backend preserves one active Worker per Workdir while allowing this Worker to own multiple aliases.";
const DETACH_DESCRIPTION: &str = "Detach one Workdir attachment by its Worker-local alias. Active operations, commands, or Internal SubWorkers cause safe rejection rather than implicit authority loss.";
pub(crate) type BeforeWorkdirRelease =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = std::io::Result<()>> + Send>> + Send + Sync>;
pub(crate) type AfterWorkdirAttach = Arc<dyn Fn() + Send + Sync>;

const DELETE_DESCRIPTION: &str = "Request removal of one persistent Workdir by id through durable Backend Workspace authority. The input includes only the Workdir id and a bounded reason. The result reports removed, retained, or attention_required without exposing operation-table or provider internals.";

#[derive(Clone)]
pub struct ManageWorkdirFeature {
    client: Arc<dyn WorkspaceClient>,
    session_router: Arc<workdir::WorkdirSessionRouter>,
    before_workdir_release: Option<BeforeWorkdirRelease>,
    after_workdir_attach: Option<AfterWorkdirAttach>,
    attachment_mutation_lock: Arc<tokio::sync::Mutex<()>>,
}

impl std::fmt::Debug for ManageWorkdirFeature {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ManageWorkdirFeature")
            .field("client_kind", &self.client.kind())
            .field("release_guard", &self.before_workdir_release.is_some())
            .finish()
    }
}

impl ManageWorkdirFeature {
    pub fn new(client: Arc<dyn WorkspaceClient>) -> Self {
        Self {
            client,
            session_router: Arc::new(workdir::WorkdirSessionRouter::new()),
            before_workdir_release: None,
            after_workdir_attach: None,
            attachment_mutation_lock: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    pub(crate) fn with_child_lifecycle(
        client: Arc<dyn WorkspaceClient>,
        session_router: Arc<workdir::WorkdirSessionRouter>,
        before_workdir_release: BeforeWorkdirRelease,
        after_workdir_attach: AfterWorkdirAttach,
    ) -> Self {
        Self {
            client,
            session_router,
            before_workdir_release: Some(before_workdir_release),
            after_workdir_attach: Some(after_workdir_attach),
            attachment_mutation_lock: Arc::new(tokio::sync::Mutex::new(())),
        }
    }
    fn backend(&self) -> WorkspaceHttpWorkdirBackend {
        let mut backend = WorkspaceHttpWorkdirBackend::new(self.client.clone())
            .with_session_router(self.session_router.clone())
            .with_child_lifecycle(
                self.before_workdir_release.clone(),
                self.after_workdir_attach.clone(),
            );
        backend.attachment_mutation_lock = self.attachment_mutation_lock.clone();
        backend
    }
}

pub fn manage_workdir_feature(client: Arc<dyn WorkspaceClient>) -> ManageWorkdirFeature {
    ManageWorkdirFeature::new(client)
}

impl FeatureModule for ManageWorkdirFeature {
    fn declare_permissions(
        &self,
        registrar: &mut crate::feature::permissions::FeaturePermissionRegistrar<'_>,
    ) -> Result<(), FeatureInstallError> {
        permission_declaration::DECLARATION.declare(registrar)
    }

    fn descriptor(&self) -> FeatureDescriptor {
        FeatureDescriptor::builtin(FEATURE_ID, FEATURE_NAME)
            .with_description(FEATURE_DESCRIPTION)
            .with_tool(ToolDeclaration::new(LIST_TOOL, LIST_DESCRIPTION))
            .with_tool(ToolDeclaration::new(CREATE_TOOL, CREATE_DESCRIPTION))
            .with_tool(ToolDeclaration::new(ATTACH_TOOL, ATTACH_DESCRIPTION))
            .with_tool(ToolDeclaration::new(DETACH_TOOL, DETACH_DESCRIPTION))
            .with_tool(ToolDeclaration::new(DELETE_TOOL, DELETE_DESCRIPTION))
    }

    fn install(&self, context: &mut FeatureInstallContext<'_>) -> Result<(), FeatureInstallError> {
        let backend = self.backend();
        for (name, definition) in [
            (
                LIST_TOOL,
                workdir_tool(
                    LIST_TOOL,
                    LIST_DESCRIPTION,
                    list_schema(),
                    backend.clone(),
                    WorkdirOperation::List,
                ),
            ),
            (
                CREATE_TOOL,
                workdir_tool(
                    CREATE_TOOL,
                    CREATE_DESCRIPTION,
                    create_schema(),
                    backend.clone(),
                    WorkdirOperation::Create,
                ),
            ),
            (
                ATTACH_TOOL,
                workdir_tool(
                    ATTACH_TOOL,
                    ATTACH_DESCRIPTION,
                    attach_schema(),
                    backend.clone(),
                    WorkdirOperation::Attach,
                ),
            ),
            (
                DETACH_TOOL,
                workdir_tool(
                    DETACH_TOOL,
                    DETACH_DESCRIPTION,
                    detach_schema(),
                    backend.clone(),
                    WorkdirOperation::Detach,
                ),
            ),
            (
                DELETE_TOOL,
                workdir_tool(
                    DELETE_TOOL,
                    DELETE_DESCRIPTION,
                    delete_schema(),
                    backend.clone(),
                    WorkdirOperation::Delete,
                ),
            ),
        ] {
            context
                .tools()
                .register(ToolContribution::new(name, definition))?;
        }
        Ok(())
    }
}

#[derive(Clone)]
struct WorkspaceHttpWorkdirBackend {
    client: Arc<dyn WorkspaceClient>,
    session_router: Arc<workdir::WorkdirSessionRouter>,
    attachment_mutation_lock: Arc<tokio::sync::Mutex<()>>,
    before_workdir_release: Option<BeforeWorkdirRelease>,
    after_workdir_attach: Option<AfterWorkdirAttach>,
}

impl std::fmt::Debug for WorkspaceHttpWorkdirBackend {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WorkspaceHttpWorkdirBackend")
            .field("client_kind", &self.client.kind())
            .field("release_guard", &self.before_workdir_release.is_some())
            .finish()
    }
}

/// Worker-local Workdir handle whose operation authority remains in the Workspace Backend.
///
/// The Backend resolves the caller from the identity-bound [`WorkspaceClient`] and routes each
/// operation to that Worker's active attachment. Runtime endpoints, credentials, and ephemeral
/// session ids remain outside model-visible tool contracts.
#[derive(Debug)]
pub struct WorkspaceAttachedWorkdirSession {
    client: Arc<dyn WorkspaceClient>,
    target_workdir: String,
    workdir: Workdir,
    capabilities: WorkdirSessionCapabilities,
    environment: workdir::WorkdirSessionEnvironment,
}

impl WorkspaceAttachedWorkdirSession {
    pub fn handle(
        client: Arc<dyn WorkspaceClient>,
        target_workdir: impl Into<String>,
    ) -> WorkdirSessionHandle {
        Self::handle_for_workdir(client, target_workdir, "workspace-attachment")
    }

    pub fn handle_for_workdir(
        client: Arc<dyn WorkspaceClient>,
        target_workdir: impl Into<String>,
        workdir_id: impl Into<String>,
    ) -> WorkdirSessionHandle {
        Self::handle_for_workdir_with_capabilities(
            client,
            target_workdir,
            workdir_id,
            WorkdirSessionCapabilities::ALL,
        )
    }

    /// Bind a known root-coordinate attachment. Opened provider sessions must
    /// instead pass their metadata to [`Self::handle_for_workdir_with_environment`].
    pub fn handle_for_workdir_with_capabilities(
        client: Arc<dyn WorkspaceClient>,
        target_workdir: impl Into<String>,
        workdir_id: impl Into<String>,
        capabilities: WorkdirSessionCapabilities,
    ) -> WorkdirSessionHandle {
        Self::handle_for_workdir_with_environment(
            client,
            target_workdir,
            workdir_id,
            capabilities,
            workdir::WorkdirSessionEnvironment::root(capabilities),
        )
    }

    /// Bind provider-authored coordinates without allowing metadata to expand
    /// the Backend attachment capability ceiling.
    pub fn handle_for_workdir_with_environment(
        client: Arc<dyn WorkspaceClient>,
        target_workdir: impl Into<String>,
        workdir_id: impl Into<String>,
        capabilities: WorkdirSessionCapabilities,
        environment: workdir::WorkdirSessionEnvironment,
    ) -> WorkdirSessionHandle {
        Arc::new(Self {
            client,
            target_workdir: target_workdir.into(),
            workdir: Workdir::new(workdir_id),
            capabilities: capabilities.intersection(environment.capabilities),
            environment,
        })
    }

    fn operate(
        &self,
        operation: WorkdirSessionOperation,
    ) -> Result<WorkdirSessionOperationResult, WorkdirError> {
        let workspace_id = self.client.workspace_id().ok_or_else(|| {
            WorkdirError::Unavailable("Workspace identity is unavailable".to_string())
        })?;
        let expected_operation = workdir::failure::WorkdirFailureOperation::from(&operation);
        let request = WorkspaceRequest::json(
            WorkspaceRequestMethod::Post,
            format!(
                "/api/w/{}/workers/self/workdir-session/operations",
                encode_path_segment(workspace_id)
            ),
            serde_json::to_string(&WorkspaceWorkdirSessionOperationRequest {
                target_workdir: self.target_workdir.clone(),
                operation,
            })
            .map_err(|error| {
                WorkdirError::Transport(format!(
                    "failed to encode Workspace Workdir operation: {error}"
                ))
            })?,
        );
        let response = self
            .client
            .execute(request)
            .map_err(workspace_workdir_error)?;
        if !response.is_success() {
            let error = server_api::WorkdirHttpApiError::decode_received(
                response.status,
                response.content_type.as_deref().unwrap_or(""),
                response.body.as_bytes(),
            )
            .map_err(|_| {
                WorkdirError::Transport(format!(
                    "Workspace Workdir failure response could not be verified (HTTP {})",
                    response.status,
                ))
                .with_failure_reason(workdir::WorkdirFailureReason::HttpResponseInvalid)
            })?;
            if error.details().is_some_and(|details| {
                details.operation != expected_operation
                    && details.operation != workdir::failure::WorkdirFailureOperation::SessionOpen
            }) {
                return Err(WorkdirError::Transport(
                    "Workspace Workdir failure operation did not match".into(),
                )
                .with_failure_reason(workdir::WorkdirFailureReason::OperationResultMismatch));
            }
            let legacy = error.legacy();
            notify_workdir_audit_failures(&legacy.audit_failures);
            if let Some(details) = error.details() {
                return Err(workdir::http::WorkdirTransportError {
                    code: details.classification,
                    message: "Workspace Workdir operation failed".into(),
                    denial_reason: details.denial_reason,
                    failure_reason: details.failure_reason,
                }
                .into_workdir_error());
            }
            return Err(match legacy.code {
                Some(code) => workdir::http::WorkdirTransportError {
                    code,
                    message: "Workspace Workdir operation failed".into(),
                    denial_reason: legacy.denial_reason,
                    failure_reason: legacy.failure_reason,
                }
                .into_workdir_error(),
                None => WorkdirError::Transport(format!(
                    "Workspace Workdir operation failed with HTTP {}",
                    response.status,
                )),
            });
        }
        let response: workdir::http::WorkdirSessionOperationResponse =
            serde_json::from_str(&response.body).map_err(|_| {
                WorkdirError::Transport(
                    "failed to decode Workspace Workdir operation result".into(),
                )
            })?;
        notify_workdir_audit_failures(&response.audit_failures);
        Ok(response.result)
    }

    fn mismatch(expected: &str) -> WorkdirError {
        WorkdirError::Transport(format!(
            "Workspace Backend returned a mismatched Workdir operation result; expected {expected}"
        ))
    }
}

// Notification is separate from the operation return: callers retain successful command
// handles, checkout observations and original failures, and must not resend for audit loss.
fn notify_workdir_audit_failures(failures: &[workdir::http::WorkdirAuditFailure]) {
    use sha2::Digest;
    for failure in failures {
        workdir::audit::notify(failure.clone());
        // Response strings are untrusted. Never copy them into the receiving process log.
        let operation_id_hash = sha2::Sha256::digest(failure.operation_id.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        tracing::error!(
            event = "external_workdir_audit_failed",
            operation_id_hash,
            audit_stage = ?failure.stage,
            audit_reason = ?failure.reason,
            operation_outcome = ?failure.operation_outcome,
            "External Workdir audit persistence failed; operation result is independent; do not resend"
        );
    }
}

fn workspace_workdir_error(error: WorkspaceClientError) -> WorkdirError {
    match error {
        WorkspaceClientError::Unavailable(message) => WorkdirError::Unavailable(message),
        other => WorkdirError::Transport(other.to_string()),
    }
}

#[async_trait]
impl WorkdirSession for WorkspaceAttachedWorkdirSession {
    fn workdir(&self) -> &Workdir {
        &self.workdir
    }

    fn capabilities(&self) -> WorkdirSessionCapabilities {
        self.capabilities
    }

    fn environment(&self) -> workdir::WorkdirSessionEnvironment {
        let mut environment = self.environment.clone();
        environment.capabilities = environment.capabilities.intersection(self.capabilities());
        environment
    }

    async fn authorize_scope_path(
        &self,
        request: WorkdirScopeAuthorizationRequest,
    ) -> Result<(), WorkdirError> {
        match self.operate(WorkdirSessionOperation::AuthorizeScope(request))? {
            WorkdirSessionOperationResult::AuthorizeScope => Ok(()),
            _ => Err(Self::mismatch("authorize_scope")),
        }
    }

    async fn scope_rules_overlap(
        &self,
        request: WorkdirScopeOverlapRequest,
    ) -> Result<bool, WorkdirError> {
        match self.operate(WorkdirSessionOperation::ScopeRulesOverlap(request))? {
            WorkdirSessionOperationResult::ScopeRulesOverlap { overlaps } => Ok(overlaps),
            _ => Err(Self::mismatch("scope_rules_overlap")),
        }
    }

    async fn checkout_observe(
        &self,
        path: workdir::WorkdirPath,
    ) -> Result<workdir::CheckoutObservation, WorkdirError> {
        match self.operate(WorkdirSessionOperation::CheckoutObserve(path.clone()))? {
            WorkdirSessionOperationResult::CheckoutObserve(mut result)
                if result.path == path
                    && !result.validator.is_empty()
                    && result.validator.len() <= 256 =>
            {
                result.capabilities = result.capabilities.intersection(self.capabilities);
                Ok(result)
            }
            _ => Err(Self::mismatch("checkout_observe")),
        }
    }

    async fn checkout_execute(
        &self,
        request: workdir::CheckoutRequest,
    ) -> Result<workdir::CheckoutResult, WorkdirError> {
        let cap = request.operation.capability();
        if !self.capabilities.supports(cap) {
            return Err(WorkdirError::Unsupported(cap));
        }
        let target = request.target.clone();
        let mutation = cap != workdir::WorkdirSessionCapability::Read;
        match self.operate(WorkdirSessionOperation::CheckoutExecute(request)) {
            Ok(WorkdirSessionOperationResult::CheckoutExecute(mut result))
                if result.observation.path == target
                    && !result.observation.validator.is_empty()
                    && result.observation.validator.len() <= 256
                    && matches!(
                        (&result.output, cap),
                        (
                            workdir::CheckoutOutput::Read(_),
                            workdir::WorkdirSessionCapability::Read
                        ) | (
                            workdir::CheckoutOutput::Write(_),
                            workdir::WorkdirSessionCapability::Write
                        ) | (
                            workdir::CheckoutOutput::Edit(_),
                            workdir::WorkdirSessionCapability::Edit
                        )
                    ) =>
            {
                result.observation.capabilities = result
                    .observation
                    .capabilities
                    .intersection(self.capabilities);
                Ok(result)
            }
            Ok(_) if mutation => Err(WorkdirError::OutcomeUnknown(
                "mismatched checkout mutation response".into(),
            )),
            Ok(_) => Err(Self::mismatch("checkout_execute")),
            Err(error)
                if mutation
                    && matches!(
                        error.classification_source(),
                        WorkdirError::Transport(_) | WorkdirError::Unavailable(_)
                    ) =>
            {
                let outcome = WorkdirError::OutcomeUnknown(
                    "checkout mutation response lost; inspect effects before retry".into(),
                );
                Err(match error.failure_reason() {
                    Some(reason) => outcome.with_failure_reason(reason),
                    None => outcome,
                })
            }
            Err(error) => Err(error),
        }
    }

    async fn checkout_search(
        &self,
        request: workdir::CheckoutSearchRequest,
    ) -> Result<workdir::CheckoutSearchResult, WorkdirError> {
        use workdir::{
            CheckoutSearchOperation as Op, CheckoutSearchResult as SearchResult,
            WorkdirSessionCapability as Cap,
        };
        let cap = match &request.operation {
            Op::List(_) => Cap::Read,
            Op::Glob(_) => Cap::Glob,
            Op::Grep(_) => Cap::Grep,
        };
        if !self.capabilities.supports(cap) {
            return Err(WorkdirError::Unsupported(cap));
        }
        match self.operate(WorkdirSessionOperation::CheckoutSearch(request))? {
            WorkdirSessionOperationResult::CheckoutSearch(result)
                if matches!(
                    (&result, cap),
                    (SearchResult::List(_), Cap::Read)
                        | (SearchResult::Glob(_), Cap::Glob)
                        | (SearchResult::Grep(_), Cap::Grep)
                ) =>
            {
                Ok(result)
            }
            _ => Err(Self::mismatch("checkout_search")),
        }
    }

    async fn stat(&self, request: StatRequest) -> Result<StatResult, WorkdirError> {
        match self.operate(WorkdirSessionOperation::Stat(request))? {
            WorkdirSessionOperationResult::Stat(result) => Ok(result),
            _ => Err(Self::mismatch("stat")),
        }
    }

    async fn read(&self, request: ReadRequest) -> Result<ReadResult, WorkdirError> {
        match self.operate(WorkdirSessionOperation::Read(request))? {
            WorkdirSessionOperationResult::Read(result) => Ok(result),
            _ => Err(Self::mismatch("read")),
        }
    }

    async fn read_bytes(&self, request: ReadBytesRequest) -> Result<ReadBytesResult, WorkdirError> {
        match self.operate(WorkdirSessionOperation::ReadBytes(request))? {
            WorkdirSessionOperationResult::ReadBytes(result) => Ok(result),
            _ => Err(Self::mismatch("read_bytes")),
        }
    }

    async fn write(&self, request: WriteRequest) -> Result<WriteResult, WorkdirError> {
        match self.operate(WorkdirSessionOperation::Write(request))? {
            WorkdirSessionOperationResult::Write(result) => Ok(result),
            _ => Err(Self::mismatch("write")),
        }
    }

    async fn edit(&self, request: EditRequest) -> Result<EditResult, WorkdirError> {
        match self.operate(WorkdirSessionOperation::Edit(request))? {
            WorkdirSessionOperationResult::Edit(result) => Ok(result),
            _ => Err(Self::mismatch("edit")),
        }
    }

    async fn list(&self, request: ListRequest) -> Result<ListResult, WorkdirError> {
        match self.operate(WorkdirSessionOperation::List(request))? {
            WorkdirSessionOperationResult::List(result) => Ok(result),
            _ => Err(Self::mismatch("list")),
        }
    }

    async fn glob(&self, request: GlobRequest) -> Result<GlobResult, WorkdirError> {
        match self.operate(WorkdirSessionOperation::Glob(request))? {
            WorkdirSessionOperationResult::Glob(result) => Ok(result),
            _ => Err(Self::mismatch("glob")),
        }
    }

    async fn grep(&self, request: GrepRequest) -> Result<GrepResult, WorkdirError> {
        match self.operate(WorkdirSessionOperation::Grep(request))? {
            WorkdirSessionOperationResult::Grep(result) => Ok(result),
            _ => Err(Self::mismatch("grep")),
        }
    }

    async fn start_command(&self, request: CommandRequest) -> Result<CommandHandle, WorkdirError> {
        match self.operate(WorkdirSessionOperation::CommandStart(request))? {
            WorkdirSessionOperationResult::CommandStart(result) => Ok(result),
            _ => Err(Self::mismatch("command_start")),
        }
    }

    async fn command_status(&self, handle: CommandHandle) -> Result<CommandStatus, WorkdirError> {
        match self.operate(WorkdirSessionOperation::CommandStatus(handle))? {
            WorkdirSessionOperationResult::CommandStatus(result) => Ok(result),
            _ => Err(Self::mismatch("command_status")),
        }
    }

    async fn command_output(
        &self,
        request: CommandOutputRequest,
    ) -> Result<CommandOutput, WorkdirError> {
        match self.operate(WorkdirSessionOperation::CommandOutput(request))? {
            WorkdirSessionOperationResult::CommandOutput(result) => Ok(result),
            _ => Err(Self::mismatch("command_output")),
        }
    }

    async fn cancel_command(&self, handle: CommandHandle) -> Result<(), WorkdirError> {
        match self.operate(WorkdirSessionOperation::CommandCancel(handle))? {
            WorkdirSessionOperationResult::CommandCancel => Ok(()),
            _ => Err(Self::mismatch("command_cancel")),
        }
    }

    async fn close(&self) -> Result<(), WorkdirError> {
        Ok(())
    }
}

impl WorkspaceHttpWorkdirBackend {
    fn new(client: Arc<dyn WorkspaceClient>) -> Self {
        Self {
            client,
            session_router: Arc::new(workdir::WorkdirSessionRouter::new()),
            attachment_mutation_lock: Arc::new(tokio::sync::Mutex::new(())),
            before_workdir_release: None,
            after_workdir_attach: None,
        }
    }

    fn with_session_router(mut self, session_router: Arc<workdir::WorkdirSessionRouter>) -> Self {
        self.session_router = session_router;
        self
    }

    fn with_child_lifecycle(
        mut self,
        before_workdir_release: Option<BeforeWorkdirRelease>,
        after_workdir_attach: Option<AfterWorkdirAttach>,
    ) -> Self {
        self.before_workdir_release = before_workdir_release;
        self.after_workdir_attach = after_workdir_attach;
        self
    }

    fn workspace_id(&self) -> Result<&str, ToolError> {
        let Some(workspace_id) = self.client.workspace_id() else {
            return Err(ToolError::ExecutionFailed(
                "manage Workdir tools require a Workspace identity".to_string(),
            ));
        };
        if workspace_id.is_empty() || workspace_id.chars().any(char::is_control) {
            return Err(ToolError::ExecutionFailed(
                "manage Workdir tools require a valid Workspace identity".to_string(),
            ));
        }
        Ok(workspace_id)
    }

    fn authorize(&self, operation: &str, resource: &PermissionResource) -> Result<(), ToolError> {
        self.client
            .authorize_operation(operation, resource)
            .map_err(|error| {
                let message = error.to_string();
                if error.is_authorization_denial() {
                    ToolError::StructuredConflict {
                        code: "workspace_http_403".into(),
                        message: format!("Host denied {operation} for {resource:?}"),
                    }
                } else {
                    ToolError::ExecutionFailed(format!(
                        "Host authorization failed before {operation}: {message}"
                    ))
                }
            })
    }

    fn authorize_workspace(&self, operation: &str) -> Result<(), ToolError> {
        self.authorize(
            operation,
            &PermissionResource::Workspace {
                workspace_id: self.workspace_id()?.into(),
            },
        )
    }

    fn authorize_workdir(&self, operation: &str, id: &str) -> Result<(), ToolError> {
        self.authorize(
            operation,
            &PermissionResource::Workdir {
                working_directory_id: id.into(),
                path: ".".into(),
                recursive: true,
            },
        )
    }

    fn authorize_detach(
        &self,
        alias: &str,
        expected_connection_id: Option<&str>,
    ) -> Result<String, ToolError> {
        self.client
            .authorize_workdir_attachment_operation("workdir.detach", alias, expected_connection_id)
            .map_err(|error| {
                let message = error.to_string();
                if error.is_authorization_denial() {
                    ToolError::StructuredConflict {
                        code: "workspace_http_403".into(),
                        message: format!("Host denied workdir.detach for attachment {alias}"),
                    }
                } else if matches!(
                    error,
                    crate::worker::WorkspaceClientError::AuthorizationRejected { status: 409 }
                ) {
                    ToolError::StructuredConflict {
                        code: "workspace_http_409".into(),
                        message: "attachment lifetime changed before local cleanup".into(),
                    }
                } else {
                    ToolError::ExecutionFailed(format!(
                        "Host authorization failed before workdir.detach for {alias}: {message}"
                    ))
                }
            })
    }

    fn list(&self) -> Result<ToolOutput, LifecycleError> {
        let workspace_id = encode_path_segment(self.workspace_id()?);
        self.authorize_workspace("workdir.list")?;
        let mut response = self.execute_json::<WorkdirListResponse>(
            WorkspaceRequest::get(format!("/api/w/{workspace_id}/working-directories")),
            Some(WorkdirManagementOperation::List),
        )?;
        project_management_diagnostics(&mut response.diagnostics, WorkdirManagementOperation::List);
        let count = response.items.len();
        workdir_output(
            management_summary(format!("Listed {count} Workdir(s)"), &response.diagnostics),
            &response,
        )
        .map_err(Into::into)
    }

    fn create(
        &self,
        input: WorkdirCreateInput,
        operation_id: String,
    ) -> Result<ToolOutput, LifecycleError> {
        let runtime_id = input
            .runtime_id
            .as_deref()
            .map(|value| validate_identity(value, CREATE_TOOL, "runtime_id"))
            .transpose()?;
        let repository_key =
            validate_identity(&input.repository_key, CREATE_TOOL, "repository_key")?;
        let display_name = validate_optional_display_name(input.display_name)?;
        let selector = validate_optional_selector(input.selector)?;
        let workspace_id = encode_path_segment(self.workspace_id()?);
        let request = WorkdirCreateRequest {
            runtime_id: runtime_id.map(str::to_string),
            display_name,
            repository_key: repository_key.to_string(),
            selector,
            operation_id: Some(operation_id),
        };
        self.authorize(
            "workdir.create",
            &PermissionResource::Repository {
                workspace_id: self.workspace_id()?.into(),
                repository_key: repository_key.into(),
            },
        )?;
        let mut response = self.execute_json::<WorkdirCreateResponse>(
            WorkspaceRequest::json(
                WorkspaceRequestMethod::Post,
                format!("/api/w/{workspace_id}/working-directories"),
                serde_json::to_string(&request).map_err(decode_error)?,
            ),
            Some(WorkdirManagementOperation::Create),
        )?;
        project_management_diagnostics(
            &mut response.diagnostics,
            WorkdirManagementOperation::Create,
        );
        workdir_output(
            management_summary(
                format!(
                    "Created Workdir {} on Runtime {}",
                    response.item.working_directory_id, response.runtime_id
                ),
                &response.diagnostics,
            ),
            &response,
        )
        .map_err(Into::into)
    }

    fn attach(&self, input: WorkdirAttachInput) -> Result<ToolOutput, LifecycleError> {
        let alias = validate_identity(&input.alias, ATTACH_TOOL, "alias")?;
        workdir::WorkdirAttachmentAlias::new(alias)
            .map_err(|error| ToolError::InvalidArgument(error.to_string()))?;
        let working_directory_id = validate_identity(
            &input.working_directory_id,
            ATTACH_TOOL,
            "working_directory_id",
        )?;
        let response = self.attach_response(alias, working_directory_id)?;
        if !response.attachment.attached
            || response.attachment.working_directory_id != working_directory_id
        {
            return Err(ToolError::ExecutionFailed(
                "Workdir attachment response does not match the target".into(),
            )
            .into());
        }
        // Backend ownership decides the name. A requested alias cannot rename
        // an existing attachment or create a second route to the same Workdir.
        let attached_alias = &response.attachment.alias;
        let alias_key = workdir::WorkdirAttachmentAlias::new(attached_alias.clone())
            .map_err(|error| ToolError::ExecutionFailed(error.to_string()))?;
        if let Some(session) = self.session_router.session(&alias_key) {
            if session.workdir().id().as_str() != working_directory_id {
                return Err(ToolError::ExecutionFailed("Local Workdir attachment differs from Backend; refresh attachments before retrying".into()).into());
            }
        } else if let Err(error) = self.session_router.attach(
            alias_key,
            WorkspaceAttachedWorkdirSession::handle_for_workdir_with_environment(
                self.client.clone(),
                attached_alias,
                working_directory_id,
                response.attachment.capabilities,
                response.environment.clone(),
            ),
        ) {
            if response.attachment.already_attached {
                return Err(LifecycleError::route(error, "existing_preserved", None));
            }
            let rollback = self.detach(attached_alias);
            return Err(match rollback {
                Ok(_) => LifecycleError::route(error, "rolled_back", None),
                Err(rollback_error) => {
                    LifecycleError::route(error, "rollback_unconfirmed", Some(rollback_error))
                }
            });
        }
        workdir_output(
            if response.attachment.already_attached {
                format!("Workdir {working_directory_id} is already attached as {attached_alias}")
            } else {
                format!("Attached Workdir {working_directory_id} as {attached_alias}")
            },
            &response,
        )
        .map_err(Into::into)
    }

    fn attach_response(
        &self,
        alias: &str,
        working_directory_id: &str,
    ) -> Result<WorkdirSessionAttachmentResponse, LifecycleError> {
        let workspace_id = encode_path_segment(self.workspace_id()?);
        self.authorize_workdir("workdir.attach", working_directory_id)?;
        let response = self
            .client
            .execute(WorkspaceRequest::json(
                WorkspaceRequestMethod::Post,
                format!("/api/w/{workspace_id}/workers/self/workdir-attachments"),
                serde_json::to_string(&WorkdirAttachRequest {
                    alias: alias.to_string(),
                    working_directory_id: working_directory_id.to_string(),
                })
                .map_err(decode_error)?,
            ))
            .map_err(|_| {
                ToolError::ExecutionFailed("Workspace Workdir transport failed; outcome unknown; inspect current state and do not resend automatically".into())
            })?;
        if response.status == 409
            && let Ok(error) =
                serde_json::from_str::<server_api::RepositoryApiError>(&response.body)
            && error.error == "workdir_occupied"
        {
            return Err(ToolError::StructuredConflict {
                code: "workdir_occupied".into(),
                message: "Workdir is occupied by another Worker".into(),
            }
            .into());
        }
        decode_response(response, Some(WorkdirManagementOperation::Attach))
    }

    fn detach(&self, alias: &str) -> Result<ToolOutput, LifecycleError> {
        self.detach_expected(alias, None)
    }

    fn detach_expected(
        &self,
        alias: &str,
        expected_connection_id: Option<&str>,
    ) -> Result<ToolOutput, LifecycleError> {
        let workspace_id = encode_path_segment(self.workspace_id()?);
        let alias_path = encode_path_segment(alias);
        let connection_id = self.authorize_detach(alias, expected_connection_id)?;
        let suffix = format!(
            "?expected_connection_id={}",
            encode_path_segment(&connection_id)
        );
        let response = self.execute_json::<WorkdirAttachmentResponse>(
            WorkspaceRequest {
                method: WorkspaceRequestMethod::Delete,
                path: format!(
                    "/api/w/{workspace_id}/workers/self/workdir-attachments/{alias_path}{suffix}"
                ),
                body: None,
            },
            Some(WorkdirManagementOperation::Detach),
        )?;
        workdir_output(
            format!(
                "Detached Workdir {} ({})",
                response.working_directory_id, response.alias
            ),
            &response,
        )
        .map_err(Into::into)
    }

    fn delete(
        &self,
        input: WorkdirDeleteInput,
        operation_id: String,
    ) -> Result<ToolOutput, LifecycleError> {
        let workdir_id = validate_identity(
            &input.working_directory_id,
            DELETE_TOOL,
            "working_directory_id",
        )?;
        let workspace_id = encode_path_segment(self.workspace_id()?);
        let workdir_path = encode_path_segment(workdir_id);
        let reason = validate_delete_reason(&input.reason)?;
        self.authorize_workdir("workdir.delete", workdir_id)?;
        let response = self.execute_json::<WorkdirRemovalResponse>(
            WorkspaceRequest::json(
                WorkspaceRequestMethod::Delete,
                format!("/api/w/{workspace_id}/working-directories/{workdir_path}"),
                serde_json::to_string(&WorkdirRemovalRequest {
                    operation_id,
                    reason: reason.to_string(),
                })
                .map_err(decode_error)?,
            ),
            Some(WorkdirManagementOperation::Cleanup),
        )?;
        workdir_output(
            format!(
                "Workdir {workdir_id} removal disposition: {:?}. {}{}",
                response.disposition,
                removal_guidance(response.failure_category.as_deref()),
                if response.retryable {
                    " After resolving the cause, a new explicit WorkdirDelete request will recheck current safety conditions. This failed request will not be automatically re-executed."
                } else {
                    ""
                }
            ),
            &response,
        ).map_err(Into::into)
    }

    async fn detach_managed(
        &self,
        alias: &str,
        expected_connection_id: Option<&str>,
    ) -> Result<ToolOutput, LifecycleError> {
        let _mutation_guard = self.attachment_mutation_lock.lock().await;
        let alias = validate_identity(alias, DETACH_TOOL, "alias")?;
        // Denial must precede local route exclusion and child cleanup as well as DELETE.
        let authorized_connection_id = self.authorize_detach(alias, expected_connection_id)?;
        if let Some(expected) = expected_connection_id {
            // Under the shared local mutation lock, check lifetime before any
            // local route exclusion or child cleanup. Backend DELETE still performs
            // the authoritative conditional mutation under its lifecycle lock.
            let workspace = encode_path_segment(self.workspace_id()?);
            self.authorize(
                "workdir.attachment.read",
                &PermissionResource::WorkdirAttachment {
                    workspace_id: self.workspace_id()?.into(),
                    connection_id: expected.into(),
                },
            )?;
            let page: serde_json::Value = self.execute_json(
                WorkspaceRequest::get(format!(
                    "/api/w/{workspace}/workers/self/workdir-attachments?limit=1&connection_id={}",
                    encode_path_segment(expected)
                )),
                None,
            )?;
            let current = page
                .get("items")
                .and_then(serde_json::Value::as_array)
                .is_some_and(|items| {
                    items.iter().any(|item| {
                        item.get("connection_id")
                            .and_then(serde_json::Value::as_str)
                            == Some(expected)
                            && item.get("alias").and_then(serde_json::Value::as_str) == Some(alias)
                    })
                });
            if !current {
                return Err(ToolError::StructuredConflict {
                    code: "workspace_http_409".into(),
                    message: "attachment lifetime changed before local cleanup".into(),
                }
                .into());
            }
        }
        let alias_key = workdir::WorkdirAttachmentAlias::new(alias)
            .map_err(|error| ToolError::InvalidArgument(error.to_string()))?;
        self.session_router
            .begin_detach(&alias_key)
            .await
            .map_err(|error| LifecycleError::route(error, "unchanged", None))?;
        if let Some(before_release) = &self.before_workdir_release
            && let Err(error) = before_release().await
        {
            self.session_router.cancel_detach(&alias_key);
            let mut failure = LifecycleError::route(
                WorkdirError::Io {
                    path: Default::default(),
                    source: error,
                },
                "unchanged",
                None,
            );
            let prefix = "Could not stop Internal SubWorkers before Workdir detach. ";
            if let Some(report) = &mut failure.report {
                report.summary.insert_str(0, prefix);
            }
            if let ToolError::ExecutionFailed(message) = &mut failure.source {
                message.insert_str(0, prefix);
            }
            return Err(failure);
        }
        let result = match self.detach_expected(alias, Some(&authorized_connection_id)) {
            Ok(result) => result,
            Err(error) => {
                self.session_router.cancel_detach(&alias_key);
                return Err(error);
            }
        };
        match self.session_router.finish_detach(&alias_key).await {
            Ok(_) => Ok(result),
            Err(error) => Ok(LifecycleError::route_cleanup(result, error)),
        }
    }

    fn execute_json<T: for<'de> Deserialize<'de>>(
        &self,
        request: WorkspaceRequest,
        expected: Option<WorkdirManagementOperation>,
    ) -> Result<T, LifecycleError> {
        let response = self.client.execute(request).map_err(|_| {
            ToolError::ExecutionFailed("Workspace Workdir transport failed; outcome unknown; inspect current state and do not resend automatically".into())
        })?;
        decode_response(response, expected)
    }
}

#[derive(Clone, Copy)]
enum WorkdirOperation {
    List,
    Create,
    Attach,
    Detach,
    Delete,
}

fn workdir_tool(
    name: &'static str,
    description: &'static str,
    schema: serde_json::Value,
    backend: WorkspaceHttpWorkdirBackend,
    operation: WorkdirOperation,
) -> ToolDefinition {
    Arc::new(move || {
        (
            ToolMeta::new(name)
                .description(description)
                .input_schema(schema.clone()),
            Arc::new(WorkspaceHttpWorkdirTool {
                backend: backend.clone(),
                operation,
            }) as Arc<dyn Tool>,
        )
    })
}

#[derive(Clone)]
struct WorkspaceHttpWorkdirTool {
    backend: WorkspaceHttpWorkdirBackend,
    operation: WorkdirOperation,
}

#[async_trait]
impl Tool for WorkspaceHttpWorkdirTool {
    async fn execute(
        &self,
        input_json: &str,
        ctx: ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError> {
        self.execute_lifecycle(input_json, ctx)
            .await
            .map_err(Into::into)
    }
}
impl WorkspaceHttpWorkdirTool {
    async fn execute_lifecycle(
        &self,
        input_json: &str,
        ctx: ToolExecutionContext,
    ) -> Result<ToolOutput, LifecycleError> {
        match self.operation {
            WorkdirOperation::List => {
                let _input = parse_input::<WorkdirListInput>(input_json)?;
                self.backend.list()
            }
            WorkdirOperation::Create => self.backend.create(
                parse_input::<WorkdirCreateInput>(input_json)?,
                ctx.call_id.to_string(),
            ),
            WorkdirOperation::Attach => {
                let _mutation_guard = self.backend.attachment_mutation_lock.lock().await;
                let result = self
                    .backend
                    .attach(parse_input::<WorkdirAttachInput>(input_json)?);
                if result.is_ok()
                    && let Some(after_attach) = &self.backend.after_workdir_attach
                {
                    after_attach();
                }
                result
            }
            WorkdirOperation::Detach => {
                let input = parse_input::<WorkdirDetachInput>(input_json)?;
                self.backend.detach_managed(&input.alias, None).await
            }

            WorkdirOperation::Delete => self.backend.delete(
                parse_input::<WorkdirDeleteInput>(input_json)?,
                ctx.call_id.to_string(),
            ),
        }
    }
}

fn parse_input<T: for<'de> Deserialize<'de>>(input: &str) -> Result<T, ToolError> {
    serde_json::from_str(input).map_err(|error| ToolError::InvalidArgument(error.to_string()))
}

fn decode_response<T: for<'de> Deserialize<'de>>(
    response: WorkspaceResponse,
    expected: Option<WorkdirManagementOperation>,
) -> Result<T, LifecycleError> {
    if !response.is_success() {
        let source = ToolError::ExecutionFailed(format!(
            "Workspace Workdir API returned HTTP {}; execution outcome is not established; inspect current state before retrying",
            response.status,
        ));
        if let Some(expected) = expected
            && let Some(media) = &response.content_type
            && let Ok(received) = server_api::WorkdirManagementApiError::decode_received(
                response.status,
                media,
                response.body.as_bytes(),
            )
            && let Some(cause) = received.cause()
            && match cause {
                WorkdirManagementCause::Management(cause) => cause.operation == expected,
                WorkdirManagementCause::Session(_) | WorkdirManagementCause::Runtime(_) => {
                    matches!(
                        expected,
                        WorkdirManagementOperation::Attach | WorkdirManagementOperation::Detach
                    )
                }
            }
        {
            let reason = received.details().map(|cause| cause.reason);
            let source = lifecycle_http_source(response.status, reason);
            return Err(LifecycleError::received(
                source,
                response.status,
                *cause,
                received.related_failures(),
                received.related_failures_unavailable(),
            ));
        }
        let is_problem = response.content_type.as_deref().is_some_and(|media| {
            media
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .eq_ignore_ascii_case(error_contract::problem::PROBLEM_CONTENT_TYPE)
        });
        if !is_problem {
            if matches!(response.status, 401 | 403 | 404 | 409) {
                return Err(lifecycle_http_source(response.status, None).into());
            }
        }
        return Err(source.into());
    }
    serde_json::from_str(&response.body).map_err(|error| decode_error(error).into())
}

fn lifecycle_http_source(
    status: u16,
    reason: Option<workdir::management_failure::WorkdirManagementReason>,
) -> ToolError {
    if matches!(status, 401 | 403 | 404 | 409) {
        let code = if reason == Some(workdir::management_failure::WorkdirManagementReason::Occupied)
        {
            "workdir_occupied".into()
        } else {
            format!("workspace_http_{status}")
        };
        ToolError::StructuredConflict { code, message: "Workspace lifecycle authority rejected the request; inspect current state before deciding recovery".into() }
    } else {
        ToolError::ExecutionFailed(format!(
            "Workspace Workdir API returned HTTP {status}; execution outcome is not established; inspect current state before retrying"
        ))
    }
}

fn project_management_diagnostics(
    diagnostics: &mut [server_api::WorkingDirectoryManagementDiagnostic],
    operation: WorkdirManagementOperation,
) {
    use error_contract::Tool;
    use workdir::management_failure::{WorkdirManagementFailure, WorkdirManagementVisibility};
    for diagnostic in diagnostics {
        let projected = diagnostic
            .failure
            .take()
            .and_then(|attachment| {
                attachment
                    .project_for::<Tool, WorkdirManagementFailure>(&WorkdirManagementVisibility {
                        can_view_cause: true,
                    })
                    .ok()
            })
            .filter(|projected| projected.details().operation == operation);
        if let Some(projected) = projected {
            diagnostic.code = projected.details().reason.as_str().into();
            diagnostic.message = projected.explanation().into();
            diagnostic.failure =
                protocol::startup_failure::StartupFailureAttachment::from_projected(&projected)
                    .ok();
        } else {
            diagnostic.code = "workdir_diagnostic_unavailable".into();
            diagnostic.message = "Workdir management diagnostic cause is unavailable; this observation does not change the operation result".into();
        }
    }
}
fn management_summary(
    mut summary: String,
    diagnostics: &[server_api::WorkingDirectoryManagementDiagnostic],
) -> String {
    for diagnostic in diagnostics.iter().take(16) {
        summary.push_str("\n");
        summary.push_str(&diagnostic.message);
    }
    if diagnostics.len() > 16 {
        summary.push_str("\nAdditional diagnostics are retained in the result content.");
    }
    summary
}

fn decode_error(error: serde_json::Error) -> ToolError {
    ToolError::ExecutionFailed(format!("decode Workspace Workdir response: {error}"))
}

fn removal_guidance(category: Option<&str>) -> &'static str {
    match category {
        None => "",
        Some("mount_present") => {
            "A mount remains inside the Workdir. Confirm its owner and usage, and have that owner safely release it. Do not recursively delete mounted data or implicitly unmount external or unknown resources."
        }
        Some("mount_check_unavailable") => "Restore Runtime mount inspection before deletion.",
        Some("changes_present" | "dirty_or_unknown") => {
            "Current changes are protected; preserve or resolve them before deletion."
        }
        Some("changes_unknown") => {
            "Restore checkout inspection or preserve remaining content so current changes can be verified."
        }
        Some(
            "ownership_unknown"
            | "provider_identity_changed"
            | "authority_changed"
            | "authority_invalid",
        ) => {
            "Confirm target identity and ownership with its owner; never remove a replacement or unknown resource."
        }
        Some("blocked_by_live_authority") => {
            "Release current attachments, reservations and holds through their owning authority."
        }
        Some("permission_denied" | "resource_busy" | "storage_unavailable") => {
            "Have the resource owner resolve access, usage or storage safely; do not force-clean or change shared resource permissions."
        }
        Some("runtime_unavailable" | "provider_unavailable") => {
            "Restore the Runtime connection; the registry remains until deletion is confirmed."
        }
        Some("provider_cleanup_outcome_unknown") => {
            "Deletion outcome is unknown. Restore provider access and reconcile the existing request; do not submit a fresh deletion intent. Recovery only observes the target and never repeats deletion."
        }
        Some("provider_observation_unknown") => {
            "The target could not be observed before deletion. Restore provider access before a new request."
        }
        Some("request_interrupted") => {
            "The request was interrupted before execution. A new explicit request is required."
        }
        Some("unsupported_target") => {
            "Ask the owner for the provider's supported cleanup operation."
        }
        Some(_) => {
            "Inspect correlated Runtime cleanup diagnostics with the owning operator and resolve the current cause."
        }
    }
}

fn workdir_output<T: Serialize>(summary: String, value: &T) -> Result<ToolOutput, ToolError> {
    Ok(ToolOutput {
        summary,
        content: Some(serde_json::to_string_pretty(value).map_err(decode_error)?),
        attachments: Vec::new(),
    })
}

fn validate_identity<'a>(
    value: &'a str,
    tool_name: &str,
    field: &str,
) -> Result<&'a str, ToolError> {
    let value = value.trim();
    if value.is_empty() || value.chars().any(char::is_control) {
        return Err(ToolError::InvalidArgument(format!(
            "{tool_name} requires non-empty {field} without control characters"
        )));
    }
    Ok(value)
}

fn validate_delete_reason(reason: &str) -> Result<&str, ToolError> {
    let reason = reason.trim();
    if reason.is_empty() || reason.len() > 500 || reason.chars().any(char::is_control) {
        return Err(ToolError::InvalidArgument(
            "WorkdirDelete reason must be non-empty, contain no control characters, and be at most 500 bytes"
                .to_string(),
        ));
    }
    Ok(reason)
}

fn validate_optional_display_name(
    display_name: Option<String>,
) -> Result<Option<String>, ToolError> {
    let Some(display_name) = display_name else {
        return Ok(None);
    };
    let display_name = display_name.trim();
    if display_name.is_empty()
        || display_name.len() > 80
        || display_name.chars().any(char::is_control)
    {
        return Err(ToolError::InvalidArgument(
            "WorkdirCreate display_name must be non-empty, contain no control characters, and be at most 80 bytes"
                .to_string(),
        ));
    }
    Ok(Some(display_name.to_string()))
}

fn validate_optional_selector(selector: Option<String>) -> Result<Option<String>, ToolError> {
    let Some(selector) = selector else {
        return Ok(None);
    };
    let selector = selector.trim();
    if selector.is_empty() || selector.chars().any(char::is_control) {
        return Err(ToolError::InvalidArgument(
            "WorkdirCreate selector must be non-empty and contain no control characters"
                .to_string(),
        ));
    }
    Ok(Some(selector.to_string()))
}

fn encode_path_segment(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(byte as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}

fn list_schema() -> serde_json::Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {}
    })
}

fn create_schema() -> serde_json::Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["repository_key"],
        "properties": {
            "runtime_id": {"type": ["string", "null"], "minLength": 1},
            "display_name": {"type": ["string", "null"], "minLength": 1, "maxLength": 80},
            "repository_key": {"type": "string", "minLength": 1},
            "selector": {"type": ["string", "null"], "minLength": 1}
        }
    })
}

fn attach_schema() -> serde_json::Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["alias", "working_directory_id"],
        "properties": {
            "alias": {"type": "string", "minLength": 1, "maxLength": 64},
            "working_directory_id": {"type": "string", "minLength": 1}
        }
    })
}

fn detach_schema() -> serde_json::Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["alias"],
        "properties": {
            "alias": {"type": "string", "minLength": 1, "maxLength": 64}
        }
    })
}

fn delete_schema() -> serde_json::Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["working_directory_id", "reason"],
        "properties": {
            "working_directory_id": {"type": "string", "minLength": 1},
            "reason": {"type": "string", "minLength": 1, "maxLength": 500}
        }
    })
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkdirListInput {}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkdirCreateInput {
    #[serde(default)]
    runtime_id: Option<String>,
    #[serde(default)]
    display_name: Option<String>,
    repository_key: String,
    #[serde(default)]
    selector: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkdirAttachInput {
    alias: String,
    working_directory_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkdirDetachInput {
    alias: String,
}

#[derive(Debug, Serialize)]
struct WorkdirAttachRequest {
    alias: String,
    working_directory_id: String,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
struct WorkdirAttachmentResponse {
    workspace_id: String,
    alias: String,
    working_directory_id: String,
    capabilities: WorkdirSessionCapabilities,
    attached: bool,
    #[serde(default)]
    already_attached: bool,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
struct WorkdirSessionAttachmentResponse {
    #[serde(flatten)]
    attachment: WorkdirAttachmentResponse,
    environment: workdir::WorkdirSessionEnvironment,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkdirDeleteInput {
    working_directory_id: String,
    reason: String,
}

#[cfg(test)]
mod tests {
    mod audit_tool_tests;
    mod http_failure_tests;

    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::feature::{FeatureModule, FeatureRegistryBuilder};
    use crate::hook::HookRegistryBuilder;
    use crate::worker::{WorkspaceClientError, WorkspaceResponse};

    #[derive(Debug)]
    struct RecordingWorkspaceClient {
        requests: Mutex<Vec<WorkspaceRequest>>,
        authorizations: Mutex<Vec<server_api::authorization::OperationAuthorizationRequest>>,
        bound_authorizations:
            Mutex<Vec<server_api::authorization::BoundOperationAuthorizationRequest>>,
        denied: std::sync::atomic::AtomicBool,
        responses: Mutex<Vec<WorkspaceResponse>>,
    }

    impl RecordingWorkspaceClient {
        fn new(responses: Vec<WorkspaceResponse>) -> Self {
            Self {
                requests: Mutex::new(Vec::new()),
                authorizations: Mutex::default(),
                bound_authorizations: Mutex::default(),
                denied: std::sync::atomic::AtomicBool::new(false),
                responses: Mutex::new(responses.into_iter().rev().collect()),
            }
        }

        fn requests(&self) -> Vec<WorkspaceRequest> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl WorkspaceClient for RecordingWorkspaceClient {
        fn workspace_id(&self) -> Option<&str> {
            Some("workspace/test")
        }

        fn kind(&self) -> &str {
            "recording"
        }

        fn is_available(&self) -> bool {
            true
        }

        fn execute(
            &self,
            request: WorkspaceRequest,
        ) -> Result<WorkspaceResponse, WorkspaceClientError> {
            if request.path.ends_with("/authorization/bound-check") {
                let auth: server_api::authorization::BoundOperationAuthorizationRequest =
                    serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
                let connection_id = match &auth.target {
                    server_api::authorization::BoundAuthorizationTarget::WorkdirAttachment {
                        expected_connection_id,
                        ..
                    } => expected_connection_id
                        .clone()
                        .unwrap_or_else(|| "fixture-connection".into()),
                    _ => panic!("unexpected bound target"),
                };
                self.bound_authorizations.lock().unwrap().push(auth);
                return Ok(WorkspaceResponse {
                    content_type: None,
                    status: if self.denied.load(std::sync::atomic::Ordering::SeqCst) { 403 } else { 200 },
                    body: json!({"scope":{"kind":"workdir_attachment", "workspace_id":"workspace/test", "connection_id":connection_id}}).to_string(),
                });
            }
            if request.path.ends_with("/authorization/check") {
                let auth = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
                self.authorizations.lock().unwrap().push(auth);
                return Ok(WorkspaceResponse {
                    content_type: None,
                    status: if self.denied.load(std::sync::atomic::Ordering::SeqCst) {
                        403
                    } else {
                        200
                    },
                    body: r#"{"scope":null}"#.into(),
                });
            }
            self.requests.lock().unwrap().push(request);
            self.responses
                .lock()
                .unwrap()
                .pop()
                .ok_or_else(|| WorkspaceClientError::Request("missing response".to_string()))
        }
    }

    fn response(body: serde_json::Value) -> WorkspaceResponse {
        WorkspaceResponse {
            content_type: None,
            status: 200,
            body: serde_json::to_string(&body).unwrap(),
        }
    }

    fn error_response(
        status: u16,
        code: workdir::http::WorkdirTransportErrorCode,
        message: &str,
    ) -> WorkspaceResponse {
        WorkspaceResponse {
            content_type: Some("application/json".into()),
            status,
            body: serde_json::to_string(&workdir::http::WorkdirTransportError {
                failure_reason: None,
                denial_reason: None,
                code,
                message: message.to_string(),
            })
            .unwrap(),
        }
    }

    fn workdir_json(id: &str) -> serde_json::Value {
        json!({
            "working_directory_id": id,
            "source": {"kind": "repository", "repository_key": "main"},
            "creation_selector": "refs/heads/main",
            "creation_ref": "0123456789abcdef",
            "materializer_kind": "runtime_git_clone",
            "cleanup_target": {
                "kind": "runtime_git_clone",
                "working_directory_id": id,
                "repository_key": "main"
            },
            "status": "active",
            "cleanliness": "clean",
            "occupied_by": {
                "runtime_id": "arcadia",
                "worker_id": "worker-opaque-64",
                "display_name": "Coder",
                "linked_at": "2026-08-12T00:00:00Z"
            }
        })
    }

    #[tokio::test]
    async fn delete_call_identity_distinguishes_new_requests_from_exact_resends() {
        let client = Arc::new(RecordingWorkspaceClient::new(
            (0..3)
                .map(|_| {
                    response(json!({
                        "working_directory_id": "wd-request",
                        "disposition": "attention_required",
                        "retryable": true,
                        "failure_category": "resource_busy"
                    }))
                })
                .collect(),
        ));
        let tool = WorkspaceHttpWorkdirTool {
            backend: WorkspaceHttpWorkdirBackend::new(client.clone()),
            operation: WorkdirOperation::Delete,
        };
        let input = r#"{"working_directory_id":"wd-request","reason":"remove unused Workdir"}"#;
        for id in ["delete-1", "delete-1", "delete-2"] {
            tool.execute(input, ToolExecutionContext::new(id, "batch", 0))
                .await
                .unwrap();
        }
        let bodies: Vec<serde_json::Value> = client
            .requests()
            .iter()
            .map(|r| serde_json::from_str(r.body.as_deref().unwrap()).unwrap())
            .collect();
        assert_eq!(bodies[0], bodies[1]);
        assert_eq!(bodies[0]["operation_id"], "delete-1");
        assert_eq!(bodies[2]["operation_id"], "delete-2");
        assert_eq!(bodies[0]["reason"], bodies[2]["reason"]);
        assert!(delete_schema()["properties"].get("operation_id").is_none());
    }

    #[test]
    fn ordinary_workdir_delete_reports_safe_cause_and_new_request_guidance() {
        let client = Arc::new(RecordingWorkspaceClient::new(vec![response(json!({
            "working_directory_id": "wd-retry",
            "disposition": "attention_required",
            "retryable": true,
            "failure_category": "mount_present"
        }))]));
        let backend = WorkspaceHttpWorkdirBackend::new(client.clone());
        let output = backend
            .delete(
                WorkdirDeleteInput {
                    working_directory_id: "wd-retry".into(),
                    reason: "remove unused Workdir".into(),
                },
                "delete-call-1".to_string(),
            )
            .unwrap();
        assert!(output.summary.contains("Confirm its owner"));
        assert!(
            output
                .summary
                .contains("Do not recursively delete mounted data")
        );
        assert!(
            output
                .summary
                .contains("new explicit WorkdirDelete request")
        );
        assert!(output.summary.len() <= 600);
        let content: serde_json::Value =
            serde_json::from_str(output.content.as_deref().unwrap()).unwrap();
        assert_eq!(content["failure_category"], "mount_present");
        assert_eq!(content["retryable"], true);
        let requests = client.requests();
        assert_eq!(requests[0].method, WorkspaceRequestMethod::Delete);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(requests[0].body.as_deref().unwrap())
                .unwrap()["reason"],
            "remove unused Workdir"
        );
        let unknown = removal_guidance(Some("secret /private/provider/path"));
        assert!(!unknown.contains("/private"));
        assert!(!unknown.contains("secret"));
    }

    #[test]
    fn workspace_request_failure_is_not_reported_as_session_unavailable() {
        let error = workspace_workdir_error(WorkspaceClientError::Request(
            "Workspace API POST /workdir timed out".to_string(),
        ));
        assert!(matches!(error, WorkdirError::Transport(_)));
        let message = error.to_string();
        assert!(message.contains("timed out"), "{message}");
        assert!(!message.contains("session is unavailable"), "{message}");
    }

    #[test]
    fn workspace_unavailable_remains_a_session_error() {
        let error = workspace_workdir_error(WorkspaceClientError::Unavailable(
            "Workspace API could not connect".to_string(),
        ));
        assert!(matches!(error, WorkdirError::Unavailable(_)));
    }

    #[test]
    fn descriptor_declares_only_workdir_lifecycle_tools() {
        let feature = manage_workdir_feature(Arc::new(RecordingWorkspaceClient::new(Vec::new())));
        let descriptor = feature.descriptor();
        let names = descriptor
            .tools
            .into_iter()
            .map(|tool| tool.name)
            .collect::<Vec<_>>();

        assert_eq!(descriptor.id.as_str(), "builtin:manage-workdir");
        assert_eq!(
            names,
            [
                LIST_TOOL,
                CREATE_TOOL,
                ATTACH_TOOL,
                DETACH_TOOL,
                DELETE_TOOL
            ]
        );
    }

    #[test]
    fn feature_installs_all_declared_tools_through_registry() {
        let feature = manage_workdir_feature(Arc::new(RecordingWorkspaceClient::new(Vec::new())));
        let mut pending_tools = Vec::new();
        let mut hook_builder = HookRegistryBuilder::default();
        let report = FeatureRegistryBuilder::new()
            .with_module(feature)
            .install_into_pending(&mut pending_tools, &mut hook_builder);
        let names = pending_tools
            .iter()
            .map(|definition| definition().0.name)
            .collect::<Vec<_>>();

        assert!(report.reports[0].installed);
        assert_eq!(
            report.installed_tool_names(),
            [
                LIST_TOOL,
                CREATE_TOOL,
                ATTACH_TOOL,
                DETACH_TOOL,
                DELETE_TOOL
            ]
        );
        assert_eq!(
            names,
            [
                LIST_TOOL,
                CREATE_TOOL,
                ATTACH_TOOL,
                DETACH_TOOL,
                DELETE_TOOL
            ]
        );
    }

    #[test]
    fn missing_workspace_identity_fails_closed() {
        #[derive(Debug)]
        struct MissingWorkspaceClient;

        impl WorkspaceClient for MissingWorkspaceClient {
            fn workspace_id(&self) -> Option<&str> {
                None
            }

            fn kind(&self) -> &str {
                "missing"
            }

            fn is_available(&self) -> bool {
                false
            }

            fn execute(
                &self,
                _request: WorkspaceRequest,
            ) -> Result<WorkspaceResponse, WorkspaceClientError> {
                panic!("missing Workspace client must not execute a request")
            }
        }

        let backend = WorkspaceHttpWorkdirBackend::new(Arc::new(MissingWorkspaceClient));
        let error = backend.list().unwrap_err();
        assert!(matches!(error.source, ToolError::ExecutionFailed(_)));
        assert!(error.to_string().contains("Workspace identity"));
    }

    #[test]
    fn schemas_expose_identities_without_paths_or_session_handles() {
        let create = create_schema();
        assert_eq!(create["required"], json!(["repository_key"]));
        assert_eq!(
            create["properties"]["runtime_id"]["type"],
            json!(["string", "null"])
        );
        assert!(create["properties"].get("path").is_none());
        assert!(create["properties"].get("session_id").is_none());
        assert_eq!(
            attach_schema()["required"],
            json!(["alias", "working_directory_id"])
        );
        assert!(attach_schema()["properties"].get("session_id").is_none());
        assert_eq!(
            delete_schema()["required"],
            json!(["working_directory_id", "reason"])
        );
    }

    #[test]
    fn legacy_runtime_worker_id_is_rejected_by_workspace_workdir_contract() {
        let mut response = json!({
            "workspace_id": "workspace/one",
            "items": [workdir_json("wd-1")],
            "diagnostics": []
        });
        response["items"][0]["occupied_by"]["runtime_worker_id"] = json!(64);

        assert!(serde_json::from_value::<WorkdirListResponse>(response).is_err());
    }

    #[test]
    fn list_create_explicit_attach_detach_and_delete_use_scoped_workspace_authority_paths() {
        let client = Arc::new(RecordingWorkspaceClient::new(vec![
            response(json!({
                "workspace_id": "workspace/test",
                "items": [workdir_json("wd-list")],
                "diagnostics": []
            })),
            response(json!({
                "workspace_id": "workspace/test",
                "runtime_id": "runtime/one",
                "item": workdir_json("wd-created"),
                "diagnostics": []
            })),
            response(json!({
                "workspace_id": "workspace/test",
                "alias": "checkout",
                "working_directory_id": "wd-created",
                "capabilities": {"bits": 63},
                "environment": workdir::WorkdirSessionEnvironment::root(WorkdirSessionCapabilities::ALL),
                "attached": true
            })),
            response(json!({
                "workspace_id": "workspace/test",
                "alias": "checkout",
                "working_directory_id": "wd-created",
                "capabilities": {"bits": 63},
                "attached": false
            })),
            response(json!({
                "working_directory_id": "wd-created",
                "disposition": "removed",
                "retryable": false
            })),
        ]));
        let backend = WorkspaceHttpWorkdirBackend::new(client.clone());

        let listed = backend.list().unwrap();
        let listed: serde_json::Value =
            serde_json::from_str(listed.content.as_deref().unwrap()).unwrap();
        assert_eq!(
            listed["items"][0]["occupied_by"]["worker_id"],
            "worker-opaque-64"
        );
        assert!(
            listed["items"][0]["occupied_by"]
                .get("runtime_worker_id")
                .is_none()
        );
        let created = backend
            .create(
                WorkdirCreateInput {
                    runtime_id: Some("runtime/one".to_string()),
                    display_name: Some("Review checkout".to_string()),
                    repository_key: "main".to_string(),
                    selector: Some("refs/heads/topic".to_string()),
                },
                "call-create-1".to_string(),
            )
            .unwrap();
        assert_eq!(
            created.summary,
            "Created Workdir wd-created on Runtime runtime/one"
        );
        let created: serde_json::Value =
            serde_json::from_str(created.content.as_deref().unwrap()).unwrap();
        assert_eq!(created["item"]["working_directory_id"], "wd-created");
        assert!(created.get("attachment").is_none());
        assert_eq!(client.requests().len(), 2);
        backend
            .attach(WorkdirAttachInput {
                alias: "checkout".to_string(),
                working_directory_id: "wd-created".to_string(),
            })
            .unwrap();
        backend.detach("checkout").unwrap();
        backend
            .delete(
                WorkdirDeleteInput {
                    working_directory_id: "wd-created".to_string(),
                    reason: "remove stale Workdir".to_string(),
                },
                "delete-call-1".to_string(),
            )
            .unwrap();

        let requests = client.requests();
        assert_eq!(
            requests[0].path,
            "/api/w/workspace%2Ftest/working-directories"
        );
        assert_eq!(requests[0].method, WorkspaceRequestMethod::Get);
        assert_eq!(
            requests[1].path,
            "/api/w/workspace%2Ftest/working-directories"
        );
        assert_eq!(requests[1].method, WorkspaceRequestMethod::Post);
        let body: serde_json::Value =
            serde_json::from_str(requests[1].body.as_deref().unwrap()).unwrap();
        assert_eq!(body["repository_key"], "main");
        assert_eq!(body["runtime_id"], "runtime/one");
        assert_eq!(body["display_name"], "Review checkout");
        assert_eq!(body["operation_id"], "call-create-1");
        assert_eq!(body["selector"], "refs/heads/topic");
        assert_eq!(
            requests[2].path,
            "/api/w/workspace%2Ftest/workers/self/workdir-attachments"
        );
        assert_eq!(requests[2].method, WorkspaceRequestMethod::Post);
        assert_eq!(
            requests[3].path,
            "/api/w/workspace%2Ftest/workers/self/workdir-attachments/checkout?expected_connection_id=fixture-connection"
        );
        assert_eq!(requests[3].method, WorkspaceRequestMethod::Delete);
        assert_eq!(
            requests[4].path,
            "/api/w/workspace%2Ftest/working-directories/wd-created"
        );
        assert_eq!(requests[4].method, WorkspaceRequestMethod::Delete);
        let body: serde_json::Value =
            serde_json::from_str(requests[4].body.as_deref().unwrap()).unwrap();
        assert_eq!(
            body,
            json!({"reason": "remove stale Workdir", "operation_id": "delete-call-1"})
        );
    }

    #[test]
    fn attach_reports_other_worker_occupancy_without_exposing_backend_details() {
        let client = Arc::new(RecordingWorkspaceClient::new(vec![WorkspaceResponse {
            content_type: None,
            status: 409,
            body: serde_json::to_string(&server_api::RepositoryApiError::new(
                409,
                "workdir_occupied",
                "private backend detail",
                Vec::new(),
            ))
            .unwrap(),
        }]));
        let backend = WorkspaceHttpWorkdirBackend::new(client.clone());
        let error = backend
            .attach(WorkdirAttachInput {
                alias: "work".into(),
                working_directory_id: "occupied".into(),
            })
            .unwrap_err();
        assert!(
            matches!(error.source, ToolError::StructuredConflict { code, message } if code == "workdir_occupied" && message == "Workdir is occupied by another Worker")
        );
        assert_eq!(client.requests().len(), 1);
    }

    #[test]
    fn attach_reuses_backend_alias_without_duplicate_routes_or_detach() {
        let client = Arc::new(RecordingWorkspaceClient::new((0..3).map(|_| response(json!({
            "workspace_id": "workspace/test", "alias": "existing", "working_directory_id": "wd-existing",
            "capabilities": {"bits": 63}, "attached": true, "already_attached": true,
            "environment": workdir::WorkdirSessionEnvironment::root(WorkdirSessionCapabilities::ALL)
        }))).collect()));
        let backend = WorkspaceHttpWorkdirBackend::new(client.clone());
        let occupied_alias = workdir::WorkdirAttachmentAlias::new("other").unwrap();
        backend
            .session_router
            .attach(
                occupied_alias.clone(),
                WorkspaceAttachedWorkdirSession::handle_for_workdir(
                    client.clone(),
                    "other",
                    "wd-other",
                ),
            )
            .unwrap();
        for alias in ["new-name", "existing", "other"] {
            let output = backend
                .attach(WorkdirAttachInput {
                    alias: alias.into(),
                    working_directory_id: "wd-existing".into(),
                })
                .unwrap();
            assert_eq!(
                output.summary,
                "Workdir wd-existing is already attached as existing"
            );
            let body: serde_json::Value =
                serde_json::from_str(output.content.as_deref().unwrap()).unwrap();
            assert_eq!(body["alias"], "existing");
            assert_eq!(body["already_attached"], true);
        }
        assert!(
            backend
                .session_router
                .session(&workdir::WorkdirAttachmentAlias::new("new-name").unwrap())
                .is_none()
        );
        assert_eq!(
            backend
                .session_router
                .session(&occupied_alias)
                .unwrap()
                .workdir()
                .id()
                .as_str(),
            "wd-other"
        );
        assert!(
            backend
                .session_router
                .session(&workdir::WorkdirAttachmentAlias::new("existing").unwrap())
                .is_some()
        );
        assert_eq!(client.requests().len(), 3);
        assert!(
            client
                .requests()
                .iter()
                .all(|request| request.method == WorkspaceRequestMethod::Post)
        );
    }

    #[tokio::test]
    async fn attached_session_proxies_operations_without_runtime_or_session_arguments() {
        let client = Arc::new(RecordingWorkspaceClient::new(vec![response(json!({
            "operation": "stat",
            "result": {"path": "visible.txt", "kind": "file", "size": 8}
        }))]));
        let session = WorkspaceAttachedWorkdirSession::handle(client.clone(), "workdir");
        let result = session
            .stat(StatRequest {
                path: workdir::WorkdirPath::new("visible.txt").unwrap(),
            })
            .await
            .unwrap();
        assert_eq!(result.size, 8);
        let requests = client.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0].path,
            "/api/w/workspace%2Ftest/workers/self/workdir-session/operations"
        );
        let body: serde_json::Value =
            serde_json::from_str(requests[0].body.as_deref().unwrap()).unwrap();
        assert_eq!(body["target_workdir"], "workdir");
        assert_eq!(body["operation"]["operation"], "stat");
        assert!(body.get("expected_session_fence").is_none());
        assert!(body.get("runtime_id").is_none());
        assert!(body.get("session_id").is_none());
    }

    #[tokio::test]
    async fn attached_checkout_mutations_preserve_known_rejection_and_lost_outcomes() {
        let client = Arc::new(RecordingWorkspaceClient::new(vec![
            response(json!({"operation":"write","result":{"bytes_written":3,"created":false}})),
            WorkspaceResponse {
                content_type: None,
                status: 200,
                body: "invalid payload".into(),
            },
            error_response(
                409,
                workdir::http::WorkdirTransportErrorCode::Conflict,
                "stale",
            ),
        ]));
        let session = WorkspaceAttachedWorkdirSession::handle(client.clone(), "checkout");
        let request = workdir::CheckoutRequest {
            target: workdir::WorkdirPath::new("file.txt").unwrap(),
            validator: vec![1],
            operation: workdir::CheckoutOperation::Write {
                content: b"new".to_vec(),
                expected_hash: [0; 32],
            },
        };
        for _ in 0..2 {
            assert!(matches!(
                session.checkout_execute(request.clone()).await,
                Err(WorkdirError::OutcomeUnknown(_))
            ));
        }
        assert!(matches!(
            session.checkout_execute(request.clone()).await,
            Err(WorkdirError::Conflict(_))
        ));
        // Missing response simulates the Workspace client losing the provider result.
        assert!(matches!(
            session.checkout_execute(request).await,
            Err(WorkdirError::OutcomeUnknown(_))
        ));
        let calls = client.requests();
        assert_eq!(calls.len(), 4);
        for call in calls {
            let body: serde_json::Value =
                serde_json::from_str(call.body.as_deref().unwrap()).unwrap();
            assert_eq!(body["target_workdir"], "checkout");
            assert_eq!(body["operation"]["operation"], "checkout_execute");
            assert_eq!(body["operation"]["request"]["target"], "file.txt");
            assert!(body.get("runtime_id").is_none());
        }
    }

    #[tokio::test]
    async fn attached_session_keeps_operation_results_when_audit_persistence_failed() {
        let failure = json!({
            "operation_id":"op-safe-id", "stage":"response_received",
            "reason":"audit_store_unavailable", "operation_outcome":{"kind":"succeeded"}
        });
        let mut responses = vec![response(json!({
            "operation":"command_start", "result":"retained-command",
            "audit_failures":[failure]
        }))];
        for (code, status, outcome) in [
            ("denied", 403, json!({"kind":"failed","code":"denied"})),
            ("outcome_unknown", 500, json!({"kind":"unknown"})),
            ("not_dispatched", 503, json!({"kind":"not_dispatched"})),
        ] {
            let mut failure = failure.clone();
            failure["operation_outcome"] = outcome;
            responses.push(WorkspaceResponse { content_type: Some("application/json".into()), status, body: json!({
                "code":code, "message":"safe provider classification", "audit_failures":[failure]
            }).to_string() });
        }
        let client = Arc::new(RecordingWorkspaceClient::new(responses));
        let session = WorkspaceAttachedWorkdirSession::handle(client.clone(), "checkout");
        let (handle, notices) = workdir::audit::capture(session.start_command(CommandRequest {
            start_id: uuid::Uuid::now_v7().to_string(),
            command: "true".into(),
            timeout_secs: 1,
            transport_byte_budget: workdir::MAX_COMMAND_TRANSPORT_BYTES,
            cwd: workdir::WorkdirPath::root(),
            tool_call_id: None,
        }))
        .await;
        assert_eq!(handle.unwrap().0, "retained-command");
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].operation_id, "op-safe-id");
        assert_eq!(
            notices[0].operation_outcome,
            workdir::http::WorkdirAuditOperationOutcome::Succeeded
        );
        let request = workdir::CheckoutRequest {
            target: workdir::WorkdirPath::new("file.txt").unwrap(),
            validator: vec![1],
            operation: workdir::CheckoutOperation::Write {
                content: b"new".to_vec(),
                expected_hash: [0; 32],
            },
        };
        for expected_outcome in [
            workdir::http::WorkdirAuditOperationOutcome::Failed {
                code: workdir::http::WorkdirTransportErrorCode::Denied,
            },
            workdir::http::WorkdirAuditOperationOutcome::Unknown,
            workdir::http::WorkdirAuditOperationOutcome::NotDispatched,
        ] {
            let (result, notices) =
                workdir::audit::capture(session.checkout_execute(request.clone())).await;
            match expected_outcome {
                workdir::http::WorkdirAuditOperationOutcome::Failed { .. } => {
                    assert!(matches!(result, Err(WorkdirError::Denied(_))))
                }
                workdir::http::WorkdirAuditOperationOutcome::Unknown => {
                    assert!(matches!(result, Err(WorkdirError::OutcomeUnknown(_))))
                }
                workdir::http::WorkdirAuditOperationOutcome::NotDispatched => {
                    assert!(matches!(result, Err(WorkdirError::NotDispatched)))
                }
                workdir::http::WorkdirAuditOperationOutcome::Succeeded => unreachable!(),
            }
            assert_eq!(notices.len(), 1);
            assert_eq!(notices[0].operation_outcome, expected_outcome);
        }
        assert_eq!(
            client.requests().len(),
            4,
            "audit loss must not trigger a resend"
        );
    }

    #[tokio::test]
    async fn attached_session_does_not_send_worker_local_bash_spill_path() {
        let client = Arc::new(RecordingWorkspaceClient::new(vec![response(json!({
            "operation": "command_start",
            "result": "command-1"
        }))]));
        let session = WorkspaceAttachedWorkdirSession::handle(client.clone(), "workdir");

        let handle = session
            .start_command(CommandRequest {
                start_id: uuid::Uuid::now_v7().to_string(),
                command: "true".to_string(),
                timeout_secs: 120,

                transport_byte_budget: workdir::MAX_COMMAND_TRANSPORT_BYTES,
                cwd: workdir::WorkdirPath::root(),
                tool_call_id: Some("call-1".to_string()),
            })
            .await
            .unwrap();

        assert_eq!(handle, CommandHandle("command-1".to_string()));
        let requests = client.requests();
        let body: serde_json::Value =
            serde_json::from_str(requests[0].body.as_deref().unwrap()).unwrap();
        assert_eq!(body["operation"]["operation"], "command_start");
        assert_eq!(body["operation"]["request"]["command"], "true");
        assert_eq!(body["operation"]["request"]["cwd"], "");
        assert!(body["operation"]["request"].get("spill_dir").is_none());
        assert_eq!(body["operation"]["request"]["tool_call_id"], "call-1");
        assert!(
            !requests[0]
                .body
                .as_deref()
                .unwrap()
                .contains("/worker-local/bash-output")
        );
    }

    #[tokio::test]
    async fn attached_session_preserves_typed_provider_validation_error() {
        let client = Arc::new(RecordingWorkspaceClient::new(vec![error_response(
            400,
            workdir::http::WorkdirTransportErrorCode::InvalidRequest,
            "Workdir operation request is invalid",
        )]));
        let session = WorkspaceAttachedWorkdirSession::handle(client, "workdir");

        let error = session
            .glob(workdir::GlobRequest {
                pattern: "[".to_string(),
                path: workdir::WorkdirPath::root(),
                limit: 10,
            })
            .await
            .unwrap_err();

        assert!(matches!(error, WorkdirError::InvalidArgument(_)));
    }

    #[tokio::test]
    async fn attached_session_does_not_expose_untyped_workspace_error_body() {
        let client = Arc::new(RecordingWorkspaceClient::new(vec![WorkspaceResponse {
            content_type: None,
            status: 502,
            body: "secret token and /host/private/path".to_string(),
        }]));
        let session = WorkspaceAttachedWorkdirSession::handle(client, "workdir");

        let error = session
            .stat(StatRequest {
                path: workdir::WorkdirPath::root(),
            })
            .await
            .unwrap_err();
        let message = error.to_string();
        assert!(matches!(
            error.classification_source(),
            WorkdirError::Transport(_)
        ));
        assert_eq!(
            error.failure_reason(),
            Some(workdir::WorkdirFailureReason::HttpResponseInvalid)
        );
        assert!(!message.contains("secret token"));
        assert!(!message.contains("/host/private/path"));
        assert!(message.contains("HTTP 502"));
    }

    #[tokio::test]
    async fn scoped_broker_operations_carry_no_child_context() {
        let client = Arc::new(RecordingWorkspaceClient::new(vec![
            response(json!({ "operation": "authorize_scope" })),
            response(json!({ "operation": "authorize_scope" })),
            response(json!({
                "operation": "stat",
                "result": {"path": "visible.txt", "kind": "file", "size": 8}
            })),
        ]));
        let broker = workdir::WorkdirToolBroker::new(WorkspaceAttachedWorkdirSession::handle(
            client.clone(),
            "workdir",
        ));
        let scoped = broker
            .scope(workdir::WorkdirToolScope {
                rules: vec![workdir::WorkdirToolScopeRule {
                    target: workdir::WorkdirPath::new("").unwrap(),
                    permission: workdir::WorkdirToolScopePermission::Read,
                    recursive: true,
                    symlink_policy: Default::default(),
                }],
                cwd: workdir::WorkdirPath::new("").unwrap(),
                command: false,
            })
            .await
            .unwrap();
        scoped
            .stat(StatRequest {
                path: workdir::WorkdirPath::new("visible.txt").unwrap(),
            })
            .await
            .unwrap();

        let requests = client.requests();
        assert_eq!(requests.len(), 3);
        for request in requests {
            assert_eq!(
                request.path,
                "/api/w/workspace%2Ftest/workers/self/workdir-session/operations"
            );
            let body: serde_json::Value =
                serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
            assert!(body.get("delegations").is_none());
            assert!(body.get("child").is_none());
            assert!(body.get("expected_session_fence").is_none());
        }
    }

    #[test]
    fn create_omits_runtime_for_backend_default_resolution() {
        let client = Arc::new(RecordingWorkspaceClient::new(vec![response(json!({
            "workspace_id": "workspace/test",
            "runtime_id": "arcadia",
            "item": workdir_json("wd-default"),
            "diagnostics": []
        }))]));
        let backend = WorkspaceHttpWorkdirBackend::new(client.clone());

        let created = backend
            .create(
                WorkdirCreateInput {
                    runtime_id: None,
                    display_name: None,
                    repository_key: "main".to_string(),
                    selector: None,
                },
                "call-default".to_string(),
            )
            .unwrap();
        assert_eq!(
            created.summary,
            "Created Workdir wd-default on Runtime arcadia"
        );
        let requests = client.requests();
        let body: serde_json::Value =
            serde_json::from_str(requests[0].body.as_deref().unwrap()).unwrap();
        assert!(body.get("runtime_id").is_none());
        assert_eq!(body["operation_id"], "call-default");
    }

    #[test]
    fn invalid_or_extra_inputs_are_rejected_before_workspace_request() {
        let client = Arc::new(RecordingWorkspaceClient::new(Vec::new()));
        let backend = WorkspaceHttpWorkdirBackend::new(client.clone());
        let error = backend
            .create(
                WorkdirCreateInput {
                    runtime_id: Some(" ".to_string()),
                    display_name: None,
                    repository_key: "main".to_string(),
                    selector: None,
                },
                "call-invalid".to_string(),
            )
            .unwrap_err();
        assert!(matches!(error.source, ToolError::InvalidArgument(_)));
        assert!(client.requests().is_empty());
        assert!(parse_input::<WorkdirListInput>(r#"{"path":"/tmp"}"#).is_err());
    }

    #[tokio::test]
    async fn detach_stops_internal_subworkers_before_backend_release() {
        let client = Arc::new(RecordingWorkspaceClient::new(vec![response(json!({
            "workspace_id": "workspace/test",
            "alias": "checkout",
            "working_directory_id": "wd-attached",
            "capabilities": {"bits": 63},
            "attached": false
        }))]));
        let router = Arc::new(workdir::WorkdirSessionRouter::new());
        router
            .attach(
                workdir::WorkdirAttachmentAlias::new("checkout").unwrap(),
                WorkspaceAttachedWorkdirSession::handle(client.clone(), "workdir"),
            )
            .unwrap();
        let cleanup_calls = Arc::new(AtomicUsize::new(0));
        let cleanup_calls_for_guard = cleanup_calls.clone();
        let before_release: BeforeWorkdirRelease = Arc::new(move || {
            let cleanup_calls = cleanup_calls_for_guard.clone();
            Box::pin(async move {
                cleanup_calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        });
        let tool = WorkspaceHttpWorkdirTool {
            backend: WorkspaceHttpWorkdirBackend::new(client.clone())
                .with_session_router(router)
                .with_child_lifecycle(Some(before_release), None),
            operation: WorkdirOperation::Detach,
        };

        tool.execute(r#"{"alias":"checkout"}"#, ToolExecutionContext::default())
            .await
            .unwrap();

        assert_eq!(cleanup_calls.load(Ordering::SeqCst), 1);
        assert_eq!(client.requests().len(), 1);
        assert_eq!(
            client.requests()[0].path,
            "/api/w/workspace%2Ftest/workers/self/workdir-attachments/checkout?expected_connection_id=fixture-connection"
        );
    }

    #[tokio::test]
    async fn detach_does_not_release_backend_when_child_cleanup_fails() {
        let client = Arc::new(RecordingWorkspaceClient::new(Vec::new()));
        let router = Arc::new(workdir::WorkdirSessionRouter::new());
        router
            .attach(
                workdir::WorkdirAttachmentAlias::new("checkout").unwrap(),
                WorkspaceAttachedWorkdirSession::handle(client.clone(), "workdir"),
            )
            .unwrap();
        let before_release: BeforeWorkdirRelease =
            Arc::new(|| Box::pin(async { Err(std::io::Error::other("child cleanup failed")) }));
        let tool = WorkspaceHttpWorkdirTool {
            backend: WorkspaceHttpWorkdirBackend::new(client.clone())
                .with_session_router(router)
                .with_child_lifecycle(Some(before_release), None),
            operation: WorkdirOperation::Detach,
        };

        let error = tool
            .execute(r#"{"alias":"checkout"}"#, ToolExecutionContext::default())
            .await
            .unwrap_err();

        assert!(error.to_string().contains("stop Internal SubWorkers"));
        assert!(client.requests().is_empty());
    }

    #[tokio::test]
    async fn detach_reconciles_naturally_completed_workspace_command() {
        let client = Arc::new(RecordingWorkspaceClient::new(vec![
            response(json!({
                "workspace_id": "workspace/test",
                "alias": "checkout",
                "working_directory_id": "wd-attached",
                "capabilities": {"bits": 63},
                "environment": workdir::WorkdirSessionEnvironment::root(WorkdirSessionCapabilities::ALL),
                "attached": true
            })),
            response(json!({
                "operation": "command_start",
                "result": "command-1"
            })),
            response(json!({
                "operation": "command_status",
                "result": "completed"
            })),
            response(json!({
                "workspace_id": "workspace/test",
                "alias": "checkout",
                "working_directory_id": "wd-attached",
                "capabilities": {"bits": 63},
                "attached": false
            })),
        ]));
        let backend = WorkspaceHttpWorkdirBackend::new(client.clone());
        backend
            .attach(WorkdirAttachInput {
                alias: "checkout".to_string(),
                working_directory_id: "wd-attached".to_string(),
            })
            .unwrap();
        let alias = workdir::WorkdirAttachmentAlias::new("checkout").unwrap();
        backend
            .session_router
            .session(&alias)
            .unwrap()
            .start_command(CommandRequest {
                start_id: uuid::Uuid::now_v7().to_string(),
                command: "printf done".to_string(),
                timeout_secs: 5,

                transport_byte_budget: workdir::MAX_COMMAND_TRANSPORT_BYTES,
                cwd: workdir::WorkdirPath::root(),
                tool_call_id: None,
            })
            .await
            .unwrap();
        let tool = WorkspaceHttpWorkdirTool {
            backend,
            operation: WorkdirOperation::Detach,
        };

        tool.execute(r#"{"alias":"checkout"}"#, ToolExecutionContext::default())
            .await
            .unwrap();

        let requests = client.requests();
        assert_eq!(requests.len(), 4);
        assert!(
            requests[2]
                .body
                .as_deref()
                .is_some_and(|body| body.contains("command_status"))
        );
    }

    #[tokio::test]
    async fn attach_projects_provider_environment_without_expanding_capability_ceiling() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        let provider = Arc::new(workdir::LocalWorkdirSession::materialized(
            dir.path().to_path_buf(),
            dir.path().to_path_buf(),
            manifest::SharedScope::new(manifest::Scope::writable(dir.path()).unwrap()),
            WorkdirSessionCapabilities::ALL,
        ));
        let broker =
            workdir::WorkdirToolBroker::at_cwd(provider, workdir::WorkdirPath::new("src").unwrap())
                .unwrap();
        let mut environment = broker.tool_session().environment();
        let client = Arc::new(RecordingWorkspaceClient::new(vec![response(json!({
            "workspace_id": "workspace/test",
            "alias": "external",
            "working_directory_id": "external-workdir",
            "capabilities": {"bits": 25},
            "environment": environment,
            "attached": true
        }))]));
        let backend = WorkspaceHttpWorkdirBackend::new(client.clone());
        backend
            .attach(WorkdirAttachInput {
                alias: "external".to_string(),
                working_directory_id: "external-workdir".to_string(),
            })
            .unwrap();

        let session = backend
            .session_router
            .session(&workdir::WorkdirAttachmentAlias::new("external").unwrap())
            .unwrap();
        environment.capabilities = WorkdirSessionCapabilities::READ_ONLY;
        assert_eq!(session.environment(), environment);
        assert_eq!(
            session.capabilities(),
            WorkdirSessionCapabilities::READ_ONLY
        );
        assert!(matches!(
            session
                .checkout_execute(workdir::CheckoutRequest {
                    target: workdir::WorkdirPath::root(),
                    validator: vec![1],
                    operation: workdir::CheckoutOperation::Create {
                        path: workdir::WorkdirPath::new("new.txt").unwrap(),
                        content: b"denied".to_vec(),
                    },
                })
                .await,
            Err(WorkdirError::Unsupported(
                workdir::WorkdirSessionCapability::Write
            ))
        ));
        assert_eq!(
            client.requests().len(),
            1,
            "denied mutation must not reach the Backend"
        );
        broker.tool_session().close().await.unwrap();
    }

    #[tokio::test]
    async fn successful_attach_reopens_internal_subworker_admission() {
        let client = Arc::new(RecordingWorkspaceClient::new(vec![response(json!({
            "workspace_id": "workspace/test",
            "alias": "checkout",
            "working_directory_id": "wd-attached",
            "capabilities": {"bits": 63},
            "environment": workdir::WorkdirSessionEnvironment::root(WorkdirSessionCapabilities::ALL),
            "attached": true
        }))]));
        let reopen_calls = Arc::new(AtomicUsize::new(0));
        let reopen_calls_for_hook = reopen_calls.clone();
        let after_attach: AfterWorkdirAttach = Arc::new(move || {
            reopen_calls_for_hook.fetch_add(1, Ordering::SeqCst);
        });
        let tool = WorkspaceHttpWorkdirTool {
            backend: WorkspaceHttpWorkdirBackend::new(client)
                .with_child_lifecycle(None, Some(after_attach)),
            operation: WorkdirOperation::Attach,
        };

        tool.execute(
            r#"{"alias":"checkout","working_directory_id":"wd-attached"}"#,
            ToolExecutionContext::default(),
        )
        .await
        .unwrap();

        assert_eq!(reopen_calls.load(Ordering::SeqCst), 1);
    }
    #[tokio::test]
    async fn host_denial_blocks_lifecycle_requests_and_local_child_cleanup() {
        let client = Arc::new(RecordingWorkspaceClient::new(Vec::new()));
        client.denied.store(true, Ordering::SeqCst);
        let router = Arc::new(workdir::WorkdirSessionRouter::new());
        router
            .attach(
                workdir::WorkdirAttachmentAlias::new("checkout").unwrap(),
                WorkspaceAttachedWorkdirSession::handle_for_workdir(
                    client.clone(),
                    "checkout",
                    "wd",
                ),
            )
            .unwrap();
        let cleanup = Arc::new(AtomicUsize::new(0));
        let observed = cleanup.clone();
        let backend = WorkspaceHttpWorkdirBackend::new(client.clone())
            .with_session_router(router.clone())
            .with_child_lifecycle(
                Some(Arc::new(move || {
                    let observed = observed.clone();
                    Box::pin(async move {
                        observed.fetch_add(1, Ordering::SeqCst);
                        Ok(())
                    })
                })),
                None,
            );
        assert!(backend.list().is_err());
        assert!(
            backend
                .create(
                    WorkdirCreateInput {
                        runtime_id: None,
                        repository_key: "repo".into(),
                        selector: None,
                        display_name: None,
                    },
                    "create-intent".into()
                )
                .is_err()
        );
        assert!(
            backend
                .attach(WorkdirAttachInput {
                    alias: "new".into(),
                    working_directory_id: "wd".into()
                })
                .is_err()
        );
        assert!(
            backend
                .delete(
                    WorkdirDeleteInput {
                        working_directory_id: "wd".into(),
                        reason: "remove unused".into(),
                    },
                    "delete-intent".into(),
                )
                .is_err()
        );
        assert!(backend.detach_managed("checkout", None).await.is_err());
        assert!(
            backend
                .detach_managed("checkout", Some("connection"))
                .await
                .is_err()
        );
        assert!(client.requests().is_empty());
        assert_eq!(cleanup.load(Ordering::SeqCst), 0);
        assert!(router.resolve(Some("checkout")).is_ok());
        let checks = client.authorizations.lock().unwrap();
        assert_eq!(
            checks
                .iter()
                .map(|r| r.operation.as_str())
                .collect::<Vec<_>>(),
            [
                "workdir.list",
                "workdir.create",
                "workdir.attach",
                "workdir.delete"
            ]
        );
        assert_eq!(
            checks[1].resource,
            PermissionResource::Repository {
                workspace_id: "workspace/test".into(),
                repository_key: "repo".into()
            }
        );
        assert_eq!(
            checks[2].resource,
            PermissionResource::Workdir {
                working_directory_id: "wd".into(),
                path: ".".into(),
                recursive: true
            }
        );
        let bound = client.bound_authorizations.lock().unwrap();
        assert_eq!(bound.len(), 2);
        assert_eq!(bound[1].operation, "workdir.detach");
        assert_eq!(
            bound[1].target,
            server_api::authorization::BoundAuthorizationTarget::WorkdirAttachment {
                alias: "checkout".into(),
                expected_connection_id: Some("connection".into()),
            }
        );
    }
}
