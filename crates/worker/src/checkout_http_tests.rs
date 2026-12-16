//! Real provider HTTP -> RemoteWorkdirSession -> router -> native WIP Client.
//! This deliberately does not exercise the production Backend grant network.
use super::*;
use axum::{
    Json as AxumJson, Router,
    body::Body,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, Uri},
    response::{IntoResponse, Response as AxumResponse},
    routing::{delete, post},
};
use std::time::Duration;
use tempfile::TempDir;
use workdir::http::{
    OpenWorkdirSessionRequest, OpenWorkdirSessionResponse, RemoteWorkdirSession, WorkdirSessionId,
    WorkdirSessionOperation, WorkdirSessionOperationRequest, WorkdirTransportError,
    WorkdirTransportErrorCode,
};
use workdir::{
    CheckoutOperation, CheckoutRequest, CheckoutSearchOperation, LocalWorkdirSession,
    WorkdirAttachmentAlias, WorkdirError, WorkdirPath, WorkdirSession, WorkdirSessionCapabilities,
    WorkdirSessionHandle, WorkdirSessionRouter, dispatch_workdir_session_operation,
};

const TOKEN: &str = "checkout-http-test-private-bearer";
const SESSION: &str = "http-test-session";

#[derive(Clone, Copy, Debug)]
enum WriteResponseFault {
    Malformed,
    LostBody,
}

#[derive(Clone, Copy)]
enum CommandResponseFault {
    LostTerminal,
    EmptyWaiting,
}

struct ProviderState {
    session: WorkdirSessionHandle,
    requests: Mutex<Vec<(String, String)>>,
    operations: Mutex<Vec<WorkdirSessionOperation>>,
    write_fault: Mutex<Option<WriteResponseFault>>,
    command_fault: Mutex<Option<CommandResponseFault>>,
    observe_refusal: Mutex<bool>,
}

impl ProviderState {
    fn authorize(&self, headers: &HeaderMap, method: &str, uri: &Uri) -> Result<(), AxumResponse> {
        self.requests
            .lock()
            .unwrap()
            .push((method.into(), uri.path().into()));
        let expected = format!("Bearer {TOKEN}");
        if headers.get("authorization").and_then(|h| h.to_str().ok()) != Some(expected.as_str()) {
            return Err((
                StatusCode::UNAUTHORIZED,
                AxumJson(WorkdirTransportError {
                    host_authorization: None,
                    operation_ref: None,
                    failure_reason: None,
                    denial_reason: None,
                    code: WorkdirTransportErrorCode::Denied,
                    message: "provider authorization denied".into(),
                }),
            )
                .into_response());
        }
        Ok(())
    }

    fn execute_calls(&self) -> usize {
        self.operations
            .lock()
            .unwrap()
            .iter()
            .filter(|op| matches!(op, WorkdirSessionOperation::CheckoutExecute(_)))
            .count()
    }

    fn write_calls(&self) -> usize {
        self.operations
            .lock()
            .unwrap()
            .iter()
            .filter(|op| {
                matches!(
                    op,
                    WorkdirSessionOperation::CheckoutExecute(CheckoutRequest {
                        operation: CheckoutOperation::Write { .. },
                        ..
                    })
                )
            })
            .count()
    }
}

fn provider_error(error: WorkdirError) -> AxumResponse {
    let error = WorkdirTransportError::from_workdir_error(&error);
    (
        StatusCode::from_u16(error.code.http_status()).unwrap(),
        AxumJson(error),
    )
        .into_response()
}

async fn open_session(
    State(state): State<Arc<ProviderState>>,
    Path(id): Path<String>,
    uri: Uri,
    headers: HeaderMap,
    AxumJson(request): AxumJson<OpenWorkdirSessionRequest>,
) -> AxumResponse {
    if let Err(response) = state.authorize(&headers, "POST", &uri) {
        return response;
    }
    if id != state.session.workdir().id().as_str() {
        return provider_error(WorkdirError::NotFound("unknown workdir".into()));
    }
    assert_eq!(request.session_id.as_str(), SESSION);
    AxumJson(OpenWorkdirSessionResponse {
        session_id: request.session_id,
        workdir_id: state.session.workdir().id().clone(),
        capabilities: state.session.capabilities(),
        environment: state.session.environment(),
    })
    .into_response()
}

