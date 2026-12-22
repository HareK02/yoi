//! Signed Ticket classification on the isolated product catalog. The body and
//! canonical child use the real Subject Body Start and Worker Control lifecycle.

use super::drive_content::wait_for_pg_lock;
use super::worker_authority::IsolatedWorkerRuntime;
use super::{
    CATALOG_ID, Client, NoTls, Path, PgFixture, Product, RequestBuilder, StatusCode, Value, WAIT,
    WORKSPACES, fs, json, ready,
};
use reqwest::Method;
use serde::de::DeserializeOwned;
use server_api::{
    ApiContract, BrowserCreateWorkerResponse, CreateWorkspaceWorkerRequest, HttpMethod,
    ServerApiMetadata, SubjectBodyDisposition, SubjectBodyObservation, SubjectBodyRef,
    SubjectBodyResponse, SubjectBodyStartRequest,
    authorization::{
        PermissionResource, ScopedPermission, SubjectPermissions, WorkerExecutionGrant,
    },
    launch_policy::WorkerCreationAuthorization,
    subject_policy::{
        SubjectPermissionPolicyAction, SubjectPermissionPolicyMutation,
        SubjectPermissionPolicyMutationResponse, SubjectPermissionPolicyResponse,
    },
};
use worker_runtime::auth::{
    RUNTIME_REQUEST_SOURCE_PROOF_HEADER, RuntimeRequestSourceSigner, WORKSPACE_REQUEST_PERMISSION,
    decode_runtime_request_source_claims,
};
use yoi_workspace_server::{
    FeatureStorage,
    policy_config::AssignmentSource,
    subjektiv::{
        CanonicalPermissionSource, SubjectRole, SubjektivStore, subject_worker_singleton_key,
    },
};

const TAG_MUTATE: &str = "workspace_ticket_tag_mutate";
const TAG_SET: &str = "ticket_tags_set";
const PARENT_GET: &str = "ticket_parent_get";
const PARENT_SET: &str = "ticket_parent_set";
const SUMMARY: &str = "ticket_link_summary_get";
const RELATION_RECORD: &str = "ticket_relation_record";
const RELATION_VIEW: &str = "ticket_relation_view";
const EXECUTION: &[&str] = &["ticket.tag.create", "ticket.tags.set"];
const DELEGATION: &[&str] = &[
    "ticket.relation.read",
    "ticket.relation.record",
    "ticket.relation.remove",
];
const ALLOWED_SLUG: &str = "subject-classification-parent";
const FOREIGN_SLUG: &str = "subject-classification-foreign";
const FOREIGN_TITLE: &str = "Foreign fixture title";
const LOCAL_TITLE: &str = "Other local fixture title";

struct Route {
    method: Method,
    path: String,
}

impl Route {
    fn ticket(workspace: &str, operation: &str, ticket: &str) -> Self {
        let entry = ServerApiMetadata::OPERATIONS
            .iter()
            .find(|entry| entry.operation_id == operation)
            .expect("existing Ticket operation metadata");
        let method = match entry.method {
            HttpMethod::Get => Method::GET,
            HttpMethod::Post => Method::POST,
            HttpMethod::Put => Method::PUT,
            _ => panic!("unexpected method for {operation}"),
        };
        let path = entry
            .path
            .replace("{workspace_id}", workspace)
            .replace("{id}", ticket);
        assert!(!path.contains('{'));
        Self { method, path }
    }
}

// Report statuses and fixture stages, never the proof, bearer, launch responses,
// or unexpected response bodies.
async fn checked<T: DeserializeOwned>(
    request: RequestBuilder,
    expected: StatusCode,
    stage: &str,
) -> T {
    let response = request
        .send()
        .await
        .unwrap_or_else(|_| panic!("{stage}: HTTP transport failed"));
    assert_eq!(response.status(), expected, "{stage}");
    let bytes = response
        .bytes()
        .await
        .unwrap_or_else(|_| panic!("{stage}: HTTP body unavailable"));
    serde_json::from_slice(&bytes).unwrap_or_else(|_| panic!("{stage}: invalid response JSON"))
}

