// Exercise Tool dispatch through real authorization checks and response
// parsing. Only the Workspace transport is substituted. SQLite replay and
// fingerprints are independently exercised by ticket/tests/case.rs.
use super::*;
use crate::worker::{WorkspaceClientError, WorkspaceResponse};

#[derive(Debug, Clone, Copy, PartialEq)]
enum ReplyAt {
    LostPost,
    Redirect(u16),
    TooLarge(u16),
    InvalidEncoding(u16),
    WrongTicket,
    WrongSelector,
    WrongOperation,
    InvalidSummary,
    WrongMedia,
    Pending,
    ReadUnknown,
    ReadDenied,
    LostGet,
    OversizedGet,
    RejectedGet,
    LaterDecision,
}
#[derive(Debug)]
struct Transport {
    fault: ReplyAt,
    record: Value,
    summary: Value,
    paths: Mutex<Vec<String>>,
}
impl WorkspaceClient for Transport {
    fn workspace_id(&self) -> Option<&str> {
        Some("workspace")
    }
    fn kind(&self) -> &str {
        "case transport fixture"
    }
    fn is_available(&self) -> bool {
        true
    }
    fn execute(
        &self,
        request: WorkspaceRequest,
    ) -> Result<WorkspaceResponse, WorkspaceClientError> {
        use ReplyAt::*;
        let mut paths = self.paths.lock().unwrap();
        let lost = || WorkspaceClientError::Request("PRIVATE HTTP status 409".into());
        if request.path.ends_with("/authorization/check") {
            if paths.iter().any(|p| p.ends_with("/case")) && self.fault == ReadDenied {
                return Ok(crate::worker::test_host_authorization_response(
                    403,
                    String::new(),
                ));
            }
            if paths.iter().any(|p| p.ends_with("/case")) && self.fault == ReadUnknown {
                return Err(lost());
            }
            return Ok(crate::worker::test_host_authorization_response(
                200,
                "{}".into(),
            ));
        }
        let post = request.path.ends_with("/case");
        paths.push(request.path.clone());
        let mut reply = WorkspaceResponse {
            status: 200,
            content_type: Some("application/json; charset=utf-8".into()),
            body: String::new(),
        };
        if post {
            assert_eq!(request.method, WorkspaceRequestMethod::Post);
            let mut summary = case_response(&request, &self.record["meta"]);
            summary["id"] = self.summary["id"].clone();
            summary["resource_key"] = self.summary["resource_key"].clone();
            summary["slug"] = self.summary["slug"].clone();
            match self.fault {
                LostPost => return Err(lost()),
                Redirect(code) => reply.status = code,
                TooLarge(status) => return Err(WorkspaceClientError::ResponseTooLarge { status }),
                InvalidEncoding(status) => {
                    return Err(WorkspaceClientError::InvalidResponseEncoding { status });
                }
                WrongSelector => summary["binding"]["ticket"] = json!("PRIVATE"),
                WrongOperation => summary["binding"]["operation_key"] = json!("PRIVATE"),
                WrongTicket => summary["resource_key"] = json!("T-740"),
                InvalidSummary => summary = json!({"accepted":true,"secret":"PRIVATE"}),
                Pending => reply.status = 202,
                WrongMedia => reply.content_type = None,
                _ => (),
            }
            reply.body = summary.to_string();
        } else {
            match self.fault {
                OversizedGet => return Err(WorkspaceClientError::ResponseTooLarge { status: 200 }),
                LostGet => return Err(lost()),
                RejectedGet => {
                    reply.status = 404;
                    reply.body = public_error(404);
                }
                LaterDecision => reply.body = self.record.to_string(),
                _ => panic!("unexpected record access"),
            }
        }
        Ok(reply)
    }
}

