//! HTTP/WS scenario for the `yoi-e2e` `postgres_catalog_startup` target. The
//! caller owns the normal Server child, isolated PostgreSQL and SQLite barrier.
//! Only the provider peer is synthetic; no grant or connection rows are seeded.

use super::{CATALOG_ID, CatalogSelector, PgFixture, Product, WORKSPACES, ready, workspace_json};
use serde_json::json;
use std::{ops::AsyncFnOnce, time::Duration};

use futures::{SinkExt, StreamExt};
use reqwest::{Client, RequestBuilder, Response, StatusCode};
use server_api::{
    ExternalWorkdirConnectionClosedReason, ExternalWorkdirGrantCreateRequest,
    ExternalWorkdirGrantResponse, ExternalWorkdirPermissions, RepositoryApiError,
    WorkdirManagementApiError,
};
use tokio::{net::TcpStream, time::timeout};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async,
    tungstenite::{Message, client::IntoClientRequest, http::Request},
};
use workdir::{
    BoundedReadLimits, Workdir, WorkdirSessionCapabilities,
    external::{
        EXTERNAL_WORKDIR_SESSION_KEY_HEADER, ExternalProviderInstanceId, ExternalWorkdirGrantId,
        ExternalWorkdirProtocolVersion, ExternalWorkdirProviderFrame,
        ExternalWorkdirProviderMessage, ExternalWorkdirProviderRegistration,
        ExternalWorkdirServerFrame, ExternalWorkdirServerMessage,
    },
    management_failure::{
        WorkdirManagementFailure, WorkdirManagementOperation as Op,
        WorkdirManagementReason as Reason,
    },
};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_selection_external_workdir_registers_reconnects_and_retires() {
    let mut pg = PgFixture::start().await;
    let pg_config = pg.config();
    let product = Product::with_selector(CatalogSelector::Product);
    let config = product.config("external-lifecycle.toml", &pg_config, CATALOG_ID);
    let http = Client::builder().timeout(WAIT).no_proxy().build().unwrap();
    let server = product.serve(&config, true);
    let url = ready(&server, &http).await;
    let owner = product.hosting_admin(&config, "external-lifecycle-owner");
    let account = owner["user"]["account_id"].as_str().unwrap().to_owned();
    let owner = owner["access_token"].as_str().unwrap();
    let member = product.hosting_admin(&config, "external-lifecycle-member");
    let member = member["access_token"].as_str().unwrap();
    let workspace = workspace_json(
        http.post(format!("{url}{WORKSPACES}")).bearer_auth(owner)
            .json(&json!({"operation_key":"external-lifecycle-workspace","display_name":"External lifecycle"})),
        StatusCode::CREATED,
    ).await;
    let workspace = workspace["workspace"]["workspace_id"].as_str().unwrap();
    workspace_json(
        http.post(format!("{url}/api/w/{workspace}/members")).bearer_auth(owner)
            .json(&json!({"operation_key":"add-external-member","expected_membership_change_key":null,"account_handle":"external-lifecycle-member"})),
        StatusCode::OK,
    ).await;
    let mut restarted = None;
    let retired = pending_grant_reconnects_with_fresh_observations_and_retires(
        &http,
        &url,
        workspace,
        owner,
        member,
        async || {
            server.shutdown().unwrap();
            let server = product.serve(&config, false);
            let url = ready(&server, &http).await;
            restarted = Some(server);
            url
        },
    )
    .await;
    let (db, connection) = pg_config.connect(tokio_postgres::NoTls).await.unwrap();
    let connection = tokio::spawn(connection);
    let rows = db
        .query(
            "SELECT action, actor_key FROM yoi_catalog.audit_events
         WHERE workspace_id=$1 AND target_kind='external_workdir_grant' AND target_id=$2
         ORDER BY created_at, audit_event_id",
            &[&workspace, &retired.grant_id],
        )
        .await
        .unwrap();
    let actions: Vec<_> = rows
        .iter()
        .map(|row| {
            assert_eq!(row.get::<_, &str>(1), account);
            row.get::<_, &str>(0)
        })
        .collect();
    assert_eq!(
        actions,
        [
            "external_workdir_grant_created",
            "external_workdir_provider_connected",
            "external_workdir_provider_disconnected",
            "external_workdir_provider_connected",
            "external_workdir_provider_disconnected",
            "external_workdir_grant_revoked",
        ]
    );
    drop(db);
    connection.abort();
    restarted.unwrap().shutdown().unwrap();
    pg.stop();
    product.finish();
}

