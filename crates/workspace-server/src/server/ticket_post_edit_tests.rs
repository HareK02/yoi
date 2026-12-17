// Generated browser/native HTTP routes with real admission, SQLite and post projection.
// Only Runtime model execution is replaced by the existing isolated shared fixture.
use super::*;

fn post_route(id: &str, event_ref: &str) -> String {
    format!("/api/w/{TEST_WORKSPACE_ID}/tickets/{id}/posts/{event_ref}")
}

async fn assert_human_eligibility(
    api: &WorkspaceApi,
    token: &str,
    id: &str,
    event_ref: &str,
    expected: bool,
) {
    let base = format!("/api/w/{TEST_WORKSPACE_ID}/tickets/{id}");
    let full = response(
        api,
        human(token, "GET", &post_route(id, event_ref), Value::Null),
        StatusCode::OK,
    )
    .await;
    assert_eq!(full["editable"], expected, "full post eligibility");
    for (method, path, input) in [
        ("GET", base.clone(), Value::Null),
        ("POST", format!("{base}/show"), json!({"event_limit":1})),
    ] {
        let detail = response(api, human(token, method, &path, input), StatusCode::OK).await;
        let post = detail["events"]
            .as_array()
            .unwrap()
            .iter()
            .find(|post| post["event_ref"] == event_ref)
            .unwrap();
        assert_eq!(post["editable"], expected, "detail/history eligibility");
        assert_eq!(
            detail["initial_post"]["editable"], true,
            "requirement authoring is separate from discussion ownership"
        );
    }
}

