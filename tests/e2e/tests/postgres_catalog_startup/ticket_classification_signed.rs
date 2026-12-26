//! Signed product HTTP coverage for Ticket classification and links on PostgreSQL.
//! The normal selector registers and probes a private Runtime through product HTTP.
//! Worker grants are staged to contrast exact permission sets; Ticket requests use
//! product routes and the existing Runtime-owned client uses its usual preflight.

use std::sync::Arc;

use agen::llm_client::{ClientError, Request as LlmRequest, ResponseStream, client::LlmClient};
use agen::{Engine, ToolExecutionContext, state::Mutable};
use reqwest::Method;
use server_api::authorization::{
    CoreWorkerExecutionGrant, CoreWorkerGrantSource, PermissionReferenceEncoding,
};
use server_api::{ApiContract, HttpMethod, ServerApiMetadata};
use worker::feature::builtin::ticket::{TicketFeatureAccess, mount_workspace_http_ticket_wip};
use worker::wip::{WipMountRegistry, install_wip_mode_with_mounts};
use worker_runtime::auth::{
    RUNTIME_REQUEST_SOURCE_PROOF_HEADER, RuntimeIdentityMaterial, RuntimeRequestSourceSigner,
    WORKSPACE_REQUEST_PERMISSION, decode_runtime_request_source_claims,
};
use worker_runtime::worker_source::RuntimeOwnedWorkspaceClient;

use super::{
    CATALOG_ID, Client, NoTls, PgFixture, Product, StatusCode, Value, WAIT, WORKSPACES, json,
    ready, workspace_json,
};

#[cfg(all(feature = "postgres-catalog-validation", feature = "fixture-support"))]
#[path = "implementation_result_import.rs"]
mod implementation_result_import;

const TICKET_GET: &str = "ticket_get";
const TAG_LIST: &str = "workspace_ticket_tag_list";
const TAG_MUTATE: &str = "workspace_ticket_tag_mutate";
const TAG_SET: &str = "ticket_tags_set";
const LINK_SUMMARY: &str = "ticket_link_summary_get";
const PARENT_GET: &str = "ticket_parent_get";
const PARENT_SET: &str = "ticket_parent_set";
const CHILDREN: &str = "ticket_children_query";
const RELATION_RECORD: &str = "ticket_relation_record";
const RELATION_REMOVE: &str = "ticket_relation_remove";
const RELATION_VIEW: &str = "ticket_relation_view";
const RELATION_QUERY: &str = "ticket_relation_query";

const FULL: &[&str] = &[
    "ticket.read",
    "ticket.implementation_result.read",
    "ticket.implementation_result.write",
    "ticket.tag.list",
    "ticket.tag.create",
    "ticket.tag.rename",
    "ticket.tag.delete",
    "ticket.tags.set",
    "ticket.relation.read",
    "ticket.relation.record",
    "ticket.relation.remove",
    "ticket.relation.query",
];
const LIMITED: &[&str] = &[
    "ticket.tag.list",
    "ticket.tag.create",
    "ticket.relation.read",
    "ticket.relation.record",
];
const FOREIGN_SLUG: &str = "foreign-classification-ticket";
const FOREIGN_TITLE: &str = "Private foreign classification title";
const PRIVATE_BODY: &str = "Private classification fixture body";

struct Route<'a> {
    workspace: &'a str,
    operation: &'static str,
    method: Method,
    path: String,
}

impl<'a> Route<'a> {
    fn new(workspace: &'a str, operation: &'static str, ticket: &str) -> Self {
        let metadata = ServerApiMetadata::OPERATIONS
            .iter()
            .find(|entry| entry.operation_id == operation)
            .unwrap_or_else(|| panic!("missing product HTTP metadata for {operation}"));
        let method = match metadata.method {
            HttpMethod::Get => Method::GET,
            HttpMethod::Post => Method::POST,
            HttpMethod::Put => Method::PUT,
            HttpMethod::Delete => Method::DELETE,
            other => panic!("unexpected method for {operation}: {other:?}"),
        };
        let path = metadata
            .path
            .replace("{workspace_id}", workspace)
            .replace("{id}", ticket);
        assert!(!path.contains('{'), "unresolved path parameter: {path}");
        Self {
            workspace,
            operation,
            method,
            path,
        }
    }

    fn with_query(mut self, query: &str) -> Self {
        self.path.push('?');
        self.path.push_str(query);
        self
    }
}

struct Fixture {
    db: tokio_postgres::Client,
    http: Client,
    audience: String,
    token: String,
    account: String,
    workspace: String,
    runtime: RuntimeIdentityMaterial,
}

