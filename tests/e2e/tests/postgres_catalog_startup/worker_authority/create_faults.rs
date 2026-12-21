//! Faults injected outside the Server, against the real isolated product path.

#[path = "commit_proxy.rs"]
mod commit_proxy;

use super::*;
use commit_proxy::{COMMIT_MARKER, CommitProxy};
use protocol::WorkerLifecycleState;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::oneshot;
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

struct Gate {
    accepted: oneshot::Sender<()>,
    release: oneshot::Receiver<()>,
}

// Only the private fixture Runtime is routable. The gateway preserves normal
// request authorization and observes whether the product sends any lifecycle IO.
struct RuntimeGateway {
    server: MockServer,
    reject_delete: Arc<AtomicBool>,
    gate: Arc<Mutex<Option<Gate>>>,
}

struct PausedCreate {
    accepted: oneshot::Receiver<()>,
    release: oneshot::Sender<()>,
}

impl RuntimeGateway {
    async fn start(f: &WorkerProduct) -> Self {
        let server = MockServer::start().await;
        assert!(server.address().ip().is_loopback());
        assert!(f.runtime_endpoint.ip().is_loopback());
        let upstream = format!("http://{}", f.runtime_endpoint);
        let reject_delete = Arc::new(AtomicBool::new(false));
        let gate = Arc::new(Mutex::new(None::<Gate>));
        let reject = reject_delete.clone();
        let create_gate = gate.clone();
        let http = f.http.clone();
        let executor = tokio::runtime::Handle::current();
        Mock::given(|_: &Request| true)
            .respond_with(move |request: &Request| {
                if request.method.as_str() == "DELETE" && reject.load(Ordering::SeqCst) {
                    return ResponseTemplate::new(503);
                }
                let pause =
                    if request.method.as_str() == "POST" && request.url.path() == "/v1/workers" {
                        create_gate.lock().unwrap().take()
                    } else {
                        None
                    };
                let method =
                    reqwest::Method::from_bytes(request.method.as_str().as_bytes()).unwrap();
                let path = request.url.path();
                let url = match request.url.query() {
                    Some(query) => format!("{upstream}{path}?{query}"),
                    None => format!("{upstream}{path}"),
                };
                let mut forward = http.request(method, url).body(request.body.clone());
                for (name, value) in &request.headers {
                    if !matches!(
                        name.as_str(),
                        "host" | "connection" | "content-length" | "transfer-encoding"
                    ) {
                        forward = forward.header(name.as_str(), value.as_bytes());
                    }
                }
                // Wiremock responders are synchronous. Schedule only this bounded
                // forward on the fixture's multi-thread executor; the HTTP handler
                // on the real Runtime is independent of the wiremock responder.
                let (result, response) = std::sync::mpsc::sync_channel(1);
                executor.spawn(async move {
                    let forwarded = async {
                        let response = forward.send().await.unwrap();
                        let status = response.status();
                        let content_type = response
                            .headers()
                            .get(reqwest::header::CONTENT_TYPE)
                            .map(|value| value.to_str().unwrap().to_owned());
                        let body = response.bytes().await.unwrap();
                        if let Some(pause) = pause {
                            assert!(status.is_success(), "real Runtime create failed: {status}");
                            pause.accepted.send(()).unwrap();
                            pause.release.await.unwrap();
                        }
                        let response = ResponseTemplate::new(status.as_u16());
                        match content_type {
                            Some(content_type) => {
                                response.set_body_raw(body.to_vec(), &content_type)
                            }
                            None => response.set_body_bytes(body.to_vec()),
                        }
                    };
                    let _ = result.send(tokio::time::timeout(WAIT, forwarded).await.unwrap());
                });
                response
                    .recv_timeout(WAIT)
                    .expect("private Runtime gateway did not return a response")
            })
            .mount(&server)
            .await;
        let changed =
            f.db.execute(
                "UPDATE yoi_catalog.workspace_runtime_bindings SET base_url=$3
             WHERE workspace_id=$1 AND runtime_id=$2 AND binding_id='create-generation-1'",
                &[&f.workspace, &RUNTIME_ID, &server.uri()],
            )
            .await
            .unwrap();
        assert_eq!(changed, 1);
        let mut config: toml::Table = fs::read_to_string(&f.config).unwrap().parse().unwrap();
        config.insert(
            "isolated_runtime".into(),
            toml::Value::String(server.address().to_string()),
        );
        fs::write(&f.config, config.to_string()).unwrap();
        Self {
            server,
            reject_delete,
            gate,
        }
    }

