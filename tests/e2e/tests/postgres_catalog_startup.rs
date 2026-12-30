//! Real yoi-server processes, not an in-process router or fixture HTTP service.
//! Supply an already built yoi-server in YOI_E2E_SERVER_BIN and the pinned local
//! PostgreSQL distribution on PATH. With only `e2e`, use the normal server
//! binary; for validation tests also enable `postgres-catalog-validation` in
//! both builds. The import/backup rehearsals additionally need `fixture-support`.
//! No implicit build.

#![cfg(unix)]

#[path = "../../../crates/workspace-server/src/worker_source/runtime_request/pg_fixture.rs"]
mod pg_fixture;

#[cfg(feature = "postgres-catalog-validation")]
#[path = "postgres_catalog_startup/drive_audit.rs"]
mod drive_audit;

#[path = "postgres_catalog_startup/drive_content.rs"]
mod drive_content;

#[path = "postgres_catalog_startup/device_login.rs"]
mod device_login;
#[path = "postgres_catalog_startup/external_workdir_inspection.rs"]
mod external_workdir_inspection;
#[path = "postgres_catalog_startup/external_workdir_lifecycle.rs"]
mod external_workdir_lifecycle;
#[cfg(feature = "postgres-catalog-validation")]
#[path = "postgres_catalog_startup/subject_body_start.rs"]
mod subject_body_start;
#[cfg(feature = "postgres-catalog-validation")]
#[path = "postgres_catalog_startup/subject_policy_view.rs"]
mod subject_policy_view;

#[path = "postgres_catalog_startup/plugin_catalog.rs"]
mod plugin_catalog;

#[path = "postgres_catalog_startup/plugin_service.rs"]
mod plugin_service;

#[path = "postgres_catalog_startup/plugin_service_v30.rs"]
mod plugin_service_v30;

#[path = "postgres_catalog_startup/runtime_authorization.rs"]
mod runtime_authorization;

#[path = "postgres_catalog_startup/ticket_classification_signed.rs"]
mod ticket_classification_signed;
#[cfg(feature = "postgres-catalog-validation")]
#[path = "postgres_catalog_startup/ticket_classification_subject.rs"]
mod ticket_classification_subject;

#[cfg(feature = "postgres-catalog-validation")]
#[path = "postgres_catalog_startup/ticket_updates.rs"]
mod ticket_updates;

#[path = "postgres_catalog_startup/worker_authority.rs"]
mod worker_authority;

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
const CURRENT_CATALOG_VERSION: i32 = 32;
const V28_STAGED_UPGRADE_REQUIRED: &str = "v28 must be upgraded with a v30 Server";
const V27_STAGED_UPGRADE_REQUIRED: &str = "v27 must be upgraded with a v29 Server";
const V26_STAGED_UPGRADE_REQUIRED: &str = "v26 must be upgraded with a v28 Server";
const V25_STAGED_UPGRADE_REQUIRED: &str = "v25 must be upgraded with a v27 Server";
const UNKNOWN_CATALOG_VERSION: i32 = CURRENT_CATALOG_VERSION + 1;
const PENDING_REMOVAL: &str =
    "PostgreSQL Runtime recovery is not available for pending removal operations";
const ACCESS: &str = "/api/hosting/access";
const WORKSPACES: &str = "/api/workspaces";

#[derive(Clone, Copy, PartialEq, Eq)]
enum CatalogSelector {
    Product,
    #[cfg(feature = "postgres-catalog-validation")]
    Validation,
}

impl CatalogSelector {
    fn flag(self) -> &'static str {
        match self {
            Self::Product => "--postgres-catalog",
            #[cfg(feature = "postgres-catalog-validation")]
            Self::Validation => "--catalog-validation",
        }
    }
}

struct Product {
    selector: CatalogSelector,
    fixture: ProcessFixture,
    binary: PathBuf,
    sqlite_barrier: PathBuf,
    historical_legacy_cli: bool,
}

impl Product {
    #[cfg(feature = "postgres-catalog-validation")]
    fn new() -> Self {
        Self::with_selector(CatalogSelector::Validation)
    }

    fn with_selector(selector: CatalogSelector) -> Self {
        let fixture = ProcessFixture::new("pg-catalog").unwrap();
        let binary = fs::canonicalize(
            std::env::var_os("YOI_E2E_SERVER_BIN").expect("supply an existing yoi-server binary"),
        )
        .unwrap();
        // A regular file where XDG_DATA_HOME must be a directory. Neither an
        // existing nor a newly created shared SQLite database can be opened.
        let sqlite_barrier = fixture.root().join("not-a-data-directory");
        fs::write(&sqlite_barrier, b"no shared SQLite").unwrap();
        Self {
            selector,
            fixture,
            binary,
            sqlite_barrier,
            historical_legacy_cli: false,
        }
    }

    #[cfg(all(feature = "postgres-catalog-validation", feature = "fixture-support"))]
    fn with_legacy_server_override(mut self, binary: Option<std::ffi::OsString>) -> Self {
        if let Some(binary) = binary {
            self.binary = fs::canonicalize(binary).expect("resolve historical SQLite binary");
            self.historical_legacy_cli = true;
        }
        self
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

    fn set_drive_root(config: &Path, root: &Path) {
        let mut config_doc: toml::Table = fs::read_to_string(config).unwrap().parse().unwrap();
        config_doc.insert(
            "drive_data_root".into(),
            toml::Value::String(root.to_str().unwrap().into()),
        );
        fs::write(config, config_doc.to_string()).unwrap();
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
            self.selector.flag(),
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
                self.selector.flag(),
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

#[track_caller]
fn workspace_json(
    request: RequestBuilder,
    expected_status: StatusCode,
) -> impl std::future::Future<Output = Value> {
    let caller = std::panic::Location::caller();
    async move {
        let response = request.send().await.unwrap();
        let status = response.status();
        assert_eq!(
            status, expected_status,
            "unexpected HTTP response at {caller}"
        );
        response.json().await.unwrap()
    }
}

#[cfg(feature = "postgres-catalog-validation")]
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

#[cfg(feature = "postgres-catalog-validation")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn product_bootstrap_and_restart_authenticate_against_one_catalog() {
    bootstrap_and_restart_authenticate_against_one_catalog(CatalogSelector::Validation).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_selection_bootstraps_and_authenticates_after_restart() {
    bootstrap_and_restart_authenticate_against_one_catalog(CatalogSelector::Product).await;
}

async fn bootstrap_and_restart_authenticate_against_one_catalog(selector: CatalogSelector) {
    let mut pg = PgFixture::start().await;
    let pg_config = pg.config();
    let (db, connection) = pg_config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    let product = Product::with_selector(selector);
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
            selector.flag(),
            path,
            "--handle",
            "first-admin",
            "--create-user",
        ]),
        "not initialized",
    );
    let first = product.serve(&config, true);
    ready(&first, &http).await;
    assert_eq!(catalog_version(&db).await, CURRENT_CATALOG_VERSION);
    assert_combined_catalog_shape(&db).await;
    assert_eq!(plugin_ledger_shape(&db).await, [true, true]);
    assert_eq!(audit_provenance_column(&db).await, Some(true));
    let admin = product.hosting_admin(&config, "first-admin");
    let token = admin["access_token"].as_str().unwrap();
    let expiry = admin["expires_at"].as_str().unwrap();
    let user = admin["user"]["user_id"].as_str().unwrap();
    let hash = token_hash(token);
    first.shutdown().unwrap();
    assert!(last_used(&db, &hash).await.is_none());

