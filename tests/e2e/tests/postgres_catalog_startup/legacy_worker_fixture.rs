//! Raw SQLite Worker history is evidence, not current Runtime authority. The
//! real PG product continues allocation after restart only with a freshly
//! trusted loopback Runtime; it never contacts the archived one.

use std::{
    collections::BTreeMap,
    fs::OpenOptions,
    io,
    os::unix::fs::OpenOptionsExt,
    sync::{Arc, Mutex},
};

use rusqlite::{Connection, params};
use wiremock::{
    Mock, MockServer, Request, ResponseTemplate,
    matchers::{method, path, path_regex},
};
use worker_runtime::{
    auth::{
        BACKEND_RESOURCE_FETCH_PERMISSION, RUNTIME_REQUEST_SOURCE_PROOF_HEADER,
        RuntimeIdentityMaterial, RuntimeRequestSourceSigner, WORKSPACE_REQUEST_PERMISSION,
    },
    identity::RuntimeWorkerRef,
};
use yoi_workspace_server::{
    store::WorkerControlGrantRecord,
    workspace_signing_identity::{
        FsWorkspaceSigningMaterialStore, WorkspaceSigningMaterialStore,
        workspace_signing_material_root,
    },
};

use super::super::{
    recovery::legacy_db,
    worker_authority::{IsolatedWorkerRuntime, RUNTIME_ID, account_create_payload},
};

use super::{
    ArchivedWorkspace, CATALOG_ID, Client, Config, ControlPlaneStore, Duration, GRANT, Legacy,
    Listener, NoTls, Path, PathBuf, PgFixture, PostgresCatalog, Product, RequestBuilder,
    SqliteWorkspaceStore, StatusCode, Value, WAIT, check_archived_policies, check_archived_reads,
    checked_sqlite, create_ticket, endpoint, json, stamp, stop_and_archive_with_workers,
    ticket_collection, workspace_json,
};

const RUNTIME: &str = "sqlite-import-synthetic-runtime";
const CONFIRMED: [&str; 2] = ["fixture-confirmed-controller", "fixture-confirmed-subject"];
const FAILED: &str = "fixture-failed";
const UNKNOWN: &str = "fixture-unknown";
const CORE_REVOCATION: &str = "fixture-revoke-core-execution";

#[derive(Default)]
struct RuntimeState {
    workers: BTreeMap<String, Value>,
    attempts: BTreeMap<String, String>,
}

pub(in super::super) struct LegacyWorkerFixture {
    server: MockServer,
    identity: RuntimeIdentityMaterial,
    state: Arc<Mutex<RuntimeState>>,
}

pub(super) struct WorkerEvidence {
    attempts: BTreeMap<String, String>,
}

impl LegacyWorkerFixture {
    pub(in super::super) async fn start() -> Self {
        let server = MockServer::start().await;
        assert!(server.address().ip().is_loopback());
        let state = Arc::new(Mutex::new(RuntimeState::default()));
        let create = state.clone();
        Mock::given(method("POST")).and(path("/v1/workers"))
            .respond_with(move |request: &Request| {
                let body: Value = request.body_json().unwrap();
                let name = body["display_name"].as_str().unwrap();
                let worker = body["worker_id"].as_str().unwrap();
                let mut state = create.lock().unwrap();
                assert!(state.attempts.insert(name.into(), worker.into()).is_none(), "duplicate Runtime create: {name}");
                match name {
                    UNKNOWN => ResponseTemplate::new(200).set_body_json(json!({})),
                    name if name == FAILED || CONFIRMED.contains(&name) => {
                        let profile_source = &body["profile_source"];
                        let archive = &profile_source["archive"];
                        let result = json!({
                            "worker_ref":{"worker_id":worker}, "worker_id":worker,
                            "status":"idle", "lifecycle":"active", "execution_metadata_available":true,
                            "workspace_id":body["workspace_api"]["workspace_id"],
                            "workdir_attachments":[], "profile":body["profile"],
                            "display_name":name, "profile_source":archive.get("reference").unwrap_or(archive),
                            "config_bundle":body["config_bundle"],
                        });
                        state.workers.insert(worker.into(), result.clone());
                        if name == FAILED { return ResponseTemplate::new(200).set_body_json(json!({})); }
                        ResponseTemplate::new(200).set_body_json(json!({"worker": result}))
                    }
                    _ => panic!("unexpected synthetic create {name}"),
                }
            }).expect(4).mount(&server).await;
        let list = state.clone();
        Mock::given(method("GET"))
            .and(path("/v1/workers"))
            .respond_with(move |_: &Request| {
                let state = list.lock().unwrap();
                ResponseTemplate::new(200)
                    .set_body_json(json!({"workers":state.workers.values().collect::<Vec<_>>()}))
            })
            .mount(&server)
            .await;
        let detail = state.clone();
        Mock::given(method("GET"))
            .and(path_regex(r"^/v1/workers/[^/]+$"))
            .respond_with(move |request: &Request| {
                let worker = request.url.path().rsplit('/').next().unwrap();
                let state = detail.lock().unwrap();
                match state.workers.get(worker) {
                    Some(summary) => {
                        ResponseTemplate::new(200).set_body_json(json!({"worker":summary}))
                    }
                    None => ResponseTemplate::new(503),
                }
            })
            .mount(&server)
            .await;
        let replace = state.clone();
        Mock::given(method("POST"))
            .and(path_regex(r"^/v1/workers/[^/]+/workspace-api$"))
            .respond_with(move |request: &Request| {
                let worker = request.url.path().split('/').nth(3).unwrap();
                let state = replace.lock().unwrap();
                ResponseTemplate::new(200).set_body_json(json!({"worker":state.workers[worker]}))
            })
            .mount(&server)
            .await;
        let delete = state.clone();
        Mock::given(method("DELETE"))
            .and(path_regex(r"^/v1/workers/[^/]+$"))
            .respond_with(move |request: &Request| {
                let worker = request.url.path().rsplit('/').next().unwrap();
                let mut state = delete.lock().unwrap();
                if state.attempts.get(FAILED).is_some_and(|id| id == worker) {
                    assert!(state.workers.remove(worker).is_some());
                    ResponseTemplate::new(200)
                        .set_body_json(json!({"worker":{"worker_id":worker,"deleted":true}}))
                } else {
                    assert_eq!(state.attempts[UNKNOWN], worker);
                    ResponseTemplate::new(503)
                }
            })
            .expect(1)
            .mount(&server)
            .await;
        Self {
            server,
            identity: RuntimeIdentityMaterial::generate(RUNTIME).unwrap(),
            state,
        }
    }

