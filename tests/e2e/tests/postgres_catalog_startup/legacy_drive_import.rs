//! Drive audit was writable in the old product. Use that product to create the
//! evidence; neither grant rows nor their allocation state are seeded with SQL.

use std::{collections::BTreeMap, time::Instant};

use rusqlite::backup::{Backup, StepResult};
use sha2::{Digest, Sha256};
use yoi_workspace_server::{hosts::EMBEDDED_RUNTIME_ID, worker_source::PostgresCatalog};

use super::{
    recovery::{Legacy, Listener, checked_sqlite, legacy_db},
    workspace_import::{
        bootstrap_owner, create_ticket, endpoint, park_shared_catalog, ticket_collection,
        workspace_intent,
    },
    *,
};

const FILE_REQUEST: &str = "legacy-drive-grants-file";
const FILE_TEXT: &str = "Existing file from a legacy Drive installation";

fn snapshot_files(root: &Path) -> BTreeMap<PathBuf, [u8; 32]> {
    fn visit(root: &Path, dir: &Path, files: &mut BTreeMap<PathBuf, [u8; 32]>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                visit(root, &path, files);
            } else {
                assert!(kind.is_file());
                files.insert(path.strip_prefix(root).unwrap().into(), digest(&path));
            }
        }
    }
    let mut files = BTreeMap::new();
    visit(root, &root.join("drives"), &mut files);
    visit(root, &root.join("server/feature-storage"), &mut files);
    assert!(!files.is_empty());
    files
}

fn digest(path: &Path) -> [u8; 32] {
    Sha256::digest(fs::read(path).unwrap()).into()
}

fn stamp(stage: &str, start: Instant) {
    eprintln!("Legacy Drive {stage}: {} ms", start.elapsed().as_millis());
}

