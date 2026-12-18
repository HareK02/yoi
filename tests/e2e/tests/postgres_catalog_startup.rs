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
use reqwest::{Client, StatusCode};
use serde_json::Value;
use tokio_postgres::{Config, NoTls, config::Host};
use yoi_e2e::{ProcessFixture, ProductCliProcess};
use yoi_workspace_server::auth::token_hash;

const WAIT: Duration = Duration::from_secs(12);
const CATALOG_ID: &str = "45459a6e-4424-47c6-a0a5-3b90c5af975e";
const ACCESS: &str = "/api/hosting/access";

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
    let (token, expiry, user) = {
        let output = product
            .command(&[
                "hosting-admin",
                "--catalog-validation",
                path,
                "--handle",
                "first-admin",
                "--create-user",
            ])
            .collect_private_output(WAIT)
            .unwrap();
        assert!(output.status.success(), "hosting-admin failed");
        let json: Value =
            serde_json::from_slice(&output.stdout).expect("expected hosting-admin JSON");
        assert_eq!(json["hosting_admin"], true);
        (
            json["access_token"].as_str().unwrap().to_owned(),
            json["expires_at"].as_str().unwrap().to_owned(),
            json["user"]["user_id"].as_str().unwrap().to_owned(),
        )
    };
    let hash = token_hash(&token);
    first.shutdown().unwrap();
    assert!(last_used(&db, &hash).await.is_none());

    let second = product.serve(&config, false);
    let url = ready(&second, &http).await;
    let response = http
        .get(format!("{url}{ACCESS}"))
        .bearer_auth(&token)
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
        .bearer_auth(&token)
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
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    db.execute("UPDATE yoi_catalog.api_tokens SET expires_at = $2, revoked_at = 'fixture' WHERE token_hash = $1", &[&hash, &expiry]).await.unwrap();
    let response = http
        .get(format!("{url}{ACCESS}"))
        .bearer_auth(&token)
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
    let other = product.config("other.toml", &other, CATALOG_ID);
    product.refused(product.serve(&other, false), "not initialized");
    let mut missing = pg_config.clone();
    missing.dbname("absent_fixture");
    let missing = product.config("missing.toml", &missing, CATALOG_ID);
    product.refused(product.serve(&missing, false), "unavailable");

    db.batch_execute("UPDATE yoi_catalog.catalog_identity SET schema_version = 2")
        .await
        .unwrap();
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
    db.batch_execute("UPDATE yoi_catalog.catalog_identity SET schema_version = 1;
        INSERT INTO yoi_catalog.accounts VALUES ('owner', 'user', 'fixture-owner', 'Fixture', '1', '1');
        INSERT INTO yoi_catalog.workspace_deletion_operations
          (operation_id, request_fingerprint, workspace_id, workspace_display_name, workspace_updated_at,
           owner_account_id, actor_account_id, state, resource_counts_json, child_operation_ids_json,
           blockers_json, created_at, updated_at)
        VALUES ('operation', 'fp', 'workspace', 'Fixture', '1', 'owner', 'owner', 'queued', '{}', '[]', '[]', '1', '1');").await.unwrap();
    product.refused(
        product.serve(&config, false),
        "Workspace deletion execution is not available",
    );
    assert_eq!(db.query_one("SELECT state FROM yoi_catalog.workspace_deletion_operations WHERE operation_id = 'operation'", &[]).await.unwrap().get::<_, String>(0), "queued");
    db.batch_execute("UPDATE yoi_catalog.workspace_deletion_operations SET state = 'failed';
        INSERT INTO yoi_catalog.workspaces VALUES ('workspace', 'Fixture', 'active', '1', '1', 'owner')").await.unwrap();
    product.refused(
        product.serve(&config, false),
        "Workspace startup is not available",
    );

    drop(db);
    driver.abort();
    pg.stop();
    product.finish();
}

// Exercise only the new boundary: SQLite product setup -> offline archive ->
// PG durability -> existing-catalog product serve. The blank PG setup and
// independent product refusal matrix above do not need to be rerun for this.
#[cfg(feature = "fixture-support")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn imported_sqlite_admin_can_resume_on_postgres_with_original_bearer() {
    use rusqlite::{
        Connection, OpenFlags,
        backup::{Backup, StepResult},
    };
    use yoi_workspace_server::worker_source::{CatalogEndpoint, PostgresCatalog};

    let product = Product::new();
    let sqlite = tempfile::tempdir().unwrap();
    let source = sqlite.path().join("synthetic.db");
    let archive = sqlite.path().join("archive.db");
    let (token, user, account, expiry) = {
        let output = product
            .command(&[
                "hosting-admin",
                "--database",
                source.to_str().unwrap(),
                "--handle",
                "synthetic-admin",
                "--create-user",
            ])
            .collect_private_output(WAIT)
            .unwrap();
        assert!(
            output.status.success(),
            "synthetic SQLite hosting-admin failed"
        );
        let json: Value =
            serde_json::from_slice(&output.stdout).expect("expected hosting-admin JSON");
        assert_eq!(json["hosting_admin"], true);
        (
            json["access_token"].as_str().unwrap().to_owned(),
            json["user"]["user_id"].as_str().unwrap().to_owned(),
            json["user"]["account_id"].as_str().unwrap().to_owned(),
            json["expires_at"].as_str().unwrap().to_owned(),
        )
    };
    {
        let source = Connection::open_with_flags(source, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let mut destination = Connection::open(&archive).unwrap();
        assert!(matches!(
            Backup::new(&source, &mut destination)
                .unwrap()
                .step(-1)
                .unwrap(),
            StepResult::Done
        ));
        let mode: String = destination
            .query_row("PRAGMA journal_mode=DELETE", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode, "delete");
    }

    let mut pg = PgFixture::start().await;
    let pg_config = pg.config();
    let config = product.config("imported.toml", &pg_config, CATALOG_ID);
    let [Host::Unix(socket_dir)] = pg_config.get_hosts() else {
        panic!("expected fixture socket");
    };
    PostgresCatalog::import_synthetic_sqlite_admin(
        &archive,
        CatalogEndpoint {
            socket_dir,
            port: pg_config.get_ports()[0],
            database: pg_config.get_dbname().unwrap(),
            user: pg_config.get_user().unwrap(),
            catalog_id: CATALOG_ID.parse().unwrap(),
        },
    )
    .await
    .unwrap();

    // A new connection observes what was committed, not the import transaction.
    let (db, connection) = pg_config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    let hash = token_hash(&token);
    let observed = db
        .query_one(
            "SELECT a.account_id, u.user_id, h.created_at, t.expires_at
         FROM yoi_catalog.accounts a JOIN yoi_catalog.users u USING(account_id)
         JOIN yoi_catalog.hosting_administrators h USING(user_id)
         JOIN yoi_catalog.api_tokens t USING(user_id) WHERE t.token_hash=$1",
            &[&hash],
        )
        .await
        .unwrap();
    assert_eq!(observed.get::<_, String>(0), account);
    assert_eq!(observed.get::<_, String>(1), user);
    assert_eq!(observed.get::<_, String>(3), expiry);
    let original_grant: String =
        Connection::open_with_flags(&archive, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap()
            .query_row("SELECT created_at FROM hosting_administrators", [], |r| {
                r.get(0)
            })
            .unwrap();
    assert_eq!(observed.get::<_, String>(2), original_grant);
    assert!(last_used(&db, &hash).await.is_none());
    sqlite.close().unwrap(); // No SQLite source remains for the product to consult.

    let server = product.serve(&config, false);
    let http = Client::builder()
        .timeout(WAIT)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let url = ready(&server, &http).await;
    let denied = http
        .get(format!("{url}{ACCESS}"))
        .bearer_auth("not-issued-to-this-fixture")
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    assert!(last_used(&db, &hash).await.is_none());
    let allowed = http
        .get(format!("{url}{ACCESS}"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(allowed.status(), StatusCode::OK);
    assert_eq!(allowed.json::<Value>().await.unwrap()["is_admin"], true);
    assert!(last_used(&db, &hash).await.is_some());

    server.shutdown().unwrap();
    drop(db);
    driver.abort();
    pg.stop();
    product.finish();
}
