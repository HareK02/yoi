//! Real Runtime coverage for PostgreSQL startup. The normal selector uses only
//! owner HTTP lifecycle operations to establish authority; direct authority
//! fixtures and the broader fault matrix are validation-only.

#[cfg(feature = "postgres-catalog-validation")]
#[path = "worker_authority/create_faults.rs"]
mod create_faults;

#[cfg(feature = "postgres-catalog-validation")]
#[path = "worker_authority/drive_observation.rs"]
mod drive_observation;

#[cfg(feature = "postgres-catalog-validation")]
#[path = "worker_retirement.rs"]
mod worker_retirement;

use super::*;
#[cfg(feature = "postgres-catalog-validation")]
use server_api::authorization::{
    CoreWorkerExecutionGrant, CoreWorkerGrantSource, PermissionReferenceEncoding,
};
use worker_runtime::auth::{
    RUNTIME_REQUEST_SOURCE_PROOF_HEADER, RuntimeIdentityMaterial, RuntimeRequestSourceSigner,
    WORKSPACE_REQUEST_PERMISSION,
};

async fn assert_status(request: RequestBuilder, expected: StatusCode, case: &str) {
    let response = request.send().await.unwrap();
    assert_eq!(response.status(), expected, "{case}");
}

#[cfg(feature = "postgres-catalog-validation")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn product_signed_ticket_parent_requires_current_postgres_worker_authority() {
    let mut pg = PgFixture::start().await;
    let pg_config = pg.config();
    let (db, connection) = pg_config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    let product = Product::new();
    let config = product.config("catalog.toml", &pg_config, CATALOG_ID);
    let http = Client::builder().timeout(WAIT).no_proxy().build().unwrap();
    let server = product.serve(&config, true);
    let audience = ready(&server, &http).await;
    let owner = product.hosting_admin(&config, "worker-proof-owner");
    let token = owner["access_token"].as_str().unwrap();
    let account_id = owner["user"]["account_id"].as_str().unwrap();
    let workspace = workspace_json(
        http.post(format!("{audience}{WORKSPACES}"))
            .bearer_auth(token)
            .json(&json!({"operation_key":"worker-proof", "display_name":"Worker authority"})),
        StatusCode::CREATED,
    )
    .await;
    let workspace_id = workspace["workspace"]["workspace_id"].as_str().unwrap();
    let runtime = RuntimeIdentityMaterial::generate("catalog-worker-runtime").unwrap();
    let worker_id = uuid::Uuid::now_v7().to_string();
    let path = format!("/api/w/{workspace_id}/tickets/T-2/parent");
    let endpoint = format!("{audience}{path}");
    let signer = RuntimeRequestSourceSigner::from_identity(&runtime);
    let issue = |worker: Option<&str>| {
        signer
            .issue(
                &audience,
                workspace_id,
                worker,
                WORKSPACE_REQUEST_PERMISSION,
                "GET",
                &path,
                b"",
                chrono::Utc::now().timestamp(),
                60,
            )
            .unwrap()
    };
    let worker_proof = || issue(Some(&worker_id));
    let send = |proof: &str| {
        http.get(&endpoint)
            .header(RUNTIME_REQUEST_SOURCE_PROOF_HEADER, proof)
    };
    db.batch_execute("SET statement_timeout = '5s'")
        .await
        .unwrap();

    // Seed a non-null parent observation without calling any Ticket write API.
    db.execute(
        "INSERT INTO yoi_catalog.typed_tickets
         (workspace_id,ticket_id,slug,title,status,kind,priority,workflow_state,workflow_state_explicit)
         VALUES ($1,'fixture-parent','parent','Fixture parent','open','task','P2','open',true),
                ($1,'fixture-child','child','Fixture child','open','task','P2','open',true)",
        &[&workspace_id],
    )
    .await
    .unwrap();
    db.execute(
        "INSERT INTO yoi_catalog.workspace_resource_keys
         (workspace_id,resource_kind,resource_id,sequence,resource_key,allocated_at)
         VALUES ($1,'ticket','fixture-parent',1,'T-1','1'), ($1,'ticket','fixture-child',2,'T-2','1')",
        &[&workspace_id],
    )
    .await
    .unwrap();
    db.execute(
        "INSERT INTO yoi_catalog.typed_ticket_parent_links
         (workspace_id,ticket_id,parent_ticket_id,last_operation_key)
         VALUES ($1,'fixture-child','fixture-parent','parent-op')",
        &[&workspace_id],
    )
    .await
    .unwrap();
    db.execute(
        "INSERT INTO yoi_catalog.workspace_runtime_bindings
         (workspace_id,runtime_id,display_name,base_url,public_key,public_key_fingerprint,
          binding_id,authentication_mode,created_at,updated_at)
         VALUES ($1,$2,'Fixture','https://runtime.invalid',$3,'fixture-key','generation-1',
                 'workspace_identity','1','1')",
        &[&workspace_id, &runtime.identity_id, &runtime.public_key],
    )
    .await
    .unwrap();
    assert_status(
        send(&worker_proof()),
        StatusCode::FORBIDDEN,
        "Runtime binding alone is not Worker authority",
    )
    .await;

    // Exercise the active reservation path without a worker_registry row.
    let mut grant = CoreWorkerExecutionGrant {
        grant_id: "fixture-grant".into(),
        workspace_id: workspace_id.into(),
        creation_operation_id: "fixture-allocation".into(),
        runtime_id: runtime.identity_id.clone(),
        worker_id: worker_id.clone(),
        profile: "builtin:coder".into(),
        profile_digest: "fixture-profile".into(),
        assignment: Default::default(),
        reference_encoding: PermissionReferenceEncoding::FeatureSetsV2,
        issuance_ceiling: serde_json::from_value(json!(["ticket.relation.read"])).unwrap(),
        source: CoreWorkerGrantSource::Account {
            account_id: account_id.into(),
        },
    };
    db.execute(
        "INSERT INTO yoi_catalog.worker_create_reservations
         (workspace_id,runtime_id,worker_id,allocation_key,request_fingerprint,create_fingerprint,
          state,created_at,updated_at,singleton_key,singleton_generation)
         VALUES ($1,$2,$3,$4,'request','create','reserved','1','1','fixture-singleton',1)",
        &[
            &workspace_id,
            &runtime.identity_id,
            &worker_id,
            &grant.creation_operation_id,
        ],
    )
    .await
    .unwrap();
    db.execute(
        "INSERT INTO yoi_catalog.worker_singleton_owners
         (workspace_id,runtime_id,worker_id,singleton_key,generation,created_at,updated_at)
         VALUES ($1,$2,$3,'fixture-singleton',1,'1','1')",
        &[&workspace_id, &runtime.identity_id, &worker_id],
    )
    .await
    .unwrap();
    db.execute(
        "INSERT INTO yoi_catalog.core_worker_execution_grants
         (workspace_id,runtime_id,worker_id,grant_id,creation_operation_id,grant_json)
         VALUES ($1,$2,$3,$4,$5,$6)",
        &[
            &workspace_id,
            &runtime.identity_id,
            &worker_id,
            &grant.grant_id,
            &grant.creation_operation_id,
            &serde_json::to_string(&grant).unwrap(),
        ],
    )
    .await
    .unwrap();
    assert_status(
        send(&worker_proof()),
        StatusCode::FORBIDDEN,
        "live grant with relation in its ceiling but not its effective assignment",
    )
    .await;

    // Change just the assignment in the synthetic observation, not via a
    // product grant mutation. Lifecycle callers cannot rewrite a saved grant.
    grant.assignment = serde_json::from_value(json!({
        "grants":[{"kind":"namespace","value":{"namespace":"ticket","keys":["ticket.relation.read"]}}],
        "exclusions":[], "revoked":false,
    }))
    .unwrap();
    db.execute(
        "UPDATE yoi_catalog.core_worker_execution_grants SET grant_json=$3
         WHERE workspace_id=$1 AND grant_id=$2",
        &[
            &workspace_id,
            &grant.grant_id,
            &serde_json::to_string(&grant).unwrap(),
        ],
    )
    .await
    .unwrap();
    let accepted = worker_proof();
    assert_eq!(
        workspace_json(send(&accepted), StatusCode::OK).await,
        json!({
            "ticket_id":"fixture-child",
            "observation":{"parent_ticket_id":"fixture-parent","last_operation_key":"parent-op"},
            "parent":{"id":"fixture-parent","resource_key":"T-1","title":"Fixture parent",
                      "state":"open","closure_reason":null},
        }),
    );
    assert_status(send(&accepted), StatusCode::UNAUTHORIZED, "proof replay").await;
    assert_status(
        send(&issue(None)),
        StatusCode::UNAUTHORIZED,
        "Runtime-only proof",
    )
    .await;
    assert_eq!(
        workspace_json(http.get(&endpoint).bearer_auth(token), StatusCode::OK).await["ticket_id"],
        "fixture-child",
    );
    assert_status(
        http.get(&endpoint),
        StatusCode::UNAUTHORIZED,
        "no credentials",
    )
    .await;

    let set_generation = async |generation: i64| {
        assert_eq!(
            db.execute(
                "UPDATE yoi_catalog.worker_singleton_owners SET generation=$2
                 WHERE workspace_id=$1 AND singleton_key='fixture-singleton'",
                &[&workspace_id, &generation],
            )
            .await
            .unwrap(),
            1
        );
    };
    set_generation(2).await;
    assert_status(
        send(&worker_proof()),
        StatusCode::FORBIDDEN,
        "stale reservation generation",
    )
    .await;
    set_generation(1).await;

    // Break only the protected Worker grant read; binding lookup and replay
    // consumption still work. Restore the table before testing revocation.
    db.batch_execute(
        "ALTER TABLE yoi_catalog.core_worker_execution_grants RENAME TO unavailable_grants",
    )
    .await
    .unwrap();
    let unavailable = worker_proof();
    assert_status(
        send(&unavailable),
        StatusCode::SERVICE_UNAVAILABLE,
        "Worker grant query failure",
    )
    .await;
    db.batch_execute(
        "ALTER TABLE yoi_catalog.unavailable_grants RENAME TO core_worker_execution_grants",
    )
    .await
    .unwrap();
    assert_status(
        send(&unavailable),
        StatusCode::UNAUTHORIZED,
        "proof consumed before grant query failure",
    )
    .await;
    assert_status(
        send(&worker_proof()),
        StatusCode::OK,
        "fresh proof after grant table restoration",
    )
    .await;

    assert_eq!(
        db.execute(
            "UPDATE yoi_catalog.core_worker_execution_grants SET revoked=1
             WHERE workspace_id=$1 AND grant_id=$2",
            &[&workspace_id, &grant.grant_id],
        )
        .await
        .unwrap(),
        1
    );
    assert_status(
        send(&worker_proof()),
        StatusCode::FORBIDDEN,
        "revoked Worker grant",
    )
    .await;

    // Adopted authority distinguishes a registry projection from a core
    // grant's issuance. Losing that allocation is not a scoped-grant fallback.
    db.execute(
        "INSERT INTO yoi_catalog.worker_registry
         (workspace_id,runtime_id,worker_id,display_name,retention_state,created_at,updated_at)
         VALUES ($1,$2,$3,'Registered Worker','normal','1','1')",
        &[&workspace_id, &runtime.identity_id, &worker_id],
    )
    .await
    .unwrap();
    db.execute(
        "DELETE FROM yoi_catalog.worker_create_reservations
         WHERE workspace_id=$1 AND runtime_id=$2 AND worker_id=$3",
        &[&workspace_id, &runtime.identity_id, &worker_id],
    )
    .await
    .unwrap();
    assert_status(
        send(&worker_proof()),
        StatusCode::FORBIDDEN,
        "registration is not a grant",
    )
    .await;

    // Restore the test-only grant fixture so the following denial depends
    // solely on the existing product trust-revocation operation.
    db.execute(
        "UPDATE yoi_catalog.core_worker_execution_grants SET revoked=0 WHERE workspace_id=$1 AND grant_id=$2",
        &[&workspace_id, &grant.grant_id],
    ).await.unwrap();
    assert_status(
        send(&worker_proof()),
        StatusCode::FORBIDDEN,
        "registered core grant without issuance provenance",
    )
    .await;
    // Restore provenance before isolating the subsequent trust-boundary cases.
    db.execute(
        "INSERT INTO yoi_catalog.worker_create_reservations
         (workspace_id,runtime_id,worker_id,allocation_key,request_fingerprint,create_fingerprint,
          state,created_at,updated_at,singleton_key,singleton_generation)
         VALUES ($1,$2,$3,$4,'request','create','created','1','1','fixture-singleton',1)",
        &[
            &workspace_id,
            &runtime.identity_id,
            &worker_id,
            &grant.creation_operation_id,
        ],
    )
    .await
    .unwrap();
    let other = product.hosting_admin(&config, "worker-proof-member");
    let other_token = other["access_token"].as_str().unwrap();
    workspace_json(http.post(format!("{audience}/api/w/{workspace_id}/members"))
        .bearer_auth(token).json(&json!({"operation_key":"add-worker-proof-member", "expected_membership_change_key": null,"account_handle":"worker-proof-member"})), StatusCode::OK).await;
    let trust = format!(
        "{audience}/api/w/{workspace_id}/runtimes/{}/trust-key",
        runtime.identity_id
    );
    let revoke = |token: &str, binding: &str| {
        http.delete(&trust)
            .bearer_auth(token)
            .json(&json!({"expected_binding_id": binding}))
    };
    assert_status(
        revoke(other_token, "generation-1"),
        StatusCode::FORBIDDEN,
        "Workspace member cannot revoke trust",
    )
    .await;
    assert_status(
        revoke(token, "generation-1").header(RUNTIME_REQUEST_SOURCE_PROOF_HEADER, worker_proof()),
        StatusCode::FORBIDDEN,
        "proof must not select the owner credential path",
    )
    .await;
    let conflict = workspace_json(revoke(token, "stale"), StatusCode::CONFLICT).await;
    assert_eq!(conflict["error"], "stale_binding");
    assert_eq!(conflict["current_binding_id"], "generation-1");
    assert_status(
        send(&worker_proof()),
        StatusCode::OK,
        "refused trust changes do not revoke the current binding",
    )
    .await;
    let jtis = async || {
        db.query_one("SELECT count(*) FROM yoi_catalog.worker_mutation_source_proof_jtis WHERE workspace_id=$1 AND runtime_id=$2", &[&workspace_id, &runtime.identity_id]).await.unwrap().get::<_, i64>(0)
    };
    let before = jtis().await;
    let revoked = workspace_json(revoke(token, "generation-1"), StatusCode::OK).await;
    let new_binding = revoked["trust_key"]["binding_id"].as_str().unwrap();
    assert_ne!(new_binding, "generation-1");
    assert_eq!(revoked["trust_key"]["status"], "revoked");
    assert_eq!(revoked["recent_audit"][0]["binding_id"], new_binding);
    assert_eq!(revoked["recent_audit"][0]["action"], "revoked");
    assert_eq!(revoked["recent_audit"][0]["actor_account_id"], account_id);
    assert_eq!(revoked["runtime"]["worker_creation_available"], false);
    assert_status(
        send(&worker_proof()),
        StatusCode::UNAUTHORIZED,
        "fresh Worker proof after owner revocation",
    )
    .await;
    assert_eq!(
        jtis().await,
        before,
        "revocation cannot consume or erase replay keys"
    );
    assert_eq!(
        workspace_json(revoke(token, new_binding), StatusCode::OK).await["recent_audit"],
        revoked["recent_audit"]
    );

    server.shutdown().unwrap();
    drop(db);
    driver.abort();
    pg.stop();
    product.finish();
}