const WAIT: Duration = Duration::from_secs(8);
type ProviderSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// Exercise the normal provider route on the original, live cutover database.
#[cfg(all(
    target_os = "linux",
    feature = "postgres-catalog-validation",
    feature = "fixture-support"
))]
pub(super) async fn assert_cutover_provider_requires_fresh_db_identity(
    http: &Client,
    base: &str,
    workspace: &str,
    owner: &str,
    admin: &tokio_postgres::Config,
) {
    use super::drive_content::{GRANT_CUTOVER_IDENTITY, REVOKE_CUTOVER_IDENTITY};

    let (db, connection) = timeout(WAIT, admin.connect(tokio_postgres::NoTls))
        .await
        .expect("cutover fixture observer connection deadline")
        .unwrap();
    let connection = tokio::spawn(connection);
    let key = "c".repeat(64);
    let path = format!("{base}/api/w/{workspace}/external-workdir-grants");
    let pending = grant(
        http.post(&path)
            .bearer_auth(owner)
            .header(EXTERNAL_WORKDIR_SESSION_KEY_HEADER, key.as_str())
            .json(&ExternalWorkdirGrantCreateRequest {
                provider_instance_id: "drive-cutover-provider".into(),
                display_name: "Drive cutover provider".into(),
                ttl_seconds: Some(300),
                permissions: ExternalWorkdirPermissions::READ,
            }),
        StatusCode::CREATED,
    )
    .await;
    assert_eq!(pending.status, "pending");
    assert!(pending.connection_observations.is_empty());
    let endpoint = format!("{path}/{}", pending.grant_id);
    let get = || http.get(&endpoint).bearer_auth(owner);

    let mut denied = open_provider(&endpoint, owner, &key).await;
    // Upgrade has already warmed the ordinary pool. Only now remove EXECUTE,
    // before Register can make the product open its dedicated owner session.
    timeout(WAIT, async {
        db.batch_execute(REVOKE_CUTOVER_IDENTITY).await.unwrap();
        let can_read_identity: bool = db
            .query_one(
                "SELECT has_function_privilege('fixture_cutover', 'pg_catalog.pg_control_system()', 'EXECUTE')",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert!(!can_read_identity, "cutover role still has identity EXECUTE");
        register(&mut denied, &pending, pending.generation).await;
        let reply = read_message(&mut denied).await;
        // The activation path sends an empty Close. The missing-Register
        // deadline sends a reasoned Close; a dropped transport sends none.
        assert!(
            matches!(reply, Message::Close(None)),
            "expected activation refusal, not Registered or a protocol rejection: {reply:?}"
        );
    })
    .await
    .expect("post-upgrade registration refusal deadline");
    drop(denied);
    assert_eq!(
        grant(get(), StatusCode::OK).await,
        pending,
        "refusal must leave the grant pending at the original generation"
    );

    timeout(WAIT, db.batch_execute(GRANT_CUTOVER_IDENTITY))
        .await
        .expect("restore cutover EXECUTE deadline")
        .unwrap();
    let mut recovered = open_provider(&endpoint, owner, &key).await;
    timeout(WAIT, async {
        let existing_pids: Vec<i32> = db
            .query(
                "SELECT pid FROM pg_stat_activity
                 WHERE datname = current_database() AND usename = 'fixture_cutover'",
                &[],
            )
            .await
            .unwrap()
            .iter()
            .map(|row| row.get(0))
            .collect();
        assert!(!existing_pids.is_empty(), "upgrade should have a pooled session");
        register(&mut recovered, &pending, pending.generation).await;
        registered(&mut recovered, pending.generation).await;
        // The exact grant's session-level owner lock stays held while the
        // socket is live. Its backend must not be one that existed at upgrade.
        let provider_pid: i32 = db
            .query_one(
                "WITH owner_key AS (
                     SELECT hashtextextended(jsonb_build_array(
                         'yoi-external-provider-owner-v1'::text, $1::text, $2::text)::text, 0) AS key
                 )
                 SELECT l.pid FROM pg_locks l JOIN pg_stat_activity a ON a.pid = l.pid
                 CROSS JOIN owner_key k
                 WHERE a.datname = current_database() AND a.usename = 'fixture_cutover'
                   AND l.locktype = 'advisory' AND l.mode = 'ExclusiveLock' AND l.granted
                   AND l.objsubid = 1 AND l.classid::bigint = ((k.key >> 32) & 4294967295)
                   AND l.objid::bigint = (k.key & 4294967295)",
                &[&workspace, &pending.grant_id],
            )
            .await
            .expect("registered provider must hold its dedicated PostgreSQL owner lock")
            .get(0);
        assert!(
            !existing_pids.contains(&provider_pid),
            "registration reused PostgreSQL backend {provider_pid} from before Register"
        );
    })
    .await
    .expect("recovered registration and fresh-owner observation deadline");
    let online = grant(get(), StatusCode::OK).await;
    assert_eq!(online.status, "online");
    assert_eq!(online.generation, pending.generation);
    disconnect(&mut recovered).await;
    drop(db);
    connection.abort();
}

