use super::*;

fn handler(client: Arc<dyn WorkspaceClient>) -> TicketCollectionWipHandler {
    let tools = native_ticket_tools(
        client,
        TicketFeatureAccess {
            coordination_read: true,
            ..Default::default()
        },
    )
    .unwrap();
    TicketCollectionWipHandler {
        tools: operation_map(
            tools
                .into_iter()
                .filter(|t| t.projection.surface == NativeTicketSurface::Collection)
                .collect(),
        ),
        collection_route: "/tickets".into(),
        merge_request_route: "/merge-requests".into(),
        observations: Default::default(),
    }
}

#[tokio::test]
async fn notification_wip_executes_same_read_and_honors_host_denial() {
    use authorization_support::{AuthorizedClient, ticket};
    for denied in [false, true] {
        let client = AuthorizedClient::new(json!({
            "items":[],"next_cursor":null,"source_checks":[]
        }));
        if !denied {
            client.grant("notification.diagnostics.read", ticket("T-755"));
        }
        let handler = handler(client.clone());
        let args = BTreeMap::from([(
            "filter".into(),
            json_to_wip(&json!({"ticket":"/tickets/T-755"})).unwrap(),
        )]);
        let result = handler
            .call(
                "notification_diagnostics",
                &args,
                WipCallContext {
                    result_namespaces: Default::default(),
                    execution: ToolExecutionContext::direct(),
                    security_context: "worker".into(),
                },
            )
            .await;
        assert_eq!(result.is_err(), denied);
        if denied {
            assert!(matches!(
                result,
                Err(WipOperationError::Protocol(ProtocolError {
                    code: ProtocolErrorCode::PermissionDenied,
                    ..
                }))
            ));
        }
        let authorizations = client.authorizations.lock().unwrap();
        assert_eq!(authorizations.len(), 1);
        assert_eq!(authorizations[0].operation, "notification.diagnostics.read");
        assert_eq!(authorizations[0].resource, ticket("T-755"));
        let requests = client.requests.lock().unwrap();
        assert_eq!(requests.len(), usize::from(!denied));
        if !denied {
            assert_eq!(requests[0].method, WorkspaceRequestMethod::Get);
            assert_eq!(
                requests[0].path,
                "/api/w/workspace/notification-diagnostics?ticket=T-755"
            );
        }
    }
}
use crate::worker::{WorkspaceClientError, WorkspaceRequest, WorkspaceResponse};
#[derive(Debug)]
struct Client {
    requests: Mutex<Vec<WorkspaceRequest>>,
    status: u16,
    body: String,
}
impl WorkspaceClient for Client {
    fn workspace_id(&self) -> Option<&str> {
        Some("workspace")
    }
    fn kind(&self) -> &str {
        "notification-test"
    }
    fn is_available(&self) -> bool {
        true
    }
    fn execute(
        &self,
        request: WorkspaceRequest,
    ) -> Result<WorkspaceResponse, WorkspaceClientError> {
        if request.path == "/api/w/workspace/authorization/check" {
            let _: server_api::authorization::OperationAuthorizationRequest =
                serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
            return Ok(WorkspaceResponse {
                content_type: Some("application/json".into()),
                status: 200,
                body: json!({"scope":null}).to_string(),
            });
        }
        self.requests.lock().unwrap().push(request);
        Ok(WorkspaceResponse {
            content_type: Some("application/json".into()),
            status: self.status,
            body: self.body.clone(),
        })
    }
}
#[tokio::test]
async fn notification_tool_and_wip_share_bounded_read_contract() {
    let client = Arc::new(Client {
        requests: Mutex::new(vec![]),
        status: 200,
        body: json!({"items":[{"source_id":"notification-source:5","source_event_id":"mr-event:m:e","event_kind":"mr_review","ticket":"T-755","recipient_role":"orchestrator","stage":"acceptance_unknown","acceptance_outcome_unknown":true,"target_resolution":"multiple_authorized_targets","retry_candidate":true,"model_processing_confirmed":false}],"next_cursor":null,"source_checks":[]}).to_string(),
    });
    let (meta, tool) = definition(client.clone())();
    let schema = jsonschema::validator_for(&meta.input_schema).unwrap();
    let input = json!({"ticket":"T-755","merge_request_id":"mr/1?","job_id":"job","cursor":"notification-source:4","limit":10});
    assert!(schema.is_valid(&input));
    let output = tool
        .execute(&input.to_string(), ToolExecutionContext::direct())
        .await
        .unwrap();
    let page: Value = serde_json::from_str(output.content.as_deref().unwrap()).unwrap();
    assert_eq!(page["items"][0]["acceptance_outcome_unknown"], true);
    assert_eq!(
        page["items"][0]["target_resolution"],
        "multiple_authorized_targets"
    );
    assert!(page["items"][0]["target_worker_id"].is_null());
    let requests = client.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, WorkspaceRequestMethod::Get);
    assert!(
        requests[0]
            .path
            .starts_with("/api/w/workspace/notification-diagnostics?")
    );
    assert!(requests[0].path.contains("merge_request_id=mr%2F1%3F"));
    assert!(requests[0].body.is_none());
    drop(requests);
    for bad in [
        json!({"limit":0}),
        json!({"limit":101}),
        json!({"job_id":""}),
        json!({"source_event_id":"x".repeat(513)}),
        json!({"worker_id":"forged"}),
        json!({"workspace_id":"other"}),
    ] {
        assert!(
            tool.execute(&bad.to_string(), ToolExecutionContext::direct())
                .await
                .is_err()
        );
    }
    assert_eq!(client.requests.lock().unwrap().len(), 1);
    let projection = native_ticket_operation(NAME).unwrap();
    assert_eq!(projection.operation, "notification_diagnostics");
    assert!(!projection.mutating);
    assert!(projection.identity_field.is_none());
    for access in [
        TicketFeatureAccess {
            coordination_read: true,
            ..Default::default()
        },
        TicketFeatureAccess::workspace_authoring(),
        TicketFeatureAccess::workflow(),
    ] {
        assert!(access.tool_names().contains(&NAME));
    }
}
#[tokio::test]
async fn notification_tool_rejects_raw_or_undeclared_backend_content() {
    for (status, body) in [
        (403, "SECRET-ERROR".to_string()),
        (
            200,
            json!({"items":[],"next_cursor":null,"source_checks":[],"credential":"SECRET"})
                .to_string(),
        ),
        (200, "not-json-SECRET".into()),
    ] {
        let (_, tool) = definition(Arc::new(Client {
            requests: Mutex::new(vec![]),
            status,
            body,
        }))();
        let error = tool
            .execute("{}", ToolExecutionContext::direct())
            .await
            .unwrap_err();
        assert!(!error.to_string().contains("SECRET"));
    }
}

