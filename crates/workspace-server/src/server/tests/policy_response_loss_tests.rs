//! Adds the Remote-only response boundary to the existing Embedded/Remote initial
//! ACK tests: authenticated HTTP create commits, its reply is corrupted, and a
//! new Backend/API opens the same SQLite database. Runtime execution is the shared
//! deterministic backend, not a real model; this is not an OS-process restart.
use super::super::subject_authorization_tests::key_assignment;
use super::*;
use runtime_api::startup::*;
use server_api::launch_policy::{
    WorkerLaunchPolicy, WorkerLaunchPolicyAction, WorkerLaunchPolicyMutation,
    WorkerLaunchPolicyReceipt,
};
use std::sync::atomic::Ordering;

async fn owner_policy(
    f: &LaunchFixture,
    operation: &str,
    before: Option<&WorkerLaunchPolicy>,
    action: WorkerLaunchPolicyAction,
) -> WorkerLaunchPolicy {
    let path = format!("/api/w/{TEST_WORKSPACE_ID}/worker-launch-policies");
    let mutation = WorkerLaunchPolicyMutation {
        operation_key: operation.into(),
        policy_id: "response-loss".into(),
        expected: before.map(WorkerLaunchPolicy::observation),
        action,
    };
    let response = build_router(f.api.clone())
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(path)
                .header("authorization", format!("Bearer {}", f.owner_token))
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&mutation).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    serde_json::from_slice::<WorkerLaunchPolicyReceipt>(&bytes)
        .unwrap()
        .policy
}