/// Stage only the existing reservation/lease, as it appears before Runtime
/// accepts a launch. Exercise the real signed callback, not Worker creation.
#[cfg(feature = "postgres-catalog-validation")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn product_signed_subject_connection_requires_current_reserved_lease() {
    let mut pg = PgFixture::start().await;
    let pg_config = pg.config();
    let (db, connection) = pg_config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    db.batch_execute("SET statement_timeout = '5s'")
        .await
        .unwrap();
    let product = Product::new();
    let config = product.config("subject-connection.toml", &pg_config, CATALOG_ID);
    let server = product.serve(&config, true);
    let http = Client::builder().timeout(WAIT).no_proxy().build().unwrap();
    let audience = ready(&server, &http).await;
    let owner = product.hosting_admin(&config, "subject-connection-owner");
    let token = owner["access_token"].as_str().unwrap();
    let saved = workspace_json(
        http.post(format!("{audience}{WORKSPACES}"))
            .bearer_auth(token)
            .json(&json!({"operation_key":"subject-connection-ws","display_name":"Subject connection"})),
        StatusCode::CREATED,
    ).await;
    let workspace = saved["workspace"]["workspace_id"].as_str().unwrap();
    let runtime = RuntimeIdentityMaterial::generate("subject-connection-runtime").unwrap();
    let worker = uuid::Uuid::now_v7().to_string();
    let subject = "fixture-subject";
    let key = yoi_workspace_server::subjektiv::subject_worker_singleton_key(subject).unwrap();
    let path = format!("/api/w/{workspace}/subjektiv/worker-connection");
    let url = format!("{audience}{path}");
    let signer = RuntimeRequestSourceSigner::from_identity(&runtime);
    let signed_get = || {
        let proof = signer
            .issue(
                &audience,
                workspace,
                Some(&worker),
                WORKSPACE_REQUEST_PERMISSION,
                "GET",
                &path,
                b"",
                chrono::Utc::now().timestamp(),
                60,
            )
            .unwrap();
        http.get(&url)
            .header(RUNTIME_REQUEST_SOURCE_PROOF_HEADER, proof)
    };
    assert_status(
        http.get(&url).bearer_auth(token),
        StatusCode::FORBIDDEN,
        "owner is not the Worker",
    )
    .await;
    db.execute(
        "INSERT INTO yoi_catalog.workspace_runtime_bindings
         (workspace_id,runtime_id,display_name,base_url,public_key,public_key_fingerprint,
          binding_id,authentication_mode,created_at,updated_at)
         VALUES ($1,$2,'Fixture','https://runtime.invalid',$3,'fixture-key','generation-1',
                 'workspace_identity','1','1')",
        &[&workspace, &runtime.identity_id, &runtime.public_key],
    )
    .await
    .unwrap();
    assert_status(
        signed_get(),
        StatusCode::FORBIDDEN,
        "a proof without a reservation is not a connection",
    )
    .await;
    db.execute(
        "INSERT INTO yoi_catalog.worker_create_reservations
         (workspace_id,runtime_id,worker_id,allocation_key,request_fingerprint,create_fingerprint,
          state,created_at,updated_at,singleton_key,singleton_generation)
         VALUES ($1,$2,$3,'manual:fixture','request','create','reserved','1','1',$4,1)",
        &[&workspace, &runtime.identity_id, &worker, &key],
    )
    .await
    .unwrap();
    assert_status(
        signed_get(),
        StatusCode::FORBIDDEN,
        "a retained lease without current ownership is not a connection",
    )
    .await;
    db.execute(
        "INSERT INTO yoi_catalog.worker_singleton_owners
         (workspace_id,runtime_id,worker_id,singleton_key,generation,created_at,updated_at)
         VALUES ($1,$2,$3,$4,1,'1','1')",
        &[&workspace, &runtime.identity_id, &worker, &key],
    )
    .await
    .unwrap();
    let body = workspace_json(signed_get(), StatusCode::OK).await;
    assert_eq!(
        body,
        json!({"workspace_id":workspace,"subject_id":subject,"kind":"subject_body"})
    );
    assert_status(
        signed_get()
            .header("x-yoi-runtime-id", &runtime.identity_id)
            .header("x-yoi-worker-id", "different"),
        StatusCode::FORBIDDEN,
        "headers cannot substitute another Worker",
    )
    .await;
    db.execute(
        "UPDATE yoi_catalog.worker_singleton_owners SET generation=2 WHERE workspace_id=$1 AND singleton_key=$2",
        &[&workspace, &key],
    ).await.unwrap();
    assert_status(
        signed_get(),
        StatusCode::FORBIDDEN,
        "a newer generation fences the old reservation",
    )
    .await;
    server.shutdown().unwrap();
    drop(db);
    driver.abort();
    pg.stop();
    product.finish();
}

