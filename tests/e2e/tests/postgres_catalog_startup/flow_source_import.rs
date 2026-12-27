//! Exercise existing Flow endpoints on ordinary SQLite and PostgreSQL Server
//! processes. The backup, import and verification run outside both listeners.

use rusqlite::backup::{Backup, StepResult};
use yoi_workspace_server::{SqliteWorkspaceStore, worker_source::PostgresCatalog};

use super::{
    CATALOG_ID, CatalogSelector, Client, NoTls, PgFixture, Product, StatusCode, Value, WAIT,
    WORKSPACES, fs, json,
    recovery::{Legacy, Listener, checked_sqlite, legacy_db},
    workspace_import::{
        bootstrap_owner, create_ticket, endpoint, membership_intent, ordinary_user,
        ticket_collection, workspace_intent,
    },
    workspace_json,
};

fn flow_input(text: &str) -> Value {
    json!({"path":"flows/coder-review.dcdl", "content": format!(r#"{{
        schema_version = 1; name = "coder-review"; initial = "done";
        states = {{ done = {{ instructions = "{text}"; terminal = true; }}; }};
    }}"#)})
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workspace_flow_source_and_retained_content_continue_after_sqlite_cutover() {
    let product = Product::with_selector(CatalogSelector::Product);
    let legacy = Legacy::new();
    let home = legacy.fixture.root().join("source-data");
    let source = legacy_db(&home);
    let owner = bootstrap_owner(&product, &legacy, &home);
    let token = owner["access_token"].as_str().unwrap();
    let (member, outsider) = {
        let store = SqliteWorkspaceStore::open(&source).unwrap();
        (
            ordinary_user(&store, super::workspace_import::MEMBER),
            ordinary_user(&store, "flow-import-outsider"),
        )
    };
    let http = Client::builder()
        .timeout(WAIT)
        .no_proxy()
        .retry(reqwest::retry::never())
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let old = legacy.serve(&product, &home, &http).await;
    let created = workspace_json(
        http.post(format!("{}{WORKSPACES}", old.url))
            .bearer_auth(token)
            .json(&workspace_intent()),
        StatusCode::CREATED,
    )
    .await;
    let id = created["workspace"]["workspace_id"].as_str().unwrap();
    let membership = workspace_json(
        http.post(format!("{}/api/w/{id}/members", old.url))
            .bearer_auth(token)
            .json(&membership_intent()),
        StatusCode::OK,
    )
    .await;
    assert_eq!(membership["account_id"], member.account);
    let ticket = create_ticket(
        &http,
        &ticket_collection(&old.url, id),
        token,
        "Before Flow import",
        "Retained Ticket",
        "open",
    )
    .await;
    assert_eq!(ticket["resource_key"], "T-1");
    let old_flows = format!("{}/api/w/{id}/flows", old.url);
    let first_input = flow_input("元の内容");
    let first = workspace_json(
        http.put(&old_flows).bearer_auth(token).json(&first_input),
        StatusCode::OK,
    )
    .await;
    let current = workspace_json(
        http.put(&old_flows)
            .bearer_auth(token)
            .json(&flow_input("現行の内容")),
        StatusCode::OK,
    )
    .await;
    assert_eq!(first["flow_id"], current["flow_id"]);
    assert_ne!(first["content_digest"], current["content_digest"]);
    old.fence(false).await;

    let archive = legacy.fixture.root().join("flow-archive.db");
    {
        let source = checked_sqlite(&source);
        let mut target = rusqlite::Connection::open(&archive).unwrap();
        assert!(matches!(
            Backup::new(&source, &mut target).unwrap().step(-1).unwrap(),
            StepResult::Done
        ));
        target
            .pragma_update(None, "journal_mode", "DELETE")
            .unwrap();
    }
    let before = fs::read(&archive).unwrap();
    let mut pg = PgFixture::start().await;
    let pg_config = pg.config();
    PostgresCatalog::import_synthetic_sqlite_workspace(&archive, endpoint(&pg_config))
        .await
        .unwrap();
    PostgresCatalog::verify_synthetic_sqlite_workspace(&archive, endpoint(&pg_config))
        .await
        .unwrap();
    assert_eq!(fs::read(&archive).unwrap(), before);
    fs::rename(&home, legacy.fixture.root().join("parked-data")).unwrap();
    fs::rename(&archive, legacy.fixture.root().join("parked-archive.db")).unwrap();
    let config = product.config("flow-import.toml", &pg_config, CATALOG_ID);

    let running = Listener::ready(product.serve(&config, false), &http).await;
    let saved = workspace_json(
        http.get(format!("{}/api/w/{id}/flows", running.url))
            .bearer_auth(&member.token),
        StatusCode::OK,
    )
    .await;
    assert_eq!(saved, json!([current]));
    running.fence(false).await;
    pg.restart().await;

    let restarted = Listener::ready(product.serve(&config, false), &http).await;
    let flows = format!("{}/api/w/{id}/flows", restarted.url);
    let resolution = || {
        http.post(format!("{flows}/resolve"))
            .bearer_auth(&member.token)
            .json(&json!({"selector":"workspace:coder-review"}))
    };
    let selected = workspace_json(resolution(), StatusCode::OK).await;
    assert_eq!(selected["flow_id"], current["flow_id"]);
    assert_eq!(selected["content_digest"], current["content_digest"]);
    assert_eq!(
        http.get(&flows)
            .bearer_auth(&outsider.token)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        http.put(&flows)
            .bearer_auth(&member.token)
            .json(&first_input)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    let restored = workspace_json(
        http.put(&flows).bearer_auth(token).json(&first_input),
        StatusCode::OK,
    )
    .await;
    for field in ["flow_id", "created_at", "content_digest", "content"] {
        assert_eq!(restored[field], first[field]);
    }
    assert_eq!(
        workspace_json(resolution(), StatusCode::OK).await["content_digest"],
        first["content_digest"]
    );
    let after = create_ticket(
        &http,
        &ticket_collection(&restarted.url, id),
        token,
        "After Flow import",
        "Next Ticket",
        "open",
    )
    .await;
    assert_eq!(after["resource_key"], "T-2");
    let (observer, connection) = pg_config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    assert_eq!(
        observer
            .query_one(
                "SELECT count(*) FROM yoi_catalog.flow_source_contents WHERE workspace_id=$1",
                &[&id]
            )
            .await
            .unwrap()
            .get::<_, i64>(0),
        2
    );
    drop(observer);
    driver.abort();
    restarted.fence(false).await;
    assert!(!source.exists());
    assert!(!archive.exists());
    pg.stop();
    product.finish();
    legacy.fixture.cleanup().unwrap();
}
