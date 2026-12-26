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
struct ProjectionControl {
    archive: PathBuf,
    owner: Value,
    member: OrdinaryUser,
    outsider: OrdinaryUser,
    workspace: String,
    child: String,
    parent: String,
    active_tag: String,
    deleted_tag: String,
}

async fn projection_backup(product: &Product, legacy: &Legacy, http: &Client) -> ProjectionControl {
    let home = legacy.fixture.root().join("ticket-projection-control");
    let source = legacy_db(&home);
    let owner = bootstrap_owner(product, legacy, &home);
    let (member, outsider) = {
        let store = SqliteWorkspaceStore::open(&source).unwrap();
        (
            ordinary_user(&store, MEMBER),
            ordinary_user(&store, OUTSIDER),
        )
    };
    let server = legacy.serve(product, &home, http).await;
    let token = owner["access_token"].as_str().unwrap();
    let created = workspace_json(
        http.post(format!("{}{WORKSPACES}", server.url))
            .bearer_auth(token)
            .json(&workspace_intent()),
        StatusCode::CREATED,
    )
    .await;
    let workspace = created["workspace"]["workspace_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let membership = workspace_json(
        http.post(format!("{}/api/w/{workspace}/members", server.url))
            .bearer_auth(token)
            .json(&membership_intent()),
        StatusCode::OK,
    )
    .await;
    assert_eq!(membership["account_id"], member.account);
    let collection = ticket_collection(&server.url, &workspace);
    create_ticket(
        http,
        &collection,
        token,
        "Independent Ticket",
        "Projection control",
        "open",
    )
    .await;
    let child = create_ticket(
        http,
        &collection,
        token,
        "Metadata child",
        "Projection control",
        "open",
    )
    .await;
    let parent = create_ticket(
        http,
        &collection,
        token,
        "Metadata parent",
        "Projection control",
        "open",
    )
    .await;
    assert_eq!(child["resource_key"], "T-2");
    assert_eq!(parent["resource_key"], "T-3");
    workspace_json(
        http.post(format!("{collection}/T-2/relations"))
            .bearer_auth(token)
            .json(&json!({"kind":"depends_on","target":"T-3","note":"予行メモ"})),
        StatusCode::OK,
    )
    .await;

    // Use the SQLite writers for the metadata: projections by themselves
    // are not exact-replay evidence. Exercise tag delete fanout and no-ops.
    let tags = format!("{}/api/w/{workspace}/ticket-tags", server.url);
    let mutate_tag = |body: Value| http.post(&tags).bearer_auth(token).json(&body);
    let create = |key: &str| {
        mutate_tag(json!({"operation_key":key,"action":{"kind":"create","name":"予行"}}))
    };
    let id = |tag: Value| tag["id"].as_str().unwrap().to_owned();
    let prior = id(workspace_json(create("created-old"), StatusCode::OK).await);
    let set_tags = |ticket: &str, key: &str, expected: Value, desired: Value| {
        http.put(format!("{collection}/{ticket}/tags"))
            .bearer_auth(token)
            .json(&json!({"operation_key":key,"expected_tag_ids":expected,"tag_ids":desired}))
    };
    for (ticket, key) in [("T-2", "old-on-child"), ("T-3", "old-on-parent")] {
        workspace_json(
            set_tags(ticket, key, json!([]), json!([prior])),
            StatusCode::OK,
        )
        .await;
    }
    workspace_json(mutate_tag(json!({"operation_key":"deleted-old","action":{"kind":"delete","tag_id":prior,"expected_last_operation_key":"created-old"}})), StatusCode::OK).await;
    let current = id(workspace_json(create("created-new"), StatusCode::OK).await);
    workspace_json(
        set_tags("T-2", "new-on-child", json!([]), json!([current])),
        StatusCode::OK,
    )
    .await;
    workspace_json(
        set_tags("T-2", "new-no-op", json!([current]), json!([current])),
        StatusCode::OK,
    )
    .await;

    let set_parent = |ticket: &str, key: &str, target: Value, expected: Value| {
        http.put(format!("{collection}/{ticket}/parent"))
            .bearer_auth(token)
            .json(&json!({"operation_key":key,"parent":target,"expected":expected}))
    };
    let empty = json!({"parent_ticket_id":null,"last_operation_key":null});
    let linked = workspace_json(
        set_parent("T-3", "linked-before-unlink", json!("T-2"), empty.clone()),
        StatusCode::OK,
    )
    .await;
    let unlinked = workspace_json(
        set_parent(
            "T-3",
            "unlinked",
            Value::Null,
            linked["observation"].clone(),
        ),
        StatusCode::OK,
    )
    .await;
    let noop = workspace_json(
        set_parent(
            "T-3",
            "parent-no-op",
            Value::Null,
            unlinked["observation"].clone(),
        ),
        StatusCode::OK,
    )
    .await;
    assert_eq!(unlinked, noop);
    workspace_json(
        set_parent("T-2", "set-parent", json!("T-3"), empty),
        StatusCode::OK,
    )
    .await;
    let removed = create_ticket(
        http,
        &collection,
        token,
        "Removed leaf",
        "Projection control",
        "open",
    )
    .await;
    assert_eq!(removed["resource_key"], "T-4");
    workspace_json(
        set_tags("T-4", "removed-tag-set", json!([]), json!([current])),
        StatusCode::OK,
    )
    .await;
    let absent = json!({"parent_ticket_id":null,"last_operation_key":null});
    workspace_json(
        set_parent("T-4", "removed-parent-set", json!("T-3"), absent),
        StatusCode::OK,
    )
    .await;
    server.fence(false).await;

    // Model only the schema's cascade in this disposable source, not a
    // product Ticket deletion endpoint. Changed outbox and receipts survive;
    // events, tag links and the child-side parent projection do not.
    {
        let db = rusqlite::Connection::open(&source).unwrap();
        db.execute_batch("PRAGMA foreign_keys=ON").unwrap();
        let removed_id = removed["id"].as_str().unwrap();
        assert_eq!(
            db.execute(
                "DELETE FROM typed_tickets WHERE workspace_id=?1 AND ticket_id=?2",
                params![workspace, removed_id]
            )
            .unwrap(),
            1
        );
        let facts: (i64, i64, i64, bool) = db.query_row(
            "SELECT
               (SELECT count(*) FROM typed_ticket_event_attributes WHERE workspace_id=?1 AND key='operation_key' AND value='deleted-old'),
               (SELECT count(*) FROM typed_ticket_events WHERE workspace_id=?1 AND ticket_id=?2),
               (SELECT count(*) FROM workspace_tag_operations WHERE workspace_id=?1 AND operation_key='removed-tag-set')
                 + (SELECT count(*) FROM typed_ticket_parent_operations WHERE workspace_id=?1 AND operation_key='removed-parent-set'),
               EXISTS(SELECT 1 FROM typed_ticket_service_outbox WHERE workspace_id=?1 AND ticket_id=?2 AND event_type='changed')",
            params![workspace, removed_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        ).unwrap();
        assert_eq!(facts, (2, 0, 2, true));
    }
    let archive = legacy.fixture.root().join("ticket-projection.db");
    backup(&source, &archive, "ticket-projection.db");
    fs::rename(&home, legacy.fixture.root().join("parked-ticket-control")).unwrap();
    ProjectionControl {
        archive,
        owner,
        member,
        outsider,
        workspace,
        child: child["id"].as_str().unwrap().to_owned(),
        parent: parent["id"].as_str().unwrap().to_owned(),
        active_tag: current,
        deleted_tag: prior,
    }
}

async fn assert_metadata_reads(http: &Client, url: &str, source: &ProjectionControl) {
    let collection = ticket_collection(url, &source.workspace);
    let get = |key| {
        http.get(format!("{collection}/{key}"))
            .bearer_auth(&source.member.token)
    };
    eprintln!("Projection control: reading child detail");
    let detail = workspace_json(get("T-2"), StatusCode::OK).await;
    assert_eq!(detail["tags"].as_array().unwrap().len(), 1);
    assert_eq!(detail["tags"][0]["id"], source.active_tag);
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
    for (tag, expected) in [(&source.active_tag, 1), (&source.deleted_tag, 0)] {
        let page = workspace_json(http.post(format!("{collection}/query")).bearer_auth(&source.member.token)
            .json(&json!({"parent":{"kind":"parent","ticket":"T-3"},"tag_ids":[tag],"related_ticket_id":source.parent,"relation_kind":"depends_on"})), StatusCode::OK).await;
        let items = page["items"].as_array().unwrap();
        assert_eq!(items.len(), expected);
        if expected > 0 {
            assert_eq!(items[0]["id"], source.child);
        }
    }
    assert_denied_reads(http, &collection, "T-2", &source.outsider.token).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ticket_metadata_import_preserves_projections_and_receipt_history() {
    tokio::time::timeout(Duration::from_secs(120), async {
        let product = Product::new();
        let legacy = Legacy::new();
        let http = Client::builder().timeout(WAIT).no_proxy().redirect(reqwest::redirect::Policy::none()).retry(reqwest::retry::never()).build().unwrap();
        let raw = legacy_backup(&product, &legacy, &http).await;
        let raw_digest = Sha256::digest(fs::read(&raw).unwrap());
        let source = projection_backup(&product, &legacy, &http).await;
        let control = &source.archive;
        let control_digest = Sha256::digest(fs::read(control).unwrap());
        let mut cluster = PgFixture::start().await;
        let pg = cluster.config();
        let (observer, connection) = pg.connect(NoTls).await.unwrap();
        let driver = tokio::spawn(connection);

        // A distinct damaged specimen reaches the PG relation CHECK after the
        // importer has begun writing. The unknown kind must not be normalized.
        let fault = legacy.fixture.root().join("ticket-invalid-relation.db");
        fs::copy(control, &fault).unwrap();
        {
            let db = rusqlite::Connection::open(&fault).unwrap();
            assert_eq!(db.execute("UPDATE typed_ticket_relations SET kind='invalid-kind'", []).unwrap(), 1);
        }
        let error = PostgresCatalog::import_synthetic_sqlite_workspace(&fault, endpoint(&pg)).await.unwrap_err();
        assert!(matches!(error, yoi_workspace_server::Error::DbExecutorUnavailable));
        assert!(observer.query_one("SELECT to_regnamespace('yoi_catalog') IS NULL", &[]).await.unwrap().get::<_, bool>(0));
        eprintln!("Fault control: relation constraint rejected after inserts; catalog rolled back");

        PostgresCatalog::import_synthetic_sqlite_workspace(control, endpoint(&pg)).await.unwrap();
        PostgresCatalog::verify_synthetic_sqlite_workspace(control, endpoint(&pg)).await.unwrap();
        let error = PostgresCatalog::import_synthetic_sqlite_workspace(&raw, endpoint(&pg)).await.unwrap_err();
        assert!(error.to_string().contains("empty"));
        PostgresCatalog::verify_synthetic_sqlite_workspace(control, endpoint(&pg)).await.unwrap();
        let tombstone = observer.query_one("SELECT deleted,last_operation_key FROM yoi_catalog.workspace_tags WHERE tag_id=$1", &[&source.deleted_tag]).await.unwrap();
        assert_eq!((tombstone.get::<_, bool>(0), tombstone.get::<_, &str>(1)), (true, "deleted-old"));
        drop(observer);
        driver.await.unwrap().unwrap();
        eprintln!("Projection control: separate connection reconciled all rows and allocator; existing catalog preserved");

        let cfg = product.config("ticket-metadata.toml", &pg, CATALOG_ID);
        for restart in [false, true] {
            let pg_server = Listener::ready(product.serve(&cfg, false), &http).await;
            assert_metadata_reads(&http, &pg_server.url, &source).await;
            if restart {
                let created = workspace_json(http.post(ticket_collection(&pg_server.url, &source.workspace))
                     .bearer_auth(source.owner["access_token"].as_str().unwrap())
                    .json(&json!({"title":"Next allocation","body":"Synthetic","kind":"task",
                        "priority":"P2","workflow_state":"open","labels":[],"risk_flags":[],"targets":[]})),
                    StatusCode::OK).await;
                assert_eq!(created["resource_key"], "T-5");
            }
            pg_server.fence(false).await;
        }
        assert_eq!(Sha256::digest(fs::read(&raw).unwrap()), raw_digest);
        assert_eq!(Sha256::digest(fs::read(control).unwrap()), control_digest);
        eprintln!("Projection control: PG Server restart preserved scoped search, references and next Ticket key");
        cluster.stop();
        product.finish();
        legacy.fixture.cleanup().unwrap();
    }).await.expect("Ticket metadata rehearsal deadline exceeded");
}
