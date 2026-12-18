//! Production Tool/native adapters with only the HTTP transport replaced.
use super::super::tests::{RecordingWorkspaceClient, assignment_data, read_data, response};
use super::tests::runtime;
use super::*;

fn merge_receipt() -> Value {
    json!({"event_id":"merge-1", "sequence":1, "operation_id":"comment-1", "owner_operation_id":"owner-1", "approval_event_id":"approval-1",
        "approved_source_ref":"approved-source", "target_ref_before":"before", "target_ref_after":"approved-source",
        "strategy":"fast_forward", "resolution":"none", "merged_by":{"runtime_id":"runtime-1","worker_id":"worker-1"},
        "created_at":"2026-12-11T00:00:00Z"})
}

#[tokio::test]
async fn show_tool_and_native_preserve_publication_evidence_in_summary_and_detail() {
    for view in ["summary", "detail"] {
        let mut evidence = read_data(
            view,
            json!({
                "worker_assignment":assignment_data("owner-1", Value::Null, Value::Null),
                "state":{"kind":"completed","completion":{"kind":"published","started_by":"approval-1","merge_event_id":"merge-1"}}
            }),
        );
        if view == "detail" {
            let mut event = merge_receipt();
            event["kind"] = json!("merge");
            evidence["thread"] = json!([event]);
            evidence["summary"]["thread_event_count"] = json!(1);
        }
        let client = Arc::new(RecordingWorkspaceClient::new(vec![
            response(
                evidence.clone()
            );
            2
        ]));
        let tool = MergeRequestTool {
            client: client.clone(),
            kind: Kind::Show,
        };
        let output = tool
            .execute(
                &json!({"merge_request_id":"MR-1","view":view}).to_string(),
                ToolExecutionContext::direct(),
            )
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(output.content.as_deref().unwrap()).unwrap(),
            evidence
        );
        let output = runtime(client.clone())
            .invoke(
                "/changes/MR-1".into(),
                crate::wip::root_reference(MERGE_REQUEST_ITEM_INTERFACE),
                "read".into(),
                json!({"view":view}),
                ToolExecutionContext::direct(),
            )
            .await
            .unwrap();
        let result: Value = serde_json::from_str(output.content.as_deref().unwrap()).unwrap();
        assert_eq!(result["data"], evidence);
        let requests = client.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        for request in requests.iter() {
            assert_eq!(
                request.path,
                format!("/api/w/ws/merge-requests/MR-1?view={view}")
            );
            assert_eq!(request.method, WorkspaceRequestMethod::Get);
            assert!(request.body.is_none());
        }
        assert!(
            client
                .authorizations
                .lock()
                .unwrap()
                .iter()
                .all(|a| a.operation == "merge_request.read")
        );
    }
}

#[tokio::test]
async fn comment_tool_native_dispatch_preserves_binding_and_replay_input() {
    let input = json!({"operation_id":"comment-1", "expected_owner_operation_id":"owner-1", "body":"Conflict resolved.\nTests passed."});
    let receipt = json!({"operation_id":"comment-1", "event_id":"event-1", "sequence":1,
        "owner_operation_id":"owner-1", "body":input["body"],
        "author":{"runtime_id":"runtime-1","worker_id":"worker-1"}, "created_at":"2026-12-11T00:00:00Z"});
    let client = Arc::new(RecordingWorkspaceClient::new(vec![
        response(receipt.clone());
        3
    ]));
    let mut tool_input = input.clone();
    tool_input["merge_request_id"] = json!("MR-1");
    let tool = MergeRequestTool {
        client: client.clone(),
        kind: Kind::Comment,
    };
    tool.execute(&tool_input.to_string(), ToolExecutionContext::direct())
        .await
        .unwrap();
    let native = runtime(client.clone());
    for _ in 0..2 {
        let output = native
            .invoke(
                "/changes/MR-1".into(),
                crate::wip::root_reference(MERGE_REQUEST_ITEM_INTERFACE),
                "comment".into(),
                input.clone(),
                ToolExecutionContext::direct(),
            )
            .await
            .unwrap();
        let value: Value = serde_json::from_str(output.content.as_deref().unwrap()).unwrap();
        assert_eq!(value["data"], receipt);
    }
    let requests = client.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    for request in requests.iter() {
        assert_eq!(request.path, "/api/w/ws/merge-requests/MR-1/comments");
        assert_eq!(request.body, requests[0].body);
        assert_eq!(request.method, WorkspaceRequestMethod::Post);
        assert_eq!(
            serde_json::from_str::<Value>(request.body.as_deref().unwrap()).unwrap(),
            input
        );
    }
    assert!(
        client
            .authorizations
            .lock()
            .unwrap()
            .iter()
            .all(|a| a.operation == "merge_request.comment")
    );
}