// The product Profile factory builds the real execution; no model calls are
// expected or allowed in this ordinary create with no initial submit.
struct NoInitialModel;

#[async_trait::async_trait]
impl agen::llm_client::client::LlmClient for NoInitialModel {
    async fn stream(
        &self,
        _: agen::llm_client::types::Request,
    ) -> Result<agen::llm_client::client::ResponseStream, agen::llm_client::error::ClientError>
    {
        panic!("ordinary creation without input must not invoke a model")
    }

    fn clone_boxed(&self) -> Box<dyn agen::llm_client::client::LlmClient> {
        Box::new(Self)
    }
}

pub(super) const RUNTIME_ID: &str = "catalog-worker-create-runtime";

// A real private Runtime with its own identity and one trusted Workspace issuer.
// Starting the listener does not register its identity with the Server.
pub(super) struct IsolatedWorkerRuntime {
    pub(super) runtime: worker_runtime::Runtime,
    pub(super) runtime_key: RuntimeIdentityMaterial,
    runtime_task:
        tokio::task::JoinHandle<Result<(), worker_runtime::http_server::RuntimeHttpServerError>>,
    shutdown: tokio::sync::oneshot::Sender<()>,
    runtime_root: tempfile::TempDir,
    pub(super) endpoint: std::net::SocketAddr,
    #[cfg(feature = "postgres-catalog-validation")]
    runtime_auth: worker_runtime::http_server::WorkspaceRuntimeHttpAuth,
}