#[tokio::test]
async fn users_edit_only_their_own_comments_on_browser_and_native_routes() {
    let dir = tempfile::tempdir().unwrap();
    init_clean_git_workspace(dir.path());
    let (api, _) = subject_test_api_with_recording_backend(dir.path()).await;
    let owner = seed_test_owner_api_token(&api, "post-owner");
    let other = seed_test_api_token(api.store.as_ref(), "post-other");
    seed_test_workspace_member(&api, "post-other").await;
    let backend = browser_ticket_backend(&api).unwrap();
    let id = backend
        .create(ticket::NewTicket::new("User comment ownership"))
        .unwrap()
        .id;
    let base = format!("/api/w/{TEST_WORKSPACE_ID}/tickets/{id}");
    let input = json!({"operation_key":"own-comment", "body":"Original submitted text", "mentions":[], "reply_to":null});
    let receipt = response(
        &api,
        human(
            &owner,
            "POST",
            &format!("{base}/conversation-comments"),
            input.clone(),
        ),
        StatusCode::OK,
    )
    .await;
    let event_ref = receipt["event_ref"].as_str().unwrap();
    assert_human_eligibility(&api, &owner, &id, event_ref, true).await;
    assert_human_eligibility(&api, &other, &id, event_ref, false).await;
    let before = backend.show(id.clone().into()).unwrap();
    let post = before.events.last().unwrap();
    // Both transports must reject another user even with the exact preimage or a
    // forged editor. A no-op is not an ownership bypass either.
    response(&api, human(&other, "PATCH", &post_route(&id, event_ref), json!({
        "expected_body_digest":crate::authority::ticket_post_body_digest(post.body.as_str()), "body":post.body.as_str(),
    })), StatusCode::FORBIDDEN).await;
    response(&api, human(&other, "PATCH", &format!("{base}/posts"), json!({
        "event_ref":event_ref, "expected_body":post.body.as_str(), "body":"Forbidden native edit", "author":post.author,
    })), StatusCode::FORBIDDEN).await;
    assert_eq!(backend.show(id.clone().into()).unwrap(), before);
    let edited = response(&api, human(&owner, "PATCH", &post_route(&id, event_ref), json!({
        "expected_body_digest":crate::authority::ticket_post_body_digest(post.body.as_str()), "body":"Own browser edit",
    })), StatusCode::OK).await;
    assert_eq!(
        edited["events"].as_array().unwrap().last().unwrap()["editable"],
        true
    );
    response(&api, human(&owner, "PATCH", &format!("{base}/posts"), json!({
        "event_ref":event_ref, "expected_body":"Own browser edit", "body":"Own native edit", "author":"forged-identity-is-not-used",
    })), StatusCode::OK).await;
    let current = backend.show(id.clone().into()).unwrap();
    let current_post = current.events.last().unwrap();
    assert_eq!(current_post.author, post.author);
    assert_eq!(current_post.at, post.at);
    assert_eq!(current_post.attributes, post.attributes);
    assert_eq!(current_post.references, post.references);
    assert_eq!(current_post.edited_by, post.author);
    assert_eq!(current_post.body.as_str(), "Own native edit");
    assert_eq!(
        ticket::ticket_content_digest(&current),
        ticket::ticket_content_digest(&before)
    );
    response(&api, human(&owner, "PATCH", &format!("{base}/posts"), json!({
        "event_ref":event_ref, "expected_body":post.body.as_str(), "body":"Stale edit", "author":"ignored",
    })), StatusCode::CONFLICT).await;
    assert_eq!(backend.show(id.clone().into()).unwrap(), current);
    let replay = response(
        &api,
        human(
            &owner,
            "POST",
            &format!("{base}/conversation-comments"),
            input,
        ),
        StatusCode::OK,
    )
    .await;
    assert_eq!(
        replay, receipt,
        "editing never changes immutable send input/receipt"
    );
    assert_eq!(backend.show(id.clone().into()).unwrap(), current);
    // Initial requirements authored elsewhere retain separate content permissions.
    let initial = &current.events[0];
    response(&api, human(&other, "PATCH", &format!("{base}/posts"), json!({
        "event_ref":initial.event_ref, "expected_body":initial.body.as_str(), "body":"Updated requirements", "author":"ignored",
    })), StatusCode::OK).await;
    let requirements = backend.show(id.clone().into()).unwrap();
    assert_eq!(requirements.document.body.as_str(), "Updated requirements");
    assert_eq!(requirements.events[0].author, initial.author);
    assert_eq!(requirements.events[0].at, initial.at);
    response(
        &api,
        human(
            &other,
            "PATCH",
            &base,
            json!({"title":"Independently renamed requirements"}),
        ),
        StatusCode::OK,
    )
    .await;
    assert_eq!(
        backend.show(id.clone().into()).unwrap().meta.title,
        "Independently renamed requirements"
    );

    // The ordinary/native comment path retains its authenticated account+User
    // identity as well; a supplied display-name author cannot claim a post.
    let mut ordinary =
        ticket::NewTicketEvent::new(TicketEventKind::Comment, "Ordinary User comment");
    ordinary.author = Some("ignored forged author".into());
    response(
        &api,
        human(
            &owner,
            "POST",
            &format!("{base}/thread-events"),
            serde_json::to_value(ordinary).unwrap(),
        ),
        StatusCode::NO_CONTENT,
    )
    .await;
    let current = backend.show(id.clone().into()).unwrap();
    let ordinary = current.events.last().unwrap();
    assert!(
        ordinary
            .author
            .as_deref()
            .unwrap()
            .starts_with("workspace-user:")
    );
    assert_human_eligibility(&api, &owner, &id, &ordinary.event_ref, true).await;
    assert_human_eligibility(&api, &other, &id, &ordinary.event_ref, false).await;
    response(&api, human(&owner, "PATCH", &post_route(&id, &ordinary.event_ref), json!({
        "expected_body_digest":crate::authority::ticket_post_body_digest(ordinary.body.as_str()), "body":"Own ordinary comment edit",
    })), StatusCode::OK).await;
    let after = backend.show(id.into()).unwrap();
    let after = after.events.last().unwrap();
    assert_eq!(after.author, ordinary.author);
    assert_eq!(after.edited_by, ordinary.author);
    assert_eq!(after.at, ordinary.at);
}

