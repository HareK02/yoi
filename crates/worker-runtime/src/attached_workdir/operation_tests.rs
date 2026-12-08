use super::*;

#[test]
fn workspace_request_failure_is_not_reported_as_session_unavailable() {
    let error = workspace_workdir_error(WorkspaceClientError::Request(
        "Workspace API POST /workdir timed out".into(),
    ));
    assert!(matches!(error, WorkdirError::Transport(_)));
    let message = error.to_string();
    assert!(message.contains("timed out"), "{message}");
    assert!(!message.contains("session is unavailable"), "{message}");
}

#[test]
fn workspace_unavailable_remains_a_session_error() {
    let error = workspace_workdir_error(WorkspaceClientError::Unavailable(
        "Workspace API could not connect".into(),
    ));
    assert!(matches!(error, WorkdirError::Unavailable(_)));
}

#[tokio::test]
async fn attached_session_proxies_operations_without_runtime_or_session_arguments() {
    let environment: workdir::WorkdirSessionEnvironment = serde_json::from_value(json!({
        "cwd":"nested",
        "scope":[{"target":"nested", "permission":"read", "recursive":true}],
        "capabilities":WorkdirSessionCapabilities::ALL,
        "restrictions":["provider retains its deny rules"],
    }))
    .unwrap();
    let client = Arc::new(RecordingWorkspaceClient::new(vec![
        response(json!({
            "workspace_id":"workspace/test", "digest":"snapshot", "next_offset":null,
            "items":[{"alias":"workdir", "working_directory_id":"fixture-workdir",
                "connection_id":"fixture-connection", "capabilities":WorkdirSessionCapabilities::READ_ONLY}],
        })),
        response(serde_json::to_value(&environment).unwrap()),
        response(json!({
            "operation":"stat", "result":{"path":"visible.txt", "kind":"file", "size":8}
        })),
    ]));
    let session = WorkspaceAttachmentOpener::new(client.clone())
        .open(WorkdirAttachmentSessionRequest {
            alias: workdir::WorkdirAttachmentAlias::new("workdir").unwrap(),
            working_directory_id: "fixture-workdir".into(),
            expected_connection_id: Some("fixture-connection".into()),
            capabilities: WorkdirSessionCapabilities::ALL,
            // A caller-supplied root projection must not replace the provider's coordinates.
            environment: Some(workdir::WorkdirSessionEnvironment::root(
                WorkdirSessionCapabilities::ALL,
            )),
        })
        .unwrap();
    let observed = session.environment();
    assert_eq!(observed.cwd, workdir::WorkdirPath::new("nested").unwrap());
    assert_eq!(observed.scope, environment.scope);
    assert_eq!(observed.restrictions, environment.restrictions);
    assert_eq!(observed.capabilities, WorkdirSessionCapabilities::READ_ONLY);
    let result = session
        .stat(StatRequest {
            path: workdir::WorkdirPath::new("visible.txt").unwrap(),
        })
        .await
        .unwrap();
    assert_eq!(result.size, 8);
    let requests = client.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0].method, WorkspaceRequestMethod::Get);
    assert_eq!(
        requests[0].path,
        "/api/w/workspace%2Ftest/workers/self/workdir-attachments?limit=100&offset=0"
    );
    assert_eq!(requests[1].method, WorkspaceRequestMethod::Post);
    assert_eq!(
        requests[1].path,
        "/api/w/workspace%2Ftest/workers/self/workdir-session/open"
    );
    let open: workdir::workspace::WorkspaceWorkdirSessionOpenRequest =
        serde_json::from_str(requests[1].body.as_deref().unwrap()).unwrap();
    assert_eq!(open.target_workdir, "workdir");
    assert_eq!(open.expected_connection_id, "fixture-connection");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(requests[1].body.as_deref().unwrap()).unwrap(),
        json!({"target_workdir":"workdir", "expected_connection_id":"fixture-connection"})
    );
    assert_eq!(requests[2].method, WorkspaceRequestMethod::Post);
    assert_eq!(
        requests[2].path,
        "/api/w/workspace%2Ftest/workers/self/workdir-session/operations"
    );
    let body: serde_json::Value =
        serde_json::from_str(requests[2].body.as_deref().unwrap()).unwrap();
    assert_eq!(body["target_workdir"], "workdir");
    assert_eq!(body["expected_connection_id"], "fixture-connection");
    assert_eq!(body["operation"]["operation"], "stat");
    assert!(body.get("expected_session_fence").is_none());
    assert!(body.get("runtime_id").is_none());
    assert!(body.get("session_id").is_none());
}

