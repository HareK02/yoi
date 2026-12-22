//! Real catalog and HTTP routes for conversation posts and personal notifications.
//! Both catalogs exercise the production HTTP and WebSocket subscription routes.
//! User-only mentions need no Subject delivery or Runtime execution.
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use futures::{SinkExt, StreamExt};
use protocol::subscription::*;
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::{path::PathBuf, sync::Arc, time::Duration};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{Message, client::IntoClientRequest},
};
use tower::ServiceExt;
use yoi_workspace_server::store::{
    AccountRecord, ApiTokenRecord, UserRecord, WorkspaceBootstrapRecord,
};
use yoi_workspace_server::workspace_signing_identity::{
    FsWorkspaceSigningMaterialStore, WorkspaceSigningIdentityService,
    workspace_signing_material_root,
};
use yoi_workspace_server::{
    ControlPlaneStore, ServerConfig, SqliteWorkspaceStore, WorkspaceApi, WorkspaceRecord,
    build_router,
};

#[cfg(all(unix, feature = "postgres-catalog-validation"))]
#[path = "../src/worker_source/runtime_request/pg_fixture.rs"]
mod pg_fixture;
#[cfg(all(unix, feature = "postgres-catalog-validation"))]
#[path = "user_notifications/postgres.rs"]
mod postgres;

const W: &str = "0197a949-4b6b-7f2a-9d9a-1f87e3a4c501";
const AT: &str = "2026-12-13T00:00:00Z";

struct Fixture {
    backend: Backend,
    owner: String,
    member: String,
}

enum Backend {
    Sqlite(SqliteFixture),
    #[cfg(all(unix, feature = "postgres-catalog-validation"))]
    Postgres(postgres::Postgres),
}

struct SqliteFixture {
    router: Router,
    path: PathBuf,
    _root: tempfile::TempDir,
}

fn test_token(id: &str) -> String {
    format!("notification-test-{id}")
}

fn seed_sqlite_user(store: &SqliteWorkspaceStore, id: &str) {
    store
        .upsert_account(&AccountRecord {
            account_id: id.into(),
            kind: "user".into(),
            handle: id.into(),
            display_name: id.into(),
            created_at: AT.into(),
            updated_at: AT.into(),
        })
        .unwrap();
    store
        .upsert_user(&UserRecord {
            user_id: id.into(),
            account_id: id.into(),
            handle: id.into(),
            display_name: id.into(),
            created_at: AT.into(),
            updated_at: AT.into(),
        })
        .unwrap();
    store
        .create_api_token(&ApiTokenRecord {
            token_id: id.into(),
            token_hash: yoi_workspace_server::auth::token_hash(&test_token(id)),
            user_id: id.into(),
            label: "test".into(),
            created_at: AT.into(),
            expires_at: None,
            last_used_at: None,
            revoked_at: None,
        })
        .unwrap();
}

impl SqliteFixture {
    async fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("server.sqlite");
        let store = SqliteWorkspaceStore::open(&path).unwrap();
        seed_sqlite_user(&store, "owner");
        seed_sqlite_user(&store, "member");
        let workspace = WorkspaceRecord {
            workspace_id: W.into(),
            owner_account_id: "owner".into(),
            display_name: "Notifications".into(),
            state: "active".into(),
            created_at: AT.into(),
            updated_at: AT.into(),
        };
        let identities = WorkspaceSigningIdentityService::new(
            Arc::new(store.clone()),
            Arc::new(FsWorkspaceSigningMaterialStore::new(
                workspace_signing_material_root(&path),
            )),
        );
        let (identity, operation) = identities
            .prepare_workspace_creation("bootstrap", "bootstrap", W, "owner")
            .unwrap();
        store
            .create_workspace_bootstrap(
                &WorkspaceBootstrapRecord {
                    operation_key: "bootstrap".into(),
                    request_fingerprint: "bootstrap".into(),
                    workspace: workspace.clone(),
                    repository: None,
                },
                &identity,
                &operation,
            )
            .unwrap();
        Connection::open(&path).unwrap().execute("INSERT INTO workspace_members(workspace_id,account_id,membership_key) VALUES(?1,'member','test-membership')",[W]).unwrap();
        let mut config = ServerConfig::local_dev(root.path(), workspace);
        config.database_path = path.clone();
        config.data_root = root.path().join("data");
        config.embedded_runtime_store_root = root.path().join("runtime");
        config.backend_base_url = Some("http://127.0.0.1:9".into());
        let api = WorkspaceApi::new(config, Arc::new(store)).await.unwrap();
        Self {
            router: build_router(api),
            path,
            _root: root,
        }
    }

    fn conn(&self) -> Connection {
        let c = Connection::open(&self.path).unwrap();
        c.busy_timeout(Duration::from_secs(5)).unwrap();
        c
    }
}