async fn operate(
    State(state): State<Arc<ProviderState>>,
    Path(id): Path<String>,
    uri: Uri,
    headers: HeaderMap,
    AxumJson(request): AxumJson<WorkdirSessionOperationRequest>,
) -> AxumResponse {
    if let Err(response) = state.authorize(&headers, "POST", &uri) {
        return response;
    }
    if id != SESSION {
        return provider_error(WorkdirError::Unavailable("unknown session".into()));
    }
    let is_write = matches!(
        &request.operation,
        WorkdirSessionOperation::CheckoutExecute(CheckoutRequest {
            operation: CheckoutOperation::Write { .. },
            ..
        })
    );
    state
        .operations
        .lock()
        .unwrap()
        .push(request.operation.clone());
    if matches!(
        &request.operation,
        WorkdirSessionOperation::CheckoutObserve(_)
    ) && *state.observe_refusal.lock().unwrap()
    {
        return provider_error(WorkdirError::DenialContext {
            reason: workdir::WorkdirDenialReason::OsPermissionDenied,
            source: Box::new(WorkdirError::OutOfScope("/private/provider/path".into())),
        });
    }
    if let WorkdirSessionOperation::CommandOutput(output) = &request.operation {
        if matches!(
            *state.command_fault.lock().unwrap(),
            Some(CommandResponseFault::EmptyWaiting)
        ) {
            return AxumJson(workdir::http::WorkdirSessionOperationResult::CommandOutput(
                workdir::CommandOutput {
                    chunks: vec![],
                    next_cursor: output.cursor,
                    terminal: None,
                },
            ))
            .into_response();
        }
    }
    let result =
        dispatch_workdir_session_operation(state.session.as_ref(), request.operation).await;
    match result {
        // Inject only AFTER the real LocalWorkdirSession successfully committed.
        Ok(result) => {
            let fault = if is_write {
                state.write_fault.lock().unwrap().take()
            } else if matches!(&result, workdir::http::WorkdirSessionOperationResult::CommandOutput(output) if output.terminal.is_some())
            {
                let mut command_fault = state.command_fault.lock().unwrap();
                if matches!(*command_fault, Some(CommandResponseFault::LostTerminal)) {
                    command_fault.take();
                    Some(WriteResponseFault::LostBody)
                } else {
                    None
                }
            } else {
                None
            };
            match fault {
                Some(WriteResponseFault::Malformed) => (
                    StatusCode::OK,
                    [("content-type", "application/json")],
                    "{broken-response",
                )
                    .into_response(),
                Some(WriteResponseFault::LostBody) => {
                    let body = Body::from_stream(futures::stream::once(async {
                        Err::<Vec<u8>, _>(std::io::Error::other("response lost after commit"))
                    }));
                    AxumResponse::builder()
                        .status(StatusCode::OK)
                        .header("content-type", "application/json")
                        .body(body)
                        .unwrap()
                }
                None => AxumJson(result).into_response(),
            }
        }
        Err(error) => provider_error(error),
    }
}

async fn close_session(
    State(state): State<Arc<ProviderState>>,
    Path(id): Path<String>,
    uri: Uri,
    headers: HeaderMap,
) -> AxumResponse {
    if let Err(response) = state.authorize(&headers, "DELETE", &uri) {
        return response;
    }
    if id != SESSION {
        return provider_error(WorkdirError::Unavailable("unknown session".into()));
    }
    match state.session.close().await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => provider_error(error),
    }
}

struct HttpFixture {
    dir: TempDir,
    state: Arc<ProviderState>,
    base_url: reqwest::Url,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for HttpFixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl HttpFixture {
    async fn new(capabilities: WorkdirSessionCapabilities) -> Self {
        Self::at_cwd(capabilities, "").await
    }

    async fn at_cwd(capabilities: WorkdirSessionCapabilities, cwd: &str) -> Self {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join("src/deep")).unwrap();
        std::fs::write(
            dir.path().join("src/deep/a.txt"),
            "first\nneedle needle\nlast\n",
        )
        .unwrap();
        let session = Arc::new(
            LocalWorkdirSession::materialized(
                dir.path().to_path_buf(),
                dir.path().to_path_buf(),
                manifest::SharedScope::new(manifest::Scope::writable(dir.path()).unwrap()),
                capabilities,
            )
            .with_command_host(workdir::CommandHost::unconfined())
            .unwrap(),
        );
        let session: WorkdirSessionHandle = if cwd.is_empty() {
            session
        } else {
            workdir::WorkdirToolBroker::at_cwd(session, WorkdirPath::new(cwd).unwrap())
                .unwrap()
                .tool_session()
        };
        let state = Arc::new(ProviderState {
            session,
            requests: Mutex::new(Vec::new()),
            operations: Mutex::new(Vec::new()),
            write_fault: Mutex::new(None),
            command_fault: Mutex::new(None),
            observe_refusal: Mutex::new(false),
        });
        let app = Router::new()
            .route(
                "/provider/v1/working-directories/{id}/sessions",
                post(open_session),
            )
            .route(
                "/provider/v1/workdir-sessions/{id}/operations",
                post(operate),
            )
            .route("/provider/v1/workdir-sessions/{id}", delete(close_session))
            .with_state(state.clone());
        // Binding before spawn makes readiness deterministic; no sleeps or polling.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}/provider/", listener.local_addr().unwrap())
            .parse()
            .unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self {
            dir,
            state,
            base_url,
            server,
        }
    }

