//! Product signed Host route and ledger on the private PostgreSQL 17 fixture.
//! Only the retained plan and Runtime binding are fixture-seeded; no Runtime is
//! started. Run the ignored `postgres_plugin_begin` case with PostgreSQL 17.

use std::sync::Arc;

use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use feature_permissions::{
    NamespaceId, NamespacePermissions, PermissionAssignment, PermissionKey, PermissionReference,
};
use server_api::{
    PluginConsumer, PluginHostError, PluginHostErrorCode, PluginHostRequest, PluginHostResponse,
    authorization::{CoreWorkerExecutionGrant, CoreWorkerGrantSource, PermissionReferenceEncoding},
};
use tower::ServiceExt as _;
use worker_runtime::{
    auth::{
        RUNTIME_REQUEST_SOURCE_PROOF_HEADER, RuntimeIdentityMaterial, RuntimeRequestSourceSigner,
        WORKSPACE_REQUEST_PERMISSION, unix_now_seconds,
    },
    identity::RuntimeWorkerRef,
};

use super::{
    CatalogEndpoint, Fixture, OpenCatalog, PluginInstallRequest, PluginRevokeRequest,
    PostgresCatalog, package_with_schema,
};
use crate::{
    plugin_plan::{
        ConfigProvenance, HostExecutionIdentity, PluginPinProjection, PluginSurface,
        ProfileProvenance, WorkerPluginExecutionPlan, WorkerPluginPin, WorkerPluginPlanInput,
    },
    server::{CatalogLaunch, postgres_test_router_at},
    store::WorkerRegistryRecord,
    workspace_signing_identity::public_key_fingerprint,
};

const PLAN: &str = "fixture-begin-plan";
const TOOL: &str = "example_echo";
const PROFILE: &str = "builtin:coder";
const GRANT: &str = "fixture-begin-grant";

async fn register_worker(f: &Fixture, identity: &RuntimeIdentityMaterial) -> RuntimeWorkerRef {
    let worker = RuntimeWorkerRef::new(&identity.identity_id, uuid::Uuid::now_v7().to_string());
    f.db.client
        .execute(
            "INSERT INTO workspace_runtime_bindings
         (workspace_id,runtime_id,display_name,base_url,public_key,public_key_fingerprint,
          binding_id,authentication_mode,created_at,updated_at)
         VALUES ($1,$2,'Fixture Runtime','http://127.0.0.1:9',$3,$4,
                 'fixture-binding','workspace_identity','1','1')",
            &[
                &f.workspace,
                &worker.runtime_id,
                &identity.public_key,
                &public_key_fingerprint(&identity.public_key).unwrap(),
            ],
        )
        .await
        .unwrap();
    let grant = CoreWorkerExecutionGrant {
        grant_id: GRANT.into(),
        workspace_id: f.workspace.clone(),
        creation_operation_id: "create-begin-worker".into(),
        runtime_id: worker.runtime_id.clone(),
        worker_id: worker.worker_id.clone(),
        profile: PROFILE.into(),
        profile_digest: "fixture-profile".into(),
        assignment: PermissionAssignment {
            grants: vec![PermissionReference::Namespace(NamespacePermissions {
                namespace: NamespaceId::parse("plugin").unwrap(),
                keys: vec![PermissionKey::parse("plugin.admit").unwrap()],
            })],
            ..Default::default()
        },
        reference_encoding: PermissionReferenceEncoding::FeatureSetsV2,
        issuance_ceiling: None,
        source: CoreWorkerGrantSource::Account {
            account_id: f.owner.account_id.clone(),
        },
    };
    f.catalog
        .reserve_account_worker(&f.owner.account_id, &grant, "request", "create", None, None)
        .await
        .unwrap();
    f.catalog
        .register_worker(
            &WorkerRegistryRecord {
                workspace_id: f.workspace.clone(),
                worker: worker.clone(),
                display_name: "Begin fixture".into(),
                profile: Some(PROFILE.into()),
                retention_state: "normal".into(),
                transcript_ref: None,
                session_ref: None,
                summary_ref: None,
                diagnostics_ref: None,
                created_at: "1".into(),
                updated_at: "1".into(),
            },
            "create",
        )
        .await
        .unwrap();
    f.catalog
        .complete_worker_create(&f.workspace, &worker, "create")
        .await
        .unwrap();
    worker
}

