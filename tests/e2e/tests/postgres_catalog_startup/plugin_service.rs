//! Signed Service delivery through the ordinary PostgreSQL product router. No
//! guest execution: Worker launch evidence is staged, while package admission,
//! Ticket writes, proof verification, recovery, and the ledger are production
//! paths. Run via the `postgres_catalog_startup` target with `e2e`, the ordinary
//! `YOI_E2E_SERVER_BIN`, and the local PostgreSQL fixture tools on PATH.

use server_api::authorization::{
    CoreWorkerExecutionGrant, CoreWorkerGrantSource, PermissionReferenceEncoding,
};
use server_api::{
    PluginConsumer, PluginDataAddress, PluginDataCollection, PluginDataExpectation,
    PluginDataMutation, PluginEffectObservation, PluginHostError, PluginHostErrorCode,
    PluginHostRequest, PluginHostResponse, PluginHttpMethod, PluginHttpRequest, PluginInstallation,
    PluginInvocationRequest, PluginInvocationResponse, PluginLogEntry, PluginLogLevel,
    PluginOperationResponse, PluginServiceEventResult, PluginServiceInvocationIdentity,
    PluginServiceLease, PluginServiceLifecycleDiagnostic, PluginServiceLifecycleObservation,
    PluginServiceLifecycleOperation, PluginServiceRequest, PluginServiceResponse,
    PluginTicketAccess, PluginTicketEventType, PluginUploadResponse,
};
use worker_runtime::auth::{
    RUNTIME_REQUEST_SOURCE_PROOF_HEADER, RuntimeIdentityMaterial, RuntimeRequestSourceSigner,
    WORKSPACE_REQUEST_PERMISSION,
};
use yoi_workspace_server::plugin_binding::PluginConnectionBinding;
use yoi_workspace_server::plugin_plan::{
    BindingPolicyReference, ConfigProvenance, HostExecutionIdentity, PluginGrant,
    PluginPinProjection, PluginSurface, ProfileProvenance, WorkerPluginExecutionPlan,
    WorkerPluginPin, WorkerPluginPlanInput,
};

use super::*;

const SERVICE: &str = "ticket_events";
const PROFILE: &str = "builtin:coder";
const PROFILE_FIXTURE: &[u8] = b"service-fixture-profile";
const TITLE: &str = "Private Service fixture Ticket";
const BODY: &str = "Private Service fixture initial post";

fn service_package(root: &Path, changed_only: bool) -> Vec<u8> {
    use manifest::plugin::{
        PluginPackageLimits, PluginSourceKind, pack_plugin_package, read_plugin_directory,
    };
    let dir = root.join("service-package");
    fs::create_dir(&dir).unwrap();
    let manifest =
        include_str!("../../../../crates/plugin-runtime/tests/service-guest/plugin.toml");
    let manifest = if changed_only {
        manifest.replace(
            r#"["ticket_changed", "ticket_deleted"]"#,
            r#"["ticket_changed"]"#,
        )
    } else {
        manifest.to_owned()
    };
    fs::write(dir.join("plugin.toml"), manifest).unwrap();
    fs::write(
        dir.join("plugin.component.wasm"),
        include_bytes!(
            "../../../../crates/workspace-server/tests/fixtures/ticket-service-v2.component.wasm"
        ),
    )
    .unwrap();
    let limits = PluginPackageLimits::default();
    pack_plugin_package(
        &read_plugin_directory(&dir, PluginSourceKind::Explicit, &limits).unwrap(),
        &limits,
    )
    .unwrap()
    .bytes
}

struct ServiceOwner<'a> {
    http: &'a Client,
    db: &'a tokio_postgres::Client,
    audience: &'a str,
    workspace: &'a str,
    runtime: &'a RuntimeIdentityMaterial,
    installation: &'a PluginInstallation,
    binding: &'a PluginConnectionBinding,
}

struct Worker {
    id: String,
    plan_id: String,
}