#[tokio::test]
async fn attached_checkout_mutations_preserve_known_rejection_and_lost_outcomes() {
    let client = Arc::new(RecordingWorkspaceClient::new(vec![
        response(json!({"operation":"write","result":{"bytes_written":3,"created":false}})),
        WorkspaceResponse {
            content_type: None,
            status: 200,
            body: "invalid payload".into(),
        },
        error_response(
            409,
            workdir::http::WorkdirTransportErrorCode::Conflict,
            "stale",
        ),
    ]));
    let session = WorkspaceAttachedWorkdirSession::handle(client.clone(), "checkout");
    let request = workdir::CheckoutRequest {
        target: workdir::WorkdirPath::new("file.txt").unwrap(),
        validator: vec![1],
        operation: workdir::CheckoutOperation::Write {
            content: b"new".to_vec(),
            expected_hash: [0; 32],
        },
    };
    for _ in 0..2 {
        let error = session.checkout_execute(request.clone()).await.unwrap_err();
        assert!(matches!(
            error.classification_source(),
            WorkdirError::OutcomeUnknown(_)
        ));
    }
    let error = session.checkout_execute(request.clone()).await.unwrap_err();
    assert!(matches!(
        error.classification_source(),
        WorkdirError::Conflict(_)
    ));
    // Missing response simulates the Workspace client losing the provider result.
    let error = session.checkout_execute(request).await.unwrap_err();
    assert!(matches!(
        error.classification_source(),
        WorkdirError::OutcomeUnknown(_)
    ));
    let reference = error
        .operation_ref()
        .expect("lost-response conversion retains request identity");
    let calls = client.requests();
    assert_eq!(calls.len(), 4);
    let last: serde_json::Value =
        serde_json::from_str(calls.last().unwrap().body.as_deref().unwrap()).unwrap();
    assert_eq!(last["operation_ref"], reference.to_string());
    for call in calls {
        let body: serde_json::Value = serde_json::from_str(call.body.as_deref().unwrap()).unwrap();
        assert_eq!(body["target_workdir"], "checkout");
        assert_eq!(body["expected_connection_id"], "fixture-connection");
        assert_eq!(body["operation"]["operation"], "checkout_execute");
        assert_eq!(body["operation"]["request"]["target"], "file.txt");
        assert!(body.get("runtime_id").is_none());
    }
}

#[tokio::test]
async fn attached_session_keeps_operation_results_when_audit_persistence_failed() {
    let failure = json!({"operation_id":"op-safe-id", "stage":"response_received", "reason":"audit_store_unavailable", "operation_outcome":{"kind":"succeeded"}});
    let mut responses = vec![response(
        json!({"operation":"command_start", "result":"retained-command", "audit_failures":[failure]}),
    )];
    for (code, status, outcome) in [
        ("denied", 403, json!({"kind":"failed","code":"denied"})),
        ("outcome_unknown", 500, json!({"kind":"unknown"})),
        ("not_dispatched", 503, json!({"kind":"not_dispatched"})),
    ] {
        let mut failure = failure.clone();
        failure["operation_outcome"] = outcome;
        responses.push(WorkspaceResponse {
            content_type: Some("application/json".into()), status,
            body: json!({"code":code, "message":"safe provider classification", "audit_failures":[failure]}).to_string(),
        });
    }
    let client = Arc::new(RecordingWorkspaceClient::new(responses));
    let session = WorkspaceAttachedWorkdirSession::handle(client.clone(), "checkout");
    let (handle, notices) = workdir::audit::capture(session.start_command(CommandRequest {
        start_id: uuid::Uuid::now_v7().to_string(),
        command: "true".into(),
        timeout_secs: 1,
        transport_byte_budget: workdir::MAX_COMMAND_TRANSPORT_BYTES,
        cwd: workdir::WorkdirPath::root(),
        tool_call_id: None,
    }))
    .await;
    assert_eq!(handle.unwrap().0, "retained-command");
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].operation_id, "op-safe-id");
    assert_eq!(
        notices[0].operation_outcome,
        workdir::http::WorkdirAuditOperationOutcome::Succeeded
    );
    let request = workdir::CheckoutRequest {
        target: workdir::WorkdirPath::new("file.txt").unwrap(),
        validator: vec![1],
        operation: workdir::CheckoutOperation::Write {
            content: b"new".to_vec(),
            expected_hash: [0; 32],
        },
    };
    for expected_outcome in [
        workdir::http::WorkdirAuditOperationOutcome::Failed {
            code: workdir::http::WorkdirTransportErrorCode::Denied,
        },
        workdir::http::WorkdirAuditOperationOutcome::Unknown,
        workdir::http::WorkdirAuditOperationOutcome::NotDispatched,
    ] {
        let (result, notices) =
            workdir::audit::capture(session.checkout_execute(request.clone())).await;
        let error = result.unwrap_err();
        match expected_outcome {
            workdir::http::WorkdirAuditOperationOutcome::Failed { .. } => {
                assert!(matches!(
                    error.classification_source(),
                    WorkdirError::Denied(_)
                ))
            }
            workdir::http::WorkdirAuditOperationOutcome::Unknown => {
                assert!(matches!(
                    error.classification_source(),
                    WorkdirError::OutcomeUnknown(_)
                ))
            }
            workdir::http::WorkdirAuditOperationOutcome::NotDispatched => {
                assert!(matches!(
                    error.classification_source(),
                    WorkdirError::NotDispatched
                ))
            }
            workdir::http::WorkdirAuditOperationOutcome::Succeeded => unreachable!(),
        }
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].operation_outcome, expected_outcome);
    }
    assert_eq!(
        client.requests().len(),
        4,
        "audit loss must not trigger a resend"
    );
}