    fn reject_delete(&self, reject: bool) {
        self.reject_delete.store(reject, Ordering::SeqCst);
    }

    fn pause_next_create(&self) -> PausedCreate {
        let (accepted, seen) = oneshot::channel();
        let (release, wait) = oneshot::channel();
        assert!(
            self.gate
                .lock()
                .unwrap()
                .replace(Gate {
                    accepted,
                    release: wait
                })
                .is_none()
        );
        PausedCreate {
            accepted: seen,
            release,
        }
    }

    async fn worker_requests(&self) -> Vec<String> {
        self.server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|request| request.url.path().starts_with("/v1/workers"))
            .map(|request| format!("{} {}", request.method, request.url.path()))
            .collect()
    }

    async fn mutations(&self) -> Vec<String> {
        self.server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|request| {
                matches!(request.method.as_str(), "POST" | "PUT" | "PATCH" | "DELETE")
            })
            .map(|request| format!("{} {}", request.method, request.url.path()))
            .collect()
    }
}

impl WorkerProduct {
    fn serve_with_config(&self, config: &Path) -> ProductCliProcess {
        self.product.command(&[
            "serve",
            "--listen",
            self.backend.strip_prefix("http://").unwrap(),
            "--catalog-validation",
            config.to_str().unwrap(),
        ])
    }

    fn create_request(&self, payload: &Value) -> RequestBuilder {
        self.http
            .post(format!("{}/api/w/{}/workers", self.backend, self.workspace))
            .bearer_auth(self.owner["access_token"].as_str().unwrap())
            .json(payload)
    }

    async fn observe_create(&self, operation: &str) -> Value {
        let account = self.owner["user"]["account_id"].as_str().unwrap();
        let operation = format!("human-worker:{account}:{operation}");
        let row = self.db.query_one(
            "SELECT jsonb_build_object('worker_id',s.worker_id,'state',s.state,
               'registered',r.worker_id IS NOT NULL,'public_key',k.resource_id IS NOT NULL,
               'revoked',g.revoked,'generation',s.singleton_generation,
               'singleton_owner',o.worker_id,'owner_generation',o.generation,
               'launch_binding',l.runtime_binding_id,'receipt',l.completion_json,
               'failure',s.startup_failure_json::jsonb)::text
             FROM yoi_catalog.worker_create_reservations s
             JOIN yoi_catalog.core_worker_launch_bindings l ON l.workspace_id=s.workspace_id
               AND l.operation_id=s.allocation_key AND l.runtime_id=s.runtime_id AND l.worker_id=s.worker_id
             JOIN yoi_catalog.core_worker_execution_grants g ON g.workspace_id=s.workspace_id
               AND g.grant_id=l.grant_id AND g.worker_id=s.worker_id AND g.runtime_id=s.runtime_id
             LEFT JOIN yoi_catalog.worker_registry r ON r.workspace_id=s.workspace_id
               AND r.runtime_id=s.runtime_id AND r.worker_id=s.worker_id
             LEFT JOIN yoi_catalog.workspace_resource_keys k ON k.workspace_id=s.workspace_id
               AND k.resource_kind='worker'
               AND k.resource_id=upper(encode(convert_to(s.runtime_id, 'UTF8'), 'hex'))
                   || ':' || upper(encode(convert_to(s.worker_id, 'UTF8'), 'hex'))
             LEFT JOIN yoi_catalog.worker_singleton_owners o ON o.workspace_id=s.workspace_id
               AND o.singleton_key=s.singleton_key
             WHERE s.workspace_id=$1 AND s.runtime_id=$2 AND s.allocation_key=$3",
            &[&self.workspace, &RUNTIME_ID, &operation],
        ).await.unwrap();
        serde_json::from_str::<Value>(row.get(0)).unwrap()
    }

    fn assert_worker_active(&self, expected: &Value) {
        let workers = self.runtime.list_workers().unwrap();
        assert_eq!(workers.len(), 1);
        let detail = self.runtime.worker_detail(&workers[0].worker_ref).unwrap();
        assert_eq!(detail.worker_id.to_string(), expected.as_str().unwrap());
        assert_eq!(detail.lifecycle, WorkerLifecycleState::Active);
    }
}

