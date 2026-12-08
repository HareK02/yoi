use super::*;
use crate::store::{
    AccountRecord, SqliteWorkspaceStore, WorkspaceRecord, WorkspaceRuntimeBinding,
    WorkspaceSigningIdentityRecord,
};
use crate::workspace_signing_identity::{
    InMemoryWorkspaceSigningMaterialStore, WorkspaceSigningMaterialStore,
    WorkspaceSigningPrivateMaterial, public_key_fingerprint,
};
use worker_runtime::auth::RuntimeIdentityMaterial;
use worker_runtime::workspace_issuer::{
    InMemoryWorkspaceClaimReplayProtection, VerifiedWorkspaceCapability,
    WorkspaceCapabilityExpectation, WorkspaceCapabilityVerificationError,
    WorkspaceCapabilityVerifier, WorkspaceIssuerTrustRecord, WorkspaceIssuerTrustState,
};

const WORKSPACE: &str = "workspace-auth-test";
const RUNTIME: &str = "runtime-auth-test";
const BACKEND: &str = "https://backend.test";
const PATH: &str = "/v1/ping?probe=1";

struct Fixture {
    _temp: tempfile::TempDir,
    store: Arc<SqliteWorkspaceStore>,
    materials: Arc<InMemoryWorkspaceSigningMaterialStore>,
    service: WorkspaceSigningIdentityService,
    authorizer: WorkspaceRuntimeAuthorization,
    binding: WorkspaceRuntimeBinding,
    identity: WorkspaceSigningIdentityRecord,
}

impl Fixture {
    async fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let store =
            Arc::new(SqliteWorkspaceStore::open_for_test(temp.path().join("server.db")).unwrap());
        store
            .upsert_account(&AccountRecord {
                account_id: "owner".into(),
                kind: "user".into(),
                handle: "owner".into(),
                display_name: "Owner".into(),
                created_at: "1".into(),
                updated_at: "1".into(),
            })
            .unwrap();
        store
            .upsert_workspace(&WorkspaceRecord {
                workspace_id: WORKSPACE.into(),
                owner_account_id: "owner".into(),
                display_name: "Workspace".into(),
                state: "active".into(),
                created_at: "1".into(),
                updated_at: "1".into(),
            })
            .await
            .unwrap();
        let materials = Arc::new(InMemoryWorkspaceSigningMaterialStore::default());
        let service = WorkspaceSigningIdentityService::new(store.clone(), materials.clone());
        let identity = service.provision_existing(WORKSPACE, "owner").unwrap();
        let runtime_identity = RuntimeIdentityMaterial::generate(RUNTIME).unwrap();
        store
            .upsert_workspace_runtime_binding(
                WorkspaceRuntimeBinding {
                    workspace_id: WORKSPACE.into(),
                    runtime_id: RUNTIME.into(),
                    display_name: "Runtime".into(),
                    base_url: "https://runtime.test".into(),
                    public_key_fingerprint: public_key_fingerprint(&runtime_identity.public_key)
                        .unwrap(),
                    public_key: runtime_identity.public_key,
                    binding_id: String::new(),
                    authentication_mode: WorkspaceRuntimeAuthenticationMode::WorkspaceIdentity,
                    created_at: "1".into(),
                    updated_at: "1".into(),
                    revoked_at: None,
                },
                false,
            )
            .unwrap();
        let binding = store
            .get_workspace_runtime_binding(WORKSPACE, RUNTIME)
            .unwrap()
            .unwrap();
        let authorizer = WorkspaceRuntimeAuthorization::new(
            store.clone(),
            service.clone(),
            BACKEND,
            binding.clone(),
        );
        Self {
            _temp: temp,
            store,
            materials,
            service,
            authorizer,
            binding,
            identity,
        }
    }

    fn issue(&self) -> Result<String, RuntimeDiagnostic> {
        self.authorizer
            .issue("GET", PATH, RUNTIME_PING_PERMISSION, None, b"")
    }

    fn verifier(&self) -> WorkspaceCapabilityVerifier {
        WorkspaceCapabilityVerifier::new(
            vec![WorkspaceIssuerTrustRecord {
                workspace_id: WORKSPACE.into(),
                backend_url: BACKEND.into(),
                key_id: self.identity.key_id.clone(),
                algorithm: "ed25519".into(),
                public_key: self.identity.public_key.clone().unwrap(),
                public_key_fingerprint: self.identity.public_key_fingerprint.clone().unwrap(),
                trust_id: uuid::Uuid::now_v7().to_string(),
                state: WorkspaceIssuerTrustState::Active,
                registered_at_unix: Utc::now().timestamp(),
                updated_at_unix: Utc::now().timestamp(),
            }],
            Arc::new(InMemoryWorkspaceClaimReplayProtection::default()),
        )
        .unwrap()
    }

    // Fixture-only rotation: deliberately no production rotation API or live database.
    fn rotate_identity(&mut self) {
        let key_id = "WK-rotated";
        let material_ref = format!("workspace-signing/{WORKSPACE}/{key_id}");
        let material = WorkspaceSigningPrivateMaterial::generate(WORKSPACE, key_id).unwrap();
        let public_key = material.validate_and_public_key(WORKSPACE, key_id).unwrap();
        let fingerprint = public_key_fingerprint(&public_key).unwrap();
        self.materials
            .put_if_absent(&material_ref, &material)
            .unwrap();
        self.store.with_conn(|conn| {
            conn.execute("UPDATE workspace_signing_identities SET key_id = ?1, public_key = ?2, public_key_fingerprint = ?3, private_material_ref = ?4 WHERE workspace_id = ?5",
                rusqlite::params![key_id, public_key, fingerprint, material_ref, WORKSPACE])?;
            Ok(())
        }).unwrap();
        self.identity = self.service.get_validated(WORKSPACE).unwrap();
    }
}

