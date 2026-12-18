//! Real yoi-server processes, not an in-process router or fixture HTTP service.
//! Supply the already built validation binary in YOI_E2E_SERVER_BIN and run
//! with the pinned local PostgreSQL distribution on PATH. No implicit build.

#![cfg(unix)]

#[path = "../../../crates/workspace-server/src/worker_source/runtime_request/pg_fixture.rs"]
mod pg_fixture;

use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

use pg_fixture::PgFixture;
use reqwest::{Client, RequestBuilder, StatusCode};
use serde_json::{Value, json};
use tokio_postgres::{Config, NoTls, config::Host};
use yoi_e2e::{ProcessFixture, ProductCliProcess};
use yoi_workspace_server::auth::token_hash;

const WAIT: Duration = Duration::from_secs(12);
const CATALOG_ID: &str = "45459a6e-4424-47c6-a0a5-3b90c5af975e";
const CURRENT_CATALOG_VERSION: i32 = 3;
const UNKNOWN_CATALOG_VERSION: i32 = 4;
const ACCESS: &str = "/api/hosting/access";
const WORKSPACES: &str = "/api/workspaces";

struct Product {
    fixture: ProcessFixture,
    binary: PathBuf,
    sqlite_barrier: PathBuf,
}

impl Product {
    fn new() -> Self {
        let fixture = ProcessFixture::new("pg-catalog").unwrap();
        let binary = fs::canonicalize(
            std::env::var_os("YOI_E2E_SERVER_BIN")
                .expect("supply an existing yoi-server validation binary"),
        )
        .unwrap();
        // A regular file where XDG_DATA_HOME must be a directory. Neither an
        // existing nor a newly created shared SQLite database can be opened.
        let sqlite_barrier = fixture.root().join("not-a-data-directory");
        fs::write(&sqlite_barrier, b"no shared SQLite").unwrap();
        Self {
            fixture,
            binary,
            sqlite_barrier,
        }
    }

    fn signing_material_dir(&self, id: &str) -> PathBuf {
        self.fixture
            .root()
            .canonicalize()
            .unwrap()
            .join("signing-material")
            .join(id)
    }

    fn config(&self, filename: &str, pg: &Config, id: &str) -> PathBuf {
        let [Host::Unix(socket)] = pg.get_hosts() else {
            panic!("expected fixture socket");
        };
        let path = self.fixture.root().join(filename);
        let document = toml::Table::from_iter([
            (
                "socket_dir".to_string(),
                toml::Value::String(socket.to_str().unwrap().into()),
            ),
            (
                "port".to_string(),
                toml::Value::Integer(i64::from(pg.get_ports()[0])),
            ),
            (
                "database".to_string(),
                toml::Value::String(pg.get_dbname().unwrap().into()),
            ),
            (
                "user".to_string(),
                toml::Value::String(pg.get_user().unwrap().into()),
            ),
            ("catalog_id".to_string(), toml::Value::String(id.into())),
            (
                "signing_material_dir".to_string(),
                toml::Value::String(self.signing_material_dir(id).to_str().unwrap().into()),
            ),
        ]);
        fs::write(&path, document.to_string()).unwrap();
        path
    }

    fn command(&self, args: &[&str]) -> ProductCliProcess {
        self.fixture
            .spawn_private_product(&self.binary, args, &self.sqlite_barrier)
            .unwrap()
    }

    fn serve(&self, config: &Path, initialize: bool) -> ProductCliProcess {
        let mut args = vec![
            "serve",
            "--listen",
            "127.0.0.1:0",
            "--catalog-validation",
            config.to_str().unwrap(),
        ];
        if initialize {
            args.push("--initialize-empty-catalog");
        }
        self.command(&args)
    }

    fn hosting_admin(&self, config: &Path, handle: &str) -> Value {
        let output = self
            .command(&[
                "hosting-admin",
                "--catalog-validation",
                config.to_str().unwrap(),
                "--handle",
                handle,
                "--create-user",
            ])
            .collect_private_output(WAIT)
            .unwrap();
        assert!(output.status.success(), "hosting-admin failed for {handle}");
        let json: Value =
            serde_json::from_slice(&output.stdout).expect("expected hosting-admin JSON");
        assert_eq!(json["hosting_admin"], true);
        json
    }