// Transport fixture for the Feature contract; real Host/store binding is covered
// by the Server router connection test, not claimed by this model of the Host.
#[derive(Debug)]
pub(super) struct BoundClient {
    pub inner: Arc<authorization_support::AuthorizedClient>,
    pub bound: Mutex<Vec<String>>,
}
impl BoundClient {
    pub fn new(event: &str) -> Arc<Self> {
        Arc::new(Self {
            inner: authorization_support::AuthorizedClient::new(json!({
                "items":[],"next_cursor":null,"source_checks":[{
                    "resource_kind":"source_event","reference":event,"origin_present":true,"captured":true
                }]
            })),
            bound: Mutex::new(vec![]),
        })
    }
}
impl WorkspaceClient for BoundClient {
    fn workspace_id(&self) -> Option<&str> {
        Some("workspace")
    }
    fn kind(&self) -> &str {
        "bound-notification-fixture"
    }
    fn is_available(&self) -> bool {
        true
    }
    fn execute(
        &self,
        mut request: WorkspaceRequest,
    ) -> Result<WorkspaceResponse, WorkspaceClientError> {
        if request.path == "/api/w/workspace/authorization/bound-check" {
            use server_api::authorization::{
                BoundAuthorizationTarget, BoundOperationAuthorizationRequest,
                OperationAuthorizationRequest, PermissionResource,
            };
            let auth: BoundOperationAuthorizationRequest =
                serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
            let BoundAuthorizationTarget::NotificationSource { source_event_id } = auth.target
            else {
                panic!("wrong binding")
            };
            self.bound.lock().unwrap().push(source_event_id.clone());
            let job_id = match source_event_id.as_str() {
                "backend-job-notification:hash-A" | "legacy-A" => "Job-A",
                "backend-job-notification:hash-B" | "legacy-B" | "mr-event:legacy-B:e" => "Job-B",
                _ => {
                    return Ok(crate::worker::test_host_authorization_response(
                        403,
                        String::new(),
                    ));
                }
            };
            request.path = "/api/w/workspace/authorization/check".into();
            request.body = Some(
                serde_json::to_string(&OperationAuthorizationRequest {
                    operation: auth.operation,
                    resource: PermissionResource::Job {
                        workspace_id: "workspace".into(),
                        job_id: job_id.into(),
                    },
                })
                .unwrap(),
            );
        }
        self.inner.execute(request)
    }
}

