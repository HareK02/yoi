//! Real public bootstrap -> HTTP post -> SQLite -> personal HTTP/WS. No model,
//! Subject delivery or Runtime is replaced; User-only mentions need no execution.
use axum::{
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

const W: &str = "0197a949-4b6b-7f2a-9d9a-1f87e3a4c501";
const AT: &str = "2026-12-13T00:00:00Z";
struct Fixture {
    api: WorkspaceApi,
    path: PathBuf,
    owner: String,
    member: String,
    _root: tempfile::TempDir,
}
fn user(store: &SqliteWorkspaceStore, id: &str) -> String {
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
    let token = format!("notification-test-{id}");
    store
        .create_api_token(&ApiTokenRecord {
            token_id: id.into(),
            token_hash: yoi_workspace_server::auth::token_hash(&token),
            user_id: id.into(),
            label: "test".into(),
            created_at: AT.into(),
            expires_at: None,
            last_used_at: None,
            revoked_at: None,
        })
        .unwrap();
    token
}
impl Fixture {
    async fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("server.sqlite");
        let store = SqliteWorkspaceStore::open(&path).unwrap();
        let owner = user(&store, "owner");
        let member = user(&store, "member");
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
            api,
            path,
            owner,
            member,
            _root: root,
        }
    }
    fn conn(&self) -> Connection {
        let c = Connection::open(&self.path).unwrap();
        c.busy_timeout(Duration::from_secs(5)).unwrap();
        c
    }
    async fn request(
        &self,
        token: Option<&str>,
        method: &str,
        path: &str,
        body: Value,
        expected: StatusCode,
    ) -> Value {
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
        let response = build_router(self.api.clone()).oneshot(r).await.unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 2 * 1024 * 1024)
            .await
            .unwrap();
        assert_eq!(status, expected, "{}", String::from_utf8_lossy(&bytes));
        if expected == StatusCode::OK {
            serde_json::from_slice(&bytes).unwrap()
        } else {
            serde_json::from_slice(&bytes)
                .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()))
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
async fn socket_server(f: &Fixture) -> (String, Server) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let router = build_router(f.api.clone());
    (
        format!("ws://{address}/api/w/{W}/protocol/ws"),
        Server(tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        })),
    )
}
async fn next(s: &mut Socket) -> SubscriptionFramePayload {
    loop {
        let m = tokio::time::timeout(Duration::from_secs(5), s.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        if let Message::Text(t) = m {
            let f: SubscriptionFrame = serde_json::from_str(&t).unwrap();
            f.validate().unwrap();
            return f.payload;
        }
    }
}
async fn subscribe(url: &str, token: &str) -> Socket {
    let mut r = url.into_client_request().unwrap();
    r.headers_mut()
        .insert("authorization", format!("Bearer {token}").parse().unwrap());
    let (mut s, _) = connect_async(r).await.unwrap();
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn personal_post_feed_ws_exact_read_reconnect_and_current_visibility() {
    let f = Fixture::new().await;
    let ticket = f.ticket().await;
    let (url, _server) = socket_server(&f).await;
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
    println!(
        "USER_NOTIFICATION_HTTP_CONTRACT={}",
        json!({ "workspace_id": W, "feed": &first, "post": &post })
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(40), other.next())
            .await
            .is_err()
    );
    assert_eq!(f.post(&ticket, "one", StatusCode::OK).await, saved);
    assert!(
        tokio::time::timeout(Duration::from_millis(40), a.next())
            .await
            .is_err(),
        "replay has no WS fanout"
    );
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
        f.conn()
            .query_row("SELECT COUNT(*) FROM user_notification_changes", [], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap(),
        2
    );
    let read = f
        .feed(&format!(
            "?after={}",
            escape(first["sync_cursor"].as_str().unwrap())
        ))
        .await;
    assert_eq!(read["items"][0], r1);
    a.close(None).await.unwrap();
    b.close(None).await.unwrap();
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
            seen.insert(item["target"]["event_ref"].as_str().unwrap().to_owned());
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
    f.conn().execute("UPDATE typed_ticket_events SET archived=1 WHERE workspace_id=?1 AND ticket_id=?2 AND event_ref=?3",params![W,ticket,saved["event_ref"].as_str().unwrap()]).unwrap();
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
    f.conn()
        .execute(
            "DELETE FROM workspace_members WHERE workspace_id=?1 AND account_id='member'",
            [W],
        )
        .unwrap();
    f.request(
        Some(&f.member),
        "GET",
        &format!("/api/w/{W}/user-notifications"),
        Value::Null,
        StatusCode::FORBIDDEN,
    )
    .await;
    let closed = tokio::time::timeout(Duration::from_secs(5), resumed.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(closed, Message::Close(_)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn personal_rollback_auth_and_import_without_new_ws_fanout() {
    let f = Fixture::new().await;
    let ticket = f.ticket().await;
    let (url, _server) = socket_server(&f).await;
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
    f.conn().execute_batch("CREATE TRIGGER fail_notification BEFORE INSERT ON user_notifications BEGIN SELECT RAISE(ABORT,'injected rollback'); END;").unwrap();
    f.post(&ticket, "rollback", StatusCode::CONFLICT).await;
    assert_eq!(f.feed("").await["items"], json!([]));
    assert_eq!(
        f.conn()
            .query_row(
                "SELECT COUNT(*) FROM notification_sources WHERE role='conversation_user'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
        0
    );
    f.conn()
        .execute_batch("DROP TRIGGER fail_notification;")
        .unwrap();
    let post = f.post(&ticket, "rollback", StatusCode::OK).await;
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
    // Isolated historical fixture: remove only the new component and restore the
    // prior fresh-baseline receipt. The production store opener applies migration.
    f.conn().execute_batch("DROP TRIGGER user_notification_created; DROP TRIGGER user_notification_read_changed; DROP TRIGGER user_notification_identity_immutable; DROP TABLE user_notification_changes; DROP TABLE user_notifications; UPDATE __yoi_schema_migrations SET version=155 WHERE version=156;").unwrap();
    drop(SqliteWorkspaceStore::open(&f.path).unwrap());
    let imported = f.feed("").await;
    assert_eq!(imported["items"].as_array().unwrap().len(), 1);
    assert_eq!(
        imported["items"][0]["target"]["event_ref"],
        post["event_ref"]
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(40), socket.next())
            .await
            .is_err(),
        "migration never fans out"
    );
    f.post(&ticket, "rollback", StatusCode::OK).await;
    assert_eq!(f.feed("").await, imported);
    assert!(
        tokio::time::timeout(Duration::from_millis(40), socket.next())
            .await
            .is_err(),
        "post replay never fans out"
    );
}
