//! Engine registration/ToolServer dispatch -> routed session -> RemoteWorkdirSession ->
//! signed loopback HTTP -> production auth/open/operation handlers -> provider ->
//! final model ToolResult -> real Session reopen.
//!
//! Selected WorkdirSession results and the model's event stream are deterministic fixtures;
//! HTTP responses, Engine dispatch/history, codecs, Tool projection and storage remain real.
//! The private session registry is preseeded (no materializer/Worker startup claim), then
//! even RemoteWorkdirSession's opening uses the production cached-open handler. Faults are
//! injected at provider read/write; a scripted Engine run captures its next model request.
//! Actual checkout-lock contention/poisoning is covered separately by workdir's local tests.
use super::*;
use agen::llm_client::event::{Event, ResponseStatus, StatusEvent};
use agen::llm_client::{ClientError, LlmClient, Request as LlmRequest, ResponseStream};
use agen::tool_server::{ToolServerError, ToolServerHandle};
use agen::{
    Item, ToolResultDisposition,
    tool::{ToolExecutionContext, ToolResult},
};
use serde_json::{Value, json};
use std::collections::{HashSet, VecDeque};
use std::io::{self, Write};
use std::time::Duration;
use workdir::diagnostic::OperationRef;
use workdir::http::{
    RemoteWorkdirSession, WorkdirHttpAuthorization, WorkdirHttpAuthorizationFuture,
};
use workdir::*;

#[path = "../../../../../tests/support/tool_result.rs"]
mod tool_result;
use tool_result::reopen_result;

const SECRET: &str = "raw-provider-marker /private/host-marker proof=secret-proof-marker token=secret-token-marker command=secret-command-marker contents=secret-file-marker";
const SECRET_MARKERS: &[&str] = &[
    "raw-provider-marker",
    "/private/host-marker",
    "secret-proof-marker",
    "secret-token-marker",
    "secret-command-marker",
    "secret-file-marker",
];

