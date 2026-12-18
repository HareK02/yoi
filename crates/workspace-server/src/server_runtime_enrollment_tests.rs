// Production local/catalog authorization, Runtime management routes and temporary SQLite
// are connected in the Server lib tests. Remote HTTP is an isolated loopback that refuses
// authentication. Outcome cases additionally inject failures at named post-SQL boundaries.
use super::*;
use axum::http::header::AUTHORIZATION;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use server_api::{
    RuntimeEnrollment, RuntimeEnrollmentIntent, RuntimeEnrollmentState,
    SignedRuntimeEnrollmentRequest,
};
use std::sync::atomic::{AtomicUsize, Ordering};

fn signed_enrollment(
    api: &WorkspaceApi,
    identity: &RuntimeIdentityMaterial,
    endpoint: String,
) -> SignedRuntimeEnrollmentRequest {
    let signer = api
        .signing_identities
        .get_validated(api.workspace_id())
        .unwrap();
    let intent = RuntimeEnrollmentIntent {
        requested_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        workspace_id: api.workspace_id().to_owned(),
        workspace_key_id: signer.key_id,
        public_bundle: server_api::RuntimePublicIdentityBundle {
            identity_id: identity.identity_id.clone(),
            public_key: identity.public_key.clone(),
        },
        endpoint,
        display_name: Some("Reviewed Runtime".to_owned()),
    };
    resign_enrollment(
        identity,
        SignedRuntimeEnrollmentRequest {
            intent,
            issued_at_unix: Utc::now().timestamp(),
            expires_at_unix: Utc::now().timestamp() + 120,
            signature: String::new(),
        },
    )
}

fn resign_enrollment(
    identity: &RuntimeIdentityMaterial,
    mut request: SignedRuntimeEnrollmentRequest,
) -> SignedRuntimeEnrollmentRequest {
    request.signature = URL_SAFE_NO_PAD.encode(
        identity
            .signing_key()
            .unwrap()
            .sign(&server_api::runtime_enrollment_signing_bytes(
                &request.intent,
                request.issued_at_unix,
                request.expires_at_unix,
            ))
            .as_ref(),
    );
    request
}

async fn enrollment_http(
    app: &Router,
    method: Method,
    path: &str,
    token: Option<&str>,
    body: serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    let response = enrollment_response(app, method, path, token, body).await;
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| serde_json::json!({"text":String::from_utf8_lossy(&bytes)})),
    )
}

async fn enrollment_response(
    app: &Router,
    method: Method,
    path: &str,
    token: Option<&str>,
    body: serde_json::Value,
) -> axum::response::Response {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header(CONTENT_TYPE, "application/json");
    if let Some(token) = token {
        request = request.header(AUTHORIZATION, format!("Bearer {token}"));
    }
    tokio::time::timeout(
        std::time::Duration::from_secs(15),
        app.clone().oneshot(
            request
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        ),
    )
    .await
    .expect("enrollment HTTP request timed out")
    .unwrap()
}

async fn enrollment_catalog(api: &WorkspaceApi) -> Router {
    let catalog = WorkspaceServerApi::new_for_test(api.config.clone(), api.store.clone());
    catalog
        .apis
        .lock()
        .await
        .insert(api.workspace_id().to_owned(), api.clone());
    catalog.routers.lock().await.insert(
        api.workspace_id().to_owned(),
        build_inner_router(api.clone()),
    );
    workspace_server_router(catalog)
}

async fn enrollment_fixture() -> (tempfile::TempDir, WorkspaceApi, Router, String) {
    enrollment_fixture_with_fault(None).await
}

