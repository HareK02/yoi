//! Rehearsal for a sealed pre-Workspace fixture: a single sequential loopback
//! caller, no Runtime or external writers. This is not a product controller.

use std::{collections::BTreeMap, net::SocketAddr, time::Instant};

use rusqlite::{
    Connection, OpenFlags,
    backup::{Backup, StepResult},
};
use tokio_postgres::IsolationLevel;
use yoi_workspace_server::{
    test_support::verify_current_sqlite_source,
    worker_source::{CatalogEndpoint, PostgresCatalog},
};

use super::*;

const TITLE: &str = "Recovery rehearsal Ticket";
const BODY: &str = "Synthetic first post";
const CREATE_WORKSPACE: &str = "recovery-create-workspace";

#[derive(Clone, Copy, Debug)]
enum Scenario {
    BeforeAdmission,
    UnprovenAdmission,
    AuthorizationOnly,
    WorkspaceAndTicket,
}

#[derive(PartialEq, Debug)]
enum Recovery {
    RestoreSqlite,
    ReopenPg,
    Hold,
}

// Equal row values are not admission evidence: a committed request may leave
// no net row delta, or may affect a resource outside our observation.
fn decide(pg_never_started: bool, unchanged: bool, committed: bool) -> Recovery {
    match (pg_never_started, unchanged, committed) {
        (true, true, false) => Recovery::RestoreSqlite,
        (false, false, true) => Recovery::ReopenPg,
        _ => Recovery::Hold,
    }
}

pub(super) struct Legacy {
    pub(super) fixture: ProcessFixture,
    config: PathBuf,
}

impl Legacy {
    pub(super) fn new() -> Self {
        let fixture = ProcessFixture::new("sqlite-recovery").unwrap();
        let config = fixture.root().join("server.toml");
        fs::write(&config, "[browser]\npublic_urls = [\"http://localhost\"]\n").unwrap();
        Self { fixture, config }
    }

    pub(super) fn command(
        &self,
        product: &Product,
        home: &Path,
        args: &[&str],
    ) -> ProductCliProcess {
        self.fixture
            .spawn_private_product(&product.binary, &legacy_argv(product, args), home)
            .unwrap()
    }

    pub(super) async fn serve(&self, product: &Product, home: &Path, http: &Client) -> Listener {
        self.serve_with_marker(product, home, http, "catalog listening on ")
            .await
    }

    pub(super) async fn serve_with_marker(
        &self,
        product: &Product,
        home: &Path,
        http: &Client,
        marker: &str,
    ) -> Listener {
        Listener::ready_with_marker(
            self.command(
                product,
                home,
                &[
                    "serve",
                    "--listen",
                    "127.0.0.1:0",
                    "--config",
                    self.config.to_str().unwrap(),
                ],
            ),
            http,
            marker,
        )
        .await
    }
}

fn legacy_argv<'a>(product: &Product, args: &[&'a str]) -> Vec<&'a str> {
    let mut args = args.to_vec();
    // A separately specified historical binary predates the explicit selector.
    if !product.historical_legacy_cli {
        args.insert(1, "--legacy-sqlite");
    }
    args
}

#[test]
fn legacy_sqlite_argv_follows_the_selected_binary() {
    let current = Product::new().with_legacy_server_override(None);
    let historical = Product::new();
    let path = historical.fixture.root().join("historical-yoi-server");
    fs::write(&path, b"argv-only fixture; not executed").unwrap();
    let historical = historical.with_legacy_server_override(Some(path.clone().into_os_string()));
    assert_eq!(historical.binary, fs::canonicalize(path).unwrap());
    assert_ne!(current.binary, historical.binary);
    for args in [
        ["serve", "--config", "server.toml"],
        ["hosting-admin", "--handle", "fixture-owner"],
    ] {
        assert_eq!(legacy_argv(&historical, &args), args);
        assert_eq!(
            legacy_argv(&current, &args),
            [args[0], "--legacy-sqlite", args[1], args[2]]
        );
    }
    historical.finish();
    current.finish();
}

pub(super) struct Listener {
    child: ProductCliProcess,
    pub(super) url: String,
    address: SocketAddr,
}

impl Listener {
    pub(super) async fn ready(child: ProductCliProcess, http: &Client) -> Self {
        Self::ready_with_marker(child, http, "catalog listening on ").await
    }