async fn allocator(pg: &Config) -> i64 {
    let (db, connection) = pg.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    let watermark: i64 = db
        .query_one(
            "SELECT sqlite_high_watermark FROM yoi_catalog.legacy_drive_grant_allocator",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    drop(db);
    driver.await.unwrap().unwrap();
    watermark
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires YOI_E2E_LEGACY_DRIVE_SERVER_BIN at 6d5912b5e (SQLite 154)"]
async fn product_archive_with_issued_and_revoked_drive_grants_survives_pg_recovery() {
    let product = Product::new();
    let historical = Product {
        historical_legacy_cli: true,
        binary: fs::canonicalize(
            std::env::var_os("YOI_E2E_LEGACY_DRIVE_SERVER_BIN")
                .expect("supply the historical product binary"),
        )
        .unwrap(),
        ..Product::new()
    };
    assert_ne!(historical.binary, product.binary);
    let legacy = Legacy::new();
    let home = legacy.fixture.root().join("drive-source");
    let db_path = legacy_db(&home);
    let http = Client::builder().timeout(WAIT).no_proxy().build().unwrap();
    let start = Instant::now();
    let owner = bootstrap_owner(&historical, &legacy, &home);
    let bearer = owner["access_token"].as_str().unwrap();
    let old = legacy
        .serve_with_marker(&historical, &home, &http, "on http://")
        .await;
    let workspace = workspace_json(
        http.post(format!("{}{WORKSPACES}", old.url))
            .bearer_auth(bearer)
            .json(&workspace_intent()),
        StatusCode::CREATED,
    )
    .await;
    let id = workspace["workspace"]["workspace_id"].as_str().unwrap();
    create_ticket(
        &http,
        &ticket_collection(&old.url, id),
        bearer,
        "Existing synthetic Drive workspace",
        "Retain the shared Ticket",
        "open",
    )
    .await;
    let worker = workspace_json(http.post(format!("{}/api/w/{id}/workers", old.url))
        .bearer_auth(bearer).json(&json!({
            "runtime_id":EMBEDDED_RUNTIME_ID,"display_name":"legacy-drive-worker",
            "control_operation_id":"legacy-drive-worker","feature_connections":[],
            "authorization":{"kind":"assignment","assignment":{"grants":[],"exclusions":[],"revoked":false}}
        })), StatusCode::OK).await;
    let grant_request = |access: &str| {
        json!({
            "runtime_id":worker["runtime_id"],"worker_id":worker["worker_id"],"access":access
        })
    };
    let route = format!("{}/api/w/{id}/drive", old.url);
    let grants = format!("{route}/grants");
    let first = workspace_json(
        http.post(&grants)
            .bearer_auth(bearer)
            .json(&grant_request("read_only")),
        StatusCode::OK,
    )
    .await;
    let first_id = first["grant_id"].as_str().unwrap();
    let revoked = workspace_json(
        http.delete(format!("{grants}/{first_id}"))
            .bearer_auth(bearer),
        StatusCode::OK,
    )
    .await;
    let last = workspace_json(
        http.post(&grants)
            .bearer_auth(bearer)
            .json(&grant_request("read_write")),
        StatusCode::OK,
    )
    .await;
    assert_eq!(revoked["revoked"], true);
    assert_eq!(last["revoked"], false);
    assert_eq!(revoked["grant_id"], first["grant_id"]);
    assert_ne!(last["grant_id"], first["grant_id"]);
    let root = workspace_json(
        http.get(format!("{route}/root")).bearer_auth(bearer),
        StatusCode::OK,
    )
    .await;
    let saved = workspace_json(http.post(format!("{route}/mutate")).bearer_auth(bearer).json(&json!({
        "request_id":FILE_REQUEST,"mutation":{"operation":"create_text","parent":root["entry"],
           "name":"retained.txt","text":FILE_TEXT,"content_type":"text/plain"}
    })), StatusCode::OK).await;
    let receipt = workspace_json(
        http.get(format!("{route}/requests/{FILE_REQUEST}"))
            .bearer_auth(bearer),
        StatusCode::OK,
    )
    .await;
    stamp("historical product setup", start);

    let outage = Instant::now();
    old.fence(false).await;
    // The grant-issuing product runs SQLite 154. Upgrade only the stopped
    // synthetic live catalog through the normal product CLI; the preflight
    // and the backup below see SQLite 157 without any edits to its contents.
    let update = legacy
        .command(
            &product,
            &home,
            &["migrate", "--database", db_path.to_str().unwrap()],
        )
        .collect_private_output(WAIT)
        .unwrap();
    assert!(
        update.status.success(),
        "offline SQLite product upgrade failed"
    );
    let migration = std::str::from_utf8(&update.stdout).unwrap();
    assert!(
        migration
            .lines()
            .any(|line| line == "current_schema_version=154")
    );
    assert!(
        migration
            .lines()
            .any(|line| line == "target_schema_version=157")
    );
    let archive = legacy.fixture.root().join("unmodified-drive-archive.db");
    let watermark = {
        let src = checked_sqlite(&db_path);
        let mut dst = rusqlite::Connection::open(&archive).unwrap();
        assert!(matches!(
            Backup::new(&src, &mut dst).unwrap().step(-1).unwrap(),
            StepResult::Done
        ));
        let mode: String = dst
            .query_row("PRAGMA journal_mode=DELETE", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode, "delete");
        let archive = checked_sqlite(&archive);
        archive
            .query_row(
                "SELECT seq FROM sqlite_sequence WHERE name='workspace_drive_grants'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap()
    };
    assert_eq!(watermark.to_string(), last["grant_id"].as_str().unwrap());
    let original_archive = digest(&archive);
    let drive_root = home.join("yoi").canonicalize().unwrap();
    let initial_files = snapshot_files(&drive_root);
    stamp(
        "old listener stopped, SQLite upgraded and raw 157 Backup sealed",
        outage,
    );

    let start = Instant::now();
    let mut pg = PgFixture::start().await;
    let pg_config = pg.config();
    PostgresCatalog::import_synthetic_sqlite_workspace(&archive, endpoint(&pg_config))
        .await
        .unwrap();
    PostgresCatalog::verify_synthetic_sqlite_workspace(&archive, endpoint(&pg_config))
        .await
        .unwrap();
    PostgresCatalog::verify_synthetic_sqlite_workspace_with_drive(
        &archive,
        endpoint(&pg_config),
        &drive_root,
    )
    .await
    .unwrap();
    assert_eq!(allocator(&pg_config).await, watermark);
    assert_eq!(snapshot_files(&drive_root), initial_files);
    assert_eq!(digest(&archive), original_archive);
    park_shared_catalog(&legacy, &drive_root);
    stamp(
        "import, separate reconciliation and physical placement",
        start,
    );

    let assert_reads = async |url: &str| {
        let route = format!("{url}/api/w/{id}/drive");
        let list = workspace_json(
            http.get(format!("{route}/grants")).bearer_auth(bearer),
            StatusCode::OK,
        )
        .await;
        assert_eq!(list["grants"], json!([&revoked, &last]));
        let unauthorized = http
            .get(format!("{route}/root"))
            .bearer_auth(bearer)
            .header("x-yoi-runtime-id", EMBEDDED_RUNTIME_ID)
            .header("x-yoi-worker-id", worker["worker_id"].as_str().unwrap())
            .send()
            .await
            .unwrap();
        assert_eq!(unauthorized.status(), StatusCode::FORBIDDEN);
        let read = workspace_json(
            http.get(format!("{route}/requests/{FILE_REQUEST}"))
                .bearer_auth(bearer),
            StatusCode::OK,
        )
        .await;
        assert_eq!(read, receipt);
        let node = saved["entry"]["entry"]["node_id"].as_str().unwrap();
        let read = workspace_json(
            http.get(format!(
                "{route}/read-text?entry_workspace_id={id}&id={node}"
            ))
            .bearer_auth(bearer),
            StatusCode::OK,
        )
        .await;
        assert_eq!(read["entry"], saved["entry"]);
        assert_eq!(read["text"], FILE_TEXT);
    };
    let config = product.config("legacy-drive-pg.toml", &pg_config, CATALOG_ID);
    Product::set_drive_root(&config, &drive_root);
    for crash in [false, true] {
        let running = Listener::ready(product.serve(&config, false), &http).await;
        assert_reads(&running.url).await;
        running.fence(crash).await;
    }
    stamp("cutover and product restart with original Drive", outage);

    let start = Instant::now();
    let backup = pg.backup();
    pg.stop();
    let mut restored = PgFixture::start().await;
    restored.restore(&backup);
    let restored_cfg = restored.config();
    assert_eq!(allocator(&restored_cfg).await, watermark);
    let config = product.config("restored-drive-pg.toml", &restored_cfg, CATALOG_ID);
    Product::set_drive_root(&config, &drive_root);
    let running = Listener::ready(product.serve(&config, false), &http).await;
    assert_reads(&running.url).await;
    running.fence(false).await;
    restored.stop();
    assert!(!db_path.exists());
    assert_eq!(digest(&archive), original_archive);
    stamp("PG logical recovery with original Drive", start);
    legacy.fixture.cleanup().unwrap();
    historical.finish();
    product.finish();
}