    pub(super) async fn populate(
        &self,
        http: &Client,
        url: &str,
        id: &str,
        token: &str,
        member_token: &str,
    ) -> WorkerEvidence {
        let registered = response(
            http.post(format!("{url}/api/w/{id}/runtimes"))
                .bearer_auth(token)
                .json(&json!({
                    "public_bundle":{"identity_id":RUNTIME,"public_key":self.identity.public_key},
                    "display_name":"Synthetic import Runtime",
                    "endpoint":self.server.uri(),
                })),
            StatusCode::CREATED,
        )
        .await;
        assert_eq!(registered["runtime_id"], RUNTIME);
        for (name, caller) in [(CONFIRMED[0], member_token), (CONFIRMED[1], token)] {
            let created = response(create(http, url, id, caller, name), StatusCode::OK).await;
            assert_eq!(created["runtime_id"], RUNTIME);
            assert_eq!(
                created["worker_id"],
                self.state.lock().unwrap().attempts[name]
            );
        }
        // One dispatch each. Backend compensation can confirm deletion for the
        // first; it cannot do so for the second. Neither create is replayed.
        for name in [FAILED, UNKNOWN] {
            let result =
                response(create(http, url, id, token, name), StatusCode::BAD_GATEWAY).await;
            assert_eq!(result["yoi_startup"]["operation"]["acceptance"], "unknown");
            eprintln!("legacy Worker {name}: 502 {}", result["yoi_startup"]);
        }
        WorkerEvidence {
            attempts: self.state.lock().unwrap().attempts.clone(),
        }
    }
}

fn create_intent(name: &str) -> Value {
    json!({
        "runtime_id":RUNTIME, "display_name":name, "profile":"builtin:companion",
        "control_operation_id":name, "feature_connections":[], "authorization":{"kind":"assignment"},
    })
}

fn create(http: &Client, url: &str, id: &str, token: &str, name: &str) -> RequestBuilder {
    http.post(format!("{url}/api/w/{id}/workers"))
        .bearer_auth(token)
        .json(&create_intent(name))
}

async fn response(request: RequestBuilder, expected: StatusCode) -> Value {
    let response = request.send().await.unwrap();
    let status = response.status();
    let body = response.text().await.unwrap();
    assert_eq!(status, expected, "{body}");
    serde_json::from_str(&body).expect("expected synthetic product JSON")
}

