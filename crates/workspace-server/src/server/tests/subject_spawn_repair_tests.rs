//! Connected recovery after real spawn completion with no current Subject body.
//! The Runtime ACK gate controls timing only: creation, grants, failed connection
//! and owner-initialization repair use production signed HTTP/SQLite paths.
//! Store reopening is not a Server/Runtime process restart; model I/O is scripted.
use super::super::lifecycle_notification::{
    LifecycleFailureFacts, lifecycle_body_turn, lifecycle_child_turn,
};
use super::*;

// Any later assertion still reports the canonical repair facts before fixture
// teardown. Do not expose frozen fingerprints, grant payloads or Session text.
struct SpawnRepairFailureFacts {
    store: Arc<SqliteWorkspaceStore>,
    gate: Arc<CompletionGate>,
    owner_key: String,
}
impl Drop for SpawnRepairFailureFacts {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            return;
        }
        let Some(child) = self.gate.child.lock().ok().and_then(|child| child.clone()) else {
            return;
        };
        let facts = self.store.with_conn(|conn| {
            let registry: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM worker_registry WHERE workspace_id=?1 AND runtime_id=?2 AND worker_id=?3)",rusqlite::params![TEST_WORKSPACE_ID,child.runtime_id,child.worker_id],|r|r.get(0))?;
            let mut stmt = conn.prepare("SELECT state FROM worker_create_reservations WHERE workspace_id=?1 AND runtime_id=?2 AND worker_id=?3 ORDER BY allocation_key LIMIT 2")?;
            let creation = stmt.query_map(rusqlite::params![TEST_WORKSPACE_ID,child.runtime_id,child.worker_id],|r|r.get::<_,String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
            let mut stmt = conn.prepare("SELECT relation,revoked_at IS NOT NULL,continuation_side,continuation_connection_json IS NOT NULL FROM worker_control_grants WHERE workspace_id=?1 AND ((controller_runtime_id=?2 AND controller_worker_id=?3) OR (subject_runtime_id=?2 AND subject_worker_id=?3)) ORDER BY grant_id LIMIT 8")?;
            let grants = stmt.query_map(rusqlite::params![TEST_WORKSPACE_ID,child.runtime_id,child.worker_id],|r|Ok((r.get::<_,String>(0)?,r.get::<_,bool>(1)?,r.get::<_,Option<String>>(2)?,r.get::<_,bool>(3)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
            Ok((registry,creation,grants))
        });
        if let Ok(facts) = facts {
            eprintln!(
                "SPAWN_REPAIR_FAILURE_FACTS registry/creation/grant-revoked-side-receipt={facts:?}"
            );
        }
        if let Ok(owner) = self
            .store
            .management_owner_connection(TEST_WORKSPACE_ID, &self.owner_key)
        {
            eprintln!(
                "SPAWN_REPAIR_FAILURE_FACTS current_owner={:?}",
                owner.map(|owner| (owner.controller, owner.owner_generation))
            );
        }
    }
}

async fn held_completion_fixture() -> (ConnectedBody, Arc<CompletionGate>) {
    let gate = Arc::new(CompletionGate {
        armed: AtomicBool::new(false),
        entered: tokio::sync::Notify::new(),
        release: tokio::sync::Semaphore::new(0),
        child: Mutex::new(None),
    });
    let transport = gate.clone();
    let f = ConnectedBody::with_model_and_runtime_layer(ManagementModel, move |router| {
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
                    assert!(response.status().is_success(), "real Runtime creation");
                    let (parts, body) = response.into_parts();
                    let bytes = to_bytes(body, 2 * 1024 * 1024).await.unwrap();
                    let result: runtime_api::WorkerResponse =
                        serde_json::from_slice(&bytes).unwrap();
                    *gate.child.lock().unwrap() = Some(RuntimeWorkerRef::new(
                        CONNECTED_RUNTIME,
                        result.worker.worker_id.to_string(),
                    ));
                    gate.entered.notify_one();
                    tokio::time::timeout(DEADLINE, gate.release.acquire())
                        .await
                        .expect("bounded creation ACK gate")
                        .unwrap()
                        .forget();
                    Response::from_parts(parts, Body::from(bytes))
                }
            },
        ))
    })
    .await;
    (f, gate)
}

