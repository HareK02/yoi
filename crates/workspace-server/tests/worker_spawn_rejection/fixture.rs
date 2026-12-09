use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::{Router, routing::post};
use serde_json::{Value, json};
use server_api::launch_policy::WorkerCreationAuthorization;
use worker_runtime::auth::RuntimeIdentityMaterial;
use worker_runtime::catalog::ProfileSelector;
use worker_runtime::identity::WorkerId;
use worker_runtime::worker_source::RuntimeOwnedWorkspaceClient;
use yoi_workspace_server::hosts::{
    RemoteRuntimeConfig, WorkerSpawnAcceptanceRequirement, WorkerSpawnIntent, WorkerSpawnRequest,
};
use yoi_workspace_server::store::{
    AccountRecord, WorkspaceBootstrapRecord, WorkspaceRuntimeAuthenticationMode,
    WorkspaceRuntimeBinding,
};
use yoi_workspace_server::test_support::{FixedWorkerSeed, seed_fixed_worker};
use yoi_workspace_server::workspace_signing_identity::{
    FsWorkspaceSigningMaterialStore, WorkspaceSigningIdentityService,
    workspace_signing_material_root,
};
use yoi_workspace_server::{
    ControlPlaneStore, ServerConfig, SqliteWorkspaceStore, WorkspaceApi, WorkspaceRecord,
    build_router,
};

pub const WORKSPACE: &str = "0197a949-4b6b-7f2a-9d9a-1f87e3a4c501";
const RUNTIME: &str = "spawn-fixture-runtime";
const CONTROLLER: &str = "0197a949-4b6b-7f2a-9d9a-1f87e3a4c502";
const NOW: &str = "2026-12-09T00:00:00Z";

struct ServerTask(tokio::task::JoinHandle<()>);
impl Drop for ServerTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub struct Fixture {
    pub root: tempfile::TempDir,
    database: PathBuf,
    identity: RuntimeIdentityMaterial,
    base_url: String,
    child: WorkerCreationAuthorization,
    creates: Arc<AtomicUsize>,
    _backend: ServerTask,
    _runtime: ServerTask,
}

impl Fixture {
    pub async fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let database = root.path().join("server.sqlite");
        let store = SqliteWorkspaceStore::open(&database).unwrap();
        let account = AccountRecord {
            account_id: format!("fixture-account-{}", uuid::Uuid::now_v7()),
            kind: "user".into(),
            handle: format!("fixture-{}", uuid::Uuid::now_v7()),
            display_name: "Fixture owner".into(),
            created_at: NOW.into(),
            updated_at: NOW.into(),
        };
        store.upsert_account(&account).unwrap();
        let workspace = WorkspaceRecord {
            workspace_id: WORKSPACE.into(),
            owner_account_id: account.account_id.clone(),
            display_name: "Spawn rejection".into(),
            state: "active".into(),
            created_at: NOW.into(),
            updated_at: NOW.into(),
        };
        let identities = WorkspaceSigningIdentityService::new(
            Arc::new(store.clone()),
            Arc::new(FsWorkspaceSigningMaterialStore::new(
                workspace_signing_material_root(&database),
            )),
        );
        let (workspace_identity, operation) = identities
            .prepare_workspace_creation(
                "spawn-fixture-bootstrap",
                "spawn-fixture-bootstrap",
                WORKSPACE,
                &account.account_id,
            )
            .unwrap();
        store
            .create_workspace_bootstrap(
                &WorkspaceBootstrapRecord {
                    operation_key: "spawn-fixture-bootstrap".into(),
                    request_fingerprint: "spawn-fixture-bootstrap".into(),
                    workspace: workspace.clone(),
                    repository: None,
                },
                &workspace_identity,
                &operation,
            )
            .unwrap();

