//! Ticket classification is independent of the Drive import and placement.

use super::*;
use rusqlite::params;

#[path = "ticket_metadata_v13.rs"]
mod ticket_metadata_v13;

pub(super) fn backup(source: &Path, archive: &Path, evidence_name: &str) {
    let source = checked_sqlite(source);
    let mut target = rusqlite::Connection::open(archive).unwrap();
    assert!(matches!(
        Backup::new(&source, &mut target).unwrap().step(-1).unwrap(),
        StepResult::Done
    ));
    let mode: String = target
        .query_row("PRAGMA journal_mode=DELETE", [], |r| r.get(0))
        .unwrap();
    assert_eq!(mode, "delete");
    drop(target);
    if let Some(dir) = std::env::var_os("YOI_E2E_TICKET_IMPORT_EVIDENCE_DIR") {
        // Explicit opt-in, no overwrite; these are untouched synthetic backups.
        use std::os::unix::fs::OpenOptionsExt;
        let mut copy = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(PathBuf::from(dir).join(evidence_name))
            .unwrap();
        std::io::copy(&mut fs::File::open(archive).unwrap(), &mut copy).unwrap();
        copy.sync_all().unwrap();
    }
}

async fn legacy_backup(product: &Product, legacy: &Legacy, http: &Client) -> PathBuf {
    let home = legacy.fixture.root().join("ticket-source");
    let owner = bootstrap_owner(product, legacy, &home);
    let token = owner["access_token"].as_str().unwrap();
    let old = legacy.serve(product, &home, http).await;
    let created = workspace_json(
        http.post(format!("{}{WORKSPACES}", old.url))
            .bearer_auth(token)
            .json(&workspace_intent()),
        StatusCode::CREATED,
    )
    .await;
    let id = created["workspace"]["workspace_id"].as_str().unwrap();
    let collection = ticket_collection(&old.url, id);
    for title in [
        "Classification child",
        "Classification parent",
        "Detached child",
    ] {
        create_ticket(
            http,
            &collection,
            token,
            title,
            "Synthetic metadata",
            "open",
        )
        .await;
    }
    populate_metadata(http, &old.url, id, token).await;

    old.fence(false).await;
    let archive = legacy.fixture.root().join("ticket-raw.db");
    backup(&legacy_db(&home), &archive, "ticket-raw.db");
    let db = checked_sqlite(&archive);
    for (table, count) in [
        ("workspace_tags", 3),
        ("typed_ticket_tags", 1),
        ("typed_ticket_parent_links", 2),
        ("typed_ticket_relations", 1),
        ("workspace_tag_operations", 8),
        ("typed_ticket_parent_operations", 3),
    ] {
        assert_eq!(
            db.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            count,
            "{table}"
        );
    }
    archive
}

