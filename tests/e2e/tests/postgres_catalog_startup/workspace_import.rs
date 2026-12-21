//! A real legacy product adds Worker retention data outside the import slice.
//! Only the sequential loopback caller and the owned Server can write the source.

use std::time::Instant;

use rusqlite::backup::{Backup, StepResult};
use yoi_workspace_server::{
    ControlPlaneStore, SqliteWorkspaceStore,
    auth::{mint_secret, new_id},
    store::{AccountRecord, ApiTokenRecord, UserRecord},
    worker_source::{CatalogEndpoint, PostgresCatalog},
};

use super::{
    CATALOG_ID, Client, Config, Duration, Host, NoTls, Path, PathBuf, PgFixture, Product,
    RequestBuilder, StatusCode, Value, WAIT, WORKSPACES, json,
    recovery::{Legacy, Listener, checked_sqlite, legacy_db},
    token_hash, workspace_json,
};

pub(super) const MEMBER: &str = "workspace-import-member";
const OUTSIDER: &str = "workspace-import-outsider";
pub(super) const GRANT: &str = "workspace-import-grant";
const SEARCH: &str = "Synthetic imported searchable anchor";
const OPEN_BODY: &str = "Existing SQLite initial post";
const CLOSED_BODY: &str = "Existing SQLite closed Ticket post";

fn stamp(stage: &str, start: Instant) {
    eprintln!(
        "Workspace import {stage}: {} ms",
        start.elapsed().as_millis()
    );
}

fn workspace_intent() -> Value {
    json!({
        "operation_key":"workspace-import-create",
        "display_name":"Synthetic imported Workspace",
        "repository":{"repository_key":"fixture","uri":"https://example.invalid/import.git"}
    })
}

pub(super) fn membership_intent() -> Value {
    json!({"operation_key":GRANT,"expected_membership_change_key":null,"account_handle":MEMBER})
}

pub(super) struct OrdinaryUser {
    pub(super) account: String,
    pub(super) token: String,
}

// Same public store setup as the Worker restore E2E, only while the product is
// stopped. Do not use hosting-admin for these two ordinary Workspace actors.
fn ordinary_user(store: &SqliteWorkspaceStore, handle: &str) -> OrdinaryUser {
    let now = chrono::Utc::now().to_rfc3339();
    let account = new_id("acct-user");
    let user = new_id("user");
    let token = mint_secret("yoi_api");
    store
        .upsert_account(&AccountRecord {
            account_id: account.clone(),
            kind: "user".into(),
            handle: handle.into(),
            display_name: handle.into(),
            created_at: now.clone(),
            updated_at: now.clone(),
        })
        .unwrap();
    store
        .upsert_user(&UserRecord {
            user_id: user.clone(),
            account_id: account.clone(),
            handle: handle.into(),
            display_name: handle.into(),
            created_at: now.clone(),
            updated_at: now.clone(),
        })
        .unwrap();
    store
        .create_api_token(&ApiTokenRecord {
            token_id: new_id("api-token"),
            token_hash: token_hash(&token),
            user_id: user,
            label: "workspace-import-e2e".into(),
            created_at: now,
            expires_at: None,
            revoked_at: None,
            last_used_at: None,
        })
        .unwrap();
    OrdinaryUser { account, token }
}

fn bootstrap_owner(product: &Product, legacy: &Legacy, home: &Path) -> Value {
    let output = legacy
        .command(
            product,
            home,
            &[
                "hosting-admin",
                "--database",
                legacy_db(home).to_str().unwrap(),
                "--handle",
                "workspace-import-owner",
                "--create-user",
            ],
        )
        .collect_private_output(WAIT)
        .unwrap();
    assert!(output.status.success(), "SQLite hosting-admin setup failed");
    let owner: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(owner["hosting_admin"], true);
    owner
}

async fn create_ticket(
    http: &Client,
    collection: &str,
    token: &str,
    title: &str,
    body: &str,
    state: &str,
) -> Value {
    workspace_json(
        http.post(collection).bearer_auth(token).json(&json!({
            "title":title,"body":body,"kind":"task","priority":"P2","workflow_state":state,
            "labels":[],"risk_flags":[],
            "targets":[{"repository_key":"fixture","ref_selector":"main","access":"read_write"}]
        })),
        StatusCode::OK,
    )
    .await
}

