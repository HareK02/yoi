//! Connected management boundaries in the normal Server lib target. Human Subject
//! succession, signed Runtime/Backend HTTP, Controller and SQLite/FS are real;
//! only model I/O and the timing of an already-produced Runtime response are gated.
//! List uses a real configurable bound, not a cursor API or an all-children view.
use super::lifecycle_notification::lifecycle_body_turn;
use super::*;
use futures::FutureExt as _;
use std::io::Write as _;
use std::sync::OnceLock;
use std::time::Instant;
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
    succeed_parent_with_trace(f, subject, parent, None).await
}

async fn succeed_parent_with_trace(
    f: &ConnectedBody,
    subject: &str,
    parent: &RuntimeWorkerRef,
    trace: Option<&HandoffTrace>,
) -> RuntimeWorkerRef {
    let mark = |stage| {
        if let Some(trace) = trace {
            trace.mark(stage);
        }
    };
    mark(HandoffMark::ReleaseParent);
    let released = f
        .ok(
            "POST",
            &format!("/api/w/{TEST_WORKSPACE_ID}/subjektiv/journal/release"),
            json!({"worker":parent,"operation_id":"boundary-release"}),
        )
        .await;
    assert_eq!(released["state"], "disconnected");
    mark(HandoffMark::ReadAbsent);
    assert!(f.read(subject).await["current"].is_null());
    let request = absent_start("boundary-successor");
    mark(HandoffMark::StartSuccessor);
    let result = f.mutate(subject, "/start", request.clone()).await;
    assert_eq!(result["disposition"], "accepted");
    mark(HandoffMark::ReadSuccessor);
    let current = f.read(subject).await;
    let next = RuntimeWorkerRef::new(
        CONNECTED_RUNTIME,
        current["current"]["worker_id"].as_str().unwrap(),
    );
    assert_ne!(&next, parent);
    mark(HandoffMark::ReplayStart);
    f.mutate(subject, "/start", request).await;
    mark(HandoffMark::ReadAfterReplay);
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

#[derive(Clone, Copy, Debug)]
enum HandoffMark {
    StartParent,
    HttpWait,
    HttpReturned,
    HttpTimeout,
    HttpError,
    RuntimeCreate,
    AckWait,
    AckAcquired,
    AckElapsed,
    WaitForGate,
    GateObserved,
    ReleaseParent,
    ReadAbsent,
    StartSuccessor,
    ReadSuccessor,
    ReplayStart,
    ReadAfterReplay,
    CheckOverlap,
    ReleaseAck,
    JoinSpawn,
    VerifyAdoption,
    ReadBeforeStop,
    StopSuccessor,
}

const HANDOFF_MARKS: usize = HandoffMark::StopSuccessor as usize + 1;

struct HandoffTrace {
    origin: Instant,
    marks: [OnceLock<(HandoffMark, Duration)>; HANDOFF_MARKS],
}

impl HandoffTrace {
    fn new() -> Self {
        Self {
            origin: Instant::now(),
            marks: Default::default(),
        }
    }

    fn mark(&self, mark: HandoffMark) {
        self.record(mark, self.origin.elapsed());
    }

    fn record(&self, mark: HandoffMark, elapsed: Duration) {
        // Each milestone has one producer and is marked at most once.
        let _ = self.marks[mark as usize].set((mark, elapsed));
    }

    // This is a best-effort snapshot, not a synchronized cut across schedulers.
    fn snapshot(&self, spawn: SpawnEnd) -> HandoffFailure {
        HandoffFailure {
            marks: self.marks.each_ref().map(|t| t.get().copied()),
            spawn,
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum SpawnEnd {
    Unobserved,
    ReturnedOk,
    ReturnedNonOk,
    HttpTimeout,
    HttpError,
    Panicked,
    Cancelled,
    JoinWaitElapsed,
}

type SpawnOutcome =
    std::result::Result<reqwest::Result<(StatusCode, Value)>, tokio::task::JoinError>;

impl SpawnEnd {
    fn observed(result: &SpawnOutcome) -> Self {
        match result {
            Ok(Ok((status, _))) if *status == StatusCode::OK => Self::ReturnedOk,
            Ok(Ok(_)) => Self::ReturnedNonOk,
            Ok(Err(error)) if error.is_timeout() => Self::HttpTimeout,
            Ok(Err(_)) => Self::HttpError,
            Err(error) if error.is_panic() => Self::Panicked,
            Err(error) if error.is_cancelled() => Self::Cancelled,
            Err(_) => Self::Unobserved,
        }
    }
}

struct HandoffFailure {
    marks: [Option<(HandoffMark, Duration)>; HANDOFF_MARKS],
    spawn: SpawnEnd,
}

impl std::fmt::Display for HandoffFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "HANDOFF_FAILURE spawn={:?} observed_ms:", self.spawn)?;
        for (mark, elapsed) in self.marks.iter().flatten() {
            write!(f, " {mark:?}={}", elapsed.as_millis())?;
        }
        Ok(())
    }
}

// Declared after the fixture so failure releases the dispatch before shutdown.
struct ReleaseCompletion(Arc<CompletionGate>);
impl Drop for ReleaseCompletion {
    fn drop(&mut self) {
        self.0.release.add_permits(1);
    }
}

// Snapshot observed stages before the unwind release changes what the Runtime
// can see. Release before writing, and never panic on a diagnostic I/O error.
struct HandoffDiagnostic {
    release: Option<ReleaseCompletion>,
    trace: Arc<HandoffTrace>,
    spawn: SpawnEnd,
}

impl Drop for HandoffDiagnostic {
    fn drop(&mut self) {
        let diagnostic = std::thread::panicking().then(|| self.trace.snapshot(self.spawn));
        drop(self.release.take());
        if let Some(diagnostic) = diagnostic {
            let _ = writeln!(std::io::stderr(), "{diagnostic}");
        }
    }
}

#[test]
fn handoff_failure_prints_only_observed_stages_and_safe_outcome() {
    let trace = HandoffTrace::new();
    for (mark, millis) in [
        (HandoffMark::HttpWait, 3),
        (HandoffMark::AckWait, 5),
        (HandoffMark::AckElapsed, 11),
    ] {
        trace.record(mark, Duration::from_millis(millis));
    }
    let returned = |status| SpawnEnd::observed(&Ok(Ok((status, json!("not-loggable")))));
    for (outcome, label) in [
        (SpawnEnd::Unobserved, "Unobserved"),
        (returned(StatusCode::OK), "ReturnedOk"),
        (returned(StatusCode::CONFLICT), "ReturnedNonOk"),
        (SpawnEnd::HttpTimeout, "HttpTimeout"),
        (SpawnEnd::HttpError, "HttpError"),
        (SpawnEnd::Panicked, "Panicked"),
        (SpawnEnd::Cancelled, "Cancelled"),
        (SpawnEnd::JoinWaitElapsed, "JoinWaitElapsed"),
    ] {
        assert_eq!(
            trace.snapshot(outcome).to_string(),
            format!(
                "HANDOFF_FAILURE spawn={label} observed_ms: HttpWait=3 AckWait=5 AckElapsed=11"
            )
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn subject_successor_adopts_spawn_completed_during_body_replacement() {
    use HandoffMark::*;

    let gate = Arc::new(CompletionGate {
        armed: AtomicBool::new(false),
        entered: tokio::sync::Notify::new(),
        release: tokio::sync::Semaphore::new(0),
        child: Mutex::new(None),
    });
    let trace = Arc::new(HandoffTrace::new());
    let runtime_trace = trace.clone();
    let transport = gate.clone();
    let mut f = ConnectedBody::with_model_and_runtime_layer(ManagementModel, move |router| {
        router.layer(axum::middleware::from_fn(
            move |request: axum::extract::Request, next: axum::middleware::Next| {
                let gate = transport.clone();
                let trace = runtime_trace.clone();
                async move {
                    let hold = request.method() == Method::POST
                        && request.uri().path() == "/v1/workers"
                        && gate.armed.swap(false, Ordering::SeqCst);
                    if hold {
                        trace.mark(RuntimeCreate);
                    }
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
                    trace.mark(AckWait);
                    let permit = tokio::time::timeout(DEADLINE, gate.release.acquire()).await;
                    if permit.is_err() {
                        trace.mark(AckElapsed);
                    }
                    permit.expect("bounded ACK gate").unwrap().forget();
                    trace.mark(AckAcquired);
                    Response::from_parts(parts, Body::from(bytes))
                }
            },
        ))
    })
    .await;
    // Drop before the fixture shuts down, on both success and unwind.
    let mut diagnostic = HandoffDiagnostic {
        release: Some(ReleaseCompletion(gate.clone())),
        trace: trace.clone(),
        spawn: SpawnEnd::Unobserved,
    };
    trace.mark(StartParent);
    let (subject, parent) = start_parent(&mut f).await;
    gate.armed.store(true, Ordering::SeqCst);
    let url = f.connected.backend_url.clone();
    let identity = f.connected.identity.clone();
    let source = parent.clone();
    let spawn_trace = trace.clone();
    let mut spawn_task = tokio::spawn(async move {
        spawn_trace.mark(HttpWait);
        let outcome = try_connected_worker_request(
            &url,
            &identity,
            &source,
            "POST",
            &control_path(),
            &child_request("overlap-child"),
        )
        .await;
        spawn_trace.mark(match &outcome {
            Ok(_) => HttpReturned,
            Err(error) if error.is_timeout() => HttpTimeout,
            Err(_) => HttpError,
        });
        outcome
    });
    trace.mark(WaitForGate);
    tokio::time::timeout(DEADLINE, gate.entered.notified())
        .await
        .expect("real child Runtime response before succession");
    trace.mark(GateObserved);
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
    let next = succeed_parent_with_trace(&f, &subject, &parent, Some(&trace)).await;
    trace.mark(CheckOverlap);
    let finished_before_release = spawn_task.is_finished();
    if finished_before_release {
        // Inspect only an already-failed overlap check. Poll once, never wait.
        if let Some(result) = (&mut spawn_task).now_or_never() {
            diagnostic.spawn = SpawnEnd::observed(&result);
        }
    }
    assert!(
        !finished_before_release,
        "spawn completion and normal succession actually overlap"
    );
    trace.mark(ReleaseAck);
    gate.release.add_permits(1);
    trace.mark(JoinSpawn);
    let joined = tokio::time::timeout(DEADLINE, spawn_task).await;
    diagnostic.spawn = match &joined {
        Ok(result) => SpawnEnd::observed(result),
        Err(_) => SpawnEnd::JoinWaitElapsed,
    };
    let (status, result) = joined
        .expect("bounded spawn join")
        .unwrap_or_else(|_| panic!("spawn task did not return"))
        .unwrap_or_else(|_| panic!("spawn HTTP request failed"));
    trace.mark(VerifyAdoption);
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
    trace.mark(ReadBeforeStop);
    let current = f.read(&subject).await;
    trace.mark(StopSuccessor);
    stop_management_body(&f, &subject, current).await;
}