    async fn open(&self, token: &str) -> Result<RemoteWorkdirSession, WorkdirError> {
        RemoteWorkdirSession::open(
            reqwest::Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(5))
                .build()
                .unwrap(),
            self.base_url.clone(),
            token.to_owned(),
            self.state.session.workdir().id().clone(),
            OpenWorkdirSessionRequest {
                session_id: WorkdirSessionId::new(SESSION).unwrap(),
                owner_worker_id: None,
                prepared_binding: None,
                source_policy: None,
            },
        )
        .await
    }

    fn public_output(&self, text: &str) {
        assert!(!text.contains(TOKEN), "bearer token leaked");
        assert!(
            !text.contains(self.dir.path().to_str().unwrap()),
            "host path leaked"
        );
        assert!(
            !text.contains("/provider/"),
            "transport prefix leaked into Worldspace"
        );
    }

    fn assert_endpoints(&self, expected_close_attempts: usize) {
        let open = format!(
            "/provider/v1/working-directories/{}/sessions",
            self.state.session.workdir().id()
        );
        let operations = format!("/provider/v1/workdir-sessions/{SESSION}/operations");
        let close = format!("/provider/v1/workdir-sessions/{SESSION}");
        let requests = self.state.requests.lock().unwrap();
        assert!(requests.contains(&("POST".into(), open.clone())));
        assert!(requests.contains(&("POST".into(), operations.clone())));
        assert_eq!(
            requests
                .iter()
                .filter(|(method, path)| method == "DELETE" && path == &close)
                .count(),
            expected_close_attempts
        );
        assert!(requests.iter().all(|(method, path)| (method == "POST"
            && (path == &open || path == &operations))
            || (method == "DELETE" && path == &close)));
    }
}

#[tokio::test]
async fn remote_open_keeps_provider_environment_and_nonroot_operation_coordinates() {
    let fixture = HttpFixture::at_cwd(WorkdirSessionCapabilities::READ_ONLY, "src/deep").await;
    let remote = fixture.open(TOKEN).await.unwrap();
    assert_eq!(remote.environment(), fixture.state.session.environment());
    assert_eq!(remote.environment().cwd.as_str(), "src/deep");
    assert_eq!(
        remote.environment().capabilities,
        WorkdirSessionCapabilities::READ_ONLY
    );
    let result = remote
        .read(workdir::ReadRequest {
            path: WorkdirPath::new("a.txt").unwrap(),
            offset: 0,
            limit: 10,
            max_bytes: 4096,
        })
        .await
        .unwrap();
    assert_eq!(result.bytes, b"first\nneedle needle\nlast\n");
    fixture.public_output(&serde_json::to_string(&remote.environment()).unwrap());
    remote.close().await.unwrap();
    fixture.assert_endpoints(1);
}

fn native_runtime(remote: Arc<RemoteWorkdirSession>) -> (WipRuntime, Arc<WorkdirSessionRouter>) {
    let router = Arc::new(WorkdirSessionRouter::new());
    router
        .attach(WorkdirAttachmentAlias::new("main").unwrap(), remote)
        .unwrap();
    let mut registry = WipMountRegistry::new();
    crate::checkout::mount_checkouts(
        &mut registry,
        router.clone(),
        tools::Tracker::new(),
        true,
        false,
    )
    .unwrap();
    let runtime = WipRuntime::new(
        WipHost::new(registry),
        SecurityContext::new("http-checkout-worker"),
        0,
    )
    .unwrap();
    (runtime, router)
}

async fn observe_interface(runtime: &WipRuntime, path: &str) -> wip_protocol::InterfaceReference {
    runtime.tree(path.into(), 0, true).await.unwrap();
    // Select from the real Client's Known Space, not a direct handler invocation.
    let interface = {
        let state = runtime.state.lock().unwrap();
        state
            .client
            .known_space(&state.session)
            .unwrap()
            .into_iter()
            .find(|o| o.path == path)
            .unwrap()
            .object
            .unwrap()
            .interfaces[0]
            .clone()
    };
    runtime
        .prepare_call_observations(path.into(), true)
        .await
        .unwrap();
    interface
}

async fn native_call(runtime: &WipRuntime, path: &str, operation: &str, args: Json) -> Value {
    observe_interface(runtime, path).await;
    let interface = super::checkout_wip_tests::contract(operation).reference();
    runtime
        .call(
            path.into(),
            interface,
            operation.into(),
            args,
            Default::default(),
        )
        .await
        .unwrap();
    let state = runtime.state.lock().unwrap();
    match &state
        .client
        .call_history(&state.session)
        .unwrap()
        .back()
        .unwrap()
        .outcome
    {
        CallOutcome::Success(response) => response.result.clone(),
        outcome => panic!("expected native Client success, got {outcome:?}"),
    }
}

fn field<'a>(value: &'a Value, name: &str) -> &'a Value {
    let Value::Record(fields) = value else {
        panic!("expected typed Record")
    };
    fields.get(name).unwrap()
}

fn first_link(value: &Value) -> &str {
    let Value::List(items) = field(value, "items") else {
        panic!("expected typed link List")
    };
    assert_eq!(items.len(), 1);
    let Value::String(path) = field(&items[0], "entry") else {
        panic!("expected typed link path")
    };
    path
}

async fn watchdog(future: impl std::future::Future<Output = ()>) {
    tokio::time::timeout(Duration::from_secs(20), future)
        .await
        .expect("HTTP checkout test watchdog");
}

