//! Store-backed connection transport integration: real request proofs, replay,
//! singleton reservations and current policy. Only Worker execution is replaced by
//! the standard deterministic Backend fixture; no model or network is required.
use super::*;
use worker_runtime::workspace_request::EmbeddedWorkspaceRequestDispatcher;

const RUNTIME: &str = "local-connection-runtime";

struct Fixture {
    api: WorkspaceApi,
    identity: worker_runtime::auth::RuntimeIdentityMaterial,
    subject: String,
    worker: RuntimeWorkerRef,
    _root: tempfile::TempDir,
}
impl Fixture {
    async fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let mut api = test_api(root.path()).await;
        let identity = worker_runtime::auth::RuntimeIdentityMaterial::generate(RUNTIME).unwrap();
        configure_runtime_request_auth(&mut api, &identity, RUNTIME);
        let subject = open_subjektiv_store(&api)
            .unwrap()
            .create_subject(crate::subjektiv::SubjectRole::new("local-connection").unwrap())
            .unwrap()
            .id;
        let key = crate::subjektiv::subject_worker_singleton_key(&subject).unwrap();
        let reservation = api
            .config_store
            .reserve_worker_create(
                TEST_WORKSPACE_ID,
                RUNTIME,
                "local-connection-create",
                "local-connection-intent",
                Some(&key),
            )
            .unwrap();
        let worker = RuntimeWorkerRef::new(RUNTIME, reservation.worker_id.to_string());
        Self {
            api,
            identity,
            subject,
            worker,
            _root: root,
        }
    }
    fn path(&self) -> String {
        format!("/api/w/{TEST_WORKSPACE_ID}/subjektiv/worker-connection")
    }
    fn headers(&self, case: &str) -> HeaderMap {
        let path = self.path();
        let identity = if case == "signature" {
            worker_runtime::auth::RuntimeIdentityMaterial::generate(RUNTIME).unwrap()
        } else {
            self.identity.clone()
        };
        let proof = worker_runtime::auth::RuntimeRequestSourceSigner::from_identity(&identity)
            .issue(
                if case == "audience" {
                    "wrong-server"
                } else {
                    "server-test"
                },
                if case == "workspace" {
                    "other-workspace"
                } else {
                    TEST_WORKSPACE_ID
                },
                Some(if case == "catalog" {
                    "not-a-worker"
                } else {
                    &self.worker.worker_id
                }),
                if case == "permission" {
                    "wrong-permission"
                } else {
                    worker_runtime::auth::WORKSPACE_REQUEST_PERMISSION
                },
                if case == "method" { "POST" } else { "GET" },
                if case == "path" { "/api/wrong" } else { &path },
                if case == "body" { b"changed" } else { b"" },
                i64::try_from(worker_runtime::auth::unix_now_seconds()).unwrap()
                    - if case == "expired" { 3600 } else { 0 },
                30,
            )
            .unwrap();
        let mut headers = HeaderMap::new();
        if case != "missing" {
            headers.insert(
                worker_runtime::auth::RUNTIME_REQUEST_SOURCE_PROOF_HEADER,
                proof.parse().unwrap(),
            );
        }
        headers.insert("x-yoi-runtime-id", RUNTIME.parse().unwrap());
        headers.insert("x-yoi-worker-id", self.worker.worker_id.parse().unwrap());
        headers
    }
    async fn local(&self, headers: &HeaderMap) -> worker::WorkspaceResponse {
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            subjektiv_worker_initialization::EmbeddedConnectionDispatcher::new(
                self.api.config.clone(),
                self.api.store.clone(),
            )
            .dispatch("GET", &self.path(), b"", headers),
        )
        .await
        .unwrap()
        .expect("owned route")
        .expect("authority available")
    }
    async fn http(&self, headers: HeaderMap) -> StatusCode {
        let server =
            WorkspaceServerApi::new_for_test(self.api.config.clone(), self.api.store.clone());
        server
            .apis
            .lock()
            .await
            .insert(TEST_WORKSPACE_ID.into(), self.api.clone());
        server.routers.lock().await.insert(
            TEST_WORKSPACE_ID.into(),
            build_inner_router(self.api.clone()),
        );
        workspace_server_router(server)
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(self.path())
                    .body(Body::empty())
                    .map(|mut request| {
                        *request.headers_mut() = headers;
                        request
                    })
                    .unwrap(),
            )
            .await
            .unwrap()
            .status()
    }
}

