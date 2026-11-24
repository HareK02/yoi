//! Connected Subject lifecycle delivery in the normal Server lib target. The
//! signed HTTP routers, Runtime/Controller, terminal Session facts and SQLite
//! routing ledger are real. Only the external model and a Runtime response-body
//! fault are substituted. Recovery uses the production callback explicitly;
//! periodic scheduling and process restart are not claimed by this suite.
use super::*;
use crate::store::WorkerLifecycleNotification;
use rusqlite::OptionalExtension;
use worker_runtime::worker_backend::RuntimeWorkerFactory;

async fn recover_lifecycle(f: &ConnectedBody) {
    let api = f.connected.api.clone();
    api.host_executors
        .host()
        .unwrap()
        .run(move || {
            worker_lifecycle_notifications::recover(&api);
            Ok::<(), crate::Error>(())
        })
        .await
        .unwrap();
}

fn lifecycle_sources(store: &SqliteWorkspaceStore) -> Vec<WorkerLifecycleNotification> {
    store.with_conn(|conn| {
        let rows = conn.prepare("SELECT facts_json FROM notification_sources WHERE workspace_id=?1 AND role='worker_lifecycle' ORDER BY sequence")?
            .query_map([TEST_WORKSPACE_ID], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows.into_iter().map(|row| serde_json::from_str(&row).unwrap()).collect())
    }).unwrap()
}

// Read-only canonical inspection: no source, delivery, request or ACK is seeded.
fn lifecycle_request(store: &SqliteWorkspaceStore, id: &str) -> Option<(String, String)> {
    store.with_conn(|conn| {
        Ok(conn.query_row("SELECT content,target_json FROM notification_requests WHERE workspace_id=?1 AND delivery_id=?2", rusqlite::params![TEST_WORKSPACE_ID,id], |r| Ok((r.get(0)?,r.get(1)?))).optional()?)
    }).unwrap()
}