#[tokio::test]
async fn checkout_http_native_search_links_read_edit_write_create_and_close() {
    watchdog(async {
        let fixture = HttpFixture::new(WorkdirSessionCapabilities::READ_WRITE).await;
        let remote = Arc::new(fixture.open(TOKEN).await.unwrap());
        let (runtime, router) = native_runtime(remote);
        let glob = native_call(
            &runtime,
            "/checkouts/main",
            "glob",
            json!({"pattern":"**/*.txt"}),
        )
        .await;
        let file = first_link(&glob).to_owned();
        assert_eq!(file, "/checkouts/main/src/deep/a.txt");
        let grep = native_call(
            &runtime,
            "/checkouts/main/src",
            "grep",
            json!({
                "pattern":"needle", "output_mode":"files_with_matches"
            }),
        )
        .await;
        assert_eq!(first_link(&grep), file);
        let read = native_call(
            &runtime,
            first_link(&grep),
            "read",
            json!({"offset":1,"limit":1}),
        )
        .await;
        let Value::String(content) = field(&read, "content") else {
            panic!("expected line Read text")
        };
        assert_eq!(content, "     2\tneedle needle\n");
        let edit = native_call(
            &runtime,
            &file,
            "edit",
            json!({
                "old_string":"needle", "new_string":"done", "replace_all":true
            }),
        )
        .await;
        assert_eq!(
            std::fs::read_to_string(fixture.dir.path().join("src/deep/a.txt")).unwrap(),
            "first\ndone done\nlast\n"
        );
        let write = native_call(&runtime, &file, "write", json!({"content":"saved\n"})).await;
        assert_eq!(
            std::fs::read_to_string(fixture.dir.path().join("src/deep/a.txt")).unwrap(),
            "saved\n"
        );
        let create = native_call(
            &runtime,
            "/checkouts/main/src",
            "create_file",
            json!({
                "path":"new/deeper.txt", "content":"created\n"
            }),
        )
        .await;
        assert_eq!(
            std::fs::read_to_string(fixture.dir.path().join("src/new/deeper.txt")).unwrap(),
            "created\n"
        );
        let created = native_call(
            &runtime,
            "/checkouts/main/src/new/deeper.txt",
            "read",
            json!({}),
        )
        .await;
        for value in [&glob, &grep, &read, &edit, &write, &create, &created] {
            fixture.public_output(&serde_json::to_string(&wip_to_json(value).unwrap()).unwrap());
        }
        let operations = fixture.state.operations.lock().unwrap();
        assert!(
            operations
                .iter()
                .any(|op| matches!(op, WorkdirSessionOperation::CheckoutSearch(r)
            if matches!(r.operation, CheckoutSearchOperation::Glob(_))))
        );
        assert!(
            operations
                .iter()
                .any(|op| matches!(op, WorkdirSessionOperation::CheckoutSearch(r)
            if matches!(r.operation, CheckoutSearchOperation::Grep(_))))
        );
        assert!(operations.iter().any(
            |op| matches!(op, WorkdirSessionOperation::CheckoutExecute(r)
            if matches!(r.operation, CheckoutOperation::Edit { .. }))
        ));
        assert!(operations.iter().any(
            |op| matches!(op, WorkdirSessionOperation::CheckoutExecute(r)
            if matches!(r.operation, CheckoutOperation::Create { .. }))
        ));
        drop(operations);
        assert_eq!(fixture.state.write_calls(), 1);
        router
            .detach(&WorkdirAttachmentAlias::new("main").unwrap())
            .await
            .unwrap();
        fixture.assert_endpoints(1);
    })
    .await;
}

#[tokio::test]
async fn checkout_http_wrong_bearer_and_readonly_caps_fail_closed() {
    watchdog(async {
        let fixture = HttpFixture::new(WorkdirSessionCapabilities::READ_ONLY).await;
        let error = fixture.open("wrong-bearer").await.unwrap_err();
        assert!(matches!(error, WorkdirError::Denied(_)));
        fixture.public_output(&error.to_string());
        assert!(fixture.state.operations.lock().unwrap().is_empty());
        let remote = Arc::new(fixture.open(TOKEN).await.unwrap());
        assert_eq!(remote.capabilities(), WorkdirSessionCapabilities::READ_ONLY);
        let (runtime, router) = native_runtime(remote.clone());
        let file = "/checkouts/main/src/deep/a.txt";
        native_call(&runtime, file, "read", json!({})).await;
        let interface = observe_interface(&runtime, file).await;
        {
            let state = runtime.state.lock().unwrap();
            let observed = state.client.interface(&state.session, &interface).unwrap();
            let descriptor = observed.descriptor.as_ref().unwrap();
            assert_eq!(
                descriptor
                    .operations
                    .iter()
                    .map(|op| op.name.as_str())
                    .collect::<Vec<_>>(),
                ["read"]
            );
        }
        let directory_interface = observe_interface(&runtime, "/checkouts/main").await;
        let before = fixture.state.execute_calls();
        for (path, interface, operation, args) in [
            (
                file,
                interface.clone(),
                "write",
                json!({"content":"forbidden"}),
            ),
            (
                file,
                interface,
                "edit",
                json!({"old_string":"needle", "new_string":"forbidden"}),
            ),
            (
                "/checkouts/main",
                directory_interface,
                "create_file",
                json!({"path":"forbidden.txt","content":"bad"}),
            ),
        ] {
            let error = runtime
                .call(
                    path.into(),
                    interface,
                    operation.into(),
                    args,
                    Default::default(),
                )
                .await
                .unwrap_err();
            fixture.public_output(&error.to_string());
        }
        // Preflight may observe objects, but no rejected mutation reaches execution.
        assert_eq!(fixture.state.execute_calls(), before);
        // A caller bypassing WIP publication still cannot mutate at the provider.
        let parent = remote.checkout_observe(WorkdirPath::root()).await.unwrap();
        let error = remote
            .checkout_execute(CheckoutRequest {
                target: parent.path,
                validator: parent.validator,
                operation: CheckoutOperation::Create {
                    path: WorkdirPath::new("forbidden.txt").unwrap(),
                    content: b"bad".to_vec(),
                },
            })
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            WorkdirError::Unsupported(_)
                | WorkdirError::UnsupportedOperation(_)
                | WorkdirError::ReadOnly(_)
                | WorkdirError::Denied(_)
        ));
        fixture.public_output(&error.to_string());
        assert_eq!(
            std::fs::read_to_string(fixture.dir.path().join("src/deep/a.txt")).unwrap(),
            "first\nneedle needle\nlast\n"
        );
        assert!(!fixture.dir.path().join("forbidden.txt").exists());
        router
            .detach(&WorkdirAttachmentAlias::new("main").unwrap())
            .await
            .unwrap();
        // The refused open's best-effort close uses the same rejected bearer;
        // the later authorized session remains usable until its explicit detach.
        fixture.assert_endpoints(2);
    })
    .await;
}

