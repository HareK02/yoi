use axum::{
    Json, Router,
    http::Uri,
    response::IntoResponse,
    routing::{get, post},
};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use server_api::{
    RuntimeEnrollment, RuntimeEnrollmentState, SignedRuntimeEnrollmentRequest,
    WorkspacePublicIdentityBundle, runtime_enrollment_id, runtime_enrollment_signing_bytes,
};
use sha2::{Digest, Sha256};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use worker_runtime::auth::RuntimeIdentityMaterial;

// The CLI HTTP transport and local auth/receipt persistence are real. Only the remote
// Workspace is replaced here; its router/SQL/authority connection is tested by the Server.
pub(crate) struct Server {
    pub(crate) url: String,
    pub(crate) requests: Arc<Mutex<Vec<SignedRuntimeEnrollmentRequest>>>,
    pub(crate) bundle: Arc<Mutex<WorkspacePublicIdentityBundle>>,
    pub(crate) lose_next_response: Arc<AtomicBool>,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}
impl Server {
    pub(crate) async fn start() -> Self {
        Self::with_status_reply(|receipt| receipt).await
    }

    pub(crate) async fn with_status_reply(
        reply: impl Fn(RuntimeEnrollment) -> RuntimeEnrollment + Send + Sync + 'static,
    ) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let key = RuntimeIdentityMaterial::generate("workspace-key").unwrap();
        let bytes = worker_runtime::auth::decode_public_key(&key.public_key).unwrap();
        let fingerprint: String = Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let bundle = Arc::new(Mutex::new(WorkspacePublicIdentityBundle {
            workspace_id: "workspace-1".into(),
            backend_url: url.clone(),
            key_id: "workspace-key".into(),
            algorithm: "ed25519".into(),
            public_key: key.public_key,
            public_key_fingerprint: format!("sha256:{fingerprint}"),
        }));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let state = requests.clone();
        let b = bundle.clone();
        let lose_next_response = Arc::new(AtomicBool::new(false));
        let loss = lose_next_response.clone();
        let reply = Arc::new(reply);
        let handler = move |uri: Uri, Json(proof): Json<SignedRuntimeEnrollmentRequest>| {
            let state = state.clone();
            let loss = loss.clone();
            let reply = reply.clone();
            async move {
                let bytes =
                    worker_runtime::auth::decode_public_key(&proof.intent.public_bundle.public_key)
                        .unwrap();
                ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, bytes)
                    .verify(
                        &runtime_enrollment_signing_bytes(
                            &proof.intent,
                            proof.issued_at_unix,
                            proof.expires_at_unix,
                        ),
                        &URL_SAFE_NO_PAD.decode(&proof.signature).unwrap(),
                    )
                    .unwrap();
                state.lock().unwrap().push(proof.clone());
                if loss.swap(false, Ordering::SeqCst) {
                    // The signed intent reached the peer, but its response body
                    // cannot be delivered. Only this transport boundary is fake.
                    let stream = futures::stream::once(async {
                        Err::<String, _>(std::io::Error::other("response lost"))
                    });
                    return axum::response::Response::new(axum::body::Body::from_stream(stream));
                }
                let receipt = RuntimeEnrollment {
                    enrollment_id: runtime_enrollment_id(&proof.intent),
                    intent: proof.intent,
                    state: RuntimeEnrollmentState::Pending,
                    binding_id: None,
                    binding_current: false,
                    connection_test: None,
                    follow_up: None,
                };
                let receipt = if uri.path().ends_with("/status") {
                    reply(receipt)
                } else {
                    receipt
                };
                Json(receipt).into_response()
            }
        };
        let router = Router::new()
            .route(
                "/api/w/workspace-1/runtime-enrollment/identity",
                get(move || {
                    let b = b.clone();
                    async move { Json(b.lock().unwrap().clone()) }
                }),
            )
            .route(
                "/api/w/workspace-1/runtime-enrollment",
                post(handler.clone()),
            )
            .route(
                "/api/w/workspace-1/runtime-enrollment/status",
                post(handler),
            );
        let task = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        Self {
            url,
            requests,
            bundle,
            lose_next_response,
            task,
        }
    }
}