pub(super) fn receipts(
    store: &SqliteWorkspaceStore,
    child: &RuntimeWorkerRef,
) -> Vec<(String, Option<String>, Option<String>, Option<String>)> {
    store.with_conn(|conn| {
        let mut stmt = conn.prepare("SELECT grant_id,continuation_key,continuation_side,continuation_connection_json FROM worker_control_grants WHERE workspace_id=?1 AND ((controller_runtime_id=?2 AND controller_worker_id=?3) OR (subject_runtime_id=?2 AND subject_worker_id=?3)) ORDER BY grant_id")?;
        stmt.query_map(rusqlite::params![TEST_WORKSPACE_ID,child.runtime_id,child.worker_id], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)))?.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
    }).unwrap()
}

pub(super) fn creation(store: &SqliteWorkspaceStore, child: &RuntimeWorkerRef) -> Value {
    store.with_conn(|conn| {
        let mut stmt = conn.prepare("SELECT allocation_key,request_fingerprint,create_fingerprint,state,feature_initialization_json FROM worker_create_reservations WHERE workspace_id=?1 AND runtime_id=?2 AND worker_id=?3 ORDER BY allocation_key")?;
        let rows = stmt.query_map(rusqlite::params![TEST_WORKSPACE_ID,child.runtime_id,child.worker_id], |r| Ok(json!({"allocation":r.get::<_,String>(0)?,"request":r.get::<_,Option<String>>(1)?,"create":r.get::<_,Option<String>>(2)?,"state":r.get::<_,String>(3)?,"initialization":r.get::<_,Option<String>>(4)?})))?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(json!(rows))
    }).unwrap()
}