async fn committed_write_unknown(fault: WriteResponseFault) {
    let fixture = HttpFixture::new(WorkdirSessionCapabilities::READ_WRITE).await;
    let remote = Arc::new(fixture.open(TOKEN).await.unwrap());
    let (runtime, router) = native_runtime(remote);
    let file = "/checkouts/main/src/deep/a.txt";
    native_call(&runtime, file, "read", json!({})).await;
    observe_interface(&runtime, file).await;
    let interface = super::checkout_wip_tests::contract("write").reference();
    *fixture.state.write_fault.lock().unwrap() = Some(fault);
    let error = runtime
        .call(
            file.into(),
            interface,
            "write".into(),
            json!({"content":"committed\n"}),
            Default::default(),
        )
        .await
        .unwrap_err();
    let ToolError::ExecutionFailure(output) = &error else {
        panic!("missing retained Workdir cause")
    };
    assert!(output.summary.contains("result unknown"));
    assert!(output.summary.contains("do not automatically resend"));
    let report: serde_json::Value =
        serde_json::from_str(output.content.as_deref().unwrap()).unwrap();
    assert_eq!(report["failure"]["domain"], "workdir");
    assert_eq!(
        report["failure"]["details"]["classification"],
        "outcome_unknown"
    );
    assert_eq!(report["result"]["mutation"], "outcome_unknown");
    fixture.public_output(&error.to_string());
    assert_eq!(
        runtime.audit().last().unwrap().outcome,
        WipAuditOutcome::OutcomeUnknown
    );
    {
        let state = runtime.state.lock().unwrap();
        assert!(matches!(
            state
                .client
                .call_history(&state.session)
                .unwrap()
                .back()
                .unwrap()
                .outcome,
            CallOutcome::Unknown { .. }
        ));
    }
    assert_eq!(
        std::fs::read_to_string(fixture.dir.path().join("src/deep/a.txt")).unwrap(),
        "committed\n"
    );
    assert_eq!(
        fixture.state.write_calls(),
        1,
        "committed Write must not be automatically retried"
    );
    // Explicit inspection of the effect is safe; it must not replay the mutation.
    let read = native_call(&runtime, file, "read", json!({})).await;
    fixture.public_output(&serde_json::to_string(&wip_to_json(&read).unwrap()).unwrap());
    let Value::String(content) = field(&read, "content") else {
        panic!("expected Read text")
    };
    assert!(content.contains("committed"));
    assert_eq!(fixture.state.write_calls(), 1);
    router
        .detach(&WorkdirAttachmentAlias::new("main").unwrap())
        .await
        .unwrap();
    fixture.assert_endpoints(1);
}

#[tokio::test]
async fn checkout_http_malformed_response_after_write_is_unknown_without_retry() {
    watchdog(committed_write_unknown(WriteResponseFault::Malformed)).await;
}

#[tokio::test]
async fn checkout_http_lost_response_after_write_is_unknown_without_retry() {
    watchdog(committed_write_unknown(WriteResponseFault::LostBody)).await;
}

