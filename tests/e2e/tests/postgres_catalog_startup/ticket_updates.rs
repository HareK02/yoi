use std::{path::PathBuf, time::Duration};

use reqwest::Method;
use tokio::{task::JoinHandle, time};

use super::{
    CATALOG_ID, Client, NoTls, PgFixture, Product, ProductCliProcess, RequestBuilder, StatusCode,
    Value, WAIT, WORKSPACES, json, ready, workspace_json,
};

const ORIGINAL: &str = "original requirement marker";
const COMMITTED: &str = "committed requirement marker";

#[derive(Debug, PartialEq)]
struct TicketSnapshot {
    detail: Value,
    edit_history: Vec<String>,
    outbox: Vec<(String, String)>,
}

struct TicketFixture {
    pg: PgFixture,
    db: tokio_postgres::Client,
    driver: JoinHandle<Result<(), tokio_postgres::Error>>,
    product: Product,
    config: PathBuf,
    server: Option<ProductCliProcess>,
    http: Client,
    url: String,
    workspace: String,
    ticket: String,
    id: String,
    owner: Value,
    member: Value,
}

impl TicketFixture {
    async fn start() -> Self {
        Self::start_with_selector(super::CatalogSelector::Validation).await
    }

    async fn start_with_selector(selector: super::CatalogSelector) -> Self {
        let pg = PgFixture::start().await;
        let pg_config = pg.config();
        let (db, connection) = pg_config.connect(NoTls).await.unwrap();
        let driver = tokio::spawn(connection);
        let product = Product::with_selector(selector);
        let config = product.config("catalog.toml", &pg_config, CATALOG_ID);
        let http = Client::builder().timeout(WAIT).no_proxy().build().unwrap();
        let server = product.serve(&config, true);
        let url = ready(&server, &http).await;
        let owner = product.hosting_admin(&config, "updates-owner");
        let member = product.hosting_admin(&config, "updates-member");
        let created = workspace_json(
            http.post(format!("{url}{WORKSPACES}"))
                .bearer_auth(token(&owner))
                .json(&json!({
                    "operation_key":"create-updates", "display_name":"Ticket updates",
                    "repository":{"repository_key":"fixture", "uri":"https://example.invalid/ticket.git"}
                })),
            StatusCode::CREATED,
        )
        .await;
        let workspace = text(&created["workspace"]["workspace_id"]).to_owned();
        let created = workspace_json(
            http.post(format!("{url}/api/w/{workspace}/tickets"))
                .bearer_auth(token(&owner))
                .json(&json!({
                    "title":"Editable Ticket", "slug":"editable-ticket", "body":ORIGINAL, "kind":"task", "priority":"P2",
                    "workflow_state":"open", "labels":[], "risk_flags":[], "targets":[]
                })),
            StatusCode::OK,
        )
        .await;
        Self {
            pg,
            db,
            driver,
            product,
            config,
            server: Some(server),
            http,
            url,
            workspace,
            ticket: text(&created["resource_key"]).to_owned(),
            id: text(&created["id"]).to_owned(),
            owner,
            member,
        }
    }

    fn tickets_url(&self) -> String {
        format!("{}/api/w/{}/tickets", self.url, self.workspace)
    }

    fn ticket_url(&self, suffix: &str) -> String {
        format!("{}/{}{}", self.tickets_url(), self.ticket, suffix)
    }

    fn patch(&self, suffix: &str, actor: &Value, input: &Value) -> RequestBuilder {
        self.http
            .patch(self.ticket_url(suffix))
            .bearer_auth(token(actor))
            .json(input)
    }

    fn comment(&self, actor: &Value, input: &Value) -> RequestBuilder {
        self.http
            .post(self.ticket_url("/conversation-comments"))
            .bearer_auth(token(actor))
            .json(input)
    }

    fn case(&self, actor: &Value, input: &Value) -> RequestBuilder {
        self.http
            .post(format!(
                "{}/workspaces/{}/tickets/{}/case",
                self.url, self.workspace, self.ticket
            ))
            .bearer_auth(token(actor))
            .json(input)
    }

    async fn detail(&self) -> Value {
        self.detail_for(&self.ticket).await
    }

    async fn detail_for(&self, key: &str) -> Value {
        workspace_json(
            self.http
                .get(format!("{}/{key}", self.tickets_url()))
                .bearer_auth(token(&self.owner)),
            StatusCode::OK,
        )
        .await
    }

    async fn create_ticket(&self, slug: &str, title: &str, body: &str) -> Value {
        workspace_json(
            self.http
                .post(self.tickets_url())
                .bearer_auth(token(&self.owner))
                .json(&json!({
                    "title":title, "slug":slug, "body":body, "kind":"task", "priority":"P2",
                    "workflow_state":"open", "labels":[], "risk_flags":[], "targets":[]
                })),
            StatusCode::OK,
        )
        .await
    }

    async fn snapshot_for(&self, id: &str) -> TicketSnapshot {
        let detail = self.detail_for(id).await;
        assert_eq!(detail["id"], id);
        TicketSnapshot {
            detail,
            edit_history: self.edit_history_for(id).await,
            outbox: self.outbox_for(id).await,
        }
    }

    async fn add_member(&self) {
        workspace_json(
            self.http.post(format!("{}/api/w/{}/members", self.url, self.workspace))
                .bearer_auth(token(&self.owner))
                .json(&json!({"operation_key":"add-author", "expected_membership_change_key":null, "account_handle":"updates-member"})),
            StatusCode::OK,
        ).await;
    }