fn verify(
    verifier: &WorkspaceCapabilityVerifier,
    token: &str,
) -> Result<VerifiedWorkspaceCapability, WorkspaceCapabilityVerificationError> {
    verifier.verify(
        token,
        &WorkspaceCapabilityExpectation {
            workspace_id: WORKSPACE,
            runtime_id: RUNTIME,
            worker_id: None,
            operation: RUNTIME_PING_PERMISSION,
            method: "GET",
            path_and_query: PATH,
            body_digest: &workspace_request_body_digest(b""),
            now_unix: Utc::now().timestamp(),
        },
    )
}

#[tokio::test]
async fn authorizer_token_authenticates_actual_request_without_prior_verification_record() {
    let fixture = Fixture::new().await;
    let token = fixture.issue().unwrap();
    let verifier = fixture.verifier();
    let authenticated = verify(&verifier, &token).unwrap();
    assert_eq!(authenticated.workspace_id, WORKSPACE);
    assert_eq!(authenticated.issuer_key_id, fixture.identity.key_id);
    assert_eq!(
        verify(&verifier, &token).unwrap_err(),
        WorkspaceCapabilityVerificationError::Replay
    );
    let token = fixture.issue().unwrap();
    let wrong_request = WorkspaceCapabilityExpectation {
        workspace_id: WORKSPACE,
        runtime_id: RUNTIME,
        worker_id: None,
        operation: RUNTIME_PING_PERMISSION,
        method: "GET",
        path_and_query: "/v1/ping?probe=2",
        body_digest: &workspace_request_body_digest(b""),
        now_unix: Utc::now().timestamp(),
    };
    assert_eq!(
        verifier.verify(&token, &wrong_request).unwrap_err(),
        WorkspaceCapabilityVerificationError::WrongPathAndQuery
    );
}

#[tokio::test]
async fn existing_authorizer_selects_rotated_workspace_key_and_new_runtime_trust() {
    let mut fixture = Fixture::new().await;
    let old_verifier = fixture.verifier();
    let old_token = fixture.issue().unwrap();
    fixture.rotate_identity();
    let new_token = fixture.issue().unwrap();
    let new_verifier = fixture.verifier();
    assert_eq!(
        verify(&new_verifier, &new_token).unwrap().issuer_key_id,
        "WK-rotated"
    );
    assert_eq!(
        verify(&new_verifier, &old_token).unwrap_err(),
        WorkspaceCapabilityVerificationError::WrongIssuerKey
    );
    assert_eq!(
        verify(&old_verifier, &new_token).unwrap_err(),
        WorkspaceCapabilityVerificationError::WrongIssuerKey
    );
    // Changing Workspace authority did not replace or copy metadata into the connection.
    assert_eq!(
        fixture
            .store
            .get_workspace_runtime_binding(WORKSPACE, RUNTIME)
            .unwrap()
            .unwrap(),
        fixture.binding
    );
}