impl WorkerEvidence {
    pub(super) fn save_grant_fixture(&self, source: &Path, id: &str, owner_account: &str) {
        // Exercise the SQLite product store with actual registered endpoints,
        // offline. The core grant itself was issued by the HTTP Worker create.
        let store = SqliteWorkspaceStore::open(source).unwrap();
        let core = store
            .core_worker_execution_grant(id, RUNTIME, &self.attempts[CONFIRMED[1]])
            .unwrap()
            .expect("confirmed Worker has an issued core grant");
        store
            .revoke_core_worker_execution_grant(id, owner_account, &core.grant_id, CORE_REVOCATION)
            .unwrap();
        let [controller, subject] =
            CONFIRMED.map(|name| RuntimeWorkerRef::new(RUNTIME, &self.attempts[name]));
        for (grant, source, target) in [
            ("fixture-active-grant", &controller, &subject),
            ("fixture-revoked-grant", &subject, &controller),
        ] {
            let saved = store
                .create_worker_control_grant(&WorkerControlGrantRecord {
                    workspace_id: id.into(),
                    grant_id: grant.into(),
                    controller: source.clone(),
                    subject: target.clone(),
                    relation: "spawned".into(),
                    origin: "worker_spawn".into(),
                    permissions: vec!["observe".into()],
                    operation_id: grant.into(),
                    created_at: "2025-01-02T03:04:05Z".into(),
                    revoked_at: None,
                })
                .unwrap();
            assert_eq!(saved.grant_id, grant);
        }
        assert!(
            store
                .revoke_worker_control_grant(id, "fixture-revoked-grant", "2025-01-02T03:04:06Z")
                .unwrap()
        );
        assert!(
            store
                .get_active_worker_control_grant(id, &controller, &subject)
                .unwrap()
                .is_some()
        );
        assert!(
            store
                .get_active_worker_control_grant(id, &subject, &controller)
                .unwrap()
                .is_none()
        );
    }

    pub(super) fn verify_archive(
        &self,
        db: &Connection,
        id: &str,
        worker_next: i64,
        worker_keys: i64,
    ) {
        assert_eq!((worker_next, worker_keys), (5, 3));
        for (name, state, sequence) in [
            (CONFIRMED[0], "created", Some(1)),
            (CONFIRMED[1], "created", Some(2)),
            (FAILED, "removed", None),
            (UNKNOWN, "reserved", Some(4)),
        ] {
            let worker = &self.attempts[name];
            let (saved_state, allocation, failure, saved_sequence, registered): (String, String, Option<String>, Option<i64>, bool) = db.query_row(
                "SELECT r.state,r.allocation_key,r.startup_failure_json,k.sequence,g.worker_id IS NOT NULL
                 FROM worker_create_reservations r
                 LEFT JOIN workspace_resource_keys k ON k.workspace_id=r.workspace_id AND k.resource_kind='worker' AND k.resource_id=hex(r.runtime_id)||':'||hex(r.worker_id)
                 LEFT JOIN worker_registry g ON g.workspace_id=r.workspace_id AND g.runtime_id=r.runtime_id AND g.worker_id=r.worker_id
                 WHERE r.workspace_id=?1 AND r.runtime_id=?2 AND r.worker_id=?3",
                params![id, RUNTIME, worker], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            ).unwrap();
            assert!(allocation.ends_with(name), "{allocation}");
            assert_eq!(
                (saved_state.as_str(), saved_sequence, registered),
                (state, sequence, state != "removed")
            );
            assert_eq!(failure.is_some(), state != "created");
            if let Some(failure) = &failure {
                let saved: Value = serde_json::from_str(failure).unwrap();
                let primary: Value =
                    serde_json::from_str(saved["primary"].as_str().unwrap()).unwrap();
                assert_eq!(primary["reason"], "decode");
                assert_eq!(saved["facts"]["operation"]["acceptance"], "unknown");
                assert_eq!(
                    saved["facts"]["operation"]["backend_compensation"],
                    if name == FAILED {
                        "completed"
                    } else {
                        "unknown"
                    }
                );
                assert_eq!(saved["facts"]["backend_result_persistence"], "persisted");
            }
            eprintln!(
                "legacy Worker {name}: id={worker} state={state} key_sequence={sequence:?} registry={registered} startup_failure={failure:?}"
            );
            let expected_revocation = (name == CONFIRMED[1]).then_some(CORE_REVOCATION);
            let (revoked, revocation, projection_removed): (bool, Option<String>, bool) = db.query_row(
                "SELECT g.revoked, v.operation_key,
                    EXISTS (SELECT 1 FROM worker_registry_projection_removals p
                       WHERE p.workspace_id=g.workspace_id AND p.runtime_id=g.runtime_id AND p.worker_id=g.worker_id)
                 FROM core_worker_execution_grants g
                 JOIN core_worker_launch_bindings b ON b.workspace_id=g.workspace_id AND b.runtime_id=g.runtime_id
                    AND b.worker_id=g.worker_id AND b.operation_id=g.creation_operation_id
                 JOIN worker_plugin_launches p ON p.workspace_id=g.workspace_id AND p.runtime_id=g.runtime_id
                    AND p.worker_id=g.worker_id AND p.plan_id IS NULL
                 LEFT JOIN core_worker_grant_revocations v ON v.workspace_id=g.workspace_id AND v.grant_id=g.grant_id
                 WHERE g.workspace_id=?1 AND g.runtime_id=?2 AND g.worker_id=?3",
                params![id, RUNTIME, worker], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            ).unwrap();
            assert_eq!(
                (revoked, revocation.as_deref(), projection_removed),
                (
                    expected_revocation.is_some(),
                    expected_revocation,
                    name == FAILED
                )
            );
        }
        let grants: (i64, i64) = db.query_row(
            "SELECT count(*),sum(revoked_at IS NOT NULL) FROM worker_control_grants
              WHERE workspace_id=?1 AND controller_runtime_id=?2 AND subject_runtime_id=?2
                AND continuation_key IS NULL AND continuation_side IS NULL AND continuation_connection_json IS NULL",
            params![id, RUNTIME], |r| Ok((r.get(0)?, r.get(1)?)),
        ).unwrap();
        assert_eq!(grants, (2, 1));
    }
}

