//! Connection tests for the model-visible Tools installed by the Controller.
//! Real Worker registration, Bash collection, retained views, alias routing and local
//! filesystem policy stay connected. Model transport is substituted; one case checks actual
//! Engine requests with production provider serializers. A forwarding
//! local-provider wrapper counts file operations without replacing their implementation.
//! These are ordinary worker crate tests; each case owns its temporary files and commands.

use super::*;
use agen::llm_client::{ClientError, Request};
use agen::tool::{Tool, ToolError, ToolExecutionContext, ToolMeta, ToolOutput};
use serde_json::{Value, json};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize};
use tempfile::TempDir;
use tools::bash_output::BashOutputView;
use workdir::*;

#[derive(Clone)]
struct UnusedModel;

#[async_trait::async_trait]
impl LlmClient for UnusedModel {
    fn clone_boxed(&self) -> Box<dyn LlmClient> {
        Box::new(self.clone())
    }

    async fn stream(
        &self,
        request: Request,
    ) -> Result<
        Pin<
            Box<
                dyn futures::Stream<Item = Result<agen::llm_client::event::Event, ClientError>>
                    + Send,
            >,
        >,
        ClientError,
    > {
        use agen::llm_client::event::{Event as ModelEvent, ResponseStatus, StatusEvent};
        use agen::llm_client::scheme::{
            Scheme, anthropic::AnthropicScheme, openai_chat::OpenAIScheme,
            openai_responses::OpenAIResponsesScheme,
        };
        let anthropic = AnthropicScheme::new();
        let chat = OpenAIScheme::new();
        let responses = OpenAIResponsesScheme::new();
        for body in [
            anthropic.build_request_body("test", &request, &anthropic.default_capability()),
            chat.build_request_body("test", &request, &chat.default_capability()),
            responses.build_request_body("test", &request, &responses.default_capability()),
        ] {
            let tool = body["tools"]
                .as_array()
                .unwrap()
                .iter()
                .find(|tool| tool["name"] == "Read" || tool["function"]["name"] == "Read")
                .unwrap();
            let schema = [
                &tool["input_schema"],
                &tool["parameters"],
                &tool["function"]["parameters"],
            ]
            .into_iter()
            .find(|v| v.is_object())
            .unwrap();
            assert_eq!(schema["type"], "object", "{body}");
            for property in ["source", "file_path", "target_workdir", "offset", "limit"] {
                assert!(
                    schema["properties"][property].is_object(),
                    "missing {property}: {schema}"
                );
            }
            let validator = jsonschema::validator_for(schema).unwrap();
            assert!(validator.is_valid(&json!({"file_path":"a"})));
            assert!(validator.is_valid(
                &json!({"source":{"kind":"bash_output","output_id":"retained","stream":"stdout"}})
            ));
            assert!(!validator.is_valid(&json!({"source":{"kind":"bash_output","output_id":"retained","stream":"stdout"},"file_path":"a"})));
        }
        Ok(Box::pin(futures::stream::iter(
            [
                ModelEvent::text_block_start(0),
                ModelEvent::text_delta(0, "schema-checked"),
                ModelEvent::text_block_stop(0, None),
                ModelEvent::Status(StatusEvent {
                    status: ResponseStatus::Completed,
                }),
            ]
            .into_iter()
            .map(Ok),
        )))
    }
}

type TestWorker = Worker<UnusedModel, crate::internal_worker::EphemeralSessionStore>;

async fn worker_with_router(
    router: Arc<WorkdirSessionRouter>,
    filesystem: bool,
    bash: bool,
) -> TestWorker {
    let mut manifest = manifest::WorkerManifest::from_toml(
        "[worker]\nname = 'bash-read-connection'\n[model]\nscheme = 'anthropic'\nmodel_id = 'test'\n[engine]\n[scope]\n",
    )
    .unwrap();
    manifest.worker.mode = manifest::WorkerMode::Tools;
    manifest.feature.filesystem.enabled = filesystem;
    manifest.feature.bash.enabled = bash;
    manifest.feature.workdir_catalog.enabled = false;
    let engine =
        agen::Engine::<_, agen::state::Mutable, crate::SessionHistoryMetadata>::new_annotated(
            UnusedModel,
        );
    let mut worker = Worker::new(
        manifest,
        engine,
        crate::internal_worker::EphemeralSessionStore::default(),
        crate::worker::WorkerWorkspaceContext::no_workspace(),
        crate::worker::WorkerFilesystemAuthority::None,
        manifest::Scope::empty(),
    )
    .await
    .unwrap();
    worker.disable_manifest_lifecycle_features();
    worker.bind_workdir_sessions(router);
    worker.set_system_prompt_template(
        crate::SystemPromptTemplate::parse("default", crate::PromptCatalogSource::builtins_only())
            .unwrap(),
    );
    worker
}