#[tokio::test]
async fn numeric_slug_and_real_key_accept_only_the_resolved_identity_even_after_revocation() {
    let mut record: Value =
        serde_json::from_str(&decision_client(200, TicketState::Open).response.body).unwrap();
    record["meta"]["id"] = json!("internal1");
    record["meta"]["resource_key"] = json!("T-1");
    record["meta"]["slug"] = json!("T-90001");
    let summary = record["meta"].clone();
    // Hold the POST summary fixed. Neither ID nor key alone is sufficient.
    for (reference, id, key, accepted) in [
        ("T-90001", "internal1", "T-1", true),
        ("T-1", "internal1", "T-1", true),
        ("T-90002", "internal2", "T-2", false),
        ("T-90001", "internal2", "T-1", false),
        ("T-90001", "internal1", "T-2", false),
    ] {
        let mut resolved = record.clone();
        resolved["meta"]["id"] = json!(id);
        resolved["meta"]["resource_key"] = json!(key);
        if reference == "T-90002" {
            resolved["meta"]["slug"] = json!(reference);
        }
        let client = Arc::new(Transport {
            fault: ReplyAt::ReadDenied,
            record: resolved,
            summary: summary.clone(),
            paths: Default::default(),
        });
        let (_, tool) = workspace_ticket_decision_definition(
            client.clone(),
            WorkspaceTicketDecisionKind::CaseUpdate,
        )();
        let mut input = decision_input();
        input["ticket"] = json!(reference);
        let result = tool
            .execute(&input.to_string(), ToolExecutionContext::direct())
            .await;
        if accepted {
            let receipt: Value = serde_json::from_str(&result.unwrap().content.unwrap()).unwrap();
            assert_eq!(
                receipt,
                json!({
                    "ticket":reference,"accepted":true,"operation_key":"case-1",
                    "current_observation":{"status":"unavailable","stage":"authorization",
                        "cause":"host_authorization_denied"}
                })
            );
        } else {
            let ToolError::ExecutionFailure(output) = result.unwrap_err() else {
                panic!("expected structured failure")
            };
            let failure: ticket::TicketResponseFailure =
                serde_json::from_str(output.content.as_deref().unwrap()).unwrap();
            assert_eq!(failure.status, Some(200));
            assert_eq!(failure.cause, ticket::TicketResponseCause::InvalidSuccess);
            assert_eq!(
                failure.operation,
                Some(Origin::OperationKey("case-1".into()))
            );
        }
        assert_eq!(
            *client.paths.lock().unwrap(),
            [format!("/workspaces/workspace/tickets/{reference}/case"),]
        );
    }
}

// Exercise the bound WIP handler and resolve validators again, not just
// the public receipt: it deliberately contains only the original selector.
#[tokio::test]
async fn first_case_write_by_alias_invalidates_only_the_verified_wip_target() {
    use ReplyAt::*;
    let mut record: Value =
        serde_json::from_str(&decision_client(200, TicketState::Open).response.body).unwrap();
    record["meta"]["id"] = json!("00001TICKET");
    record["meta"]["resource_key"] = json!("T-1");
    record["meta"]["slug"] = json!("T-90001");
    let arguments = case_arguments(&decision_input());
    for reference in ["T-90001", "00001TICKET"] {
        for fault in [LaterDecision, ReadDenied, OversizedGet, WrongTicket] {
            let client = Arc::new(Transport {
                fault,
                record: record.clone(),
                summary: record["meta"].clone(),
                paths: Default::default(),
            });
            let resolver = TicketItemResolver {
                tools: operation_map(
                    native_ticket_tools(client.clone(), TicketFeatureAccess::work_report())
                        .unwrap(),
                ),
                collection_route: "/tickets".into(),
                merge_request_route: "/merge-requests".into(),
                observations: Default::default(),
            };
            for (route, key) in [("T-1", "T-1"), ("O-77", "T-1"), ("T-2", "T-2")] {
                record_ticket_observation(
                    &resolver.observations,
                    Some(route),
                    &json!({"ticket":key}),
                    false,
                );
            }
            let validator = |route: &str| resolver.resolve(route).unwrap().object.validator;
            let before = [validator("T-1"), validator("O-77")];
            let other = validator("T-2");
            assert!(before.iter().all(Option::is_some) && other.is_some());
            assert!(validator(reference).is_none());
            let result = resolver
                .resolve(reference)
                .unwrap()
                .handler
                .call(
                    "case_update",
                    &arguments,
                    WipCallContext {
                        result_namespaces: Default::default(),
                        execution: ToolExecutionContext::direct(),
                        security_context: "coder".into(),
                    },
                )
                .await;
            assert_eq!(other, validator("T-2"));
            let after = [validator("T-1"), validator("O-77")];
            let mut expected_paths =
                vec![format!("/workspaces/workspace/tickets/{reference}/case")];
            if fault == WrongTicket {
                assert!(result.is_err());
                assert_eq!(after, before);
            } else {
                let output = result.unwrap_or_else(|_| panic!("{reference} {fault:?}"));
                let data = &crate::wip::wip_to_json(&output.value).unwrap()["data"];
                assert_eq!(data["ticket"], reference);
                assert_eq!(data["accepted"], true);
                assert_eq!(data["operation_key"], "case-1");
                assert_eq!(data.as_object().unwrap().len(), 4);
                assert!(!data.to_string().contains("T-1"));
                let current = &data["current_observation"];
                match fault {
                    LaterDecision => assert_eq!(current["status"], "observed"),
                    ReadDenied => assert_eq!(current["cause"], "host_authorization_denied"),
                    OversizedGet => assert_eq!(current["failure"]["cause"], "oversized"),
                    _ => unreachable!(),
                }
                if fault != ReadDenied {
                    expected_paths.push(format!("/api/w/workspace/tickets/{reference}/record"));
                }
                assert_eq!(after, [None, None], "{reference} {fault:?}");
            }
            assert_eq!(*client.paths.lock().unwrap(), expected_paths);
        }
    }
}

