//! Production Host opener -> existing router -> registered routed Read/Write definitions ->
//! Runtime adapter -> isolated local provider. Only Workspace transport/inventory is substituted;
//! signed Backend identity, storage and stale-connection dispatch have Server-owned tests.
use super::*;
#[path = "deferred_tests.rs"]
mod deferred_tests;
use std::sync::atomic::{AtomicUsize, Ordering};
use workdir::{
    WorkdirAttachmentAlias, WorkdirAttachmentSessionRequest, WorkdirPath, WorkdirSessionRouter,
};

#[derive(Debug)]
struct LocalEndpoint {
    source: WorkdirSessionHandle,
    current: Mutex<Option<(&'static str, WorkdirSessionCapabilities)>>,
    operations: AtomicUsize,
}

impl WorkspaceClient for LocalEndpoint {
    fn workspace_id(&self) -> Option<&str> {
        Some("workspace/test")
    }
    fn kind(&self) -> &str {
        "isolated-local-endpoint"
    }
    fn is_available(&self) -> bool {
        true
    }
    fn execute(
        &self,
        request: WorkspaceRequest,
    ) -> Result<WorkspaceResponse, WorkspaceClientError> {
        if request.path.ends_with("/authorization/bound-check") {
            let input: serde_json::Value =
                serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
            let current = *self.current.lock().unwrap();
            let expected = input["target"]["expected_connection_id"].as_str();
            return Ok(match current {
                Some((connection, _)) if expected.is_none_or(|expected| expected == connection) => {
                    response(json!({
                        "scope":{"kind":"workdir_attachment", "workspace_id":"workspace/test", "connection_id":connection},
                    }))
                }
                _ => WorkspaceResponse {
                    status: 409,
                    content_type: None,
                    body: json!({"scope":null}).to_string(),
                },
            });
        }
        if request.path.ends_with("/authorization/check") {
            return Ok(response(json!({"scope":null})));
        }
        if request.method == WorkspaceRequestMethod::Post
            && request.path.ends_with("/workdir-attachments")
        {
            let input: serde_json::Value =
                serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
            assert_eq!(input["alias"], "checkout");
            assert_eq!(input["working_directory_id"], "workdir");
            let mut current = self.current.lock().unwrap();
            let already_attached = current.is_some();
            *current = Some(("first-connection", WorkdirSessionCapabilities::READ_ONLY));
            return Ok(response(json!({
                "workspace_id":"workspace/test", "alias":"checkout", "working_directory_id":"workdir",
                "connection_id":"first-connection", "capabilities":WorkdirSessionCapabilities::READ_ONLY,
                "environment":self.source.environment(), "attached":true, "already_attached":already_attached,
            })));
        }
        let current = *self.current.lock().unwrap();
        if request.method == WorkspaceRequestMethod::Get {
            let item = json!({"working_directory_id":"workdir", "source":{"kind":"repository", "repository_key":"main"}, "status":"active"});
            if request.path.contains("/workdir-catalog?") {
                return Ok(response(
                    json!({"workspace_id":"workspace/test", "items":[item], "digest":"catalog", "next_cursor":null}),
                ));
            }
            if request.path.ends_with("/working-directories/workdir") {
                return Ok(response(json!({"item":item})));
            }
            assert!(request.path.contains("/workdir-attachments?"));
            let items = current
                .map(
                    |(connection, capabilities)| server_api::CurrentWorkerWorkdirAttachmentItem {
                        alias: "checkout".into(),
                        working_directory_id: "workdir".into(),
                        connection_id: connection.into(),
                        capabilities,
                    },
                )
                .into_iter()
                .collect();
            return Ok(response(
                serde_json::to_value(server_api::CurrentWorkerWorkdirAttachmentListResponse {
                    workspace_id: "workspace/test".into(),
                    items,
                    next_offset: None,
                    digest: "snapshot".into(),
                })
                .unwrap(),
            ));
        }
        assert_eq!(request.method, WorkspaceRequestMethod::Post);
        if request.path.ends_with("/workdir-session/open") {
            let input: workdir::workspace::WorkspaceWorkdirSessionOpenRequest =
                serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
            assert_eq!(input.target_workdir, "checkout");
            if current.is_none_or(|(connection, _)| connection != input.expected_connection_id) {
                return Ok(error_response(
                    409,
                    workdir::http::WorkdirTransportErrorCode::Conflict,
                    "stale attachment",
                ));
            }
            return Ok(response(
                serde_json::to_value(self.source.environment()).unwrap(),
            ));
        }
        assert!(request.path.ends_with("/workdir-session/operations"));
        let request: workdir::workspace::WorkspaceWorkdirSessionOperationRequest =
            serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
        assert_eq!(request.target_workdir, "checkout");
        if current.is_none_or(|(connection, _)| connection != request.expected_connection_id) {
            return Ok(error_response(
                409,
                workdir::http::WorkdirTransportErrorCode::Conflict,
                "stale attachment",
            ));
        }
        self.operations.fetch_add(1, Ordering::SeqCst);
        // Keep command monitors on the test runtime across synchronous endpoint calls.
        let result = tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(workdir::dispatch_workdir_session_operation(
                self.source.as_ref(),
                request.operation,
            ))
        });
        match result {
            Ok(result) => Ok(response(
                serde_json::to_value(workdir::http::WorkdirSessionOperationResponse {
                    result,
                    audit_failures: Vec::new(),
                })
                .unwrap(),
            )),
            Err(error) => {
                let error = workdir::http::WorkdirTransportError::from_workdir_error(&error);
                Ok(WorkspaceResponse {
                    status: error.code.http_status(),
                    content_type: Some("application/json".into()),
                    body: serde_json::to_string(&error).unwrap(),
                })
            }
        }
    }
}