    fn refused(&self, process: ProductCliProcess, reason: &str) {
        let output = process.collect_private_output(WAIT).unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert!(
            output.stdout.is_empty(),
            "a rejected command must not publish a result"
        );
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(reason),
            "missing expected rejection: {reason}"
        );
        assert!(!String::from_utf8_lossy(&output.stderr).contains("catalog listening"));
    }

    fn finish(self) {
        assert_eq!(fs::read(&self.sqlite_barrier).unwrap(), b"no shared SQLite");
        for child in fs::read_dir(self.fixture.root()).unwrap() {
            assert_no_sqlite(&child.unwrap().path());
        }
        self.fixture.cleanup().unwrap();
    }
}

fn assert_no_sqlite(path: &Path) {
    assert!(
        !path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("server.db")
    );
    if path.is_dir() {
        for child in fs::read_dir(path).unwrap() {
            assert_no_sqlite(&child.unwrap().path());
        }
    }
}

async fn ready(child: &ProductCliProcess, http: &Client) -> String {
    let url = child
        .wait_for_address("catalog listening on ", WAIT)
        .unwrap();
    let url = format!("http://{url}");
    let response = http.get(format!("{url}/health")).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    url
}

async fn workspace_json(request: RequestBuilder, expected_status: StatusCode) -> Value {
    let response = request.send().await.unwrap();
    let status = response.status();
    assert_eq!(status, expected_status);
    response.json().await.unwrap()
}

async fn assert_workspace_catalog(http: &Client, url: &str, token: &str, expected: &[&Value]) {
    let body = workspace_json(
        http.get(format!("{url}{WORKSPACES}")).bearer_auth(token),
        StatusCode::OK,
    )
    .await;
    let items = body.as_array().expect("expected a Workspace summary array");
    assert_eq!(items.len(), expected.len(), "unexpected catalog: {body}");
    for workspace in expected {
        assert!(items.contains(workspace), "missing Workspace: {workspace}");
    }
}