#[tokio::test]
async fn attached_session_does_not_send_worker_local_bash_spill_path() {
    let client = Arc::new(RecordingWorkspaceClient::new(vec![response(
        json!({"operation":"command_start", "result":"command-1"}),
    )]));
    let session = WorkspaceAttachedWorkdirSession::handle(client.clone(), "workdir");
    let handle = session
        .start_command(CommandRequest {
            start_id: uuid::Uuid::now_v7().to_string(),
            command: "true".into(),
            timeout_secs: 120,
            transport_byte_budget: workdir::MAX_COMMAND_TRANSPORT_BYTES,
            cwd: workdir::WorkdirPath::root(),
            tool_call_id: Some("call-1".into()),
        })
        .await
        .unwrap();
    assert_eq!(handle, CommandHandle("command-1".into()));
    let requests = client.requests();
    let body: serde_json::Value =
        serde_json::from_str(requests[0].body.as_deref().unwrap()).unwrap();
    assert_eq!(body["operation"]["operation"], "command_start");
    assert_eq!(body["operation"]["request"]["command"], "true");
    assert_eq!(body["operation"]["request"]["cwd"], "");
    assert!(body["operation"]["request"].get("spill_dir").is_none());
    assert_eq!(body["operation"]["request"]["tool_call_id"], "call-1");
    assert!(
        !requests[0]
            .body
            .as_deref()
            .unwrap()
            .contains("/worker-local/bash-output")
    );
}

#[tokio::test]
async fn attached_session_preserves_typed_provider_validation_error() {
    let client = Arc::new(RecordingWorkspaceClient::new(vec![error_response(
        400,
        workdir::http::WorkdirTransportErrorCode::InvalidRequest,
        "Workdir operation request is invalid",
    )]));
    let session = WorkspaceAttachedWorkdirSession::handle(client, "workdir");
    let error = session
        .glob(workdir::GlobRequest {
            pattern: "[".into(),
            path: workdir::WorkdirPath::root(),
            limit: 10,
        })
        .await
        .unwrap_err();
    assert!(matches!(
        error.classification_source(),
        WorkdirError::InvalidArgument(_)
    ));
}

#[tokio::test]
async fn attached_session_does_not_expose_untyped_workspace_error_body() {
    let client = Arc::new(RecordingWorkspaceClient::new(vec![WorkspaceResponse {
        content_type: None,
        status: 502,
        body: "secret token and /host/private/path".into(),
    }]));
    let session = WorkspaceAttachedWorkdirSession::handle(client, "workdir");
    let error = session
        .stat(StatRequest {
            path: workdir::WorkdirPath::root(),
        })
        .await
        .unwrap_err();
    let message = error.to_string();
    assert!(matches!(
        error.classification_source(),
        WorkdirError::Transport(_)
    ));
    assert_eq!(
        error.failure_reason(),
        Some(workdir::WorkdirFailureReason::HttpResponseInvalid)
    );
    assert!(!message.contains("secret token"));
    assert!(!message.contains("/host/private/path"));
    assert!(message.contains("HTTP 502"));
}

#[tokio::test]
async fn scoped_broker_operations_carry_no_child_context() {
    let client = Arc::new(RecordingWorkspaceClient::new(vec![
        response(json!({"operation":"authorize_scope"})),
        response(json!({"operation":"authorize_scope"})),
        response(
            json!({"operation":"stat", "result":{"path":"visible.txt", "kind":"file", "size":8}}),
        ),
    ]));
    let broker = workdir::WorkdirToolBroker::new(WorkspaceAttachedWorkdirSession::handle(
        client.clone(),
        "workdir",
    ));
    let scoped = broker
        .scope(workdir::WorkdirToolScope {
            rules: vec![workdir::WorkdirToolScopeRule {
                target: workdir::WorkdirPath::root(),
                permission: workdir::WorkdirToolScopePermission::Read,
                recursive: true,
                symlink_policy: Default::default(),
            }],
            cwd: workdir::WorkdirPath::root(),
            command: false,
        })
        .await
        .unwrap();
    scoped
        .stat(StatRequest {
            path: workdir::WorkdirPath::new("visible.txt").unwrap(),
        })
        .await
        .unwrap();
    let requests = client.requests();
    assert_eq!(requests.len(), 3);
    for request in requests {
        assert_eq!(
            request.path,
            "/api/w/workspace%2Ftest/workers/self/workdir-session/operations"
        );
        let body: serde_json::Value =
            serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
        assert_eq!(body["expected_connection_id"], "fixture-connection");
        assert!(body.get("delegations").is_none());
        assert!(body.get("child").is_none());
        assert!(body.get("expected_session_fence").is_none());
    }
}
