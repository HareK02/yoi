//! Legacy Ticket events and immutable edit facts survive an untouched Backup.

use super::*;
use ticket_metadata_import::backup;

const POST_V1: &str = "Original discussion 予行";
const POST_V2: &str = "Discussion edited in SQLite";
const POST_V3: &str = "Discussion edited after PostgreSQL restart";
const BODY_V2: &str = "Requirement edited in SQLite";
const PLAN: &str = "Legacy plan with ordered references";

struct History {
    workspace: String,
    id: String,
    key: String,
    token: String,
    initial_ref: String,
    post: Value,
    plan: Value,
    archive: PathBuf,
    related: Value,
    outsider_token: String,
}

fn text(value: &Value) -> &str {
    value
        .as_str()
        .expect("expected a string in synthetic Ticket response")
}

impl History {
    fn ticket_url(&self, url: &str) -> String {
        format!("{}/{}", ticket_collection(url, &self.workspace), self.key)
    }
}

async fn read_post(http: &Client, ticket: &str, token: &str, event: &str) -> Value {
    workspace_json(
        http.get(format!("{ticket}/posts/{event}"))
            .bearer_auth(token),
        StatusCode::OK,
    )
    .await
}

async fn patch_post(
    http: &Client,
    ticket: &str,
    token: &str,
    previous: &Value,
    body: &str,
) -> Value {
    workspace_json(
        http.patch(format!("{ticket}/posts/{}", text(&previous["event_ref"])))
            .bearer_auth(token)
            .json(&json!({"expected_body_digest":previous["body_digest"],"body":body})),
        StatusCode::OK,
    )
    .await
}