impl ServiceOwner<'_> {
    async fn seed_worker(&self, account: &str, ticket_read: bool) -> Worker {
        let id = uuid::Uuid::now_v7().to_string();
        let plan_id = uuid::Uuid::now_v7().to_string();
        let runtime = &self.runtime.identity_id;
        let workspace = self.workspace;
        let plugin_keys = [
            "plugin.admit",
            "plugin.service.consume",
            "plugin.log",
            "plugin.publish",
            "plugin.connection.open",
            "plugin.http.send",
        ];
        let mut grants = vec![json!({"kind":"namespace", "value":{
            "namespace":"plugin", "keys":plugin_keys,
        }})];
        if ticket_read {
            grants.push(json!({"kind":"namespace", "value":{
                "namespace":"ticket", "keys":["ticket.read", "ticket.extension.write"],
            }}));
        }
        let grant = CoreWorkerExecutionGrant {
            grant_id: uuid::Uuid::now_v7().to_string(),
            workspace_id: workspace.into(),
            creation_operation_id: uuid::Uuid::now_v7().to_string(),
            runtime_id: runtime.clone(),
            worker_id: id.clone(),
            profile: PROFILE.into(),
            profile_digest: config_source::digest_bytes(PROFILE_FIXTURE),
            assignment: serde_json::from_value(json!({
                "grants":grants, "exclusions":[], "revoked":false,
            }))
            .unwrap(),
            reference_encoding: PermissionReferenceEncoding::FeatureSetsV2,
            issuance_ceiling: serde_json::from_value(json!([
                "plugin.admit",
                "plugin.service.consume",
                "plugin.log",
                "plugin.publish",
                "plugin.connection.open",
                "plugin.http.send",
                "ticket.read",
                "ticket.extension.write",
            ]))
            .unwrap(),
            source: CoreWorkerGrantSource::Account {
                account_id: account.into(),
            },
        };
        grant.validate().unwrap();
        let source = self
            .db
            .query_one(
                "SELECT content_digest,toolchain_fingerprint
             FROM yoi_catalog.workspace_config_trees WHERE workspace_id=$1",
                &[&workspace],
            )
            .await
            .unwrap();
        let artifact = &self.installation.artifacts[0];
        let installation = &self.installation.installation_id;
        let pin = WorkerPluginPin::from_artifact(
            installation.clone(),
            self.installation.last_operation.clone(),
            artifact,
            PluginPinProjection {
                config: json!({"mode":"normal"}),
                surfaces: vec![PluginSurface::Service],
                tools: vec![],
                services: vec![SERVICE.into()],
                // Keep this plan identical for both Workers: the negative is
                // withheld by live Worker policy, not the plan's upper bound.
                grants: vec![
                    PluginGrant::TicketEvents,
                    PluginGrant::TicketRead,
                    PluginGrant::Logging,
                    PluginGrant::Https { slot: "api".into() },
                    PluginGrant::TicketDataWrite {
                        collection: "notes".into(),
                        schema_id: "note".into(),
                        schema_version: "1".into(),
                    },
                ],
                bindings: vec![BindingPolicyReference {
                    slot: "api".into(),
                    binding_id: "remote".into(),
                    policy_digest: self.binding.digest(),
                }],
            },
        )
        .unwrap();
        let plan = WorkerPluginExecutionPlan::canonicalize(WorkerPluginPlanInput {
            workspace_id: workspace.into(),
            config: ConfigProvenance {
                content_digest: source.get(0),
                toolchain_fingerprint: source.get(1),
            },
            profile: ProfileProvenance {
                identity: PROFILE.into(),
                projection_digest: grant.profile_digest.clone(),
            },
            execution: HostExecutionIdentity {
                runtime_id: runtime.clone(),
                worker_id: id.clone(),
                principal_id: format!("worker:{runtime}/{id}"),
                delegation_id: None,
            },
            plugins: vec![pin],
        })
        .unwrap();
        // Mirror the retained account Worker shape without running a model or
        // having a Runtime automatically acquire/poll this Service.
        type Parameters<'a> = &'a [&'a (dyn tokio_postgres::types::ToSql + Sync)];
        let statements: [(&str, Parameters<'_>); 6] = [
            (
                "INSERT INTO yoi_catalog.worker_registry
                 (workspace_id,runtime_id,worker_id,display_name,retention_state,created_at,updated_at)
                 VALUES ($1,$2,$3,'Service fixture Worker','normal','1','1')",
                &[&workspace, runtime, &id],
            ),
            (
                "INSERT INTO yoi_catalog.worker_create_reservations
                 (workspace_id,runtime_id,worker_id,allocation_key,request_fingerprint,create_fingerprint,state,created_at,updated_at)
                 VALUES ($1,$2,$3,$4,'request','create','created','1','1')",
                &[&workspace, runtime, &id, &grant.creation_operation_id],
            ),
            (
                "INSERT INTO yoi_catalog.core_worker_execution_grants
                 (workspace_id,runtime_id,worker_id,grant_id,creation_operation_id,grant_json)
                 VALUES ($1,$2,$3,$4,$5,$6)",
                &[&workspace, runtime, &id, &grant.grant_id, &grant.creation_operation_id,
                  &serde_json::to_string(&grant).unwrap()],
            ),
            (
                "INSERT INTO yoi_catalog.plugin_execution_plans
                 (workspace_id,plan_id,actor,operation_key,fingerprint,plan_json,pin_state)
                 VALUES ($1,$2,$3,$2,$4,$5,'active')",
                &[&workspace, &plan_id, &account, &plan.fingerprint().unwrap(), &plan.canonical_json().unwrap()],
            ),
            (
                "INSERT INTO yoi_catalog.plugin_references (workspace_id,kind,owner,installation_id,artifact_digest)
                 VALUES ($1,'active',$2,$3,$4)",
                &[&workspace, &plan_id, installation, &artifact.artifact_digest],
            ),
            (
                "INSERT INTO yoi_catalog.worker_plugin_launches (workspace_id,runtime_id,worker_id,plan_id)
                 VALUES ($1,$2,$3,$4)",
                &[&workspace, runtime, &id, &plan_id],
            ),
        ];
        for (sql, args) in statements {
            assert_eq!(self.db.execute(sql, args).await.unwrap(), 1);
        }
        Worker { id, plan_id }
    }

    fn signed(&self, worker: &Worker, request: PluginServiceRequest) -> RequestBuilder {
        self.signed_host(worker, PluginHostRequest::Service { request })
    }

    fn signed_host(&self, worker: &Worker, request: PluginHostRequest) -> RequestBuilder {
        let path = format!("/api/w/{}/plugin-host", self.workspace);
        let bytes = serde_json::to_vec(&request).unwrap();
        let proof = RuntimeRequestSourceSigner::from_identity(self.runtime)
            .issue(
                self.audience,
                self.workspace,
                Some(&worker.id),
                WORKSPACE_REQUEST_PERMISSION,
                "POST",
                &path,
                &bytes,
                chrono::Utc::now().timestamp(),
                60,
            )
            .unwrap();
        self.http
            .post(format!("{}{path}", self.audience))
            .header(RUNTIME_REQUEST_SOURCE_PROOF_HEADER, proof)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(bytes)
    }

    async fn acquire(&self, worker: &Worker) -> PluginServiceLease {
        let PluginServiceResponse::Acquired { lease } = ok(self.signed(
            worker,
            PluginServiceRequest::Acquire {
                plan_id: worker.plan_id.clone(),
                installation_id: self.installation.installation_id.clone(),
                service_name: SERVICE.into(),
            },
        ))
        .await
        else {
            panic!("expected acquired Service lease");
        };
        lease
    }

    async fn cursor(&self, lease: &PluginServiceLease) -> (i64, Option<String>) {
        let row = self
            .db
            .query_one(
                "SELECT cursor,last_ack_event_id FROM yoi_catalog.plugin_service_consumers
             WHERE workspace_id=$1 AND consumer_id=$2",
                &[&self.workspace, &lease.consumer_id],
            )
            .await
            .unwrap();
        (row.get(0), row.get(1))
    }

    async fn invocations(&self) -> Vec<(String, String, PluginConsumer)> {
        self.db
            .query(
                "SELECT invocation_id,plan_id,consumer_json FROM yoi_catalog.plugin_invocations
             WHERE workspace_id=$1 ORDER BY invocation_id",
                &[&self.workspace],
            )
            .await
            .unwrap()
            .iter()
            .map(|row| {
                (
                    row.get(0),
                    row.get(1),
                    serde_json::from_str(row.get(2)).unwrap(),
                )
            })
            .collect()
    }
}

async fn ok(request: RequestBuilder) -> PluginServiceResponse {
    let json = workspace_json(request, StatusCode::OK).await;
    let PluginHostResponse::Service { response } = serde_json::from_value(json).unwrap() else {
        panic!("expected Service response");
    };
    response
}

async fn rejected(request: RequestBuilder, status: StatusCode, code: PluginHostErrorCode) {
    rejected_without_disclosure(request, status, code, &[]).await;
}

async fn rejected_without_disclosure(
    request: RequestBuilder,
    status: StatusCode,
    code: PluginHostErrorCode,
    secrets: &[&str],
) {
    let error = rejection(request, status, code, secrets).await;
    assert_eq!(
        error.effect,
        PluginEffectObservation::NotDispatched,
        "{error:?}"
    );
}

async fn rejection(
    request: RequestBuilder,
    status: StatusCode,
    code: PluginHostErrorCode,
    secrets: &[&str],
) -> PluginHostError {
    let response = request.send().await.unwrap();
    let actual = response.status();
    let body = response.text().await.unwrap();
    assert_eq!(actual, status, "{body}");
    for &secret in secrets {
        assert!(!body.contains(secret), "poll disclosed {secret}");
    }
    let error: PluginHostError = serde_json::from_str(&body).unwrap();
    assert_eq!(error.code, code);
    error
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn product_signed_plugin_service_delivers_and_acks_under_live_lease() {
    assert_product_service(ServiceScenario::Delivery).await;
}

#[tokio::test]
async fn product_signed_plugin_service_accepts_gap_without_discarding_retained_attempt() {
    assert_product_service(ServiceScenario::RetentionGap).await;
}

#[tokio::test]
async fn product_signed_plugin_service_accepts_gap_without_resuming_pressure_stop() {
    assert_product_service(ServiceScenario::PressureThenGap).await;
}

#[tokio::test]
async fn product_signed_plugin_service_skips_exact_migrated_gap_collision() {
    assert_product_service(ServiceScenario::MigratedGap).await;
}

#[tokio::test]
async fn product_signed_plugin_service_resumes_full_queue_without_bypassing_ticket_authority() {
    assert_product_service(ServiceScenario::PressureAndDenial).await;
}

#[derive(Clone, Copy)]
enum ServiceScenario {
    Delivery,
    RetentionGap,
    PressureThenGap,
    PressureAndDenial,
    MigratedGap,
}

async fn assert_product_service(scenario: ServiceScenario) {
    let changed_only = !matches!(scenario, ServiceScenario::Delivery);
    let mut pg = PgFixture::start().await;
    let pg_config = pg.config();
    let product = Product::with_selector(CatalogSelector::Product);
    let config = product.config("plugin-service.toml", &pg_config, CATALOG_ID);
    let drive = product.fixture.root().join("plugin-service-host");
    fs::create_dir_all(drive.join("server/feature-storage")).unwrap();
    Product::set_drive_root(&config, &drive.canonicalize().unwrap());
    let http = Client::builder()
        .timeout(WAIT)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .build()
        .unwrap();
    let server = product.serve(&config, true);
    let url = ready(&server, &http).await;
    let owner = product.hosting_admin(&config, "service-owner");
    let member = product.hosting_admin(&config, "service-member");
    let token = owner["access_token"].as_str().unwrap();
    let workspace = workspace_json(
        http.post(format!("{url}{WORKSPACES}"))
            .bearer_auth(token)
            .json(&json!({
                "operation_key":"product-service-ws", "display_name":"Service fixture",
            })),
        StatusCode::CREATED,
    )
    .await;
    let workspace = workspace["workspace"]["workspace_id"].as_str().unwrap();
    let base = format!("{url}/api/w/{workspace}");
    let post = |suffix: &str| http.post(format!("{base}{suffix}")).bearer_auth(token);
    let runtime = RuntimeIdentityMaterial::generate("plugin-service-fixture-runtime").unwrap();
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let registration = workspace_json(
        post("/runtimes").json(&json!({
            "endpoint":format!("http://{}", socket.local_addr().unwrap()),
            "public_bundle":{"identity_id":runtime.identity_id,"public_key":runtime.public_key},
        })),
        StatusCode::CREATED,
    )
    .await;
    assert_eq!(registration["runtime_id"], runtime.identity_id);
    let upload: PluginUploadResponse = serde_json::from_value(
        workspace_json(
            post("/plugin-uploads")
                .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
                .body(service_package(product.fixture.root(), changed_only)),
            StatusCode::OK,
        )
        .await,
    )
    .unwrap();
    let installed: PluginOperationResponse = serde_json::from_value(workspace_json(
        post("/plugins").json(&json!({"upload_id":upload.upload_id,"operation_key":"install-service","alias":"service"})),
        StatusCode::OK,
    ).await).unwrap();
    // Admit an HTTPS binding with an intentionally absent fixture secret.
    // Send exercises native receipt admission but must not call a provider.
    let binding: PluginConnectionBinding = serde_json::from_value(json!({
        "origin":"https://example.com", "methods":["POST"], "path_prefixes":["/events"],
        "secret_ref":"service-fixture-missing", "limits": {
            "timeout_ms":1000, "max_request_bytes":1024, "max_response_bytes":1024, "max_header_bytes":1024,
        },
    })).unwrap();
    let config_text = r#"{ plugins = { enabled = {}; bindings = { remote = {
        origin = "https://example.com"; methods = ["POST"]; path_prefixes = ["/events"];
        secret_ref = "service-fixture-missing"; limits = {
            timeout_ms = 1000; max_request_bytes = 1024; max_response_bytes = 1024; max_header_bytes = 1024;
        };
    }; }; }; }"#;
    let config = workspace_json(
        http.get(format!("{base}/config/adoption"))
            .bearer_auth(token),
        StatusCode::OK,
    )
    .await;
    let main = yoi_workspace_server::config_source::MAIN_CONFIG_ENTRYPOINT;
    workspace_json(post("/config/adoption/commit").json(&json!({
        "operation_id":"service-host-config", "expected_head":config["history_head"],
        "expected_catalog_digest":config["catalog_digest"], "source": {
            "base_digest":config["state"]["snapshot"]["digest"], "entrypoints":config["state"]["contract"]["entrypoints"],
            "changes":[{"kind":"update", "path":main, "expected_digest":config["state"]["snapshot"]["entries"][main]["content_digest"], "content":config_text}],
        },
    })), StatusCode::OK).await;
    let (db, connection) = pg_config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    db.batch_execute("SET search_path TO yoi_catalog, pg_catalog")
        .await
        .unwrap();
    db.batch_execute("SET statement_timeout = '5s'")
        .await
        .unwrap();
    let service = ServiceOwner {
        http: &http,
        db: &db,
        audience: &url,
        workspace,
        runtime: &runtime,
        installation: &installed.installation,
        binding: &binding,
    };
    let account = owner["user"]["account_id"].as_str().unwrap();
    let member_token = member["access_token"].as_str().unwrap();
    let member_account = member["user"]["account_id"].as_str().unwrap();
    db.execute(
        "INSERT INTO yoi_catalog.workspace_members (workspace_id,account_id,membership_key)
         VALUES ($1,$2,'service-member')",
        &[&workspace, &member_account],
    )
    .await
    .unwrap();
    if changed_only {
        match scenario {
            ServiceScenario::RetentionGap => {
                assert_retention_gap_recovery(&service, account, token).await
            }
            ServiceScenario::PressureThenGap
            | ServiceScenario::PressureAndDenial
            | ServiceScenario::MigratedGap => {
                assert_secondary_gap_recovery(&service, account, token, member_token, scenario)
                    .await
            }
            ServiceScenario::Delivery => unreachable!(),
        }
        server.shutdown().unwrap();
        drop(db);
        driver.abort();
        pg.stop();
        product.finish();
        return;
    }
    let manage = |bearer: &str,
                  lease: &PluginServiceLease,
                  expected: &str,
                  action: Value,
                  operation: &str| {
        http.post(format!("{base}/plugins/service-consumers/recover"))
            .bearer_auth(bearer)
            .json(&json!({
                "consumer_id": lease.consumer_id, "expected_pause": expected, "action": action,
                "operation_key": operation, "reason": "fixture owner disposition",
            }))
    };
    let admin_diagnostics = |bearer: &str, lease: &PluginServiceLease| {
        http.get(format!(
            "{base}/plugins/service-consumers/{}",
            lease.consumer_id
        ))
        .bearer_auth(bearer)
    };
    let worker = service.seed_worker(account, true).await;
    let withheld = service.seed_worker(account, false).await;
    let ticket = workspace_json(
        post("/tickets").json(&json!({
            "title":TITLE,"slug":"service-delivery","body":BODY,"kind":"task","priority":"P2",
            "workflow_state":"open","labels":[],"risk_flags":[],"targets":[],
        })),
        StatusCode::OK,
    )
    .await;
    let ticket_id = ticket["id"].as_str().unwrap();
    let key = ticket["resource_key"].as_str().unwrap();
    let append = |body: &str| {
        post(&format!("/tickets/{key}/events")).json(&json!({"role":"comment", "body":body}))
    };
    let outbox = |after: i64| {
        let db = &db;
        async move {
            let row = db.query_one(
                "SELECT sequence,event_id,domain_event_ref,content_digest FROM yoi_catalog.typed_ticket_service_outbox
                 WHERE workspace_id=$1 AND ticket_id=$2 AND event_type='changed' AND sequence>$3",
                &[&workspace, &ticket_id, &after],
            ).await.unwrap();
            (
                row.get::<_, i64>(0),
                row.get::<_, String>(1),
                row.get::<_, String>(2),
                row.get::<_, String>(3),
            )
        }
    };
    let prepare = |operation| PluginServiceRequest::Prepare {
        plan_id: worker.plan_id.clone(),
        installation_id: service.installation.installation_id.clone(),
        service_name: SERVICE.into(),
        operation,
    };
    for operation in [
        PluginServiceLifecycleOperation::Admit,
        PluginServiceLifecycleOperation::Publish,
    ] {
        assert_eq!(
            ok(service.signed(&worker, prepare(operation))).await,
            PluginServiceResponse::Prepared
        );
    }
    rejected(
        service.signed(&withheld, prepare(PluginServiceLifecycleOperation::Admit)),
        StatusCode::FORBIDDEN,
        PluginHostErrorCode::Denied,
    )
    .await;
    let lifecycle_log = |event_code: &str| PluginServiceRequest::LifecycleLog {
        plan_id: worker.plan_id.clone(),
        installation_id: service.installation.installation_id.clone(),
        service_name: SERVICE.into(),
        entry: PluginLogEntry {
            level: PluginLogLevel::Info,
            event_code: event_code.into(),
            message: "fixture".into(),
            fields: vec![],
        },
    };
    assert_eq!(
        ok(service.signed(&worker, lifecycle_log("fixture"))).await,
        PluginServiceResponse::Logged
    );
    rejected(
        service.signed(&worker, lifecycle_log("\n")),
        StatusCode::TOO_MANY_REQUESTS,
        PluginHostErrorCode::QuotaExceeded,
    )
    .await;
    assert_eq!(
        db.query_one(
            "SELECT count(*) FROM yoi_catalog.plugin_service_consumers WHERE workspace_id=$1",
            &[&workspace]
        )
        .await
        .unwrap()
        .get::<_, i64>(0),
        0
    );
    assert!(service.invocations().await.is_empty());
    let diagnostics = |lease: &PluginServiceLease| PluginServiceRequest::Diagnostics {
        consumer_id: lease.consumer_id.clone(),
    };
    let observe =
        |lease: &PluginServiceLease, observation| PluginServiceRequest::ObserveLifecycle {
            lease: lease.clone(),
            observation,
        };
    let lease = service.acquire(&worker).await;
    let before = service.cursor(&lease).await;
    assert!(
        before.0 > 0,
        "Acquire should start at the existing Ticket outbox tail"
    );
    assert_eq!(before.1, None);
    let poll = |lease: &PluginServiceLease| PluginServiceRequest::Poll {
        lease: lease.clone(),
    };
    assert_eq!(
        ok(service.signed(&worker, poll(&lease))).await,
        PluginServiceResponse::Idle
    );
    let comment = "Changed after Acquire";
    let changed = workspace_json(append(comment), StatusCode::OK).await;
    let (sequence, event_id, domain_event_ref, digest) = outbox(before.0).await;
    assert!(
        changed["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|event| { event["event_ref"] == domain_event_ref && event["body"] == comment })
    );
    let PluginServiceResponse::Delivery {
        envelope,
        invocation_id,
        ..
    } = ok(service.signed(&worker, poll(&lease))).await
    else {
        panic!("expected post-Acquire delivery");
    };
    assert_eq!(envelope.event_type, PluginTicketEventType::Changed);
    assert_eq!(envelope.ticket_id, ticket_id);
    assert_eq!(envelope.event_id, event_id);
    assert_eq!(envelope.domain_event_ref, domain_event_ref);
    assert_eq!(envelope.content_digest, digest);
    // A second signed request is not evidence that the first Delivery was lost.
    assert_eq!(
        ok(service.signed(&worker, poll(&lease))).await,
        PluginServiceResponse::Idle
    );
    let invocations = vec![(
        invocation_id.clone(),
        worker.plan_id.clone(),
        PluginConsumer::Consumer {
            consumer_id: lease.consumer_id.clone(),
            event_id: event_id.clone(),
            export_name: SERVICE.into(),
        },
    )];
    assert_eq!(service.invocations().await, invocations);

    let host = |lease: &PluginServiceLease, request| PluginServiceRequest::Host {
        lease: lease.clone(),
        request: Box::new(request),
    };
    let read = |invocation_id: &str| PluginInvocationRequest::ReadTicket {
        invocation_id: invocation_id.into(),
        ticket_id: ticket_id.into(),
    };
    let mutate = |invocation_id: &str, operation_key: &str| PluginInvocationRequest::DataMutate {
        invocation_id: invocation_id.into(),
        ticket_id: ticket_id.into(),
        operation_key: operation_key.into(),
        address: PluginDataAddress {
            collection: PluginDataCollection {
                collection: "notes".into(),
                schema_id: "note".into(),
                schema_version: "1".into(),
            },
            key: "one".into(),
        },
        mutation: PluginDataMutation::Put {
            expected: PluginDataExpectation::NeverWritten,
            value_json: r#""first""#.into(),
        },
    };
    let PluginServiceResponse::Host { response } =
        ok(service.signed(&worker, host(&lease, read(&invocation_id)))).await
    else {
        panic!("expected nested Ticket result");
    };
    assert!(matches!(
        *response,
        PluginInvocationResponse::TicketRead { .. }
    ));
    rejected(
        service.signed_host(&worker, read(&invocation_id).into()),
        StatusCode::FORBIDDEN,
        PluginHostErrorCode::Denied,
    )
    .await;
    rejected(
        service.signed(&withheld, host(&lease, read(&invocation_id))),
        StatusCode::FORBIDDEN,
        PluginHostErrorCode::Denied,
    )
    .await;
    rejected(
        service.signed(&worker, host(&lease, read("mismatched-invocation"))),
        StatusCode::FORBIDDEN,
        PluginHostErrorCode::Denied,
    )
    .await;
    let first = ok(service.signed(&worker, host(&lease, mutate(&invocation_id, "write")))).await;
    assert!(
        matches!(&first, PluginServiceResponse::Host { response } if matches!(**response, PluginInvocationResponse::DataMutated { .. }))
    );
    assert_eq!(
        ok(service.signed(&worker, host(&lease, mutate(&invocation_id, "write")))).await,
        first
    );
    // A saved receipt does not survive loss of the exact current launch selection.
    let set_plan = |plan: Option<&str>| {
        let plan = plan.map(str::to_owned);
        let db = &db;
        let id = worker.id.as_str();
        async move {
            assert_eq!(
                db.execute(
                    "UPDATE yoi_catalog.worker_plugin_launches SET plan_id=$3
                WHERE workspace_id=$1 AND worker_id=$2",
                    &[&workspace, &id, &plan]
                )
                .await
                .unwrap(),
                1
            );
        }
    };
    set_plan(None).await;
    rejected(
        service.signed(&worker, host(&lease, mutate(&invocation_id, "write"))),
        StatusCode::FORBIDDEN,
        PluginHostErrorCode::Denied,
    )
    .await;
    set_plan(Some(&worker.plan_id)).await;
    let complete = |lease: &PluginServiceLease| PluginServiceRequest::Complete {
        lease: lease.clone(),
        event_id: event_id.clone(),
        result: PluginServiceEventResult::Ack,
        failure: None,
    };
    let ack = service.signed(&worker, complete(&lease));
    let same_jti = ack.try_clone().unwrap();
    assert_eq!(ok(ack).await, PluginServiceResponse::Completed);
    let acked = (sequence, Some(event_id.clone()));
    assert_eq!(service.cursor(&lease).await, acked);
    rejected(same_jti, StatusCode::FORBIDDEN, PluginHostErrorCode::Denied).await;
    assert_eq!(
        ok(service.signed(&worker, complete(&lease))).await,
        PluginServiceResponse::Completed
    );
    let release = |lease: &PluginServiceLease| PluginServiceRequest::Release {
        lease: lease.clone(),
    };
    assert_eq!(
        ok(service.signed(&worker, release(&lease))).await,
        PluginServiceResponse::Released
    );
    let successor = service.acquire(&worker).await;
    assert_eq!(successor.consumer_id, lease.consumer_id);
    assert_ne!(successor.lease_token, lease.lease_token);
    // A saved Ack cannot turn the prior lease into a valid replay credential.
    rejected(
        service.signed(&worker, complete(&lease)),
        StatusCode::CONFLICT,
        PluginHostErrorCode::Conflict,
    )
    .await;
    rejected(
        service.signed(&worker, poll(&lease)),
        StatusCode::CONFLICT,
        PluginHostErrorCode::Conflict,
    )
    .await;
    rejected(
        service.signed(&worker, host(&lease, mutate(&invocation_id, "write"))),
        StatusCode::CONFLICT,
        PluginHostErrorCode::Conflict,
    )
    .await;
    assert_eq!(service.cursor(&successor).await, acked);
    assert_eq!(
        ok(service.signed(&worker, poll(&successor))).await,
        PluginServiceResponse::Idle
    );

    // Same event/lease cannot name a second attempt in the existing wire
    // protocol. A confirmed retry permits only a successor lease to redeliver.
    workspace_json(append("Retry with a successor lease"), StatusCode::OK).await;
    let (retry_sequence, retry_id, _, _) = outbox(sequence).await;
    let PluginServiceResponse::Delivery {
        envelope: first_attempt,
        invocation_id: retry_invocation,
        expires_at_ms: retry_expiry,
    } = ok(service.signed(&worker, poll(&successor))).await
    else {
        panic!("expected retry fixture event");
    };
    assert_eq!(first_attempt.attempt, 1);
    let finish = |proof: &PluginServiceLease, result| PluginServiceRequest::Complete {
        lease: proof.clone(),
        event_id: retry_id.clone(),
        result,
        failure: None,
    };
    let retry = PluginServiceEventResult::RetryAfter { delay_ms: 300_000 };
    for _ in 0..2 {
        assert_eq!(
            ok(service.signed(&worker, finish(&successor, retry.clone()))).await,
            PluginServiceResponse::Completed
        );
    }
    rejected(
        service.signed(&worker, finish(&successor, PluginServiceEventResult::Ack)),
        StatusCode::CONFLICT,
        PluginHostErrorCode::Conflict,
    )
    .await;
    assert_eq!(
        ok(service.signed(&worker, poll(&successor))).await,
        PluginServiceResponse::Idle
    );
    // Advance the isolated fixture's due time without sleeping.
    db.execute(
        "UPDATE yoi_catalog.plugin_service_consumers SET next_attempt_ms=0
        WHERE workspace_id=$1 AND consumer_id=$2",
        &[&workspace, &successor.consumer_id],
    )
    .await
    .unwrap();
    rejected(
        service.signed(&worker, poll(&successor)),
        StatusCode::CONFLICT,
        PluginHostErrorCode::Conflict,
    )
    .await;
    // Follow the parked driver's path. The due Poll fences the old lease
    // without waiting for expiry or requiring manual recovery.
    let PluginServiceResponse::Diagnostics {
        diagnostics: parked,
    } = ok(service.signed(&worker, diagnostics(&successor))).await
    else {
        panic!("missing diagnostics");
    };
    assert!(!parked.lease_active);
    assert_eq!(parked.pause_reason, None);
    assert_eq!(parked.current_event_id.as_deref(), Some(retry_id.as_str()));
    assert_eq!(parked.attempt, 1);
    rejected(
        service.signed(&withheld, diagnostics(&successor)),
        StatusCode::FORBIDDEN,
        PluginHostErrorCode::Denied,
    )
    .await;
    let uncertain_completion = PluginServiceLifecycleObservation::CompletionUnconfirmed {
        invocation: PluginServiceInvocationIdentity {
            event_id: retry_id.clone(),
            invocation_id: retry_invocation.clone(),
            attempt: 1,
        },
    };
    assert_eq!(
        ok(service.signed(&worker, observe(&successor, uncertain_completion.clone()))).await,
        PluginServiceResponse::LifecycleObserved
    );
    let PluginServiceResponse::Diagnostics {
        diagnostics: observed,
    } = ok(service.signed(&worker, diagnostics(&successor))).await
    else {
        panic!("missing diagnostics");
    };
    assert!(
        matches!(observed.last_lifecycle, Some(PluginServiceLifecycleDiagnostic::Known { observations })
        if observations.len() == 1 && observations[0].invocation.as_ref() == uncertain_completion.invocation())
    );
    assert_eq!(observed.last_outcome, parked.last_outcome);
    let mut fake = successor.clone();
    fake.lease_token.push_str("-not-issued");
    rejected(
        service.signed(
            &worker,
            observe(&fake, PluginServiceLifecycleObservation::ReleaseUnconfirmed),
        ),
        StatusCode::CONFLICT,
        PluginHostErrorCode::Conflict,
    )
    .await;
    let retry_lease = service.acquire(&worker).await;
    assert_eq!(
        ok(service.signed(&worker, release(&successor))).await,
        PluginServiceResponse::Released
    );
    rejected(
        service.signed(&worker, observe(&successor, uncertain_completion.clone())),
        StatusCode::CONFLICT,
        PluginHostErrorCode::Conflict,
    )
    .await;
    rejected(
        service.signed(&worker, observe(&retry_lease, uncertain_completion)),
        StatusCode::CONFLICT,
        PluginHostErrorCode::Conflict,
    )
    .await;
    let PluginServiceResponse::Delivery {
        envelope: second_attempt,
        invocation_id: again,
        expires_at_ms: expiry,
    } = ok(service.signed(&worker, poll(&retry_lease))).await
    else {
        panic!("expected an authorized second attempt");
    };
    assert_eq!(
        (
            second_attempt.event_id,
            second_attempt.attempt,
            again.clone(),
            expiry
        ),
        (retry_id.clone(), 2, retry_invocation.clone(), retry_expiry)
    );
    rejected(
        service.signed(&worker, finish(&successor, retry)),
        StatusCode::CONFLICT,
        PluginHostErrorCode::Conflict,
    )
    .await;
    rejected(
        service.signed(&worker, host(&successor, read(&again))),
        StatusCode::CONFLICT,
        PluginHostErrorCode::Conflict,
    )
    .await;
    let open = PluginInvocationRequest::Open {
        invocation_id: again.clone(),
        slot: "api".into(),
    };
    assert!(
        matches!(ok(service.signed(&worker, host(&retry_lease, open))).await,
        PluginServiceResponse::Host { response } if *response == PluginInvocationResponse::Opened)
    );
    let send = || PluginInvocationRequest::Send {
        invocation_id: again.clone(),
        slot: "api".into(),
        request: PluginHttpRequest {
            method: PluginHttpMethod::Post,
            path: "/events".into(),
            query: vec![],
            headers: vec![],
            body: vec![],
            timeout_ms: 500,
            effect_key: "fixture-pending".into(),
        },
    };
    rejected(
        service.signed(&worker, host(&successor, send())),
        StatusCode::CONFLICT,
        PluginHostErrorCode::Conflict,
    )
    .await;
    rejected(
        service.signed(&worker, host(&retry_lease, send())),
        StatusCode::FORBIDDEN,
        PluginHostErrorCode::Denied,
    )
    .await;
    assert!(
        db.query_one(
            "SELECT native_admission AND state='pending' FROM yoi_catalog.plugin_effect_receipts
        WHERE workspace_id=$1 AND invocation_id=$2 AND effect_key='fixture-pending'",
            &[&workspace, &again]
        )
        .await
        .unwrap()
        .get::<_, bool>(0)
    );
    let replay = rejection(
        service.signed(&worker, host(&retry_lease, send())),
        StatusCode::CONFLICT,
        PluginHostErrorCode::Indeterminate,
        &[],
    )
    .await;
    assert_eq!(replay.effect, PluginEffectObservation::Indeterminate);
    let collision = rejection(
        service.signed(
            &worker,
            host(&retry_lease, mutate(&again, "fixture-pending")),
        ),
        StatusCode::CONFLICT,
        PluginHostErrorCode::Conflict,
        &[],
    )
    .await;
    assert_eq!(collision.effect, PluginEffectObservation::Indeterminate);
    // An unsettled effect cannot be converted into an Ack or a fresh invocation.
    assert_eq!(
        ok(service.signed(&worker, finish(&retry_lease, PluginServiceEventResult::Ack))).await,
        PluginServiceResponse::Completed
    );
    assert_eq!(service.cursor(&retry_lease).await, acked);
    let paused: String = db.query_one("SELECT pause_reason FROM yoi_catalog.plugin_service_consumers WHERE workspace_id=$1 AND consumer_id=$2",
        &[&workspace,&retry_lease.consumer_id]).await.unwrap().get(0);
    assert_eq!(paused, "indeterminate");
    assert_eq!(service.invocations().await.len(), 2);

    // Drive both consumers from the same real outbox event. The first has
    // durable RetryAfter receipts; the second never sends the original Complete.
    let exhausted = service.seed_worker(account, true).await;
    let uncertain = service.seed_worker(account, true).await;
    let mut exhausted_lease = service.acquire(&exhausted).await;
    let initial_uncertain = service.acquire(&uncertain).await;
    workspace_json(append("Native retry and uncertain stop"), StatusCode::OK).await;
    let (recovery_sequence, recovery_id, _, _) = outbox(retry_sequence).await;
    let finish_recovery =
        |lease: &PluginServiceLease, event: &str, result| PluginServiceRequest::Complete {
            lease: lease.clone(),
            event_id: event.into(),
            result,
            failure: None,
        };
    let mut exhausted_invocation = String::new();
    for ordinal in 1..=5 {
        let PluginServiceResponse::Delivery {
            envelope,
            invocation_id,
            ..
        } = ok(service.signed(&exhausted, poll(&exhausted_lease))).await
        else {
            panic!("expected attempt {ordinal}");
        };
        assert_eq!(envelope.attempt, ordinal);
        assert_eq!(envelope.event_id, recovery_id);
        if ordinal == 1 {
            exhausted_invocation.clone_from(&invocation_id);
        }
        assert_eq!(invocation_id, exhausted_invocation);
        assert_eq!(
            ok(service.signed(
                &exhausted,
                finish_recovery(
                    &exhausted_lease,
                    &recovery_id,
                    PluginServiceEventResult::RetryAfter { delay_ms: 0 }
                )
            ))
            .await,
            PluginServiceResponse::Completed
        );
        assert_eq!(
            ok(service.signed(&exhausted, release(&exhausted_lease))).await,
            PluginServiceResponse::Released
        );
        if ordinal < 5 {
            exhausted_lease = service.acquire(&exhausted).await;
        }
    }
    let resume = || {
        manage(
            token,
            &exhausted_lease,
            "attempts_exhausted",
            json!({"kind":"resume"}),
            "resume-native",
        )
    };
    // Observe a pending receipt under the same invocation, then settle it in
    // the fixture. Recovery must not write any audit row while it is pending.
    db.execute(r#"INSERT INTO yoi_catalog.plugin_effect_receipts
        (workspace_id,invocation_id,effect_key,fingerprint,admitted_at_ms,state,native_admission,error_json)
        VALUES ($1,$2,'pending-at-resume','sha256:'||repeat('a',64),0,'pending',true,
          '{"code":"indeterminate","effect":"indeterminate","diagnostic_id":"fixture"}')"#,
        &[&workspace,&exhausted_invocation]).await.unwrap();
    assert_eq!(
        resume().send().await.unwrap().status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        db.query_one(
            "SELECT count(*) FROM yoi_catalog.plugin_service_recovery_audit WHERE workspace_id=$1",
            &[&workspace]
        )
        .await
        .unwrap()
        .get::<_, i64>(0),
        0
    );
    db.execute(
        "UPDATE yoi_catalog.plugin_effect_receipts SET state='completed',error_json=NULL,
        response_status=200,response_headers='[]',response_body=''::bytea
        WHERE workspace_id=$1 AND invocation_id=$2 AND effect_key='pending-at-resume'",
        &[&workspace, &exhausted_invocation],
    )
    .await
    .unwrap();
    let resumed = workspace_json(resume(), StatusCode::OK).await;
    assert!(resumed["pause_reason"].is_null());
    assert_eq!(resumed["current_event_id"], recovery_id);
    let after_resume = service.acquire(&exhausted).await;
    // Exact audit replay must not reset the now live successor's lifetime.
    workspace_json(resume(), StatusCode::OK).await;
    let PluginServiceResponse::Delivery {
        envelope,
        invocation_id,
        ..
    } = ok(service.signed(&exhausted, poll(&after_resume))).await
    else {
        panic!("expected same event after recovery");
    };
    assert_eq!(
        (envelope.event_id, envelope.attempt, invocation_id),
        (recovery_id.clone(), 6, exhausted_invocation.clone())
    );
    rejected(
        service.signed(
            &exhausted,
            finish_recovery(
                &exhausted_lease,
                &recovery_id,
                PluginServiceEventResult::Ack,
            ),
        ),
        StatusCode::CONFLICT,
        PluginHostErrorCode::Conflict,
    )
    .await;
    assert_eq!(
        ok(service.signed(
            &exhausted,
            finish_recovery(&after_resume, &recovery_id, PluginServiceEventResult::Ack)
        ))
        .await,
        PluginServiceResponse::Completed
    );
    assert_eq!(
        service.cursor(&after_resume).await,
        (recovery_sequence, Some(recovery_id.clone()))
    );
    let attempts = db.query("SELECT attempt,invocation_id,completion_fingerprint IS NOT NULL,disposition
        FROM yoi_catalog.plugin_service_delivery_attempts WHERE workspace_id=$1 AND consumer_id=$2 ORDER BY attempt",
        &[&workspace,&exhausted_lease.consumer_id]).await.unwrap();
    assert_eq!(attempts.len(), 6);
    for (i, row) in attempts.iter().enumerate() {
        assert_eq!(row.get::<_, i32>(0), i as i32 + 1);
        assert_eq!(row.get::<_, String>(1), exhausted_invocation);
        assert!(row.get::<_, bool>(2));
        assert_eq!(
            row.get::<_, String>(3),
            if i < 5 { "retry_after" } else { "ack" }
        );
    }

    let PluginServiceResponse::Delivery {
        envelope,
        invocation_id,
        ..
    } = ok(service.signed(&uncertain, poll(&initial_uncertain))).await
    else {
        panic!("expected initial unconfirmed attempt");
    };
    assert_eq!(envelope.event_id, recovery_id);
    let uncertain_invocation = invocation_id;
    assert_eq!(
        ok(service.signed(&uncertain, release(&initial_uncertain))).await,
        PluginServiceResponse::Released
    );
    let parked = workspace_json(admin_diagnostics(token, &initial_uncertain), StatusCode::OK).await;
    assert!(parked["pause_reason"].is_null());
    assert_eq!(parked["lease_active"], false);
    assert_eq!(parked["current_event_id"], recovery_id);
    let control_lease = service.acquire(&uncertain).await;
    for result in [
        PluginServiceEventResult::Ack,
        PluginServiceEventResult::RetryAfter { delay_ms: 0 },
    ] {
        rejected(
            service.signed(
                &uncertain,
                finish_recovery(&control_lease, &recovery_id, result),
            ),
            StatusCode::CONFLICT,
            PluginHostErrorCode::Conflict,
        )
        .await;
    }
    let stop = || {
        finish_recovery(
            &control_lease,
            &recovery_id,
            PluginServiceEventResult::Indeterminate,
        )
    };
    for _ in 0..2 {
        assert_eq!(
            ok(service.signed(&uncertain, stop())).await,
            PluginServiceResponse::Completed
        );
    }
    rejected(
        service.signed(
            &uncertain,
            host(&control_lease, read(&uncertain_invocation)),
        ),
        StatusCode::FORBIDDEN,
        PluginHostErrorCode::Denied,
    )
    .await;
    assert_eq!(
        ok(service.signed(&uncertain, release(&control_lease))).await,
        PluginServiceResponse::Released
    );
    let stopped_lease = service.acquire(&uncertain).await;
    rejected(
        service.signed(&uncertain, poll(&stopped_lease)),
        StatusCode::CONFLICT,
        PluginHostErrorCode::Conflict,
    )
    .await;
    let stopped = workspace_json(admin_diagnostics(token, &stopped_lease), StatusCode::OK).await;
    assert_eq!(stopped["pause_reason"], "indeterminate");
    assert_eq!(stopped["current_event_id"], recovery_id);
    assert_eq!(stopped["attempt"], 1);
    assert_eq!(service.cursor(&stopped_lease).await, (retry_sequence, None));
    let row = db.query_one("SELECT invocation_id,lease_digest=sha256(convert_to($3,'UTF8')),
        completion_lease_digest=sha256(convert_to($4,'UTF8')),completion_fingerprint IS NOT NULL, disposition = 'indeterminate'
        FROM yoi_catalog.plugin_service_delivery_attempts WHERE workspace_id=$1 AND consumer_id=$2",
        &[&workspace, &stopped_lease.consumer_id, &initial_uncertain.lease_token, &control_lease.lease_token]).await.unwrap();
    assert_eq!(row.get::<_, String>(0), uncertain_invocation);
    assert!((1..=4).all(|column| row.get::<_, bool>(column)));
    let retained = service.invocations().await;
    assert_eq!(retained.len(), 4);
    let missing = service.seed_worker(account, true).await;
    let missing_lease = service.acquire(&missing).await;
    let archived = service.seed_worker(account, true).await;
    let archived_lease = service.acquire(&archived).await;
    let withheld_lease = service.acquire(&withheld).await;
    let private_comment = "Private post after both leases exist";
    workspace_json(append(private_comment), StatusCode::OK).await;
    let (hidden_sequence, hidden_id, hidden_ref, hidden_digest) = outbox(recovery_sequence).await;
    let secrets = [
        ticket_id,
        &hidden_id,
        &hidden_ref,
        &hidden_digest,
        TITLE,
        BODY,
        private_comment,
    ];
    rejected_without_disclosure(
        service.signed(&withheld, poll(&withheld_lease)),
        StatusCode::CONFLICT,
        PluginHostErrorCode::Conflict,
        &secrets,
    )
    .await;
    assert_eq!(service.invocations().await, retained);

    // A retained current event plus opaque invocation ID is not proof of a
    // native delivery. The import may have retained that evidence without a
    // reconcilable invocation, and Poll must not synthesize a replacement.
    let historical = r#"{ "version": 300, "opaque": "archive" }"#;
    let archived_invocation = "retained-invocation-without-native-delivery";
    db.execute(
        "UPDATE yoi_catalog.plugin_service_consumers SET current_event_id=$3,current_sequence=$4,
        invocation_id=$5,attempt=2,last_outcome_json=$6 WHERE workspace_id=$1 AND consumer_id=$2",
        &[
            &workspace,
            &archived_lease.consumer_id,
            &hidden_id,
            &hidden_sequence,
            &archived_invocation,
            &historical,
        ],
    )
    .await
    .unwrap();
    rejected(
        service.signed(&archived, host(&archived_lease, read(archived_invocation))),
        StatusCode::FORBIDDEN,
        PluginHostErrorCode::Denied,
    )
    .await;
    let blocked = PluginServiceRequest::Complete {
        lease: archived_lease.clone(),
        event_id: hidden_id.clone(),
        result: PluginServiceEventResult::Ack,
        failure: None,
    };
    rejected(
        service.signed(&archived, blocked),
        StatusCode::CONFLICT,
        PluginHostErrorCode::Conflict,
    )
    .await;
    rejected_without_disclosure(
        service.signed(&archived, poll(&archived_lease)),
        StatusCode::CONFLICT,
        PluginHostErrorCode::Conflict,
        &secrets,
    )
    .await;
    let saved = db
        .query_one(
            "SELECT invocation_id,current_event_id,attempt,last_outcome_json,pause_reason
        FROM yoi_catalog.plugin_service_consumers WHERE workspace_id=$1 AND consumer_id=$2",
            &[&workspace, &archived_lease.consumer_id],
        )
        .await
        .unwrap();
    assert_eq!(saved.get::<_, String>(0), archived_invocation);
    assert_eq!(saved.get::<_, String>(1), hidden_id);
    assert_eq!(saved.get::<_, i32>(2), 2);
    assert_eq!(saved.get::<_, String>(3), historical);
    assert_eq!(saved.get::<_, String>(4), "indeterminate");
    assert_eq!(service.invocations().await, retained);

    // Withdraw the Ticket table only in this private fixture to fail the
    // storage read without changing grants or the retained delivery head.
    db.batch_execute("ALTER TABLE typed_tickets RENAME TO fixture_unavailable_tickets")
        .await
        .unwrap();
    rejected_without_disclosure(
        service.signed(&missing, poll(&missing_lease)),
        StatusCode::SERVICE_UNAVAILABLE,
        PluginHostErrorCode::Unavailable,
        &secrets,
    )
    .await;
    db.batch_execute("ALTER TABLE fixture_unavailable_tickets RENAME TO typed_tickets")
        .await
        .unwrap();
    let after_failure =
        workspace_json(admin_diagnostics(token, &missing_lease), StatusCode::OK).await;
    assert!(after_failure["pause_reason"].is_null());
    assert!(after_failure["current_event_id"].is_null());
    assert_eq!(
        service.cursor(&missing_lease).await,
        (recovery_sequence, None)
    );
    assert_eq!(service.invocations().await, retained);

    // Leave the actual committed changed event in the outbox but remove its
    // Ticket from this disposable catalog. No product delete route is needed.
    assert_eq!(
        db.execute(
            "DELETE FROM yoi_catalog.typed_tickets WHERE workspace_id=$1 AND ticket_id=$2",
            &[&workspace, &ticket_id]
        )
        .await
        .unwrap(),
        1
    );
    assert_eq!(outbox(recovery_sequence).await.1, hidden_id);
    rejected_without_disclosure(
        service.signed(&missing, poll(&missing_lease)),
        StatusCode::CONFLICT,
        PluginHostErrorCode::Conflict,
        &secrets,
    )
    .await;
    assert_eq!(service.invocations().await, retained);
    let PluginServiceResponse::Diagnostics {
        diagnostics: opaque,
    } = ok(service.signed(&missing, diagnostics(&missing_lease))).await
    else {
        panic!("expected Worker diagnostics");
    };
    assert_eq!(
        opaque.pause_reason,
        Some(server_api::PluginServicePauseReason::Authorization)
    );
    assert_eq!(opaque.current_event_id, None);
    let hidden_for_member = workspace_json(
        admin_diagnostics(member_token, &missing_lease),
        StatusCode::OK,
    )
    .await;
    assert!(hidden_for_member["current_event_id"].is_null());
    let blocked = workspace_json(admin_diagnostics(token, &missing_lease), StatusCode::OK).await;
    assert_eq!(blocked["current_event_id"], hidden_id);

    // Stage only the retained metadata (the product has no delete route here).
    // A fresh Worker without ticket.read starts immediately before this event.
    let denied_deleted = service.seed_worker(account, false).await;
    let denied_deleted_lease = service.acquire(&denied_deleted).await;
    let deleted_id = "a70ff26c70f24e0fae8c58ca64c38b29";
    let deleted_sequence: i64 = db.query_one("INSERT INTO yoi_catalog.typed_ticket_service_outbox
        (event_id,workspace_id,ticket_id,event_type,occurred_at,domain_event_ref,content_digest,correlation_id,causation_id)
        VALUES ($1,$2,$3,'deleted',$4,$5,$6,'fixture-delete','fixture-delete') RETURNING sequence",
        &[&deleted_id,&workspace,&ticket_id,&chrono::Utc::now().to_rfc3339(), &hidden_ref, &hidden_digest])
        .await.unwrap().get(0);
    let skip = |bearer: &str, id: &str, op: &str| {
        manage(
            bearer,
            &missing_lease,
            "authorization",
            json!({"kind":"skip", "event_id":id}),
            op,
        )
    };
    assert_eq!(
        skip(token, &hidden_id, "skip-live")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        ok(service.signed(&missing, release(&missing_lease))).await,
        PluginServiceResponse::Released
    );
    assert_eq!(
        skip(member_token, &hidden_id, "skip-member")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        skip(token, deleted_id, "skip-later")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        service.cursor(&missing_lease).await,
        (recovery_sequence, None)
    );
    for _ in 0..2 {
        workspace_json(skip(token, &hidden_id, "skip-hidden"), StatusCode::OK).await;
    }
    assert_eq!(
        service.cursor(&missing_lease).await,
        (hidden_sequence, None)
    );
    let audit = db.query("SELECT operation_key,reason,action_json::json->>'event_id'
        FROM yoi_catalog.plugin_service_recovery_audit WHERE workspace_id=$1 ORDER BY operation_key",
        &[&workspace]).await.unwrap();
    assert_eq!(audit.len(), 2);
    assert_eq!(audit[0].get::<_, String>(0), "resume-native");
    assert_eq!(audit[1].get::<_, String>(0), "skip-hidden");
    assert_eq!(audit[1].get::<_, String>(1), "fixture owner disposition");
    assert_eq!(audit[1].get::<_, String>(2), hidden_id);
    assert_eq!(service.invocations().await, retained);
    rejected_without_disclosure(
        service.signed(&denied_deleted, poll(&denied_deleted_lease)),
        StatusCode::CONFLICT,
        PluginHostErrorCode::Conflict,
        &[ticket_id, deleted_id, &hidden_ref, &hidden_digest],
    )
    .await;
    let deleted_lease = service.acquire(&missing).await;
    let PluginServiceResponse::Delivery {
        envelope,
        invocation_id,
        ..
    } = ok(service.signed(&missing, poll(&deleted_lease))).await
    else {
        panic!("expected authorized Deleted metadata");
    };
    assert_eq!(
        (
            envelope.event_type,
            envelope.event_id.as_str(),
            envelope.ticket_id.as_str()
        ),
        (PluginTicketEventType::Deleted, deleted_id, ticket_id)
    );
    for request in [
        PluginInvocationRequest::ResolveTicket {
            invocation_id: invocation_id.clone(),
            ticket_ref: key.into(),
            access: PluginTicketAccess::Read,
        },
        read(&invocation_id),
        mutate(&invocation_id, "no-deleted-data"),
    ] {
        let response = service
            .signed(&missing, host(&deleted_lease, request))
            .send()
            .await
            .unwrap();
        assert!(matches!(
            response.status(),
            StatusCode::FORBIDDEN | StatusCode::NOT_FOUND
        ));
        let body = response.text().await.unwrap();
        for secret in [ticket_id, TITLE, BODY] {
            assert!(!body.contains(secret));
        }
    }
    assert_eq!(
        ok(service.signed(
            &missing,
            finish_recovery(&deleted_lease, deleted_id, PluginServiceEventResult::Ack)
        ))
        .await,
        PluginServiceResponse::Completed
    );
    assert_eq!(
        service.cursor(&deleted_lease).await,
        (deleted_sequence, Some(deleted_id.into()))
    );

    assert_eq!(
        ok(service.signed(&denied_deleted, release(&denied_deleted_lease))).await,
        PluginServiceResponse::Released
    );
    let PluginServiceResponse::Diagnostics {
        diagnostics: denied,
    } = ok(service.signed(&denied_deleted, diagnostics(&denied_deleted_lease))).await
    else {
        panic!("expected a durable pause");
    };
    assert_eq!(
        denied.pause_reason,
        Some(server_api::PluginServicePauseReason::Authorization)
    );
    assert!(!denied.lease_active);
    assert_eq!(denied.current_event_id, None);
    let denied_owner = workspace_json(
        admin_diagnostics(token, &denied_deleted_lease),
        StatusCode::OK,
    )
    .await;
    assert_eq!(denied_owner["current_event_id"], deleted_id);
    workspace_json(
        manage(
            token,
            &denied_deleted_lease,
            "authorization",
            json!({"kind":"skip", "event_id": deleted_id}),
            "skip-denied-deleted",
        ),
        StatusCode::OK,
    )
    .await;
    let denied_audit = db
        .query_one(
            "SELECT action_json::json->>'event_id' FROM plugin_service_recovery_audit
        WHERE workspace_id=$1 AND consumer_id=$2 AND operation_key='skip-denied-deleted'",
            &[&workspace, &denied_deleted_lease.consumer_id],
        )
        .await
        .unwrap();
    assert_eq!(denied_audit.get::<_, String>(0), deleted_id);

    assert_queue_pressure_recovery(&service, account, token, member_token).await;

    server.shutdown().unwrap();
    drop(db);
    driver.abort();
    pg.stop();
    product.finish();
}