fn text(value: &Value) -> &str {
    value.as_str().expect("expected string in fixture response")
}

struct Fixture<'a> {
    http: &'a Client,
    db: &'a tokio_postgres::Client,
    backend: &'a str,
    workspace: &'a str,
    owner: &'a str,
    runtime: &'a IsolatedWorkerRuntime,
}

impl Fixture<'_> {
    fn owner(&self, route: &Route) -> RequestBuilder {
        self.http
            .request(
                route.method.clone(),
                format!("{}{}", self.backend, route.path),
            )
            .bearer_auth(self.owner)
    }

    fn signed(
        &self,
        worker: &str,
        route: &Route,
        input: Option<&impl serde::Serialize>,
    ) -> (RequestBuilder, String) {
        let bytes = input
            .map(|value| serde_json::to_vec(value).unwrap())
            .unwrap_or_default();
        let proof = RuntimeRequestSourceSigner::from_identity(&self.runtime.runtime_key)
            .issue(
                self.backend,
                self.workspace,
                Some(worker),
                WORKSPACE_REQUEST_PERMISSION,
                route.method.as_str(),
                &route.path,
                &bytes,
                chrono::Utc::now().timestamp(),
                60,
            )
            .unwrap_or_else(|_| panic!("fixture Runtime failed to sign the request"));
        let jti = decode_runtime_request_source_claims(&proof)
            .unwrap_or_else(|_| panic!("fixture could not read the proof JTI"))
            .jti;
        let mut request = self
            .http
            .request(
                route.method.clone(),
                format!("{}{}", self.backend, route.path),
            )
            .header(RUNTIME_REQUEST_SOURCE_PROOF_HEADER, proof);
        if input.is_some() {
            request = request
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(bytes);
        }
        (request, jti)
    }

    async fn proof_consumed(&self, jti: &str) -> bool {
        self.db
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM yoi_catalog.worker_mutation_source_proof_jtis
             WHERE workspace_id=$1 AND runtime_id=$2 AND jti=$3)",
                &[&self.workspace, &self.runtime.runtime_key.identity_id, &jti],
            )
            .await
            .unwrap()
            .get(0)
    }

    async fn ticket(
        &self,
        worker: &str,
        route: &Route,
        input: Option<&Value>,
        status: StatusCode,
        stage: &str,
    ) -> Value {
        let (request, jti) = self.signed(worker, route, input);
        let answer = checked(request, status, stage).await;
        assert!(
            self.proof_consumed(&jti).await,
            "{stage}: signed proof was not consumed"
        );
        answer
    }

    async fn assert_live(&self, worker: &str) {
        let workers = self.runtime.runtime.list_workers().unwrap();
        let live = workers
            .iter()
            .find(|entry| entry.worker_id.to_string() == worker)
            .expect("Worker was not started on the isolated Runtime");
        assert_eq!(live.workspace_id.as_deref(), Some(self.workspace));
        assert_eq!(live.lifecycle, protocol::WorkerLifecycleState::Active);
        let reserved: bool = self
            .db
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM yoi_catalog.worker_create_reservations r
             JOIN yoi_catalog.worker_registry w USING (workspace_id,runtime_id,worker_id)
             WHERE r.workspace_id=$1 AND r.runtime_id=$2 AND r.worker_id=$3 AND r.state='created')",
                &[
                    &self.workspace,
                    &self.runtime.runtime_key.identity_id,
                    &worker,
                ],
            )
            .await
            .unwrap()
            .get(0);
        assert!(
            reserved,
            "expected a finalized reservation and registered Worker"
        );
    }

    async fn spawn(&self, body: &SubjectBodyRef, operation_id: &str) -> String {
        let selection: AssignmentSource = serde_json::from_value(json!({
            "namespaces":[{"namespace":"ticket", "keys":DELEGATION}]
        }))
        .unwrap();
        let input = CreateWorkspaceWorkerRequest {
            runtime_id: body.runtime_id.clone(),
            display_name: "Subject-delegated Ticket fixture".into(),
            singleton_key: None,
            profile: Some("builtin:coder".into()),
            initial_submit: Vec::new(),
            workdir_attachments: Vec::new(),
            feature_connections: Default::default(),
            control_operation_id: Some(operation_id.into()),
            authorization: WorkerCreationAuthorization::Assignment {
                assignment: Some(selection.assignment()),
            },
        };
        let route = Route {
            method: Method::POST,
            path: format!("/api/w/{}/worker-control/workers", self.workspace),
        };
        let (request, jti) = self.signed(&body.worker_id, &route, Some(&input));
        let child: BrowserCreateWorkerResponse =
            checked(request, StatusCode::OK, operation_id).await;
        assert!(self.proof_consumed(&jti).await);
        assert_eq!(child.workspace_id, self.workspace);
        assert_eq!(child.runtime_id, body.runtime_id);
        assert_eq!(child.worker.worker_id, child.worker_id);
        assert!(child.worker.singleton_key.is_none());
        assert_ne!(child.worker_id, body.worker_id);
        self.assert_live(&child.worker_id).await;
        child.worker_id
    }

    async fn history(&self, ticket: &str) -> [i64; 4] {
        let row = self.db.query_one(
            "SELECT
              (SELECT count(*) FROM yoi_catalog.typed_ticket_events WHERE workspace_id=$1 AND ticket_id=$2 AND kind='tags_changed'),
              (SELECT count(*) FROM yoi_catalog.typed_ticket_events WHERE workspace_id=$1 AND ticket_id=$2 AND kind='parent_changed'),
              (SELECT count(*) FROM yoi_catalog.workspace_tag_operations WHERE workspace_id=$1),
              (SELECT count(*) FROM yoi_catalog.typed_ticket_parent_operations WHERE workspace_id=$1 AND ticket_id=$2)",
            &[&self.workspace, &ticket],
        ).await.unwrap();
        [row.get(0), row.get(1), row.get(2), row.get(3)]
    }
}