// An independent SQL observation in addition to the importer's full-archive
// reconciler. Compare all columns and rows in the Worker slice, including raw
// JSON strings and NULLs; no storage decoding through the product read path.
const WORKER_TABLES: &[(&str, &str)] = &[
    ("worker_create_reservations", "worker_create_reservations"),
    ("worker_registry", "worker_registry"),
    (
        "core_worker_execution_grants",
        "core_worker_execution_grants",
    ),
    (
        "core_worker_grant_revocations",
        "core_worker_grant_revocations",
    ),
    (
        "core_worker_launch_bindings",
        "legacy_core_worker_launch_bindings",
    ),
    ("worker_control_grants", "worker_control_grants"),
    ("worker_plugin_launches", "worker_plugin_launches"),
    (
        "worker_registry_projection_removals",
        "worker_registry_projection_removals",
    ),
    ("workspace_runtime_bindings", "workspace_runtime_bindings"),
    (
        "workspace_runtime_binding_audit",
        "workspace_runtime_binding_audit",
    ),
    (
        "worker_mutation_source_proof_jtis",
        "worker_mutation_source_proof_jtis",
    ),
    ("workspace_resource_keys", "workspace_resource_keys"),
    (
        "workspace_resource_key_counters",
        "workspace_resource_key_counters",
    ),
];

type Rows = Vec<BTreeMap<String, Value>>;