impl IsolatedWorkerRuntime {
    pub(super) async fn launch(
        db: &tokio_postgres::Client,
        workspace: &str,
        backend: &str,
        filesystem_runtime: bool,
        git_workdirs: Option<PathBuf>,
        layer: impl FnOnce(axum::Router) -> axum::Router,
    ) -> Self {
        let issuer = db
            .query_one(
                "SELECT key_id,public_key,public_key_fingerprint
         FROM yoi_catalog.workspace_signing_identities WHERE workspace_id=$1",
                &[&workspace],
            )
            .await
            .unwrap();
        Self::launch_with_issuer(
            workspace,
            backend,
            (issuer.get(0), issuer.get(1), issuer.get(2)),
            filesystem_runtime,
            git_workdirs,
            layer,
        )
        .await
    }

    async fn launch_with_issuer(
        workspace: &str,
        backend: &str,
        (key_id, public_key, public_key_fingerprint): (String, String, String),
        filesystem_runtime: bool,
        git_workdirs: Option<PathBuf>,
        layer: impl FnOnce(axum::Router) -> axum::Router,
    ) -> Self {
        use std::sync::Arc;
        use worker_runtime::http_server::{
            WorkspaceRuntimeHttpAuth, runtime_http_router_with_workspace_auth,
        };
        use worker_runtime::worker_backend::{
            ProfileRuntimeWorkerFactory, WorkerRuntimeExecutionBackend,
        };
        use worker_runtime::workspace_issuer::{
            InMemoryWorkspaceClaimReplayProtection, WorkspaceCapabilityVerifier,
            WorkspaceIssuerTrustRecord, WorkspaceIssuerTrustState,
        };
        use worker_runtime::workspace_request::RuntimeWorkspaceRequestClient;

        let now = chrono::Utc::now().timestamp();
        let verifier = WorkspaceCapabilityVerifier::new(
            vec![WorkspaceIssuerTrustRecord {
                workspace_id: workspace.to_owned(),
                backend_url: backend.to_owned(),
                key_id,
                algorithm: "ed25519".into(),
                public_key,
                public_key_fingerprint,
                trust_id: uuid::Uuid::now_v7().to_string(),
                state: WorkspaceIssuerTrustState::Active,
                registered_at_unix: now,
                updated_at_unix: now,
            }],
            Arc::new(InMemoryWorkspaceClaimReplayProtection::default()),
        )
        .unwrap();
        let runtime_id = RUNTIME_ID;
        let runtime_key = RuntimeIdentityMaterial::generate(runtime_id).unwrap();
        let runtime_root = tempfile::tempdir().unwrap();
        let client = RuntimeWorkspaceRequestClient::new(workspace, backend, runtime_id)
            .with_runtime_request_source(&runtime_key, backend);
        let factory = ProfileRuntimeWorkerFactory::new(runtime_root.path().join("profiles"))
            .with_runtime_store_dir(runtime_root.path())
            .with_remote_worker_mutation_identity(runtime_key.clone())
            .with_workspace_request_client(client)
            .with_spawn_model_client_factory(|| Box::new(NoInitialModel));
        let execution = WorkerRuntimeExecutionBackend::new(factory).unwrap();
        let execution = match git_workdirs {
            Some(root) => execution.with_working_directory_materializer(
                worker_runtime::working_directory::RuntimeGitMaterializer::new(root),
            ),
            None => execution,
        };
        let runtime = if filesystem_runtime {
            // The ordinary remote retention routes require a physical Runtime store.
            worker_runtime::Runtime::with_fs_store_and_execution_backend(
                worker_runtime::FsRuntimeStoreOptions::new(runtime_root.path())
                    .with_runtime_id(runtime_id),
                Arc::new(execution),
            )
        } else {
            worker_runtime::Runtime::with_execution_backend(Default::default(), Arc::new(execution))
        }
        .unwrap();
        runtime.bind_runtime_identity(runtime_id).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = listener.local_addr().unwrap();
        let runtime_auth = WorkspaceRuntimeHttpAuth {
            verifier,
            runtime_id: runtime_id.into(),
        };
        let (shutdown, stopped) = tokio::sync::oneshot::channel();
        let app = layer(runtime_http_router_with_workspace_auth(
            runtime.clone(),
            None,
            runtime_auth.clone(),
        ));
        let runtime_task = tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    let _ = stopped.await;
                })
                .await?;
            Ok(())
        });
        Self {
            runtime,
            runtime_key,
            runtime_task,
            shutdown,
            runtime_root,
            endpoint,
            #[cfg(feature = "postgres-catalog-validation")]
            runtime_auth,
        }
    }

    #[cfg(feature = "postgres-catalog-validation")]
    pub(super) async fn start(
        db: &tokio_postgres::Client,
        workspace: &str,
        backend: &str,
        filesystem_runtime: bool,
    ) -> Self {
        let fixture =
            Self::launch(db, workspace, backend, filesystem_runtime, None, |app| app).await;
        let binding_url = format!("http://{}", fixture.endpoint);
        let fingerprint = yoi_workspace_server::workspace_signing_identity::public_key_fingerprint(
            &fixture.runtime_key.public_key,
        )
        .unwrap();
        db.execute(
            "INSERT INTO yoi_catalog.workspace_runtime_bindings
         (workspace_id,runtime_id,display_name,base_url,public_key,public_key_fingerprint,
          binding_id,authentication_mode,created_at,updated_at)
         VALUES ($1,$2,'Create fixture',$3,$4,$5,'create-generation-1',
                 'workspace_identity','1','1')",
            &[
                &workspace,
                &RUNTIME_ID,
                &binding_url,
                &fixture.runtime_key.public_key,
                &fingerprint,
            ],
        )
        .await
        .unwrap();
        fixture
    }

    #[cfg(feature = "postgres-catalog-validation")]
    pub(super) fn configure(&self, config: &Path) {
        Self::configure_endpoint(config, "isolated_runtime", self.endpoint);
    }

    pub(super) fn configure_endpoint(config: &Path, key: &str, endpoint: std::net::SocketAddr) {
        let base = fs::read_to_string(config).unwrap();
        fs::write(
            config,
            format!("{base}\n{key} = {:?}\n", endpoint.to_string()),
        )
        .unwrap();
    }

    pub(super) async fn finish(self) {
        self.shutdown.send(()).unwrap();
        tokio::time::timeout(WAIT, self.runtime_task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        tokio::task::spawn_blocking(move || self.runtime.stop_runtime())
            .await
            .unwrap()
            .unwrap();
    }
}

#[cfg(feature = "postgres-catalog-validation")]
struct WorkerProduct {
    pg: PgFixture,
    db: tokio_postgres::Client,
    driver: tokio::task::JoinHandle<Result<(), tokio_postgres::Error>>,
    product: Product,
    config: PathBuf,
    http: Client,
    backend: String,
    owner: Value,
    workspace: String,
    child: Value,
    parent: Value,
    runtime: worker_runtime::Runtime,
    runtime_key: RuntimeIdentityMaterial,
    runtime_task:
        tokio::task::JoinHandle<Result<(), worker_runtime::http_server::RuntimeHttpServerError>>,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    _runtime_root: tempfile::TempDir,
    runtime_endpoint: std::net::SocketAddr,
    runtime_auth: worker_runtime::http_server::WorkspaceRuntimeHttpAuth,
}

