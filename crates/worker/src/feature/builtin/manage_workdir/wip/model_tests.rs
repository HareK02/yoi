//! Model-facing Inspect/Invoke integration through real WIP Client/Host, management Feature,
//! Local sessions wrapped in production authorized_workdir, checkout/config projections.
//! Only WorkspaceClient transport/Backend ledger is substituted; Backend persistence/authorization
//! is not reimplemented or certified here. Selected Entries come from published return declarations,
//! not result field names or path concatenation. This module belongs to the WIP binding test scope.
use super::*;
use crate::feature::builtin::manage_workdir::{ManageWorkdirFeature, wip::tests::CatalogClient};
use crate::feature::builtin::workspace_config::WorkspaceConfigFeature;
use crate::worker::{
    WorkspaceClient, WorkspaceClientError, WorkspaceRequest, WorkspaceRequestMethod,
    WorkspaceResponse,
};
use std::sync::atomic::{AtomicBool, AtomicUsize};
use tempfile::TempDir;
use workdir::{LocalWorkdirSession, WorkdirSessionCapabilities, WorkdirSessionHandle};

#[path = "counted_session.rs"]
mod counted_session;

#[derive(Debug)]
struct ContentClient {
    catalog: Arc<CatalogClient>,
    reference_unavailable: AtomicBool,
    content_denied: AtomicBool,
    content_read_checks: AtomicUsize,
    content_observations: AtomicUsize,
    content_reads: AtomicUsize,
}
impl WorkspaceClient for ContentClient {
    fn workspace_id(&self) -> Option<&str> {
        Some("test-workspace")
    }
    fn kind(&self) -> &str {
        "workdir-model-transport"
    }
    fn is_available(&self) -> bool {
        true
    }
    fn execute(
        &self,
        request: WorkspaceRequest,
    ) -> Result<WorkspaceResponse, WorkspaceClientError> {
        if request.path.ends_with("/authorization/bound-check")
            && self.reference_unavailable.load(Ordering::SeqCst)
            && request
                .body
                .as_deref()
                .unwrap()
                .contains("workdir.attachment.read")
        {
            return Ok(WorkspaceResponse {
                content_type: None,
                status: 403,
                body: "denied".into(),
            });
        }
        assert!(
            !request.path.ends_with("/workdir-session/operations"),
            "Worker tests must not implement execution transport"
        );
        if request.path.ends_with("/authorization/check") {
            let auth: server_api::authorization::OperationAuthorizationRequest =
                serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
            if matches!(
                auth.operation.as_str(),
                "filesystem.read" | "filesystem.write"
            ) {
                if auth.operation == "filesystem.read" {
                    self.content_read_checks.fetch_add(1, Ordering::SeqCst);
                }
                if self.content_denied.load(Ordering::SeqCst) {
                    return Ok(WorkspaceResponse {
                        content_type: None,
                        status: 403,
                        body: "denied".into(),
                    });
                }
            }
        }
        if request.path.contains("/workspace-config/") {
            self.catalog
                .state
                .lock()
                .unwrap()
                .requests
                .push(request.clone());
            let input: Json = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
            let current = self
                .catalog
                .state
                .lock()
                .unwrap()
                .config_current
                .clone()
                .unwrap();
            if input["connection_id"] != current["connection_id"]
                || self.content_denied.load(Ordering::SeqCst)
            {
                return Ok(WorkspaceResponse {
                    content_type: None,
                    status: 403,
                    body: "denied".into(),
                });
            }
            let file = "main.dcdl";
            let text = "model = fixture\n";
            let digest = config_source::digest_bytes(text.as_bytes());
            let validator =
                |path: &str| format!("{}:{path}", current["connection_id"].as_str().unwrap());
            if request.path.ends_with("/observe") {
                let input: server_api::WorkspaceConfigObserveRequest =
                    serde_json::from_value(input).unwrap();
                let nodes = ["", file]
                    .into_iter()
                    .filter(|path| {
                        input.paths.iter().any(|selected| {
                            selected == path || selected.is_empty() && input.depth > 0
                        })
                    })
                    .map(|path| server_api::WorkspaceConfigNode {
                        path: path.into(),
                        kind: if path.is_empty() {
                            server_api::WorkspaceConfigNodeKind::Directory
                        } else {
                            server_api::WorkspaceConfigNodeKind::File
                        },
                        validator: validator(path),
                        digest: (!path.is_empty()).then(|| digest.clone()),
                        content_type: (!path.is_empty())
                            .then_some(server_api::ConfigContentType::Decodal),
                        operations: if path.is_empty() {
                            vec![]
                        } else {
                            vec!["read".into()]
                        },
                    })
                    .collect();
                return Ok(reply(&server_api::WorkspaceConfigObserveResponse {
                    connection_id: current["connection_id"].as_str().unwrap().into(),
                    validator: validator(""),
                    digest,
                    entrypoints: vec![file.into()],
                    nodes,
                }));
            }
            assert!(request.path.ends_with("/read"));
            let input: server_api::WorkspaceConfigReadRequest =
                serde_json::from_value(input).unwrap();
            assert_eq!(input.path, file);
            assert_eq!(input.validator, validator(file));
            return Ok(reply(&server_api::WorkspaceConfigReadResponse {
                path: input.path,
                validator: validator(file),
                content: text.into(),
                digest,
                content_type: server_api::ConfigContentType::Decodal,
            }));
        }
        self.catalog.execute(request)
    }
}
fn reply(value: &impl serde::Serialize) -> WorkspaceResponse {
    WorkspaceResponse {
        content_type: None,
        status: 200,
        body: serde_json::to_string(value).unwrap(),
    }
}

