//! The fixture driver may use test support, but both commands run the supplied
//! separately built distribution binary with no inherited Host environment.

use super::*;
use crate::workspace_signing_identity::{
    FsWorkspaceSigningMaterialStore, WorkspaceSigningMaterialStore,
    WorkspaceSigningPrivateMaterial, public_key_fingerprint,
};
use std::{fs, path::Path, time::Duration};
use yoi_e2e::ProcessFixture;

const WAIT: Duration = Duration::from_secs(20);
const TOKEN: &str = "synthetic-rehearsal-consumed-token";
const WAL_TITLE: &str = "durable ticket title present only in the stopped WAL";

struct Product {
    fixture: ProcessFixture,
    binary: PathBuf,
    config: PathBuf,
    barrier: PathBuf,
}

impl Product {
    fn new(config: &tokio_postgres::Config, var: &str) -> Self {
        let fixture = ProcessFixture::new("fully-populated-catalog-import").unwrap();
        let binary =
            fs::canonicalize(std::env::var_os(var).expect("supply a product binary")).unwrap();
        let barrier = fixture.root().join("no-legacy-sqlite");
        fs::write(&barrier, b"not a directory").unwrap();
        let [Host::Unix(socket)] = config.get_hosts() else {
            panic!("not a private socket")
        };
        let signing = fixture.root().join("signing");
        let path = fixture.root().join("catalog.toml");
        let doc = toml::toml! {
            socket_dir = (socket.to_str().unwrap())
            port = (i64::from(config.get_ports()[0]))
            user = (config.get_user().unwrap())
            database = (config.get_dbname().unwrap())
            catalog_id = (endpoint(config).catalog_id.to_string())
            signing_material_dir = (signing.to_str().unwrap())
        };
        fs::write(&path, doc.to_string()).unwrap();
        Self {
            fixture,
            binary,
            config: path,
            barrier,
        }
    }

    fn bind_host(&self, root: &Path) {
        let mut doc: toml::Table = fs::read_to_string(&self.config).unwrap().parse().unwrap();
        doc.insert("drive_data_root".into(), root.to_str().unwrap().into());
        fs::write(&self.config, doc.to_string()).unwrap();
    }

    fn command(&self, args: &[&str]) -> yoi_e2e::ProductCliProcess {
        let mut args = args.to_vec();
        args.extend(["--postgres-catalog", self.config.to_str().unwrap()]);
        self.fixture
            .spawn_private_product(&self.binary, &args, &self.barrier)
            .unwrap()
    }

    fn import(&self, source: &Path) -> std::process::Output {
        self.command(&["import-sqlite", "--source", source.to_str().unwrap()])
            .collect_private_output(WAIT)
            .unwrap()
    }
}

fn signing_and_read_fixture(db: &Connection, signing_root: &Path) {
    let key = WorkspaceSigningPrivateMaterial::generate("workspace", "WK-fixture").unwrap();
    let public = key
        .validate_and_public_key("workspace", "WK-fixture")
        .unwrap();
    let fingerprint = public_key_fingerprint(&public).unwrap();
    FsWorkspaceSigningMaterialStore::new(signing_root.into())
        .put_if_absent("fixture-signer-ref", &key)
        .unwrap();
    db.execute(
        "UPDATE workspace_signing_identities SET public_key=?1,public_key_fingerprint=?2",
        (&public, &fingerprint),
    )
    .unwrap();
    db.execute(
        "UPDATE workspace_signing_identity_audit SET public_key_fingerprint=?1",
        [&fingerprint],
    )
    .unwrap();
    // Exactly the existing token record, usable for these synthetic readbacks.
    db.execute(
        "UPDATE api_tokens SET expires_at=NULL WHERE token_id='authority-token-consumed'",
        [],
    )
    .unwrap();
}

fn sqlite_files(path: &Path) -> Vec<Option<(Vec<u8>, u64, u128)>> {
    use std::os::unix::fs::MetadataExt;
    ["", "-wal", "-shm", "-journal"]
        .iter()
        .map(|suffix| {
            let mut file = path.as_os_str().to_owned();
            file.push(suffix);
            match fs::metadata(&file) {
                Ok(meta) => Some((
                    fs::read(file).unwrap(),
                    meta.ino(),
                    meta.modified()
                        .unwrap()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap()
                        .as_nanos(),
                )),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => panic!("cannot observe fixture: {e}"),
            }
        })
        .collect()
}

