//! The importer runs offline. All result requests use the featureless product
//! with a newly registered Runtime and fresh proofs, never the validation router.

use reqwest::Method;
use rusqlite::params;
use yoi_workspace_server::worker_source::PostgresCatalog;

use super::{Fixture, Route, text};
use crate::{
    CATALOG_ID, CatalogSelector, Client, NoTls, PgFixture, Product, StatusCode, Value, WAIT, json,
    ready,
    recovery::Legacy,
    worker_authority::IsolatedWorkerRuntime,
    workspace_import::{
        endpoint, legacy_worker_fixture::stage_fixture_issuer,
        stop_and_archive_with_ticket_evidence,
    },
    workspace_json,
};

const MR: &str = "retained-mr";
const RESULT: &str = "retained-result";
const REF: &str = "f078c063a09d727dc0814710248efba7a25b7656";
const AT: &str = "2026-01-01T00:00:00+00:00";
const READ: &str = "ticket.implementation_result.read";
const WRITE: &str = "ticket.implementation_result.write";

fn report(operation_key: &str) -> Value {
    json!({"operation_key": operation_key, "kind": "result", "body": "Synthetic result",
        "merge_request": {"merge_request_id": MR, "subject_ref": REF}})
}

fn seed(db: &rusqlite::Connection, workspace: &str, ticket: &str) {
    db.execute(
        "INSERT INTO merge_requests (workspace_id,merge_request_id,repository_id,selector_from,selector_to,created_at,updated_at)
         SELECT workspace_id,?2,repository_id,'refs/heads/topic','refs/heads/main',?3,?3
         FROM repositories WHERE workspace_id=?1 AND repository_key='fixture'",
        params![workspace, MR, AT],
    ).unwrap();
    db.execute(
        "INSERT INTO merge_request_ticket_relations VALUES (?1,?2,?3,'implements',?4)",
        params![workspace, MR, ticket, AT],
    )
    .unwrap();
    db.execute(
        "INSERT INTO merge_request_source_observations
         (workspace_id,merge_request_id,subject_ref,observed_at) VALUES (?1,?2,?3,?4)",
        params![workspace, MR, REF, AT],
    )
    .unwrap();
    // A terminal MR is read as retained evidence. Never contact a Git provider
    // to refresh its source or target while proving historical result lookup.
    db.execute("UPDATE merge_requests SET state='{\"kind\":\"canceled\",\"from\":{\"kind\":\"implementation\"}}' WHERE workspace_id=?1 AND merge_request_id=?2",
        params![workspace, MR]).unwrap();
    let input = report("legacy-result-operation");
    db.execute("INSERT INTO ticket_implementation_results VALUES (?1,?2,?3,?4,'retired-runtime','retired-worker',?5,?6)",
        params![workspace, ticket, text(&input["operation_key"]), RESULT, input.to_string(), AT]).unwrap();
}

