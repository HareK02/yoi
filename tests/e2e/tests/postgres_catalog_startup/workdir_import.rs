//! T-1094 Workdir and Worker retirement migration: the legacy Server owns the
//! lifecycle writes, and a private real Runtime materializes a local Git
//! repository. Real Server processes use the SQLite source and an isolated
//! PostgreSQL catalog; the fixture requires Git and a private YOI_RUNTIME_DIR.
//! YOI_E2E_LEGACY_WORKDIR_SERVER_BIN optionally selects a separate SQLite binary.

use std::{
    collections::BTreeMap,
    process::{Command, Stdio},
    sync::{Arc, Mutex},
};

use axum::{extract::Request, middleware};
use reqwest::Method;
use rusqlite::{
    Connection,
    backup::{Backup, StepResult},
    types::ValueRef,
};
use sha2::{Digest, Sha256};
use tokio::{net::TcpListener, sync::oneshot, task::JoinHandle};
use tokio_postgres::IsolationLevel;
use worker_runtime::{
    FsRuntimeStoreOptions, Runtime,
    auth::{
        RUNTIME_REQUEST_SOURCE_PROOF_HEADER, RuntimeIdentityMaterial, RuntimeRequestSourceSigner,
        WORKSPACE_REQUEST_PERMISSION,
    },
    http_server::{WorkspaceRuntimeHttpAuth, runtime_http_router_with_workspace_auth},
    worker_backend::{ProfileRuntimeWorkerFactory, WorkerRuntimeExecutionBackend},
    working_directory::RuntimeGitMaterializer,
    workspace_issuer::{
        InMemoryWorkspaceClaimReplayProtection, WorkspaceCapabilityVerifier,
        WorkspaceIssuerTrustRecord, WorkspaceIssuerTrustState,
    },
    workspace_request::RuntimeWorkspaceRequestClient,
};
use yoi_workspace_server::{
    ControlPlaneStore, SqliteWorkspaceStore, worker_source::PostgresCatalog,
};

use super::{
    recovery::{Legacy, Listener, checked_sqlite, legacy_db},
    workspace_import::endpoint,
    *,
};

const RUNTIME: &str = "legacy-workdir-import-runtime";
const REPO: &str = "private-workdir-import-repository";
const SELECTOR: &str = "refs/heads/main";
const WORKER_NAME: &str = "legacy-workdir-worker";
const RETIRED_WORKER_NAME: &str = "legacy-workdir-retired-worker";
const REVOKE: &str = "legacy-workdir-fixture-revoke";
const REMOVE: &str = "legacy-workdir-fixture-remove";
const UNCERTAIN_REMOVE: &str = "legacy-workdir-fixture-uncertain-remove";
const MARKER: &str = "private-fixture.txt";
const CONTENTS: &[u8] = b"Isolated Workdir archive fixture\n";
const TABLES: &[(&str, &str)] = &[
    ("workdir_registry", "workdir_registry"),
    ("worker_workdir_links", "worker_workdir_links"),
    (
        "worker_workdir_attachment_reservations",
        "worker_workdir_attachment_reservations",
    ),
    ("workdir_create_operations", "workdir_create_operations"),
    (
        "managed_worker_workdir_operations",
        "managed_worker_workdir_operations",
    ),
    ("workdir_removal_operations", "workdir_removal_operations"),
    (
        "worker_registry_observations",
        "legacy_worker_registry_observations",
    ),
    (
        "core_worker_execution_grants",
        "core_worker_execution_grants",
    ),
    (
        "core_worker_grant_revocations",
        "core_worker_grant_revocations",
    ),
];
const RETIREMENT_TABLES: &[(&str, &str)] = &[
    (
        "worker_removal_operations",
        "legacy_worker_removal_operations",
    ),
    (
        "worker_retention_audit_events",
        "legacy_worker_retention_audit_events",
    ),
    ("worker_session_archives", "legacy_worker_session_archives"),
    (
        "worker_diagnostics_archives",
        "legacy_worker_diagnostics_archives",
    ),
    ("worker_tombstones", "legacy_worker_tombstones"),
    (
        "worker_session_archive_observe_grants",
        "legacy_worker_session_archive_observe_grants",
    ),
];

fn git(path: &Path, args: &[&str]) -> String {
    let result = Command::new("git")
        .env_clear()
        .env(
            "PATH",
            std::env::var_os("PATH").expect("Git must be on PATH"),
        )
        .env("HOME", path)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .current_dir(path)
        .args(args)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "private repository setup: git {args:?}"
    );
    String::from_utf8(result.stdout).unwrap().trim().into()
}

fn private_repository(root: &Path) -> (PathBuf, String) {
    let path = root.join("repository");
    fs::create_dir(&path).unwrap();
    let path = path.canonicalize().unwrap();
    git(&path, &["init", "--initial-branch=main", "--template="]);
    fs::write(path.join(MARKER), CONTENTS).unwrap();
    git(&path, &["add", "--", MARKER]);
    git(
        &path,
        &[
            "-c",
            "user.name=Workdir Import Fixture",
            "-c",
            "user.email=workdir@example.invalid",
            "commit",
            "--no-gpg-sign",
            "-m",
            "Private Workdir import fixture",
        ],
    );
    let commit = git(&path, &["rev-parse", "HEAD"]);
    (path, commit)
}