#[tokio::test]
async fn notification_tool_and_wip_allow_only_the_requested_event_across_recipients() {
    use crate::wip::wip_to_json;
    use authorization_support::{AuthorizedClient, ticket};

    let event = "ticket-event:7";
    let input = json!({"ticket":"T-1", "source_event_id":event});
    let args = BTreeMap::from([(
        "filter".into(),
        json_to_wip(&json!({"ticket":"/tickets/T-1", "source_event_id":event})).unwrap(),
    )]);
    let item = |id: &str, role: &str, source: &str| {
        json!({
            "source_id":id, "source_event_id":source, "event_kind":"comment", "ticket":"T-1",
            "recipient_role":role, "stage":"awaiting_routing", "acceptance_outcome_unknown":false,
            "target_resolution":"unresolved", "retry_candidate":false, "model_processing_confirmed":false
        })
    };
    let first = item("notification-source:1", "orchestrator", event);
    let second = item("notification-source:2", "conversation_subject", event);
    let other = item("notification-source:2", "conversation_subject", "PRIVATE");
    let mut foreign = second.clone();
    foreign["ticket"] = json!("T-922");
    foreign["reason"] = json!("PRIVATE");
    let mut missing = foreign.clone();
    missing.as_object_mut().unwrap().remove("ticket");
    let check = |source: &str| json!({"resource_kind":"source_event", "reference":source, "origin_present":true, "captured":true});
    for (items, checks, valid) in [
        (json!([]), json!([]), true),
        (json!([first, second]), json!([check(event)]), true),
        (json!([first, other]), json!([check(event)]), false),
        (json!([foreign]), json!([check(event)]), false),
        (json!([first, foreign]), json!([check(event)]), false),
        (json!([missing]), json!([]), false),
        (json!([]), json!([check("PRIVATE")]), false),
        (
            json!([]),
            json!([{"resource_kind":"ticket", "reference":"PRIVATE", "captured":true}]),
            false,
        ),
    ] {
        let client = AuthorizedClient::new(json!({
            "items":items, "next_cursor":null, "source_checks":checks
        }));
        client.grant("notification.diagnostics.read", ticket("T-1"));
        let (_, tool) = definition(client.clone())();
        let direct = tool
            .execute(&input.to_string(), ToolExecutionContext::direct())
            .await;
        let native = handler(client.clone())
            .call(
                "notification_diagnostics",
                &args,
                WipCallContext {
                    result_namespaces: Default::default(),
                    execution: ToolExecutionContext::direct(),
                    security_context: "worker".into(),
                },
            )
            .await;
        let requests = client.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0], requests[1]);
        assert!(
            requests[0]
                .path
                .contains("source_event_id=ticket-event%3A7")
        );
        if valid {
            let (Ok(output), Ok(result)) = (direct, native) else {
                panic!("valid notification page rejected")
            };
            let page: Value = serde_json::from_str(output.content.as_deref().unwrap()).unwrap();
            assert_eq!(wip_to_json(&result.value).unwrap()["data"], page);
            assert_eq!(page["source_checks"], checks);
            let returned = page["items"].as_array().unwrap();
            let expected = items.as_array().unwrap();
            assert_eq!(returned.len(), expected.len());
            for (row, original) in returned.iter().zip(expected) {
                assert_eq!(row["source_event_id"], event);
                assert_eq!(row["source_id"], original["source_id"]);
                assert_eq!(row["recipient_role"], original["recipient_role"]);
            }
            continue;
        }
        let (
            Err(ToolError::ExecutionFailure(output)),
            Err(WipOperationError::OutcomeUnknownWithFailure { message, failure }),
        ) = (direct, native)
        else {
            panic!("foreign notification source not rejected with evidence")
        };
        assert!(!message.contains("PRIVATE") && !message.contains("T-922"));
        for result in [output, failure] {
            let content = result.content.as_deref().unwrap();
            assert!(!content.contains("PRIVATE") && !content.contains("T-922"));
            assert!(!result.summary.contains("T-922"));
            let evidence: ticket::TicketResponseFailure = serde_json::from_str(content).unwrap();
            assert_eq!(evidence.cause, ticket::TicketResponseCause::InvalidSuccess);
            assert_eq!(evidence.stage, ticket::TicketResponseStage::SuccessResponse);
            assert_eq!(evidence.status, Some(200));
            assert_eq!(
                evidence.operation,
                Some(Origin::SourceEventId(event.into()))
            );
            assert!(!result.summary.contains("PRIVATE"));
            assert!(result.attachments.is_empty());
        }
    }
}

