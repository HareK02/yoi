//! Public stopped Remove/retention races with normal Subject succession. Signed
//! HTTP, real Runtime retention and Backend commit remain production code. Only
//! model I/O and the timing of a retention request/its real result are gated.
//! No direct registry deletion, retention-policy relaxation or live cleanup.
use super::super::active_control::{
    removal_operations, remove_fixture_worker, remove_fixture_worker_at, retention_policy,
};
use super::super::lifecycle_notification::{
    LifecycleFailureFacts, lifecycle_child_turn, lifecycle_entries, lifecycle_input_completed,
    lifecycle_input_fence,
};
use super::*;
use crate::retention::WorkerRemovalPlanState;

#[derive(Clone, Copy, Debug)]
enum Boundary {
    BeforeRuntimeExecution,
    AfterRuntimeExecution,
}

struct RetentionGate {
    boundary: Boundary,
    target: Mutex<Option<String>>,
    armed: AtomicBool,
    entered: tokio::sync::Notify,
    release: tokio::sync::Semaphore,
    result: Mutex<Option<runtime_api::WorkerRetentionExecutionResult>>,
}
struct ReleaseRetention(Arc<RetentionGate>);
impl Drop for ReleaseRetention {
    fn drop(&mut self) {
        self.0.release.add_permits(1);
    }
}
impl RetentionGate {
    async fn wait(&self) {
        self.entered.notify_one();
        tokio::time::timeout(DEADLINE, self.release.acquire())
            .await
            .expect("bounded retention transport gate")
            .unwrap()
            .forget();
    }
}

