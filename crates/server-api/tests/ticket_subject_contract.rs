use serde_json::{Value, json};
use server_api::TicketConversationCommentRequest;

#[test]
fn ticket_conversation_uses_stable_recipient_identities_without_actor_claims() {
    let comment = json!({
        "operation_key": "comment-1",
        "body": "Please review",
        "mentions": [
            {"kind":"user", "account_id":"alice"},
            {"kind":"subject", "subject_id":"subject-a"}
        ],
        "reply_to": "ticket:7"
    });
    let request: TicketConversationCommentRequest =
        serde_json::from_value(comment.clone()).unwrap();
    assert_eq!(serde_json::to_value(request).unwrap(), comment);
    for invalid in [
        json!({"kind":"subject", "subject_id":"subject-a", "worker_id":"old-body"}),
        json!({"kind":"worker", "runtime_id":"r", "worker_id":"w"}),
    ] {
        let mut input = comment.clone();
        input["mentions"][1] = invalid;
        assert!(serde_json::from_value::<TicketConversationCommentRequest>(input).is_err());
    }
    let mut forged = comment;
    forged["author"] = json!("alice");
    assert!(serde_json::from_value::<TicketConversationCommentRequest>(forged).is_err());
}

#[test]
fn ticket_api_exposes_conversation_and_worker_involvement_without_delegation_routes() {
    let document = server_api::canonical_openapi_document()
        .unwrap()
        .to_json()
        .unwrap();
    let schema: Value = serde_json::from_str(&document).unwrap();
    let paths = schema["paths"].as_object().unwrap();
    for suffix in [
        "conversation-comments",
        "conversation-members",
        "related-workers",
    ] {
        assert!(paths.contains_key(&format!("/api/w/{{workspace_id}}/tickets/{{id}}/{suffix}")));
    }
    for path in paths.keys().filter(|path| path.contains("/tickets/")) {
        assert!(
            !path.contains("/assignment")
                && !matches!(
                    path.rsplit('/').next(),
                    Some("implementation-cancellations" | "ready" | "mark-ready" | "queue")
                ),
            "{path}"
        );
    }
    let restore =
        &paths["/api/w/{workspace_id}/runtimes/{runtime_id}/workers/{worker_id}/restore"]["post"];
    assert!(restore["requestBody"].is_object());
    assert!(
        !restore["parameters"]
            .as_array()
            .is_some_and(|params| params.iter().any(|param| param["in"] == "query"))
    );
    let schemas = schema["components"]["schemas"].as_object().unwrap();
    assert!(
        !schemas
            .keys()
            .any(|name| name.contains("TicketAssignment") || name.contains("TicketRoleAssignment"))
    );
    for (name, schema) in schemas
        .iter()
        .filter(|(name, _)| name.starts_with("Ticket"))
    {
        if let Some(properties) = schema["properties"].as_object() {
            for field in [
                "assignee",
                "assigned_principal",
                "handling_status",
                "assignment_tracking",
                "assignments",
                "assignment_diagnostics",
                "sent_input",
            ] {
                assert!(!properties.contains_key(field), "{name}.{field}");
            }
        }
    }
}