/// Use the same signed product path for both a native attempt that hits
/// pressure and a not-yet-delivered head protected by that pressure stop.
async fn assert_queue_pressure_recovery(
    service: &ServiceOwner<'_>,
    account: &str,
    owner: &str,
    member: &str,
) {
    use server_api::PluginServicePauseReason as Pause;
    let db = service.db;
    let w = service.workspace;
    let base = format!("{}/api/w/{w}", service.audience);
    let create_ticket = |title: &str| {
        service
            .http
            .post(format!("{base}/tickets"))
            .bearer_auth(owner)
            .json(&json!({
                "title": title, "body": "pressure fixture", "kind": "task", "priority": "P2",
                "workflow_state": "open", "labels": [], "risk_flags": [], "targets": [],
            }))
    };
    let owner_diagnostics = |bearer: &str, lease: &PluginServiceLease| {
        service
            .http
            .get(format!(
                "{base}/plugins/service-consumers/{}",
                lease.consumer_id
            ))
            .bearer_auth(bearer)
    };
    let recover = |lease: &PluginServiceLease, expected: &str, action: Value, operation: &str| {
        service
            .http
            .post(format!("{base}/plugins/service-consumers/recover"))
            .bearer_auth(owner)
            .json(&json!({
                "consumer_id": lease.consumer_id, "expected_pause": expected, "action": action,
                "operation_key": operation, "reason": "queue pressure fixture",
            }))
    };
    let poll = |lease: &PluginServiceLease| PluginServiceRequest::Poll {
        lease: lease.clone(),
    };
    let release = |lease: &PluginServiceLease| PluginServiceRequest::Release {
        lease: lease.clone(),
    };
    let complete =
        |lease: &PluginServiceLease, event: &str, result| PluginServiceRequest::Complete {
            lease: lease.clone(),
            event_id: event.into(),
            result,
            failure: None,
        };

    let retry_worker = service.seed_worker(account, true).await;
    let initial = service.acquire(&retry_worker).await;
    let live_ticket = workspace_json(create_ticket("Retry fixture Ticket"), StatusCode::OK).await;
    let live_id = live_ticket["id"].as_str().unwrap();
    let PluginServiceResponse::Delivery {
        envelope,
        invocation_id,
        ..
    } = ok(service.signed(&retry_worker, poll(&initial))).await
    else {
        panic!("expected delivery before pressure");
    };
    let event = envelope.event_id;
    assert_eq!(envelope.attempt, 1);
    assert_eq!(
        ok(service.signed(
            &retry_worker,
            complete(&initial, &event, PluginServiceEventResult::Reject)
        ))
        .await,
        PluginServiceResponse::Completed
    );
    assert_eq!(
        ok(service.signed(&retry_worker, release(&initial))).await,
        PluginServiceResponse::Released
    );
    let rejected_diag = workspace_json(owner_diagnostics(owner, &initial), StatusCode::OK).await;
    assert_eq!(rejected_diag["pause_reason"], "rejected");
    workspace_json(
        recover(
            &initial,
            "rejected",
            json!({"kind":"resume"}),
            "pressure-resume-rejected",
        ),
        StatusCode::OK,
    )
    .await;
    let second = service.acquire(&retry_worker).await;
    let PluginServiceResponse::Delivery {
        envelope,
        invocation_id: again,
        ..
    } = ok(service.signed(&retry_worker, poll(&second))).await
    else {
        panic!("expected audited Resume of Reject");
    };
    assert_eq!(
        (envelope.event_id.as_str(), envelope.attempt, again.as_str()),
        (event.as_str(), 2, invocation_id.as_str())
    );
    assert_eq!(
        ok(service.signed(
            &retry_worker,
            complete(
                &second,
                &event,
                PluginServiceEventResult::RetryAfter { delay_ms: 300_000 }
            )
        ))
        .await,
        PluginServiceResponse::Completed
    );

    let full_worker = service.seed_worker(account, true).await;
    let full = service.acquire(&full_worker).await;
    let full_start = service.cursor(&full).await;
    let gone_ticket = workspace_json(create_ticket("Undelivered Ticket"), StatusCode::OK).await;
    let gone_id = gone_ticket["id"].as_str().unwrap();
    let head = db
        .query_one(
            "SELECT sequence,event_id,domain_event_ref,content_digest
        FROM typed_ticket_service_outbox WHERE workspace_id=$1 AND ticket_id=$2",
            &[&w, &gone_id],
        )
        .await
        .unwrap();
    let stopped_sequence: i64 = head.get(0);
    let stopped_id: String = head.get(1);
    let secrets = [
        gone_id,
        stopped_id.as_str(),
        head.get::<_, &str>(2),
        head.get::<_, &str>(3),
    ];
    assert_eq!(
        db.execute(
            "DELETE FROM typed_tickets WHERE workspace_id=$1 AND ticket_id=$2",
            &[&w, &gone_id]
        )
        .await
        .unwrap(),
        1
    );
    // Only the backlog size is staged. The stopped head and first attempt
    // come from real Ticket/Service routes, not fabricated consumer state.
    assert_eq!(db.execute("INSERT INTO typed_ticket_service_outbox
        (workspace_id,event_id,ticket_id,event_type,occurred_at,domain_event_ref,content_digest,correlation_id,causation_id)
        SELECT $1,lpad(to_hex(n),32,'0'),$2,'changed',$3,'pressure:'||n,repeat('b',64),'fixture','fixture'
        FROM generate_series(10000,10254) n ORDER BY n",
        &[&w,&live_id,&chrono::Utc::now().to_rfc3339()]).await.unwrap(),255);
    let after_head = db
        .query(
            "SELECT sequence,event_id FROM typed_ticket_service_outbox
        WHERE workspace_id=$1 AND sequence>$2 ORDER BY sequence LIMIT 2",
            &[&w, &stopped_sequence],
        )
        .await
        .unwrap();
    let next_floor: i64 = after_head[0].get(0);
    let retained_sequence: i64 = after_head[1].get(0);
    let retained_id: String = after_head[1].get(1);

    rejected_without_disclosure(
        service.signed(&full_worker, poll(&full)),
        StatusCode::CONFLICT,
        PluginHostErrorCode::Conflict,
        &secrets,
    )
    .await;
    assert_eq!(
        ok(service.signed(&full_worker, release(&full))).await,
        PluginServiceResponse::Released
    );
    let diag = service.signed(
        &full_worker,
        PluginServiceRequest::Diagnostics {
            consumer_id: full.consumer_id.clone(),
        },
    );
    let PluginServiceResponse::Diagnostics { diagnostics } = ok(diag).await else {
        panic!("expected Worker diagnostics");
    };
    assert_eq!(diagnostics.pause_reason, Some(Pause::QueueFull));
    assert_eq!(diagnostics.queued, 256);
    assert_eq!(diagnostics.current_event_id, None);
    let redacted = workspace_json(owner_diagnostics(member, &full), StatusCode::OK).await;
    assert!(redacted["current_event_id"].is_null());
    let admin = workspace_json(owner_diagnostics(owner, &full), StatusCode::OK).await;
    assert_eq!(admin["current_event_id"], stopped_id);
    assert_eq!(service.cursor(&full).await, full_start);
    let no_gap = recover(
        &full,
        "queue_full",
        json!({"kind":"accept_gap"}),
        "pressure-no-gap",
    );
    assert_eq!(no_gap.send().await.unwrap().status(), StatusCode::CONFLICT);

    rejected(
        service.signed(&retry_worker, poll(&second)),
        StatusCode::CONFLICT,
        PluginHostErrorCode::Conflict,
    )
    .await;
    assert_eq!(
        ok(service.signed(&retry_worker, release(&second))).await,
        PluginServiceResponse::Released
    );
    let pressure = workspace_json(owner_diagnostics(owner, &second), StatusCode::OK).await;
    assert_eq!(pressure["pause_reason"], "queue_full");
    assert_eq!(pressure["current_event_id"], event);
    workspace_json(
        recover(
            &second,
            "queue_full",
            json!({"kind":"resume"}),
            "pressure-resume-retry",
        ),
        StatusCode::OK,
    )
    .await;
    let third = service.acquire(&retry_worker).await;
    let PluginServiceResponse::Delivery {
        envelope,
        invocation_id: again,
        ..
    } = ok(service.signed(&retry_worker, poll(&third))).await
    else {
        panic!("expected drained queue with retained invocation");
    };
    assert_eq!(
        (envelope.event_id.as_str(), envelope.attempt, again.as_str()),
        (event.as_str(), 3, invocation_id.as_str())
    );
    rejected(
        service.signed(
            &retry_worker,
            complete(&second, &event, PluginServiceEventResult::Ack),
        ),
        StatusCode::CONFLICT,
        PluginHostErrorCode::Conflict,
    )
    .await;
    assert_eq!(
        ok(service.signed(
            &retry_worker,
            complete(&third, &event, PluginServiceEventResult::Ack)
        ))
        .await,
        PluginServiceResponse::Completed
    );
    let receipts = db
        .query(
            "SELECT invocation_id,disposition FROM plugin_service_delivery_attempts
        WHERE workspace_id=$1 AND consumer_id=$2 ORDER BY attempt",
            &[&w, &third.consumer_id],
        )
        .await
        .unwrap();
    assert_eq!(
        receipts
            .iter()
            .map(|row| (row.get::<_, &str>(0), row.get::<_, &str>(1)))
            .collect::<Vec<_>>(),
        vec![
            (invocation_id.as_str(), "reject"),
            (invocation_id.as_str(), "retry_after"),
            (invocation_id.as_str(), "ack")
        ]
    );

    db.execute("UPDATE typed_ticket_service_outbox SET occurred_at=(clock_timestamp()-interval '31 days')::text
        WHERE workspace_id=$1 AND sequence <= $2", &[&w,&next_floor]).await.unwrap();
    let pruner = service.seed_worker(account, true).await;
    let prune_lease = service.acquire(&pruner).await;
    assert_eq!(
        ok(service.signed(&pruner, poll(&prune_lease))).await,
        PluginServiceResponse::Idle
    );
    let floor: i64 = db
        .query_one("SELECT plugin_service_floor($1)", &[&w])
        .await
        .unwrap()
        .get(0);
    assert_eq!(floor, next_floor);
    let after_prune = workspace_json(owner_diagnostics(owner, &full), StatusCode::OK).await;
    assert_eq!(after_prune["current_event_id"], stopped_id);
    let later = recover(
        &full,
        "queue_full",
        json!({"kind":"skip","event_id":retained_id}),
        "pressure-skip-later",
    );
    assert_eq!(later.send().await.unwrap().status(), StatusCode::CONFLICT);
    assert_eq!(service.cursor(&full).await, full_start);
    workspace_json(
        recover(
            &full,
            "queue_full",
            json!({"kind":"skip","event_id":stopped_id}),
            "pressure-skip-original",
        ),
        StatusCode::OK,
    )
    .await;
    assert_eq!(service.cursor(&full).await, (stopped_sequence, None));
    let gap = service.acquire(&full_worker).await;
    rejected(
        service.signed(&full_worker, poll(&gap)),
        StatusCode::CONFLICT,
        PluginHostErrorCode::Conflict,
    )
    .await;
    assert_eq!(
        ok(service.signed(&full_worker, release(&gap))).await,
        PluginServiceResponse::Released
    );
    let gap_diag = workspace_json(owner_diagnostics(owner, &gap), StatusCode::OK).await;
    assert_eq!(gap_diag["pause_reason"], "retention_gap");
    workspace_json(
        recover(
            &gap,
            "retention_gap",
            json!({"kind":"accept_gap"}),
            "pressure-accept-gap",
        ),
        StatusCode::OK,
    )
    .await;
    assert_eq!(service.cursor(&gap).await, (next_floor, None));
    let recovered = service.acquire(&full_worker).await;
    let PluginServiceResponse::Delivery { envelope, .. } =
        ok(service.signed(&full_worker, poll(&recovered))).await
    else {
        panic!("expected first retained event");
    };
    assert_eq!(envelope.event_id, retained_id);
    assert_eq!(service.cursor(&gap).await, (next_floor, None));
    assert!(retained_sequence > next_floor);
    let audit = db
        .query(
            "SELECT operation_key,action_json::json->>'event_id' FROM plugin_service_recovery_audit
        WHERE workspace_id=$1 AND consumer_id=$2 ORDER BY operation_key",
            &[&w, &full.consumer_id],
        )
        .await
        .unwrap();
    assert_eq!(audit.len(), 2);
    assert_eq!(audit[0].get::<_, &str>(0), "pressure-accept-gap");
    assert_eq!(audit[1].get::<_, &str>(0), "pressure-skip-original");
    assert_eq!(audit[1].get::<_, &str>(1), stopped_id);
}

async fn assert_retention_gap_recovery(service: &ServiceOwner<'_>, account: &str, owner: &str) {
    let db = service.db;
    let w = service.workspace;
    let base = format!("{}/api/w/{w}", service.audience);
    let create_ticket = |title| {
        service
            .http
            .post(format!("{base}/tickets"))
            .bearer_auth(owner)
            .json(&json!({
                "title": title, "body": "retention fixture", "kind": "task", "priority": "P2",
                "workflow_state": "open", "labels": [], "risk_flags": [], "targets": [],
            }))
    };
    let recover = |lease: &PluginServiceLease, expected: &str, action: Value, operation: &str| {
        service
            .http
            .post(format!("{base}/plugins/service-consumers/recover"))
            .bearer_auth(owner)
            .json(&json!({
                "consumer_id": lease.consumer_id, "expected_pause": expected, "action": action,
                "operation_key": operation, "reason": "retention fixture owner disposition",
            }))
    };
    let poll = |lease: &PluginServiceLease| PluginServiceRequest::Poll {
        lease: lease.clone(),
    };
    let release = |lease: &PluginServiceLease| PluginServiceRequest::Release {
        lease: lease.clone(),
    };
    let complete =
        |lease: &PluginServiceLease, event: &str, result| PluginServiceRequest::Complete {
            lease: lease.clone(),
            event_id: event.into(),
            result,
            failure: None,
        };
    let pg_json = |row: tokio_postgres::Row| serde_json::from_str::<Value>(row.get(0)).unwrap();
    let head_state = async |lease: &PluginServiceLease| {
        pg_json(db.query_one("SELECT jsonb_build_array(current_sequence,current_event_id,invocation_id,
                   attempt,retry_base,next_attempt_ms,last_ack_event_id,last_outcome_json,drain_through)::text
               FROM plugin_service_consumers WHERE workspace_id=$1 AND consumer_id=$2",
            &[&w,&lease.consumer_id]).await.unwrap())
    };

    let mut consumers = Vec::new();
    for mode in ["retry", "unfinished", "pending", "archive"] {
        let worker = service.seed_worker(account, true).await;
        let lease = service.acquire(&worker).await;
        assert_eq!(service.cursor(&lease).await, (0, None));
        consumers.push((mode, worker, lease));
    }
    // The product does not expose Ticket Delete in this fixture. Seed only
    // its outbox envelope; actual Changed events and native attempts use HTTP.
    let floor: i64 = db.query_one("INSERT INTO typed_ticket_service_outbox
        (event_id,workspace_id,ticket_id,event_type,occurred_at,domain_event_ref,content_digest,correlation_id,causation_id)
        VALUES (repeat('a',32),$1,'fixture-deleted-ticket','deleted',$2,'fixture:delete',repeat('b',64),'fixture','fixture')
        RETURNING sequence", &[&w,&chrono::Utc::now().to_rfc3339()]).await.unwrap().get(0);
    workspace_json(create_ticket("Retained invocation"), StatusCode::OK).await;
    workspace_json(create_ticket("Different retained event"), StatusCode::OK).await;
    let retained = db
        .query(
            "SELECT sequence,event_id FROM typed_ticket_service_outbox
         WHERE workspace_id=$1 AND sequence>$2 ORDER BY sequence",
            &[&w, &floor],
        )
        .await
        .unwrap();
    let sequence: i64 = retained[0].get(0);
    let event: &str = retained[0].get(1);
    let later: &str = retained[1].get(1);
    assert_eq!((floor, sequence), (1, 2));

    for (mode, worker, lease) in &mut consumers {
        if *mode == "archive" {
            // Project the delivery fields retained by the SQLite importer. An
            // opaque archived invocation is never evidence of a native attempt.
            assert_eq!(
                db.execute(
                    "UPDATE plugin_service_consumers SET current_sequence=$3,current_event_id=$4,
                invocation_id='archived-invocation',attempt=3,next_attempt_ms=123
                WHERE workspace_id=$1 AND consumer_id=$2",
                    &[&w, &lease.consumer_id, &sequence, &event]
                )
                .await
                .unwrap(),
                1
            );
            continue;
        }
        let PluginServiceResponse::Delivery {
            envelope,
            invocation_id,
            ..
        } = ok(service.signed(worker, poll(lease))).await
        else {
            panic!("expected first retained delivery ({mode})");
        };
        assert_eq!((envelope.event_id.as_str(), envelope.attempt), (event, 1));
        if *mode == "unfinished" {
            continue;
        }
        if *mode == "retry" {
            // Establish a nonzero retry base as well as a retry deadline.
            assert_eq!(
                ok(service.signed(
                    worker,
                    complete(lease, event, PluginServiceEventResult::Reject)
                ))
                .await,
                PluginServiceResponse::Completed
            );
            assert_eq!(
                ok(service.signed(worker, release(lease))).await,
                PluginServiceResponse::Released
            );
            workspace_json(
                recover(
                    lease,
                    "rejected",
                    json!({"kind":"resume"}),
                    "gap-resume-rejected",
                ),
                StatusCode::OK,
            )
            .await;
            *lease = service.acquire(worker).await;
            let PluginServiceResponse::Delivery {
                envelope,
                invocation_id: resumed,
                ..
            } = ok(service.signed(worker, poll(lease))).await
            else {
                panic!("expected resumed delivery");
            };
            assert_eq!(
                (envelope.event_id.as_str(), envelope.attempt, resumed),
                (event, 2, invocation_id.clone())
            );
        }
        assert_eq!(
            ok(service.signed(
                worker,
                complete(
                    lease,
                    event,
                    PluginServiceEventResult::RetryAfter { delay_ms: 300_000 }
                )
            ))
            .await,
            PluginServiceResponse::Completed
        );
        if *mode == "pending" {
            // A committed RetryAfter cannot be used to infer this effect ended.
            db.execute(r#"INSERT INTO plugin_effect_receipts
                (workspace_id,invocation_id,effect_key,fingerprint,admitted_at_ms,state,native_admission,error_json)
                VALUES ($1,$2,'gap-pending','sha256:'||repeat('a',64),0,'pending',true,
                    '{"code":"indeterminate","effect":"indeterminate","diagnostic_id":"fixture"}')"#,
                &[&w,&invocation_id]).await.unwrap();
            db.execute(
                "UPDATE plugin_service_consumers SET next_attempt_ms=0
                WHERE workspace_id=$1 AND consumer_id=$2",
                &[&w, &lease.consumer_id],
            )
            .await
            .unwrap();
        }
    }
    db.execute("UPDATE typed_ticket_service_outbox SET occurred_at=(clock_timestamp()-interval '31 days')::text
        WHERE workspace_id=$1 AND sequence=$2", &[&w,&floor]).await.unwrap();
    let invocations = service.invocations().await;
    for (mode, worker, lease) in &consumers {
        let before = head_state(lease).await;
        rejected(
            service.signed(worker, poll(lease)),
            StatusCode::CONFLICT,
            PluginHostErrorCode::Conflict,
        )
        .await;
        assert_eq!(
            ok(service.signed(worker, release(lease))).await,
            PluginServiceResponse::Released
        );
        let gap_key = format!("gap-accept-{mode}");
        let gap = || {
            recover(
                lease,
                "retention_gap",
                json!({"kind":"accept_gap"}),
                &gap_key,
            )
        };
        let diag = workspace_json(gap(), StatusCode::OK).await;
        assert!(diag["pause_reason"].is_null());
        assert_eq!(
            diag["current_event_id"], event,
            "AcceptGap erased the retained head ({mode})"
        );
        assert_eq!(service.cursor(lease).await, (floor, None));
        assert_eq!(head_state(lease).await, before);
        let successor = service.acquire(worker).await;
        // Exact replay precedes lease CAS and adds no audit or state change.
        workspace_json(gap(), StatusCode::OK).await;
        assert_eq!(head_state(lease).await, before);
        let dispositions = pg_json(db.query_one("SELECT COALESCE(jsonb_agg(disposition ORDER BY attempt),'[]'::jsonb)::text
                FROM plugin_service_delivery_attempts WHERE workspace_id=$1 AND consumer_id=$2 AND event_id=$3",
                &[&w,&lease.consumer_id,&event]).await.unwrap());
        if *mode == "retry" {
            assert_eq!(dispositions, json!(["reject", "retry_after"]));
            assert_eq!(
                ok(service.signed(worker, poll(&successor))).await,
                PluginServiceResponse::Idle
            );
            assert_eq!(head_state(lease).await, before);
            // Advance only the test deadline, not cursor, budget or receipt.
            db.execute(
                "UPDATE plugin_service_consumers SET next_attempt_ms=0
                WHERE workspace_id=$1 AND consumer_id=$2",
                &[&w, &lease.consumer_id],
            )
            .await
            .unwrap();
            let PluginServiceResponse::Delivery {
                envelope,
                invocation_id,
                ..
            } = ok(service.signed(worker, poll(&successor))).await
            else {
                panic!("expected next native attempt");
            };
            assert_eq!((envelope.event_id.as_str(), envelope.attempt), (event, 3));
            assert_eq!(before[2], invocation_id);
            assert_eq!(
                ok(service.signed(
                    worker,
                    complete(&successor, event, PluginServiceEventResult::Ack)
                ))
                .await,
                PluginServiceResponse::Completed
            );
            assert_eq!(service.cursor(lease).await, (sequence, Some(event.into())));
        } else {
            assert_eq!(
                dispositions,
                match *mode {
                    "unfinished" => json!([null]),
                    "pending" => json!(["retry_after"]),
                    "archive" => json!([]),
                    _ => unreachable!(),
                }
            );
            rejected(
                service.signed(worker, poll(&successor)),
                StatusCode::CONFLICT,
                PluginHostErrorCode::Conflict,
            )
            .await;
            assert_eq!(
                ok(service.signed(worker, release(&successor))).await,
                PluginServiceResponse::Released
            );
            let diag = workspace_json(
                service
                    .http
                    .get(format!(
                        "{base}/plugins/service-consumers/{}",
                        lease.consumer_id
                    ))
                    .bearer_auth(owner),
                StatusCode::OK,
            )
            .await;
            assert_eq!(diag["pause_reason"], "indeterminate");
            assert_eq!(diag["current_event_id"], event);
            assert_eq!(head_state(lease).await, before);
            for action in [
                json!({"kind":"resume"}),
                json!({"kind":"accept_gap"}),
                json!({"kind":"skip","event_id":later}),
            ] {
                assert_eq!(
                    recover(lease, "indeterminate", action, "gap-unsafe-recovery")
                        .send()
                        .await
                        .unwrap()
                        .status(),
                    StatusCode::CONFLICT
                );
            }
            assert_eq!(service.cursor(lease).await, (floor, None));
            let skipped = workspace_json(
                recover(
                    lease,
                    "indeterminate",
                    json!({"kind":"skip","event_id":event}),
                    &format!("gap-skip-{mode}"),
                ),
                StatusCode::OK,
            )
            .await;
            assert!(skipped["current_event_id"].is_null());
            assert_eq!(service.cursor(lease).await, (sequence, None));
        }
        let history = pg_json(db.query_one("SELECT COALESCE(jsonb_agg(disposition ORDER BY attempt),'[]'::jsonb)::text
                FROM plugin_service_delivery_attempts WHERE workspace_id=$1 AND consumer_id=$2 AND event_id=$3",
                &[&w,&lease.consumer_id,&event]).await.unwrap());
        if *mode == "retry" {
            assert_eq!(history, json!(["reject", "retry_after", "ack"]));
        } else {
            assert_eq!(history, dispositions);
        }
        let audit = pg_json(
            db.query_one(
                "SELECT jsonb_agg(action_json::jsonb ORDER BY operation_key)::text
            FROM plugin_service_recovery_audit WHERE workspace_id=$1 AND consumer_id=$2",
                &[&w, &lease.consumer_id],
            )
            .await
            .unwrap(),
        );
        assert_eq!(
            audit,
            if *mode == "retry" {
                json!([{"kind":"accept_gap"},{"kind":"resume"}])
            } else {
                json!([{"kind":"accept_gap"},{"kind":"skip","event_id":event}])
            }
        );
    }
    assert_eq!(service.invocations().await, invocations);
}

async fn assert_secondary_gap_recovery(
    service: &ServiceOwner<'_>,
    account: &str,
    owner: &str,
    member: &str,
    scenario: ServiceScenario,
) {
    let db = service.db;
    let w = service.workspace;
    let base = format!("{}/api/w/{w}", service.audience);
    let create_ticket = |title| {
        service
            .http
            .post(format!("{base}/tickets"))
            .bearer_auth(owner)
            .json(&json!({
                "title": title, "body": "retention fixture", "kind": "task", "priority": "P2",
                "workflow_state": "open", "labels": [], "risk_flags": [], "targets": [],
            }))
    };
    let recover = |lease: &PluginServiceLease, expected: &str, action: Value, operation: &str| {
        service
            .http
            .post(format!("{base}/plugins/service-consumers/recover"))
            .bearer_auth(owner)
            .json(&json!({
                "consumer_id": lease.consumer_id, "expected_pause": expected, "action": action,
                "operation_key": operation, "reason": "retention fixture owner disposition",
            }))
    };
    let owner_diag = |lease: &PluginServiceLease, bearer: &str| {
        service
            .http
            .get(format!(
                "{base}/plugins/service-consumers/{}",
                lease.consumer_id
            ))
            .bearer_auth(bearer)
    };
    let poll = |lease: &PluginServiceLease| PluginServiceRequest::Poll {
        lease: lease.clone(),
    };
    let release = |lease: &PluginServiceLease| PluginServiceRequest::Release {
        lease: lease.clone(),
    };
    let complete =
        |lease: &PluginServiceLease, event: &str, result| PluginServiceRequest::Complete {
            lease: lease.clone(),
            event_id: event.into(),
            result,
            failure: None,
        };
    let head_state = async |lease: &PluginServiceLease| {
        db.query_one("SELECT jsonb_build_array(current_sequence,current_event_id,invocation_id,
            attempt,retry_base,next_attempt_ms,drain_through,blocked_sequence,blocked_event_id)::text
            FROM plugin_service_consumers WHERE workspace_id=$1 AND consumer_id=$2",
            &[&w,&lease.consumer_id]).await.unwrap().get::<_, String>(0)
    };
    let history = async |lease: &PluginServiceLease| {
        db.query(
            "SELECT attempt,invocation_id,disposition FROM plugin_service_delivery_attempts
            WHERE workspace_id=$1 AND consumer_id=$2 ORDER BY attempt",
            &[&w, &lease.consumer_id],
        )
        .await
        .unwrap()
        .into_iter()
        .map(|r| {
            (
                r.get::<_, i32>(0),
                r.get::<_, String>(1),
                r.get::<_, String>(2),
            )
        })
        .collect::<Vec<_>>()
    };

    let worker = service.seed_worker(account, true).await;
    let lease = service.acquire(&worker).await;
    assert_eq!(service.cursor(&lease).await, (0, None));
    let floor: i64 = db.query_one("INSERT INTO typed_ticket_service_outbox
        (event_id,workspace_id,ticket_id,event_type,occurred_at,domain_event_ref,content_digest,correlation_id,causation_id)
        VALUES (repeat('a',32),$1,'fixture-deleted-ticket','deleted',$2,'fixture:delete',repeat('b',64),'fixture','fixture') RETURNING sequence",
        &[&w,&chrono::Utc::now().to_rfc3339()]).await.unwrap().get(0);
    workspace_json(create_ticket("Retained head"), StatusCode::OK).await;
    workspace_json(create_ticket("Later head"), StatusCode::OK).await;
    let events = db
        .query(
            "SELECT sequence,event_id,ticket_id FROM typed_ticket_service_outbox
        WHERE workspace_id=$1 AND sequence>$2 ORDER BY sequence",
            &[&w, &floor],
        )
        .await
        .unwrap();
    let sequence: i64 = events[0].get(0);
    let event: &str = events[0].get(1);
    let ticket: &str = events[0].get(2);
    let later: &str = events[1].get(1);
    assert_eq!((floor, sequence), (1, 2));

    let pressure_invocation = if matches!(
        scenario,
        ServiceScenario::PressureThenGap | ServiceScenario::PressureAndDenial
    ) {
        let PluginServiceResponse::Delivery {
            envelope,
            invocation_id,
            ..
        } = ok(service.signed(&worker, poll(&lease))).await
        else {
            panic!("expected delivered head");
        };
        assert_eq!((envelope.event_id.as_str(), envelope.attempt), (event, 1));
        assert_eq!(
            ok(service.signed(
                &worker,
                complete(
                    &lease,
                    event,
                    PluginServiceEventResult::RetryAfter { delay_ms: 0 }
                )
            ))
            .await,
            PluginServiceResponse::Completed
        );
        // Staged depth only; head, attempt and stops use production HTTP.
        assert_eq!(db.execute("INSERT INTO typed_ticket_service_outbox
            (workspace_id,event_id,ticket_id,event_type,occurred_at,domain_event_ref,content_digest,correlation_id,causation_id)
            SELECT $1,lpad(to_hex(n),32,'0'),$2,'changed',$3,'pressure:'||n,repeat('b',64),'fixture','fixture'
            FROM generate_series(10000,10253) n ORDER BY n",
            &[&w,&ticket,&chrono::Utc::now().to_rfc3339()]).await.unwrap(),254);
        if matches!(scenario, ServiceScenario::PressureAndDenial) {
            // Keep Service admission intact while removing the separate Ticket
            // grant in this isolated fixture. All Poll/Resume calls are real.
            let saved: String = db
                .query_one(
                    "SELECT grant_json FROM core_worker_execution_grants
                WHERE workspace_id=$1 AND worker_id=$2",
                    &[&w, &worker.id],
                )
                .await
                .unwrap()
                .get(0);
            let mut narrowed: CoreWorkerExecutionGrant = serde_json::from_str(&saved).unwrap();
            assert_eq!(narrowed.assignment.grants.len(), 2);
            narrowed.assignment.grants.truncate(1);
            narrowed.validate().unwrap();
            let set_grant = async |grant: &str| {
                assert_eq!(
                    db.execute(
                        "UPDATE core_worker_execution_grants SET grant_json=$3
                    WHERE workspace_id=$1 AND worker_id=$2",
                        &[&w, &worker.id, &grant]
                    )
                    .await
                    .unwrap(),
                    1
                );
            };
            set_grant(&serde_json::to_string(&narrowed).unwrap()).await;
            let retained = service.invocations().await;
            let original_attempts = vec![(1, invocation_id.clone(), "retry_after".into())];
            let mut current = lease;
            for operation in ["resume-denied", "resume-restored"] {
                rejected_without_disclosure(
                    service.signed(&worker, poll(&current)),
                    StatusCode::CONFLICT,
                    PluginHostErrorCode::Conflict,
                    &[event, ticket, invocation_id.as_str()],
                )
                .await;
                assert_eq!(
                    ok(service.signed(&worker, release(&current))).await,
                    PluginServiceResponse::Released
                );
                let stopped = workspace_json(owner_diag(&current, owner), StatusCode::OK).await;
                assert_eq!(stopped["pause_reason"], "authorization");
                assert_eq!(stopped["current_event_id"], event);
                assert_eq!(stopped["queued"], 256);
                assert_eq!(service.cursor(&current).await, (0, None));
                assert_eq!(history(&current).await, original_attempts);
                assert_eq!(service.invocations().await, retained);
                assert!(workspace_json(owner_diag(&current,member),StatusCode::OK).await["current_event_id"].is_null());
                if operation == "resume-restored" {
                    set_grant(&saved).await;
                }
                let resumed = workspace_json(
                    recover(
                        &current,
                        "authorization",
                        json!({"kind":"resume"}),
                        operation,
                    ),
                    StatusCode::OK,
                )
                .await;
                assert!(resumed["pause_reason"].is_null());
                assert_eq!(resumed["queued"], 256);
                current = service.acquire(&worker).await;
            }
            let PluginServiceResponse::Delivery {
                envelope,
                invocation_id: retried,
                ..
            } = ok(service.signed(&worker, poll(&current))).await
            else {
                panic!("expected authorized retry after explicit Resume");
            };
            assert_eq!(
                (envelope.event_id.as_str(), envelope.attempt, retried),
                (event, 2, invocation_id.clone())
            );
            assert_eq!(
                ok(service.signed(
                    &worker,
                    complete(&current, event, PluginServiceEventResult::Ack)
                ))
                .await,
                PluginServiceResponse::Completed
            );
            assert_eq!(
                service.cursor(&current).await,
                (sequence, Some(event.into()))
            );
            assert_eq!(
                history(&current).await,
                vec![
                    (1, invocation_id.clone(), "retry_after".into()),
                    (2, invocation_id, "ack".into())
                ]
            );
            let keys = db.query("SELECT operation_key,action_json::json->>'kind' FROM plugin_service_recovery_audit
                WHERE workspace_id=$1 AND consumer_id=$2 ORDER BY operation_key", &[&w,&current.consumer_id]).await.unwrap();
            assert_eq!(
                keys.iter()
                    .map(|r| (r.get::<_, &str>(0), r.get::<_, &str>(1)))
                    .collect::<Vec<_>>(),
                vec![("resume-denied", "resume"), ("resume-restored", "resume")]
            );
            return;
        }
        rejected_without_disclosure(
            service.signed(&worker, poll(&lease)),
            StatusCode::CONFLICT,
            PluginHostErrorCode::Conflict,
            &[event, ticket],
        )
        .await;
        assert_eq!(
            ok(service.signed(&worker, release(&lease))).await,
            PluginServiceResponse::Released
        );
        let stopped = workspace_json(owner_diag(&lease, owner), StatusCode::OK).await;
        assert_eq!(stopped["pause_reason"], "queue_full");
        assert_eq!(stopped["current_event_id"], event);
        Some(invocation_id)
    } else {
        None
    };
    let pruner = service.seed_worker(account, true).await;
    let pruner_lease = service.acquire(&pruner).await;
    db.execute("UPDATE typed_ticket_service_outbox SET occurred_at=(clock_timestamp()-interval '31 days')::text
        WHERE workspace_id=$1 AND sequence=$2", &[&w,&floor]).await.unwrap();
    assert_eq!(
        ok(service.signed(&pruner, poll(&pruner_lease))).await,
        PluginServiceResponse::Idle
    );
    assert_eq!(
        db.query_one("SELECT plugin_service_floor($1)", &[&w])
            .await
            .unwrap()
            .get::<_, i64>(0),
        floor
    );

    if let Some(invocation_id) = pressure_invocation {
        let before = head_state(&lease).await;
        let resume = || {
            recover(
                &lease,
                "queue_full",
                json!({"kind":"resume"}),
                "pressure-resume",
            )
        };
        assert_eq!(
            resume().send().await.unwrap().status(),
            StatusCode::CONFLICT
        );
        let gap = workspace_json(
            recover(
                &lease,
                "queue_full",
                json!({"kind":"accept_gap"}),
                "pressure-gap",
            ),
            StatusCode::OK,
        )
        .await;
        assert_eq!(gap["pause_reason"], "queue_full");
        assert_eq!(gap["current_event_id"], event);
        assert_eq!(service.cursor(&lease).await, (floor, None));
        assert_eq!(head_state(&lease).await, before);
        assert_eq!(
            history(&lease).await,
            vec![(1, invocation_id.clone(), "retry_after".into())]
        );
        // The same explicit Resume is now admissible; AcceptGap did not resume it.
        assert!(workspace_json(resume(), StatusCode::OK).await["pause_reason"].is_null());
        let successor = service.acquire(&worker).await;
        let PluginServiceResponse::Delivery {
            envelope,
            invocation_id: retried,
            ..
        } = ok(service.signed(&worker, poll(&successor))).await
        else {
            panic!("expected separate Resume");
        };
        assert_eq!(
            (envelope.event_id.as_str(), envelope.attempt, retried),
            (event, 2, invocation_id.clone())
        );
        assert_eq!(
            ok(service.signed(
                &worker,
                complete(&successor, event, PluginServiceEventResult::Ack)
            ))
            .await,
            PluginServiceResponse::Completed
        );
        assert_eq!(service.cursor(&lease).await, (sequence, Some(event.into())));
        assert_eq!(
            history(&lease).await,
            vec![
                (1, invocation_id.clone(), "retry_after".into()),
                (2, invocation_id, "ack".into())
            ]
        );
    } else {
        // Project pre-v24 AcceptGap followed by import: no current or native
        // attempt, but the ledger still owns this consumer/event identity.
        let consumer = PluginConsumer::Consumer {
            consumer_id: lease.consumer_id.clone(),
            event_id: event.into(),
            export_name: SERVICE.into(),
        };
        let key = serde_json::to_string(&["consumer", lease.consumer_id.as_str(), event]).unwrap();
        let runtime = &service.runtime.identity_id;
        let execution = serde_json::to_string(&HostExecutionIdentity {
            runtime_id: runtime.clone(),
            worker_id: worker.id.clone(),
            principal_id: format!("worker:{runtime}/{}", worker.id),
            delegation_id: None,
        })
        .unwrap();
        assert_eq!(db.execute("INSERT INTO plugin_invocations(workspace_id,invocation_id,plan_id,plan_fingerprint,
            installation_id,runtime_id,worker_id,execution_json,consumer_key,consumer_json,created_at_ms,expires_at_ms)
            SELECT workspace_id,gen_random_uuid()::text,plan_id,p.fingerprint,c.installation_id,c.runtime_id,c.worker_id,$3,$4,$5,
              plugin_service_now_ms()-60000,plugin_service_now_ms()+2500000000
            FROM plugin_service_consumers c JOIN plugin_execution_plans p USING(workspace_id,plan_id)
            WHERE workspace_id=$1 AND consumer_id=$2",
            &[&w,&lease.consumer_id,&execution,&key,&serde_json::to_string(&consumer).unwrap()]).await.unwrap(),1);
        db.execute("UPDATE plugin_service_consumers SET cursor=$3 WHERE workspace_id=$1 AND consumer_id=$2", &[&w,&lease.consumer_id,&floor]).await.unwrap();
        let archived = service.invocations().await;
        assert_eq!(archived.len(), 1);
        rejected_without_disclosure(
            service.signed(&worker, poll(&lease)),
            StatusCode::CONFLICT,
            PluginHostErrorCode::Conflict,
            &[event, ticket, archived[0].0.as_str()],
        )
        .await;
        let PluginServiceResponse::Diagnostics { diagnostics } = ok(service.signed(
            &worker,
            PluginServiceRequest::Diagnostics {
                consumer_id: lease.consumer_id.clone(),
            },
        ))
        .await
        else {
            panic!("expected worker diagnostics");
        };
        assert!(diagnostics.current_event_id.is_none());
        assert_eq!(
            ok(service.signed(&worker, release(&lease))).await,
            PluginServiceResponse::Released
        );
        let stopped = workspace_json(owner_diag(&lease, owner), StatusCode::OK).await;
        assert_eq!(stopped["pause_reason"], "indeterminate");
        assert_eq!(stopped["current_event_id"], event);
        assert!(
            workspace_json(owner_diag(&lease, member), StatusCode::OK).await["current_event_id"]
                .is_null()
        );
        for action in [
            json!({"kind":"resume"}),
            json!({"kind":"accept_gap"}),
            json!({"kind":"skip","event_id":later}),
        ] {
            assert_eq!(
                recover(&lease, "indeterminate", action, "invalid-disposition")
                    .send()
                    .await
                    .unwrap()
                    .status(),
                StatusCode::CONFLICT
            );
        }
        assert_eq!(service.cursor(&lease).await, (floor, None));
        assert!(history(&lease).await.is_empty());
        assert_eq!(service.invocations().await, archived);
        workspace_json(
            recover(
                &lease,
                "indeterminate",
                json!({"kind":"skip","event_id":event}),
                "archive-skip",
            ),
            StatusCode::OK,
        )
        .await;
        assert_eq!(service.cursor(&lease).await, (sequence, None));
        assert!(history(&lease).await.is_empty());
        let successor = service.acquire(&worker).await;
        let PluginServiceResponse::Delivery {
            envelope,
            invocation_id,
            ..
        } = ok(service.signed(&worker, poll(&successor))).await
        else {
            panic!("expected following event");
        };
        assert_eq!((envelope.event_id.as_str(), envelope.attempt), (later, 1));
        assert_ne!(invocation_id, archived[0].0);
        assert_eq!(
            ok(service.signed(
                &worker,
                complete(&successor, later, PluginServiceEventResult::Ack)
            ))
            .await,
            PluginServiceResponse::Completed
        );
        assert!(service.invocations().await.contains(&archived[0]));
    }
    let audit: String = db
        .query_one(
            "SELECT jsonb_agg(action_json::jsonb ORDER BY operation_key)::text
        FROM plugin_service_recovery_audit WHERE workspace_id=$1 AND consumer_id=$2",
            &[&w, &lease.consumer_id],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(
        serde_json::from_str::<Value>(&audit).unwrap(),
        if matches!(scenario, ServiceScenario::PressureThenGap) {
            json!([{"kind":"accept_gap"},{"kind":"resume"}])
        } else {
            json!([{"kind":"skip","event_id":event}])
        }
    );
}
