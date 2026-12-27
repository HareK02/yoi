//! Signed Service delivery through the ordinary PostgreSQL product router. No
//! guest execution: Worker launch evidence is staged, while package admission,
//! Ticket writes, proof verification and the delivery ledger are production paths.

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
    PluginTicketEventType, PluginUploadResponse,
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

fn service_package(root: &Path) -> Vec<u8> {
    use manifest::plugin::{
        PluginPackageLimits, PluginSourceKind, pack_plugin_package, read_plugin_directory,
    };
    let dir = root.join("service-package");
    fs::create_dir(&dir).unwrap();
    fs::write(
        dir.join("plugin.toml"),
        include_str!("../../../../crates/plugin-runtime/tests/service-guest/plugin.toml"),
    )
    .unwrap();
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
                .body(service_package(product.fixture.root())),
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
    let retained = service.invocations().await;
    assert_eq!(retained.len(), 2);
    let missing = service.seed_worker(account, true).await;
    let missing_lease = service.acquire(&missing).await;
    let archived = service.seed_worker(account, true).await;
    let archived_lease = service.acquire(&archived).await;
    let withheld_lease = service.acquire(&withheld).await;
    let private_comment = "Private post after both leases exist";
    workspace_json(append(private_comment), StatusCode::OK).await;
    let (hidden_sequence, hidden_id, hidden_ref, hidden_digest) = outbox(retry_sequence).await;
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
        StatusCode::FORBIDDEN,
        PluginHostErrorCode::Denied,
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
    assert_eq!(outbox(retry_sequence).await.1, hidden_id);
    rejected_without_disclosure(
        service.signed(&missing, poll(&missing_lease)),
        StatusCode::CONFLICT,
        PluginHostErrorCode::Conflict,
        &secrets,
    )
    .await;
    assert_eq!(service.invocations().await, retained);

    server.shutdown().unwrap();
    drop(db);
    driver.abort();
    pg.stop();
    product.finish();
}