#[derive(Debug)]
struct LocalOpener {
    root: std::path::PathBuf,
    client: Arc<ContentClient>,
}
impl workdir::WorkdirAttachmentSessionOpener for LocalOpener {
    fn open(
        &self,
        request: workdir::WorkdirAttachmentSessionRequest,
    ) -> Result<WorkdirSessionHandle, workdir::WorkdirError> {
        let connection_id = request
            .expected_connection_id
            .clone()
            .filter(|id| !id.is_empty())
            .ok_or_else(|| {
                workdir::WorkdirError::InvalidArgument("missing attachment connection".into())
            })?;
        if request.environment.is_none()
            || !self
                .client
                .catalog
                .state
                .lock()
                .unwrap()
                .attachments
                .iter()
                .any(|raw| {
                    raw["alias"] == request.alias.as_str()
                        && raw["working_directory_id"] == request.working_directory_id
                        && raw["connection_id"] == connection_id
                })
        {
            return Err(workdir::WorkdirError::Unavailable(
                "attachment fixture changed".into(),
            ));
        }
        let session = Arc::new(LocalWorkdirSession::materialized_bound(
            workdir::Workdir::new(request.working_directory_id.clone()),
            self.root.clone(),
            self.root.clone(),
            manifest::SharedScope::new(manifest::Scope::writable(&self.root).unwrap()),
            request
                .capabilities
                .intersection(WorkdirSessionCapabilities::READ_ONLY),
        ));
        Ok(Arc::new(connected_session::Session {
            inner: Arc::new(counted_session::CountedSession {
                inner: crate::authorized_workdir::authorized_workdir_session(
                    session,
                    self.client.clone(),
                    request.working_directory_id,
                ),
                client: self.client.clone(),
            }),
            connection_id,
        }))
    }
}

// A test Host binds an exact Backend lifetime around the real authorized Local provider.
// This wrapper adds identity only: it does not implement a Workspace execution transport.
mod connected_session {
    use async_trait::async_trait;
    use workdir::*;

    #[derive(Debug)]
    pub(super) struct Session {
        pub(super) inner: WorkdirSessionHandle,
        pub(super) connection_id: String,
    }

