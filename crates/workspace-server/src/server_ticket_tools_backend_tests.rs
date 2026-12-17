// Tools/WIP -> per-request Runtime signature -> production router/SQLite.
// The workdirless Runtime records execution rather than creating sessions.
// No LLM, repository, live service or delivery E2E here.
// Run: cargo test -p yoi-workspace-server --lib tools_backend_tests
use super::*;
use agen::tool::{Tool, ToolError, ToolExecutionContext, ToolOutput};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use worker::feature::builtin::ticket::{TicketFeature, TicketFeatureAccess};
use worker::{
    WorkspaceClient, WorkspaceClientError, WorkspaceRequest, WorkspaceRequestMethod,
    WorkspaceResponse,
};

async fn ticket_tools_fixture(
    root: &Path,
    operations: &[&str],
) -> (
    WorkspaceApi,
    String,
    RuntimeIdentityMaterial,
    RuntimeWorkerRef,
    String,
) {
    let mut api = test_api(root).await;
    let runtime_id = WorkdirlessFixtureRuntime::RUNTIME_ID;
    register_test_runtime(&api, runtime_id).await;
    api.runtime
        .register_or_replace(WorkdirlessFixtureRuntime::default());
    let identity = RuntimeIdentityMaterial::generate(runtime_id).unwrap();
    configure_runtime_request_auth(&mut api, &identity, runtime_id);
    let subject = ensure_test_subject(&api);
    extend_test_subject_operations(&api, &subject, operations);
    let source = create_test_subject_body(&api, runtime_id, &subject).await;
    let ticket = browser_ticket_backend(&api)
        .unwrap()
        .create(ticket::NewTicket::new("Ticket tools"))
        .unwrap();
    (api, subject, identity, source, ticket.id)
}

struct TicketRouterClient {
    api: WorkspaceApi,
    identity: Arc<RuntimeIdentityMaterial>,
    source: Mutex<RuntimeWorkerRef>,
    runtime: tokio::runtime::Handle,
    lose_next_response: AtomicBool,
    requests: Mutex<Vec<(String, u16, String)>>,
}
impl std::fmt::Debug for TicketRouterClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SignedTicketRouterClient")
    }
}
impl WorkspaceClient for TicketRouterClient {
    fn workspace_id(&self) -> Option<&str> {
        Some(TEST_WORKSPACE_ID)
    }
    fn kind(&self) -> &str {
        "signed-ticket-router"
    }
    fn is_available(&self) -> bool {
        true
    }
    fn execute(
        &self,
        request: WorkspaceRequest,
    ) -> std::result::Result<WorkspaceResponse, WorkspaceClientError> {
        let method = match request.method {
            WorkspaceRequestMethod::Get => "GET",
            WorkspaceRequestMethod::Post => "POST",
            WorkspaceRequestMethod::Put => "PUT",
            WorkspaceRequestMethod::Patch => "PATCH",
            WorkspaceRequestMethod::Delete => "DELETE",
        };
        let source = self.source.lock().unwrap().clone();
        let signed = runtime_source_request(
            &self.identity,
            Some(&source.worker_id),
            method,
            &request.path,
            request.body.unwrap_or_default().into_bytes(),
        );
        // Test tool dispatch runs on spawn_blocking, so this sync transport
        // can drive the router without nesting runtimes on an async thread.
        self.runtime.block_on(async {
            let response = build_router(self.api.clone())
                .oneshot(signed)
                .await
                .map_err(|e| WorkspaceClientError::Request(e.to_string()))?;
            let status = response.status().as_u16();
            let content_type = response
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);
            // Permit a bounded oversized record in the fixture so the Worker
            // response parser, rather than this adapter, enforces its 8 MiB cap.
            let limit = if request.path.ends_with("/record") {
                10
            } else {
                2
            };
            let bytes = to_bytes(response.into_body(), limit * 1024 * 1024)
                .await
                .map_err(|e| WorkspaceClientError::Request(e.to_string()))?;
            let body = String::from_utf8(bytes.to_vec()).unwrap();
            let mutation = request.path.ends_with("/implementation-results")
                || request.path.ends_with("/conversation-comments");
            self.requests
                .lock()
                .unwrap()
                .push((request.path, status, body.clone()));
            if method == "POST"
                && mutation
                && (200..300).contains(&status)
                && self.lose_next_response.swap(false, Ordering::SeqCst)
            {
                return Err(WorkspaceClientError::Request(
                    "response lost after commit; outcome unknown".into(),
                ));
            }
            Ok(WorkspaceResponse {
                content_type,
                status,
                body,
            })
        })
    }
}