fn archived_rows(db: &Connection, table: &str) -> Rows {
    use rusqlite::types::ValueRef;
    let mut query = db.prepare(&format!("SELECT * FROM main.{table}")).unwrap();
    let names: Vec<String> = query
        .column_names()
        .into_iter()
        .map(str::to_owned)
        .collect();
    query
        .query_map([], |row| {
            names
                .iter()
                .enumerate()
                .map(|(i, name)| {
                    let value = match row.get_ref(i)? {
                        ValueRef::Null => Value::Null,
                        ValueRef::Integer(n) => json!(n),
                        ValueRef::Text(text) => json!(std::str::from_utf8(text).unwrap()),
                        _ => panic!("unexpected synthetic value in {table}.{name}"),
                    };
                    Ok((name.clone(), value))
                })
                .collect::<rusqlite::Result<_>>()
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

// The post-create comparison discounts only the known new rows and the
// expected counter increment. A modified, removed, or duplicate old row fails
// the same full-value comparison used immediately after import.
async fn reconcile_worker_archive(source: &ArchivedWorkspace, pg: &Config, issued: Option<&str>) {
    let worker = issued;
    let expected: Vec<_> = {
        let db = checked_sqlite(&source.path);
        WORKER_TABLES
            .iter()
            .map(|(sqlite, pg)| (*pg, archived_rows(&db, sqlite)))
            .collect()
    };
    let (observer, driver) = pg.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(driver);
    observer
        .batch_execute("BEGIN ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .await
        .unwrap();
    for (table, mut archived) in expected {
        let mut imported: Rows = observer
            .query(
                &format!("SELECT to_jsonb(t)::text FROM yoi_catalog.{table} t"),
                &[],
            )
            .await
            .unwrap()
            .iter()
            .map(|row| serde_json::from_str(row.get(0)).unwrap())
            .collect();
        if let Some(worker) = worker {
            let len = imported.len();
            match table {
                "worker_registry"
                | "worker_create_reservations"
                | "core_worker_execution_grants" => {
                    imported.retain(|r| {
                        !(r["workspace_id"] == source.id
                            && r["runtime_id"] == RUNTIME_ID
                            && r["worker_id"] == worker)
                    });
                    assert_eq!(imported.len() + 1, len, "one native row: {table}");
                }
                "workspace_runtime_bindings" => {
                    imported.retain(|r| {
                        !(r["workspace_id"] == source.id && r["runtime_id"] == RUNTIME_ID)
                    });
                    assert_eq!(
                        imported.len() + 1,
                        len,
                        "one freshly provisioned fixture binding"
                    );
                }
                "worker_mutation_source_proof_jtis" => {
                    imported.retain(|r| {
                        !(r["workspace_id"] == source.id && r["runtime_id"] == RUNTIME_ID)
                    });
                    // Only this Runtime can have supplied its fresh proof(s).
                    // All imported JTI rows (including the consumed one) remain exact.
                }
                "workspace_resource_keys" => {
                    // The catalog key encodes the full RuntimeWorkerRef, not the UUID alone.
                    let hex = |id: &str| id.bytes().map(|b| format!("{b:02X}")).collect::<String>();
                    let resource_id = format!("{}:{}", hex(RUNTIME_ID), hex(worker));
                    imported.retain(|r| {
                        !(r["workspace_id"] == source.id
                            && r["resource_kind"] == "worker"
                            && r["resource_id"] == resource_id
                            && r["resource_key"] == "W-5"
                            && r["sequence"] == 5)
                    });
                    assert_eq!(imported.len() + 1, len, "native W-5 key");
                }
                "workspace_resource_key_counters" => {
                    let counter = imported
                        .iter_mut()
                        .find(|r| r["workspace_id"] == source.id && r["resource_kind"] == "worker")
                        .unwrap();
                    assert_eq!(
                        counter.insert("next_sequence".into(), json!(5)),
                        Some(json!(6))
                    );
                }
                _ => {}
            }
        }
        for rows in [&mut archived, &mut imported] {
            rows.sort_by_cached_key(|row| serde_json::to_string(row).unwrap());
        }
        assert_eq!(imported.len(), archived.len(), "row count: {table}");
        assert!(imported == archived, "row values or column shape: {table}");
    }
    let markers: Vec<(String, String)> = observer
        .query(
            "SELECT workspace_id,runtime_id FROM yoi_catalog.legacy_workspace_runtime_bindings",
            &[],
        )
        .await
        .unwrap()
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();
    assert_eq!(markers, [(source.id.clone(), RUNTIME.to_owned())]);
    let launches = observer.query(
        "SELECT l.workspace_id,l.runtime_id,l.worker_id,l.completion_json,s.state,g.revoked,
                l.runtime_binding_id
         FROM yoi_catalog.core_worker_launch_bindings l
         JOIN yoi_catalog.worker_create_reservations s ON (s.workspace_id,s.allocation_key)=(l.workspace_id,l.operation_id)
         JOIN yoi_catalog.core_worker_execution_grants g ON (g.workspace_id,g.grant_id)=(l.workspace_id,l.grant_id)
         ",
        &[],
    ).await.unwrap();
    let launch_count = observer
        .query_one(
            "SELECT count(*) FROM yoi_catalog.core_worker_launch_bindings",
            &[],
        )
        .await
        .unwrap()
        .get::<_, i64>(0);
    assert_eq!(launch_count, i64::from(issued.is_some()));
    if let Some(worker) = issued {
        let [row] = launches.as_slice() else {
            panic!("expected just one native launch")
        };
        assert_eq!(row.get::<_, &str>(0), source.id);
        assert_eq!(row.get::<_, &str>(1), RUNTIME_ID);
        assert_eq!(row.get::<_, &str>(2), worker);
        assert!(row.get::<_, Option<String>>(3).is_none());
        assert_eq!(row.get::<_, &str>(4), "created");
        assert_eq!(row.get::<_, i32>(5), 0);
        assert!(row.get::<_, Option<String>>(6).is_none());
    } else {
        assert!(
            launches.is_empty(),
            "no fabricated native launch binding or HTTP receipt"
        );
    }
    let outbox = observer
        .query_one(
            "SELECT CASE WHEN is_called THEN last_value+1 ELSE last_value END
         FROM yoi_catalog.typed_ticket_service_outbox_sequence_seq",
            &[],
        )
        .await
        .unwrap()
        .get::<_, i64>(0);
    assert_eq!(outbox, source.outbox_next);
    observer.batch_execute("ROLLBACK").await.unwrap();
    drop(observer);
    driver.await.unwrap().unwrap();
}

async fn denied_create(request: RequestBuilder, status: StatusCode, workers: &[String]) -> Value {
    let body = response(request, status).await;
    for field in [
        "worker",
        "worker_id",
        "console_href",
        "config_bundle",
        "completion_json",
    ] {
        assert!(body.get(field).is_none(), "Worker denial leaked {field}");
    }
    let encoded = body.to_string();
    assert!(workers.iter().all(|worker| !encoded.contains(worker)));
    body
}

impl LegacyWorkerFixture {
    async fn check_compatible_reads(
        &self,
        http: &Client,
        url: &str,
        source: &ArchivedWorkspace,
    ) -> Value {
        let attempts = self.state.lock().unwrap().attempts.clone();
        let worker_ids: Vec<_> = attempts.values().cloned().collect();
        let request = |caller, name| create(http, url, &source.id, caller, name);
        let confirmed = response(request(&source.member.token, CONFIRMED[0]), StatusCode::OK).await;
        assert_eq!(confirmed["workspace_id"], source.id);
        assert_eq!(confirmed["runtime_id"], RUNTIME);
        assert_eq!(confirmed["worker_id"], attempts[CONFIRMED[0]]);
        assert_eq!(confirmed["worker"]["runtime_id"], RUNTIME);
        assert_eq!(confirmed["worker"]["worker_id"], attempts[CONFIRMED[0]]);
        assert_eq!(confirmed["worker"]["display_name"], CONFIRMED[0]);
        assert_eq!(confirmed["worker"]["profile"], "builtin:companion");
        let worker = &confirmed["worker"];
        assert!(worker.get("lifecycle").is_none(), "no Runtime observation");
        assert!(worker["last_seen_at"].is_null());
        assert_eq!(worker["state"], "unavailable");
        assert_eq!(worker["host_id"], "backend-registry");
        assert_eq!(
            worker["implementation"]["display_hint"],
            "Worker observation unavailable"
        );
        let diagnostics = worker["diagnostics"].as_array().unwrap();
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0]["code"], "worker_observation_unavailable");
        assert!(
            diagnostics[0]["message"]
                .as_str()
                .unwrap()
                .contains("the Runtime was not queried")
        );
        assert_eq!(
            confirmed["console_href"],
            format!("/w/{}/workers/W-1/console", source.id)
        );
        let mut changed = create_intent(CONFIRMED[0]);
        changed["display_name"] = json!("Different input for the same operation");
        denied_create(
            http.post(format!("{url}/api/w/{}/workers", source.id))
                .bearer_auth(&source.member.token)
                .json(&changed),
            StatusCode::CONFLICT,
            &worker_ids,
        )
        .await;
        for (name, status) in [
            (CONFIRMED[1], StatusCode::FORBIDDEN),
            (FAILED, StatusCode::CONFLICT),
        ] {
            denied_create(request(source.owner_token(), name), status, &worker_ids).await;
        }
        denied_create(
            request(&source.outsider.token, CONFIRMED[0]),
            StatusCode::FORBIDDEN,
            &worker_ids,
        )
        .await;
        denied_create(
            http.post(format!("{url}/api/w/{}/workers", source.id))
                .json(&create_intent(CONFIRMED[0])),
            StatusCode::UNAUTHORIZED,
            &worker_ids,
        )
        .await;
        // The owner is a current account but is not the original caller for
        // this operation. Its response must not distinguish the other's row
        // from an operation ID that was never used. No Runtime is selected.
        let absent = denied_create(
            request(source.owner_token(), "fixture-never-dispatched"),
            StatusCode::FORBIDDEN,
            &worker_ids,
        )
        .await;
        let other = denied_create(
            request(source.owner_token(), CONFIRMED[0]),
            StatusCode::FORBIDDEN,
            &worker_ids,
        )
        .await;
        assert_eq!(other, absent, "cross-account operation disclosure");

        // A fresh, correctly scoped request proof from the exact historical
        // Runtime key is not current authority. This is not an old JTI replay.
        let path = format!(
            "/api/w/{}/runtime-config?profile=builtin%3Acompanion",
            source.id
        );
        let proof = RuntimeRequestSourceSigner::from_identity(&self.identity)
            .issue(
                url,
                &source.id,
                None,
                BACKEND_RESOURCE_FETCH_PERMISSION,
                "GET",
                &path,
                b"",
                chrono::Utc::now().timestamp(),
                60,
            )
            .unwrap();
        let untrusted = http
            .get(format!("{url}{path}"))
            .header(RUNTIME_REQUEST_SOURCE_PROOF_HEADER, proof)
            .send()
            .await
            .unwrap();
        assert_eq!(untrusted.status(), StatusCode::UNAUTHORIZED);
        confirmed
    }

    async fn assert_no_new_runtime_requests(&self, before: usize) {
        assert_eq!(
            self.server.received_requests().await.unwrap().len(),
            before,
            "PG startup or Worker compatibility path contacted the archived Runtime"
        );
    }
}

// Restore only the synthetic Workspace issuer kept outside SQLite. The fresh
// Runtime generates its own identity and has no Worker, grants, or receipts
// from the source. The product probes and uses the normal signed connection.
fn stage_fixture_issuer(product: &Product, legacy: &Legacy, source: &ArchivedWorkspace) {
    let db = checked_sqlite(&source.path);
    let (key, public, material_ref): (String, String, String) = db
        .query_row(
            "SELECT key_id,public_key,private_material_ref FROM workspace_signing_identities
         WHERE workspace_id=?1 AND state='active'",
            [&source.id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    let archived = FsWorkspaceSigningMaterialStore::new(workspace_signing_material_root(
        &legacy_db(&legacy.fixture.root().join("parked-data")),
    ));
    let issuer = archived
        .load(&material_ref)
        .unwrap()
        .expect("synthetic Workspace issuer");
    let restored = FsWorkspaceSigningMaterialStore::new(product.signing_material_dir(CATALOG_ID))
        .put_if_absent(&material_ref, &issuer)
        .unwrap();
    assert_eq!(
        restored.validate_and_public_key(&source.id, &key).unwrap(),
        public
    );
}

async fn continue_worker_allocation(
    pg: &Config,
    product: &Product,
    config: &Path,
    legacy: &Legacy,
    http: &Client,
    backend: &str,
    source: &ArchivedWorkspace,
    old_runtime: &LegacyWorkerFixture,
) {
    stage_fixture_issuer(product, legacy, source);
    let (db, driver) = pg.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(driver);
    db.batch_execute("SET statement_timeout = '5s'")
        .await
        .unwrap();
    let fresh = IsolatedWorkerRuntime::start(&db, &source.id, backend, false).await;
    drop(db);
    driver.await.unwrap().unwrap();
    assert_ne!(
        fresh.runtime_key.public_key,
        old_runtime.identity.public_key
    );
    assert!(fresh.runtime.list_workers().unwrap().is_empty());
    fresh.configure(config);
    let restarted = Listener::ready(
        product.command(&[
            "serve",
            "--listen",
            backend.strip_prefix("http://").unwrap(),
            "--catalog-validation",
            config.to_str().unwrap(),
        ]),
        http,
    )
    .await;
    assert_eq!(restarted.url, backend);
    let start = std::time::Instant::now();
    // One request, with the existing normal account create payload. No replay,
    // replacement operation, or success inference if the reply is missing.
    let reply = workspace_json(
        http.post(format!("{backend}/api/w/{}/workers", source.id))
            .bearer_auth(source.owner_token())
            .json(&account_create_payload("signed-create")),
        StatusCode::OK,
    )
    .await;
    let worker = reply["worker_id"].as_str().unwrap();
    assert_eq!(reply["workspace_id"], source.id);
    assert_eq!(reply["runtime_id"], RUNTIME_ID);
    assert_eq!(
        reply["console_href"],
        format!("/w/{}/workers/W-5/console", source.id)
    );
    let workers = fresh.runtime.list_workers().unwrap();
    let [current] = workers.as_slice() else {
        panic!("expected one Worker on fresh Runtime")
    };
    assert_eq!(current.worker_id.to_string(), worker);
    assert_eq!(current.workspace_id.as_deref(), Some(source.id.as_str()));

    // Read a Ticket carried over from SQLite, not one created after migration.
    // The only new grant in the request is ticket.relation.read.
    let path = format!("{}/T-1/parent", ticket_collection("", &source.id));
    let read = |identity: &RuntimeIdentityMaterial, worker: &str| {
        let proof = RuntimeRequestSourceSigner::from_identity(identity)
            .issue(
                backend,
                &source.id,
                Some(worker),
                WORKSPACE_REQUEST_PERMISSION,
                "GET",
                &path,
                b"",
                chrono::Utc::now().timestamp(),
                60,
            )
            .unwrap();
        http.get(format!("{backend}{path}"))
            .header(RUNTIME_REQUEST_SOURCE_PROOF_HEADER, proof)
    };
    let link = workspace_json(read(&fresh.runtime_key, worker), StatusCode::OK).await;
    assert_eq!(link["ticket_id"], source.open["id"]);
    assert_eq!(
        link["observation"],
        json!({"parent_ticket_id":null,"last_operation_key":null})
    );
    assert!(link["parent"].is_null());
    let old_worker = old_runtime.state.lock().unwrap().attempts[CONFIRMED[0]].clone();
    assert_eq!(
        read(&old_runtime.identity, &old_worker)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );

    // Read-only cleanup planning excludes history; do not submit a removal.
    let plan = workspace_json(
        http.get(format!(
            "{backend}/api/w/{}/runtimes/{RUNTIME_ID}/cleanup-plan",
            source.id
        ))
        .bearer_auth(source.owner_token()),
        StatusCode::OK,
    )
    .await;
    let [candidate] = plan["workers"].as_array().unwrap().as_slice() else {
        panic!("legacy rows must not enter cleanup planning")
    };
    assert_eq!(candidate["worker_id"], worker);
    assert!(candidate["removal_operation_id"].is_null());
    reconcile_worker_archive(source, pg, Some(worker)).await;
    stamp(
        "fresh Runtime W-5, signed Ticket read and independent old-row reconciliation",
        start,
    );
    let next = create_ticket(
        http,
        &ticket_collection(backend, &source.id),
        source.owner_token(),
        "After Worker archive import",
        "Next Ticket",
        "open",
    )
    .await;
    assert_eq!(next["resource_key"], "T-3");
    super::check_next_allocations(pg, source, &next, 6, 4).await;
    restarted.fence(false).await;
    let reopened = Listener::ready(
        product.command(&[
            "serve",
            "--listen",
            backend.strip_prefix("http://").unwrap(),
            "--catalog-validation",
            config.to_str().unwrap(),
        ]),
        http,
    )
    .await;
    let replay = workspace_json(
        http.post(format!("{backend}/api/w/{}/workers", source.id))
            .bearer_auth(source.owner_token())
            .json(&account_create_payload("signed-create")),
        StatusCode::OK,
    )
    .await;
    assert_eq!(replay["worker_id"], worker);
    assert_eq!(replay["console_href"], reply["console_href"]);
    assert_eq!(fresh.runtime.list_workers().unwrap().len(), 1);
    reconcile_worker_archive(source, pg, Some(worker)).await;
    super::check_next_allocations(pg, source, &next, 6, 4).await;
    reopened.fence(false).await;
    fresh.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn raw_sqlite_worker_authority_source() {
    tokio::time::timeout(Duration::from_secs(90), async {
        let product = Product::new();
        let legacy = Legacy::new();
        let http = Client::builder()
            .timeout(WAIT)
            .no_proxy()
            .retry(reqwest::retry::never())
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let runtime = LegacyWorkerFixture::start().await;
        let source = stop_and_archive_with_workers(&product, &legacy, &http, Some(&runtime)).await;
        runtime.server.verify().await;
        let runtime_requests = runtime.server.received_requests().await.unwrap().len();
        let digest = source.archive_digest();
        let mut cluster = PgFixture::start().await;
        let pg = cluster.config();
        let start = std::time::Instant::now();
        PostgresCatalog::import_synthetic_sqlite_workspace(&source.path, endpoint(&pg)).await.unwrap();
        stamp("Worker archive SQL import", start);
        let start = std::time::Instant::now();
        PostgresCatalog::verify_synthetic_sqlite_workspace(&source.path, endpoint(&pg)).await.unwrap();
        reconcile_worker_archive(&source, &pg, None).await;
        assert_eq!(source.archive_digest(), digest);
        runtime.assert_no_new_runtime_requests(runtime_requests).await;
        stamp("Worker archive full reconciliation before admission", start);

        let config = product.config("raw-worker-import.toml", &pg, CATALOG_ID);
        let first = Listener::ready(product.serve(&config, false), &http).await;
        check_archived_reads(&http, &first.url, &source).await;
        check_archived_policies(&pg, &source).await;
        let confirmed = runtime.check_compatible_reads(&http, &first.url, &source).await;
        stamp("Worker compatibility and Workspace reads from source fence", source.outage);
        first.fence(false).await;
        runtime.assert_no_new_runtime_requests(runtime_requests).await;

        let start = std::time::Instant::now();
        let restarted = Listener::ready(product.serve(&config, false), &http).await;
        check_archived_reads(&http, &restarted.url, &source).await;
        assert_eq!(runtime.check_compatible_reads(&http, &restarted.url, &source).await, confirmed);
        // Neither a formerly current caller nor the retained core grant is a
        // substitute for present membership. The same exact request now denies.
        let membership = workspace_json(
            http.delete(format!("{}/api/w/{}/members/{}", restarted.url, source.id, source.member.account))
                .bearer_auth(source.owner_token())
                .json(&json!({"operation_key":"fixture-remove-worker-caller", "expected_membership_key":GRANT})),
            StatusCode::OK,
        ).await;
        assert_eq!(membership["present"], false);
        denied_create(create(&http, &restarted.url, &source.id, &source.member.token, CONFIRMED[0]),
            StatusCode::FORBIDDEN, &[confirmed["worker_id"].as_str().unwrap().to_owned()]).await;

        // The reserved/unknown operation is never submitted to the new product.
        // Compare the entire Worker slice again, including the unknown row,
        // consumed JTI set, native receipt absence, and untouched Worker=5.
        reconcile_worker_archive(&source, &pg, None).await;
        let backend = restarted.url.clone();
        restarted.fence(false).await;
        runtime.assert_no_new_runtime_requests(runtime_requests).await;
        stamp("Worker compatibility after restart without current Runtime", start);
        continue_worker_allocation(&pg, &product, &config, &legacy, &http, &backend, &source, &runtime).await;
        runtime.assert_no_new_runtime_requests(runtime_requests).await;
        assert!(!legacy.fixture.root().join("source-data").exists());
        assert_eq!(source.archive_digest(), digest);
        cluster.stop();
        if let Some(output) = std::env::var_os("YOI_E2E_LEGACY_WORKER_ARCHIVE_DIR") {
            let path = PathBuf::from(output).join("workspace-worker-source.sqlite");
            let mut out = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
                .unwrap();
            let mut archived = std::fs::File::open(&source.path).unwrap();
            io::copy(&mut archived, &mut out).unwrap();
            out.sync_all().unwrap();
            assert_eq!(
                std::fs::read(&path).unwrap(),
                std::fs::read(&source.path).unwrap()
            );
            eprintln!(
                "SQLite Worker archive: {} workspace={} sha256={:02x?}",
                path.display(),
                source.id,
                source.archive_digest()
            );
        }
        product.finish();
        legacy.fixture.cleanup().unwrap();
    })
    .await
    .expect("synthetic SQLite Worker archive rehearsal deadline exceeded");
}