async fn details(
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
async fn subject_successor_connects_while_public_remove_waits_to_execute_retention() {
    exercise_public_remove_succession(Boundary::BeforeRuntimeExecution).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn subject_successor_connects_after_runtime_removal_before_backend_commit() {
    exercise_public_remove_succession(Boundary::AfterRuntimeExecution).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn subject_successor_keeps_children_after_old_parent_public_cleanup_refusal() {
    let mut f = ConnectedBody::with_model(ManagementModel).await;
    let (_facts, workers) = LifecycleFailureFacts::new(&f);
    let (subject, parent) = start_parent(&mut f).await;
    workers.lock().unwrap().push(parent.clone());
    let mut children = Vec::new();
    for operation in [
        "old-parent-child",
        "old-parent-sibling",
        "old-parent-revoked",
    ] {
        let child = spawn(&f, &parent, &child_request(operation)).await;
        workers.lock().unwrap().push(child.clone());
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
        let core = execution(&f, &child);
        children.push((child, forward, reply, core));
    }
    let policy = retention_policy(&f);
    let subject_store = open_subjektiv_store(&f.connected.api).unwrap();
    let subject_policy = subject_store.current_subject_policy(&subject).unwrap();
    // Release reserves the live Controller's Journal writer; stopping it first
    // cannot supply that proof. Succession does not imply physical termination.
    assert_eq!(removal_operations(&f, &parent), 0);
    assert!(
        f.connected
            .api
            .store
            .get_worker_registry(TEST_WORKSPACE_ID, &parent)
            .unwrap()
            .is_some()
    );
    let next = succeed_parent(&f, &subject, &parent).await;
    workers.lock().unwrap().push(next.clone());
    assert!(
        subject_store
            .journal_worker_was_released(&subject, &parent.runtime_id, &parent.worker_id)
            .unwrap()
    );
    let released = f
        .connected
        .api
        .config_store
        .get_subject_release_input_handoff(TEST_WORKSPACE_ID, &parent)
        .unwrap()
        .expect("normal release retains its Journal input responsibility");
    assert!(released.released && released.handoff.handoff_status.terminal());

    let revoked = &children[2];
    assert!(
        f.connected
            .api
            .store
            .revoke_worker_control_grant(
                TEST_WORKSPACE_ID,
                &revoked.1.grant_id,
                "explicit-before-old-parent-retention"
            )
            .unwrap()
    );
    let revoked_grant = f
        .connected
        .api
        .store
        .get_worker_control_grant(TEST_WORKSPACE_ID, &revoked.1.grant_id)
        .unwrap()
        .unwrap();
    let receipts = |store: &SqliteWorkspaceStore| {
        store.with_conn(|conn| {
            let mut stmt = conn.prepare("SELECT grant_id,continuation_key,continuation_side,continuation_connection_json FROM worker_control_grants WHERE workspace_id=?1 ORDER BY grant_id")?;
            stmt.query_map([TEST_WORKSPACE_ID], |row| Ok((row.get::<_,String>(0)?, row.get::<_,Option<String>>(1)?, row.get::<_,Option<String>>(2)?, row.get::<_,Option<String>>(3)?)))?
                .collect::<rusqlite::Result<Vec<_>>>().map_err(crate::Error::from)
        }).unwrap()
    };
    let connected_receipts = receipts(&f.connected.api.config_store);
    assert_eq!(connected_receipts.len(), 6);
    assert!(
        connected_receipts
            .iter()
            .all(|row| row.1.is_some() && row.2.is_some() && row.3.is_some())
    );
    // Child management never grants P2 control over the old parent itself.
    let (status, denied) = remove_fixture_worker(&f, &next, &parent).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{denied}");
    assert_eq!(removal_operations(&f, &parent), 0);
    let (status, denied) = details(&f, &parent, &children[0].0).await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "released P must remain fenced: {denied}"
    );

    let cleanup = format!("/api/w/{TEST_WORKSPACE_ID}/runtimes/{CONNECTED_RUNTIME}");
    let preview = f
        .ok("GET", &format!("{cleanup}/cleanup-plan"), Value::Null)
        .await;
    let candidate = preview["workers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["runtime_worker_id"] == parent.worker_id)
        .unwrap();
    assert!(
        candidate["blocking_reason"].is_null(),
        "no protection may be bypassed: {candidate}"
    );
    assert_eq!(candidate["pinned"], false);
    eprintln!(
        "OLD_PARENT_RETENTION_FACTS normal live Journal release terminal; P2 start/replay connected6; P2 old-P Remove404/no intent; old-P Details401; Browser cleanup preview unblocked/unpinned does not certify stopped"
    );
    let old_runtime = f.connected.api.runtime.worker(&parent).unwrap();
    assert!(
        old_runtime.state.eq_ignore_ascii_case("idle"),
        "release is not Stop: {old_runtime:?}"
    );
    let (status, removed) = f
        .request(
            "POST",
            &format!("{cleanup}/cleanup-executions"),
            json!({
                "batch_id":uuid::Uuid::new_v4().to_string(),
                "expected_plan_digest":preview["digest"],
                "worker_target_ids":[candidate["target_id"]],
                "workdir_target_ids":[],"confirm_dirty_discard_target_ids":[]
            }),
        )
        .await;
    eprintln!("OLD_PARENT_RETENTION_RESULT http={status} result={removed}");
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "the cleanup adapter preserves a concrete refusal: {removed}"
    );
    let diagnostic = removed["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["code"] == "workspace_cleanup_worker_removal_rejected")
        .unwrap_or_else(|| {
            panic!("wrong cleanup failure, not the stopped precondition: {removed}")
        });
    assert!(
        diagnostic["message"]
            .as_str()
            .unwrap()
            .contains("worker_not_stopped"),
        "{removed}"
    );
    assert!(
        removed.get("results").is_none(),
        "no deleted/held/waiting result may be invented"
    );
    let reopened = SqliteWorkspaceStore::open(&f.connected.api.config.database_path).unwrap();
    assert!(
        reopened
            .recover_worker_removal_plan(TEST_WORKSPACE_ID, &parent)
            .unwrap()
            .is_none()
    );
    assert_eq!(removal_operations(&f, &parent), 0);
    assert!(
        reopened
            .worker_tombstone(TEST_WORKSPACE_ID, &parent)
            .unwrap()
            .is_none()
    );
    assert!(
        reopened
            .get_worker_registry(TEST_WORKSPACE_ID, &parent)
            .unwrap()
            .is_some()
    );
    assert_eq!(
        f.connected.api.runtime.worker(&parent).unwrap().state,
        old_runtime.state
    );
    assert_eq!(
        receipts(&reopened),
        connected_receipts,
        "refused cleanup must preserve connected relations and receipts"
    );
    assert_eq!(
        reopened
            .get_subject_release_input_handoff(TEST_WORKSPACE_ID, &parent)
            .unwrap()
            .unwrap(),
        released
    );
    f.mutate(&subject, "/start", absent_start("boundary-successor"))
        .await;
    assert_eq!(
        f.read(&subject).await["current"]["worker_id"],
        next.worker_id
    );
    assert_eq!(
        receipts(&reopened),
        connected_receipts,
        "owner replay after refused old-P cleanup must not reissue"
    );
    let list = public_list(&f, &next).await;
    let ids: std::collections::BTreeSet<_> = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["subject"]["worker_id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        [&children[0].0.worker_id, &children[1].0.worker_id]
            .into_iter()
            .map(String::as_str)
            .collect()
    );
    for (i, (child, forward, reply, core)) in children.iter().enumerate() {
        assert!(
            reopened
                .get_worker_registry(TEST_WORKSPACE_ID, child)
                .unwrap()
                .is_some()
        );
        assert_eq!(execution(&f, child), *core);
        assert_eq!(
            reopened
                .get_worker_control_grant(TEST_WORKSPACE_ID, &reply.grant_id)
                .unwrap(),
            Some(reply.clone())
        );
        assert_eq!(
            reopened
                .get_worker_control_grant(TEST_WORKSPACE_ID, &forward.grant_id)
                .unwrap(),
            Some(if i == 2 {
                revoked_grant.clone()
            } else {
                forward.clone()
            })
        );
        let (status, value) = details(&f, &next, child).await;
        assert_eq!(
            status,
            if i == 2 {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::OK
            },
            "{value}"
        );
        assert_eq!(removal_operations(&f, child), 0);
    }
    let (status, denied) = connected_worker_request(
        &f.connected.backend_url,
        &f.connected.identity,
        &next,
        "POST",
        &format!(
            "{}/{}/{}/input",
            control_path(),
            revoked.0.runtime_id,
            revoked.0.worker_id
        ),
        &json!({"content":"MUST_NOT_REVIVE_AFTER_PARENT_CLEANUP_REFUSAL"}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{denied}");
    let (status, denied) = remove_fixture_worker(&f, &parent, &children[0].0).await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "retained old-P delayed mutation: {denied}"
    );
    for (i, (child, ..)) in children[..2].iter().enumerate() {
        lifecycle_child_turn(&mut f, &next, child, "CHILD_SURVIVES_OLD_PARENT_RETENTION").await;
        let (status, capture) = connected_worker_request(
            &f.connected.backend_url, &f.connected.identity, &next, "POST",
            &format!("/api/w/{TEST_WORKSPACE_ID}/worker-observation/session"),
            &json!({"kind":"runtime_worker","runtime_id":child.runtime_id,"worker_id":child.worker_id})
        ).await;
        assert_eq!(status, StatusCode::OK, "{capture}");
        assert!(
            capture
                .to_string()
                .contains("CHILD_SURVIVES_OLD_PARENT_RETENTION")
        );
        // Force the valid Notify-before-next-explicit-input schedule. The old
        // FIFO oracle would consume this request as a later child/body input.
        let reply_fence = lifecycle_input_fence(&f, &next);
        let after_reply = reply_fence.model_after;
        let mut reply_events = f.connected.runtime.subscribe_worker_observation().unwrap();
        let (status, accepted) = connected_worker_request(
            &f.connected.backend_url, &f.connected.identity, child, "POST",
            &format!("{}/{}/{}/input", control_path(), next.runtime_id, next.worker_id),
            &json!({"kind":"notify","content":format!("REPLY_AFTER_OLD_PARENT_CLEANUP_REFUSAL_{i}"),"submission_request_id":format!("old-parent-reply-{i}")})
        ).await;
        assert_eq!(status, StatusCode::OK, "{accepted}");
        assert_eq!(accepted["disposition"], "accepted");
        // Exact replay is a deliberate idempotency probe, not recovery/retry.
        // Canonical inspection below must still find just one delivered item.
        let (status, _) = connected_worker_request(
            &f.connected.backend_url, &f.connected.identity, child, "POST",
            &format!("{}/{}/{}/input", control_path(), next.runtime_id, next.worker_id),
            &json!({"kind":"notify","content":format!("REPLY_AFTER_OLD_PARENT_CLEANUP_REFUSAL_{i}"),"submission_request_id":format!("old-parent-reply-{i}")})
        ).await;
        assert_eq!(status, StatusCode::OK);
        lifecycle_input_completed(
            &mut f,
            &mut reply_events,
            &next,
            &format!("REPLY_AFTER_OLD_PARENT_CLEANUP_REFUSAL_{i}"),
            reply_fence,
            protocol::InvokeKind::Notify,
        )
        .await;
        let queued = f.inputs.since(after_reply);
        assert!(!queued.is_empty());
        assert!(
            !queued[0]
                .text()
                .contains("EXPLICIT_BODY_AFTER_OLD_PARENT_CLEANUP_REFUSAL")
        );
        assert!(
            !queued[0]
                .text()
                .contains("CHILD_SURVIVES_OLD_PARENT_RETENTION")
        );
        eprintln!(
            "NOTIFY_INPUT_SELECTION_FACTS reply={i} notify_before_explicit=true old_fifo_marker_oracle=false retained_requests={}",
            queued.len()
        );
    }
    let conversation = f
        .ok(
            "POST",
            &format!("/api/w/{TEST_WORKSPACE_ID}/chat/conversations"),
            json!({"operation_id":"old-parent-reply-conversation","subject_id":subject}),
        )
        .await;
    let messages = format!(
        "/api/w/{TEST_WORKSPACE_ID}/chat/conversations/{}/messages",
        conversation["id"].as_str().unwrap()
    );
    let model_input = lifecycle_body_turn(
        &mut f,
        &messages,
        &next,
        "EXPLICIT_BODY_AFTER_OLD_PARENT_CLEANUP_REFUSAL",
    )
    .await;
    for i in 0..2 {
        assert!(model_input.contains(&format!("REPLY_AFTER_OLD_PARENT_CLEANUP_REFUSAL_{i}")));
    }
    for (recipient, expected) in [(&next, 1), (&parent, 0)] {
        let (_, entries) = lifecycle_entries(&f, recipient);
        for i in 0..2 {
            let marker = format!("REPLY_AFTER_OLD_PARENT_CLEANUP_REFUSAL_{i}");
            let count = entries.iter().filter(|entry| matches!(entry,
                session_store::LogEntry::AnnotatedSystemItem { entry, .. }
                if matches!(&entry.item, session_store::SystemItem::Notification { message, .. } if message.contains(&marker))
            )).count();
            assert_eq!(
                count, expected,
                "reply {i} must be committed once only to the successor"
            );
        }
    }
    assert_eq!(retention_policy(&f), policy);
    assert_eq!(
        subject_store.current_subject_policy(&subject).unwrap(),
        subject_policy
    );
    assert_eq!(receipts(&reopened), connected_receipts);
    eprintln!(
        "OLD_PARENT_RETENTION_FACTS P2 old-P Remove404/no authority; Browser cleanup400/workspace_cleanup_worker_removal_rejected/worker_not_stopped; no removal plan/tombstone/Runtime termination; reopened registry and all6 original-P issuance/receipts preserved; P2 List2/Details/control/Session/reply/model consumed; revoked Details/Input404; delayed old-P401; child core/ceiling, sibling, policies and Journal release responsibility unchanged"
    );
    let current = f.read(&subject).await;
    stop_management_body(&f, &subject, current).await;
}

async fn exercise_public_remove_succession(boundary: Boundary) {
    let gate = Arc::new(RetentionGate {
        boundary,
        target: Mutex::new(None),
        armed: AtomicBool::new(false),
        entered: tokio::sync::Notify::new(),
        release: tokio::sync::Semaphore::new(0),
        result: Mutex::new(None),
    });
    let transport = gate.clone();
    let mut f = ConnectedBody::with_model_and_runtime_layer(ManagementModel, move |router| {
        router.layer(axum::middleware::from_fn(
            move |request: axum::extract::Request, next: axum::middleware::Next| {
                let gate = transport.clone();
                async move {
                    let matches = request.method() == Method::POST
                        && gate.target.lock().unwrap().as_deref() == Some(request.uri().path());
                    let hold = matches && gate.armed.swap(false, Ordering::SeqCst);
                    if hold && matches!(gate.boundary, Boundary::BeforeRuntimeExecution) {
                        gate.wait().await;
                    }
                    let response = next.run(request).await;
                    if !hold {
                        return response;
                    }
                    assert!(
                        response.status().is_success(),
                        "actual Runtime retention execution must succeed"
                    );
                    let (parts, body) = response.into_parts();
                    let bytes = to_bytes(body, 2 * 1024 * 1024).await.unwrap();
                    let result: runtime_api::WorkerRetentionExecutionResult =
                        serde_json::from_slice(&bytes).unwrap();
                    assert!(result.source_removed);
                    assert!(
                        result.archive.is_some(),
                        "normal retention must archive, not silently purge"
                    );
                    *gate.result.lock().unwrap() = Some(result);
                    if matches!(gate.boundary, Boundary::AfterRuntimeExecution) {
                        gate.wait().await;
                    }
                    Response::from_parts(parts, Body::from(bytes))
                }
            },
        ))
    })
    .await;
    let _release = ReleaseRetention(gate.clone());
    let (_facts, workers) = LifecycleFailureFacts::new(&f);
    let (subject, parent) = start_parent(&mut f).await;
    workers.lock().unwrap().push(parent.clone());
    let child = spawn(&f, &parent, &child_request("remove-race-child")).await;
    let sibling = spawn(&f, &parent, &child_request("remove-race-sibling")).await;
    let revoked_child = spawn(&f, &parent, &child_request("remove-race-revoked")).await;
    workers
        .lock()
        .unwrap()
        .extend([child.clone(), sibling.clone(), revoked_child.clone()]);
    lifecycle_child_turn(&mut f, &parent, &child, "RETAIN_THIS_CHILD_TURN").await;
    let mut issuance = Vec::new();
    for target in [&child, &sibling, &revoked_child] {
        let forward = f
            .connected
            .api
            .store
            .get_active_worker_control_grant(TEST_WORKSPACE_ID, &parent, target)
            .unwrap()
            .unwrap();
        let reply = f
            .connected
            .api
            .store
            .get_active_worker_control_grant(TEST_WORKSPACE_ID, target, &parent)
            .unwrap()
            .unwrap();
        issuance.push((forward, reply, execution(&f, target)));
    }
    let policy = retention_policy(&f);
    let (status, stopped) = connected_worker_request(
        &f.connected.backend_url,
        &f.connected.identity,
        &parent,
        "POST",
        &format!(
            "{}/{}/{}/stop",
            control_path(),
            child.runtime_id,
            child.worker_id
        ),
        &json!({"reason":"stop isolated retention-race child"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{stopped}");
    assert_eq!(stopped["state"], "accepted");
    let (status, stopped) = details(&f, &parent, &child).await;
    assert_eq!(status, StatusCode::OK, "{stopped}");
    assert_eq!(stopped["state"], "stopped");
    assert_eq!(removal_operations(&f, &child), 0, "Stop is not Remove");
    assert!(
        f.connected
            .api
            .store
            .get_worker_registry(TEST_WORKSPACE_ID, &child)
            .unwrap()
            .is_some()
    );
    assert!(
        f.connected
            .api
            .config_store
            .worker_tombstone(TEST_WORKSPACE_ID, &child)
            .unwrap()
            .is_none()
    );
    assert!(
        f.connected
            .api
            .store
            .revoke_worker_control_grant(
                TEST_WORKSPACE_ID,
                &issuance[2].0.grant_id,
                "explicit-before-remove-race"
            )
            .unwrap()
    );
    let revoked = f
        .connected
        .api
        .store
        .get_worker_control_grant(TEST_WORKSPACE_ID, &issuance[2].0.grant_id)
        .unwrap()
        .unwrap();
    let other_subject = f.subject("remove-race-other-subject").await;
    f.mutate(
        &other_subject,
        "/start",
        absent_start("remove-race-other-start"),
    )
    .await;
    let current = f.read(&other_subject).await;
    let other = RuntimeWorkerRef::new(
        CONNECTED_RUNTIME,
        current["current"]["worker_id"].as_str().unwrap(),
    );
    workers.lock().unwrap().push(other.clone());
    let (status, denied) = remove_fixture_worker(&f, &other, &child).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "other Subject lacks directional grant: {denied}"
    );
    assert_eq!(removal_operations(&f, &child), 0);

    *gate.target.lock().unwrap() =
        Some(format!("/v1/workers/{}/retention/execute", child.worker_id));
    gate.armed.store(true, Ordering::SeqCst);
    let url = f.connected.backend_url.clone();
    let identity = f.connected.identity.clone();
    let source = parent.clone();
    let target = child.clone();
    let mut removing =
        tokio::spawn(
            async move { remove_fixture_worker_at(&url, &identity, &source, &target).await },
        );
    tokio::select! {
        entered = tokio::time::timeout(DEADLINE, gate.entered.notified()) => entered.expect("public Remove must reach the real retention boundary"),
        response = &mut removing => panic!("Remove settled before reaching the selected boundary: {response:?}"),
    }
    let pending = f
        .connected
        .api
        .config_store
        .recover_worker_removal_plan(TEST_WORKSPACE_ID, &child)
        .unwrap()
        .unwrap();
    assert_eq!(pending.state, WorkerRemovalPlanState::Executing);
    assert!(pending.blockers.is_empty());
    assert_eq!(removal_operations(&f, &child), 1);
    assert!(
        f.connected
            .api
            .config_store
            .worker_tombstone(TEST_WORKSPACE_ID, &child)
            .unwrap()
            .is_none()
    );
    assert!(
        f.connected
            .api
            .store
            .get_worker_registry(TEST_WORKSPACE_ID, &child)
            .unwrap()
            .is_some()
    );
    assert_eq!(execution(&f, &child), issuance[0].2);
    let next = succeed_parent(&f, &subject, &parent).await;
    workers.lock().unwrap().push(next.clone());
    assert!(
        !removing.is_finished(),
        "normal successor connection must finish while public Remove is held"
    );
    assert_eq!(
        f.connected
            .api
            .config_store
            .recover_worker_removal_plan(TEST_WORKSPACE_ID, &child)
            .unwrap()
            .unwrap(),
        pending,
        "owner connection must not claim the in-flight removal completed"
    );
    for (i, target) in [&child, &sibling].into_iter().enumerate() {
        assert_eq!(
            f.connected
                .api
                .store
                .get_active_worker_control_grant(TEST_WORKSPACE_ID, &next, target)
                .unwrap()
                .unwrap()
                .grant_id,
            issuance[i].0.grant_id
        );
        assert_eq!(
            f.connected
                .api
                .store
                .get_worker_control_grant(TEST_WORKSPACE_ID, &issuance[i].0.grant_id)
                .unwrap()
                .unwrap(),
            issuance[i].0
        );
        assert_eq!(execution(&f, target), issuance[i].2);
    }
    match boundary {
        Boundary::BeforeRuntimeExecution => {
            assert!(gate.result.lock().unwrap().is_none());
            let (status, detail) = details(&f, &next, &child).await;
            assert_eq!(status, StatusCode::OK, "{detail}");
            assert_eq!(detail["state"], "stopped");
            let list = public_list(&f, &next).await;
            assert_eq!(list["items"].as_array().unwrap().len(), 2);
        }
        Boundary::AfterRuntimeExecution => {
            let result = gate.result.lock().unwrap().clone().unwrap();
            assert!(result.source_removed);
            assert_eq!(result.operation_id, pending.operation_id);
            assert_eq!(result.input_fingerprint, pending.input_fingerprint);
            let (status, detail) = details(&f, &next, &child).await;
            assert_eq!(
                status,
                StatusCode::NOT_FOUND,
                "real Runtime is missing, not stopped/removed-in-Backend: {detail}"
            );
            let (status, list) = connected_worker_request(
                &f.connected.backend_url,
                &f.connected.identity,
                &next,
                "GET",
                &control_path(),
                &Value::Null,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{list}");
            let items = list["items"].as_array().unwrap();
            assert_eq!(
                items.len(),
                2,
                "retain the uncommitted child and live peer: {list}"
            );
            for (target, expected) in [(&child, "unavailable"), (&sibling, "idle")] {
                let item = items
                    .iter()
                    .find(|item| item["subject"]["worker_id"] == target.worker_id)
                    .unwrap();
                assert_eq!(item["subject"]["runtime_id"], target.runtime_id);
                assert_eq!(item["state"], expected, "{list}");
            }
        }
    }
    let (status, denied) = remove_fixture_worker(&f, &parent, &sibling).await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "released old-P request cannot act: {denied}"
    );
    let (status, denied) = remove_fixture_worker(&f, &next, &revoked_child).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "explicitly revoked grant must not revive in successor: {denied}"
    );
    assert_eq!(removal_operations(&f, &revoked_child), 0);
    assert_eq!(removal_operations(&f, &sibling), 0);
    assert_eq!(
        f.connected
            .api
            .store
            .get_worker_control_grant(TEST_WORKSPACE_ID, &revoked.grant_id)
            .unwrap()
            .unwrap(),
        revoked
    );
    eprintln!(
        "REMOVE_SUCCESSION_FACTS boundary={boundary:?} real public Remove executing/registry present/tombstone absent; normal release/P2/start replay completed while removal held; oldP401/otherSubject404/revoked404; no denied removal intents; runtime/Backend completion distinguished"
    );

    gate.release.add_permits(1);
    let (status, value) = tokio::time::timeout(DEADLINE, removing)
        .await
        .unwrap()
        .unwrap();
    let removed: server_api::WorkerRemoveResponse = serde_json::from_value(value.clone())
        .unwrap_or_else(|error| {
            panic!("actual Remove response cannot be classified: HTTP{status} {value}: {error}")
        });
    assert_eq!(
        status,
        StatusCode::OK,
        "saved/held/unknown is not removed: {value}"
    );
    assert!(
        removed.removed,
        "saved/held/unknown must remain explicit, never retry automatically: {value}"
    );
    assert!(removed.state.is_none() && removed.phase.is_none() && removed.cause.is_none());
    assert_eq!(removed.worker_id, child.worker_id);
    let result = gate.result.lock().unwrap().clone().unwrap();
    assert_eq!(result.operation_id, pending.operation_id);
    assert_eq!(result.input_fingerprint, pending.input_fingerprint);
    let manifest = result.archive.unwrap();
    let reopened = SqliteWorkspaceStore::open(&f.connected.api.config.database_path).unwrap();
    let committed = reopened
        .recover_worker_removal_plan(TEST_WORKSPACE_ID, &child)
        .unwrap()
        .unwrap();
    assert_eq!(committed.state, WorkerRemovalPlanState::Succeeded);
    assert_eq!(committed.operation_id, pending.operation_id);
    assert_eq!(committed.input_fingerprint, pending.input_fingerprint);
    let tombstone = reopened
        .worker_tombstone(TEST_WORKSPACE_ID, &child)
        .unwrap()
        .unwrap();
    assert_eq!(tombstone.operation_id, pending.operation_id);
    assert_eq!(
        tombstone.archive_id.as_deref(),
        Some(manifest.archive_id.as_str())
    );
    let archive = reopened
        .worker_session_archive(TEST_WORKSPACE_ID, &child, &manifest.source_session_id)
        .unwrap()
        .unwrap();
    assert_eq!(archive.operation_id, pending.operation_id);
    assert_eq!(archive.archive_id, manifest.archive_id);
    assert_eq!(archive.checksum_sha256, manifest.content_checksum_sha256);
    assert_eq!(archive.content_bytes, manifest.content_bytes);
    assert!(archive.content_bytes > 0 && archive.expires_at.is_none());
    let origin = reopened.with_conn(|conn| {
        let mut stmt=conn.prepare("SELECT controller_worker_id,source_grant_id FROM worker_session_archive_observe_grants WHERE workspace_id=?1 AND archive_id=?2 ORDER BY source_grant_id")?;
        stmt.query_map(rusqlite::params![TEST_WORKSPACE_ID,archive.archive_id],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?)))?.collect::<rusqlite::Result<Vec<_>>>().map_err(crate::Error::from)
    }).unwrap();
    assert_eq!(
        origin,
        vec![(parent.worker_id.clone(), issuance[0].0.grant_id.clone())]
    );
    assert!(
        reopened
            .get_worker_registry(TEST_WORKSPACE_ID, &child)
            .unwrap()
            .is_none()
    );
    for grant in [&issuance[0].0, &issuance[0].1] {
        assert!(
            reopened
                .get_worker_control_grant(TEST_WORKSPACE_ID, &grant.grant_id)
                .unwrap()
                .is_none()
        );
    }
    assert_eq!(execution(&f, &child), issuance[0].2);
    assert_eq!(retention_policy(&f), policy);
    assert_eq!(removal_operations(&f, &child), 1);
    f.mutate(&subject, "/start", absent_start("boundary-successor"))
        .await;
    let list = public_list(&f, &next).await;
    let ids: Vec<_> = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["subject"]["worker_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec![sibling.worker_id.as_str()]);
    let (status, detail) = details(&f, &next, &child).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{detail}");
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
        &json!({"content":"MUST_NOT_RECREATE_REMOVED_CHILD"}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{denied}");
    for grant in [&issuance[1].0, &issuance[1].1] {
        assert_eq!(
            reopened
                .get_worker_control_grant(TEST_WORKSPACE_ID, &grant.grant_id)
                .unwrap()
                .unwrap(),
            *grant
        );
    }
    assert_eq!(execution(&f, &sibling), issuance[1].2);
    assert_eq!(execution(&f, &revoked_child), issuance[2].2);
    assert!(
        reopened
            .get_active_worker_control_grant(TEST_WORKSPACE_ID, &next, &revoked_child)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        reopened
            .get_worker_control_grant(TEST_WORKSPACE_ID, &revoked.grant_id)
            .unwrap()
            .unwrap(),
        revoked
    );
    lifecycle_child_turn(
        &mut f,
        &next,
        &sibling,
        "SIBLING_SURVIVES_PUBLIC_REMOVE_RACE",
    )
    .await;
    eprintln!(
        "REMOVE_SUCCESSION_FACTS boundary={boundary:?} original public Remove=200/removed:true; same operation succeeded after real Runtime source_removed/archive; reopened archive+tombstone/source-grant originalP; registry/forward/reply gone; P2 List only sibling and removed Details/Input404; sibling control/execution and revoked child execution unchanged; no retry/policy relaxation"
    );
    let current = f.read(&other_subject).await;
    stop_management_body(&f, &other_subject, current).await;
    let current = f.read(&subject).await;
    stop_management_body(&f, &subject, current).await;
}