#[tokio::test]
async fn remote_checkout_list_pages_and_direct_inspect_read_use_provider_without_tree_enumeration()
{
    use super::checkout_wip_tests::{json_content, model_inspect, model_invoke, model_operation};
    let fixture = HttpFixture::new(WorkdirSessionCapabilities::READ_ONLY).await;
    std::fs::create_dir(fixture.dir.path().join("empty")).unwrap();
    let remote = fixture.open(TOKEN).await.unwrap();
    let (runtime, _) = native_runtime(Arc::new(remote));
    let runtime = Arc::new(runtime);
    let tree = json_content(
        model_operation(
            runtime.clone(),
            "Tree",
            json!({"path":"/checkouts", "depth":8}),
        )
        .await
        .unwrap(),
    );
    assert_eq!(tree["tree"]["children"][0]["children"], json!([]));
    assert!(
        !fixture
            .state
            .operations
            .lock()
            .unwrap()
            .iter()
            .any(|op| matches!(
                op,
                WorkdirSessionOperation::CheckoutSearch(_) | WorkdirSessionOperation::List(_)
            ))
    );
    let entrance = model_inspect(runtime.clone(), "/checkouts/main").await;
    let first = json_content(
        model_invoke(runtime.clone(), &entrance, "list", json!({"limit":1}))
            .await
            .unwrap(),
    );
    assert_eq!(first["items"][0]["entry"], "/checkouts/main/empty");
    assert_eq!(first["items"][0]["kind"], "directory");
    assert_eq!(first["truncated"], true);
    let next = json_content(
        model_invoke(
            runtime.clone(),
            &entrance,
            "list",
            json!({"limit":1,"after":first["after"]}),
        )
        .await
        .unwrap(),
    );
    assert_eq!(next["items"][0]["entry"], "/checkouts/main/src");
    assert_eq!(next["truncated"], false);
    let deep = model_inspect(runtime.clone(), "/checkouts/main/src/deep").await;
    for (operation, args) in [
        ("list", json!({})),
        ("glob", json!({"pattern":"*.txt"})),
        (
            "grep",
            json!({"pattern":"needle","output_mode":"files_with_matches"}),
        ),
    ] {
        let found = json_content(
            model_invoke(runtime.clone(), &deep, operation, args)
                .await
                .unwrap(),
        );
        let file = found["items"][0]["entry"].as_str().unwrap();
        assert_eq!(file, "/checkouts/main/src/deep/a.txt");
        let inspected = model_inspect(runtime.clone(), file).await;
        let read = json_content(
            model_invoke(runtime.clone(), &inspected, "read", json!({}))
                .await
                .unwrap(),
        );
        assert!(read["content"].as_str().unwrap().contains("needle"));
        fixture.public_output(&found.to_string());
    }
    let operations = fixture.state.operations.lock().unwrap();
    assert!(operations.iter().any(|op| matches!(op, WorkdirSessionOperation::CheckoutSearch(r) if matches!(&r.operation, CheckoutSearchOperation::List(l) if l.after.is_some()))));
    assert!(
        !operations
            .iter()
            .any(|op| matches!(op, WorkdirSessionOperation::List(_)))
    );
}

#[tokio::test]
async fn remote_checkout_diagnostic_context_keeps_wip_refusal_classification_without_retry() {
    let fixture = HttpFixture::new(WorkdirSessionCapabilities::READ_ONLY).await;
    *fixture.state.observe_refusal.lock().unwrap() = true;
    let remote = fixture.open(TOKEN).await.unwrap();
    let (runtime, _) = native_runtime(Arc::new(remote));
    let failure = runtime
        .inspect("/checkouts/main/src/deep/a.txt".into(), true)
        .await
        .unwrap_err();
    let text = failure.to_string();
    assert!(
        !text.contains("checkout observation unavailable"),
        "refusal became an internal error: {text}"
    );
    assert!(!text.contains("/private/provider/path"));
    assert!(
        text.contains("protocol failure (NotFound)"),
        "expected unavailable Object: {text}"
    );
    assert_eq!(
        fixture.state.operations.lock().unwrap().len(),
        1,
        "refusal was retried"
    );
}