async fn save_plan(f: &Fixture, worker: &RuntimeWorkerRef) -> [(String, PluginRevokeRequest); 2] {
    let mut revocations = Vec::new();
    let mut pins = Vec::new();
    // The second artifact stays live, so its recall can demonstrate that grant
    // revocation denies independently of the artifact revocation.
    for (alias, version) in [("artifact-case", "0.1.0"), ("grant-case", "0.2.0")] {
        let upload = f
            .catalog
            .plugin_upload(&f.workspace, &f.owner, package_with_schema(version, "{}"))
            .await
            .unwrap();
        let installed = f
            .catalog
            .plugin_install(
                &f.workspace,
                &f.owner,
                &PluginInstallRequest {
                    upload_id: upload.upload_id,
                    alias: alias.into(),
                    operation_key: alias.into(),
                },
            )
            .await
            .unwrap();
        let artifact = &installed.installation.artifacts[0];
        let installation = installed.installation.installation_id;
        pins.push(
            WorkerPluginPin::from_artifact(
                installation.clone(),
                installed.operation_id.clone(),
                artifact,
                PluginPinProjection {
                    config: serde_json::json!({}),
                    surfaces: vec![PluginSurface::Tool],
                    tools: vec![TOOL.into()],
                    services: vec![],
                    grants: vec![],
                    bindings: vec![],
                },
            )
            .unwrap(),
        );
        revocations.push((
            installation,
            PluginRevokeRequest {
                expected_last_operation: installed.operation_id,
                artifact_digest: artifact.artifact_digest.clone(),
                reason: "fixture revocation".into(),
                operation_key: "revoke-begin-artifact".into(),
            },
        ));
    }
    let plan = WorkerPluginExecutionPlan::canonicalize(WorkerPluginPlanInput {
        workspace_id: f.workspace.clone(),
        config: ConfigProvenance {
            content_digest: config_source::digest_bytes(b"fixture-config"),
            toolchain_fingerprint: "fixture-toolchain".into(),
        },
        profile: ProfileProvenance {
            identity: PROFILE.into(),
            projection_digest: config_source::digest_bytes(b"fixture-profile"),
        },
        execution: HostExecutionIdentity {
            runtime_id: worker.runtime_id.clone(),
            worker_id: worker.worker_id.clone(),
            principal_id: format!("worker:{}/{}", worker.runtime_id, worker.worker_id),
            delegation_id: None,
        },
        plugins: pins,
    })
    .unwrap();
    f.db.client
        .execute(
            "INSERT INTO plugin_execution_plans
         (workspace_id,plan_id,actor,operation_key,fingerprint,plan_json,pin_state)
         VALUES ($1,$2,'fixture','seed-begin',$3,$4,'active')",
            &[
                &f.workspace,
                &PLAN,
                &plan.fingerprint().unwrap(),
                &plan.canonical_json().unwrap(),
            ],
        )
        .await
        .unwrap();
    for pin in plan.plugins() {
        f.db.client.execute(
            "INSERT INTO plugin_references (workspace_id,kind,owner,installation_id,artifact_digest)
             VALUES ($1,'active',$2,$3,$4)",
            &[&f.workspace, &PLAN, &pin.installation_id(), &pin.artifact_digest()],
        ).await.unwrap();
    }
    revocations.try_into().expect("two fixture installations")
}

