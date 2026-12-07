//! Real generated create/get routes, capability verification and Runtime catalog,
//! with only execution replaced by a synchronous HTTP callback. A single-thread
//! reactor exposes starvation; this is not coverage of Server inventory policy.
use super::*;
use std::io::{Read as _, Write as _};
use std::time::Duration;

struct CallbackBackend {
    address: std::net::SocketAddr,
    identity: RuntimeIdentityMaterial,
    trust: WorkspaceIssuerTrustRecord,
    entered: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    release: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    completed: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
}

impl CallbackBackend {
    fn lookup(&self, request: &WorkerExecutionSpawnRequest) -> serde_json::Value {
        if let Some(entered) = self.entered.lock().unwrap().take() {
            let _ = entered.send(());
        }
        if let Some(release) = self.release.lock().unwrap().take() {
            release.recv_timeout(Duration::from_secs(5)).unwrap();
        }
        let path = format!("/v1/workers/{}", request.worker_ref.worker_id);
        let claims = signed_claims(&self.trust, "GET", &path, &[]);
        let token =
            issue_workspace_capability_token(&self.identity.signing_key().unwrap(), &claims)
                .unwrap();
        // Socket timeouts bound even the broken implementation, whose blocked
        // reactor cannot drive a Tokio timeout or accept this callback.
        let mut socket =
            std::net::TcpStream::connect_timeout(&self.address, Duration::from_secs(5)).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        socket
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        write!(socket, "GET {path} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {token}\r\n{}: workspace-a\r\nConnection: close\r\n\r\n", self.address, RUNTIME_WORKSPACE_SCOPE_HEADER).unwrap();
        let mut response = String::new();
        socket.read_to_string(&mut response).unwrap();
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        let (_, body) = response.split_once("\r\n\r\n").unwrap();
        serde_json::from_str(body).unwrap()
    }
}

impl WorkerExecutionBackend for CallbackBackend {
    fn backend_id(&self) -> &str {
        "callback-test"
    }

    fn spawn_worker(&self, request: WorkerExecutionSpawnRequest) -> WorkerExecutionSpawnResult {
        let response = self.lookup(&request);
        assert_eq!(
            response["worker"]["worker_id"],
            request.worker_ref.worker_id.to_string()
        );
        assert_eq!(response["worker"]["workspace_id"], "workspace-a");
        if let Some(completed) = self.completed.lock().unwrap().take() {
            let _ = completed.send(());
        }
        AcceptingBackend.spawn_worker(request)
    }

    fn restore_worker(&self, _: WorkerExecutionRestoreRequest) -> WorkerExecutionSpawnResult {
        panic!("new creation must not restore")
    }

    fn dispatch_input(&self, _: &WorkerRef, _: WorkerInput) -> WorkerExecutionResult {
        panic!("fixture sends no initial input")
    }

    fn stop_worker(&self, _: &WorkerRef) -> WorkerExecutionResult {
        WorkerExecutionResult::accepted(WorkerExecutionOperation::Stop)
    }
}

struct AbortServer(tokio::task::JoinHandle<()>);
impl Drop for AbortServer {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[tokio::test(flavor = "current_thread")]
async fn create_allows_authenticated_lookup_during_synchronous_startup() {
    callback_creation(false).await;
}

#[tokio::test(flavor = "current_thread")]
async fn cancelled_create_waiter_retains_scope_and_creation_ownership() {
    callback_creation(true).await;
}

async fn callback_creation(cancel_waiter: bool) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let identity = RuntimeIdentityMaterial::generate("callback-workspace-key").unwrap();
    let trust = workspace_trust(&identity);
    let (entered, started) = tokio::sync::oneshot::channel();
    let (release, wait_for_release) = std::sync::mpsc::channel();
    let (completed, done) = tokio::sync::oneshot::channel();
    let backend = Arc::new(CallbackBackend {
        address: listener.local_addr().unwrap(),
        identity: identity.clone(),
        trust: trust.clone(),
        entered: Mutex::new(Some(entered)),
        release: Mutex::new(cancel_waiter.then_some(wait_for_release)),
        completed: Mutex::new(Some(completed)),
    });
    let runtime = Runtime::with_execution_backend(RuntimeOptions::default(), backend).unwrap();
    runtime
        .store_config_bundle(test_bundle(ProfileSelector::Builtin(
            "builtin:coder".into(),
        )))
        .unwrap();
    let app = runtime_http_router_with_workspace_auth(
        runtime.clone(),
        None,
        workspace_test_auth(vec![trust.clone()]),
    );
    let server_app = app.clone();
    let _server = AbortServer(tokio::spawn(async move {
        axum::serve(listener, server_app).await.unwrap();
    }));
    let mut request = task_request("reentrant startup lookup");
    request.workspace_api = Some(WorkspaceApiRef {
        workspace_id: "workspace-a".into(),
        base_url: "https://backend.test".into(),
    });
    let worker_id = request.worker_id;
    let body = serde_json::to_vec(&request).unwrap();
    let claims = signed_claims(&trust, "POST", "/v1/workers", &body);

    // The signed scope must still reject a mismatched body before execution.
    let mut mismatched = request.clone();
    mismatched.worker_id = WorkerId::now_v7();
    mismatched.workspace_api.as_mut().unwrap().workspace_id = "workspace-b".into();
    let bad_body = serde_json::to_vec(&mismatched).unwrap();
    let bad_claims = signed_claims(&trust, "POST", "/v1/workers", &bad_body);
    let refused =
        signed_request(app.clone(), &identity, &bad_claims, bad_body, "workspace-a").await;
    assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        read_control_cause(refused).await,
        protocol::control_failure::RuntimeControlCause::InvalidRequest
    );

    let waiter =
        tokio::spawn(
            async move { signed_request(app, &identity, &claims, body, "workspace-a").await },
        );
    tokio::time::timeout(Duration::from_secs(10), started)
        .await
        .unwrap()
        .unwrap();
    if cancel_waiter {
        waiter.abort();
        assert!(waiter.await.unwrap_err().is_cancelled());
        release.send(()).unwrap();
    } else {
        let response = tokio::time::timeout(Duration::from_secs(10), waiter)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let response: runtime_api::WorkerResponse = read_json(response).await;
        assert_eq!(response.worker.worker_id.to_string(), worker_id.to_string());
        assert_eq!(response.worker.workspace_id.as_deref(), Some("workspace-a"));
    }
    tokio::time::timeout(Duration::from_secs(10), done)
        .await
        .unwrap()
        .unwrap();
    // Drain the blocking owner by replaying the same operation: this must not
    // issue a second spawn or return while its original result is unavailable.
    let scope = RuntimeWorkspaceScope::new("workspace-a", "https://backend.test");
    let summary =
        tokio::task::spawn_blocking(move || runtime.create_worker_scoped(&scope, request))
            .await
            .unwrap()
            .unwrap();
    assert_eq!(summary.worker_id, worker_id);
    assert_eq!(summary.workspace_id.as_deref(), Some("workspace-a"));
}