impl Fixture {
    fn route(&self, operation: &'static str, ticket: &str) -> Route<'_> {
        Route::new(&self.workspace, operation, ticket)
    }

    async fn registered_worker(&self, keys: &[&str]) -> String {
        let worker_id = uuid::Uuid::now_v7().to_string();
        let grant = CoreWorkerExecutionGrant {
            grant_id: uuid::Uuid::now_v7().to_string(),
            workspace_id: self.workspace.clone(),
            creation_operation_id: uuid::Uuid::now_v7().to_string(),
            runtime_id: self.runtime.identity_id.clone(),
            worker_id: worker_id.clone(),
            profile: "builtin:coder".into(),
            profile_digest: "classification-fixture-profile".into(),
            assignment: serde_json::from_value(json!({
                "grants":[{"kind":"namespace","value":{"namespace":"ticket","keys":keys}}],
                "exclusions":[], "revoked":false,
            }))
            .unwrap(),
            reference_encoding: PermissionReferenceEncoding::FeatureSetsV2,
            // The limited Worker must be denied by its effective assignment,
            // not by a missing registration, invalid proof, or narrower ceiling.
            issuance_ceiling: serde_json::from_value(json!(FULL)).unwrap(),
            source: CoreWorkerGrantSource::Account {
                account_id: self.account.clone(),
            },
        };
        grant.validate().unwrap();
        self.db
            .execute(
                "INSERT INTO yoi_catalog.worker_registry
             (workspace_id,runtime_id,worker_id,display_name,retention_state,created_at,updated_at)
             VALUES ($1,$2,$3,'Classification fixture Worker','normal','1','1')",
                &[&self.workspace, &self.runtime.identity_id, &worker_id],
            )
            .await
            .unwrap();
        self.db.execute(
            "INSERT INTO yoi_catalog.worker_create_reservations
             (workspace_id,runtime_id,worker_id,allocation_key,request_fingerprint,create_fingerprint,
              state,created_at,updated_at)
             VALUES ($1,$2,$3,$4,'request','create','created','1','1')",
            &[&self.workspace, &self.runtime.identity_id, &worker_id, &grant.creation_operation_id],
        ).await.unwrap();
        self.db
            .execute(
                "INSERT INTO yoi_catalog.core_worker_execution_grants
             (workspace_id,runtime_id,worker_id,grant_id,creation_operation_id,grant_json)
             VALUES ($1,$2,$3,$4,$5,$6)",
                &[
                    &self.workspace,
                    &self.runtime.identity_id,
                    &worker_id,
                    &grant.grant_id,
                    &grant.creation_operation_id,
                    &serde_json::to_string(&grant).unwrap(),
                ],
            )
            .await
            .unwrap();
        worker_id
    }

    async fn signed(
        &self,
        worker: &str,
        route: &Route<'_>,
        input: Option<&Value>,
        expected: StatusCode,
    ) -> Value {
        self.send_signed(worker, route, input, expected, false)
            .await
    }

    async fn send_signed(
        &self,
        worker: &str,
        route: &Route<'_>,
        input: Option<&Value>,
        expected: StatusCode,
        with_bearer: bool,
    ) -> Value {
        let bytes = input
            .map(|value| serde_json::to_vec(value).unwrap())
            .unwrap_or_default();
        // The operation key/body can be an exact replay, but the HTTP proof is
        // always freshly issued over the actual method, path/query and bytes.
        let proof = RuntimeRequestSourceSigner::from_identity(&self.runtime)
            .issue(
                &self.audience,
                route.workspace,
                Some(worker),
                WORKSPACE_REQUEST_PERMISSION,
                route.method.as_str(),
                &route.path,
                &bytes,
                chrono::Utc::now().timestamp(),
                60,
            )
            .unwrap();
        let jti = decode_runtime_request_source_claims(&proof).unwrap().jti;
        let mut request = self
            .http
            .request(
                route.method.clone(),
                format!("{}{}", self.audience, route.path),
            )
            .header(RUNTIME_REQUEST_SOURCE_PROOF_HEADER, proof);
        if input.is_some() {
            request = request
                .header("content-type", "application/json")
                .body(bytes);
        }
        if with_bearer {
            request = request.bearer_auth(&self.token);
        }
        let response = request.send().await.unwrap();
        let status = response.status();
        let body = response.bytes().await.unwrap();
        assert_eq!(
            status,
            expected,
            "{} {}: {}",
            route.operation,
            route.path,
            String::from_utf8_lossy(&body)
        );
        let consumed: bool = self
            .db
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM yoi_catalog.worker_mutation_source_proof_jtis
             WHERE workspace_id=$1 AND runtime_id=$2 AND jti=$3)",
                &[&route.workspace, &self.runtime.identity_id, &jti],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(
            consumed,
            expected != StatusCode::UNAUTHORIZED,
            "{}: distinguish verified Worker authority/CAS from refusal at the proof boundary",
            route.operation
        );
        match serde_json::from_slice(&body) {
            Ok(json) => json,
            Err(_) if !status.is_success() => {
                Value::String(String::from_utf8_lossy(&body).into_owned())
            }
            Err(error) => panic!("{}: invalid success JSON: {error}", route.operation),
        }
    }