impl Fixture {
    fn new(backend: Backend) -> Self {
        Self {
            backend,
            owner: test_token("owner"),
            member: test_token("member"),
        }
    }

    async fn socket_server(&self) -> (String, Option<Server>) {
        match &self.backend {
            Backend::Sqlite(sqlite) => {
                let (url, server) = socket_server(sqlite).await;
                (url, Some(server))
            }
            #[cfg(all(unix, feature = "postgres-catalog-validation"))]
            Backend::Postgres(postgres) => (postgres.ws_url(W), None),
        }
    }

    async fn request(
        &self,
        token: Option<&str>,
        method: &str,
        path: &str,
        body: Value,
        expected: StatusCode,
    ) -> Value {
        let (status, bytes) = match &self.backend {
            Backend::Sqlite(sqlite) => {
                let mut r = Request::builder()
                    .method(method)
                    .uri(path)
                    .header("content-type", "application/json");
                if let Some(token) = token {
                    r = r.header("authorization", format!("Bearer {token}"));
                }
                let r = r
                    .body(Body::from(serde_json::to_vec(&body).unwrap()))
                    .unwrap();
                let response = sqlite.router.clone().oneshot(r).await.unwrap();
                let status = response.status();
                let bytes = to_bytes(response.into_body(), 2 * 1024 * 1024)
                    .await
                    .unwrap();
                (status, bytes)
            }
            #[cfg(all(unix, feature = "postgres-catalog-validation"))]
            Backend::Postgres(postgres) => postgres.request(token, method, path, &body).await,
        };
        assert_eq!(
            status,
            expected,
            "{method} {path}: {}",
            String::from_utf8_lossy(&bytes)
        );
        if expected == StatusCode::OK {
            serde_json::from_slice(&bytes).unwrap()
        } else {
            serde_json::from_slice(&bytes)
                .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()))
        }
    }
    async fn count(&self, query: &str) -> i64 {
        match &self.backend {
            Backend::Sqlite(sqlite) => sqlite
                .conn()
                .query_row(query, [], |row| row.get(0))
                .unwrap(),
            #[cfg(all(unix, feature = "postgres-catalog-validation"))]
            Backend::Postgres(postgres) => postgres.count(query).await,
        }
    }

    async fn archive_post(&self, ticket: &str, event: &str) {
        match &self.backend {
            Backend::Sqlite(sqlite) => assert_eq!(
                sqlite.conn().execute(
                    "UPDATE typed_ticket_events SET archived=1 WHERE workspace_id=?1 AND ticket_id=?2 AND event_ref=?3",
                    params![W, ticket, event],
                ).unwrap(),
                1
            ),
            #[cfg(all(unix, feature = "postgres-catalog-validation"))]
            Backend::Postgres(postgres) => postgres.archive_post(ticket, event).await,
        }
    }

    async fn revoke_member(&self) {
        match &self.backend {
            Backend::Sqlite(sqlite) => assert_eq!(
                sqlite.conn().execute(
                    "DELETE FROM workspace_members WHERE workspace_id=?1 AND account_id='member'",
                    [W],
                ).unwrap(),
                1
            ),
            #[cfg(all(unix, feature = "postgres-catalog-validation"))]
            Backend::Postgres(postgres) => postgres.revoke_member().await,
        }
    }

    async fn inject_notification_failure(&self) -> StatusCode {
        match &self.backend {
            Backend::Sqlite(sqlite) => {
                sqlite
                    .conn()
                    .execute_batch(
                        "CREATE TRIGGER fail_notification BEFORE INSERT ON user_notifications
                     BEGIN SELECT RAISE(ABORT,'injected rollback'); END;",
                    )
                    .unwrap();
                StatusCode::CONFLICT
            }
            #[cfg(all(unix, feature = "postgres-catalog-validation"))]
            Backend::Postgres(postgres) => postgres.inject_notification_failure().await,
        }
    }

    async fn remove_notification_failure(&self) {
        match &self.backend {
            Backend::Sqlite(sqlite) => sqlite
                .conn()
                .execute_batch("DROP TRIGGER fail_notification;")
                .unwrap(),
            #[cfg(all(unix, feature = "postgres-catalog-validation"))]
            Backend::Postgres(postgres) => postgres.remove_notification_failure().await,
        }
    }

    async fn reopen_with_subscription(&mut self, socket: Socket) -> Socket {
        match &mut self.backend {
            Backend::Sqlite(sqlite) => {
                drop(SqliteWorkspaceStore::open(&sqlite.path).unwrap());
                socket
            }
            #[cfg(all(unix, feature = "postgres-catalog-validation"))]
            Backend::Postgres(postgres) => {
                // The production listener is restarted; its old socket cannot
                // be used to assert quiet on the new listener.
                drop(socket);
                postgres.reopen().await;
                subscribe(&postgres.ws_url(W), &self.member).await
            }
        }
    }

    async fn feed(&self, suffix: &str) -> Value {
        self.request(
            Some(&self.member),
            "GET",
            &format!("/api/w/{W}/user-notifications{suffix}"),
            Value::Null,
            StatusCode::OK,
        )
        .await
    }
    async fn ticket(&self) -> String {
        let ticket = self
            .request(
                Some(&self.owner),
                "POST",
                &format!("/api/w/{W}/tickets"),
                serde_json::to_value(ticket::NewTicket::new("Notification target")).unwrap(),
                StatusCode::OK,
            )
            .await;
        ticket["id"]
            .as_str()
            .or_else(|| ticket["ticket_id"].as_str())
            .expect("created ticket id")
            .into()
    }
    async fn post(&self, ticket: &str, key: &str, status: StatusCode) -> Value {
        self.request(Some(&self.owner),"POST",&format!("/api/w/{W}/tickets/{ticket}/conversation-comments"),json!({"operation_key":key,"body":"No copied preview","mentions":[{"kind":"user","account_id":"member"}]}),status).await
    }
}
fn escape(c: &str) -> String {
    url::form_urlencoded::byte_serialize(c.as_bytes()).collect()
}
type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;
struct Server(tokio::task::JoinHandle<()>);
impl Drop for Server {
    fn drop(&mut self) {
        self.0.abort();
    }
}
async fn socket_server(f: &SqliteFixture) -> (String, Server) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let router = f.router.clone();
    (
        format!("ws://{address}/api/w/{W}/protocol/ws"),
        Server(tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        })),
    )
}
const WS_LIMIT: Duration = Duration::from_secs(5);