#[derive(Clone)]
struct NoTicketLlm;
#[async_trait::async_trait]
impl agen::llm_client::LlmClient for NoTicketLlm {
    fn clone_boxed(&self) -> Box<dyn agen::llm_client::LlmClient> {
        Box::new(self.clone())
    }
    async fn stream(
        &self,
        _: agen::llm_client::Request,
    ) -> std::result::Result<agen::llm_client::client::ResponseStream, agen::llm_client::ClientError>
    {
        panic!("Ticket tools fixture must not call an LLM")
    }
}
async fn execute_tool(
    tool: Arc<dyn Tool>,
    input: serde_json::Value,
    context: ToolExecutionContext,
) -> std::result::Result<serde_json::Value, ToolError> {
    tokio::task::spawn_blocking(move || {
        futures::executor::block_on(tool.execute(&input.to_string(), context)).map(output_json)
    })
    .await
    .unwrap()
}
fn output_json(output: ToolOutput) -> serde_json::Value {
    serde_json::from_str(output.content.as_deref().unwrap_or(&output.summary)).unwrap()
}
struct TicketSurface {
    tools: BTreeMap<String, Arc<dyn Tool>>,
    wip: bool,
}
impl TicketSurface {
    async fn new(root: &Path, client: Arc<TicketRouterClient>, wip: bool) -> Self {
        Self::with_access(root, client, wip, TicketFeatureAccess::workflow()).await
    }
    async fn with_access(
        root: &Path,
        client: Arc<dyn WorkspaceClient>,
        wip: bool,
        access: TicketFeatureAccess,
    ) -> Self {
        let manifest = worker::WorkerManifest::from_toml("[worker]\nname=\"ticket-tools\"\n[model]\nscheme=\"anthropic\"\nmodel_id=\"unused\"\n[engine]\n[scope]\nallow=[]\n").unwrap();
        let engine =
            agen::Engine::<_, agen::state::Mutable, worker::SessionHistoryMetadata>::new_annotated(
                NoTicketLlm,
            );
        let mut host = worker::Worker::new(
            manifest,
            engine,
            session_store::FsStore::new(root.join("sessions")).unwrap(),
            worker::WorkerWorkspaceContext::with_client(
                Some(worker::WorkspaceId::new(TEST_WORKSPACE_ID).unwrap()),
                client.clone(),
            ),
            worker::WorkerFilesystemAuthority::None,
            manifest::Scope::empty(),
        )
        .await
        .unwrap();
        let report = host.install_features(
            worker::feature::FeatureRegistryBuilder::new()
                .with_module(TicketFeature::new(client.clone(), access)),
        );
        assert!(!report.has_errors());
        let handle = host.engine().tool_server_handle();
        handle.flush_pending();
        let tools = access
            .tool_names()
            .into_iter()
            .map(|name| (name.into(), handle.get_tool(name).unwrap().1))
            .collect();
        if !wip {
            return Self { tools, wip };
        }
        let mut mounts = worker::wip::WipMountRegistry::new();
        let route = mounts.allocate_namespace("ticket", "tickets").unwrap();
        worker::feature::builtin::ticket::mount_workspace_http_ticket_wip(
            &mut mounts,
            client,
            access,
            &route,
        )
        .unwrap();
        let mut engine = agen::Engine::<_, agen::state::Mutable, ()>::new_annotated(NoTicketLlm);
        worker::wip::install_wip_mode_with_mounts(&mut engine, "ticket-tools".into(), mounts)
            .unwrap();
        let handle = engine.tool_server_handle();
        handle.flush_pending();
        Self {
            tools: ["Inspect", "Invoke"]
                .into_iter()
                .map(|name| (name.into(), handle.get_tool(name).unwrap().1))
                .collect(),
            wip,
        }
    }
    async fn call(
        &self,
        name: &str,
        mut input: serde_json::Value,
        context: ToolExecutionContext,
    ) -> std::result::Result<serde_json::Value, ToolError> {
        if !self.wip {
            return execute_tool(self.tools[name].clone(), input, context).await;
        }
        let reference_field = if name == "ShowTicket" { "id" } else { "ticket" };
        let path = format!("/tickets/{}", input[reference_field].as_str().unwrap());
        input.as_object_mut().unwrap().remove(reference_field);
        // Observe the real item representation before invoking a mutation. Explicit
        // refresh also reconciles stale observations after an unknown result;
        // it does not resend the operation or manufacture an observed CAS value.
        let inspected = execute_tool(
            self.tools["Inspect"].clone(),
            serde_json::json!({"path":path,"refresh":true}),
            ToolExecutionContext::direct(),
        )
        .await?;
        if name == "TicketCaseUpdate" {
            // This shared scenario closes an open Ticket with no prior judgment.
            assert_eq!(
                input["expected_closure_operation_key"],
                serde_json::Value::Null
            );
            assert_eq!(input["action"]["action"], "close");
            let arguments = serde_json::json!({
                "operation_key":input["operation_key"],
                "observed":{"content_digest":input["expected_content_digest"],"state":input["expected_state"],"closure_key":{"$case":"null"}},
                "action":{"$case":"close","value":{"reason":{"$case":input["action"]["reason"]}}},
                "explanation":input["explanation"]
            });
            let output=execute_tool(self.tools["Invoke"].clone(),serde_json::json!({"path":path,"interface":inspected["interfaces"][0]["reference"],"operation":"case_update","arguments":arguments}),context).await?;
            return Ok(Self::native_data(output, &path));
        }
        if name == "ShowTicket" {
            let mut page = serde_json::Map::new();
            for (tool_field, native_field) in [("event_cursor", "cursor"), ("event_limit", "limit")]
            {
                if let Some(value) = input.as_object_mut().unwrap().remove(tool_field) {
                    page.insert(native_field.into(), value);
                }
            }
            let mut arguments = serde_json::Map::new();
            for field in ["view", "event_ref"] {
                if let Some(value) = input.as_object_mut().unwrap().remove(field) {
                    arguments.insert(field.into(), value);
                }
            }
            if !page.is_empty() {
                arguments.insert("page".into(), page.into());
            }
            assert!(input.as_object().unwrap().is_empty());
            input = arguments.into();
            let output = execute_tool(self.tools["Invoke"].clone(), serde_json::json!({"path":path,"interface":inspected["interfaces"][0]["reference"],"operation":"read","arguments":input}), context).await?;
            let canonical_path = output["data"]["ticket"]
                .as_str()
                .map(|ticket| format!("/tickets/{ticket}"))
                .unwrap_or_else(|| output["entry"].as_str().unwrap().to_owned());
            assert!(canonical_path.starts_with("/tickets/"));
            return Ok(Self::native_data(output, &canonical_path));
        }
        execute_tool(self.tools["Invoke"].clone(), serde_json::json!({"path":path,"interface":inspected["interfaces"][0]["reference"],"operation":"read","arguments":{}}), ToolExecutionContext::direct()).await?;
        let inspected = execute_tool(
            self.tools["Inspect"].clone(),
            serde_json::json!({"path":path,"refresh":true}),
            ToolExecutionContext::direct(),
        )
        .await?;
        // The fixture accepts Tool commands for shared scenarios, but invokes the real v2
        // native coordinates. Do not weaken the production descriptor to accept flat v1 input.
        if name == "TicketEditPost" {
            let fields = input.as_object_mut().unwrap();
            let observed = serde_json::json!({
                "event_ref": fields.remove("event_ref").unwrap(),
                "expected_body": fields.remove("expected_body").unwrap(),
            });
            fields.insert("observed".into(), observed);
        }
        let operation = match name {
            "TicketEditPost" => "edit_post",
            "TicketImplementationResult" => "implementation_result",
            "TicketImplementationResultQuery" => "implementation_result_query",
            _ => unreachable!(),
        };
        let output = execute_tool(self.tools["Invoke"].clone(), serde_json::json!({"path":path,"interface":inspected["interfaces"][0]["reference"],"operation":operation,"arguments":input}), context).await?;
        Ok(Self::native_data(output, &path))
    }