// Full collection/projection integration: production HTTP client, local process pipes,
// Bash collector/store, WIP codec and common file dispatch. Only HTTP response loss is injected.
#[tokio::test]
async fn remote_native_bash_retains_streams_quota_and_replays_lost_terminal_through_common_files() {
    watchdog(async {
        let f = HttpFixture::new(WorkdirSessionCapabilities::ALL).await;
        let remote = Arc::new(f.open(TOKEN).await.unwrap());
        let router = Arc::new(WorkdirSessionRouter::new());
        router.attach(WorkdirAttachmentAlias::new("main").unwrap(), remote.clone()).unwrap();
        let mut registry = WipMountRegistry::new();
        crate::checkout::mount_checkouts(&mut registry, router.clone(), tools::Tracker::new(), true, false).unwrap();
        let view = tools::bash_output::BashOutputView::new();
        crate::feature::builtin::bash::mount(&mut registry, router.clone(), view, true).unwrap();
        let runtime = WipRuntime::new(WipHost::new(registry), SecurityContext::new("remote-bash"), 0).unwrap();
        *f.state.command_fault.lock().unwrap() = Some(CommandResponseFault::LostTerminal);
        let run = runtime.invoke("/bash-output".into(), contextual_reference("yoi.bash/command/v1", "/bash-output"), "run".into(), json!({"input":{"command":r"printf 'first\nneedle\n'; printf '%200000s' ''; printf '\377€' >&2; exit 7","cwd":"."}}), Default::default()).await.unwrap();
        f.public_output(run.content.as_ref().unwrap());
        let result: Json = serde_json::from_str(&run.content.unwrap()).unwrap();
        assert_eq!(result["metadata"]["stdout_saved"], 200013);
        assert_eq!(result["metadata"]["stderr_saved"], 4);
        assert_eq!(result["metadata"]["terminal"]["exit_code"], 7);
        assert_eq!(result["metadata"]["terminal"]["transport_complete"], true);
        assert_eq!(result["metadata"]["storage_truncated"], false);
        assert_eq!(result["preview_omitted"], true);
        for name in ["stdout_entry", "stderr_entry", "order_entry"] {
            runtime.inspect(result[name].as_str().unwrap().into(), false).await.unwrap();
        }
        let stdout = result["stdout_entry"].as_str().unwrap();
        let search = runtime.invoke(stdout.into(), crate::file_operation::Contract::SearchText.reference(), "search".into(), json!({"pattern":"needle","limit":2}), Default::default()).await.unwrap();
        assert!(search.content.unwrap().contains("needle"));
        let stderr = runtime.invoke(result["stderr_entry"].as_str().unwrap().into(), crate::file_operation::Contract::ReadBytes.reference(), "read".into(), json!({"limit":4}), Default::default()).await.unwrap();
        let stderr: Json = serde_json::from_str(&stderr.content.unwrap()).unwrap();
        use base64::Engine as _;
        assert_eq!(base64::engine::general_purpose::STANDARD.decode(stderr["data"].as_str().unwrap()).unwrap(), [vec![255], "€".as_bytes().to_vec()].concat());
        let run = runtime.invoke("/bash-output".into(), contextual_reference("yoi.bash/command/v1", "/bash-output"), "run".into(), json!({"input":{"command":"printf '%4194303s' ''; printf '€'","cwd":"."}}), Default::default()).await.unwrap();
        let result: Json = serde_json::from_str(&run.content.unwrap()).unwrap();
        assert_eq!(result["metadata"]["stdout_saved"], 4194304);
        assert_eq!(result["metadata"]["stdout_seen"], 4194306);
        assert_eq!(result["metadata"]["transport_truncation"], "byte_budget");
        assert_eq!(result["metadata"]["storage_truncated"], true);
        let tail = runtime.invoke(result["stdout_entry"].as_str().unwrap().into(), crate::file_operation::Contract::ReadBytes.reference(), "read".into(), json!({"offset":4194303,"limit":4}), Default::default()).await.unwrap();
        let tail: Json = serde_json::from_str(&tail.content.unwrap()).unwrap();
        assert_eq!(base64::engine::general_purpose::STANDARD.decode(tail["data"].as_str().unwrap()).unwrap(), vec![0xe2]);
        assert_eq!(tail["eof"], true);
        assert_eq!(f.state.operations.lock().unwrap().iter().filter(|op| matches!(op, WorkdirSessionOperation::CommandStart(_))).count(), 2);
        assert!(f.state.command_fault.lock().unwrap().is_none());
        router.close_all().await.unwrap();
        f.assert_endpoints(1);
    }).await;
}