    async fn detail(&self, ticket: &str) -> Value {
        workspace_json(
            self.http
                .get(format!(
                    "{}/api/w/{}/tickets/{ticket}",
                    self.audience, self.workspace
                ))
                .bearer_auth(&self.token),
            StatusCode::OK,
        )
        .await
    }

    async fn events(&self, ticket_id: &str, kind: &str) -> i64 {
        self.db
            .query_one(
                "SELECT count(*) FROM yoi_catalog.typed_ticket_events
             WHERE workspace_id=$1 AND ticket_id=$2 AND kind=$3",
                &[&self.workspace, &ticket_id, &kind],
            )
            .await
            .unwrap()
            .get(0)
    }
}

#[derive(Clone)]
struct NoModel;

#[async_trait::async_trait]
impl LlmClient for NoModel {
    async fn stream(&self, _: LlmRequest) -> Result<ResponseStream, ClientError> {
        unreachable!("the existing Tool path is called directly")
    }

    fn clone_boxed(&self) -> Box<dyn LlmClient> {
        Box::new(Self)
    }
}

async fn run_relation_tool(
    f: &Fixture,
    worker: &str,
    operation: &str,
    child: &str,
    target: &str,
) -> Result<(), String> {
    let client =
        RuntimeOwnedWorkspaceClient::new(&f.workspace, &f.audience, &f.runtime.identity_id, worker)
            .with_runtime_request_source(&f.runtime, &f.audience);
    let mut mounts = WipMountRegistry::new();
    let namespace = mounts.allocate_namespace("ticket", "tickets").unwrap();
    mount_workspace_http_ticket_wip(
        &mut mounts,
        Arc::new(client),
        TicketFeatureAccess::workspace_authoring(),
        &namespace,
    )
    .unwrap();
    let mut engine = Engine::<_, Mutable, ()>::new_annotated(NoModel);
    install_wip_mode_with_mounts(&mut engine, "classification-e2e".into(), mounts).unwrap();
    let tools = engine.tool_server_handle();
    tools.flush_pending();
    let path = format!("/tickets/{child}");
    tools
        .call_tool(
            "Inspect",
            &json!({ "path": path }).to_string(),
            ToolExecutionContext::direct(),
        )
        .await
        .unwrap();
    let input = json!({ "path": path, "interface": { "scope": "/", "name": "yoi.ticket/item/v2" }, "operation": operation,
        "arguments": { "target": format!("/tickets/{target}"), "kind": "related" } });
    tools
        .call_tool("Invoke", &input.to_string(), ToolExecutionContext::direct())
        .await
        .map(|_| ())
        .map_err(|error| error.to_string())
}

async fn existing_worker_relation_flow(f: &Fixture, full: &str, child: &Value, parent: &Value) {
    // Same relation permissions as the successful caller, but no body-read grant.
    let no_read = f
        .registered_worker(&[
            "ticket.relation.read",
            "ticket.relation.record",
            "ticket.relation.remove",
        ])
        .await;
    let child_key = text(&child["resource_key"]);
    let parent_key = text(&parent["resource_key"]);
    let get = f.route(TICKET_GET, child_key);
    let denied = f
        .send_signed(&no_read, &get, None, StatusCode::FORBIDDEN, true)
        .await;
    assert_no_ticket_data(&denied);
    let before = f.detail(child_key).await;
    let error = run_relation_tool(f, &no_read, "record_relation", child_key, parent_key)
        .await
        .unwrap_err();
    assert!(
        error.to_ascii_lowercase().contains("permission"),
        "expected independent body-read denial: {error}"
    );
    assert_eq!(f.detail(child_key).await, before);

    run_relation_tool(f, full, "record_relation", child_key, parent_key)
        .await
        .unwrap();
    let recorded = f.detail(child_key).await;
    assert_ne!(recorded["relations"], before["relations"]);
    let error = run_relation_tool(f, &no_read, "remove_relation", child_key, parent_key)
        .await
        .unwrap_err();
    assert!(
        error.to_ascii_lowercase().contains("permission"),
        "expected independent body-read denial: {error}"
    );
    assert_eq!(f.detail(child_key).await, recorded);
    run_relation_tool(f, full, "remove_relation", child_key, parent_key)
        .await
        .unwrap();
    assert_eq!(f.detail(child_key).await["relations"], before["relations"]);
}