#[tokio::test]
async fn authenticated_subject_and_worker_identity_not_user_or_other_subject_controls_edit() {
    let dir = tempfile::tempdir().unwrap();
    init_clean_git_workspace(dir.path());
    let (mut api, _) = subject_test_api_with_recording_backend(dir.path()).await;
    configure_runtime_request_auth(
        &mut api,
        &EMBEDDED_RUNTIME_REQUEST_IDENTITY,
        EMBEDDED_WORKER_RUNTIME_ID,
    );
    let (subject, worker) = participant(&api, "post-writer").await;
    let (other_subject, other_worker) = participant(&api, "post-other-subject").await;
    for subject in [&subject, &other_subject] {
        extend_test_subject_operations(
            &api,
            subject,
            &["ticket.edit_post", "ticket.relation.read"],
        );
    }
    let token = seed_test_owner_api_token(&api, "worker-post-viewer");
    let backend = browser_ticket_backend(&api).unwrap();
    let id = backend
        .create(ticket::NewTicket::new("Subject and Worker ownership"))
        .unwrap()
        .id;
    let base = format!("/api/w/{TEST_WORKSPACE_ID}/tickets/{id}");
    let input = json!({"operation_key":"subject-own-comment", "body":"Subject original", "mentions":[], "reply_to":null});
    let receipt = response(
        &api,
        runtime_source_request(
            &EMBEDDED_RUNTIME_REQUEST_IDENTITY,
            Some(&worker.worker_id),
            "POST",
            &format!("{base}/conversation-comments"),
            serde_json::to_vec(&input).unwrap(),
        ),
        StatusCode::OK,
    )
    .await;
    let event_ref = receipt["event_ref"].as_str().unwrap();
    assert_human_eligibility(&api, &token, &id, event_ref, false).await;
    let before = backend.show(id.clone().into()).unwrap();
    let post = before.events.last().unwrap();
    for (source, eligible) in [(&worker, true), (&other_worker, false)] {
        let full = response(
            &api,
            runtime_source_request(
                &EMBEDDED_RUNTIME_REQUEST_IDENTITY,
                Some(&source.worker_id),
                "GET",
                &post_route(&id, event_ref),
                vec![],
            ),
            StatusCode::OK,
        )
        .await;
        assert_eq!(full["editable"], eligible);
    }
    let native = json!({"event_ref":event_ref, "expected_body":post.body.as_str(), "body":"Edited Subject body", "author":post.author});
    for source in [None, Some(&other_worker)] {
        let request = match source {
            None => human(&token, "PATCH", &format!("{base}/posts"), native.clone()),
            Some(source) => runtime_source_request(
                &EMBEDDED_RUNTIME_REQUEST_IDENTITY,
                Some(&source.worker_id),
                "PATCH",
                &format!("{base}/posts"),
                serde_json::to_vec(&native).unwrap(),
            ),
        };
        response(&api, request, StatusCode::FORBIDDEN).await;
        assert_eq!(backend.show(id.clone().into()).unwrap(), before);
    }
    response(
        &api,
        runtime_source_request(
            &EMBEDDED_RUNTIME_REQUEST_IDENTITY,
            Some(&worker.worker_id),
            "PATCH",
            &format!("{base}/posts"),
            serde_json::to_vec(&native).unwrap(),
        ),
        StatusCode::OK,
    )
    .await;
    let edited = backend.show(id.clone().into()).unwrap();
    let edited_post = edited.events.last().unwrap();
    assert_eq!(edited_post.author, post.author);
    assert_eq!(edited_post.at, post.at);
    assert_eq!(edited_post.attributes, post.attributes);
    assert_eq!(
        edited_post.edited_by.as_deref(),
        Some(format!("subject:{subject}").as_str())
    );
    // Legacy authenticated Worker posts remain owned by that exact Worker, not a
    // similarly named User, another Subject, or the Workspace owner.
    let mut legacy = ticket::NewTicketEvent::new(TicketEventKind::Comment, "Legacy Worker text");
    legacy.author = Some(format!("worker:{}/{}", worker.runtime_id, worker.worker_id));
    backend.add_event(id.clone().into(), legacy).unwrap();
    let current = backend.show(id.clone().into()).unwrap();
    let legacy = current.events.last().unwrap();
    assert_human_eligibility(&api, &token, &id, &legacy.event_ref, false).await;
    let edit = json!({"expected_body_digest":crate::authority::ticket_post_body_digest(legacy.body.as_str()),"body":"Worker's own edit"});
    response(
        &api,
        human(
            &token,
            "PATCH",
            &post_route(&id, &legacy.event_ref),
            edit.clone(),
        ),
        StatusCode::FORBIDDEN,
    )
    .await;
    response(
        &api,
        runtime_source_request(
            &EMBEDDED_RUNTIME_REQUEST_IDENTITY,
            Some(&worker.worker_id),
            "PATCH",
            &post_route(&id, &legacy.event_ref),
            serde_json::to_vec(&edit).unwrap(),
        ),
        StatusCode::OK,
    )
    .await;
    let after = backend.show(id.into()).unwrap();
    let after = after.events.last().unwrap();
    assert_eq!(after.author, legacy.author);
    assert_eq!(after.at, legacy.at);
    assert_eq!(after.edited_by, legacy.author);
}