async fn denied(request: RequestBuilder, expected: StatusCode) {
    let response = request.send().await.unwrap();
    assert_eq!(response.status(), expected);
    let body = response.text().await.unwrap();
    assert!(!body.contains(SEARCH) && !body.contains(OPEN_BODY));
    if let Ok(body) = serde_json::from_str::<Value>(&body) {
        for field in ["items", "initial_post", "content_digest"] {
            assert!(body.get(field).is_none(), "denial disclosed {field}");
        }
    }
}

pub(super) fn ticket_collection(url: &str, workspace_id: &str) -> String {
    format!("{url}/api/w/{workspace_id}/tickets")
}

async fn stop_and_archive(product: &Product, legacy: &Legacy, http: &Client) -> PathBuf {
    let start = Instant::now();
    let home = legacy.fixture.root().join("source-data");
    let source = legacy_db(&home);
    let owner = bootstrap_owner(product, legacy, &home);
    let token = owner["access_token"].as_str().unwrap();
    let (member, outsider) = {
        let store = SqliteWorkspaceStore::open(&source).unwrap();
        (
            ordinary_user(&store, MEMBER),
            ordinary_user(&store, OUTSIDER),
        )
    };
    let old = legacy.serve(product, &home, http).await;
    let created = workspace_json(
        http.post(format!("{}{WORKSPACES}", old.url))
            .bearer_auth(token)
            .json(&workspace_intent()),
        StatusCode::CREATED,
    )
    .await;
    let workspace = created["workspace"].clone();
    assert_eq!(workspace["owner_account_id"], owner["user"]["account_id"]);
    let id = workspace["workspace_id"].as_str().unwrap();
    let membership = workspace_json(
        http.post(format!("{}/api/w/{id}/members", old.url))
            .bearer_auth(token)
            .json(&membership_intent()),
        StatusCode::OK,
    )
    .await;
    assert_eq!(membership["account_id"], member.account);
    assert_eq!(membership["membership_key"], GRANT);
    assert_eq!(membership["replayed"], false);
    assert_eq!(membership["present"], true);

    let collection = ticket_collection(&old.url, id);
    let first = create_ticket(http, &collection, &member.token, SEARCH, OPEN_BODY, "open").await;
    let second = create_ticket(
        http,
        &collection,
        token,
        "Closed fixture",
        CLOSED_BODY,
        "closed",
    )
    .await;
    assert_eq!(first["resource_key"], "T-1");
    assert_eq!(second["resource_key"], "T-2");
    let open = workspace_json(
        http.get(format!("{collection}/T-1"))
            .bearer_auth(&member.token),
        StatusCode::OK,
    )
    .await;
    let closed = workspace_json(
        http.get(format!("{collection}/T-2")).bearer_auth(token),
        StatusCode::OK,
    )
    .await;
    assert_eq!(open["id"], first["id"]);
    assert_eq!(open["initial_post"]["body"], OPEN_BODY);
    assert_eq!(closed["id"], second["id"]);
    assert_eq!(closed["initial_post"]["body"], CLOSED_BODY);
    assert_eq!(
        closed["current_closure"]["operation_key"],
        format!("create-closed:{}", second["id"].as_str().unwrap())
    );
    assert_search(http, &collection, &member.token, "T-1", &open).await;
    assert_denied_reads(http, &collection, "T-1", &outsider.token).await;
    stamp("SQLite product setup and baseline reads", start);

    let outage_started = Instant::now();
    old.fence(false).await;
    stamp(
        "SQLite listener stopped and owned writers drained",
        outage_started,
    );

    let start = Instant::now();
    let archive = legacy.fixture.root().join("workspace-archive.db");
    assert!(!archive.exists());
    {
        let source = checked_sqlite(&source);
        let mut target = rusqlite::Connection::open(&archive).unwrap();
        assert!(matches!(
            Backup::new(&source, &mut target).unwrap().step(-1).unwrap(),
            StepResult::Done
        ));
        let mode: String = target
            .query_row("PRAGMA journal_mode=DELETE", [], |row| row.get(0))
            .unwrap();
        assert_eq!(mode, "delete");
    }
    // This is a genuine legacy product side effect, not an artificially
    // binding-free source. The distinct blocked domain is Worker retention.
    stamp("legacy Backup and archive preflight", start);
    let embedded: i64 = checked_sqlite(&archive)
        .query_row(
            "SELECT count(*) FROM workspace_runtime_bindings
         WHERE workspace_id=?1 AND runtime_id=?2 AND base_url='in-process://embedded'
           AND authentication_mode='legacy_server_issuer' AND revoked_at IS NULL",
            [id, yoi_workspace_server::hosts::EMBEDDED_RUNTIME_ID],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(embedded, 1);
    let (current, snapshots): (i64, i64) = checked_sqlite(&archive).query_row(
        "SELECT (SELECT count(*) FROM workspace_worker_retention_policies WHERE workspace_id=?1),
                (SELECT count(*) FROM workspace_worker_retention_policy_snapshots WHERE workspace_id=?1)",
        [id], |row| Ok((row.get(0)?, row.get(1)?)),
    ).unwrap();
    assert_eq!(current, 1);
    assert!(snapshots >= 1);
    archive
}

pub(super) fn endpoint(pg: &Config) -> CatalogEndpoint<'_> {
    let [Host::Unix(socket_dir)] = pg.get_hosts() else {
        panic!("expected fixture socket");
    };
    CatalogEndpoint {
        socket_dir,
        port: pg.get_ports()[0],
        database: pg.get_dbname().unwrap(),
        user: pg.get_user().unwrap(),
        catalog_id: CATALOG_ID.parse().unwrap(),
    }
}