        let identity = RuntimeIdentityMaterial::generate(RUNTIME).unwrap();
        let runtime_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let runtime_url = format!("http://{}", runtime_listener.local_addr().unwrap());
        let creates = Arc::new(AtomicUsize::new(0));
        let received = creates.clone();
        let runtime_router = Router::new()
            .route(
                "/v1/workers",
                post(move || {
                    let received = received.clone();
                    async move {
                        received.fetch_add(1, Ordering::SeqCst);
                        axum::http::StatusCode::INTERNAL_SERVER_ERROR
                    }
                }),
            )
            .route("/v1/workers/{worker_id}", axum::routing::get(|axum::extract::Path(worker_id): axum::extract::Path<String>| async move {
                assert_eq!(worker_id, CONTROLLER, "only the offline controller may be observed");
                let response: runtime_api::WorkerResponse = serde_json::from_value(json!({"worker": {
                    "worker_ref": {"worker_id":CONTROLLER}, "worker_id":CONTROLLER,
                    "status":"idle", "lifecycle":"active", "execution_metadata_available":true,
                    "workspace_id":WORKSPACE, "profile":{"kind":"builtin","value":"builtin:coder"},
                    "display_name":"Controller", "profile_source":{
                        "id":"fixture-profile", "digest":"fixture-digest", "size_bytes":0,
                        "source_graph":{"source_count":0,"total_source_bytes":0,"entrypoints":{},"import_count":0}
                    }
                }})).unwrap();
                axum::Json(response)
            }))
            .fallback(|| async { axum::http::StatusCode::NOT_FOUND });
        let runtime = ServerTask(tokio::spawn(async move {
            axum::serve(runtime_listener, runtime_router).await.unwrap();
        }));
        store
            .upsert_workspace_runtime_binding(
                WorkspaceRuntimeBinding {
                    workspace_id: WORKSPACE.into(),
                    runtime_id: RUNTIME.into(),
                    display_name: "Fixture Runtime".into(),
                    base_url: runtime_url.clone(),
                    public_key: identity.public_key.clone(),
                    public_key_fingerprint: String::new(),
                    binding_id: String::new(),
                    authentication_mode: WorkspaceRuntimeAuthenticationMode::WorkspaceIdentity,
                    created_at: NOW.into(),
                    updated_at: NOW.into(),
                    revoked_at: None,
                },
                false,
            )
            .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let mut config = ServerConfig::local_dev(root.path(), workspace);
        config.database_path = database.clone();
        config.data_root = root.path().join("data");
        config.embedded_runtime_store_root = root.path().join("embedded-runtime");
        config.backend_base_url = Some(base_url.clone());
        config.remote_runtime_sources.push(RemoteRuntimeConfig {
            runtime_id: RUNTIME.into(),
            workspace_id: Some(WORKSPACE.into()),
            display_name: "Fixture Runtime".into(),
            base_url: runtime_url,
            bearer_token: None,
            workspace_authorization: None,
            strict_public_egress: false,
            cached_worker_creation_available: true,
            cached_os: "linux".into(),
            cached_arch: "x86_64".into(),
            cached_status: "connected".into(),
            timeout: Duration::from_secs(2),
        });
        let api = WorkspaceApi::new(config, Arc::new(store.clone()))
            .await
            .unwrap();
        use feature_permissions::{
            NamespaceId, NamespacePermissions, PermissionAssignment, PermissionKey,
            PermissionReference,
        };
        let permissions = PermissionAssignment {
            grants: vec![PermissionReference::Namespace(NamespacePermissions {
                namespace: NamespaceId::parse("worker").unwrap(),
                keys: vec![PermissionKey::parse("worker.create").unwrap()],
            })],
            ..Default::default()
        };
        let request = WorkerSpawnRequest {
            intent: WorkerSpawnIntent::WorkspaceCoding,
            requested_worker_name: Some("Controller".into()),
            singleton_key: None,
            acceptance: WorkerSpawnAcceptanceRequirement::SocketReady,
            profile: ProfileSelector::Builtin("builtin:coder".into()),
            authorization: Some(WorkerCreationAuthorization::Assignment {
                assignment: Some(permissions),
            }),
            resolved_core_execution_grant: None,
            initial_submit: vec![],
            workdir_attachment_requests: vec![],
            resolved_workdir_attachment_requests: vec![],
            resolved_workdir_attachments: vec![],
            resolved_config_bundle: None,
            resolved_workspace_api: None,
            resolved_subjektiv_memory_settings: None,
            feature_connections: Default::default(),
            resolved_feature_initialization: Default::default(),
            resolved_worker_observation_enabled: false,
            resolved_worker_observation_grants: vec![],
            resolved_control_operation: None,
            resolved_execution_grant: None,
        };
        seed_fixed_worker(
            &store,
            FixedWorkerSeed {
                workspace_id: WORKSPACE,
                owner_account_id: account.account_id,
                runtime_id: RUNTIME,
                worker_id: WorkerId::parse(CONTROLLER).unwrap(),
                allocation_key: "controller-fixture",
                request: &request,
            },
        )
        .unwrap();
        let backend = ServerTask(tokio::spawn(async move {
            axum::serve(listener, build_router(api)).await.unwrap();
        }));
        Self {
            root,
            database,
            identity,
            base_url,
            child: WorkerCreationAuthorization::Assignment {
                assignment: Some(Default::default()),
            },
            creates,
            _backend: backend,
            _runtime: runtime,
        }
    }

    pub fn client(&self) -> RuntimeOwnedWorkspaceClient {
        RuntimeOwnedWorkspaceClient::new(WORKSPACE, &self.base_url, RUNTIME, CONTROLLER)
            .with_runtime_request_source(&self.identity, &self.base_url)
    }
    pub fn input(&self) -> Value {
        json!({"runtime_id":RUNTIME, "profile":"builtin:coder", "operation_id":"missing-workdir-create", "authorization":self.child, "workdir_attachments":[{"alias":"main", "working_directory_id":"never-registered-workdir-canary"}]})
    }
    pub async fn require_request_authentication(&self) {
        use worker::WorkspaceClient;
        let response = reqwest::Client::new()
            .post(format!("{}/api/w/{WORKSPACE}/authorization/check", self.base_url))
            .json(&json!({"operation":"worker.create", "resource":{"kind":"workspace", "workspace_id":WORKSPACE}}))
            .send().await.unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::UNAUTHORIZED);
        let untrusted_key = RuntimeIdentityMaterial::generate(RUNTIME).unwrap();
        let client =
            RuntimeOwnedWorkspaceClient::new(WORKSPACE, &self.base_url, RUNTIME, CONTROLLER)
                .with_runtime_request_source(&untrusted_key, &self.base_url);
        let resource = server_api::authorization::PermissionResource::Workspace {
            workspace_id: WORKSPACE.into(),
        };
        let result = tokio::task::spawn_blocking(move || {
            client.authorize_operation("worker.create", &resource)
        })
        .await
        .unwrap();
        assert!(
            result.is_err(),
            "same claimed Runtime/Worker with an untrusted signing key must fail"
        );
    }
    pub fn dispatches(&self) -> usize {
        self.creates.load(Ordering::SeqCst)
    }
    fn db(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(&self.database).unwrap()
    }
    pub fn counts(&self) -> (i64, i64) {
        let conn = self.db();
        (
            conn.query_row(
                "SELECT COUNT(*) FROM worker_create_reservations WHERE workspace_id=?1",
                [WORKSPACE],
                |r| r.get(0),
            )
            .unwrap(),
            conn.query_row(
                "SELECT COUNT(*) FROM worker_workdir_attachment_reservations WHERE workspace_id=?1",
                [WORKSPACE],
                |r| r.get(0),
            )
            .unwrap(),
        )
    }
    pub fn arm_tripwires(&self) {
        let conn = self.db();
        // Persistent triggers are visible to the Backend's separate pooled connection.
        // Arm only after normal bootstrap and the completed controller reservation.
        for table in [
            "worker_create_reservations",
            "worker_workdir_attachment_reservations",
        ] {
            conn.execute_batch(&format!("CREATE TRIGGER fixture_no_insert_{table} BEFORE INSERT ON {table} WHEN NEW.workspace_id='{WORKSPACE}' BEGIN SELECT RAISE(ABORT, 'fixture-reservation-tripwire'); END;")).unwrap();
        }
        self.verify_tripwires();
    }
    pub fn verify_tripwires(&self) {
        let before = self.counts();
        let mut conn = self.db();
        let transaction = conn.transaction().unwrap();
        for sql in [
            "INSERT INTO worker_create_reservations SELECT * FROM worker_create_reservations WHERE workspace_id=?1 LIMIT 1",
            "INSERT INTO worker_workdir_attachment_reservations(workspace_id,workdir_id,reservation_id,reserved_at) VALUES(?1,'tripwire-probe','probe','probe')",
        ] {
            let error = transaction.execute(sql, [WORKSPACE]).unwrap_err();
            assert!(
                error.to_string().contains("fixture-reservation-tripwire"),
                "trigger must precede uniqueness/FK checks: {error}"
            );
        }
        transaction.rollback().unwrap();
        assert_eq!(self.counts(), before);
    }
}