async fn next(s: &mut Socket) -> SubscriptionFramePayload {
    tokio::time::timeout(WS_LIMIT, async {
        loop {
            if let Message::Text(t) = s.next().await.unwrap().unwrap() {
                let f: SubscriptionFrame = serde_json::from_str(&t).unwrap();
                f.validate().unwrap();
                return f.payload;
            }
        }
    })
    .await
    .expect("timed out waiting for a subscription frame")
}

async fn subscribe(url: &str, token: &str) -> Socket {
    let mut r = url.into_client_request().unwrap();
    r.headers_mut()
        .insert("authorization", format!("Bearer {token}").parse().unwrap());
    subscribe_request(r).await
}

async fn subscribe_request(r: tokio_tungstenite::tungstenite::http::Request<()>) -> Socket {
    let (mut s, _) = tokio::time::timeout(WS_LIMIT, connect_async(r))
        .await
        .expect("timed out connecting subscription socket")
        .unwrap();
    let f = SubscriptionFrame::new(SubscriptionFramePayload::Request(
        SubscriptionRequest::SubscribeEvents {
            request_id: SubscriptionRequestId::new("personal").unwrap(),
            selector: EventSubscriptionSelector::UserNotifications,
        },
    ));
    s.send(Message::Text(serde_json::to_string(&f).unwrap().into()))
        .await
        .unwrap();
    assert!(matches!(
        next(&mut s).await,
        SubscriptionFramePayload::Response(SubscriptionResponse::Subscribed {
            snapshot: SubscriptionSnapshot::UserNotifications,
            ..
        })
    ));
    s
}
async fn invalidated(s: &mut Socket) {
    assert!(matches!(
        next(s).await,
        SubscriptionFramePayload::Event(SubscriptionEvent::Event {
            payload: SubscriptionEventPayload::UserNotificationsChanged,
            ..
        })
    ));
}