async fn create_workspace(http: &Client, audience: &str, token: &str, key: &str) -> String {
    let created = workspace_json(
        http.post(format!("{audience}{WORKSPACES}"))
            .bearer_auth(token)
            .json(&json!({"operation_key":key,"display_name":key})),
        StatusCode::CREATED,
    )
    .await;
    text(&created["workspace"]["workspace_id"]).into()
}

async fn create_ticket(f: &Fixture, workspace: &str, slug: &str, title: &str) -> Value {
    workspace_json(
        f.http
            .post(format!("{}/api/w/{workspace}/tickets", f.audience))
            .bearer_auth(&f.token)
            .json(&json!({
                "title":title, "slug":slug, "body":PRIVATE_BODY, "kind":"task", "priority":"P2",
                "workflow_state":"open", "labels":[], "risk_flags":[], "targets":[],
            })),
        StatusCode::OK,
    )
    .await
}

fn text(value: &Value) -> &str {
    value
        .as_str()
        .unwrap_or_else(|| panic!("expected JSON string, got {value}"))
}

async fn tags(f: &Fixture, full: &str, limited: &str, child: &Value) {
    let key = text(&child["resource_key"]);
    let id = text(&child["id"]);
    let list = f.route(TAG_LIST, "").with_query("limit=1");
    let mutate = f.route(TAG_MUTATE, "");
    let set = f.route(TAG_SET, key);
    assert_eq!(
        f.signed(limited, &list, None, StatusCode::OK).await,
        json!([])
    );
    let before = f.detail(key).await;

    let create =
        json!({"operation_key":"create-tag", "action":{"kind":"create","name":"  Needs Review  "}});
    let created = f
        .signed(limited, &mutate, Some(&create), StatusCode::OK)
        .await;
    let tag = text(&created["id"]);
    assert_eq!(created["name"], "Needs Review");
    assert_eq!(created["workspace_id"], f.workspace);
    assert_eq!(created["last_operation_key"], "create-tag");
    assert_eq!(created["deleted"], false);
    let attach = json!({"operation_key":"attach-tag","expected_tag_ids":[],"tag_ids":[tag]});
    f.signed(limited, &set, Some(&attach), StatusCode::FORBIDDEN)
        .await;
    let attached = f.signed(full, &set, Some(&attach), StatusCode::OK).await;
    assert_eq!(attached, json!([created]));

    let rename = json!({"operation_key":"rename-tag","action":{
        "kind":"rename","tag_id":tag,"expected_last_operation_key":"create-tag","name":"Reviewed"
    }});
    f.signed(limited, &mutate, Some(&rename), StatusCode::FORBIDDEN)
        .await;
    let renamed = f.signed(full, &mutate, Some(&rename), StatusCode::OK).await;
    f.signed(full, &mutate, Some(&create), StatusCode::CONFLICT)
        .await;
    assert_eq!(renamed["id"], tag);
    assert_eq!(renamed["name"], "Reviewed");
    assert_eq!(
        f.signed(limited, &list, None, StatusCode::OK).await,
        json!([renamed])
    );
    assert_eq!(f.detail(key).await["tags"], json!([renamed]));

    let stale_set = json!({"operation_key":"stale-tag-set","expected_tag_ids":[],"tag_ids":[]});
    f.signed(full, &set, Some(&stale_set), StatusCode::CONFLICT)
        .await;
    let detach = json!({"operation_key":"detach-tag","expected_tag_ids":[tag],"tag_ids":[]});
    assert_eq!(
        f.signed(full, &set, Some(&detach), StatusCode::OK).await,
        json!([])
    );
    assert_eq!(f.detail(key).await["tags"], json!([]));
    let reattach = json!({"operation_key":"reattach-tag","expected_tag_ids":[],"tag_ids":[tag]});
    assert_eq!(
        f.signed(full, &set, Some(&reattach), StatusCode::OK).await,
        json!([renamed])
    );

    let stale_delete = json!({"operation_key":"stale-delete-tag","action":{
        "kind":"delete","tag_id":tag,"expected_last_operation_key":"create-tag"
    }});
    f.signed(full, &mutate, Some(&stale_delete), StatusCode::CONFLICT)
        .await;
    let delete = json!({"operation_key":"delete-tag","action":{
        "kind":"delete","tag_id":tag,"expected_last_operation_key":renamed["last_operation_key"]
    }});
    f.signed(limited, &mutate, Some(&delete), StatusCode::FORBIDDEN)
        .await;
    let deleted = f.signed(full, &mutate, Some(&delete), StatusCode::OK).await;
    assert_eq!(deleted["id"], tag);
    assert_eq!(deleted["deleted"], true);

    assert_eq!(
        f.signed(limited, &mutate, Some(&create), StatusCode::OK)
            .await,
        created
    );
    assert_eq!(
        f.signed(full, &set, Some(&attach), StatusCode::OK).await,
        attached
    );
    assert_eq!(
        f.signed(full, &mutate, Some(&delete), StatusCode::OK).await,
        deleted
    );
    let mut different_create = create.clone();
    different_create["action"]["name"] = json!("Not the original request");
    f.signed(
        limited,
        &mutate,
        Some(&different_create),
        StatusCode::CONFLICT,
    )
    .await;
    assert_eq!(
        f.signed(limited, &list, None, StatusCode::OK).await,
        json!([])
    );
    let after = f.detail(key).await;
    assert_eq!(after["tags"], json!([]));
    assert_eq!(after["content_digest"], before["content_digest"]);
    assert_eq!(after["state"], before["state"]);
    assert_eq!(
        f.events(id, "tags_changed").await,
        4,
        "attach, detach, reattach, delete; no replay events"
    );
}