#[tokio::test]
async fn local_connection_verifies_proof_target_catalog_and_replay_like_http() {
    let f = Fixture::new().await;
    // An active create reservation must work before registry publication, just
    // as the normal New Feature prepare_host callback does.
    let response = f.local(&f.headers("valid")).await;
    assert_eq!(response.status, 200);
    let connection: subjektiv_api::worker_initialization::ResolvedWorkerConnection =
        serde_json::from_str(&response.body).unwrap();
    assert_eq!(connection.subject_id.as_deref(), Some(f.subject.as_str()));
    assert_eq!(f.http(f.headers("valid")).await, StatusCode::OK);
    for case in [
        "missing",
        "signature",
        "audience",
        "workspace",
        "permission",
        "method",
        "path",
        "body",
        "expired",
        "catalog",
    ] {
        assert_eq!(f.local(&f.headers(case)).await.status, 403, "{case}");
        assert!(!f.http(f.headers(case)).await.is_success(), "HTTP {case}");
    }
    let headers = f.headers("valid");
    assert_eq!(f.local(&headers).await.status, 200);
    assert_eq!(f.local(&headers).await.status, 403, "local replay");
    let headers = f.headers("valid");
    assert_eq!(f.http(headers.clone()).await, StatusCode::OK);
    assert!(!f.http(headers).await.is_success(), "HTTP replay");
    // A completed reservation without registry publication cannot authenticate.
    f.api
        .config_store
        .complete_worker_create_reservation(TEST_WORKSPACE_ID, f.worker.worker_id.parse().unwrap())
        .unwrap();
    assert_eq!(f.local(&f.headers("valid")).await.status, 403);
    seed_worker_source_member(&f.api, RUNTIME, &f.worker.worker_id);
    assert_eq!(f.local(&f.headers("valid")).await.status, 200);
    f.api
        .config_store
        .revoke_workspace_runtime_binding(TEST_WORKSPACE_ID, RUNTIME, "revoked")
        .unwrap();
    assert_eq!(f.local(&f.headers("valid")).await.status, 403);
    assert!(!f.http(f.headers("valid")).await.is_success());
}

#[tokio::test]
async fn local_connection_returns_own_binding_without_granting_protected_operations() {
    let f = Fixture::new().await;
    seed_worker_source_member(&f.api, RUNTIME, &f.worker.worker_id);
    let other = open_subjektiv_store(&f.api)
        .unwrap()
        .create_subject(crate::subjektiv::SubjectRole::new("other").unwrap())
        .unwrap()
        .id;
    set_test_subject_policy_as_owner(
        &f.api,
        &f.subject,
        test_operation_assignment(&f.api, &["session.record"]),
        Default::default(),
    );
    assert!(
        authorize_subjektiv_operation(
            &f.api,
            &f.worker,
            TEST_WORKSPACE_ID,
            &f.subject,
            "session.record"
        )
        .is_ok()
    );
    assert!(
        authorize_subjektiv_operation(
            &f.api,
            &f.worker,
            TEST_WORKSPACE_ID,
            &other,
            "session.record"
        )
        .is_err()
    );
    set_test_subject_policy_as_owner(
        &f.api,
        &f.subject,
        test_operation_assignment(&f.api, &[]),
        Default::default(),
    );
    assert_eq!(
        f.local(&f.headers("valid")).await.status,
        200,
        "identity inspection is not session.record"
    );
    assert!(
        authorize_subjektiv_operation(
            &f.api,
            &f.worker,
            TEST_WORKSPACE_ID,
            &f.subject,
            "session.record"
        )
        .is_err()
    );
    let ordinary = RuntimeWorkerRef::new(RUNTIME, "ordinary-member");
    seed_worker_source_member(&f.api, RUNTIME, &ordinary.worker_id);
    let mut other_worker = f;
    other_worker.worker = ordinary;
    assert_eq!(
        other_worker
            .local(&other_worker.headers("valid"))
            .await
            .status,
        403,
        "catalog membership is not a body binding"
    );
}

