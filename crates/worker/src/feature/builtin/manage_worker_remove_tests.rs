//! Remove's decoder trusts supported owner evidence, never status or received prose.
use super::*;
use protocol::control_failure::RuntimeControlCause as C;

fn report(response: WorkspaceResponse) -> serde_json::Value {
    let ToolError::ExecutionFailure(output) =
        targeted_tool_output(WorkerOperation::Remove, response, Some(("r", "w"))).unwrap_err()
    else {
        panic!("structured failure")
    };
    assert!(!format!("{output:?}").contains("private-canary"));
    serde_json::from_str(output.content.as_deref().unwrap()).unwrap()
}

#[test]
fn removal_causes_do_not_invent_the_execution_stage() {
    for (cause, boundary) in [
        (C::RemovalSelfForbidden, "execution"),
        (C::RemovalHeld, "execution"),
        (C::RemovalTicketClaimPending, "execution"),
        (C::RemovalNotStopped, "execution"),
        (C::RemovalBlocked, "observation"),
    ] {
        let p = server_api::control_failure::control_problem(cause).unwrap();
        let actual = report(WorkspaceResponse {
            status: p.status,
            content_type: Some(p.content_type.into()),
            body: String::from_utf8(p.body.to_vec()).unwrap(),
        });
        assert_eq!(actual["failure"]["reason"], cause.reason());
        assert_eq!(actual["boundary"], boundary);
    }
}

#[test]
fn removal_unknown_responses_cannot_become_rejections_or_leak_prose() {
    let p = server_api::control_failure::control_problem(C::RemovalHeld).unwrap();
    let base: serde_json::Value = serde_json::from_slice(&p.body).unwrap();
    let mut future = base.clone();
    future["yoi_failure"]["details_version"] = 999.into();
    for (body, status, media) in [
        (base.to_string(), 409, None),
        (base.to_string(), 409, Some("application/json")),
        (base.to_string(), 503, Some(p.content_type)),
        (future.to_string(), 409, Some(p.content_type)),
        ("private-canary malformed".into(), 409, Some(p.content_type)),
        ("private-canary".repeat(17000), 409, Some(p.content_type)),
        (
            r#"{"code":"worker_removal_blocked","message":"private-canary"}"#.into(),
            409,
            Some("application/json"),
        ),
    ] {
        let actual = report(WorkspaceResponse {
            status,
            content_type: media.map(str::to_owned),
            body,
        });
        assert_eq!(actual["failure"]["reason"], "result_unavailable");
        assert_eq!(actual["boundary"], "observation");
    }
    let mut poisoned = base;
    poisoned["detail"] = "private-canary /private/path".into();
    poisoned["yoi_failure"]["explanation"] = poisoned["detail"].clone();
    assert_eq!(
        report(WorkspaceResponse {
            status: 409,
            content_type: Some(p.content_type.into()),
            body: poisoned.to_string()
        })["failure"]["reason"],
        "removal_held"
    );
    let ToolError::ExecutionFailure(output) = control_tool_error(WorkspaceClientError::Request(
        "private-canary disconnected".into(),
    )) else {
        panic!("structured transport failure")
    };
    assert!(!format!("{output:?}").contains("private-canary"));
    let actual: serde_json::Value =
        serde_json::from_str(output.content.as_deref().unwrap()).unwrap();
    assert_eq!(actual["failure"]["reason"], "result_unavailable");
}

#[test]
fn contradictory_removal_success_and_missing_conflict_context_are_not_evidence() {
    let conflict =
        server_api::control_failure::control_problem(C::RemovalManagedWorkdirConflict).unwrap();
    for (status, media, body) in [
        (
            conflict.status,
            conflict.content_type,
            String::from_utf8(conflict.body.to_vec()).unwrap(),
        ),
        (
            202,
            "application/json",
            r#"{"removed":true,"runtime_id":"r","worker_id":"w"}"#.into(),
        ),
        (
            200,
            "application/json",
            r#"{"removed":true,"runtime_id":"r","worker_id":"w","state":"held"}"#.into(),
        ),
        (202, "application/json", "private-canary".into()),
    ] {
        let actual = report(WorkspaceResponse {
            status,
            content_type: Some(media.into()),
            body,
        });
        assert_eq!(actual["failure"]["reason"], "invalid_response");
        assert_eq!(actual["boundary"], "observation");
    }
}
