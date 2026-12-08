//! Connected management boundaries in the normal Server lib target. Human Subject
//! succession, signed Runtime/Backend HTTP, Controller and SQLite/FS are real;
//! only model I/O and the timing of an already-produced Runtime response are gated.
//! List uses a real configurable bound, not a cursor API or an all-children view.
use super::lifecycle_notification::lifecycle_body_turn;
use super::*;
use worker_runtime::identity::RuntimeWorkerRef;

#[path = "subject_remove_continuity_tests.rs"]
mod removal;

#[path = "subject_spawn_repair_tests.rs"]
mod spawn_repair;

#[path = "subject_management_replay_tests.rs"]
mod replay;

fn control_path() -> String {
    format!("/api/w/{TEST_WORKSPACE_ID}/worker-control/workers")
}

fn child_request(operation: &str) -> Value {
    serde_json::to_value(CreateWorkspaceWorkerRequest {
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
    })
    .unwrap()
}

async fn spawn(f: &ConnectedBody, parent: &RuntimeWorkerRef, request: &Value) -> RuntimeWorkerRef {
    let (status, value) = connected_worker_request(
        &f.connected.backend_url,
        &f.connected.identity,
        parent,
        "POST",
        &control_path(),
        request,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{value}");
    RuntimeWorkerRef::new(CONNECTED_RUNTIME, value["worker_id"].as_str().unwrap())
}

async fn start_parent(f: &mut ConnectedBody) -> (String, RuntimeWorkerRef) {
    let subject = f.subject("boundary-subject").await;
    f.mutate(&subject, "/start", absent_start("boundary-start"))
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
            json!({"operation_id":"boundary-conversation","subject_id":subject}),
        )
        .await;
    let messages = format!(
        "/api/w/{TEST_WORKSPACE_ID}/chat/conversations/{}/messages",
        conversation["id"].as_str().unwrap()
    );
    lifecycle_body_turn(f, &messages, &parent, "BOUNDARY_PARENT_WARMUP").await;
    (subject, parent)
}

async fn succeed_parent(
    f: &ConnectedBody,
    subject: &str,
    parent: &RuntimeWorkerRef,
) -> RuntimeWorkerRef {
    let released = f
        .ok(
            "POST",
            &format!("/api/w/{TEST_WORKSPACE_ID}/subjektiv/journal/release"),
            json!({"worker":parent,"operation_id":"boundary-release"}),
        )
        .await;
    assert_eq!(released["state"], "disconnected");
    assert!(f.read(subject).await["current"].is_null());
    let request = absent_start("boundary-successor");
    let result = f.mutate(subject, "/start", request.clone()).await;
    assert_eq!(result["disposition"], "accepted");
    let current = f.read(subject).await;
    let next = RuntimeWorkerRef::new(
        CONNECTED_RUNTIME,
        current["current"]["worker_id"].as_str().unwrap(),
    );
    assert_ne!(&next, parent);
    f.mutate(subject, "/start", request).await;
    assert_eq!(f.read(subject).await["current"], current["current"]);
    next
}

fn execution(f: &ConnectedBody, child: &RuntimeWorkerRef) -> Value {
    f.connected
        .api
        .config_store
        .with_conn(|conn| {
            Ok(serde_json::to_value(crate::launch_policy::core_grant(
                conn,
                TEST_WORKSPACE_ID,
                &child.runtime_id,
                &child.worker_id,
            )?)
            .unwrap())
        })
        .unwrap()
}