fn native_store(parked_catalog: &Path, workspace: &str) -> (FeatureStorage, SubjektivStore) {
    assert!(!parked_catalog.exists());
    let storage = FeatureStorage::for_server_database(parked_catalog).unwrap();
    let scope = storage.workspace(workspace).unwrap();
    let registration = SubjektivStore::register(&scope).unwrap();
    let store = SubjektivStore::open(&scope, &registration).unwrap();
    (storage, store)
}

async fn create_workspace(http: &Client, backend: &str, owner: &str, key: &str) -> String {
    let value: Value = checked(
        http.post(format!("{backend}{WORKSPACES}"))
            .bearer_auth(owner)
            .json(&json!({"operation_key":key,"display_name":key})),
        StatusCode::CREATED,
        "create classification fixture Workspace",
    )
    .await;
    text(&value["workspace"]["workspace_id"]).to_owned()
}

async fn create_ticket(
    http: &Client,
    backend: &str,
    owner: &str,
    workspace: &str,
    slug: &str,
    title: &str,
) -> Value {
    checked(
        http.post(format!("{backend}/api/w/{workspace}/tickets"))
            .bearer_auth(owner)
            .json(
                &json!({"slug":slug,"title":title,"body":"Synthetic classification fixture",
            "kind":"task","priority":"P2","labels":[],"risk_flags":[],"targets":[]}),
            ),
        StatusCode::OK,
        "create classification fixture Ticket",
    )
    .await
}

