//! Registered Spawn Tool → request-signed Runtime-owned client → real Backend/SQLite.
//! Only the downstream Runtime is a loopback fixture. Fault cases corrupt the real
//! response after the production adapter, not the Backend producer or authorization.
//! The self dev-dependency enables existing offline test-support in ordinary Cargo tests.

#[path = "worker_spawn_rejection/fixture.rs"]
mod fixture;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use agen::tool::{Tool, ToolError, ToolExecutionContext, ToolOutput};
use serde_json::{Value, json};
use worker::{
    WorkspaceClient, WorkspaceClientError, WorkspaceRequest, WorkspaceResponse,
    WorkspaceServerOperation,
};
use worker_runtime::worker_source::RuntimeOwnedWorkspaceClient;

#[derive(Clone, Copy, Debug)]
enum Fault {
    None,
    Status,
    Media,
    Version,
    Malformed,
    Oversize,
    Lost,
    Legacy,
    Prose,
}

#[derive(Debug)]
struct ObservedClient {
    inner: RuntimeOwnedWorkspaceClient,
    fault: Fault,
    received: Arc<Mutex<Vec<WorkspaceResponse>>>,
}

impl WorkspaceClient for ObservedClient {
    fn workspace_id(&self) -> Option<&str> {
        self.inner.workspace_id()
    }
    fn kind(&self) -> &str {
        self.inner.kind()
    }
    fn is_available(&self) -> bool {
        self.inner.is_available()
    }
    fn execute(
        &self,
        request: WorkspaceRequest,
    ) -> Result<WorkspaceResponse, WorkspaceClientError> {
        self.inner.execute(request)
    }
    fn execute_with_timeout(
        &self,
        request: WorkspaceRequest,
        timeout: Duration,
    ) -> Result<WorkspaceResponse, WorkspaceClientError> {
        self.inner.execute_with_timeout(request, timeout)
    }
    fn execute_server_operation(
        &self,
        operation: WorkspaceServerOperation,
    ) -> Result<WorkspaceResponse, WorkspaceClientError> {
        assert!(matches!(
            &operation,
            WorkspaceServerOperation::WorkerControlSpawn(_)
        ));
        let mut response = self.inner.execute_server_operation(operation)?;
        self.received.lock().unwrap().push(response.clone());
        match self.fault {
            Fault::None => {}
            Fault::Status => response.status = 503,
            Fault::Media => response.content_type = Some("application/json".into()),
            Fault::Version => {
                let mut body: Value = serde_json::from_str(&response.body).unwrap();
                body["yoi_failure"]["details_version"] = 999.into();
                response.body = body.to_string();
            }
            Fault::Malformed => response.body = "private-response-canary /private/path".into(),
            Fault::Oversize => response.body = "private-response-canary".repeat(65536),
            Fault::Lost => {
                return Err(WorkspaceClientError::Request(
                    "private-response-canary response lost after real Backend rejection".into(),
                ));
            }
            Fault::Legacy => {
                response.content_type = Some("application/json".into());
                response.body = json!({"error":"Bad Request", "message":"unknown Workdir in this Workspace private-response-canary"}).to_string();
            }
            Fault::Prose => {
                let mut body: Value = serde_json::from_str(&response.body).unwrap();
                body["detail"] = "private-response-canary /private/path".into();
                body["yoi_failure"]["explanation"] = body["detail"].clone();
                response.body = body.to_string();
            }
        }
        Ok(response)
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
        panic!("connection test must not call a model")
    }
}