#[tokio::test]
#[ignore = "requires PostgreSQL 17 and YOI_E2E_SERVER_BASELINE_BIN built at 7cb3fa649"]
async fn baseline_refuses_each_ordinary_lifecycle_history_independently() {
    let mut pg = pg_fixture::PgFixture::start().await;
    let product = Product::new(&pg.config(), "YOI_E2E_SERVER_BASELINE_BIN");
    for (keep_offer, reason) in [
        (
            true,
            "unsupported nonempty SQLite table: worker_lifecycle_scan_offers",
        ),
        (false, "unsupported notification source role/scope"),
    ] {
        let (_dir, source) = archive_with(|db| {
            seed_worker(db, |db| {
                if keep_offer {
                    db.execute("INSERT INTO worker_lifecycle_scan_offers VALUES ('workspace','live',7,NULL,NULL)", []).unwrap();
                } else {
                    seed_lifecycle_decision(db, "baseline-ordinary-source");
                }
            })
        });
        let original = sqlite_files(&source);
        let refused = product.import(&source);
        let text = String::from_utf8_lossy(&refused.stderr);
        assert_eq!(refused.status.code(), Some(1), "{text}");
        assert!(text.contains(reason), "expected {reason}: {text}");
        assert_eq!(sqlite_files(&source), original);
        eprintln!(
            "7cb3fa649 product --source, offer_only={keep_offer}: {}",
            text.trim()
        );
    }
    pg.stop();
    product.fixture.cleanup().unwrap();
}

