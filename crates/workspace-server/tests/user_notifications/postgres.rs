//! Production HTTP and WebSocket routes against an owned PostgreSQL catalog. Only
//! seed and fault/visibility controls bypass HTTP, in the private fixture database.

use std::{path::Path, time::Duration};

use axum::{body::Bytes, http::StatusCode};
use serde_json::Value;
use tokio::{net::TcpListener, sync::oneshot, task::JoinHandle, time::timeout};
use tokio_postgres::{Client, Config, NoTls, config::Host};
use yoi_workspace_server::{
    auth::token_hash,
    server::CatalogLaunch,
    worker_source::{CatalogEndpoint, OpenCatalog, PostgresCatalog},
};

use super::{AT, W, pg_fixture::PgFixture, test_token};

const LIMIT: Duration = Duration::from_secs(10);
pub(super) const BROWSER_ORIGIN: &str = "https://notifications.test.invalid";
pub(super) const OTHER_WORKSPACE: &str = "0197a949-4b6b-7f2a-9d9a-1f87e3a4c502";
const BROWSER_SESSION_ID: &str = "fixture-member-session";
const BROWSER_TOKEN: &str = "notification-test-browser-member";

pub(super) fn browser_cookie() -> String {
    format!("yoi_workspace_session={BROWSER_TOKEN}")
}

pub(super) struct Postgres {
    http: Option<HttpServer>,
    client: reqwest::Client,
    db: Client,
    _connection: super::Server,
    signing: tempfile::TempDir,
    fixture: PgFixture,
}

struct HttpServer {
    origin: String,
    shutdown: Option<oneshot::Sender<()>>,
    task: JoinHandle<yoi_workspace_server::Result<()>>,
}

impl HttpServer {
    async fn start(catalog: PostgresCatalog, signing: &Path, client: &reqwest::Client) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let (shutdown, stopped) = oneshot::channel();
        let launch = CatalogLaunch::postgres(catalog, signing.to_owned(), None)
            .with_browser_origins(&[BROWSER_ORIGIN.to_owned()])
            .unwrap();
        let server = Self {
            origin,
            shutdown: Some(shutdown),
            task: tokio::spawn(launch.serve(listener, async {
                let _ = stopped.await;
            })),
        };
        // The bound socket queues this read until catalog startup is ready.
        // Never make a mutation the readiness probe.
        assert_eq!(
            client
                .get(format!("{}/health", server.origin))
                .send()
                .await
                .expect("fixture HTTP server startup")
                .status(),
            StatusCode::OK,
        );
        server
    }

    async fn stop(mut self) {
        self.shutdown.take().unwrap().send(()).unwrap();
        timeout(LIMIT, &mut self.task)
            .await
            .expect("fixture HTTP server shutdown timed out")
            .unwrap()
            .unwrap();
    }
}

impl Drop for HttpServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn open_catalog(config: &Config, mode: OpenCatalog) -> PostgresCatalog {
    let [Host::Unix(socket_dir)] = config.get_hosts() else {
        panic!("expected the PostgreSQL fixture's private Unix socket");
    };
    PostgresCatalog::open(
        CatalogEndpoint {
            socket_dir,
            port: config.get_ports()[0],
            database: config.get_dbname().unwrap(),
            user: config.get_user().unwrap(),
            catalog_id: uuid::Uuid::from_u128(660),
        },
        mode,
    )
    .await
    .unwrap()
}

async fn seed(db: &mut Client) {
    let tx = db.transaction().await.unwrap();
    for id in ["owner", "member"] {
        tx.execute(
            "INSERT INTO accounts (account_id,kind,handle,display_name,created_at,updated_at)
             VALUES ($1,'user',$1,$1,$2,$2)",
            &[&id, &AT],
        )
        .await
        .unwrap();
        tx.execute(
            "INSERT INTO users (user_id,account_id,handle,display_name,created_at,updated_at)
             VALUES ($1,$1,$1,$1,$2,$2)",
            &[&id, &AT],
        )
        .await
        .unwrap();
        tx.execute(
            "INSERT INTO api_tokens (token_id,token_hash,user_id,label,created_at)
             VALUES ($1,$2,$1,'test',$3)",
            &[&id, &token_hash(&test_token(id)), &AT],
        )
        .await
        .unwrap();
    }
    tx.execute(
        "INSERT INTO browser_sessions (session_id,token_hash,user_id,created_at,expires_at)
         VALUES ($1,$2,'member',$3,'2099-01-01T00:00:00Z')",
        &[&BROWSER_SESSION_ID, &token_hash(BROWSER_TOKEN), &AT],
    )
    .await
    .unwrap();
    for (workspace, membership_key) in [
        (W, "test-membership"),
        (OTHER_WORKSPACE, "other-membership"),
    ] {
        tx.execute(
            "INSERT INTO workspaces (workspace_id,display_name,state,created_at,updated_at,owner_account_id)
             VALUES ($1,'Notifications','active',$2,$2,'owner')",
            &[&workspace, &AT],
        )
        .await
        .unwrap();
        tx.execute(
            "INSERT INTO workspace_members (workspace_id,account_id,membership_key)
             VALUES ($1,'member',$2)",
            &[&workspace, &membership_key],
        )
        .await
        .unwrap();
        tx.execute(
            "INSERT INTO workspace_resource_key_counters VALUES ($1,'ticket',1)",
            &[&workspace],
        )
        .await
        .unwrap();
    }
    tx.commit().await.unwrap();
}