fn registered_tool<C: LlmClient + 'static, St: Store>(
    worker: &Worker<C, St>,
    name: &str,
) -> (ToolMeta, Arc<dyn Tool>) {
    let server = worker.engine().tool_server_handle();
    server.flush_pending();
    server
        .get_tool(name)
        .unwrap_or_else(|| panic!("{name} was not registered"))
}

async fn execute<C: LlmClient + 'static, St: Store>(
    worker: &Worker<C, St>,
    name: &str,
    input: Value,
) -> Result<ToolOutput, ToolError> {
    let (_, tool) = registered_tool(worker, name);
    tokio::time::timeout(
        Duration::from_secs(20),
        tool.execute(&input.to_string(), ToolExecutionContext::direct()),
    )
    .await
    .expect("registered Tool exceeded the test deadline")
}

fn output_json(output: ToolOutput) -> Value {
    serde_json::from_str(&output.content.unwrap()).unwrap()
}

fn read_input(source: &Value, offset: usize, limit: usize) -> Value {
    // The value returned by Bash is copied verbatim, not parsed as a virtual path
    // or supplemented with an attachment alias.
    json!({"source":source.clone(), "offset":offset, "limit":limit})
}

fn assert_output_read_error(error: ToolError) {
    let diagnostic = match &error {
        ToolError::ExecutionFailure(output) => format!(
            "{}\n{}",
            output.summary,
            output.content.as_deref().unwrap_or_default()
        ),
        _ => error.to_string(),
    };
    assert!(!diagnostic.contains("transport"), "{diagnostic}");
    assert!(
        !diagnostic.contains("target_workdir_required"),
        "{diagnostic}"
    );
    assert!(!diagnostic.contains("no_workdir_attached"), "{diagnostic}");
}

#[derive(Debug)]
struct CountedLocal {
    local: LocalWorkdirSession,
    file_operations: AtomicUsize,
    command_starts: AtomicUsize,
}

impl CountedLocal {
    fn new(root: &Path, capabilities: WorkdirSessionCapabilities) -> Arc<Self> {
        std::fs::create_dir_all(root.join("allowed")).unwrap();
        for name in ["legacy.txt", "typed.txt", "shared.txt"] {
            std::fs::write(root.join("allowed").join(name), "first\n雪 needle\nlast\n").unwrap();
        }
        std::fs::write(root.join("blocked.txt"), "outside-readable-scope\n").unwrap();
        Arc::new(Self {
            local: LocalWorkdirSession::materialized_bound(
                Workdir::new(root.display().to_string()),
                root.to_path_buf(),
                root.to_path_buf(),
                manifest::SharedScope::new(
                    manifest::Scope::writable(root.join("allowed")).unwrap(),
                ),
                capabilities,
            )
            .with_command_host(workdir::CommandHost::unconfined())
            .unwrap(),
            file_operations: AtomicUsize::new(0),
            command_starts: AtomicUsize::new(0),
        })
    }

    fn count_file_operation(&self) {
        self.file_operations.fetch_add(1, Ordering::SeqCst);
    }
}