    // Native results keep navigation typed while ordinary Tools retain their domain JSON.
    // Assert the signed route's native envelope before sharing the persistence assertions.
    fn native_data(mut output: serde_json::Value, expected_entry: &str) -> serde_json::Value {
        assert_eq!(output["entry"], expected_entry);
        for domain in ["tickets", "merge_requests"] {
            assert!(output["links"][domain].is_array());
        }
        assert!(output["links"].get("objectives").is_none());
        assert!(output.get("data").is_some());
        output["data"].take()
    }
}
fn ticket_client(
    api: &WorkspaceApi,
    identity: RuntimeIdentityMaterial,
    source: &RuntimeWorkerRef,
) -> Arc<TicketRouterClient> {
    Arc::new(TicketRouterClient {
        api: api.clone(),
        identity: Arc::new(identity),
        source: Mutex::new(source.clone()),
        runtime: tokio::runtime::Handle::current(),
        lose_next_response: AtomicBool::new(false),
        requests: Mutex::new(Vec::new()),
    })
}
fn context(call: &str) -> ToolExecutionContext {
    ToolExecutionContext::new(call, "ticket-tools-batch", 0)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn post_edit_tools_and_wip_enforce_authenticated_ownership_and_project_eligibility() {
    for wip in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (api, _, identity, source, ticket) = ticket_tools_fixture(
            dir.path(),
            &[
                "ticket.read",
                "ticket.relation.read",
                "ticket.query",
                "ticket.edit_post",
            ],
        )
        .await;
        let client = ticket_client(&api, identity, &source);
        let surface = TicketSurface::with_access(
            dir.path(),
            client.clone(),
            wip,
            TicketFeatureAccess::workspace_authoring(),
        )
        .await;
        let backend = browser_ticket_backend(&api).unwrap();
        let author = format!("worker:{}/{}", source.runtime_id, source.worker_id);
        let mut own =
            ticket::NewTicketEvent::new(ticket::TicketEventKind::Comment, "Own Worker comment");
        own.author = Some(author.clone());
        backend.add_event(ticket.clone().into(), own).unwrap();
        let mut other =
            ticket::NewTicketEvent::new(ticket::TicketEventKind::Comment, "Other Worker comment");
        other.author = Some("worker:other-runtime/other-worker".into());
        backend.add_event(ticket.clone().into(), other).unwrap();
        let before = backend.show(ticket.clone().into()).unwrap();
        let own = &before.events[1];
        let other = &before.events[2];
        for (post, editable) in [(own, true), (other, false)] {
            let shown = surface
                .call(
                    "ShowTicket",
                    serde_json::json!({"id":ticket,"view":"post","event_ref":post.event_ref}),
                    context("post-eligibility"),
                )
                .await
                .unwrap();
            assert_eq!(shown["post"]["editable"], editable);
        }
        let error = surface.call("TicketEditPost", serde_json::json!({"ticket":ticket,"event_ref":other.event_ref,"expected_body":other.body.as_str(),"body":"Unauthorized rewrite"}), context("other-edit")).await.unwrap_err();
        assert!(error.to_string().contains("403"), "{error}");
        assert_eq!(backend.show(ticket.clone().into()).unwrap(), before);
        assert!(
            client
                .requests
                .lock()
                .unwrap()
                .iter()
                .any(|(path, status, _)| path.ends_with("/posts") && *status == 403)
        );
        surface.call("TicketEditPost", serde_json::json!({"ticket":ticket,"event_ref":own.event_ref,"expected_body":own.body.as_str(),"body":"Authenticated own edit"}), context("own-edit")).await.unwrap();
        let after = backend.show(ticket.clone().into()).unwrap();
        assert_eq!(after.events[1].author, own.author);
        assert_eq!(after.events[1].at, own.at);
        assert_eq!(after.events[1].edited_by.as_deref(), Some(author.as_str()));
        assert_eq!(after.events[1].body.as_str(), "Authenticated own edit");
        assert_eq!(after.events[2], *other);
    }
}