async fn replace_policy(
    request: RequestBuilder,
    operation_id: &str,
    expected: Option<String>,
    execution: &[&str],
    delegation: &[&str],
) -> String {
    // Same startup keys as the adopted Body Start test; the Ticket keys use
    // their own execution/delegation lanes, with no caller-supplied scope.
    let execution: AssignmentSource = serde_json::from_value(json!({"namespaces":[
        {"namespace":"session","keys":["session.record"]},
        {"namespace":"worker","keys":["worker.create"]},
        {"namespace":"journal","keys":["journal.startup.read","journal.startup.supply"]},
        {"namespace":"memory","keys":["memory.resident.read","memory.resident.supply"]},
        {"namespace":"ticket","keys":execution}
    ]}))
    .unwrap();
    let delegation: AssignmentSource = serde_json::from_value(json!({
        "namespaces":[{"namespace":"ticket","keys":delegation}]
    }))
    .unwrap();
    let input = SubjectPermissionPolicyMutation {
        operation_id: operation_id.into(),
        expected_change_id: expected,
        action: SubjectPermissionPolicyAction::Replace {
            execution: execution.assignment(),
            delegation: delegation.assignment(),
        },
    };
    let saved: SubjectPermissionPolicyMutationResponse =
        checked(request.json(&input), StatusCode::OK, operation_id).await;
    let change = saved.change_id.expect("saved policy change ID");
    assert_ne!(input.expected_change_id.as_deref(), Some(change.as_str()));
    assert_eq!(saved.policy.expect("saved policy").change_id, change);
    change
}

// Only the offline-format legacy binding needs a saved-state fixture: current
// Worker Control creates key-only grants. Match the published PG policy ID and
// stage a single retained scope with the native store's immutable grant writer.
// This snapshot provider is used only when writing the fixture, not by HTTP.
struct LegacyBindingSource {
    workspace: String,
    subject: String,
    policy: SubjectPermissions,
}

impl CanonicalPermissionSource for LegacyBindingSource {
    fn subject_permissions(
        &self,
        workspace: &str,
        subject: &str,
    ) -> yoi_workspace_server::subjektiv::Result<Option<SubjectPermissions>> {
        assert_eq!(
            (workspace, subject),
            (self.workspace.as_str(), self.subject.as_str())
        );
        Ok(Some(self.policy.clone()))
    }
}

