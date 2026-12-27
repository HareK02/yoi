//! Signed Host route, real catalog/ledger and isolated TLS peer. The retained
//! Worker plan is seeded because launch provisioning is outside this test.
//! Run the ignored `postgres_plugin_send` test with PostgreSQL 17 and openssl.

use std::{net::SocketAddr, sync::Arc};

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use feature_permissions::{
    NamespaceId, NamespacePermissions, PermissionAssignment, PermissionKey, PermissionReference,
};
use server_api::{
    PluginConsumer, PluginEffectObservation, PluginHostError, PluginHostErrorCode,
    PluginHostRequest, PluginHostResponse, PluginHttpMethod, PluginHttpRequest,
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

use super::{Fixture, PluginInstallRequest};
use crate::{
    config_adoption::{ConfigurationAdoptionRequest, catalog_digest},
    config_source::{ConfigCommitRequest, MAIN_CONFIG_ENTRYPOINT},
    configuration_failure::ConfigurationFailureOperation,
    plugin_binding::PluginConnectionBinding,
    plugin_https::test_support::{HOST, Peer, response},
    plugin_plan::{
        BindingPolicyReference, ConfigProvenance, HostExecutionIdentity, PluginGrant,
        PluginPinProjection, PluginSurface, ProfileProvenance, WorkerPluginExecutionPlan,
        WorkerPluginPin, WorkerPluginPlanInput,
    },
    server::{ServerConfig, postgres_plugin_host_test_router},
    store::WorkerRegistryRecord,
    workspace_signing_identity::public_key_fingerprint,
};

const INSTALL_ALIAS: &str = "fixture-https";
const PLAN: &str = "fixture-https-plan";
const TOOL: &str = "example_status";
const SLOT: &str = "api";
const CREDENTIAL: &str = "Bearer isolated-fixture-value";

fn package() -> Vec<u8> {
    use manifest::plugin::*;
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("plugin.toml"),
        include_str!("../../../../../resources/plugin/templates/rust-component-https/plugin.toml"),
    )
    .unwrap();
    std::fs::write(
        dir.path().join("plugin.component.wasm"),
        include_bytes!("../../../../plugin-pdk/tests/fixtures/https-tool-v2.component.wasm"),
    )
    .unwrap();
    let limits = PluginPackageLimits::default();
    pack_plugin_package(
        &read_plugin_directory(dir.path(), PluginSourceKind::Explicit, &limits).unwrap(),
        &limits,
    )
    .unwrap()
    .bytes
}