#[tokio::test]
async fn replaced_or_revoked_connection_rejects_stale_authorizer() {
    for revoked in [false, true] {
        let fixture = Fixture::new().await;
        fixture.issue().unwrap();
        if revoked {
            fixture
                .store
                .revoke_workspace_runtime_binding(WORKSPACE, RUNTIME, "2")
                .unwrap();
        } else {
            let mut replacement = fixture.binding.clone();
            replacement.base_url = "https://replacement-runtime.test".into();
            fixture
                .store
                .upsert_workspace_runtime_binding(replacement, true)
                .unwrap();
        }
        assert_eq!(
            fixture.issue().unwrap_err().code,
            "workspace_runtime_authorization_stale"
        );
    }
}

#[tokio::test]
async fn missing_workspace_signing_material_rejects_authorization_without_fallback() {
    let fixture = Fixture::new().await;
    fixture
        .materials
        .delete(&fixture.identity.private_material_ref)
        .unwrap();
    let error = fixture.issue().unwrap_err();
    assert_eq!(error.code, "workspace_runtime_authorization_unavailable");
    assert!(
        error.message.contains("private material is missing"),
        "{}",
        error.message
    );
}

#[tokio::test]
async fn capability_claims_must_match_current_workspace_identity_before_signing() {
    let mut fixture = Fixture::new().await;
    let now = Utc::now().timestamp();
    let mut claims = WorkspaceCapabilityClaims {
        issuer: BACKEND.into(),
        issuer_workspace_id: WORKSPACE.into(),
        issuer_key_id: fixture.identity.key_id.clone(),
        issuer_public_key_fingerprint: fixture.identity.public_key_fingerprint.clone().unwrap(),
        runtime_id: RUNTIME.into(),
        worker_id: None,
        operation: RUNTIME_PING_PERMISSION.into(),
        method: "GET".into(),
        path_and_query: PATH.into(),
        body_digest: workspace_request_body_digest(b""),
        iat: now,
        exp: now + 60,
        jti: uuid::Uuid::now_v7().to_string(),
    };
    let token = fixture
        .service
        .issue_workspace_capability(WORKSPACE, &claims)
        .unwrap();
    verify(&fixture.verifier(), &token).unwrap();
    for field in ["workspace", "key", "fingerprint"] {
        let mut mismatched = claims.clone();
        match field {
            "workspace" => mismatched.issuer_workspace_id = "another-workspace".into(),
            "key" => mismatched.issuer_key_id = "WK-another".into(),
            "fingerprint" => {
                mismatched.issuer_public_key_fingerprint = format!("sha256:{}", "0".repeat(64))
            }
            _ => unreachable!(),
        }
        assert!(
            matches!(fixture.service.issue_workspace_capability(WORKSPACE, &mismatched),
            Err(Error::WorkspaceSigningIdentity { ref code, .. }) if code == "workspace_capability_identity_mismatch"),
            "{field}"
        );
    }
    fixture.rotate_identity();
    assert!(
        matches!(fixture.service.issue_workspace_capability(WORKSPACE, &claims),
        Err(Error::WorkspaceSigningIdentity { ref code, .. }) if code == "workspace_capability_identity_mismatch")
    );
    claims.issuer_key_id = fixture.identity.key_id.clone();
    claims.issuer_public_key_fingerprint = fixture.identity.public_key_fingerprint.clone().unwrap();
    let token = fixture
        .service
        .issue_workspace_capability(WORKSPACE, &claims)
        .unwrap();
    verify(&fixture.verifier(), &token).unwrap();
}