// Reviewer policy, tool projection, reference resolution, authentication and
// persistence remain production code. Only the synchronous HTTP transport is
// replaced by signed in-process router dispatch. Child spawning and MR attestation
// have their own suites; this fixture does not claim to exercise those boundaries.
fn reviewer_client(inner: Arc<TicketRouterClient>, bound_ticket: &str) -> Arc<dyn WorkspaceClient> {
    Arc::new(worker::ReviewerChildWorkspaceClient::new(
        inner,
        worker::ReviewerContext {
            ticket_id: bound_ticket.into(),
            merge_request_id: "unsubmitted-review-candidate".into(),
        },
        "unused-review-capability".into(),
    ))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reviewer_reads_saved_related_tickets_by_key_and_id_and_pages_their_threads() {
    for wip in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (api, subject, identity, source, bound_id) =
            ticket_tools_fixture(dir.path(), &["ticket.read", "ticket.relation.read"]).await;
        let backend = browser_ticket_backend(&api).unwrap();
        let mut related = ticket::NewTicket::new("Related requirements");
        related.body = ticket::MarkdownText::new("Requirements from a different Ticket");
        let related = backend.create(related).unwrap();
        backend
            .add_ticket_relation(
                bound_id.clone().into(),
                ticket::NewTicketRelation {
                    kind: ticket::TicketRelationKind::DependsOn,
                    target: related.id.clone(),
                    note: None,
                    author: None,
                },
            )
            .unwrap();
        for body in ["Earlier decision", "Latest decision"] {
            backend
                .add_event(
                    related.id.clone().into(),
                    ticket::NewTicketEvent::new(ticket::TicketEventKind::Comment, body),
                )
                .unwrap();
        }
        let bound = backend.show(bound_id.clone().into()).unwrap();
        let related_before = backend.show(related.id.clone().into()).unwrap();
        let bound_key = bound.meta.resource_key.as_deref().unwrap();
        let related_key = related.resource_key.as_deref().unwrap();
        // Current operation grants are not per-Ticket ACLs. Remove the read
        // operation explicitly: neither a relation nor Reviewer routing grants it.
        let policy = api
            .config_store
            .current_subject_permission_policy(api.workspace_id(), &subject)
            .unwrap()
            .unwrap();
        set_test_subject_policy_as_owner(
            &api,
            &subject,
            test_operation_assignment(&api, &["ticket.relation.read"]),
            policy.delegation.clone(),
        );
        let transport = ticket_client(&api, identity, &source);
        // One client must retain its review binding while following related Tickets.
        let client = reviewer_client(transport.clone(), &bound_id);
        let surface =
            TicketSurface::with_access(dir.path(), client, wip, TicketFeatureAccess::review())
                .await;
        for reference in [bound_key, related_key] {
            let denied = surface
                .call(
                    "ShowTicket",
                    serde_json::json!({"id": reference}),
                    ToolExecutionContext::direct(),
                )
                .await
                .unwrap_err();
            assert!(
                denied.to_string().contains("host_authorization_denied"),
                "{denied}"
            );
        }
        set_test_subject_policy_as_owner(
            &api,
            &subject,
            policy.execution.clone(),
            policy.delegation.clone(),
        );
        for (reference, expected_key, expected_title, expected_body) in [
            (
                bound_key,
                bound_key,
                "Ticket tools",
                bound.document.body.as_str(),
            ),
            (
                related_key,
                related_key,
                "Related requirements",
                related_before.document.body.as_str(),
            ),
            (
                related.id.as_str(),
                related_key,
                "Related requirements",
                related_before.document.body.as_str(),
            ),
            (
                bound_id.as_str(),
                bound_key,
                "Ticket tools",
                bound.document.body.as_str(),
            ),
        ] {
            let shown = surface
                .call(
                    "ShowTicket",
                    serde_json::json!({"id":reference}),
                    ToolExecutionContext::direct(),
                )
                .await
                .unwrap();
            assert_eq!(shown["ticket"], expected_key);
            assert_eq!(shown["title"], expected_title);
            assert_eq!(shown["initial_post"]["body"], expected_body);
            if expected_key == bound_key {
                assert!(
                    shown["relations"]["outgoing"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|relation| relation["ticket"] == related_key
                            && relation["kind"] == "depends_on")
                );
            }
        }
        let first = surface
            .call(
                "ShowTicket",
                serde_json::json!({"id":related_key,"event_limit":1}),
                ToolExecutionContext::direct(),
            )
            .await
            .unwrap();
        assert_eq!(first["thread"].as_array().unwrap().len(), 1);
        assert_eq!(first["thread"][0]["body"], "Latest decision");
        assert_eq!(first["event_page"]["has_more"], true);
        let second = surface.call("ShowTicket", serde_json::json!({"id":related_key,"event_limit":1,"event_cursor":first["event_page"]["next_cursor"]}), ToolExecutionContext::direct()).await.unwrap();
        assert_eq!(second["thread"].as_array().unwrap().len(), 1);
        assert_eq!(second["thread"][0]["body"], "Earlier decision");
        set_test_subject_policy_as_owner(&api, &subject, Default::default(), policy.delegation);
        for reference in [bound_key, related_key] {
            let denied = surface
                .call(
                    "ShowTicket",
                    serde_json::json!({"id": reference}),
                    ToolExecutionContext::direct(),
                )
                .await
                .unwrap_err();
            assert!(
                denied.to_string().contains("host_authorization_denied"),
                "{denied}"
            );
        }
        assert_eq!(backend.show(bound_id.into()).unwrap(), bound);
        assert_eq!(backend.show(related.id.into()).unwrap(), related_before);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reviewer_read_uses_live_backend_membership_and_cannot_mutate_saved_ticket() {
    for wip in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (api, _, identity, source, ticket) =
            ticket_tools_fixture(dir.path(), &["ticket.read", "ticket.relation.read"]).await;
        let backend = browser_ticket_backend(&api).unwrap();
        let before = backend.show(ticket.clone().into()).unwrap();
        let transport = ticket_client(&api, identity, &source);
        let client = reviewer_client(transport.clone(), &ticket);
        let surface = TicketSurface::with_access(
            dir.path(),
            client.clone(),
            wip,
            TicketFeatureAccess::review(),
        )
        .await;
        surface
            .call(
                "ShowTicket",
                serde_json::json!({"id":ticket}),
                ToolExecutionContext::direct(),
            )
            .await
            .unwrap();
        let request_count = transport.requests.lock().unwrap().len();
        for (method, path, body) in [
            (
                WorkspaceRequestMethod::Post,
                format!("/api/w/{TEST_WORKSPACE_ID}/tickets/{ticket}/comments"),
                serde_json::json!({"body":"unauthorized comment"}),
            ),
            (
                WorkspaceRequestMethod::Patch,
                format!("/api/w/{TEST_WORKSPACE_ID}/tickets/{ticket}"),
                serde_json::json!({"title":"unauthorized title"}),
            ),
            (
                WorkspaceRequestMethod::Post,
                format!("/api/w/another-workspace/tickets/{ticket}/show"),
                serde_json::json!({}),
            ),
            (
                WorkspaceRequestMethod::Post,
                format!("/api/w/{TEST_WORKSPACE_ID}/merge-requests/other-candidate/reviews"),
                serde_json::json!({"verdict":"approved"}),
            ),
        ] {
            let client = client.clone();
            let error = tokio::task::spawn_blocking(move || {
                client.execute(WorkspaceRequest::json(method, path, body.to_string()))
            })
            .await
            .unwrap()
            .unwrap_err();
            assert!(error.to_string().contains("read-only"), "{error}");
        }
        assert_eq!(transport.requests.lock().unwrap().len(), request_count);
        assert_eq!(backend.show(ticket.clone().into()).unwrap(), before);
        // Keep a valid Runtime signature but select an unregistered Worker.
        // This must fail at the real Backend, not the Reviewer route filter.
        *transport.source.lock().unwrap() =
            RuntimeWorkerRef::new(source.runtime_id, uuid::Uuid::now_v7().to_string());
        let error = surface
            .call(
                "ShowTicket",
                serde_json::json!({"id":ticket}),
                ToolExecutionContext::direct(),
            )
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("worker_catalog_membership"),
            "{error}"
        );
        assert!(
            transport
                .requests
                .lock()
                .unwrap()
                .iter()
                .skip(request_count)
                .any(|(_, status, _)| *status == 401)
        );
        assert_eq!(backend.show(ticket.into()).unwrap(), before);
    }
}