async fn assert_saved_ticket_scope(
    f: &Fixture<'_>,
    parked_catalog: &Path,
    subject: &str,
    change_id: &str,
    body: &SubjectBodyRef,
    canonical: &str,
    allowed: &Value,
    outside: &Value,
) {
    let worker = uuid::Uuid::now_v7().to_string();
    let scope = ScopedPermission {
        operation: "ticket.relation.read".into(),
        resource: PermissionResource::Ticket {
            workspace_id: f.workspace.into(),
            // A saved alias must match the canonical ID, not every Ticket.
            ticket_id: ALLOWED_SLUG.into(),
        },
    };
    let (_storage, native) = native_store(parked_catalog, f.workspace);
    native
        .with_canonical_permission_source(std::sync::Arc::new(LegacyBindingSource {
            workspace: f.workspace.into(),
            subject: subject.into(),
            policy: SubjectPermissions {
                change_id: change_id.into(),
                execution: vec![],
                delegation: vec![scope.clone()],
            },
        }))
        .bind_worker_execution_grant(&WorkerExecutionGrant {
            subject_id: subject.into(),
            origin_runtime_id: body.runtime_id.clone(),
            origin_worker_id: body.worker_id.clone(),
            source_change_id: change_id.into(),
            runtime_id: body.runtime_id.clone(),
            worker_id: worker.clone(),
            profile: "builtin:coder".into(),
            profile_digest: "legacy-ticket-scope-fixture".into(),
            permissions: vec![scope],
            redelegation: vec![],
        })
        .unwrap();
    // Adopted saved-scoped compatibility admits a registered pre-reservation
    // Worker with a native grant. No core grant, launch, or observation is
    // forged for this synthetic historical identity. Its origin is the live body.
    f.db.execute(
        "INSERT INTO yoi_catalog.worker_registry
         (workspace_id,runtime_id,worker_id,display_name,retention_state,created_at,updated_at)
         VALUES ($1,$2,$3,'Saved scoped fixture Worker','normal','1','1')",
        &[&f.workspace, &body.runtime_id, &worker],
    )
    .await
    .unwrap();

    let preflight = Route::ticket(f.workspace, "operation_authorize", "");
    let check = |ticket| {
        json!({"operation":"ticket.relation.read", "resource": {
            "kind":"ticket", "workspace_id": f.workspace, "ticket_id": ticket,
        }})
    };
    let allowed_check = check(text(&allowed["resource_key"]));
    let scope = f
        .ticket(
            &worker,
            &preflight,
            Some(&allowed_check),
            StatusCode::OK,
            "saved scope Host preflight via alias",
        )
        .await;
    assert_eq!(scope["scope"], allowed_check["resource"]);
    let outside_check = check(text(&outside["resource_key"]));
    let denied = f
        .ticket(
            &worker,
            &preflight,
            Some(&outside_check),
            StatusCode::FORBIDDEN,
            "out-of-scope Host preflight",
        )
        .await;
    assert_no_summary(&denied, LOCAL_TITLE);

    let allowed_route = Route::ticket(f.workspace, SUMMARY, text(&allowed["resource_key"]));
    let outside_route = Route::ticket(f.workspace, SUMMARY, text(&outside["resource_key"]));
    let found = f
        .ticket(
            &worker,
            &allowed_route,
            None,
            StatusCode::OK,
            "saved scoped Ticket",
        )
        .await;
    assert_eq!(found["id"], allowed["id"]);
    let unrestricted = f
        .ticket(
            canonical,
            &outside_route,
            None,
            StatusCode::OK,
            "key-only grant control",
        )
        .await;
    assert_eq!(unrestricted["id"], outside["id"]);
    let denied = f
        .ticket(
            &worker,
            &outside_route,
            None,
            StatusCode::FORBIDDEN,
            "same-Workspace out-of-scope Ticket",
        )
        .await;
    assert_no_summary(&denied, LOCAL_TITLE);
}