#[async_trait::async_trait]
impl WorkdirSession for CountedLocal {
    fn workdir(&self) -> &Workdir {
        self.local.workdir()
    }
    fn capabilities(&self) -> WorkdirSessionCapabilities {
        self.local.capabilities()
    }
    fn environment(&self) -> WorkdirSessionEnvironment {
        self.local.environment()
    }
    async fn stat(&self, request: StatRequest) -> Result<StatResult, WorkdirError> {
        self.count_file_operation();
        self.local.stat(request).await
    }
    async fn read(&self, request: ReadRequest) -> Result<ReadResult, WorkdirError> {
        self.count_file_operation();
        self.local.read(request).await
    }
    async fn read_bytes(&self, request: ReadBytesRequest) -> Result<ReadBytesResult, WorkdirError> {
        self.count_file_operation();
        self.local.read_bytes(request).await
    }
    async fn write(&self, request: WriteRequest) -> Result<WriteResult, WorkdirError> {
        self.count_file_operation();
        self.local.write(request).await
    }
    async fn edit(&self, request: EditRequest) -> Result<EditResult, WorkdirError> {
        self.count_file_operation();
        self.local.edit(request).await
    }
    async fn list(&self, request: ListRequest) -> Result<ListResult, WorkdirError> {
        self.count_file_operation();
        self.local.list(request).await
    }
    async fn glob(&self, request: GlobRequest) -> Result<GlobResult, WorkdirError> {
        self.count_file_operation();
        self.local.glob(request).await
    }
    async fn grep(&self, request: GrepRequest) -> Result<GrepResult, WorkdirError> {
        self.count_file_operation();
        self.local.grep(request).await
    }
    async fn checkout_observe(
        &self,
        path: WorkdirPath,
    ) -> Result<CheckoutObservation, WorkdirError> {
        self.count_file_operation();
        self.local.checkout_observe(path).await
    }
    async fn checkout_execute(
        &self,
        request: CheckoutRequest,
    ) -> Result<CheckoutResult, WorkdirError> {
        self.count_file_operation();
        self.local.checkout_execute(request).await
    }
    async fn start_command(&self, request: CommandRequest) -> Result<CommandHandle, WorkdirError> {
        self.command_starts.fetch_add(1, Ordering::SeqCst);
        self.local.start_command(request).await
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
    fn subscribe_command_events(&self) -> Option<broadcast::Receiver<CommandEvent>> {
        self.local.subscribe_command_events()
    }
    fn command_snapshot(&self) -> Vec<CommandSnapshot> {
        self.local.command_snapshot()
    }
    async fn close(&self) -> Result<(), WorkdirError> {
        self.local.close().await
    }
}

fn attach(router: &WorkdirSessionRouter, alias: &str, provider: Arc<CountedLocal>) {
    router
        .attach(WorkdirAttachmentAlias::new(alias).unwrap(), provider)
        .unwrap();
}

// The caller-path and file-compatibility cases use full Controller initialization.
// Capability and lineage cases call the same production registrar with its
// inherited-service inputs, unavailable in the fresh-controller constructor.
async fn register_with_view(
    root: &Path,
    router: Arc<WorkdirSessionRouter>,
    view: BashOutputView,
    filesystem: bool,
    bash: bool,
) -> (TestWorker, Arc<SpawnedWorkerRegistry>) {
    let mut worker = worker_with_router(router.clone(), filesystem, bash).await;
    let registry = SpawnedWorkerRegistry::new_for_internal_services();
    registry.inherit_bash_output(view);
    register_worker_tools(
        &mut worker,
        root.to_path_buf(),
        registry.clone(),
        None,
        Some(WorkdirToolBrokerRouter::new(router)),
    )
    .await
    .unwrap();
    (worker, registry)
}

#[tokio::test]
async fn registered_bash_sources_read_both_streams_without_provider_files_after_detach() {
    let root = TempDir::new().unwrap();
    let router = Arc::new(WorkdirSessionRouter::new());
    // Registration starts without attachments; the retained Read surface must not
    // depend on the attachment inventory at initialization.
    let worker = worker_with_router(router.clone(), true, true).await;
    let initialized = WorkerController::initialize(worker, root.path(), None)
        .await
        .unwrap();
    let worker = &initialized.worker;
    let source = CountedLocal::new(&root.path().join("source"), WorkdirSessionCapabilities::ALL);
    let decoy = CountedLocal::new(&root.path().join("decoy"), WorkdirSessionCapabilities::ALL);
    attach(&router, "source", source.clone());
    attach(&router, "decoy", decoy.clone());

    let result = output_json(execute(worker, "Bash", json!({
        "target_workdir":"source", "cwd":"allowed", "timeout":10,
        "command":"for ((i=0;i<2000;i++)); do printf 'out-%04d 雪\\n' \"$i\"; printf 'err-%04d 雪\\n' \"$i\" >&2; done"
    })).await.unwrap());
    assert_eq!(result["output"]["terminal"]["exit_code"], 0);
    assert_eq!(result["output"]["terminal"]["transport_complete"], true);
    assert_eq!(result["preview_omitted"], true);
    let (meta, _) = registered_tool(worker, "Read");
    let validator = jsonschema::validator_for(&meta.input_schema).unwrap();
    for (stream, prefix) in [("stdout", "out"), ("stderr", "err")] {
        let source_value = &result[format!("{stream}_source")];
        assert_eq!(
            source_value,
            &json!({
                "kind":"bash_output", "output_id":result["output"]["id"], "stream":stream
            })
        );
        assert!(
            !result[format!("{stream}_preview")]
                .as_str()
                .unwrap()
                .contains(&format!("{prefix}-1700"))
        );
        let input = read_input(source_value, 1700, 2);
        assert!(validator.is_valid(&input), "{input}: {}", meta.input_schema);
        let body = execute(worker, "Read", input)
            .await
            .unwrap()
            .content
            .unwrap();
        assert!(body.contains(&format!("1701\t{prefix}-1700 雪")), "{body}");
        assert!(body.contains(&format!("1702\t{prefix}-1701 雪")), "{body}");
        assert!(!body.contains(&format!("{prefix}-1699")), "{body}");
        assert!(!body.contains(&format!("{prefix}-1702")), "{body}");
    }
    for input in [
        json!({"source":result["stdout_source"], "target_workdir":"source", "file_path":"allowed/legacy.txt"}),
        json!({"source":{"kind":"bash_output", "output_id":result["output"]["id"], "stream":"order"}}),
        json!({"source":{"kind":"retained_file", "file_path":"allowed/legacy.txt"}}),
    ] {
        assert!(
            !validator.is_valid(&input),
            "schema accepted ambiguous/invalid source: {input}"
        );
        assert!(
            execute(worker, "Read", input.clone()).await.is_err(),
            "parser accepted {input}"
        );
    }
    // End the original provider connection while an unrelated alias remains,
    // then remove the last alias. Neither state may reselect the output owner.
    for alias in ["source", "decoy"] {
        router
            .detach(&WorkdirAttachmentAlias::new(alias).unwrap())
            .await
            .unwrap();
        for (stream, prefix) in [("stdout", "out"), ("stderr", "err")] {
            let body = execute(
                worker,
                "Read",
                read_input(&result[format!("{stream}_source")], 1999, 1),
            )
            .await
            .unwrap()
            .content
            .unwrap();
            assert!(body.contains(&format!("2000\t{prefix}-1999 雪")), "{body}");
        }
    }
    assert!(router.is_empty());
    assert_eq!(source.command_starts.load(Ordering::SeqCst), 1);
    assert_eq!(decoy.command_starts.load(Ordering::SeqCst), 0);
    assert_eq!(source.file_operations.load(Ordering::SeqCst), 0);
    assert_eq!(decoy.file_operations.load(Ordering::SeqCst), 0);
    assert_output_read_error(
        execute(
            worker,
            "Read",
            read_input(
                &json!({
                    "kind":"bash_output", "output_id":"unknown-output", "stream":"stdout"
                }),
                0,
                1,
            ),
        )
        .await
        .unwrap_err(),
    );
}

#[tokio::test]
async fn registered_workdir_sources_preserve_scope_alias_selection_and_edit_read_history() {
    let root = TempDir::new().unwrap();
    let router = Arc::new(WorkdirSessionRouter::new());
    let source_root = root.path().join("source");
    let source = CountedLocal::new(&source_root, WorkdirSessionCapabilities::ALL);
    let decoy = CountedLocal::new(&root.path().join("decoy"), WorkdirSessionCapabilities::ALL);
    attach(&router, "source", source.clone());
    attach(&router, "decoy", decoy.clone());
    let initialized = WorkerController::initialize(
        worker_with_router(router.clone(), true, true).await,
        root.path(),
        None,
    )
    .await
    .unwrap();
    let worker = &initialized.worker;
    let (meta, _) = registered_tool(worker, "Read");
    let validator = jsonschema::validator_for(&meta.input_schema).unwrap();
    for (name, typed) in [("legacy.txt", false), ("typed.txt", true)] {
        let path = format!("allowed/{name}");
        let edit = json!({"target_workdir":"source", "file_path":path,
            "old_string":"雪 needle", "new_string":"changed"});
        assert!(execute(worker, "Edit", edit.clone()).await.is_err());
        let input = if typed {
            json!({"source":{"kind":"workdir", "target_workdir":"source", "file_path":path}, "offset":1, "limit":1})
        } else {
            json!({"target_workdir":"source", "file_path":path, "offset":1, "limit":1})
        };
        assert!(validator.is_valid(&input), "{input}");
        let body = execute(worker, "Read", input)
            .await
            .unwrap()
            .content
            .unwrap();
        assert!(body.contains("2\t雪 needle"), "{body}");
        let mut wrong_attachment = edit.clone();
        wrong_attachment["target_workdir"] = json!("decoy");
        assert!(execute(worker, "Edit", wrong_attachment).await.is_err());
        execute(worker, "Edit", edit).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(source_root.join(path)).unwrap(),
            "first\nchanged\nlast\n"
        );
    }
    assert!(source.file_operations.load(Ordering::SeqCst) >= 4);
    assert_eq!(decoy.file_operations.load(Ordering::SeqCst), 0);
    for input in [
        json!({"target_workdir":"source", "file_path":"blocked.txt"}),
        json!({"source":{"kind":"workdir", "target_workdir":"source", "file_path":"blocked.txt"}}),
    ] {
        let error = execute(worker, "Read", input).await.unwrap_err();
        let ToolError::ExecutionFailure(output) = error else {
            panic!("scope rejection must retain its Workdir classification: {error:?}");
        };
        let report: Value = serde_json::from_str(output.content.as_deref().unwrap()).unwrap();
        assert_eq!(report["failure"]["domain"], "workdir");
        assert_eq!(
            report["failure"]["details"]["classification"],
            "out_of_scope"
        );
        assert!(!output.content.unwrap().contains("outside-readable-scope"));
    }
    // Both input forms must reject an ambiguous attachment instead of using the
    // last provider read. Tagged source does not weaken ordinary routing rules.
    for input in [
        json!({"file_path":"allowed/shared.txt"}),
        json!({"source":{"kind":"workdir", "file_path":"allowed/shared.txt"}}),
    ] {
        assert!(
            execute(worker, "Read", input)
                .await
                .unwrap_err()
                .to_string()
                .contains("target_workdir_required")
        );
    }
    router
        .detach(&WorkdirAttachmentAlias::new("decoy").unwrap())
        .await
        .unwrap();
    for input in [
        json!({"file_path":"allowed/shared.txt"}),
        json!({"source":{"kind":"workdir", "file_path":"allowed/shared.txt"}}),
    ] {
        assert!(validator.is_valid(&input), "{input}");
        assert!(
            execute(worker, "Read", input)
                .await
                .unwrap()
                .content
                .unwrap()
                .contains("雪 needle")
        );
    }
    router.close_all().await.unwrap();
}

