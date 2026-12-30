//! Import a standalone Backup of a Workspace created by the SQLite product.
//! Only the sequential loopback caller and the owned Server can write the live source.

#[path = "legacy_worker_fixture.rs"]
pub(super) mod legacy_worker_fixture;

use std::{fs, time::Instant};

use rusqlite::backup::{Backup, StepResult};
use sha2::{Digest, Sha256};
use worker_runtime::retention::DiagnosticsDisposition;
use yoi_workspace_server::{
    ControlPlaneStore, SqliteWorkspaceStore,
    auth::{mint_secret, new_id},
    retention::{ArchiveRetention, WorkerRetentionPolicy, WorkerRetentionPolicyUpdate},
    store::{AccountRecord, ApiTokenRecord, UserRecord},
    worker_source::{CatalogEndpoint, OpenCatalog, PostgresCatalog},
};

use super::{
    CATALOG_ID, CatalogSelector, Client, Config, Duration, Host, NoTls, Path, PathBuf, PgFixture,
    Product, RequestBuilder, StatusCode, Value, WAIT, WORKSPACES, json,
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

pub(super) fn workspace_intent() -> Value {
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
pub(super) fn ordinary_user(store: &SqliteWorkspaceStore, handle: &str) -> OrdinaryUser {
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

pub(super) fn bootstrap_owner(product: &Product, legacy: &Legacy, home: &Path) -> Value {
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

pub(super) async fn create_ticket(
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

pub(super) struct ArchivedWorkspace {
    pub(super) path: PathBuf,
    pub(super) drive: Option<(Value, Value)>,
    pub(super) drive_root: PathBuf,
    owner: Value,
    pub(super) member: OrdinaryUser,
    pub(super) grant_receipt: Value,
    pub(super) outsider: OrdinaryUser,
    pub(super) id: String,
    open: Value,
    closed: Value,
    policies: [WorkerRetentionPolicy; 2],
    pub(super) outbox_next: i64,
    outage: Instant,
}

impl ArchivedWorkspace {
    pub(super) fn owner_token(&self) -> &str {
        self.owner["access_token"].as_str().unwrap()
    }

    pub(super) fn archive_digest(&self) -> [u8; 32] {
        Sha256::digest(fs::read(&self.path).unwrap()).into()
    }
}

fn set_fixture_policies(source: &Path, id: &str) -> [WorkerRetentionPolicy; 2] {
    // The legacy settings store has no public HTTP endpoint. Update the
    // synthetic source while its Server is stopped; never edit the Backup.
    let store = SqliteWorkspaceStore::open(source).unwrap();
    let initial = store.worker_retention_policy(id).unwrap().unwrap();
    let saved = store
        .update_worker_retention_policy(
            id,
            &initial.policy_digest,
            &WorkerRetentionPolicyUpdate {
                policy_id: "fixture-保持".into(),
                session_disposition: initial.session_disposition,
                metadata_disposition: initial.metadata_disposition,
                archive_retention: ArchiveRetention::ForSeconds {
                    seconds: 4_294_967_297,
                },
                diagnostics_disposition: DiagnosticsDisposition::Retain,
                diagnostics_retention_seconds: Some(77),
            },
        )
        .unwrap();
    assert_ne!(saved.policy_digest, initial.policy_digest);
    [initial, saved]
}

pub(super) async fn stop_and_archive(
    product: &Product,
    legacy: &Legacy,
    http: &Client,
) -> ArchivedWorkspace {
    archive_workspace(product, legacy, http, None, None, false, |_, _, _| {}).await
}

pub(super) async fn stop_and_archive_source(
    product: &Product,
    legacy: &Legacy,
    http: &Client,
    keep_drive_source: Option<bool>,
) -> ArchivedWorkspace {
    archive_workspace(
        product,
        legacy,
        http,
        None,
        keep_drive_source,
        false,
        |_, _, _| {},
    )
    .await
}

pub(super) async fn stop_and_archive_with_workers(
    product: &Product,
    legacy: &Legacy,
    http: &Client,
    worker_fixture: Option<&legacy_worker_fixture::LegacyWorkerFixture>,
) -> ArchivedWorkspace {
    archive_workspace(
        product,
        legacy,
        http,
        worker_fixture,
        None,
        false,
        |_, _, _| {},
    )
    .await
}

pub(super) async fn stop_and_archive_with_ticket_evidence(
    product: &Product,
    legacy: &Legacy,
    http: &Client,
    seed: impl FnOnce(&rusqlite::Connection, &str, &str),
) -> ArchivedWorkspace {
    archive_workspace(product, legacy, http, None, None, false, seed).await
}

async fn archive_workspace(
    product: &Product,
    legacy: &Legacy,
    http: &Client,
    worker_fixture: Option<&legacy_worker_fixture::LegacyWorkerFixture>,
    keep_drive_source: Option<bool>,
    browser_sessions: bool,
    seed: impl FnOnce(&rusqlite::Connection, &str, &str),
) -> ArchivedWorkspace {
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

    let route = format!("{}/api/w/{id}/drive", old.url);
    if keep_drive_source.is_some() {
        workspace_json(
            http.get(format!("{route}/root"))
                .bearer_auth(&outsider.token),
            StatusCode::FORBIDDEN,
        )
        .await;
        assert!(!home.join("yoi/drives").exists());
    }
    let drive = if keep_drive_source == Some(true) {
        let root = workspace_json(
            http.get(format!("{route}/root")).bearer_auth(&member.token),
            StatusCode::OK,
        )
        .await;
        let request = json!({"request_id":"legacy-drive-file","mutation":{
            "operation":"create_text","parent":root["entry"],"name":"Legacy.txt","text":"prior bytes","content_type":"text/plain"
        }});
        let saved = workspace_json(
            http.post(format!("{route}/mutate"))
                .bearer_auth(&member.token)
                .json(&request),
            StatusCode::OK,
        )
        .await;
        let receipt = workspace_json(
            http.get(format!("{route}/requests/legacy-drive-file"))
                .bearer_auth(token),
            StatusCode::OK,
        )
        .await;
        assert_eq!(receipt["response"], saved);
        Some((saved, receipt))
    } else {
        None
    };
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
    let workers = if let Some(fixture) = worker_fixture {
        Some(
            fixture
                .populate(http, &old.url, id, token, &member.token)
                .await,
        )
    } else {
        None
    };

    let outage_started = Instant::now();
    old.fence(false).await;
    let policies = set_fixture_policies(&source, id);
    if let Some(workers) = &workers {
        workers.save_grant_fixture(&source, id, owner["user"]["account_id"].as_str().unwrap());
    }
    // Retain an existing consumed record in the imported and recovered
    // catalog. This synthetic row does not exercise proof authentication.
    {
        let db = rusqlite::Connection::open(&source).unwrap();
        db.execute_batch("PRAGMA foreign_keys=ON").unwrap();
        seed(&db, id, first["id"].as_str().unwrap());
        db.execute(
            "INSERT INTO worker_mutation_source_proof_jtis VALUES (?1,?2,'fixture-consumed',9999999999,?3)",
            rusqlite::params![id, yoi_workspace_server::hosts::EMBEDDED_RUNTIME_ID, "2025-01-02T03:04:05Z"],
        ).unwrap();
    }
    if browser_sessions {
        let db = rusqlite::Connection::open(&source).unwrap();
        for (token, expires, revoked) in BROWSER_SESSIONS {
            assert_eq!(db.execute(
                "INSERT INTO browser_sessions (session_id,token_hash,user_id,created_at,expires_at,revoked_at)
                 VALUES (?1,?2,?3,'2025-01-02T03:04:05Z',?4,?5)",
                rusqlite::params![token,token_hash(token),owner["user"]["user_id"].as_str().unwrap(),expires,revoked],
            ).unwrap(), 1);
        }
    }
    stamp(
        "SQLite listener stopped and final offline fixture write completed",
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
    // Read the untouched Backup on its own connection before parking the source.
    let archived = checked_sqlite(&archive);
    let embedded: i64 = archived
        .query_row(
            "SELECT count(*) FROM workspace_runtime_bindings
         WHERE workspace_id=?1 AND runtime_id=?2 AND base_url='in-process://embedded'
           AND authentication_mode='legacy_server_issuer' AND revoked_at IS NULL",
            [id, yoi_workspace_server::hosts::EMBEDDED_RUNTIME_ID],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(embedded, 1);
    let (pointers, snapshots): (i64, i64) = archived.query_row(
        "SELECT (SELECT count(*) FROM workspace_worker_retention_policies WHERE workspace_id=?1),
                (SELECT count(*) FROM workspace_worker_retention_policy_snapshots WHERE workspace_id=?1)",
        [id], |row| Ok((row.get(0)?, row.get(1)?)),
    ).unwrap();
    assert_eq!((pointers, snapshots), (1, 2));
    let (worker_next, worker_keys, ticket_next, outbox_next): (i64, i64, i64, i64) = archived.query_row(
        "SELECT (SELECT next_sequence FROM workspace_resource_key_counters WHERE workspace_id=?1 AND resource_kind='worker'),
                (SELECT count(*) FROM workspace_resource_keys WHERE resource_kind='worker'),
                (SELECT next_sequence FROM workspace_resource_key_counters WHERE workspace_id=?1 AND resource_kind='ticket'),
                (SELECT seq+1 FROM sqlite_sequence WHERE name='typed_ticket_service_outbox')",
        [id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    ).unwrap();
    assert_eq!(ticket_next, 3);
    if let Some(workers) = workers {
        workers.verify_archive(&archived, id, worker_next, worker_keys);
    } else {
        assert_eq!((worker_next, worker_keys), (1, 0));
    }
    drop(archived);
    stamp("legacy Backup and archive preflight", start);
    let server_root = source.parent().unwrap();
    let drive_root = server_root.parent().unwrap().canonicalize().unwrap();
    if keep_drive_source.is_none() {
        fs::rename(&home, legacy.fixture.root().join("parked-data")).unwrap();
        assert!(!home.exists());
    }
    ArchivedWorkspace {
        path: archive,
        drive,
        drive_root,
        id: id.into(),
        owner,
        member,
        grant_receipt: membership,
        outsider,
        open,
        closed,
        policies,
        outbox_next,
        outage: outage_started,
    }
}

pub(super) fn park_shared_catalog(legacy: &Legacy, root: &Path) {
    let server_root = root.join("server");
    let source = server_root.join("server.db");
    // Keep the same physical FeatureStorage and blobs; only park the stopped
    // shared SQLite authority after the offline PostgreSQL verification.
    let parked = legacy.fixture.root().join("parked-shared");
    fs::create_dir(&parked).unwrap();
    for name in [
        "server.db",
        "server.db-wal",
        "server.db-shm",
        "server.db-journal",
    ] {
        let from = server_root.join(name);
        if from.exists() {
            fs::rename(from, parked.join(name)).unwrap();
        }
    }
    assert!(!source.exists());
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

pub(super) async fn check_archived_reads(http: &Client, url: &str, source: &ArchivedWorkspace) {
    let collection = ticket_collection(url, &source.id);
    let owner = source.owner_token();
    for token in [owner, &source.member.token] {
        for (key, expected) in [("T-1", &source.open), ("T-2", &source.closed)] {
            let got = workspace_json(
                http.get(format!("{collection}/{key}")).bearer_auth(token),
                StatusCode::OK,
            )
            .await;
            for field in ["id", "resource_key", "current_closure", "targets"] {
                assert_eq!(got[field], expected[field], "{key}: {field}");
            }
            // SQLite adds two redundant attributes on read, not in storage.
            // Compare the canonical event reference and the rest of the post
            // verbatim, including the stored actor attributes.
            let mut sqlite_post = expected["initial_post"].clone();
            let reference = sqlite_post["event_ref"].clone();
            let attrs = sqlite_post["attributes"].as_object_mut().unwrap();
            assert_eq!(attrs.remove("event_id"), Some(reference));
            assert_eq!(attrs.remove("event_sequence"), Some(json!("-1")));
            assert_eq!(got["initial_post"], sqlite_post, "{key}: initial_post");
        }
        assert_search(http, &collection, token, "T-1", &source.open).await;
    }
    assert_denied_reads(http, &collection, "T-1", &source.outsider.token).await;
}

pub(super) async fn check_archived_policies(pg: &Config, source: &ArchivedWorkspace) {
    let catalog = PostgresCatalog::open(endpoint(pg), OpenCatalog::Existing)
        .await
        .unwrap();
    let owner = source.owner["user"]["account_id"].as_str().unwrap();
    assert_eq!(
        catalog
            .worker_retention_policy(&source.id, owner)
            .await
            .unwrap()
            .as_ref(),
        Some(&source.policies[1])
    );
    for expected in &source.policies {
        let pinned = catalog
            .worker_retention_policy_snapshot(
                &source.id,
                owner,
                &expected.policy_id,
                &expected.policy_digest,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(pinned.workspace_id, source.id);
        assert_eq!(pinned.policy_digest, expected.policy_digest);
        assert_eq!(pinned.created_at, expected.created_at);
        assert_eq!(
            pinned.policy,
            WorkerRetentionPolicyUpdate {
                policy_id: expected.policy_id.clone(),
                session_disposition: expected.session_disposition,
                metadata_disposition: expected.metadata_disposition,
                archive_retention: expected.archive_retention,
                diagnostics_disposition: expected.diagnostics_disposition,
                diagnostics_retention_seconds: expected.diagnostics_retention_seconds,
            }
        );
    }
    assert!(matches!(
        catalog
            .worker_retention_policy(&source.id, &source.member.account)
            .await,
        Err(yoi_workspace_server::Error::WorkspacePermissionDenied(_))
    ));
}

const BROWSER_SESSIONS: [(&str, &str, Option<&str>); 3] = [
    ("imported-live", "2999-01-01T00:00:00Z", None),
    ("imported-expired", "2025-02-01T00:00:00Z", None),
    (
        "imported-revoked",
        "2999-01-01T00:00:00Z",
        Some("2025-02-01T00:00:00Z"),
    ),
];

async fn check_imported_browser_sessions(http: &Client, url: &str, source: &ArchivedWorkspace) {
    let route = format!("{}/T-1", ticket_collection(url, &source.id));
    for (token, expected) in [
        ("imported-live", StatusCode::OK),
        ("imported-expired", StatusCode::UNAUTHORIZED),
        ("imported-revoked", StatusCode::UNAUTHORIZED),
    ] {
        let response = http
            .get(&route)
            .header(
                reqwest::header::COOKIE,
                format!("yoi_workspace_session={token}"),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), expected, "imported session {token}");
        if expected == StatusCode::OK {
            assert_eq!(
                response.json::<Value>().await.unwrap()["id"],
                source.open["id"]
            );
        }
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
    let source = archive_workspace(&product, &legacy, &http, None, None, true, |_, _, _| {}).await;
    let digest = source.archive_digest();

    let start = Instant::now();
    PostgresCatalog::import_sqlite_archive(&source.path, endpoint(&pg))
        .await
        .unwrap();
    stamp("raw SQLite archive SQL import", start);
    let start = Instant::now();
    PostgresCatalog::verify_sqlite_archive(&source.path, endpoint(&pg))
        .await
        .unwrap();
    stamp("raw SQLite archive independent SQL verification", start);
    assert_eq!(source.archive_digest(), digest);

    let config = product.config("raw-workspace-import.toml", &pg, CATALOG_ID);
    let first = Listener::ready(product.serve(&config, false), &http).await;
    check_archived_reads(&http, &first.url, &source).await;
    check_imported_browser_sessions(&http, &first.url, &source).await;
    stamp(
        "verified product admission and scoped reads from source fence",
        source.outage,
    );
    check_archived_policies(&pg, &source).await;
    first.fence(false).await;

    let start = Instant::now();
    let restarted = Listener::ready(product.serve(&config, false), &http).await;
    check_archived_reads(&http, &restarted.url, &source).await;
    check_imported_browser_sessions(&http, &restarted.url, &source).await;
    check_archived_policies(&pg, &source).await;
    let members = format!("{}/api/w/{}/members", restarted.url, source.id);
    denied(
        http.post(&members)
            .bearer_auth(&source.member.token)
            .json(&membership_intent()),
        StatusCode::FORBIDDEN,
    )
    .await;
    let receipt = workspace_json(
        http.post(&members)
            .bearer_auth(source.owner_token())
            .json(&membership_intent()),
        StatusCode::OK,
    )
    .await;
    let mut expected = source.grant_receipt.clone();
    expected["replayed"] = json!(true);
    assert_eq!(receipt, expected);

    let collection = ticket_collection(&restarted.url, &source.id);
    let created = create_ticket(
        &http,
        &collection,
        &source.member.token,
        "After raw import",
        "Next Ticket",
        "open",
    )
    .await;
    assert_eq!(created["resource_key"], "T-3");
    check_next_allocations(&pg, &source, &created, 1, 0).await;
    stamp(
        "product restart, scoped reads, membership replay and next allocations",
        start,
    );
    restarted.fence(false).await;
    assert!(!legacy.fixture.root().join("source-data").exists());
    assert_eq!(source.archive_digest(), digest);
    cluster.stop();
    product.finish();
    legacy.fixture.cleanup().unwrap();
}

async fn check_next_allocations(
    pg: &Config,
    source: &ArchivedWorkspace,
    created: &Value,
    worker_next: i64,
    worker_keys: i64,
) {
    let (observer, connection) = pg.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    let row = observer.query_one("SELECT (SELECT sequence FROM yoi_catalog.typed_ticket_service_outbox WHERE ticket_id=$1),
        (SELECT next_sequence FROM yoi_catalog.workspace_resource_key_counters WHERE workspace_id=$2 AND resource_kind='ticket'),
        (SELECT next_sequence FROM yoi_catalog.workspace_resource_key_counters WHERE workspace_id=$2 AND resource_kind='worker'),
        (SELECT count(*) FROM yoi_catalog.workspace_resource_keys WHERE workspace_id=$2 AND resource_kind='worker')",
        &[&created["id"].as_str().unwrap(), &source.id]).await.unwrap();
    assert_eq!(
        (
            row.get::<_, i64>(0),
            row.get::<_, i64>(1),
            row.get::<_, i64>(2),
            row.get::<_, i64>(3)
        ),
        (source.outbox_next, 4, worker_next, worker_keys)
    );
    drop(observer);
    driver.await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn raw_product_sqlite_import_preserves_retention_and_continues_workspace() {
    tokio::time::timeout(Duration::from_secs(90), rehearse())
        .await
        .expect("raw synthetic Workspace import rehearsal deadline exceeded");
}

// Independent positive control for a deliberately gapped Ticket allocator.
const CONTROL_WS: &str = "11223344-1234-4123-8123-001122334455";
const CONTROL_TICKET: &str = "000000000000A";

#[cfg(target_os = "linux")]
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
    // This allocator control does not model the product-created Workspace,
    // whose retention is covered by the raw case.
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
    db.execute("INSERT INTO typed_ticket_service_outbox VALUES (4,'00000000000000000000000000000001',?1,?2,'changed',?3,?4,?5,'00000000000000000000000000000001',?4)", params![CONTROL_WS,CONTROL_TICKET,at,event,"1".repeat(64)]).unwrap();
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

#[cfg(target_os = "linux")]
fn control_source(
    product: &Product,
    legacy: &Legacy,
) -> (PathBuf, Value, OrdinaryUser, OrdinaryUser) {
    let home = legacy.fixture.root().join("control-data");
    let owner = bootstrap_owner(product, legacy, &home);
    let source = legacy_db(&home);
    let (member, outsider) = construct_control(&source, &owner);
    (source, owner, member, outsider)
}

#[cfg(target_os = "linux")]
pub(super) fn sqlite_files(path: &Path) -> Vec<Option<(Vec<u8>, u64, i64, i64)>> {
    use std::os::unix::fs::MetadataExt;
    ["", "-wal", "-shm", "-journal"]
        .iter()
        .map(|suffix| {
            let mut name = path.as_os_str().to_owned();
            name.push(suffix);
            match fs::metadata(&name) {
                Ok(meta) => Some((
                    fs::read(&name).unwrap(),
                    meta.ino(),
                    meta.mtime(),
                    meta.mtime_nsec(),
                )),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => panic!("observing synthetic source files: {e}"),
            }
        })
        .collect()
}

#[cfg(target_os = "linux")]
async fn supported_slice() {
    let product = Product::with_selector(CatalogSelector::Product);
    let legacy = Legacy::new();
    let http = Client::builder()
        .timeout(WAIT)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let mut cluster = PgFixture::start().await;
    let pg = cluster.config();
    let (source, owner, member, outsider) = control_source(&product, &legacy);
    let token = owner["access_token"].as_str().unwrap();
    let config = product.config("supported-slice.toml", &pg, CATALOG_ID);
    let invoke = |flag, input: &Path, verify_only| {
        let mut args = vec![
            "import-sqlite",
            flag,
            input.to_str().unwrap(),
            "--postgres-catalog",
            config.to_str().unwrap(),
        ];
        if verify_only {
            args.push("--verify-only");
        }
        product.command(&args).collect_private_output(WAIT).unwrap()
    };
    // Set WAL mode, checkpoint while empty, and close normally. This is the
    // old --archive bug: a WAL-mode main file without adjacent files.
    let db = rusqlite::Connection::open(&source).unwrap();
    db.pragma_update(None, "journal_mode", "WAL").unwrap();
    db.close().unwrap();
    let no_sidecars = sqlite_files(&source);
    assert!(no_sidecars[1..].iter().all(Option::is_none));
    for verify_only in [false, true] {
        let output = invoke("--archive", &source, verify_only);
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("DELETE, not WAL"));
        assert_eq!(sqlite_files(&source), no_sidecars);
    }
    // Leave one acknowledged commit only in the WAL, and close every handle
    // without checkpointing. The origin journal/index are part of the fixture.
    const WAL_ONLY: &str = "WAL-only durable fixture row";
    let db = rusqlite::Connection::open(&source).unwrap();
    db.set_db_config(
        rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
        true,
    )
    .unwrap();
    db.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
    db.execute(
        "UPDATE typed_tickets SET title=?1 WHERE workspace_id=?2 AND ticket_id=?3",
        [WAL_ONLY, CONTROL_WS, CONTROL_TICKET],
    )
    .unwrap();
    db.close().unwrap();
    let original = sqlite_files(&source);
    let contains = |b: &[u8]| {
        b.windows(WAL_ONLY.len())
            .any(|window| window == WAL_ONLY.as_bytes())
    };
    assert!(!contains(&original[0].as_ref().unwrap().0));
    assert!(contains(&original[1].as_ref().unwrap().0));
    assert!(original[2].is_some());
    // The alias has no sidecars of its own and would silently lose the WAL
    // commit if accepted. Reject it without initializing the target or
    // changing either name; the canonical input below must still import.
    let alias = source.with_file_name("server.db.alias");
    fs::hard_link(&source, &alias).unwrap();
    let alias_before = sqlite_files(&alias);
    assert!(alias_before[1..].iter().all(Option::is_none));
    let refused = invoke("--source", &alias, false);
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("exactly one hard link"));
    assert_eq!(sqlite_files(&alias), alias_before);
    assert_eq!(sqlite_files(&source), original);
    fs::remove_file(alias).unwrap();

    // Reuse the same empty target after an ambiguous copy refusal. Keep the
    // legitimate WAL prefix but damage its last page in a separate decoy.
    let dir = legacy.fixture.root();
    let damaged = dir.join("damaged.db");
    fs::write(&damaged, &original[0].as_ref().unwrap().0).unwrap();
    let mut broken = original[1].as_ref().unwrap().0.clone();
    *broken.last_mut().unwrap() ^= 1;
    fs::write(dir.join("damaged.db-wal"), broken).unwrap();
    let damaged_before = sqlite_files(&damaged);
    let refused = invoke("--source", &damaged, false);
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("ambiguous SQLite WAL"));
    assert_eq!(sqlite_files(&damaged), damaged_before);
    let start = Instant::now();
    let imported = invoke("--source", &source, false);
    assert!(
        imported.status.success(),
        "{}",
        String::from_utf8_lossy(&imported.stderr)
    );
    assert_eq!(sqlite_files(&source), original);
    stamp(
        "stopped source CLI import and internal independent verification",
        start,
    );
    let start = Instant::now();
    let first = Listener::ready(product.serve(&config, false), &http).await;
    let detail = workspace_json(
        http.get(format!("{}/T-2", ticket_collection(&first.url, CONTROL_WS)))
            .bearer_auth(token),
        StatusCode::OK,
    )
    .await;
    assert_eq!(detail["title"], WAL_ONLY);
    assert_eq!(detail["initial_post"]["body"], OPEN_BODY);
    assert_denied_reads(
        &http,
        &ticket_collection(&first.url, CONTROL_WS),
        "T-2",
        &outsider.token,
    )
    .await;
    stamp("same TOML product startup and WAL-only row read", start);
    first.fence(false).await;
    let repeated = invoke("--source", &source, false);
    assert!(!repeated.status.success());
    assert!(String::from_utf8_lossy(&repeated.stderr).contains("owned, empty dedicated database"));
    assert_eq!(sqlite_files(&source), original);
    cluster.restart().await;
    let restarted = Listener::ready(product.serve(&config, false), &http).await;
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
    assert_eq!(sqlite_files(&source), original);
    cluster.stop();
    product.finish();
    legacy.fixture.cleanup().unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn product_import_source_preserves_wal_and_serves_without_manual_archive() {
    tokio::time::timeout(Duration::from_secs(90), supported_slice())
        .await
        .expect("supported slice rehearsal deadline exceeded");
}

#[path = "ticket_metadata_import.rs"]
mod ticket_metadata_import;

#[path = "ticket_history_import.rs"]
mod ticket_history_import;
