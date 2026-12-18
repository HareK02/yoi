//! Normal Tool and native adapters deliberately have different inputs but identical domain dispatch.

use super::super::tests::{RecordingWorkspaceClient, open_data, response};
use super::tests::{arguments, roots, runtime};
use super::*;

#[tokio::test]
async fn tool_and_native_open_contracts_produce_the_same_authorized_domain_request() {
    let client = Arc::new(RecordingWorkspaceClient::new(vec![
        response(open_data(json!({}))),
        response(open_data(json!({}))),
    ]));
    let tool = MergeRequestTool {
        client: client.clone(),
        kind: Kind::Open,
    };
    tool.execute(r#"{"ticket":"T-797","repository_key":"main","selector_from":"work","selector_to":"develop","summary":"candidate"}"#, ToolExecutionContext::direct()).await.unwrap();
    let runtime = runtime(client.clone());
    runtime.invoke("/changes".into(), crate::wip::root_reference(MERGE_REQUEST_COLLECTION_INTERFACE), "open".into(),
        json!({"ticket":"/cases/T-797","repository":{"key":"main","source":"work","target":"develop"},"summary":"candidate"}), ToolExecutionContext::direct()).await.unwrap();
    let requests = client.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].path, requests[1].path);
    assert_eq!(requests[0].body, requests[1].body);
    let authorizations = client.authorizations.lock().unwrap();
    assert_eq!(authorizations.len(), 2);
    assert_eq!(
        serde_json::to_value(&authorizations[0]).unwrap(),
        serde_json::to_value(&authorizations[1]).unwrap()
    );
    // Neither adapter accepts the other adapter's public form.
    assert!(tool.execute(r#"{"ticket":"/cases/T-797","repository":{"key":"main","source":"work","target":"develop"}}"#, ToolExecutionContext::direct()).await.is_err());
    assert!(convert(&contract(Kind::Open), &arguments(json!({"ticket":"T-797","repository_key":"main","selector_from":"work","selector_to":"develop"})), &roots()).is_err());
}

#[tokio::test]
async fn open_does_not_disclose_a_receipt_for_different_repository_selectors() {
    for (field, wrong) in [
        ("repository_key", "other-repository"),
        ("selector_from", "other-work"),
        ("selector_to", "other-target"),
    ] {
        let mut receipt = open_data(json!({
            "merge_request_id":"MR-other", "ticket_ids":["T-999"],
            "thread":[{"kind":"comment","event_id":"comment-1","sequence":1,
                "operation_id":null,"owner_operation_id":null,"author":null,
                "body":"fixture-private","created_at":"2026-12-11T00:00:00Z"}]
        }));
        receipt[field] = json!(wrong);
        let client = Arc::new(RecordingWorkspaceClient::new(vec![response(receipt); 2]));
        let tool = MergeRequestTool {
            client: client.clone(),
            kind: Kind::Open,
        };
        let tool_error = tool.execute(
            r#"{"ticket":"T-797","repository_key":"main","selector_from":"work","selector_to":"develop","summary":"candidate"}"#,
            ToolExecutionContext::direct(),
        ).await.expect_err(field);
        assert_eq!(client.requests.lock().unwrap().len(), 1);
        let native_error = runtime(client.clone()).invoke(
            "/changes".into(),
            crate::wip::root_reference(MERGE_REQUEST_COLLECTION_INTERFACE),
            "open".into(),
            json!({"ticket":"/cases/T-797","repository":{"key":"main","source":"work","target":"develop"},"summary":"candidate"}),
            ToolExecutionContext::direct(),
        ).await.expect_err(field);
        assert!(
            native_error
                .to_string()
                .contains("outcome unknown; do not retry automatically")
        );
        for text in [tool_error.to_string(), native_error.to_string()] {
            assert!(
                text.contains("outcome is unknown") && text.contains("Do not resend"),
                "{field}: {text}"
            );
            for private in ["MR-other", "T-999", "fixture-private", wrong] {
                assert!(!text.contains(private), "{field}: {text}");
            }
        }
        let requests = client.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        for request in requests.iter() {
            assert_eq!(request.path, "/api/w/ws/tickets/T-797/merge-request");
            assert_eq!(request.method, WorkspaceRequestMethod::Post);
            assert_eq!(request.body, requests[0].body);
        }
    }
}

#[tokio::test]
async fn native_backend_conflict_does_not_attest_to_a_cas_miss_or_trigger_retry() {
    let client = Arc::new(RecordingWorkspaceClient::new(vec![
        crate::worker::WorkspaceResponse {
            content_type: Some("application/json".into()),
            status: 409,
            body: json!({"error":"Conflict","message":"Worker ownership is stale; HTTP 403"})
                .to_string(),
        },
    ]));
    let tool = native_merge_request_tools(
        client.clone(),
        MergeRequestFeatureConfig {
            worker_set: true,
            ..Default::default()
        },
    )
    .unwrap()
    .remove(0);
    let input = arguments(
        json!({"operation_id":"op-1","expected_operation_id":{"$case":"null"},"worker":{"$case":"null"}}),
    );
    let rejected = execute_native_merge_request_tool(
        &tool,
        &input,
        Some("MR-1"),
        WipCallContext {
            result_namespaces: Default::default(),
            execution: ToolExecutionContext::direct(),
            security_context: "test".into(),
        },
    )
    .await;
    assert!(
        matches!(rejected, Err(WipOperationError::OutcomeUnknown(message)) if message.contains("reported a conflict") && !message.contains("Worker ownership is stale"))
    );
    assert_eq!(client.requests.lock().unwrap().len(), 1);
    assert_eq!(client.authorizations.lock().unwrap().len(), 1);
}