#[tokio::test]
async fn attachment_read_does_not_enable_disabled_command_output_or_workdir_read() {
    let root = TempDir::new().unwrap();
    for (filesystem, bash, expected_read) in [
        (true, true, true),
        (true, false, false),
        (false, true, false),
    ] {
        let router = Arc::new(WorkdirSessionRouter::new());
        let provider = CountedLocal::new(
            &root.path().join(format!("{filesystem}-{bash}")),
            WorkdirSessionCapabilities::COMMAND_ONLY,
        );
        attach(&router, "command", provider.clone());
        let (worker, _registry) = register_with_view(
            root.path(),
            router.clone(),
            BashOutputView::new(),
            filesystem,
            bash,
        )
        .await;
        let server = worker.engine().tool_server_handle();
        server.flush_pending();
        assert!(server.get_tool("Read").is_some());
        if expected_read {
            let result = output_json(execute(&worker, "Bash", json!({"cwd":"allowed", "command":"printf command-only-evidence", "timeout":10})).await.unwrap());
            assert!(
                execute(&worker, "Read", read_input(&result["stdout_source"], 0, 1))
                    .await
                    .unwrap()
                    .content
                    .unwrap()
                    .contains("command-only-evidence")
            );
            assert!(
                execute(
                    &worker,
                    "Read",
                    json!({"source":{"kind":"workdir", "file_path":"allowed/legacy.txt"}})
                )
                .await
                .is_err()
            );
        } else {
            assert_output_read_error(
                execute(
                    &worker,
                    "Read",
                    json!({"source":{"kind":"bash_output", "output_id":"unavailable", "stream":"stdout"}}),
                )
                .await
                .unwrap_err(),
            );
            assert!(
                execute(&worker, "Read", json!({"file_path":"allowed/legacy.txt"}))
                    .await
                    .is_err()
            );
        }
        assert_eq!(provider.file_operations.load(Ordering::SeqCst), 0);
        router.close_all().await.unwrap();
    }
}