async fn expect_quiet(s: &mut Socket, reason: &str) {
    if let Ok(message) = tokio::time::timeout(Duration::from_millis(40), s.next()).await {
        panic!("{reason}: unexpected message or disconnect: {message:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn personal_post_feed_ws_exact_read_reconnect_and_current_visibility() {
    personal_post_feed_paging_and_current_visibility(Fixture::new(Backend::Sqlite(
        SqliteFixture::new().await,
    )))
    .await;
}

#[cfg(all(unix, feature = "postgres-catalog-validation"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_personal_post_feed_paging_and_current_visibility() {
    personal_post_feed_paging_and_current_visibility(Fixture::new(Backend::Postgres(
        postgres::Postgres::new().await,
    )))
    .await;
}

#[cfg(all(unix, feature = "postgres-catalog-validation"))]
fn browser_ws_request(
    url: &str,
    origins: &[&str],
) -> tokio_tungstenite::tungstenite::http::Request<()> {
    let mut request = url.into_client_request().unwrap();
    request
        .headers_mut()
        .insert("cookie", postgres::browser_cookie().parse().unwrap());
    for origin in origins {
        request
            .headers_mut()
            .append("origin", origin.parse().unwrap());
    }
    request
}

#[cfg(all(unix, feature = "postgres-catalog-validation"))]
async fn expect_browser_ws_rejected(url: &str, origins: &[&str], expected: StatusCode) {
    let result = tokio::time::timeout(WS_LIMIT, connect_async(browser_ws_request(url, origins)))
        .await
        .expect("timed out waiting for handshake rejection");
    match result {
        Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
            assert_eq!(response.status().as_u16(), expected.as_u16(), "{origins:?}");
        }
        Err(error) => panic!("expected HTTP rejection for Origin {origins:?}: {error}"),
        Ok(_) => panic!("unexpected upgrade for Origin {origins:?}"),
    }
}

#[cfg(all(unix, feature = "postgres-catalog-validation"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_browser_personal_notifications_and_workspace_isolation() {
    use postgres::{BROWSER_ORIGIN, OTHER_WORKSPACE};

    let f = Fixture::new(Backend::Postgres(postgres::Postgres::new().await));
    let Backend::Postgres(pg) = &f.backend else {
        unreachable!();
    };
    let ticket = f.ticket().await;
    let url = pg.ws_url(W);
    for origins in [
        &[][..],
        &["https://unlisted.test.invalid"][..],
        &[BROWSER_ORIGIN, BROWSER_ORIGIN][..],
    ] {
        expect_browser_ws_rejected(&url, origins, StatusCode::FORBIDDEN).await;
    }
    let mut browser = subscribe_request(browser_ws_request(&url, &[BROWSER_ORIGIN])).await;
    // Use the same session on both sockets so only the workspace differs.
    let mut other_workspace = subscribe_request(browser_ws_request(
        &pg.ws_url(OTHER_WORKSPACE),
        &[BROWSER_ORIGIN],
    ))
    .await;

    let post = f.post(&ticket, "browser-mention", StatusCode::OK).await;
    invalidated(&mut browser).await;
    expect_quiet(
        &mut other_workspace,
        "a mention only invalidates its workspace",
    )
    .await;
    let feed_path = format!("/api/w/{W}/user-notifications");
    let mentions_path = format!("/api/w/{W}/ticket-mentions");
    let mentions = pg
        .browser_request("GET", &mentions_path, None, StatusCode::OK)
        .await;
    assert_eq!(mentions["workspace_id"], W);
    let mentions = mentions["items"].as_array().unwrap();
    assert_eq!(mentions.len(), 1);
    assert_eq!(mentions[0]["event_ref"], post["event_ref"]);
    let ticket_ref = mentions[0]["ticket_ref"].as_str().unwrap();
    assert!(ticket_ref.starts_with("T-"));
    let owner_mentions = f
        .request(
            Some(&f.owner),
            "GET",
            &mentions_path,
            Value::Null,
            StatusCode::OK,
        )
        .await;
    assert_eq!(owner_mentions["items"], json!([]));

    let feed = pg
        .browser_request("GET", &feed_path, None, StatusCode::OK)
        .await;
    let items = feed["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["target"]["event_ref"], post["event_ref"]);
    assert!(items[0]["read_at"].is_null());
    let read_path = format!("{feed_path}/{}/read", items[0]["id"].as_str().unwrap());
    pg.browser_request("POST", &read_path, None, StatusCode::FORBIDDEN)
        .await;
    expect_quiet(&mut browser, "mark-read without Origin must not fan out").await;
    assert!(f.feed("").await["items"][0]["read_at"].is_null());
    let read = pg
        .browser_request("POST", &read_path, Some(BROWSER_ORIGIN), StatusCode::OK)
        .await;
    assert!(read["read_at"].is_string());
    invalidated(&mut browser).await;
    expect_quiet(
        &mut other_workspace,
        "mark-read only invalidates its workspace",
    )
    .await;
    assert_eq!(f.feed("").await["items"], json!([read]));
    let other_feed = format!("/api/w/{OTHER_WORKSPACE}/user-notifications");
    assert_eq!(
        pg.browser_request("GET", &other_feed, None, StatusCode::OK)
            .await["items"],
        json!([])
    );

    f.archive_post(&ticket, post["event_ref"].as_str().unwrap())
        .await;
    for path in [&feed_path, &mentions_path] {
        assert_eq!(
            pg.browser_request("GET", path, None, StatusCode::OK).await["items"],
            json!([])
        );
    }
    pg.revoke_browser_session().await;
    pg.browser_request("GET", &feed_path, None, StatusCode::UNAUTHORIZED)
        .await;
    expect_browser_ws_rejected(&url, &[BROWSER_ORIGIN], StatusCode::UNAUTHORIZED).await;
    tokio::join!(
        expect_closed(&mut browser),
        expect_closed(&mut other_workspace)
    );
}

