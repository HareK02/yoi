// Generated HTTP admission, real SQLite post/notification persistence and current
// Subject ownership. Only Controller/model execution is replaced by the shared
// deterministic Runtime backend; acceptance here is not a live model reply.
use super::*;
use ticket::{TicketConversationComment, TicketConversationPrincipal};

mod post_edits {
    include!("ticket_post_edit_tests.rs");
}

async fn response_body(api: &WorkspaceApi, request: Request<Body>, expected: StatusCode) -> String {
    let result = build_router(api.clone()).oneshot(request).await.unwrap();
    let status = result.status();
    let body = to_bytes(result.into_body(), 2 * 1024 * 1024).await.unwrap();
    assert_eq!(status, expected, "{}", String::from_utf8_lossy(&body));
    String::from_utf8(body.to_vec()).unwrap()
}

async fn response(api: &WorkspaceApi, request: Request<Body>, expected: StatusCode) -> Value {
    let body = response_body(api, request, expected).await;
    if body.is_empty() {
        Value::Null
    } else {
        serde_json::from_str(&body).unwrap()
    }
}

fn human(token: &str, method: &str, path: &str, body: Value) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", format!("Bearer {token}"))
        .header(CONTENT_TYPE, "application/json")
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap()
}

async fn participant(api: &WorkspaceApi, role: &str) -> (String, RuntimeWorkerRef) {
    let subject = open_subjektiv_store(api)
        .unwrap()
        .create_subject(crate::subjektiv::SubjectRole::new(role).unwrap())
        .unwrap();
    set_test_subject_policy_as_owner(
        api,
        &subject.id,
        server_api::authorization::subject_default_permission_assignment(),
        Default::default(),
    );
    extend_test_assignment_operations(api, &subject.id, &["ticket.event.add", "ticket.read"]);
    let body = create_test_assignment_body(api, EMBEDDED_WORKER_RUNTIME_ID, &subject.id).await;
    bootstrap_test_assignment_session(api, &body);
    (subject.id, body)
}

