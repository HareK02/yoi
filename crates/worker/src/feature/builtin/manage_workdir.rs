//! Workspace-authority Workdir lifecycle tools for embedded Orchestrators.
//!
//! The model-visible contract contains only stable Workspace, Runtime,
//! repository, selector, and Workdir identities. Repository paths, Runtime
//! endpoints, credentials and materializer handles stay behind [`WorkspaceClient`].
//! Operation handles come from the Host's opener on the injected session router;
//! attachment management never constructs a Workspace execution transport.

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
use workdir::{WorkdirError, WorkdirSessionCapabilities};

#[cfg(test)]
use workdir::{CommandHandle, CommandRequest, StatRequest};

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
use crate::worker::{WorkspaceClient, WorkspaceRequest, WorkspaceRequestMethod, WorkspaceResponse};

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

const DELETE_DESCRIPTION: &str = "Request removal of one persistent Workdir by id through durable Backend Workspace authority. Set discard_partial only when the user explicitly requests discarding the managed partial checkout despite unverified cleanliness. The result reports removed, retained, or attention_required without exposing operation-table or provider internals.";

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
    pub fn new(
        client: Arc<dyn WorkspaceClient>,
        session_router: Arc<workdir::WorkdirSessionRouter>,
    ) -> Self {
        Self {
            client,
            session_router,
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

pub fn manage_workdir_feature(
    client: Arc<dyn WorkspaceClient>,
    session_router: Arc<workdir::WorkdirSessionRouter>,
) -> ManageWorkdirFeature {
    ManageWorkdirFeature::new(client, session_router)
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
            if session.workdir().id().as_str() != working_directory_id
                || session.attachment_connection_id()
                    != Some(response.attachment.connection_id.as_str())
                || !response.attachment.already_attached
            {
                return Err(ToolError::ExecutionFailed("Local Workdir attachment differs from Backend; refresh attachments before retrying".into()).into());
            }
        } else if let Err(error) = (|| {
            let session =
                self.session_router
                    .open_attachment(workdir::WorkdirAttachmentSessionRequest {
                        alias: alias_key.clone(),
                        working_directory_id: working_directory_id.into(),
                        expected_connection_id: Some(response.attachment.connection_id.clone()),
                        capabilities: response.attachment.capabilities,
                        environment: Some(response.environment.clone()),
                    })?;
            self.session_router.attach(alias_key, session)
        })() {
            if response.attachment.already_attached {
                return Err(LifecycleError::route(error, "existing_preserved", None));
            }
            let rollback =
                self.detach_expected(attached_alias, Some(&response.attachment.connection_id));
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
        self.execute_json(
            WorkspaceRequest::json(
                WorkspaceRequestMethod::Post,
                format!("/api/w/{workspace_id}/workers/self/workdir-attachments"),
                serde_json::to_string(&WorkdirAttachRequest {
                    alias: alias.to_string(),
                    working_directory_id: working_directory_id.to_string(),
                })
                .map_err(decode_error)?,
            ),
            Some(WorkdirManagementOperation::Attach),
        )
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
                    discard_partial: input.discard_partial,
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
        let response = self
            .client
            .execute(request)
            .map_err(|_| LifecycleError::unverified(expected, None))?;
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
    let status = response.status;
    let unverified = || LifecycleError::unverified(expected, Some(status));
    if response.is_success() {
        // Serde errors can quote untrusted values from the body.
        return serde_json::from_str(&response.body).map_err(|_| unverified());
    }
    let media = response.content_type.as_deref().ok_or_else(unverified)?;
    let received = server_api::WorkdirManagementApiError::decode_received(
        status,
        media,
        response.body.as_bytes(),
    )
    .map_err(|_| unverified())?;
    // Serde also decodes structs from positional arrays. Both error contracts
    // require an object; check the root token after bounded JSON validation.
    if !response.body.trim_ascii_start().starts_with('{') {
        return Err(unverified());
    }
    if let Some(cause) = received.cause() {
        let matches_operation = match cause {
            WorkdirManagementCause::Management(cause) => Some(cause.operation) == expected,
            WorkdirManagementCause::Session(_) | WorkdirManagementCause::Runtime(_) => {
                matches!(
                    expected,
                    Some(WorkdirManagementOperation::Attach | WorkdirManagementOperation::Detach)
                )
            }
        };
        if !matches_operation {
            return Err(unverified());
        }
        let reason = received.details().map(|cause| cause.reason);
        return Err(LifecycleError::received(
            lifecycle_http_source(status, reason),
            status,
            *cause,
            received.related_failures(),
            received.related_failures_unavailable(),
        ));
    }

    // Only the bounded application/json RepositoryApiError contract reaches
    // here. Match the Backend's legacy codes, never its free-form message.
    match (status, received.legacy().error.as_str()) {
        (409, "workdir_occupied") if expected == Some(WorkdirManagementOperation::Attach) => {
            Err(ToolError::StructuredConflict {
                code: "workdir_occupied".into(),
                message: "Workdir is occupied by another Worker".into(),
            }
            .into())
        }
        (401, "Unauthorized") | (403, "Forbidden") | (404, "Not Found") | (409, "Conflict") => {
            Err(lifecycle_http_source(status, None).into())
        }
        _ => Err(unverified()),
    }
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
            "reason": {"type": "string", "minLength": 1, "maxLength": 500},
            "discard_partial": {"type": "boolean", "default": false, "description": "Explicitly discard a managed partial checkout when its cleanliness cannot be verified. Does not override dirty or in-use protection."}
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
    connection_id: String,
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
    #[serde(default)]
    discard_partial: bool,
}

#[cfg(test)]
mod tests {
    mod http_failure_tests;
    pub(super) mod local_session;

    use local_session::{router as local_router, session as local_session};
    use workdir::{
        CommandOutput, CommandOutputRequest, CommandStatus, EditRequest, EditResult, GlobRequest,
        GlobResult, GrepRequest, GrepResult, ListRequest, ListResult, ReadRequest, ReadResult,
        Workdir, WorkdirSession, WorkdirSessionHandle, WriteRequest, WriteResult,
    };

    fn backend_with_local_opener(client: Arc<dyn WorkspaceClient>) -> WorkspaceHttpWorkdirBackend {
        WorkspaceHttpWorkdirBackend::new(client).with_session_router(local_router())
    }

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
                return Ok(crate::worker::test_host_authorization_response(if self.denied.load(std::sync::atomic::Ordering::SeqCst) { 403 } else { 200 }, json!({"scope":{"kind":"workdir_attachment", "workspace_id":"workspace/test", "connection_id":connection_id}}).to_string()));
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
            backend: backend_with_local_opener(client.clone()),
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

    #[tokio::test]
    async fn workdir_delete_forwards_only_the_typed_opt_in() {
        let client = Arc::new(RecordingWorkspaceClient::new(
            (0..2)
                .map(|_| {
                    response(json!({
                        "working_directory_id": "wd-partial",
                        "disposition": "attention_required",
                        "retryable": true,
                    }))
                })
                .collect(),
        ));
        let tool = WorkspaceHttpWorkdirTool {
            backend: backend_with_local_opener(client.clone()),
            operation: WorkdirOperation::Delete,
        };
        for (id, opt_in) in [("delete-default", false), ("delete-opt-in", true)] {
            let mut input = json!({
                "working_directory_id": "wd-partial",
                "reason": "discard_partial=true",
            });
            if opt_in {
                input["discard_partial"] = json!(true);
            }
            tool.execute(
                &input.to_string(),
                ToolExecutionContext::new(id, "batch", 0),
            )
            .await
            .unwrap();
        }
        let requests = client.requests();
        assert_eq!(requests.len(), 2);
        let body = |idx: usize| {
            serde_json::from_str::<serde_json::Value>(requests[idx].body.as_deref().unwrap())
                .unwrap()
        };
        assert!(body(0).get("discard_partial").is_none());
        assert_eq!(body(1)["discard_partial"], true);
    }

    #[test]
    fn ordinary_workdir_delete_reports_safe_cause_and_new_request_guidance() {
        let client = Arc::new(RecordingWorkspaceClient::new(vec![response(json!({
            "working_directory_id": "wd-retry",
            "disposition": "attention_required",
            "retryable": true,
            "failure_category": "mount_present"
        }))]));
        let backend = backend_with_local_opener(client.clone());
        let output = backend
            .delete(
                WorkdirDeleteInput {
                    working_directory_id: "wd-retry".into(),
                    reason: "remove unused Workdir".into(),
                    discard_partial: false,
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
    fn descriptor_declares_only_workdir_lifecycle_tools() {
        let feature = manage_workdir_feature(
            Arc::new(RecordingWorkspaceClient::new(Vec::new())),
            local_router(),
        );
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
        let feature = manage_workdir_feature(
            Arc::new(RecordingWorkspaceClient::new(Vec::new())),
            local_router(),
        );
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
                "connection_id": "fixture-connection", "attached": true
            })),
            response(json!({
                "workspace_id": "workspace/test",
                "alias": "checkout",
                "working_directory_id": "wd-created",
                "capabilities": {"bits": 63},
                "connection_id": "fixture-connection", "attached": false
            })),
            response(json!({
                "working_directory_id": "wd-created",
                "disposition": "removed",
                "retryable": false
            })),
        ]));
        let backend = backend_with_local_opener(client.clone());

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
        backend.detach_expected("checkout", None).unwrap();
        backend
            .delete(
                WorkdirDeleteInput {
                    working_directory_id: "wd-created".to_string(),
                    reason: "remove stale Workdir".to_string(),
                    discard_partial: false,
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
            content_type: Some("application/json".into()),
            status: 409,
            body: serde_json::to_string(&server_api::RepositoryApiError::new(
                409,
                "workdir_occupied",
                "private backend detail",
                Vec::new(),
            ))
            .unwrap(),
        }]));
        let backend = backend_with_local_opener(client.clone());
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
    fn attach_without_host_opener_rolls_back_only_the_new_receipt_connection() {
        for already_attached in [false, true] {
            let mut responses = vec![response(json!({
                "workspace_id": "workspace/test", "alias": "checkout", "working_directory_id": "wd",
                "connection_id": "receipt-connection", "capabilities": {"bits": 25},
                "environment": workdir::WorkdirSessionEnvironment::root(WorkdirSessionCapabilities::READ_ONLY),
                "attached": true, "already_attached": already_attached
            }))];
            if !already_attached {
                responses.push(response(json!({
                    "workspace_id": "workspace/test", "alias": "checkout", "working_directory_id": "wd",
                    "connection_id": "receipt-connection", "capabilities": {"bits": 25}, "attached": false
                })));
            }
            let client = Arc::new(RecordingWorkspaceClient::new(responses));
            let backend = WorkspaceHttpWorkdirBackend::new(client.clone());
            let error = backend
                .attach(WorkdirAttachInput {
                    alias: "checkout".into(),
                    working_directory_id: "wd".into(),
                })
                .unwrap_err();
            let report = error.report.unwrap().content.unwrap();
            assert!(report.contains(if already_attached {
                "existing_preserved"
            } else {
                "rolled_back"
            }));
            let requests = client.requests();
            assert_eq!(requests.len(), if already_attached { 1 } else { 2 });
            if !already_attached {
                assert_eq!(requests[1].method, WorkspaceRequestMethod::Delete);
                assert_eq!(
                    requests[1].path,
                    "/api/w/workspace%2Ftest/workers/self/workdir-attachments/checkout?expected_connection_id=receipt-connection"
                );
            }
            assert!(backend.session_router.aliases().is_empty());
        }
    }

    #[test]
    fn attach_rejects_alias_only_or_replaced_local_connections_without_detaching() {
        for connection in [None, Some("old-connection")] {
            let client = Arc::new(RecordingWorkspaceClient::new(vec![response(json!({
                "workspace_id": "workspace/test", "alias": "checkout", "working_directory_id": "wd",
                "connection_id": "receipt-connection", "capabilities": {"bits": 25},
                "environment": workdir::WorkdirSessionEnvironment::root(WorkdirSessionCapabilities::READ_ONLY),
                "attached": true, "already_attached": true
            }))]));
            let backend = backend_with_local_opener(client.clone());
            let alias = workdir::WorkdirAttachmentAlias::new("checkout").unwrap();
            let session = Arc::new(local_session::ManagementSession::new(
                workdir::WorkdirAttachmentSessionRequest {
                    alias: alias.clone(),
                    working_directory_id: "wd".into(),
                    expected_connection_id: connection.map(str::to_string),
                    capabilities: WorkdirSessionCapabilities::READ_ONLY,
                    environment: Some(workdir::WorkdirSessionEnvironment::root(
                        WorkdirSessionCapabilities::READ_ONLY,
                    )),
                },
            ));
            backend
                .session_router
                .attach(alias.clone(), session)
                .unwrap();
            assert!(
                backend
                    .attach(WorkdirAttachInput {
                        alias: "checkout".into(),
                        working_directory_id: "wd".into(),
                    })
                    .is_err()
            );
            assert_eq!(client.requests().len(), 1);
            assert_eq!(
                backend
                    .session_router
                    .session(&alias)
                    .unwrap()
                    .attachment_connection_id(),
                connection
            );
        }
    }

    #[test]
    fn attach_reuses_backend_alias_without_duplicate_routes_or_detach() {
        let client = Arc::new(RecordingWorkspaceClient::new((0..3).map(|_| response(json!({
            "workspace_id": "workspace/test", "alias": "existing", "working_directory_id": "wd-existing",
            "capabilities": {"bits": 63}, "connection_id": "fixture-connection", "attached": true, "already_attached": true,
            "environment": workdir::WorkdirSessionEnvironment::root(WorkdirSessionCapabilities::ALL)
        }))).collect()));
        let backend = backend_with_local_opener(client.clone());
        let occupied_alias = workdir::WorkdirAttachmentAlias::new("other").unwrap();
        backend
            .session_router
            .attach(
                occupied_alias.clone(),
                local_session("wd-other", WorkdirSessionCapabilities::ALL),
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

    #[test]
    fn create_omits_runtime_for_backend_default_resolution() {
        let client = Arc::new(RecordingWorkspaceClient::new(vec![response(json!({
            "workspace_id": "workspace/test",
            "runtime_id": "arcadia",
            "item": workdir_json("wd-default"),
            "diagnostics": []
        }))]));
        let backend = backend_with_local_opener(client.clone());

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
        let backend = backend_with_local_opener(client.clone());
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
            "connection_id": "fixture-connection", "attached": false
        }))]));
        let router = Arc::new(workdir::WorkdirSessionRouter::new());
        router
            .attach(
                workdir::WorkdirAttachmentAlias::new("checkout").unwrap(),
                local_session("wd-attached", WorkdirSessionCapabilities::ALL),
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
            backend: backend_with_local_opener(client.clone())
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
                local_session("wd-attached", WorkdirSessionCapabilities::ALL),
            )
            .unwrap();
        let before_release: BeforeWorkdirRelease =
            Arc::new(|| Box::pin(async { Err(std::io::Error::other("child cleanup failed")) }));
        let tool = WorkspaceHttpWorkdirTool {
            backend: backend_with_local_opener(client.clone())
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
    async fn detach_reconciles_naturally_completed_provider_command() {
        let client = Arc::new(RecordingWorkspaceClient::new(vec![
            response(json!({
                "workspace_id": "workspace/test",
                "alias": "checkout",
                "working_directory_id": "wd-attached",
                "capabilities": {"bits": 63},
                "environment": workdir::WorkdirSessionEnvironment::root(WorkdirSessionCapabilities::ALL),
                "connection_id": "fixture-connection", "attached": true
            })),
            response(json!({
                "workspace_id": "workspace/test",
                "alias": "checkout",
                "working_directory_id": "wd-attached",
                "capabilities": {"bits": 63},
                "connection_id": "fixture-connection", "attached": false
            })),
        ]));
        let backend = backend_with_local_opener(client.clone());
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
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[1].method, WorkspaceRequestMethod::Delete);
        assert!(
            requests
                .iter()
                .all(|request| !request.path.contains("workdir-session/operations"))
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
            "connection_id": "fixture-connection", "attached": true
        }))]));
        let backend = backend_with_local_opener(client.clone());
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
            session.attachment_connection_id(),
            Some("fixture-connection")
        );
        assert_eq!(
            session.capabilities(),
            WorkdirSessionCapabilities::READ_ONLY
        );
        let error = session
            .checkout_execute(workdir::CheckoutRequest {
                target: workdir::WorkdirPath::root(),
                validator: vec![1],
                operation: workdir::CheckoutOperation::Create {
                    path: workdir::WorkdirPath::new("new.txt").unwrap(),
                    content: b"denied".to_vec(),
                },
            })
            .await
            .unwrap_err();
        assert!(matches!(
            error.classification_source(),
            WorkdirError::Unsupported(workdir::WorkdirSessionCapability::Write)
        ));
        assert!(error.operation_ref().is_some());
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
            "connection_id": "fixture-connection", "attached": true
        }))]));
        let reopen_calls = Arc::new(AtomicUsize::new(0));
        let reopen_calls_for_hook = reopen_calls.clone();
        let after_attach: AfterWorkdirAttach = Arc::new(move || {
            reopen_calls_for_hook.fetch_add(1, Ordering::SeqCst);
        });
        let tool = WorkspaceHttpWorkdirTool {
            backend: backend_with_local_opener(client)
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
                local_session("wd", WorkdirSessionCapabilities::ALL),
            )
            .unwrap();
        let cleanup = Arc::new(AtomicUsize::new(0));
        let observed = cleanup.clone();
        let backend = backend_with_local_opener(client.clone())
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
                        discard_partial: false,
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