#[cfg(feature = "postgres-catalog-validation")]
impl WorkerProduct {
    async fn start(filesystem_runtime: bool) -> Self {
        Self::start_with_drive(filesystem_runtime, None).await
    }

    async fn start_with_drive(filesystem_runtime: bool, drive_root: Option<&Path>) -> Self {
        let pg = PgFixture::start().await;
        let pg_config = pg.config();
        let (db, connection) = pg_config.connect(NoTls).await.unwrap();
        let driver = tokio::spawn(connection);
        let product = Product::new();
        let config = product.config("catalog.toml", &pg_config, CATALOG_ID);
        if let Some(root) = drive_root {
            fs::create_dir_all(root.join("server/feature-storage")).unwrap();
            Product::set_drive_root(&config, root);
        }
        let http = Client::builder()
            .timeout(WAIT)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .build()
            .unwrap();
        let bootstrap = product.serve(&config, true);
        let backend = ready(&bootstrap, &http).await;
        let owner = product.hosting_admin(&config, "worker-create-owner");
        let token = owner["access_token"].as_str().unwrap();
        let workspace = workspace_json(
            http.post(format!("{backend}{WORKSPACES}"))
                .bearer_auth(token)
                .json(&json!({"operation_key":"worker-create", "display_name":"Worker Create"})),
            StatusCode::CREATED,
        )
        .await;
        let workspace = workspace["workspace"]["workspace_id"]
            .as_str()
            .unwrap()
            .to_owned();
        db.batch_execute("SET statement_timeout = '5s'")
            .await
            .unwrap();

        let ticket = |title: &str| {
            workspace_json(
                http.post(format!("{backend}/api/w/{workspace}/tickets"))
                    .bearer_auth(token)
                    .json(
                        &json!({"title":title,"body":"Worker parent-read fixture","kind":"task",
                         "priority":"P2","labels":[],"risk_flags":[],"targets":[]}),
                    ),
                StatusCode::OK,
            )
        };
        let parent = ticket("Launch fixture parent").await;
        let child = ticket("Launch fixture child").await;
        let parent_id = parent["id"].as_str().unwrap();
        let child_id = child["id"].as_str().unwrap();
        // The isolated catalog does not mount TicketParentSet or Runtime enrollment.
        // These are the only data fixtures: no reservation, grant, or registry seed.
        db.execute(
            "INSERT INTO yoi_catalog.typed_ticket_parent_links
         (workspace_id,ticket_id,parent_ticket_id,last_operation_key)
         VALUES ($1,$2,$3,'worker-create-parent')",
            &[&workspace, &child_id, &parent_id],
        )
        .await
        .unwrap();
        let runtime_fixture =
            IsolatedWorkerRuntime::start(&db, &workspace, &backend, filesystem_runtime).await;
        bootstrap.shutdown().unwrap();
        runtime_fixture.configure(&config);
        let IsolatedWorkerRuntime {
            runtime,
            runtime_key,
            runtime_task,
            shutdown,
            runtime_root,
            endpoint,
            runtime_auth,
        } = runtime_fixture;
        Self {
            pg,
            db,
            driver,
            product,
            config,
            http,
            backend,
            owner,
            workspace,
            child,
            parent,
            runtime,
            runtime_key,
            runtime_endpoint: endpoint,
            runtime_auth,
            runtime_task,
            shutdown: Some(shutdown),
            _runtime_root: runtime_root,
        }
    }

    fn serve(&self) -> ProductCliProcess {
        self.product.command(&[
            "serve",
            "--listen",
            self.backend.strip_prefix("http://").unwrap(),
            "--catalog-validation",
            self.config.to_str().unwrap(),
        ])
    }

    async fn stop_listener(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            shutdown.send(()).unwrap();
            tokio::time::timeout(WAIT, &mut self.runtime_task)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        }
    }

    async fn restart_listener(&mut self) {
        self.restart_listener_with(|app| app).await;
    }

    async fn restart_listener_with(&mut self, layer: impl FnOnce(axum::Router) -> axum::Router) {
        assert!(self.shutdown.is_none());
        let listener = tokio::net::TcpListener::bind(self.runtime_endpoint)
            .await
            .unwrap();
        assert!(listener.local_addr().unwrap().ip().is_loopback());
        let (shutdown, stopped) = tokio::sync::oneshot::channel();
        let app = layer(
            worker_runtime::http_server::runtime_http_router_with_workspace_auth(
                self.runtime.clone(),
                None,
                self.runtime_auth.clone(),
            ),
        );
        self.runtime_task = tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    let _ = stopped.await;
                })
                .await?;
            Ok(())
        });
        self.shutdown = Some(shutdown);
    }

    async fn finish(mut self) {
        self.stop_listener().await;
        tokio::task::spawn_blocking(move || self.runtime.stop_runtime())
            .await
            .unwrap()
            .unwrap();
        drop(self.db);
        self.driver.abort();
        self.pg.stop();
        self.product.finish();
    }
}

pub(super) fn account_create_payload(operation: &str) -> Value {
    json!({
        "runtime_id":RUNTIME_ID,"display_name":operation,"profile":"builtin:coder",
        "control_operation_id":operation,"workdir_attachments":[],"initial_submit":[],"feature_connections":[],
        "authorization":{"kind":"assignment","assignment":{
            "grants":[{"kind":"namespace","value":{"namespace":"ticket","keys":["ticket.relation.read"]}}],
            "exclusions":[],"revoked":false,
        }},
    })
}

