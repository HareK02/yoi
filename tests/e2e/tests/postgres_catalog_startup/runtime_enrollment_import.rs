//! Exercise enrollment maintenance and owner decisions in the PostgreSQL Server
//! after migrating a stopped SQLite product's enrollments and Ticket allocator.

use rusqlite::backup::{Backup, StepResult};
use server_api::{RuntimeEnrollmentDecision, RuntimeEnrollmentIntent, RuntimePublicIdentityBundle};
use worker_runtime::auth::RuntimeIdentityMaterial;
use yoi_workspace_server::{SqliteWorkspaceStore, worker_source::PostgresCatalog};

use super::{
    CATALOG_ID, CatalogSelector, Client, NoTls, PgFixture, Product, StatusCode, WAIT, WORKSPACES,
    fs, json,
    recovery::{Legacy, Listener, checked_sqlite, legacy_db},
    workspace_import::{
        bootstrap_owner, create_ticket, endpoint, ordinary_user, ticket_collection,
        workspace_intent,
    },
    workspace_json,
};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn imported_runtime_enrollment_decisions_continue_after_sqlite_cutover() {
    let product = Product::with_selector(CatalogSelector::Product);
    let legacy = Legacy::new();
    let home = legacy.fixture.root().join("source-data");
    let source = legacy_db(&home);
    let owner = bootstrap_owner(&product, &legacy, &home);
    let token = owner["access_token"].as_str().unwrap();
    let outsider = ordinary_user(
        &SqliteWorkspaceStore::open(&source).unwrap(),
        "enrollment-outsider",
    );
    let http = Client::builder()
        .timeout(WAIT)
        .no_proxy()
        .retry(reqwest::retry::never())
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
    let ticket = create_ticket(
        &http,
        &ticket_collection(&old.url, id),
        token,
        "Before enrollment import",
        "Ticket to retain",
        "open",
    )
    .await;
    assert_eq!(ticket["resource_key"], "T-1");
    let signer = workspace_json(
        http.get(format!(
            "{}/api/w/{id}/runtime-enrollment/identity",
            old.url
        )),
        StatusCode::OK,
    )
    .await;
    let key = signer["key_id"].as_str().unwrap();
    old.fence(false).await;

    // Use the old production store, while the old listener is stopped, for
    // deterministic pending/rejected fixtures without a remote Runtime callback.
    let (pending, rejected) = {
        let store = SqliteWorkspaceStore::open(&source).unwrap();
        let submit = |runtime| {
            let runtime = RuntimeIdentityMaterial::generate(runtime).unwrap();
            store
                .submit_runtime_enrollment(RuntimeEnrollmentIntent {
                    requested_at: chrono::Utc::now()
                        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                    workspace_id: id.into(),
                    workspace_key_id: key.into(),
                    public_bundle: RuntimePublicIdentityBundle {
                        identity_id: runtime.identity_id,
                        public_key: runtime.public_key,
                    },
                    endpoint: "http://127.0.0.1:1".into(),
                    display_name: None,
                })
                .unwrap()
        };
        let pending = submit("pending-runtime");
        let second = submit("rejected-runtime");
        let rejected = store
            .decide_runtime_enrollment(
                id,
                &second.enrollment_id,
                RuntimeEnrollmentDecision::Reject,
                owner["user"]["account_id"].as_str().unwrap(),
                None,
            )
            .unwrap();
        (pending, rejected)
    };

    let archive = legacy.fixture.root().join("enrollment-archive.db");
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
    let config = product.config("enrollment-import.toml", &pg_config, CATALOG_ID);

    let running = Listener::ready(product.serve(&config, false), &http).await;
    let path = format!("/api/w/{id}/runtime-enrollments");
    let saved = workspace_json(
        http.get(format!("{}{path}", running.url))
            .bearer_auth(token),
        StatusCode::OK,
    )
    .await;
    assert_eq!(saved["items"], json!([pending]));
    running.fence(false).await;
    pg.restart().await;

    let restarted = Listener::ready(product.serve(&config, false), &http).await;
    let url = format!("{}{path}", restarted.url);
    let decision = |enrollment_id: &str, token: &str, verb| {
        http.post(format!("{url}/{enrollment_id}/decision"))
            .bearer_auth(token)
            .json(&json!({"decision":verb}))
    };
    assert_eq!(
        decision(&pending.enrollment_id, &outsider.token, "reject")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        workspace_json(http.get(&url).bearer_auth(token), StatusCode::OK).await["items"],
        json!([pending])
    );
    // A terminal receipt answers the attempted opposite decision without
    // endpoint contact, signer material lookup, or new binding authority.
    assert_eq!(
        workspace_json(
            decision(&rejected.enrollment_id, token, "approve"),
            StatusCode::OK
        )
        .await,
        json!(rejected)
    );
    let settled = workspace_json(
        decision(&pending.enrollment_id, token, "reject"),
        StatusCode::OK,
    )
    .await;
    assert_eq!(settled["state"], "rejected");
    assert_eq!(settled["binding_current"], false);
    assert_eq!(settled["intent"], json!(pending.intent));
    assert_eq!(
        workspace_json(http.get(&url).bearer_auth(token), StatusCode::OK).await["items"],
        json!([])
    );
    let after = create_ticket(
        &http,
        &ticket_collection(&restarted.url, id),
        token,
        "After enrollment import",
        "Next Ticket",
        "open",
    )
    .await;
    assert_eq!(after["resource_key"], "T-2");
    let (observer, connection) = pg_config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    assert!(observer.query_one("SELECT NOT EXISTS (SELECT 1 FROM yoi_catalog.workspace_runtime_bindings WHERE workspace_id=$1 AND runtime_id IN ('pending-runtime','rejected-runtime'))", &[&id]).await.unwrap().get::<_,bool>(0));
    drop(observer);
    driver.abort();
    restarted.fence(false).await;
    assert!(!source.exists());
    assert!(!archive.exists());
    pg.stop();
    product.finish();
    legacy.fixture.cleanup().unwrap();
}