    let second = product.serve(&config, false);
    let url = ready(&second, &http).await;
    assert_eq!(catalog_version(&db).await, CURRENT_CATALOG_VERSION);
    assert_combined_catalog_shape(&db).await;
    assert_eq!(plugin_ledger_shape(&db).await, [true, true]);
    assert_eq!(audit_provenance_column(&db).await, Some(true));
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

#[cfg(feature = "postgres-catalog-validation")]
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

#[cfg(feature = "postgres-catalog-validation")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn product_refuses_wrong_endpoint_version_and_unexecutable_recovery() {
    refuses_wrong_endpoint_version_and_unexecutable_recovery(CatalogSelector::Validation).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_selection_refuses_wrong_endpoint_version_and_unexecutable_recovery() {
    refuses_wrong_endpoint_version_and_unexecutable_recovery(CatalogSelector::Product).await;
}

async fn refuses_wrong_endpoint_version_and_unexecutable_recovery(selector: CatalogSelector) {
    let mut pg = PgFixture::start().await;
    let pg_config = pg.config();
    let (db, connection) = pg_config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    let product = Product::with_selector(selector);
    let config = product.config("catalog.toml", &pg_config, CATALOG_ID);
    let path = config.to_str().unwrap();
    let http = Client::builder().timeout(WAIT).no_proxy().build().unwrap();
    let malformed = product.fixture.root().join("malformed.toml");
    fs::write(&malformed, "database = 42").unwrap();
    product.refused(
        product.serve(&malformed, true),
        "invalid PostgreSQL catalog configuration",
    );
    product.refused(
        product.command(&[
            "serve",
            "--listen",
            "0.0.0.0:0",
            selector.flag(),
            path,
            "--initialize-empty-catalog",
        ]),
        "loopback",
    );

    if selector == CatalogSelector::Product {
        let isolated = product.fixture.root().join("isolated.toml");
        let base = fs::read_to_string(&config).unwrap();
        fs::write(
            &isolated,
            format!("{base}\nisolated_runtime = '127.0.0.1:12345'\n"),
        )
        .unwrap();
        product.refused(
            product.serve(&isolated, true),
            "isolated_runtime requires the validation selector",
        );
        product.refused(
            product.command(&[
                "hosting-admin",
                selector.flag(),
                isolated.to_str().unwrap(),
                "--handle",
                "not-created",
                "--create-user",
            ]),
            "isolated_runtime requires the validation selector",
        );
        product.refused(
            product.command(&[
                "serve",
                "--listen",
                "127.0.0.1:0",
                selector.flag(),
                path,
                "--config",
                malformed.to_str().unwrap(),
                "--initialize-empty-catalog",
            ]),
            "--config cannot be combined with PostgreSQL selection",
        );
        let sqlite = product.fixture.root().join("conflicting.db");
        product.refused(
            product.command(&[
                "hosting-admin",
                "--handle",
                "not-created",
                "--create-user",
                selector.flag(),
                path,
                "--database",
                sqlite.to_str().unwrap(),
            ]),
            "--database cannot be combined with PostgreSQL selection",
        );
        assert!(!sqlite.exists());
        assert!(
            db.query_one("SELECT to_regnamespace('yoi_catalog') IS NULL", &[])
                .await
                .unwrap()
                .get::<_, bool>(0)
        );
    }

    let first = product.serve(&config, true);
    ready(&first, &http).await;
    first.shutdown().unwrap();
    if selector == CatalogSelector::Product {
        let root = product.fixture.root().join("unbound-drive-root");
        let drive_config = product.fixture.root().join("drive-config.toml");
        fs::copy(&config, &drive_config).unwrap();
        fs::create_dir_all(root.join("server/feature-storage")).unwrap();
        Product::set_drive_root(&drive_config, &root.canonicalize().unwrap());
        product.refused(
            product.serve(&drive_config, false),
            "one bound physical Server data root",
        );
        fs::remove_dir_all(&root).unwrap();
        // A saved placement must not be silently ignored without its root.
        let feature = root.join("features");
        let dirs = [root.to_str().unwrap(), feature.to_str().unwrap()];
        db.execute(
            "INSERT INTO yoi_catalog.drive_storage_placement VALUES(TRUE,$1,$2)",
            &[&dirs[0], &dirs[1]],
        )
        .await
        .unwrap();
        product.refused(
            product.serve(&config, false),
            "one bound physical Server data root",
        );
        let placement = db
            .query_one(
                "SELECT data_directory, feature_directory FROM yoi_catalog.drive_storage_placement",
                &[],
            )
            .await
            .unwrap();
        assert_eq!(placement.get::<_, &str>(0), dirs[0]);
        assert_eq!(placement.get::<_, &str>(1), dirs[1]);
        assert!(!root.exists());
        db.batch_execute("DELETE FROM yoi_catalog.drive_storage_placement")
            .await
            .unwrap();
    }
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
    for (version, reason) in [
        (25, V25_STAGED_UPGRADE_REQUIRED),
        (26, V26_STAGED_UPGRADE_REQUIRED),
        (27, V27_STAGED_UPGRADE_REQUIRED),
        (28, V28_STAGED_UPGRADE_REQUIRED),
        (
            UNKNOWN_CATALOG_VERSION,
            "unsupported PostgreSQL catalog schema version",
        ),
    ] {
        db.execute(
            "UPDATE yoi_catalog.catalog_identity SET schema_version = $1",
            &[&version],
        )
        .await
        .unwrap();
        product.refused(product.serve(&config, true), "empty dedicated database");
        product.refused(product.serve(&config, false), reason);
        product.refused(
            product.command(&[
                "hosting-admin",
                selector.flag(),
                path,
                "--handle",
                "not-created",
                "--create-user",
            ]),
            reason,
        );
        assert_eq!(
            db.query_one("SELECT count(*) FROM yoi_catalog.users", &[])
                .await
                .unwrap()
                .get::<_, i64>(0),
            0
        );
        assert_eq!(catalog_version(&db).await, version);
    }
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
    if selector == CatalogSelector::Product {
        db.batch_execute(
            "INSERT INTO yoi_catalog.workdir_removal_operations
             (workspace_id,operation_id,request_fingerprint,workdir_id,runtime_id,repository_id,
              materialization_fingerprint,source_actor,reason,state,retryable,created_at,updated_at)
             VALUES ('workspace','workdir-removal','request','workdir','runtime','repo',
                     'materialization','owner','fixture','pending',TRUE,'1','1');",
        )
        .await
        .unwrap();
        let snapshot = async || {
            db.query_one(
                "SELECT to_jsonb(o)::text FROM yoi_catalog.workdir_removal_operations o
                 WHERE operation_id = 'workdir-removal'",
                &[],
            )
            .await
            .unwrap()
            .get::<_, String>(0)
        };
        let pending = snapshot().await;
        product.refused(product.serve(&config, false), PENDING_REMOVAL);
        assert_eq!(snapshot().await, pending);
        db.batch_execute("DELETE FROM yoi_catalog.workdir_removal_operations WHERE operation_id = 'workdir-removal'")
            .await
            .unwrap();
    }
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

async fn subject_deletion_tables(db: &tokio_postgres::Client) -> [bool; 5] {
    let row = db
        .query_one(
            "SELECT to_regclass('yoi_catalog.legacy_subject_deletions') IS NOT NULL,
                    to_regclass('yoi_catalog.legacy_subject_deletion_workers') IS NOT NULL,
                    to_regclass('yoi_catalog.legacy_subject_deletion_removals') IS NOT NULL,
                    to_regclass('yoi_catalog.legacy_subject_deletion_jobs') IS NOT NULL,
                    to_regclass('yoi_catalog.legacy_subject_deletion_allocations') IS NOT NULL",
            &[],
        )
        .await
        .unwrap();
    std::array::from_fn(|i| row.get(i))
}

// None means the column is absent; Some(false) means it has the wrong shape.
async fn audit_provenance_column(db: &tokio_postgres::Client) -> Option<bool> {
    db.query_opt(
        "SELECT data_type = 'boolean' AND is_nullable = 'NO'
                AND COALESCE(column_default = 'false', FALSE)
         FROM information_schema.columns
         WHERE table_schema = 'yoi_catalog' AND table_name = 'audit_events'
           AND column_name = 'sqlite_imported'",
        &[],
    )
    .await
    .unwrap()
    .map(|row| row.get(0))
}

async fn plugin_ledger_shape(db: &tokio_postgres::Client) -> [bool; 2] {
    let row = db
        .query_one(
            "SELECT to_regclass('yoi_catalog.plugin_invocations') IS NOT NULL,
                    to_regclass('yoi_catalog.plugin_effect_receipts') IS NOT NULL",
            &[],
        )
        .await
        .unwrap();
    [row.get(0), row.get(1)]
}

async fn launch_config_grant_shape(db: &tokio_postgres::Client) -> [bool; 6] {
    let row = db
        .query_one(
            "SELECT to_regclass('yoi_catalog.worker_launch_policies') IS NOT NULL,
                    to_regclass('yoi_catalog.worker_launch_policy_history') IS NOT NULL,
                    to_regclass('yoi_catalog.worker_launch_policy_operations') IS NOT NULL,
                    to_regclass('yoi_catalog.workspace_config_grants') IS NOT NULL,
                    to_regclass('yoi_catalog.workspace_config_grants_active_worker') IS NOT NULL,
                    EXISTS (SELECT FROM pg_constraint
                        WHERE conrelid = 'yoi_catalog.workdir_registry'::regclass
                          AND conname = 'workdir_registry_workspace_config_grant'
                          AND contype = 'f' AND convalidated)",
            &[],
        )
        .await
        .unwrap();
    std::array::from_fn(|index| row.get(index))
}

async fn diagnostic_archive_shape(db: &tokio_postgres::Client) -> [bool; 5] {
    let row = db
        .query_one(
            "SELECT to_regclass('yoi_catalog.worker_orphan_diagnostics') IS NOT NULL,
                    to_regclass('yoi_catalog.worker_registry_projection_diagnostics') IS NOT NULL,
                    to_regclass('yoi_catalog.legacy_projection_diagnostic_allocator') IS NOT NULL,
                    to_regclass('yoi_catalog.workspace_runtime_verification_archive') IS NOT NULL,
                    to_regclass('yoi_catalog.workspace_runtime_binding_verification_archive') IS NOT NULL",
            &[],
        )
        .await
        .unwrap();
    std::array::from_fn(|index| row.get(index))
}

async fn ticket_raw_metadata_column(db: &tokio_postgres::Client) -> Option<bool> {
    db.query_opt(
        "SELECT data_type = 'text' AND is_nullable = 'NO' AND column_default IS NOT NULL
                AND EXISTS (SELECT FROM pg_constraint
                    WHERE conrelid = 'yoi_catalog.typed_tickets'::regclass
                      AND conname = 'typed_ticket_meta_raw_object' AND contype = 'c' AND convalidated)
         FROM information_schema.columns
         WHERE table_schema = 'yoi_catalog' AND table_name = 'typed_tickets'
           AND column_name = 'meta_raw_json'",
        &[],
    )
    .await
    .unwrap()
    .map(|row| row.get(0))
}

async fn legacy_removal_tables(db: &tokio_postgres::Client) -> [bool; 2] {
    let row = db
        .query_one(
            "SELECT to_regclass('yoi_catalog.legacy_repository_unregistration_receipts') IS NOT NULL,
                    to_regclass('yoi_catalog.legacy_runtime_removal_operations') IS NOT NULL",
            &[],
        )
        .await
        .unwrap();
    [row.get(0), row.get(1)]
}

async fn assert_combined_catalog_shape(db: &tokio_postgres::Client) {
    assert_eq!(launch_config_grant_shape(db).await, [true; 6]);
    assert_eq!(diagnostic_archive_shape(db).await, [true; 5]);
    assert_eq!(ticket_raw_metadata_column(db).await, Some(true));
    assert_eq!(legacy_removal_tables(db).await, [true; 2]);
    let lifecycle: Vec<bool> = db
        .query_one(
            "SELECT ARRAY[
             to_regclass('yoi_catalog.notification_worker_lifecycle_identity') IS NOT NULL,
             to_regclass('yoi_catalog.worker_lifecycle_scan_offers') IS NOT NULL,
             to_regclass('yoi_catalog.worker_lifecycle_notification_requests') IS NOT NULL,
             to_regclass('yoi_catalog.worker_lifecycle_notification_acknowledgements') IS NOT NULL
         ]",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(lifecycle, [true; 4]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_selection_upgrades_v30_preserving_catalog_authority() {
    product_opens_prior_catalog(CatalogSelector::Product, PriorCatalog::UpgradeV30).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_selection_upgrades_v29_without_an_intermediate_server() {
    product_opens_prior_catalog(CatalogSelector::Product, PriorCatalog::UpgradeV29).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_selection_refuses_recovery_of_executing_worker_removal() {
    product_opens_prior_catalog(CatalogSelector::Product, PriorCatalog::ExecutingRemovalV30).await;
}

#[derive(Clone, Copy)]
enum PriorCatalog {
    UpgradeV30,
    UpgradeV29,
    ExecutingRemovalV30,
}

async fn product_opens_prior_catalog(selector: CatalogSelector, scenario: PriorCatalog) {
    let version = match scenario {
        PriorCatalog::UpgradeV29 => 29_i32,
        PriorCatalog::UpgradeV30 | PriorCatalog::ExecutingRemovalV30 => 30_i32,
    };
    let mut pg = PgFixture::start().await;
    let pg_config = pg.config();
    let (db, connection) = pg_config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    let product = Product::with_selector(selector);
    let config = product.config("prior-catalog.toml", &pg_config, CATALOG_ID);
    let http = Client::builder().timeout(WAIT).no_proxy().build().unwrap();

    // Assemble the historical layout before setting its version marker.
    db.batch_execute(concat!(
        "CREATE SCHEMA yoi_catalog; SET search_path = yoi_catalog;",
        include_str!("../../../crates/workspace-server/src/worker_source/runtime_request/postgres_authority_schema.sql"),
        include_str!("../../../crates/workspace-server/src/workspace_members_schema.sql"),
        include_str!("../../../crates/workspace-server/src/worker_source/runtime_request/postgres_proof_schema.sql"),
        include_str!("../../../crates/workspace-server/src/worker_source/runtime_request/postgres_catalog_v1.sql"),
        include_str!("../../../crates/workspace-server/src/worker_source/runtime_request/postgres_catalog_v2.sql"),
        "INSERT INTO accounts VALUES ('v2-account', 'user', 'v2-admin', 'Prior Admin', '1', '1');
        INSERT INTO users VALUES ('v2-user', 'v2-account', 'v2-admin', 'Prior Admin', '1', '1');
        INSERT INTO hosting_administrators VALUES ('v2-user', '1');",
    )).await.unwrap();
    db.batch_execute(concat!(
        include_str!("../../../crates/workspace-server/src/worker_source/runtime_request/postgres_catalog_v3.sql"),
        "INSERT INTO workspaces VALUES ('old-w','Existing Workspace','active','1','1','v2-account');
         INSERT INTO typed_tickets(workspace_id,ticket_id,slug,title,status,kind,priority,workflow_state,workflow_state_explicit)
             VALUES ('old-w','old-t','old','Old Ticket','open','task','P2','open',TRUE);
         INSERT INTO workspace_resource_keys VALUES ('old-w','ticket','old-t',1,'T-1','1');
         INSERT INTO typed_ticket_events(workspace_id,ticket_id,event_index,event_ref,kind,author,body)
             VALUES ('old-w','old-t',-1,'old-t:-1','comment','legacy','old v3 body');",
    )).await.unwrap();
    db.batch_execute(include_str!(
        "../../../crates/workspace-server/src/worker_source/runtime_request/postgres_catalog_v4.sql"
    ))
    .await
    .unwrap();
    db.batch_execute(include_str!(
        "../../../crates/workspace-server/src/worker_source/runtime_request/postgres_catalog_v5.sql"
    ))
    .await
    .unwrap();
    use worker_runtime::retention::{DiagnosticsDisposition, SessionDisposition};
    use yoi_workspace_server::retention::{
        ArchiveRetention, MetadataDisposition, WorkerRetentionPolicyUpdate,
        worker_retention_policy_digest,
    };
    for (id, duration) in [("retained-old", 1800_i64), ("retained-current", 3600)] {
        let digest = worker_retention_policy_digest(&WorkerRetentionPolicyUpdate {
            policy_id: id.into(),
            session_disposition: SessionDisposition::Archive,
            metadata_disposition: MetadataDisposition::Tombstone,
            archive_retention: ArchiveRetention::ForSeconds {
                seconds: duration as u64,
            },
            diagnostics_disposition: DiagnosticsDisposition::Purge,
            diagnostics_retention_seconds: None,
        });
        db.execute(
            "INSERT INTO workspace_worker_retention_policy_snapshots
             VALUES ('old-w',$1,$2,'archive','tombstone','for_seconds',$3,'purge',NULL,'2')",
            &[&id, &digest, &duration],
        )
        .await
        .unwrap();
    }
    db.batch_execute(
        "INSERT INTO workspace_worker_retention_policies
        SELECT workspace_id,policy_id,policy_digest,'3'
        FROM workspace_worker_retention_policy_snapshots WHERE policy_id='retained-current';",
    )
    .await
    .unwrap();
    db.batch_execute(include_str!(
        "../../../crates/workspace-server/src/worker_source/runtime_request/postgres_catalog_v6.sql"
    ))
    .await
    .unwrap();
    db.batch_execute("INSERT INTO worker_create_reservations
        (workspace_id, allocation_key, worker_id, runtime_id, create_fingerprint, state, created_at, updated_at)
        VALUES ('old-w','retained-op','retained-worker','retained-runtime','old-fingerprint','created','1','1');
        INSERT INTO core_worker_execution_grants
        (workspace_id, grant_id, creation_operation_id, runtime_id, worker_id, grant_json)
        VALUES ('old-w','retained-grant','retained-op','retained-runtime','retained-worker','{}');
        INSERT INTO core_worker_launch_bindings
        (workspace_id,operation_id,caller_account_id,caller_fingerprint,runtime_id,worker_id,runtime_binding_id,grant_id,config_bundle_json,completion_json)
        VALUES ('old-w','retained-op','v2-account','old-input','retained-runtime','retained-worker',
                'retained-generation','retained-grant','{}',' { \"legacy\": true } ');").await.unwrap();
    db.batch_execute(include_str!(
        "../../../crates/workspace-server/src/worker_source/runtime_request/postgres_catalog_v7.sql"
    ))
    .await
    .unwrap();
    db.batch_execute(include_str!(
        "../../../crates/workspace-server/src/worker_source/runtime_request/postgres_catalog_v8.sql"
    ))
    .await
    .unwrap();
    db.batch_execute("UPDATE core_worker_launch_bindings SET runtime_binding_id=NULL WHERE operation_id='retained-op'")
        .await.unwrap();
    db.batch_execute(include_str!("../../../crates/workspace-server/src/worker_source/runtime_request/postgres_workdir_schema.sql"))
        .await.unwrap();
    db.batch_execute("INSERT INTO repositories
        (workspace_id,repository_id,repository_key,kind,uri,created_at,updated_at,source_kind,source_uri,source_fingerprint)
        VALUES ('old-w','retained-repo','retained-repo','git','file:///fixture','1','1','local','file:///fixture','fingerprint');
        INSERT INTO workdir_registry
        (workspace_id,workdir_id,source_kind,runtime_id,repository_id,materialization_status,cleanliness,created_at,updated_at)
        VALUES ('old-w','retained-workdir','repository','retained-runtime','retained-repo','present','unknown','1','2');").await.unwrap();
    db.batch_execute(include_str!("../../../crates/workspace-server/src/worker_source/runtime_request/postgres_catalog_v10.sql")).await.unwrap();
    db.batch_execute(
        "INSERT INTO typed_tickets(workspace_id,ticket_id,slug,title,status,kind,priority,workflow_state,workflow_state_explicit)
             VALUES ('old-w','old-parent','parent','Retained parent','open','task','P2','open',TRUE);
         INSERT INTO workspace_resource_keys VALUES ('old-w','ticket','old-parent',5,'T-5','1');
         INSERT INTO workspace_resource_key_counters VALUES ('old-w','ticket',6);
         INSERT INTO typed_ticket_parent_links VALUES ('old-w','old-t','old-parent','retained-parent-op');
         INSERT INTO typed_ticket_relations VALUES ('old-w','old-t','related','old-parent','retained note','legacy','1');
         INSERT INTO workspace_tags VALUES ('old-w','old-tag','Retained','retained','retained-tag-op',FALSE);
         INSERT INTO typed_ticket_tags VALUES ('old-w','old-t','old-tag');",
    ).await.unwrap();
    let snapshot_ticket = async || {
        db.query_one(
            "SELECT jsonb_build_array(to_jsonb(l),to_jsonb(r),to_jsonb(g),to_jsonb(m),to_jsonb(e),
                (SELECT jsonb_agg(to_jsonb(k) ORDER BY k.sequence) FROM workspace_resource_keys k),
                (SELECT next_sequence FROM workspace_resource_key_counters WHERE workspace_id='old-w' AND resource_kind='ticket'))::text
             FROM typed_ticket_parent_links l
             JOIN typed_ticket_relations r USING (workspace_id,ticket_id)
             JOIN typed_ticket_tags m USING (workspace_id,ticket_id)
             JOIN workspace_tags g USING (workspace_id,tag_id)
             JOIN typed_ticket_events e USING (workspace_id,ticket_id)
             WHERE l.ticket_id='old-t' AND e.event_index=-1", &[],
        ).await.unwrap().get::<_, String>(0)
    };
    let retained_ticket = snapshot_ticket().await;
    db.batch_execute(concat!(
        include_str!("../../../crates/workspace-server/src/worker_source/runtime_request/postgres_catalog_v11.sql"), "\n",
        include_str!("../../../crates/workspace-server/src/worker_source/runtime_request/postgres_subject_policy.sql"), "\n",
        include_str!("../../../crates/workspace-server/src/worker_source/runtime_request/postgres_feature_worker_launch.sql"), "\n",
        include_str!("../../../crates/workspace-server/src/worker_source/runtime_request/postgres_subject_lifecycle.sql"), "\n",
        include_str!("../../../crates/workspace-server/src/worker_source/runtime_request/postgres_subject_plugin_read.sql"),
        "INSERT INTO workspace_drive_grants VALUES ('old-w',17,'old-runtime','removed-worker','read_only',TRUE,'creator','1','revoker','2');",
    )).await.unwrap();
    let snapshot_drive = async || {
        db.query_one(
            "SELECT to_jsonb(g)::text FROM workspace_drive_grants g WHERE grant_id=17",
            &[],
        )
        .await
        .unwrap()
        .get::<_, String>(0)
    };
    let retained_drive = snapshot_drive().await;
    db.batch_execute(include_str!(
            "../../../crates/workspace-server/src/worker_source/runtime_request/postgres_catalog_v12.sql"
        ))
        .await
        .unwrap();
    let expected_watermark = match scenario {
        PriorCatalog::UpgradeV30 | PriorCatalog::UpgradeV29 => None,
        PriorCatalog::ExecutingRemovalV30 => Some(42_i64),
    };
    if let Some(watermark) = expected_watermark {
        db.execute(
            "INSERT INTO legacy_drive_grant_allocator VALUES (TRUE, $1)",
            &[&watermark],
        )
        .await
        .unwrap();
    }
    let read_watermark = async || {
        db.query_opt(
            "SELECT sqlite_high_watermark FROM legacy_drive_grant_allocator",
            &[],
        )
        .await
        .unwrap()
        .map(|row| row.get::<_, i64>(0))
    };
    db.batch_execute(concat!(
        include_str!("../../../crates/workspace-server/src/worker_source/runtime_request/postgres_catalog_v13.sql"),
        "INSERT INTO workspace_tag_operations VALUES ('old-w','tag-op','attach','old-tag',' { } ','{}','[]','[]','1');",
        include_str!("../../../crates/workspace-server/src/worker_source/runtime_request/postgres_catalog_v14.sql"), "\n",
        include_str!("../../../crates/workspace-server/src/worker_source/runtime_request/postgres_mr_schema.sql"), "\n",
        include_str!("../../../crates/workspace-server/src/worker_source/runtime_request/postgres_mr_notifications.sql"), "\n",
        include_str!("../../../crates/workspace-server/src/worker_source/runtime_request/postgres_implementation_result.sql"),
        "INSERT INTO merge_requests
             (workspace_id,merge_request_id,repository_id,selector_from,selector_to,created_at,updated_at)
         VALUES ('old-w','retained-mr','retained-repo','topic','develop','1','2');
         INSERT INTO merge_request_ticket_relations VALUES ('old-w','retained-mr','old-parent','implements','1');
         INSERT INTO merge_request_source_observations
             (workspace_id,merge_request_id,subject_ref,previous_subject_ref,observed_at)
         VALUES ('old-w','retained-mr',repeat('a',40),NULL,'1'),
                ('old-w','retained-mr',repeat('b',40),repeat('a',40),'2');
         INSERT INTO ticket_implementation_results
             (workspace_id,ticket_id,operation_key,result_id,runtime_id,worker_id,request_json,created_at)
         VALUES ('old-w','old-parent','retained-result-op','retained-result','retained-runtime','retained-worker',
                 ' { \"kind\": \"result\", \"body\": \"saved result\" } ','3');",
    )).await.unwrap();
    let snapshot_history = async || {
        db.query_one(
            "SELECT jsonb_build_array(
                (SELECT jsonb_agg(to_jsonb(o) ORDER BY sequence) FROM merge_request_source_observations o),
                (SELECT to_jsonb(r) FROM ticket_implementation_results r WHERE result_id='retained-result'),
                (SELECT jsonb_agg(to_jsonb(n) ORDER BY sequence) FROM notification_sources n),
                (SELECT jsonb_agg(to_jsonb(d) ORDER BY source_sequence) FROM notification_decisions d))::text",
            &[],
        ).await.unwrap().get::<_, String>(0)
    };
    let retained_history = snapshot_history().await;
    db.batch_execute(concat!(
        include_str!("../../../crates/workspace-server/src/worker_source/runtime_request/postgres_external_workdir_schema.sql"), "\n",
        include_str!("../../../crates/workspace-server/src/worker_source/runtime_request/postgres_external_grant_audit.sql"),
        "INSERT INTO external_workdir_cleanup_receipts
             (workspace_id,grant_id,workdir_id,created_by,cleanup_document,response_json,connection_history_json,retired_at)
         VALUES ('old-w','retired-grant','retired-workdir','v2-account','{}',' { } ','[]','4');",
    )).await.unwrap();
    let snapshot_external_receipt = async || {
        db.query_one(
            "SELECT to_jsonb(r)::text FROM external_workdir_cleanup_receipts r
             WHERE workspace_id='old-w' AND grant_id='retired-grant'",
            &[],
        )
        .await
        .unwrap()
        .get::<_, String>(0)
    };
    let retained_external_receipt = snapshot_external_receipt().await;
    db.batch_execute(concat!(
        include_str!("../../../crates/workspace-server/src/worker_source/runtime_request/postgres_flow_sources.sql"), "\n",
        include_str!("../../../crates/workspace-server/src/worker_source/runtime_request/postgres_runtime_enrollment.sql"), "\n",
        include_str!("../../../crates/workspace-server/src/worker_source/runtime_request/postgres_config_adoption.sql"), "\n",
        include_str!("../../../crates/workspace-server/src/worker_source/runtime_request/postgres_repository_access.sql"), "\n",
        include_str!("../../../crates/workspace-server/src/worker_source/runtime_request/postgres_backend_jobs.sql"), "\n",
        include_str!("../../../crates/workspace-server/src/worker_source/runtime_request/postgres_backend_job_settlement.sql"), "\n",
        include_str!("../../../crates/workspace-server/src/worker_source/runtime_request/postgres_recording_input.sql"), "\n",
        include_str!("../../../crates/workspace-server/src/worker_source/runtime_request/postgres_legacy_job_history.sql"), "\n",
        include_str!("../../../crates/workspace-server/src/worker_source/runtime_request/postgres_legacy_job_recovery.sql"), "\n",
        include_str!("../../../crates/workspace-server/src/worker_source/runtime_request/postgres_legacy_notification_history.sql"),
    )).await.unwrap();
    db.batch_execute(include_str!("../../../crates/workspace-server/src/worker_source/runtime_request/postgres_device_login.sql")).await.unwrap();
    db.batch_execute(
        "ALTER TABLE worker_removal_operations
        DROP COLUMN worker_observation_fingerprint, DROP COLUMN completion_fingerprint",
    )
    .await
    .unwrap();
    db.batch_execute(concat!(
        include_str!("../../../crates/workspace-server/src/worker_source/runtime_request/postgres_plugin_catalog.sql"), "\n",
        "INSERT INTO plugin_operations VALUES
            ('old-w','retained-plugin-op','v2-account','install','retained-plugin-key',
             repeat('a',64),' { \"saved\": true } ');",
    )).await.unwrap();
    let snapshot_plugin_operation = async || {
        db.query_one(
            "SELECT to_jsonb(o)::text FROM plugin_operations o WHERE operation_id='retained-plugin-op'",
            &[],
        )
        .await
        .unwrap()
        .get::<_, String>(0)
    };
    let retained_plugin_operation = snapshot_plugin_operation().await;
    db.batch_execute(concat!(
        include_str!("../../../crates/workspace-server/src/plugin_receipt/postgres.sql"), "\n",
        include_str!("../../../crates/workspace-server/src/worker_source/runtime_request/postgres_plugin_data.sql"),
    )).await.unwrap();
    if matches!(scenario, PriorCatalog::ExecutingRemovalV30) {
        db.batch_execute("INSERT INTO worker_removal_operations
       (operation_id,plan_id,input_fingerprint,workspace_id,runtime_id,worker_id,worker_updated_at,
        policy_id,policy_digest,session_disposition,metadata_disposition,archive_retention_kind,
        archive_retention_seconds,diagnostics_disposition,diagnostics_retention_seconds,archive_id,
        blockers_json,state,reason,created_at,updated_at,runtime_binding_id)
       SELECT 'retained-removal','retained-plan','retained-input','old-w','retained-runtime','retained-worker','1',
        policy_id,policy_digest,session_disposition,metadata_disposition,archive_retention_kind,
        archive_retention_seconds,diagnostics_disposition,diagnostics_retention_seconds,'retained-archive',
        ' [ ] ','executing','retain admission','1','2','retained-generation'
       FROM workspace_worker_retention_policy_snapshots WHERE policy_id='retained-current';")
        .await.unwrap();
    }
    let snapshot_workdir = async || {
        db.query_one(
            "SELECT to_jsonb(w)::text FROM workdir_registry w WHERE workdir_id='retained-workdir'",
            &[],
        )
        .await
        .unwrap()
        .get::<_, String>(0)
    };
    let retained_workdir = snapshot_workdir().await;
    let snapshot_removal = async || {
        let row = db
            .query_one(
                "SELECT to_jsonb(o)::text, dispatch_phase
                 FROM worker_removal_operations o WHERE operation_id='retained-removal'",
                &[],
            )
            .await
            .unwrap();
        (row.get::<_, String>(0), row.get::<_, Option<String>>(1))
    };
    let retained_removal = if matches!(scenario, PriorCatalog::ExecutingRemovalV30) {
        Some(snapshot_removal().await)
    } else {
        None
    };
    let snapshot_launch = async || {
        db.query_one("SELECT to_jsonb(b)::text FROM core_worker_launch_bindings b WHERE operation_id='retained-op'", &[])
            .await.unwrap().get::<_, String>(0)
    };
    let retained_launch = snapshot_launch().await;
    let snapshot_retention = async || {
        db.query_one("SELECT jsonb_build_array(
            (SELECT to_jsonb(p) FROM workspace_worker_retention_policies p WHERE p.workspace_id='old-w'),
            (SELECT jsonb_agg(to_jsonb(s) ORDER BY s.policy_id)
             FROM workspace_worker_retention_policy_snapshots s WHERE s.workspace_id='old-w'))::text", &[])
            .await.unwrap().get::<_, String>(0)
    };
    let retained_policy = snapshot_retention().await;
    db.batch_execute(concat!(
        include_str!("../../../crates/workspace-server/src/worker_source/runtime_request/postgres_plugin_service.sql"),
        include_str!("../../../crates/workspace-server/src/worker_source/runtime_request/postgres_plugin_service_delivery.sql"), "\n",
        include_str!("../../../crates/workspace-server/src/worker_source/runtime_request/postgres_audit_provenance.sql"),
        include_str!("../../../crates/workspace-server/src/worker_source/runtime_request/postgres_legacy_asset_archives.sql"),
        include_str!("../../../crates/workspace-server/src/worker_source/runtime_request/postgres_legacy_subject_deletions.sql"), "\n",
        include_str!("../../../crates/workspace-server/src/worker_source/runtime_request/postgres_passkey_ceremonies.sql"), "\n",
        include_str!("../../../crates/workspace-server/src/worker_source/runtime_request/postgres_legacy_operation_fences.sql"), "\n",
    )).await.unwrap();
    if version == 30 {
        db.batch_execute(include_str!("../../../crates/workspace-server/src/worker_source/runtime_request/postgres_launch_config_grants.sql"))
            .await.unwrap();
    }
    db.execute(
        "INSERT INTO catalog_identity VALUES (TRUE, $1, $2)",
        &[&CATALOG_ID, &version],
    )
    .await
    .unwrap();
    let token = "isolated-v2-admin-test-bearer";
    let hash = token_hash(token);
    db.execute(
        "INSERT INTO api_tokens VALUES ('v2-token', $1, 'v2-user', 'prior fixture', '1',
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
            WHERE t.token_id = 'v2-token'",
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
    assert_eq!(catalog_version(&db).await, version);
    assert_eq!(snapshot_admin().await, before);
    assert_eq!(read_watermark().await, expected_watermark);
    let rollout_shape = async || {
        let row = db
            .query_one(
                "SELECT to_regclass('external_workdir_grants') IS NOT NULL,
                    EXISTS (SELECT 1 FROM pg_constraint
                            WHERE conrelid='workdir_registry'::regclass
                              AND conname='workdir_registry_external_grant_fk'),
                    to_regclass('audit_events') IS NOT NULL,
                    to_regclass('flow_sources') IS NOT NULL,
                    to_regclass('backend_jobs') IS NOT NULL,
                    to_regclass('backend_job_execution_fences') IS NOT NULL,
                    to_regclass('backend_job_recording_inputs') IS NOT NULL,
                    EXISTS (SELECT 1 FROM pg_constraint
                            WHERE conrelid='notification_sources'::regclass
                              AND conname='notification_source_job_ticket'),
                    (SELECT attnotnull FROM pg_attribute
                     WHERE attrelid='notification_sources'::regclass AND attname='ticket_id'),
                    to_regclass('legacy_backend_job_history') IS NOT NULL,
                    to_regprocedure('is_legacy_backend_job(text,text)') IS NOT NULL,
                    to_regclass('device_authorizations') IS NOT NULL,
                    to_regclass('plugin_uploads') IS NOT NULL,
                    to_regclass('plugin_operations') IS NOT NULL,
                    EXISTS (SELECT 1 FROM pg_attribute WHERE attrelid='worker_removal_operations'::regclass
                        AND attname='worker_observation_fingerprint' AND NOT attisdropped),
                    EXISTS (SELECT 1 FROM pg_attribute WHERE attrelid='worker_removal_operations'::regclass
                        AND attname='completion_fingerprint' AND NOT attisdropped),
                    to_regclass('external_workdir_worker_launch_links') IS NOT NULL,
                    to_regclass('plugin_service_delivery_attempts') IS NOT NULL",
                &[],
            )
            .await
            .unwrap();
        let shape: [bool; 18] = std::array::from_fn(|index| row.get(index));
        shape
    };
    let installed_rollout = [
        true, true, true, true, true, true, true, true, false, true, true, true, true, true, false,
        false, true, true,
    ];
    assert_eq!(rollout_shape().await, installed_rollout);
    assert_eq!(plugin_ledger_shape(&db).await, [true, true]);
    assert_eq!(audit_provenance_column(&db).await, Some(true));
    assert_eq!(subject_deletion_tables(&db).await, [true; 5]);

    assert_eq!(launch_config_grant_shape(&db).await, [version == 30; 6]);
    assert_eq!(diagnostic_archive_shape(&db).await, [false; 5]);
    assert_eq!(ticket_raw_metadata_column(&db).await, None);
    assert_eq!(legacy_removal_tables(&db).await, [false; 2]);

    if let Some((expected, prior_phase)) = retained_removal {
        // The v30 fixture retains an executing removal without dispatch evidence.
        // The schema upgrade commits, but it must not turn that evidence into
        // authority to resume the removal.
        assert_eq!(prior_phase.as_deref(), Some("legacy_completed_only"));
        product.refused(product.serve(&config, false), PENDING_REMOVAL);
        assert_eq!(catalog_version(&db).await, CURRENT_CATALOG_VERSION);
        assert_combined_catalog_shape(&db).await;
        assert_eq!(rollout_shape().await, installed_rollout);
        assert_eq!(subject_deletion_tables(&db).await, [true; 5]);
        assert_eq!(plugin_ledger_shape(&db).await, [true, true]);
        assert_eq!(audit_provenance_column(&db).await, Some(true));
        assert_eq!(snapshot_history().await, retained_history);
        assert_eq!(
            snapshot_removal().await,
            (expected, Some("legacy_completed_only".to_owned())),
        );
        assert_eq!(snapshot_workdir().await, retained_workdir);
        assert_eq!(read_watermark().await, expected_watermark);
        assert!(last_used(&db, &hash).await.is_none());
        drop(db);
        driver.abort();
        pg.stop();
        product.finish();
        return;
    }
    let existing = product.serve(&config, false);
    let url = ready(&existing, &http).await;
    assert_eq!(catalog_version(&db).await, CURRENT_CATALOG_VERSION);
    assert_combined_catalog_shape(&db).await;
    let diagnostic_watermark = db
        .query_opt(
            "SELECT sqlite_high_watermark FROM legacy_projection_diagnostic_allocator",
            &[],
        )
        .await
        .unwrap()
        .map(|row| row.get::<_, i64>(0));
    assert_eq!(diagnostic_watermark, None);
    assert_eq!(
        db.query_one("SELECT meta_raw_json FROM typed_tickets WHERE workspace_id='old-w' AND ticket_id='old-t'", &[])
            .await.unwrap().get::<_, String>(0),
        "{}"
    );
    let installed = db
        .query_one(
            "SELECT to_regclass('ticket_implementation_results') IS NOT NULL,
                    to_regclass('merge_request_thread_events') IS NOT NULL,
                    to_regprocedure('emit_merge_request_notification(text,text,text,text,text)') IS NOT NULL,
                    EXISTS (SELECT 1 FROM pg_trigger
                        WHERE tgrelid=to_regclass('merge_request_source_observations')
                          AND tgname='notification_mr_source'),
                    NOT EXISTS (SELECT 1 FROM pg_trigger
                        WHERE tgrelid=to_regclass('merge_request_thread_events')
                          AND tgname='notification_mr_event')",
            &[],
        )
        .await
        .unwrap();
    assert!((0..5).all(|index| installed.get::<_, bool>(index)));
    assert_eq!(subject_deletion_tables(&db).await, [true; 5]);
    assert_eq!(rollout_shape().await, installed_rollout);
    assert_eq!(plugin_ledger_shape(&db).await, [true, true]);
    assert_eq!(audit_provenance_column(&db).await, Some(true));
    assert_eq!(snapshot_plugin_operation().await, retained_plugin_operation);
    assert_eq!(snapshot_history().await, retained_history);
    assert_eq!(snapshot_external_receipt().await, retained_external_receipt);
    assert_eq!(snapshot_admin().await, before);
    assert_eq!(snapshot_retention().await, retained_policy);
    assert_eq!(snapshot_drive().await, retained_drive);
    assert_eq!(snapshot_ticket().await, retained_ticket);
    assert_eq!(read_watermark().await, expected_watermark);
    let receipts = db
        .query_one(
            "SELECT (SELECT count(*) FROM workspace_tag_operations),
                (SELECT count(*) FROM typed_ticket_parent_operations)",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(
        (receipts.get::<_, i64>(0), receipts.get::<_, i64>(1)),
        (1, 0)
    );
    {
        assert_eq!(
            db.query_one(
                "SELECT input_json FROM workspace_tag_operations WHERE operation_key='tag-op'",
                &[]
            )
            .await
            .unwrap()
            .get::<_, String>(0),
            " { } "
        );
    }
    assert_eq!(snapshot_workdir().await, retained_workdir);
    assert_eq!(snapshot_launch().await, retained_launch);
    assert_eq!(db.query_one("SELECT is_nullable FROM information_schema.columns
        WHERE table_schema='yoi_catalog' AND table_name='core_worker_launch_bindings' AND column_name='runtime_binding_id'", &[])
        .await.unwrap().get::<_, &str>(0), "YES");

    assert_eq!(
        workspace_json(
            http.get(format!("{url}{ACCESS}")).bearer_auth(token),
            StatusCode::OK
        )
        .await,
        json!({"is_admin": true})
    );
    assert!(last_used(&db, &hash).await.is_some());
    {
        let ticket = format!("{url}/api/w/old-w/tickets/T-1");
        let response = http.get(&ticket).bearer_auth(token).send().await.unwrap();
        let status = response.status();
        let retained: Value = response.json().await.unwrap();
        assert_eq!(
            status,
            StatusCode::OK,
            "reading retained fixture after upgrade: {retained}"
        );
        assert_eq!(retained["initial_post"]["body"], "old v3 body");
        assert_eq!(retained["initial_post"]["author"], "legacy");
        assert_eq!(retained["tags"][0]["id"], "old-tag");
        let edited = workspace_json(
            http.patch(&ticket)
                .bearer_auth(token)
                .json(&json!({"old_string":"old v3 body", "new_string":"new v4 body"})),
            StatusCode::OK,
        )
        .await;
        assert_eq!(edited["initial_post"]["body"], "new v4 body");
        assert_eq!(edited["initial_post"]["author"], "legacy");
        assert_eq!(
            edited["initial_post"]["event_ref"],
            retained["initial_post"]["event_ref"]
        );
    }
    assert!(
        db.query_one(
            "SELECT to_regclass('yoi_catalog.core_worker_launch_bindings') IS NOT NULL",
            &[],
        )
        .await
        .unwrap()
        .get::<_, bool>(0)
    );
    existing.shutdown().unwrap();
    drop(db);
    driver.abort();
    pg.stop();
    product.finish();
}

// Use the normal create and detail routes across a product process restart.
#[cfg(feature = "postgres-catalog-validation")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn product_ticket_create_and_reopen_over_http_without_shared_sqlite() {
    ticket_create_and_read_after_restart(CatalogSelector::Validation).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_selection_creates_edits_and_reopens_ticket_without_shared_sqlite() {
    ticket_create_and_read_after_restart(CatalogSelector::Product).await;
}

async fn ticket_create_and_read_after_restart(selector: CatalogSelector) {
    let mut pg = PgFixture::start().await;
    let pg_config = pg.config();
    let (db, connection) = pg_config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    let product = Product::with_selector(selector);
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
    in_b["body"] = json!("Different Workspace post");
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

    let endpoint_detail = format!("{url}/api/w/{a}/tickets/T-1");
    let before = workspace_json(
        http.get(&endpoint_detail).bearer_auth(member_token),
        StatusCode::OK,
    )
    .await;
    assert_eq!(before["id"], id);
    assert_eq!(before["record_source"], "postgres_yoi_ticket");
    assert_eq!(before["content_digest"], row.get::<_, &str>(4));
    assert_eq!(before["initial_post"]["body"], "First post");
    assert_eq!(before["initial_post"]["event_ref"], row.get::<_, &str>(2));
    // Initial requirements are editable by current Workspace members.
    assert_eq!(before["initial_post"]["editable"], true);
    assert_eq!(before["action_eligibility"]["can_set_parent"], false);
    assert_eq!(
        before["current_closure"]["operation_key"],
        row.get::<_, &str>(5)
    );
    assert_eq!(before["events"], json!([]));
    assert_eq!(before["merge_requests"], json!([]));
    assert_eq!(before["related_workers"]["items"], json!([]));

    // Seed retained MR and Worker rows, and a conversation with a historical
    // Subject mention not supported by the human-only PostgreSQL write route.
    let author = json!({"kind":"user", "account_id":member_account}).to_string();
    let current_name = "Current conversation member name";
    db.execute(
        "UPDATE yoi_catalog.accounts SET display_name=$2 WHERE account_id=$1",
        &[&member_account, &current_name],
    )
    .await
    .unwrap();
    db.execute("INSERT INTO yoi_catalog.typed_ticket_events
                   (workspace_id,ticket_id,event_index,event_ref,kind,author,body,edited_by)
                VALUES ($1,$2,0,$2||':0','comment','user:'||$3,'Saved discussion',NULL),
                       ($1,$2,1,$2||':1','implementation_report','worker:r/w','Saved report','worker:r/gone')",
        &[a,&id,&member_account]).await.unwrap();
    db.execute(
        "INSERT INTO yoi_catalog.typed_ticket_event_attributes
                   (workspace_id,ticket_id,event_index,key,value)
                VALUES ($1,$2,0,'conversation_author',$3),
                       ($1,$2,0,'conversation_comment_input','private fixture input')",
        &[a, &id, &author],
    )
    .await
    .unwrap();
    db.execute("INSERT INTO yoi_catalog.typed_ticket_event_references
                   (workspace_id,ticket_id,event_index,ordinal,kind,target)
                VALUES ($1,$2,0,0,'mention_user',$3), ($1,$2,0,1,'mention_subject','missing-subject'),
                       ($1,$2,0,2,'reply_to',$2||':-1')", &[a,&id,&member_account]).await.unwrap();
    db.execute(
        "INSERT INTO yoi_catalog.workspace_resource_keys VALUES
                   ($1,'worker','72:77',1,'W-1','1'), ($2,'worker','72:676F6E65',1,'W-1','1')",
        &[a, b],
    )
    .await
    .unwrap();
    db.execute("INSERT INTO yoi_catalog.typed_ticket_related_workers
                   (workspace_id,record_id,ticket_id,runtime_id,worker_id,actor,at,provenance_json)
                VALUES ($1,'retained-worker',$2,'r','w','worker:r/w','2026-01-01T00:00:00Z','{\"kind\":\"historical\"}')",
        &[a,&id]).await.unwrap();
    let date = "2026-01-01T00:00:00Z";
    db.batch_execute("SET search_path = yoi_catalog, pg_catalog")
        .await
        .unwrap();
    db.execute("INSERT INTO yoi_catalog.merge_requests
                   (workspace_id,merge_request_id,repository_id,selector_from,selector_to,created_at,updated_at,lifecycle)
                SELECT $1,'fixture-mr',repository_id,'refs/heads/fixture','refs/heads/main',$2,$2,'{\"kind\":\"implementation\"}'
                FROM yoi_catalog.repositories WHERE workspace_id=$1 AND repository_key='fixture'", &[a,&date]).await.unwrap();
    db.execute(
        "INSERT INTO yoi_catalog.merge_request_ticket_relations
                   VALUES ($1,'fixture-mr',$2,'implements',$3)",
        &[a, &id, &date],
    )
    .await
    .unwrap();
    let source = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let worker = json!({"runtime_id":"r", "worker_id":"w"});
    let reviewer = json!({"runtime_id":"r", "worker_id":"reviewer"});
    let review_request = json!({"event_id":"review-request", "sequence":1, "subject_ref":source,
        "ticket_content_digest":before["content_digest"], "reviewer":reviewer, "requested_by":worker, "created_at":date});
    let review = json!({"event_id":"review", "sequence":2, "request_event_id":"review-request", "subject_ref":source,
        "ticket_content_digest":before["content_digest"], "reviewer":reviewer, "decision":"approve", "body":"Saved approval",
        "findings":[], "created_at":date});
    for (event_id, sequence, kind, payload) in [
        (
            "review-request",
            1_i64,
            "review_requested",
            review_request.to_string(),
        ),
        ("review", 2_i64, "review", review.to_string()),
    ] {
        db.execute("INSERT INTO yoi_catalog.merge_request_thread_events
                       (workspace_id,merge_request_id,event_id,sequence,kind,payload_json,created_at)
                    VALUES ($1,'fixture-mr',$2,$3,$4,$5,$6)", &[a,&event_id,&sequence,&kind,&payload,&date]).await.unwrap();
    }
    // All retained rows exist before a fresh Server opens the same PG catalog.
    // The reads below are normal HTTP calls, not a direct DB substitute, nor
    // bootstrap-time projections that could accidentally use shared SQLite.
    first.shutdown().unwrap();
    let restarted = product.serve(&config, false);
    let url = ready(&restarted, &http).await;
    let endpoint_detail = format!("{url}/api/w/{a}/tickets/T-1");
    let after_restart = workspace_json(
        http.get(&endpoint_detail).bearer_auth(member_token),
        StatusCode::OK,
    )
    .await;
    assert_eq!(after_restart["id"], first_a["id"]);
    assert_eq!(after_restart["resource_key"], first_a["resource_key"]);
    assert_eq!(after_restart["content_digest"], before["content_digest"]);
    assert_eq!(after_restart["initial_post"], before["initial_post"]);
    assert_eq!(after_restart["events"][0]["body"], "Saved discussion");
    assert_eq!(after_restart["events"][0]["author"], current_name);

    // An authenticated Hosting admin who isn't a member is distinct from a
    // reader of a different Ticket with the same human-facing number.
    let other_endpoint = format!("{url}/api/w/{b}/tickets/T-1");
    let other = workspace_json(
        http.get(&other_endpoint).bearer_auth(owner_token),
        StatusCode::OK,
    )
    .await;
    assert_eq!(other["id"], first_b["id"]);
    assert_eq!(other["initial_post"]["body"], "Different Workspace post");
    assert_eq!(other["merge_requests"], json!([]));
    let denied = workspace_json(
        http.get(&other_endpoint).bearer_auth(member_token),
        StatusCode::FORBIDDEN,
    )
    .await;
    assert!(denied.get("initial_post").is_none());
    assert!(!denied.to_string().contains("Different Workspace post"));

    let show = format!("{endpoint_detail}/show");
    let recent = workspace_json(
        http.post(&show)
            .bearer_auth(owner_token)
            .json(&json!({"event_limit":1})),
        StatusCode::OK,
    )
    .await;
    assert_eq!(recent["event_count"], 2);
    assert_eq!(recent["events"][0]["body"], "Saved report");
    assert_eq!(recent["events"][0]["author"], "worker:r/w");
    assert_eq!(recent["events"][0]["author_worker_key"], "W-1");
    assert_eq!(recent["events"][0]["edited_by"], "worker:r/gone");
    assert!(recent["events"][0]["edited_by_worker_key"].is_null());
    assert_eq!(
        recent["related_workers"]["items"][0]["worker_resource_key"],
        "W-1"
    );
    assert_eq!(
        recent["implementation_reports"][0]["event_ref"],
        recent["events"][0]["event_ref"]
    );
    assert_eq!(recent["merge_request"]["review_subject_ref"], source);
    assert_eq!(recent["merge_request"]["review_status"], "unknown");
    assert_eq!(
        recent["merge_request"]["source_ref_observation"]["code"],
        "source_ref_runtime_unavailable"
    );
    assert!(recent["merge_request"]["current_subject_ref"].is_null());
    assert_eq!(recent["evidence"]["approved_current_subject"], false);
    let prior_page = json!({"event_cursor": recent["event_page"]["next_cursor"], "event_limit":1});
    let prior = workspace_json(
        http.post(&show).bearer_auth(owner_token).json(&prior_page),
        StatusCode::OK,
    )
    .await;
    assert_eq!(prior["events"][0]["author"], current_name);
    assert_eq!(prior["events"][0]["body"], "Saved discussion");
    let mentions: Value = serde_json::from_str(
        prior["events"][0]["attributes"]["mentions"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(mentions[0]["account_id"], member_account);
    assert_eq!(mentions[0]["display_name"], current_name);
    assert_eq!(mentions[1]["subject_id"], "missing-subject");
    // No positive assertion about a current Subject label: this launch has no Subject authority.
    assert_eq!(mentions[1]["display_name"], "Unavailable Subject");
    assert_eq!(
        prior["events"][0]["attributes"]["reply_to"],
        before["initial_post"]["event_ref"]
    );
    assert!(
        prior["events"][0]["attributes"]
            .get("conversation_comment_input")
            .is_none()
    );

    // A completed MR is anchored to its retained merge result, not a Runtime.
    // A later revoke invalidates the approval without erasing the saved result.
    db.execute("UPDATE yoi_catalog.merge_requests SET lifecycle=$2 WHERE workspace_id=$1 AND merge_request_id='fixture-mr'",
        &[a,&r#"{"kind":"integration","started_by":"review"}"#]).await.unwrap();
    let merge = json!({"event_id":"merge", "sequence":3, "operation_id":"fixture-merge",
        "approval_event_id":"review", "approved_source_ref":source,
        "target_ref_before":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", "target_ref_after":source,
        "strategy":"fast_forward", "resolution":"none", "merged_by":worker, "created_at":date})
    .to_string();
    db.execute(
        "INSERT INTO yoi_catalog.merge_request_thread_events
                   (workspace_id,merge_request_id,event_id,sequence,kind,payload_json,created_at)
                VALUES ($1,'fixture-mr','merge',3,'merge',$2,$3)",
        &[a, &merge, &date],
    )
    .await
    .unwrap();
    db.execute("UPDATE yoi_catalog.merge_requests SET lifecycle=$2 WHERE workspace_id=$1 AND merge_request_id='fixture-mr'",
        &[a,&r#"{"kind":"completed","completion":{"kind":"published","started_by":"review","merge_event_id":"merge"}}"#]).await.unwrap();
    let integrated = workspace_json(
        http.get(&endpoint_detail).bearer_auth(owner_token),
        StatusCode::OK,
    )
    .await;
    assert_eq!(
        integrated["merge_request"]["source_ref_observation"]["status"],
        "not_required"
    );
    assert_eq!(integrated["merge_request"]["current_subject_ref"], source);
    assert_eq!(integrated["merge_request"]["review_status"], "approved");
    assert_eq!(
        integrated["merge_request"]["review_excerpt"],
        "Saved approval"
    );
    // This older fixture review attests the MR result but has no linked
    // Ticket review snapshot; aggregate Ticket evidence stays pending.
    assert_eq!(integrated["evidence"]["review_status"], "pending");
    let query = format!("{url}/api/w/{a}/tickets/query");
    let evidence = workspace_json(
        http.post(&query)
            .bearer_auth(owner_token)
            .json(&json!({"evidence":["merge_request","commit"], "review_status":"pending"})),
        StatusCode::OK,
    )
    .await;
    assert_eq!(evidence["items"][0]["id"], id);
    assert_eq!(evidence["items"][0]["evidence"], integrated["evidence"]);
    assert_eq!(
        evidence["items"][0]["merge_requests"],
        integrated["merge_requests"]
    );
    let revoked = json!({"event_id":"revoked", "sequence":4, "review_event_id":"review", "subject_ref":source,
        "reason":"Fixture revoked", "revoked_by":reviewer, "created_at":date}).to_string();
    db.execute(
        "INSERT INTO yoi_catalog.merge_request_thread_events
                   (workspace_id,merge_request_id,event_id,sequence,kind,payload_json,created_at)
                VALUES ($1,'fixture-mr','revoked',4,'review_revoked',$2,$3)",
        &[a, &revoked, &date],
    )
    .await
    .unwrap();
    let invalid = workspace_json(
        http.get(&endpoint_detail).bearer_auth(owner_token),
        StatusCode::OK,
    )
    .await;
    assert_eq!(invalid["merge_request"]["current_subject_ref"], source);
    assert_eq!(invalid["merge_request"]["review_status"], "unknown");
    assert!(invalid["merge_request"]["integration_evidence_error"].is_string());
    assert_eq!(invalid["evidence"]["approved_current_subject"], false);
    let no_longer_pending = workspace_json(
        http.post(&query)
            .bearer_auth(owner_token)
            .json(&json!({"review_status":"pending"})),
        StatusCode::OK,
    )
    .await;
    assert_eq!(no_longer_pending["items"], json!([]));

    db.batch_execute(
        "ALTER TABLE yoi_catalog.merge_request_thread_events RENAME TO fixture_mr_unavailable",
    )
    .await
    .unwrap();
    let failure = workspace_json(
        http.get(&endpoint_detail).bearer_auth(owner_token),
        StatusCode::SERVICE_UNAVAILABLE,
    )
    .await;
    assert!(failure.get("merge_requests").is_none());
    assert!(!failure.to_string().contains("Saved discussion"));
    let failed_query = workspace_json(
        http.post(&query).bearer_auth(owner_token).json(&json!({})),
        StatusCode::SERVICE_UNAVAILABLE,
    )
    .await;
    assert!(failed_query.get("items").is_none());
    assert!(!failed_query.to_string().contains("Saved discussion"));
    db.batch_execute(
        "ALTER TABLE yoi_catalog.fixture_mr_unavailable RENAME TO merge_request_thread_events",
    )
    .await
    .unwrap();

    db.execute(
        "DELETE FROM yoi_catalog.workspace_members WHERE workspace_id=$1 AND account_id=$2",
        &[a, &member_account],
    )
    .await
    .unwrap();
    let denied = workspace_json(
        http.post(&show).bearer_auth(member_token).json(&json!({})),
        StatusCode::FORBIDDEN,
    )
    .await;
    assert!(!denied.to_string().contains("Saved discussion"));
    assert!(denied.get("related_workers").is_none());
    let denied_get = workspace_json(
        http.get(&endpoint_detail).bearer_auth(member_token),
        StatusCode::FORBIDDEN,
    )
    .await;
    assert!(denied_get.get("initial_post").is_none());
    assert!(denied_get.get("merge_requests").is_none());
    let retained = workspace_json(
        http.get(&endpoint_detail).bearer_auth(owner_token),
        StatusCode::OK,
    )
    .await;
    assert_eq!(retained["initial_post"]["body"], "First post");
    assert_eq!(retained["events"][0]["body"], "Saved discussion");
    assert_eq!(retained["events"][0]["author"], "Unavailable User");
    assert_eq!(
        retained["events"][0]["event_ref"],
        prior["events"][0]["event_ref"]
    );
    assert_eq!(retained["merge_request"]["review_subject_ref"], source);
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

    if selector == CatalogSelector::Product {
        let detail = format!("{url}/api/w/{a}/tickets/T-2");
        let edited = workspace_json(
            http.patch(&detail).bearer_auth(owner_token).json(&json!({
                "old_string": "First post", "new_string": "Updated product requirements",
            })),
            StatusCode::OK,
        )
        .await;
        assert_eq!(
            edited["initial_post"]["body"],
            "Updated product requirements"
        );
        assert_eq!(edited["state"], "closed");
        assert!(edited["closure_operation_key"].is_string());
        let reopened = workspace_json(
            http.post(format!("{url}/workspaces/{a}/tickets/T-2/case"))
                .bearer_auth(owner_token)
                .json(&json!({
                    "expected_content_digest": edited["content_digest"],
                    "expected_state": edited["state"],
                    "expected_closure_operation_key": edited["closure_operation_key"],
                    "operation_key": "product-reopen",
                    "action": {"action": "reopen"},
                    "explanation": "Continue with the updated requirements",
                })),
            StatusCode::OK,
        )
        .await;
        assert_eq!(reopened["workflow_state"], "open");
        restarted.shutdown().unwrap();
        let restarted = product.serve(&config, false);
        let url = ready(&restarted, &http).await;
        let saved = workspace_json(
            http.get(format!("{url}/api/w/{a}/tickets/T-2"))
                .bearer_auth(owner_token),
            StatusCode::OK,
        )
        .await;
        assert_eq!(saved["state"], "open");
        assert_eq!(saved["current_closure"], Value::Null);
        assert_eq!(
            saved["initial_post"]["body"],
            "Updated product requirements"
        );
        restarted.shutdown().unwrap();
        drop(db);
        driver.abort();
        pg.stop();
        product.finish();
        return;
    }

    restarted.shutdown().unwrap();
    drop(db);
    driver.abort();
    pg.stop();
    product.finish();
}

// Membership writes go through the public endpoints; Ticket and Workspace catalog
// reads observe the resulting permissions without an intervening process restart.
#[cfg(feature = "postgres-catalog-validation")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn product_workspace_membership_over_http_without_shared_sqlite() {
    let mut pg = PgFixture::start().await;
    let pg_config = pg.config();
    let (db, connection) = pg_config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    let product = Product::new();
    let config = product.config("catalog.toml", &pg_config, CATALOG_ID);
    let http = Client::builder().timeout(WAIT).no_proxy().build().unwrap();
    let first = product.serve(&config, true);
    let url = ready(&first, &http).await;
    let owner = product.hosting_admin(&config, "members-owner");
    // A hosting administrator is still neither a member nor a Workspace owner.
    let member = product.hosting_admin(&config, "members-target");
    let bearer = owner["access_token"].as_str().unwrap();
    let viewer = member["access_token"].as_str().unwrap();
    let owner_id = owner["user"]["account_id"].as_str().unwrap();
    let member_id = member["user"]["account_id"].as_str().unwrap();
    let workspace = |name: &'static str| {
        http.post(format!("{url}{WORKSPACES}"))
            .bearer_auth(bearer)
            .json(&json!({"operation_key":name,"display_name":name}))
    };
    let a = workspace_json(workspace("Members A"), StatusCode::CREATED).await;
    let b = workspace_json(workspace("Members B"), StatusCode::CREATED).await;
    let a = &a["workspace"];
    let a_id = a["workspace_id"].as_str().unwrap();
    let b_id = b["workspace"]["workspace_id"].as_str().unwrap();
    let members_path = format!("/api/w/{a_id}/members");
    let members = format!("{url}{members_path}");
    let member_path = format!("{members_path}/{member_id}");
    let individual = format!("{url}{member_path}");
    let ticket = workspace_json(
        http.post(format!("{url}/api/w/{a_id}/tickets"))
            .bearer_auth(bearer)
            .json(&json!({"title":"Private Ticket","body":"Retained text","kind":"task","priority":"P2","labels":[],"risk_flags":[]})),
        StatusCode::OK,
    )
    .await;
    let ticket_id = ticket["resource_key"].as_str().unwrap();
    let ticket_path = format!("/api/w/{a_id}/tickets/{ticket_id}");
    let ticket_get = |root: &str| http.get(format!("{root}{ticket_path}")).bearer_auth(viewer);
    let page = |endpoint: &str| http.get(endpoint).bearer_auth(bearer);
    let add = |body: &Value| http.post(&members).bearer_auth(bearer).json(body);
    let add_one = json!({"operation_key":"add-one","expected_membership_change_key": null,"account_handle":"members-target"});
    let remove_one = json!({"operation_key":"remove-one","expected_membership_key":"add-one"});
    let remove = |body: &Value| http.delete(&individual).bearer_auth(bearer).json(body);

    workspace_json(http.get(&members), StatusCode::UNAUTHORIZED).await;
    workspace_json(
        http.get(&members).bearer_auth(viewer),
        StatusCode::FORBIDDEN,
    )
    .await;
    workspace_json(
        page(&members).header("x-yoi-runtime-request-proof", "unverified"),
        StatusCode::FORBIDDEN,
    )
    .await;
    workspace_json(ticket_get(&url), StatusCode::FORBIDDEN).await;
    assert_workspace_catalog(&http, &url, viewer, &[]).await;
    let initial = workspace_json(page(&members), StatusCode::OK).await;
    assert_eq!(initial["workspace_id"], a_id);
    assert!(initial["membership_change_key"].is_null());
    assert_eq!(initial["members"][0]["account_id"], owner_id);
    assert_eq!(initial["members"][0]["is_owner"], true);
    assert!(initial["members"][0]["membership_key"].is_null());
    assert_eq!(initial["members"].as_array().unwrap().len(), 1);
    workspace_json(
        page(&format!("{members}?limit=1001")),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(
        add(&json!({"operation_key":"missing-cas","account_handle":"members-target"}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNPROCESSABLE_ENTITY,
    );
    workspace_json(
        add(&json!({"operation_key":"unknown","expected_membership_change_key":null,"account_handle":"absent-account"})),
        StatusCode::NOT_FOUND,
    ).await;

    let receipt = workspace_json(add(&add_one), StatusCode::OK).await;
    assert_eq!(
        receipt,
        json!({"workspace_id":a_id,"account_id":member_id,"membership_key":"add-one","membership_change_key":"add-one","present":true,"replayed":false})
    );
    assert_workspace_catalog(&http, &url, viewer, &[a]).await;
    workspace_json(ticket_get(&url), StatusCode::OK).await;
    workspace_json(
        http.get(format!("{url}/api/w/{b_id}/tickets/{ticket_id}"))
            .bearer_auth(viewer),
        StatusCode::FORBIDDEN,
    )
    .await;
    workspace_json(
        http.get(&members).bearer_auth(viewer),
        StatusCode::FORBIDDEN,
    )
    .await;
    // Authorization precedes even an invalid mutation body.
    workspace_json(
        http.delete(&individual).bearer_auth(viewer),
        StatusCode::FORBIDDEN,
    )
    .await;
    workspace_json(
        http.delete(format!("{members}/{owner_id}"))
            .bearer_auth(bearer)
            .json(&remove_one),
        StatusCode::FORBIDDEN,
    )
    .await;
    let first_page = workspace_json(page(&format!("{members}?limit=1")), StatusCode::OK).await;
    let after = first_page["next_after_account_id"].as_str().unwrap();
    let mut ids = [owner_id, member_id];
    ids.sort_unstable();
    assert_eq!(after, ids[0]);
    assert_eq!(first_page["members"][0]["account_id"], ids[0]);
    assert_eq!(first_page["members"].as_array().unwrap().len(), 1);
    let second_page = workspace_json(
        page(&format!("{members}?limit=1&after_account_id={after}")),
        StatusCode::OK,
    )
    .await;
    assert_eq!(second_page["members"][0]["account_id"], ids[1]);
    assert!(second_page["next_after_account_id"].is_null());
    assert_eq!(
        second_page["membership_change_key"],
        first_page["membership_change_key"]
    );

    // Session provisioning is not mounted on the selected PG slice, so provision
    // only the credential fixture; both membership mutation routes must deny it.
    let cookie = "yoi_workspace_session=membership-browser";
    db.execute(
        "INSERT INTO yoi_catalog.browser_sessions VALUES ('membership', $1, $2, 'fixture', '2999-01-01T00:00:00Z', NULL)",
        &[&token_hash("membership-browser"), &owner["user"]["user_id"].as_str().unwrap()],
    ).await.unwrap();
    workspace_json(
        http.get(&members).header(reqwest::header::COOKIE, cookie),
        StatusCode::OK,
    )
    .await;
    workspace_json(
        http.post(&members)
            .header(reqwest::header::COOKIE, cookie)
            .json(&add_one),
        StatusCode::FORBIDDEN,
    )
    .await;
    workspace_json(
        http.delete(&individual)
            .header(reqwest::header::COOKIE, cookie)
            .json(&remove_one),
        StatusCode::FORBIDDEN,
    )
    .await;
    workspace_json(ticket_get(&url), StatusCode::OK).await;

    db.batch_execute("ALTER TABLE yoi_catalog.workspace_members RENAME TO unavailable_members")
        .await
        .unwrap();
    workspace_json(page(&members), StatusCode::SERVICE_UNAVAILABLE).await;
    db.batch_execute("ALTER TABLE yoi_catalog.unavailable_members RENAME TO workspace_members")
        .await
        .unwrap();
    let removed = workspace_json(remove(&remove_one), StatusCode::OK).await;
    assert_eq!(
        removed,
        json!({"workspace_id":a_id,"account_id":member_id,"membership_key":null,"membership_change_key":"remove-one","present":false,"replayed":false})
    );
    workspace_json(ticket_get(&url), StatusCode::FORBIDDEN).await;
    let replayed = workspace_json(add(&add_one), StatusCode::OK).await;
    let mut expected = receipt;
    expected["replayed"] = json!(true);
    assert_eq!(replayed, expected);
    workspace_json(ticket_get(&url), StatusCode::FORBIDDEN).await;
    workspace_json(add(&json!({"operation_key":"stale-add","expected_membership_change_key":null,"account_handle":"members-target"})), StatusCode::CONFLICT).await;

    first.shutdown().unwrap();
    let second = product.serve(&config, false);
    let url = ready(&second, &http).await;
    workspace_json(ticket_get(&url), StatusCode::FORBIDDEN).await;
    assert_workspace_catalog(&http, &url, viewer, &[]).await;
    let members = format!("{url}{members_path}");
    let individual = format!("{url}{member_path}");
    let prior = workspace_json(page(&members), StatusCode::OK).await;
    assert_eq!(prior["membership_change_key"], "remove-one");
    assert_eq!(prior["members"].as_array().unwrap().len(), 1);
    let added_again = json!({"operation_key":"add-two","expected_membership_change_key":"remove-one","account_handle":"members-target"});
    workspace_json(
        http.post(&members).bearer_auth(bearer).json(&added_again),
        StatusCode::OK,
    )
    .await;
    workspace_json(
        http.delete(&individual)
            .bearer_auth(bearer)
            .json(&json!({"operation_key":"stale-remove","expected_membership_key":"add-one"})),
        StatusCode::CONFLICT,
    )
    .await;
    let replayed = workspace_json(
        http.delete(&individual)
            .bearer_auth(bearer)
            .json(&remove_one),
        StatusCode::OK,
    )
    .await;
    let mut expected = removed;
    expected["replayed"] = json!(true);
    assert_eq!(replayed, expected);
    workspace_json(ticket_get(&url), StatusCode::OK).await;

    second.shutdown().unwrap();
    let third = product.serve(&config, false);
    let url = ready(&third, &http).await;
    assert_workspace_catalog(&http, &url, viewer, &[a]).await;
    let current = workspace_json(page(&format!("{url}{members_path}")), StatusCode::OK).await;
    assert_eq!(current["membership_change_key"], "add-two");
    assert!(
        current["members"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["account_id"] == member_id && row["membership_key"] == "add-two")
    );
    let detail = workspace_json(ticket_get(&url), StatusCode::OK).await;
    assert_eq!(detail["initial_post"]["body"], "Retained text");

    third.shutdown().unwrap();
    drop(db);
    driver.abort();
    pg.stop();
    product.finish();
}

#[cfg(all(feature = "postgres-catalog-validation", feature = "fixture-support"))]
#[path = "postgres_catalog_startup/flow_source_import.rs"]
mod flow_source_import;
#[cfg(all(feature = "postgres-catalog-validation", feature = "fixture-support"))]
#[path = "postgres_catalog_startup/recovery.rs"]
mod recovery;
#[cfg(all(feature = "postgres-catalog-validation", feature = "fixture-support"))]
#[path = "postgres_catalog_startup/runtime_enrollment_import.rs"]
mod runtime_enrollment_import;
#[cfg(all(feature = "postgres-catalog-validation", feature = "fixture-support"))]
#[path = "postgres_catalog_startup/workspace_import.rs"]
mod workspace_import;

#[cfg(all(feature = "postgres-catalog-validation", feature = "fixture-support"))]
#[path = "postgres_catalog_startup/workdir_import.rs"]
mod workdir_import;

#[cfg(all(feature = "postgres-catalog-validation", feature = "fixture-support"))]
#[path = "postgres_catalog_startup/database_recovery.rs"]
mod database_recovery;

// The same public routes used by the scoped clients, on fresh product processes.
#[cfg(feature = "postgres-catalog-validation")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn product_ticket_collection_pages_survive_restart_without_shared_sqlite() {
    let mut pg = PgFixture::start().await;
    let pg_config = pg.config();
    let (db, connection) = pg_config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    let product = Product::new();
    let config = product.config("catalog.toml", &pg_config, CATALOG_ID);
    let http = Client::builder().timeout(WAIT).no_proxy().build().unwrap();
    let server = product.serve(&config, true);
    let url = ready(&server, &http).await;
    let owner = product.hosting_admin(&config, "collection-owner");
    let member = product.hosting_admin(&config, "collection-member");
    let owner_token = owner["access_token"].as_str().unwrap();
    let member_token = member["access_token"].as_str().unwrap();
    let member_account = member["user"]["account_id"].as_str().unwrap();
    let mut workspaces = Vec::new();
    for name in ["one", "two"] {
        let response = workspace_json(
            http.post(format!("{url}{WORKSPACES}")).bearer_auth(owner_token).json(&json!({
                "operation_key":name, "display_name":name,
                "repository":{"repository_key":"fixture","uri":"https://example.invalid/query.git"}
            })), StatusCode::CREATED,
        ).await;
        workspaces.push(
            response["workspace"]["workspace_id"]
                .as_str()
                .unwrap()
                .to_owned(),
        );
    }
    let [a, b] = workspaces.as_slice() else {
        unreachable!()
    };
    let mut created = Vec::new();
    let collection = |url: &str, ws: &str| format!("{url}/api/w/{ws}/tickets");
    for (ws, title, body, state) in [
        (a, "Article Ä%_", "parent text", "open"),
        (a, "Child", "Body Ä%_", "closed"),
        (a, "Third", "plain body", "open"),
        (a, "Fourth", "plain body", "open"),
        (b, "Foreign Ä%_", "another Workspace", "open"),
    ] {
        created.push(workspace_json(http.post(collection(&url, ws)).bearer_auth(owner_token).json(&json!({
            "title":title,"body":body,"kind":"task","priority":"P2","workflow_state":state,"labels":[],"risk_flags":[],"targets":[]
        })), StatusCode::OK).await);
    }
    let id = |idx: usize| created[idx]["id"].as_str().unwrap();
    // Set exact tie/NULL boundaries and seed normal source rows for related
    // metadata (their writes are outside this PostgreSQL slice).
    db.execute("UPDATE yoi_catalog.typed_tickets SET updated_at=CASE WHEN ticket_id=$2 THEN NULL ELSE '2026-01-01T00:00:00Z' END WHERE workspace_id=$1", &[a,&id(3)]).await.unwrap();
    db.execute(
        "INSERT INTO yoi_catalog.typed_ticket_parent_links VALUES ($1,$2,$3,'parent-op')",
        &[a, &id(1), &id(0)],
    )
    .await
    .unwrap();
    db.execute("INSERT INTO yoi_catalog.typed_ticket_relations VALUES ($1,$2,'depends_on',$3,'fixture','fixture','2026-01-01T00:00:00Z')", &[a,&id(1),&id(0)]).await.unwrap();
    db.execute("INSERT INTO yoi_catalog.workspace_tags VALUES ($1,'active','Active','active','tag-op',false),($1,'removed','Removed','removed','tag-op',true)", &[a]).await.unwrap();
    db.execute(
        "INSERT INTO yoi_catalog.typed_ticket_tags VALUES ($1,$2,'active'),($1,$2,'removed')",
        &[a, &id(1)],
    )
    .await
    .unwrap();
    db.execute(
        "INSERT INTO yoi_catalog.typed_ticket_events
        (workspace_id,ticket_id,event_index,event_ref,kind,body,archived)
        VALUES ($1,$2,0,$2||':0','comment','Discussion Ω marker',false),
               ($1,$3,0,$3||':0','comment','Archived Ω marker',true)",
        &[a, &id(1), &id(2)],
    )
    .await
    .unwrap();

    let list_url = |endpoint: &str, cursor: Option<&str>| {
        let mut url = reqwest::Url::parse(endpoint).unwrap();
        url.query_pairs_mut().append_pair("limit", "2");
        if let Some(cursor) = cursor {
            url.query_pairs_mut().append_pair("cursor", cursor);
        }
        url
    };
    let endpoint = collection(&url, a);
    for request in [
        http.get(&endpoint),
        http.post(format!("{endpoint}/browse")).json(&json!({})),
        http.post(format!("{endpoint}/query")).json(&json!({})),
    ] {
        let denied = workspace_json(request.bearer_auth(member_token), StatusCode::FORBIDDEN).await;
        assert!(denied.get("items").is_none());
    }
    let added = workspace_json(
        http.post(format!("{url}/api/w/{a}/members")).bearer_auth(owner_token)
            .json(&json!({"operation_key":"collection-grant","expected_membership_change_key":null,"account_handle":"collection-member"})),
        StatusCode::OK,
    ).await;
    assert_eq!(added["account_id"], member_account);
    let membership_key = added["membership_key"].as_str().unwrap();
    let first_list = workspace_json(
        http.get(list_url(&endpoint, None))
            .bearer_auth(member_token),
        StatusCode::OK,
    )
    .await;
    assert_eq!(first_list["record_authority"], "workspace-postgres");
    let page_ids = |page: &Value| {
        page["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["id"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    let cursor = |page: &Value| page["page"]["next_cursor"].as_str().unwrap().to_owned();
    let mut open_tied = [id(0), id(2)];
    open_tied.sort_unstable();
    assert_eq!(page_ids(&first_list), open_tied);
    let first_browse = workspace_json(
        http.post(format!("{endpoint}/browse"))
            .bearer_auth(member_token)
            .json(&json!({"limit":1,"query":"Ä%_"})),
        StatusCode::OK,
    )
    .await;
    let mut search_tied = [id(0), id(1)];
    search_tied.sort_unstable();
    assert_eq!(page_ids(&first_browse), search_tied[..1]);
    assert_eq!(first_browse["state_totals"], json!({"open":1,"closed":1}));
    let first_rich = workspace_json(
        http.post(format!("{endpoint}/query"))
            .bearer_auth(member_token)
            .json(&json!({"limit":1,"query":"Ä%_"})),
        StatusCode::OK,
    )
    .await;
    assert_eq!(page_ids(&first_rich), [id(0)]); // title outranks body at an equal timestamp
    assert_eq!(first_rich["page"]["sort"], "relevance");
    assert!(
        first_rich["items"][0]["matched_fields"]
            .as_array()
            .unwrap()
            .contains(&json!("title"))
    );

    server.shutdown().unwrap();
    let server = product.serve(&config, false);
    let url = ready(&server, &http).await;
    let endpoint = collection(&url, a);
    let browse = format!("{endpoint}/browse");
    let rich = format!("{endpoint}/query");
    let list_next = workspace_json(
        http.get(list_url(&endpoint, Some(&cursor(&first_list))))
            .bearer_auth(member_token),
        StatusCode::OK,
    )
    .await;
    assert_eq!(page_ids(&list_next), [id(3), id(1)]);
    assert_eq!(list_next["items"][1]["tags"][0]["id"], "active");
    assert_eq!(list_next["items"][1]["tags"].as_array().unwrap().len(), 1);
    assert_eq!(
        list_next["items"][1]["current_closure"]["operation_key"],
        format!("create-closed:{}", id(1))
    );
    assert_eq!(list_next["page"]["next_cursor"], Value::Null);
    let browse_next = workspace_json(
        http.post(&browse)
            .bearer_auth(member_token)
            .json(&json!({"limit":1,"query":"ä%_","cursor":cursor(&first_browse)})),
        StatusCode::OK,
    )
    .await;
    assert_eq!(page_ids(&browse_next), search_tied[1..]);
    assert_eq!(browse_next["page"]["next_cursor"], Value::Null);
    let numbered = workspace_json(
        http.post(&browse)
            .bearer_auth(member_token)
            .json(&json!({"limit":1,"query":"Ä%_","page_number":99})),
        StatusCode::OK,
    )
    .await;
    assert_eq!(page_ids(&numbered), search_tied[1..]);
    assert_eq!(numbered["pagination"]["page_number"], 2);
    assert_eq!(numbered["pagination"]["total_items"], 2);
    let rich_next = workspace_json(
        http.post(&rich)
            .bearer_auth(member_token)
            .json(&json!({"limit":1,"query":"Ä%_","cursor":cursor(&first_rich)})),
        StatusCode::OK,
    )
    .await;
    assert_eq!(page_ids(&rich_next), [id(1)]);
    assert_eq!(rich_next["page"]["next_cursor"], Value::Null);
    let relations = workspace_json(http.post(&rich).bearer_auth(member_token).json(&json!({
        "query":"ω marker","parent":{"kind":"parent","ticket":"T-1"},"states":["closed"],
        "tag_ids_any":["active"],"tag_ids_none":["removed"],"event_kinds":["comment"],"relation_kind":"depends_on"
    })), StatusCode::OK).await;
    assert_eq!(page_ids(&relations), [id(1)]);
    assert_eq!(relations["items"][0]["relation_count"], 1);
    let children = workspace_json(
        http.post(&browse).bearer_auth(member_token).json(&json!({
            "parent":{"kind":"parent","ticket":"T-1"}, "tag_ids":["active"], "states":["closed"]
        })),
        StatusCode::OK,
    )
    .await;
    assert_eq!(page_ids(&children), [id(1)]);
    for route in [&browse, &rich] {
        let archived = workspace_json(
            http.post(route)
                .bearer_auth(member_token)
                .json(&json!({"query":"Archived Ω marker"})),
            StatusCode::OK,
        )
        .await;
        assert_eq!(archived["items"], json!([]));
    }
    // Removing the NUL would match both a title and an initial post. Neither
    // route should sanitize the literal, treat it as empty, or fail the read.
    let nul_query = "Ä\0%_";
    for route in [&browse, &rich] {
        let no_match = workspace_json(
            http.post(route)
                .bearer_auth(member_token)
                .json(&json!({"limit":1,"query":nul_query})),
            StatusCode::OK,
        )
        .await;
        assert_eq!(no_match["items"], json!([]));
        assert_eq!(no_match["page"]["returned"], 0);
        assert_eq!(no_match["page"]["has_more"], false);
        assert_eq!(no_match["page"]["next_cursor"], Value::Null);
    }
    workspace_json(
        http.post(&rich)
            .bearer_auth(member_token)
            .json(&json!({"cursor":cursor(&first_rich),"query":nul_query})),
        StatusCode::NOT_FOUND,
    )
    .await;

    // Evidence is deliberately evaluated after bounded candidate selection. A
    // page with no evidence matches is not necessarily the end of the scan.
    let mut after = None;
    for more in [true, false] {
        let sparse = workspace_json(
            http.post(&rich)
                .bearer_auth(member_token)
                .json(&json!({"limit":1,"evidence":["merge_request"],"cursor":after})),
            StatusCode::OK,
        )
        .await;
        assert!(page_ids(&sparse).is_empty());
        assert_eq!(sparse["page"]["has_more"], more);
        assert_eq!(sparse["page"]["source_truncated"], more);
        after = sparse["page"]["next_cursor"].as_str().map(str::to_owned);
        assert_eq!(after.is_some(), more);
    }

    for (url, body, status) in [
        (
            &browse,
            json!({"cursor":cursor(&first_browse),"query":"other"}),
            StatusCode::BAD_REQUEST,
        ),
        (
            &rich,
            json!({"cursor":cursor(&first_rich),"query":"other"}),
            StatusCode::NOT_FOUND,
        ),
    ] {
        workspace_json(http.post(url).bearer_auth(member_token).json(&body), status).await;
    }
    workspace_json(
        http.get(list_url(&collection(&url, b), Some(&cursor(&first_list))))
            .bearer_auth(owner_token),
        StatusCode::NOT_FOUND,
    )
    .await;
    workspace_json(
        http.post(format!("{}/browse", collection(&url, b)))
            .bearer_auth(member_token)
            .json(&json!({})),
        StatusCode::FORBIDDEN,
    )
    .await;
    // Even an owner authorized for both Workspaces cannot reuse a cursor
    // issued for a different Workspace.
    for (path, original, status) in [
        ("browse", &first_browse, StatusCode::BAD_REQUEST),
        ("query", &first_rich, StatusCode::NOT_FOUND),
    ] {
        workspace_json(
            http.post(format!("{}/{path}", collection(&url, b)))
                .bearer_auth(owner_token)
                .json(&json!({"cursor":cursor(original),"query":"Ä%_"})),
            status,
        )
        .await;
    }
    workspace_json(http.get(&endpoint), StatusCode::UNAUTHORIZED).await;
    workspace_json(
        http.post(&rich)
            .bearer_auth(member_token)
            .header("x-yoi-worker-id", "unverified")
            .json(&json!({})),
        StatusCode::FORBIDDEN,
    )
    .await;

    db.batch_execute(
        "ALTER TABLE yoi_catalog.workspace_members RENAME TO fixture_members_unavailable",
    )
    .await
    .unwrap();
    workspace_json(
        http.post(&browse)
            .bearer_auth(member_token)
            .json(&json!({})),
        StatusCode::SERVICE_UNAVAILABLE,
    )
    .await;
    workspace_json(
        http.post(&rich)
            .bearer_auth(member_token)
            .json(&json!({"query":nul_query})),
        StatusCode::SERVICE_UNAVAILABLE,
    )
    .await;
    db.batch_execute(
        "ALTER TABLE yoi_catalog.fixture_members_unavailable RENAME TO workspace_members",
    )
    .await
    .unwrap();
    // An impossible literal must not turn a failed candidate query into an
    // empty success when authority is available but the Ticket table isn't.
    db.batch_execute("ALTER TABLE yoi_catalog.typed_tickets RENAME TO fixture_tickets_unavailable")
        .await
        .unwrap();
    for query in ["Ä%_", nul_query] {
        workspace_json(
            http.post(&rich)
                .bearer_auth(member_token)
                .json(&json!({"query":query})),
            StatusCode::SERVICE_UNAVAILABLE,
        )
        .await;
    }
    db.batch_execute("ALTER TABLE yoi_catalog.fixture_tickets_unavailable RENAME TO typed_tickets")
        .await
        .unwrap();
    let removed = workspace_json(
        http.delete(format!("{url}/api/w/{a}/members/{member_account}")).bearer_auth(owner_token)
            .json(&json!({"operation_key":"collection-revoke","expected_membership_key":membership_key})),
        StatusCode::OK,
    ).await;
    assert_eq!(removed["present"], false);
    for request in [
        http.get(list_url(&endpoint, Some(&cursor(&first_list)))),
        http.post(&browse)
            .json(&json!({"cursor":cursor(&first_browse),"query":"Ä%_"})),
        http.post(&rich)
            .json(&json!({"cursor":cursor(&first_rich),"query":"Ä%_"})),
        http.post(&rich)
            .json(&json!({"cursor":cursor(&first_rich),"query":nul_query})),
    ] {
        let denied = workspace_json(request.bearer_auth(member_token), StatusCode::FORBIDDEN).await;
        assert!(denied.get("items").is_none());
        assert!(denied.get("state_totals").is_none());
    }
    assert_eq!(
        page_ids(
            &workspace_json(http.get(&endpoint).bearer_auth(owner_token), StatusCode::OK).await
        )
        .len(),
        4
    );
    server.shutdown().unwrap();
    drop(db);
    driver.abort();
    pg.stop();
    product.finish();
}

#[cfg(feature = "postgres-catalog-validation")]
#[path = "postgres_catalog_startup/worker_retention.rs"]
mod worker_retention;

#[cfg(all(feature = "postgres-catalog-validation", feature = "fixture-support"))]
#[path = "postgres_catalog_startup/legacy_retirement_import.rs"]
mod legacy_retirement_import;

#[cfg(all(feature = "postgres-catalog-validation", feature = "fixture-support"))]
#[path = "postgres_catalog_startup/legacy_drive_import.rs"]
mod legacy_drive_import;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_selection_skills_cli_reads_snapshot_without_opening_sqlite_or_migrating() {
    let mut pg = PgFixture::start().await;
    let pg_config = pg.config();
    let (db, connection) = pg_config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    let product = Product::with_selector(CatalogSelector::Product);
    let config = product.config("catalog.toml", &pg_config, CATALOG_ID);
    let path = config.to_str().unwrap();
    let list = |catalog, workspace| {
        product.command(&[
            "skills",
            "list",
            "--postgres-catalog",
            catalog,
            "--workspace",
            workspace,
        ])
    };
    product.refused(list(path, "missing"), "not initialized");
    let first = product.serve(&config, true);
    let http = Client::builder().timeout(WAIT).no_proxy().build().unwrap();
    let url = ready(&first, &http).await;
    let admin = product.hosting_admin(&config, "skills-admin");
    let created = workspace_json(
        http.post(format!("{url}{WORKSPACES}"))
            .bearer_auth(admin["access_token"].as_str().unwrap())
            .json(&json!({"operation_key":"skills-workspace", "display_name":"Skills Workspace"})),
        StatusCode::CREATED,
    )
    .await;
    let workspace = created["workspace"]["workspace_id"].as_str().unwrap();
    let digest: String = db
        .query_one(
            "SELECT content_digest FROM yoi_catalog.workspace_config_trees WHERE workspace_id=$1",
            &[&workspace],
        )
        .await
        .unwrap()
        .get(0);
    first.shutdown().unwrap();
    let wrong = product.config(
        "wrong-catalog.toml",
        &pg_config,
        "835e6fe3-7c67-4074-9b12-fba67d356f77",
    );
    product.refused(
        list(wrong.to_str().unwrap(), workspace),
        "identity mismatch",
    );
    product.refused(list(path, "missing"), "Workspace config is missing");

    // No upgrade is attempted even for a version ordinary serve could upgrade.
    let change_version = async |version: i32| {
        assert_eq!(
            db.execute(
                "UPDATE yoi_catalog.catalog_identity SET schema_version=$1 WHERE singleton",
                &[&version],
            )
            .await
            .unwrap(),
            1
        );
    };
    change_version(CURRENT_CATALOG_VERSION - 1).await;
    product.refused(
        list(path, workspace),
        "unsupported PostgreSQL catalog schema version",
    );
    assert_eq!(catalog_version(&db).await, CURRENT_CATALOG_VERSION - 1);
    change_version(CURRENT_CATALOG_VERSION).await;
    pg.restart().await;
    for args in [vec!["list"], vec!["lint"], vec!["show", "agent-skills"]] {
        let mut full_args = vec!["skills"];
        full_args.extend(args.iter().copied());
        full_args.extend(["--postgres-catalog", path, "--workspace", workspace]);
        let output = product
            .command(&full_args)
            .collect_private_output(WAIT)
            .unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let json: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(json["projection"]["tree_digest"], digest);
        if args[0] == "show" {
            assert_eq!(json["name"], "agent-skills");
            assert!(!json["body"].as_str().unwrap().is_empty());
        } else {
            assert!(
                json["entries"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|entry| entry["name"] == "agent-skills")
            );
        }
    }
    drop(db);
    driver.abort();
    pg.stop();
    let outcome = list(path, workspace).collect_private_output(WAIT).unwrap();
    assert_eq!(outcome.status.code(), Some(1));
    assert!(outcome.stdout.is_empty());
    product.finish();
}