fn opening_request(client: &LocalEndpoint) -> WorkdirAttachmentSessionRequest {
    WorkdirAttachmentSessionRequest {
        alias: WorkdirAttachmentAlias::new("checkout").unwrap(),
        working_directory_id: "workdir".into(),
        expected_connection_id: Some("first-connection".into()),
        capabilities: WorkdirSessionCapabilities::ALL,
        environment: Some(client.source.environment()),
    }
}

fn endpoint(root: &std::path::Path) -> Arc<LocalEndpoint> {
    std::fs::create_dir(root.join("nested")).unwrap();
    std::fs::write(root.join("nested/file.txt"), "provider cwd marker\n").unwrap();
    std::fs::write(root.join("file.txt"), "root decoy\n").unwrap();
    let provider = Arc::new(
        workdir::LocalWorkdirSession::materialized_bound(
            Workdir::new("workdir"),
            root.into(),
            root.into(),
            manifest::SharedScope::new(manifest::Scope::writable(root).unwrap()),
            WorkdirSessionCapabilities::ALL,
        )
        .with_command_host(workdir::CommandHost::unconfined())
        .unwrap(),
    );
    let source = workdir::WorkdirToolBroker::at_cwd(provider, WorkdirPath::new("nested").unwrap())
        .unwrap()
        .tool_session();
    Arc::new(LocalEndpoint {
        source,
        current: Mutex::new(Some((
            "first-connection",
            WorkdirSessionCapabilities::READ_ONLY,
        ))),
        operations: AtomicUsize::new(0),
    })
}

#[derive(Clone)]
struct NoModel;
#[async_trait]
impl agen::llm_client::LlmClient for NoModel {
    fn clone_boxed(&self) -> Box<dyn agen::llm_client::LlmClient> {
        Box::new(self.clone())
    }
    async fn stream(
        &self,
        _: agen::llm_client::Request,
    ) -> Result<
        std::pin::Pin<
            Box<
                dyn futures::Stream<
                        Item = Result<
                            agen::llm_client::event::Event,
                            agen::llm_client::ClientError,
                        >,
                    > + Send,
            >,
        >,
        agen::llm_client::ClientError,
    > {
        panic!("Tool registry test must not call a model")
    }
}

#[path = "compensation_tests.rs"]
mod compensation_tests;