    async fn ready_with_marker(child: ProductCliProcess, http: &Client, marker: &str) -> Self {
        let address: SocketAddr = child
            .wait_for_address(marker, WAIT)
            .unwrap()
            .parse()
            .unwrap();
        assert!(address.ip().is_loopback());
        let url = format!("http://{address}");
        // No bearer before reconciliation: even a successful access GET can
        // change the very value we must check before allowing admission.
        let health = http.get(format!("{url}/health")).send().await.unwrap();
        assert_eq!(health.status(), StatusCode::OK);
        health.bytes().await.unwrap();
        Self {
            child,
            url,
            address,
        }
    }

    pub(super) async fn fence(self, crash: bool) {
        if crash {
            self.child.kill_for_test().unwrap();
        } else {
            self.child.shutdown().unwrap();
        }
        assert_closed(self.address).await;
    }
}

async fn assert_closed(address: SocketAddr) {
    let error = tokio::time::timeout(WAIT, tokio::net::TcpStream::connect(address))
        .await
        .expect("checking closed listener timed out")
        .expect_err("listener still accepts");
    assert_eq!(error.kind(), std::io::ErrorKind::ConnectionRefused);
}

pub(super) fn legacy_db(home: &Path) -> PathBuf {
    home.join("yoi/server/server.db")
}

pub(super) fn checked_sqlite(path: &Path) -> Connection {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    conn.execute_batch("BEGIN").unwrap();
    verify_current_sqlite_source(&conn).unwrap();
    conn
}

struct Baseline {
    admin: Value,
    grant_created_at: String,
    archive: PathBuf,
    legacy_address: SocketAddr,
    outage_start: Instant,
}

impl Baseline {
    fn token(&self) -> &str {
        self.admin["access_token"].as_str().unwrap()
    }
    fn account(&self) -> &str {
        self.admin["user"]["account_id"].as_str().unwrap()
    }
    fn user(&self) -> &str {
        self.admin["user"]["user_id"].as_str().unwrap()
    }
}

async fn stop_and_archive(product: &Product, legacy: &Legacy, http: &Client) -> Baseline {
    let home = legacy.fixture.root().join("source-data");
    let source = legacy_db(&home);
    let output = legacy
        .command(
            product,
            &home,
            &[
                "hosting-admin",
                "--database",
                source.to_str().unwrap(),
                "--handle",
                "synthetic-admin",
                "--create-user",
            ],
        )
        .collect_private_output(WAIT)
        .unwrap();
    assert!(output.status.success(), "synthetic admin setup failed");
    let admin: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(admin["hosting_admin"], true);
    let old = legacy.serve(product, &home, http).await;
    let legacy_address = old.address;
    // Only this caller has the credential, and no request is in flight.
    let outage_start = Instant::now();
    old.fence(false).await;
    stamp("old fenced/drained", outage_start);

    let start = Instant::now();
    let archive = legacy.fixture.root().join("archive.db");
    {
        let source = checked_sqlite(&source);
        let mut target = Connection::open(&archive).unwrap();
        assert!(matches!(
            Backup::new(&source, &mut target).unwrap().step(-1).unwrap(),
            StepResult::Done
        ));
        let mode: String = target
            .query_row("PRAGMA journal_mode=DELETE", [], |row| row.get(0))
            .unwrap();
        assert_eq!(mode, "delete");
    }
    let grant_created_at = checked_sqlite(&archive)
        .query_row("SELECT created_at FROM hosting_administrators", [], |r| {
            r.get(0)
        })
        .unwrap();
    let parked = legacy.fixture.root().join("parked-data");
    assert!(!parked.exists());
    // The stopped owner directory (DB, sidecars and Feature ownership)
    // is the rollback image; the standalone archive is for import only.
    fs::rename(&home, &parked).unwrap();
    stamp("SQLite archive, preflight and parking", start);
    Baseline {
        admin,
        grant_created_at,
        archive,
        legacy_address,
        outage_start,
    }
}

async fn import_archive(baseline: &Baseline, pg: &Config) {
    let [Host::Unix(socket_dir)] = pg.get_hosts() else {
        panic!("expected fixture socket")
    };
    PostgresCatalog::import_synthetic_sqlite_admin(
        &baseline.archive,
        CatalogEndpoint {
            socket_dir,
            port: pg.get_ports()[0],
            database: pg.get_dbname().unwrap(),
            user: pg.get_user().unwrap(),
            catalog_id: CATALOG_ID.parse().unwrap(),
        },
    )
    .await
    .unwrap();
}

#[derive(PartialEq)]
struct Snapshot {
    last_used: Option<String>,
    tables: BTreeMap<String, Vec<String>>,
    outbox_sequence: (i64, bool),
}

