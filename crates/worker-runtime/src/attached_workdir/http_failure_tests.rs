//! Received operation failures retain typed cause and independent audit outcome.
use super::*;
use workdir::failure::{WorkdirFailureDetails, WorkdirFailureOperation, WorkdirFailureVisibility};
use workdir::http::{
    WorkdirAuditFailure, WorkdirAuditFailureReason, WorkdirAuditOperationOutcome,
    WorkdirAuditStage, WorkdirTransportError, WorkdirTransportErrorCode as Code,
};

fn problem(code: Code, operation: WorkdirFailureOperation) -> WorkspaceResponse {
    problem_with_reference(code, operation, None)
}

fn problem_with_reference(
    code: Code,
    operation: WorkdirFailureOperation,
    operation_ref: Option<workdir::diagnostic::OperationRef>,
) -> WorkspaceResponse {
    let details = WorkdirFailureDetails {
        host_authorization: None,
        operation_ref,
        operation,
        classification: code,
        denial_reason: None,
        failure_reason: Some(workdir::WorkdirFailureReason::ProviderResponseLost),
    };
    let projected = error_contract::project_failure::<error_contract::Browser, _>(
        &error_contract::FailureFacts::new(details).unwrap(),
        &WorkdirFailureVisibility {
            can_view_cause: true,
        },
    )
    .unwrap();
    let mut legacy = if operation == WorkdirFailureOperation::SessionOpen {
        server_api::WorkdirOperationApiError::api(server_api::RepositoryApiError::new(
            502,
            "Bad Gateway",
            "provider-secret /private/path",
            Vec::new(),
        ))
    } else {
        server_api::WorkdirOperationApiError::provider(WorkdirTransportError {
            host_authorization: None,
            operation_ref,
            code,
            message: "provider-secret /private/path".into(),
            denial_reason: None,
            failure_reason: details.failure_reason,
        })
    };
    legacy.audit_failures.push(WorkdirAuditFailure {
        operation_id: "existing-operation-id".into(),
        stage: WorkdirAuditStage::ResponseUnknown,
        operation_outcome: WorkdirAuditOperationOutcome::Unknown,
        reason: WorkdirAuditFailureReason::AuditStoreUnavailable,
    });
    let error = server_api::WorkdirHttpApiError::projected(legacy, projected);
    WorkspaceResponse {
        status: if operation == WorkdirFailureOperation::SessionOpen {
            502
        } else {
            code.http_status()
        },
        content_type: Some(error_contract::problem::PROBLEM_CONTENT_TYPE.into()),
        body: serde_json::to_string(&error).unwrap(),
    }
}

#[tokio::test]
async fn operation_reference_is_sent_checked_and_recovered_without_trusting_foreign_failures() {
    for projected in [false, true] {
        for case in ["matching", "missing", "foreign", "malformed"] {
            let expected = workdir::diagnostic::OperationRef::fresh();
            let received = match case {
                "matching" => Some(expected),
                "missing" => None,
                _ => Some(workdir::diagnostic::OperationRef::fresh()),
            };
            let mut response = if projected {
                problem_with_reference(
                    Code::OutcomeUnknown,
                    WorkdirFailureOperation::Stat,
                    received,
                )
            } else {
                WorkspaceResponse {
                    status: Code::OutcomeUnknown.http_status(),
                    content_type: Some("application/json".into()),
                    body: serde_json::to_string(&WorkdirTransportError {
                        host_authorization: None,
                        operation_ref: received,
                        code: Code::OutcomeUnknown,
                        message: "provider-secret /private/path".into(),
                        denial_reason: None,
                        failure_reason: Some(workdir::WorkdirFailureReason::ProviderResponseLost),
                    })
                    .unwrap(),
                }
            };
            if case == "malformed" {
                let mut body: serde_json::Value = serde_json::from_str(&response.body).unwrap();
                if projected {
                    body["yoi_failure"]["details"]["operation_ref"] =
                        json!("private-not-a-reference");
                } else {
                    body["operation_ref"] = json!("private-not-a-reference");
                }
                response.body = body.to_string();
            }
            let client = Arc::new(RecordingWorkspaceClient::new(vec![response]));
            let session = WorkspaceAttachedWorkdirSession::handle(client.clone(), "checkout");
            let (result, receipts) = workdir::diagnostic::scope(
                expected,
                workdir::audit::capture(session.stat(StatRequest {
                    path: workdir::WorkdirPath::root(),
                })),
            )
            .await;
            let error = result.unwrap_err();
            assert_eq!(error.operation_ref(), Some(expected), "{case}");
            assert_eq!(
                error.failure_reason(),
                Some(if matches!(case, "foreign" | "malformed") {
                    workdir::WorkdirFailureReason::HttpResponseInvalid
                } else {
                    workdir::WorkdirFailureReason::ProviderResponseLost
                }),
                "{case}"
            );
            if matches!(case, "foreign" | "malformed") {
                assert!(
                    receipts.is_empty(),
                    "unmatched receipt must not be published"
                );
            } else {
                assert_eq!(receipts.len(), usize::from(projected));
            }
            assert!(!error.to_string().contains("private"));
            let requests = client.requests();
            assert_eq!(requests.len(), 1, "no retry");
            let request: workdir::workspace::WorkspaceWorkdirSessionOperationRequest =
                serde_json::from_str(requests[0].body.as_deref().unwrap()).unwrap();
            assert_eq!(request.operation_ref, Some(expected));
        }
    }
}