#[tokio::test]
async fn signed_subjects_and_multiple_users_reply_on_one_ticket_without_assignment() {
    let dir = tempfile::tempdir().unwrap();
    init_clean_git_workspace(dir.path());
    let (mut api, execution) = assignment_test_api_with_recording_backend(dir.path()).await;
    configure_runtime_request_auth(
        &mut api,
        &EMBEDDED_RUNTIME_REQUEST_IDENTITY,
        EMBEDDED_WORKER_RUNTIME_ID,
    );
    let (alpha, alpha_body) = participant(&api, "conversation-alpha").await;
    let (beta, beta_body) = participant(&api, "conversation-beta").await;
    let owner_token = seed_test_owner_api_token(&api, "conversation-owner");
    let member_token = seed_test_api_token(api.store.as_ref(), "conversation-member");
    seed_test_workspace_member(&api, "conversation-member").await;
    let reference = browser_ticket_backend(&api)
        .unwrap()
        .create(ticket::NewTicket::new("Conversation without delegation"))
        .unwrap();
    let path = format!(
        "/api/w/{TEST_WORKSPACE_ID}/tickets/{}/conversation-comments",
        reference.id
    );
    let initial = json!({"operation_key":"user-mention-two", "body":"Please discuss this together", "mentions":[{"kind":"subject","subject_id":alpha},{"kind":"subject","subject_id":beta},{"kind":"user","account_id":"account-conversation-member"}], "reply_to":null});
    let post = response(
        &api,
        human(&owner_token, "POST", &path, initial.clone()),
        StatusCode::OK,
    )
    .await;
    let inputs = execution.take_inputs();
    assert_eq!(
        inputs.len(),
        2,
        "both current Subject bodies receive their own notification"
    );
    assert!(
        inputs
            .iter()
            .all(|(_, text)| text.contains(post["event_ref"].as_str().unwrap()))
    );
    assert!(
        api.store
            .get_current_ticket_role_assignment(
                TEST_WORKSPACE_ID,
                &reference.id,
                TicketAssignmentRole::Orchestrator
            )
            .unwrap()
            .is_none()
    );
    response(
        &api,
        human(&owner_token, "POST", &path, initial),
        StatusCode::OK,
    )
    .await;
    assert!(
        execution.take_inputs().is_empty(),
        "post replay must never resend"
    );
    let owner = test_owner_actor().account_id;
    let mut last = post["event_ref"].as_str().unwrap().to_owned();
    for (index, body, subject) in [(0, &alpha_body, &alpha), (1, &beta_body, &beta)] {
        let input = json!({"operation_key":format!("subject-reply-{index}"),"body":format!("Reply from {index}"),"mentions":[{"kind":"user","account_id":owner}],"reply_to":last});
        let request = runtime_source_request(
            &EMBEDDED_RUNTIME_REQUEST_IDENTITY,
            Some(&body.worker_id),
            "POST",
            &path,
            serde_json::to_vec(&input).unwrap(),
        );
        let reply = response(&api, request, StatusCode::OK).await;
        assert_eq!(
            reply["author"],
            json!({"kind":"subject","subject_id":subject})
        );
        assert_eq!(reply["reply_to"], last);
        last = reply["event_ref"].as_str().unwrap().to_owned();
    }
    let member = json!({"operation_key":"member-reply","body":"User follow-up","mentions":[{"kind":"subject","subject_id":alpha}],"reply_to":last});
    let reply_body = response_body(
        &api,
        human(&member_token, "POST", &path, member.clone()),
        StatusCode::OK,
    )
    .await;
    let reply: Value = serde_json::from_str(&reply_body).unwrap();
    assert_eq!(
        reply["author"],
        json!({"kind":"user","account_id":"account-conversation-member"})
    );
    let members_path = path.replace("conversation-comments", "conversation-members");
    let members_body = response_body(
        &api,
        human(&member_token, "GET", &members_path, Value::Null),
        StatusCode::OK,
    )
    .await;
    let members: Value = serde_json::from_str(&members_body).unwrap();
    assert_eq!(members["candidates"].as_array().unwrap().len(), 4);
    let candidates_path = path.replace("conversation-comments", "conversation-candidates");
    let candidates = response(
        &api,
        human(&member_token, "GET", &candidates_path, Value::Null),
        StatusCode::OK,
    )
    .await;
    assert!(
        candidates["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item.get("membership_key").is_none() && item.get("is_owner").is_none())
    );
    let record = browser_ticket_backend(&api)
        .unwrap()
        .show(reference.id.into())
        .unwrap();
    let projected = crate::authority::ticket_event_detail(0, record.events.last().unwrap());
    assert!(
        projected
            .attributes
            .get("conversation_comment_input")
            .is_none()
    );
    assert_eq!(projected.attributes["reply_to"], last);
    let detail_path = format!(
        "/api/w/{TEST_WORKSPACE_ID}/tickets/{}",
        reply["ticket_id"].as_str().unwrap()
    );
    let detail_body = response_body(
        &api,
        human(&member_token, "GET", &detail_path, Value::Null),
        StatusCode::OK,
    )
    .await;
    let feed_path = format!("/api/w/{TEST_WORKSPACE_ID}/user-notifications");
    let owner_feed_body = response_body(
        &api,
        human(&owner_token, "GET", &feed_path, Value::Null),
        StatusCode::OK,
    )
    .await;
    let member_feed_body = response_body(
        &api,
        human(&member_token, "GET", &feed_path, Value::Null),
        StatusCode::OK,
    )
    .await;
    let owner_feed: Value = serde_json::from_str(&owner_feed_body).unwrap();
    let member_feed: Value = serde_json::from_str(&member_feed_body).unwrap();
    assert_eq!(
        owner_feed["items"].as_array().unwrap().len(),
        2,
        "User-only Subject replies notify the addressed User"
    );
    assert_eq!(
        member_feed["items"].as_array().unwrap().len(),
        1,
        "mixed mentions notify User independently of Subject Runtime dispatch"
    );
    assert_eq!(member_feed["items"][0]["target"]["kind"], "ticket_post");
    assert_eq!(
        member_feed["items"][0]["target"]["event_ref"],
        post["event_ref"]
    );
    assert_eq!(owner_feed["items"][0]["target"]["event_ref"], last);
    let owner_page = response(
        &api,
        human(
            &owner_token,
            "GET",
            &format!("{feed_path}?limit=1"),
            Value::Null,
        ),
        StatusCode::OK,
    )
    .await;
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    query.append_pair("cursor", owner_page["next_cursor"].as_str().unwrap());
    response(
        &api,
        human(
            &member_token,
            "GET",
            &format!("{feed_path}?{}", query.finish()),
            Value::Null,
        ),
        StatusCode::BAD_REQUEST,
    )
    .await;
    let membership_path = format!("/api/w/{TEST_WORKSPACE_ID}/members");
    let membership = response(
        &api,
        human(&owner_token, "GET", &membership_path, Value::Null),
        StatusCode::OK,
    )
    .await;
    let member_row = membership["members"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["account_id"] == "account-conversation-member")
        .unwrap();
    response(
        &api,
        human(
            &owner_token,
            "DELETE",
            &format!("{membership_path}/account-conversation-member"),
            json!({"operation_key":"revoke-conversation-member", "expected_membership_key":member_row["membership_key"]}),
        ),
        StatusCode::OK,
    )
    .await;
    assert_eq!(execution.take_inputs().len(), 1);
    response(
        &api,
        human(&member_token, "GET", &feed_path, Value::Null),
        StatusCode::FORBIDDEN,
    )
    .await;
    response(
        &api,
        human(&member_token, "POST", &path, member),
        StatusCode::FORBIDDEN,
    )
    .await;
    assert!(
        execution.take_inputs().is_empty(),
        "revoked replay cannot resend"
    );
    // Only public bodies from this isolated fixture cross into the Web consumer:
    // no request headers, account credentials, Runtime bindings or DB paths.
    println!(
        "T947_CONVERSATION_CONTRACT={}",
        json!({
            "workspace_id": TEST_WORKSPACE_ID,
            "detail": detail_body,
            "members": members_body,
            "receipt": reply_body,
            "owner_feed": owner_feed_body,
            "member_feed": member_feed_body,
            "expected_reply_to": last,
            "expected_member_notice": post["event_ref"],
        })
    );
}

#[tokio::test]
async fn conversation_rejects_spoofing_foreign_recipients_and_revoked_source_without_resend() {
    let dir = tempfile::tempdir().unwrap();
    init_clean_git_workspace(dir.path());
    let (mut api, execution) = assignment_test_api_with_recording_backend(dir.path()).await;
    configure_runtime_request_auth(
        &mut api,
        &EMBEDDED_RUNTIME_REQUEST_IDENTITY,
        EMBEDDED_WORKER_RUNTIME_ID,
    );
    let (subject, body) = participant(&api, "conversation-revocation").await;
    let token = seed_test_owner_api_token(&api, "conversation-authority");
    let outsider = seed_test_api_token(api.store.as_ref(), "conversation-outsider");
    let ticket = browser_ticket_backend(&api)
        .unwrap()
        .create(ticket::NewTicket::new("Conversation authority"))
        .unwrap();
    let path = format!(
        "/api/w/{TEST_WORKSPACE_ID}/tickets/{}/conversation-comments",
        ticket.id
    );
    let base = json!({"operation_key":"fixed-conversation","body":"original input","mentions":[{"kind":"subject","subject_id":subject}],"reply_to":null});
    let mut spoof = base.clone();
    spoof["author"] = json!({"kind":"subject","subject_id":subject});
    let rejected = response_body(
        &api,
        human(&token, "POST", &path, spoof),
        StatusCode::UNPROCESSABLE_ENTITY,
    )
    .await;
    assert!(rejected.contains("unknown field `author`"));
    let mut foreign = base.clone();
    foreign["mentions"] = json!([{"kind":"user","account_id":"account-conversation-outsider"}]);
    response(
        &api,
        human(&token, "POST", &path, foreign),
        StatusCode::FORBIDDEN,
    )
    .await;
    response(
        &api,
        human(&outsider, "POST", &path, base.clone()),
        StatusCode::FORBIDDEN,
    )
    .await;
    let feed_path = format!("/api/w/{TEST_WORKSPACE_ID}/ticket-mentions");
    response(
        &api,
        human(&outsider, "GET", &feed_path, Value::Null),
        StatusCode::FORBIDDEN,
    )
    .await;
    let worker_feed = runtime_source_request(
        &EMBEDDED_RUNTIME_REQUEST_IDENTITY,
        Some(&body.worker_id),
        "GET",
        &feed_path,
        Vec::new(),
    );
    response(&api, worker_feed, StatusCode::FORBIDDEN).await;
    let mut invalid_subject = base.clone();
    invalid_subject["mentions"] =
        json!([{"kind":"subject","subject_id":"foreign-workspace-subject"}]);
    response(
        &api,
        human(&token, "POST", &path, invalid_subject),
        StatusCode::FORBIDDEN,
    )
    .await;
    // Unknown Runtime acceptance remains one pinned attempt; replay is not retry authority.
    execution.reject_inputs("injected unconfirmed conversation admission");
    let post = response(
        &api,
        human(&token, "POST", &path, base.clone()),
        StatusCode::OK,
    )
    .await;
    assert_eq!(execution.take_inputs().len(), 1);
    response(
        &api,
        human(&token, "POST", &path, base.clone()),
        StatusCode::OK,
    )
    .await;
    assert!(execution.take_inputs().is_empty());
    let backend = browser_ticket_backend(&api).unwrap();
    backend
        .edit_post(
            ticket.id.clone().into(),
            ticket::TicketPostEdit {
                event_ref: post["event_ref"].as_str().unwrap().into(),
                expected_body: "original input".into(),
                body: "edited input".into(),
                author: format!("user:{}", post["author"]["account_id"].as_str().unwrap()),
            },
        )
        .unwrap();
    let replay = response(
        &api,
        human(&token, "POST", &path, base.clone()),
        StatusCode::OK,
    )
    .await;
    assert_eq!(replay["body"], "original input");
    assert!(execution.take_inputs().is_empty());
    let mut changed = base;
    changed["body"] = json!("different input");
    response(
        &api,
        human(&token, "POST", &path, changed),
        StatusCode::CONFLICT,
    )
    .await;
    set_test_subject_policy_as_owner(&api, &subject, Default::default(), Default::default());
    let reply = json!({"operation_key":"revoked-reply","body":"no authority","mentions":[],"reply_to":post["event_ref"]});
    let request = runtime_source_request(
        &EMBEDDED_RUNTIME_REQUEST_IDENTITY,
        Some(&body.worker_id),
        "POST",
        &path,
        serde_json::to_vec(&reply).unwrap(),
    );
    response(&api, request, StatusCode::FORBIDDEN).await;
    assert_eq!(
        backend
            .show(ticket.id.into())
            .unwrap()
            .events
            .iter()
            .filter(|post| ticket::ticket_comment_author(post).is_some())
            .count(),
        1
    );
}

#[tokio::test]
async fn retired_request_apis_reject_new_input_and_replay_legacy_receipts_without_redelivery() {
    let dir = tempfile::tempdir().unwrap();
    init_clean_git_workspace(dir.path());
    let (api, execution) = assignment_test_api_with_recording_backend(dir.path()).await;
    let (subject, _) = participant(&api, "retained-request-recipient").await;
    let token = seed_test_owner_api_token(&api, "retired-request-owner");
    let ticket = browser_ticket_backend(&api)
        .unwrap()
        .create(ticket::NewTicket::new(
            "Conversation replaces dedicated requests",
        ))
        .unwrap();
    let (account_id, user_id): (String, String) = api.config_store.with_conn(|conn| {
        Ok(conn.query_row("SELECT w.owner_account_id,u.user_id FROM workspaces w JOIN users u ON u.account_id=w.owner_account_id WHERE w.workspace_id=?1", [TEST_WORKSPACE_ID], |r| Ok((r.get(0)?, r.get(1)?)))?)
    }).unwrap();
    let actor = format!(
        "workspace-user:{}",
        serde_json::to_string(&(&account_id, &user_id)).unwrap()
    );
    let source = crate::store::TicketOrchestratorAssignmentSourceContext::Account {
        account_id,
        user_id,
    };
    let path = format!("/api/w/{TEST_WORKSPACE_ID}/tickets/{}", ticket.id);
    let assign = json!({"operation_id":"retained-assign", "expected_assignment_id":null, "principal":{"kind":"subject","subject_id":subject}});
    // This is an explicit old-storage fixture, not admission through a current API.
    let retained = api
        .store
        .seed_legacy_subject_assignment(
            &TicketRoleAssignmentRecord {
                workspace_id: TEST_WORKSPACE_ID.into(),
                ticket_id: ticket.id.clone(),
                assignment_id: "retained-assignment".into(),
                role: TicketAssignmentRole::Orchestrator,
                principal: TicketAssignmentPrincipal::Subject {
                    subject_id: subject.clone(),
                },
                assigned_by: actor.clone(),
                assigned_at: "2026-10-01T00:00:00Z".into(),
            },
            None,
            "retained-assign-event",
            "retained-assign",
            false,
            &source,
        )
        .unwrap();
    let answer = ticket::TicketAssignmentAnswer {
        assignment_id: retained.assignment_id.clone(),
        expected_last_event_id: "retained-assign-event".into(),
        operation_key: "retained-answer".into(),
        body: "Original ongoing input".into(),
    };
    let original_source = json!({"kind":"assignment_answer","source":source,"actor":actor});
    let answer_receipt = json!({"assignment_id":retained.assignment_id,"input_event_id":"ticket-event:1","event_index":1});
    api.config_store.with_conn(|conn| {
        conn.execute("INSERT INTO typed_ticket_events(workspace_id,ticket_id,event_index,event_ref,kind,body,author,at) VALUES(?1,?2,1,?2||':1','comment',?3,?4,'2026-10-01T00:00:01Z')", rusqlite::params![TEST_WORKSPACE_ID,ticket.id,answer.body,actor])?;
        conn.execute("INSERT INTO typed_ticket_assignment_comment_inputs(workspace_id,ticket_id,event_index,assignment_id,body) VALUES(?1,?2,1,?3,?4)",rusqlite::params![TEST_WORKSPACE_ID,ticket.id,retained.assignment_id,answer.body])?;
        conn.execute("INSERT INTO typed_ticket_assignment_tracking_operations(workspace_id,operation_key,ticket_id,input_json,source_context_json,result_json) VALUES(?1,?2,?3,?4,?5,?6)",rusqlite::params![TEST_WORKSPACE_ID,answer.operation_key,ticket.id,json!({"kind":"assignment_answer","answer":answer}).to_string(),original_source.to_string(),answer_receipt.to_string()])?;
        Ok(())
    }).unwrap();
    // Consume retained pending sources through the unchanged recovery path;
    // receipt replays must not redeliver their already accepted inputs.
    recover_ticket_notifications(&api);
    let original = browser_ticket_backend(&api)
        .unwrap()
        .show(ticket.id.clone().into())
        .unwrap();
    let _ = execution.take_inputs();
    for _ in 0..2 {
        let replay = response(
            &api,
            human(
                &token,
                "PUT",
                &format!("{path}/assignments/orchestrator"),
                assign.clone(),
            ),
            StatusCode::OK,
        )
        .await;
        assert_eq!(
            replay["assignment"]["assignment_id"],
            retained.assignment_id
        );
        assert_eq!(
            response(
                &api,
                human(
                    &token,
                    "POST",
                    &format!("{path}/assignment-answer"),
                    serde_json::to_value(&answer).unwrap()
                ),
                StatusCode::OK
            )
            .await,
            answer_receipt
        );
    }
    let mut fresh_assign = assign.clone();
    fresh_assign["operation_id"] = "new-assign".into();
    let mut fresh_answer = serde_json::to_value(&answer).unwrap();
    fresh_answer["operation_key"] = "new-answer".into();
    for (method, suffix, input) in [
        ("PUT", "assignments/orchestrator", fresh_assign),
        ("POST", "assignment-answer", fresh_answer),
        ("POST", "queue", Value::Null),
    ] {
        response(
            &api,
            human(&token, method, &format!("{path}/{suffix}"), input),
            StatusCode::CONFLICT,
        )
        .await;
    }
    let mut changed = serde_json::to_value(&answer).unwrap();
    changed["body"] = "Changed old input".into();
    response(
        &api,
        human(
            &token,
            "POST",
            &format!("{path}/assignment-answer"),
            changed,
        ),
        StatusCode::CONFLICT,
    )
    .await;
    assert_eq!(
        browser_ticket_backend(&api)
            .unwrap()
            .show(ticket.id.clone().into())
            .unwrap(),
        original
    );
    assert!(
        execution.take_inputs().is_empty(),
        "legacy replay must not deliver historical requests again"
    );
    // An ordinary explicit mention continues the conversation regardless of legacy handling.
    response(&api,human(&token,"POST",&format!("{path}/conversation-comments"),json!({"operation_key":"ordinary-continuation","body":"Continue here","mentions":[{"kind":"subject","subject_id":subject}],"reply_to":format!("{}:1",ticket.id)})),StatusCode::OK).await;
    assert_eq!(execution.take_inputs().len(), 1);
}
