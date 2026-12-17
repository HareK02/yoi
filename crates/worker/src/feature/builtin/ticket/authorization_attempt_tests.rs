use super::*;
use crate::worker::{WorkspaceClientError, WorkspaceResponse};
use std::sync::atomic::{AtomicUsize, Ordering};

// Real native -> shared domain/Tool -> live authorizer -> HTTP parser. Only
// the Host transport is substituted, including deliberately untrusted replies.
#[derive(Debug)]
struct Host {
    response: WorkspaceResponse,
    checks: AtomicUsize,
    effects: AtomicUsize,
}
impl WorkspaceClient for Host {
    fn workspace_id(&self) -> Option<&str> {
        Some("workspace")
    }
    fn kind(&self) -> &str {
        "ticket-authority-carrier-test"
    }
    fn is_available(&self) -> bool {
        true
    }
    fn execute(
        &self,
        request: WorkspaceRequest,
    ) -> Result<WorkspaceResponse, WorkspaceClientError> {
        if request.path.ends_with("/authorization/check") {
            self.checks.fetch_add(1, Ordering::SeqCst);
            return Ok(self.response.clone());
        }
        self.effects.fetch_add(1, Ordering::SeqCst);
        Err(WorkspaceClientError::Request(
            "private-provider HTTP status 403 denied".into(),
        ))
    }
}
fn context() -> WipCallContext {
    WipCallContext {
        result_namespaces: Default::default(),
        execution: ToolExecutionContext::direct(),
        security_context: "worker".into(),
    }
}
fn tool(client: Arc<dyn WorkspaceClient>, name: &str) -> NativeTicketTool {
    NativeTicketTool {
        name: name.into(),
        client,
        projection: native_ticket_operation(name).unwrap(),
    }
}

#[tokio::test]
async fn pre_dispatch_typed_authority_survives_ticket_tool_erasure_without_dispatch() {
    for (name, input) in [
        ("TicketCreate", json!({"title":"Create"})),
        ("ShowTicket", json!({"id":"T-1"})),
        (
            "TicketTagsSet",
            json!({"ticket":"T-1", "expected_tag_ids":[], "tag_ids":[], "operation_key":"tags-1"}),
        ),
        (
            "TicketImplementationResultQuery",
            json!({"ticket":"T-1", "result_id":"result-1"}),
        ),
        ("NotificationDiagnostics", json!({"ticket":"T-1"})),
    ] {
        for (response, expected) in [
            (
                crate::worker::test_host_authorization_response(403, String::new()),
                ProtocolErrorCode::PermissionDenied,
            ),
            (
                crate::worker::test_host_authorization_response(503, String::new()),
                ProtocolErrorCode::Internal,
            ),
            (
                crate::worker::test_host_authorization_response(500, String::new()),
                ProtocolErrorCode::Internal,
            ),
            (
                {
                    let mut reply =
                        crate::worker::test_host_authorization_response(403, String::new());
                    reply.content_type = None;
                    reply
                },
                ProtocolErrorCode::Internal,
            ),
            (
                WorkspaceResponse {
                    status: 403,
                    content_type: None,
                    body: "host_authorization_denied HTTP status 403".into(),
                },
                ProtocolErrorCode::Internal,
            ),
            (
                WorkspaceResponse {
                    status: 403,
                    content_type: Some("application/json".into()),
                    body: "{}".into(),
                },
                ProtocolErrorCode::Internal,
            ),
        ] {
            let host = Arc::new(Host {
                response,
                checks: AtomicUsize::new(0),
                effects: AtomicUsize::new(0),
            });
            let error =
                execute_native_ticket_tool(&tool(host.clone(), name), input.clone(), context())
                    .await
                    .unwrap_err();
            assert!(
                matches!(&error, WipOperationError::Protocol(ProtocolError { code, message, .. }) if code == &expected && !message.contains("private-provider") && !message.contains("HTTP status")),
                "unexpected native authorization result for {name}"
            );
            assert_eq!(host.checks.load(Ordering::SeqCst), 1, "{name}");
            assert_eq!(host.effects.load(Ordering::SeqCst), 0, "{name}");
        }
    }
}

#[tokio::test]
async fn dispatched_create_prose_cannot_attest_never_executed_denial() {
    let host = Arc::new(Host {
        response: crate::worker::test_host_authorization_response(200, "{}".into()),
        checks: AtomicUsize::new(0),
        effects: AtomicUsize::new(0),
    });
    let error = execute_native_ticket_tool(
        &tool(host.clone(), "TicketCreate"),
        json!({"title":"Create"}),
        context(),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        error,
        WipOperationError::OutcomeUnknownWithFailure { .. }
    ));
    assert_eq!(host.effects.load(Ordering::SeqCst), 1);
    assert_eq!(host.checks.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn case_write_then_typed_read_denial_keeps_receipt_without_disclosure() {
    let host = Arc::new(MidCallRevocationHost {
        case: true,
        provider_requests: Default::default(),
        record: serde_json::from_str(&decision_client(200, TicketState::Closed).response.body)
            .unwrap(),
    });
    let output = execute_native_ticket_tool(
        &tool(host.clone(), "TicketCaseUpdate"),
        decision_input(),
        context(),
    )
    .await
    .unwrap_or_else(|_| panic!("lost accepted judgment"));
    assert_eq!(
        output,
        json!({"ticket":"T-739","accepted":true,"operation_key":"case-1","current_observation":{"status":"unavailable","stage":"authorization","cause":"host_authorization_denied"}})
    );
    let requests = host.provider_requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests[0].path.ends_with("/T-739/identity"));
    assert!(requests[1].path.ends_with("/T-739/case"));
}