pub(super) async fn populate_metadata(http: &Client, url: &str, id: &str, token: &str) {
    let collection = ticket_collection(url, id);
    let tags = format!("{url}/api/w/{id}/ticket-tags");
    let make = |key: &str, name: &str| {
        http.post(&tags).bearer_auth(token).json(&json!({
            "operation_key":key,"action":{"kind":"create","name":name}
        }))
    };
    let prior = workspace_json(make("tag-old", "予行"), StatusCode::OK).await;
    let other = workspace_json(make("tag-other", "Other"), StatusCode::OK).await;
    let link = format!("{collection}/T-1/tags");
    let set = |key: &str, expected: Value, desired: Value| {
        http.put(&link)
            .bearer_auth(token)
            .json(&json!({"operation_key":key,"expected_tag_ids":expected,"tag_ids":desired}))
    };
    workspace_json(
        set("tag-both", json!([]), json!([other["id"], prior["id"]])),
        StatusCode::OK,
    )
    .await;
    workspace_json(
        set(
            "tag-detach",
            json!([prior["id"], other["id"]]),
            json!([prior["id"]]),
        ),
        StatusCode::OK,
    )
    .await;
    let removed = workspace_json(http.post(&tags).bearer_auth(token).json(&json!({
        "operation_key":"tag-delete","action":{"kind":"delete","tag_id":prior["id"],"expected_last_operation_key":"tag-old"}
    })), StatusCode::OK).await;
    assert_eq!(removed["deleted"], true);
    let recreated = workspace_json(make("tag-new", "予行"), StatusCode::OK).await;
    assert_ne!(prior["id"], recreated["id"]);
    let renamed = workspace_json(http.post(&tags).bearer_auth(token).json(&json!({
        "operation_key":"tag-rename","action":{"kind":"rename","tag_id":recreated["id"],"name":"予行済","expected_last_operation_key":"tag-new"}
    })), StatusCode::OK).await;
    assert_eq!(renamed["id"], recreated["id"]);
    workspace_json(
        set("tag-attach", json!([]), json!([recreated["id"]])),
        StatusCode::OK,
    )
    .await;
    let parent = |child: &str, key: &str, target: Value, expected: Value| {
        http.put(format!("{collection}/{child}/parent"))
            .bearer_auth(token)
            .json(&json!({"operation_key":key,"parent":target,"expected":expected}))
    };
    let initial = json!({"parent_ticket_id":null,"last_operation_key":null});
    workspace_json(
        parent("T-1", "link-child", json!("T-2"), initial.clone()),
        StatusCode::OK,
    )
    .await;
    let linked = workspace_json(
        parent("T-3", "link-then-detach", json!("T-2"), initial),
        StatusCode::OK,
    )
    .await;
    let detached = workspace_json(
        parent(
            "T-3",
            "unlink-child",
            Value::Null,
            linked["observation"].clone(),
        ),
        StatusCode::OK,
    )
    .await;
    assert_eq!(
        detached["observation"],
        json!({"parent_ticket_id":null,"last_operation_key":"unlink-child"})
    );
    let relation = format!("{collection}/T-1/relations");
    for kind in ["related", "depends_on"] {
        workspace_json(
            http.post(&relation)
                .bearer_auth(token)
                .json(&json!({"kind":kind,"target":"T-2","note":"予行メモ"})),
            StatusCode::OK,
        )
        .await;
    }
    workspace_json(
        http.delete(&relation)
            .bearer_auth(token)
            .json(&json!({"kind":"related","target":"T-2"})),
        StatusCode::OK,
    )
    .await;
}