async fn parents(f: &Fixture, full: &str, limited: &str, child: &Value, parent: &Value) {
    let child_key = text(&child["resource_key"]);
    let parent_key = text(&parent["resource_key"]);
    let get = f.route(PARENT_GET, child_key);
    let put = f.route(PARENT_SET, child_key);
    let children = f.route(CHILDREN, parent_key).with_query("limit=1");
    let empty = f.signed(limited, &get, None, StatusCode::OK).await;
    assert_eq!(
        empty["observation"],
        json!({"parent_ticket_id":null,"last_operation_key":null})
    );
    let input =
        json!({"expected":empty["observation"],"parent":parent_key,"operation_key":"set-parent"});
    let linked = f.signed(full, &put, Some(&input), StatusCode::OK).await;
    assert_eq!(
        linked["binding"],
        json!({
            "child":child_key,"child_id":child["id"],"parent":parent_key,"parent_id":parent["id"],
            "parent_key":parent_key,"operation_key":"set-parent",
        })
    );
    f.signed(limited, &put, Some(&input), StatusCode::CONFLICT)
        .await;
    let observed = f.signed(limited, &get, None, StatusCode::OK).await;
    assert_eq!(observed["observation"], linked["observation"]);
    assert_eq!(observed["observation"]["last_operation_key"], "set-parent");
    let parent_summary = f
        .signed(
            limited,
            &f.route(LINK_SUMMARY, parent_key),
            None,
            StatusCode::OK,
        )
        .await;
    assert_eq!(
        parent_summary,
        json!({
            "id":parent["id"],"resource_key":parent_key,"title":"Classification parent",
            "state":"open","closure_reason":null,
        })
    );
    assert_eq!(observed["parent"], parent_summary);
    let page = f.signed(limited, &children, None, StatusCode::OK).await;
    assert_eq!(
        page,
        json!({
            "parent_ticket_id":parent["id"],"items":[{
                "id":child["id"],"resource_key":child_key,"title":"Classification child",
                "state":"open","closure_reason":null,
            }],"next_cursor":null,"has_more":false,
        })
    );

    let stale =
        json!({"expected":empty["observation"],"parent":null,"operation_key":"stale-parent"});
    f.signed(full, &put, Some(&stale), StatusCode::CONFLICT)
        .await;
    let clear =
        json!({"expected":observed["observation"],"parent":null,"operation_key":"clear-parent"});
    f.signed(limited, &put, Some(&clear), StatusCode::FORBIDDEN)
        .await;
    assert_eq!(
        f.signed(limited, &get, None, StatusCode::OK).await,
        observed
    );
    let cleared = f.signed(full, &put, Some(&clear), StatusCode::OK).await;
    assert_eq!(
        cleared["binding"],
        json!({
            "child":child_key,"child_id":child["id"],"parent":null,"parent_id":null,
            "parent_key":null,"operation_key":"clear-parent",
        })
    );
    assert_eq!(
        f.signed(full, &put, Some(&input), StatusCode::OK).await,
        linked
    );
    let current = f.signed(limited, &get, None, StatusCode::OK).await;
    assert_eq!(current["ticket_id"], child["id"]);
    assert_eq!(current["parent"], Value::Null);
    assert_eq!(
        current["observation"],
        json!({"parent_ticket_id":null,"last_operation_key":"clear-parent"})
    );
    assert_eq!(
        f.signed(limited, &children, None, StatusCode::OK).await["items"],
        json!([])
    );
    assert_eq!(f.events(text(&child["id"]), "parent_changed").await, 2);
}