#[tokio::test]
async fn concurrent_adapter_operations_keep_distinct_references_when_legacy_failures_omit_them() {
    async fn run(reference: workdir::diagnostic::OperationRef) {
        let client = Arc::new(RecordingWorkspaceClient::new(vec![problem(
            Code::Unavailable,
            WorkdirFailureOperation::Stat,
        )]));
        let session = WorkspaceAttachedWorkdirSession::handle(client.clone(), "checkout");
        workdir::diagnostic::scope(reference, async {
            tokio::task::yield_now().await;
            let error = session
                .stat(StatRequest {
                    path: workdir::WorkdirPath::root(),
                })
                .await
                .unwrap_err();
            assert_eq!(error.operation_ref(), Some(reference));
            let requests = client.requests();
            let request: serde_json::Value =
                serde_json::from_str(requests[0].body.as_deref().unwrap()).unwrap();
            assert_eq!(request["operation_ref"], reference.to_string());
        })
        .await;
    }
    let first = workdir::diagnostic::OperationRef::fresh();
    let second = workdir::diagnostic::OperationRef::fresh();
    assert_ne!(first, second);
    tokio::join!(run(first), run(second));
    assert_eq!(workdir::diagnostic::current(), None);
}

#[tokio::test]
async fn received_unknown_keeps_original_cause_audit_and_one_dispatch_without_trusting_prose() {
    let mut response = problem(Code::OutcomeUnknown, WorkdirFailureOperation::Stat);
    let mut body: serde_json::Value = serde_json::from_str(&response.body).unwrap();
    body["detail"] = json!("provider-secret claims safe to resend");
    body["yoi_failure"]["explanation"] = body["detail"].clone();
    response.body = body.to_string();
    let client = Arc::new(RecordingWorkspaceClient::new(vec![response]));
    let session = WorkspaceAttachedWorkdirSession::handle(client.clone(), "checkout");
    let (result, receipts) = workdir::audit::capture(session.stat(StatRequest {
        path: workdir::WorkdirPath::new("file.txt").unwrap(),
    }))
    .await;
    let error = result.unwrap_err();
    assert!(matches!(
        error.classification_source(),
        WorkdirError::OutcomeUnknown(_)
    ));
    assert_eq!(
        error.failure_reason(),
        Some(workdir::WorkdirFailureReason::ProviderResponseLost)
    );
    assert!(!error.to_string().contains("provider-secret"));
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].operation_id, "existing-operation-id");
    assert_eq!(
        receipts[0].operation_outcome,
        WorkdirAuditOperationOutcome::Unknown
    );
    assert_eq!(client.requests().len(), 1);
}

#[tokio::test]
async fn session_open_keeps_outer_502_and_inner_cause_without_repeating_the_request() {
    for code in [Code::Unavailable, Code::Denied, Code::OutcomeUnknown] {
        let response = problem(code, WorkdirFailureOperation::SessionOpen);
        assert_eq!(response.status, 502);
        let decoded = server_api::WorkdirHttpApiError::decode_received(
            response.status,
            response.content_type.as_deref().unwrap(),
            response.body.as_bytes(),
        )
        .unwrap();
        assert_eq!(decoded.details().unwrap().classification, code);
        let client = Arc::new(RecordingWorkspaceClient::new(vec![response]));
        let session = WorkspaceAttachedWorkdirSession::handle(client.clone(), "checkout");
        let (result, receipts) = workdir::audit::capture(session.stat(StatRequest {
            path: workdir::WorkdirPath::root(),
        }))
        .await;
        let error = result.unwrap_err();
        assert_eq!(WorkdirTransportError::from_workdir_error(&error).code, code);
        assert_eq!(
            error.failure_reason(),
            Some(workdir::WorkdirFailureReason::ProviderResponseLost)
        );
        assert!(!error.to_string().contains("provider-secret"));
        assert_eq!(receipts.len(), 1);
        assert_eq!(
            receipts[0].operation_outcome,
            WorkdirAuditOperationOutcome::Unknown
        );
        assert_eq!(client.requests().len(), 1);
    }
}