#[tokio::test]
async fn only_verified_post_acceptance_survives_independent_observation_failures() {
    use ReplyAt::*;
    // Exact replay may return an open Ticket with another judgment latest.
    let mut record: Value =
        serde_json::from_str(&decision_client(200, TicketState::Open).response.body).unwrap();
    record["closure_operation_key"] = json!("later-close");
    record["meta"]["title"] = json!("PRIVATE");
    record["meta"]["slug"] = json!("decision");
    for (fault, cause, accesses) in [
        (LostPost, "unconfirmed", 1),
        (Redirect(303), "invalid_envelope", 1),
        (Redirect(307), "invalid_envelope", 1),
        (Redirect(308), "invalid_envelope", 1),
        (TooLarge(409), "oversized", 1),
        (TooLarge(200), "oversized", 1),
        (InvalidEncoding(404), "invalid_envelope", 1),
        (InvalidEncoding(200), "invalid_success", 1),
        (WrongTicket, "invalid_success", 1),
        (WrongOperation, "invalid_success", 1),
        (WrongSelector, "invalid_success", 1),
        (InvalidSummary, "invalid_success", 1),
        (WrongMedia, "invalid_success", 1),
        (Pending, "invalid_success", 1),
        (ReadUnknown, "host_authorization_unconfirmed", 1),
        (ReadDenied, "host_authorization_denied", 1),
        (LostGet, "unconfirmed", 2),
        (RejectedGet, "not_found", 2),
        (LaterDecision, "later-close", 2),
    ] {
        let client = Arc::new(Transport {
            fault,
            record: record.clone(),
            summary: record["meta"].clone(),
            paths: Default::default(),
        });
        let (_, tool) = workspace_ticket_decision_definition(
            client.clone(),
            WorkspaceTicketDecisionKind::CaseUpdate,
        )();
        let mut input = decision_input();
        let slug = matches!(fault, ReadDenied | ReadUnknown | WrongTicket);
        if slug {
            input["ticket"] = json!("decision");
        }
        let result = tool
            .execute(&input.to_string(), ToolExecutionContext::direct())
            .await;
        let text = if accesses == 2 || matches!(fault, ReadDenied | ReadUnknown) {
            let text = result.unwrap().content.unwrap();
            let receipt: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(receipt["accepted"], true);
            let current = &receipt["current_observation"];
            if fault == LaterDecision {
                assert_eq!(current["state"], "open");
            } else {
                assert_eq!(current["status"], "unavailable");
                assert!(current.get("state").is_none());
            }
            text
        } else {
            let error = result.unwrap_err();
            let text = error.to_string();
            if let Redirect(status) | TooLarge(status) | InvalidEncoding(status) = fault {
                let ToolError::ExecutionFailure(ref output) = error else {
                    panic!("expected structured failure")
                };
                let failure: ticket::TicketResponseFailure =
                    serde_json::from_str(output.content.as_deref().unwrap()).unwrap();
                assert_eq!(failure.status, Some(status));
                assert_eq!(
                    failure.operation,
                    Some(Origin::OperationKey("case-1".into()))
                );
                assert_eq!(
                    failure.stage,
                    if status == 200 {
                        ticket::TicketResponseStage::SuccessResponse
                    } else {
                        ticket::TicketResponseStage::ErrorResponse
                    }
                );
            }
            assert!(matches!(
                map_ticket_tool_error(error),
                WipOperationError::OutcomeUnknownWithFailure { .. }
            ));
            text
        };
        assert!(
            text.contains("case-1") && text.contains(cause) && !text.contains("PRIVATE"),
            "{fault:?}"
        );
        let paths = client.paths.lock().unwrap();
        assert_eq!(paths.len(), accesses);
        let reference = input["ticket"].as_str().unwrap();
        assert_eq!(
            paths[0],
            format!("/workspaces/workspace/tickets/{reference}/case")
        );
        assert_eq!(paths.iter().filter(|p| p.ends_with("/case")).count(), 1);
    }
}