#[tokio::test]
async fn waiting_remote_command_returns_bounded_empty_page_and_keeps_cursor_until_output() {
    watchdog(async {
        let f = HttpFixture::new(WorkdirSessionCapabilities::ALL).await;
        let remote = f.open(TOKEN).await.unwrap();
        let handle = remote
            .start_command(workdir::CommandRequest {
                start_id: uuid::Uuid::now_v7().to_string(),
                command: "printf done; exit 7".into(),
                cwd: WorkdirPath::root(),
                timeout_secs: 5,
                transport_byte_budget: 1024,
                tool_call_id: None,
            })
            .await
            .unwrap();
        *f.state.command_fault.lock().unwrap() = Some(CommandResponseFault::EmptyWaiting);
        let mut request = workdir::CommandOutputRequest {
            handle,
            cursor: 0,
            limit: 1024,
            wait: false,
        };
        // Nonwaiting polls still return their empty page after one HTTP request.
        let page = remote.command_output(request.clone()).await.unwrap();
        assert!(page.chunks.is_empty());
        assert!(page.terminal.is_none());
        assert_eq!(page.next_cursor, 0);
        assert_eq!(
            f.state
                .operations
                .lock()
                .unwrap()
                .iter()
                .filter(|op| matches!(op, WorkdirSessionOperation::CommandOutput(_)))
                .count(),
            1
        );
        f.state.operations.lock().unwrap().clear();

        request.wait = true;
        // A waiting provider read is still bounded. The HTTP client returns its
        // empty observation; the caller (such as Bash) owns pacing and deadlines.
        let page = tokio::time::timeout(
            Duration::from_secs(1),
            remote.command_output(request.clone()),
        )
        .await
        .expect("empty provider observation must return")
        .unwrap();
        assert!(page.chunks.is_empty());
        assert!(page.terminal.is_none());
        assert_eq!(page.next_cursor, 0);
        let operations = f.state.operations.lock().unwrap().clone();
        assert_eq!(
            operations,
            vec![WorkdirSessionOperation::CommandOutput(request.clone())]
        );

        // After the empty replies stop, the exact same cursor still retrieves
        // the bytes and terminal from the original command, without a restart.
        *f.state.command_fault.lock().unwrap() = None;
        let mut bytes = Vec::new();
        loop {
            let page = remote.command_output(request.clone()).await.unwrap();
            assert_eq!(remote.command_output(request.clone()).await.unwrap(), page);
            for chunk in page.chunks {
                assert_eq!(chunk.sequence, request.cursor);
                request.cursor += chunk.bytes.len() as u64;
                bytes.extend(chunk.bytes);
            }
            assert_eq!(page.next_cursor, request.cursor);
            if let Some(terminal) = page.terminal {
                assert_eq!(terminal.exit_code, Some(7));
                break;
            }
        }
        assert_eq!(bytes, b"done");
        remote.close().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn remote_checked_byte_read_uses_common_contract_and_keeps_binary_boundaries() {
    use base64::Engine as _;
    let fixture = HttpFixture::new(WorkdirSessionCapabilities::READ_ONLY).await;
    let remote = Arc::new(fixture.open(TOKEN).await.unwrap());
    let (runtime, _) = native_runtime(remote);
    let path = "/checkouts/main/src/deep/a.txt";
    observe_interface(&runtime, path).await;
    let output = runtime
        .invoke(
            path.into(),
            crate::file_operation::Contract::ReadBytes.reference(),
            "read".into(),
            json!({"offset":1,"limit":3}),
            Default::default(),
        )
        .await
        .unwrap();
    let json: Json = serde_json::from_str(output.content.as_deref().unwrap()).unwrap();
    assert_eq!(json["encoding"], "base64");
    assert_eq!(json["offset"], 1);
    assert_eq!(json["next_offset"], 4);
    let source = fixture
        .state
        .session
        .read_bytes(workdir::ReadBytesRequest {
            path: WorkdirPath::new("src/deep/a.txt").unwrap(),
            offset: 1,
            max_bytes: 3,
            expected_hash: None,
        })
        .await
        .unwrap();
    assert_eq!(
        base64::engine::general_purpose::STANDARD
            .decode(json["data"].as_str().unwrap())
            .unwrap(),
        source.bytes
    );
}

#[tokio::test]
async fn http_failed_text_read_does_not_authorize_mutations() {
    for operation in ["write", "edit"] {
        for oversized in ["\"".repeat(50_000), "x".repeat(65_530)] {
            let fixture = HttpFixture::new(WorkdirSessionCapabilities::READ_WRITE).await;
            let remote = fixture.open(TOKEN).await.unwrap();
            checkout_wip_tests::failed_text_read_cannot_authorize_mutation(
                Arc::new(remote),
                &fixture.dir.path().join("text"),
                &oversized,
                operation,
            )
            .await;
            let mutations = fixture
                .state
                .operations
                .lock()
                .unwrap()
                .iter()
                .filter(|op| {
                    matches!(
                        op,
                        WorkdirSessionOperation::CheckoutExecute(CheckoutRequest {
                            operation: CheckoutOperation::Write { .. }
                                | CheckoutOperation::Edit { .. },
                            ..
                        })
                    )
                })
                .count();
            assert_eq!(
                mutations, 1,
                "only the mutation after a successful Read may reach the provider"
            );
        }
    }
}

#[tokio::test]
async fn http_long_utf8_search_refuses_incomplete_line_and_preserves_line_pagination() {
    let fixture = HttpFixture::new(WorkdirSessionCapabilities::READ_WRITE).await;
    let remote = fixture.open(TOKEN).await.unwrap();
    checkout_wip_tests::assert_long_utf8_search_refuses_incomplete_line(
        Arc::new(remote),
        fixture.dir.path(),
    )
    .await;
}

// Exercise the registered factories against both local and HTTP dispatch and
// persist the actual failure. Requires a user for whom mode 000 denies access.
#[cfg(unix)]
#[tokio::test]
async fn scan_denial_survives_tool_projection_and_session_reopen_after_later_success() {
    use agen::tool::{ToolExecutionContext, ToolResult};
    use std::os::unix::fs::PermissionsExt;
    let fixture = HttpFixture::new(WorkdirSessionCapabilities::ALL).await;
    let path = fixture.dir.path().join("src/private-entry.txt");
    std::fs::write(&path, "needle").unwrap();
    let remote: WorkdirSessionHandle = Arc::new(fixture.open(TOKEN).await.unwrap());
    for session in [fixture.state.session.clone(), remote] {
        for (factory, pattern) in [
            (tools::glob_tool(session.clone()), "**/*.txt"),
            (tools::grep_tool(session.clone()), "needle"),
        ] {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0)).unwrap();
            if std::fs::File::open(&path).is_ok() {
                eprintln!("mode 000 is readable; OS denial unavailable");
                return;
            }
            let (meta, tool) = factory();
            let input = json!({"path":"src","pattern":pattern}).to_string();
            let call = |id| tool.execute(&input, ToolExecutionContext::new(id, "scan-test", 0));
            let result = ToolResult::from_error("scan", call("scan").await.unwrap_err());
            assert!(
                result.summary.contains("operating system"),
                "{}: {}",
                meta.name,
                result.summary
            );
            let report: serde_json::Value =
                serde_json::from_str(result.content.as_deref().unwrap()).unwrap();
            let failure = &report["failure"];
            assert_eq!(failure["reason"], "os_permission_denied");
            assert_eq!(failure["details"]["operation"], meta.name.to_lowercase());
            let reference = failure["context"]["correlation"].as_str().unwrap();
            assert!(result.summary.contains(reference));
            let text = serde_json::to_string(&result).unwrap();
            fixture.public_output(&text);
            assert!(!text.contains("private-entry"));
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
            let later = call("later").await.unwrap();
            assert!(!later.summary.contains(reference));
            assert!(later.content.unwrap().contains("private-entry.txt"));
            let saved = crate::test_support::reopen_result(result.clone());
            assert!(
                matches!(saved,agen::Item::ToolResult{call_id,summary,content,is_error:true,..} if call_id=="scan" && summary==result.summary && content==result.content)
            );
        }
    }
}
