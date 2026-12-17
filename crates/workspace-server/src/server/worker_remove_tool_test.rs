//! Connect actual Backend responses to the installed production management Tools.
//! Only the already-authorized WorkspaceClient seam is substituted here; the
//! caller test generates the response through the real retention/embedded path.
use std::sync::Arc;

use agen::tool::{ToolError, ToolExecutionContext, ToolOutput};
use worker::{WorkspaceClient, WorkspaceClientError, WorkspaceRequest, WorkspaceResponse};

#[derive(Debug)]
struct ResponseClient(WorkspaceResponse);
impl WorkspaceClient for ResponseClient {
    fn workspace_id(&self) -> Option<&str> {
        Some("remove-tool-fixture")
    }
    fn kind(&self) -> &str {
        "remove-tool-fixture"
    }
    fn is_available(&self) -> bool {
        true
    }
    fn authorize_operation(
        &self,
        _: &str,
        _: &server_api::authorization::PermissionResource,
    ) -> Result<(), WorkspaceClientError> {
        Ok(())
    }
    fn execute(&self, _: WorkspaceRequest) -> Result<WorkspaceResponse, WorkspaceClientError> {
        panic!("unexpected generic request")
    }
    fn execute_server_operation(
        &self,
        operation: worker::WorkspaceServerOperation,
    ) -> Result<WorkspaceResponse, WorkspaceClientError> {
        assert!(matches!(
            operation,
            worker::WorkspaceServerOperation::WorkerControlWorkdirEvidence(_)
        ));
        Ok(self.0.clone())
    }
    fn execute_worker_remove(
        &self,
        _: &str,
        _: &str,
        _: &str,
    ) -> Result<WorkspaceResponse, WorkspaceClientError> {
        Ok(self.0.clone())
    }
}

#[derive(Clone)]
struct UnusedModel;
#[async_trait::async_trait]
impl agen::llm_client::LlmClient for UnusedModel {
    fn clone_boxed(&self) -> Box<dyn agen::llm_client::LlmClient> {
        Box::new(self.clone())
    }
    async fn stream(
        &self,
        _: agen::llm_client::Request,
    ) -> Result<agen::llm_client::ResponseStream, agen::llm_client::ClientError> {
        panic!("must not call a model")
    }
}

pub(super) async fn consume(response: WorkspaceResponse) -> Result<ToolOutput, ToolError> {
    consume_for(response, "fixture-runtime", "fixture-target").await
}

pub(super) async fn consume_for(
    response: WorkspaceResponse,
    runtime_id: &str,
    worker_id: &str,
) -> Result<ToolOutput, ToolError> {
    let input = serde_json::json!({"target":{"kind":"runtime_worker","runtime_id":runtime_id,"worker_id":worker_id},"reason":"test retention response"});
    consume_tool(response, "WorkerRemove", input).await
}

pub(super) async fn consume_tool(
    response: WorkspaceResponse,
    tool: &str,
    input: serde_json::Value,
) -> Result<ToolOutput, ToolError> {
    let root = tempfile::tempdir().unwrap();
    let client: Arc<dyn WorkspaceClient> = Arc::new(ResponseClient(response));
    let manifest = worker::WorkerManifest::from_toml("[worker]\nname='remove-reader'\n[model]\nscheme='anthropic'\nmodel_id='unused'\n[engine]\n[scope]\nallow=[]\n[feature.subjektiv.profile]\nenabled=false").unwrap();
    let engine =
        agen::Engine::<_, agen::state::Mutable, worker::SessionHistoryMetadata>::new_annotated(
            UnusedModel,
        );
    let mut host = worker::Worker::new(
        manifest,
        engine,
        session_store::FsStore::new(root.path()).unwrap(),
        worker::WorkerWorkspaceContext::with_client(
            Some(worker::WorkspaceId::new("remove-tool-fixture").unwrap()),
            client.clone(),
        ),
        worker::WorkerFilesystemAuthority::None,
        manifest::Scope::empty(),
    )
    .await
    .unwrap();
    let report = host.install_features(worker::feature::FeatureRegistryBuilder::new().with_module(
        worker::feature::builtin::manage_worker::manage_worker_feature(client, None, true),
    ));
    assert!(!report.has_errors());
    let tools = host.engine().tool_server_handle();
    tools.flush_pending();
    tools
        .get_tool(tool)
        .unwrap()
        .1
        .execute(&input.to_string(), ToolExecutionContext::direct())
        .await
}