fn assert_no_summary(error: &Value, title: &str) {
    assert!(error.get("id").is_none() && error.get("title").is_none());
    assert!(
        !error.to_string().contains(title),
        "denial returned protected fixture data"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn product_subject_ticket_classification_checks_current_policy_and_saved_scope() {
    let mut pg = PgFixture::start().await;
    let pg_config = pg.config();
    let (db, driver) = pg_config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(driver);
    db.batch_execute("SET statement_timeout = '5s'")
        .await
        .unwrap();
    let product = Product::new();
    let config = product.config("subject-ticket-classification.toml", &pg_config, CATALOG_ID);
    let data = product
        .fixture
        .root()
        .canonicalize()
        .unwrap()
        .join("native-data");
    fs::create_dir_all(data.join("server/feature-storage")).unwrap();
    Product::set_drive_root(&config, &data);
    let parked_catalog = data.join("server/server.db");
    let http = Client::builder()
        .timeout(WAIT)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .build()
        .unwrap();

    let bootstrap = product.serve(&config, true);
    let backend = ready(&bootstrap, &http).await;
    let owner = product.hosting_admin(&config, "subject-classification-owner");
    let owner = text(&owner["access_token"]);
    let workspace = create_workspace(&http, &backend, owner, "classification-subject").await;
    let foreign_ws = create_workspace(&http, &backend, owner, "classification-foreign").await;
    let parent = create_ticket(
        &http,
        &backend,
        owner,
        &workspace,
        ALLOWED_SLUG,
        "Fixture parent",
    )
    .await;
    let child = create_ticket(
        &http,
        &backend,
        owner,
        &workspace,
        "subject-classification-child",
        LOCAL_TITLE,
    )
    .await;
    let foreign = create_ticket(
        &http,
        &backend,
        owner,
        &foreign_ws,
        FOREIGN_SLUG,
        FOREIGN_TITLE,
    )
    .await;
    bootstrap.shutdown().unwrap();

    let (storage, native) = native_store(&parked_catalog, &workspace);
    let subject = native
        .create_subject(SubjectRole::new("ticket-classification-fixture").unwrap())
        .unwrap()
        .id;
    drop(native);
    drop(storage);
    let runtime = IsolatedWorkerRuntime::start(&db, &workspace, &backend, true).await;
    runtime.configure(&config);
    // Keep the origin bound to the isolated Runtime's real request client.
    let server = product.command(&[
        "serve",
        "--listen",
        backend.strip_prefix("http://").unwrap(),
        "--catalog-validation",
        config.to_str().unwrap(),
    ]);
    assert_eq!(ready(&server, &http).await, backend);
    let f = Fixture {
        http: &http,
        db: &db,
        backend: &backend,
        workspace: &workspace,
        owner,
        runtime: &runtime,
    };
    let subject_url = format!("{backend}/api/w/{workspace}/subjektiv/subjects/{subject}");
    let policy_url = format!("{subject_url}/permission-policy");
    let policy = || http.put(&policy_url).bearer_auth(owner);
    let prior: SubjectPermissionPolicyResponse = checked(
        http.get(&policy_url).bearer_auth(owner),
        StatusCode::OK,
        "observe unset Subject policy",
    )
    .await;
    assert!(prior.can_manage && prior.policy.is_none());
    let change = replace_policy(
        policy(),
        "classification-allow",
        prior.change_id,
        EXECUTION,
        DELEGATION,
    )
    .await;
    let get_body = || http.get(format!("{subject_url}/body")).bearer_auth(owner);
    let absent: SubjectBodyResponse =
        checked(get_body(), StatusCode::OK, "observe absent body").await;
    assert!(absent.can_start && absent.current.is_none());
    assert_eq!(absent.observation, SubjectBodyObservation::Absent);
    let start = SubjectBodyStartRequest {
        request_id: "classification-body-start".into(),
        expected_current: None,
        expected_observation_token: None,
    };
    let started: server_api::SubjectBodyMutationResponse = checked(
        http.post(format!("{subject_url}/body/start"))
            .bearer_auth(owner)
            .json(&start),
        StatusCode::OK,
        "start Subject body",
    )
    .await;
    assert_eq!(started.request_id, start.request_id);
    assert_eq!(started.disposition, SubjectBodyDisposition::Accepted);
    let observed: SubjectBodyResponse =
        checked(get_body(), StatusCode::OK, "observe current Subject body").await;
    assert_eq!(
        observed.current,
        started.body.expect("accepted body observation").current
    );
    assert_eq!(observed.subject_id, subject);
    let body = observed.current.expect("current Subject body lease");
    let SubjectBodyObservation::Available { worker } = observed.observation else {
        panic!("current body Worker was not observed");
    };
    assert_eq!(worker.worker_id, body.worker_id);
    assert_eq!(worker.runtime_id, body.runtime_id);
    assert!(!worker.resource_key.is_empty());
    assert_eq!(
        worker.singleton_key.as_deref(),
        Some(subject_worker_singleton_key(&subject).unwrap().as_str())
    );
    f.assert_live(&body.worker_id).await;
    let delegated = f.spawn(&body, "classification-first-delegation").await;

    let key = text(&child["resource_key"]);
    let id = text(&child["id"]);
    let route = |op| Route::ticket(&workspace, op, key);
    let tag: Value = f.ticket(&body.worker_id, &Route::ticket(&workspace, TAG_MUTATE, ""),
        Some(&json!({"operation_key":"create-classification-tag","action":{"kind":"create","name":"Fixture tag"}})),
        StatusCode::OK, "body creates tag").await;
    assert_eq!(tag["last_operation_key"], "create-classification-tag");
    let tag_id = text(&tag["id"]);
    let attach = json!({"operation_key":"attach-classification-tag","expected_tag_ids":[],"tag_ids":[tag_id]});
    assert_eq!(
        f.ticket(
            &body.worker_id,
            &route(TAG_SET),
            Some(&attach),
            StatusCode::OK,
            "body attaches tag"
        )
        .await,
        json!([tag])
    );

    let empty = f
        .ticket(
            &delegated,
            &route(PARENT_GET),
            None,
            StatusCode::OK,
            "delegated parent observation",
        )
        .await;
    assert_eq!(
        empty["observation"],
        json!({"parent_ticket_id":null,"last_operation_key":null})
    );
    let bind = json!({"operation_key":"classification-parent-set", "expected":empty["observation"], "parent":parent["resource_key"]});
    let linked = f
        .ticket(
            &delegated,
            &route(PARENT_SET),
            Some(&bind),
            StatusCode::OK,
            "delegated parent set",
        )
        .await;
    assert_eq!(linked["binding"]["parent_id"], parent["id"]);
    assert_eq!(linked["binding"]["child_id"], child["id"]);
    assert_eq!(
        linked["observation"]["last_operation_key"],
        "classification-parent-set"
    );
    let relation = f.ticket(&delegated, &route(RELATION_RECORD),
        Some(&json!({"kind":"depends_on", "target":parent["resource_key"], "note":"Fixture relation"})),
        StatusCode::OK, "delegated relation record").await;
    assert_eq!(relation["ticket_id"], child["id"]);
    assert_eq!(relation["target"], parent["id"]);
    assert_eq!(
        relation["author"],
        format!("worker:{}/{}", body.runtime_id, delegated)
    );
    assert_eq!(
        f.ticket(
            &delegated,
            &route(RELATION_VIEW),
            None,
            StatusCode::OK,
            "delegated relation view"
        )
        .await["outgoing"],
        json!([relation])
    );

    let history = f.history(id).await;
    assert_eq!(
        history,
        [1, 1, 2, 1],
        "positive events and operation receipts"
    );
    let stale = json!({"operation_key":"classification-stale-parent", "expected":empty["observation"], "parent":null});
    f.ticket(
        &delegated,
        &route(PARENT_SET),
        Some(&stale),
        StatusCode::CONFLICT,
        "authorized stale parent CAS",
    )
    .await;
    assert_eq!(f.history(id).await, history);

    // Pause the real owner PUT on its PG intent lock, after native writer
    // admission (same ordering as the adopted Body Start/Drive test). A fresh
    // signed clear with the correct CAS must wait, then see the revoked policy.
    const REVOKE: &str = "classification-revoke";
    const INTENT_LOCK: &str = "SELECT pg_advisory_xact_lock(hashtextextended(jsonb_build_array($1::text,$2::text)::text, 3678109058338411140))";
    let (mut locker, lock_driver) = pg_config.connect(NoTls).await.unwrap();
    let lock_driver = tokio::spawn(lock_driver);
    let lock = locker.transaction().await.unwrap();
    lock.query_one(INTENT_LOCK, &[&workspace, &REVOKE])
        .await
        .unwrap();
    let replacing = tokio::spawn(replace_policy(
        policy(),
        REVOKE,
        Some(change),
        &["ticket.tag.create"],
        &["ticket.relation.read"],
    ));
    wait_for_pg_lock(&db, INTENT_LOCK).await;
    let clear = json!({"operation_key":"classification-clear-parent", "expected":linked["observation"], "parent":null});
    let (request, jti) = f.signed(&delegated, &route(PARENT_SET), Some(&clear));
    let clearing = tokio::spawn(checked::<Value>(
        request,
        StatusCode::FORBIDDEN,
        "parent clear racing with revocation",
    ));
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while !f.proof_consumed(&jti).await {
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("racing request reached signed proof admission");
    assert!(
        !clearing.is_finished(),
        "Ticket effect must wait for native policy admission"
    );
    lock.commit().await.unwrap();
    let revoked = replacing.await.unwrap();
    clearing.await.unwrap();
    drop(locker);
    lock_driver.abort();

    let detach = json!({"operation_key":"classification-detach-tag","expected_tag_ids":[tag_id],"tag_ids":[]});
    f.ticket(
        &body.worker_id,
        &route(TAG_SET),
        Some(&detach),
        StatusCode::FORBIDDEN,
        "current body execution revoked",
    )
    .await;
    f.ticket(
        &delegated,
        &route(PARENT_SET),
        Some(&bind),
        StatusCode::FORBIDDEN,
        "revoked delegation cannot replay parent receipt",
    )
    .await;
    let current = f
        .ticket(
            &delegated,
            &route(PARENT_GET),
            None,
            StatusCode::OK,
            "unchanged delegated read lane",
        )
        .await;
    assert_eq!(current["observation"], linked["observation"]);
    let relations = f
        .ticket(
            &delegated,
            &route(RELATION_VIEW),
            None,
            StatusCode::OK,
            "unchanged relation after revocation",
        )
        .await;
    assert_eq!(relations["outgoing"], json!([relation]));
    assert_eq!(f.history(id).await, history);
    let detail: Value = checked(
        http.get(format!("{backend}/api/w/{workspace}/tickets/{key}"))
            .bearer_auth(owner),
        StatusCode::OK,
        "owner observes unchanged tag after denial",
    )
    .await;
    assert_eq!(detail["tags"], json!([tag]));

    let restored = replace_policy(
        policy(),
        "classification-restore-delegation",
        Some(revoked),
        &["ticket.tag.create"],
        DELEGATION,
    )
    .await;
    f.ticket(
        &delegated,
        &route(PARENT_SET),
        Some(&clear),
        StatusCode::FORBIDDEN,
        "regrant does not revive an interrupted lineage",
    )
    .await;
    assert_eq!(f.history(id).await, history);
    let fresh = f.spawn(&body, "classification-fresh-delegation").await;
    let cleared = f
        .ticket(
            &fresh,
            &route(PARENT_SET),
            Some(&clear),
            StatusCode::OK,
            "fresh delegation clears using the unconsumed CAS",
        )
        .await;
    assert_eq!(
        cleared["observation"],
        json!({"parent_ticket_id":null,"last_operation_key":"classification-clear-parent"})
    );
    assert_eq!(f.history(id).await, [1, 2, 2, 2]);

    assert_saved_ticket_scope(
        &f,
        &parked_catalog,
        &subject,
        &restored,
        &body,
        &fresh,
        &parent,
        &child,
    )
    .await;

    // Separately, a foreign selector is not a local resource, even with a
    // key-only grant. Use a distinct slug, not a reusable Workspace-local T-key.
    let foreign_route = Route::ticket(&foreign_ws, SUMMARY, text(&foreign["resource_key"]));
    let owner_view: Value = checked(
        f.owner(&foreign_route),
        StatusCode::OK,
        "foreign Ticket exists",
    )
    .await;
    assert_eq!(owner_view["id"], foreign["id"]);
    let local_lookup = Route::ticket(&workspace, SUMMARY, FOREIGN_SLUG);
    let missing = f
        .ticket(
            &fresh,
            &local_lookup,
            None,
            StatusCode::NOT_FOUND,
            "foreign slug is absent locally",
        )
        .await;
    assert_no_summary(&missing, FOREIGN_TITLE);

    server.shutdown().unwrap();
    assert!(
        !parked_catalog.exists(),
        "no shared SQLite catalog was created"
    );
    runtime.finish().await;
    drop(db);
    driver.abort();
    pg.stop();
    product.finish();
}