fn singleton_payload(operation: &str, singleton: &str) -> Value {
    let mut payload = account_create_payload(operation);
    payload["singleton_key"] = json!(singleton);
    payload
}

async fn create_reply(f: &WorkerProduct, payload: &Value) -> (StatusCode, Value) {
    let response = f.create_request(payload).send().await.unwrap();
    let status = response.status();
    let body = response.text().await.unwrap();
    (
        status,
        serde_json::from_str(&body).unwrap_or_else(|_| json!(body)),
    )
}

fn assert_finalize_failure(reply: &(StatusCode, Value), stage: &str, compensation: &str) {
    assert_eq!(reply.0, StatusCode::INTERNAL_SERVER_ERROR, "{}", reply.1);
    assert_eq!(
        reply.1["yoi_failure"]["reason"], "finalize_failed",
        "{}",
        reply.1
    );
    let operation = &reply.1["yoi_startup"]["operation"];
    assert_eq!(operation["acceptance"], "accepted", "{}", reply.1);
    assert_eq!(operation["execution"], "accepted", "{}", reply.1);
    assert_eq!(
        operation["backend_compensation"], compensation,
        "{}",
        reply.1
    );
    assert_eq!(operation["finalize"]["stage"], stage, "{}", reply.1);
    assert_eq!(
        operation["finalize"]["compensation"], compensation,
        "{}",
        reply.1
    );
}

fn assert_failure_saved(row: &Value, problem: &Value) {
    assert_eq!(row["failure"]["version"], 1, "{row}");
    assert_eq!(
        row["failure"]["facts"]["operation"],
        problem["yoi_startup"]["operation"]
    );
    assert_eq!(
        row["failure"]["facts"]["backend_result_persistence"],
        "persisted"
    );
    assert_eq!(
        problem["yoi_startup"]["backend_result_persistence"],
        "persisted"
    );
    let correlation = row["failure"]["facts"]["operation"]["correlation"]
        .as_str()
        .unwrap();
    assert!(!correlation.is_empty() && !correlation.contains(row["worker_id"].as_str().unwrap()));
}