#[tokio::test]
#[ignore = "requires pinned PostgreSQL 17; run via nix shell .#postgresql-test"]
async fn postgres_plugin_begin_replays_only_with_fresh_proof_and_current_authority() {
    let f = Fixture::new().await;
    let identity = RuntimeIdentityMaterial::generate("begin-fixture-runtime").unwrap();
    let worker = register_worker(&f, &identity).await;
    let [(artifact_case, revoke), (grant_case, _)] = save_plan(&f, &worker).await;

    let config = f._pg.config();
    let [tokio_postgres::config::Host::Unix(socket_dir)] = config.get_hosts() else {
        panic!("fixture requires a private Unix socket");
    };
    let catalog = PostgresCatalog::open_for_serve(
        CatalogEndpoint {
            socket_dir,
            port: config.get_ports()[0],
            database: config.get_dbname().unwrap(),
            user: config.get_user().unwrap(),
            catalog_id: uuid::Uuid::from_u128(1),
        },
        OpenCatalog::Existing,
        Some(f._data.path().canonicalize().unwrap()),
    )
    .await
    .unwrap();
    let listen = "127.0.0.1:3137".parse().unwrap();
    let app = postgres_test_router_at(
        CatalogLaunch::postgres(catalog, f._data.path().join("signers"), None),
        listen,
    )
    .await;
    let path = format!("/api/w/{}/plugin-host", f.workspace);
    let signer = RuntimeRequestSourceSigner::from_identity(&identity);
    let send = async |installation: &str, call: &str, previous_proof: Option<&str>| {
        let body = serde_json::to_vec(&PluginHostRequest::Begin {
            plan_id: PLAN.into(),
            installation_id: installation.into(),
            consumer: PluginConsumer::ToolCall {
                tool_call_id: call.into(),
                tool_name: TOOL.into(),
            },
        })
        .unwrap();
        let proof = previous_proof.map(str::to_owned).unwrap_or_else(|| {
            signer
                .issue(
                    &format!("http://{listen}"),
                    &f.workspace,
                    Some(&worker.worker_id),
                    WORKSPACE_REQUEST_PERMISSION,
                    "POST",
                    &path,
                    &body,
                    unix_now_seconds().try_into().unwrap(),
                    60,
                )
                .unwrap()
        });
        let response = app
            .clone()
            .oneshot(
                Request::post(path.as_str())
                    .header(RUNTIME_REQUEST_SOURCE_PROOF_HEADER, proof.as_str())
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 16 * 1024).await.unwrap();
        let result = if status == StatusCode::OK {
            Ok(serde_json::from_slice::<PluginHostResponse>(&bytes).unwrap())
        } else {
            assert_eq!(status, StatusCode::FORBIDDEN);
            Err(serde_json::from_slice::<PluginHostError>(&bytes)
                .unwrap()
                .code)
        };
        (proof, result)
    };
    let saved_rows = async || {
        f.db.client
            .query(
                "SELECT installation_id, invocation_id, expires_at_ms FROM plugin_invocations
             WHERE workspace_id=$1 ORDER BY installation_id, invocation_id",
                &[&f.workspace],
            )
            .await
            .unwrap()
            .into_iter()
            .map(|row| {
                (
                    row.get::<_, String>(0),
                    row.get::<_, String>(1),
                    row.get::<_, i64>(2),
                )
            })
            .collect::<Vec<_>>()
    };
    let mut expected = Vec::new();
    for installation in [&artifact_case, &grant_case] {
        let (proof, first) = send(installation, "original", None).await;
        let PluginHostResponse::Invocation {
            invocation_id,
            expires_at_ms,
        } = first.as_ref().unwrap()
        else {
            panic!("expected invocation");
        };
        expected.push((installation.clone(), invocation_id.clone(), *expires_at_ms));
        assert_eq!(
            send(installation, "original", Some(&proof)).await.1,
            Err(PluginHostErrorCode::Denied)
        );
        assert_eq!(send(installation, "original", None).await.1, first);
    }
    expected.sort();
    assert_eq!(saved_rows().await, expected);

    f.catalog
        .plugin_revoke(&f.workspace, &f.owner, &artifact_case, &revoke)
        .await
        .unwrap();
    for call in ["original", "new-after-artifact-revocation"] {
        assert_eq!(
            send(&artifact_case, call, None).await.1,
            Err(PluginHostErrorCode::Denied)
        );
    }
    assert!(send(&grant_case, "original", None).await.1.is_ok());
    assert_eq!(saved_rows().await, expected);

    let catalog = Arc::new(f.catalog);
    catalog
        .revoke_core_worker_execution_grant(
            &f.workspace,
            &f.owner.account_id,
            GRANT,
            "revoke-begin-grant",
        )
        .await
        .unwrap();
    for call in ["original", "new-after-grant-revocation"] {
        assert_eq!(
            send(&grant_case, call, None).await.1,
            Err(PluginHostErrorCode::Denied)
        );
    }
    assert_eq!(saved_rows().await, expected);
}