async fn install_and_pin(
    f: &Fixture,
    binding: &PluginConnectionBinding,
    worker: &RuntimeWorkerRef,
) -> String {
    let catalog = &f.catalog;
    let workspace = &f.workspace;
    let upload = catalog
        .plugin_upload(workspace, &f.owner, package())
        .await
        .unwrap();
    let installed = catalog
        .plugin_install(
            workspace,
            &f.owner,
            &PluginInstallRequest {
                upload_id: upload.upload_id,
                alias: INSTALL_ALIAS.into(),
                operation_key: "install-https".into(),
            },
        )
        .await
        .unwrap();
    let installation = installed.installation.installation_id;
    let artifact = &installed.installation.artifacts[0];
    let plugins = serde_json::json!({
        "enabled": {},
        "bindings": {"remote": binding}
    });
    let config = format!(
        "{{ plugins = {}; }}",
        crate::plugin_settings::render_value(&plugins).unwrap()
    );
    let (current, permissions) = catalog
        .configuration_current(
            workspace,
            &f.owner.account_id,
            ConfigurationFailureOperation::Source,
        )
        .await
        .unwrap();
    let path = config_source::VirtualPath::parse(MAIN_CONFIG_ENTRYPOINT).unwrap();
    let (_, _) = catalog
        .adopt_configuration(
            workspace,
            &f.owner.account_id,
            &ConfigurationAdoptionRequest {
                operation_id: "adopt-https".into(),
                expected_head: current.history_head,
                expected_catalog_digest: catalog_digest(&permissions).unwrap(),
                source: ConfigCommitRequest {
                    base_digest: current.state.snapshot.digest.clone(),
                    entrypoints: current.state.contract.entrypoints,
                    changes: vec![config_source::ConfigTreeChange::Update {
                        expected_digest: current.state.snapshot.entries[&path]
                            .content_digest
                            .clone(),
                        path,
                        content: config,
                    }],
                },
            },
        )
        .await
        .unwrap();
    let (current, _) = catalog
        .configuration_current(
            workspace,
            &f.owner.account_id,
            ConfigurationFailureOperation::Source,
        )
        .await
        .unwrap();
    let pin = WorkerPluginPin::from_artifact(
        installation.clone(),
        installed.operation_id,
        artifact,
        PluginPinProjection {
            config: serde_json::json!({}),
            surfaces: vec![PluginSurface::Tool],
            tools: vec![TOOL.into()],
            services: vec![],
            grants: vec![PluginGrant::Https { slot: SLOT.into() }],
            bindings: vec![BindingPolicyReference {
                slot: SLOT.into(),
                binding_id: "remote".into(),
                policy_digest: binding.digest(),
            }],
        },
    )
    .unwrap();
    let plan = WorkerPluginExecutionPlan::canonicalize(WorkerPluginPlanInput {
        workspace_id: workspace.clone(),
        config: ConfigProvenance {
            content_digest: current.state.snapshot.digest,
            toolchain_fingerprint: current.state.contract.fingerprint,
        },
        profile: ProfileProvenance {
            identity: "builtin:coder".into(),
            projection_digest: config_source::digest_bytes(b"fixture-profile"),
        },
        execution: HostExecutionIdentity {
            runtime_id: worker.runtime_id.clone(),
            worker_id: worker.worker_id.clone(),
            principal_id: format!("worker:{}/{}", worker.runtime_id, worker.worker_id),
            delegation_id: None,
        },
        plugins: vec![pin],
    })
    .unwrap();
    f.db.client
        .execute(
            "INSERT INTO plugin_execution_plans
         (workspace_id,plan_id,actor,operation_key,fingerprint,plan_json,pin_state)
         VALUES ($1,$2,'fixture','seed-https',$3,$4,'active')",
            &[
                &workspace,
                &PLAN,
                &plan.fingerprint().unwrap(),
                &plan.canonical_json().unwrap(),
            ],
        )
        .await
        .unwrap();
    f.db.client
        .execute(
            "INSERT INTO plugin_references VALUES ($1,'active',$2,$3,$4)",
            &[&workspace, &PLAN, &installation, &artifact.artifact_digest],
        )
        .await
        .unwrap();
    installation
}