#[tokio::test]
async fn comment_invalid_input_and_denied_authority_never_dispatch() {
    let client = Arc::new(RecordingWorkspaceClient::new(vec![]));
    let native = runtime(client.clone());
    for input in [
        json!({"operation_id":"c"}),
        json!({"operation_id":"c", "expected_owner_operation_id":"o", "body":""}),
        json!({"operation_id":"c", "expected_owner_operation_id":"o", "body":"comment", "merge_request_id":"OTHER"}),
    ] {
        assert!(
            native
                .invoke(
                    "/changes/MR-1".into(),
                    crate::wip::root_reference(MERGE_REQUEST_ITEM_INTERFACE),
                    "comment".into(),
                    input,
                    ToolExecutionContext::direct(),
                )
                .await
                .is_err()
        );
    }
    assert!(client.requests.lock().unwrap().is_empty());
    client
        .auth_denied
        .store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(
        native
            .invoke(
                "/changes/MR-1".into(),
                crate::wip::root_reference(MERGE_REQUEST_ITEM_INTERFACE),
                "comment".into(),
                json!({"operation_id":"c", "expected_owner_operation_id":"o", "body":"comment"}),
                ToolExecutionContext::direct(),
            )
            .await
            .is_err()
    );
    assert!(client.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn comment_unknown_transport_outcome_does_not_retry() {
    let client = Arc::new(RecordingWorkspaceClient::new(vec![
        crate::worker::WorkspaceResponse {
            status: 500,
            body: "unavailable".into(),
            content_type: None,
        },
    ]));
    let tool = MergeRequestTool {
        client: client.clone(),
        kind: Kind::Comment,
    };
    let error = tool.execute(
        r#"{"merge_request_id":"MR-1","operation_id":"c","expected_owner_operation_id":"o","body":"comment"}"#,
        ToolExecutionContext::direct(),
    ).await.unwrap_err();
    assert!(error.to_string().contains("outcome is unknown"), "{error}");
    assert_eq!(client.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn complete_tool_native_dispatch_preserves_binding_and_replay_input() {
    let input = json!({"operation_id":"comment-1", "expected_owner_operation_id":"owner-1", "approval_event_id":"approval-1", "expected_source_ref":"approved-source"});
    let receipt = merge_receipt();
    let client = Arc::new(RecordingWorkspaceClient::new(vec![
        response(receipt.clone());
        3
    ]));
    let mut tool_input = input.clone();
    tool_input["merge_request_id"] = json!("MR-1");
    let tool = MergeRequestTool {
        client: client.clone(),
        kind: Kind::Complete,
    };
    tool.execute(&tool_input.to_string(), ToolExecutionContext::direct())
        .await
        .unwrap();
    let native = runtime(client.clone());
    for _ in 0..2 {
        let output = native
            .invoke(
                "/changes/MR-1".into(),
                crate::wip::root_reference(MERGE_REQUEST_ITEM_INTERFACE),
                "complete".into(),
                input.clone(),
                ToolExecutionContext::direct(),
            )
            .await
            .unwrap();
        let value: Value = serde_json::from_str(output.content.as_deref().unwrap()).unwrap();
        assert_eq!(value["data"], receipt);
    }
    let requests = client.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    for request in requests.iter() {
        assert_eq!(request.path, "/api/w/ws/merge-requests/MR-1/complete");
        assert_eq!(request.body, requests[0].body);
        assert_eq!(request.method, WorkspaceRequestMethod::Post);
        assert_eq!(
            serde_json::from_str::<Value>(request.body.as_deref().unwrap()).unwrap(),
            input
        );
    }
    assert!(
        client
            .authorizations
            .lock()
            .unwrap()
            .iter()
            .all(|a| a.operation == "merge_request.complete")
    );
}

#[tokio::test]
async fn typed_mutation_receipts_for_other_requests_are_unknown_without_disclosure_or_retry() {
    let worker = json!({"runtime_id":"runtime-1","worker_id":"worker-1"});
    let owner = json!("owner-1");
    let comment = json!({"operation_id":"comment-1", "event_id":"event-1", "sequence":1,
        "owner_operation_id":owner, "body":"expected comment",
        "author":worker, "created_at":"2026-12-11T00:00:00Z"});
    for (kind, operation, input, args, receipt, mismatches) in [
        (
            Kind::WorkerSet,
            "worker_set",
            json!({"operation_id":"assign-1","expected_operation_id":owner,"worker":worker}),
            json!({"operation_id":"assign-1","expected_operation_id":{"$case":"value","value":owner},
                "worker":{"$case":"value","value":worker}}),
            assignment_data("assign-1", owner.clone(), worker.clone()),
            vec![
                ("operation_id", json!("fixture-private")),
                ("previous_operation_id", json!("fixture-private")),
                (
                    "worker",
                    json!({"runtime_id":"runtime-1","worker_id":"fixture-private"}),
                ),
            ],
        ),
        (
            Kind::Comment,
            "comment",
            json!({"operation_id":"comment-1","expected_owner_operation_id":owner,"body":"expected comment"}),
            json!({"operation_id":"comment-1","expected_owner_operation_id":owner,"body":"expected comment"}),
            comment,
            vec![
                ("operation_id", json!("fixture-private")),
                ("owner_operation_id", json!("fixture-private")),
                ("body", json!("fixture-private")),
            ],
        ),
        (
            Kind::Complete,
            "complete",
            json!({"operation_id":"comment-1","expected_owner_operation_id":owner,"approval_event_id":"approval-1","expected_source_ref":"approved-source"}),
            json!({"operation_id":"comment-1","expected_owner_operation_id":owner,"approval_event_id":"approval-1","expected_source_ref":"approved-source"}),
            merge_receipt(),
            vec![
                ("operation_id", json!("fixture-private")),
                ("owner_operation_id", json!("fixture-private")),
                ("approval_event_id", json!("fixture-private")),
                ("approved_source_ref", json!("fixture-private")),
            ],
        ),
    ] {
        let mut tool_input = input.clone();
        tool_input["merge_request_id"] = json!("MR-1");
        for (field, wrong) in mismatches {
            let mut mismatched = receipt.clone();
            mismatched[field] = wrong;
            let client = Arc::new(RecordingWorkspaceClient::new(vec![response(mismatched); 2]));
            let tool = MergeRequestTool {
                client: client.clone(),
                kind,
            };
            let tool_error = tool
                .execute(&tool_input.to_string(), ToolExecutionContext::direct())
                .await
                .expect_err(field);
            assert_eq!(client.requests.lock().unwrap().len(), 1);
            let native_error = runtime(client.clone())
                .invoke(
                    "/changes/MR-1".into(),
                    crate::wip::root_reference(MERGE_REQUEST_ITEM_INTERFACE),
                    operation.into(),
                    args.clone(),
                    ToolExecutionContext::direct(),
                )
                .await
                .expect_err(field);
            assert!(
                native_error
                    .to_string()
                    .contains("outcome unknown; do not retry automatically")
            );
            for text in [tool_error.to_string(), native_error.to_string()] {
                assert!(
                    text.contains("outcome is unknown") && text.contains("Do not resend"),
                    "{kind:?}/{field}: {text}"
                );
                assert!(!text.contains("fixture-private"));
                if kind == Kind::Complete {
                    assert!(text.contains("not a reason to push again"));
                }
            }
            let requests = client.requests.lock().unwrap();
            assert_eq!(requests.len(), 2);
            assert!(requests.iter().all(|r| {
                serde_json::from_str::<Value>(r.body.as_deref().unwrap()).unwrap() == input
            }));
        }
    }
}