async fn legacy_history(product: &Product, legacy: &Legacy, http: &Client) -> History {
    let home = legacy.fixture.root().join("ticket-history-source");
    let owner = bootstrap_owner(product, legacy, &home);
    let token = text(&owner["access_token"]);
    let outsider = ordinary_user(
        &SqliteWorkspaceStore::open(&legacy_db(&home)).unwrap(),
        "ticket-history-outsider",
    );
    let old = legacy.serve(product, &home, http).await;
    let created = workspace_json(
        http.post(format!("{}{WORKSPACES}", old.url))
            .bearer_auth(token)
            .json(&workspace_intent()),
        StatusCode::CREATED,
    )
    .await;
    let workspace = text(&created["workspace"]["workspace_id"]);
    let collection = ticket_collection(&old.url, workspace);
    let ticket = create_ticket(
        http,
        &collection,
        token,
        "History source",
        "Original requirement",
        "open",
    )
    .await;
    let key = text(&ticket["resource_key"]);
    let url = format!("{collection}/{key}");
    let initial = workspace_json(http.get(&url).bearer_auth(token), StatusCode::OK).await;
    let initial_ref = text(&initial["initial_post"]["event_ref"]);
    let comment = workspace_json(
        http.post(format!("{url}/conversation-comments"))
            .bearer_auth(token)
            .json(
                &json!({"operation_key":"history-reply", "body":POST_V1, "reply_to":initial_ref}),
            ),
        StatusCode::OK,
    )
    .await;
    let post_ref = text(&comment["event_ref"]);
    assert_eq!(comment["reply_to"], initial_ref);

    let references = json!([
        {"kind":"post", "target":post_ref},
        {"kind":"post", "target":initial_ref}
    ]);
    let recorded = http
        .post(format!("{url}/thread-events"))
        .bearer_auth(token)
        .json(&json!({"kind":"plan","body":PLAN,"references":references}))
        .send()
        .await
        .unwrap();
    assert_eq!(recorded.status(), StatusCode::NO_CONTENT);

    workspace_json(
        http.patch(format!("{url}/item"))
            .bearer_auth(token)
            .json(&json!({"title":"Title-only history"})),
        StatusCode::OK,
    )
    .await;
    workspace_json(
        http.patch(format!("{url}/item"))
            .bearer_auth(token)
            .json(&json!({"body":BODY_V2, "targets":{"action":"clear"}})),
        StatusCode::OK,
    )
    .await;
    let before = read_post(http, &url, token, post_ref).await;
    assert_eq!(before["body"], POST_V1);
    patch_post(http, &url, token, &before, POST_V2).await;
    let post = read_post(http, &url, token, post_ref).await;
    assert_eq!(post["body"], POST_V2);
    assert_eq!(
        post["references"],
        json!([format!("reply_to:{initial_ref}")])
    );
    let (runtime_id, worker_id) = legacy_worker_fixture::LegacyWorkerFixture::create_participant(
        http, &old.url, workspace, token,
    )
    .await;
    workspace_json(
        http.post(format!("{url}/related-workers"))
            .bearer_auth(token)
            .json(&json!({"runtime_id":runtime_id,"worker_id":worker_id,
            "operation_key":"history-related-worker"})),
        StatusCode::OK,
    )
    .await;
    let detail = workspace_json(http.get(&url).bearer_auth(token), StatusCode::OK).await;
    let related = detail["related_workers"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["worker_id"] == worker_id)
        .unwrap()
        .clone();
    assert_eq!(
        related["provenance"]["operation_key"],
        "history-related-worker"
    );
    assert_eq!(related["worker_resource_key"], "W-1");
    assert_denied_reads(http, &collection, key, &outsider.token).await;
    assert_eq!(detail["initial_post"]["event_ref"], initial_ref);
    assert_eq!(detail["initial_post"]["body"], BODY_V2);
    let plan = detail["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|event| event["kind"] == "plan")
        .unwrap()
        .clone();
    assert_eq!(
        plan["references"],
        json!([format!("post:{post_ref}"), format!("post:{initial_ref}")])
    );

    old.fence(false).await;
    let archive = legacy.fixture.root().join("ticket-history.db");
    backup(&legacy_db(&home), &archive, "ticket-history.db");
    fs::rename(
        &home,
        legacy.fixture.root().join("parked-ticket-history-source"),
    )
    .unwrap();
    History {
        workspace: workspace.into(),
        id: text(&ticket["id"]).into(),
        key: key.into(),
        token: token.into(),
        initial_ref: initial_ref.into(),
        post,
        plan,
        archive,
        related,
        outsider_token: outsider.token,
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Change {
    id: String,
    kind: String,
    source: Option<String>,
    title: bool,
    body: bool,
    targets: bool,
}

fn sqlite_changes(source: &History) -> Vec<Change> {
    let db = checked_sqlite(&source.archive);
    let mut query = db.prepare("SELECT change_id,kind,source_event_ref,title_changed,body_changed,targets_changed
        FROM typed_ticket_content_changes WHERE workspace_id=?1 AND ticket_id=?2 ORDER BY change_id").unwrap();
    query
        .query_map([&source.workspace, &source.id], |r| {
            Ok(Change {
                id: r.get(0)?,
                kind: r.get(1)?,
                source: r.get(2)?,
                title: r.get(3)?,
                body: r.get(4)?,
                targets: r.get(5)?,
            })
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

async fn postgres_changes(db: &tokio_postgres::Client, source: &History) -> Vec<Change> {
    db.query("SELECT change_id,kind,source_event_ref,title_changed,body_changed,targets_changed
        FROM yoi_catalog.typed_ticket_content_changes WHERE workspace_id=$1 AND ticket_id=$2 ORDER BY change_id COLLATE \"C\"",
        &[&source.workspace, &source.id]).await.unwrap().iter().map(|r| Change {
            id:r.get(0), kind:r.get(1), source:r.get(2), title:r.get(3), body:r.get(4), targets:r.get(5),
        }).collect()
}

async fn assert_history_reads(http: &Client, url: &str, source: &History) {
    let ticket = source.ticket_url(url);
    let detail = workspace_json(http.get(&ticket).bearer_auth(&source.token), StatusCode::OK).await;
    assert_eq!(detail["id"], source.id);
    assert_eq!(detail["related_workers"]["items"], json!([source.related]));
    assert_denied_reads(
        http,
        &ticket_collection(url, &source.workspace),
        &source.key,
        &source.outsider_token,
    )
    .await;
    assert_eq!(detail["initial_post"]["event_ref"], source.initial_ref);
    assert_eq!(detail["initial_post"]["body"], BODY_V2);
    let plan = detail["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|event| event["event_ref"] == source.plan["event_ref"])
        .unwrap();
    assert_eq!(plan["references"], source.plan["references"]);
    let post = read_post(
        http,
        &ticket,
        &source.token,
        text(&source.post["event_ref"]),
    )
    .await;
    for field in [
        "event_ref",
        "references",
        "author",
        "at",
        "edited_by",
        "edited_at",
        "body",
        "body_digest",
    ] {
        assert_eq!(post[field], source.post[field], "{field}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn legacy_ticket_history_migrates_and_edits_continue_after_restart() {
    tokio::time::timeout(Duration::from_secs(110), async {
        let product = Product::new();
        let legacy = Legacy::new();
        let mut sqlite_product = Product::new();
        if let Some(bin) = std::env::var_os("YOI_E2E_TICKET_LEGACY_SERVER_BIN") {
            sqlite_product.binary = fs::canonicalize(bin).unwrap();
        }
        let http = Client::builder().timeout(WAIT).no_proxy().redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never()).build().unwrap();
        let source = legacy_history(&sqlite_product, &legacy, &http).await;
        let digest = Sha256::digest(fs::read(&source.archive).unwrap());
        let changes = sqlite_changes(&source);
        assert_eq!(changes.len(), 3);
        assert!(changes.iter().any(|r| r.kind=="content_edit" && r.title && !r.body && !r.targets && r.source.is_none()));
        assert!(changes.iter().any(|r| r.kind=="content_edit" && !r.title && r.body && r.targets && r.source.as_deref()==Some(&source.initial_ref)));
        let post_ref = text(&source.post["event_ref"]);
        assert!(changes.iter().any(|r| r.kind=="comment_edit" && !r.title && r.body && !r.targets && r.source.as_deref()==Some(post_ref)));
        eprintln!("SQLite product backup: ordered references, keyed reply, title-only and body/targets and comment edit facts");

        let mut fixture = PgFixture::start().await;
        let pg = fixture.config();
        PostgresCatalog::import_synthetic_sqlite_workspace(&source.archive, endpoint(&pg)).await.unwrap();
        PostgresCatalog::verify_synthetic_sqlite_workspace(&source.archive, endpoint(&pg)).await.unwrap();
        let (observer, connection) = pg.connect(NoTls).await.unwrap();
        let driver = tokio::spawn(connection);
        assert_eq!(postgres_changes(&observer, &source).await, changes);
        let legacy_receipt: (String,String,String) = checked_sqlite(&source.archive).query_row(
            "SELECT operation_key,input_json,source_context_json FROM typed_ticket_related_workers", [],
            |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?))).unwrap();
        let receipt = observer.query_one("SELECT operation_key,input_json,source_context_json FROM yoi_catalog.typed_ticket_related_workers", &[]).await.unwrap();
        assert_eq!((receipt.get(0),receipt.get(1),receipt.get(2)), legacy_receipt);
        assert_eq!(legacy_receipt.0, "history-related-worker");
        eprintln!("PostgreSQL import: independent transaction compared history and retained Worker receipt");

        let cfg = product.config("ticket-history-import.toml", &pg, CATALOG_ID);
        let first = Listener::ready(product.serve(&cfg, false), &http).await;
        assert_history_reads(&http, &first.url, &source).await;
        first.fence(false).await;
        let restarted = Listener::ready(product.serve(&cfg, false), &http).await;
        assert_history_reads(&http, &restarted.url, &source).await;
        let ticket = source.ticket_url(&restarted.url);
        let current_post = read_post(&http, &ticket, &source.token, post_ref).await;
        patch_post(&http, &ticket, &source.token, &current_post, POST_V3).await;
        let final_post = read_post(&http, &ticket, &source.token, post_ref).await;
        assert_eq!(final_post["event_ref"], post_ref);
        assert_eq!(final_post["body"], POST_V3);
        assert_eq!(final_post["references"], source.post["references"]);
        let mut after = postgres_changes(&observer, &source).await;
        let extra = after.iter().position(|row| !changes.iter().any(|legacy| legacy.id==row.id)).expect("new PG edit fact");
        let inserted = after.remove(extra);
        assert_eq!(after, changes);
        assert_eq!(inserted.kind, "comment_edit");
        assert_eq!(inserted.source.as_deref(), Some(post_ref));
        assert!(!inserted.title && inserted.body && !inserted.targets);
        eprintln!("PG Server restart and edit: old references and change facts intact, exact new edit fact appended");

        restarted.fence(false).await;
        drop(observer);
        driver.await.unwrap().unwrap();
        assert_eq!(Sha256::digest(fs::read(&source.archive).unwrap()), digest);
        fixture.stop();
        product.finish();
        sqlite_product.finish();
        legacy.fixture.cleanup().unwrap();
    }).await.expect("Ticket history rehearsal deadline exceeded");
}
