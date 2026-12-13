// Production local/catalog authorization, enrollment routes, SQL and connection test are
// connected here. Only the remote Runtime HTTP response is substituted with a loopback
// server; it deliberately rejects authentication so observation cannot imply a grant.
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
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header(CONTENT_TYPE, "application/json");
    if let Some(token) = token {
        request = request.header(AUTHORIZATION, format!("Bearer {token}"));
    }
    let response = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        app.clone().oneshot(
            request
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        ),
    )
    .await
    .expect("enrollment HTTP request timed out")
    .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| serde_json::json!({"text":String::from_utf8_lossy(&bytes)})),
    )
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
    let dir = tempfile::tempdir().unwrap();
    let api = test_api(dir.path()).await;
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
