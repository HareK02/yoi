//! Connected active Cancel and stopped Remove in the normal Server lib target.
//! Subject Host succession, signed HTTP, Controller terminal facts, retention
//! execution and SQLite/FS records are real. Only model I/O is gated; no live
//! developer Worker/Workdir is used. ConnectedBody owns isolated fixture cleanup.
use super::lifecycle_notification::{
    LifecycleFailureFacts, lifecycle_body_turn, lifecycle_child_turn,
};
use super::*;

#[derive(Clone)]
struct ActiveControlModel {
    inputs: ModelInputRecorder,
    gated: Arc<AtomicBool>,
    release: Arc<tokio::sync::Semaphore>,
}
#[async_trait::async_trait]
impl agen::llm_client::LlmClient for ActiveControlModel {
    fn clone_boxed(&self) -> Box<dyn agen::llm_client::LlmClient> {
        Box::new(self.clone())
    }
    async fn stream(
        &self,
        request: agen::llm_client::Request,
    ) -> std::result::Result<agen::llm_client::client::ResponseStream, agen::llm_client::ClientError>
    {
        use agen::llm_client::event::{Event, StopReason};
        let input = format!("{:?}", request.items);
        let block =
            input.contains("ACTIVE_CANCEL_TARGET") && !self.gated.swap(true, Ordering::SeqCst);
        self.inputs.record(&request);
        if block {
            self.release.acquire().await.unwrap().forget();
        }
        Ok(Box::pin(futures::stream::iter([
            Ok(Event::text_block_start(0)),
            Ok(Event::text_delta(0, "controlled model turn")),
            Ok(Event::text_block_stop(0, Some(StopReason::EndTurn))),
        ])))
    }
}

pub(super) async fn remove_fixture_worker(
    f: &ConnectedBody,
    source: &RuntimeWorkerRef,
    target: &RuntimeWorkerRef,
) -> (StatusCode, Value) {
    remove_fixture_worker_at(
        &f.connected.backend_url,
        &f.connected.identity,
        source,
        target,
    )
    .await
}

pub(super) async fn remove_fixture_worker_at(
    backend_url: &str,
    identity: &RuntimeIdentityMaterial,
    source: &RuntimeWorkerRef,
    target: &RuntimeWorkerRef,
) -> (StatusCode, Value) {
    let path = format!("/api/w/{TEST_WORKSPACE_ID}/workers/remove");
    let body = serde_json::to_vec(&json!({"target_runtime_id":target.runtime_id,"target_worker_id":target.worker_id,"reason":"remove disposable active-control fixture"})).unwrap();
    let proof = worker_runtime::auth::RuntimeRequestSourceSigner::from_identity(identity)
        .issue(
            backend_url,
            TEST_WORKSPACE_ID,
            Some(&source.worker_id),
            worker_runtime::auth::WORKSPACE_REQUEST_PERMISSION,
            "POST",
            &path,
            &body,
            i64::try_from(worker_runtime::auth::unix_now_seconds()).unwrap(),
            30,
        )
        .unwrap();
    let remove_proof =
        worker_runtime::auth::RuntimeWorkerMutationSourceSigner::from_identity(identity)
            .issue_worker_remove(
                backend_url,
                TEST_WORKSPACE_ID,
                &source.worker_id,
                &target.runtime_id,
                &target.worker_id,
                30,
            )
            .unwrap();
    let response = reqwest::Client::builder()
        .timeout(DEADLINE)
        .retry(reqwest::retry::never())
        .build()
        .unwrap()
        .post(format!("{backend_url}{path}"))
        .header(CONTENT_TYPE, "application/json")
        .header(
            worker_runtime::auth::RUNTIME_REQUEST_SOURCE_PROOF_HEADER,
            proof,
        )
        .header(
            worker_runtime::auth::WORKER_MUTATION_SOURCE_PROOF_HEADER,
            remove_proof,
        )
        .body(body)
        .send()
        .await
        .unwrap();
    let status = StatusCode::from_u16(response.status().as_u16()).unwrap();
    (status, response.json().await.unwrap())
}