// An independent control, not a filtered copy of the product backup. Never
// remove receipts from a product archive to bypass the schema admission check.
fn projection_backup(
    product: &Product,
    legacy: &Legacy,
) -> (PathBuf, Value, OrdinaryUser, OrdinaryUser) {
    let home = legacy.fixture.root().join("ticket-projection-control");
    let source = legacy_db(&home);
    let owner = bootstrap_owner(product, legacy, &home);
    let (member, outsider) = construct_control(&source, &owner);
    let db = rusqlite::Connection::open(&source).unwrap();
    db.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
    db.execute("INSERT INTO typed_tickets (workspace_id,ticket_id,slug,title,status,kind,priority,created_at,updated_at,workflow_state,workflow_state_explicit)
        VALUES (?1,'000000000000B','metadata-parent','Synthetic parent','open','task','P2',?2,?2,'open',1)", params![CONTROL_WS,"2025-01-02T03:04:05Z"]).unwrap();
    db.execute_batch(&format!("INSERT INTO workspace_resource_keys VALUES ('{CONTROL_WS}','ticket','000000000000B',3,'T-3','2025-01-02T03:04:05Z');
        INSERT INTO typed_ticket_events (workspace_id,ticket_id,event_index,event_ref,kind,author,at,body) VALUES
          ('{CONTROL_WS}','000000000000B',-1,'000000000000B:-1','comment','synthetic-author','2025-01-02T03:04:05Z','Synthetic parent initial post');
        INSERT INTO workspace_tags VALUES ('{CONTROL_WS}','old-tag','予行','予行','deleted-old',1), ('{CONTROL_WS}','new-tag','予行','予行','created-new',0);
        INSERT INTO typed_ticket_tags VALUES ('{CONTROL_WS}','{CONTROL_TICKET}','new-tag');
        INSERT INTO typed_ticket_parent_links VALUES ('{CONTROL_WS}','{CONTROL_TICKET}','000000000000B','set-parent'), ('{CONTROL_WS}','000000000000B',NULL,'unlinked');
        INSERT INTO typed_ticket_relations VALUES ('{CONTROL_WS}','{CONTROL_TICKET}','depends_on','000000000000B','予行メモ','synthetic-author','2025-01-02T03:04:05Z');")).unwrap();
    drop(db);
    let archive = legacy.fixture.root().join("ticket-projection.db");
    backup(&source, &archive, "ticket-projection.db");
    fs::rename(&home, legacy.fixture.root().join("parked-ticket-control")).unwrap();
    (archive, owner, member, outsider)
}

async fn assert_metadata_reads(
    http: &Client,
    url: &str,
    member: &OrdinaryUser,
    outsider: &OrdinaryUser,
) {
    let collection = ticket_collection(url, CONTROL_WS);
    let get = |key| {
        http.get(format!("{collection}/{key}"))
            .bearer_auth(&member.token)
    };
    eprintln!("Projection control: reading child detail");
    let detail = workspace_json(get("T-2"), StatusCode::OK).await;
    assert_eq!(detail["tags"].as_array().unwrap().len(), 1);
    assert_eq!(detail["tags"][0]["id"], "new-tag");
    assert_eq!(detail["parent_link"]["parent"]["resource_key"], "T-3");
    assert_eq!(
        detail["parent_link"]["observation"]["last_operation_key"],
        "set-parent"
    );
    assert_eq!(detail["relations"]["outgoing"][0]["kind"], "depends_on");
    assert_eq!(detail["relations"]["outgoing"][0]["note"], "予行メモ");
    eprintln!("Projection control: reading parent detail and incoming relation");
    let parent = workspace_json(get("T-3"), StatusCode::OK).await;
    assert_eq!(
        parent["parent_link"]["observation"],
        json!({"parent_ticket_id":null,"last_operation_key":"unlinked"})
    );
    assert_eq!(
        parent["relations"]["incoming"][0]["forward_kind"],
        "depends_on"
    );
    eprintln!("Projection control: querying parent, relation and tag filters");
    for (tag, expected) in [("new-tag", 1), ("old-tag", 0)] {
        let page = workspace_json(http.post(format!("{collection}/query")).bearer_auth(&member.token)
            .json(&json!({"parent":{"kind":"parent","ticket":"T-3"},"tag_ids":[tag],"related_ticket_id":"000000000000B","relation_kind":"depends_on"})), StatusCode::OK).await;
        let items = page["items"].as_array().unwrap();
        assert_eq!(items.len(), expected);
        if expected > 0 {
            assert_eq!(items[0]["id"], CONTROL_TICKET);
        }
    }
    assert_denied_reads(http, &collection, "T-2", &outsider.token).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ticket_metadata_import_preserves_projections_and_refuses_missing_receipt_storage() {
    tokio::time::timeout(Duration::from_secs(120), async {
        let product = Product::new();
        let legacy = Legacy::new();
        let http = Client::builder().timeout(WAIT).no_proxy().redirect(reqwest::redirect::Policy::none()).retry(reqwest::retry::never()).build().unwrap();
        let raw = legacy_backup(&product, &legacy, &http).await;
        let raw_digest = Sha256::digest(fs::read(&raw).unwrap());
        let (control, owner, member, outsider) = projection_backup(&product, &legacy);
        let control_digest = Sha256::digest(fs::read(&control).unwrap());
        let mut cluster = PgFixture::start().await;
        let pg = cluster.config();
        let (observer, connection) = pg.connect(NoTls).await.unwrap();
        let driver = tokio::spawn(connection);
        // Empty-catalog rejection for the saved receipt pair applies only
        // to the older catalog. The v13 tests own its new import path.
        if super::super::CURRENT_CATALOG_VERSION < 13 {
            let error = PostgresCatalog::import_synthetic_sqlite_workspace(&raw, endpoint(&pg)).await.unwrap_err();
            assert!(error.to_string().contains("Ticket operation receipt tables are not both installed"));
            assert!(observer.query_one("SELECT to_regnamespace('yoi_catalog') IS NULL", &[]).await.unwrap().get::<_, bool>(0));
            eprintln!("Raw backup: all six nonempty tables; missing receipt storage rejected and initialization rolled back");
        }

        // A distinct damaged specimen reaches the PG relation CHECK after the
        // importer has begun writing. The unknown kind must not be normalized.
        let fault = legacy.fixture.root().join("ticket-invalid-relation.db");
        fs::copy(&control, &fault).unwrap();
        {
            let db = rusqlite::Connection::open(&fault).unwrap();
            assert_eq!(db.execute("UPDATE typed_ticket_relations SET kind='invalid-kind'", []).unwrap(), 1);
        }
        let error = PostgresCatalog::import_synthetic_sqlite_workspace(&fault, endpoint(&pg)).await.unwrap_err();
        assert!(matches!(error, yoi_workspace_server::Error::DbExecutorUnavailable));
        assert!(observer.query_one("SELECT to_regnamespace('yoi_catalog') IS NULL", &[]).await.unwrap().get::<_, bool>(0));
        eprintln!("Fault control: relation constraint rejected after inserts; catalog rolled back");

        PostgresCatalog::import_synthetic_sqlite_workspace(&control, endpoint(&pg)).await.unwrap();
        PostgresCatalog::verify_synthetic_sqlite_workspace(&control, endpoint(&pg)).await.unwrap();
        let error = PostgresCatalog::import_synthetic_sqlite_workspace(&raw, endpoint(&pg)).await.unwrap_err();
        assert!(error.to_string().contains("empty"));
        PostgresCatalog::verify_synthetic_sqlite_workspace(&control, endpoint(&pg)).await.unwrap();
        let tombstone = observer.query_one("SELECT deleted,last_operation_key FROM yoi_catalog.workspace_tags WHERE tag_id='old-tag'", &[]).await.unwrap();
        assert_eq!((tombstone.get::<_, bool>(0), tombstone.get::<_, &str>(1)), (true, "deleted-old"));
        drop(observer);
        driver.await.unwrap().unwrap();
        eprintln!("Projection control: separate connection reconciled all rows and allocator; existing catalog preserved");

        let cfg = product.config("ticket-metadata.toml", &pg, CATALOG_ID);
        for restart in [false, true] {
            let pg_server = Listener::ready(product.serve(&cfg, false), &http).await;
            assert_metadata_reads(&http, &pg_server.url, &member, &outsider).await;
            if restart {
                let created = workspace_json(http.post(ticket_collection(&pg_server.url, CONTROL_WS))
                    .bearer_auth(owner["access_token"].as_str().unwrap())
                    .json(&json!({"title":"Next allocation","body":"Synthetic","kind":"task",
                        "priority":"P2","workflow_state":"open","labels":[],"risk_flags":[],"targets":[]})),
                    StatusCode::OK).await;
                assert_eq!(created["resource_key"], "T-5");
            }
            pg_server.fence(false).await;
        }
        assert_eq!(Sha256::digest(fs::read(&raw).unwrap()), raw_digest);
        assert_eq!(Sha256::digest(fs::read(&control).unwrap()), control_digest);
        eprintln!("Projection control: PG Server restart preserved scoped search, references and next Ticket key");
        cluster.stop();
        product.finish();
        legacy.fixture.cleanup().unwrap();
    }).await.expect("Ticket metadata rehearsal deadline exceeded");
}