struct NoModel;

#[async_trait::async_trait]
impl agen::llm_client::client::LlmClient for NoModel {
    async fn stream(
        &self,
        _: agen::llm_client::types::Request,
    ) -> Result<agen::llm_client::client::ResponseStream, agen::llm_client::error::ClientError>
    {
        panic!("creating a Worker without input must not call a model")
    }

    fn clone_boxed(&self) -> Box<dyn agen::llm_client::client::LlmClient> {
        Box::new(Self)
    }
}

struct RuntimeFixture {
    runtime: Runtime,
    identity: RuntimeIdentityMaterial,
    checkout_root: PathBuf,
    url: String,
    runtime_requests: Arc<Mutex<Vec<(Method, String)>>>,
    shutdown: oneshot::Sender<()>,
    task: JoinHandle<std::io::Result<()>>,
}

impl RuntimeFixture {
    async fn start(root: &Path, source: &Path, workspace: &str, backend: &str) -> Self {
        let (key_id, public_key, public_key_fingerprint) = checked_sqlite(source)
            .query_row(
                "SELECT key_id,public_key,public_key_fingerprint FROM workspace_signing_identities
                 WHERE workspace_id=?1 AND state='active'",
                [workspace],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        let now = chrono::Utc::now().timestamp();
        let verifier = WorkspaceCapabilityVerifier::new(
            vec![WorkspaceIssuerTrustRecord {
                workspace_id: workspace.into(),
                backend_url: backend.into(),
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
        fs::create_dir(root).unwrap();
        let checkout_root = root.join("checkouts");
        let identity = RuntimeIdentityMaterial::generate(RUNTIME).unwrap();
        let client = RuntimeWorkspaceRequestClient::new(workspace, backend, RUNTIME)
            .with_runtime_request_source(&identity, backend);
        let factory = ProfileRuntimeWorkerFactory::new(root.join("profiles"))
            .with_runtime_store_dir(root)
            .with_remote_worker_mutation_identity(identity.clone())
            .with_workspace_request_client(client)
            .with_spawn_model_client_factory(|| Box::new(NoModel));
        let execution = WorkerRuntimeExecutionBackend::new(factory)
            .unwrap()
            .with_working_directory_materializer(RuntimeGitMaterializer::new(
                checkout_root.clone(),
            ));
        let runtime = Runtime::with_fs_store_and_execution_backend(
            FsRuntimeStoreOptions::new(root).with_runtime_id(RUNTIME),
            Arc::new(execution),
        )
        .unwrap();
        runtime.bind_runtime_identity(RUNTIME).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (shutdown, stop) = oneshot::channel();
        let runtime_requests = Arc::new(Mutex::new(Vec::new()));
        let log = runtime_requests.clone();
        let app = runtime_http_router_with_workspace_auth(
            runtime.clone(),
            None,
            WorkspaceRuntimeHttpAuth {
                verifier,
                runtime_id: RUNTIME.into(),
            },
        )
        .layer(middleware::from_fn(
            move |request: Request, next: middleware::Next| {
                let log = log.clone();
                async move {
                    // Record only method and path, never proof or claim headers.
                    log.lock()
                        .unwrap()
                        .push((request.method().clone(), request.uri().path().into()));
                    next.run(request).await
                }
            },
        ));
        let task = tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    let _ = stop.await;
                })
                .await
        });
        Self {
            runtime,
            identity,
            checkout_root,
            url,
            runtime_requests,
            shutdown,
            task,
        }
    }

    async fn finish(self) {
        self.shutdown.send(()).unwrap();
        tokio::time::timeout(WAIT, self.task)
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

async fn reply(request: RequestBuilder, status: StatusCode, case: &str) -> Value {
    let response = request
        .send()
        .await
        .unwrap_or_else(|_| panic!("{case}: HTTP transport"));
    assert_eq!(response.status(), status, "{case}");
    response
        .json()
        .await
        .unwrap_or_else(|_| panic!("{case}: invalid JSON response"))
}

struct LegacyApi<'a> {
    http: &'a Client,
    origin: &'a str,
    workspace: &'a str,
    owner_token: &'a str,
}

impl LegacyApi<'_> {
    fn collection(&self) -> String {
        format!(
            "{}/api/w/{}/working-directories",
            self.origin, self.workspace
        )
    }

    async fn create_workdir(&self, operation: &str, commit: &str) -> String {
        let result = reply(
            self.http
                .post(self.collection())
                .bearer_auth(self.owner_token)
                .json(&json!({
                    "runtime_id": RUNTIME, "repository_key": REPO, "selector": SELECTOR,
                    "operation_id": operation, "display_name": operation,
                })),
            StatusCode::CREATED,
            "legacy repository Workdir create",
        )
        .await;
        let item = &result["item"];
        assert_eq!(result["runtime_id"], RUNTIME);
        assert_eq!(item["creation_ref"], commit);
        assert_eq!(item["status"], "active");
        item["working_directory_id"].as_str().unwrap().into()
    }