#[tokio::test]
async fn local_connection_fences_a_terminal_body_lease() {
    let f = Fixture::new().await;
    seed_worker_source_member(&f.api, RUNTIME, &f.worker.worker_id);
    assert_eq!(f.local(&f.headers("valid")).await.status, 200);
    // This fixture has no execution. Build the terminal negative-case state via
    // the Store's canonical release records, not by rewriting singleton rows.
    // The E2E suite separately covers a real public release and successor start.
    let lease = f
        .api
        .config_store
        .require_current_worker_singleton_owner(TEST_WORKSPACE_ID, &f.worker)
        .unwrap()
        .unwrap();
    f.api
        .config_store
        .reserve_subject_release(
            TEST_WORKSPACE_ID,
            &lease,
            "fixture-binding",
            "terminal-fixture",
        )
        .unwrap();
    f.api
        .config_store
        .confirm_subject_release_proof(
            TEST_WORKSPACE_ID,
            &lease,
            "fixture-binding",
            "terminal-fixture",
            false,
        )
        .unwrap();
    f.api
        .config_store
        .release_subject_singleton(
            TEST_WORKSPACE_ID,
            &lease,
            "fixture-binding",
            "terminal-fixture",
        )
        .unwrap();
    assert_eq!(f.local(&f.headers("valid")).await.status, 403);
    assert!(!f.http(f.headers("valid")).await.is_success());
}

#[tokio::test]
async fn local_connection_rejects_reserved_workspace_deletion_like_catalog_http() {
    use crate::workspace_deletion::WorkspaceDeletionStore;
    let f = Fixture::new().await;
    seed_worker_source_member(&f.api, RUNTIME, &f.worker.worker_id);
    f.api
        .config_store
        .complete_worker_create_reservation(TEST_WORKSPACE_ID, f.worker.worker_id.parse().unwrap())
        .unwrap();
    let lease = f
        .api
        .store
        .require_current_worker_singleton_owner(TEST_WORKSPACE_ID, &f.worker)
        .unwrap()
        .unwrap();
    assert_eq!(f.local(&f.headers("valid")).await.status, 200);
    assert_eq!(f.http(f.headers("valid")).await, StatusCode::OK);
    let workspace = f
        .api
        .store
        .get_workspace(TEST_WORKSPACE_ID)
        .await
        .unwrap()
        .unwrap();
    f.api
        .store
        .upsert_workspace(&WorkspaceRecord {
            workspace_id: "retained-connection-workspace".into(),
            display_name: "Retain".into(),
            ..workspace.clone()
        })
        .await
        .unwrap();
    f.api
        .config_store
        .reserve_workspace_deletion(
            &workspace.owner_account_id,
            TEST_WORKSPACE_ID,
            &server_api::WorkspaceDeletionRequest {
                operation_id: "reserve-connection-workspace-deletion".into(),
                expected_workspace_updated_at: workspace.updated_at,
                confirmation: workspace.display_name,
            },
        )
        .unwrap();
    assert_eq!(
        f.api
            .store
            .get_workspace(TEST_WORKSPACE_ID)
            .await
            .unwrap()
            .unwrap()
            .state,
        "deleting"
    );
    assert!(
        f.api
            .store
            .worker_registry_projection(TEST_WORKSPACE_ID, &f.worker)
            .unwrap()
            .is_some()
    );
    assert_eq!(
        f.api
            .store
            .require_current_worker_singleton_owner(TEST_WORKSPACE_ID, &f.worker)
            .unwrap(),
        Some(lease.clone())
    );
    // Retained trust/registry/lease cannot replace current Workspace admission.
    let headers = f.headers("valid");
    assert_eq!(f.local(&headers).await.status, 409);
    assert_eq!(
        f.local(&headers).await.status,
        403,
        "rejected request still consumes its proof"
    );
    let headers = f.headers("valid");
    assert_eq!(f.http(headers.clone()).await, StatusCode::CONFLICT);
    assert_eq!(
        f.http(headers).await,
        StatusCode::UNAUTHORIZED,
        "catalog replay"
    );
    assert_eq!(f.local(&f.headers("signature")).await.status, 403);
    assert_eq!(
        f.http(f.headers("signature")).await,
        StatusCode::UNAUTHORIZED
    );
    assert!(
        f.api
            .store
            .worker_registry_projection(TEST_WORKSPACE_ID, &f.worker)
            .unwrap()
            .is_some()
    );
    assert_eq!(
        f.api
            .store
            .require_current_worker_singleton_owner(TEST_WORKSPACE_ID, &f.worker)
            .unwrap(),
        Some(lease)
    );
}
