//! Connected revocation/continuity coverage in the normal Server lib target.
//! The shared harness supplies real signed HTTP, Controller and SQLite/FS storage;
//! only the external model is scripted. Revocation enters through the existing
//! owning Store operation, not SQL or a fabricated authorization response. This
//! does not claim coverage of an authenticated public revocation command: none is
//! provided by the current management Service. Public consumers and normal Host
//! succession remain production paths. Isolation is owned by ConnectedBody.
use super::*;
use worker_runtime::worker_backend::RuntimeWorkerFactory;

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn subject_body_successor_preserves_explicit_directional_revocation() {
    let mut f = ConnectedBody::with_model(ManagementModel).await;
    let subject = f.subject("revocation-subject").await;
    f.mutate(&subject, "/start", absent_start("revocation-parent-start"))
        .await;
    let before = f.read(&subject).await;
    let parent = RuntimeWorkerRef::new(
        CONNECTED_RUNTIME,
        before["current"]["worker_id"].as_str().unwrap(),
    );
    let control = format!("/api/w/{TEST_WORKSPACE_ID}/worker-control/workers");
    let mut children = Vec::new();
    for operation in ["revoke-reply-child", "revoke-control-child"] {
        let request = CreateWorkspaceWorkerRequest {
            runtime_id: CONNECTED_RUNTIME.into(),
            display_name: operation.into(),
            singleton_key: None,
            profile: Some("builtin:companion".into()),
            initial_submit: vec![],
            workdir_attachments: vec![],
            feature_connections: Default::default(),
            control_operation_id: Some(operation.into()),
            authorization: server_api::launch_policy::WorkerCreationAuthorization::Assignment {
                assignment: Some(key_assignment(&["worker.messaging"])),
            },
        };
        let (status, created) = connected_worker_request(
            &f.connected.backend_url,
            &f.connected.identity,
            &parent,
            "POST",
            &control,
            &serde_json::to_value(request).unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{created}");
        let child =
            RuntimeWorkerRef::new(CONNECTED_RUNTIME, created["worker_id"].as_str().unwrap());
        let forward = f
            .connected
            .api
            .store
            .get_active_worker_control_grant(TEST_WORKSPACE_ID, &parent, &child)
            .unwrap()
            .unwrap();
        let reply = f
            .connected
            .api
            .store
            .get_active_worker_control_grant(TEST_WORKSPACE_ID, &child, &parent)
            .unwrap()
            .unwrap();
        let execution = f
            .connected
            .api
            .config_store
            .with_conn(|conn| {
                crate::launch_policy::core_grant(
                    conn,
                    TEST_WORKSPACE_ID,
                    &child.runtime_id,
                    &child.worker_id,
                )
            })
            .unwrap()
            .unwrap();
        children.push((
            child,
            forward,
            reply,
            serde_json::to_value(execution).unwrap(),
        ));
    }
    assert_eq!(f.worker_count(), 3);
    super::chat_tests::adopt_chat_defaults(&f.connected.api, &f.connected.owner).await;
    let conversation = f
        .ok(
            "POST",
            &format!("/api/w/{TEST_WORKSPACE_ID}/chat/conversations"),
            json!({"operation_id":"revocation-conversation","subject_id":subject}),
        )
        .await;
    let messages = format!(
        "/api/w/{TEST_WORKSPACE_ID}/chat/conversations/{}/messages",
        conversation["id"].as_str().unwrap()
    );
    let mut events = f.connected.runtime.subscribe_worker_observation().unwrap();
    let delivered = f
        .ok(
            "POST",
            &messages,
            json!({"operation_id":"revocation-parent-turn","text":"REVOCATION_PARENT_TURN"}),
        )
        .await;
    assert_eq!(delivered["delivery"]["state"], "accepted");
    let input = tokio::time::timeout(DEADLINE, f.inputs.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(input.contains("REVOCATION_PARENT_TURN"));
    body_idle(&mut events, &parent.worker_id).await;

    let store = open_subjektiv_store(&f.connected.api).unwrap();
    let policy = store.current_subject_policy(&subject).unwrap().unwrap();
    let stamp = now_registry_timestamp();
    let mut expected = children
        .iter()
        .map(|(_, forward, reply, _)| (forward.clone(), reply.clone()))
        .collect::<Vec<_>>();
    expected[0].1.revoked_at = Some(stamp.clone());
    expected[1].0.revoked_at = Some(stamp.clone());
    for grant in [&expected[0].1, &expected[1].0] {
        assert!(
            f.connected
                .api
                .store
                .revoke_worker_control_grant(TEST_WORKSPACE_ID, &grant.grant_id, &stamp,)
                .unwrap()
        );
        assert!(
            !f.connected
                .api
                .store
                .revoke_worker_control_grant(TEST_WORKSPACE_ID, &grant.grant_id, &stamp,)
                .unwrap(),
            "exact repeat must not change revocation or create a grant"
        );
    }
    assert_eq!(
        store.current_subject_policy(&subject).unwrap().unwrap(),
        policy
    );
    eprintln!(
        "MANAGEMENT_REVOCATION_FACTS canonical Store revoked A.reply and B.control; policy unchanged; exact repeats no-op"
    );

    let released = f
        .ok(
            "POST",
            &format!("/api/w/{TEST_WORKSPACE_ID}/subjektiv/journal/release"),
            json!({"worker":parent,"operation_id":"revocation-parent-release"}),
        )
        .await;
    assert_eq!(released["state"], "disconnected");
    assert!(
        store
            .journal_worker_was_released(&subject, &parent.runtime_id, &parent.worker_id)
            .unwrap()
    );
    assert!(f.read(&subject).await["current"].is_null());
    let start = absent_start("revocation-successor-start");
    assert_eq!(
        f.mutate(&subject, "/start", start.clone()).await["disposition"],
        "accepted"
    );
    let current = f.read(&subject).await;
    let successor = RuntimeWorkerRef::new(
        CONNECTED_RUNTIME,
        current["current"]["worker_id"].as_str().unwrap(),
    );
    assert_ne!(successor, parent);
    assert_ne!(current["current"], before["current"]);
    assert_eq!(
        f.mutate(&subject, "/start", start).await["disposition"],
        "accepted"
    );
    assert_eq!(
        f.worker_count(),
        4,
        "replay does not recreate either child or the successor"
    );

    let (a, _, _, _) = &children[0];
    let (b, _, _, _) = &children[1];
    let a_path = format!("{control}/{}/{}", a.runtime_id, a.worker_id);
    let b_path = format!("{control}/{}/{}", b.runtime_id, b.worker_id);
    let successor_input = format!(
        "{control}/{}/{}/input",
        successor.runtime_id, successor.worker_id
    );
    let (status, listed) = connected_worker_request(
        &f.connected.backend_url,
        &f.connected.identity,
        &successor,
        "GET",
        &control,
        &Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    let ids = listed["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["subject"]["worker_id"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert!(ids.contains(&a.worker_id.as_str()));
    assert!(!ids.contains(&b.worker_id.as_str()));
    let (status, old) = connected_worker_request(
        &f.connected.backend_url,
        &f.connected.identity,
        &parent,
        "GET",
        &control,
        &Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{old}");

    for (operation, method, path, input) in [
        ("details", "GET", b_path.clone(), Value::Null),
        (
            "input",
            "POST",
            format!("{b_path}/input"),
            json!({"content":"DENIED_REVOKED_CONTROL"}),
        ),
        (
            "stop",
            "POST",
            format!("{b_path}/stop"),
            json!({"reason":"denied revoked control"}),
        ),
        (
            "session",
            "POST",
            format!("/api/w/{TEST_WORKSPACE_ID}/worker-observation/session"),
            json!({"kind":"runtime_worker","runtime_id":b.runtime_id,"worker_id":b.worker_id}),
        ),
    ] {
        let (status, _) = connected_worker_request(
            &f.connected.backend_url,
            &f.connected.identity,
            &successor,
            method,
            &path,
            &input,
        )
        .await;
        eprintln!(
            "MANAGEMENT_REVOCATION_FACTS B.control {operation}={}",
            status.as_u16()
        );
        assert!(
            matches!(status, StatusCode::NOT_FOUND | StatusCode::FORBIDDEN),
            "revoked {operation}: {status}"
        );
    }
    let mut events = f.connected.runtime.subscribe_worker_observation().unwrap();
    let (status, accepted) = connected_worker_request(
        &f.connected.backend_url,
        &f.connected.identity,
        &successor,
        "POST",
        &format!("{a_path}/input"),
        &json!({"content":"UNREVOKED_SIBLING_CONTROL"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{accepted}");
    assert_eq!(accepted["state"], "accepted");
    let input = tokio::time::timeout(DEADLINE, f.inputs.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(input.contains("UNREVOKED_SIBLING_CONTROL"));
    body_idle(&mut events, &a.worker_id).await;
    let (status, capture) = connected_worker_request(
        &f.connected.backend_url,
        &f.connected.identity,
        &successor,
        "POST",
        &format!("/api/w/{TEST_WORKSPACE_ID}/worker-observation/session"),
        &json!({"kind":"runtime_worker","runtime_id":a.runtime_id,"worker_id":a.worker_id}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{capture}");
    assert!(capture.to_string().contains("UNREVOKED_SIBLING_CONTROL"));

    for (child, marker, expected_status) in [
        (a, "DENIED_REVOKED_REPLY", StatusCode::NOT_FOUND),
        (b, "UNREVOKED_SIBLING_REPLY", StatusCode::OK),
    ] {
        let (status, result) = connected_worker_request(
            &f.connected.backend_url,
            &f.connected.identity,
            child,
            "POST",
            &successor_input,
            &json!({"kind":"notify","content":marker,"submission_request_id":marker}),
        )
        .await;
        assert_eq!(
            status, expected_status,
            "directional reply {marker}: {result}"
        );
        if status == StatusCode::OK {
            assert_eq!(result["disposition"], "accepted");
        }
    }
    let (status, _) = connected_worker_request(&f.connected.backend_url, &f.connected.identity,
        b, "POST", &format!("{control}/{}/{}/input", parent.runtime_id, parent.worker_id),
        &json!({"kind":"notify","content":"DENIED_FIXED_OLD_TARGET","submission_request_id":"revocation-fixed-target"})).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "fixed old recipient is not redirected"
    );
    let stale = f.read(&subject).await;
    let mut events = f.connected.runtime.subscribe_worker_observation().unwrap();
    let delivered = f
        .ok(
            "POST",
            &messages,
            json!({"operation_id":"revocation-successor-turn","text":"REVOCATION_SUCCESSOR_TURN"}),
        )
        .await;
    assert_eq!(delivered["delivery"]["state"], "accepted");
    let input = tokio::time::timeout(DEADLINE, f.inputs.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(input.contains("UNREVOKED_SIBLING_REPLY"));
    assert!(!input.contains("DENIED_REVOKED_REPLY"));
    assert!(!input.contains("DENIED_FIXED_OLD_TARGET"));
    body_idle(&mut events, &successor.worker_id).await;

    for ((child, _, _, execution), (forward, reply)) in children.iter().zip(expected.iter()) {
        for grant in [forward, reply] {
            assert_eq!(
                f.connected
                    .api
                    .store
                    .get_worker_control_grant(TEST_WORKSPACE_ID, &grant.grant_id)
                    .unwrap()
                    .unwrap(),
                *grant,
                "issuance fields and explicit revocation are immutable across succession/replay"
            );
        }
        let after = f
            .connected
            .api
            .config_store
            .with_conn(|conn| {
                crate::launch_policy::core_grant(
                    conn,
                    TEST_WORKSPACE_ID,
                    &child.runtime_id,
                    &child.worker_id,
                )
            })
            .unwrap()
            .unwrap();
        assert_eq!(serde_json::to_value(after).unwrap(), *execution);
        let snapshot = f
            .connected
            .factory
            .retained_session_snapshot(
                &worker_runtime::identity::WorkerRef::try_from(child).unwrap(),
            )
            .unwrap();
        assert!(
            !serde_json::to_string(&snapshot.snapshot)
                .unwrap()
                .contains("DENIED_REVOKED_CONTROL")
        );
    }
    assert_eq!(
        store.current_subject_policy(&subject).unwrap().unwrap(),
        policy
    );
    assert!(stop_management_body(&f, &subject, stale).await >= 1);
    eprintln!(
        "MANAGEMENT_REVOCATION_FACTS A.control and B.reply remain usable; revoked directions/history/child execution grants preserved after genuine succession and replay"
    );
}