    fn remove_workdir(&self, id: &str, operation: &str) -> RequestBuilder {
        self.http
            .delete(format!("{}/{id}", self.collection()))
            .bearer_auth(self.owner_token)
            .json(&json!({"operation_id": operation, "reason": "private import fixture cleanup"}))
    }

    async fn create_worker(&self, operation: &str) -> String {
        let result = reply(
            self.http.post(format!("{}/api/w/{}/workers", self.origin, self.workspace))
                .bearer_auth(self.owner_token).json(&json!({
                    "runtime_id": RUNTIME, "display_name": operation, "profile": "builtin:orchestrator",
                    "control_operation_id": operation, "initial_submit": [], "feature_connections": [],
                    "authorization": {"kind":"assignment", "assignment": {
                        "grants": [
                            {"kind":"namespace", "value":{"namespace":"filesystem", "keys":["filesystem.read"]}},
                            {"kind":"namespace", "value":{"namespace":"workdir", "keys":[
                                "workdir.read", "workdir.attach", "workdir.attachment.read", "workdir.attachment.list", "workdir.detach"
                            ]}},
                        ], "exclusions":[], "revoked":false,
                    }},
                })),
            StatusCode::OK,
            "legacy Worker create without initial submit",
        ).await;
        assert_eq!(result["runtime_id"], RUNTIME);
        result["worker_id"].as_str().unwrap().into()
    }