async fn relations(f: &Fixture, full: &str, limited: &str, child: &Value, parent: &Value) {
    let key = text(&child["resource_key"]);
    let record = f.route(RELATION_RECORD, key);
    let remove = f.route(RELATION_REMOVE, key);
    let view = f.route(RELATION_VIEW, key);
    let search = f.route(RELATION_QUERY, "");
    let input =
        json!({"kind":"depends_on","target":parent["resource_key"],"note":"Fixture dependency"});
    let saved = f
        .signed(limited, &record, Some(&input), StatusCode::OK)
        .await;
    assert_eq!(saved["ticket_id"], child["id"]);
    assert_eq!(saved["target"], parent["id"]);
    assert_eq!(saved["kind"], "depends_on");
    assert_eq!(saved["note"], "Fixture dependency");
    assert_eq!(
        saved["author"],
        format!("worker:{}/{limited}", f.runtime.identity_id)
    );
    assert_eq!(
        f.signed(limited, &view, None, StatusCode::OK).await["outgoing"],
        json!([saved])
    );
    let reverse = f
        .signed(
            limited,
            &f.route(RELATION_VIEW, text(&parent["resource_key"])),
            None,
            StatusCode::OK,
        )
        .await;
    assert_eq!(reverse["incoming"][0]["source_ticket"], child["id"]);
    let filter = json!({"ticket":{"Query":key},"kind":"depends_on"});
    f.signed(limited, &search, Some(&filter), StatusCode::FORBIDDEN)
        .await;
    assert_eq!(
        f.signed(full, &search, Some(&filter), StatusCode::OK).await,
        json!([saved])
    );

    let exact = json!({"kind":"depends_on","target":parent["resource_key"]});
    f.signed(limited, &remove, Some(&exact), StatusCode::FORBIDDEN)
        .await;
    assert_eq!(
        f.signed(full, &search, Some(&filter), StatusCode::OK).await,
        json!([saved])
    );
    assert_eq!(
        f.signed(full, &remove, Some(&exact), StatusCode::OK).await,
        saved
    );
    assert_eq!(
        f.signed(full, &search, Some(&filter), StatusCode::OK).await,
        json!([])
    );
    assert_eq!(
        f.signed(limited, &view, None, StatusCode::OK).await["outgoing"],
        json!([])
    );
}

fn assert_no_ticket_data(body: &Value) {
    assert!(body.get("id").is_none() && body.get("ticket_id").is_none());
    assert!(body.get("parent").is_none() && body.get("items").is_none());
    let body = body.to_string();
    assert!(!body.contains(FOREIGN_TITLE) && !body.contains(PRIVATE_BODY));
}

struct SignedCatalog {
    product: Product,
    #[cfg(not(feature = "postgres-catalog-validation"))]
    config: std::path::PathBuf,
    #[cfg(not(feature = "postgres-catalog-validation"))]
    runtime: super::worker_authority::IsolatedWorkerRuntime,
    server: super::ProductCliProcess,
    pg: PgFixture,
    driver: tokio::task::JoinHandle<Result<(), tokio_postgres::Error>>,
    fixture: Fixture,
}

impl SignedCatalog {
    async fn start() -> Self {
        let pg = PgFixture::start().await;
        let pg_config = pg.config();
        let (db, connection) = pg_config.connect(NoTls).await.unwrap();
        let driver = tokio::spawn(connection);
        #[cfg(feature = "postgres-catalog-validation")]
        let product = Product::new();
        #[cfg(not(feature = "postgres-catalog-validation"))]
        let product = Product::with_selector(super::CatalogSelector::Product);
        let config = product.config("catalog.toml", &pg_config, CATALOG_ID);
        let http = Client::builder()
            .timeout(WAIT)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .build()
            .unwrap();
        let server = product.serve(&config, true);
        let audience = ready(&server, &http).await;
        let owner = product.hosting_admin(&config, "classification-owner");
        let token = text(&owner["access_token"]);
        let workspace = create_workspace(&http, &audience, token, "classification").await;
        #[cfg(not(feature = "postgres-catalog-validation"))]
        let (server, runtime) = {
            use super::worker_authority::IsolatedWorkerRuntime;
            let runtime =
                IsolatedWorkerRuntime::launch(&db, &workspace, &audience, false, None, |app| app)
                    .await;
            let registration = workspace_json(
                http.post(format!("{audience}/api/w/{workspace}/runtimes"))
                    .bearer_auth(token)
                    .json(&json!({
                        "endpoint": format!("http://{}", runtime.endpoint),
                        "public_bundle": { "identity_id": runtime.runtime_key.identity_id,
                                           "public_key": runtime.runtime_key.public_key },
                    })),
                StatusCode::CREATED,
            )
            .await;
            assert_eq!(registration["runtime_id"], runtime.runtime_key.identity_id);
            server.shutdown().unwrap();
            IsolatedWorkerRuntime::configure_endpoint(
                &config,
                "runtime_endpoint",
                runtime.endpoint,
            );
            let connected = product.command(&[
                "serve",
                "--listen",
                audience.strip_prefix("http://").unwrap(),
                super::CatalogSelector::Product.flag(),
                config.to_str().unwrap(),
            ]);
            assert_eq!(ready(&connected, &http).await, audience);
            (connected, runtime)
        };
        let f = Fixture {
            db,
            http,
            audience,
            token: token.into(),
            account: text(&owner["user"]["account_id"]).into(),
            workspace,
            #[cfg(not(feature = "postgres-catalog-validation"))]
            runtime: runtime.runtime_key.clone(),
            #[cfg(feature = "postgres-catalog-validation")]
            runtime: RuntimeIdentityMaterial::generate("catalog-classification-runtime").unwrap(),
        };
        f.db.batch_execute("SET statement_timeout = '5s'")
            .await
            .unwrap();
        #[cfg(feature = "postgres-catalog-validation")]
        {
            let fingerprint =
                yoi_workspace_server::workspace_signing_identity::public_key_fingerprint(
                    &f.runtime.public_key,
                )
                .unwrap();
            f.db.execute(
                "INSERT INTO yoi_catalog.workspace_runtime_bindings
         (workspace_id,runtime_id,display_name,base_url,public_key,public_key_fingerprint,
          binding_id,authentication_mode,created_at,updated_at)
         VALUES ($1,$2,'Classification fixture Runtime','https://runtime.invalid',$3,$4,
                 'classification-binding','workspace_identity','1','1')",
                &[
                    &f.workspace,
                    &f.runtime.identity_id,
                    &f.runtime.public_key,
                    &fingerprint,
                ],
            )
            .await
            .unwrap();
        }
        Self {
            product,
            #[cfg(not(feature = "postgres-catalog-validation"))]
            config,
            #[cfg(not(feature = "postgres-catalog-validation"))]
            runtime,
            server,
            pg,
            driver,
            fixture: f,
        }
    }