async fn public_list(f: &ConnectedBody, parent: &RuntimeWorkerRef) -> Value {
    let (status, list) = connected_worker_request(
        &f.connected.backend_url,
        &f.connected.identity,
        parent,
        "GET",
        &control_path(),
        &Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    list
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn subject_successor_keeps_all_children_beyond_bounded_public_list() {
    let mut f =
        ConnectedBody::with_model_runtime_layer_and_limit(ManagementModel, |r| r, Some(2)).await;
    let (subject, parent) = start_parent(&mut f).await;
    let mut children = Vec::new();
    for i in 0..5 {
        let request = child_request(&format!("boundary-child-{i}"));
        let child = spawn(&f, &parent, &request).await;
        assert_eq!(
            spawn(&f, &parent, &request).await,
            child,
            "exact spawn replay"
        );
        let grant = f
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
        children.push((child.clone(), grant, reply, execution(&f, &child)));
    }
    assert_eq!(f.worker_count(), 6);
    let other_subject = f.subject("boundary-foreign-subject").await;
    f.mutate(
        &other_subject,
        "/start",
        absent_start("boundary-foreign-start"),
    )
    .await;
    let other_body = f.read(&other_subject).await;
    let other = RuntimeWorkerRef::new(
        CONNECTED_RUNTIME,
        other_body["current"]["worker_id"].as_str().unwrap(),
    );
    let foreign_child = spawn(&f, &other, &child_request("boundary-foreign-child")).await;
    let foreign_execution = execution(&f, &foreign_child);
    let foreign_receipts = spawn_repair::receipts(&f.connected.api.config_store, &foreign_child);
    let list = public_list(&f, &parent).await;
    assert_eq!(list["limit"], 2);
    assert_eq!(list["truncated"], true);
    assert_eq!(list["items"].as_array().unwrap().len(), 2);
    let next = succeed_parent(&f, &subject, &parent).await;
    let list = public_list(&f, &next).await;
    assert_eq!(list["limit"], 2);
    assert_eq!(list["truncated"], true);
    assert_eq!(list["items"].as_array().unwrap().len(), 2);
    let reopened = SqliteWorkspaceStore::open(&f.connected.api.config.database_path).unwrap();
    let active = reopened
        .list_active_worker_control_grants(TEST_WORKSPACE_ID, &next, 10)
        .unwrap();
    assert_eq!(active.len(), children.len());
    let unique: std::collections::BTreeSet<_> =
        active.iter().map(|grant| &grant.grant_id).collect();
    assert_eq!(unique.len(), children.len());
    let outside = children
        .iter()
        .filter(|(child, ..)| {
            !list["items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["subject"]["worker_id"] == child.worker_id)
        })
        .count();
    assert_eq!(outside, 3);
    for (child, grant, reply, issued) in &children {
        let (status, detail) = connected_worker_request(
            &f.connected.backend_url,
            &f.connected.identity,
            &next,
            "GET",
            &format!(
                "{}/{}/{}",
                control_path(),
                child.runtime_id,
                child.worker_id
            ),
            &Value::Null,
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "outside-page detail is still authorized: {detail}"
        );
        assert_eq!(
            reopened
                .get_worker_control_grant(TEST_WORKSPACE_ID, &grant.grant_id)
                .unwrap(),
            Some(grant.clone())
        );
        assert_eq!(
            reopened
                .get_worker_control_grant(TEST_WORKSPACE_ID, &reply.grant_id)
                .unwrap(),
            Some(reply.clone())
        );
        assert_eq!(
            reopened
                .get_active_worker_control_grant(TEST_WORKSPACE_ID, child, &next)
                .unwrap()
                .unwrap()
                .grant_id,
            reply.grant_id
        );
        assert!(
            reopened
                .get_active_worker_control_grant(TEST_WORKSPACE_ID, &parent, child)
                .unwrap()
                .is_none()
        );
        assert_eq!(execution(&f, child), *issued);
    }
    let (status, denial) = connected_worker_request(
        &f.connected.backend_url,
        &f.connected.identity,
        &next,
        "GET",
        &format!(
            "{}/{}/{}",
            control_path(),
            foreign_child.runtime_id,
            foreign_child.worker_id
        ),
        &Value::Null,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "foreign detail must not expand with page continuation: {denial}"
    );
    assert_eq!(denial["yoi_failure"]["reason"], "worker_missing");
    let (status, detail) = connected_worker_request(
        &f.connected.backend_url,
        &f.connected.identity,
        &other,
        "GET",
        &format!(
            "{}/{}/{}",
            control_path(),
            foreign_child.runtime_id,
            foreign_child.worker_id
        ),
        &Value::Null,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "foreign child still exists for its actual parent: {detail}"
    );
    assert!(
        reopened
            .get_active_worker_control_grant(TEST_WORKSPACE_ID, &next, &foreign_child)
            .unwrap()
            .is_none()
    );
    assert!(
        reopened
            .get_active_worker_control_grant(TEST_WORKSPACE_ID, &other, &foreign_child)
            .unwrap()
            .is_some()
    );
    assert_eq!(execution(&f, &foreign_child), foreign_execution);
    assert_eq!(
        spawn_repair::receipts(&reopened, &foreign_child),
        foreign_receipts
    );
    let (status, denial) = connected_worker_request(
        &f.connected.backend_url,
        &f.connected.identity,
        &parent,
        "GET",
        &control_path(),
        &Value::Null,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "old proof cannot become an empty list: {denial}"
    );
    eprintln!(
        "MANAGEMENT_BOUNDARY_FACTS public limit=2/truncated=true/items=2; canonical children=5/unique=5/outside-visible=3; foreign detail=404/worker_missing/actual parent detail=200/owner relation and issuance unchanged; normal successor/start replay/reopen and exact-spawn replay preserve all issuance/execution/reply; oldP=401"
    );
    let current = f.read(&subject).await;
    stop_management_body(&f, &subject, current).await;
    let foreign_current = f.read(&other_subject).await;
    stop_management_body(&f, &other_subject, foreign_current).await;
}

struct CompletionGate {
    armed: AtomicBool,
    entered: tokio::sync::Notify,
    release: tokio::sync::Semaphore,
    child: Mutex<Option<RuntimeWorkerRef>>,
}

// Declared after the fixture so failure releases the dispatch before shutdown.
struct ReleaseCompletion(Arc<CompletionGate>);
impl Drop for ReleaseCompletion {
    fn drop(&mut self) {
        self.0.release.add_permits(1);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn subject_successor_adopts_spawn_completed_during_body_replacement() {
    let gate = Arc::new(CompletionGate {
        armed: AtomicBool::new(false),
        entered: tokio::sync::Notify::new(),
        release: tokio::sync::Semaphore::new(0),
        child: Mutex::new(None),
    });
    let transport = gate.clone();
    let mut f = ConnectedBody::with_model_and_runtime_layer(ManagementModel, move |router| {
        router.layer(axum::middleware::from_fn(
            move |request: axum::extract::Request, next: axum::middleware::Next| {
                let gate = transport.clone();
                async move {
                    let hold = request.method() == Method::POST
                        && request.uri().path() == "/v1/workers"
                        && gate.armed.swap(false, Ordering::SeqCst);
                    let response = next.run(request).await;
                    if !hold {
                        return response;
                    }
                    assert!(
                        response.status().is_success(),
                        "real Runtime child creation must succeed"
                    );
                    let (parts, body) = response.into_parts();
                    let bytes = to_bytes(body, 2 * 1024 * 1024).await.unwrap();
                    let created: runtime_api::WorkerResponse =
                        serde_json::from_slice(&bytes).unwrap();
                    *gate.child.lock().unwrap() = Some(RuntimeWorkerRef::new(
                        CONNECTED_RUNTIME,
                        created.worker.worker_id.to_string(),
                    ));
                    gate.entered.notify_one();
                    tokio::time::timeout(DEADLINE, gate.release.acquire())
                        .await
                        .expect("bounded ACK gate")
                        .unwrap()
                        .forget();
                    Response::from_parts(parts, Body::from(bytes))
                }
            },
        ))
    })
    .await;
    let _release = ReleaseCompletion(gate.clone());
    let (subject, parent) = start_parent(&mut f).await;
    gate.armed.store(true, Ordering::SeqCst);
    let url = f.connected.backend_url.clone();
    let identity = f.connected.identity.clone();
    let source = parent.clone();
    let spawn_task = tokio::spawn(async move {
        connected_worker_request(
            &url,
            &identity,
            &source,
            "POST",
            &control_path(),
            &child_request("overlap-child"),
        )
        .await
    });
    tokio::time::timeout(DEADLINE, gate.entered.notified())
        .await
        .expect("real child Runtime response before succession");
    let child = gate.child.lock().unwrap().clone().unwrap();
    assert!(
        f.connected
            .api
            .store
            .get_worker_registry(TEST_WORKSPACE_ID, &child)
            .unwrap()
            .is_some(),
        "startup registry observation does not establish Backend completion"
    );
    let issued = execution(&f, &child);
    assert!(!issued.is_null());
    let pending = spawn_repair::creation(&f.connected.api.config_store, &child);
    assert_eq!(pending.as_array().unwrap().len(), 1);
    assert_eq!(pending[0]["allocation"], issued["creation_operation_id"]);
    assert_ne!(
        pending[0]["state"], "created",
        "Backend completion must still be held"
    );
    assert!(spawn_repair::receipts(&f.connected.api.config_store, &child).is_empty());
    let next = succeed_parent(&f, &subject, &parent).await;
    assert!(
        !spawn_task.is_finished(),
        "spawn completion and normal succession actually overlap"
    );
    gate.release.add_permits(1);
    let (status, result) = tokio::time::timeout(DEADLINE, spawn_task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        status,
        StatusCode::OK,
        "late completion is not an empty/failed creation: {result}"
    );
    assert_eq!(result["worker_id"], child.worker_id);
    assert_eq!(f.worker_count(), 3);
    let grant = f
        .connected
        .api
        .store
        .get_active_worker_control_grant(TEST_WORKSPACE_ID, &next, &child)
        .unwrap()
        .unwrap();
    let original = f
        .connected
        .api
        .store
        .get_worker_control_grant(TEST_WORKSPACE_ID, &grant.grant_id)
        .unwrap()
        .unwrap();
    assert_eq!(original.controller, parent);
    assert_eq!(original.subject, child);
    assert_eq!(original.operation_id, "overlap-child");
    assert_eq!(execution(&f, &child), issued);
    assert!(
        f.connected
            .api
            .store
            .get_active_worker_control_grant(TEST_WORKSPACE_ID, &parent, &child)
            .unwrap()
            .is_none()
    );
    assert!(
        f.connected
            .api
            .store
            .get_active_worker_control_grant(TEST_WORKSPACE_ID, &child, &next)
            .unwrap()
            .is_some()
    );
    let list = public_list(&f, &next).await;
    assert_eq!(list["items"].as_array().unwrap().len(), 1);
    let (status, detail) = connected_worker_request(
        &f.connected.backend_url,
        &f.connected.identity,
        &next,
        "GET",
        &format!(
            "{}/{}/{}",
            control_path(),
            child.runtime_id,
            child.worker_id
        ),
        &Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    let (status, denial) = connected_worker_request(
        &f.connected.backend_url,
        &f.connected.identity,
        &parent,
        "POST",
        &control_path(),
        &child_request("overlap-child"),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "late new request is not completion of the admitted request: {denial}"
    );
    assert_eq!(f.worker_count(), 3);
    eprintln!(
        "MANAGEMENT_BOUNDARY_FACTS real child Runtime ACK held after startup registry observation and before creation/control completion; normal release/P2/start replay overlapped; original admitted spawn completed once to current P2; oldP fresh retry=401; immutable issuance/execution and reply projection preserved"
    );
    let current = f.read(&subject).await;
    stop_management_body(&f, &subject, current).await;
}