async fn enrollment_fixture_with_fault(
    fault: Option<RuntimeOutcomeFault>,
) -> (tempfile::TempDir, WorkspaceApi, Router, String) {
    let dir = tempfile::tempdir().unwrap();
    let mut api = test_api(dir.path()).await;
    api.runtime_outcome_fault = fault;
    let owner = seed_test_owner_api_token(&api, "enrollment-owner");
    let app = enrollment_catalog(&api).await;
    (dir, api, app, owner)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn enrollment_public_proof_routes_never_grant_pending_or_rejected_requests() {
    let (_dir, api, app, owner) = enrollment_fixture().await;
    let base = format!("/api/w/{}", api.workspace_id());
    let discovery = format!("{base}/runtime-enrollment/identity");
    // Public discovery must not provision a signer as a side effect.
    let before = api
        .signing_identities
        .get_validated(api.workspace_id())
        .unwrap();
    assert_eq!(before.state, "pending_provisioning");
    assert!(
        !enrollment_http(&app, Method::GET, &discovery, None, serde_json::Value::Null)
            .await
            .0
            .is_success()
    );
    assert_eq!(
        api.signing_identities
            .get_validated(api.workspace_id())
            .unwrap()
            .state,
        "pending_provisioning"
    );
    api.signing_identities
        .provision_existing(api.workspace_id(), &test_owner_actor().account_id)
        .unwrap();
    for router in [&app, &build_router(api.clone())] {
        let (status, bundle) = enrollment_http(
            router,
            Method::GET,
            &discovery,
            None,
            serde_json::Value::Null,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{bundle}");
        assert_eq!(bundle["workspace_id"], api.workspace_id());
        assert!(bundle["public_key_fingerprint"].is_string());
        let (status, _) = enrollment_http(
            router,
            Method::GET,
            &format!("{base}/settings/signing-identity"),
            None,
            serde_json::Value::Null,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }
    let runtime = RuntimeIdentityMaterial::generate("pending-runtime").unwrap();
    let request = signed_enrollment(&api, &runtime, "http://127.0.0.1:1".into());
    let submit = format!("{base}/runtime-enrollment");
    let status_path = format!("{submit}/status");
    let mut invalid = Vec::new();
    let mut forged = request.clone();
    forged.intent.endpoint = "http://127.0.0.1:2".into();
    invalid.push(forged);
    let mut wrong_workspace = request.clone();
    wrong_workspace.intent.workspace_id = "other-workspace".into();
    invalid.push(resign_enrollment(&runtime, wrong_workspace));
    let mut wrong_key = request.clone();
    wrong_key.intent.workspace_key_id = "old-workspace-key".into();
    invalid.push(resign_enrollment(&runtime, wrong_key));
    let mut expired = request.clone();
    expired.issued_at_unix -= 500;
    expired.expires_at_unix -= 500;
    invalid.push(resign_enrollment(&runtime, expired));
    let mut future = request.clone();
    future.issued_at_unix += 60;
    future.expires_at_unix += 60;
    invalid.push(resign_enrollment(&runtime, future));
    let mut long = request.clone();
    long.expires_at_unix = long.issued_at_unix + 301;
    invalid.push(resign_enrollment(&runtime, long));
    // Store tests own the exact +30/+31 boundary with a fixed clock. Keep this
    // HTTP input invalid throughout the bounded suite, not just at construction.
    for offset in [-3601, 600] {
        let mut bad = request.clone();
        bad.intent.requested_at =
            chrono::DateTime::from_timestamp(Utc::now().timestamp() + offset, 0)
                .unwrap()
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        invalid.push(resign_enrollment(&runtime, bad));
    }
    let mut noncanonical = request.clone();
    noncanonical.intent.requested_at = Utc::now().to_rfc3339();
    invalid.push(resign_enrollment(&runtime, noncanonical));
    let mut padded = request.clone();
    padded.signature.push('=');
    invalid.push(padded);
    for (invalid_index, bad) in invalid.into_iter().enumerate() {
        for path in [&submit, &status_path] {
            let dispatched_at = Utc::now().timestamp();
            let (status, response) = enrollment_http(
                &app,
                Method::POST,
                path,
                None,
                serde_json::to_value(&bad).unwrap(),
            )
            .await;
            assert!(
                status.is_client_error(),
                "invalid_index={invalid_index} path={path} status={status} requested_at={} dispatched_at_unix={dispatched_at} response_at_unix={} requested_ahead_at_dispatch_seconds={} response={response}",
                bad.intent.requested_at,
                Utc::now().timestamp(),
                chrono::DateTime::parse_from_rfc3339(&bad.intent.requested_at)
                    .unwrap()
                    .timestamp()
                    - dispatched_at,
            );
        }
    }
    assert!(
        api.config_store
            .list_pending_runtime_enrollments(api.workspace_id())
            .unwrap()
            .is_empty()
    );
    let mut oversized = serde_json::to_value(&request).unwrap();
    oversized["intent"]["endpoint"] = "x".repeat(9000).into();
    assert_eq!(
        enrollment_http(&app, Method::POST, &submit, None, oversized)
            .await
            .0,
        StatusCode::PAYLOAD_TOO_LARGE
    );
    let (code, value) = enrollment_http(
        &app,
        Method::POST,
        &submit,
        None,
        serde_json::to_value(&request).unwrap(),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{value}");
    let pending: RuntimeEnrollment = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(pending.state, RuntimeEnrollmentState::Pending);
    assert!(!pending.binding_current);
    assert!(pending.binding_id.is_none());
    assert!(pending.connection_test.is_none());
    let (_, retry) = enrollment_http(
        &build_router(api.clone()),
        Method::POST,
        &submit,
        None,
        serde_json::to_value(&request).unwrap(),
    )
    .await;
    assert_eq!(retry, value);
    let (code, observed) = enrollment_http(
        &app,
        Method::POST,
        &status_path,
        None,
        serde_json::to_value(&request).unwrap(),
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(observed, value);
    assert!(
        api.store
            .get_workspace_runtime_binding(api.workspace_id(), &runtime.identity_id)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        !api.runtime
            .list_runtimes(100)
            .items
            .iter()
            .any(|item| item.runtime_id == runtime.identity_id)
    );
    let list = format!("{base}/runtime-enrollments");
    assert_eq!(
        enrollment_http(&app, Method::GET, &list, None, serde_json::Value::Null)
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    let (code, items) = enrollment_http(
        &app,
        Method::GET,
        &list,
        Some(&owner),
        serde_json::Value::Null,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(
        items["items"][0]["intent"],
        serde_json::to_value(&request.intent).unwrap()
    );
    let decision = format!("{list}/{}/decision", pending.enrollment_id);
    let non_owner = seed_test_api_token(api.store.as_ref(), "enrollment-foreign");
    assert_eq!(
        enrollment_http(
            &app,
            Method::POST,
            &decision,
            Some(&non_owner),
            serde_json::json!({"decision":"approve"})
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        enrollment_http(
            &app,
            Method::POST,
            &decision,
            Some(&owner),
            serde_json::json!({"decision":"reject"})
        )
        .await
        .0,
        StatusCode::OK
    );
    for path in [&submit, &status_path] {
        let (code, rejected) = enrollment_http(
            &app,
            Method::POST,
            path,
            None,
            serde_json::to_value(&request).unwrap(),
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(rejected["state"], "rejected");
        assert_eq!(rejected["binding_current"], false);
        assert!(rejected["connection_test"].is_null());
    }
    let (_, replay) = enrollment_http(
        &app,
        Method::POST,
        &decision,
        Some(&owner),
        serde_json::json!({"decision":"approve"}),
    )
    .await;
    assert_eq!(replay["state"], "rejected");
    // Signed enrollment never becomes existing-binding request authentication.
    let control = app
        .clone()
        .oneshot(runtime_source_request(
            &runtime,
            None,
            "GET",
            &format!("{base}/workspace"),
            vec![],
        ))
        .await
        .unwrap();
    assert!(!control.status().is_success());
    assert!(
        api.store
            .get_workspace_runtime_binding(api.workspace_id(), &runtime.identity_id)
            .await
            .unwrap()
            .is_none()
    );
    let (_, items) = enrollment_http(
        &app,
        Method::GET,
        &list,
        Some(&owner),
        serde_json::Value::Null,
    )
    .await;
    assert_eq!(items["items"], serde_json::json!([]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn enrollment_owner_approval_is_exact_and_status_observes_only_current_binding() {
    let (_dir, api, app, owner) = enrollment_fixture().await;
    api.signing_identities
        .provision_existing(api.workspace_id(), &test_owner_actor().account_id)
        .unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let signed_calls = Arc::new(AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    // Preserve exact reviewed endpoint including trailing slash in the binding.
    let endpoint = format!("http://{}/", listener.local_addr().unwrap());
    let count = calls.clone();
    let signed_count = signed_calls.clone();
    let stub = Router::new().route(
        "/v1/ping",
        get(move |headers: HeaderMap| {
            let count = count.clone();
            let signed_count = signed_count.clone();
            async move {
                count.fetch_add(1, Ordering::SeqCst);
                if headers
                    .get(AUTHORIZATION)
                    .is_some_and(|value| value.to_str().unwrap_or("").starts_with("Bearer "))
                {
                    signed_count.fetch_add(1, Ordering::SeqCst);
                }
                StatusCode::UNAUTHORIZED
            }
        }),
    );
    let _server = AuthorizationCallbackServer::start(listener, stub);
    let runtime = RuntimeIdentityMaterial::generate("approved-runtime").unwrap();
    let request = signed_enrollment(&api, &runtime, endpoint.clone());
    let base = format!("/api/w/{}", api.workspace_id());
    let submit = format!("{base}/runtime-enrollment");
    let (_, pending) = enrollment_http(
        &app,
        Method::POST,
        &submit,
        None,
        serde_json::to_value(&request).unwrap(),
    )
    .await;
    let id = pending["enrollment_id"].as_str().unwrap();
    let decision = format!("{base}/runtime-enrollments/{id}/decision");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "submit must not call the endpoint"
    );
    let (code, _) = enrollment_http(
        &app,
        Method::POST,
        &decision,
        Some(&owner),
        serde_json::json!({"decision":"approve","endpoint":"http://127.0.0.1:2"}),
    )
    .await;
    assert!(code.is_client_error());
    let (code, approved) = enrollment_http(
        &app,
        Method::POST,
        &decision,
        Some(&owner),
        serde_json::json!({"decision":"approve"}),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{approved}");
    assert_eq!(approved["state"], "approved");
    assert_eq!(approved["binding_current"], true);
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "approval is not a connection test"
    );
    let binding = api
        .store
        .get_workspace_runtime_binding(api.workspace_id(), &runtime.identity_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(binding.base_url, endpoint);
    assert_eq!(binding.public_key, runtime.public_key);
    assert_eq!(binding.display_name, "Reviewed Runtime");
    assert_eq!(approved["binding_id"], binding.binding_id);
    let status_path = format!("{submit}/status");
    let (code, observed) = enrollment_http(
        &app,
        Method::POST,
        &status_path,
        None,
        serde_json::to_value(&request).unwrap(),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{observed}");
    assert_eq!(
        observed["connection_test"]["failure_kind"],
        "authentication"
    );
    assert_eq!(
        observed["connection_test"]["binding_id"],
        binding.binding_id
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(signed_calls.load(Ordering::SeqCst), 1);
    let (_, replay) = enrollment_http(
        &app,
        Method::POST,
        &decision,
        Some(&owner),
        serde_json::json!({"decision":"reject"}),
    )
    .await;
    assert_eq!(replay["state"], "approved");
    assert_eq!(replay["binding_id"], binding.binding_id);
    // Use the existing manual CAS store mutation; enrollment has no reactivation CAS.
    let (_, revoked_binding) = api
        .store
        .revoke_workspace_runtime_binding_key(
            api.workspace_id(),
            &runtime.identity_id,
            &binding.binding_id,
            &test_owner_actor().account_id,
            &Utc::now().to_rfc3339(),
        )
        .await
        .unwrap();
    assert_ne!(revoked_binding.binding_id, binding.binding_id);
    for path in [&submit, &status_path] {
        let (code, replay) = enrollment_http(
            &app,
            Method::POST,
            path,
            None,
            serde_json::to_value(&request).unwrap(),
        )
        .await;
        assert_eq!(code, StatusCode::OK, "{replay}");
        assert_eq!(replay["state"], "approved");
        assert_eq!(replay["binding_current"], false);
        assert!(replay["connection_test"].is_null());
    }
    let (_, replay) = enrollment_http(
        &app,
        Method::POST,
        &decision,
        Some(&owner),
        serde_json::json!({"decision":"approve"}),
    )
    .await;
    assert_eq!(replay["binding_current"], false);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let mut replacement = request.clone();
    replacement.intent.endpoint = "http://127.0.0.1:2".into();
    let replacement = resign_enrollment(&runtime, replacement);
    let (_, pending) = enrollment_http(
        &app,
        Method::POST,
        &submit,
        None,
        serde_json::to_value(&replacement).unwrap(),
    )
    .await;
    let next = format!(
        "{base}/runtime-enrollments/{}/decision",
        pending["enrollment_id"].as_str().unwrap()
    );
    let (code, body) = enrollment_http(
        &app,
        Method::POST,
        &next,
        Some(&owner),
        serde_json::json!({"decision":"approve"}),
    )
    .await;
    assert_eq!(code, StatusCode::CONFLICT, "{body}");
    let after = api
        .store
        .get_workspace_runtime_binding(api.workspace_id(), &runtime.identity_id)
        .await
        .unwrap()
        .unwrap();
    assert!(after.revoked_at.is_some());
    assert_eq!(after.binding_id, revoked_binding.binding_id);
}

// Baseline characterization: keep the SQL receipt and the public response separate.
// The fault is per temporary WorkspaceApi and never changes the transaction.
async fn submit_outcome_fixture(
    api: &WorkspaceApi,
    app: &Router,
    runtime: &RuntimeIdentityMaterial,
) -> (
    AuthorizationCallbackServer,
    String,
    RuntimeEnrollment,
    SignedRuntimeEnrollmentRequest,
) {
    api.signing_identities
        .provision_existing(api.workspace_id(), &test_owner_actor().account_id)
        .unwrap();
    let submit = format!("/api/w/{}/runtime-enrollment", api.workspace_id());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let request = signed_enrollment(
        api,
        runtime,
        format!("http://{}", listener.local_addr().unwrap()),
    );
    let server = AuthorizationCallbackServer::start(
        listener,
        Router::new().fallback(|| async { StatusCode::UNAUTHORIZED }),
    );
    let (code, body) = enrollment_http(
        app,
        Method::POST,
        &submit,
        None,
        serde_json::to_value(&request).unwrap(),
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    let pending: RuntimeEnrollment = serde_json::from_value(body).unwrap();
    assert_eq!(pending.state, RuntimeEnrollmentState::Pending);
    (server, submit, pending, request)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn post_commit_enrollment_failures_preserve_decision_and_signed_status() {
    for fault in [
        RuntimeOutcomeFault::EnrollmentBindingRead,
        RuntimeOutcomeFault::LocalRegistration,
        RuntimeOutcomeFault::EnrollmentStatusObservation,
    ] {
        let (_dir, api, app, owner) = enrollment_fixture_with_fault(Some(fault)).await;
        let runtime = RuntimeIdentityMaterial::generate("enrollment-outcome").unwrap();
        let (_stub, submit, pending, request) = submit_outcome_fixture(&api, &app, &runtime).await;
        let decision = format!("{submit}s/{}/decision", pending.enrollment_id);
        let (code, body) = enrollment_http(
            &app,
            Method::POST,
            &decision,
            Some(&owner),
            serde_json::json!({"decision": "approve"}),
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(body["state"], "approved");
        let decided: RuntimeEnrollment = serde_json::from_value(body).unwrap();
        assert_eq!(decided.enrollment_id, pending.enrollment_id);
        assert_eq!(
            decided.follow_up,
            match fault {
                RuntimeOutcomeFault::EnrollmentBindingRead =>
                    Some(server_api::RuntimeEnrollmentFollowUp::BindingObservationUnavailable),
                RuntimeOutcomeFault::LocalRegistration =>
                    Some(server_api::RuntimeEnrollmentFollowUp::LocalRegistrationFailed),
                _ => None,
            }
        );
        assert!(decided.connection_test.is_none());
        let (code, body) = enrollment_http(
            &app,
            Method::POST,
            &format!("{submit}/status"),
            None,
            serde_json::to_value(&request).unwrap(),
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        let approved: RuntimeEnrollment = serde_json::from_value(body).unwrap();
        let binding = api
            .store
            .get_workspace_runtime_binding(api.workspace_id(), &runtime.identity_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(approved.enrollment_id, pending.enrollment_id);
        assert_eq!(approved.state, RuntimeEnrollmentState::Approved);
        assert_eq!(
            approved.binding_id.as_deref(),
            Some(binding.binding_id.as_str())
        );
        assert!(approved.binding_current);
        assert_eq!(approved.binding_id, decided.binding_id);
        if fault == RuntimeOutcomeFault::EnrollmentStatusObservation {
            assert_eq!(
                approved.follow_up,
                Some(server_api::RuntimeEnrollmentFollowUp::BindingObservationUnavailable)
            );
            assert!(approved.connection_test.is_none());
        }
        // Publication can get as far as the local expectation without registering a client.
        assert_eq!(
            api.runtime_binding_expectations
                .read()
                .unwrap()
                .contains_key(&(api.workspace_id().to_owned(), runtime.identity_id.clone(),)),
            fault != RuntimeOutcomeFault::EnrollmentBindingRead,
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runtime_binding_conflicts_preserve_safe_causes_without_binding_details() {
    for (stale, error, message) in [
        (
            true,
            "stale_binding",
            "the Runtime trust binding changed; inspect current trust before making a new change",
        ),
        (
            false,
            "fingerprint_in_use",
            "the public key is already bound to another Runtime in this Workspace",
        ),
    ] {
        let (_dir, api, app, owner) = enrollment_fixture().await;
        let runtime = RuntimeIdentityMaterial::generate("conflict-candidate").unwrap();
        let (_stub, submit, pending, request) = submit_outcome_fixture(&api, &app, &runtime).await;
        let stored_runtime_id = if stale {
            runtime.identity_id.as_str()
        } else {
            "fixture-other-fingerprint-holder"
        };
        let now = Utc::now().to_rfc3339();
        let (_, stored) = api
            .store
            .put_workspace_runtime_binding_key(
                WorkspaceRuntimeBinding {
                    workspace_id: api.workspace_id().to_owned(),
                    runtime_id: stored_runtime_id.to_owned(),
                    display_name: "Existing fixture Runtime".to_owned(),
                    base_url: request.intent.endpoint.clone(),
                    public_key: runtime.public_key.clone(),
                    public_key_fingerprint: String::new(),
                    binding_id: "synthetic-binding".to_owned(),
                    authentication_mode: StoredRuntimeAuthenticationMode::WorkspaceIdentity,
                    created_at: now.clone(),
                    updated_at: now,
                    revoked_at: None,
                },
                None,
                &test_owner_actor().account_id,
            )
            .await
            .unwrap();
        let stale_id = "superseded-fixture-binding";
        for (path, payload) in [
            (
                format!("/api/w/{}/runtimes", api.workspace_id()),
                serde_json::json!({
                    "public_bundle": request.intent.public_bundle,
                    "display_name": request.intent.display_name,
                    "endpoint": request.intent.endpoint,
                    "expected_binding_id": stale.then_some(stale_id),
                }),
            ),
            (
                format!("{submit}s/{}/decision", pending.enrollment_id),
                serde_json::json!({"decision": "approve"}),
            ),
        ] {
            let (code, body) =
                enrollment_http(&app, Method::POST, &path, Some(&owner), payload).await;
            assert_eq!(code, StatusCode::CONFLICT, "{path}: {body}");
            assert_eq!(body["error"], error, "{path}");
            assert_eq!(body["message"], message, "{path}");
            let json = body.to_string();
            for value in [
                stored.binding_id.as_str(),
                stored.public_key_fingerprint.as_str(),
                stored.public_key.as_str(),
                if stale { stale_id } else { stored_runtime_id },
            ] {
                assert!(!json.contains(value), "{path} exposed binding details");
            }
        }
        assert_eq!(
            api.config_store
                .get_runtime_enrollment(api.workspace_id(), &pending.enrollment_id)
                .unwrap()
                .unwrap()
                .state,
            RuntimeEnrollmentState::Pending,
        );
        let candidate_binding = api
            .store
            .get_workspace_runtime_binding(api.workspace_id(), &runtime.identity_id)
            .await
            .unwrap();
        assert_eq!(
            candidate_binding
                .as_ref()
                .map(|binding| binding.binding_id.as_str()),
            stale.then_some(stored.binding_id.as_str()),
        );
    }
}

// Each branch sends at most one revoke. The fault affects the observation, not
// the existing owner/CAS/audit checks. The no-fault branches are the controls.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn revoke_observation_failures_preserve_commit_or_stale_refusal() {
    for (stale, fault) in [
        (false, None),
        (false, Some(RuntimeOutcomeFault::RevocationDetail)),
        (true, None),
        (true, Some(RuntimeOutcomeFault::ConflictObservation)),
    ] {
        let (_dir, api, app, owner) = enrollment_fixture_with_fault(fault).await;
        let runtime = RuntimeIdentityMaterial::generate("revocation-outcome").unwrap();
        let (_stub, submit, pending, _) = submit_outcome_fixture(&api, &app, &runtime).await;
        let (code, result) = enrollment_http(
            &app,
            Method::POST,
            &format!("{submit}s/{}/decision", pending.enrollment_id),
            Some(&owner),
            serde_json::json!({"decision": "approve"}),
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        let original_id = result["binding_id"].as_str().unwrap();
        let runtime_path = format!(
            "/api/w/{}/runtimes/{}",
            api.workspace_id(),
            runtime.identity_id
        );
        let (code, body) = enrollment_http(
            &app,
            Method::DELETE,
            &format!("{runtime_path}/trust-key"),
            Some(&owner),
            serde_json::json!({"expected_binding_id": if stale { "superseded-fixture-binding" } else { original_id }}),
        ).await;
        match (stale, fault) {
            (false, Some(_)) => {
                assert_eq!(code, StatusCode::INTERNAL_SERVER_ERROR);
                assert_eq!(
                    body["error"],
                    "runtime_revocation_confirmed_observation_unavailable"
                );
                assert!(body.get("trust_key").is_none());
            }
            (true, _) => {
                assert_eq!(code, StatusCode::CONFLICT);
                assert_eq!(body["error"], "stale_binding");
                if fault.is_none() {
                    assert_eq!(body["current_binding_id"], original_id);
                } else {
                    assert!(body.get("current_binding_id").is_none());
                    assert!(body.get("current_fingerprint").is_none());
                }
            }
            (false, None) => {
                assert_eq!(code, StatusCode::OK);
                assert_eq!(body["trust_key"]["status"], "revoked");
            }
        }
        let (code, detail) = enrollment_http(
            &app,
            Method::GET,
            &runtime_path,
            Some(&owner),
            serde_json::Value::Null,
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        let trust = &detail["trust_key"];
        assert_eq!(trust["status"], if stale { "active" } else { "revoked" });
        assert_eq!(trust["binding_id"] == original_id, stale);
        let observations = api.runtime_binding_expectations.read().unwrap();
        assert_eq!(
            observations.contains_key(&(api.workspace_id().to_owned(), runtime.identity_id)),
            stale
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discarded_approval_response_is_not_inferred_from_replacement_binding() {
    let (_dir, api, app, owner) = enrollment_fixture().await;
    let runtime = RuntimeIdentityMaterial::generate("lost-enrollment-response").unwrap();
    let (_stub, submit, pending, request) = submit_outcome_fixture(&api, &app, &runtime).await;
    // Simulate a client that receives no result. This does not test socket abort timing.
    drop(
        enrollment_response(
            &app,
            Method::POST,
            &format!("{submit}s/{}/decision", pending.enrollment_id),
            Some(&owner),
            serde_json::json!({"decision": "approve"}),
        )
        .await,
    );
    let original = api
        .store
        .get_workspace_runtime_binding(api.workspace_id(), &runtime.identity_id)
        .await
        .unwrap()
        .unwrap();
    // Distinct synthetic mutation: replace by exact CAS, without resending approval.
    let next_identity = RuntimeIdentityMaterial::generate(&runtime.identity_id).unwrap();
    let (_, replacement) = api
        .store
        .put_workspace_runtime_binding_key(
            WorkspaceRuntimeBinding {
                public_key: next_identity.public_key,
                public_key_fingerprint: String::new(),
                ..original.clone()
            },
            Some(&original.binding_id),
            &test_owner_actor().account_id,
        )
        .await
        .unwrap();
    assert_ne!(original.binding_id, replacement.binding_id);
    let (code, body) = enrollment_http(
        &app,
        Method::POST,
        &format!("{submit}/status"),
        None,
        serde_json::to_value(&request).unwrap(),
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    let receipt: RuntimeEnrollment = serde_json::from_value(body).unwrap();
    assert_eq!(receipt.enrollment_id, pending.enrollment_id);
    assert_eq!(receipt.state, RuntimeEnrollmentState::Approved);
    assert_eq!(
        receipt.binding_id.as_deref(),
        Some(original.binding_id.as_str())
    );
    assert!(!receipt.binding_current);
    assert!(receipt.connection_test.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manual_registration_failures_leave_the_committed_binding_observable() {
    for fault in [
        None,
        Some(RuntimeOutcomeFault::LocalRegistration),
        Some(RuntimeOutcomeFault::RegistrationResource),
    ] {
        let (_dir, api, app, owner) = enrollment_fixture_with_fault(fault).await;
        api.signing_identities
            .provision_existing(api.workspace_id(), &test_owner_actor().account_id)
            .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let _stub = AuthorizationCallbackServer::start(
            listener,
            Router::new().fallback(|| async { StatusCode::UNAUTHORIZED }),
        );
        let runtime = RuntimeIdentityMaterial::generate("manual-registration-outcome").unwrap();
        let path = format!("/api/w/{}/runtimes", api.workspace_id());
        let (code, body) = enrollment_http(
            &app,
            Method::POST,
            &path,
            Some(&owner),
            serde_json::json!({
                "public_bundle": { "identity_id": runtime.identity_id, "public_key": runtime.public_key },
                "display_name": "Manual Runtime fixture",
                "endpoint": endpoint,
            }),
        ).await;
        let (detail_code, detail) = enrollment_http(
            &app,
            Method::GET,
            &format!("{path}/{}", runtime.identity_id),
            Some(&owner),
            serde_json::Value::Null,
        )
        .await;
        assert_eq!(detail_code, StatusCode::OK);
        assert_eq!(detail["trust_key"]["status"], "active");
        let canonical = api
            .store
            .get_workspace_runtime_binding(api.workspace_id(), &runtime.identity_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(detail["trust_key"]["binding_id"], canonical.binding_id);
        match fault {
            None => {
                assert_eq!(code, StatusCode::CREATED);
                assert_eq!(
                    body["management"]["binding"]["binding_id"],
                    canonical.binding_id
                );
            }
            Some(fault) => {
                assert_eq!(code, StatusCode::INTERNAL_SERVER_ERROR);
                assert_eq!(
                    body["error"],
                    if fault == RuntimeOutcomeFault::LocalRegistration {
                        "runtime_registration_saved_local_registration_failed"
                    } else {
                        "runtime_registration_saved_observation_unavailable"
                    }
                );
                assert!(body.get("management").is_none());
                assert!(
                    !body
                        .to_string()
                        .contains("synthetic Runtime outcome boundary failure")
                );
            }
        }
    }
}