#[tokio::test]
async fn registered_read_rechecks_output_lineage_revocation_restore_and_retention() {
    let root = TempDir::new().unwrap();
    let router = Arc::new(WorkdirSessionRouter::new());
    let provider = CountedLocal::new(&root.path().join("source"), WorkdirSessionCapabilities::ALL);
    attach(&router, "source", provider.clone());
    let view = BashOutputView::new();
    let lease = Arc::new(AtomicBool::new(true));
    let child_view = view.child({
        let lease = lease.clone();
        Arc::new(move || lease.load(Ordering::Acquire))
    });
    let (parent, _parent_registry) =
        register_with_view(root.path(), router.clone(), view.clone(), true, true).await;
    let (child, _child_registry) =
        register_with_view(root.path(), router.clone(), child_view, true, true).await;
    let result = output_json(
        execute(
            &child,
            "Bash",
            json!({"cwd":"allowed", "command":"printf child-evidence", "timeout":10}),
        )
        .await
        .unwrap(),
    );
    let input = read_input(&result["stdout_source"], 0, 1);
    for worker in [&parent, &child] {
        assert!(
            execute(worker, "Read", input.clone())
                .await
                .unwrap()
                .content
                .unwrap()
                .contains("child-evidence")
        );
    }
    let (sibling, _sibling_registry) = register_with_view(
        root.path(),
        router.clone(),
        view.child(Arc::new(|| true)),
        true,
        true,
    )
    .await;
    // A fresh root uses the same incarnation boundary as restore: it cannot
    // reconstruct retained output authority from an old source value.
    let (restored, _restored_registry) = register_with_view(
        root.path(),
        router.clone(),
        BashOutputView::new(),
        true,
        true,
    )
    .await;
    for worker in [&sibling, &restored] {
        assert_output_read_error(execute(worker, "Read", input.clone()).await.unwrap_err());
    }
    lease.store(false, Ordering::Release);
    assert_output_read_error(execute(&child, "Read", input.clone()).await.unwrap_err());
    assert!(execute(&parent, "Read", input.clone()).await.is_ok());
    // Time is advanced only after real pipe collection has completed. Terminal
    // expiry is checked at the registered Read boundary without a real-time wait.
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(3601)).await;
    assert_output_read_error(execute(&parent, "Read", input.clone()).await.unwrap_err());
    tokio::time::resume();
    let fresh = output_json(
        execute(
            &parent,
            "Bash",
            json!({
                "cwd":"allowed", "command":"printf before-root-teardown", "timeout":10
            }),
        )
        .await
        .unwrap(),
    );
    let fresh_input = read_input(&fresh["stdout_source"], 0, 1);
    assert!(execute(&parent, "Read", fresh_input.clone()).await.is_ok());
    view.revoke();
    assert_output_read_error(execute(&parent, "Read", fresh_input).await.unwrap_err());
    assert_eq!(provider.file_operations.load(Ordering::SeqCst), 0);
    router.close_all().await.unwrap();
}

