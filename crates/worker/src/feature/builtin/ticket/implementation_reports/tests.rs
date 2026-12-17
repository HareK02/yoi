use super::*;
use crate::worker::{WorkspaceClientError, WorkspaceRequest, WorkspaceResponse};

#[derive(Debug)]
struct Transport {
    requests: Mutex<Vec<WorkspaceRequest>>,
    response: Result<WorkspaceResponse, String>,
    available: bool,
}
impl WorkspaceClient for Transport {
    fn authorize_operation(
        &self,
        _: &str,
        _: &server_api::authorization::PermissionResource,
    ) -> Result<(), WorkspaceClientError> {
        Ok(())
    }
    fn workspace_id(&self) -> Option<&str> {
        self.available.then_some("workspace")
    }
    fn kind(&self) -> &str {
        "implementation-report-test"
    }
    fn is_available(&self) -> bool {
        self.available
    }
    fn execute(
        &self,
        request: WorkspaceRequest,
    ) -> Result<WorkspaceResponse, WorkspaceClientError> {
        let write = request.path.ends_with("/implementation-results") && request.body.is_some();
        self.requests.lock().unwrap().push(request.clone());
        if write
            && let Ok(response) = &self.response
            && response.status == 200
        {
            let mut receipt: Value = serde_json::from_str(&response.body).unwrap();
            receipt["request"] = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
            return Ok(WorkspaceResponse {
                body: receipt.to_string(),
                ..response.clone()
            });
        }
        self.response.clone().map_err(WorkspaceClientError::Request)
    }
}
fn transport(status: u16, body: Value) -> Arc<Transport> {
    Arc::new(Transport {
        requests: Mutex::new(vec![]),
        available: true,
        response: Ok(WorkspaceResponse {
            content_type: Some("application/json".into()),
            status,
            body: body.to_string(),
        }),
    })
}
pub(super) fn cases() -> Vec<(ReportKind, Value, Value)> {
    vec![
        (
            ReportKind::ImplementationResult,
            json!({"ticket":"T-743","kind":"result","body":"Research without an MR","merge_request":null}),
            json!({"result_id":"result-id","ticket_id":"T-743","created_at":"now","request":{"operation_key":"ticket-implementation-result:T-743:direct","kind":"result","body":"Research without an MR","merge_request":null}}),
        ),
        (
            ReportKind::ImplementationResultQuery,
            json!({"ticket":"T-743","result_id":"result-id"}),
            json!({"result_id":"result-id","ticket_id":"T-743","created_at":"now","request":{"operation_key":"result-1","kind":"result","body":"Research without an MR","merge_request":null}}),
        ),
    ]
}
// Paired inputs exercise the two public contracts against identical domain requests.
pub(super) fn native_args(kind: ReportKind, input: &Value) -> BTreeMap<String, WipValue> {
    let value = match kind {
        ReportKind::ImplementationResult => {
            json!({"kind":input["kind"],"body":input["body"]})
        }
        ReportKind::ImplementationResultQuery => json!({"result_id":input["result_id"]}),
    };
    match json_to_wip(&value).unwrap() {
        WipValue::Record(fields) => fields,
        _ => unreachable!(),
    }
}
#[tokio::test]
async fn implementation_result_schema_exposes_only_report_facts_and_rejects_forged_fields() {
    let (kind, input, response) = cases()
        .into_iter()
        .find(|(kind, _, _)| matches!(kind, ReportKind::ImplementationResult))
        .unwrap();
    let client = transport(200, response);
    let (meta, tool) = definition(client.clone(), kind)();
    let properties = meta.input_schema["properties"].as_object().unwrap();
    assert_eq!(properties.len(), 4);
    for field in ["ticket", "kind", "body", "merge_request"] {
        assert!(properties.contains_key(field), "missing {field}");
    }
    assert_eq!(meta.input_schema["additionalProperties"], false);
    let schema = jsonschema::validator_for(&meta.input_schema).unwrap();
    let mut minimal = input.clone();
    minimal.as_object_mut().unwrap().remove("merge_request");
    assert!(schema.is_valid(&minimal));
    assert!(serde_json::from_value::<ImplementationResultInput>(minimal).is_ok());
    for field in [
        "operation_key",
        "assignment_id",
        "orchestrator_assignment_id",
        "result_id",
        "call_id",
        "request",
        "actor",
        "runtime_id",
        "worker_id",
    ] {
        let mut forged = input.clone();
        forged[field] = json!("forged");
        assert!(!schema.is_valid(&forged), "schema accepts {field}");
        assert!(serde_json::from_value::<ImplementationResultInput>(forged.clone()).is_err());
        assert!(matches!(
            tool.execute(&forged.to_string(), ToolExecutionContext::direct())
                .await,
            Err(ToolError::InvalidArgument(_))
        ));
    }
    assert!(client.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn implementation_result_query_requires_result_id_and_rejects_operation_key_before_dispatch()
{
    let client = transport(200, json!({}));
    let (meta, tool) = definition(client.clone(), ReportKind::ImplementationResultQuery)();
    let schema = jsonschema::validator_for(&meta.input_schema).unwrap();
    assert!(schema.is_valid(&json!({"ticket":"T-1","result_id":"one"})));
    for input in [
        json!({"ticket":"T-1"}),
        json!({"ticket":"T-1","operation_key":"two"}),
        json!({"ticket":"T-1","result_id":"one","operation_key":"two"}),
    ] {
        assert!(!schema.is_valid(&input));
        assert!(matches!(
            tool.execute(&input.to_string(), ToolExecutionContext::direct())
                .await,
            Err(ToolError::InvalidArgument(_))
        ));
    }
    assert!(client.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn implementation_result_transport_key_uses_only_trusted_invocation_identity() {
    let (kind, input, response) = cases()
        .into_iter()
        .find(|(kind, _, _)| matches!(kind, ReportKind::ImplementationResult))
        .unwrap();
    let client = transport(200, response);
    let (_, tool) = definition(client.clone(), kind)();
    for ctx in [
        ToolExecutionContext::new("call-a", "batch-a", 0),
        ToolExecutionContext::new("call-a", "batch-b", 7),
        ToolExecutionContext::new("call-b", "batch-a", 0),
    ] {
        tool.execute(&input.to_string(), ctx).await.unwrap();
    }
    let requests = client.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0], requests[1]);
    assert_ne!(requests[0], requests[2]);
    for (request, call_id) in requests.iter().zip(["call-a", "call-a", "call-b"]) {
        assert_eq!(request.method, WorkspaceRequestMethod::Post);
        assert!(
            request
                .path
                .ends_with("/tickets/T-743/implementation-results")
        );
        let body: Value = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
        let mut expected = input.clone();
        expected.as_object_mut().unwrap().remove("ticket");
        expected["operation_key"] = json!(format!("ticket-implementation-result:T-743:{call_id}"));
        assert_eq!(body, expected);
        assert!(body.get("assignment_id").is_none());
        assert!(body.get("orchestrator_assignment_id").is_none());
    }
}

#[tokio::test]
async fn lost_report_response_retains_host_key_without_query_or_resubmission() {
    let client = Arc::new(Transport {
        requests: Mutex::new(vec![]),
        available: true,
        response: Err("response lost".into()),
    });
    let (_, tool) = definition(client.clone(), ReportKind::ImplementationResult)();
    let input = json!({"ticket":"T-743","kind":"result","body":"Done"});
    let Err(ToolError::ExecutionFailure(output)) = tool
        .execute(
            &input.to_string(),
            ToolExecutionContext::new("call-a", "batch", 0),
        )
        .await
    else {
        panic!("expected unconfirmed report evidence")
    };
    let failure: ticket::TicketResponseFailure =
        serde_json::from_str(output.content.as_deref().unwrap()).unwrap();
    assert_eq!(failure.cause, ticket::TicketResponseCause::Unconfirmed);
    assert_eq!(
        failure.operation,
        Some(Origin::OperationKey(
            "ticket-implementation-result:T-743:call-a".into()
        ))
    );
    let requests = client.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, WorkspaceRequestMethod::Post);
}

#[tokio::test]
async fn implementation_result_missing_or_invalid_context_fails_before_dispatch() {
    let (kind, input, response) = cases()
        .into_iter()
        .find(|(kind, _, _)| matches!(kind, ReportKind::ImplementationResult))
        .unwrap();
    let client = transport(200, response);
    let (_, tool) = definition(client.clone(), kind)();
    for call_id in [
        String::new(),
        " \t".into(),
        "call\nforged".into(),
        "x".repeat(1025),
    ] {
        let error = tool
            .execute(
                &input.to_string(),
                ToolExecutionContext::new(call_id, "batch", 0),
            )
            .await
            .unwrap_err();
        assert!(matches!(error, ToolError::InvalidArgument(_)));
        assert!(error.to_string().contains("tool call_id"));
    }
    // A valid call ID must also fit the bounded transport key after namespacing.
    assert!(matches!(
        tool.execute(
            &input.to_string(),
            ToolExecutionContext::new("x".repeat(1024), "batch", 0),
        )
        .await,
        Err(ToolError::InvalidArgument(_))
    ));
    assert!(client.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn implementation_result_validates_report_body_ticket_kind_and_optional_mr() {
    let (kind, input, response) = cases()
        .into_iter()
        .find(|(kind, _, _)| matches!(kind, ReportKind::ImplementationResult))
        .unwrap();
    let client = transport(200, response);
    let (meta, tool) = definition(client.clone(), kind)();
    let schema = jsonschema::validator_for(&meta.input_schema).unwrap();
    let mut invalid_inputs = vec![];
    for body in [
        String::new(),
        " \n".into(),
        "x".repeat(16385),
        "text\0hidden".into(),
        "é".repeat(8193),
    ] {
        let mut invalid = input.clone();
        invalid["body"] = json!(body);
        invalid_inputs.push(invalid);
    }
    for value in [String::new(), " \t".into(), "x\n".into(), "x".repeat(1025)] {
        let mut invalid = input.clone();
        invalid["ticket"] = json!(value);
        invalid_inputs.push(invalid);
        for field in ["merge_request_id", "subject_ref"] {
            let mut invalid = input.clone();
            invalid["merge_request"] = json!({"merge_request_id":"MR-1","subject_ref":"source"});
            invalid["merge_request"][field] = json!(value);
            invalid_inputs.push(invalid);
        }
    }
    for value in [json!("done"), json!(null), json!(42)] {
        let mut invalid = input.clone();
        invalid["kind"] = value;
        assert!(!schema.is_valid(&invalid));
        invalid_inputs.push(invalid);
    }
    for mr in [
        json!({"merge_request_id":"MR-1"}),
        json!({"merge_request_id":"MR-1","subject_ref":"source","operation_key":"forged"}),
    ] {
        let mut invalid = input.clone();
        invalid["merge_request"] = mr;
        assert!(!schema.is_valid(&invalid));
        invalid_inputs.push(invalid);
    }
    for invalid in invalid_inputs {
        assert!(matches!(
            tool.execute(&invalid.to_string(), ToolExecutionContext::direct())
                .await,
            Err(ToolError::InvalidArgument(_))
        ));
    }
    assert!(client.requests.lock().unwrap().is_empty());
    for (index, report_kind) in ["handoff", "result", "blocker"].into_iter().enumerate() {
        let mut valid = input.clone();
        valid["kind"] = json!(report_kind);
        valid["body"] = json!("é".repeat(8192));
        if index == 0 {
            valid.as_object_mut().unwrap().remove("merge_request");
        } else if index == 2 {
            valid["merge_request"] = json!({"merge_request_id":"MR-1","subject_ref":"source"});
        }
        assert!(schema.is_valid(&valid));
        tool.execute(
            &valid.to_string(),
            ToolExecutionContext::new(format!("call-{index}"), "batch", index),
        )
        .await
        .unwrap();
    }
    assert_eq!(client.requests.lock().unwrap().len(), 3);
}

#[test]
fn report_normal_and_wip_access_excludes_mutations_for_read_only_and_review() {
    for access in [
        TicketFeatureAccess::read_only(),
        TicketFeatureAccess::review(),
    ] {
        let client = transport(200, json!({}));
        let normal = enabled_ticket_definitions(client.clone(), access);
        let native = native_ticket_tools(client, access).unwrap();
        for name in TOOL_NAMES {
            let read_only = *name == "TicketImplementationResultQuery";
            assert_eq!(normal.iter().any(|d| d().0.name == *name), read_only);
            assert_eq!(native.iter().any(|t| t.name == *name), read_only);
            let operation = native_ticket_operation(name).unwrap();
            assert_eq!(operation.identity_field, Some("ticket"));
            assert_eq!(operation.mutating, !read_only);
        }
    }
}
#[tokio::test]
async fn ticket_query_closure_reason_is_typed_and_not_a_classification_tag() {
    let client = transport(
        200,
        json!({"items":[],"page":{"has_more":false,"next_cursor":null}}),
    );
    let (meta, tool) =
        workspace_ticket_read_definition(client.clone(), WorkspaceTicketReadKind::Query)();
    let schema = jsonschema::validator_for(&meta.input_schema).unwrap();
    let input = json!({"states":["closed"],"closure_reason":"completed","tag_ids":["tag-bug"]});
    assert!(schema.is_valid(&input));
    let invalid = json!({"closure_reason":"bug"});
    assert!(!schema.is_valid(&invalid));
    assert!(matches!(
        tool.execute(&invalid.to_string(), ToolExecutionContext::direct())
            .await,
        Err(ToolError::InvalidArgument(_))
    ));
    tool.execute(&input.to_string(), ToolExecutionContext::direct())
        .await
        .unwrap();
    let requests = client.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    let body: Value = serde_json::from_str(requests[0].body.as_deref().unwrap()).unwrap();
    assert_eq!(body["closure_reason"], "completed");
    assert_eq!(body["tag_ids"], json!(["tag-bug"]));
}

#[tokio::test]
async fn implementation_result_wip_and_native_dispatch_preserve_trusted_call_context() {
    let (kind, input, response) = cases()
        .into_iter()
        .find(|(kind, _, _)| matches!(kind, ReportKind::ImplementationResult))
        .unwrap();
    let client = transport(200, response);
    let (_, direct_tool) = definition(client.clone(), kind)();
    direct_tool
        .execute(
            &input.to_string(),
            ToolExecutionContext::new("call-a", "native", 0),
        )
        .await
        .unwrap();
    let tools = native_ticket_tools(client.clone(), TicketFeatureAccess::workflow()).unwrap();
    let handler = TicketItemWipHandler {
        tools: operation_map(
            tools
                .into_iter()
                .filter(|t| t.projection.surface == NativeTicketSurface::Item)
                .collect(),
        ),
        ticket_reference: "T-743".into(),
        collection_route: "/tickets".into(),
        merge_request_route: "/merge-requests".into(),
        observations: Arc::new(Mutex::new(TicketObservationState::default())),
    };
    let args = native_args(kind, &input);
    for call_id in ["call-a", "call-b"] {
        handler
            .call(
                "implementation_result",
                &args,
                WipCallContext {
                    result_namespaces: Default::default(),
                    execution: ToolExecutionContext::new(call_id, "wip", 3),
                    security_context: "worker".into(),
                },
            )
            .await
            .unwrap_or_else(|_| panic!("WIP implementation_result rejected {call_id}"));
    }
    {
        let requests = client.requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[0], requests[1]);
        assert_ne!(requests[1], requests[2]);
        let body: Value = serde_json::from_str(requests[2].body.as_deref().unwrap()).unwrap();
        assert_eq!(
            body["operation_key"],
            "ticket-implementation-result:T-743:call-b"
        );
    }
    assert!(matches!(
        handler
            .call(
                "implementation_result",
                &args,
                WipCallContext {
                    result_namespaces: Default::default(),
                    execution: ToolExecutionContext::new("", "wip", 0),
                    security_context: "worker".into(),
                },
            )
            .await,
        Err(WipOperationError::Protocol(ProtocolError {
            code: ProtocolErrorCode::InvalidArguments,
            ..
        }))
    ));
    for field in [
        "operation_key",
        "assignment_id",
        "orchestrator_assignment_id",
        "call_id",
    ] {
        let mut forged = args.clone();
        forged.insert(field.into(), WipValue::String("forged".into()));
        assert!(matches!(
            handler
                .call(
                    "implementation_result",
                    &forged,
                    WipCallContext {
                        result_namespaces: Default::default(),
                        execution: ToolExecutionContext::new("call-c", "wip", 0),
                        security_context: "worker".into(),
                    },
                )
                .await,
            Err(WipOperationError::Protocol(ProtocolError {
                code: ProtocolErrorCode::InvalidArguments,
                ..
            }))
        ));
    }
    assert_eq!(client.requests.lock().unwrap().len(), 3);
}