    #[async_trait]
    impl WorkdirSession for Session {
        fn workdir(&self) -> &Workdir {
            self.inner.workdir()
        }
        fn capabilities(&self) -> WorkdirSessionCapabilities {
            self.inner.capabilities()
        }
        fn environment(&self) -> WorkdirSessionEnvironment {
            self.inner.environment()
        }
        fn attachment_connection_id(&self) -> Option<&str> {
            Some(&self.connection_id)
        }
        async fn authorize_scope_path(
            &self,
            request: WorkdirScopeAuthorizationRequest,
        ) -> Result<(), WorkdirError> {
            self.inner.authorize_scope_path(request).await
        }
        async fn scope_rules_overlap(
            &self,
            request: WorkdirScopeOverlapRequest,
        ) -> Result<bool, WorkdirError> {
            self.inner.scope_rules_overlap(request).await
        }
        async fn checkout_search(
            &self,
            request: CheckoutSearchRequest,
        ) -> Result<CheckoutSearchResult, WorkdirError> {
            self.inner.checkout_search(request).await
        }
        async fn checkout_observe(
            &self,
            path: WorkdirPath,
        ) -> Result<CheckoutObservation, WorkdirError> {
            self.inner.checkout_observe(path).await
        }
        async fn checkout_execute(
            &self,
            request: CheckoutRequest,
        ) -> Result<CheckoutResult, WorkdirError> {
            self.inner.checkout_execute(request).await
        }
        async fn stat(&self, request: StatRequest) -> Result<StatResult, WorkdirError> {
            self.inner.stat(request).await
        }
        async fn read(&self, request: ReadRequest) -> Result<ReadResult, WorkdirError> {
            self.inner.read(request).await
        }
        async fn read_bytes(
            &self,
            request: ReadBytesRequest,
        ) -> Result<ReadBytesResult, WorkdirError> {
            self.inner.read_bytes(request).await
        }
        async fn write(&self, request: WriteRequest) -> Result<WriteResult, WorkdirError> {
            self.inner.write(request).await
        }
        async fn edit(&self, request: EditRequest) -> Result<EditResult, WorkdirError> {
            self.inner.edit(request).await
        }
        async fn list(&self, request: ListRequest) -> Result<ListResult, WorkdirError> {
            self.inner.list(request).await
        }
        async fn glob(&self, request: GlobRequest) -> Result<GlobResult, WorkdirError> {
            self.inner.glob(request).await
        }
        async fn grep(&self, request: GrepRequest) -> Result<GrepResult, WorkdirError> {
            self.inner.grep(request).await
        }
        async fn start_command(
            &self,
            request: CommandRequest,
        ) -> Result<CommandHandle, WorkdirError> {
            self.inner.start_command(request).await
        }
        async fn command_status(
            &self,
            handle: CommandHandle,
        ) -> Result<CommandStatus, WorkdirError> {
            self.inner.command_status(handle).await
        }
        async fn command_output(
            &self,
            request: CommandOutputRequest,
        ) -> Result<CommandOutput, WorkdirError> {
            self.inner.command_output(request).await
        }
        async fn cancel_command(&self, handle: CommandHandle) -> Result<(), WorkdirError> {
            self.inner.cancel_command(handle).await
        }
        fn subscribe_command_events(
            &self,
        ) -> Option<tokio::sync::broadcast::Receiver<CommandEvent>> {
            self.inner.subscribe_command_events()
        }
        fn command_snapshot(&self) -> Vec<CommandSnapshot> {
            self.inner.command_snapshot()
        }
        async fn close(&self) -> Result<(), WorkdirError> {
            self.inner.close().await
        }
    }
}