// The HTTP receiver is substituted, not the response producer or generated
// client/forwarder. Exercise the same contract adapter used by the real route.
pub(super) async fn remote(
    response: WorkspaceResponse,
) -> Result<WorkspaceResponse, worker_runtime::worker_source::RuntimeWorkerMutationForwardError> {
    use axum::{body::Body, response::Response, routing::post};
    let response = if response.is_success() {
        response
    } else {
        let error = super::worker_remove_api_error(&response);
        let projected = api_macros::HttpError::custom_response(&error).unwrap();
        WorkspaceResponse {
            status: projected.status,
            content_type: Some(projected.content_type.into()),
            body: String::from_utf8(projected.body.to_vec()).unwrap(),
        }
    };
    let router = axum::Router::new().route(
        "/api/w/remove-tool-fixture/workers/remove",
        post(move || {
            let response = response.clone();
            async move {
                Response::builder()
                    .status(response.status)
                    .header(
                        "content-type",
                        response
                            .content_type
                            .unwrap_or_else(|| "application/json".into()),
                    )
                    .body(Body::from(response.body))
                    .unwrap()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let result = tokio::task::spawn_blocking(move || {
        let identity =
            worker_runtime::auth::RuntimeIdentityMaterial::generate("fixture-runtime").unwrap();
        let client = worker_runtime::workspace_request::RuntimeWorkspaceRequestClient::new(
            "remove-tool-fixture",
            format!("http://{address}"),
            "fixture-runtime",
        )
        .with_runtime_request_source(&identity, "fixture-server");
        let forwarder = worker_runtime::worker_source::RuntimeWorkerMutationForwarder::remote(
            &identity,
            worker_runtime::RuntimeWorkspaceScope::new("remove-tool-fixture", "fixture-server"),
            "fixture-source",
            client,
        );
        forwarder.execute_worker_remove(
            "fixture-runtime",
            "fixture-target",
            "test retention response",
        )
    })
    .await
    .unwrap();
    server.abort();
    result
}

pub(super) async fn assert_rejection(response: WorkspaceResponse, reason: &str) {
    let ToolError::ExecutionFailure(output) = consume(response).await.unwrap_err() else {
        panic!("typed Tool failure required")
    };
    let report: serde_json::Value =
        serde_json::from_str(output.content.as_deref().unwrap()).unwrap();
    assert_eq!(report["failure"]["reason"], reason, "{report}");
    assert_eq!(report["boundary"], "execution");
    assert!(
        output.summary.contains("before retention execution"),
        "{output:?}"
    );
    assert!(!format!("{output:?}").contains("private-canary"));
}

#[tokio::test]
async fn remote_preserves_accepted_waiting_held_and_completed_results() {
    for (state, cause) in [("waiting", "job_pending"), ("held", "job_failed")] {
        let body=serde_json::json!({"removed":false,"runtime_id":"fixture-runtime","worker_id":"fixture-target","operation_id":"saved-removal","state":state,"phase":"input_handoff","cause":cause}).to_string();
        let response = remote(WorkspaceResponse {
            status: 202,
            content_type: Some("application/json".into()),
            body,
        })
        .await
        .unwrap();
        assert_eq!(response.status, 202);
        let output = consume(response).await.unwrap();
        assert!(output.summary.contains(state));
        assert!(output.summary.contains("not removed"));
    }
    let response = remote(WorkspaceResponse {
        status: 200,
        content_type: Some("application/json".into()),
        body: r#"{"removed":true,"runtime_id":"fixture-runtime","worker_id":"fixture-target"}"#
            .into(),
    })
    .await
    .unwrap();
    assert_eq!(response.status, 200);
    consume(response).await.unwrap();
}

#[test]
fn late_blockers_do_not_claim_pre_execution_refusal() {
    use super::*;
    let response =
        worker_retention_error_response(crate::retention::WorkerRetentionError::Blocked(vec![
            crate::retention::WorkerRemovalBlocker::Hold,
        ]));
    assert!(!response.body.contains("before retention execution"));
    assert!(response.body.contains("removal_blocked"));
}