#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);
impl Write for Logs {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
impl Logs {
    fn subscriber(&self) -> impl tracing::Subscriber + Send + Sync + 'static {
        let writer = self.clone();
        tracing_subscriber::fmt()
            .json()
            .without_time()
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(move || writer.clone())
            .finish()
    }
    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
    fn fields(&self) -> Vec<Value> {
        self.text()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap()["fields"].clone())
            .collect()
    }
}
fn assert_safe(text: &str) {
    for secret in SECRET_MARKERS {
        assert!(!text.contains(secret), "private provider detail escaped");
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fault {
    Busy,
    Closed,
    Unknown,
    Denied,
    OutcomeUnknown,
    Success,
    Missing,
}
#[derive(Clone, Debug)]
struct Observation {
    operation: &'static str,
    reference: OperationRef,
    fault: Fault,
    call_id: Option<String>,
}

#[derive(Debug)]
struct Provider {
    local: WorkdirSessionHandle,
    observations: Mutex<Vec<Observation>>,
    simultaneous_reads: tokio::sync::Barrier,
}
impl Provider {
    fn observe(&self, operation: &'static str, fault: Fault) {
        // Assertion is INSIDE the provider task, after real HTTP parsing and the spawn boundary.
        let reference = workdir::diagnostic::current()
            .expect("HTTP provider task must retain request reference");
        assert_eq!(
            workdir::diagnostic::correlation(),
            None,
            "Tool root is local, not HTTP authority"
        );
        self.observations.lock().unwrap().push(Observation {
            operation,
            reference,
            fault,
            call_id: None,
        });
    }
    fn fault(path: &WorkdirPath) -> Fault {
        match path.as_str() {
            "busy.txt" | "concurrent-busy.txt" => Fault::Busy,
            "closed.txt" => Fault::Closed,
            "unknown.txt" => Fault::Unknown,
            "denied.txt" => Fault::Denied,
            "outcome.txt" => Fault::OutcomeUnknown,
            _ => Fault::Success,
        }
    }
    fn error(fault: Fault) -> WorkdirError {
        match fault {
            Fault::Busy => WorkdirError::Unavailable(SECRET.into())
                .with_failure_reason(WorkdirFailureReason::ProviderBusy),
            Fault::Closed => WorkdirError::SessionClosed,
            Fault::Unknown => WorkdirError::Unavailable(SECRET.into()),
            Fault::Denied => {
                WorkdirError::denied(WorkdirDenialReason::OsPermissionDenied, SECRET.to_string())
            }
            Fault::OutcomeUnknown => WorkdirError::OutcomeUnknown(SECRET.into()),
            _ => panic!("not an injected error"),
        }
    }
}
#[async_trait::async_trait]
impl WorkdirSession for Provider {
    fn workdir(&self) -> &Workdir {
        self.local.workdir()
    }
    fn capabilities(&self) -> WorkdirSessionCapabilities {
        self.local.capabilities()
    }
    async fn stat(&self, request: StatRequest) -> Result<StatResult, WorkdirError> {
        self.observe("stat", Fault::Missing);
        self.local.stat(request).await
    }
    async fn read(&self, request: ReadRequest) -> Result<ReadResult, WorkdirError> {
        let fault = Self::fault(&request.path);
        let reference = workdir::diagnostic::current().expect("request operation scope");
        self.observe("read", fault);
        if request.path.as_str().starts_with("concurrent-") {
            self.simultaneous_reads.wait().await;
            // Check task-local isolation again after the two HTTP provider tasks interleave.
            assert_eq!(workdir::diagnostic::current(), Some(reference));
        }
        if fault == Fault::Success {
            self.local.read(request).await
        } else {
            Err(Self::error(fault))
        }
    }
    async fn write(&self, request: WriteRequest) -> Result<WriteResult, WorkdirError> {
        let fault = Self::fault(&request.path);
        self.observe("write", fault);
        if fault == Fault::Success {
            self.local.write(request).await
        } else {
            Err(Self::error(fault))
        }
    }
    async fn edit(&self, request: EditRequest) -> Result<EditResult, WorkdirError> {
        self.local.edit(request).await
    }
    async fn list(&self, request: ListRequest) -> Result<ListResult, WorkdirError> {
        self.local.list(request).await
    }
    async fn glob(&self, request: GlobRequest) -> Result<GlobResult, WorkdirError> {
        self.local.glob(request).await
    }
    async fn grep(&self, request: GrepRequest) -> Result<GrepResult, WorkdirError> {
        self.local.grep(request).await
    }
    async fn authorize_scope_path(
        &self,
        request: WorkdirScopeAuthorizationRequest,
    ) -> Result<(), WorkdirError> {
        self.local.authorize_scope_path(request).await
    }
    async fn start_command(&self, request: CommandRequest) -> Result<CommandHandle, WorkdirError> {
        let reference = workdir::diagnostic::current().unwrap();
        self.observe("command_start", Fault::Busy);
        self.observations
            .lock()
            .unwrap()
            .iter_mut()
            .find(|event| event.reference == reference)
            .unwrap()
            .call_id = request.tool_call_id;
        self.simultaneous_reads.wait().await;
        assert_eq!(workdir::diagnostic::current(), Some(reference));
        Err(Self::error(Fault::Busy))
    }
    async fn command_status(&self, handle: CommandHandle) -> Result<CommandStatus, WorkdirError> {
        self.local.command_status(handle).await
    }
    async fn command_output(
        &self,
        request: CommandOutputRequest,
    ) -> Result<CommandOutput, WorkdirError> {
        self.local.command_output(request).await
    }
    async fn cancel_command(&self, handle: CommandHandle) -> Result<(), WorkdirError> {
        self.local.cancel_command(handle).await
    }
    async fn close(&self) -> Result<(), WorkdirError> {
        self.local.close().await
    }
}

struct Authorization {
    identity: RuntimeIdentityMaterial,
    trust: WorkspaceIssuerTrustRecord,
    requests: Mutex<Vec<(&'static str, OperationRef)>>,
    secrets: Mutex<Vec<String>>,
}
impl std::fmt::Debug for Authorization {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DiagnosticTestAuthorization")
    }
}
impl WorkdirHttpAuthorization for Authorization {
    fn bearer_token(
        &self,
        method: String,
        path: String,
        body: Vec<u8>,
    ) -> WorkdirHttpAuthorizationFuture {
        if path.ends_with("/operations") {
            let request: WorkdirSessionOperationRequest = serde_json::from_slice(&body).unwrap();
            let reference = request
                .operation_ref
                .expect("real router must send its per-operation reference");
            self.requests.lock().unwrap().push((
                workdir::failure::WorkdirFailureOperation::from(&request.operation).as_str(),
                reference,
            ));
        }
        let claims = signed_claims(&self.trust, &method, &path, &body);
        let token =
            issue_workspace_capability_token(&self.identity.signing_key().unwrap(), &claims)
                .unwrap();
        self.secrets
            .lock()
            .unwrap()
            .extend([token.clone(), claims.jti]);
        Box::pin(async move { Ok(token) })
    }
}
#[derive(Clone)]
struct Model {
    events: Arc<Mutex<VecDeque<Vec<Event>>>>,
    requests: Arc<Mutex<Vec<LlmRequest>>>,
}
impl Model {
    fn scripted() -> Self {
        let completed = || {
            Event::Status(StatusEvent {
                status: ResponseStatus::Completed,
            })
        };
        Self {
            events: Arc::new(Mutex::new(VecDeque::from([
                vec![
                    Event::tool_use_start(0, "model-busy-read", "Read"),
                    Event::tool_input_delta(0, r#"{"file_path":"busy.txt","limit":10}"#),
                    Event::tool_use_stop(0),
                    completed(),
                ],
                vec![completed()],
            ]))),
            requests: Default::default(),
        }
    }
}
#[async_trait::async_trait]
impl LlmClient for Model {
    fn clone_boxed(&self) -> Box<dyn LlmClient> {
        Box::new(self.clone())
    }
    async fn stream(&self, request: LlmRequest) -> Result<ResponseStream, ClientError> {
        self.requests.lock().unwrap().push(request);
        let events = self
            .events
            .lock()
            .unwrap()
            .pop_front()
            .expect("no unexpected model retry");
        Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok))))
    }
}
struct Harness {
    server: tokio::task::JoinHandle<()>,
    _root: tempfile::TempDir,
    remote: WorkdirSessionHandle,
    provider: Arc<Provider>,
    authorization: Arc<Authorization>,
    engine: Option<agen::Engine<Model>>,
    model: Model,
    dispatch: ToolServerHandle,
}
impl Drop for Harness {
    fn drop(&mut self) {
        self.server.abort();
    }
}
impl Harness {
    async fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        for name in ["success.txt", "concurrent-success.txt"] {
            std::fs::write(root.path().join(name), "representative public file\n").unwrap();
        }
        std::fs::create_dir(root.path().join("cwd")).unwrap();
        let local: WorkdirSessionHandle = Arc::new(LocalWorkdirSession::materialized_bound(
            Workdir::new("diagnostic-workdir"),
            root.path().into(),
            root.path().into(),
            SharedScope::new(Scope::writable(root.path()).unwrap()),
            WorkdirSessionCapabilities::ALL,
        ));
        let provider = Arc::new(Provider {
            local,
            observations: Default::default(),
            simultaneous_reads: tokio::sync::Barrier::new(2),
        });
        let identity = RuntimeIdentityMaterial::generate("diagnostic-http-key").unwrap();
        let trust = workspace_trust(&identity);
        let state = RuntimeHttpState {
            runtime: Runtime::new_memory(),
            local_token: None,
            workspace_auth: Some(Arc::new(workspace_test_auth(vec![trust.clone()]))),
            closed_workdir_sessions: Default::default(),
            workdir_sessions: Arc::new(Mutex::new(HashMap::from([(
                "diagnostic-session".into(),
                RuntimeHttpWorkdirSession {
                    owner: RuntimeWorkspaceScope::new("workspace-a", "https://backend.test"),
                    session: provider.clone(),
                    owner_worker_id: None,
                    prepared_binding: None,
                    source_policy: None,
                    operations: Default::default(),
                    close_attempt: None,
                },
            )]))),
            ssh_keyscan_program: Arc::new(PathBuf::from("ssh-keyscan")),
        };
        let app = Router::new()
            .route(
                "/v1/working-directories/{id}/sessions",
                post(open_workdir_session),
            )
            .route(
                "/v1/workdir-sessions/{session_id}/operations",
                post(run_workdir_session_operation),
            )
            .route(
                "/v1/workdir-sessions/{session_id}",
                delete(close_workdir_session),
            )
            .with_state(state.clone())
            .layer(middleware::from_fn_with_state(state, require_runtime_auth));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base: url::Url = format!("http://{}", listener.local_addr().unwrap())
            .parse()
            .unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            RUNTIME_WORKSPACE_SCOPE_HEADER,
            "workspace-a".parse().unwrap(),
        );
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .default_headers(headers)
            .build()
            .unwrap();
        let authorization = Arc::new(Authorization {
            identity,
            trust,
            requests: Default::default(),
            secrets: Default::default(),
        });
        let remote: WorkdirSessionHandle = Arc::new(
            RemoteWorkdirSession::open_with_authorization(
                client,
                base,
                authorization.clone(),
                Workdir::new("diagnostic-workdir").id().clone(),
                OpenWorkdirSessionRequest {
                    session_id: WorkdirSessionId::new("diagnostic-session").unwrap(),
                    owner_worker_id: None,
                    prepared_binding: None,
                    source_policy: None,
                },
            )
            .await
            .unwrap(),
        );
        let tracker = tools::Tracker::new();
        let model = Model::scripted();
        let mut engine = agen::Engine::new(model.clone());
        engine.register_tools([
            tools::read_tool(remote.clone(), tracker.clone()),
            tools::write_tool(remote.clone(), tracker),
        ]);
        let dispatch = engine.tool_server_handle();
        dispatch.flush_pending();
        assert!(dispatch.get_tool("Read").is_some());
        assert!(dispatch.get_tool("Write").is_some());
        Self {
            server,
            _root: root,
            remote,
            provider,
            authorization,
            engine: Some(engine),
            model,
            dispatch,
        }
    }
    async fn read(&self, path: &str) -> ToolResult {
        let input = json!({"file_path":path, "limit":10}).to_string();
        let context = ToolExecutionContext::new(path, "diagnostic-consumer", 0);
        match self.dispatch.call_tool("Read", &input, context).await {
            Ok(output) => ToolResult::from_output(path, output),
            Err(ToolServerError::ExecutionResult(result)) => {
                assert_eq!(result.tool_use_id, path);
                *result
            }
            Err(error) => {
                panic!("Tool lookup/dispatch failed instead of a provider result: {error}")
            }
        }
    }
}