async fn last_used(db: &tokio_postgres::Client, hash: &str) -> Option<String> {
    db.query_one(
        "SELECT last_used_at FROM yoi_catalog.api_tokens WHERE token_hash = $1",
        &[&hash],
    )
    .await
    .unwrap()
    .get(0)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn product_bootstrap_and_restart_authenticate_against_one_catalog() {
    let mut pg = PgFixture::start().await;
    let pg_config = pg.config();
    let (db, connection) = pg_config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    let product = Product::new();
    let config = product.config("catalog.toml", &pg_config, CATALOG_ID);
    let path = config.to_str().unwrap();
    let http = Client::builder()
        .timeout(WAIT)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();

    product.refused(product.serve(&config, false), "not initialized");
    product.refused(
        product.command(&[
            "hosting-admin",
            "--catalog-validation",
            path,
            "--handle",
            "first-admin",
            "--create-user",
        ]),
        "not initialized",
    );
    let first = product.serve(&config, true);
    ready(&first, &http).await;
    let admin = product.hosting_admin(&config, "first-admin");
    let token = admin["access_token"].as_str().unwrap();
    let expiry = admin["expires_at"].as_str().unwrap();
    let user = admin["user"]["user_id"].as_str().unwrap();
    let hash = token_hash(token);
    first.shutdown().unwrap();
    assert!(last_used(&db, &hash).await.is_none());

    let second = product.serve(&config, false);
    let url = ready(&second, &http).await;
    let response = http
        .get(format!("{url}{ACCESS}"))
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()[reqwest::header::CACHE_CONTROL],
        "no-store"
    );
    assert_eq!(response.json::<Value>().await.unwrap()["is_admin"], true);
    let observed_use = last_used(&db, &hash).await;
    assert!(observed_use.is_some());

    // The credential and its usage UPDATE are valid, but the role query fails.
    // No success or durable usage may escape that transaction.
    db.batch_execute("ALTER TABLE yoi_catalog.hosting_administrators RENAME TO unavailable_roles")
        .await
        .unwrap();
    let response = http
        .get(format!("{url}{ACCESS}"))
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(last_used(&db, &hash).await, observed_use);
    db.batch_execute("ALTER TABLE yoi_catalog.unavailable_roles RENAME TO hosting_administrators")
        .await
        .unwrap();
    // Existing browser credential follows the same live role check and does
    // not count as a use of the bearer. No session-issuance API is mounted.
    let cookie = "yoi_workspace_session=fixture-session";
    let session_hash = token_hash("fixture-session");
    db.execute(
        "INSERT INTO yoi_catalog.browser_sessions VALUES ('fixture', $1, $2, 'fixture', $3, NULL)",
        &[&session_hash, &user, &expiry],
    )
    .await
    .unwrap();
    let response = http
        .get(format!("{url}{ACCESS}"))
        .header(reqwest::header::COOKIE, cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.json::<Value>().await.unwrap()["is_admin"], true);

    db.execute("UPDATE yoi_catalog.api_tokens SET expires_at = '2000-01-01T00:00:00Z' WHERE token_hash = $1", &[&hash]).await.unwrap();
    let response = http
        .get(format!("{url}{ACCESS}"))
        .header(reqwest::header::COOKIE, cookie)
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    db.execute("UPDATE yoi_catalog.api_tokens SET expires_at = $2, revoked_at = 'fixture' WHERE token_hash = $1", &[&hash, &expiry]).await.unwrap();
    let response = http
        .get(format!("{url}{ACCESS}"))
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(last_used(&db, &hash).await, observed_use);

    db.execute(
        "DELETE FROM yoi_catalog.hosting_administrators WHERE user_id = $1",
        &[&user],
    )
    .await
    .unwrap();
    let response = http
        .get(format!("{url}{ACCESS}"))
        .header(reqwest::header::COOKIE, cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.json::<Value>().await.unwrap()["is_admin"], false);
    let response = http
        .get(format!("{url}/api/hosting/settings"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    second.shutdown().unwrap();
    drop(db);
    driver.abort();
    pg.stop();
    product.finish();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn product_creates_and_lists_workspaces_across_restart() {
    let mut pg = PgFixture::start().await;
    let pg_config = pg.config();
    let (db, connection) = pg_config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    let product = Product::new();
    let config = product.config("catalog.toml", &pg_config, CATALOG_ID);
    let http = Client::builder()
        .timeout(WAIT)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();

    let first = product.serve(&config, true);
    let url = ready(&first, &http).await;
    let endpoint = format!("{url}{WORKSPACES}");
    assert_eq!(
        workspace_json(http.get(&endpoint), StatusCode::OK).await,
        json!([])
    );

    let admin = product.hosting_admin(&config, "catalog-admin");
    let owner = product.hosting_admin(&config, "catalog-owner");
    let member = product.hosting_admin(&config, "catalog-member");
    let nonmember = product.hosting_admin(&config, "catalog-nonmember");
    // Provision fixture credentials using the existing CLI, then keep only the
    // separate administrator's hosting role. Hosting is not Workspace access.
    for ordinary in [&owner, &member, &nonmember] {
        let user_id = ordinary["user"]["user_id"].as_str().unwrap();
        assert_eq!(
            db.execute(
                "DELETE FROM yoi_catalog.hosting_administrators WHERE user_id = $1",
                &[&user_id],
            )
            .await
            .unwrap(),
            1
        );
    }
    let owner_token = owner["access_token"].as_str().unwrap();
    let owner_id = owner["user"]["account_id"].as_str().unwrap();
    let member_id = member["user"]["account_id"].as_str().unwrap();
    let requests = [
        json!({
            "operation_key": "create-empty-workspace",
            "display_name": "Empty Workspace"
        }),
        json!({
            "operation_key": "create-repository-workspace",
            "display_name": "Workspace with Repository",
            "repository": {
                "repository_key": "fixture",
                "uri": "https://example.invalid/catalog-fixture.git",
                "default_ref": "develop"
            }
        }),
    ];
    let anonymous_create = http
        .post(&endpoint)
        .json(&requests[0])
        .send()
        .await
        .unwrap();
    assert_eq!(anonymous_create.status(), StatusCode::FORBIDDEN);
    assert_workspace_catalog(&http, &url, owner_token, &[]).await;

    let mut created = Vec::new();
    for request in &requests {
        let response = workspace_json(
            http.post(&endpoint).bearer_auth(owner_token).json(request),
            StatusCode::CREATED,
        )
        .await;
        assert_eq!(response["replayed"], false);
        assert_eq!(response["workspace"]["owner_account_id"], owner_id);
        assert_eq!(
            response["workspace"]["display_name"],
            request["display_name"]
        );
        assert_eq!(response["workspace"]["state"], "active");
        assert!(!response["request_fingerprint"].as_str().unwrap().is_empty());
        created.push(response);
    }
    let empty = &created[0]["workspace"];
    let with_repository = &created[1]["workspace"];
    let repository = &created[1]["repository"];
    let workspace_id = with_repository["workspace_id"].as_str().unwrap();
    assert_ne!(empty["workspace_id"].as_str().unwrap(), workspace_id);
    assert_eq!(created[0].get("repository"), Some(&Value::Null));
    assert_eq!(repository["workspace_id"], workspace_id);
    assert_eq!(repository["repository_key"], "fixture");
    assert_eq!(
        repository["source"]["uri"],
        requests[1]["repository"]["uri"]
    );
    assert_eq!(repository["default_ref"], "develop");
    assert_workspace_catalog(&http, &url, owner_token, &[empty, with_repository]).await;
    db.execute(
        "INSERT INTO yoi_catalog.workspace_members (workspace_id, account_id, membership_key)
         VALUES ($1, $2, 'fixture-membership')",
        &[&workspace_id, &member_id],
    )
    .await
    .unwrap();
    first.shutdown().unwrap();

    // A real Workspace is not itself an unsupported startup target. Its live
    // external Runtime is; ensure that distinction before normal restart.
    db.execute(
        "INSERT INTO yoi_catalog.workspace_runtime_bindings VALUES
         ($1, 'fixture-runtime', 'Fixture Runtime', 'http://127.0.0.1:101',
          'fixture-key', 'fixture-fingerprint', 'fixture-binding', 'workspace_identity', '1', '1', NULL)",
        &[&workspace_id],
    ).await.unwrap();
    product.refused(
        product.serve(&config, false),
        "PostgreSQL Workspace Runtime startup is not available",
    );
    assert_eq!(
        db.execute(
            "UPDATE yoi_catalog.workspace_runtime_bindings SET revoked_at = '2', updated_at = '2'
         WHERE workspace_id = $1 AND runtime_id = 'fixture-runtime' AND revoked_at IS NULL",
            &[&workspace_id],
        )
        .await
        .unwrap(),
        1
    );

    let restarted = product.serve(&config, false);
    let url = ready(&restarted, &http).await;
    let endpoint = format!("{url}{WORKSPACES}");
    assert_workspace_catalog(&http, &url, owner_token, &[empty, with_repository]).await;
    assert_workspace_catalog(
        &http,
        &url,
        member["access_token"].as_str().unwrap(),
        &[with_repository],
    )
    .await;
    for unrelated in [&nonmember, &admin] {
        assert_workspace_catalog(
            &http,
            &url,
            unrelated["access_token"].as_str().unwrap(),
            &[],
        )
        .await;
    }
    let response = http.get(&endpoint).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    let mut conflict = requests[1].clone();
    conflict["repository"]["uri"] = json!("https://example.invalid/different.git");
    let error = workspace_json(
        http.post(&endpoint)
            .bearer_auth(owner_token)
            .json(&conflict),
        StatusCode::CONFLICT,
    )
    .await;
    assert_eq!(error["error"], "Conflict");
    for (request, original) in requests.iter().zip(&created) {
        let replay = workspace_json(
            http.post(&endpoint).bearer_auth(owner_token).json(request),
            StatusCode::OK,
        )
        .await;
        let mut expected = original.clone();
        expected["replayed"] = json!(true);
        assert_eq!(replay, expected);
    }
    assert_workspace_catalog(&http, &url, owner_token, &[empty, with_repository]).await;

    restarted.shutdown().unwrap();
    drop(db);
    driver.abort();
    pg.stop();
    product.finish();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn product_refuses_wrong_endpoint_version_and_unexecutable_recovery() {
    let mut pg = PgFixture::start().await;
    let pg_config = pg.config();
    let (db, connection) = pg_config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    let product = Product::new();
    let config = product.config("catalog.toml", &pg_config, CATALOG_ID);
    let path = config.to_str().unwrap();
    let http = Client::builder().timeout(WAIT).no_proxy().build().unwrap();
    let malformed = product.fixture.root().join("malformed.toml");
    fs::write(&malformed, "database = 42").unwrap();
    product.refused(
        product.serve(&malformed, true),
        "invalid catalog validation configuration",
    );
    product.refused(
        product.command(&[
            "serve",
            "--listen",
            "0.0.0.0:0",
            "--catalog-validation",
            path,
            "--initialize-empty-catalog",
        ]),
        "loopback",
    );

    let first = product.serve(&config, true);
    ready(&first, &http).await;
    first.shutdown().unwrap();
    product.refused(product.serve(&config, true), "empty dedicated database");
    let wrong_id = product.config(
        "wrong-id.toml",
        &pg_config,
        "278d1dc7-1060-4853-9d00-b212aef2fa14",
    );
    product.refused(product.serve(&wrong_id, false), "identity mismatch");

    db.batch_execute("CREATE DATABASE unrelated_fixture")
        .await
        .unwrap();
    let mut other = pg_config.clone();
    other.dbname("unrelated_fixture");
    let (foreign_db, foreign_connection) = other.connect(NoTls).await.unwrap();
    let foreign_driver = tokio::spawn(foreign_connection);
    foreign_db
        .batch_execute(
            "CREATE TABLE public.unrelated (id INTEGER PRIMARY KEY);
        INSERT INTO public.unrelated VALUES (17)",
        )
        .await
        .unwrap();
    let other = product.config("other.toml", &other, CATALOG_ID);
    product.refused(product.serve(&other, false), "not initialized");
    product.refused(product.serve(&other, true), "empty dedicated database");
    let foreign = foreign_db
        .query_one(
            "SELECT id, to_regnamespace('yoi_catalog') IS NULL FROM public.unrelated",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(foreign.get::<_, i32>(0), 17);
    assert!(foreign.get::<_, bool>(1));
    drop(foreign_db);
    foreign_driver.abort();
    let mut missing = pg_config.clone();
    missing.dbname("absent_fixture");
    let missing = product.config("missing.toml", &missing, CATALOG_ID);
    product.refused(product.serve(&missing, false), "unavailable");

    assert_eq!(catalog_version(&db).await, CURRENT_CATALOG_VERSION);
    db.execute(
        "UPDATE yoi_catalog.catalog_identity SET schema_version = $1",
        &[&UNKNOWN_CATALOG_VERSION],
    )
    .await
    .unwrap();
    product.refused(product.serve(&config, true), "empty dedicated database");
    product.refused(
        product.serve(&config, false),
        "unsupported PostgreSQL catalog schema version",
    );
    product.refused(
        product.command(&[
            "hosting-admin",
            "--catalog-validation",
            path,
            "--handle",
            "not-created",
            "--create-user",
        ]),
        "unsupported PostgreSQL catalog schema version",
    );
    assert_eq!(
        db.query_one("SELECT count(*) FROM yoi_catalog.users", &[])
            .await
            .unwrap()
            .get::<_, i64>(0),
        0
    );
    assert_eq!(catalog_version(&db).await, UNKNOWN_CATALOG_VERSION);
    db.execute(
        "UPDATE yoi_catalog.catalog_identity SET schema_version = $1",
        &[&CURRENT_CATALOG_VERSION],
    )
    .await
    .unwrap();
    db.batch_execute("INSERT INTO yoi_catalog.accounts VALUES ('owner', 'user', 'fixture-owner', 'Fixture', '1', '1');
        INSERT INTO yoi_catalog.workspace_deletion_operations
          (operation_id, request_fingerprint, workspace_id, workspace_display_name, workspace_updated_at,
           owner_account_id, actor_account_id, state, resource_counts_json, child_operation_ids_json,
           blockers_json, created_at, updated_at)
        VALUES ('operation', 'fp', 'workspace', 'Fixture', '1', 'owner', 'owner', 'queued', '{}', '[]', '[]', '1', '1');").await.unwrap();
    product.refused(
        product.serve(&config, false),
        "Workspace deletion execution is not available",
    );
    assert_eq!(
        db.query_one(
            "SELECT state FROM yoi_catalog.workspace_deletion_operations WHERE operation_id = 'operation'",
            &[],
        )
        .await
        .unwrap()
        .get::<_, String>(0),
        "queued"
    );
    db.batch_execute(
        "UPDATE yoi_catalog.workspace_deletion_operations SET state = 'failed';
         INSERT INTO yoi_catalog.workspaces VALUES ('workspace', 'Fixture', 'active', '1', '1', 'owner')",
    )
    .await
    .unwrap();
    // A populated catalog must scan runtime bindings. Restore that table before
    // breaking the deletion scan so each refusal identifies its own cause.
    db.batch_execute(
        "ALTER TABLE yoi_catalog.workspace_runtime_bindings RENAME TO unavailable_bindings",
    )
    .await
    .unwrap();
    product.refused(
        product.serve(&config, false),
        "PostgreSQL Workspace Runtime binding lookup failed",
    );
    db.batch_execute(
        "ALTER TABLE yoi_catalog.unavailable_bindings RENAME TO workspace_runtime_bindings;
         ALTER TABLE yoi_catalog.workspace_deletion_operations RENAME TO unavailable_deletions",
    )
    .await
    .unwrap();
    product.refused(
        product.serve(&config, false),
        "PostgreSQL Workspace deletion lookup failed",
    );

    drop(db);
    driver.abort();
    pg.stop();
    product.finish();
}

async fn catalog_version(db: &tokio_postgres::Client) -> i32 {
    db.query_one(
        "SELECT schema_version FROM yoi_catalog.catalog_identity",
        &[],
    )
    .await
    .unwrap()
    .get(0)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn product_preserves_setup_v1_admin_and_reopens_catalog() {
    let mut pg = PgFixture::start().await;
    let pg_config = pg.config();
    let (db, connection) = pg_config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    let product = Product::new();
    let config = product.config("prior-catalog.toml", &pg_config, CATALOG_ID);
    let http = Client::builder().timeout(WAIT).no_proxy().build().unwrap();

    // Use the prior catalog layout, not a v2 database with a relabelled marker.
    db.batch_execute(concat!(
        "CREATE SCHEMA yoi_catalog; SET search_path = yoi_catalog;",
        include_str!("../../../crates/workspace-server/src/worker_source/runtime_request/postgres_authority_schema.sql"),
        include_str!("../../../crates/workspace-server/src/worker_source/runtime_request/postgres_proof_schema.sql"),
        include_str!("../../../crates/workspace-server/src/worker_source/runtime_request/postgres_catalog_v1.sql"),
        "INSERT INTO accounts VALUES ('v1-account', 'user', 'v1-admin', 'Prior Admin', '1', '1');
        INSERT INTO users VALUES ('v1-user', 'v1-account', 'v1-admin', 'Prior Admin', '1', '1');
        INSERT INTO hosting_administrators VALUES ('v1-user', '1');",
    )).await.unwrap();
    db.execute(
        "INSERT INTO catalog_identity VALUES (TRUE, $1, 1)",
        &[&CATALOG_ID],
    )
    .await
    .unwrap();
    let token = "isolated-v1-admin-test-bearer";
    let hash = token_hash(token);
    db.execute(
        "INSERT INTO api_tokens VALUES ('v1-token', $1, 'v1-user', 'prior fixture', '1',
         '2099-01-01T00:00:00Z', NULL, NULL)",
        &[&hash],
    )
    .await
    .unwrap();
    let snapshot_admin = async || {
        let row = db
            .query_one(
                "SELECT row_to_json(a)::text, row_to_json(u)::text,
            row_to_json(h)::text, row_to_json(t)::text, catalog_id
            FROM yoi_catalog.accounts a JOIN yoi_catalog.users u USING (account_id)
            JOIN yoi_catalog.hosting_administrators h USING (user_id)
            JOIN yoi_catalog.api_tokens t USING (user_id) CROSS JOIN yoi_catalog.catalog_identity
            WHERE t.token_id = 'v1-token'",
                &[],
            )
            .await
            .unwrap();
        (0..5)
            .map(|column| row.get::<_, String>(column))
            .collect::<Vec<_>>()
    };
    let before = snapshot_admin().await;
    product.refused(product.serve(&config, true), "empty dedicated database");
    assert_eq!(catalog_version(&db).await, 1);
    assert!(
        db.query_one(
            "SELECT to_regclass('yoi_catalog.repositories') IS NULL",
            &[]
        )
        .await
        .unwrap()
        .get::<_, bool>(0)
    );
    assert_eq!(snapshot_admin().await, before);

    let existing = product.serve(&config, false);
    let url = ready(&existing, &http).await;
    assert_eq!(catalog_version(&db).await, CURRENT_CATALOG_VERSION);
    assert_eq!(snapshot_admin().await, before);
    assert_eq!(
        workspace_json(
            http.get(format!("{url}{ACCESS}")).bearer_auth(token),
            StatusCode::OK
        )
        .await,
        json!({"is_admin": true})
    );
    assert!(last_used(&db, &hash).await.is_some());
    existing.shutdown().unwrap();
    drop(db);
    driver.abort();
    pg.stop();
    product.finish();
}

// Exercise the canonical create route under the actual catalog binary. The
// restart assertion observes the committed source in PG; it does not stand in
// for HTTP GET/show, whose wider detail authority is not mounted yet.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn product_ticket_create_commits_under_workspace_authority_without_shared_sqlite() {
    let mut pg = PgFixture::start().await;
    let pg_config = pg.config();
    let (db, connection) = pg_config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    let product = Product::new();
    let config = product.config("catalog.toml", &pg_config, CATALOG_ID);
    let http = Client::builder().timeout(WAIT).no_proxy().build().unwrap();
    let first = product.serve(&config, true);
    let url = ready(&first, &http).await;
    let owner = product.hosting_admin(&config, "ticket-owner");
    let member = product.hosting_admin(&config, "ticket-member");
    let owner_token = owner["access_token"].as_str().unwrap();
    let member_token = member["access_token"].as_str().unwrap();
    let member_account = member["user"]["account_id"].as_str().unwrap();
    let member_user = member["user"]["user_id"].as_str().unwrap();
    let mut workspaces = Vec::new();
    for (name, repository_key) in [("Ticket A", "fixture"), ("Ticket B", "other")] {
        let created = workspace_json(
            http.post(format!("{url}{WORKSPACES}"))
                .bearer_auth(owner_token)
                .json(&json!({
                    "operation_key": format!("create-{name}"), "display_name": name,
                    "repository": {"repository_key":repository_key, "uri":"https://example.invalid/ticket.git"}
                })),
            StatusCode::CREATED,
        ).await;
        workspaces.push(
            created["workspace"]["workspace_id"]
                .as_str()
                .unwrap()
                .to_owned(),
        );
    }
    let [a, b] = workspaces.as_slice() else {
        unreachable!()
    };
    db.execute(
        "INSERT INTO yoi_catalog.workspace_members (workspace_id,account_id,membership_key)
         VALUES ($1,$2,'ticket-member-a')",
        &[a, &member_account],
    )
    .await
    .unwrap();
    let request = json!({
        "title":"Committed Ticket", "body":"First post", "kind":"task", "priority":"P2",
        "labels":["fixture"], "risk_flags":[], "author":"untrusted client author",
        "workflow_state":"closed",
        "targets":[{"repository_key":"fixture", "access":"read_write"}]
    });
    let post = |workspace: &str| {
        http.post(format!("{url}/api/w/{workspace}/tickets"))
            .json(&request)
    };
    assert_eq!(
        post(a).send().await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        post(b)
            .bearer_auth(member_token)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post(a)
            .bearer_auth(member_token)
            .header("x-yoi-worker-id", "unverified")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );

    db.batch_execute(
        "ALTER TABLE yoi_catalog.workspace_members RENAME TO fixture_members_unavailable",
    )
    .await
    .unwrap();
    assert_eq!(
        post(a)
            .bearer_auth(member_token)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    db.batch_execute(
        "ALTER TABLE yoi_catalog.fixture_members_unavailable RENAME TO workspace_members",
    )
    .await
    .unwrap();

    let first_a = workspace_json(post(a).bearer_auth(member_token), StatusCode::OK).await;
    assert_eq!(
        post(b)
            .bearer_auth(owner_token)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    let mut in_b = request.clone();
    in_b["targets"][0]["repository_key"] = json!("other");
    let first_b = workspace_json(
        http.post(format!("{url}/api/w/{b}/tickets"))
            .bearer_auth(owner_token)
            .json(&in_b),
        StatusCode::OK,
    )
    .await;
    assert_eq!(first_a["resource_key"], "T-1");
    assert_eq!(first_b["resource_key"], "T-1");
    assert_eq!(first_a["status"], "Closed");
    first.shutdown().unwrap();

    let restarted = product.serve(&config, false);
    let url = ready(&restarted, &http).await;
    let id = first_a["id"].as_str().unwrap();
    let row = db.query_one(
        "SELECT t.workflow_state,e.body,e.event_ref,e.author,o.content_digest,h.operation_key,x.repository_key,x.ref_selector
         FROM yoi_catalog.typed_tickets t
         JOIN yoi_catalog.typed_ticket_events e USING (workspace_id,ticket_id)
         JOIN yoi_catalog.typed_ticket_case_history h USING (workspace_id,ticket_id)
         JOIN yoi_catalog.typed_ticket_targets x USING (workspace_id,ticket_id)
         JOIN yoi_catalog.typed_ticket_service_outbox o USING (workspace_id,ticket_id)
         WHERE t.workspace_id=$1 AND t.ticket_id=$2 AND e.event_index=-1 AND o.domain_event_ref=e.event_ref",
        &[a,&id],
    ).await.unwrap();
    assert_eq!(row.get::<_, &str>(0), "closed");
    assert_eq!(row.get::<_, &str>(1), "First post");
    assert_eq!(row.get::<_, &str>(2), format!("{id}:-1"));
    assert_eq!(
        row.get::<_, &str>(3),
        format!("workspace-user:{}", json!([member_account, member_user]))
    );
    assert_eq!(row.get::<_, &str>(4).len(), 64);
    assert_eq!(row.get::<_, &str>(5), format!("create-closed:{id}"));
    assert_eq!(row.get::<_, &str>(6), "fixture");
    assert_eq!(row.get::<_, Option<String>>(7), None);

    db.execute(
        "DELETE FROM yoi_catalog.workspace_members WHERE workspace_id=$1 AND account_id=$2",
        &[a, &member_account],
    )
    .await
    .unwrap();
    let endpoint = format!("{url}/api/w/{a}/tickets");
    assert_eq!(
        http.post(&endpoint)
            .json(&request)
            .bearer_auth(member_token)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    let next = workspace_json(
        http.post(endpoint).json(&request).bearer_auth(owner_token),
        StatusCode::OK,
    )
    .await;
    assert_eq!(next["resource_key"], "T-2");

    restarted.shutdown().unwrap();
    drop(db);
    driver.abort();
    pg.stop();
    product.finish();
}