    async fn revoke_member(&self) {
        workspace_json(
            self.http.delete(format!("{}/api/w/{}/members/{}", self.url, self.workspace, account_id(&self.member)))
                .bearer_auth(token(&self.owner))
                .json(&json!({"operation_key":"revoke-author", "expected_membership_key":"add-author"})),
            StatusCode::OK,
        ).await;
    }

    async fn restart(&mut self) {
        self.server.take().unwrap().shutdown().unwrap();
        let server = self.product.serve(&self.config, false);
        self.url = ready(&server, &self.http).await;
        self.server = Some(server);
    }

    fn finish(mut self) {
        self.server.take().unwrap().shutdown().unwrap();
        drop(self.db);
        self.driver.abort();
        self.pg.stop();
        self.product.finish();
    }

    async fn sql(&self, sql: &str) {
        self.db.batch_execute(sql).await.unwrap();
    }

    async fn edit_history(&self) -> Vec<String> {
        self.edit_history_for(&self.id).await
    }

    async fn edit_history_for(&self, id: &str) -> Vec<String> {
        self.db
            .query(
                "SELECT change_id FROM yoi_catalog.typed_ticket_content_changes
             WHERE workspace_id=$1 AND ticket_id=$2 ORDER BY change_id",
                &[&self.workspace, &id],
            )
            .await
            .unwrap()
            .iter()
            .map(|row| row.get(0))
            .collect()
    }

    async fn outbox(&self) -> Vec<(String, String)> {
        self.outbox_for(&self.id).await
    }

    async fn outbox_for(&self, id: &str) -> Vec<(String, String)> {
        self.db.query(
            "SELECT domain_event_ref, content_digest FROM yoi_catalog.typed_ticket_service_outbox
             WHERE workspace_id=$1 AND ticket_id=$2 ORDER BY sequence",
            &[&self.workspace, &id],
        ).await.unwrap().iter().map(|row| (row.get(0), row.get(1))).collect()
    }
}

fn text(value: &Value) -> &str {
    value
        .as_str()
        .unwrap_or_else(|| panic!("expected JSON string, got {value}"))
}

fn token(account: &Value) -> &str {
    text(&account["access_token"])
}

fn account_id(account: &Value) -> &str {
    text(&account["user"]["account_id"])
}