fn tool_root(result: &ToolResult) -> OperationRef {
    let reference = result
        .summary
        .rsplit_once("Workdir Tool correlation: ")
        .expect("root in model summary")
        .1
        .trim_end_matches('.');
    serde_json::from_value(json!(reference)).unwrap()
}
fn check_saved(result: &ToolResult) {
    let reopened = reopen_result(result.clone());
    let Item::ToolResult {
        summary,
        content,
        disposition,
        is_error,
        ..
    } = &reopened
    else {
        panic!("saved model ToolResult")
    };
    assert_eq!(summary, &result.summary);
    assert_eq!(content, &result.content);
    assert_eq!(disposition, &result.disposition);
    assert_eq!(*is_error, result.is_error);
    assert_safe(&serde_json::to_string(&reopened).unwrap());
    let mut pruned = vec![reopened];
    assert_eq!(agen::prune::project(&mut pruned, &[0]), 1);
    assert!(
        matches!(&pruned[0], Item::ToolResult { summary, content: None, .. } if summary == &result.summary)
    );
}
fn failure(
    result: &ToolResult,
    class: &str,
    reason: &str,
    stage: &str,
    logs: &Logs,
) -> OperationRef {
    assert!(result.is_error);
    assert_eq!(result.disposition, ToolResultDisposition::Error);
    let report: Value = serde_json::from_str(
        result
            .content
            .as_deref()
            .expect("model-visible typed report"),
    )
    .unwrap();
    assert_eq!(report["failure"]["domain"], "workdir");
    assert_eq!(report["failure"]["reason"], reason);
    assert_eq!(report["failure"]["details"]["classification"], class);
    let reference: OperationRef =
        serde_json::from_value(report["failure"]["details"]["operation_ref"].clone()).unwrap();
    assert_eq!(
        report["failure"]["context"]["operations"][0]["operation_ref"],
        reference.to_string()
    );
    assert_eq!(
        report["failure"]["context"]["operations"][0]["stage"],
        stage
    );
    let root = tool_root(result);
    assert_ne!(reference, root, "provider identity is not Tool root");
    assert_eq!(
        report["failure"]["context"]["correlation"],
        root.to_string()
    );
    let fields = logs.fields();
    let events: Vec<_> = fields
        .iter()
        .filter(|event| {
            event["event"] == "workdir_operation_failed"
                && event["operation_ref"] == reference.to_string()
        })
        .collect();
    assert_eq!(
        events.len(),
        1,
        "saved model reference resolves exactly one safe routed diagnostic"
    );
    assert_eq!(events[0]["classification"], class);
    assert!(
        events[0]["correlation"]
            .as_str()
            .unwrap()
            .contains(&root.to_string())
    );
    if matches!(
        reason,
        "provider_busy" | "session_closed" | "provider_unavailable"
    ) {
        let provider_events: Vec<_> = fields
            .iter()
            .filter(|event| {
                event["event"] == "workdir_provider_failure"
                    && event["operation_ref"] == reference.to_string()
            })
            .collect();
        assert_eq!(
            provider_events.len(),
            1,
            "same reference reaches Runtime operational log"
        );
        assert_eq!(provider_events[0]["failure_reason"], reason);
        assert_eq!(provider_events[0]["failure_stage"], stage);
    }
    check_saved(result);
    reference
}