async fn public_details(
    f: &ConnectedBody,
    source: &RuntimeWorkerRef,
    child: &RuntimeWorkerRef,
) -> (StatusCode, Value) {
    connected_worker_request(
        &f.connected.backend_url,
        &f.connected.identity,
        source,
        "GET",
        &format!(
            "{}/{}/{}",
            control_path(),
            child.runtime_id,
            child.worker_id
        ),
        &Value::Null,
    )
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn subject_owner_initialization_repairs_spawn_saved_while_body_absent() {
    exercise_absent_completion(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn subject_owner_repair_does_not_adopt_explicitly_revoked_unconnected_spawn() {
    exercise_absent_completion(true).await;
}

async fn exercise_absent_completion(revoke_before_repair: bool) {
    let (mut f, gate) = held_completion_fixture().await;
    let _release = ReleaseCompletion(gate.clone());
    let (_facts, workers) = LifecycleFailureFacts::new(&f);
    let (subject, parent) = start_parent(&mut f).await;
    workers.lock().unwrap().push(parent.clone());
    let sibling = spawn(&f, &parent, &child_request("repair-sibling")).await;
    workers.lock().unwrap().push(sibling.clone());
    let sibling_execution = execution(&f, &sibling);
    let sibling_receipts = receipts(&f.connected.api.config_store, &sibling);
    let sibling_grants = [(&parent, &sibling), (&sibling, &parent)].map(|(source, target)| {
        f.connected
            .api
            .store
            .get_active_worker_control_grant(TEST_WORKSPACE_ID, source, target)
            .unwrap()
            .unwrap()
    });
    let policy = open_subjektiv_store(&f.connected.api)
        .unwrap()
        .current_subject_policy(&subject)
        .unwrap()
        .unwrap();
    let owner_key = format!("{}{}", subjektiv::SUBJECT_WORKER_SINGLETON_PREFIX, subject);
    let owner_before = f
        .connected
        .api
        .config_store
        .management_owner_connection(TEST_WORKSPACE_ID, &owner_key)
        .unwrap()
        .unwrap();
    let _repair_failure_facts = SpawnRepairFailureFacts {
        store: f.connected.api.config_store.clone(),
        gate: gate.clone(),
        owner_key: owner_key.clone(),
    };
    let request = child_request("absent-completion-child");
    let url = f.connected.backend_url.clone();
    let identity = f.connected.identity.clone();
    let source = parent.clone();
    let input = request.clone();
    gate.armed.store(true, Ordering::SeqCst);
    let mut spawning = tokio::spawn(async move {
        connected_worker_request(&url, &identity, &source, "POST", &control_path(), &input).await
    });
    tokio::select! {
        entered = tokio::time::timeout(DEADLINE,gate.entered.notified()) => entered.expect("actual Runtime ACK before Backend finalization"),
        response = &mut spawning => panic!("spawn settled before selected boundary: {response:?}"),
    }
    let child = gate.child.lock().unwrap().clone().unwrap();
    workers.lock().unwrap().push(child.clone());
    let issued = execution(&f, &child);
    assert!(!issued.is_null());
    assert!(
        f.connected
            .api
            .store
            .get_worker_registry(TEST_WORKSPACE_ID, &child)
            .unwrap()
            .is_some(),
        "Runtime startup registration precedes the held creation ACK"
    );
    let pending = creation(&f.connected.api.config_store, &child);
    assert_eq!(pending.as_array().unwrap().len(), 1);
    assert_eq!(pending[0]["allocation"], issued["creation_operation_id"]);
    assert_ne!(
        pending[0]["state"], "created",
        "Backend completion is still held"
    );
    assert!(receipts(&f.connected.api.config_store, &child).is_empty());
    let released = f
        .ok(
            "POST",
            &format!("/api/w/{TEST_WORKSPACE_ID}/subjektiv/journal/release"),
            json!({"worker":parent,"operation_id":"repair-release"}),
        )
        .await;
    assert_eq!(released["state"], "disconnected");
    assert!(f.read(&subject).await["current"].is_null());
    assert!(
        f.connected
            .api
            .config_store
            .management_owner_connection(TEST_WORKSPACE_ID, &owner_key)
            .unwrap()
            .is_none()
    );
    assert!(
        !spawning.is_finished(),
        "normal release overlaps real spawn completion"
    );
    let count_while_absent = f.worker_count();
    assert_eq!(count_while_absent, 3);
    gate.release.add_permits(1);
    let (status, failed) = tokio::time::timeout(DEADLINE, spawning)
        .await
        .unwrap()
        .unwrap();
    // Emit bounded canonical facts before any assertion can discard the fixture.
    // Hashes, Session contents, policy bodies and signing material stay private.
    let saved_creation = creation(&f.connected.api.config_store, &child);
    let unbound = receipts(&f.connected.api.config_store, &child);
    eprintln!(
        "SPAWN_COMPLETION_FACTS http={} creation_rows={} creation_state={} grant_rows={} connected_rows={} registry={} current_absent={} worker_count={}",
        status.as_u16(),
        saved_creation.as_array().unwrap().len(),
        saved_creation[0]["state"],
        unbound.len(),
        unbound
            .iter()
            .filter(|(_, _, _, receipt)| receipt.is_some())
            .count(),
        f.connected
            .api
            .store
            .get_worker_registry(TEST_WORKSPACE_ID, &child)
            .unwrap()
            .is_some(),
        f.read(&subject).await["current"].is_null(),
        f.worker_count(),
    );
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "connection refusal is not creation success: {failed}"
    );
    assert!(
        failed
            .to_string()
            .contains("Management owner has no current live allocation"),
        "classify actual failed connection: {failed}"
    );
    assert!(
        f.read(&subject).await["current"].is_null(),
        "completion cannot silently start a body"
    );
    assert_eq!(f.worker_count(), count_while_absent);
    assert!(
        f.connected
            .api
            .store
            .get_worker_registry(TEST_WORKSPACE_ID, &child)
            .unwrap()
            .is_some()
    );
    assert_eq!(saved_creation.as_array().unwrap().len(), 1);
    assert_eq!(saved_creation[0]["state"], "created");
    assert_eq!(
        saved_creation[0]["allocation"],
        issued["creation_operation_id"]
    );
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
    assert_eq!(forward.operation_id, "absent-completion-child");
    assert_eq!(forward.controller, parent);
    assert_eq!(reply.permissions, vec!["notify"]);
    assert_eq!(unbound.len(), 2);
    assert!(
        unbound
            .iter()
            .all(|(_, key, side, receipt)| key.is_none() && side.is_none() && receipt.is_none()),
        "saved grants are not a completed connection"
    );
    let reopened = SqliteWorkspaceStore::open(&f.connected.api.config.database_path).unwrap();
    assert_eq!(creation(&reopened, &child), saved_creation);
    assert_eq!(receipts(&reopened, &child), unbound);
    assert_eq!(execution(&f, &child), issued);
    let (status, denied) = public_details(&f, &parent, &child).await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "unbound saved relation cannot restore released body: {denied}"
    );
    let (status, denied) = connected_worker_request(
        &f.connected.backend_url,
        &f.connected.identity,
        &parent,
        "POST",
        &control_path(),
        &request,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "exact old-body retry is still a new unauthorized request: {denied}"
    );
    assert_eq!(f.worker_count(), count_while_absent);
    let mut expected_forward = forward.clone();
    if revoke_before_repair {
        assert!(
            f.connected
                .api
                .store
                .revoke_worker_control_grant(
                    TEST_WORKSPACE_ID,
                    &forward.grant_id,
                    "explicit-before-repair"
                )
                .unwrap()
        );
        expected_forward = f
            .connected
            .api
            .store
            .get_worker_control_grant(TEST_WORKSPACE_ID, &forward.grant_id)
            .unwrap()
            .unwrap();
        assert!(expected_forward.revoked_at.is_some());
    }
    eprintln!(
        "SPAWN_REPAIR_FACTS revoked={revoke_before_repair} actual Runtime ACK/release overlap; no owner at completion; public403 exact missing-live-allocation; child registry/created/core+two grants saved but receipts absent; reopened same; no implicit start; oldP Details/replay401"
    );

    let start = absent_start("repair-successor");
    f.mutate(&subject, "/start", start.clone()).await;
    let current = f.read(&subject).await;
    let next = RuntimeWorkerRef::new(
        CONNECTED_RUNTIME,
        current["current"]["worker_id"].as_str().unwrap(),
    );
    assert_ne!(next, parent);
    workers.lock().unwrap().push(next.clone());
    let owner_after = reopened
        .management_owner_connection(TEST_WORKSPACE_ID, &owner_key)
        .unwrap()
        .unwrap();
    assert_eq!(owner_after.controller, next);
    assert_eq!(
        owner_after.owner_generation,
        owner_before.owner_generation + 1
    );
    f.mutate(&subject, "/start", start).await;
    assert_eq!(f.read(&subject).await["current"], current["current"]);
    assert_eq!(f.worker_count(), count_while_absent + 1);
    assert_eq!(
        creation(&reopened, &child),
        saved_creation,
        "repair cannot allocate another child or rewrite creation evidence"
    );
    let repaired = receipts(&reopened, &child);
    if revoke_before_repair {
        assert_eq!(
            repaired, unbound,
            "revoked unconnected relation must stay unconnected, including its reply"
        );
        assert!(
            reopened
                .get_active_worker_control_grant(TEST_WORKSPACE_ID, &next, &child)
                .unwrap()
                .is_none()
        );
        assert!(
            reopened
                .get_active_worker_control_grant(TEST_WORKSPACE_ID, &child, &next)
                .unwrap()
                .is_none()
        );
    } else {
        assert_eq!(repaired.len(), 2);
        for (_, key, side, receipt) in &repaired {
            assert_eq!(key.as_deref(), Some(owner_key.as_str()));
            assert!(matches!(side.as_deref(), Some("controller" | "recipient")));
            let connection: worker::feature::contracts::WorkerManagementConnection =
                serde_json::from_str(receipt.as_deref().unwrap()).unwrap();
            assert_eq!(connection.controller, next);
            assert_eq!(connection.owner_generation, owner_after.owner_generation);
            assert_eq!(connection.allocation_key, owner_after.allocation_key);
            assert_eq!(connection.spawn_grant_id, forward.grant_id);
        }
        assert_eq!(
            reopened
                .get_active_worker_control_grant(TEST_WORKSPACE_ID, &next, &child)
                .unwrap()
                .unwrap()
                .grant_id,
            forward.grant_id
        );
        assert_eq!(
            reopened
                .get_active_worker_control_grant(TEST_WORKSPACE_ID, &child, &next)
                .unwrap()
                .unwrap()
                .grant_id,
            reply.grant_id
        );
    }
    assert_eq!(
        reopened
            .get_worker_control_grant(TEST_WORKSPACE_ID, &forward.grant_id)
            .unwrap(),
        Some(expected_forward.clone())
    );
    assert_eq!(
        reopened
            .get_worker_control_grant(TEST_WORKSPACE_ID, &reply.grant_id)
            .unwrap(),
        Some(reply.clone())
    );
    assert_eq!(receipts(&reopened, &sibling), sibling_receipts);
    for grant in sibling_grants {
        assert_eq!(
            reopened
                .get_worker_control_grant(TEST_WORKSPACE_ID, &grant.grant_id)
                .unwrap(),
            Some(grant)
        );
    }
    assert_eq!(execution(&f, &sibling), sibling_execution);
    assert_eq!(execution(&f, &child), issued);
    assert!(
        reopened
            .get_active_worker_control_grant(TEST_WORKSPACE_ID, &parent, &sibling)
            .unwrap()
            .is_none()
    );
    let (status, detail) = public_details(&f, &next, &child).await;
    assert_eq!(
        status,
        if revoke_before_repair {
            StatusCode::NOT_FOUND
        } else {
            StatusCode::OK
        },
        "{detail}"
    );
    let list = public_list(&f, &next).await;
    let ids: Vec<_> = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["subject"]["worker_id"].as_str().unwrap())
        .collect();
    assert!(ids.contains(&sibling.worker_id.as_str()));
    assert_eq!(
        ids.contains(&child.worker_id.as_str()),
        !revoke_before_repair
    );
    let target = if revoke_before_repair {
        &sibling
    } else {
        &child
    };
    lifecycle_child_turn(&mut f, &next, target, "REPAIRED_OWNER_INPUT").await;
    let (status,capture) = connected_worker_request(&f.connected.backend_url,&f.connected.identity,&next,"POST",&format!("/api/w/{TEST_WORKSPACE_ID}/worker-observation/session"),&json!({"kind":"runtime_worker","runtime_id":target.runtime_id,"worker_id":target.worker_id})).await;
    assert_eq!(status, StatusCode::OK, "{capture}");
    assert!(capture.to_string().contains("REPAIRED_OWNER_INPUT"));
    if revoke_before_repair {
        let (status, denied) = connected_worker_request(
            &f.connected.backend_url,
            &f.connected.identity,
            &next,
            "POST",
            &format!(
                "{}/{}/{}/input",
                control_path(),
                child.runtime_id,
                child.worker_id
            ),
            &json!({"content":"MUST_NOT_REVIVE_UNCONNECTED"}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{denied}");
    }
    let (status,accepted) = connected_worker_request(&f.connected.backend_url,&f.connected.identity,target,"POST",&format!("{}/{}/{}/input",control_path(),next.runtime_id,next.worker_id),&json!({"kind":"notify","content":"REPAIRED_CHILD_REPLY","submission_request_id":"repair-reply"})).await;
    assert_eq!(status, StatusCode::OK, "{accepted}");
    assert_eq!(accepted["disposition"], "accepted");
    let conversation = f
        .ok(
            "POST",
            &format!("/api/w/{TEST_WORKSPACE_ID}/chat/conversations"),
            json!({"operation_id":"repair-conversation","subject_id":subject}),
        )
        .await;
    let messages = format!(
        "/api/w/{TEST_WORKSPACE_ID}/chat/conversations/{}/messages",
        conversation["id"].as_str().unwrap()
    );
    let model_input =
        lifecycle_body_turn(&mut f, &messages, &next, "REPAIRED_EXPLICIT_BODY_TURN").await;
    assert!(model_input.contains("REPAIRED_CHILD_REPLY"));
    // Reconnect through another exact start after real control/reply; receipts
    // and issuance remain canonical rather than being regenerated by use.
    f.mutate(&subject, "/start", absent_start("repair-successor"))
        .await;
    assert_eq!(receipts(&reopened, &child), repaired);
    assert_eq!(creation(&reopened, &child), saved_creation);
    assert_eq!(
        reopened
            .get_worker_control_grant(TEST_WORKSPACE_ID, &forward.grant_id)
            .unwrap(),
        Some(expected_forward)
    );
    assert_eq!(execution(&f, &child), issued);
    assert_eq!(
        open_subjektiv_store(&f.connected.api)
            .unwrap()
            .current_subject_policy(&subject)
            .unwrap()
            .unwrap(),
        policy
    );
    eprintln!(
        "SPAWN_REPAIR_FACTS revoked={revoke_before_repair} normal successor owner-init/start replay converges; one child/allocation, original grant+reply/core/ceiling immutable, receipt replay stable; revoked direction unadopted; public List/Details/Input/Session and reply actual model turn on allowed child; sibling intact; policy unchanged; reopened Store only, not process restart"
    );
    let current = f.read(&subject).await;
    stop_management_body(&f, &subject, current).await;
}