fn case_input(observed: &Value, key: &str, action: Value) -> Value {
    json!({
        "expected_content_digest":observed["content_digest"], "expected_state":observed["state"],
        "expected_closure_operation_key":observed["closure_operation_key"], "operation_key":key,
        "action":action, "explanation":format!("Case judgment {key}")
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn product_ticket_edits_race_and_roll_back_on_postgres() {
    let mut f = TicketFixture::start().await;
    let initial = f.detail().await;
    assert_eq!(initial["record_source"], "postgres_yoi_ticket");
    let browser_item = json!({"old_string":ORIGINAL, "new_string":"browser requirement marker"});
    workspace_json(f.patch("", &f.member, &browser_item), StatusCode::FORBIDDEN).await;
    assert_eq!(f.detail().await, initial);
    let browser_edited = workspace_json(f.patch("", &f.owner, &browser_item), StatusCode::OK).await;
    assert_eq!(
        browser_edited["initial_post"]["body"],
        "browser requirement marker"
    );

    let item = json!({"title":"Edited Ticket", "body":COMMITTED});
    let outbox_before = f.outbox().await;
    let edits_before = f.edit_history().await;
    assert_eq!(edits_before.len(), 1);
    // Keep old rows readable, but fail the next source insert after the body/history writes.
    f.sql(
        "ALTER TABLE yoi_catalog.typed_ticket_service_outbox
           ADD CONSTRAINT reject_test_source CHECK (false) NOT VALID",
    )
    .await;
    workspace_json(
        f.patch("/item", &f.owner, &item),
        StatusCode::SERVICE_UNAVAILABLE,
    )
    .await;
    assert_eq!(f.detail().await, browser_edited);
    assert_eq!(f.outbox().await, outbox_before);
    assert_eq!(f.edit_history().await, edits_before);
    f.sql("ALTER TABLE yoi_catalog.typed_ticket_service_outbox DROP CONSTRAINT reject_test_source")
        .await;
    let record = workspace_json(f.patch("/item", &f.owner, &item), StatusCode::OK).await;
    assert_eq!(record["meta"]["title"], "Edited Ticket");
    assert_eq!(record["document"]["body"], COMMITTED);

    let before_race = f.detail().await;
    let post = &before_race["initial_post"];
    let post_route = format!("/posts/{}", text(&post["event_ref"]));
    let browser_edit =
        json!({"expected_body_digest":post["body_digest"], "body":"browser CAS winner marker"});
    let record_edit = json!({
        "event_ref":post["event_ref"], "expected_body":post["body"],
        "body":"record CAS winner marker", "author":"client must not become editor"
    });
    let sources = f.outbox().await;
    assert_eq!(sources.len(), outbox_before.len() + 1);
    assert_eq!(
        sources.last().unwrap().1,
        text(&before_race["content_digest"])
    );
    // Concurrent product requests spend the *same* preimage through two adapters.
    let (browser, record) = tokio::join!(
        f.patch(&post_route, &f.owner, &browser_edit).send(),
        f.patch("/posts", &f.owner, &record_edit).send(),
    );
    let (browser, record) = (browser.unwrap(), record.unwrap());
    let winner = match (browser.status(), record.status()) {
        (StatusCode::OK, StatusCode::CONFLICT) => text(&browser_edit["body"]),
        (StatusCode::CONFLICT, StatusCode::OK) => {
            let snapshots: Value = record.json().await.unwrap();
            assert_eq!(snapshots[0]["document"]["body"], COMMITTED);
            assert_eq!(snapshots[1]["document"]["body"], record_edit["body"]);
            text(&record_edit["body"])
        }
        statuses => panic!("expected one successful post edit and one conflict, got {statuses:?}"),
    };
    let committed = f.detail().await;
    assert_eq!(committed["initial_post"]["event_ref"], post["event_ref"]);
    assert_eq!(committed["initial_post"]["body"], winner);
    assert!(committed["initial_post"]["edited_by"].is_string());
    assert_ne!(
        committed["initial_post"]["edited_by"],
        record_edit["author"]
    );
    assert_ne!(committed["content_digest"], before_race["content_digest"]);
    let outbox = f.outbox().await;
    assert_eq!(&outbox[..sources.len()], sources.as_slice());
    assert_eq!(outbox.len(), sources.len() + 1);
    assert_eq!(outbox.last().unwrap().1, text(&committed["content_digest"]));

    let history = f.edit_history().await;
    assert_eq!(history.len(), edits_before.len() + 2);
    assert!(history.contains(&outbox.last().unwrap().0));

    // Also verify the record endpoint's success contract regardless of who won the race.
    let final_body = "final requirement marker";
    let next = json!({
        "event_ref":post["event_ref"], "expected_body":winner, "body":final_body,
        "author":"client must not become editor"
    });
    let snapshots = workspace_json(f.patch("/posts", &f.owner, &next), StatusCode::OK).await;
    assert_eq!(snapshots[0]["document"]["body"], winner);
    assert_eq!(snapshots[1]["document"]["body"], final_body);
    let committed = f.detail().await;
    assert_eq!(committed["initial_post"]["body"], final_body);

    f.restart().await;
    assert_eq!(f.detail().await, committed);
    for (term, matches) in [
        (final_body, true),
        (winner, false),
        (ORIGINAL, false),
        (COMMITTED, false),
    ] {
        let results = workspace_json(
            f.http
                .post(format!("{}/query", f.tickets_url()))
                .bearer_auth(token(&f.owner))
                .json(&json!({"query":term})),
            StatusCode::OK,
        )
        .await;
        let items = results["items"].as_array().unwrap();
        assert_eq!(
            items.len(),
            if matches { 1 } else { 0 },
            "query {term:?}: {results}"
        );
        if matches {
            assert_eq!(items[0]["id"], f.id);
        }
    }
    f.finish();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn product_ticket_comment_replay_and_case_judgments_survive_postgres_restart() {
    let mut f = TicketFixture::start().await;
    let initial = f.detail().await;
    let comment = json!({
        "operation_key":"comment-one", "body":"original discussion marker",
        "mentions":[{"kind":"user", "account_id":account_id(&f.owner)}],
        "reply_to":initial["initial_post"]["event_ref"]
    });
    let close = case_input(
        &initial,
        "close-one",
        json!({"action":"close", "reason":"not_planned"}),
    );
    workspace_json(f.comment(&f.member, &comment), StatusCode::FORBIDDEN).await;
    workspace_json(f.case(&f.member, &close), StatusCode::FORBIDDEN).await;
    f.add_member().await;

    let before_comment = f.outbox().await;
    // A typed User mention requires a durable notification source in the post transaction.
    f.sql(
        "ALTER TABLE yoi_catalog.notification_sources
           ADD CONSTRAINT reject_test_notification CHECK (false) NOT VALID",
    )
    .await;
    workspace_json(
        f.comment(&f.member, &comment),
        StatusCode::SERVICE_UNAVAILABLE,
    )
    .await;
    assert_eq!(f.detail().await, initial);
    assert_eq!(f.outbox().await, before_comment);
    f.sql("ALTER TABLE yoi_catalog.notification_sources DROP CONSTRAINT reject_test_notification")
        .await;
    let receipt = workspace_json(f.comment(&f.member, &comment), StatusCode::OK).await;
    assert_eq!(receipt["ticket_id"], f.id);
    assert_eq!(receipt["operation_key"], comment["operation_key"]);
    assert_eq!(receipt["body"], comment["body"]);
    assert_eq!(receipt["mentions"], comment["mentions"]);
    assert_eq!(receipt["reply_to"], comment["reply_to"]);
    assert_eq!(
        receipt["author"],
        json!({"kind":"user", "account_id":account_id(&f.member)})
    );
    let event_ref = text(&receipt["event_ref"]);
    let detail = f.detail().await;
    assert_eq!(detail["events"][0]["event_ref"], event_ref);
    let comment_route = format!("/posts/{event_ref}");
    let edit = json!({"expected_body_digest":detail["events"][0]["body_digest"], "body":"edited discussion marker"});
    // Even the Workspace owner cannot edit another User's discussion post.
    workspace_json(
        f.patch(&comment_route, &f.owner, &edit),
        StatusCode::FORBIDDEN,
    )
    .await;
    let edited = workspace_json(f.patch(&comment_route, &f.member, &edit), StatusCode::OK).await;
    assert_eq!(edited["events"][0]["event_ref"], event_ref);
    assert_eq!(edited["events"][0]["body"], edit["body"]);
    assert_eq!(edited["events"][0]["author"], detail["events"][0]["author"]);
    assert_eq!(edited["content_digest"], detail["content_digest"]);

    let before_replay = f.outbox().await;
    assert_eq!(
        workspace_json(f.comment(&f.member, &comment), StatusCode::OK).await,
        receipt
    );
    let mut changed = comment.clone();
    changed["body"] = json!("different input for the same operation");
    workspace_json(f.comment(&f.member, &changed), StatusCode::CONFLICT).await;
    workspace_json(f.comment(&f.owner, &comment), StatusCode::CONFLICT).await;
    assert_eq!(f.outbox().await, before_replay);
    let notices: i64 =
        f.db.query_one(
            "SELECT count(*) FROM yoi_catalog.notification_sources
         WHERE workspace_id=$1 AND ticket_id=$2 AND role='conversation_user'
           AND facts_json::jsonb #>> '{conversation,post_ref}' = $3",
            &[&f.workspace, &f.id, &event_ref],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(
        notices, 1,
        "edit and replay must not create another notification source"
    );

    let before_case = f.detail().await;
    let close = case_input(&before_case, "close-one", close["action"].clone());
    f.sql(
        "ALTER TABLE yoi_catalog.typed_ticket_service_outbox
           ADD CONSTRAINT reject_test_case_source CHECK (false) NOT VALID",
    )
    .await;
    workspace_json(f.case(&f.owner, &close), StatusCode::SERVICE_UNAVAILABLE).await;
    assert_eq!(f.detail().await, before_case);
    assert_eq!(f.outbox().await, before_replay);
    f.sql("ALTER TABLE yoi_catalog.typed_ticket_service_outbox DROP CONSTRAINT reject_test_case_source").await;
    let closed = workspace_json(f.case(&f.owner, &close), StatusCode::OK).await;
    assert_eq!(closed["workflow_state"], "closed");
    let closed = f.detail().await;
    assert_eq!(closed["current_closure"]["reason"], "not_planned");
    let reopen = case_input(&closed, "reopen-one", json!({"action":"reopen"}));
    let reopened = workspace_json(f.case(&f.owner, &reopen), StatusCode::OK).await;
    assert_eq!(reopened["workflow_state"], "open");
    let reopened = f.detail().await;
    assert_eq!(reopened["closure_operation_key"], "close-one");
    assert_eq!(reopened["current_closure"], Value::Null);
    let replay = workspace_json(f.case(&f.owner, &close), StatusCode::OK).await;
    assert_eq!(
        replay["workflow_state"], "open",
        "case replay returns current state"
    );
    let mut stale = close.clone();
    stale["operation_key"] = json!("stale-after-reopen");
    workspace_json(f.case(&f.owner, &stale), StatusCode::CONFLICT).await;
    assert_eq!(f.detail().await, reopened);

    let close_again = case_input(
        &reopened,
        "close-two",
        json!({"action":"close", "reason":"completed"}),
    );
    workspace_json(f.case(&f.owner, &close_again), StatusCode::OK).await;
    let closed_again = f.detail().await;
    let correction = case_input(
        &closed_again,
        "correct-two",
        json!({"action":"correct_closure", "reason":"duplicate"}),
    );
    workspace_json(f.case(&f.owner, &correction), StatusCode::OK).await;
    let corrected = f.detail().await;
    assert_eq!(corrected["state"], "closed");
    assert_eq!(corrected["closure_operation_key"], "correct-two");
    assert_eq!(corrected["current_closure"]["reason"], "duplicate");
    let history = corrected["closure_history"].as_array().unwrap();
    let keys: Vec<_> = history
        .iter()
        .map(|entry| text(&entry["operation_key"]))
        .collect();
    assert_eq!(
        keys,
        ["close-one", "reopen-one", "close-two", "correct-two"]
    );
    assert_eq!(history[0], closed["closure_history"][0]);
    assert_eq!(history[2]["action"]["reason"], "completed");
    assert_eq!(history[3]["previous_closure_operation_key"], "close-two");

    f.restart().await;
    assert_eq!(f.detail().await, corrected);
    assert_eq!(
        workspace_json(f.comment(&f.member, &comment), StatusCode::OK).await,
        receipt
    );
    f.revoke_member().await;
    workspace_json(f.comment(&f.member, &comment), StatusCode::FORBIDDEN).await;
    let current_edit = json!({"expected_body_digest":corrected["events"][0]["body_digest"], "body":"revoked author edit"});
    workspace_json(
        f.patch(&comment_route, &f.member, &current_edit),
        StatusCode::FORBIDDEN,
    )
    .await;
    let after_revoke = f.detail().await;
    assert_eq!(
        after_revoke["current_closure"],
        corrected["current_closure"]
    );
    assert_eq!(after_revoke["event_count"], corrected["event_count"]);
    let post = after_revoke["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|post| post["event_ref"] == event_ref)
        .unwrap();
    assert_eq!(post["body"], edit["body"]);
    assert_eq!(f.outbox().await.len(), before_replay.len() + 4);
    f.finish();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn product_case_accepts_long_operation_key_and_preserves_exact_replay() {
    let mut f = TicketFixture::start().await;
    let alphabet = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    // A repeated-character fixture can fit the old B-tree after compression.
    let key: String = (0..4096)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            alphabet[(state % alphabet.len() as u64) as usize] as char
        })
        .collect();
    let observed = f.detail().await;
    let outbox = f.outbox().await;
    let close = case_input(
        &observed,
        &key,
        json!({"action":"close","reason":"completed"}),
    );
    let first = workspace_json(f.case(&f.owner, &close), StatusCode::OK).await;
    assert_eq!(first["workflow_state"], "closed");
    f.restart().await;
    assert_eq!(
        workspace_json(f.case(&f.owner, &close), StatusCode::OK).await,
        first
    );
    let mut different = close.clone();
    different["explanation"] = json!("different decision with the same operation key");
    workspace_json(f.case(&f.owner, &different), StatusCode::CONFLICT).await;
    let found = f.detail().await;
    assert_eq!(found["closure_operation_key"], key);
    assert_eq!(found["closure_history"].as_array().unwrap().len(), 1);
    assert_eq!(found["closure_history"][0]["operation_key"], key);
    let after = f.outbox().await;
    assert_eq!(&after[..outbox.len()], outbox.as_slice());
    assert_eq!(after.len(), outbox.len() + 1);
    // The database itself must reject duplicate full keys even at a different ordinal.
    let violation = f.db.execute(
        "INSERT INTO yoi_catalog.typed_ticket_case_history (workspace_id,ticket_id,ordinal,operation_key,request_fingerprint,judgment_json)
         SELECT workspace_id,ticket_id,ordinal+1,operation_key,request_fingerprint,judgment_json
         FROM yoi_catalog.typed_ticket_case_history WHERE workspace_id=$1 AND ticket_id=$2",
        &[&f.workspace,&f.id],
    ).await.unwrap_err();
    assert_eq!(
        violation.code(),
        Some(&tokio_postgres::error::SqlState::EXCLUSION_VIOLATION)
    );
    f.finish();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn product_post_size_failures_keep_the_existing_http_diagnostic() {
    let f = TicketFixture::start().await;
    let observed = f.detail().await;
    let post = &observed["initial_post"];
    let route = format!("/posts/{}", text(&post["event_ref"]));
    let large = "x".repeat(1024 * 1024 + 1);
    let body_edit = json!({"expected_body_digest":post["body_digest"], "body":large});
    let outbox = f.outbox().await;
    let history = f.edit_history().await;
    let rejected = workspace_json(
        f.patch(&route, &f.owner, &body_edit),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(rejected["diagnostics"][0]["code"], "ticket_post_too_large");
    assert_eq!(rejected["diagnostics"][0]["severity"], "error");
    assert_eq!(
        rejected["diagnostics"][0]["message"],
        "Ticket post exceeds the edit limit"
    );
    assert_eq!(f.detail().await, observed);
    assert_eq!(f.outbox().await, outbox);
    assert_eq!(f.edit_history().await, history);

    // The item endpoint has no full-post editor bound; an existing large post
    // must fail with the read diagnostic rather than being silently truncated.
    workspace_json(
        f.patch("/item", &f.owner, &json!({"body":large})),
        StatusCode::OK,
    )
    .await;
    let get = |actor: &Value| f.http.get(f.ticket_url(&route)).bearer_auth(token(actor));
    let rejected = workspace_json(get(&f.owner), StatusCode::BAD_REQUEST).await;
    assert_eq!(rejected["diagnostics"][0]["code"], "ticket_post_too_large");
    assert_eq!(rejected["diagnostics"][0]["severity"], "error");
    assert_eq!(
        rejected["diagnostics"][0]["message"],
        "Ticket post exceeds the full-post read limit"
    );
    let denied = workspace_json(get(&f.member), StatusCode::FORBIDDEN).await;
    assert!(!denied.to_string().contains("ticket_post_too_large"));
    f.finish();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn product_ticket_writes_preserve_route_specific_ambiguity() {
    let f = TicketFixture::start().await;
    let created = workspace_json(
        f.http.post(f.tickets_url()).bearer_auth(token(&f.owner)).json(&json!({
            "title":"Second Ticket with the same slug", "slug":"editable-ticket", "body":"separate body",
            "kind":"task", "priority":"P2", "workflow_state":"open", "labels":[], "risk_flags":[], "targets":[]
        })),
        StatusCode::OK,
    ).await;
    let other_id = text(&created["id"]);
    let other_key = text(&created["resource_key"]);
    let mut before = Vec::new();
    for (id, key) in [(f.id.as_str(), f.ticket.as_str()), (other_id, other_key)] {
        before.push((
            f.detail_for(key).await,
            f.edit_history_for(id).await,
            f.outbox_for(id).await,
        ));
    }
    let item = json!({"body":"must not change either ticket"});
    let event = json!({"role":"comment", "body":"must not append to either ticket"});
    let base = format!("{}/editable-ticket", f.tickets_url());
    for request in [
        f.http.patch(format!("{base}/item")).json(&item),
        f.http.patch(&base).json(&item),
        f.http.post(format!("{base}/events")).json(&event),
    ] {
        let denied = workspace_json(
            request.try_clone().unwrap().bearer_auth(token(&f.member)),
            StatusCode::FORBIDDEN,
        )
        .await;
        assert!(!denied.to_string().contains("ticket_ambiguous"));
        let rejected =
            workspace_json(request.bearer_auth(token(&f.owner)), StatusCode::CONFLICT).await;
        assert_eq!(rejected["diagnostics"][0]["code"], "ticket_ambiguous");
    }
    let case = case_input(
        &before[0].0,
        "ambiguous-case",
        json!({"action":"close","reason":"completed"}),
    );
    for request in [
        f.http
            .patch(format!("{}/no-such-slug/item", f.tickets_url()))
            .json(&item),
        f.http
            .post(format!("{base}/conversation-comments"))
            .json(&json!({"body":"not written","operation_key":"ambiguous-comment"})),
        f.http
            .post(format!(
                "{}/workspaces/{}/tickets/editable-ticket/case",
                f.url, f.workspace
            ))
            .json(&case),
    ] {
        let rejected =
            workspace_json(request.bearer_auth(token(&f.owner)), StatusCode::NOT_FOUND).await;
        assert_eq!(rejected["diagnostics"][0]["code"], "ticket_not_found");
    }
    for ((id, key), observed) in [(f.id.as_str(), f.ticket.as_str()), (other_id, other_key)]
        .into_iter()
        .zip(before)
    {
        assert_eq!(
            (
                f.detail_for(key).await,
                f.edit_history_for(id).await,
                f.outbox_for(id).await
            ),
            observed
        );
    }
    f.finish();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn product_ticket_writes_recheck_alias_after_waiting_for_row_lock() {
    let f = TicketFixture::start().await;
    let (mut locker, connection) = f.pg.config().connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    let blocker_pid: i32 = locker
        .query_one("SELECT pg_backend_pid()", &[])
        .await
        .unwrap()
        .get(0);
    let edit = json!({"body":"must not update either ticket"});
    let event = json!({"role":"comment", "body":"must not append to either ticket"});
    let comment =
        json!({"body":"must not append to either ticket", "operation_key":"blocked-comment"});
    for (slug, method, suffix, input, expected_status, code) in [
        (
            "race-item",
            Method::PATCH,
            "/item",
            &edit,
            StatusCode::CONFLICT,
            "ticket_ambiguous",
        ),
        (
            "race-detail",
            Method::PATCH,
            "",
            &edit,
            StatusCode::CONFLICT,
            "ticket_ambiguous",
        ),
        (
            "race-event",
            Method::POST,
            "/events",
            &event,
            StatusCode::CONFLICT,
            "ticket_ambiguous",
        ),
        (
            "race-comment",
            Method::POST,
            "/conversation-comments",
            &comment,
            StatusCode::NOT_FOUND,
            "ticket_not_found",
        ),
    ] {
        let original = f.create_ticket(slug, "First ticket", ORIGINAL).await;
        let id = text(&original["id"]);
        assert_eq!(f.detail_for(slug).await["id"], id);
        let before = f.snapshot_for(id).await;

        let tx = locker.transaction().await.unwrap();
        tx.query_one(
            "SELECT ticket_id FROM yoi_catalog.typed_tickets
             WHERE workspace_id=$1 AND ticket_id=$2 FOR NO KEY UPDATE",
            &[&f.workspace, &id],
        )
        .await
        .unwrap();
        let route = format!("{slug}{suffix}");
        let mut response = tokio::spawn(
            f.http
                .request(method, format!("{}/{route}", f.tickets_url()))
                .bearer_auth(token(&f.owner))
                .json(input)
                .send(),
        );
        // The product query must already be trying to lock the original row.
        // Otherwise creating the duplicate would only test ambiguity on entry.
        let wait_for_row_lock = time::timeout(WAIT, async {
            loop {
                let blocked: bool = f.db.query_one(
                    "SELECT EXISTS (
                       SELECT FROM pg_stat_activity AS waiter
                       WHERE waiter.datname = current_database()
                         AND waiter.wait_event_type = 'Lock'
                         AND waiter.query LIKE 'SELECT ticket_id,workflow_state,title FROM typed_tickets%'
                         AND waiter.query LIKE '%FOR NO KEY UPDATE%'
                         AND $1 = ANY(pg_blocking_pids(waiter.pid))
                     )",
                    &[&blocker_pid],
                ).await.unwrap().get(0);
                if blocked {
                    break;
                }
                time::sleep(Duration::from_millis(20)).await;
            }
        });
        tokio::select! {
            early = &mut response => panic!("{route} finished without waiting: {early:?}"),
            observed = wait_for_row_lock => observed.unwrap_or_else(|_| {
                panic!("{route} did not wait on the fixture row lock")
            }),
        }
        let duplicate = f
            .create_ticket(slug, "Second ticket", "separate body")
            .await;
        let other_id = text(&duplicate["id"]);
        assert_ne!(other_id, id);
        let other_before = f.snapshot_for(other_id).await;
        tx.rollback().await.unwrap();

        let response = response.await.unwrap().unwrap();
        let status = response.status();
        let rejected: Value = response.json().await.unwrap();
        assert_eq!(status, expected_status, "{route}: {rejected}");
        assert_eq!(
            rejected["diagnostics"][0]["code"], code,
            "{route}: {rejected}"
        );
        assert_eq!(f.snapshot_for(id).await, before, "{route} modified {id}");
        assert_eq!(
            f.snapshot_for(other_id).await,
            other_before,
            "{route} modified {other_id}"
        );
    }
    drop(locker);
    driver.abort();
    f.finish();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn product_ticket_body_edits_preserve_target_admission_errors() {
    let f = TicketFixture::start().await;
    // The browser and record adapters spell the same target edit differently.
    // Vary the selector so both successful controls actually change the target.
    for (suffix, field, selector) in [("/item", "targets", "develop"), ("", "target", "main")] {
        let route = f.ticket_url(suffix);
        let before = f.snapshot_for(&f.id).await;
        let target =
            json!({"repository_key":"fixture", "access":"read_write", "ref_selector":selector});
        for (targets, status, message) in [
            (
                json!([target, target]),
                StatusCode::BAD_REQUEST,
                "appears more than once",
            ),
            (
                json!([{"repository_key":"", "access":"read_write"}]),
                StatusCode::BAD_REQUEST,
                "invalid Repository key",
            ),
            (
                json!([{"repository_key":"missing-fixture", "access":"read_write"}]),
                StatusCode::NOT_FOUND,
                "unknown local repository",
            ),
        ] {
            let mut edit = json!({"body":"must not replace existing body"});
            edit[field] = json!({"action":"set", "targets":targets});
            let rejected = workspace_json(f.patch(suffix, &f.owner, &edit), status).await;
            assert!(
                text(&rejected["message"]).contains(message),
                "{route}: {edit}: {rejected}"
            );
            assert_eq!(f.snapshot_for(&f.id).await, before, "{route}: {edit}");
        }

        let body = format!("valid body with {selector} target");
        let targets = json!([target]);
        let mut edit = json!({"body":body});
        edit[field] = json!({"action":"set", "targets":targets});
        workspace_json(f.patch(suffix, &f.owner, &edit), StatusCode::OK).await;
        let after = f.snapshot_for(&f.id).await;
        assert_eq!(after.detail["initial_post"]["body"], body, "{route}");
        assert_eq!(after.detail["targets"], targets, "{route}");
        assert_eq!(
            after.edit_history.len(),
            before.edit_history.len() + 1,
            "{route}"
        );
        assert_eq!(after.outbox.len(), before.outbox.len() + 1, "{route}");
    }
    f.finish();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn product_record_post_distinguishes_unavailable_preimage_from_write_failure() {
    let f = TicketFixture::start().await;
    let before = f.detail().await;
    let post = &before["initial_post"];
    let edit = json!({"event_ref":post["event_ref"], "expected_body":post["body"], "body":"not written", "author":"ignored"});
    let outbox = f.outbox().await;
    let history = f.edit_history().await;
    // First fail after a successful preimage read and entry to the write path.
    f.sql("ALTER TABLE yoi_catalog.typed_ticket_service_outbox ADD CONSTRAINT reject_test_post_source CHECK (false) NOT VALID").await;
    let rejected = workspace_json(
        f.patch("/posts", &f.owner, &edit),
        StatusCode::SERVICE_UNAVAILABLE,
    )
    .await;
    assert!(
        !rejected
            .to_string()
            .contains("ticket_post_preimage_unavailable")
    );
    assert_eq!(f.detail().await, before);
    assert_eq!(f.edit_history().await, history);
    assert_eq!(f.outbox().await, outbox);
    f.sql("ALTER TABLE yoi_catalog.typed_ticket_service_outbox DROP CONSTRAINT reject_test_post_source").await;

    // Fail the mandatory pre-edit projection for only this Ticket, not its identity lookup or writer lock.
    f.db.execute(
        "INSERT INTO yoi_catalog.typed_ticket_case_history (workspace_id,ticket_id,ordinal,operation_key,request_fingerprint,judgment_json)
         VALUES ($1,$2,0,'invalid-fixture','fixture','{}')",
         &[&f.workspace, &f.id],
    ).await.unwrap();
    let denied = workspace_json(f.patch("/posts", &f.member, &edit), StatusCode::FORBIDDEN).await;
    assert!(
        !denied
            .to_string()
            .contains("ticket_post_preimage_unavailable")
    );
    let absent = workspace_json(
        f.http
            .patch(format!("{}/no-such-slug/posts", f.tickets_url()))
            .bearer_auth(token(&f.owner))
            .json(&edit),
        StatusCode::NOT_FOUND,
    )
    .await;
    assert_eq!(absent["diagnostics"][0]["code"], "ticket_not_found");
    let rejected = workspace_json(
        f.patch("/posts", &f.owner, &edit),
        StatusCode::INTERNAL_SERVER_ERROR,
    )
    .await;
    assert_eq!(
        rejected["diagnostics"][0]["code"],
        "ticket_post_preimage_unavailable"
    );
    assert_eq!(rejected["diagnostics"][0]["severity"], "error");
    assert_eq!(
        rejected["diagnostics"][0]["message"],
        "Could not read the Ticket before editing; this edit was not attempted."
    );
    // An unkeyed append cannot commit when its response projection fails.
    let failed_projection = workspace_json(
        f.http
            .post(f.ticket_url("/events"))
            .bearer_auth(token(&f.owner))
            .json(&json!({"role":"comment", "body":"must not commit without a success response"})),
        StatusCode::INTERNAL_SERVER_ERROR,
    )
    .await;
    assert!(
        !failed_projection
            .to_string()
            .contains("ticket_post_preimage_unavailable")
    );
    let events: i64 = f.db.query_one(
        "SELECT count(*) FROM yoi_catalog.typed_ticket_events WHERE workspace_id=$1 AND ticket_id=$2",
        &[&f.workspace, &f.id],
    ).await.unwrap().get(0);
    assert_eq!(events, 1);
    // Leave the immutable synthetic history untouched; check the body directly
    // because the product projection for this Ticket is deliberately unreadable.
    let stored: String = f.db.query_one(
        "SELECT body FROM yoi_catalog.typed_ticket_events WHERE workspace_id=$1 AND ticket_id=$2 AND event_index=-1",
        &[&f.workspace, &f.id],
    ).await.unwrap().get(0);
    assert_eq!(stored, text(&post["body"]));
    assert_eq!(f.edit_history().await, history);
    assert_eq!(f.outbox().await, outbox);
    f.finish();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_selection_ticket_classification_hierarchy_and_relations_after_restart() {
    let mut f = TicketFixture::start_with_selector(super::CatalogSelector::Product).await;
    f.add_member().await;
    let parent = f.create_ticket("parent", "Parent", "Parent fixture").await;
    let parent_key = text(&parent["resource_key"]);
    let parent_id = text(&parent["id"]);
    let tags_url = format!("{}/api/w/{}/ticket-tags", f.url, f.workspace);
    let create =
        json!({"operation_key":"tag-create","action":{"kind":"create","name":"  Example  "}});
    let tag = workspace_json(
        f.http
            .post(&tags_url)
            .bearer_auth(token(&f.member))
            .json(&create),
        StatusCode::OK,
    )
    .await;
    let tag_id = text(&tag["id"]);
    assert_eq!(tag["name"], "Example");
    assert_eq!(
        workspace_json(
            f.http.get(&tags_url).bearer_auth(token(&f.owner)),
            StatusCode::OK
        )
        .await,
        json!([tag])
    );
    assert_eq!(
        f.http
            .post(&tags_url)
            .bearer_auth(token(&f.owner))
            .json(&create)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::CONFLICT
    );
    let set_tags =
        |key: &str| json!({"expected_tag_ids":[],"tag_ids":[tag_id],"operation_key":key});
    let set = |value: Value| {
        f.http
            .put(f.ticket_url("/tags"))
            .bearer_auth(token(&f.owner))
            .json(&value)
            .send()
    };
    let (a, b) = tokio::join!(set(set_tags("set-a")), set(set_tags("set-b")));
    let statuses = [a.unwrap().status(), b.unwrap().status()];
    assert!(statuses.contains(&StatusCode::OK) && statuses.contains(&StatusCode::CONFLICT));
    let winning_key = if statuses[0] == StatusCode::OK {
        "set-a"
    } else {
        "set-b"
    };
    let renamed = workspace_json(f.http.post(&tags_url).bearer_auth(token(&f.member)).json(&json!({"operation_key":"tag-rename","action":{"kind":"rename","name":"Renamed","tag_id":tag_id,"expected_last_operation_key":"tag-create"}})), StatusCode::OK).await;
    assert_eq!(renamed["id"], tag_id);
    assert_eq!(
        workspace_json(
            f.http
                .put(f.ticket_url("/tags"))
                .bearer_auth(token(&f.owner))
                .json(&set_tags(winning_key)),
            StatusCode::OK
        )
        .await,
        json!([tag])
    );

    let initial = workspace_json(
        f.http
            .get(f.ticket_url("/parent"))
            .bearer_auth(token(&f.owner)),
        StatusCode::OK,
    )
    .await;
    assert_eq!(
        initial["observation"],
        json!({"parent_ticket_id":null,"last_operation_key":null})
    );
    let set_parent =
        json!({"operation_key":"parent-set","expected":initial["observation"],"parent":parent_key});
    let link = workspace_json(
        f.http
            .put(f.ticket_url("/parent"))
            .bearer_auth(token(&f.owner))
            .json(&set_parent),
        StatusCode::OK,
    )
    .await;
    assert_eq!(link["parent"]["id"], parent_id);
    let parent_url = format!("{}/{parent_key}", f.tickets_url());
    let children = workspace_json(
        f.http
            .get(format!("{parent_url}/children?limit=1"))
            .bearer_auth(token(&f.owner)),
        StatusCode::OK,
    )
    .await;
    assert_eq!(children["items"][0]["id"], f.id);
    let cycle =
        json!({"operation_key":"cycle","expected":initial["observation"],"parent":f.ticket});
    assert!(
        !f.http
            .put(format!("{parent_url}/parent"))
            .bearer_auth(token(&f.owner))
            .json(&cycle)
            .send()
            .await
            .unwrap()
            .status()
            .is_success()
    );
    let relation = workspace_json(f.http.post(f.ticket_url("/relations")).bearer_auth(token(&f.owner)).json(&json!({"kind":"depends_on","target":parent_key,"note":"Fixture note","author":null})), StatusCode::OK).await;
    assert_eq!(relation["target"], parent_id);
    let related = workspace_json(
        f.http
            .post(format!("{}/relations/search", f.tickets_url()))
            .bearer_auth(token(&f.owner))
            .json(&json!({"ticket":null,"kind":"depends_on"})),
        StatusCode::OK,
    )
    .await;
    assert_eq!(related, json!([relation]));
    let query = workspace_json(f.http.post(format!("{}/query", f.tickets_url())).bearer_auth(token(&f.owner)).json(&json!({"tag_ids":[tag_id],"parent":{"kind":"parent","ticket":parent_key},"related_ticket_id":parent_id,"relation_kind":"depends_on"})), StatusCode::OK).await;
    assert_eq!(query["items"].as_array().unwrap().len(), 1);
    assert_eq!(query["items"][0]["id"], f.id);

    f.revoke_member().await;
    assert_eq!(
        f.http
            .post(&tags_url)
            .bearer_auth(token(&f.member))
            .json(&create)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    f.restart().await;
    assert_eq!(
        workspace_json(
            f.http
                .get(f.ticket_url("/parent"))
                .bearer_auth(token(&f.owner)),
            StatusCode::OK
        )
        .await,
        link
    );
    let unlinked = workspace_json(f.http.put(f.ticket_url("/parent")).bearer_auth(token(&f.owner)).json(&json!({"operation_key":"parent-clear","parent":null,"expected":link["observation"]})), StatusCode::OK).await;
    assert_eq!(
        unlinked["observation"],
        json!({"parent_ticket_id":null,"last_operation_key":"parent-clear"})
    );
    assert_eq!(
        workspace_json(
            f.http
                .put(f.ticket_url("/parent"))
                .bearer_auth(token(&f.owner))
                .json(&set_parent),
            StatusCode::OK
        )
        .await,
        link
    );
    assert_eq!(
        workspace_json(
            f.http
                .delete(f.ticket_url("/relations"))
                .bearer_auth(token(&f.owner))
                .json(&json!({"kind":"depends_on","target":parent_id})),
            StatusCode::OK
        )
        .await,
        relation
    );
    let tags_url = format!("{}/api/w/{}/ticket-tags", f.url, f.workspace);
    let tombstone = workspace_json(f.http.post(&tags_url).bearer_auth(token(&f.owner)).json(&json!({"operation_key":"tag-delete","action":{"kind":"delete","tag_id":tag_id,"expected_last_operation_key":"tag-rename"}})), StatusCode::OK).await;
    assert_eq!(tombstone["deleted"], true);
    assert_eq!(f.detail().await["tags"], json!([]));
    assert_eq!(
        workspace_json(
            f.http
                .get(f.ticket_url("/parent"))
                .bearer_auth(token(&f.owner)),
            StatusCode::OK
        )
        .await,
        unlinked
    );
    f.finish();
}