// One bounded consumer test; current-thread keeps spawned HTTP tasks within this local
// tracing subscriber. No process-global subscriber, timing race, or retry loop is used.
#[tokio::test(flavor = "current_thread")]
async fn registered_tools_through_signed_runtime_http_retain_safe_diagnostics_in_reopened_session()
{
    let logs = Logs::default();
    let _guard = tracing::subscriber::set_default(logs.subscriber());
    tracing::callsite::rebuild_interest_cache();
    tokio::time::timeout(Duration::from_secs(20), async {
        let mut harness = Harness::new().await;
        let mut references = HashSet::new();
        let mut model_results = Vec::new();
        for (path, class, reason, stage) in [
            ("busy.txt", "unavailable", "provider_busy", "provider_lock"),
            ("closed.txt", "unavailable", "session_closed", "session"),
            ("unknown.txt", "unavailable", "provider_unavailable", "provider"),
            ("denied.txt", "denied", "os_permission_denied", "operation"),
            ("outcome.txt", "outcome_unknown", "outcome_unknown", "operation"),
        ] {
            let result = harness.read(path).await;
            let reference = failure(&result, class, reason, stage, &logs);
            assert!(references.insert(reference.to_string()));
            model_results.push(serde_json::to_string(&result).unwrap());
            if path == "unknown.txt" { assert!(result.summary.contains("lower-level cause is unknown")); }
            if path == "outcome.txt" { assert!(result.summary.contains("effects may have occurred")); }
        }
        let before = harness.provider.observations.lock().unwrap().len();
        let (failed, succeeded) = tokio::join!(harness.read("concurrent-busy.txt"), harness.read("concurrent-success.txt"));
        let failed_ref = failure(&failed, "unavailable", "provider_busy", "provider_lock", &logs);
        assert!(!succeeded.is_error);
        assert_eq!(succeeded.disposition, ToolResultDisposition::Success);
        assert!(succeeded.content.as_deref().unwrap().contains("representative public file"));
        check_saved(&succeeded);
        model_results.extend([serde_json::to_string(&failed).unwrap(), serde_json::to_string(&succeeded).unwrap()]);
        let observations = harness.provider.observations.lock().unwrap().clone();
        let concurrent = &observations[before..];
        assert_eq!(concurrent.len(), 2, "no hidden HTTP retry");
        let success_ref = concurrent.iter().find(|event| event.fault == Fault::Success).unwrap().reference;
        assert_eq!(concurrent.iter().find(|event| event.fault == Fault::Busy).unwrap().reference, failed_ref);
        assert_ne!(failed_ref, success_ref);
        assert_ne!(tool_root(&failed), tool_root(&succeeded));
        let fields = logs.fields();
        assert_eq!(fields.iter().filter(|event| event["event"] == "workdir_operation_completed" && event["operation_ref"] == success_ref.to_string()).count(), 1);
        assert!(fields.iter().any(|event| event["event"] == "workdir_operation_completed"
            && event["operation_ref"] == success_ref.to_string()
            && event["correlation"].as_str().is_some_and(|root| root.contains(&tool_root(&succeeded).to_string()))));
        assert!(!fields.iter().any(|event| event["event"] == "workdir_operation_failed" && event["operation_ref"] == success_ref.to_string()));

        // Registered Write performs stat then write: a single Tool root MUST NOT collapse
        // two HTTP operations. Its saved failure must identify write, not prior stat.
        let before = harness.provider.observations.lock().unwrap().len();
        let error = harness.dispatch.call_tool("Write", &json!({"file_path":"outcome.txt", "content":SECRET}).to_string(), ToolExecutionContext::new("write-unknown", "diagnostic-consumer", 0)).await.unwrap_err();
        let ToolServerError::ExecutionResult(result) = error else { panic!("typed provider failure must survive ToolServer dispatch") };
        let result = *result;
        assert_eq!(result.tool_use_id, "write-unknown");
        let write_ref = failure(&result, "outcome_unknown", "outcome_unknown", "operation", &logs);
        model_results.push(serde_json::to_string(&result).unwrap());
        let report: Value = serde_json::from_str(result.content.as_deref().unwrap()).unwrap();
        assert_eq!(report["failure"]["details"]["operation"], "write");
        assert_eq!(report["result"]["mutation"], "outcome_unknown");
        let observations = harness.provider.observations.lock().unwrap().clone();
        let write_ops = &observations[before..];
        assert_eq!(write_ops.len(), 2);
        assert_eq!((write_ops[0].operation, write_ops[1].operation), ("stat", "write"));
        assert_ne!(write_ops[0].reference, write_ops[1].reference);
        assert_eq!(write_ops[1].reference, write_ref);
        assert_ne!(tool_root(&result), write_ref);
        // Drive the public Engine loop with one scripted model ToolCall, then inspect
        // the NEXT real model request: this is the payload the LlmClient receives,
        // not a hand-assembled ToolResult or a direct factory invocation.
        let before_model = observations.len();
        let captured = Arc::new(Mutex::new(Vec::new()));
        let sink = captured.clone();
        let mut engine = harness.engine.take().unwrap();
        engine.on_history_append(move |item| {
            sink.lock().unwrap().push(item.clone());
            Ok(())
        });
        let mut history = agen::History::new();
        let run = engine.run(&mut history, "Read busy.txt exactly once and report its failure").await;
        assert!(matches!(run.result, agen::EngineRunExit::Finished));
        let saved = history.items().find(|item| matches!(item, Item::ToolResult { call_id, .. } if call_id == "model-busy-read")).unwrap().clone();
        assert!(captured.lock().unwrap().iter().any(|item| item == &saved));
        let Item::ToolResult { call_id, summary, content, disposition, is_error, attachments, .. } = &saved else { unreachable!() };
        let model_result = ToolResult {
            tool_use_id: call_id.to_string(), summary: summary.clone(), content: content.clone(),
            disposition: *disposition, is_error: *is_error, attachments: attachments.clone(),
        };
        let model_ref = failure(&model_result, "unavailable", "provider_busy", "provider_lock", &logs);
        model_results.push(serde_json::to_string(&model_result).unwrap());
        {
            let requests = harness.model.requests.lock().unwrap();
            assert_eq!(requests.len(), 2, "one ToolCall round followed by one final model request");
            assert!(requests[1].items.iter().any(|item| item == &saved));
            model_results.push(serde_json::to_string(&requests[1].items).unwrap());
        }
        let observations = harness.provider.observations.lock().unwrap().clone();
        assert_eq!(observations.len(), before_model + 1, "Engine must not retry busy");
        assert_eq!(observations[before_model].reference, model_ref);
        let requests = harness.authorization.requests.lock().unwrap().clone();
        assert_eq!(requests.len(), observations.len(), "one signed request per provider dispatch");
        for event in &observations {
            assert_eq!(requests.iter().filter(|(operation, reference)| *operation == event.operation && *reference == event.reference).count(), 1, "exact request reference must survive HTTP and provider spawn");
        }
        let all_refs: HashSet<_> = observations.iter().map(|event| event.reference.to_string()).collect();
        assert_eq!(all_refs.len(), observations.len(), "every actual sub-operation has its own reference");
        let log_text = logs.text();
        assert_safe(&log_text);
        for secret in harness.authorization.secrets.lock().unwrap().iter().chain(std::iter::once(&harness.authorization.identity.private_key)) {
            assert!(!log_text.contains(secret), "token, JTI or signing key leaked to diagnostics");
            assert!(model_results.iter().all(|result| !result.contains(secret)), "token, JTI or signing key leaked to model results");
        }
        // Emit only the already-checked public failure and its allowlisted matching
        // events, so a reviewer can actually resolve the saved reference in this run.
        let report: Value = serde_json::from_str(model_result.content.as_deref().unwrap()).unwrap();
        let matched: Vec<_> = logs.fields().into_iter().filter(|event| {
            event["operation_ref"] == model_ref.to_string()
                && matches!(event["event"].as_str(), Some("workdir_operation_failed" | "workdir_provider_failure"))
        }).collect();
        assert_eq!(matched.len(), 2);
        let evidence = json!({"model_summary": model_result.summary, "failure": report["failure"], "matched_diagnostics": matched});
        let evidence = serde_json::to_string(&evidence).unwrap();
        assert_safe(&evidence);
        println!("safe_diagnostic_evidence={evidence}");
        assert_eq!(workdir::diagnostic::current(), None);
        assert_eq!(workdir::diagnostic::correlation(), None);
    }).await.expect("bounded Tool -> HTTP -> model -> saved Session diagnostic consumer");
}