async fn control_details(
    f: &ConnectedBody,
    source: &RuntimeWorkerRef,
    worker: &RuntimeWorkerRef,
) -> Value {
    let (status, result) = connected_worker_request(
        &f.connected.backend_url,
        &f.connected.identity,
        source,
        "GET",
        &format!(
            "/api/w/{TEST_WORKSPACE_ID}/worker-control/workers/{}/{}",
            worker.runtime_id, worker.worker_id
        ),
        &Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{result}");
    result
}

fn execution_grant(f: &ConnectedBody, worker: &RuntimeWorkerRef) -> Value {
    f.connected
        .api
        .config_store
        .with_conn(|conn| {
            Ok(serde_json::to_value(crate::launch_policy::core_grant(
                conn,
                TEST_WORKSPACE_ID,
                &worker.runtime_id,
                &worker.worker_id,
            )?)
            .unwrap())
        })
        .unwrap()
}

pub(super) fn retention_policy(f: &ConnectedBody) -> (String, String) {
    f.connected.api.config_store.with_conn(|conn| {
        Ok(conn.query_row("SELECT policy_id,policy_digest FROM workspace_worker_retention_policies WHERE workspace_id=?1", [TEST_WORKSPACE_ID], |r| Ok((r.get(0)?,r.get(1)?)))?)
    }).unwrap()
}

pub(super) fn removal_operations(f: &ConnectedBody, worker: &RuntimeWorkerRef) -> i64 {
    f.connected.api.config_store.with_conn(|conn| {
        Ok(conn.query_row("SELECT COUNT(*) FROM worker_removal_operations WHERE workspace_id=?1 AND runtime_id=?2 AND worker_id=?3", rusqlite::params![TEST_WORKSPACE_ID,worker.runtime_id,worker.worker_id], |r| r.get(0))?)
    }).unwrap()
}

async fn committed_activity(
    f: &ConnectedBody,
    child: &RuntimeWorkerRef,
) -> runtime_api::WorkerActivityResponse {
    let api = f.connected.api.clone();
    let child = child.clone();
    api.host_executors
        .host()
        .unwrap()
        .run(move || {
            Ok::<_, crate::Error>(
                api.runtime
                    .worker_activity(
                        &child.runtime_id,
                        runtime_api::WorkerActivityRequest {
                            workspace_id: TEST_WORKSPACE_ID.into(),
                            worker_id: child.worker_id,
                            run_cursor: None,
                            stop_after: None,
                        },
                    )
                    .unwrap(),
            )
        })
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn subject_successor_cancels_active_child_and_removes_only_after_stopped_with_retention() {
    let mut f = ConnectedBody::with_model(|inputs| ActiveControlModel {
        inputs,
        gated: Arc::new(AtomicBool::new(false)),
        release: Arc::new(tokio::sync::Semaphore::new(0)),
    })
    .await;
    let (_failure_facts, diagnostic_workers) = LifecycleFailureFacts::new(&f);
    let subject = f.subject("active-control-subject").await;
    f.mutate(&subject, "/start", absent_start("active-parent-start"))
        .await;
    let current = f.read(&subject).await;
    let parent = RuntimeWorkerRef::new(
        CONNECTED_RUNTIME,
        current["current"]["worker_id"].as_str().unwrap(),
    );
    diagnostic_workers.lock().unwrap().push(parent.clone());
    super::super::chat_tests::adopt_chat_defaults(&f.connected.api, &f.connected.owner).await;
    let conversation = f
        .ok(
            "POST",
            &format!("/api/w/{TEST_WORKSPACE_ID}/chat/conversations"),
            json!({"operation_id":"active-conversation","subject_id":subject}),
        )
        .await;
    let messages = format!(
        "/api/w/{TEST_WORKSPACE_ID}/chat/conversations/{}/messages",
        conversation["id"].as_str().unwrap()
    );
    lifecycle_body_turn(&mut f, &messages, &parent, "ACTIVE_PARENT_WARMUP").await;
    let mut children = Vec::new();
    for operation in ["active-cancel-child", "active-sibling-child"] {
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
        let (status, result) = connected_worker_request(
            &f.connected.backend_url,
            &f.connected.identity,
            &parent,
            "POST",
            &format!("/api/w/{TEST_WORKSPACE_ID}/worker-control/workers"),
            &serde_json::to_value(request).unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{result}");
        let child = RuntimeWorkerRef::new(CONNECTED_RUNTIME, result["worker_id"].as_str().unwrap());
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
        let execution = execution_grant(&f, &child);
        assert!(!execution.is_null());
        children.push((child, forward, reply, execution));
    }
    let (child, forward, reply, child_execution) = &children[0];
    let (sibling, sibling_forward, sibling_reply, sibling_execution) = &children[1];
    diagnostic_workers.lock().unwrap().push(child.clone());
    let original_retention = retention_policy(&f);
    let policy = open_subjektiv_store(&f.connected.api)
        .unwrap()
        .current_subject_policy(&subject)
        .unwrap()
        .unwrap();
    let released = f
        .ok(
            "POST",
            &format!("/api/w/{TEST_WORKSPACE_ID}/subjektiv/journal/release"),
            json!({"worker":parent,"operation_id":"active-parent-release"}),
        )
        .await;
    assert_eq!(released["state"], "disconnected");
    f.mutate(&subject, "/start", absent_start("active-successor-start"))
        .await;
    let current = f.read(&subject).await;
    let successor = RuntimeWorkerRef::new(
        CONNECTED_RUNTIME,
        current["current"]["worker_id"].as_str().unwrap(),
    );
    assert_ne!(successor, parent);
    diagnostic_workers.lock().unwrap().push(successor.clone());
    lifecycle_body_turn(&mut f, &messages, &successor, "ACTIVE_SUCCESSOR_WARMUP").await;
    let other = f.subject("active-other-subject").await;
    f.mutate(&other, "/start", absent_start("active-other-start"))
        .await;
    let current = f.read(&other).await;
    let other_worker = RuntimeWorkerRef::new(
        CONNECTED_RUNTIME,
        current["current"]["worker_id"].as_str().unwrap(),
    );
    let child_path = format!(
        "/api/w/{TEST_WORKSPACE_ID}/worker-control/workers/{}/{}",
        child.runtime_id, child.worker_id
    );
    let (status, result) = connected_worker_request(
        &f.connected.backend_url,
        &f.connected.identity,
        &successor,
        "POST",
        &format!("{child_path}/input"),
        &json!({"content":"ACTIVE_CANCEL_TARGET"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["state"], "accepted");
    let input = tokio::time::timeout(DEADLINE, f.inputs.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(input.contains("ACTIVE_CANCEL_TARGET"));
    let running = control_details(&f, &successor, child).await;
    assert_eq!(running["state"], "running");
    let cancel_observation = running["restore_observation_token"].as_str().unwrap();

    for source in [&parent, &other_worker] {
        let (cancel_status, _) = connected_worker_request(
            &f.connected.backend_url,
            &f.connected.identity,
            source,
            "POST",
            &format!("{child_path}/cancel"),
            &json!({"request_id":Uuid::now_v7().to_string(),"expected_observation_token":cancel_observation,"reason":"denied active cancel"}),
        )
        .await;
        let (remove_status, _) = remove_fixture_worker(&f, source, child).await;
        assert!(cancel_status.is_client_error());
        assert!(remove_status.is_client_error());
        eprintln!(
            "ACTIVE_CONTROL_FACTS unauthorized_source={} cancel={} remove={}",
            if source == &parent {
                "oldP"
            } else {
                "otherSubject"
            },
            cancel_status.as_u16(),
            remove_status.as_u16()
        );
    }
    owner_subject_policy(
        &f.connected.api,
        &f.connected.owner,
        &subject,
        Default::default(),
    )
    .await;
    let (status, _) = connected_worker_request(
        &f.connected.backend_url,
        &f.connected.identity,
        &successor,
        "POST",
        &format!("{child_path}/cancel"),
        &json!({"request_id":Uuid::now_v7().to_string(),"expected_observation_token":cancel_observation,"reason":"policy-denied active cancel"}),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = remove_fixture_worker(&f, &successor, child).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    super::super::chat_tests::replace_subject_policy(
        &f.connected.api,
        &f.connected.owner,
        &subject,
        policy.execution.clone(),
        policy.delegation.clone(),
    )
    .await;
    assert_eq!(
        control_details(&f, &successor, child).await["state"],
        "running"
    );
    assert_eq!(removal_operations(&f, child), 0);
    assert_eq!(execution_grant(&f, child), *child_execution);
    eprintln!(
        "ACTIVE_CONTROL_FACTS policy denied Cancel/Remove=403; gated child remains running; no removal intent"
    );

    let mut events = f.connected.runtime.subscribe_worker_observation().unwrap();
    let (status, cancelled) = connected_worker_request(
        &f.connected.backend_url,
        &f.connected.identity,
        &successor,
        "POST",
        &format!("{child_path}/cancel"),
        &json!({"request_id":Uuid::now_v7().to_string(),"expected_observation_token":cancel_observation,"reason":"cancel disposable gated run"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{cancelled}");
    assert_eq!(cancelled["outcome"]["state"], "accepted");
    body_idle(&mut events, &child.worker_id).await;
    let activity = committed_activity(&f, child).await;
    let runtime_api::RunTerminalAvailability::Page { page } = activity.run else {
        panic!("actual terminal page required");
    };
    assert_eq!(
        page.facts
            .iter()
            .filter(|fact| matches!(
                &fact.boundary,
                session_store::public_material::PublicRunBoundary::Cancelled
            ))
            .count(),
        1
    );
    assert_eq!(
        control_details(&f, &successor, child).await["state"],
        "idle"
    );
    let (status, result) = remove_fixture_worker(&f, &successor, child).await;
    assert_eq!(status, StatusCode::CONFLICT, "{result}");
    assert!(
        result.to_string().contains("worker_not_stopped"),
        "{result}"
    );
    assert_eq!(removal_operations(&f, child), 0);
    lifecycle_child_turn(&mut f, &successor, child, "AFTER_CANCEL_NEW_INPUT").await;
    assert_eq!(execution_grant(&f, child), *child_execution);
    for grant in [forward, reply, sibling_forward, sibling_reply] {
        assert_eq!(
            f.connected
                .api
                .store
                .get_worker_control_grant(TEST_WORKSPACE_ID, &grant.grant_id)
                .unwrap()
                .unwrap(),
            *grant
        );
    }
    eprintln!(
        "ACTIVE_CONTROL_FACTS Cancel accepted; canonical cancelled terminal=1; child idle and accepts new input; Remove while idle=409/not_stopped; original grants unchanged"
    );

    let (status, stopped) = connected_worker_request(
        &f.connected.backend_url,
        &f.connected.identity,
        &successor,
        "POST",
        &format!("{child_path}/stop"),
        &json!({"reason":"stop before retention removal"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{stopped}");
    assert_eq!(stopped["state"], "accepted");
    assert_eq!(
        control_details(&f, &successor, child).await["state"],
        "stopped"
    );
    let (status, removed) = remove_fixture_worker(&f, &successor, child).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "saved/held/unknown is not removed: {removed}"
    );
    assert_eq!(removed["removed"], true, "{removed}");
    assert_eq!(removed["worker_id"], child.worker_id);
    assert!(
        f.connected
            .api
            .store
            .get_worker_registry(TEST_WORKSPACE_ID, child)
            .unwrap()
            .is_none()
    );
    assert!(
        f.connected
            .api
            .store
            .get_worker_control_grant(TEST_WORKSPACE_ID, &forward.grant_id)
            .unwrap()
            .is_none()
    );
    assert!(
        f.connected
            .api
            .store
            .get_worker_control_grant(TEST_WORKSPACE_ID, &reply.grant_id)
            .unwrap()
            .is_none()
    );
    assert_eq!(removal_operations(&f, child), 1);
    let retained = f.connected.api.config_store.with_conn(|conn| {
        Ok(conn.query_row("SELECT o.state,o.session_disposition,o.metadata_disposition,o.archive_retention_kind,a.content_bytes,a.checksum_sha256,a.expires_at,g.controller_worker_id,g.source_grant_id FROM worker_removal_operations o JOIN worker_tombstones t ON t.operation_id=o.operation_id JOIN worker_session_archives a ON a.archive_id=t.archive_id JOIN worker_session_archive_observe_grants g ON g.archive_id=a.archive_id WHERE o.workspace_id=?1 AND o.runtime_id=?2 AND o.worker_id=?3", rusqlite::params![TEST_WORKSPACE_ID,child.runtime_id,child.worker_id], |r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,r.get::<_,String>(3)?,r.get::<_,u64>(4)?,r.get::<_,String>(5)?,r.get::<_,Option<String>>(6)?,r.get::<_,String>(7)?,r.get::<_,String>(8)?)))?)
    }).unwrap();
    assert_eq!(
        (&*retained.0, &*retained.1, &*retained.2, &*retained.3),
        ("succeeded", "archive", "tombstone", "forever")
    );
    assert!(retained.4 > 0);
    assert!(
        retained.5.is_empty(),
        "new archives do not record a content checksum"
    );
    assert!(retained.6.is_none());
    assert_eq!(retained.7, parent.worker_id);
    assert_eq!(retained.8, forward.grant_id);
    assert_eq!(retention_policy(&f), original_retention);
    let (status, listed) = connected_worker_request(
        &f.connected.backend_url,
        &f.connected.identity,
        &successor,
        "GET",
        &format!("/api/w/{TEST_WORKSPACE_ID}/worker-control/workers"),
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
    assert!(!ids.contains(&child.worker_id.as_str()));
    assert!(ids.contains(&sibling.worker_id.as_str()));
    for grant in [sibling_forward, sibling_reply] {
        assert_eq!(
            f.connected
                .api
                .store
                .get_worker_control_grant(TEST_WORKSPACE_ID, &grant.grant_id)
                .unwrap()
                .unwrap(),
            *grant
        );
    }
    assert_eq!(execution_grant(&f, sibling), *sibling_execution);
    lifecycle_child_turn(&mut f, &successor, sibling, "SIBLING_AFTER_REMOVAL").await;
    let (status, _) = connected_worker_request(
        &f.connected.backend_url,
        &f.connected.identity,
        &successor,
        "POST",
        &format!("{child_path}/input"),
        &json!({"content":"DENIED_REMOVED_CHILD_INPUT"}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    eprintln!(
        "ACTIVE_CONTROL_FACTS stopped Remove=200/removed:true; succeeded archive+tombstone+forever; old spawn observe provenance retained; live child grants ended; sibling control/execution unchanged"
    );
    f.stop(&other, "active-other-stop").await;
    let current = f.read(&subject).await;
    stop_management_body(&f, &subject, current).await;
}