async fn installed_spawn(
    root: &std::path::Path,
    client: Arc<dyn WorkspaceClient>,
) -> Arc<dyn Tool> {
    let manifest = worker::WorkerManifest::from_toml("[worker]\nname='spawn-rejection-reader'\n[model]\nscheme='anthropic'\nmodel_id='unused'\n[engine]\n[scope]\nallow=[]\n[feature.subjektiv.profile]\nenabled=false").unwrap();
    let engine =
        agen::Engine::<_, agen::state::Mutable, worker::SessionHistoryMetadata>::new_annotated(
            UnusedModel,
        );
    let mut host = worker::Worker::new(
        manifest,
        engine,
        session_store::FsStore::new(root).unwrap(),
        worker::WorkerWorkspaceContext::with_client(
            Some(worker::WorkspaceId::new(fixture::WORKSPACE).unwrap()),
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
    tools.get_tool("WorkerSpawn").unwrap().1
}

async fn failure(tool: &dyn Tool, input: &Value) -> (ToolOutput, Value) {
    let error = tokio::time::timeout(
        Duration::from_secs(15),
        tool.execute(&input.to_string(), ToolExecutionContext::direct()),
    )
    .await
    .expect("bounded Tool completion")
    .unwrap_err();
    let ToolError::ExecutionFailure(output) = error else {
        panic!("typed Tool failure required: {error:?}")
    };
    let report: Value = serde_json::from_str(output.content.as_deref().unwrap()).unwrap();
    assert!(!format!("{output:?}").contains("private-response-canary"));
    assert!(!format!("{output:?}").contains("never-registered-workdir-canary"));
    (output, report)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_workdir_preserves_real_rejection_before_reservation_and_dispatch() {
    let fixture = fixture::Fixture::new().await;
    let before = fixture.counts();
    assert!(
        before.0 > 0,
        "offline controller reservation must be counted, including created state"
    );
    fixture.arm_tripwires();
    fixture.require_request_authentication().await;
    assert_eq!(fixture.counts(), before);
    for (index, fault) in [
        Fault::None,
        Fault::Prose,
        Fault::Status,
        Fault::Media,
        Fault::Version,
        Fault::Malformed,
        Fault::Oversize,
        Fault::Lost,
        Fault::Legacy,
    ]
    .into_iter()
    .enumerate()
    {
        let received = Arc::new(Mutex::new(Vec::new()));
        let client = Arc::new(ObservedClient {
            inner: fixture.client(),
            fault,
            received: received.clone(),
        });
        let tool = installed_spawn(
            &fixture.root.path().join(format!("consumer-{index}")),
            client,
        )
        .await;
        let input = fixture.input();
        let (output, report) = failure(tool.as_ref(), &input).await;
        let received = received.lock().unwrap();
        assert_eq!(received.len(), 1, "{fault:?}: no automatic retry");
        let actual = &received[0];
        assert_eq!(
            actual.status, 400,
            "{fault:?}: real Backend rejection: {actual:?}"
        );
        assert_eq!(
            actual.content_type.as_deref(),
            Some("application/problem+json")
        );
        let body: Value = serde_json::from_str(&actual.body).unwrap();
        assert_eq!(body["yoi_failure"]["reason"], "spawn_workdir_missing");
        assert_eq!(report["failure"]["domain"], "runtime_control");
        match fault {
            Fault::None | Fault::Prose => {
                assert_eq!(report["boundary"], "execution");
                assert_eq!(report["failure"]["category"], "invalid_input");
                assert_eq!(report["failure"]["reason"], "spawn_workdir_missing");
                assert_eq!(report["result"]["status"], 400);
                assert!(
                    output
                        .summary
                        .contains("before Worker/attachment reservation")
                );
            }
            _ => {
                assert_eq!(report["boundary"], "observation", "{fault:?}");
                assert_eq!(
                    report["failure"]["reason"], "result_unavailable",
                    "{fault:?}"
                );
            }
        }
        assert_eq!(
            fixture.counts(),
            before,
            "{fault:?}: all reservation states"
        );
        assert_eq!(
            fixture.dispatches(),
            0,
            "{fault:?}: downstream create must not be reached"
        );
        eprintln!(
            "{fault:?}: real status={} -> boundary={} reason={}; reservations={before:?}; dispatch=0",
            actual.status, report["boundary"], report["failure"]["reason"]
        );
    }
    fixture.verify_tripwires();
}