#[tokio::test]
async fn controller_shutdown_and_real_worker_restore_do_not_revive_old_sources() {
    let root = TempDir::new().unwrap();
    let router = Arc::new(WorkdirSessionRouter::new());
    let provider = CountedLocal::new(&root.path().join("source"), WorkdirSessionCapabilities::ALL);
    attach(&router, "source", provider.clone());
    let initialized = WorkerController::initialize(
        worker_with_router(router, true, true).await,
        root.path(),
        None,
    )
    .await
    .unwrap();
    let result = output_json(
        execute(
            &initialized.worker,
            "Bash",
            json!({
                "cwd":"allowed", "command":"printf before-shutdown", "timeout":10
            }),
        )
        .await
        .unwrap(),
    );
    let input = read_input(&result["stdout_source"], 0, 1);
    let (_, old_read) = registered_tool(&initialized.worker, "Read");
    assert!(
        old_read
            .execute(&input.to_string(), Default::default())
            .await
            .is_ok()
    );
    let session = initialized.worker.session_id();
    let segment = initialized.worker.segment_id();
    let manifest = initialized.worker.manifest().clone();
    let store = initialized.worker.store().clone();
    let (handle, stopped, task) = initialized.publish().await.unwrap();
    handle
        .send_host_command(protocol::WorkerCommandKind::Shutdown)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(20), stopped)
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(20), task)
        .await
        .unwrap()
        .unwrap();
    assert_output_read_error(
        old_read
            .execute(&input.to_string(), Default::default())
            .await
            .unwrap_err(),
    );
    drop(handle);
    let mut restored =
        Worker::<Box<dyn LlmClient>, _>::restore_from_manifest_with_context_and_model_client(
            session,
            segment,
            manifest,
            store,
            crate::PromptCatalogSource::builtins_only(),
            crate::worker::WorkerWorkspaceContext::no_workspace(),
            crate::worker::WorkerFilesystemAuthority::None,
            Some(Box::new(UnusedModel)),
        )
        .await
        .unwrap();
    restored.disable_manifest_lifecycle_features();
    let router = Arc::new(WorkdirSessionRouter::new());
    let new_provider = CountedLocal::new(
        &root.path().join("new-source"),
        WorkdirSessionCapabilities::ALL,
    );
    attach(&router, "source", new_provider.clone());
    restored.bind_workdir_sessions(router);
    let initialized =
        WorkerController::initialize_restored(restored, &root.path().join("restored/run"))
            .await
            .unwrap();
    assert_output_read_error(
        execute(&initialized.worker, "Read", input.clone())
            .await
            .unwrap_err(),
    );
    let new_result = output_json(
        execute(
            &initialized.worker,
            "Bash",
            json!({
                "cwd":"allowed", "command":"printf after-restore", "timeout":10
            }),
        )
        .await
        .unwrap(),
    );
    assert_ne!(result["stdout_source"], new_result["stdout_source"]);
    assert!(
        execute(
            &initialized.worker,
            "Read",
            read_input(&new_result["stdout_source"], 0, 1)
        )
        .await
        .unwrap()
        .content
        .unwrap()
        .contains("after-restore")
    );
    assert_output_read_error(
        execute(&initialized.worker, "Read", input)
            .await
            .unwrap_err(),
    );
    assert_eq!(provider.file_operations.load(Ordering::SeqCst), 0);
    assert_eq!(new_provider.file_operations.load(Ordering::SeqCst), 0);
    let (handle, stopped, task) = initialized.publish().await.unwrap();
    handle
        .send_host_command(protocol::WorkerCommandKind::Shutdown)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(20), stopped)
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(20), task)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn disabled_bash_does_not_expose_inherited_output_through_file_read() {
    let root = TempDir::new().unwrap();
    let router = Arc::new(WorkdirSessionRouter::new());
    let provider = CountedLocal::new(&root.path().join("source"), WorkdirSessionCapabilities::ALL);
    attach(&router, "source", provider.clone());
    let view = BashOutputView::new();
    let (enabled, _enabled_registry) =
        register_with_view(root.path(), router.clone(), view.clone(), true, true).await;
    let result = output_json(
        execute(
            &enabled,
            "Bash",
            json!({
                "cwd":"allowed", "command":"printf enabled-evidence", "timeout":10
            }),
        )
        .await
        .unwrap(),
    );
    let (disabled, _disabled_registry) =
        register_with_view(root.path(), router.clone(), view, true, false).await;
    let input = read_input(&result["stdout_source"], 0, 1);
    assert!(execute(&enabled, "Read", input.clone()).await.is_ok());
    assert_output_read_error(execute(&disabled, "Read", input).await.unwrap_err());
    let server = disabled.engine().tool_server_handle();
    server.flush_pending();
    assert!(server.get_tool("Bash").is_none());
    assert_eq!(provider.file_operations.load(Ordering::SeqCst), 0);
    router.close_all().await.unwrap();
}

#[tokio::test]
async fn registered_read_schema_reaches_engine_and_provider_wire_as_an_object() {
    let root = TempDir::new().unwrap();
    let router = Arc::new(WorkdirSessionRouter::new());
    let mut initialized = WorkerController::initialize(
        worker_with_router(router, true, true).await,
        root.path(),
        None,
    )
    .await
    .unwrap();
    // Unlike direct Tool invocation, this exercises Engine request construction
    // and all three production provider serializers in the checking model above.
    initialized
        .worker
        .run_text("check the registered Tool request schema")
        .await
        .unwrap();
}