#[derive(Debug)]
struct AliasClient {
    inner: Arc<authorization_support::AuthorizedClient>,
    record: Value,
}

impl WorkspaceClient for AliasClient {
    fn workspace_id(&self) -> Option<&str> {
        self.inner.workspace_id()
    }
    fn kind(&self) -> &str {
        "notification-alias-fixture"
    }
    fn is_available(&self) -> bool {
        true
    }
    fn execute(
        &self,
        request: WorkspaceRequest,
    ) -> Result<WorkspaceResponse, WorkspaceClientError> {
        let record = request.path.ends_with("/record");
        let mut response = self.inner.execute(request)?;
        if record {
            response.body = self.record.to_string();
        }
        Ok(response)
    }
}

#[tokio::test]
async fn notification_tool_and_wip_verify_internal_id_before_returning_public_ticket() {
    use crate::wip::wip_to_json;
    use authorization_support::{AuthorizedClient, ticket};

    let id = "00001INTERNAL";
    let event = "ticket-event:7";
    let input = json!({"ticket":id, "source_event_id":event});
    let args = BTreeMap::from([(
        "filter".into(),
        json_to_wip(&json!({"ticket":format!("/tickets/{id}"), "source_event_id":event})).unwrap(),
    )]);
    for (record_id, key, allowed) in [
        (id, "T-1", true),
        (id, "T-922", true),
        ("00002PRIVATE", "T-1", true),
        (id, "T-1", false),
    ] {
        let inner = AuthorizedClient::new(json!({
            "items":[{
                "source_id":"notification-source:1", "source_event_id":event, "ticket":"T-1",
                "event_kind":"comment", "recipient_role":"orchestrator", "stage":"awaiting_routing",
                "acceptance_outcome_unknown":false, "target_resolution":"unresolved",
                "retry_candidate":false, "model_processing_confirmed":false
            }], "source_checks":[], "next_cursor":null
        }));
        inner.grant("notification.diagnostics.read", ticket(id));
        if allowed {
            inner.grant("ticket.read", ticket(id));
        }
        let client = Arc::new(AliasClient {
            inner: inner.clone(),
            record: json!({
                "meta":{"id":record_id, "resource_key":key, "slug":"test", "title":"PRIVATE",
                    "status":"Open", "kind":"task", "priority":"normal", "labels":[], "risk_flags":[],
                    "workflow_state":"open", "workflow_state_explicit":true, "raw":{}},
                "document":{"body":"PRIVATE", "raw_frontmatter":{}}, "events":[], "artifacts":[],
                "relations":{"outgoing":[], "incoming":[], "blockers":[], "notices":[]}, "case_history":[]
            }),
        });
        let (_, tool) = definition(client.clone())();
        let direct = tool
            .execute(&input.to_string(), ToolExecutionContext::direct())
            .await;
        let native = handler(client)
            .call(
                "notification_diagnostics",
                &args,
                WipCallContext {
                    result_namespaces: Default::default(),
                    execution: ToolExecutionContext::direct(),
                    security_context: "worker".into(),
                },
            )
            .await;
        let auth = inner.authorizations.lock().unwrap();
        assert_eq!(auth.len(), 4);
        for pair in auth.chunks_exact(2) {
            assert_eq!(pair[0].operation, "notification.diagnostics.read");
            assert_eq!(pair[1].operation, "ticket.read");
            assert!(pair.iter().all(|request| request.resource == ticket(id)));
        }
        let requests = inner.requests.lock().unwrap();
        assert_eq!(requests.len(), if allowed { 4 } else { 2 });
        if !allowed {
            assert!(requests.iter().all(|r| !r.path.ends_with("/record")));
            assert!(matches!(direct, Err(ToolError::StructuredConflict { .. })));
            assert!(matches!(
                native,
                Err(WipOperationError::Protocol(ProtocolError {
                    code: ProtocolErrorCode::PermissionDenied,
                    ..
                }))
            ));
            continue;
        }
        for pair in requests.chunks_exact(2) {
            assert!(pair[0].path.contains("ticket=00001INTERNAL"));
            assert_eq!(pair[1].method, WorkspaceRequestMethod::Get);
            assert_eq!(
                pair[1].path,
                "/api/w/workspace/tickets/00001INTERNAL/record"
            );
        }
        if record_id == id && key == "T-1" {
            let (Ok(output), Ok(result)) = (direct, native) else {
                panic!("verified internal Ticket rejected")
            };
            let page: Value = serde_json::from_str(output.content.as_deref().unwrap()).unwrap();
            let wip = wip_to_json(&result.value).unwrap();
            assert_eq!(wip["data"], page);
            assert_eq!(page["items"][0]["ticket"], "T-1");
            assert!(!wip.to_string().contains("PRIVATE"));
        } else {
            let (
                Err(ToolError::ExecutionFailure(output)),
                Err(WipOperationError::OutcomeUnknownWithFailure { message, failure }),
            ) = (direct, native)
            else {
                panic!("unverified Ticket alias not rejected")
            };
            assert!(!message.contains("PRIVATE"));
            for result in [output, failure] {
                let content = result.content.as_deref().unwrap();
                assert!(!content.contains("PRIVATE") && !content.contains("T-922"));
                let evidence: ticket::TicketResponseFailure =
                    serde_json::from_str(content).unwrap();
                assert_eq!(evidence.cause, ticket::TicketResponseCause::InvalidSuccess);
                assert_eq!(
                    evidence.operation,
                    Some(Origin::SourceEventId(event.into()))
                );
            }
        }
    }
}

