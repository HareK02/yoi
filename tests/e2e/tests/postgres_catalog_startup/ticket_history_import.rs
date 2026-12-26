//! Legacy Ticket events and immutable edit facts survive an untouched Backup.

use super::*;
use config_source::WorkspaceConfigSchemaBundle;
use feature_permissions::WorkspaceId;
use server_api::subject_policy::{SubjectPermissionPolicyAction, SubjectPermissionPolicyMutation};
use ticket_metadata_import::backup;
use yoi_workspace_server::{
    FeatureStorage,
    config_source::WorkspaceConfigSchemaProvider,
    policy_config::PermissionConfigSchemaProvider,
    subjektiv::{SubjectRole, SubjektivStore},
};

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
    recipient: String,
    recipient_token: String,
    read_receipt: Value,
    subject: Option<PlacedSubject>,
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

async fn mention(http: &Client, url: &str, token: &str, recipient: &str, key: &str) -> Value {
    workspace_json(
        http.post(format!("{url}/conversation-comments"))
            .bearer_auth(token)
            .json(
                &json!({"operation_key":key,"body":"Synthetic personal notification",
            "mentions":[{"kind":"user","account_id":recipient}]}),
            ),
        StatusCode::OK,
    )
    .await
}

// Keep the original catalog at this physical placement through comparison.
// The native Subject database belongs to the same Host but is not in the backup.
pub(super) struct PlacedSubject {
    pub(super) data_root: PathBuf,
    pub(super) catalog: PathBuf,
    pub(super) native: [SubjektivStore; 1],
    pub(super) removed: String,
    pub(super) removal_change: String,
    _storage: FeatureStorage,
}

fn seed_subject_after_fence(home: &Path, workspace: &str, account: &str) -> PlacedSubject {
    let data_root = home.canonicalize().unwrap().join("yoi");
    let catalog = legacy_db(home);
    let store = SqliteWorkspaceStore::open(&catalog).unwrap();
    let storage = FeatureStorage::for_server_database(&catalog).unwrap();
    let scope = storage.workspace(workspace).unwrap();
    let registration = SubjektivStore::register(&scope).unwrap();
    let native = SubjektivStore::open(&scope, &registration).unwrap();
    let role = SubjectRole::new("synthetic").unwrap();
    let active = native.create_subject(role.clone()).unwrap().id;
    let removed = native.create_subject(role).unwrap().id;
    let schema = WorkspaceConfigSchemaBundle::compose([PermissionConfigSchemaProvider
        .contribution()
        .unwrap()])
    .unwrap();
    store
        .ensure_workspace_config_materialized_with_schema(workspace, "2025-01-01T00:00:00Z", schema)
        .unwrap();
    let registry = worker::feature::permissions::builtin_permission_registry(
        WorkspaceId::parse(workspace).unwrap(),
    )
    .unwrap();
    let enroll = |subject: &str| {
        store
            .enroll_created_subject_policy(workspace, account, &native, subject, || {
                Ok(((), registry.host().clone()))
            })
            .unwrap()
            .unwrap()
    };
    enroll(&active);
    let initial = enroll(&removed);
    let identity = native.database_identity().unwrap();
    let removal = native
        .with_permission_authority_guard(&identity, |guard| {
            guard.require_subject(&removed)?;
            Ok(store
                .mutate_subject_permission_policy(
                    workspace,
                    account,
                    &removed,
                    &SubjectPermissionPolicyMutation {
                        operation_id: "mixed-subject-remove".into(),
                        expected_change_id: Some(initial.change_id),
                        action: SubjectPermissionPolicyAction::Remove,
                    },
                    registry.host(),
                )
                .unwrap())
        })
        .unwrap();
    assert!(removal.policy.is_none());
    PlacedSubject {
        data_root,
        catalog,
        native: [native],
        removed,
        removal_change: removal.change_id.unwrap(),
        _storage: storage,
    }
}

pub(super) async fn legacy_combined_archive(
    product: &Product,
    legacy: &Legacy,
    http: &Client,
) -> (PathBuf, PlacedSubject) {
    let history = legacy_history(product, legacy, http, true).await;
    (history.archive, history.subject.unwrap())
}