async fn signed_create(f: &LaunchFixture, source: &str, input: &Value) -> (StatusCode, Value) {
    let path = format!("/api/w/{TEST_WORKSPACE_ID}/worker-control/workers");
    let body = serde_json::to_vec(input).unwrap();
    let proof = worker_runtime::auth::RuntimeRequestSourceSigner::from_identity(
        f.runtime_identity.as_ref().unwrap(),
    )
    .issue(
        f.api.config.backend_base_url.as_deref().unwrap(),
        TEST_WORKSPACE_ID,
        Some(source),
        worker_runtime::auth::WORKSPACE_REQUEST_PERMISSION,
        "POST",
        &path,
        &body,
        i64::try_from(worker_runtime::auth::unix_now_seconds()).unwrap(),
        30,
    )
    .unwrap();
    let response = build_router(f.api.clone())
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(path)
                .header(
                    worker_runtime::auth::RUNTIME_REQUEST_SOURCE_PROOF_HEADER,
                    proof,
                )
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

fn launch_binding(f: &LaunchFixture, operation: &str) -> (String, String, String) {
    f.api.config_store.with_conn(|connection| {
        Ok(connection.query_row(
            "SELECT caller_fingerprint,worker_id,config_bundle_json FROM core_worker_launch_bindings WHERE workspace_id=?1 AND operation_id=?2",
            rusqlite::params![TEST_WORKSPACE_ID, operation],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?)
    }).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn explicit_policy_lost_runtime_reply_reopen_reuses_child_grant_bundle_and_input() {
    let mut f = LaunchFixture::new_with_runtime_store(true, true).await;
    let policy = owner_policy(
        &f,
        "create-response-policy",
        None,
        WorkerLaunchPolicyAction::Create {
            name: "Response-loss policy".into(),
            allowed_profiles: vec!["builtin:companion".into()],
            child_permissions: key_assignment(&["ticket.query"]),
        },
    )
    .await;
    let mut source_request = f.payload("", "policy-origin", "builtin:companion", false);
    source_request["initial_submit"] = json!([]);
    source_request["authorization"] = json!({"kind":"assignment", "assignment":key_assignment(&["worker.create", "worker.launch.response-loss"])});
    let (status, source) = f.post(TEST_WORKSPACE_ID, source_request).await;
    assert_eq!(status, StatusCode::OK, "{source}");
    let source_id = source["worker_id"].as_str().unwrap();
    let mut request = f.payload("", "policy-response-loss", "builtin:companion", false);
    request["authorization"] = json!({"kind":"policy", "policy_id":policy.policy_id, "policy_authorization_key":policy.authorization_key});
    f.backend.lose_create_response.store(true, Ordering::SeqCst);
    // Keep compensation inconclusive so recovery must reconcile the original
    // accepted allocation instead of relying on successful deletion.
    f.backend.fail_stop.store(true, Ordering::SeqCst);
    let (status, body) = signed_create(&f, source_id, &request).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
    assert!(
        !f.backend.lose_create_response.load(Ordering::SeqCst),
        "actual HTTP reply was lost"
    );
    let DecodeStartupProblem::Known(failure) = decode_startup_problem(
        &serde_json::to_vec(&body).unwrap(),
        status.as_u16(),
        PROBLEM_CONTENT_TYPE,
        StartupBoundary::Browser,
    ) else {
        panic!("retain unknown create outcome: {body}")
    };
    assert_eq!(failure.operation().acceptance, CreationAcceptance::Unknown);
    assert_eq!(failure.operation().execution, ExecutionOutcome::Unknown);
    let creates = f.backend.creates.lock().unwrap().clone();
    assert_eq!(creates.len(), 2, "one source plus one policy child");
    let child_id = creates[1].worker_id.to_string();
    let child = RuntimeWorkerRef::new(&f.runtime_id, &child_id);
    let (grant, bundle) = f
        .api
        .config_store
        .bound_core_worker_profile(TEST_WORKSPACE_ID, &child)
        .unwrap()
        .unwrap();
    let saved_binding = launch_binding(&f, &grant.creation_operation_id);
    assert_eq!(grant.profile_digest, bundle.computed_digest());
    assert_eq!(grant.issuance_ceiling.as_ref().unwrap().len(), 1);
    assert_eq!(f.backend.submits_for(&child_id).len(), 1);
    assert_eq!(
        f.backend
            .execution
            .receipts
            .lock()
            .unwrap()
            .keys()
            .filter(|(worker, _)| worker.worker_id.to_string() == child_id)
            .count(),
        1
    );

    let runtime = f.api.runtime.clone();
    let store =
        Arc::new(SqliteWorkspaceStore::open_for_test(f.api.config.database_path.clone()).unwrap());
    let mut reopened = WorkspaceApi::new_with_execution_backend(
        f.api.config.clone().with_embedded_runtime_store_root(
            f._temp.path().join("reopened-policy-unused-embedded"),
        ),
        store,
        f.backend.clone(),
    )
    .await
    .unwrap();
    reopened.runtime = runtime;
    f.api = reopened;
    f.backend.fail_stop.store(false, Ordering::SeqCst);
    let (status, replay) = signed_create(&f, source_id, &request).await;
    assert_eq!(status, StatusCode::OK, "{replay}");
    assert_eq!(replay["worker_id"], child_id);
    assert_eq!(
        f.api
            .config_store
            .bound_core_worker_profile(TEST_WORKSPACE_ID, &child)
            .unwrap(),
        Some((grant.clone(), bundle.clone()))
    );
    assert_eq!(
        launch_binding(&f, &grant.creation_operation_id),
        saved_binding
    );
    let mut changed = request.clone();
    changed["initial_submit"] = json!([{"kind":"text", "content":"different recovery input"}]);
    assert_eq!(
        signed_create(&f, source_id, &changed).await.0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        signed_create(&f, source_id, &request).await.0,
        StatusCode::OK
    );
    assert_eq!(f.backend.creates_for(&child_id).len(), 1);
    assert_eq!(f.backend.submits_for(&child_id).len(), 1);

    owner_policy(
        &f,
        "revoke-after-reopen",
        Some(&policy),
        WorkerLaunchPolicyAction::Revoke,
    )
    .await;
    let token = f
        .api
        .runtime
        .worker(&child)
        .unwrap()
        .restore_observation_token
        .unwrap();
    let restore_path = format!(
        "/api/w/{TEST_WORKSPACE_ID}/runtimes/{}/workers/{child_id}/restore",
        f.runtime_id
    );
    let response = build_router(f.api.clone()).oneshot(Request::builder().method("POST").uri(restore_path)
        .header("authorization", format!("Bearer {}", f.owner_token))
        .header(CONTENT_TYPE, "application/json")
        .body(Body::from(json!({"expected_observation_token":token,"request_id":"restore-revoked-policy"}).to_string())).unwrap()).await.unwrap();
    let restore_status = response.status();
    let restore_body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    let restore_body = String::from_utf8(restore_body.to_vec()).unwrap();
    assert!(!restore_status.is_success(), "{restore_body}");
    assert!(
        restore_body
            .contains("Launch policy is revoked, deleted or has a different authorization key"),
        "unrelated restore refusal: {restore_status}: {restore_body}"
    );
    let (status, body) = signed_create(&f, source_id, &request).await;
    assert!(!status.is_success(), "{body}");
    assert!(
        body.to_string()
            .contains("Launch policy is revoked, deleted or has a different authorization key"),
        "unrelated replay refusal: {status}: {body}"
    );
    assert_eq!(
        f.api
            .config_store
            .bound_core_worker_profile(TEST_WORKSPACE_ID, &child)
            .unwrap(),
        Some((grant, bundle))
    );
    assert_eq!(f.backend.creates_for(&child_id).len(), 1);
    assert_eq!(f.backend.submits_for(&child_id).len(), 1);
    assert!(
        f.backend
            .execution
            .restore_operations
            .lock()
            .unwrap()
            .is_empty()
    );
}