#[cfg(feature = "postgres-catalog-validation")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn product_postgres_worker_create_replays_and_reads_ticket_parent() {
    let WorkerProduct {
        mut pg,
        db,
        driver,
        product,
        config,
        http,
        backend,
        owner,
        workspace,
        child,
        parent,
        runtime,
        runtime_key,
        runtime_task,
        shutdown,
        _runtime_root,
        ..
    } = WorkerProduct::start(false).await;
    let token = owner["access_token"].as_str().unwrap();
    let account = owner["user"]["account_id"].as_str().unwrap();
    let workspace = workspace.as_str();
    let runtime_id = RUNTIME_ID;
    let child_id = child["id"].as_str().unwrap();
    let child_key = child["resource_key"].as_str().unwrap();
    let parent_id = parent["id"].as_str().unwrap();
    let serve = || {
        product.command(&[
            "serve",
            "--listen",
            backend.strip_prefix("http://").unwrap(),
            "--catalog-validation",
            config.to_str().unwrap(),
        ])
    };
    let server = serve();
    assert_eq!(ready(&server, &http).await, backend);

    let payload = |key: &str| serde_json::to_vec(&account_create_payload(key)).unwrap();
    let create = |bytes: &[u8]| {
        http.post(format!("{backend}/api/w/{workspace}/workers"))
            .bearer_auth(token)
            .header("content-type", "application/json")
            .body(bytes.to_vec())
    };
    let observe = async |key: &str| {
        let operation_id = format!("human-worker:{account}:{key}");
        let row = db.query_one(
            "SELECT jsonb_build_object('worker_id',l.worker_id,'state',s.state,
                 'registered',r.worker_id IS NOT NULL,'revoked',g.revoked,
                 'receipt',l.completion_json::jsonb,'binding',l.runtime_binding_id)::text
             FROM yoi_catalog.core_worker_launch_bindings l
             JOIN yoi_catalog.worker_create_reservations s
               ON s.workspace_id=l.workspace_id AND s.allocation_key=l.operation_id
             JOIN yoi_catalog.core_worker_execution_grants g
               ON g.workspace_id=l.workspace_id AND g.grant_id=l.grant_id AND g.worker_id=l.worker_id
             LEFT JOIN yoi_catalog.worker_registry r
               ON r.workspace_id=l.workspace_id AND r.runtime_id=l.runtime_id AND r.worker_id=l.worker_id
             WHERE l.workspace_id=$1 AND l.operation_id=$2 AND l.runtime_id=$3",
            &[&workspace, &operation_id, &runtime_id],
        ).await.unwrap();
        serde_json::from_str::<Value>(row.get(0)).unwrap()
    };
    // Query the private PG independently of the product's DB executor.
    let saved_failure = async |key: &str| {
        let operation_id = format!("human-worker:{account}:{key}");
        db.query_one(
            "SELECT startup_failure_json FROM yoi_catalog.worker_create_reservations
             WHERE workspace_id=$1 AND allocation_key=$2",
            &[&workspace, &operation_id],
        )
        .await
        .unwrap()
        .get::<_, Option<String>>(0)
    };
    let verify_failure = |encoded: &str, problem: &Value, worker_id: &str| {
        let stored: Value = serde_json::from_str(encoded).unwrap();
        assert_eq!(stored["version"], 1);
        let facts = &stored["facts"];
        assert_eq!(&facts["operation"], &problem["yoi_startup"]["operation"]);
        assert_eq!(facts["backend_result_persistence"], "persisted");
        assert_eq!(
            problem["yoi_startup"]["backend_result_persistence"],
            "persisted"
        );
        let correlation = facts["operation"]["correlation"].as_str().unwrap();
        assert!(!correlation.is_empty() && !correlation.contains(worker_id));
    };
    let worker_keys = async || {
        db.query_one(
            "SELECT count(*) FROM yoi_catalog.workspace_resource_keys
             WHERE workspace_id=$1 AND resource_kind='worker'",
            &[&workspace],
        )
        .await
        .unwrap()
        .get::<_, i64>(0)
    };
    assert!(runtime.list_workers().unwrap().is_empty());
    assert_eq!(worker_keys().await, 0);
    let first = payload("signed-create");
    let created = workspace_json(create(&first), StatusCode::OK).await;
    let worker = created["worker_id"].as_str().unwrap();
    assert_eq!(created["workspace_id"], workspace);
    assert_eq!(created["runtime_id"], runtime_id);
    assert_eq!(
        observe("signed-create").await,
        json!({
            "worker_id":worker,"state":"created","registered":true,"revoked":0,"receipt":null,"binding":null,
        })
    );
    let workers = runtime.list_workers().unwrap();
    assert_eq!(workers.len(), 1);
    assert_eq!(workers[0].worker_id.to_string(), worker);
    assert_eq!(workers[0].workspace_id.as_deref(), Some(workspace));
    assert!(workers[0].workdir_attachments.is_empty());
    let replay = workspace_json(create(&first), StatusCode::OK).await;
    assert_eq!(replay["worker_id"], worker);
    assert_eq!(replay["console_href"], created["console_href"]);
    assert_eq!(replay["diagnostics"], json!([]));
    assert_eq!(runtime.list_workers().unwrap().len(), 1);
    assert_eq!(worker_keys().await, 1);

    let path = format!("/api/w/{workspace}/tickets/{child_key}/parent");
    let proof = RuntimeRequestSourceSigner::from_identity(&runtime_key)
        .issue(
            &backend,
            workspace,
            Some(worker),
            WORKSPACE_REQUEST_PERMISSION,
            "GET",
            &path,
            b"",
            chrono::Utc::now().timestamp(),
            60,
        )
        .unwrap();
    let link = workspace_json(
        http.get(format!("{backend}{path}"))
            .header(RUNTIME_REQUEST_SOURCE_PROOF_HEADER, proof),
        StatusCode::OK,
    )
    .await;
    assert_eq!(link["ticket_id"], child_id);
    assert_eq!(
        link["observation"],
        json!({"parent_ticket_id":parent_id,"last_operation_key":"worker-create-parent"})
    );
    assert_eq!(link["parent"]["id"], parent_id);
    assert_eq!(link["parent"]["resource_key"], parent["resource_key"]);

    // Lose the private Runtime listener after product startup; there is no
    // acknowledgement. Keep the reservation, never manufacture rejection.
    let _ = shutdown.unwrap().send(());
    tokio::time::timeout(WAIT, runtime_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let unknown = workspace_json(
        create(&payload("unobserved-dispatch")),
        StatusCode::BAD_GATEWAY,
    )
    .await;
    let unknown_pending = observe("unobserved-dispatch").await;
    let unknown_worker = unknown_pending["worker_id"].as_str().unwrap();
    assert_eq!(unknown["yoi_startup"]["operation"]["acceptance"], "unknown");
    assert!(unknown["yoi_startup"]["operation"]["finalize"].is_null());
    verify_failure(
        &saved_failure("unobserved-dispatch").await.unwrap(),
        &unknown,
        unknown_worker,
    );
    assert_eq!(
        unknown_pending,
        json!({
            "worker_id":unknown_worker,"state":"reserved","registered":false,"revoked":0,"receipt":null,"binding":null,
        })
    );
    assert_eq!(worker_keys().await, 1);
    assert_eq!(runtime.list_workers().unwrap().len(), 1);
    server.shutdown().unwrap();
    tokio::task::spawn_blocking(move || runtime.stop_runtime())
        .await
        .unwrap()
        .unwrap();
    drop(db);
    driver.abort();
    pg.stop();
    product.finish();
}

#[cfg(feature = "postgres-catalog-validation")]
#[path = "workdir_operations.rs"]
mod workdir_operations;

#[path = "worker_authority/external_launch.rs"]
mod external_launch;

#[cfg(not(feature = "postgres-catalog-validation"))]
#[path = "merge_request_parity.rs"]
mod merge_request_parity;

#[cfg(not(feature = "postgres-catalog-validation"))]
#[path = "mr_linked_review_observation.rs"]
mod mr_linked_review_observation;

#[cfg(not(feature = "postgres-catalog-validation"))]
#[path = "worker_authority/mr_publication_fence.rs"]
mod mr_publication_fence;

#[cfg(not(feature = "postgres-catalog-validation"))]
fn fixture_git(repo: &Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .current_dir(repo)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("HOME", repo)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null())
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr),
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

#[cfg(not(feature = "postgres-catalog-validation"))]
fn private_repository(root: &Path) -> PathBuf {
    let repo = root.join("repository");
    fs::create_dir(&repo).unwrap();
    let git = |args: &[&str]| fixture_git(&repo, args);
    git(&["init", "--initial-branch=main", "--template="]);
    fs::write(repo.join("marker.txt"), b"private Product Workdir\n").unwrap();
    git(&["add", "--", "marker.txt"]);
    git(&[
        "-c",
        "user.name=Fixture",
        "-c",
        "user.email=fixture@example.invalid",
        "commit",
        "--no-gpg-sign",
        "-m",
        "Private Workdir fixture",
    ]);
    repo.canonicalize().unwrap()
}

