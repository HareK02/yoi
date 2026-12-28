//! External phase of the private normal-product Worker scenario. The Server,
//! PostgreSQL, and Runtime create/restore/release are real; the provider peer and the
//! Worker-signed HTTP test caller stand in for a desktop and an agent tool.

use super::*;
use futures::{SinkExt, StreamExt};
use server_api::{
    ExternalWorkdirGrantCreateRequest, ExternalWorkdirGrantResponse, ExternalWorkdirPermissions,
};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use tokio::{net::TcpStream, time::timeout};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async,
    tungstenite::{Message, client::IntoClientRequest},
};
use workdir::{
    BoundedReadLimits, EntryKind, StatRequest, StatResult, Workdir, WorkdirPath,
    WorkdirSessionCapabilities,
    external::{
        EXTERNAL_WORKDIR_SESSION_KEY_HEADER, ExternalProviderInstanceId, ExternalWorkdirGrantId,
        ExternalWorkdirOperationOutcome, ExternalWorkdirProtocolVersion,
        ExternalWorkdirProviderFrame, ExternalWorkdirProviderMessage as ProviderMessage,
        ExternalWorkdirProviderRegistration, ExternalWorkdirRevokeReason,
        ExternalWorkdirServerFrame, ExternalWorkdirServerMessage as ServerMessage,
    },
    http::{WorkdirSessionOperation as Operation, WorkdirSessionOperationResult as Outcome},
};

#[derive(Default)]
pub(super) struct ReleaseProbe {
    withhold_receipt: AtomicBool,
    applies: AtomicUsize,
    restore_requests: AtomicUsize,
}

impl ReleaseProbe {
    pub(super) fn intercept(&self, request: &axum::extract::Request) -> Option<StatusCode> {
        let path = request.uri().path();
        if request.method() == axum::http::Method::POST && path.starts_with("/v1/workers/") {
            if path.ends_with("/restore") || path.ends_with("/restore/coordinate") {
                self.restore_requests.fetch_add(1, SeqCst);
            } else if path.ends_with("/workdir-attachments/operations") {
                self.applies.fetch_add(1, SeqCst);
            } else if path.ends_with("/workdir-attachments/operations/observe")
                && self.withhold_receipt.load(SeqCst)
            {
                return Some(StatusCode::SERVICE_UNAVAILABLE);
            }
        }
        None
    }
}

pub(super) struct Scenario<'a> {
    pub db: &'a tokio_postgres::Client,
    pub http: &'a Client,
    pub backend: &'a str,
    pub workspace: &'a str,
    pub token: &'a str,
    pub runtime: &'a IsolatedWorkerRuntime,
    pub probe: &'a ReleaseProbe,
    pub serve: &'a dyn Fn() -> ProductCliProcess,
    pub server: ProductCliProcess,
}