#[tokio::test]
async fn wrong_operation_or_http_status_is_not_an_authenticated_operation_result() {
    for mismatch in [true, false] {
        let mut response = problem(
            Code::OutcomeUnknown,
            if mismatch {
                WorkdirFailureOperation::Write
            } else {
                WorkdirFailureOperation::Stat
            },
        );
        if !mismatch {
            response.status = 403;
        }
        let client = Arc::new(RecordingWorkspaceClient::new(vec![response]));
        let session = WorkspaceAttachedWorkdirSession::handle(client.clone(), "checkout");
        let (result, receipts) = workdir::audit::capture(session.stat(StatRequest {
            path: workdir::WorkdirPath::new("file.txt").unwrap(),
        }))
        .await;
        let error = result.unwrap_err();
        assert!(matches!(
            error.classification_source(),
            WorkdirError::Transport(_)
        ));
        assert_eq!(
            error.failure_reason(),
            Some(if mismatch {
                workdir::WorkdirFailureReason::OperationResultMismatch
            } else {
                workdir::WorkdirFailureReason::HttpResponseInvalid
            })
        );
        assert!(receipts.is_empty());
        assert_eq!(client.requests().len(), 1);
    }
}

#[tokio::test]
async fn missing_media_type_does_not_select_legacy_codec_or_infer_a_rejection_from_body() {
    let client = Arc::new(RecordingWorkspaceClient::new(vec![WorkspaceResponse {
        status: 403,
        content_type: None,
        body: json!({"code":"denied", "message":"provider-secret confirmed no effects"})
            .to_string(),
    }]));
    let session = WorkspaceAttachedWorkdirSession::handle(client.clone(), "checkout");
    let error = session
        .stat(StatRequest {
            path: workdir::WorkdirPath::root(),
        })
        .await
        .unwrap_err();
    assert!(matches!(
        error.classification_source(),
        WorkdirError::Transport(_)
    ));
    assert_eq!(
        error.failure_reason(),
        Some(workdir::WorkdirFailureReason::HttpResponseInvalid)
    );
    assert!(!error.to_string().contains("provider-secret"));
    assert_eq!(client.requests().len(), 1);
}

#[tokio::test]
async fn registered_read_reprojects_received_http_cause_without_provider_text_or_new_requests() {
    let client = Arc::new(RecordingWorkspaceClient::new(vec![problem(
        Code::Denied,
        WorkdirFailureOperation::Read,
    )]));
    let session = WorkspaceAttachedWorkdirSession::handle(client.clone(), "checkout");
    let (_, tool) = tools::read_tool(session, tools::Tracker::new())();
    let error = tool
        .execute(
            r#"{"file_path":"file.txt"}"#,
            ToolExecutionContext::default(),
        )
        .await
        .unwrap_err();
    let ToolError::ExecutionFailure(output) = error else {
        panic!("missing typed Tool cause")
    };
    let content = output.content.as_deref().unwrap();
    let (primary, audit) = content.rsplit_once("\n\nWorkdir audit report:\n").unwrap();
    let report: serde_json::Value = serde_json::from_str(primary).unwrap();
    let audit: serde_json::Value = serde_json::from_str(audit).unwrap();
    assert_eq!(
        audit["result"]["audit_failures"][0]["operation_outcome"]["kind"],
        "unknown"
    );
    assert_eq!(report["failure"]["domain"], "workdir");
    assert_eq!(report["failure"]["reason"], "provider_response_lost");
    assert_eq!(report["failure"]["details"]["classification"], "denied");
    assert_eq!(report["result"]["error_class"], "invalid_argument");
    assert!(!output.summary.contains("provider-secret"));
    assert!(!output.content.unwrap().contains("/private/path"));
    assert_eq!(client.requests().len(), 1);
}