async fn lifecycle_diagnostic(f: &ConnectedBody, id: &str) -> Value {
    let page = f
        .ok(
            "GET",
            &format!("/api/w/{TEST_WORKSPACE_ID}/notification-diagnostics?source_event_id={id}"),
            Value::Null,
        )
        .await;
    let rows = page["items"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{page}");
    assert_eq!(rows[0]["source_event_id"], id);
    assert_eq!(rows[0]["delivery_id"], id);
    assert_eq!(rows[0]["recipient_role"], "worker_lifecycle");
    assert_eq!(rows[0]["model_processing_confirmed"], false);
    rows[0].clone()
}

async fn lifecycle_child_turn(
    f: &mut ConnectedBody,
    parent: &RuntimeWorkerRef,
    child: &RuntimeWorkerRef,
    marker: &str,
) {
    let mut events = f.connected.runtime.subscribe_worker_observation().unwrap();
    let (status, result) = connected_worker_request(
        &f.connected.backend_url,
        &f.connected.identity,
        parent,
        "POST",
        &format!(
            "/api/w/{TEST_WORKSPACE_ID}/worker-control/workers/{}/{}/input",
            child.runtime_id, child.worker_id
        ),
        &json!({"content":marker}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["state"], "accepted");
    let input = tokio::time::timeout(DEADLINE, f.inputs.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(input.contains(marker));
    body_idle(&mut events, &child.worker_id).await;
}

async fn lifecycle_body_turn(
    f: &mut ConnectedBody,
    messages: &str,
    parent: &RuntimeWorkerRef,
    marker: &str,
) -> String {
    let mut events = f.connected.runtime.subscribe_worker_observation().unwrap();
    let result = f
        .ok(
            "POST",
            messages,
            json!({"operation_id":marker,"text":marker}),
        )
        .await;
    assert_eq!(result["delivery"]["state"], "accepted");
    let input = tokio::time::timeout(DEADLINE, f.inputs.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(input.contains(marker));
    body_idle(&mut events, &parent.worker_id).await;
    input
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn subject_successor_keeps_unknown_lifecycle_delivery_bound_to_original_recipient() {
    let lose_response = Arc::new(AtomicBool::new(true));
    let lost = lose_response.clone();
    let (attempt_tx, mut attempts) = tokio::sync::mpsc::channel(8);
    let mut f = ConnectedBody::with_model_and_runtime_layer(ManagementModel, move |router| {
        router.layer(axum::middleware::from_fn(
            move |request: axum::extract::Request, next: axum::middleware::Next| {
                let lost = lost.clone();
                let attempts = attempt_tx.clone();
                async move {
                    if !request.uri().path().ends_with("/input") {
                        return next.run(request).await;
                    }
                    let (parts, body) = request.into_parts();
                    let bytes = to_bytes(body, 2 * 1024 * 1024).await.unwrap();
                    let input: Value = serde_json::from_slice(&bytes).unwrap();
                    let notification = input["kind"] == "notify"
                        && input["content"]
                            .as_str()
                            .is_some_and(|s| s.contains("committed activity"));
                    let path = parts.uri.path().to_owned();
                    let response = next
                        .run(Request::from_parts(parts, Body::from(bytes)))
                        .await;
                    if !notification {
                        return response;
                    }
                    assert_eq!(response.status(), StatusCode::OK);
                    let (parts, body) = response.into_parts();
                    let bytes = to_bytes(body, 2 * 1024 * 1024).await.unwrap();
                    let ack: runtime_api::WorkerInputResponse =
                        serde_json::from_slice(&bytes).unwrap();
                    assert!(path.contains(&ack.ack.worker_ref.worker_id.to_string()));
                    attempts.send((path, input)).await.unwrap();
                    if lost.swap(false, Ordering::SeqCst) {
                        // The real signed handler already committed its receipt. Fail
                        // the HTTP response stream, not delivery or acknowledgement storage.
                        let broken = futures::stream::once(async {
                            Err::<axum::body::Bytes, _>(std::io::Error::new(
                                std::io::ErrorKind::ConnectionReset,
                                "injected lifecycle response loss",
                            ))
                        });
                        return Response::from_parts(parts, Body::from_stream(broken));
                    }
                    Response::from_parts(parts, Body::from(bytes))
                }
            },
        ))
    })
    .await;
    let subject = f.subject("unknown-lifecycle-subject").await;
    f.mutate(&subject, "/start", absent_start("unknown-parent-start"))
        .await;
    let current = f.read(&subject).await;
    let parent = RuntimeWorkerRef::new(
        CONNECTED_RUNTIME,
        current["current"]["worker_id"].as_str().unwrap(),
    );
    super::super::chat_tests::adopt_chat_defaults(&f.connected.api, &f.connected.owner).await;
    let conversation = f
        .ok(
            "POST",
            &format!("/api/w/{TEST_WORKSPACE_ID}/chat/conversations"),
            json!({"operation_id":"unknown-conversation","subject_id":subject}),
        )
        .await;
    let messages = format!(
        "/api/w/{TEST_WORKSPACE_ID}/chat/conversations/{}/messages",
        conversation["id"].as_str().unwrap()
    );
    lifecycle_body_turn(&mut f, &messages, &parent, "UNKNOWN_PARENT_WARMUP").await;
    let request = CreateWorkspaceWorkerRequest {
        runtime_id: CONNECTED_RUNTIME.into(),
        display_name: "Lifecycle child".into(),
        singleton_key: None,
        profile: Some("builtin:companion".into()),
        initial_submit: vec![],
        workdir_attachments: vec![],
        feature_connections: Default::default(),
        control_operation_id: Some("unknown-lifecycle-child".into()),
        authorization: server_api::launch_policy::WorkerCreationAuthorization::Assignment {
            assignment: Some(key_assignment(&["worker.messaging"])),
        },
    };
    let (status, child) = connected_worker_request(
        &f.connected.backend_url,
        &f.connected.identity,
        &parent,
        "POST",
        &format!("/api/w/{TEST_WORKSPACE_ID}/worker-control/workers"),
        &serde_json::to_value(request).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{child}");
    let child = RuntimeWorkerRef::new(CONNECTED_RUNTIME, child["worker_id"].as_str().unwrap());
    lifecycle_child_turn(&mut f, &parent, &child, "UNKNOWN_CHILD_FIRST").await;
    recover_lifecycle(&f).await;
    assert!(
        !lose_response.load(Ordering::SeqCst),
        "transport fault reached"
    );
    let sources = lifecycle_sources(&f.connected.api.config_store);
    assert_eq!(sources.len(), 1);
    let old = sources[0].clone();
    assert_eq!(old.parent, parent);
    assert_eq!(old.child, child);
    let old_request = lifecycle_request(&f.connected.api.config_store, &old.delivery_id).unwrap();
    let target: Value = serde_json::from_str(&old_request.1).unwrap();
    assert_eq!(target["worker"]["worker_id"], parent.worker_id);
    let (path, sent) = attempts.try_recv().unwrap();
    assert!(path.contains(&parent.worker_id));
    assert_eq!(sent["submission_request_id"], old.delivery_id);
    assert_eq!(sent["content"], old_request.0);
    let diagnostic = lifecycle_diagnostic(&f, &old.delivery_id).await;
    assert_eq!(diagnostic["stage"], "acceptance_unknown");
    assert_eq!(diagnostic["acceptance_outcome_unknown"], true);
    assert_eq!(diagnostic["target_worker_id"], parent.worker_id);
    assert_eq!(diagnostic["last_failure_code"], "acceptance_unknown");
    // The generated HTTP ACK omits the internal notification receipt field;
    // inspect the actual persisted Controller checkpoint, not a fixture ID set.
    let snapshot = f
        .connected
        .factory
        .retained_session_snapshot(&worker_runtime::identity::WorkerRef::try_from(&parent).unwrap())
        .unwrap();
    let committed = serde_json::to_string(&snapshot.snapshot).unwrap();
    assert!(committed.contains(&old.delivery_id));
    assert!(committed.contains(&old.event.event_id));
    // Notify acceptance is not a model turn: explicitly read it through chat.
    assert!(f.inputs.try_recv().is_err());
    let input = lifecycle_body_turn(&mut f, &messages, &parent, "UNKNOWN_PARENT_READ").await;
    assert!(input.contains(&old.event.event_id));
    let snapshot = f
        .connected
        .factory
        .retained_session_snapshot(&worker_runtime::identity::WorkerRef::try_from(&parent).unwrap())
        .unwrap();
    assert!(
        serde_json::to_string(&snapshot.snapshot)
            .unwrap()
            .contains(&old.event.event_id)
    );

    let released = f
        .ok(
            "POST",
            &format!("/api/w/{TEST_WORKSPACE_ID}/subjektiv/journal/release"),
            json!({"worker":parent,"operation_id":"unknown-parent-release"}),
        )
        .await;
    assert_eq!(released["state"], "disconnected");
    assert!(f.read(&subject).await["current"].is_null());
    recover_lifecycle(&f).await;
    assert_eq!(f.worker_count(), 2, "no implicit body or child start");
    assert!(attempts.try_recv().is_err());
    assert_eq!(
        lifecycle_request(&f.connected.api.config_store, &old.delivery_id).unwrap(),
        old_request
    );
    assert_eq!(
        lifecycle_diagnostic(&f, &old.delivery_id).await["acceptance_outcome_unknown"],
        true
    );

    let start = absent_start("unknown-successor-start");
    f.mutate(&subject, "/start", start.clone()).await;
    let current = f.read(&subject).await;
    let successor = RuntimeWorkerRef::new(
        CONNECTED_RUNTIME,
        current["current"]["worker_id"].as_str().unwrap(),
    );
    assert_ne!(parent, successor);
    f.mutate(&subject, "/start", start).await;
    assert_eq!(f.worker_count(), 3);
    // Reopen the actual database before recovery; no fabricated delivery row.
    let reopened = SqliteWorkspaceStore::open(&f.connected.api.config.database_path).unwrap();
    assert_eq!(
        serde_json::to_value(lifecycle_sources(&reopened)).unwrap(),
        serde_json::to_value(&sources).unwrap()
    );
    assert_eq!(
        lifecycle_request(&reopened, &old.delivery_id).unwrap(),
        old_request
    );
    recover_lifecycle(&f).await;
    assert!(
        attempts.try_recv().is_err(),
        "prepared old target is not redirected"
    );
    let diagnostic = lifecycle_diagnostic(&f, &old.delivery_id).await;
    assert_eq!(diagnostic["target_worker_id"], parent.worker_id);
    assert_eq!(diagnostic["acceptance_outcome_unknown"], true);
    assert_eq!(diagnostic["last_failure_code"], "preparation_failed");
    assert_ne!(diagnostic["stage"], "runtime_accepted");
    assert_eq!(
        lifecycle_request(&reopened, &old.delivery_id).unwrap(),
        old_request
    );
    assert_eq!(
        serde_json::to_value(lifecycle_sources(&reopened)).unwrap(),
        serde_json::to_value(&sources).unwrap()
    );
    eprintln!(
        "LIFECYCLE_UNKNOWN_FACTS transport receipt committed then response lost; absent body did not start; P2 cannot rebind old request; original source/delivery/target and unknown retained across DB reopen"
    );

    // A genuinely new terminal keeps original spawn provenance, but an unprepared
    // delivery may resolve the currently authorized body.
    lifecycle_child_turn(&mut f, &successor, &child, "UNKNOWN_CHILD_SECOND").await;
    recover_lifecycle(&f).await;
    let next_sources = lifecycle_sources(&reopened);
    assert_eq!(next_sources.len(), 2);
    let new = &next_sources[1];
    assert_ne!(new.delivery_id, old.delivery_id);
    assert_ne!(new.event.event_id, old.event.event_id);
    assert_eq!(new.parent, parent);
    let (path, sent) = attempts.try_recv().unwrap();
    assert!(path.contains(&successor.worker_id));
    assert_eq!(sent["submission_request_id"], new.delivery_id);
    assert!(attempts.try_recv().is_err());
    let diagnostic = lifecycle_diagnostic(&f, &new.delivery_id).await;
    assert_eq!(diagnostic["stage"], "runtime_accepted");
    assert_eq!(diagnostic["acceptance_outcome_unknown"], false);
    assert_eq!(diagnostic["target_worker_id"], successor.worker_id);
    let input = lifecycle_body_turn(&mut f, &messages, &successor, "UNKNOWN_SUCCESSOR_READ").await;
    assert!(input.contains(&new.event.event_id));
    assert!(!input.contains(&old.event.event_id));
    let snapshot = f
        .connected
        .factory
        .retained_session_snapshot(
            &worker_runtime::identity::WorkerRef::try_from(&successor).unwrap(),
        )
        .unwrap();
    let canonical = serde_json::to_string(&snapshot.snapshot).unwrap();
    assert!(canonical.contains(&new.event.event_id));
    assert!(!canonical.contains(&old.event.event_id));

    // Capture another real terminal while the body is stopped: retain pending
    // evidence without starting it. A later policy shrink must still block it.
    lifecycle_child_turn(&mut f, &successor, &child, "UNKNOWN_CHILD_THIRD").await;
    let current = f.read(&subject).await;
    stop_management_body(&f, &subject, current).await;
    recover_lifecycle(&f).await;
    let final_sources = lifecycle_sources(&reopened);
    assert_eq!(final_sources.len(), 3);
    let stopped = &final_sources[2];
    assert!(lifecycle_request(&reopened, &stopped.delivery_id).is_none());
    assert_eq!(
        lifecycle_diagnostic(&f, &stopped.delivery_id).await["last_failure_code"],
        "target_stopped"
    );
    assert!(attempts.try_recv().is_err());
    assert_eq!(f.worker_count(), 3);
    let runtime = f.connected.api.runtime.clone();
    let target = successor.clone();
    f.connected
        .api
        .host_executors
        .host()
        .unwrap()
        .run(move || {
            assert_eq!(runtime.worker(&target).unwrap().state, "stopped");
            Ok::<(), crate::Error>(())
        })
        .await
        .unwrap();
    super::super::chat_tests::replace_subject_policy(
        &f.connected.api,
        &f.connected.owner,
        &subject,
        key_assignment(&[]),
        key_assignment(&[]),
    )
    .await;
    recover_lifecycle(&f).await;
    assert_eq!(
        lifecycle_diagnostic(&f, &stopped.delivery_id).await["last_failure_code"],
        "binding_revoked"
    );
    assert!(lifecycle_request(&reopened, &stopped.delivery_id).is_none());
    assert!(attempts.try_recv().is_err());
    assert_eq!(
        lifecycle_request(&reopened, &old.delivery_id).unwrap(),
        old_request
    );
    let old_diagnostic = lifecycle_diagnostic(&f, &old.delivery_id).await;
    assert_eq!(old_diagnostic["acceptance_outcome_unknown"], true);
    assert_eq!(old_diagnostic["target_worker_id"], parent.worker_id);
    assert_ne!(old_diagnostic["stage"], "runtime_accepted");
    assert_eq!(
        serde_json::to_value(lifecycle_sources(&reopened)).unwrap(),
        serde_json::to_value(final_sources).unwrap()
    );
    eprintln!(
        "LIFECYCLE_UNKNOWN_FACTS new terminal accepted by P2 and read in explicit model turn; old event absent from P2 canonical Session; stopped/policy-denied terminal pending without request or implicit start; old unknown never becomes ACK"
    );
}