fn report_counts(api: &WorkspaceApi) -> (i64, i64) {
    let conn = rusqlite::Connection::open(&api.config.database_path).unwrap();
    (
        conn.query_row(
            "SELECT count(*) FROM ticket_implementation_results",
            [],
            |r| r.get(0),
        )
        .unwrap(),
        conn.query_row(
            "SELECT count(*) FROM notification_sources WHERE kind='implementation_result'",
            [],
            |r| r.get(0),
        )
        .unwrap(),
    )
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn implementation_result_tool_and_wip_keep_host_owned_retry_identity() {
    for wip in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (api, subject, identity, source, ticket) = ticket_tools_fixture(
            dir.path(),
            &[
                "ticket.read",
                "ticket.relation.read",
                "ticket.query",
                "ticket.implementation_result.write",
            ],
        )
        .await;
        let before = browser_ticket_backend(&api)
            .unwrap()
            .show(ticket.clone().into())
            .unwrap();
        let client = ticket_client(&api, identity, &source);
        let surface = TicketSurface::new(dir.path(), client.clone(), wip).await;
        let input =
            serde_json::json!({"ticket":ticket,"kind":"result","body":"Repository-free findings"});
        client.lose_next_response.store(true, Ordering::SeqCst);
        let error = surface
            .call(
                "TicketImplementationResult",
                input.clone(),
                context("report-a"),
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("outcome unknown"), "{error}");
        assert_eq!(report_counts(&api), (1, 1));
        let writes = || {
            client
                .requests
                .lock()
                .unwrap()
                .iter()
                .filter(|(p, _, _)| p.ends_with("/implementation-results"))
                .cloned()
                .collect::<Vec<_>>()
        };
        assert_eq!(writes().len(), 1);
        let host_key = format!("ticket-implementation-result:{ticket}:report-a");
        assert!(error.to_string().contains(&host_key), "{error}");
        let query = serde_json::json!({"ticket":ticket,"operation_key":host_key});
        let denied = surface
            .call(
                "TicketImplementationResultQuery",
                query.clone(),
                context("denied"),
            )
            .await
            .unwrap_err();
        assert!(denied.to_string().contains("host_authorization_denied"));
        extend_test_subject_operations(&api, &subject, &["ticket.implementation_result.read"]);
        let unknown = surface
            .call(
                "TicketImplementationResultQuery",
                serde_json::json!({"ticket":ticket,"operation_key":"not-saved"}),
                context("missing"),
            )
            .await
            .unwrap_err();
        assert!(!unknown.to_string().contains("Repository-free findings"));
        let receipt = surface
            .call(
                "TicketImplementationResultQuery",
                query.clone(),
                context("lookup"),
            )
            .await
            .unwrap();
        assert_eq!(receipt["request"]["operation_key"], host_key);
        assert_eq!(receipt["request"]["body"], input["body"]);
        let by_id = surface
            .call(
                "TicketImplementationResultQuery",
                serde_json::json!({"ticket":ticket,"result_id":receipt["result_id"]}),
                context("by-id"),
            )
            .await
            .unwrap();
        assert_eq!(by_id, receipt);
        assert_eq!(writes().len(), 1);
        assert_eq!(report_counts(&api), (1, 1));
        let other = surface
            .call("TicketImplementationResult", input, context("report-b"))
            .await
            .unwrap();
        assert_ne!(other["request"]["operation_key"], host_key);
        assert_eq!(
            surface
                .call(
                    "TicketImplementationResultQuery",
                    query.clone(),
                    context("after-other")
                )
                .await
                .unwrap(),
            receipt
        );
        let policy = api
            .config_store
            .current_subject_permission_policy(api.workspace_id(), &subject)
            .unwrap()
            .unwrap();
        set_test_subject_policy_as_owner(&api, &subject, Default::default(), policy.delegation);
        let before_denied = client.requests.lock().unwrap().len();
        let revoked = surface
            .call("TicketImplementationResultQuery", query, context("revoked"))
            .await
            .unwrap_err();
        assert!(revoked.to_string().contains("host_authorization_denied"));
        assert!(!revoked.to_string().contains("Repository-free findings"));
        assert!(
            !client.requests.lock().unwrap()[before_denied..]
                .iter()
                .any(|(p, _, _)| p.contains("implementation-results"))
        );
        assert_eq!(writes().len(), 2);
        assert_ne!(other["result_id"], receipt["result_id"]);
        assert_eq!(report_counts(&api), (2, 2));
        assert_eq!(
            browser_ticket_backend(&api)
                .unwrap()
                .show(ticket.clone().into())
                .unwrap(),
            before
        );
        let conn = rusqlite::Connection::open(&api.config.database_path).unwrap();
        let suppressed: i64 = conn.query_row("SELECT count(*) FROM notification_sources s JOIN notification_decisions d ON d.source_sequence=s.sequence WHERE s.kind='implementation_result' AND d.disposition='suppress' AND d.reason='no_recipient'", [], |r| r.get(0)).unwrap();
        assert_eq!(suppressed, 2);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn conversation_tool_signed_roundtrip_preserves_reply_and_exact_unknown_receipt() {
    let dir = tempfile::tempdir().unwrap();
    let (api, subject, identity, source, ticket) = ticket_tools_fixture(
        dir.path(),
        &["ticket.event.add", "ticket.read", "ticket.relation.read"],
    )
    .await;
    let backend = browser_ticket_backend(&api).unwrap();
    let root = backend
        .conversation_comment(
            ticket.clone().into(),
            ticket::TicketConversationComment {
                operation_key: "conversation-user-root".into(),
                body: "Original user question".into(),
                mentions: vec![],
                reply_to: None,
                author: Some(ticket::TicketConversationPrincipal::User {
                    account_id: test_owner_actor().account_id.clone(),
                }),
            },
        )
        .unwrap();
    let client = ticket_client(&api, identity, &source);
    let surface = TicketSurface::new(dir.path(), client.clone(), false).await;
    let input = serde_json::json!({"ticket":ticket,"operation_key":"conversation-reply-tool","body":"Authenticated Subject reply","mentions":[{"kind":"user","account_id":test_owner_actor().account_id}],"reply_to":root.event_ref});
    client.lose_next_response.store(true, Ordering::SeqCst);
    let error = surface
        .call("TicketComment", input.clone(), context("conversation-lost"))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("outcome unknown"), "{error}");
    let history = surface
        .call(
            "ShowTicket",
            serde_json::json!({"id":ticket,"view":"history"}),
            context("observe-conversation"),
        )
        .await
        .unwrap();
    let post = history["thread"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["operation_key"] == "conversation-reply-tool")
        .unwrap();
    let source = post["notification_source_event_ids"][0].as_str().unwrap();
    assert!(source.starts_with("conversation-user-post:"));
    let key = backend
        .show(ticket.clone().into())
        .unwrap()
        .meta
        .resource_key
        .unwrap();
    for filter in [&ticket, &key] {
        let page = api
            .store
            .notification_diagnostics(
                api.workspace_id(),
                &server_api::NotificationDiagnosticsQuery {
                    ticket: Some(filter.clone()),
                    source_event_id: Some(source.to_owned()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(!page.items.is_empty());
        for item in page.items {
            assert_eq!(item.ticket.as_ref(), Some(&key));
            assert_eq!(
                item.matched_ticket_id.as_ref(),
                (filter == &ticket).then_some(&ticket)
            );
        }
    }
    assert_eq!(
        client
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|(path, _, _)| path.ends_with("/conversation-comments"))
            .count(),
        1
    );
    let replay = surface
        .call(
            "TicketComment",
            input.clone(),
            context("conversation-replay"),
        )
        .await
        .unwrap();
    assert_eq!(
        replay["receipt"]["author"],
        serde_json::json!({"kind":"subject","subject_id":subject})
    );
    assert_eq!(replay["receipt"]["reply_to"], root.event_ref);
    assert_eq!(
        surface
            .call(
                "TicketComment",
                input.clone(),
                context("conversation-again")
            )
            .await
            .unwrap(),
        replay
    );
    let record = backend.show(ticket.clone().into()).unwrap();
    assert_eq!(
        record
            .events
            .iter()
            .filter(|post| ticket::ticket_comment_author(post).is_some())
            .count(),
        2
    );
    let mut changed = input;
    changed["body"] = "Not the original input".into();
    assert!(
        surface
            .call("TicketComment", changed, context("conversation-changed"))
            .await
            .is_err()
    );
}

mod identity_search {
    include!("server_identity_search_tests.rs");
}

#[tokio::test]
async fn signed_case_references_never_require_relation_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let operations = ["ticket.case.update", "ticket.read"];
    let (api, subject, identity, source, id) = ticket_tools_fixture(dir.path(), &operations).await;
    let policy = api
        .config_store
        .current_subject_permission_policy(api.workspace_id(), &subject)
        .unwrap()
        .unwrap();
    set_test_subject_policy_as_owner(
        &api,
        &subject,
        test_operation_assignment(&api, &operations),
        policy.delegation.clone(),
    );
    let client = ticket_client(&api, identity, &source);
    let surface = TicketSurface::new(dir.path(), client.clone(), false).await;
    let backend = browser_ticket_backend(&api).unwrap();
    let initial = backend.show(id.clone().into()).unwrap();
    for (reference, key, action) in [
        (
            initial.meta.resource_key.unwrap(),
            "close",
            ticket::TicketCaseAction::Close {
                reason: ticket::TicketClosureReason::Completed,
            },
        ),
        (
            id.clone(),
            "correct",
            ticket::TicketCaseAction::CorrectClosure {
                reason: ticket::TicketClosureReason::NotPlanned,
            },
        ),
        (
            initial.meta.slug,
            "reopen",
            ticket::TicketCaseAction::Reopen,
        ),
    ] {
        let before = backend.show(id.clone().into()).unwrap();
        let mut input = serde_json::to_value(case_test_request(&before, key, action)).unwrap();
        input.as_object_mut().unwrap().remove("author");
        input["ticket"] = serde_json::json!(reference);
        let receipt = surface
            .call("TicketCaseUpdate", input, context(key))
            .await
            .unwrap();
        assert_eq!(receipt["accepted"], true);
        assert_eq!(receipt["operation_key"], key);
        assert_eq!(receipt["current_observation"]["status"], "observed");
    }
    assert_eq!(backend.show(id.into()).unwrap().case_history.len(), 3);

    // An exact replay via the actual key identifies the same judgment as
    // the first request via a key-shaped slug, without a second history entry.
    let mut numeric = ticket::NewTicket::new("Numeric slug");
    numeric.slug = Some("T-90001".into());
    let created = backend.create(numeric).unwrap();
    let before = backend.show(created.id.clone().into()).unwrap();
    let slug = before.meta.slug.as_str();
    let key = before.meta.resource_key.as_deref().unwrap();
    assert_eq!(slug, "T-90001");
    assert_ne!(key, slug);
    let operation_key = "numeric-slug-close";
    let mut input = serde_json::to_value(case_test_request(
        &before,
        operation_key,
        ticket::TicketCaseAction::Close {
            reason: ticket::TicketClosureReason::Completed,
        },
    ))
    .unwrap();
    input.as_object_mut().unwrap().remove("author");
    for reference in [slug, key] {
        input["ticket"] = serde_json::json!(reference);
        let receipt = surface
            .call("TicketCaseUpdate", input.clone(), context(operation_key))
            .await
            .unwrap();
        assert_eq!(receipt["accepted"], true);
        assert_eq!(receipt["operation_key"], operation_key);
        assert_eq!(receipt["current_observation"]["state"], "closed");
        let after = backend.show(created.id.clone().into()).unwrap();
        assert_eq!(after.case_history.len(), 1);
        assert_eq!(after.case_history[0].operation_key, operation_key);
    }
    assert!(
        client
            .requests
            .lock()
            .unwrap()
            .iter()
            .all(|(p, _, _)| p.ends_with("/case")
                || p.ends_with("/record")
                || p.ends_with("/identity")
                || p.ends_with("/authorization/check"))
    );
}

#[tokio::test]
async fn signed_case_large_history_keeps_one_acceptance_on_tool_and_wip() {
    for wip in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let operations = ["ticket.case.update", "ticket.read"];
        let (api, subject, identity, source, id) =
            ticket_tools_fixture(dir.path(), &operations).await;
        let policy = api
            .config_store
            .current_subject_permission_policy(api.workspace_id(), &subject)
            .unwrap()
            .unwrap();
        set_test_subject_policy_as_owner(
            &api,
            &subject,
            test_operation_assignment(&api, &operations),
            policy.delegation.clone(),
        );
        let backend = browser_ticket_backend(&api).unwrap();
        for index in 0..5 {
            backend
                .conversation_comment(
                    id.clone().into(),
                    ticket::TicketConversationComment {
                        operation_key: format!("comment-{index}"),
                        body: "private-thread".repeat(64000).into(),
                        mentions: vec![],
                        reply_to: None,
                        author: Some(ticket::TicketConversationPrincipal::User {
                            account_id: test_owner_actor().account_id.clone(),
                        }),
                    },
                )
                .unwrap();
        }
        let before = backend.show(id.clone().into()).unwrap();
        let key = "large-close";
        let mut input = serde_json::to_value(case_test_request(
            &before,
            key,
            ticket::TicketCaseAction::Close {
                reason: ticket::TicketClosureReason::Completed,
            },
        ))
        .unwrap();
        input.as_object_mut().unwrap().remove("author");
        input["ticket"] = serde_json::json!(before.meta.resource_key.unwrap());
        let client = ticket_client(&api, identity, &source);
        let surface = TicketSurface::new(dir.path(), client.clone(), wip).await;
        let receipt = surface
            .call("TicketCaseUpdate", input, context(key))
            .await
            .unwrap();
        assert_eq!(receipt["accepted"], true);
        assert_eq!(receipt["operation_key"], key);
        assert_eq!(receipt["current_observation"]["status"], "unavailable");
        assert_eq!(receipt["current_observation"]["cause"], "oversized");
        assert!(!receipt.to_string().contains("private-thread"));
        let after = backend.show(id.into()).unwrap();
        assert_eq!(after.case_history.len(), 1);
        assert_eq!(after.case_history[0].operation_key, key);
        let requests = client.requests.lock().unwrap();
        let business: Vec<_> = requests
            .iter()
            .filter(|(path, _, _)| !path.ends_with("/authorization/check"))
            .collect();
        assert_eq!(business.len(), 3);
        assert!(business[0].0.ends_with("/identity") && business[0].2.len() < 1024);
        assert!(business[1].0.ends_with("/case"));
        assert!(business[2].0.ends_with("/record") && business[2].2.len() > 8 * 1024 * 1024);
    }
}