#[tokio::test]
async fn notification_failure_keeps_source_identity_not_proxy_text_or_a_delivery_verdict() {
    for (status, body, cause) in [
        (409, "SECRET HTTP status 404".into(), "invalid_envelope"),
        (200, "x".repeat(1024 * 1024 + 1), "oversized"),
    ] {
        let client = Arc::new(Client {
            requests: Default::default(),
            status,
            body,
        });
        let (_, tool) = definition(client.clone())();
        let error = tool
            .execute(
                r#"{"ticket":"T-1","source_event_id":"ticket-event:7"}"#,
                ToolExecutionContext::direct(),
            )
            .await
            .unwrap_err();
        let text = error.to_string();
        let ToolError::ExecutionFailure(output) = &error else {
            panic!("missing source evidence")
        };
        let evidence: ticket::TicketResponseFailure =
            serde_json::from_str(output.content.as_deref().unwrap()).unwrap();
        assert_eq!(
            evidence.operation,
            Some(Origin::SourceEventId("ticket-event:7".into()))
        );
        assert!(text.contains(cause) && !text.contains("SECRET"));
        assert!(matches!(
            map_ticket_tool_error(error),
            WipOperationError::OutcomeUnknownWithFailure { .. }
        ));
        assert_eq!(client.requests.lock().unwrap().len(), 1);
    }
}