struct Fixture {
    _directory: TempDir,
    client: Arc<ContentClient>,
    runtime: Arc<WipRuntime>,
    tools: BTreeMap<String, Arc<dyn Tool>>,
}
impl Fixture {
    fn new(checkout: bool, config: bool) -> Self {
        Self::with_config_content(checkout, config, true)
    }
    fn with_config_content(checkout: bool, config: bool, content: bool) -> Self {
        let directory = TempDir::new().unwrap();
        std::fs::write(directory.path().join("sample.txt"), "isolated content\n").unwrap();
        let client = Arc::new(ContentClient {
            catalog: Arc::new(CatalogClient::default()),
            reference_unavailable: AtomicBool::new(false),
            content_denied: AtomicBool::new(false),
            content_read_checks: AtomicUsize::new(0),
            content_observations: AtomicUsize::new(0),
            content_reads: AtomicUsize::new(0),
        });
        let router = Arc::new(workdir::WorkdirSessionRouter::new().with_attachment_opener(
            Arc::new(LocalOpener {
                root: directory.path().into(),
                client: client.clone(),
            }),
        ));
        let feature = ManageWorkdirFeature::with_child_lifecycle(
            client.clone(),
            router.clone(),
            Arc::new(|| Box::pin(async { Ok(()) })),
            Arc::new(|| {}),
        );
        let mut registry = WipMountRegistry::new();
        if checkout {
            crate::checkout::mount_checkouts(
                &mut registry,
                router,
                tools::Tracker::new(),
                true,
                true,
            )
            .unwrap();
        }
        if config {
            let feature = WorkspaceConfigFeature::for_workspace(client.clone(), true);
            if content {
                crate::feature::builtin::workspace_config::wip::mount_workspace_config_wip(
                    &mut registry,
                    &feature,
                )
                .unwrap();
            } else {
                crate::feature::builtin::workspace_config::wip::mount_workspace_config_attach_wip(
                    &mut registry,
                    &feature,
                )
                .unwrap();
            }
        }
        crate::feature::builtin::manage_workdir::wip::mount_workspace_workdir_wip(
            &mut registry,
            &feature,
            true,
            true,
        )
        .unwrap();
        let runtime =
            Arc::new(WipRuntime::from_mounts(registry, "workdir-model-test".into()).unwrap());
        let tools = wip_tool_definitions(runtime.clone())
            .into_iter()
            .map(|definition| {
                let (meta, tool) = definition();
                (meta.name, tool)
            })
            .collect();
        Self {
            _directory: directory,
            client,
            runtime,
            tools,
        }
    }
    async fn execute(&self, tool: &str, input: Json) -> Result<Json, ToolError> {
        self.tools[tool]
            .execute(&input.to_string(), ToolExecutionContext::direct())
            .await
            .map(|output| serde_json::from_str(output.content.as_deref().unwrap()).unwrap())
    }
    async fn inspect(&self, path: &str) -> Json {
        self.execute("Inspect", json!({"path":path})).await.unwrap()
    }
    async fn request(&self, path: &str, operation: &str, arguments: Json) -> (Json, TypeExpr) {
        let object = self.inspect(path).await;
        for interface in object["interfaces"].as_array().unwrap() {
            let reference = InterfaceReference {
                scope: interface["reference"]["scope"].as_str().unwrap().into(),
                name: interface["reference"]["name"].as_str().unwrap().into(),
            };
            let descriptor = self
                .runtime
                .host
                .fetch_interface_live(&reference)
                .await
                .unwrap()
                .descriptor;
            if let Some(op) = descriptor.operations.iter().find(|op| op.name == operation) {
                let display = self
                    .execute("Inspect", json!({"path":interface["path"]}))
                    .await
                    .unwrap();
                assert_eq!(
                    display["interface_signature"],
                    wip_text_view::render_interface(&wip_text_view::Interface {
                        reference: &reference,
                        descriptor: &descriptor,
                    })
                    .unwrap()
                );
                return (
                    json!({"path":path,"interface":interface["reference"],"operation":operation,"arguments":arguments}),
                    op.returns.r#type.clone(),
                );
            }
        }
        panic!("no published {operation} for {path}")
    }
    async fn invoke(&self, path: &str, operation: &str, arguments: Json) -> (Json, Vec<String>) {
        let (request, ty) = self.request(path, operation, arguments).await;
        let value = self.execute("Invoke", request).await.unwrap();
        let mut entries = Vec::new();
        collect_entries(&ty, &value, &mut entries);
        (value, entries)
    }
    fn writes(&self, suffix: &str) -> usize {
        self.client
            .catalog
            .state
            .lock()
            .unwrap()
            .requests
            .iter()
            .filter(|request| {
                request.method != WorkspaceRequestMethod::Get && request.path.ends_with(suffix)
            })
            .count()
    }
}
fn collect_entries(ty: &TypeExpr, value: &Json, entries: &mut Vec<String>) {
    match ty {
        TypeExpr::Entry => entries.push(value.as_str().expect("Entry wire string").into()),
        TypeExpr::Record { fields } => {
            for field in fields {
                if let Some(value) = value.get(&field.name) {
                    collect_entries(&field.r#type, value, entries);
                }
            }
        }
        TypeExpr::List { items } => {
            for value in value.as_array().unwrap() {
                collect_entries(items, value, entries)
            }
        }
        TypeExpr::Union { cases } => {
            let case = cases
                .iter()
                .find(|case| value["$case"] == case.name)
                .unwrap();
            if let Some(payload) = &case.payload {
                collect_entries(payload, &value["value"], entries);
            }
        }
        // Neither ordinary Strings nor JSON objects containing path-shaped strings are Entries.
        _ => (),
    }
}
fn selected(entries: &[String], root: &str) -> String {
    entries
        .iter()
        .find(|entry| entry.starts_with(root) && entry.as_str() != root)
        .unwrap()
        .clone()
}

#[tokio::test]
async fn model_repository_create_attach_selected_entries_read_and_detach_preserve_workdir() {
    let f = Fixture::new(true, false);
    let (listed, entries) = f.invoke("/repositories", "list", json!({})).await;
    assert_eq!(entries.len(), 1);
    let repository = entries[0].clone();
    let (read, _) = f.invoke(&repository, "read", json!({})).await;
    assert_eq!(read["repository_key"], listed["items"][0]["repository_key"]);
    let (created, entries) = f
        .invoke(
            "/workdirs",
            "create",
            json!({"repository_key":read["repository_key"]}),
        )
        .await;
    assert_eq!(f.writes("working-directories"), 1);
    assert!(
        f.client
            .catalog
            .state
            .lock()
            .unwrap()
            .attachments
            .is_empty()
    );
    let workdir = selected(&entries, "/workdirs");
    assert!(entries.contains(&repository));
    let (attached, entries) = f
        .invoke(&workdir, "attach", json!({"alias":"checkout"}))
        .await;
    assert_eq!(attached["attached"], true);
    assert_eq!(attached["already_attached"], false);
    assert_eq!(attached["attachment"]["$case"], "available");
    let (reused, reused_entries) = f
        .invoke(&workdir, "attach", json!({"alias":"another-name"}))
        .await;
    assert_eq!(reused["already_attached"], true);
    assert_eq!(reused["alias"], "checkout");
    assert_eq!(reused["attachment"], attached["attachment"]);
    assert_eq!(reused_entries, entries);
    assert_eq!(f.client.catalog.state.lock().unwrap().attachments.len(), 1);
    assert_eq!(
        f.client.content_read_checks.load(Ordering::SeqCst),
        0,
        "returning Entries must not observe content eagerly"
    );
    let attachment = selected(&entries, "/workdir-attachments");
    let checkout = selected(&entries, "/checkouts");
    let (_, read_entries) = f.invoke(&attachment, "read", json!({})).await;
    assert!(read_entries.contains(&checkout));
    let (_, files) = f.invoke(&checkout, "list", json!({})).await;
    let file = files.first().unwrap();
    let (read, _) = f.invoke(file, "read", json!({})).await;
    assert!(
        read["content"]
            .as_str()
            .unwrap()
            .contains("isolated content")
    );
    assert_eq!(f.writes("workdir-attachments"), 2);
    f.invoke(&attachment, "detach", json!({})).await;
    assert!(
        f.execute("Inspect", json!({"path":attachment,"refresh":true}))
            .await
            .is_err()
    );
    assert!(
        f.execute("Inspect", json!({"path":checkout,"refresh":true}))
            .await
            .is_err()
    );
    assert_eq!(f.client.catalog.state.lock().unwrap().workdirs.len(), 1);
    assert_eq!(created["item"]["working_directory_id"], "wd-created");
}

#[tokio::test]
async fn model_config_attachment_entry_reaches_logical_content_without_physical_session() {
    let f = Fixture::new(false, true);
    let current = json!({"workspace_id":"test-workspace", "alias":"workspace-config", "connection_id":"logical-connection", "working_directory_id":"logical-workdir", "access":"read_only", "name":"Config", "purpose":"Configuration", "content_path":"/workspace-config", "already_attached":true});
    {
        let mut state = f.client.catalog.state.lock().unwrap();
        state.config_current = Some(current.clone());
        state.attachments.push(json!({"alias":current["alias"], "connection_id":current["connection_id"], "working_directory_id":current["working_directory_id"], "capabilities":{"bits":25}}));
    }
    let (_, entries) = f.invoke("/workdir-attachments", "list", json!({})).await;
    let attachment = selected(&entries, "/workdir-attachments");
    let (_, entries) = f.invoke(&attachment, "read", json!({})).await;
    let entrance = entries
        .iter()
        .find(|entry| entry.as_str() == "/workspace-config")
        .unwrap();
    assert!(!entries.iter().any(|entry| entry.starts_with("/checkouts")));
    f.inspect(entrance).await;
    let tree = f
        .execute("Tree", json!({"path":entrance, "depth":1}))
        .await
        .unwrap();
    let file = tree["tree"]["children"][0]["path"].as_str().unwrap();
    let (read, _) = f.invoke(file, "read", json!({})).await;
    assert_eq!(read["content"], "model = fixture\n");
    assert_eq!(f.writes("workdir-session/operations"), 0);
    assert_eq!(f.writes("workdir-attachments"), 0);
    let (old_read, _) = f.request(file, "read", json!({})).await;
    {
        let mut state = f.client.catalog.state.lock().unwrap();
        state.config_current.as_mut().unwrap()["connection_id"] = json!("logical-reconnected");
        state.attachments[0]["connection_id"] = json!("logical-reconnected");
    }
    let reads = f.writes("workspace-config/read");
    assert!(f.execute("Invoke", old_read).await.is_err());
    assert_eq!(
        f.writes("workspace-config/read"),
        reads,
        "stale logical observation must not read the replacement connection"
    );
    assert!(
        f.execute("Inspect", json!({"path":attachment,"refresh":true}))
            .await
            .is_err()
    );
    f.execute("Inspect", json!({"path":file,"refresh":true}))
        .await
        .unwrap();
    f.invoke(file, "read", json!({})).await;
    f.client.catalog.state.lock().unwrap().config_current = None;
    assert!(
        f.execute("Inspect", json!({"path":file,"refresh":true}))
            .await
            .is_err()
    );
}

async fn create_and_attach(f: &Fixture) -> (String, Json, Vec<String>) {
    let (_, entries) = f
        .invoke(
            "/workdirs",
            "create",
            json!({"repository_key":"registered-key"}),
        )
        .await;
    let workdir = selected(&entries, "/workdirs");
    let (attached, entries) = f
        .invoke(&workdir, "attach", json!({"alias":"checkout"}))
        .await;
    (workdir, attached, entries)
}

#[tokio::test]
async fn model_successful_mutations_survive_unavailable_references_without_reexecution() {
    let f = Fixture::new(true, false);
    f.client.reference_unavailable.store(true, Ordering::SeqCst);
    let (workdir, attached, entries) = create_and_attach(&f).await;
    assert_eq!(attached["attached"], true);
    assert_eq!(attached["attachment"]["$case"], "unavailable");
    assert!(!entries.iter().any(|entry| entry.starts_with("/checkouts")));
    assert_eq!(f.writes("working-directories"), 1);
    assert_eq!(f.writes("workdir-attachments"), 1);
    f.client
        .reference_unavailable
        .store(false, Ordering::SeqCst);
    let (_, entries) = f.invoke("/workdir-attachments", "list", json!({})).await;
    let attachment = selected(&entries, "/workdir-attachments");
    let checkout = selected(&entries, "/checkouts");
    f.invoke(&attachment, "detach", json!({})).await;
    // Both successful mutation results remain successful when selected coordinates later disappear.
    assert!(
        f.execute("Inspect", json!({"path":checkout, "refresh":true}))
            .await
            .is_err()
    );
    f.client.catalog.state.lock().unwrap().workdirs.clear();
    assert!(
        f.execute("Inspect", json!({"path":workdir, "refresh":true}))
            .await
            .is_err()
    );
    assert_eq!(f.writes("working-directories"), 1);
    assert_eq!(f.writes("workdir-attachments"), 1);
    assert!(
        f.runtime
            .audit()
            .iter()
            .all(|audit| audit.outcome == WipAuditOutcome::Success)
    );
}

#[tokio::test]
async fn model_alias_reuse_rejects_old_attachment_and_content_observations() {
    let f = Fixture::new(true, false);
    let (workdir, _, entries) = create_and_attach(&f).await;
    let old_attachment = selected(&entries, "/workdir-attachments");
    let checkout = selected(&entries, "/checkouts");
    let (_, files) = f.invoke(&checkout, "list", json!({})).await;
    let (old_read, _) = f.request(&files[0], "read", json!({})).await;
    let (old_detach, _) = f.request(&old_attachment, "detach", json!({})).await;
    f.execute("Invoke", old_detach.clone()).await.unwrap();
    let (_, new_entries) = f
        .invoke(&workdir, "attach", json!({"alias":"checkout"}))
        .await;
    let new_attachment = selected(&new_entries, "/workdir-attachments");
    assert_ne!(old_attachment, new_attachment);
    assert!(
        new_entries.contains(&checkout),
        "coordinate reuse is not observation reuse"
    );
    let before = f.client.content_read_checks.load(Ordering::SeqCst);
    let observations_before = f.client.content_observations.load(Ordering::SeqCst);
    let reads_before = f.client.content_reads.load(Ordering::SeqCst);
    assert!(f.execute("Invoke", old_read).await.is_err());
    assert_eq!(f.client.content_read_checks.load(Ordering::SeqCst), before);
    assert_eq!(
        f.client.content_observations.load(Ordering::SeqCst),
        observations_before,
        "stale lifetime must reject before checkout_observe entry"
    );
    assert_eq!(f.client.content_reads.load(Ordering::SeqCst), reads_before);
    assert!(f.execute("Invoke", old_detach).await.is_err());
    assert_eq!(f.client.catalog.state.lock().unwrap().attachments.len(), 1);
    assert!(
        f.execute("Inspect", json!({"path":old_attachment, "refresh":true}))
            .await
            .is_err()
    );
    f.execute("Inspect", json!({"path":checkout, "refresh":true}))
        .await
        .unwrap();
    let (_, files) = f.invoke(&checkout, "list", json!({})).await;
    // Explicit refresh observes the new generation rather than retrying the old call.
    f.execute("Inspect", json!({"path":files[0], "refresh":true}))
        .await
        .unwrap();
    let fresh_before = f.client.content_reads.load(Ordering::SeqCst);
    let (read, _) = f.invoke(&files[0], "read", json!({})).await;
    assert_eq!(
        f.client.content_reads.load(Ordering::SeqCst),
        fresh_before + 1
    );
    assert!(
        read["content"]
            .as_str()
            .unwrap()
            .contains("isolated content")
    );
}

#[tokio::test]
async fn model_content_entry_never_grants_read_or_write_authority() {
    let f = Fixture::new(true, false);
    let (_, _, entries) = create_and_attach(&f).await;
    let checkout = selected(&entries, "/checkouts");
    f.client.content_denied.store(true, Ordering::SeqCst);
    assert!(
        f.execute("Inspect", json!({"path":checkout}))
            .await
            .is_err()
    );
    f.client.content_denied.store(false, Ordering::SeqCst);
    f.execute("Inspect", json!({"path":checkout, "refresh":true}))
        .await
        .unwrap();
    let (_, files) = f.invoke(&checkout, "list", json!({})).await;
    let object = f.inspect(&files[0]).await;
    for interface in object["interfaces"].as_array().unwrap() {
        let reference = InterfaceReference {
            scope: interface["reference"]["scope"].as_str().unwrap().into(),
            name: interface["reference"]["name"].as_str().unwrap().into(),
        };
        let descriptor = f
            .runtime
            .host
            .fetch_interface_live(&reference)
            .await
            .unwrap()
            .descriptor;
        assert!(
            !descriptor
                .operations
                .iter()
                .any(|operation| matches!(operation.name.as_str(), "write" | "edit" | "command"))
        );
    }
    let (read, _) = f.request(&files[0], "read", json!({})).await;
    f.client.content_denied.store(true, Ordering::SeqCst);
    let checks_before = f.client.content_read_checks.load(Ordering::SeqCst);
    let reads_before = f.client.content_reads.load(Ordering::SeqCst);
    assert!(
        f.execute("Invoke", read).await.is_err(),
        "current authority is rechecked"
    );
    assert!(f.client.content_read_checks.load(Ordering::SeqCst) > checks_before);
    assert_eq!(f.client.content_reads.load(Ordering::SeqCst), reads_before);
    f.client.content_denied.store(false, Ordering::SeqCst);
    let (read, _) = f.invoke(&files[0], "read", json!({})).await;
    assert_eq!(
        f.client.content_reads.load(Ordering::SeqCst),
        reads_before + 1
    );
    assert!(
        read["content"]
            .as_str()
            .unwrap()
            .contains("isolated content")
    );
}

#[tokio::test]
async fn model_same_generation_content_change_rejects_old_validator_until_refresh() {
    let f = Fixture::new(true, false);
    let (_, _, entries) = create_and_attach(&f).await;
    let checkout = selected(&entries, "/checkouts");
    let (_, files) = f.invoke(&checkout, "list", json!({})).await;
    let (old_read, _) = f.request(&files[0], "read", json!({})).await;
    // Change file state, not the attachment lifetime. A different length avoids timestamp granularity.
    let changed = "changed content in the same attachment\n";
    std::fs::write(f._directory.path().join("sample.txt"), changed).unwrap();
    let checks_before = f.client.content_read_checks.load(Ordering::SeqCst);
    let observations_before = f.client.content_observations.load(Ordering::SeqCst);
    let reads_before = f.client.content_reads.load(Ordering::SeqCst);
    assert!(f.execute("Invoke", old_read).await.is_err());
    assert!(f.client.content_read_checks.load(Ordering::SeqCst) > checks_before);
    assert!(
        f.client.content_observations.load(Ordering::SeqCst) > observations_before,
        "same lifetime must still reach live observation before full-validator rejection"
    );
    assert_eq!(f.client.content_reads.load(Ordering::SeqCst), reads_before);
    f.execute("Inspect", json!({"path":files[0], "refresh":true}))
        .await
        .unwrap();
    let (read, _) = f.invoke(&files[0], "read", json!({})).await;
    assert_eq!(
        f.client.content_reads.load(Ordering::SeqCst),
        reads_before + 1
    );
    assert!(
        read["content"]
            .as_str()
            .unwrap()
            .contains(changed.trim_end())
    );
}

#[tokio::test]
async fn model_plain_path_strings_stay_data_and_pages_expose_only_selected_entries() {
    let f = Fixture::new(false, false);
    {
        let mut state = f.client.catalog.state.lock().unwrap();
        state.repositories[0]["display_name"] = json!("/workdirs/not-an-entry");
        state.repositories[0]["default_selector"] = json!("/checkouts/not-an-entry");
        state.repositories.push(json!({"repository_key":"second"}));
    }
    let (first, entries) = f.invoke("/repositories", "list", json!({"limit":1})).await;
    assert_eq!(entries.len(), 1);
    assert_eq!(first["has_more"], true);
    assert!(!entries.iter().any(|entry| entry.contains("not-an-entry")));
    let (second, entries) = f
        .invoke(
            "/repositories",
            "list",
            json!({"limit":1, "cursor":first["next_cursor"]}),
        )
        .await;
    assert_eq!(entries.len(), 1);
    assert_eq!(second["items"][0]["repository_key"], "second");
    let (empty, entries) = f.invoke("/workdirs", "list", json!({})).await;
    assert_eq!(empty["empty"], true);
    assert!(entries.is_empty());
    let (_, attached, entries) = create_and_attach(&f).await;
    assert_eq!(
        attached["attachment"]["value"]["content_state"],
        "unpublished"
    );
    assert!(!entries.iter().any(|entry| entry.starts_with("/checkouts")));
}

#[tokio::test]
async fn model_self_attach_only_root_does_not_publish_a_config_content_entry() {
    let f = Fixture::with_config_content(false, true, false);
    let current = json!({"workspace_id":"test-workspace", "alias":"workspace-config", "connection_id":"logical-connection", "working_directory_id":"logical-workdir", "access":"read_only", "name":"Config", "purpose":"Configuration", "content_path":"/workspace-config", "already_attached":true});
    {
        let mut state = f.client.catalog.state.lock().unwrap();
        state.config_current = Some(current.clone());
        state.attachments.push(json!({"alias":current["alias"], "connection_id":current["connection_id"], "working_directory_id":current["working_directory_id"], "capabilities":{"bits":25}}));
    }
    let object = f.inspect("/workspace-config").await;
    assert_eq!(object["path"], "/workspace-config");
    let (listed, entries) = f.invoke("/workdir-attachments", "list", json!({})).await;
    assert_eq!(listed["items"][0]["content_state"], "unpublished");
    assert!(!entries.contains(&"/workspace-config".into()));
}