impl Postgres {
    pub(super) async fn new() -> Self {
        let fixture = PgFixture::start().await;
        let config = fixture.config();
        let catalog = open_catalog(&config, OpenCatalog::InitializeEmpty).await;
        let (mut db, connection) = config.connect(NoTls).await.unwrap();
        let connection = super::Server(tokio::spawn(async {
            connection.await.expect("fixture observer connection");
        }));
        db.batch_execute("SET search_path = yoi_catalog,pg_temp")
            .await
            .unwrap();
        seed(&mut db).await;

        let signing = tempfile::tempdir().unwrap();
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(LIMIT)
            .build()
            .unwrap();
        let http = Some(HttpServer::start(catalog, signing.path(), &client).await);
        Self {
            http,
            client,
            db,
            _connection: connection,
            signing,
            fixture,
        }
    }

    pub(super) fn ws_url(&self, workspace: &str) -> String {
        let origin = &self.http.as_ref().unwrap().origin;
        let authority = origin.strip_prefix("http://").unwrap();
        format!("ws://{authority}/api/w/{workspace}/protocol/ws")
    }

    pub(super) async fn request(
        &self,
        token: Option<&str>,
        method: &str,
        path: &str,
        body: &Value,
    ) -> (StatusCode, Bytes) {
        let origin = &self.http.as_ref().unwrap().origin;
        let mut request = self
            .client
            .request(method.parse().unwrap(), format!("{origin}{path}"));
        if method == "POST" {
            request = request.json(body);
        }
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        let response = request.send().await.expect("fixture HTTP request");
        (response.status(), response.bytes().await.unwrap())
    }

    pub(super) async fn browser_request(
        &self,
        method: &str,
        path: &str,
        origin: Option<&str>,
        expected: StatusCode,
    ) -> Value {
        let base_url = &self.http.as_ref().unwrap().origin;
        let mut request = self
            .client
            .request(method.parse().unwrap(), format!("{base_url}{path}"))
            .header("cookie", browser_cookie());
        if let Some(origin) = origin {
            request = request.header("origin", origin);
        }
        if method == "POST" {
            request = request.json(&Value::Null);
        }
        let response = request.send().await.expect("fixture browser HTTP request");
        let status = response.status();
        let bytes = response.bytes().await.unwrap();
        assert_eq!(
            status,
            expected,
            "{method} {path}: {}",
            String::from_utf8_lossy(&bytes)
        );
        if status == StatusCode::OK {
            serde_json::from_slice(&bytes).unwrap()
        } else {
            Value::Null
        }
    }

    pub(super) async fn revoke_browser_session(&self) {
        let updated = self
            .db
            .execute(
                "UPDATE browser_sessions SET revoked_at=$1 WHERE session_id=$2 AND revoked_at IS NULL",
                &[&AT, &BROWSER_SESSION_ID],
            )
            .await
            .unwrap();
        assert_eq!(updated, 1);
    }

    pub(super) async fn count(&self, query: &str) -> i64 {
        self.db.query_one(query, &[]).await.unwrap().get(0)
    }

    pub(super) async fn archive_post(&self, ticket: &str, event: &str) {
        let updated = self.db.execute(
            "UPDATE typed_ticket_events SET archived=TRUE WHERE workspace_id=$1 AND ticket_id=$2 AND event_ref=$3",
            &[&W, &ticket, &event],
        ).await.unwrap();
        assert_eq!(updated, 1);
    }

    pub(super) async fn revoke_member(&self) {
        let deleted = self
            .db
            .execute(
                "DELETE FROM workspace_members WHERE workspace_id=$1 AND account_id='member'",
                &[&W],
            )
            .await
            .unwrap();
        assert_eq!(deleted, 1);
    }

    pub(super) async fn inject_notification_failure(&self) -> StatusCode {
        // Reject the change-log insert, after the post and notification have
        // been staged. This constraint is scoped to the private fresh catalog.
        self.db
            .batch_execute(
                "ALTER TABLE user_notification_changes \
                 ADD CONSTRAINT fixture_reject_notification CHECK (FALSE)",
            )
            .await
            .unwrap();
        StatusCode::SERVICE_UNAVAILABLE
    }

    pub(super) async fn remove_notification_failure(&self) {
        self.db
            .batch_execute(
                "ALTER TABLE user_notification_changes DROP CONSTRAINT fixture_reject_notification",
            )
            .await
            .unwrap();
    }

    pub(super) async fn reopen(&mut self) {
        self.http.take().unwrap().stop().await;
        let catalog = open_catalog(&self.fixture.config(), OpenCatalog::Existing).await;
        self.http = Some(HttpServer::start(catalog, self.signing.path(), &self.client).await);
    }
}