/// Use a fresh Workspace with real tokens for its owner and another member.
/// `restart` must stop the original child and return the ready URL of a normal
/// Server opened on the same isolated catalog, without initializing it again.
async fn pending_grant_reconnects_with_fresh_observations_and_retires(
    http: &Client,
    base: &str,
    workspace: &str,
    owner: &str,
    member: &str,
    restart: impl AsyncFnOnce() -> String,
) -> ExternalWorkdirGrantResponse {
    let key = "a".repeat(64);
    let create = ExternalWorkdirGrantCreateRequest {
        provider_instance_id: "pg-lifecycle-provider".into(),
        display_name: "External lifecycle".into(),
        ttl_seconds: Some(300),
        permissions: ExternalWorkdirPermissions::READ,
    };
    let path = format!("/api/w/{workspace}/external-workdir-grants");
    let post = || {
        http.post(format!("{base}{path}"))
            .header(EXTERNAL_WORKDIR_SESSION_KEY_HEADER, key.as_str())
            .json(&create)
    };
    let denied: RepositoryApiError = checked(post(), StatusCode::FORBIDDEN)
        .await
        .json()
        .await
        .expect("anonymous create must return an auth error");
    assert_eq!(
        denied.error,
        StatusCode::FORBIDDEN.canonical_reason().unwrap()
    );
    assert!(!denied.message.contains(&key));
    let pending = grant(post().bearer_auth(owner), StatusCode::CREATED).await;
    assert_eq!(pending.status, "pending");
    assert_eq!(pending.workspace_id, workspace);
    assert_eq!(pending.provider_instance_id, create.provider_instance_id);
    assert_eq!(pending.permissions, create.permissions);
    assert!(pending.connection_observations.is_empty());
    // Detached product (no Runtime selected): the read-only Workspace
    // inventory must already list the pending grant.
    let listed = workspace_json(
        http.get(format!("{base}/api/w/{workspace}/working-directories"))
            .bearer_auth(owner),
        StatusCode::OK,
    )
    .await;
    assert!(
        listed["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["working_directory_id"] == pending.working_directory_id),
        "pending grant missing from detached Workspace inventory: {listed}"
    );

    let base = restart().await;
    let endpoint = format!("{base}{path}/{}", pending.grant_id);
    let get = || http.get(&endpoint).bearer_auth(owner);
    let persisted = grant(get(), StatusCode::OK).await;
    assert_eq!(persisted, pending, "pending grant must survive a restart");

    for (token, session_key) in [(member, key.clone()), (owner, "b".repeat(64))] {
        refused_upgrade(
            http,
            &endpoint,
            token,
            &session_key,
            StatusCode::FORBIDDEN,
            Reason::GrantCreatorRequired,
        )
        .await;
    }
    assert_eq!(grant(get(), StatusCode::OK).await, pending);

    let mut first = open_provider(&endpoint, owner, &key).await;
    register(&mut first, &persisted, persisted.generation).await;
    registered(&mut first, persisted.generation).await;
    let online = grant(get(), StatusCode::OK).await;
    assert_eq!(online.status, "online");
    assert_eq!(online.generation, pending.generation);
    disconnect(&mut first).await;
    let offline = observed_disconnect(&get, online.generation).await;
    drop(first);

    let next_generation = offline.generation + 1;
    let mut successor = open_provider(&endpoint, owner, &key).await;
    // Complete this before the server's registration deadline so a timeout on
    // the stale socket cannot be mistaken for a generation rejection.
    timeout(WAIT, async {
        let mut stale = open_provider(&endpoint, owner, &key).await;
        register(&mut successor, &offline, next_generation).await;
        registered(&mut successor, next_generation).await;
        register(&mut stale, &offline, offline.generation).await;
        assert!(matches!(read_message(&mut stale).await, Message::Close(_)));
    })
    .await
    .expect("successor registration and stale connection rejection deadline");

    let current = grant(get(), StatusCode::OK).await;
    assert_eq!(current.status, "online");
    assert_eq!(current.generation, next_generation);
    assert_eq!(current.working_directory_id, pending.working_directory_id);
    assert!(
        current.connection_observations.is_empty(),
        "old disconnect evidence must not describe the successor"
    );
    disconnect(&mut successor).await;
    let last_offline = observed_disconnect(&get, next_generation).await;
    drop(successor);

    let revoked = grant(http.delete(&endpoint).bearer_auth(owner), StatusCode::OK).await;
    assert_eq!(revoked.status, "revoked");
    assert_eq!(revoked.cleanup_state, "completed");
    assert!(revoked.cleanup_failures.is_empty());
    assert_eq!(revoked.generation, next_generation);
    assert_eq!(revoked.working_directory_id, pending.working_directory_id);
    assert_eq!(
        revoked.connection_observations,
        last_offline.connection_observations
    );
    // Connect only sees live grants; GET must still resolve the retired receipt.
    refused_upgrade(
        http,
        &endpoint,
        owner,
        &key,
        StatusCode::BAD_REQUEST,
        Reason::GrantNotFound,
    )
    .await;
    assert_eq!(grant(get(), StatusCode::OK).await, revoked);
    // After retirement the detached Workspace inventory excludes the grant.
    let listed = workspace_json(
        http.get(format!("{base}/api/w/{workspace}/working-directories"))
            .bearer_auth(owner),
        StatusCode::OK,
    )
    .await;
    assert!(
        !listed["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["working_directory_id"] == revoked.working_directory_id),
        "retired grant still in detached Workspace inventory: {listed}"
    );
    revoked
}

#[track_caller]
fn checked(request: RequestBuilder, expected: StatusCode) -> impl Future<Output = Response> {
    let caller = std::panic::Location::caller();
    async move {
        let response = request.timeout(WAIT).send().await.expect("HTTP transport");
        assert_eq!(
            response.status(),
            expected,
            "unexpected HTTP status at {caller}"
        );
        response
    }
}

async fn grant(request: RequestBuilder, expected: StatusCode) -> ExternalWorkdirGrantResponse {
    checked(request, expected)
        .await
        .json()
        .await
        .expect("grant response")
}

async fn observed_disconnect(
    get: impl Fn() -> RequestBuilder,
    generation: u64,
) -> ExternalWorkdirGrantResponse {
    timeout(WAIT, async {
        loop {
            let current = grant(get(), StatusCode::OK).await;
            assert_eq!(current.generation, generation);
            if current.status == "offline" && !current.connection_observations.is_empty() {
                let [observation] = current.connection_observations.as_slice() else {
                    panic!("only the current connection's close should be visible");
                };
                assert_eq!(observation.grant_generation, generation);
                assert_eq!(observation.connection_generation, generation);
                assert_eq!(
                    observation.closed_reason,
                    Some(ExternalWorkdirConnectionClosedReason::PeerClosed)
                );
                return current;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("owner GET did not observe the provider disconnect")
}

fn upgrade_request(endpoint: &str, token: &str, key: &str) -> Request<()> {
    let base = endpoint
        .strip_prefix("http://")
        .expect("loopback HTTP fixture");
    let mut request = format!("ws://{base}/provider")
        .into_client_request()
        .unwrap();
    request
        .headers_mut()
        .insert("authorization", format!("Bearer {token}").parse().unwrap());
    request
        .headers_mut()
        .insert(EXTERNAL_WORKDIR_SESSION_KEY_HEADER, key.parse().unwrap());
    request
}

async fn refused_upgrade(
    http: &Client,
    endpoint: &str,
    token: &str,
    key: &str,
    status: StatusCode,
    reason: Reason,
) {
    // Read the full error body via HTTP; an upgrade client need not drain it.
    let response = checked(
        http.get(format!("{endpoint}/provider"))
            .headers(upgrade_request(endpoint, token, key).into_parts().0.headers),
        status,
    )
    .await;
    let content_type = response.headers()["content-type"]
        .to_str()
        .unwrap()
        .to_owned();
    let bytes = response.bytes().await.unwrap();
    let error = WorkdirManagementApiError::decode_received(status.as_u16(), &content_type, &bytes)
        .expect("provider upgrade rejection body");
    assert_eq!(
        error.details(),
        Some(&WorkdirManagementFailure {
            operation: Op::GrantConnect,
            reason
        })
    );
}

async fn open_provider(endpoint: &str, token: &str, key: &str) -> ProviderSocket {
    timeout(WAIT, connect_async(upgrade_request(endpoint, token, key)))
        .await
        .expect("provider upgrade deadline")
        .expect("provider upgrade failed")
        .0
}

async fn register(
    socket: &mut ProviderSocket,
    grant: &ExternalWorkdirGrantResponse,
    generation: u64,
) {
    let frame = ExternalWorkdirProviderFrame::current(ExternalWorkdirProviderMessage::Register {
        registration: ExternalWorkdirProviderRegistration {
            provider_instance_id: ExternalProviderInstanceId::new(
                grant.provider_instance_id.clone(),
            )
            .unwrap(),
            grant_id: ExternalWorkdirGrantId::new(grant.grant_id.clone()).unwrap(),
            workdir_id: Workdir::new(&grant.working_directory_id).id().clone(),
            generation,
            capabilities: WorkdirSessionCapabilities::READ_ONLY,
            read_limits: BoundedReadLimits::EXTERNAL_DEFAULT,
        },
    });
    timeout(
        WAIT,
        socket.send(Message::Text(serde_json::to_string(&frame).unwrap().into())),
    )
    .await
    .expect("provider registration send deadline")
    .expect("provider registration send");
}

async fn read_message(socket: &mut ProviderSocket) -> Message {
    timeout(WAIT, socket.next())
        .await
        .expect("provider receive deadline")
        .expect("provider socket closed without a frame")
        .expect("provider receive")
}

async fn registered(socket: &mut ProviderSocket, expected: u64) {
    let text = read_message(socket)
        .await
        .into_text()
        .expect("expected registration reply");
    let frame: ExternalWorkdirServerFrame = serde_json::from_str(&text).unwrap();
    assert_eq!(frame.version, ExternalWorkdirProtocolVersion::CURRENT);
    assert!(
        matches!(frame.message, ExternalWorkdirServerMessage::Registered { generation, .. } if generation == expected),
        "expected Registered for generation {expected}, got {:?}",
        frame.message
    );
}

async fn disconnect(socket: &mut ProviderSocket) {
    timeout(WAIT, socket.close(None))
        .await
        .expect("provider close deadline")
        .expect("provider close");
}