// Cwd routing introduces a retained command-start task before the signed HTTP
// boundary. Two independent scoped routes share one provider and interleave there.
#[tokio::test(flavor = "current_thread")]
async fn concurrent_cwd_bash_start_failures_keep_tool_and_operation_context_through_retained_spawn()
{
    let logs = Logs::default();
    let _guard = tracing::subscriber::set_default(logs.subscriber());
    tracing::callsite::rebuild_interest_cache();
    tokio::time::timeout(Duration::from_secs(20), async {
        let harness = Harness::new().await;
        let router = Arc::new(WorkdirSessionRouter::new());
        for alias in ["first", "second"] {
            router
                .attach_at_cwd(
                    WorkdirAttachmentAlias::new(alias).unwrap(),
                    harness.remote.clone(),
                    WorkdirPath::new("cwd").unwrap(),
                )
                .unwrap();
        }
        let mut engine = agen::Engine::new(harness.model.clone());
        engine.register_tools([tools::routed_bash_tool(
            router,
            tools::bash_output::BashOutputView::new(),
        )]);
        let dispatch = engine.tool_server_handle();
        dispatch.flush_pending();
        let call = |alias: &'static str| {
            let dispatch = dispatch.clone();
            async move {
                let input =
                    json!({"command": SECRET, "cwd":".", "timeout":1, "target_workdir":alias})
                        .to_string();
                let error = dispatch
                    .call_tool(
                        "Bash",
                        &input,
                        ToolExecutionContext::new(alias, "cwd-diagnostic-consumer", 0),
                    )
                    .await
                    .unwrap_err();
                let ToolServerError::ExecutionResult(result) = error else {
                    panic!("expected typed provider failure")
                };
                *result
            }
        };
        let (first, second) = tokio::join!(call("first"), call("second"));
        // A provider-unavailable start reply still cannot prove that no command
        // was accepted. Keep the existing outcome-unknown policy and typed cause.
        let first_ref = failure(
            &first,
            "outcome_unknown",
            "provider_busy",
            "provider_lock",
            &logs,
        );
        let second_ref = failure(
            &second,
            "outcome_unknown",
            "provider_busy",
            "provider_lock",
            &logs,
        );
        assert_ne!(first_ref, second_ref);
        assert_ne!(tool_root(&first), tool_root(&second));
        let observations = harness.provider.observations.lock().unwrap().clone();
        assert_eq!(
            observations.len(),
            6,
            "the existing three same-start-id observations per Bash call are unchanged"
        );
        assert_eq!(observations.iter().map(|event| event.reference.to_string()).collect::<HashSet<_>>().len(), observations.len());
        for reference in [first_ref, second_ref] {
            assert_eq!(
                observations
                    .iter()
                    .filter(
                        |event| event.operation == "command_start" && event.reference == reference
                    )
                    .count(),
                1
            );
            assert_eq!(
                harness
                    .authorization
                    .requests
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|(operation, candidate)| *operation == "command_start"
                        && *candidate == reference)
                    .count(),
                1
            );
        }
        let fields = logs.fields();
        for observation in &observations {
            let (root, generation) = match observation.call_id.as_deref() {
                Some("first") => (tool_root(&first), 0),
                Some("second") => (tool_root(&second), 1),
                _ => panic!("unexpected scoped caller"),
            };
            let events: Vec<_> = fields.iter().filter(|event| event["event"] == "workdir_operation_failed" && event["operation_ref"] == observation.reference.to_string()).collect();
            assert_eq!(events.len(), 1);
            assert_eq!(events[0]["generation"], generation);
            assert!(events[0]["correlation"].as_str().unwrap().contains(&root.to_string()));
        }
        for (result, reference, generation) in [(&first, first_ref, 0), (&second, second_ref, 1)] {
            assert!(
                fields
                    .iter()
                    .any(|event| event["event"] == "workdir_operation_failed"
                        && event["operation_ref"] == reference.to_string()
                        && event["operation"] == "command_start"
                        && event["generation"] == generation)
            );
            assert_safe(&serde_json::to_string(result).unwrap());
            let report: Value = serde_json::from_str(result.content.as_deref().unwrap()).unwrap();
            assert_eq!(report["result"]["mutation"], "outcome_unknown");
            println!("safe_scoped_start_evidence={}", json!({"operation_ref":reference,"tool_root":tool_root(result),"generation":generation,"classification":report["failure"]["details"]["classification"],"reason":report["failure"]["reason"]}));
        }
        let logs = logs.text();
        assert_safe(&logs);
        let model_results = [serde_json::to_string(&first).unwrap(), serde_json::to_string(&second).unwrap()];
        for secret in harness.authorization.secrets.lock().unwrap().iter().chain(std::iter::once(&harness.authorization.identity.private_key)) {
            assert!(!logs.contains(secret));
            assert!(model_results.iter().all(|result| !result.contains(secret)));
        }
        assert_eq!(workdir::diagnostic::current(), None);
        assert_eq!(workdir::diagnostic::correlation(), None);
    })
    .await
    .expect("bounded scoped Bash start diagnostic consumer");
}