fn result_route<'a>(workspace: &'a str, result: Option<&str>) -> Route<'a> {
    let base = format!("/workspaces/{workspace}/tickets/T-1/implementation-results");
    match result {
        Some(id) => Route {
            workspace,
            operation: "ticket_implementation_result_get",
            method: Method::GET,
            path: format!("{base}/{id}"),
        },
        None => Route {
            workspace,
            operation: "ticket_implementation_result",
            method: Method::POST,
            path: base,
        },
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn product_signed_implementation_result_and_linked_mr_survive_sqlite_cutover() {
    let product = Product::with_selector(CatalogSelector::Product);
    let legacy = Legacy::new();
    let http = Client::builder()
        .timeout(WAIT)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .build()
        .unwrap();
    let source = stop_and_archive_with_ticket_evidence(&product, &legacy, &http, seed).await;
    let digest = source.archive_digest();
    let mut pg = PgFixture::start().await;
    let pg_config = pg.config();
    PostgresCatalog::import_synthetic_sqlite_workspace(&source.path, endpoint(&pg_config))
        .await
        .unwrap();
    PostgresCatalog::verify_synthetic_sqlite_workspace(&source.path, endpoint(&pg_config))
        .await
        .unwrap();
    assert_eq!(source.archive_digest(), digest);
    stage_fixture_issuer(&product, &legacy, &source);
    fs_remove_archives(&legacy, &source.path);

    let config = product.config("result-import.toml", &pg_config, CATALOG_ID);
    let (db, connection) = pg_config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    let first = product.serve(&config, false);
    let audience = ready(&first, &http).await;
    let workspace = &source.id;
    let runtime =
        IsolatedWorkerRuntime::launch(&db, workspace, &audience, false, None, |app| app).await;
    let registration = workspace_json(
        http.post(format!("{audience}/api/w/{workspace}/runtimes"))
            .bearer_auth(source.owner_token()).json(&json!({
                "endpoint": format!("http://{}", runtime.endpoint),
                "public_bundle":{"identity_id":runtime.runtime_key.identity_id,"public_key":runtime.runtime_key.public_key},
            })), StatusCode::CREATED,
    ).await;
    assert_eq!(registration["runtime_id"], runtime.runtime_key.identity_id);
    first.shutdown().unwrap();
    IsolatedWorkerRuntime::configure_endpoint(&config, "runtime_endpoint", runtime.endpoint);
    let account = db
        .query_one(
            "SELECT owner_account_id FROM yoi_catalog.workspaces WHERE workspace_id=$1",
            &[&workspace],
        )
        .await
        .unwrap()
        .get(0);
    let f = Fixture {
        db,
        http,
        audience,
        token: source.owner_token().into(),
        account,
        workspace: workspace.clone(),
        runtime: runtime.runtime_key.clone(),
    };
    f.db.batch_execute("SET statement_timeout = '5s'")
        .await
        .unwrap();
    let worker = f.registered_worker(&[READ, WRITE]).await;
    let limited = f.registered_worker(&["ticket.read"]).await;
    let serve = || {
        product.command(&[
            "serve",
            "--listen",
            f.audience.strip_prefix("http://").unwrap(),
            CatalogSelector::Product.flag(),
            config.to_str().unwrap(),
        ])
    };
    let server = serve();
    assert_eq!(ready(&server, &f.http).await, f.audience);
    let historical = result_route(workspace, Some(RESULT));
    f.signed(&limited, &historical, None, StatusCode::FORBIDDEN)
        .await;
    let retained = f.signed(&worker, &historical, None, StatusCode::OK).await;
    assert_eq!(retained["result_id"], RESULT);
    assert_eq!(retained["request"], report("legacy-result-operation"));
    assert_eq!(retained["created_at"], AT);
    let created = f
        .signed(
            &worker,
            &result_route(workspace, None),
            Some(&report("new-pg-operation")),
            StatusCode::OK,
        )
        .await;
    assert_ne!(created["result_id"], RESULT);
    assert_eq!(created["ticket_id"], retained["ticket_id"]);
    server.shutdown().unwrap();

    let restarted = serve();
    assert_eq!(ready(&restarted, &f.http).await, f.audience);
    assert_eq!(
        f.signed(&worker, &historical, None, StatusCode::OK).await,
        retained
    );
    assert_eq!(
        f.signed(
            &worker,
            &result_route(workspace, Some(text(&created["result_id"]))),
            None,
            StatusCode::OK
        )
        .await,
        created
    );
    let mr = workspace_json(
        f.http
            .get(format!(
                "{}/api/w/{workspace}/merge-requests/{MR}?view=summary",
                f.audience
            ))
            .bearer_auth(&f.token),
        StatusCode::OK,
    )
    .await;
    assert_eq!(mr["merge_request_id"], MR);
    assert_eq!(mr["linked_tickets"][0]["ticket_id"], retained["ticket_id"]);
    assert_eq!(mr["selector_from"], "refs/heads/topic");
    let settled = f.db.query_one("SELECT count(*) FROM yoi_catalog.ticket_implementation_results r
      JOIN yoi_catalog.notification_sources s ON (s.workspace_id,s.ticket_id,s.input_event_id)=(r.workspace_id,r.ticket_id,'implementation-result:'||r.result_id)
      JOIN yoi_catalog.notification_decisions d ON d.source_sequence=s.sequence
      WHERE r.workspace_id=$1 AND d.disposition='suppress' AND d.reason='no_recipient' AND d.purpose='result'", &[&workspace]).await.unwrap();
    assert_eq!(settled.get::<_, i64>(0), 2);
    restarted.shutdown().unwrap();
    runtime.finish().await;
    drop(f);
    driver.await.unwrap().unwrap();
    pg.stop();
    product.finish();
    legacy.fixture.cleanup().unwrap();
}

fn fs_remove_archives(legacy: &Legacy, archive: &std::path::Path) {
    assert!(!legacy.fixture.root().join("source-data").exists());
    let original = crate::recovery::legacy_db(&legacy.fixture.root().join("parked-data"));
    std::fs::remove_file(&original).unwrap();
    std::fs::remove_file(archive).unwrap();
    assert!(!original.exists() && !archive.exists());
}
