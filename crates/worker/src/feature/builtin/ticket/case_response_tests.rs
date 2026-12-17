// Exercise Tool dispatch through real authorization checks and response
// parsing. Only the Workspace transport is substituted. SQLite replay and
// fingerprints are independently exercised by ticket/tests/case.rs.
use super::*;
use crate::worker::{WorkspaceClientError, WorkspaceResponse};

#[derive(Debug, Clone, Copy, PartialEq)]
enum ReplyAt {
    LostPost,
    WrongTicket,
    InvalidSummary,
    WrongMedia,
    Pending,
    ReadUnknown,
    ReadDenied,
    LostGet,
    RejectedGet,
    LaterDecision,
}
#[derive(Debug)]
struct Transport {
    fault: ReplyAt,
    record: Value,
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
        paths.push(request.path);
        let mut reply = WorkspaceResponse {
            status: 200,
            content_type: Some("application/json; charset=utf-8".into()),
            body: String::new(),
        };
        if request.method == WorkspaceRequestMethod::Get && paths.len() == 1 {
            assert!(paths[0].ends_with("/decision/record"));
            reply.body = self.record.to_string();
        } else if post {
            let mut summary = self.record["meta"].clone();
            match self.fault {
                LostPost => return Err(lost()),
                WrongTicket => summary["resource_key"] = json!("T-740"),
                InvalidSummary => summary = json!({"accepted":true,"secret":"PRIVATE"}),
                Pending => reply.status = 202,
                WrongMedia => reply.content_type = None,
                _ => (),
            }
            reply.body = summary.to_string();
        } else {
            match self.fault {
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
async fn only_verified_post_acceptance_survives_independent_observation_failures() {
    use ReplyAt::*;
    // Exact replay may return an open Ticket with another judgment latest.
    let mut record: Value =
        serde_json::from_str(&decision_client(200, TicketState::Open).response.body).unwrap();
    record["closure_operation_key"] = json!("later-close");
    record["meta"]["title"] = json!("PRIVATE");
    for (fault, cause, accesses) in [
        (LostPost, "unconfirmed", 1),
        (WrongTicket, "invalid_success", 1),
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
        assert_eq!(paths.len(), accesses + usize::from(slug));
        assert_eq!(paths.iter().filter(|p| p.ends_with("/case")).count(), 1);
    }
}