async fn observe(pg: &Config, baseline: &Baseline) -> Snapshot {
    // Fresh read-only transaction; no use of the import or product connection.
    let (mut db, connection) = pg.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    let tx = db
        .build_transaction()
        .isolation_level(IsolationLevel::RepeatableRead)
        .read_only(true)
        .start()
        .await
        .unwrap();
    tx.batch_execute("SET LOCAL statement_timeout = '3s'")
        .await
        .unwrap();
    let version: i32 = tx
        .query_one(
            "SELECT schema_version FROM yoi_catalog.catalog_identity",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(version, CURRENT_CATALOG_VERSION);
    let hash = token_hash(baseline.token());
    let admin = tx
        .query_one(
            "SELECT a.account_id, u.user_id, h.created_at, t.expires_at, t.last_used_at
        FROM yoi_catalog.accounts a JOIN yoi_catalog.users u USING(account_id)
        JOIN yoi_catalog.hosting_administrators h USING(user_id)
        JOIN yoi_catalog.api_tokens t USING(user_id) WHERE t.token_hash=$1",
            &[&hash],
        )
        .await
        .unwrap();
    assert_eq!(admin.get::<_, &str>(0), baseline.account());
    assert_eq!(admin.get::<_, &str>(1), baseline.user());
    assert_eq!(admin.get::<_, &str>(2), baseline.grant_created_at);
    assert_eq!(
        admin.get::<_, &str>(3),
        baseline.admin["expires_at"].as_str().unwrap()
    );
    let last_used = admin.get(4);
    let mut tables: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for row in tx.query("SELECT tablename, quote_ident(tablename) FROM pg_tables WHERE schemaname='yoi_catalog'", &[]).await.unwrap() {
        let table: String = row.get(0);
        let quoted: &str = row.get(1);
        // The sole imported token's last_used is compared separately.
        let expr = if table == "api_tokens" { "(to_jsonb(r) - 'last_used_at')" } else { "to_jsonb(r)" };
        let query = format!("SELECT ({expr}::text) COLLATE \"C\" AS v FROM yoi_catalog.{quoted} r ORDER BY v");
        tables.insert(table, tx.query(query.as_str(), &[]).await.unwrap().iter().map(|row| row.get(0)).collect());
    }
    assert_eq!(tables["api_tokens"].len(), 1);
    let seq = tx
        .query_one(
            "SELECT last_value,is_called FROM yoi_catalog.typed_ticket_service_outbox_sequence_seq",
            &[],
        )
        .await
        .unwrap();
    let outbox_sequence = (seq.get(0), seq.get(1));
    tx.commit().await.unwrap();
    drop(db);
    driver.await.unwrap().unwrap();
    Snapshot {
        last_used,
        tables,
        outbox_sequence,
    }
}

async fn allow_admin(http: &Client, listener: &Listener, baseline: &Baseline) {
    let request = http
        .get(format!("{}{ACCESS}", listener.url))
        .bearer_auth(baseline.token());
    assert_eq!(
        workspace_json(request, StatusCode::OK).await["is_admin"],
        true
    );
}

struct Created {
    workspace: Value,
    ticket_id: String,
}

impl Created {
    fn workspace_id(&self) -> &str {
        self.workspace["workspace_id"].as_str().unwrap()
    }
}

async fn create(http: &Client, pg: &Listener, baseline: &Baseline) -> Created {
    let ws = workspace_json(http.post(format!("{}{WORKSPACES}", pg.url)).bearer_auth(baseline.token()).json(&json!({
        "operation_key": CREATE_WORKSPACE, "display_name":"Recovery rehearsal Workspace",
        "repository":{"repository_key":"recovery", "uri":"https://example.invalid/recovery.git"}
    })), StatusCode::CREATED).await;
    assert_eq!(ws["workspace"]["owner_account_id"], baseline.account());
    let workspace = ws["workspace"].clone();
    let id = workspace["workspace_id"].as_str().unwrap();
    let ticket = workspace_json(
        http.post(format!("{}/api/w/{id}/tickets", pg.url))
            .bearer_auth(baseline.token())
            .json(&json!({
                "title":TITLE,"body":BODY,"kind":"task","priority":"P2","labels":[],"risk_flags":[],
                "targets":[{"repository_key":"recovery", "access":"read_write"}]
            })),
        StatusCode::OK,
    )
    .await;
    assert_eq!(ticket["resource_key"], "T-1");
    Created {
        workspace,
        ticket_id: ticket["id"].as_str().unwrap().into(),
    }
}

fn assert_created(snapshot: &Snapshot, baseline: &Baseline, created: &Created) -> String {
    let only = |table: &str| {
        let [row] = snapshot.tables[table].as_slice() else {
            panic!("expected exactly one row in {table}")
        };
        serde_json::from_str::<Value>(row).unwrap()
    };
    let ws = only("workspaces");
    assert_eq!(ws["workspace_id"], created.workspace_id());
    assert_eq!(ws["owner_account_id"], baseline.account());
    assert_eq!(ws["display_name"], created.workspace["display_name"]);
    let operation = only("workspace_create_operations");
    assert_eq!(operation["workspace_id"], created.workspace_id());
    assert_eq!(operation["operation_key"], CREATE_WORKSPACE);
    let ticket = only("typed_tickets");
    assert_eq!(ticket["workspace_id"], created.workspace_id());
    assert_eq!(ticket["ticket_id"], created.ticket_id);
    assert_eq!(ticket["title"], TITLE);
    let event = only("typed_ticket_events");
    assert_eq!(event["ticket_id"], created.ticket_id);
    assert_eq!(event["event_index"], -1);
    assert_eq!(event["body"], BODY);
    let outbox = only("typed_ticket_service_outbox");
    assert_eq!(outbox["workspace_id"], created.workspace_id());
    assert_eq!(outbox["ticket_id"], created.ticket_id);
    assert_eq!(outbox["domain_event_ref"], event["event_ref"]);
    assert_eq!(only("workspace_resource_keys")["resource_key"], "T-1");
    let counters = snapshot.tables["workspace_resource_key_counters"]
        .iter()
        .map(|row| serde_json::from_str::<Value>(row).unwrap())
        .filter(|row| {
            row["workspace_id"] == created.workspace_id() && row["resource_kind"] == "ticket"
        })
        .collect::<Vec<_>>();
    assert_eq!(counters.len(), 1);
    assert_eq!(counters[0]["next_sequence"], 2);
    outbox["content_digest"].as_str().unwrap().into()
}

fn stamp(stage: &str, start: Instant) {
    eprintln!("rehearsal {stage}: {} ms", start.elapsed().as_millis());
}

async fn run(scenario: Scenario) {
    eprintln!("rehearsal scenario: {scenario:?}");
    let product = Product::new();
    let legacy = Legacy::new();
    let http = Client::builder()
        .timeout(WAIT)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let start = Instant::now();
    let mut cluster = PgFixture::start().await;
    stamp("private PG provision", start);
    let db = cluster.config();
    let config = product.config("recovery.toml", &db, CATALOG_ID);
    let baseline = stop_and_archive(&product, &legacy, &http).await;

    let start = Instant::now();
    import_archive(&baseline, &db).await;
    let imported = observe(&db, &baseline).await;
    assert!(imported.last_used.is_none());
    assert!(imported.tables["workspaces"].is_empty());
    assert!(imported.tables["typed_tickets"].is_empty());
    stamp("import and separate committed read", start);
    assert_closed(baseline.legacy_address).await;
    match scenario {
        Scenario::BeforeAdmission => {
            let start = Instant::now();
            // No PG Server was spawned. Since import the private cluster has
            // had only the read-only observation client.
            let unchanged = imported == observe(&db, &baseline).await;
            assert_eq!(decide(true, unchanged, false), Recovery::RestoreSqlite);
            assert_eq!(decide(true, false, false), Recovery::Hold);
            cluster.stop();
            let home = legacy.fixture.root().join("source-data");
            assert!(!home.exists());
            // Move the same parked directory back to its configured path. A
            // loose copy cannot satisfy the existing Host storage binding.
            fs::rename(legacy.fixture.root().join("parked-data"), &home).unwrap();
            let restored = legacy_db(&home);
            drop(checked_sqlite(&restored));
            stamp(
                "PG stopped / SQLite restore and offline verification",
                start,
            );
            let old = legacy.serve(&product, &home, &http).await;
            let last: Option<String> = checked_sqlite(&restored)
                .query_row(
                    "SELECT last_used_at FROM api_tokens WHERE token_hash=?1",
                    [token_hash(baseline.token())],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(last.is_none());
            allow_admin(&http, &old, &baseline).await;
            stamp(
                "old fence to first restored authorized response",
                baseline.outage_start,
            );
            old.fence(false).await;
        }
        Scenario::UnprovenAdmission => {
            let start = Instant::now();
            let pg = Listener::ready(product.serve(&config, false), &http).await;
            // Withhold a no-admission proof, not an actual lost-response fault.
            pg.fence(false).await;
            let unchanged = imported == observe(&db, &baseline).await;
            assert!(unchanged);
            assert_eq!(decide(false, unchanged, false), Recovery::Hold);
            assert_closed(baseline.legacy_address).await;
            assert!(!legacy.fixture.root().join("source-data").exists());
            stamp(
                "old fence to HOLD (neither reopened)",
                baseline.outage_start,
            );
            stamp("unproven PG launch, fence and observation", start);
        }
        Scenario::AuthorizationOnly | Scenario::WorkspaceAndTicket => {
            let pg = Listener::ready(product.serve(&config, false), &http).await;
            assert!(observe(&db, &baseline).await == imported);
            let denied = http
                .get(format!("{}{ACCESS}", pg.url))
                .bearer_auth("not-issued-to-this-fixture")
                .send()
                .await
                .unwrap();
            assert_eq!(denied.status(), StatusCode::FORBIDDEN);
            denied.bytes().await.unwrap();
            assert!(observe(&db, &baseline).await == imported);
            allow_admin(&http, &pg, &baseline).await;
            stamp(
                "old fence to first PG authorized response",
                baseline.outage_start,
            );
            let authorized = observe(&db, &baseline).await;
            assert!(authorized.last_used.is_some());
            assert!(authorized.tables == imported.tables);
            assert_eq!(authorized.outbox_sequence, imported.outbox_sequence);
            let created = if matches!(scenario, Scenario::WorkspaceAndTicket) {
                let start = Instant::now();
                let created = create(&http, &pg, &baseline).await;
                stamp("Workspace and Ticket confirmed creation", start);
                Some(created)
            } else {
                None
            };
            let committed = if created.is_some() {
                observe(&db, &baseline).await
            } else {
                authorized
            };
            let digest = created
                .as_ref()
                .map(|created| assert_created(&committed, &baseline, created));

            // The only caller is fenced (all admitted responses completed).
            // Inject loss of the owned Server, not of PostgreSQL or its disk.
            let recovery_start = Instant::now();
            pg.fence(true).await;
            assert_closed(baseline.legacy_address).await;
            stamp("PG product crash and listener fenced", recovery_start);
            let start = Instant::now();
            let offline = observe(&db, &baseline).await;
            assert!(offline == committed, "committed values differ while fenced");
            assert_eq!(decide(false, offline == imported, true), Recovery::ReopenPg);
            assert_eq!(decide(false, offline == imported, false), Recovery::Hold);
            stamp("fenced separate committed read", start);

            let start = Instant::now();
            let restarted = Listener::ready(product.serve(&config, false), &http).await;
            assert!(
                observe(&db, &baseline).await == committed,
                "startup changed values before the first authorized request"
            );
            stamp("PG restart / health and pre-admission separate read", start);
            assert!(!legacy.fixture.root().join("source-data").exists());
            allow_admin(&http, &restarted, &baseline).await;
            stamp(
                "PG crash to first recovered authorized response",
                recovery_start,
            );
            if let (Some(created), Some(digest)) = (&created, digest) {
                assert_workspace_catalog(
                    &http,
                    &restarted.url,
                    baseline.token(),
                    &[&created.workspace],
                )
                .await;
                let path = format!(
                    "{}/api/w/{}/tickets/T-1",
                    restarted.url,
                    created.workspace_id()
                );
                let ticket =
                    workspace_json(http.get(path).bearer_auth(baseline.token()), StatusCode::OK)
                        .await;
                assert_eq!(ticket["id"], created.ticket_id);
                assert_eq!(ticket["record_source"], "postgres_yoi_ticket");
                assert_eq!(ticket["content_digest"], digest);
                assert_eq!(ticket["initial_post"]["body"], BODY);
                stamp(
                    "PG crash to recovered Workspace and Ticket HTTP reads",
                    recovery_start,
                );
            }
            restarted.fence(false).await;
        }
    }
    cluster.stop();
    legacy.fixture.cleanup().unwrap();
    product.finish();
}

async fn bounded(scenario: Scenario) {
    // The outer suite deadline also covers a stall in synchronous fixture code.
    tokio::time::timeout(Duration::from_secs(90), run(scenario))
        .await
        .expect("rehearsal deadline exceeded");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recovery_before_pg_admission_restores_parked_sqlite() {
    bounded(Scenario::BeforeAdmission).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recovery_without_admission_evidence_holds_even_with_equal_rows() {
    bounded(Scenario::UnprovenAdmission).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recovery_after_authorization_preserves_pg_last_used() {
    bounded(Scenario::AuthorizationOnly).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recovery_after_creation_preserves_pg_workspace_and_ticket() {
    bounded(Scenario::WorkspaceAndTicket).await;
}