async fn worker(f: &Fixture, identity: &RuntimeIdentityMaterial) -> RuntimeWorkerRef {
    let worker = RuntimeWorkerRef::new(&identity.identity_id, uuid::Uuid::now_v7().to_string());
    f.db.client
        .execute(
            "INSERT INTO workspace_runtime_bindings
         (workspace_id,runtime_id,display_name,base_url,public_key,public_key_fingerprint,
          binding_id,authentication_mode,created_at,updated_at)
         VALUES ($1,$2,'Fixture Runtime','http://127.0.0.1:9',$3,'fixture-key',
                 'fixture-binding','workspace_identity','1','1')",
            &[&f.workspace, &worker.runtime_id, &identity.public_key],
        )
        .await
        .unwrap();
    let grant = CoreWorkerExecutionGrant {
        grant_id: "fixture-grant".into(),
        workspace_id: f.workspace.clone(),
        creation_operation_id: "create-https-worker".into(),
        runtime_id: worker.runtime_id.clone(),
        worker_id: worker.worker_id.clone(),
        profile: "builtin:coder".into(),
        profile_digest: "fixture-profile".into(),
        assignment: PermissionAssignment {
            grants: vec![PermissionReference::Namespace(NamespacePermissions {
                namespace: NamespaceId::parse("plugin").unwrap(),
                keys: ["plugin.admit", "plugin.http.send", "plugin.publish"]
                    .into_iter()
                    .map(|key| PermissionKey::parse(key).unwrap())
                    .collect(),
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
                display_name: "HTTPS fixture".into(),
                profile: Some(grant.profile),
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

struct SignedRoute {
    app: Router,
    address: SocketAddr,
    workspace: String,
    worker_id: String,
    signer: RuntimeRequestSourceSigner,
}

impl SignedRoute {
    fn signed(&self, data: &PluginHostRequest) -> (String, Vec<u8>) {
        let body = serde_json::to_vec(data).unwrap();
        let proof = self
            .signer
            .issue(
                &format!("http://{}", self.address),
                &self.workspace,
                Some(&self.worker_id),
                WORKSPACE_REQUEST_PERMISSION,
                "POST",
                &format!("/api/w/{}/plugin-host", self.workspace),
                &body,
                unix_now_seconds().try_into().unwrap(),
                60,
            )
            .unwrap();
        (proof, body)
    }

    async fn request(
        &self,
        (proof, body): (String, Vec<u8>),
    ) -> Result<PluginHostResponse, PluginHostError> {
        let response = self
            .app
            .clone()
            .oneshot(
                Request::post(format!("/api/w/{}/plugin-host", self.workspace))
                    .header(RUNTIME_REQUEST_SOURCE_PROOF_HEADER, proof)
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 65536).await.unwrap();
        if status == StatusCode::OK {
            Ok(serde_json::from_slice(&bytes).unwrap())
        } else {
            Err(serde_json::from_slice(&bytes).unwrap())
        }
    }

    async fn call(
        &self,
        request: PluginHostRequest,
    ) -> Result<PluginHostResponse, PluginHostError> {
        self.request(self.signed(&request)).await
    }
}

#[tokio::test]
#[ignore = "requires pinned PostgreSQL 17 and openssl; uses private socket and TLS peer only"]
async fn postgres_plugin_send_replays_receipts_without_redispatch() {
    let f = Fixture::new().await;
    let mut peer = Peer::new(
        HOST,
        vec![response(200, &[], b"one"), response(200, &[], b"two")],
    )
    .await;
    let mut binding = peer.binding();
    binding.path_prefixes = vec!["/status".into()];
    binding.secret_ref = "fixture-authorization".into();
    let identity = RuntimeIdentityMaterial::generate("https-fixture-runtime").unwrap();
    let worker = worker(&f, &identity).await;
    let installation_id = install_and_pin(&f, &binding, &worker).await;
    let secret = secrets::SecretStore::new(ServerConfig::workspace_backend_data_root_for_data_dir(
        f._data.path().canonicalize().unwrap(),
        &f.workspace,
    ));
    secret
        .set(
            "plugin/fixture-authorization",
            secrets::SecretValue::new(CREDENTIAL),
        )
        .unwrap();
    let listen = "127.0.0.1:9901".parse().unwrap();
    let Fixture {
        catalog,
        workspace,
        db,
        ..
    } = f;
    let route = SignedRoute {
        app: postgres_plugin_host_test_router(
            Arc::new(catalog),
            listen,
            peer.transport_for_requests(5),
        ),
        address: listen,
        workspace,
        worker_id: worker.worker_id,
        signer: RuntimeRequestSourceSigner::from_identity(&identity),
    };
    assert_eq!(
        route
            .call(PluginHostRequest::Begin {
                plan_id: PLAN.into(),
                installation_id: installation_id.clone(),
                consumer: PluginConsumer::Consumer {
                    consumer_id: "fixture".into(),
                    event_id: "service".into(),
                    export_name: "fixture".into()
                },
            })
            .await
            .unwrap_err()
            .code,
        PluginHostErrorCode::Denied
    );
    let PluginHostResponse::Invocation { invocation_id, .. } = route
        .call(PluginHostRequest::Begin {
            plan_id: PLAN.into(),
            installation_id,
            consumer: PluginConsumer::ToolCall {
                tool_name: TOOL.into(),
                tool_call_id: "fixture".into(),
            },
        })
        .await
        .unwrap()
    else {
        panic!("expected invocation");
    };
    let send = |key: &str| PluginHostRequest::Send {
        invocation_id: invocation_id.clone(),
        slot: SLOT.into(),
        request: PluginHttpRequest {
            method: PluginHttpMethod::Get,
            path: "/status".into(),
            query: vec![],
            headers: vec![],
            body: vec![],
            timeout_ms: 5_000,
            effect_key: key.into(),
        },
    };
    let signed = route.signed(&send("observed"));
    let PluginHostResponse::Response { response } = route.request(signed.clone()).await.unwrap()
    else {
        panic!("expected HTTP response");
    };
    assert_eq!(response.body, b"one");
    assert!(
        String::from_utf8(peer.observed().await)
            .unwrap()
            .to_ascii_lowercase()
            .contains(&format!(
                "authorization: {}",
                CREDENTIAL.to_ascii_lowercase()
            ))
    );
    assert_eq!(
        route.request(signed).await.unwrap_err().code,
        PluginHostErrorCode::Denied
    );
    let replay = route.call(send("observed")).await.unwrap();
    assert_eq!(replay, PluginHostResponse::Response { response });
    assert_eq!(peer.connection_count(), 1);

    // Reject settlement only, after the isolated peer has received the send.
    // This is not a connection-level COMMIT-ack fault: the observed pending
    // receipt stands for an admission whose dispatch/result cannot be replayed.
    db.client
        .batch_execute(
            "ALTER TABLE plugin_effect_receipts ADD CONSTRAINT
         fixture_reject_completion CHECK (state <> 'completed') NOT VALID",
        )
        .await
        .unwrap();
    let uncertain = route.call(send("unsettled")).await.unwrap_err();
    assert_eq!(uncertain.code, PluginHostErrorCode::Indeterminate);
    assert_eq!(uncertain.effect, PluginEffectObservation::Indeterminate);
    let _ = peer.observed().await;
    db.client
        .batch_execute(
            "ALTER TABLE plugin_effect_receipts DROP CONSTRAINT fixture_reject_completion",
        )
        .await
        .unwrap();
    let row = db
        .client
        .query_one(
            "SELECT state, response_body IS NULL FROM plugin_effect_receipts
        WHERE workspace_id=$1 AND invocation_id=$2 AND effect_key='unsettled'",
            &[&route.workspace, &invocation_id],
        )
        .await
        .unwrap();
    assert_eq!(row.get::<_, &str>(0), "pending");
    assert!(row.get::<_, bool>(1));
    assert_eq!(
        route.call(send("unsettled")).await.unwrap_err().code,
        PluginHostErrorCode::Indeterminate
    );
    assert_eq!(peer.connection_count(), 2);

    // Narrow the fixture grant to test publication separately from Send. The
    // existing receipt stays observed, but its body is no longer returned.
    let saved: String = db
        .client
        .query_one(
            "SELECT grant_json FROM core_worker_execution_grants WHERE workspace_id=$1",
            &[&route.workspace],
        )
        .await
        .unwrap()
        .get(0);
    let mut grant: CoreWorkerExecutionGrant = serde_json::from_str(&saved).unwrap();
    let PermissionReference::Namespace(namespace) = &mut grant.assignment.grants[0] else {
        panic!("expected fixture Plugin grant");
    };
    namespace
        .keys
        .retain(|key| key.to_string() != "plugin.publish");
    db.client
        .execute(
            "UPDATE core_worker_execution_grants SET grant_json=$2 WHERE workspace_id=$1",
            &[&route.workspace, &serde_json::to_string(&grant).unwrap()],
        )
        .await
        .unwrap();
    let withheld = route.call(send("observed")).await.unwrap_err();
    assert_eq!(withheld.code, PluginHostErrorCode::Denied);
    assert_eq!(withheld.effect, PluginEffectObservation::ResponseObserved);
    assert_eq!(peer.connection_count(), 2);

    db.client
        .execute(
            "UPDATE workspace_runtime_bindings SET revoked_at='fixture' WHERE workspace_id=$1",
            &[&route.workspace],
        )
        .await
        .unwrap();
    assert_eq!(
        route.call(send("observed")).await.unwrap_err().code,
        PluginHostErrorCode::Denied
    );
    assert_eq!(peer.connection_count(), 2);
}