#[cfg(not(feature = "postgres-catalog-validation"))]
#[test]
fn postgres_selection_runtime_worker_workdir_and_recovery() {
    // The linked Worker still uses the process's allocation location at
    // startup. Isolating only the Server can leave it using the caller's
    // runtime directory, even though the Runtime store itself is private.
    let fixture = ProcessFixture::new("pg-workdir-case").unwrap();
    let server = fs::canonicalize(
        std::env::var_os("YOI_E2E_SERVER_BIN").expect("supply an existing yoi-server binary"),
    )
    .unwrap();
    fixture
        .run_private_catalog_case(
            &std::env::current_exe().unwrap(),
            concat!("worker_authority::", "runtime_worker_workdir_scenario"),
            &server,
            Duration::from_secs(120),
        )
        .unwrap();
    fixture.cleanup().unwrap();
}

#[cfg(not(feature = "postgres-catalog-validation"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "launched in a private process by postgres_selection_runtime_worker_workdir_and_recovery"]
async fn runtime_worker_workdir_scenario() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    let mut pg = PgFixture::start().await;
    let pg_config = pg.config();
    let (db, connection) = pg_config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    db.batch_execute("SET statement_timeout = '5s'")
        .await
        .unwrap();
    let product = Product::with_selector(CatalogSelector::Product);
    let config = product.config("catalog.toml", &pg_config, CATALOG_ID);
    let detached_config = product.config("detached.toml", &pg_config, CATALOG_ID);
    let http = Client::builder()
        .timeout(WAIT)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .build()
        .unwrap();
    let bootstrap = product.serve(&config, true);
    let backend = ready(&bootstrap, &http).await;
    let owner = product.hosting_admin(&config, "product-runtime-owner");
    let token = owner["access_token"].as_str().unwrap();
    let repository = private_repository(product.fixture.root());
    let saved = workspace_json(
        http.post(format!("{backend}{WORKSPACES}"))
            .bearer_auth(token)
            .json(&json!({
                "operation_key":"product-runtime-workspace", "display_name":"Product Runtime",
                "repository":{"repository_key":"private", "uri":repository.to_str().unwrap(),
                              "default_ref":"refs/heads/main"},
            })),
        StatusCode::CREATED,
    )
    .await;
    let workspace = saved["workspace"]["workspace_id"].as_str().unwrap();
    let base = format!("{backend}/api/w/{workspace}");
    let workdirs = product.fixture.root().join("workdirs");
    let deletes = Arc::new(AtomicUsize::new(0));
    let probe = deletes.clone();
    let external_probe = Arc::new(external_launch::ReleaseProbe::default());
    let probe_release = external_probe.clone();
    let runtime = IsolatedWorkerRuntime::launch(
        &db,
        workspace,
        &backend,
        true,
        Some(workdirs.clone()),
        |app| {
            app.layer(axum::middleware::from_fn(
                move |request: axum::extract::Request, next: axum::middleware::Next| {
                    let probe = probe.clone();
                    let probe_release = probe_release.clone();
                    async move {
                        if let Some(status) = probe_release.intercept(&request) {
                            return axum::response::IntoResponse::into_response(status);
                        }
                        if request.method() == axum::http::Method::DELETE
                            && request.uri().path().starts_with("/v1/working-directories/")
                        {
                            probe.fetch_add(1, Ordering::SeqCst);
                        }
                        next.run(request).await
                    }
                },
            ))
        },
    )
    .await;
    IsolatedWorkerRuntime::configure_endpoint(&config, "runtime_endpoint", runtime.endpoint);
    let binding_refusal =
        "PostgreSQL Workspace Runtime startup is not available for this binding configuration";
    product.refused(product.serve(&config, false), binding_refusal);
    let initial_bindings: i64 = db
        .query_one(
            "SELECT count(*) FROM yoi_catalog.workspace_runtime_bindings",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(
        initial_bindings, 0,
        "startup must not auto-register the listener"
    );

    let endpoint = format!("http://{}", runtime.endpoint);
    let registration = workspace_json(
        http.post(format!("{base}/runtimes"))
            .bearer_auth(token)
            .json(&json!({
                "endpoint": endpoint, "public_bundle": {
                    "identity_id": runtime.runtime_key.identity_id,
                    "public_key": runtime.runtime_key.public_key,
                },
            })),
        StatusCode::CREATED,
    )
    .await;
    assert_eq!(registration["runtime_id"], RUNTIME_ID);
    assert_eq!(registration["worker_creation_available"], false);
    let binding = registration["management"]["binding"]["binding_id"]
        .as_str()
        .unwrap();
    assert_status(
        http.get(format!("{base}/workers")).bearer_auth(token),
        StatusCode::NOT_FOUND,
        "registration alone does not select a Runtime",
    )
    .await;
    bootstrap.shutdown().unwrap();
    let mismatch = product.config("mismatch.toml", &pg_config, CATALOG_ID);
    let other = tokio::net::TcpSocket::new_v4().unwrap();
    other.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    IsolatedWorkerRuntime::configure_endpoint(
        &mismatch,
        "runtime_endpoint",
        other.local_addr().unwrap(),
    );
    product.refused(product.serve(&mismatch, false), binding_refusal);
    drop(other);
    let serve = || {
        product.command(&[
            "serve",
            "--listen",
            backend.strip_prefix("http://").unwrap(),
            CatalogSelector::Product.flag(),
            config.to_str().unwrap(),
        ])
    };
    let server = serve();
    assert_eq!(ready(&server, &http).await, backend);

    let inventory = format!("{base}/working-directories");
    let create_workdir = async |operation: &str| {
        let body = workspace_json(
            http.post(&inventory).bearer_auth(token).json(&json!({
                "runtime_id":RUNTIME_ID, "repository_key":"private",
                "selector":"refs/heads/main", "operation_id":operation,
            })),
            StatusCode::CREATED,
        )
        .await;
        assert_eq!(body["runtime_id"], RUNTIME_ID);
        let id = body["item"]["working_directory_id"].as_str().unwrap();
        assert_eq!(
            fs::read(workdirs.join(id).join("checkout/marker.txt"))
                .unwrap()
                .as_slice(),
            b"private Product Workdir\n",
        );
        id.to_owned()
    };
    let attached = create_workdir("product-attached").await;
    let recover = create_workdir("product-recovery").await;
    let workers = format!("{base}/workers");
    let mut payload = account_create_payload("product-worker");
    payload["workdir_attachments"] = json!([{"alias":"checkout", "working_directory_id":attached}]);
    payload["authorization"]["assignment"]["grants"] = json!([
        {"kind":"namespace","value":{"namespace":"filesystem","keys":["filesystem.read"]}},
        {"kind":"namespace","value":{"namespace":"workdir","keys":["workdir.attachment.list"]}},
    ]);
    let create = || http.post(&workers).bearer_auth(token).json(&payload);
    let created = workspace_json(create(), StatusCode::OK).await;
    let worker = created["worker_id"].as_str().unwrap();
    assert_eq!(created["workspace_id"], workspace);
    assert_eq!(created["runtime_id"], RUNTIME_ID);
    let actual_workers = runtime.runtime.list_workers().unwrap();
    let [actual] = actual_workers.as_slice() else {
        panic!("expected exactly one Runtime Worker");
    };
    assert_eq!(actual.worker_id.to_string(), worker);
    assert_eq!(actual.workdir_attachments.len(), 1);

    // A catalog row is not a live observation. Only repeat the read while the
    // Runtime subscription supplies its fresh snapshot (also after restart).
    let assert_observed =
        async || {
            tokio::time::timeout(WAIT, async {
                loop {
                    let list =
                        workspace_json(http.get(&workers).bearer_auth(token), StatusCode::OK).await;
                    if list["items"].as_array().unwrap().iter().any(|item| {
                        item["worker_id"] == worker && item["availability"] == "observed"
                    }) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("no current Worker observation from the selected Runtime");
        };
    assert_observed().await;

    // Prove the current Workdir lifetime with the actual Runtime identity and
    // HTTP Worker (no seeded link or grant); a proof cannot be consumed twice.
    let path = format!("/api/w/{workspace}/workers/self/workdir-attachments");
    let signer = RuntimeRequestSourceSigner::from_identity(&runtime.runtime_key);
    let issue = || {
        signer
            .issue(
                &backend,
                workspace,
                Some(worker),
                WORKSPACE_REQUEST_PERMISSION,
                "GET",
                &path,
                b"",
                chrono::Utc::now().timestamp(),
                60,
            )
            .unwrap()
    };
    let read = |proof: &str| {
        http.get(format!("{backend}{path}"))
            .header(RUNTIME_REQUEST_SOURCE_PROOF_HEADER, proof)
    };
    let first = issue();
    let attachments = workspace_json(read(&first), StatusCode::OK).await;
    let [attachment] = attachments["items"].as_array().unwrap().as_slice() else {
        panic!("expected the live startup Workdir link: {attachments}");
    };
    assert_eq!(attachment["alias"], "checkout");
    assert_eq!(attachment["working_directory_id"], attached);
    assert!(!attachment["connection_id"].as_str().unwrap().is_empty());
    assert_status(
        read(&first),
        StatusCode::UNAUTHORIZED,
        "Workdir proof replay",
    )
    .await;

    // Inject only a failure to commit the removal result, not a fake removal
    // row or a fake provider response. The signed Runtime DELETE goes through.
    db.batch_execute(
        "CREATE FUNCTION yoi_catalog.fixture_refuse_workdir_completion() RETURNS trigger
         LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'injected removal completion failure'; END; $$;
         CREATE TRIGGER fixture_refuse_workdir_completion BEFORE UPDATE
         ON yoi_catalog.workdir_removal_operations FOR EACH ROW
         WHEN (NEW.state='completed') EXECUTE FUNCTION yoi_catalog.fixture_refuse_workdir_completion();",
    ).await.unwrap();
    let removal = "product-removal";
    assert_status(
        http.delete(format!("{inventory}/{recover}")).bearer_auth(token).json(&json!({
            "operation_id":removal, "reason":"Check recovery of the unoccupied private checkout",
        })),
        StatusCode::SERVICE_UNAVAILABLE,
        "provider removed the Workdir but result commit failed",
    ).await;
    let observe_removal = async || {
        let row = db
            .query_one(
                "SELECT state, disposition, attempt_id, EXISTS (
                SELECT 1 FROM yoi_catalog.workdir_registry r
                 WHERE (r.workspace_id,r.workdir_id)=(o.workspace_id,o.workdir_id)
             ), operation_id FROM yoi_catalog.workdir_removal_operations o
             WHERE o.workspace_id=$1 AND o.workdir_id=$2",
                &[&workspace, &recover],
            )
            .await
            .unwrap();
        (
            row.get::<_, String>(0),
            row.get::<_, Option<String>>(1),
            row.get::<_, String>(2),
            row.get::<_, bool>(3),
            row.get::<_, String>(4),
        )
    };
    let (state, disposition, attempt, registered, operation_id) = observe_removal().await;
    assert_eq!(state, "pending");
    assert_eq!(disposition, None);
    assert!(!attempt.is_empty());
    assert!(registered);
    assert!(!workdirs.join(&recover).exists());
    assert_eq!(deletes.load(Ordering::SeqCst), 1);
    server.shutdown().unwrap();
    product.refused(product.serve(&detached_config, false), PENDING_REMOVAL);
    assert_eq!(
        observe_removal().await,
        (
            state,
            disposition,
            attempt.clone(),
            registered,
            operation_id.clone()
        ),
    );

    db.batch_execute(
        "DROP TRIGGER fixture_refuse_workdir_completion ON yoi_catalog.workdir_removal_operations;
         DROP FUNCTION yoi_catalog.fixture_refuse_workdir_completion();",
    )
    .await
    .unwrap();
    let restarted = serve();
    assert_eq!(ready(&restarted, &http).await, backend);
    let (state, disposition, recovery_attempt, registered, recovered_operation_id) =
        observe_removal().await;
    assert_eq!(state, "completed");
    assert_eq!(disposition.as_deref(), Some("removed"));
    assert!(!registered);
    // Recovery reclaims the orphan with a new CAS attempt on the same row.
    assert_eq!(recovered_operation_id, operation_id);
    assert!(!recovery_attempt.is_empty());
    assert_ne!(recovery_attempt, attempt);
    assert_eq!(
        deletes.load(Ordering::SeqCst),
        1,
        "recovery observed absence; it did not resend DELETE",
    );
    assert_observed().await;
    let after = workspace_json(read(&issue()), StatusCode::OK).await;
    assert_eq!(after["items"], attachments["items"]);
    // Deliberate exact replay of the *confirmed* create, not the uncertain removal.
    let replay = workspace_json(create(), StatusCode::OK).await;
    assert_eq!(replay["worker_id"], worker);
    assert_eq!(runtime.runtime.list_workers().unwrap().len(), 1);
    let rows = db
        .query(
            "SELECT binding_id FROM yoi_catalog.workspace_runtime_bindings",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].get::<_, &str>(0), binding);

    let restarted = external_launch::scenario(external_launch::Scenario {
        db: &db,
        http: &http,
        backend: &backend,
        workspace,
        token,
        runtime: &runtime,
        probe: &external_probe,
        serve: &serve,
        server: restarted,
    })
    .await;
    assert_eq!(
        workspace_json(read(&issue()), StatusCode::OK).await["items"],
        attachments["items"],
        "external recovery and release did not change the repository Worker link",
    );

    let revoked = workspace_json(
        http.delete(format!("{base}/runtimes/{RUNTIME_ID}/trust-key"))
            .bearer_auth(token)
            .json(&json!({"expected_binding_id":binding})),
        StatusCode::OK,
    )
    .await;
    assert_ne!(revoked["trust_key"]["binding_id"], binding);
    assert_status(
        read(&issue()),
        StatusCode::UNAUTHORIZED,
        "the old Runtime key no longer authorizes Workdir reads",
    )
    .await;
    restarted.shutdown().unwrap();
    product.refused(serve(), binding_refusal);
    assert_no_sqlite(runtime.runtime_root.path());
    runtime.finish().await;
    drop(db);
    driver.abort();
    pg.stop();
    product.finish();
}
