//! Runtime transport/operation tests substitute only the Workspace endpoint. Registered Tool
//! cases retain the production adapter, Tool projection, and real Session append/reopen/prune.
use super::*;
use agen::tool::{ToolError, ToolExecutionContext};
use serde_json::json;
use std::sync::Mutex;
use workdir::http::WorkdirSessionOperationResult;
use worker::WorkspaceResponse;

#[path = "audit_tool_tests.rs"]
mod audit_tool_tests;
#[path = "checked_host_tests.rs"]
mod checked_host_tests;
#[path = "filesystem_capacity_tests.rs"]
mod filesystem_capacity_tests;
#[path = "http_failure_tests.rs"]
mod http_failure_tests;
#[path = "managed_source_tests.rs"]
mod managed_source_tests;
#[path = "opener_tests.rs"]
mod opener_tests;
#[path = "operation_tests.rs"]
mod operation_tests;

// Direct construction deliberately isolates dispatch tests from inventory/opening tests.
// The fixture connection must still be carried on every production operation request.
impl WorkspaceAttachedWorkdirSession {
    fn handle(client: Arc<dyn WorkspaceClient>, alias: &str) -> WorkdirSessionHandle {
        let capabilities = WorkdirSessionCapabilities::ALL;
        Self::opened(
            client,
            alias.into(),
            "fixture-workdir".into(),
            capabilities,
            WorkspaceAttachmentSource {
                connection_id: "fixture-connection".into(),
                environment: workdir::WorkdirSessionEnvironment::root(capabilities),
            },
        )
    }
}

#[derive(Debug)]
struct RecordingWorkspaceClient {
    requests: Mutex<Vec<WorkspaceRequest>>,
    responses: Mutex<Vec<WorkspaceResponse>>,
}
impl RecordingWorkspaceClient {
    fn new(responses: Vec<WorkspaceResponse>) -> Self {
        Self {
            requests: Mutex::default(),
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
        self.requests.lock().unwrap().push(request);
        self.responses
            .lock()
            .unwrap()
            .pop()
            .ok_or_else(|| WorkspaceClientError::Request("missing response".into()))
    }
}
fn response(body: serde_json::Value) -> WorkspaceResponse {
    WorkspaceResponse {
        content_type: None,
        status: 200,
        body: body.to_string(),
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
            host_authorization: None,
            operation_ref: None,
            failure_reason: None,
            denial_reason: None,
            code,
            message: message.into(),
        })
        .unwrap(),
    }
}

#[path = "../../../../tests/support/tool_result.rs"]
mod tool_result;
use tool_result::reopen_result;