pub(super) async fn scenario(fixture: Scenario<'_>) -> ProductCliProcess {
    let Scenario {
        db,
        http,
        backend,
        workspace,
        token,
        runtime,
        probe,
        serve,
        server,
    } = fixture;
    let base = format!("/api/w/{workspace}");
    let grants = format!("{backend}{base}/external-workdir-grants");
    let key = "d".repeat(64);
    let pending: ExternalWorkdirGrantResponse = serde_json::from_value(
        workspace_json(
            http.post(&grants)
                .bearer_auth(token)
                .header(EXTERNAL_WORKDIR_SESSION_KEY_HEADER, &key)
                .json(&ExternalWorkdirGrantCreateRequest {
                    provider_instance_id: "pg-worker-provider".into(),
                    display_name: "Private Worker provider".into(),
                    ttl_seconds: Some(300),
                    permissions: ExternalWorkdirPermissions::READ,
                }),
            StatusCode::CREATED,
        )
        .await,
    )
    .unwrap();
    assert_eq!(pending.status, "pending");
    let endpoint = format!("{grants}/{}", pending.grant_id);
    let get = async || {
        serde_json::from_value::<ExternalWorkdirGrantResponse>(
            workspace_json(http.get(&endpoint).bearer_auth(token), StatusCode::OK).await,
        )
        .unwrap()
    };
    // The ordinary Workspace inventory must project this grant (with its
    // permission ceiling and occupancy), not only the grant endpoint itself.
    let workspace_directory = |id: &str| {
        let base = base.clone();
        let backend = backend;
        let http = http;
        let token = token;
        let id = id.to_owned();
        async move {
            let listed = workspace_json(
                http.get(format!("{backend}{base}/working-directories"))
                    .bearer_auth(token),
                StatusCode::OK,
            )
            .await;
            listed["items"]
                .as_array()
                .unwrap()
                .iter()
                .find(|item| item["working_directory_id"] == id)
                .cloned()
        }
    };
    let mut provider =
        Provider::connect(&endpoint, token, &key, &pending, pending.generation).await;
    assert_eq!(get().await.status, "online");
    let listed = workspace_directory(&pending.working_directory_id)
        .await
        .expect("online External grant must appear in the Workspace inventory");
    assert_eq!(listed["source"]["kind"], "external_grant");
    assert_eq!(listed["source"]["grant_id"], pending.grant_id);
    assert_eq!(
        listed["source"]["grant_permissions"],
        json!({"read": true, "write": false, "command": false})
    );
    assert!(listed["occupied_by"].is_null(), "{listed}");
    // The Workspace detail resolves the same grant without a Runtime.
    let detail = workspace_json(
        http.get(format!(
            "{backend}{base}/working-directories/{}",
            pending.working_directory_id
        ))
        .bearer_auth(token),
        StatusCode::OK,
    )
    .await;
    assert!(detail["runtime_id"].is_null(), "{detail}");
    assert_eq!(
        detail["item"]["working_directory_id"],
        pending.working_directory_id
    );
    assert_eq!(detail["item"]["source"]["kind"], "external_grant");

    let mut payload = account_create_payload("product-external-worker");
    payload["workdir_attachments"] = json!([
        {"alias":"external", "working_directory_id":pending.working_directory_id}
    ]);
    payload["authorization"]["assignment"]["grants"] = json!([
        {"kind":"namespace","value":{"namespace":"filesystem","keys":["filesystem.read"]}},
        {"kind":"namespace","value":{"namespace":"workdir","keys":["workdir.attachment.list"]}},
    ]);
    let created = workspace_json(
        http.post(format!("{backend}{base}/workers"))
            .bearer_auth(token)
            .json(&payload),
        StatusCode::OK,
    )
    .await;
    let worker = created["worker_id"].as_str().unwrap();
    assert_eq!(created["workspace_id"], workspace);
    assert_eq!(created["runtime_id"], RUNTIME_ID);
    let actual = runtime
        .runtime
        .list_workers()
        .unwrap()
        .into_iter()
        .find(|actual| actual.worker_id.to_string() == worker)
        .expect("account create must start a real Runtime Worker");
    assert_eq!(actual.workspace_id.as_deref(), Some(workspace));

    let signer = RuntimeRequestSourceSigner::from_identity(&runtime.runtime_key);
    let signed = |method: reqwest::Method, path: &str, body: &[u8]| {
        let proof = signer
            .issue(
                backend,
                workspace,
                Some(worker),
                WORKSPACE_REQUEST_PERMISSION,
                method.as_str(),
                path,
                body,
                chrono::Utc::now().timestamp(),
                60,
            )
            .unwrap();
        http.request(method, format!("{backend}{path}"))
            .header(RUNTIME_REQUEST_SOURCE_PROOF_HEADER, proof)
            .header("content-type", "application/json")
            .body(body.to_vec())
    };
    let attachments = async || {
        workspace_json(
            signed(
                reqwest::Method::GET,
                &format!("{base}/workers/self/workdir-attachments"),
                b"",
            ),
            StatusCode::OK,
        )
        .await["items"]
            .clone()
    };
    let startup_links = attachments().await;
    let [link] = startup_links.as_array().unwrap().as_slice() else {
        panic!("expected one external startup attachment: {startup_links}");
    };
    assert_eq!(link["alias"], "external");
    assert_eq!(link["working_directory_id"], pending.working_directory_id);
    let listed = workspace_directory(&pending.working_directory_id)
        .await
        .expect("linked External grant must stay in the Workspace inventory");
    assert_eq!(listed["occupied_by"]["runtime_id"], RUNTIME_ID);
    assert_eq!(listed["occupied_by"]["worker_id"], worker);
    assert!(listed["occupied_by"]["display_name"].is_string());
    // The Runtime-scoped inventory never mixes External sources in.
    let runtime_listed = workspace_json(
        http.get(format!(
            "{backend}{base}/runtimes/{RUNTIME_ID}/working-directories"
        ))
        .bearer_auth(token),
        StatusCode::OK,
    )
    .await;
    assert!(
        !runtime_listed["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["working_directory_id"] == pending.working_directory_id),
        "External grant leaked into Runtime inventory: {runtime_listed}"
    );
    let connection_id = link["connection_id"].as_str().unwrap();
    assert!(!connection_id.is_empty());
    let path = WorkdirPath::new("external-marker.txt").unwrap();
    let stat = Operation::Stat(StatRequest { path: path.clone() });
    let stat_result = Outcome::Stat(StatResult {
        path,
        kind: EntryKind::File,
        size: 17,
    });
    let body = serde_json::to_vec(&json!({
        "target_workdir":"external", "expected_connection_id":connection_id, "operation":stat,
    }))
    .unwrap();
    let operate = || {
        signed(
            reqwest::Method::POST,
            &format!("{base}/workers/self/workdir-session/operations"),
            &body,
        )
    };
    let check_operation = async |provider: &mut Provider| {
        let (response, ()) = tokio::join!(
            workspace_json(operate(), StatusCode::OK),
            provider.reply(&stat, stat_result.clone()),
        );
        let response: workdir::http::WorkdirSessionOperationResponse =
            serde_json::from_value(response).unwrap();
        assert_eq!(response.result, stat_result);
        assert!(response.audit_failures.is_empty());
    };
    check_operation(&mut provider).await;

    // Leave an online generation in PG. Killing only the owned Server skips
    // the WS disconnect transition; recovery must not free the Workdir claim.
    server.kill_for_test().unwrap();
    drop(provider);
    let saved_status: String = db.query_one(
        "SELECT status FROM yoi_catalog.external_workdir_grants WHERE workspace_id=$1 AND grant_id=$2",
        &[&workspace, &pending.grant_id],
    ).await.unwrap().get(0);
    assert_eq!(saved_status, "online");
    let server = serve();
    assert_eq!(ready(&server, http).await, backend);
    // PostgreSQL may not have noticed the dead socket when startup first
    // tries the provider's ownership lock. Wait only on the owner read.
    let offline = timeout(WAIT, async {
        loop {
            let observed = get().await;
            assert_eq!(observed.generation, pending.generation);
            match observed.status.as_str() {
                "offline" => break observed,
                "online" => tokio::time::sleep(Duration::from_millis(20)).await,
                status => panic!("unexpected state while recovering provider: {status}"),
            }
        }
    })
    .await
    .expect("startup did not reconcile the orphaned provider");
    assert_eq!(attachments().await, startup_links);
    let next_generation = offline.generation + 1;
    let mut provider = Provider::connect(&endpoint, token, &key, &offline, next_generation).await;
    let online = get().await;
    assert_eq!(online.generation, next_generation);
    assert_eq!(online.status, "online");
    check_operation(&mut provider).await;

    // Stop the actual Worker, then take the Restore fence from the stopped
    // Runtime listing. The account route, not this fixture, prepares Workdirs.
    let runtime_for_stop = runtime.runtime.clone();
    let worker_ref = actual.worker_ref;
    let stopped = timeout(
        WAIT,
        tokio::task::spawn_blocking(move || runtime_for_stop.stop_worker(&worker_ref, None)),
    )
    .await
    .expect("Runtime stop deadline")
    .unwrap()
    .unwrap();
    assert_eq!(stopped.lifecycle, protocol::WorkerLifecycleState::Stopped);
    let stopped = runtime
        .runtime
        .list_workers()
        .unwrap()
        .into_iter()
        .find(|actual| actual.worker_id.to_string() == worker)
        .expect("stopped Worker must remain in the Runtime listing");
    assert_eq!(stopped.lifecycle, protocol::WorkerLifecycleState::Stopped);
    let restore_request = server_api::WorkerRestoreRequest {
        expected_observation_token: stopped
            .restore_observation_token
            .expect("stopped Worker Restore token"),
        request_id: "product-external-worker-restore".into(),
    };
    let restore_url = format!("{backend}{base}/runtimes/{RUNTIME_ID}/workers/{worker}/restore");
    let send_restore = |request: server_api::WorkerRestoreRequest| {
        http.post(&restore_url)
            .bearer_auth(token)
            .json(&request)
            .send()
    };
    let import_intent = async |request: &server_api::WorkerRestoreRequest, settled: bool| {
        db.execute(
            "INSERT INTO yoi_catalog.legacy_worker_restore_intents VALUES
             ($1,$2,$3,'legacy',$4,$5,$6)",
            &[
                &workspace,
                &RUNTIME_ID,
                &worker,
                &request.request_id,
                &request.expected_observation_token,
                &settled,
            ],
        )
        .await
        .unwrap();
    };
    let historical = server_api::WorkerRestoreRequest {
        request_id: "historical-restore".into(),
        ..restore_request.clone()
    };
    import_intent(&historical, true).await;
    let assert_fenced = async |request: server_api::WorkerRestoreRequest| {
        let reply = send_restore(request).await.unwrap();
        assert_eq!(reply.status(), StatusCode::OK);
        let reply: server_api::WorkerRestoreResponse = reply.json().await.unwrap();
        assert_eq!(
            reply.result.state,
            server_api::WorkerRestoreState::ReconciliationRequired
        );
        assert!(reply.result.worker.is_none());
    };
    let before = probe.restore_requests.load(SeqCst);
    assert_fenced(historical.clone()).await;
    assert_eq!(probe.restore_requests.load(SeqCst), before);
    assert_eq!(
        read_restore_owner(runtime, worker, &historical.request_id),
        Value::Null
    );
    let response = send_restore(restore_request.clone()).await;
    // Read the Runtime-owned aggregate even if the HTTP response is lost.
    // Never resubmit the public mutation or replace its request ID/token.
    let owner = read_restore_owner(runtime, worker, &restore_request.request_id);
    assert_eq!(
        owner["receipt"]["state"],
        "accepted",
        "Restore HTTP status: {:?}",
        response.as_ref().ok().map(|r| r.status())
    );
    assert_eq!(owner["receipt"]["worker"]["worker_id"], worker);
    assert!(
        owner["operation_id"]
            .as_str()
            .is_some_and(|id| !id.is_empty())
    );
    assert!(
        owner["request"]["expected_observation_token"].as_str()
            == Some(restore_request.expected_observation_token.as_str()),
        "saved Restore used a different observation token"
    );
    assert_eq!(
        owner["request"]["preparation"]["workdir_attachments"],
        json!([{
            "alias": "external", "working_directory_id": pending.working_directory_id,
            "capabilities": link["capabilities"],
        }])
    );
    let response = response.expect("Restore HTTP response (Runtime receipt was retained)");
    assert_eq!(response.status(), StatusCode::OK);
    let restored: server_api::WorkerRestoreResponse = response.json().await.unwrap();
    assert_eq!(
        restored.result.state,
        server_api::WorkerRestoreState::Accepted
    );
    assert_eq!(restored.worker_id, worker);
    assert_eq!(
        restored
            .result
            .worker
            .expect("restored Worker projection")
            .lifecycle,
        Some(protocol::WorkerLifecycleState::Active)
    );
    assert_eq!(attachments().await, startup_links);
    check_operation(&mut provider).await;

    assert!(probe.restore_requests.load(SeqCst) > before);
    // A lost caller response can leave an importer-visible pending intent
    // even though its Controller owner already accepted the exact request.
    import_intent(&restore_request, false).await;
    let before = probe.restore_requests.load(SeqCst);
    assert_fenced(restore_request.clone()).await;
    let alternative = server_api::WorkerRestoreRequest {
        request_id: "alternative-restore".into(),
        ..restore_request.clone()
    };
    assert_fenced(alternative.clone()).await;
    let changed = server_api::WorkerRestoreRequest {
        expected_observation_token: "changed-pinned-token".into(),
        ..restore_request.clone()
    };
    assert_eq!(
        send_restore(changed).await.unwrap().status(),
        StatusCode::CONFLICT
    );
    assert_eq!(probe.restore_requests.load(SeqCst), before);
    assert_eq!(
        read_restore_owner(runtime, worker, &restore_request.request_id),
        owner
    );
    assert_eq!(
        read_restore_owner(runtime, worker, &alternative.request_id),
        Value::Null
    );

    // Allow the real Runtime apply, but hide its observation receipt from the
    // Server. PG may unlink the closed session before dispatch; it must keep
    // the registration and exact historical lifetime while settlement is unknown.
    let prior_applies = probe.applies.load(SeqCst);
    probe.withhold_receipt.store(true, SeqCst);
    let (revoked, ()) = tokio::join!(
        workspace_json(http.delete(&endpoint).bearer_auth(token), StatusCode::OK),
        provider.acknowledge_revoke(),
    );
    drop(provider);
    assert_eq!(revoked["status"], "revoked");
    assert_ne!(revoked["cleanup_state"], "completed");
    assert_eq!(probe.applies.load(SeqCst), prior_applies + 1);
    let cleanup = async |retired: bool| {
        let sql = if retired {
            "SELECT cleanup_document FROM yoi_catalog.external_workdir_cleanup_receipts WHERE workspace_id=$1 AND grant_id=$2"
        } else {
            "SELECT cleanup_error FROM yoi_catalog.external_workdir_grants WHERE workspace_id=$1 AND grant_id=$2"
        };
        let encoded: String = db
            .query_one(sql, &[&workspace, &pending.grant_id])
            .await
            .unwrap()
            .get(0);
        serde_json::from_str::<Value>(&encoded).unwrap()
    };
    let unsettled = cleanup(false).await;
    assert_eq!(unsettled["release_confirmed"], true);
    assert_eq!(unsettled["runtime_dispatched"], true);
    assert_eq!(unsettled["settled"], false);
    assert!(
        unsettled["request"]["operation_id"]
            .as_str()
            .is_some_and(|id| !id.is_empty())
    );
    assert_eq!(
        unsettled["request"]["target"]["connection_id"],
        connection_id
    );
    // The Runtime/list projection can already be empty. Read the durable
    // fence: the revoked grant still reserves this Workdir registration, with
    // the same owner locator and the exact closed link retained as history.
    let pending_release = db.query_one(
        "SELECT g.resource_owner, l.unlinked_at IS NOT NULL,
                NOT EXISTS (SELECT 1 FROM yoi_catalog.worker_workdir_links active
                    WHERE (active.workspace_id,active.workdir_id)=(g.workspace_id,g.workdir_id)
                      AND active.unlinked_at IS NULL)
         FROM yoi_catalog.external_workdir_grants g
         JOIN yoi_catalog.workdir_registry r
           ON (r.workspace_id,r.workdir_id,r.external_grant_id)=(g.workspace_id,g.workdir_id,g.grant_id)
         JOIN yoi_catalog.worker_workdir_links l
           ON (l.workspace_id,l.workdir_id)=(g.workspace_id,g.workdir_id)
         WHERE g.workspace_id=$1 AND g.grant_id=$2 AND g.workdir_id=$3
           AND g.status='revoked' AND g.cleanup_state='pending' AND g.generation=$4
           AND l.runtime_id=$5 AND l.worker_id=$6 AND l.alias='external' AND l.connection_id=$7",
        &[&workspace, &pending.grant_id, &pending.working_directory_id,
          &i64::try_from(next_generation).unwrap(), &RUNTIME_ID, &worker, &connection_id],
    ).await.expect("unsettled release must retain the PG registration and exact link");
    let resource_owner: Value = serde_json::from_str(pending_release.get(0)).unwrap();
    assert_eq!(
        resource_owner,
        json!({
            "state":"attached", "target":{
                "worker":{"runtime_id":RUNTIME_ID,"worker_id":worker},
                "alias":"external", "connection_id":connection_id,
            },
        })
    );
    assert!(
        pending_release.get::<_, bool>(1),
        "the exact link should be closed"
    );
    assert!(
        pending_release.get::<_, bool>(2),
        "no successor link may take the reserved Workdir"
    );

    // Reconcile by restart and GET only: never retry the uncertain DELETE.
    server.shutdown().unwrap();
    probe.withhold_receipt.store(false, SeqCst);
    let server = serve();
    assert_eq!(ready(&server, http).await, backend);
    let retired = get().await;
    assert_eq!(retired.status, "revoked");
    assert_eq!(retired.cleanup_state, "completed");
    assert_eq!(retired.generation, next_generation);
    assert!(
        workspace_directory(&pending.working_directory_id)
            .await
            .is_none(),
        "revoked/retired External grant must leave the Workspace inventory"
    );
    workspace_json(
        http.get(format!(
            "{backend}{base}/working-directories/{}",
            pending.working_directory_id
        ))
        .bearer_auth(token),
        StatusCode::BAD_REQUEST,
    )
    .await;
    let settled = cleanup(true).await;
    assert_eq!(settled["request"], unsettled["request"]);
    assert_eq!(settled["settled"], true);
    assert_eq!(
        probe.applies.load(SeqCst),
        prior_applies + 1,
        "restart must observe, not resend Runtime release"
    );
    assert_eq!(attachments().await, json!([]));
    let status = operate().send().await.unwrap().status();
    assert!(
        status.is_client_error(),
        "expected an attachment rejection, got {status}"
    );
    server
}

// Read only from the private filesystem-backed Runtime used by this scenario.
fn read_restore_owner(runtime: &IsolatedWorkerRuntime, worker: &str, request_id: &str) -> Value {
    use std::io::Read as _;

    const MAX_RECORD_BYTES: u64 = 8 * 1024 * 1024;
    let path = runtime
        .runtime_root
        .path()
        .join("workers")
        .join(worker)
        .join("worker.json");
    let mut bytes = Vec::new();
    fs::File::open(path)
        .expect("open private Runtime Worker aggregate")
        .take(MAX_RECORD_BYTES + 1)
        .read_to_end(&mut bytes)
        .expect("read private Runtime Worker aggregate");
    assert!(bytes.len() as u64 <= MAX_RECORD_BYTES);
    let aggregate: Value = serde_json::from_slice(&bytes).unwrap();
    aggregate["restore_guard"]["owners"][request_id].clone()
}

struct Provider {
    socket: WebSocketStream<MaybeTlsStream<TcpStream>>,
    generation: u64,
}

impl Provider {
    async fn connect(
        endpoint: &str,
        token: &str,
        key: &str,
        grant: &ExternalWorkdirGrantResponse,
        generation: u64,
    ) -> Self {
        let mut request = format!(
            "ws://{}/provider",
            endpoint.strip_prefix("http://").unwrap()
        )
        .into_client_request()
        .unwrap();
        request
            .headers_mut()
            .insert("authorization", format!("Bearer {token}").parse().unwrap());
        request
            .headers_mut()
            .insert(EXTERNAL_WORKDIR_SESSION_KEY_HEADER, key.parse().unwrap());
        let (socket, _) = timeout(WAIT, connect_async(request))
            .await
            .expect("provider upgrade deadline")
            .unwrap();
        let mut provider = Self { socket, generation };
        provider
            .send(ProviderMessage::Register {
                registration: ExternalWorkdirProviderRegistration {
                    provider_instance_id: ExternalProviderInstanceId::new(
                        grant.provider_instance_id.clone(),
                    )
                    .unwrap(),
                    grant_id: ExternalWorkdirGrantId::new(grant.grant_id.clone()).unwrap(),
                    workdir_id: Workdir::new(&grant.working_directory_id).id().clone(),
                    generation,
                    capabilities: WorkdirSessionCapabilities::READ_ONLY,
                    read_limits: BoundedReadLimits::EXTERNAL_DEFAULT,
                },
            })
            .await;
        assert!(
            matches!(provider.receive().await, ServerMessage::Registered { generation: actual, .. } if actual == generation)
        );
        provider
    }

    async fn send(&mut self, message: ProviderMessage) {
        let text = serde_json::to_string(&ExternalWorkdirProviderFrame::current(message)).unwrap();
        timeout(WAIT, self.socket.send(Message::Text(text.into())))
            .await
            .expect("provider send deadline")
            .unwrap();
    }

    async fn receive(&mut self) -> ServerMessage {
        timeout(WAIT, async {
            loop {
                let frame: ExternalWorkdirServerFrame =
                    match self.socket.next().await.unwrap().unwrap() {
                        Message::Text(text) => serde_json::from_str(&text).unwrap(),
                        Message::Ping(_) | Message::Pong(_) => continue,
                        other => panic!("unexpected provider frame: {other:?}"),
                    };
                assert_eq!(frame.version, ExternalWorkdirProtocolVersion::CURRENT);
                match frame.message {
                    ServerMessage::Heartbeat {
                        generation,
                        sequence,
                    } => {
                        assert_eq!(generation, self.generation);
                        self.send(ProviderMessage::Heartbeat {
                            generation,
                            sequence,
                        })
                        .await;
                    }
                    message => return message,
                }
            }
        })
        .await
        .expect("provider receive deadline")
    }

    async fn reply(&mut self, expected: &Operation, result: Outcome) {
        let ServerMessage::Operation {
            generation,
            operation_id,
            operation,
            source_policy,
        } = self.receive().await
        else {
            panic!("expected the signed Workdir operation at the provider");
        };
        assert_eq!(generation, self.generation);
        assert_eq!(operation.as_inner(), expected);
        assert!(source_policy.is_some());
        self.send(ProviderMessage::OperationResult {
            generation,
            operation_id,
            outcome: ExternalWorkdirOperationOutcome::Completed {
                result: result.try_into().unwrap(),
            },
        })
        .await;
    }

    async fn acknowledge_revoke(&mut self) {
        assert_eq!(
            self.receive().await,
            ServerMessage::Revoke {
                generation: self.generation,
                reason: ExternalWorkdirRevokeReason::UserRequested,
            }
        );
        self.send(ProviderMessage::RevokeAcknowledged {
            generation: self.generation,
        })
        .await;
    }
}