    #[cfg(not(feature = "postgres-catalog-validation"))]
    async fn restart(self) -> Self {
        let Self {
            product,
            config,
            runtime,
            server,
            pg,
            driver,
            fixture,
        } = self;
        server.shutdown().unwrap();
        let server = product.command(&[
            "serve",
            "--listen",
            fixture.audience.strip_prefix("http://").unwrap(),
            super::CatalogSelector::Product.flag(),
            config.to_str().unwrap(),
        ]);
        assert_eq!(ready(&server, &fixture.http).await, fixture.audience);
        Self {
            product,
            config,
            runtime,
            server,
            pg,
            driver,
            fixture,
        }
    }

    async fn finish(self) {
        let Self {
            product,
            #[cfg(not(feature = "postgres-catalog-validation"))]
            runtime,
            server,
            mut pg,
            driver,
            fixture,
            ..
        } = self;
        server.shutdown().unwrap();
        #[cfg(not(feature = "postgres-catalog-validation"))]
        runtime.finish().await;
        drop(fixture);
        tokio::time::timeout(WAIT, driver)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        pg.stop();
        product.finish();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn existing_worker_client_requires_ticket_read_for_record_and_remove() {
    let catalog = SignedCatalog::start().await;
    let f = &catalog.fixture;
    let child = create_ticket(f, &f.workspace, "worker-child", "Worker Child").await;
    let parent = create_ticket(f, &f.workspace, "worker-target", "Worker Target").await;
    let full = f
        .registered_worker(&[
            "ticket.read",
            "ticket.relation.read",
            "ticket.relation.record",
            "ticket.relation.remove",
        ])
        .await;
    existing_worker_relation_flow(f, &full, &child, &parent).await;

    // Even a valid body-read grant cannot disclose the old detail route's parent metadata
    // without a separate relation-read grant. A human credential is not an alternate path.
    let body_reader = f.registered_worker(&["ticket.read"]).await;
    let get = f.route(TICKET_GET, text(&child["resource_key"]));
    assert_no_ticket_data(
        &f.send_signed(&body_reader, &get, None, StatusCode::FORBIDDEN, true)
            .await,
    );
    #[cfg(not(feature = "postgres-catalog-validation"))]
    let catalog = {
        let writer = f.registered_worker(FULL).await;
        let key = text(&child["resource_key"]);
        let get = f.route(TICKET_GET, key);
        let tag = f
            .signed(
                &writer,
                &f.route(TAG_MUTATE, ""),
                Some(&json!({
                    "operation_key":"restart-tag", "action":{"kind":"create","name":"Retained tag"}
                })),
                StatusCode::OK,
            )
            .await;
        f.signed(
            &writer,
            &f.route(TAG_SET, key),
            Some(&json!({
                "operation_key":"restart-set", "expected_tag_ids":[], "tag_ids":[tag["id"]]
            })),
            StatusCode::OK,
        )
        .await;
        f.signed(&writer, &f.route(PARENT_SET, key), Some(&json!({
            "operation_key":"restart-parent", "expected":{"parent_ticket_id":null,"last_operation_key":null},
            "parent":parent["resource_key"]
        })), StatusCode::OK).await;
        run_relation_tool(
            f,
            &writer,
            "record_relation",
            key,
            text(&parent["resource_key"]),
        )
        .await
        .unwrap();
        let before = f.signed(&writer, &get, None, StatusCode::OK).await;
        let catalog = catalog.restart().await;
        let f = &catalog.fixture;
        let after = f
            .signed(&writer, &f.route(TICKET_GET, key), None, StatusCode::OK)
            .await;
        assert_eq!(after, before);
        let receipt =
            f.db.query_one(
                "SELECT
            (SELECT count(*) FROM yoi_catalog.workspace_tag_operations
             WHERE workspace_id=$1 AND operation_key='restart-tag'),
            (SELECT count(*) FROM yoi_catalog.typed_ticket_parent_operations
             WHERE workspace_id=$1 AND operation_key='restart-parent')",
                &[&f.workspace],
            )
            .await
            .unwrap();
        assert_eq!((receipt.get::<_, i64>(0), receipt.get::<_, i64>(1)), (1, 1));
        let next = create_ticket(f, &f.workspace, "restart-next", "Next Ticket").await;
        assert_eq!(next["resource_key"], "T-3");
        catalog
    };
    catalog.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn product_signed_ticket_classification_and_links_use_current_postgres_authority() {
    let catalog = SignedCatalog::start().await;
    let f = &catalog.fixture;
    let child = create_ticket(
        f,
        &f.workspace,
        "classification-child",
        "Classification child",
    )
    .await;
    let parent = create_ticket(
        f,
        &f.workspace,
        "classification-parent",
        "Classification parent",
    )
    .await;

    let foreign_workspace =
        create_workspace(&f.http, &f.audience, &f.token, "classification-foreign").await;
    let foreign = create_ticket(f, &foreign_workspace, FOREIGN_SLUG, FOREIGN_TITLE).await;
    // The adopted core authority requires matching allocation provenance.
    let full = f.registered_worker(FULL).await;
    let limited = f.registered_worker(LIMITED).await;
    tags(f, &full, &limited, &child).await;
    parents(f, &full, &limited, &child, &parent).await;
    relations(f, &full, &limited, &child, &parent).await;

    for selector in [FOREIGN_SLUG, "T-99999"] {
        let unknown = f.route(LINK_SUMMARY, selector);
        assert_no_ticket_data(&f.signed(&full, &unknown, None, StatusCode::NOT_FOUND).await);
    }
    // The owner is a valid bearer in both Workspaces. A proof for the foreign
    // path has no registered Runtime binding there and must not fall back.
    let foreign_get = Route::new(
        &foreign_workspace,
        PARENT_GET,
        text(&foreign["resource_key"]),
    );
    let foreign_control = workspace_json(
        f.http
            .get(format!("{}{}", f.audience, foreign_get.path))
            .bearer_auth(&f.token),
        StatusCode::OK,
    )
    .await;
    assert_eq!(foreign_control["ticket_id"], foreign["id"]);
    assert_no_ticket_data(
        &f.send_signed(&full, &foreign_get, None, StatusCode::UNAUTHORIZED, true)
            .await,
    );

    let get = f.route(PARENT_GET, text(&child["resource_key"]));
    let live = f.signed(&full, &get, None, StatusCode::OK).await;
    assert_eq!(live["ticket_id"], child["id"]);
    assert_eq!(
        f.db.execute(
            "UPDATE yoi_catalog.core_worker_execution_grants SET revoked=1
         WHERE workspace_id=$1 AND runtime_id=$2 AND worker_id=$3",
            &[&f.workspace, &f.runtime.identity_id, &full],
        )
        .await
        .unwrap(),
        1
    );
    let bearer_control = workspace_json(
        f.http
            .get(format!("{}{}", f.audience, get.path))
            .bearer_auth(&f.token),
        StatusCode::OK,
    )
    .await;
    assert_eq!(bearer_control, live);
    assert_no_ticket_data(
        &f.send_signed(&full, &get, None, StatusCode::FORBIDDEN, true)
            .await,
    );
    let denied_create = json!({"operation_key":"revoked-create","action":{"kind":"create","name":"Must not persist"}});
    f.send_signed(
        &full,
        &f.route(TAG_MUTATE, ""),
        Some(&denied_create),
        StatusCode::FORBIDDEN,
        true,
    )
    .await;
    assert_eq!(
        f.signed(&limited, &f.route(TAG_LIST, ""), None, StatusCode::OK)
            .await,
        json!([])
    );

    catalog.finish().await;
}
