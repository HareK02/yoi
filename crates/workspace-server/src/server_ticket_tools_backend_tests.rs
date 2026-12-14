// Tools/WIP -> per-request Runtime signature -> production router/SQLite.
// Reuses the workdirless tracking fixture; its Runtime records execution rather
// than creating sessions. No LLM, repository, live service or delivery E2E here.
// Run: cargo test -p yoi-workspace-server --lib tools_backend_tests
use agen::tool::{Tool, ToolError, ToolExecutionContext, ToolOutput};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use worker::feature::builtin::ticket::{TicketFeature, TicketFeatureAccess};
use worker::{
    WorkspaceClient, WorkspaceClientError, WorkspaceRequest, WorkspaceRequestMethod,
    WorkspaceResponse,
};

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
            let bytes = to_bytes(response.into_body(), 2 * 1024 * 1024)
                .await
                .map_err(|e| WorkspaceClientError::Request(e.to_string()))?;
            let body = String::from_utf8(bytes.to_vec()).unwrap();
            let mutation = request.path.ends_with("/assignment-answer")
                || request.path.ends_with("/implementation-results")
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
        // Observe the real item representation before invoking a mutation. Tracking
        // reads alone do not establish the Ticket WIP object validator. Explicit
        // refresh also reconciles stale observations after an unknown result;
        // it does not resend the operation or manufacture an observed CAS value.
        let inspected = execute_tool(
            self.tools["Inspect"].clone(),
            serde_json::json!({"path":path,"refresh":true}),
            ToolExecutionContext::direct(),
        )
        .await?;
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
        if name == "TicketAssignmentAnswer" {
            let fields = input.as_object_mut().unwrap();
            let observed = serde_json::json!({
                "assignment_id": fields.remove("assignment_id").unwrap(),
                "expected_last_event_id": fields.remove("expected_last_event_id").unwrap(),
            });
            fields.insert("observed".into(), observed);
        }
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
            "TicketAssignmentTrackingQuery" => "assignment_tracking_query",
            "TicketAssignmentAnswer" => "assignment_answer",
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
        let (api, _, identity, source, ticket) = tracking_fixture(dir.path()).await;
        extend_test_assignment_operations(
            &api,
            &ensure_test_assignment_subject(&api),
            &["ticket.edit_post"],
        );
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ticket_public_roundtrip_observed_answer_replays_without_changing_waiting_delegation() {
    for wip in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (api, runtime, identity, source, ticket) = tracking_fixture(dir.path()).await;
        let current = assign_tracking(&api, &identity, &source, &ticket).await;
        let input_count = runtime.input_requests.lock().unwrap().len();
        let client = ticket_client(&api, identity, &source);
        let surface = TicketSurface::new(dir.path(), client.clone(), wip).await;
        let observed = surface
            .call(
                "TicketAssignmentTrackingQuery",
                serde_json::json!({"ticket":ticket}),
                context("read"),
            )
            .await
            .unwrap();
        assert_eq!(observed[0]["assignment_id"], current.assignment_id);
        assert_eq!(
            observed[0]["last_event_id"],
            serde_json::to_value(&current.last_event_id).unwrap()
        );
        assert_eq!(observed[0]["tracking"]["status"], "waiting");
        let input = serde_json::json!({"ticket":ticket,"assignment_id":observed[0]["assignment_id"],"expected_last_event_id":observed[0]["last_event_id"],"operation_key":"answer-observed","body":"Use the bounded option"});
        client.lose_next_response.store(true, Ordering::SeqCst);
        let error = surface
            .call("TicketAssignmentAnswer", input.clone(), context("answer"))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("outcome unknown"), "{error}");
        let writes = || {
            client
                .requests
                .lock()
                .unwrap()
                .iter()
                .filter(|(p, _, _)| p.ends_with("/assignment-answer"))
                .cloned()
                .collect::<Vec<_>>()
        };
        assert_eq!(writes().len(), 1, "unknown outcome must not silently retry");
        let committed: serde_json::Value = serde_json::from_str(&writes()[0].2).unwrap();
        let receipt = surface
            .call("TicketAssignmentAnswer", input.clone(), context("answer"))
            .await
            .unwrap();
        assert_eq!(receipt, committed);
        assert_eq!(
            surface
                .call("TicketAssignmentAnswer", input.clone(), context("answer"))
                .await
                .unwrap(),
            receipt
        );
        assert_eq!(receipt["assignment_id"], observed[0]["assignment_id"]);
        let mut stale = input.clone();
        stale["operation_key"] = "stale-answer".into();
        stale["expected_last_event_id"] = "unobserved-event".into();
        let error = surface
            .call("TicketAssignmentAnswer", stale, context("stale"))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("409"), "{error}");
        let mut refused = input.clone();
        refused["body"] = "Different answer under same operation".into();
        let error = surface
            .call("TicketAssignmentAnswer", refused, context("answer"))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("409"), "{error}");
        // A valid Runtime signature is not a Worker membership grant. The
        // Backend must reject this unregistered source through the same tools.
        // Activate the real Feature while the source is registered, then lose
        // membership before dispatch. Otherwise activation itself correctly rejects
        // the fixture before it can exercise the operation's authentication check.
        let denied = ticket_client(&api, (*client.identity).clone(), &source);
        let denied_surface =
            TicketSurface::new(&dir.path().join("denied"), denied.clone(), wip).await;
        *denied.source.lock().unwrap() = RuntimeWorkerRef::new(
            source.runtime_id.clone(),
            "00000000-0000-7000-8000-000000000099",
        );
        let error = denied_surface
            .call("TicketAssignmentAnswer", input.clone(), context("denied"))
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("worker_catalog_membership"),
            "{error}"
        );
        assert_eq!(
            runtime.input_requests.lock().unwrap().len(),
            input_count,
            "self Answer must not enqueue a new input to its own Orchestrator"
        );
        let saved = browser_ticket_backend(&api)
            .unwrap()
            .show(ticket.clone().into())
            .unwrap();
        let events: Vec<_> = saved
            .events
            .iter()
            .filter(|e| e.kind == ticket::TicketEventKind::Comment && e.sent_input.is_some())
            .collect();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].body.as_str(), input["body"].as_str().unwrap());
        assert_eq!(
            events[0].author.as_deref(),
            Some(format!("worker:{}/{}", source.runtime_id, source.worker_id).as_str())
        );
        let pending_before = api
            .store
            .list_pending_ticket_assignment_deliveries(TEST_WORKSPACE_ID, 100)
            .unwrap();
        browser_ticket_backend(&api)
            .unwrap()
            .edit_post(
                ticket.clone().into(),
                ticket::TicketPostEdit {
                    event_ref: events[0].event_ref.clone(),
                    expected_body: events[0].body.clone(),
                    body: ticket::MarkdownText::new("Edited conversation, not another input"),
                    author: events[0].author.clone().unwrap(),
                },
            )
            .unwrap();
        for view in ["detail", "history", "post"] {
            let mut read = serde_json::json!({"id": ticket, "view": view});
            if view == "post" {
                read["event_ref"] = events[0].event_ref.clone().into();
            }
            let result = surface
                .call("ShowTicket", read, context("read-edited"))
                .await
                .unwrap();
            let post = if view == "post" {
                &result["post"]
            } else {
                result["thread"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|post| post["event_ref"] == events[0].event_ref)
                    .unwrap()
            };
            assert_eq!(post["body"], "Edited conversation, not another input");
            assert_eq!(post["sent_input"]["body"], input["body"]);
            assert_eq!(post["sent_input"]["assignment_id"], current.assignment_id);
            assert_eq!(post["sent_input"]["body_truncated"], false);
        }
        assert_eq!(
            api.store
                .list_pending_ticket_assignment_deliveries(TEST_WORKSPACE_ID, 100)
                .unwrap(),
            pending_before,
            "editing and model reads must not create another delivery"
        );
        assert_eq!(runtime.input_requests.lock().unwrap().len(), input_count);
        assert_eq!(
            api.store
                .get_ticket_assignment_tracking(TEST_WORKSPACE_ID, &ticket, &current.assignment_id)
                .unwrap()
                .unwrap(),
            current
        );
        assert_eq!(
            surface
                .call(
                    "TicketAssignmentTrackingQuery",
                    serde_json::json!({"ticket":ticket}),
                    context("read-after")
                )
                .await
                .unwrap(),
            observed
        );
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
        let (api, _runtime, identity, source, bound_id) = tracking_fixture(dir.path()).await;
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
        let subject = ensure_test_assignment_subject(&api);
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
                "Tracking authority",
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
                "Tracking authority",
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
        let (api, _runtime, identity, source, ticket) = tracking_fixture(dir.path()).await;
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
async fn implementation_result_tool_and_wip_keep_host_owned_retry_identity_without_assignments() {
    for wip in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (api, _runtime, identity, source, ticket) = tracking_fixture(dir.path()).await;
        // Deliberately do not call assign_tracking: reporting needs no delegation/MR.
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
        let committed: serde_json::Value = serde_json::from_str(&writes()[0].2).unwrap();
        let receipt = surface
            .call(
                "TicketImplementationResult",
                input.clone(),
                context("report-a"),
            )
            .await
            .unwrap();
        assert_eq!(receipt, committed);
        assert_eq!(
            surface
                .call(
                    "TicketImplementationResult",
                    input.clone(),
                    context("report-a")
                )
                .await
                .unwrap(),
            receipt
        );
        assert_eq!(receipt["request"]["body"], input["body"]);
        assert_eq!(report_counts(&api), (1, 1));
        let query = serde_json::json!({"ticket":ticket,"result_id":receipt["result_id"]});
        let denied = surface
            .call(
                "TicketImplementationResultQuery",
                query.clone(),
                context("query-denied"),
            )
            .await
            .unwrap_err();
        assert!(
            denied.to_string().contains("host_authorization_denied"),
            "{denied}"
        );
        // Writing a result does not implicitly authorize reading it.
        grant_test_ticket_operations(
            &api,
            &ensure_test_assignment_subject(&api),
            &ticket,
            &["ticket.implementation_result.read"],
        );
        let queried = surface
            .call("TicketImplementationResultQuery", query, context("query"))
            .await
            .unwrap();
        assert_eq!(queried, receipt);
        let mut changed = input.clone();
        changed["body"] = "Different body".into();
        let error = surface
            .call("TicketImplementationResult", changed, context("report-a"))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("409"), "{error}");
        assert_eq!(report_counts(&api), (1, 1));
        let other = surface
            .call("TicketImplementationResult", input, context("report-b"))
            .await
            .unwrap();
        assert_ne!(other["result_id"], receipt["result_id"]);
        assert_eq!(report_counts(&api), (2, 2));
        assert_eq!(
            browser_ticket_backend(&api)
                .unwrap()
                .show(ticket.clone().into())
                .unwrap(),
            before
        );
        assert!(
            api.store
                .get_current_ticket_role_assignment(
                    TEST_WORKSPACE_ID,
                    &ticket,
                    TicketAssignmentRole::Orchestrator
                )
                .unwrap()
                .is_none()
        );
        assert!(
            api.store
                .get_active_ticket_role_assignment(
                    TEST_WORKSPACE_ID,
                    &ticket,
                    TicketAssignmentRole::Worker
                )
                .unwrap()
                .is_none()
        );
        let conn = rusqlite::Connection::open(&api.config.database_path).unwrap();
        let suppressed: i64 = conn.query_row("SELECT count(*) FROM notification_sources s JOIN notification_decisions d ON d.source_sequence=s.sequence WHERE s.kind='implementation_result' AND d.disposition='suppress' AND d.reason='no_recipient'", [], |r| r.get(0)).unwrap();
        assert_eq!(suppressed, 2);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn conversation_tool_signed_roundtrip_preserves_reply_and_exact_unknown_receipt_without_assignment() {
    let dir = tempfile::tempdir().unwrap();
    let (api, _, identity, source, ticket) = tracking_fixture(dir.path()).await;
    let subject = current_assignment_subject_source(&api, &source).unwrap();
    grant_test_ticket_operations(&api, &subject, &ticket, &["ticket.event.add", "ticket.read"]);
    let backend = browser_ticket_backend(&api).unwrap();
    let root = backend.conversation_comment(ticket.clone().into(), ticket::TicketConversationComment {
        operation_key: "conversation-user-root".into(), body: "Original user question".into(),
        mentions: vec![], reply_to: None,
        author: Some(ticket::TicketConversationPrincipal::User { account_id: test_owner_actor().account_id.clone() }),
    }).unwrap();
    let client = ticket_client(&api, identity, &source);
    let surface = TicketSurface::new(dir.path(), client.clone(), false).await;
    let input = serde_json::json!({"ticket":ticket,"operation_key":"conversation-reply-tool","body":"Authenticated Subject reply","mentions":[{"kind":"user","account_id":test_owner_actor().account_id}],"reply_to":root.event_ref});
    client.lose_next_response.store(true, Ordering::SeqCst);
    let error = surface.call("TicketComment", input.clone(), context("conversation-lost")).await.unwrap_err();
    assert!(error.to_string().contains("outcome unknown"), "{error}");
    let replay = surface.call("TicketComment", input.clone(), context("conversation-replay")).await.unwrap();
    assert_eq!(replay["receipt"]["author"], serde_json::json!({"kind":"subject","subject_id":subject}));
    assert_eq!(replay["receipt"]["reply_to"], root.event_ref);
    assert_eq!(surface.call("TicketComment",input.clone(),context("conversation-again")).await.unwrap(),replay);
    let record = backend.show(ticket.clone().into()).unwrap();
    assert_eq!(record.events.iter().filter(|post|ticket::ticket_comment_author(post).is_some()).count(),2);
    assert!(api.store.get_current_ticket_role_assignment(TEST_WORKSPACE_ID,&ticket,TicketAssignmentRole::Orchestrator).unwrap().is_none());
    let mut changed = input; changed["body"] = "Not the original input".into();
    assert!(surface.call("TicketComment",changed,context("conversation-changed")).await.is_err());
}

mod identity_search {
    include!("server_identity_search_tests.rs");
}