fn assert_post_edit_diagnostic(response: &Value, code: &str, explanation: &str) {
    let diagnostics = response["diagnostics"].as_array().unwrap();
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(diagnostics[0]["code"], code);
    assert_eq!(diagnostics[0]["severity"], "error");
    assert_eq!(diagnostics[0]["message"], explanation);
    let message = response["message"].as_str().unwrap();
    assert!(message.ends_with(explanation), "{message}");
    assert!(!message.contains("Reference:"));
}

const PREIMAGE_MESSAGE: &str =
    "Could not read the Ticket before editing; this edit was not attempted.";
const PROJECTION_MESSAGE: &str = "Edit transaction succeeded but Ticket detail is unavailable. Read the same post with current access; do not edit again to verify. Later edits may obscure this result.";

#[tokio::test]
async fn browser_edit_distinguishes_required_read_failure_from_missing_post_and_failed_projection()
{
    let dir = tempfile::tempdir().unwrap();
    init_clean_git_workspace(dir.path());
    let (mut api, _) = subject_test_api_with_recording_backend(dir.path()).await;
    let owner = seed_test_owner_api_token(&api, "edit-read");
    let backend = browser_ticket_backend(&api).unwrap();
    let id = backend
        .create(ticket::NewTicket::new("Read boundary"))
        .unwrap()
        .id;
    let before = backend.show(id.clone().into()).unwrap();
    let post = &before.events[0];
    let path = post_route(&id, &post.event_ref);
    let edit = |body: &str| {
        json!({
            "expected_body_digest":crate::authority::ticket_post_body_digest(post.body.as_str()),
            "body":body,
        })
    };
    let missing = post_route(&id, &format!("{id}:999"));
    let outsider = seed_test_api_token(api.store.as_ref(), "edit-outsider");
    for route in [&path, &missing] {
        for method in ["PATCH", "GET"] {
            let denied = response(
                &api,
                human(&outsider, method, route, edit("denied")),
                StatusCode::FORBIDDEN,
            )
            .await;
            assert_eq!(denied["message"], "Workspace membership required");
            assert!(!denied.to_string().contains(&id));
        }
    }
    let native = format!("/api/w/{TEST_WORKSPACE_ID}/tickets/{id}/posts");
    let missing_post = json!({"event_ref":format!("{id}:999"), "expected_body":"", "body":"absent", "author":"ignored"});
    let absent_native = response(
        &api,
        human(&owner, "PATCH", &native, missing_post),
        StatusCode::NOT_FOUND,
    )
    .await;
    assert_eq!(absent_native["diagnostics"][0]["code"], "ticket_not_found");
    let absent = response(
        &api,
        human(&owner, "PATCH", &missing, edit("absent")),
        StatusCode::NOT_FOUND,
    )
    .await;
    assert_eq!(absent["diagnostics"][0]["code"], "ticket_not_found");
    response(
        &api,
        human(&owner, "PATCH", &path, edit(post.body.as_str())),
        StatusCode::OK,
    )
    .await;
    assert_eq!(backend.show(id.clone().into()).unwrap(), before);

    // Fail the real SQLite show only after browser admission, digest and backend open.
    api.ticket_edit_before_read = Some(|api| {
        rusqlite::Connection::open(&api.config.database_path)
            .unwrap()
            .execute_batch("ALTER TABLE typed_ticket_labels RENAME TO hidden_labels")
            .unwrap();
    });
    let failed = response(
        &api,
        human(&owner, "PATCH", &path, edit("not written")),
        StatusCode::INTERNAL_SERVER_ERROR,
    )
    .await;
    assert_post_edit_diagnostic(
        &failed,
        "ticket_post_preimage_unavailable",
        PREIMAGE_MESSAGE,
    );
    assert!(!failed.to_string().contains("typed_ticket_labels"));
    assert!(!failed.to_string().contains(&id));
    let db = rusqlite::Connection::open(&api.config.database_path).unwrap();
    db.execute_batch("ALTER TABLE hidden_labels RENAME TO typed_ticket_labels")
        .unwrap();
    api.ticket_edit_before_read = None;
    assert_eq!(backend.show(id.clone().into()).unwrap(), before);

    // Only the subsequent detail projection needs migration metadata.
    db.execute_batch("ALTER TABLE ticket_objective_origins RENAME TO hidden_origins")
        .unwrap();
    let projected = response(
        &api,
        human(&owner, "PATCH", &path, edit("saved")),
        StatusCode::INTERNAL_SERVER_ERROR,
    )
    .await;
    assert_post_edit_diagnostic(
        &projected,
        "ticket_post_projection_unavailable",
        PROJECTION_MESSAGE,
    );
    assert!(!projected.to_string().contains("ticket_objective_origins"));
    let current = response(
        &api,
        human(&owner, "GET", &path, Value::Null),
        StatusCode::OK,
    )
    .await;
    assert_eq!(current["event_ref"], post.event_ref);
    assert_eq!(current["body"], "saved");
    assert_eq!(current["body_truncated"], false);
}