async fn personal_post_feed_paging_and_current_visibility(f: Fixture) {
    let ticket = f.ticket().await;
    let (url, _server) = f.socket_server().await;
    let mut a = subscribe(&url, &f.member).await;
    let mut b = subscribe(&url, &f.member).await;
    let mut other = subscribe(&url, &f.owner).await;
    let empty = f.feed("?limit=2").await;
    assert_eq!(empty["items"], json!([]));
    let saved = f.post(&ticket, "one", StatusCode::OK).await;
    invalidated(&mut a).await;
    invalidated(&mut b).await;
    let first = f
        .feed(&format!(
            "?after={}",
            escape(empty["sync_cursor"].as_str().unwrap())
        ))
        .await;
    assert_eq!(first["items"].as_array().unwrap().len(), 1);
    assert_eq!(first["items"][0]["target"]["event_ref"], saved["event_ref"]);
    assert!(first["items"][0]["read_at"].is_null());
    let post_path = format!(
        "/api/w/{W}/tickets/{ticket}/posts/{}",
        escape(saved["event_ref"].as_str().unwrap())
    );
    let post = f
        .request(
            Some(&f.member),
            "GET",
            &post_path,
            Value::Null,
            StatusCode::OK,
        )
        .await;
    assert_eq!(post["event_ref"], saved["event_ref"]);
    if matches!(&f.backend, Backend::Sqlite(_)) {
        // The SQLite browser contract harness consumes this synthetic snapshot.
        println!(
            "USER_NOTIFICATION_HTTP_CONTRACT={}",
            json!({ "workspace_id": W, "feed": &first, "post": &post })
        );
    }
    expect_quiet(&mut other, "only the recipient is invalidated").await;
    assert_eq!(f.post(&ticket, "one", StatusCode::OK).await, saved);
    expect_quiet(&mut a, "replay has no WS fanout").await;
    let id = first["items"][0]["id"].as_str().unwrap();
    let read_path = format!("/api/w/{W}/user-notifications/{id}/read");
    let (r1, r2) = tokio::join!(
        f.request(
            Some(&f.member),
            "POST",
            &read_path,
            Value::Null,
            StatusCode::OK
        ),
        f.request(
            Some(&f.member),
            "POST",
            &read_path,
            Value::Null,
            StatusCode::OK
        )
    );
    assert_eq!(r1, r2);
    assert!(r1["read_at"].is_string());
    invalidated(&mut a).await;
    invalidated(&mut b).await;
    assert_eq!(
        f.count("SELECT COUNT(*) FROM user_notification_changes")
            .await,
        2
    );
    let read = f
        .feed(&format!(
            "?after={}",
            escape(first["sync_cursor"].as_str().unwrap())
        ))
        .await;
    assert_eq!(read["items"], json!([r1]));
    for socket in [&mut a, &mut b] {
        socket.close(None).await.unwrap();
    }
    let mut expected = std::collections::HashSet::new();
    for i in 0..7 {
        let p = f
            .post(&ticket, &format!("offline-{i}"), StatusCode::OK)
            .await;
        expected.insert(p["event_ref"].as_str().unwrap().to_owned());
    }
    let mut resumed = subscribe(&url, &f.member).await;
    let mut after = read["sync_cursor"].as_str().unwrap().to_owned();
    let mut seen = std::collections::HashSet::new();
    let mut pages = 0;
    loop {
        let page = f.feed(&format!("?limit=2&after={}", escape(&after))).await;
        pages += 1;
        for item in page["items"].as_array().unwrap() {
            assert!(item["read_at"].is_null());
            assert!(seen.insert(item["target"]["event_ref"].as_str().unwrap().to_owned()));
        }
        if let Some(c) = page["next_cursor"].as_str() {
            after = c.into();
        } else {
            after = page["sync_cursor"].as_str().unwrap().into();
            break;
        }
        assert!(pages < 10);
    }
    assert_eq!(pages, 4);
    assert_eq!(seen, expected);
    assert_eq!(
        f.feed(&format!("?after={}", escape(&after))).await["items"],
        json!([])
    );
    // The existing mentions endpoint pages over source facts, not read receipts.
    // Use the same committed posts to cover the PG JSON projection and cursor.
    let mentions = format!("/api/w/{W}/ticket-mentions");
    let mention_page = |cursor: String| {
        let path = format!("{mentions}?limit=2{cursor}");
        let fixture = &f;
        async move {
            fixture
                .request(
                    Some(&fixture.member),
                    "GET",
                    &path,
                    Value::Null,
                    StatusCode::OK,
                )
                .await
        }
    };
    let initial = mention_page(String::new()).await;
    let next = initial["next_cursor"].as_str().unwrap();
    let next_suffix = format!("&cursor={}", escape(next));
    let continued = mention_page(next_suffix.clone()).await;
    let mut observed = std::collections::HashSet::new();
    for page in [&initial, &continued] {
        let items = page["items"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        for item in items {
            let event = item["event_ref"].as_str().unwrap();
            assert!(expected.contains(event));
            assert!(observed.insert(event));
        }
    }
    f.request(
        Some(&f.owner),
        "GET",
        &format!("{mentions}?limit=2{next_suffix}"),
        Value::Null,
        StatusCode::BAD_REQUEST,
    )
    .await;
    let latest = f.feed("?limit=2").await;
    let older = f
        .feed(&format!(
            "?limit=2&cursor={}",
            escape(latest["next_cursor"].as_str().unwrap())
        ))
        .await;
    assert_eq!(older["items"].as_array().unwrap().len(), 2);
    assert_ne!(latest["items"][0]["id"], older["items"][0]["id"]);
    f.request(
        Some(&f.owner),
        "POST",
        &read_path,
        Value::Null,
        StatusCode::BAD_REQUEST,
    )
    .await;
    f.archive_post(&ticket, saved["event_ref"].as_str().unwrap())
        .await;
    f.request(
        Some(&f.member),
        "POST",
        &read_path,
        Value::Null,
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert!(
        f.feed("").await["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|i| i["id"] != id)
    );
    let replayed_changes = f
        .feed(&format!(
            "?after={}",
            escape(empty["sync_cursor"].as_str().unwrap())
        ))
        .await;
    assert!(
        replayed_changes["removed_ids"]
            .as_array()
            .unwrap()
            .iter()
            .any(|removed| removed == id)
    );
    f.request(
        Some(&f.member),
        "GET",
        &post_path,
        Value::Null,
        StatusCode::NOT_FOUND,
    )
    .await;
    f.revoke_member().await;
    f.request(
        Some(&f.member),
        "GET",
        &format!("/api/w/{W}/user-notifications"),
        Value::Null,
        StatusCode::FORBIDDEN,
    )
    .await;
    expect_closed(&mut resumed).await;
}

async fn expect_closed(socket: &mut Socket) {
    let closed = tokio::time::timeout(WS_LIMIT, socket.next())
        .await
        .expect("timed out waiting for WebSocket close")
        .unwrap()
        .unwrap();
    assert!(matches!(closed, Message::Close(_)), "{closed:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn personal_rollback_auth_and_reopen_without_new_ws_fanout() {
    personal_rollback_auth_and_reopen(Fixture::new(Backend::Sqlite(SqliteFixture::new().await)))
        .await;
}

#[cfg(all(unix, feature = "postgres-catalog-validation"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_personal_rollback_auth_and_reopen() {
    personal_rollback_auth_and_reopen(Fixture::new(Backend::Postgres(
        postgres::Postgres::new().await,
    )))
    .await;
}

async fn personal_rollback_auth_and_reopen(mut f: Fixture) {
    let ticket = f.ticket().await;
    let (url, _server) = f.socket_server().await;
    let mut socket = subscribe(&url, &f.member).await;
    let feed_path = format!("/api/w/{W}/user-notifications");
    f.request(
        None,
        "GET",
        &feed_path,
        Value::Null,
        StatusCode::UNAUTHORIZED,
    )
    .await;
    let empty = f.feed("").await;
    let event_count = "SELECT COUNT(*) FROM typed_ticket_events";
    let before_events = f.count(event_count).await;
    let operation_receipts = "SELECT COUNT(*) FROM typed_ticket_event_attributes
                              WHERE key='operation_key' AND value IN ('rollback', 'after-rollback')";
    let expected_failure = f.inject_notification_failure().await;
    f.post(&ticket, "rollback", expected_failure).await;
    assert_eq!(f.feed("").await, empty);
    assert_eq!(f.count(event_count).await, before_events);
    assert_eq!(f.count(operation_receipts).await, 0);
    assert_eq!(
        f.count("SELECT COUNT(*) FROM notification_sources WHERE role='conversation_user'")
            .await,
        0
    );
    assert_eq!(f.count("SELECT COUNT(*) FROM user_notifications").await, 0);
    assert_eq!(
        f.count("SELECT COUNT(*) FROM user_notification_changes")
            .await,
        0
    );
    expect_quiet(&mut socket, "rollback never fans out").await;
    f.remove_notification_failure().await;

    // The failed request was observed and rollback verified by reads. Use a
    // different key for the next mutation, not a retry to infer the outcome.
    const SAVED_KEY: &str = "after-rollback";
    let post = f.post(&ticket, SAVED_KEY, StatusCode::OK).await;
    invalidated(&mut socket).await;
    let initial = f.feed("").await;
    f.request(
        Some(&f.owner),
        "GET",
        &format!(
            "{feed_path}?after={}",
            escape(initial["sync_cursor"].as_str().unwrap())
        ),
        Value::Null,
        StatusCode::BAD_REQUEST,
    )
    .await;
    f.request(
        Some(&f.member),
        "GET",
        "/api/w/other/user-notifications",
        Value::Null,
        StatusCode::NOT_FOUND,
    )
    .await;
    for suffix in ["?after=broken", "?limit=101", "?account_id=owner"] {
        f.request(
            Some(&f.member),
            "GET",
            &format!("{feed_path}{suffix}"),
            Value::Null,
            StatusCode::BAD_REQUEST,
        )
        .await;
    }
    let mut socket = f.reopen_with_subscription(socket).await;
    let reopened = f.feed("").await;
    assert_eq!(reopened, initial);
    assert_eq!(reopened["items"].as_array().unwrap().len(), 1);
    assert_eq!(
        reopened["items"][0]["target"]["event_ref"],
        post["event_ref"]
    );
    expect_quiet(&mut socket, "reopen never fans out").await;
    // An exact replay of a known success checks the durable receipt contract.
    assert_eq!(f.post(&ticket, SAVED_KEY, StatusCode::OK).await, post);
    assert_eq!(f.feed("").await, reopened);
    expect_quiet(&mut socket, "post replay never fans out").await;
}