#[tokio::test]
async fn remote_workdir_authorization_failures_keep_safe_reason_without_dispatch_or_fallback() {
    use workdir::WorkdirFailureReason as Reason;
    use workdir::http::{OpenWorkdirSessionRequest, RemoteWorkdirSession, WorkdirTransportError};
    for case in ["stale", "missing_material", "missing_authorization"] {
        let fixture = Fixture::new().await;
        if case == "stale" {
            fixture
                .store
                .revoke_workspace_runtime_binding(WORKSPACE, RUNTIME, "revoked")
                .unwrap();
        } else if case == "missing_material" {
            fixture
                .materials
                .delete(&fixture.identity.private_material_ref)
                .unwrap();
        }
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let authorization = RemoteWorkdirAuthorization {
            workspace_authorization: (case != "missing_authorization")
                .then(|| fixture.authorizer.clone()),
            fallback_bearer_token: (case != "missing_authorization")
                .then(|| "bearer-secret".into()),
        };
        let error = RemoteWorkdirSession::open_with_authorization(
            reqwest::Client::builder().no_proxy().build().unwrap(),
            format!("http://{}", listener.local_addr().unwrap())
                .parse()
                .unwrap(),
            Arc::new(authorization),
            workdir::Workdir::new("workdir-secret").id().clone(),
            OpenWorkdirSessionRequest::default(),
        )
        .await
        .unwrap_err();
        let reason = match case {
            "stale" => Reason::AuthorizationStale,
            "missing_material" => Reason::AuthorizationUnavailable,
            _ => Reason::AuthorizationMissing,
        };
        assert_eq!(error.failure_reason(), Some(reason));
        assert_eq!(reason.stage().as_str(), "authorization_preparation");
        let transport = WorkdirTransportError::from_workdir_error(&error);
        assert_eq!(transport.code.http_status(), 503);
        assert_eq!(transport.message, "Workdir session is unavailable");
        assert!(
            !serde_json::to_string(&transport)
                .unwrap()
                .contains("secret")
        );
        let debug = format!("{error:?}");
        for secret in [
            "secret",
            "workspace-signing/",
            "private material",
            "Authorization:",
            "Bearer ",
        ] {
            assert!(!debug.contains(secret), "{case}: {debug}");
        }
        assert!(
            matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock),
            "authorization failure sent HTTP or fell back"
        );
    }
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inventory_capacity_reaches_signed_runtime_route_and_local_provider_with_bounded_faults() {
    // The observation opener is the only substitute. HTTP signing/verification,
    // inventory client, Runtime admission and descriptor measurement are real.
    use std::sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    };
    use workdir::{
        FilesystemCapacityRequest, LocalWorkdirSession, Workdir, WorkdirError,
        WorkdirFailureReason, WorkdirSessionHandle,
    };
    use worker_runtime::execution::{
        WorkerExecutionBackend, WorkerExecutionResult, WorkerExecutionSpawnRequest,
        WorkerExecutionSpawnResult,
    };
    use worker_runtime::{Runtime, RuntimeOptions, RuntimeWorkspaceScope};
    struct Backend {
        root: PathBuf,
        calls: AtomicUsize,
        gate: Mutex<
            Option<(
                tokio::sync::oneshot::Sender<()>,
                std::sync::mpsc::Receiver<()>,
            )>,
        >,
    }
    impl WorkerExecutionBackend for Backend {
        fn backend_id(&self) -> &str {
            "capacity-route-only"
        }
        fn spawn_worker(&self, _: WorkerExecutionSpawnRequest) -> WorkerExecutionSpawnResult {
            panic!("capacity cannot spawn")
        }
        fn dispatch_input(
            &self,
            _: &worker_runtime::identity::WorkerRef,
            _: worker_runtime::interaction::WorkerInput,
        ) -> WorkerExecutionResult {
            panic!("capacity cannot dispatch input")
        }
        fn open_workdir_session(
            &self,
            _: &str,
        ) -> Result<
            WorkdirSessionHandle,
            worker_runtime::working_directory::WorkingDirectoryDiagnostic,
        > {
            panic!("capacity cannot open credential-bearing session")
        }
        fn open_workdir_observation_session(
            &self,
            id: &str,
        ) -> Result<WorkdirSessionHandle, WorkdirError> {
            assert_eq!(id, "capacity-id");
            self.calls.fetch_add(1, Ordering::SeqCst);
            if let Some((entered, release)) = self.gate.lock().unwrap().take() {
                entered.send(()).unwrap();
                release.recv_timeout(Duration::from_secs(5)).unwrap();
            }
            Ok(Arc::new(LocalWorkdirSession::external_read_only(
                Workdir::new(id),
                &self.root,
                workdir::BoundedReadLimits::EXTERNAL_DEFAULT,
            )?))
        }
    }
    tokio::time::timeout(Duration::from_secs(15), async {
        let fixture = Fixture::new().await;
        let root = tempfile::tempdir().unwrap();
        let backend = Arc::new(Backend {
            root: root.path().into(),
            calls: AtomicUsize::new(0),
            gate: Mutex::new(None),
        });
        let runtime =
            Runtime::with_execution_backend(RuntimeOptions::default(), backend.clone()).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let mut config = RemoteRuntimeConfig::new(RUNTIME, "Runtime", &base, None)
            .with_timeout(Duration::from_secs(2));
        config.workspace_authorization = Some(fixture.authorizer.clone());
        let mut remote =
            RemoteWorkerRuntime::new(config, WORKSPACE.into(), BACKEND.into()).unwrap();
        let app = worker_runtime::http_server::runtime_http_router_with_workspace_auth(
            runtime.clone(),
            None,
            worker_runtime::http_server::WorkspaceRuntimeHttpAuth {
                verifier: fixture.verifier(),
                runtime_id: RUNTIME.into(),
            },
        );
        let mut server = tokio::task::JoinSet::new();
        server.spawn(async move { axum::serve(listener, app).await.unwrap() });
        let request = FilesystemCapacityRequest {
            path: workdir::WorkdirPath::root(),
        };
        let observed = remote
            .filesystem_capacity("capacity-id", request.clone())
            .await
            .unwrap();
        assert!(observed.total_bytes.get() > 0);
        assert_eq!(observed.path, request.path);
        assert_eq!(backend.calls.load(Ordering::SeqCst), 1);
        assert!(
            !serde_json::to_string(&observed)
                .unwrap()
                .contains(root.path().to_str().unwrap())
        );
        let owner = RuntimeWorkspaceScope::new(WORKSPACE, BACKEND);
        assert!(runtime.list_workers_scoped(&owner).unwrap().is_empty());
        // Rejected capability goes through the actual Runtime middleware, not a
        // fixture response. It must never reach the provider or become HTTP502.
        let mut unauthorized = remote.clone();
        unauthorized.workspace_authorization = None;
        unauthorized.bearer_token = Some("invalid-capability".into());
        let refusal = unauthorized
            .filesystem_capacity("capacity-id", request.clone())
            .await
            .unwrap_err();
        assert!(
            matches!(refusal.classification_source(), WorkdirError::Denied(_)),
            "{refusal:?}"
        );
        assert_eq!(backend.calls.load(Ordering::SeqCst), 1);
        // Keep the real provider opener in flight until the client's short
        // deadline expires; cleanup admission cannot be released by disconnect.
        let (entered, wait) = tokio::sync::oneshot::channel();
        let (release, gate) = std::sync::mpsc::channel();
        *backend.gate.lock().unwrap() = Some((entered, gate));
        remote.request_timeout = Duration::from_millis(100);
        let slow = remote.clone();
        let slow_request = request.clone();
        let pending =
            tokio::spawn(
                async move { slow.filesystem_capacity("capacity-id", slow_request).await },
            );
        wait.await.unwrap();
        let timed_out = pending.await.unwrap().unwrap_err();
        assert_eq!(
            timed_out.failure_reason(),
            Some(WorkdirFailureReason::HttpTimeout)
        );
        assert!(runtime.cleanup_working_directory("capacity-id").is_err());
        release.send(()).unwrap();
        server.shutdown().await;
        // Socket loss is injected below the HTTP provider. Do not call this a
        // successful Runtime-route run: success above used the complete route.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        remote.base_url = format!("http://{}", listener.local_addr().unwrap());
        remote.request_timeout = Duration::from_secs(2);
        let peer = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            drop(socket);
        });
        let lost = remote
            .filesystem_capacity("capacity-id", request)
            .await
            .unwrap_err();
        assert!(
            matches!(
                lost.failure_reason(),
                Some(WorkdirFailureReason::HttpTransfer | WorkdirFailureReason::HttpConnect)
            ),
            "{lost:?}"
        );
        peer.await.unwrap();
        assert!(runtime.list_workers_scoped(&owner).unwrap().is_empty());
    })
    .await
    .expect("bounded inventory Runtime integration");
}