#[tokio::test]
async fn signed_edit_distinguishes_editor_denial_from_denied_projection_after_commit() {
    let dir = tempfile::tempdir().unwrap();
    init_clean_git_workspace(dir.path());
    let (mut api, _) = subject_test_api_with_recording_backend(dir.path()).await;
    configure_runtime_request_auth(
        &mut api,
        &EMBEDDED_RUNTIME_REQUEST_IDENTITY,
        EMBEDDED_WORKER_RUNTIME_ID,
    );
    let (subject, writer) = participant(&api, "projection-writer").await;
    // Allow the post itself, not the independent relation read required by detail.
    set_test_subject_policy_as_owner(
        &api,
        &subject,
        test_operation_assignment(&api, &["ticket.read", "ticket.edit_post"]),
        Default::default(),
    );
    let backend = browser_ticket_backend(&api).unwrap();
    let id = backend
        .create(ticket::NewTicket::new("Private detail"))
        .unwrap()
        .id;
    let mut event = ticket::NewTicketEvent::new(TicketEventKind::Comment, "Original text");
    event.author = Some(format!("worker:{}/{}", writer.runtime_id, writer.worker_id));
    backend.add_event(id.clone().into(), event).unwrap();
    let ticket = backend.show(id.clone().into()).unwrap();
    let post = ticket.events.last().unwrap();
    let path = post_route(&id, &post.event_ref);
    let signed = |worker: &RuntimeWorkerRef, method: &str, body: Vec<u8>| {
        runtime_source_request(
            &EMBEDDED_RUNTIME_REQUEST_IDENTITY,
            Some(&worker.worker_id),
            method,
            &path,
            body,
        )
    };
    let patch = |worker: &RuntimeWorkerRef, body: &str| {
        signed(worker, "PATCH", serde_json::to_vec(&json!({
        "expected_body_digest": crate::authority::ticket_post_body_digest(post.body.as_str()), "body": body,
    })).unwrap())
    };
    let (other_subject, other) = participant(&api, "projection-other").await;
    extend_test_subject_operations(&api, &other_subject, &["ticket.edit_post"]);
    let denied = response(&api, patch(&other, "not allowed"), StatusCode::FORBIDDEN).await;
    assert!(
        !denied
            .to_string()
            .contains("ticket_post_projection_unavailable")
    );
    let before = response(&api, signed(&writer, "GET", vec![]), StatusCode::OK).await;
    assert_eq!(before["body"], "Original text");
    let projected = response(
        &api,
        patch(&writer, "Saved privately"),
        StatusCode::FORBIDDEN,
    )
    .await;
    let current = response(&api, signed(&writer, "GET", vec![]), StatusCode::OK).await;
    assert_eq!(current["event_ref"], post.event_ref);
    assert_eq!(current["body"], "Saved privately");
    assert_eq!(current["body_truncated"], false);
    assert_post_edit_diagnostic(
        &projected,
        "ticket_post_projection_unavailable",
        PROJECTION_MESSAGE,
    );
    for private in [
        id.as_str(),
        "Private detail",
        "Saved privately",
        "parent_link",
        "ticket.relation.read",
    ] {
        assert!(!projected.to_string().contains(private));
    }
}