    async fn retire_worker(&self, worker: &str) {
        let runtime = format!(
            "{}/api/w/{}/runtimes/{RUNTIME}",
            self.origin, self.workspace
        );
        let stopped = reply(
            self.http
                .post(format!("{runtime}/workers/{worker}/stop"))
                .bearer_auth(self.owner_token)
                .json(&json!({"reason": "private retirement import fixture"})),
            StatusCode::OK,
            "legacy Worker stop before retirement",
        )
        .await;
        assert_eq!(stopped["state"], "accepted");

        let plan = reply(
            self.http
                .get(format!("{runtime}/cleanup-plan"))
                .bearer_auth(self.owner_token),
            StatusCode::OK,
            "legacy Runtime cleanup preview",
        )
        .await;
        assert_eq!(plan["workspace_id"], self.workspace);
        assert_eq!(plan["runtime_id"], RUNTIME);
        let target = plan["workers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|candidate| candidate["worker_id"] == worker)
            .expect("stopped Worker must appear in the legacy cleanup plan");
        assert!(target["blocking_reason"].is_null());
        assert!(target["removal_operation_id"].is_null());
        let target_id = target["target_id"].as_str().unwrap();
        let digest = plan["digest"].as_str().unwrap();

        // Submit the selected retirement once. An unconfirmed outcome is a
        // fixture failure, not permission to reissue the cleanup operation.
        let cleanup = reply(
            self.http
                .post(format!("{runtime}/cleanup-executions"))
                .bearer_auth(self.owner_token)
                .json(&json!({"expected_plan_digest": digest, "worker_target_ids": [target_id]})),
            StatusCode::OK,
            "legacy Runtime cleanup execution",
        )
        .await;
        let [result] = cleanup["results"].as_array().unwrap().as_slice() else {
            panic!("expected one legacy Worker cleanup result");
        };
        assert_eq!(result["target_id"], target_id);
        assert_eq!(result["status"], "deleted");
    }

    fn attachment_path(&self) -> String {
        format!("/api/w/{}/workers/self/workdir-attachments", self.workspace)
    }

    async fn attach(
        &self,
        runtime: &RuntimeFixture,
        worker: &str,
        id: &str,
        alias: &str,
    ) -> String {
        let result = reply(
            signed(
                self.http,
                self.origin,
                self.workspace,
                &runtime.identity,
                worker,
                Method::POST,
                &self.attachment_path(),
                Some(json!({"alias": alias, "working_directory_id": id})),
            ),
            StatusCode::OK,
            "legacy Runtime-signed Workdir attach",
        )
        .await;
        assert_eq!(result["attached"], true);
        assert_eq!(result["already_attached"], false);
        assert_eq!(result["working_directory_id"], id);
        assert_eq!(result["alias"], alias);
        let connection = result["connection_id"].as_str().unwrap();
        assert!(!connection.is_empty());
        connection.into()
    }
}

fn signed(
    http: &Client,
    origin: &str,
    workspace: &str,
    identity: &RuntimeIdentityMaterial,
    worker: &str,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> RequestBuilder {
    let bytes = body.map(|value| serde_json::to_vec(&value).unwrap());
    let proof = RuntimeRequestSourceSigner::from_identity(identity)
        .issue(
            origin,
            workspace,
            Some(worker),
            WORKSPACE_REQUEST_PERMISSION,
            method.as_str(),
            path,
            bytes.as_deref().unwrap_or_default(),
            chrono::Utc::now().timestamp(),
            60,
        )
        .unwrap();
    let request = http
        .request(method, format!("{origin}{path}"))
        .header(RUNTIME_REQUEST_SOURCE_PROOF_HEADER, proof);
    match bytes {
        Some(bytes) => request
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(bytes),
        None => request,
    }
}

fn archive(source: &Path, target: &Path) {
    let source = checked_sqlite(source);
    let mut target = Connection::open(target).unwrap();
    assert!(matches!(
        Backup::new(&source, &mut target).unwrap().step(-1).unwrap(),
        StepResult::Done
    ));
    let mode: String = target
        .query_row("PRAGMA journal_mode=DELETE", [], |r| r.get(0))
        .unwrap();
    assert_eq!(mode, "delete");
}

type Row = BTreeMap<String, Value>;
type Snapshot = BTreeMap<&'static str, Vec<Row>>;

fn sqlite_snapshot(path: &Path) -> Snapshot {
    let db = checked_sqlite(path);
    TABLES
        .iter()
        .chain(RETIREMENT_TABLES)
        .map(|&(table, _)| {
            let mut statement = db.prepare(&format!("SELECT * FROM {table}")).unwrap();
            let columns: Vec<_> = statement
                .column_names()
                .into_iter()
                .map(str::to_owned)
                .collect();
            let mut rows: Vec<Row> = statement
                .query_map([], |row| {
                    let mut object = Row::new();
                    for (i, name) in columns.iter().enumerate() {
                        let cell = match row.get_ref(i)? {
                            ValueRef::Null => Value::Null,
                            ValueRef::Integer(value)
                                if table == "workdir_removal_operations" && name == "retryable" =>
                            {
                                assert!(matches!(value, 0 | 1));
                                json!(value == 1)
                            }
                            ValueRef::Integer(value) => json!(value),
                            ValueRef::Text(value) => json!(std::str::from_utf8(value).unwrap()),
                            _ => panic!("unexpected SQLite storage type: {table}.{name}"),
                        };
                        object.insert(name.clone(), cell);
                    }
                    Ok(object)
                })
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            rows.sort_by_cached_key(|row| serde_json::to_string(row).unwrap());
            (table, rows)
        })
        .collect()
}

async fn compare_catalog(pg: &Config, expected: &Snapshot, workspace: &str, stage: &str) {
    let (mut db, connection) = pg.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    let tx = db
        .build_transaction()
        .isolation_level(IsolationLevel::RepeatableRead)
        .read_only(true)
        .start()
        .await
        .unwrap();
    tx.batch_execute("SET LOCAL statement_timeout = '5s'")
        .await
        .unwrap();
    let no_live_observation_table: bool = tx
        .query_one(
            "SELECT to_regclass('yoi_catalog.worker_registry_observations') IS NULL",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert!(
        no_live_observation_table,
        "{stage}: duplicate live observation table"
    );
    let native_removals: i64 = tx
        .query_one(
            "SELECT count(*) FROM yoi_catalog.worker_removal_operations",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(
        native_removals, 0,
        "{stage}: legacy retirement became native"
    );
    for &(table, destination) in TABLES.iter().chain(RETIREMENT_TABLES) {
        let mut actual: Vec<Row> = tx
            .query(
                &format!("SELECT row_to_json(r)::text FROM yoi_catalog.{destination} r"),
                &[],
            )
            .await
            .unwrap()
            .into_iter()
            .map(|row| serde_json::from_str(row.get::<_, &str>(0)).unwrap())
            .collect();
        actual.sort_by_cached_key(|row| serde_json::to_string(row).unwrap());
        let source = &expected[table];
        assert_eq!(actual.len(), source.len(), "{stage}: {table} row count");
        for (i, (new, old)) in actual.iter().zip(source).enumerate() {
            assert_eq!(new.len(), old.len(), "{stage}: {table} column count");
            for (column, value) in old {
                assert!(
                    new.get(column) == Some(value),
                    "{stage}: {table} row {} column {column} changed",
                    i + 1
                );
            }
        }
    }
    let quarantined: bool = tx
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM yoi_catalog.legacy_workspace_runtime_bindings
                       WHERE workspace_id=$1 AND runtime_id=$2)",
            &[&workspace, &RUNTIME],
        )
        .await
        .unwrap()
        .get(0);
    assert!(
        quarantined,
        "{stage}: legacy Runtime must remain quarantined"
    );
    tx.commit().await.unwrap();
    drop(db);
    driver.await.unwrap().unwrap();
}

fn check_retirement(snapshot: &Snapshot, workspace: &str, worker: Option<&str>) {
    let Some(worker) = worker else {
        for &(table, _) in RETIREMENT_TABLES {
            assert!(snapshot[table].is_empty(), "no-Worker control: {table}");
        }
        return;
    };
    let [plan] = snapshot["worker_removal_operations"].as_slice() else {
        panic!("expected one saved legacy Worker retirement operation");
    };
    assert_eq!(plan["workspace_id"], workspace);
    assert_eq!(plan["runtime_id"], RUNTIME);
    assert_eq!(plan["worker_id"], worker);
    assert_eq!(plan["state"], "succeeded");
    assert!(plan["operation_id"].is_string());
    assert!(plan["plan_id"].is_string());

    // The ordinary default policy archives the Session and tombstones the
    // Worker. Diagnostics are purged, and this fixture grants no observer.
    for table in [
        "worker_retention_audit_events",
        "worker_session_archives",
        "worker_tombstones",
    ] {
        let [row] = snapshot[table].as_slice() else {
            panic!("expected one legacy retirement row in {table}");
        };
        assert_eq!(row["workspace_id"], workspace);
        assert_eq!(row["operation_id"], plan["operation_id"]);
        if table == "worker_retention_audit_events" {
            assert_eq!(row["event_kind"], "worker_removed");
        } else {
            assert_eq!(row["runtime_id"], RUNTIME);
            assert_eq!(row["worker_id"], worker);
            assert!(row["archive_id"].is_string());
            assert_eq!(row["archive_id"], plan["archive_id"]);
        }
    }
    assert!(snapshot["worker_diagnostics_archives"].is_empty());
    assert!(snapshot["worker_session_archive_observe_grants"].is_empty());
}

struct Workdirs {
    occupied: String,
    released: String,
    removed: String,
    uncertain: String,
}

async fn check_inventory(
    api: &LegacyApi<'_>,
    ids: &Workdirs,
    worker: Option<&str>,
    commit: &str,
    source: bool,
) -> [Value; 3] {
    let collection = api.collection();
    let list = reply(
        api.http.get(&collection).bearer_auth(api.owner_token),
        StatusCode::OK,
        "list repository Workdirs",
    )
    .await;
    assert_eq!(list["workspace_id"], api.workspace);
    let items = list["items"].as_array().unwrap();
    assert_eq!(items.len(), 3);
    let occupancy = [
        (&ids.occupied, worker),
        (&ids.released, None),
        (&ids.uncertain, None),
    ]
    .map(|(id, occupant)| {
        let item = items
            .iter()
            .find(|item| item["working_directory_id"] == id.as_str())
            .unwrap();
        assert_eq!(item["source"]["repository_key"], REPO);
        assert_eq!(item["creation_selector"], SELECTOR);
        assert_eq!(item["creation_ref"], commit);
        let occupied_by = &item["occupied_by"];
        if let Some(worker) = occupant {
            assert_eq!(occupied_by["runtime_id"], RUNTIME);
            assert_eq!(occupied_by["worker_id"], worker);
            assert_eq!(occupied_by["display_name"], WORKER_NAME);
            assert!(occupied_by["linked_at"].is_string());
        } else {
            assert!(occupied_by.is_null(), "{id} must be unoccupied");
        }
        occupied_by.clone()
    });
    if source {
        reply(
            api.http
                .get(format!("{collection}/{}", ids.removed))
                .bearer_auth(api.owner_token),
            StatusCode::BAD_REQUEST,
            "completed removal does not recreate the registry row",
        )
        .await;
    } else {
        let denied = api.http.get(&collection).send().await.unwrap();
        assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
        // Live detail requires a selected Runtime. Inventory is a catalog
        // read only, and must not promote old authority even for the owner.
        let denied = api
            .http
            .get(format!("{collection}/{}", ids.occupied))
            .bearer_auth(api.owner_token)
            .send()
            .await
            .unwrap();
        assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    }
    occupancy
}

async fn check_historical_worker(api: &LegacyApi<'_>, worker: &str, stage: &str) {
    let list = reply(
        api.http
            .get(format!("{}/api/w/{}/workers", api.origin, api.workspace))
            .bearer_auth(api.owner_token),
        StatusCode::OK,
        stage,
    )
    .await;
    assert_eq!(list["workspace_id"], api.workspace);
    let [item] = list["items"].as_array().unwrap().as_slice() else {
        panic!("{stage}: expected one historical Worker");
    };
    assert_eq!(item["runtime_id"], RUNTIME);
    assert_eq!(item["worker_id"], worker);
    assert_eq!(item["display_name"], WORKER_NAME);
    assert_eq!(item["state"], "unavailable");
    assert_eq!(item["availability"], "unavailable");
    // The last lifecycle may still be carried as history, but must not supply
    // current Worker state, controls, or a restore fence.
    for field in [
        "worker_state",
        "controls",
        "restore_observation_token",
        "workdir_attachments",
    ] {
        assert!(
            item.get(field).is_none(),
            "{stage}: historical Worker exposed {field}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn product_sqlite_workdir_operations_survive_postgres_restart() {
    exercise_legacy_workdirs(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn product_sqlite_workdir_attach_detach_and_worker_observation_survive_postgres_restart() {
    exercise_legacy_workdirs(true).await;
}

async fn exercise_legacy_workdirs(with_worker: bool) {
    let allocation_root = PathBuf::from(
        std::env::var_os("YOI_RUNTIME_DIR")
            .expect("point YOI_RUNTIME_DIR at a private temporary directory"),
    );
    assert!(allocation_root.is_absolute() && allocation_root.is_dir());
    let product = Product::new();
    let mut legacy_product = Product::new();
    if let Some(binary) = std::env::var_os("YOI_E2E_LEGACY_WORKDIR_SERVER_BIN") {
        legacy_product.historical_legacy_cli = true;
        legacy_product.binary =
            fs::canonicalize(binary).expect("resolve legacy Workdir Server binary");
    }
    let legacy = Legacy::new();
    let home = legacy.fixture.root().join("source-data");
    let source_db = legacy_db(&home);
    let (repo, commit) = private_repository(legacy.fixture.root());
    let owner = legacy
        .command(
            &legacy_product,
            &home,
            &[
                "hosting-admin",
                "--database",
                source_db.to_str().unwrap(),
                "--handle",
                "legacy-workdir-owner",
                "--create-user",
            ],
        )
        .collect_private_output(WAIT)
        .unwrap();
    assert!(owner.status.success(), "legacy owner setup");
    let owner: Value = serde_json::from_slice(&owner.stdout).expect("owner receipt");
    let token = owner["access_token"].as_str().unwrap();
    let account = owner["user"]["account_id"].as_str().unwrap();
    let http = Client::builder()
        .timeout(WAIT)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .build()
        .unwrap();
    let old = legacy.serve(&legacy_product, &home, &http).await;
    let created = reply(http.post(format!("{}{WORKSPACES}", old.url)).bearer_auth(token).json(&json!({
        "operation_key": "legacy-workdir-workspace", "display_name": "Isolated legacy Workdir fixture",
        "repository": {"repository_key": REPO, "uri": repo.to_str().unwrap(), "default_ref": SELECTOR},
    })), StatusCode::CREATED, "legacy Workspace and local repository create").await;
    let workspace = created["workspace"]["workspace_id"].as_str().unwrap();
    let ticket = reply(
        http.post(super::workspace_import::ticket_collection(
            &old.url, workspace,
        ))
        .bearer_auth(token)
        .json(&json!({
            "title": "Workdir fixture", "body": "Synthetic archive admission control",
            "kind": "task", "priority": "P2", "workflow_state": "open",
            "labels": [], "risk_flags": [],
            "targets": [{"repository_key": REPO, "ref_selector": SELECTOR, "access": "read_write"}],
        })),
        StatusCode::OK,
        "legacy Ticket targeting the Workdir repository",
    )
    .await;
    assert_eq!(ticket["resource_key"], "T-1");
    let runtime = RuntimeFixture::start(
        &legacy.fixture.root().join("runtime"),
        &source_db,
        workspace,
        &old.url,
    )
    .await;
    let registration = reply(
        http.post(format!("{}/api/w/{workspace}/runtimes", old.url)).bearer_auth(token).json(&json!({
            "public_bundle": {"identity_id": RUNTIME, "public_key": runtime.identity.public_key},
            "display_name": "Private Workdir Runtime", "endpoint": runtime.url,
        })), StatusCode::CREATED, "legacy Runtime registration",
    ).await;
    assert_eq!(registration["runtime_id"], RUNTIME);
    let api = LegacyApi {
        http: &http,
        origin: &old.url,
        workspace,
        owner_token: token,
    };
    // The attachment subject must survive with its occupied Workdir and
    // revocation evidence intact. Retire a separate, unattached Worker in
    // the same Workspace and archive, using only the legacy product routes.
    let retired_worker = if with_worker {
        let worker = api.create_worker(RETIRED_WORKER_NAME).await;
        api.retire_worker(&worker).await;
        Some(worker)
    } else {
        None
    };
    let ids = Workdirs {
        occupied: api.create_workdir("legacy-workdir-occupied", &commit).await,
        released: api.create_workdir("legacy-workdir-released", &commit).await,
        removed: api.create_workdir("legacy-workdir-removed", &commit).await,
        uncertain: api
            .create_workdir("legacy-workdir-uncertain", &commit)
            .await,
    };
    for id in [&ids.occupied, &ids.released, &ids.removed, &ids.uncertain] {
        assert_eq!(
            fs::read(runtime.checkout_root.join(id).join("checkout").join(MARKER)).unwrap(),
            CONTENTS
        );
    }

    let worker_links = if with_worker {
        let worker = api.create_worker(WORKER_NAME).await;
        let path = api.attachment_path();
        let released_connection = api
            .attach(&runtime, &worker, &ids.released, "released")
            .await;
        let detached = reply(
            signed(
                &http,
                &old.url,
                workspace,
                &runtime.identity,
                &worker,
                Method::DELETE,
                &format!("{path}/released?expected_connection_id={released_connection}"),
                None,
            ),
            StatusCode::OK,
            "legacy conditional Workdir detach",
        )
        .await;
        assert_eq!(detached["attached"], false);
        assert_eq!(detached["working_directory_id"], ids.released);
        assert_eq!(detached["alias"], "released");
        assert_eq!(detached["connection_id"], released_connection);
        let occupied_connection = api
            .attach(&runtime, &worker, &ids.occupied, "occupied")
            .await;
        assert_ne!(released_connection, occupied_connection);
        let list = reply(
            signed(
                &http,
                &old.url,
                workspace,
                &runtime.identity,
                &worker,
                Method::GET,
                &path,
                None,
            ),
            StatusCode::OK,
            "legacy Worker sees only its live attachment",
        )
        .await;
        let [link] = list["items"].as_array().unwrap().as_slice() else {
            panic!("expected one active link");
        };
        assert_eq!(link["connection_id"], occupied_connection);
        assert_eq!(link["working_directory_id"], ids.occupied);

        Some((worker, released_connection, occupied_connection))
    } else {
        None
    };
    let worker = worker_links.as_ref().map(|(worker, _, _)| worker.as_str());

    let removal = reply(
        api.remove_workdir(&ids.removed, REMOVE),
        StatusCode::OK,
        "legacy Workdir removal",
    )
    .await;
    assert_eq!(removal["working_directory_id"], ids.removed);
    assert_eq!(removal["disposition"], "removed");
    assert!(!runtime.checkout_root.join(&ids.removed).exists());

    // Force the legacy completion transaction to roll back after the provider
    // deletes the checkout. Remove only the injector, never resend the DELETE.
    {
        let db = Connection::open(&source_db).unwrap();
        db.execute_batch(
            "CREATE TRIGGER fixture_refuse_remove_completion
            BEFORE UPDATE OF state ON workdir_removal_operations
            WHEN NEW.state='completed'
            BEGIN SELECT RAISE(ABORT, 'fixture removal completion fault'); END;",
        )
        .unwrap();
    }
    let response = api
        .remove_workdir(&ids.uncertain, UNCERTAIN_REMOVE)
        .send()
        .await
        .unwrap();
    assert!(
        response.status().is_server_error(),
        "uncertain legacy completion: {}",
        response.status()
    );
    assert!(!runtime.checkout_root.join(&ids.uncertain).exists());
    let source_occupancy = check_inventory(&api, &ids, worker, &commit, true).await;
    old.fence(false).await;
    Connection::open(&source_db)
        .unwrap()
        .execute_batch("DROP TRIGGER fixture_refuse_remove_completion")
        .unwrap();

    // Exercise the real Host revocation store boundary while the source is
    // stopped; there is no public grant-revocation endpoint in this fixture.
    {
        let store = SqliteWorkspaceStore::open(&source_db).unwrap();
        if let Some(worker) = worker {
            let grant = store
                .core_worker_execution_grant(workspace, RUNTIME, worker)
                .unwrap()
                .unwrap();
            store
                .revoke_core_worker_execution_grant(workspace, account, &grant.grant_id, REVOKE)
                .unwrap();
            assert!(matches!(
                store.reserve_worker_workdir_attachment(
                    workspace,
                    &ids.occupied,
                    "fixture-competing-reservation",
                    &chrono::Utc::now().to_rfc3339(),
                ),
                Err(yoi_workspace_server::Error::WorkdirAttachmentConflict(_)),
            ));
        }
        // Simulate the original reservation checkpoint without sending a launch.
        store
            .reserve_worker_workdir_attachment(
                workspace,
                &ids.released,
                "fixture-interrupted-attachment",
                &chrono::Utc::now().to_rfc3339(),
            )
            .unwrap();
    }
    let observed = sqlite_snapshot(&source_db);
    check_retirement(&observed, workspace, retired_worker.as_deref());
    assert_eq!(observed["workdir_registry"].len(), 3);
    assert_eq!(observed["workdir_create_operations"].len(), 4);
    assert!(
        observed["workdir_create_operations"]
            .iter()
            .all(|row| row["state"] == "succeeded")
    );
    let links = &observed["worker_workdir_links"];
    let observations = &observed["worker_registry_observations"];
    let grants = &observed["core_worker_execution_grants"];
    let revocations = &observed["core_worker_grant_revocations"];
    assert_eq!(links.len(), if with_worker { 2 } else { 0 });
    for rows in [observations, revocations] {
        assert_eq!(rows.len(), if with_worker { 1 } else { 0 });
    }
    assert_eq!(grants.len(), if with_worker { 2 } else { 0 });
    if let Some((worker, released_connection, occupied_connection)) = &worker_links {
        let observation = &observations[0];
        assert_eq!(observation["workspace_id"], workspace);
        assert_eq!(observation["runtime_id"], RUNTIME);
        assert_eq!(observation["worker_id"], worker.as_str());
        assert!(observation["observed_at"].is_string());
        // Shutdown may leave the observation unavailable; preserve exactly the
        // saved availability, timestamp and any retained payload, not a live view.
        if observation["availability"] == "observed" {
            assert!(observation["worker_json"].is_string());
        }
        let grant = grants
            .iter()
            .find(|row| row["worker_id"] == worker.as_str())
            .expect("attachment Worker's saved grant");
        assert_eq!(grant["workspace_id"], workspace);
        assert_eq!(grant["runtime_id"], RUNTIME);
        assert_eq!(grant["worker_id"], worker.as_str());
        assert_eq!(grant["revoked"], 1);
        let revocation = &revocations[0];
        assert_eq!(revocation["workspace_id"], workspace);
        assert_eq!(revocation["grant_id"], grant["grant_id"]);
        assert_eq!(revocation["actor_account_id"], account);
        assert_eq!(revocation["operation_key"], REVOKE);
        for (id, connection, alias, active) in [
            (&ids.occupied, occupied_connection, "occupied", true),
            (&ids.released, released_connection, "released", false),
        ] {
            let row = links
                .iter()
                .find(|row| row["connection_id"] == connection.as_str())
                .unwrap();
            assert_eq!(row["workspace_id"], workspace);
            assert_eq!(row["runtime_id"], RUNTIME);
            assert_eq!(row["worker_id"], worker.as_str());
            assert_eq!(row["workdir_id"], id.as_str());
            assert_eq!(row["alias"], alias);
            assert_eq!(row["unlinked_at"].is_null(), active);
            assert!(row["capabilities"].is_string());
        }
    }
    let removals = &observed["workdir_removal_operations"];
    assert_eq!(removals.len(), 2);
    let completed = removals
        .iter()
        .find(|row| row["workdir_id"] == ids.removed)
        .unwrap();
    assert_eq!(completed["state"], "completed");
    assert_eq!(completed["workdir_id"], ids.removed);
    let uncertain = removals
        .iter()
        .find(|row| row["workdir_id"] == ids.uncertain)
        .unwrap();
    assert_eq!(uncertain["state"], "pending");
    assert_eq!(uncertain["workdir_id"], ids.uncertain);
    assert!(uncertain["attempt_id"].is_string());
    assert!(uncertain["completed_at"].is_null());

    let runtime_requests = runtime.runtime_requests.lock().unwrap().clone();
    if let Some(worker) = &retired_worker {
        let execute = format!("/v1/workers/{worker}/retention/execute");
        assert_eq!(
            runtime_requests
                .iter()
                .filter(|(method, path)| *method == Method::POST && path == &execute)
                .count(),
            1,
            "ordinary legacy retirement must dispatch exactly once"
        );
    }
    for id in [&ids.removed, &ids.uncertain] {
        assert_eq!(
            runtime_requests
                .iter()
                .filter(|(method, path)| *method == Method::DELETE
                    && path == &format!("/v1/working-directories/{id}"))
                .count(),
            1
        );
    }
    let backup = legacy.fixture.root().join("workdir-archive.db");
    archive(&source_db, &backup);
    fs::rename(&home, legacy.fixture.root().join("parked-source-data")).unwrap();
    let preserved_archive = sqlite_snapshot(&backup);
    assert!(
        preserved_archive == observed,
        "SQLite backup changed Workdir or Worker evidence"
    );
    let digest = Sha256::digest(fs::read(&backup).unwrap());
    let mut cluster = PgFixture::start().await;
    let pg = cluster.config();
    PostgresCatalog::import_synthetic_sqlite_workspace(&backup, endpoint(&pg))
        .await
        .unwrap();
    PostgresCatalog::verify_synthetic_sqlite_workspace(&backup, endpoint(&pg))
        .await
        .unwrap();
    compare_catalog(&pg, &preserved_archive, workspace, "before admission").await;
    let config = product.config("workdir-import.toml", &pg, CATALOG_ID);
    for stage in ["after first startup", "after restart"] {
        let server = Listener::ready(product.serve(&config, false), &http).await;
        let api = LegacyApi {
            http: &http,
            origin: &server.url,
            workspace,
            owner_token: token,
        };
        let occupancy = check_inventory(&api, &ids, worker, &commit, false).await;
        assert_eq!(occupancy, source_occupancy, "{stage}: Workdir occupancy");
        if let Some(worker) = worker {
            check_historical_worker(&api, worker, stage).await;
        }
        // Freshly issued for this audience, not a replay from SQLite. The
        // archived Runtime key cannot authenticate even for its actual Worker.
        let response = signed(
            &http,
            &server.url,
            workspace,
            &runtime.identity,
            worker.unwrap_or("unregistered-synthetic-worker"),
            Method::GET,
            &format!("/api/w/{workspace}/tickets/T-1/parent"),
            None,
        )
        .send()
        .await
        .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "{stage}: old Runtime key"
        );
        compare_catalog(&pg, &preserved_archive, workspace, stage).await;
        server.fence(false).await;
        assert!(
            runtime.runtime_requests.lock().unwrap().as_slice() == runtime_requests.as_slice(),
            "{stage}: Server contacted the quarantined Runtime"
        );
    }
    assert!(
        runtime.runtime_requests.lock().unwrap().as_slice() == runtime_requests.as_slice(),
        "conversion or restart contacted the quarantined Runtime"
    );
    assert!(!home.exists());
    assert_eq!(Sha256::digest(fs::read(&backup).unwrap()), digest);
    runtime.finish().await;
    cluster.stop();
    legacy_product.finish();
    product.finish();
}
