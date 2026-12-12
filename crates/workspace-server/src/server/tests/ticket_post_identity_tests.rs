//! Router -> authority -> real temporary SQLite key projection. Authentication proof middleware
//! is outside this fixture: verified actors are injected, not live Worker or Browser sessions.
use super::*;

fn retain_key(api: &WorkspaceApi, workspace: &str, worker: RuntimeWorkerRef) -> String {
    api.store
        .upsert_worker_registry(&WorkerRegistryRecord {
            workspace_id: workspace.into(),
            worker: worker.clone(),
            display_name: "Not an authorship source".into(),
            profile: None,
            retention_state: "normal".into(),
            transcript_ref: None,
            session_ref: None,
            summary_ref: None,
            diagnostics_ref: None,
            created_at: "1".into(),
            updated_at: "1".into(),
        })
        .unwrap();
    let key = api
        .store
        .worker_resource_key(workspace, &worker)
        .unwrap()
        .unwrap();
    api.store
        .delete_worker_registry(workspace, &worker)
        .unwrap();
    assert!(
        api.store
            .get_worker_registry(workspace, &worker)
            .unwrap()
            .is_none()
    );
    key
}

#[tokio::test]
async fn ticket_post_worker_keys_connect_detail_history_single_and_edit_without_rewriting_audit() {
    let dir = tempfile::tempdir().unwrap();
    let api = test_api(dir.path()).await;
    let backend = browser_ticket_backend(&api).unwrap();
    let editor = spawn_ticket_check_source(&api, "post-key-editor");
    let editor_key = api
        .store
        .worker_resource_key(TEST_WORKSPACE_ID, &editor)
        .unwrap()
        .unwrap();
    let worker_id = "01a20e6d-0ec3-7ef3-933c-ccc80d10f03a";
    let a = RuntimeWorkerRef::new("runtime-a", worker_id);
    let b = RuntimeWorkerRef::new("runtime-b", worker_id);
    let a_key = retain_key(&api, TEST_WORKSPACE_ID, a.clone());
    let b_key = retain_key(&api, TEST_WORKSPACE_ID, b.clone());
    assert_ne!(a_key, b_key);
    // A key in another Workspace must not resolve even for the exact Runtime/Worker pair.
    api.store
        .upsert_workspace(&WorkspaceRecord {
            workspace_id: "other-workspace".into(),
            owner_account_id: "owner-account".into(),
            display_name: "Other".into(),
            state: "active".into(),
            created_at: "1".into(),
            updated_at: "1".into(),
        })
        .await
        .unwrap();
    let foreign = RuntimeWorkerRef::new("foreign-runtime", worker_id);
    retain_key(&api, "other-workspace", foreign.clone());
    let author =
        |worker: &RuntimeWorkerRef| format!("worker:{}/{}", worker.runtime_id, worker.worker_id);
    let mut input = ticket::NewTicket::new("Post references");
    input.body = MarkdownText::new("Requirements");
    input.author = Some(author(&a));
    let reference = backend.create(input).unwrap();
    let identities = [
        author(&b),
        author(&foreign),
        "worker:unknown-runtime/missing".into(),
        "workspace-user:[\"account\",\"user\"]".into(),
        author(&editor),
    ];
    for identity in &identities {
        let mut event = NewTicketEvent::new(TicketEventKind::Comment, "Discussion");
        event.author = Some(identity.clone());
        backend
            .add_event(reference.id.clone().into(), event)
            .unwrap();
    }
    let original = backend.show(reference.id.clone().into()).unwrap();
    let app = build_inner_router(api.clone()).layer(Extension(test_browser_request_actor()));
    let base = format!("/api/w/{TEST_WORKSPACE_ID}/tickets/{}", reference.id);
    let detail: TicketDetail =
        serde_json::from_value(request_json(app.clone(), "GET", &base, None, StatusCode::OK).await)
            .unwrap();
    assert_eq!(
        detail.initial_post.author.as_deref(),
        Some(author(&a).as_str())
    );
    assert_eq!(
        detail.initial_post.author_worker_key.as_deref(),
        Some(a_key.as_str())
    );
    assert_eq!(
        detail.events[0].author_worker_key.as_deref(),
        Some(b_key.as_str())
    );
    assert!(
        detail.events[1..4]
            .iter()
            .all(|event| event.author_worker_key.is_none())
    );
    assert_eq!(
        detail.events[3].author.as_deref(),
        Some(identities[3].as_str())
    );
    let page: TicketDetail = serde_json::from_value(
        request_json(
            app.clone(),
            "POST",
            &format!("{base}/show"),
            Some(json!({"event_limit": 1, "event_cursor": "1"})),
            StatusCode::OK,
        )
        .await,
    )
    .unwrap();
    assert_eq!(page.events.len(), 1);
    assert_eq!(page.events[0], detail.events[0]);
    assert_eq!(page.initial_post, detail.initial_post);
    println!(
        "T945_POST_CONTRACT={}",
        json!({"shape": "detail", "value": detail})
    );
    println!(
        "T945_POST_CONTRACT={}",
        json!({"shape": "history", "value": page})
    );
    let worker_app = build_inner_router(api.clone()).layer(Extension(
        crate::worker_source::VerifiedRuntimeRequestSource {
            authentication_binding_id: "fixture-binding".into(),
            token_id_hash: None,
            runtime_id: editor.runtime_id.clone(),
            worker_id: Some(editor.worker_id.clone()),
        },
    ));
    for (index, expected_key) in [
        (0, Some(&a_key)),
        (1, Some(&b_key)),
        (2, None),
        (3, None),
        (4, None),
        (5, Some(&editor_key)),
    ] {
        let uri = format!("{base}/posts/{}", original.events[index].event_ref);
        let post: server_api::TicketEventDetail = serde_json::from_value(
            request_json(app.clone(), "GET", &uri, None, StatusCode::OK).await,
        )
        .unwrap();
        assert_eq!(post.author, original.events[index].author);
        assert_eq!(post.author_worker_key.as_ref(), expected_key);
        println!(
            "T945_POST_CONTRACT={}",
            json!({"shape": "single", "value": post})
        );
        if index != 0 && post.author.as_deref() != Some(author(&editor).as_str()) {
            request_json(
                worker_app.clone(),
                "PATCH",
                &uri,
                Some(json!({"expected_body_digest": post.body_digest, "body": "Updated"})),
                StatusCode::FORBIDDEN,
            )
            .await;
            let persisted = backend.show(reference.id.clone().into()).unwrap();
            assert_eq!(persisted.events[index], original.events[index]);
            continue;
        }
        let edited: TicketDetail = serde_json::from_value(
            request_json(
                worker_app.clone(),
                "PATCH",
                &uri,
                Some(json!({"expected_body_digest": post.body_digest, "body": "Updated"})),
                StatusCode::OK,
            )
            .await,
        )
        .unwrap();
        let projected = if index == 0 {
            &edited.initial_post
        } else {
            &edited.events[index - 1]
        };
        assert_eq!(projected.author, original.events[index].author);
        assert_eq!(projected.author_worker_key.as_ref(), expected_key);
        assert_eq!(
            projected.edited_by.as_deref(),
            Some(author(&editor).as_str())
        );
        assert_eq!(projected.edited_by_worker_key.as_ref(), Some(&editor_key));
        let reread: server_api::TicketEventDetail = serde_json::from_value(
            request_json(app.clone(), "GET", &uri, None, StatusCode::OK).await,
        )
        .unwrap();
        assert_eq!(reread.author_worker_key, projected.author_worker_key);
        assert_eq!(reread.edited_by_worker_key, projected.edited_by_worker_key);
        println!(
            "T945_POST_CONTRACT={}",
            json!({"shape": "edit", "value": edited})
        );
        let persisted = backend.show(reference.id.clone().into()).unwrap();
        assert_eq!(
            persisted.events[index].author,
            original.events[index].author
        );
        assert_eq!(
            persisted.events[index].edited_by.as_deref(),
            Some(author(&editor).as_str())
        );
    }
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        api.host_executors.host().unwrap().drain().await.unwrap();
        api.host_executors.cleanup().unwrap().drain().await.unwrap();
        api.worker_projection.shutdown_async().await;
        api.store.db_executor().drain().await.unwrap();
    })
    .await
    .expect("post key fixture must drain accepted work");
}