fn assert_catalog_visibility(row: &Value, registered: bool) {
    assert_eq!(row["registered"], registered, "{row}");
    assert_eq!(row["public_key"], registered, "{row}");
    assert_eq!(row["worker_id"], row["singleton_owner"], "{row}");
    assert_eq!(row["generation"], 1, "{row}");
    assert_eq!(row["owner_generation"], 1, "{row}");
    assert!(row["launch_binding"].is_null(), "{row}");
    assert!(row["receipt"].is_null(), "{row}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn product_postgres_worker_create_loses_committed_response_without_compensating() {
    let f = WorkerProduct::start(false).await;
    let gateway = RuntimeGateway::start(&f).await;
    let mut proxy = CommitProxy::start(&f);
    let server = f.serve_with_config(proxy.config());
    assert_eq!(ready(&server, &f.http).await, f.backend);
    // Only finalization inserts a registry row. The deferred trigger emits a
    // marker on that connection at COMMIT, not on any reservation/auth COMMIT.
    f.db.batch_execute(&format!(
        "CREATE FUNCTION yoi_catalog.fixture_mark_create_commit() RETURNS trigger
         LANGUAGE plpgsql AS $$ BEGIN RAISE NOTICE '{COMMIT_MARKER}'; RETURN NEW; END; $$;
         CREATE CONSTRAINT TRIGGER fixture_mark_create_commit AFTER INSERT
         ON yoi_catalog.worker_registry DEFERRABLE INITIALLY DEFERRED
         FOR EACH ROW EXECUTE FUNCTION yoi_catalog.fixture_mark_create_commit();"
    ))
    .await
    .unwrap();
    const OPERATION: &str = "lost-commit-reply";
    let payload = singleton_payload(OPERATION, "commit-fault-singleton");
    let reply = create_reply(&f, &payload).await;
    proxy.assert_dropped().await;
    assert_finalize_failure(&reply, "create_reservation", "unknown");
    // The diagnostic CAS must not overwrite an already committed success.
    assert_eq!(
        reply.1["yoi_startup"]["backend_result_persistence"],
        "conflict"
    );
    let committed = f.observe_create(OPERATION).await;
    assert_eq!(committed["state"], "created");
    assert_catalog_visibility(&committed, true);
    assert!(committed["failure"].is_null(), "{committed}");
    f.assert_worker_active(&committed["worker_id"]);
    assert_eq!(gateway.mutations().await, ["POST /v1/workers"]);

    server.shutdown().unwrap();
    drop(proxy);
    let server = f.serve();
    assert_eq!(ready(&server, &f.http).await, f.backend);
    let replay = workspace_json(f.create_request(&payload), StatusCode::OK).await;
    assert_eq!(replay["worker_id"], committed["worker_id"]);
    assert!(!replay["console_href"].as_str().unwrap().is_empty());
    assert_eq!(f.observe_create(OPERATION).await, committed);
    f.assert_worker_active(&committed["worker_id"]);
    assert_eq!(gateway.mutations().await, ["POST /v1/workers"]);
    server.shutdown().unwrap();
    f.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn product_postgres_worker_create_fences_replaced_binding_in_flight() {
    let f = WorkerProduct::start(false).await;
    let gateway = RuntimeGateway::start(&f).await;
    let server = f.serve();
    assert_eq!(ready(&server, &f.http).await, f.backend);
    const OPERATION: &str = "in-flight-binding-swap";
    let payload = singleton_payload(OPERATION, "binding-fault-singleton");
    let PausedCreate { accepted, release } = gateway.pause_next_create();
    let request = f.create_request(&payload);
    let create = tokio::spawn(async move { request.send().await.unwrap() });
    tokio::time::timeout(WAIT, accepted).await.unwrap().unwrap();
    let reserved = f.observe_create(OPERATION).await;
    assert_eq!(reserved["state"], "reserved");
    assert_catalog_visibility(&reserved, false);
    f.assert_worker_active(&reserved["worker_id"]);
    // The Runtime accepted using generation 1. Commit generation 2 before
    // releasing its acknowledgment, which lets Server enter finalization.
    let swapped = f.db.execute(
        "UPDATE yoi_catalog.workspace_runtime_bindings SET binding_id='create-generation-2',updated_at='2'
         WHERE workspace_id=$1 AND runtime_id=$2 AND binding_id='create-generation-1' AND revoked_at IS NULL",
        &[&f.workspace, &RUNTIME_ID],
    ).await.unwrap();
    assert_eq!(swapped, 1);
    release.send(()).unwrap();
    let response = create.await.unwrap();
    let reply = (response.status(), response.json().await.unwrap());
    assert_finalize_failure(&reply, "create_reservation", "unknown");
    let after = f.observe_create(OPERATION).await;
    assert_eq!(after["worker_id"], reserved["worker_id"]);
    assert_eq!(after["state"], "reserved");
    assert_catalog_visibility(&after, false);
    assert_failure_saved(&after, &reply.1);
    f.assert_worker_active(&after["worker_id"]);
    assert_eq!(gateway.mutations().await, ["POST /v1/workers"]);

    server.shutdown().unwrap();
    let server = f.serve();
    assert_eq!(ready(&server, &f.http).await, f.backend);
    let prior = gateway.worker_requests().await;
    let replay = create_reply(&f, &payload).await;
    assert_finalize_failure(&replay, "create_reservation", "unknown");
    assert_eq!(
        replay.1["yoi_startup"]["operation"],
        reply.1["yoi_startup"]["operation"]
    );
    let competing = create_reply(
        &f,
        &singleton_payload("binding-competitor", "binding-fault-singleton"),
    )
    .await;
    assert_eq!(competing.0, StatusCode::CONFLICT, "{}", competing.1);
    assert_eq!(gateway.worker_requests().await, prior);
    assert_eq!(f.observe_create(OPERATION).await, after);
    f.assert_worker_active(&after["worker_id"]);
    assert_eq!(gateway.mutations().await, ["POST /v1/workers"]);
    server.shutdown().unwrap();
    f.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn product_postgres_worker_create_compensates_definite_finalize_write_failures() {
    let f = WorkerProduct::start(false).await;
    let gateway = RuntimeGateway::start(&f).await;
    let server = f.serve();
    assert_eq!(ready(&server, &f.http).await, f.backend);
    f.db.batch_execute(
        "CREATE FUNCTION yoi_catalog.fixture_fail_worker_registry() RETURNS trigger
         LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'registry write fixture'; END; $$;
         CREATE TRIGGER fixture_fail_worker_registry BEFORE INSERT ON yoi_catalog.worker_registry
         FOR EACH ROW WHEN (NEW.display_name LIKE 'fixture-registry-%')
         EXECUTE FUNCTION yoi_catalog.fixture_fail_worker_registry();
         CREATE FUNCTION yoi_catalog.fixture_fail_create_reservation() RETURNS trigger
         LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'reservation write fixture'; END; $$;
         CREATE TRIGGER fixture_fail_create_reservation BEFORE UPDATE OF state
         ON yoi_catalog.worker_create_reservations FOR EACH ROW
         WHEN (OLD.state='reserved' AND NEW.state='created'
               AND NEW.allocation_key LIKE '%:fixture-reservation-%')
         EXECUTE FUNCTION yoi_catalog.fixture_fail_create_reservation();
         CREATE FUNCTION yoi_catalog.fixture_fail_diagnostic() RETURNS trigger
         LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'diagnostic write fixture'; END; $$;
         CREATE TRIGGER fixture_fail_diagnostic BEFORE UPDATE OF startup_failure_json
         ON yoi_catalog.worker_create_reservations FOR EACH ROW
         WHEN (NEW.allocation_key LIKE '%:fixture-reservation-diagnostic')
         EXECUTE FUNCTION yoi_catalog.fixture_fail_diagnostic();",
    )
    .await
    .unwrap();

    // Same fault points and outcome matrix as the SQLite product test. PG's
    // failed finalization is atomic: unlike SQLite's provisional projection,
    // neither registry nor key is visible, even when Runtime deletion is unknown.
    let cases = [
        ("fixture-registry-deleted", "worker_registry", true, true),
        ("fixture-registry-unknown", "worker_registry", false, true),
        (
            "fixture-reservation-deleted",
            "create_reservation",
            true,
            true,
        ),
        (
            "fixture-reservation-unknown",
            "create_reservation",
            false,
            true,
        ),
        (
            "fixture-reservation-diagnostic",
            "create_reservation",
            true,
            false,
        ),
    ];
    let mut evidence = Vec::new();
    for (operation, stage, deleted, save_diagnostic) in cases {
        gateway.reject_delete(!deleted);
        let prior = gateway.mutations().await.len();
        let payload = singleton_payload(operation, operation);
        let reply = create_reply(&f, &payload).await;
        assert_finalize_failure(&reply, stage, if deleted { "completed" } else { "unknown" });
        let row = f.observe_create(operation).await;
        assert_eq!(
            row["state"],
            if deleted { "removed" } else { "reserved" },
            "{row}"
        );
        assert_eq!(row["revoked"], if deleted { 1 } else { 0 }, "{row}");
        assert_catalog_visibility(&row, false);
        if save_diagnostic {
            assert_failure_saved(&row, &reply.1);
        } else {
            // The failed diagnostic write neither suppresses the original result
            // nor undoes the terminalization that Runtime absence authorized.
            assert_eq!(
                reply.1["yoi_startup"]["backend_result_persistence"],
                "outcome_unknown"
            );
            assert!(row["failure"].is_null(), "{row}");
        }
        let worker = row["worker_id"].as_str().unwrap();
        let mutations = gateway.mutations().await;
        assert_eq!(
            mutations[prior..],
            [
                "POST /v1/workers".to_owned(),
                format!("POST /v1/workers/{worker}/cancel"),
                format!("POST /v1/workers/{worker}/stop"),
                format!("DELETE /v1/workers/{worker}"),
            ]
        );
        let runtime = f.runtime.list_workers().unwrap();
        let remaining = runtime
            .iter()
            .find(|found| found.worker_id.to_string() == worker);
        if deleted {
            assert!(remaining.is_none(), "compensated Worker survived: {worker}");
        } else {
            let detail = f
                .runtime
                .worker_detail(
                    &remaining
                        .expect("unknown delete lost its Worker")
                        .worker_ref,
                )
                .unwrap();
            assert_eq!(detail.lifecycle, WorkerLifecycleState::Stopped);
        }
        evidence.push((operation, stage, deleted, payload, reply, row));
    }
    gateway.reject_delete(false);
    f.db.batch_execute(
        "DROP TRIGGER fixture_fail_worker_registry ON yoi_catalog.worker_registry;
         DROP FUNCTION yoi_catalog.fixture_fail_worker_registry();
         DROP TRIGGER fixture_fail_create_reservation ON yoi_catalog.worker_create_reservations;
         DROP FUNCTION yoi_catalog.fixture_fail_create_reservation();
         DROP TRIGGER fixture_fail_diagnostic ON yoi_catalog.worker_create_reservations;
         DROP FUNCTION yoi_catalog.fixture_fail_diagnostic();",
    )
    .await
    .unwrap();
    server.shutdown().unwrap();
    let server = f.serve();
    assert_eq!(ready(&server, &f.http).await, f.backend);
    for (operation, stage, deleted, payload, reply, row) in evidence {
        assert_eq!(f.observe_create(operation).await, row);
        let prior = gateway.worker_requests().await;
        let retry = create_reply(&f, &payload).await;
        if deleted {
            assert_eq!(retry.0, StatusCode::FORBIDDEN, "{}", retry.1);
            assert!(retry.1.get("yoi_startup").is_none(), "{}", retry.1);
        } else {
            // Unlike legacy SQLite's same-ID resend, PG must not even probe the
            // Runtime for a new pending create that has no recovery authority.
            assert_finalize_failure(&retry, stage, "unknown");
            assert_eq!(
                retry.1["yoi_startup"]["operation"],
                reply.1["yoi_startup"]["operation"]
            );
        }
        assert_eq!(gateway.worker_requests().await, prior);
        assert_eq!(f.observe_create(operation).await, row);
        let next = format!("replacement-for-{operation}");
        let replacement = create_reply(&f, &singleton_payload(&next, operation)).await;
        if deleted {
            assert_eq!(replacement.0, StatusCode::OK, "{}", replacement.1);
            assert_ne!(replacement.1["worker_id"], row["worker_id"]);
            let successor = f.observe_create(&next).await;
            assert_eq!(successor["state"], "created");
            assert_eq!(successor["worker_id"], replacement.1["worker_id"]);
            assert_eq!(successor["singleton_owner"], successor["worker_id"]);
            assert_eq!(successor["owner_generation"], 2);
            assert_eq!(successor["generation"], 2);
            assert_eq!(successor["registered"], true);
            assert_eq!(successor["public_key"], true);
            let predecessor = f.observe_create(operation).await;
            assert_eq!(predecessor["state"], "removed");
            assert_eq!(predecessor["generation"], 1);
            assert_eq!(predecessor["failure"], row["failure"]);
        } else {
            assert_eq!(replacement.0, StatusCode::CONFLICT, "{}", replacement.1);
            assert_eq!(gateway.worker_requests().await, prior);
            assert_eq!(f.observe_create(operation).await, row);
        }
    }
    server.shutdown().unwrap();
    f.finish().await;
}