#[tokio::test]
#[ignore = "requires PostgreSQL 17 and a separately built default yoi-server in YOI_E2E_SERVER_BIN"]
async fn default_product_imports_and_serves_fully_populated_stopped_source() {
    let mut pg = pg_fixture::PgFixture::start().await;
    let config = pg.config();
    let product = Product::new(&config, "YOI_E2E_SERVER_BIN");
    let signing = product.fixture.root().join("signing");
    let mut delivery_ids = None;
    let CombinedFixture {
        host: _host,
        root,
        original,
        subject_store,
        archive,
        id,
        target,
        ..
    } = prepare_combined(true, |db, successor, key, id, target| {
        signing_and_read_fixture(db, &signing);
        db.execute(
            "INSERT INTO notification_acknowledgements VALUES ('workspace',?1,?2)",
            (id, target),
        )
        .unwrap();
        let (unknown, _) = seed_prepared_lifecycle(
            db,
            successor,
            key,
            "run:product:unknown",
            CONTENT,
            "original",
        );
        let unprepared = seed_lifecycle_decision(db, "run:product:unprepared");
        db.execute(
            "UPDATE worker_lifecycle_scan_offers SET run_cursor_json=?1 WHERE grant_id='live'",
            [r#"{"cursor":"synthetic"}"#],
        )
        .unwrap();
        delivery_ids = Some((unknown, unprepared));
    });
    let (unknown, unprepared) = delivery_ids.unwrap();
    assert!(
        fully_populated_rehearsal::Coverage::read(&archive)
            .unresolved()
            .is_empty()
    );
    drop(subject_store);
    let (db, connection) = config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    let (_fault_dir, fault, fault_id, _) = prepared_archive(
        &WorkerRef::new(WorkerId::parse("018f0000-0000-7000-8000-000000000001").unwrap()),
        &WorkerRef::new(WorkerId::parse("018f0000-0000-7000-8000-000000000002").unwrap()),
        &RuntimeIdentityMaterial::generate(RUNTIME)
            .unwrap()
            .public_key,
        "product-mismatched-ack",
        CONTENT,
        "original",
    );
    let sqlite = Connection::open(&fault).unwrap();
    sqlite
        .execute(
            "INSERT INTO notification_acknowledgements VALUES ('workspace',?1,'{}')",
            [&fault_id],
        )
        .unwrap();
    sqlite.close().unwrap();
    let invalid_source = sqlite_files(&fault);
    let refusal = product.import(&fault);
    let reason = String::from_utf8_lossy(&refusal.stderr);
    assert_eq!(refusal.status.code(), Some(1), "{reason}");
    assert!(
        reason.contains("indeterminate Worker lifecycle delivery acceptance"),
        "{reason}"
    );
    assert_eq!(sqlite_files(&fault), invalid_source);
    assert!(
        db.query_one("SELECT to_regnamespace('yoi_catalog') IS NULL", &[])
            .await
            .unwrap()
            .get::<_, bool>(0)
    );
    eprintln!(
        "Contradictory ACK rejected before target admission: {}",
        reason.trim()
    );

    product.bind_host(&root);
    let sqlite = Connection::open(&original).unwrap();
    sqlite.pragma_update(None, "journal_mode", "WAL").unwrap();
    sqlite.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
    sqlite
        .set_db_config(
            rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
            true,
        )
        .unwrap();
    sqlite.execute("UPDATE typed_tickets SET title=?1 WHERE workspace_id='workspace' AND ticket_id='ticket'", [WAL_TITLE]).unwrap();
    sqlite.close().unwrap();
    let before = sqlite_files(&original);
    let contains_title = |file: usize| {
        before[file]
            .as_ref()
            .unwrap()
            .0
            .windows(WAL_TITLE.len())
            .any(|w| w == WAL_TITLE.as_bytes())
    };
    assert!(!contains_title(0) && contains_title(1) && before[2].is_some());
    let output = product.import(&original);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("independently verified"), "{stdout}");
    eprintln!("Product --source: {}", stdout.trim());
    assert_eq!(sqlite_files(&original), before);

    let http = reqwest::Client::builder()
        .timeout(WAIT)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    for turn in 1..=2 {
        let mut child = product.command(&["serve", "--listen", "127.0.0.1:0"]);
        let address = child
            .wait_for_address("catalog listening on ", WAIT)
            .unwrap();
        let response = http
            .get(format!("http://{address}/api/w/workspace/tickets/T-2"))
            .bearer_auth(TOKEN)
            .send()
            .await
            .unwrap();
        let status = response.status();
        let body = response.text().await.unwrap();
        assert!(status.is_success(), "{status}: {body}");
        assert!(
            body.contains(WAL_TITLE) && body.contains("current body") && body.contains("ticket:-1"),
            "{body}"
        );
        let rows = db.query(
            "SELECT d.delivery_id, r.content, r.target_json, a.delivery_id IS NOT NULL, a.accepted_session_id, a.accepted_segment_id, s.input_event_id
             FROM yoi_catalog.notification_sources s
             JOIN yoi_catalog.notification_decisions d ON d.source_sequence=s.sequence
             LEFT JOIN yoi_catalog.worker_lifecycle_notification_requests r ON (r.workspace_id,r.delivery_id)=(d.workspace_id,d.delivery_id)
             LEFT JOIN yoi_catalog.worker_lifecycle_notification_acknowledgements a ON (a.workspace_id,a.delivery_id)=(d.workspace_id,d.delivery_id)
             WHERE s.role='worker_lifecycle'", &[],
        ).await.unwrap();
        assert_eq!(rows.len(), 3);
        for row in rows {
            let delivery: &str = row.get(0);
            assert_eq!(row.get::<_, &str>(6), delivery);
            let (request, ack) = if delivery == id {
                (true, true)
            } else if delivery == unknown {
                (true, false)
            } else {
                assert_eq!(delivery, unprepared);
                (false, false)
            };
            assert_eq!(row.get::<_, Option<&str>>(1), request.then_some(CONTENT));
            assert_eq!(
                row.get::<_, Option<&str>>(2),
                request.then_some(target.as_str())
            );
            assert_eq!(row.get::<_, bool>(3), ack);
            assert_eq!(row.get::<_, Option<&str>>(4), None);
            assert_eq!(row.get::<_, Option<&str>>(5), None);
        }
        let scan = db.query_one("SELECT last_offered,run_cursor_json,stop_after FROM yoi_catalog.worker_lifecycle_scan_offers WHERE grant_id='live'", &[]).await.unwrap();
        assert_eq!(
            (
                scan.get::<_, i64>(0),
                scan.get::<_, &str>(1),
                scan.get::<_, &str>(2)
            ),
            (7, r#"{"cursor":"synthetic"}"#, "before-checkpoint")
        );
        child.assert_running().unwrap();
        child.shutdown().unwrap();
        assert_eq!(sqlite_files(&original), before);
        eprintln!(
            "Product serve #{turn}: retained Ticket body/ID and WAL title over HTTP; 3 lifecycle decisions, 2 exact requests, 1 saved ACK, scan checkpoint unchanged"
        );
    }
    drop(db);
    driver.await.unwrap().unwrap();
    pg.stop();
    product.fixture.cleanup().unwrap();
}