#[tokio::test]
async fn native_edit_discloses_ticket_specific_read_failures_only_with_current_access() {
    let dir = tempfile::tempdir().unwrap();
    init_clean_git_workspace(dir.path());
    let (mut api, _) = subject_test_api_with_recording_backend(dir.path()).await;
    configure_runtime_request_auth(
        &mut api,
        &EMBEDDED_RUNTIME_REQUEST_IDENTITY,
        EMBEDDED_WORKER_RUNTIME_ID,
    );
    let (subject, worker) = participant(&api, "no-ticket-permissions").await;
    set_test_subject_policy_as_owner(&api, &subject, Default::default(), Default::default());
    let backend = browser_ticket_backend(&api).unwrap();
    let id = backend
        .create(ticket::NewTicket::new("Restricted"))
        .unwrap()
        .id;
    let before = backend.show(id.clone().into()).unwrap();
    let post = &before.events[0];
    let request = |reference: &str, event_ref: &str| {
        let edit = json!({"event_ref":event_ref, "expected_body":post.body.as_str(), "body":"change", "author":"ignored"});
        runtime_source_request(
            &EMBEDDED_RUNTIME_REQUEST_IDENTITY,
            Some(&worker.worker_id),
            "PATCH",
            &format!("/api/w/{TEST_WORKSPACE_ID}/tickets/{reference}/posts"),
            serde_json::to_vec(&edit).unwrap(),
        )
    };
    let missing_ticket = response(
        &api,
        request("T-999999", "unknown-post"),
        StatusCode::NOT_FOUND,
    )
    .await;
    let missing_post = response(&api, request(&id, "unknown-post"), StatusCode::NOT_FOUND).await;
    assert_eq!(missing_post["diagnostics"][0]["code"], "ticket_not_found");
    assert_eq!(missing_ticket, missing_post);

    // Break decoding for just this Ticket while leaving identity and grants readable.
    let db = rusqlite::Connection::open(&api.config.database_path).unwrap();
    db.execute("INSERT INTO typed_ticket_labels (workspace_id, ticket_id, ordinal, label) VALUES (?1, ?2, 0, CAST(X'FF' AS TEXT))", [TEST_WORKSPACE_ID, &id]).unwrap();
    assert!(matches!(
        backend.show(id.clone().into()),
        Err(ticket::TicketError::Sqlite(_))
    ));
    let hidden = response(&api, request(&id, "unknown-post"), StatusCode::NOT_FOUND).await;
    assert_eq!(hidden, missing_ticket);
    extend_test_subject_operations(&api, &subject, &["ticket.read", "ticket.edit_post"]);
    let failed = response(
        &api,
        request(&id, &post.event_ref),
        StatusCode::INTERNAL_SERVER_ERROR,
    )
    .await;
    assert_post_edit_diagnostic(
        &failed,
        "ticket_post_preimage_unavailable",
        PREIMAGE_MESSAGE,
    );
    db.execute(
        "DELETE FROM typed_ticket_labels WHERE workspace_id=?1 AND ticket_id=?2 AND ordinal=0",
        [TEST_WORKSPACE_ID, &id],
    )
    .unwrap();
    assert_eq!(backend.show(id.into()).unwrap(), before);
}