async fn assert_search(http: &Client, collection: &str, token: &str, key: &str, open: &Value) {
    let page = workspace_json(
        http.post(format!("{collection}/query"))
            .bearer_auth(token)
            .json(&json!({"query":SEARCH})),
        StatusCode::OK,
    )
    .await;
    let [item] = page["items"].as_array().unwrap().as_slice() else {
        panic!("search should return exactly the imported open Ticket");
    };
    assert_eq!(item["id"], open["id"]);
    assert_eq!(item["resource_key"], key);
}

async fn assert_denied_reads(http: &Client, collection: &str, key: &str, outsider: &str) {
    let get = http.get(format!("{collection}/{key}"));
    let search = http
        .post(format!("{collection}/query"))
        .json(&json!({"query":SEARCH}));
    for request in [get, search] {
        denied(request.try_clone().unwrap(), StatusCode::UNAUTHORIZED).await;
        denied(request.bearer_auth(outsider), StatusCode::FORBIDDEN).await;
    }
}

async fn rehearse() {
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
    let pg = cluster.config();
    stamp("private PG provision", start);
    let archive = stop_and_archive(&product, &legacy, &http).await;

    let start = Instant::now();
    let error = PostgresCatalog::import_synthetic_sqlite_workspace(&archive, endpoint(&pg))
        .await
        .expect_err("legacy Worker retention policy must not be dropped");
    assert!(
        error
            .to_string()
            .contains("unsupported nonempty SQLite table: workspace_worker_retention_policies")
    );
    let (observer, connection) = pg.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    assert!(
        observer
            .query_one("SELECT to_regnamespace('yoi_catalog') IS NULL", &[])
            .await
            .unwrap()
            .get::<_, bool>(0)
    );
    drop(observer);
    driver.await.unwrap().unwrap();
    stamp(
        "unsupported retention rejected and empty PG verified",
        start,
    );
    cluster.stop();
    product.finish();
    legacy.fixture.cleanup().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn product_sqlite_retention_policy_stops_import_before_pg_publication() {
    tokio::time::timeout(Duration::from_secs(90), rehearse())
        .await
        .expect("synthetic Workspace rejection rehearsal deadline exceeded");
}

// An independent positive control for the representable slice, never an
// archive made by removing data from the real-product rejection case.
pub(super) const CONTROL_WS: &str = "11223344-1234-4123-8123-001122334455";
pub(super) const CONTROL_TICKET: &str = "000000000000A";

fn construct_control(source: &Path, owner: &Value) -> (OrdinaryUser, OrdinaryUser) {
    let (member, outsider) = {
        let store = SqliteWorkspaceStore::open(source).unwrap();
        (
            ordinary_user(&store, MEMBER),
            ordinary_user(&store, OUTSIDER),
        )
    };
    let db = rusqlite::Connection::open(source).unwrap();
    use rusqlite::{config::DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER, params};
    let at = "2025-01-02T03:04:05Z";
    db.execute_batch("PRAGMA foreign_keys=ON; BEGIN").unwrap();
    // Only this synthetic INSERT omits the Worker retention trigger. Its real
    // product facts must not be discarded, as verified by the other case.
    db.set_db_config(SQLITE_DBCONFIG_ENABLE_TRIGGER, false)
        .unwrap();
    db.execute(
        "INSERT INTO workspaces VALUES (?1,'Supported slice control','active',?2,?2,?3)",
        params![
            CONTROL_WS,
            at,
            owner["user"]["account_id"].as_str().unwrap()
        ],
    )
    .unwrap();
    db.set_db_config(SQLITE_DBCONFIG_ENABLE_TRIGGER, true)
        .unwrap();
    db.execute("INSERT INTO workspace_runtime_bindings VALUES (?1,?2,'Embedded Runtime','in-process://embedded','synthetic-public','synthetic-fingerprint','legacy-generation','legacy_server_issuer',?3,?3,NULL)",
        params![CONTROL_WS, yoi_workspace_server::hosts::EMBEDDED_RUNTIME_ID, at]).unwrap();
    db.execute("INSERT INTO typed_tickets (workspace_id,ticket_id,slug,title,status,kind,priority,created_at,updated_at,workflow_state,workflow_state_explicit)
        VALUES (?1,?2,'supported-slice',?3,'open','task','P2',?4,?4,'open',1)", params![CONTROL_WS,CONTROL_TICKET,SEARCH,at]).unwrap();
    let event = format!("{CONTROL_TICKET}:-1");
    db.execute("INSERT INTO typed_ticket_events (workspace_id,ticket_id,event_index,event_ref,kind,author,at,body)
        VALUES (?1,?2,-1,?3,'comment','Synthetic author',?4,?5)", params![CONTROL_WS,CONTROL_TICKET,event,at,OPEN_BODY]).unwrap();
    db.execute(
        "INSERT INTO workspace_resource_keys VALUES (?1,'ticket',?2,2,'T-2',?3)",
        params![CONTROL_WS, CONTROL_TICKET, at],
    )
    .unwrap();
    db.execute(
        "INSERT INTO workspace_resource_key_counters VALUES (?1,'ticket',5)",
        [CONTROL_WS],
    )
    .unwrap();
    db.execute("INSERT INTO typed_ticket_service_outbox VALUES (4,'00000000000000000000000000000001',?1,?2,'changed',?3,?4,?5,'fixture-correlation','fixture-cause')", params![CONTROL_WS,CONTROL_TICKET,at,event,"1".repeat(64)]).unwrap();
    db.execute_batch(
        "UPDATE sqlite_sequence SET seq=10 WHERE name='typed_ticket_service_outbox'; COMMIT",
    )
    .unwrap();
    db.execute(
        "INSERT INTO worker_mutation_source_proof_jtis VALUES (?1,?2,'fixture-consumed',9999999999,?3)",
        params![CONTROL_WS, yoi_workspace_server::hosts::EMBEDDED_RUNTIME_ID, at],
    ).unwrap();
    drop(db);
    let receipt = SqliteWorkspaceStore::open(source)
        .unwrap()
        .workspace_members_add(
            CONTROL_WS,
            owner["user"]["account_id"].as_str().unwrap(),
            &serde_json::from_value(membership_intent()).unwrap(),
        )
        .unwrap();
    assert_eq!(receipt.account_id, member.account);
    assert_eq!(receipt.membership_key.as_deref(), Some(GRANT));
    assert!(!receipt.replayed);
    (member, outsider)
}

pub(super) async fn check_scoped_reads(
    http: &Client,
    url: &str,
    owner: &str,
    member: &OrdinaryUser,
    outsider: &OrdinaryUser,
) {
    let collection = ticket_collection(url, CONTROL_WS);
    for token in [owner, &member.token] {
        let detail = workspace_json(
            http.get(format!("{collection}/T-2")).bearer_auth(token),
            StatusCode::OK,
        )
        .await;
        assert_eq!(detail["id"], CONTROL_TICKET);
        assert_eq!(detail["initial_post"]["body"], OPEN_BODY);
        assert_search(http, &collection, token, "T-2", &detail).await;
    }
    assert_denied_reads(http, &collection, "T-2", &outsider.token).await;
}

pub(super) fn control_archive(
    product: &Product,
    legacy: &Legacy,
) -> (PathBuf, Value, OrdinaryUser, OrdinaryUser) {
    let home = legacy.fixture.root().join("control-data");
    let owner = bootstrap_owner(product, legacy, &home);
    let source = legacy_db(&home);
    let (member, outsider) = construct_control(&source, &owner);
    let archive = legacy.fixture.root().join("control-archive.db");
    {
        let source = checked_sqlite(&source);
        let mut target = rusqlite::Connection::open(&archive).unwrap();
        assert!(matches!(
            Backup::new(&source, &mut target).unwrap().step(-1).unwrap(),
            StepResult::Done
        ));
        assert_eq!(
            target
                .query_row("PRAGMA journal_mode=DELETE", [], |r| r.get::<_, String>(0))
                .unwrap(),
            "delete"
        );
    }
    (archive, owner, member, outsider)
}

async fn supported_slice() {
    let product = Product::new();
    let legacy = Legacy::new();
    let http = Client::builder()
        .timeout(WAIT)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let mut cluster = PgFixture::start().await;
    let pg = cluster.config();
    let (archive, owner, member, outsider) = control_archive(&product, &legacy);
    let token = owner["access_token"].as_str().unwrap();
    let start = Instant::now();
    PostgresCatalog::import_synthetic_sqlite_workspace(&archive, endpoint(&pg))
        .await
        .unwrap();
    stamp("supported slice SQL import", start);
    let start = Instant::now();
    PostgresCatalog::verify_synthetic_sqlite_workspace(&archive, endpoint(&pg))
        .await
        .unwrap();
    stamp("supported slice independent SQL verification", start);
    let config = product.config("supported-slice.toml", &pg, CATALOG_ID);
    let start = Instant::now();
    let first = Listener::ready(product.serve(&config, false), &http).await;
    check_scoped_reads(&http, &first.url, token, &member, &outsider).await;
    stamp("supported slice startup and scoped reads", start);
    let start = Instant::now();
    first.fence(false).await;
    let restarted = Listener::ready(product.serve(&config, false), &http).await;
    check_scoped_reads(&http, &restarted.url, token, &member, &outsider).await;
    stamp("supported slice restart and scoped reads", start);
    let created = workspace_json(http.post(ticket_collection(&restarted.url, CONTROL_WS)).bearer_auth(&member.token)
        .json(&json!({"title":"Next supported-slice Ticket","body":"After restart","kind":"task","priority":"P2","workflow_state":"open","labels":[],"risk_flags":[],"targets":[]})), StatusCode::OK).await;
    assert_eq!(created["resource_key"], "T-5");
    let (observer, connection) = pg.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    let row = observer.query_one("SELECT (SELECT sequence FROM yoi_catalog.typed_ticket_service_outbox WHERE ticket_id=$1),
        (SELECT next_sequence FROM yoi_catalog.workspace_resource_key_counters WHERE workspace_id=$2 AND resource_kind='ticket'),
        (SELECT authentication_mode FROM yoi_catalog.workspace_runtime_bindings WHERE workspace_id=$2 AND binding_id='legacy-generation')",
        &[&created["id"].as_str().unwrap(), &CONTROL_WS]).await.unwrap();
    assert_eq!(
        (
            row.get::<_, i64>(0),
            row.get::<_, i64>(1),
            row.get::<_, &str>(2)
        ),
        (11, 6, "legacy_server_issuer")
    );
    drop(observer);
    driver.await.unwrap().unwrap();
    restarted.fence(false).await;
    cluster.stop();
    product.finish();
    legacy.fixture.cleanup().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn supported_synthetic_slice_import_starts_restarts_and_continues_numbering() {
    tokio::time::timeout(Duration::from_secs(90), supported_slice())
        .await
        .expect("supported slice rehearsal deadline exceeded");
}