async fn legacy_history(
    product: &Product,
    legacy: &Legacy,
    http: &Client,
    include_metadata: bool,
) -> History {
    let home = legacy.fixture.root().join("ticket-history-source");
    let owner = bootstrap_owner(product, legacy, &home);
    let token = text(&owner["access_token"]);
    let outsider = ordinary_user(
        &SqliteWorkspaceStore::open(&legacy_db(&home)).unwrap(),
        "ticket-history-outsider",
    );
    let recipient = ordinary_user(
        &SqliteWorkspaceStore::open(&legacy_db(&home)).unwrap(),
        MEMBER,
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
    workspace_json(
        http.post(format!("{}/api/w/{workspace}/members", old.url))
            .bearer_auth(token)
            .json(&membership_intent()),
        StatusCode::OK,
    )
    .await;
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

    let first = mention(
        http,
        &url,
        token,
        &recipient.account,
        "sqlite-personal-first",
    )
    .await;
    let second = mention(
        http,
        &url,
        token,
        &recipient.account,
        "sqlite-personal-second",
    )
    .await;
    let inbox = format!("{}/api/w/{workspace}/user-notifications", old.url);
    let before = workspace_json(
        http.get(&inbox).bearer_auth(&recipient.token),
        StatusCode::OK,
    )
    .await;
    assert_eq!(before["items"].as_array().unwrap().len(), 2);
    assert_eq!(
        before["items"][0]["target"]["event_ref"],
        second["event_ref"]
    );
    assert_eq!(
        before["items"][1]["target"]["event_ref"],
        first["event_ref"]
    );
    assert!(before["items"][1]["read_at"].is_null());
    let other = workspace_json(http.get(&inbox).bearer_auth(token), StatusCode::OK).await;
    assert_eq!(other["items"], json!([]));
    let read_url = format!("{inbox}/{}/read", text(&before["items"][1]["id"]));
    denied(
        http.post(&read_url).bearer_auth(token),
        StatusCode::BAD_REQUEST,
    )
    .await;
    let read_receipt = workspace_json(
        http.post(&read_url).bearer_auth(&recipient.token),
        StatusCode::OK,
    )
    .await;
    assert_eq!(read_receipt["id"], "1");
    assert!(read_receipt["read_at"].is_string());
    let mut after = reqwest::Url::parse(&inbox).unwrap();
    after
        .query_pairs_mut()
        .append_pair("after", text(&before["sync_cursor"]));
    let incremental = workspace_json(
        http.get(after).bearer_auth(&recipient.token),
        StatusCode::OK,
    )
    .await;
    assert_eq!(incremental["items"], json!([read_receipt]));

    if include_metadata {
        for title in ["Classification parent", "Detached child"] {
            create_ticket(http, &collection, token, title, "Mixed history", "open").await;
        }
        ticket_metadata_import::populate_metadata(http, &old.url, workspace, token).await;
    }
    old.fence(false).await;
    // The product is stopped. Reuse its SQLite policy store for the synthetic
    // decisions, then finish all fixture writes before taking the backup.
    let subject = include_metadata
        .then(|| seed_subject_after_fence(&home, workspace, text(&owner["user"]["account_id"])));
    let name = if include_metadata {
        "ticket-combined.db"
    } else {
        "ticket-personal-notifications.db"
    };
    let archive = legacy.fixture.root().join(name);
    backup(&legacy_db(&home), &archive, name);
    if subject.is_none() {
        fs::rename(
            &home,
            legacy.fixture.root().join("parked-ticket-history-source"),
        )
        .unwrap();
    }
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
        recipient: recipient.account,
        recipient_token: recipient.token,
        read_receipt,
        subject,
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

async fn assert_personal_notifications_after_restart(
    http: &Client,
    url: &str,
    source: &History,
    db: &tokio_postgres::Client,
) {
    let read_at = text(&source.read_receipt["read_at"]);
    let histories = async || {
        db.query(
        "SELECT sequence,notification_id FROM yoi_catalog.user_notification_changes WHERE workspace_id=$1 AND account_id=$2 ORDER BY sequence",
        &[&source.workspace,&source.recipient],
    ).await.unwrap().iter().map(|r| (r.get::<_,i64>(0),r.get::<_,i64>(1))).collect::<Vec<_>>()
    };
    let rows = db.query("SELECT n.id,n.read_at,s.sequence,d.disposition
        FROM yoi_catalog.user_notifications n
        JOIN yoi_catalog.notification_sources s ON s.workspace_id=n.workspace_id AND s.input_event_id=n.source_event_id
        JOIN yoi_catalog.notification_decisions d ON d.source_sequence=s.sequence
        WHERE n.workspace_id=$1 AND n.account_id=$2 ORDER BY n.id", &[&source.workspace,&source.recipient]).await.unwrap();
    let joined = rows
        .iter()
        .map(|r| {
            (
                r.get::<_, i64>(0),
                r.get::<_, Option<String>>(1),
                r.get::<_, i64>(2),
                r.get::<_, &str>(3),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        joined,
        [
            (1, Some(read_at.to_owned()), 1, "deliver"),
            (2, None, 2, "deliver")
        ]
    );
    assert_eq!(histories().await, [(1, 1), (2, 2), (3, 1)]);
    let next = db.query_one("SELECT a.last_value,a.is_called,b.last_value,b.is_called FROM
        yoi_catalog.user_notifications_id_seq a CROSS JOIN yoi_catalog.user_notification_changes_sequence_seq b", &[]).await.unwrap();
    assert_eq!(
        (
            next.get::<_, i64>(0),
            next.get::<_, bool>(1),
            next.get::<_, i64>(2),
            next.get::<_, bool>(3)
        ),
        (3, false, 4, false)
    );

    // Exercise the regular notification API on the imported rows; keep the
    // independent connection for checking the saved history and allocator.
    let inbox = format!("{url}/api/w/{}/user-notifications", source.workspace);
    let feed = workspace_json(
        http.get(&inbox).bearer_auth(&source.recipient_token),
        StatusCode::OK,
    )
    .await;
    let items = feed["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["id"], "2");
    assert!(items[0]["read_at"].is_null());
    assert_eq!(items[1]["id"], "1");
    assert_eq!(items[1]["read_at"], read_at);
    let read = format!("{inbox}/2/read");
    denied(
        http.post(&read).bearer_auth(&source.token),
        StatusCode::BAD_REQUEST,
    )
    .await;
    let receipt = workspace_json(
        http.post(&read).bearer_auth(&source.recipient_token),
        StatusCode::OK,
    )
    .await;
    assert_eq!(receipt["id"], "2");
    let now = text(&receipt["read_at"]).to_owned();
    assert_eq!(histories().await, [(1, 1), (2, 2), (3, 1), (4, 2)]);
    let post = mention(
        http,
        &source.ticket_url(url),
        &source.token,
        &source.recipient,
        "pg-personal-new",
    )
    .await;
    let created = db
        .query_one(
            "SELECT n.id,n.target_json::jsonb->>'event_ref',s.sequence
        FROM yoi_catalog.user_notifications n JOIN yoi_catalog.notification_sources s
        ON s.workspace_id=n.workspace_id AND s.input_event_id=n.source_event_id
        WHERE n.workspace_id=$1 AND n.account_id=$2 AND n.read_at IS NULL",
            &[&source.workspace, &source.recipient],
        )
        .await
        .unwrap();
    assert_eq!(
        (
            created.get::<_, i64>(0),
            created.get::<_, &str>(1),
            created.get::<_, i64>(2)
        ),
        (3, text(&post["event_ref"]), 3)
    );
    assert_eq!(histories().await, [(1, 1), (2, 2), (3, 1), (4, 2), (5, 3)]);
    let receipts = db.query("SELECT read_at FROM yoi_catalog.user_notifications WHERE workspace_id=$1 AND account_id=$2 ORDER BY id", &[&source.workspace,&source.recipient]).await.unwrap();
    assert_eq!(
        receipts
            .iter()
            .map(|r| r.get::<_, Option<String>>(0))
            .collect::<Vec<_>>(),
        [Some(read_at.to_owned()), Some(now), None]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn legacy_ticket_history_and_personal_notifications_migrate_together() {
    tokio::time::timeout(Duration::from_secs(145), async {
        let product = Product::new();
        let legacy = Legacy::new();
        let mut sqlite_product = Product::new();
        if let Some(bin) = std::env::var_os("YOI_E2E_TICKET_LEGACY_SERVER_BIN") {
            sqlite_product.binary = fs::canonicalize(bin).unwrap();
        }
        let http = Client::builder().timeout(WAIT).no_proxy().redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never()).build().unwrap();
        let source = legacy_history(&sqlite_product, &legacy, &http, false).await;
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
        assert_personal_notifications_after_restart(&http, &restarted.url, &source, &observer).await;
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