#[tokio::test]
async fn related_worker_page_missing_or_malformed_never_becomes_empty_history() {
    for malformed in [
        Value::Null,
        json!({}),
        json!({"workspace_id":"workspace", "ticket_id":"T-1", "items":"not a page", "next_cursor":null}),
        json!({"workspace_id":"workspace", "ticket_id":"internal739", "items":[{
            "workspace_id":"different-workspace", "ticket_id":"internal739", "record_id":"record-1",
            "runtime_id":"runtime-1", "worker_id":"worker-1", "actor":"host", "at":"now",
            "provenance":{"kind":"added", "operation_key":"record-1"}, "worker_resource_key":null
        }], "next_cursor":null}),
    ] {
        let mut detail = target_detail_fixture(json!([]));
        if malformed.is_null() {
            detail.as_object_mut().unwrap().remove("related_workers");
        } else {
            detail["related_workers"] = malformed;
        }
        let client = Arc::new(DecisionClient {
            requests: Mutex::new(Vec::new()),
            response: WorkspaceResponse {
                status: 200,
                content_type: Some("application/json".into()),
                body: detail.to_string(),
            },
        });
        let error = execute_native_ticket_tool(
            &tool(client.clone(), "ShowTicket"),
            json!({"id":"T-739"}),
            context(),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            error,
            WipOperationError::OutcomeUnknownWithFailure { .. }
        ));
        assert_eq!(client.requests.lock().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn malformed_success_never_echoes_field_values_in_tool_or_wip_failures() {
    for view in ["summary", "detail"] {
        let mut detail = target_detail_fixture(json!([]));
        if view == "summary" {
            detail["state"] = json!("PRIVATE");
        } else {
            detail["parent_link"]["ticket_id"] = json!({"secret":"PRIVATE"});
        }
        let client = Arc::new(DecisionClient {
            requests: Default::default(),
            response: WorkspaceResponse {
                status: 200,
                content_type: Some("application/json".into()),
                body: detail.to_string(),
            },
        });
        let input = json!({"id":"T-739","view":view});
        let (_, regular) =
            workspace_ticket_read_definition(client.clone(), WorkspaceTicketReadKind::Show)();
        let ToolError::ExecutionFailure(output) = regular
            .execute(&input.to_string(), ToolExecutionContext::direct())
            .await
            .unwrap_err()
        else {
            panic!("missing Tool evidence")
        };
        let WipOperationError::OutcomeUnknownWithFailure { failure, .. } =
            execute_native_ticket_tool(&tool(client, "ShowTicket"), input, context())
                .await
                .unwrap_err()
        else {
            panic!("missing WIP evidence")
        };
        for result in [output, failure] {
            let evidence: ticket::TicketResponseFailure =
                serde_json::from_str(result.content.as_deref().unwrap()).unwrap();
            assert_eq!(evidence.cause, ticket::TicketResponseCause::InvalidSuccess);
            assert_eq!(evidence.stage, ticket::TicketResponseStage::SuccessResponse);
            assert!(!result.summary.contains("PRIVATE"));
        }
    }
}

// Same synthetic reply through each production entry, never a remote retry.
async fn compare_write_reply(
    name: &str,
    input: Value,
    status: u16,
    media: Option<&str>,
    body: Value,
    expected: Option<ticket::TicketResponseCause>,
) {
    let origin = if name == "TicketImplementationResult" {
        Some(Origin::OperationKey(
            "ticket-implementation-result:T-1:direct".into(),
        ))
    } else if let Some(id) = input["result_id"].as_str() {
        Some(Origin::ResultId(id.into()))
    } else {
        input["operation_key"]
            .as_str()
            .map(|key| Origin::OperationKey(key.into()))
    };
    let client = Arc::new(DecisionClient {
        requests: Default::default(),
        response: WorkspaceResponse {
            status,
            content_type: media.map(str::to_owned),
            body: if body.is_null() {
                String::new()
            } else {
                body.to_string()
            },
        },
    });
    let (_, regular) =
        enabled_ticket_definitions(client.clone(), TicketFeatureAccess::workspace_authoring())
            .into_iter()
            .chain(enabled_ticket_definitions(
                client.clone(),
                TicketFeatureAccess::workflow(),
            ))
            .map(|f| f())
            .find(|(m, _)| m.name == name)
            .unwrap();
    let direct = regular
        .execute(&input.to_string(), ToolExecutionContext::direct())
        .await;
    let native = execute_native_ticket_tool(&tool(client.clone(), name), input, context()).await;
    if let Some(cause) = expected {
        let Err(ToolError::ExecutionFailure(output)) = direct else {
            panic!("missing Tool failure for {name}")
        };
        let Err(WipOperationError::OutcomeUnknownWithFailure { failure, .. }) = native else {
            panic!("missing WIP failure for {name}")
        };
        for evidence in [output, failure] {
            assert_eq!(
                serde_json::from_str::<ticket::TicketResponseFailure>(
                    evidence.content.as_deref().unwrap()
                )
                .unwrap(),
                ticket::TicketResponseFailure {
                    stage: ticket::TicketResponseStage::SuccessResponse,
                    status: Some(status),
                    cause,
                    operation: origin.clone()
                }
            );
            assert!(!evidence.summary.contains("PRIVATE"));
        }
    } else {
        assert!(
            direct.is_ok() && native.is_ok(),
            "valid {name} response rejected"
        );
    }
    assert_eq!(client.requests.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn keyed_comment_requires_matching_receipt_and_contract_status_and_media() {
    let json = Some("application/json");
    for (status, media, key, ok) in [
        (200, json, "original", true),
        (200, json, "different", false),
        (202, json, "original", false),
        (200, None, "original", false),
    ] {
        let body = json!({"operation_key":key,"ticket_id":"internal001","event_ref":"PRIVATE","body":"post","author":{"kind":"subject","subject_id":"author"},"mentions":[],"reply_to":null,"at":"now"});
        compare_write_reply(
            "TicketComment",
            json!({"ticket":"T-1","operation_key":"original","body":"post"}),
            status,
            media,
            body,
            (!ok).then_some(ticket::TicketResponseCause::InvalidSuccess),
        )
        .await;
    }
}

#[tokio::test]
async fn tag_set_count_overflow_retains_write_key_and_success_stage() {
    for count in [100, 101] {
        let tags=(0..count).map(|i|json!({"workspace_id":"workspace","id":format!("tag-{i}"),"name":"Name","last_operation_key":"observed","deleted":false})).collect::<Vec<_>>();
        compare_write_reply(
            "TicketTagsSet",
            json!({"ticket":"T-1","operation_key":"original","expected_tag_ids":[],"tag_ids":(0..100).map(|i|format!("tag-{i}")).collect::<Vec<_>>()}),
            200,
            Some("application/json"),
            {let mut tags=tags;tags.sort_by_key(|tag|tag["id"].as_str().unwrap().to_string());Value::Array(tags)},
            (count > 100).then_some(ticket::TicketResponseCause::Oversized),
        )
        .await;
    }
}

#[tokio::test]
async fn unkeyed_comment_requires_empty_204_and_tag_set_requires_json_200() {
    let json = Some("application/json");
    let html = Some("text/html");
    let invalid = Some(ticket::TicketResponseCause::InvalidSuccess);
    for (status, media, body, expected) in [
        (204, None, Value::Null, None),
        (204, json, json!({}), invalid),
        (202, json, json!({}), invalid),
        (200, html, json!("PRIVATE"), invalid),
    ] {
        compare_write_reply(
            "TicketComment",
            json!({"ticket":"T-1","body":"post"}),
            status,
            media,
            body,
            expected,
        )
        .await;
    }
    for (status, media, expected) in [
        (200, json, None),
        (202, json, invalid),
        (200, html, invalid),
    ] {
        compare_write_reply(
            "TicketTagsSet",
            json!({"ticket":"T-1","operation_key":"original","expected_tag_ids":[],"tag_ids":[]}),
            status,
            media,
            json!([]),
            expected,
        )
        .await;
    }
}

#[tokio::test]
async fn implementation_receipts_must_attest_the_exact_request_or_selector() {
    let receipt = json!({"ticket_id":"internal","result_id":"saved","created_at":"now","request":{"kind":"result","operation_key":"ticket-implementation-result:T-1:direct","body":"post"}});
    let invalid = Some(ticket::TicketResponseCause::InvalidSuccess);
    let media = Some("application/json");
    for (field, value) in [
        ("operation_key", "PRIVATE"),
        ("body", "PRIVATE"),
        ("kind", "blocker"),
    ] {
        let mut different = receipt.clone();
        different["request"][field] = json!(value);
        compare_write_reply(
            "TicketImplementationResult",
            json!({"ticket":"T-1","kind":"result","body":"post"}),
            200,
            media,
            different,
            invalid,
        )
        .await;
    }
    for input in [
        json!({"ticket":"T-1","result_id":"different"}),
        json!({"ticket":"T-1","operation_key":"different"}),
    ] {
        let mut different = receipt.clone();
        different["request"]["body"] = json!("PRIVATE");
        compare_write_reply(
            "TicketImplementationResultQuery",
            input,
            200,
            media,
            different,
            invalid,
        )
        .await;
    }
}