async fn registered_worker(
    root: &std::path::Path,
    client: Arc<dyn WorkspaceClient>,
    router: Arc<WorkdirSessionRouter>,
) -> worker::Worker<NoModel, session_store::FsStore> {
    let feature =
        worker::feature::builtin::manage_workdir::ManageWorkdirFeature::new(client, router.clone());
    let manifest = manifest::WorkerManifest::from_toml(
        r#"
[worker]
name = "host-opener-test"
pwd = "./"
[scope]
allow = []
[model]
scheme = "anthropic"
model_id = "unused"
auth = { kind = "none" }
[engine]
max_tokens = 100
"#,
    )
    .unwrap();
    let mut worker = worker::Worker::new(
        manifest,
        agen::Engine::<_, agen::state::Mutable, worker::SessionHistoryMetadata>::new_annotated(
            NoModel,
        ),
        session_store::FsStore::new(root.join("sessions")).unwrap(),
        worker::WorkerWorkspaceContext::no_workspace(),
        worker::WorkerFilesystemAuthority::None,
        manifest::Scope::empty(),
    )
    .await
    .unwrap();
    worker.bind_workdir_sessions(router.clone());
    let report = worker
        .install_features(worker::feature::FeatureRegistryBuilder::new().with_module(feature));
    assert!(!report.has_errors(), "{}", report.error_message());
    let tracker = tools::Tracker::new();
    worker.engine_mut().register_tools(vec![
        tools::routed_read_tool(router.clone(), tracker.clone()),
        tools::routed_write_tool(router.clone(), tracker),
    ]);
    worker.engine().tool_server_handle().flush_pending();
    worker
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn registered_attach_uses_host_opener_for_routed_read_with_provider_cwd_and_capability_ceiling()
 {
    let root = tempfile::tempdir().unwrap();
    let client = endpoint(root.path());
    let router = Arc::new(
        WorkdirSessionRouter::new()
            .with_attachment_opener(WorkspaceAttachmentOpener::new(client.clone())),
    );
    *client.current.lock().unwrap() = None;
    let worker = registered_worker(root.path(), client.clone(), router.clone()).await;
    let tools = worker.engine().tool_server_handle();
    tools
        .call_tool(
            "WorkdirAttach",
            r#"{"alias":"checkout","working_directory_id":"workdir"}"#,
            ToolExecutionContext::default(),
        )
        .await
        .unwrap();
    let session = router
        .session(&WorkdirAttachmentAlias::new("checkout").unwrap())
        .unwrap();
    assert_eq!(session.attachment_connection_id(), Some("first-connection"));
    assert_eq!(
        session.environment().cwd,
        WorkdirPath::new("nested").unwrap()
    );
    assert_eq!(
        session.capabilities(),
        WorkdirSessionCapabilities::READ_ONLY
    );

    let output = tools
        .call_tool(
            "Read",
            r#"{"file_path":"file.txt","target_workdir":"checkout"}"#,
            ToolExecutionContext::default(),
        )
        .await
        .unwrap();
    assert!(output.content.unwrap().contains("provider cwd marker"));
    let before_write = client.operations.load(Ordering::SeqCst);
    assert!(tools.call_tool("Write", r#"{"file_path":"file.txt","content":"must not write","target_workdir":"checkout"}"#, ToolExecutionContext::default()).await.is_err());
    assert_eq!(client.operations.load(Ordering::SeqCst), before_write);
    assert_eq!(
        std::fs::read_to_string(root.path().join("nested/file.txt")).unwrap(),
        "provider cwd marker\n"
    );

    let retained = router
        .session(&WorkdirAttachmentAlias::new("checkout").unwrap())
        .unwrap();
    router.close_all().await.unwrap();
    assert!(
        retained
            .read(ReadRequest {
                path: WorkdirPath::new("file.txt").unwrap(),
                offset: 0,
                limit: 10,
                max_bytes: 1024
            })
            .await
            .is_err()
    );
    assert_eq!(client.operations.load(Ordering::SeqCst), before_write);
}

async fn invoke_wip(
    tools: &agen::tool_server::ToolServerHandle,
    path: &str,
    operation: &str,
    arguments: serde_json::Value,
) -> serde_json::Value {
    let inspected = tools
        .call_tool(
            "Inspect",
            &json!({"path":path}).to_string(),
            ToolExecutionContext::default(),
        )
        .await
        .unwrap();
    let object: serde_json::Value =
        serde_json::from_str(inspected.content.as_deref().unwrap()).unwrap();
    let reference = object["interfaces"].as_array().unwrap().first().unwrap()["reference"].clone();
    let output = tools
        .call_tool(
            "Invoke",
            &json!({"path":path,"interface":reference,"operation":operation,"arguments":arguments})
                .to_string(),
            ToolExecutionContext::default(),
        )
        .await
        .unwrap();
    serde_json::from_str(output.content.as_deref().unwrap()).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_wip_attach_reaches_the_same_host_opener_and_checkout_read() {
    let root = tempfile::tempdir().unwrap();
    let client = endpoint(root.path());
    *client.current.lock().unwrap() = None;
    let router = Arc::new(
        WorkdirSessionRouter::new()
            .with_attachment_opener(WorkspaceAttachmentOpener::new(client.clone())),
    );
    let feature = worker::feature::builtin::manage_workdir::ManageWorkdirFeature::new(
        client.clone(),
        router.clone(),
    );
    let mut engine = agen::Engine::<_, agen::state::Mutable, ()>::new_annotated(NoModel);
    let mut mounts = worker::wip::WipMountRegistry::new();
    worker::checkout::mount_checkouts(
        &mut mounts,
        router.clone(),
        tools::Tracker::new(),
        true,
        true,
    )
    .unwrap();
    worker::feature::builtin::manage_workdir::wip::mount_workspace_workdir_wip(
        &mut mounts,
        &feature,
        true,
        true,
    )
    .unwrap();
    let _runtime =
        worker::wip::install_wip_mode_with_mounts(&mut engine, "runtime-wip-opener".into(), mounts)
            .unwrap();
    let tools = engine.tool_server_handle();
    tools.flush_pending();
    let catalog = invoke_wip(&tools, "/workdirs", "list", json!({})).await;
    let workdir_path = catalog["items"][0]["path"].as_str().unwrap();
    let attached = invoke_wip(&tools, workdir_path, "attach", json!({"alias":"checkout"})).await;
    assert_eq!(attached["connection_id"], "first-connection");
    assert_eq!(attached["attachment"]["$case"], "available");
    let checkout_path = attached["attachment"]["value"]["checkout_path"]
        .as_str()
        .unwrap();
    let listing = invoke_wip(&tools, checkout_path, "list", json!({})).await;
    let file_path = listing["items"][0]["entry"].as_str().unwrap();
    let read = invoke_wip(&tools, file_path, "read", json!({})).await;
    assert!(
        read["content"]
            .as_str()
            .unwrap()
            .contains("provider cwd marker")
    );
    assert_eq!(
        router
            .session(&WorkdirAttachmentAlias::new("checkout").unwrap())
            .unwrap()
            .attachment_connection_id(),
        Some("first-connection")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn host_opened_routed_write_and_command_use_provider_coordinates_and_reject_replaced_connection()
 {
    let root = tempfile::tempdir().unwrap();
    let client = endpoint(root.path());
    *client.current.lock().unwrap() = Some(("first-connection", WorkdirSessionCapabilities::ALL));
    let router = Arc::new(
        WorkdirSessionRouter::new()
            .with_attachment_opener(WorkspaceAttachmentOpener::new(client.clone())),
    );
    let session = router.open_attachment(opening_request(&client)).unwrap();
    router
        .attach(
            WorkdirAttachmentAlias::new("checkout").unwrap(),
            session.clone(),
        )
        .unwrap();
    let mut engine = agen::Engine::<_, agen::state::Mutable, ()>::new_annotated(NoModel);
    let tracker = tools::Tracker::new();
    engine.register_tools(vec![
        tools::routed_read_tool(router.clone(), tracker.clone()),
        tools::routed_write_tool(router.clone(), tracker),
        tools::routed_bash_tool(router.clone(), tools::bash_output::BashOutputView::new()),
    ]);
    let tools = engine.tool_server_handle();
    tools.flush_pending();
    tools
        .call_tool(
            "Read",
            r#"{"file_path":"file.txt","target_workdir":"checkout"}"#,
            ToolExecutionContext::default(),
        )
        .await
        .unwrap();
    tools.call_tool("Write", r#"{"file_path":"file.txt","content":"written through Host","target_workdir":"checkout"}"#, ToolExecutionContext::default()).await.unwrap();
    assert_eq!(
        std::fs::read_to_string(root.path().join("nested/file.txt")).unwrap(),
        "written through Host"
    );
    assert_eq!(
        std::fs::read_to_string(root.path().join("file.txt")).unwrap(),
        "root decoy\n"
    );
    let output = tools.call_tool("Bash", r#"{"command":"printf command-marker; cat file.txt","cwd":".","timeout":5,"target_workdir":"checkout"}"#, ToolExecutionContext::default()).await.unwrap();
    let content = output.content.unwrap();
    assert!(
        content.contains("command-markerwritten through Host"),
        "{content}"
    );
    *client.current.lock().unwrap() =
        Some(("replacement-connection", WorkdirSessionCapabilities::ALL));
    let before = client.operations.load(Ordering::SeqCst);
    let error = session
        .stat(StatRequest {
            path: WorkdirPath::new("file.txt").unwrap(),
        })
        .await
        .unwrap_err();
    assert!(matches!(
        error.classification_source(),
        WorkdirError::Conflict(_)
    ));
    assert_eq!(client.operations.load(Ordering::SeqCst), before);
    router.close_all().await.unwrap();
}

#[tokio::test]
async fn opener_does_not_supply_missing_mismatched_or_replaced_attachments() {
    let root = tempfile::tempdir().unwrap();
    let client = endpoint(root.path());
    let opener = WorkspaceAttachmentOpener::new(client.clone());
    let request = opening_request(&client);
    let mut wrong_worker_resource = request.clone();
    wrong_worker_resource.working_directory_id = "different-workdir".into();
    assert!(opener.open(wrong_worker_resource).is_err());
    let mut wrong_alias = request.clone();
    wrong_alias.alias = WorkdirAttachmentAlias::new("other").unwrap();
    assert!(opener.open(wrong_alias).is_err());
    *client.current.lock().unwrap() = None;
    assert!(opener.open(request.clone()).is_err());
    *client.current.lock().unwrap() =
        Some(("replacement-connection", WorkdirSessionCapabilities::ALL));
    assert!(opener.open(request.clone()).is_err());
    let fresh = opener
        .open(WorkdirAttachmentSessionRequest {
            expected_connection_id: None,
            ..request
        })
        .unwrap();
    assert_eq!(
        fresh.attachment_connection_id(),
        Some("replacement-connection")
    );
    assert_eq!(client.operations.load(Ordering::SeqCst), 0);
}

#[test]
fn opener_preserves_inventory_denial_transport_and_invalid_response_without_provider_prose() {
    let request = || WorkdirAttachmentSessionRequest {
        alias: WorkdirAttachmentAlias::new("checkout").unwrap(),
        working_directory_id: "workdir".into(),
        expected_connection_id: None,
        capabilities: WorkdirSessionCapabilities::ALL,
        environment: None,
    };
    for (status, body, media, denial, invalid) in [
        (
            401,
            r#"{"error":"Unauthorized","message":"secret-provider-prose"}"#,
            Some("application/json"),
            true,
            false,
        ),
        (
            403,
            r#"{"error":"Forbidden","message":"secret-provider-prose"}"#,
            Some("application/json"),
            true,
            false,
        ),
        (
            500,
            r#"{"error":"Internal","message":"secret-provider-prose"}"#,
            Some("application/json"),
            false,
            false,
        ),
        (
            403,
            "secret-provider-prose",
            Some("application/json"),
            false,
            true,
        ),
        (
            403,
            r#"{"error":"Forbidden","message":"secret-provider-prose"}"#,
            None,
            false,
            true,
        ),
        (
            200,
            "secret-provider-prose",
            Some("application/json"),
            false,
            false,
        ),
    ] {
        let client = Arc::new(RecordingWorkspaceClient::new(vec![WorkspaceResponse {
            status,
            body: body.into(),
            content_type: media.map(str::to_owned),
        }]));
        let error = WorkspaceAttachmentOpener::new(client.clone())
            .open(request())
            .unwrap_err();
        assert_eq!(
            matches!(error.classification_source(), WorkdirError::Denied(_)),
            denial
        );
        if !denial {
            assert!(matches!(
                error.classification_source(),
                WorkdirError::Transport(_)
            ));
        }
        if invalid {
            assert_eq!(
                error.failure_reason(),
                Some(workdir::WorkdirFailureReason::HttpResponseInvalid)
            );
        }
        assert!(!error.to_string().contains("secret-provider-prose"));
        assert_eq!(client.requests().len(), 1);
    }
    let client = Arc::new(RecordingWorkspaceClient::new(Vec::new()));
    assert!(matches!(
        WorkspaceAttachmentOpener::new(client).open(request()),
        Err(WorkdirError::Transport(_))
    ));
}
