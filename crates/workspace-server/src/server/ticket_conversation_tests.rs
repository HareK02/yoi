// Generated HTTP admission, real SQLite post/notification persistence and current
// Subject ownership. Only Controller/model execution is replaced by the shared
// deterministic Runtime backend; acceptance here is not a live model reply.
use super::*;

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
    extend_test_subject_operations(api, &subject.id, &["ticket.event.add", "ticket.read"]);
    let body = create_test_subject_body(api, EMBEDDED_WORKER_RUNTIME_ID, &subject.id).await;
    bootstrap_test_subject_session(api, &body);
    (subject.id, body)
}

#[tokio::test]
async fn signed_subjects_and_multiple_users_reply_on_one_ticket_without_assignment() {
    let dir = tempfile::tempdir().unwrap();
    init_clean_git_workspace(dir.path());
    let (mut api, execution) = subject_test_api_with_recording_backend(dir.path()).await;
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
    let (mut api, execution) = subject_test_api_with_recording_backend(dir.path()).await;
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
async fn retired_routes_are_absent_even_for_the_workspace_owner() {
    let dir = tempfile::tempdir().unwrap();
    let api = test_api(dir.path()).await;
    let owner = seed_test_owner_api_token(&api, "ticket-routes-owner");
    let backend = browser_ticket_backend(&api).unwrap();
    let ticket = backend
        .create(ticket::NewTicket::new("Conversation only"))
        .unwrap();
    let path = format!("/api/w/{TEST_WORKSPACE_ID}/tickets/{}", ticket.id);
    let before = response(
        &api,
        human(&owner, "GET", &path, Value::Null),
        StatusCode::OK,
    )
    .await;
    for old_field in [
        "assignments",
        "assignment_tracking",
        "assignment_diagnostics",
    ] {
        assert!(before.get(old_field).is_none(), "{old_field}");
    }
    for (method, suffix) in [
        ("GET", "assignments"),
        ("PUT", "assignments/orchestrator"),
        ("DELETE", "assignments/orchestrator"),
        ("GET", "assignment-tracking/assignments"),
        ("GET", "assignment-diagnostics"),
        ("POST", "assignment-answer"),
        ("POST", "workflow/queue"),
        ("POST", "queue"),
    ] {
        let status = build_router(api.clone())
            .oneshot(human(
                &owner,
                method,
                &format!("{path}/{suffix}"),
                json!({}),
            ))
            .await
            .unwrap()
            .status();
        // The SPA fallback accepts GET but rejects unknown write methods with 405.
        assert!(
            matches!(
                status,
                StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED
            ),
            "{method} {suffix}: {status}"
        );
    }
    let after = response(
        &api,
        human(&owner, "GET", &path, Value::Null),
        StatusCode::OK,
    )
    .await;
    assert_eq!(before, after);
}

#[tokio::test]
async fn sqlite_retained_conversation_labels_do_not_depend_on_current_recipient_membership() {
    let dir = tempfile::tempdir().unwrap();
    init_clean_git_workspace(dir.path());
    let api = test_api(dir.path()).await;
    let owner_token = seed_test_owner_api_token(&api, "label-owner");
    let member_token = seed_test_api_token(api.store.as_ref(), "label-member");
    let member_id = "account-label-member";
    seed_test_workspace_member(&api, "label-member").await;
    let ticket = browser_ticket_backend(&api)
        .unwrap()
        .create(ticket::NewTicket::new("Retained conversation labels"))
        .unwrap();
    let detail_path = format!("/api/w/{TEST_WORKSPACE_ID}/tickets/{}", ticket.id);
    let posts_path = format!("{detail_path}/conversation-comments");
    let mention = response(
        &api,
        human(
            &owner_token,
            "POST",
            &posts_path,
            json!({"operation_key":"mention-member", "body":"Mention", "mentions":[{"kind":"user", "account_id":member_id}], "reply_to":null}),
        ),
        StatusCode::OK,
    )
    .await;
    let authored = response(
        &api,
        human(
            &member_token,
            "POST",
            &posts_path,
            json!({"operation_key":"member-post", "body":"Member post", "mentions":[], "reply_to":null}),
        ),
        StatusCode::OK,
    )
    .await;

    let owner = api
        .store
        .get_workspace(api.workspace_id())
        .await
        .unwrap()
        .unwrap()
        .owner_account_id;
    let members = api
        .store
        .workspace_members_list(api.workspace_id(), &owner, &Default::default())
        .unwrap();
    let member = members
        .members
        .into_iter()
        .find(|m| m.account_id == member_id)
        .unwrap();
    api.store
        .workspace_members_remove(
            api.workspace_id(),
            &owner,
            member_id,
            &server_api::WorkspaceMemberRemoveRequest {
                operation_key: "remove-label-member".into(),
                expected_membership_key: member.membership_key.unwrap(),
            },
        )
        .unwrap();

    let detail = response(
        &api,
        human(&owner_token, "GET", &detail_path, Value::Null),
        StatusCode::OK,
    )
    .await;
    let event = |receipt: &Value| {
        detail["events"]
            .as_array()
            .unwrap()
            .iter()
            .find(|event| event["event_ref"] == receipt["event_ref"])
            .unwrap()
    };
    assert_eq!(event(&authored)["author"], member.display_name);
    let mentions: Value =
        serde_json::from_str(event(&mention)["attributes"]["mentions"].as_str().unwrap()).unwrap();
    assert_eq!(mentions[0]["account_id"], member_id);
    assert_eq!(mentions[0]["display_name"], member.display_name);
}
