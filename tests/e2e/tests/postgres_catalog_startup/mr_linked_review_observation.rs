//! Ordinary product HTTP: an unchanged subject A must reject a verdict whose
//! linked snapshot is stale, without dropping the verified movement of B.

use super::*;
use reqwest::Method;

const TARGET: &str = "refs/heads/main";
const SOURCE: &str = "refs/heads/candidate";
const A: &str = "reviewed";
const B: &str = "linked";

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_selection_rejected_linked_review_records_source_movement() {
    run_case(PgFixture::start().await).await;
}

struct Repository {
    checkout: PathBuf,
    remote: PathBuf,
    original_source: String,
}

impl Repository {
    fn create(root: &Path, key: &str) -> Self {
        let root = root.join(key);
        fs::create_dir(&root).unwrap();
        let checkout = private_repository(&root);
        fixture_git(&checkout, &["switch", "-c", "candidate"]);
        let original_source = Self::commit(&checkout, &format!("Initial {key} source"));
        let remote = root.join("origin.git");
        fixture_git(
            &checkout,
            &["clone", "--bare", "--", ".", remote.to_str().unwrap()],
        );
        Self {
            checkout,
            remote: remote.canonicalize().unwrap(),
            original_source,
        }
    }

    fn commit(checkout: &Path, message: &str) -> String {
        fixture_git(
            checkout,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "--allow-empty",
                "--no-gpg-sign",
                "-m",
                message,
            ],
        );
        fixture_git(checkout, &["rev-parse", SOURCE])
    }

    fn advance(&self) -> String {
        let moved = Self::commit(&self.checkout, "Advance only the linked source");
        fixture_git(
            &self.checkout,
            &["push", "--", self.remote.to_str().unwrap(), SOURCE],
        );
        assert_ne!(moved, self.original_source);
        assert_eq!(fixture_git(&self.remote, &["rev-parse", SOURCE]), moved);
        moved
    }
}

struct WorkspaceHttp<'a> {
    http: &'a Client,
    backend: &'a str,
    workspace: &'a str,
    token: &'a str,
}

impl WorkspaceHttp<'_> {
    fn path(&self, endpoint: &str) -> String {
        format!("/api/w/{}{endpoint}", self.workspace)
    }

    fn post(&self, endpoint: &str, payload: Value) -> RequestBuilder {
        self.http
            .post(format!("{}{}", self.backend, self.path(endpoint)))
            .bearer_auth(self.token)
            .json(&payload)
    }

    fn signed_post(
        &self,
        endpoint: &str,
        payload: Value,
        worker: &str,
        runtime: &IsolatedWorkerRuntime,
    ) -> RequestBuilder {
        let path = self.path(endpoint);
        let bytes = serde_json::to_vec(&payload).unwrap();
        let proof = RuntimeRequestSourceSigner::from_identity(&runtime.runtime_key)
            .issue(
                self.backend,
                self.workspace,
                Some(worker),
                WORKSPACE_REQUEST_PERMISSION,
                Method::POST.as_str(),
                &path,
                &bytes,
                chrono::Utc::now().timestamp(),
                60,
            )
            .unwrap();
        self.http
            .post(format!("{}{path}", self.backend))
            .header(RUNTIME_REQUEST_SOURCE_PROOF_HEADER, proof)
            .header("x-yoi-runtime-id", RUNTIME_ID)
            .header("x-yoi-worker-id", worker)
            .header("content-type", "application/json")
            .body(bytes)
    }

    async fn open(
        &self,
        key: &str,
        ticket: &Value,
        git_workdirs: &Path,
        runtime: &IsolatedWorkerRuntime,
    ) -> (Value, String) {
        let workdir = workspace_json(
            self.post(
                "/working-directories",
                json!({
                    "runtime_id":RUNTIME_ID, "repository_key":key, "selector":SOURCE,
                    "operation_id":format!("{key}-workdir"),
                }),
            ),
            StatusCode::CREATED,
        )
        .await;
        let workdir_id = text(&workdir["item"], "working_directory_id");
        let checkout = git_workdirs.join(workdir_id).join("checkout");
        fixture_git(
            &checkout,
            &["switch", "-C", "candidate", "origin/candidate"],
        );

        let mut payload = account_create_payload(&format!("{key}-coder"));
        payload["workdir_attachments"] =
            json!([{"alias":"checkout", "working_directory_id":workdir_id}]);
        payload["authorization"]["assignment"]["grants"] = json!([
            {"kind":"namespace","value":{"namespace":"merge_request","keys":["merge_request.open"]}},
            {"kind":"namespace","value":{"namespace":"filesystem","keys":["filesystem.read"]}},
        ]);
        let worker = workspace_json(self.post("/workers", payload), StatusCode::OK).await;
        let worker = text(&worker, "worker_id");
        let ticket_key = text(ticket, "resource_key");
        let opened = self
            .signed_post(
                &format!("/tickets/{ticket_key}/merge-request"),
                json!({
                    "repository_key":key, "selector_from":SOURCE, "selector_to":TARGET,
                    "summary":"Open linked review fixture",
                }),
                worker,
                runtime,
            )
            .send()
            .await
            .unwrap();
        let status = opened.status();
        let mr: Value = opened.json().await.unwrap();
        assert_eq!(status, StatusCode::OK, "opening {key}: {}", mr["message"]);
        assert_eq!(mr["repository_key"], key);
        assert_eq!(mr["ticket_ids"], json!([ticket["id"]]));
        (mr, worker.to_owned())
    }
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key]
        .as_str()
        .unwrap_or_else(|| panic!("missing {key}"))
}

async fn run_case(mut pg: PgFixture) {
    let product = Product::with_selector(CatalogSelector::Product);
    let root = product.fixture.root();
    let pg_config = pg.config();
    let config = product.config("catalog.toml", &pg_config, CATALOG_ID);
    let bootstrap = product.serve(&config, true);
    let http = Client::builder()
        .timeout(WAIT)
        .no_proxy()
        .retry(reqwest::retry::never())
        .build()
        .unwrap();
    let backend = ready(&bootstrap, &http).await;
    let owner = product.hosting_admin(&config, "linked-review-owner");
    let a = Repository::create(root, A);
    let b = Repository::create(root, B);
    let token = text(&owner, "access_token");
    let created = workspace_json(
        http.post(format!("{backend}{WORKSPACES}"))
            .bearer_auth(token)
            .json(&json!({
                "operation_key":"linked-review", "display_name":"Linked review fixture",
                "repository":{"repository_key":A, "uri":a.remote, "default_ref":TARGET},
            })),
        StatusCode::CREATED,
    )
    .await;
    let workspace = text(&created["workspace"], "workspace_id");
    let ws = WorkspaceHttp {
        http: &http,
        backend: &backend,
        workspace,
        token,
    };
    let git_workdirs = root.join("workdirs");
    let (db, connection) = pg_config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    db.batch_execute("SET search_path = yoi_catalog, pg_catalog; SET statement_timeout = '5s'")
        .await
        .unwrap();
    // The ordinary PG workspace bootstrap registers one initial repository;
    // the later repository registration route is not on the PG catalog yet.
    // Seed only B's repository metadata, never Ticket/MR/authority/evidence.
    let uri = b.remote.to_str().unwrap();
    let source = yoi_workspace_server::repository_source::parse_repository_source(uri).unwrap();
    let fingerprint =
        yoi_workspace_server::repository_source::repository_source_fingerprint(&source);
    db.execute("INSERT INTO repositories (workspace_id,repository_id,repository_key,kind,provider,uri,
                 source_kind,source_uri,default_ref,source_fingerprint,observed_status,created_at,updated_at)
                VALUES ($1,$2,$3,'git','git',$4,$5,$4,$6,$7,'unverified',$8,$8)",
        &[&workspace, &uuid::Uuid::now_v7().to_string(), &B, &uri, &source.kind.as_str(), &TARGET,
          &fingerprint, &chrono::Utc::now().to_rfc3339()]).await.unwrap();
    let runtime = IsolatedWorkerRuntime::launch(
        &db,
        workspace,
        &backend,
        true,
        Some(git_workdirs.clone()),
        |app| app,
    )
    .await;
    let registered = workspace_json(ws.post("/runtimes", json!({
        "endpoint":format!("http://{}", runtime.endpoint),
        "public_bundle":{"identity_id":runtime.runtime_key.identity_id, "public_key":runtime.runtime_key.public_key},
    })), StatusCode::CREATED).await;
    assert_eq!(registered["runtime_id"], RUNTIME_ID);
    bootstrap.shutdown().unwrap();
    IsolatedWorkerRuntime::configure_endpoint(&config, "runtime_endpoint", runtime.endpoint);
    let server = product.command(&[
        "serve",
        "--listen",
        backend.strip_prefix("http://").unwrap(),
        CatalogSelector::Product.flag(),
        config.to_str().unwrap(),
    ]);
    assert_eq!(ready(&server, &http).await, backend);

    let ticket = workspace_json(ws.post("/tickets", json!({
        "title":"Linked MR snapshot", "body":"The same requirements cover both repositories",
        "kind":"task", "priority":"P2", "labels":[], "risk_flags":[],
        "targets":[{"repository_key":A,"access":"read_write","ref_selector":TARGET},
                   {"repository_key":B,"access":"read_write","ref_selector":TARGET}],
    })), StatusCode::OK).await;
    let (a_mr, a_worker) = ws.open(A, &ticket, &git_workdirs, &runtime).await;
    let (b_mr, b_worker) = ws.open(B, &ticket, &git_workdirs, &runtime).await;
    assert_ne!(a_worker, b_worker);
    let a_id = text(&a_mr, "merge_request_id");
    let b_id = text(&b_mr, "merge_request_id");
    let b_owner = b_mr["thread"]
        .as_array()
        .unwrap()
        .iter()
        .find(|event| event["kind"] == "worker_assigned")
        .unwrap();
    assert_eq!(b_owner["worker"]["worker_id"], b_worker);
    let mr_path = format!("/merge-requests/{a_id}");
    let child = uuid::Uuid::now_v7().to_string();
    let capability = format!(
        "{}{}",
        uuid::Uuid::now_v7().simple(),
        uuid::Uuid::now_v7().simple()
    );
    let signed = |endpoint: &str, body| ws.signed_post(endpoint, body, &a_worker, &runtime);
    assert_status(
        signed(
            "/internal/reviewer-child-sessions",
            json!({"child_session_id":child}),
        ),
        StatusCode::NO_CONTENT,
        "register trusted Reviewer child",
    )
    .await;
    let issued = workspace_json(
        signed(
            &format!("{mr_path}/review-capabilities"),
            json!({
                "ticket_id":ticket["id"], "child_session_id":child, "capability_token":capability,
            }),
        ),
        StatusCode::OK,
    )
    .await;

    let moved = b.advance();
    assert_eq!(
        fixture_git(&a.remote, &["rev-parse", SOURCE]),
        a.original_source
    );
    // The first product operation after B advances is A's formal verdict.
    // A subsequent Ticket GET or MR Show would run its own source observation.
    let rejected = workspace_json(signed(&format!("{mr_path}/reviews"), json!({
        "capability_token":capability, "decision":"approve", "body":"Review the issued snapshot", "findings":[],
    })), StatusCode::CONFLICT).await;
    assert_eq!(
        rejected["review_attempt"],
        json!({
            "request_event_id":issued["request_event_id"], "subject_ref":a.original_source,
            "snapshot":"changed", "grant":"issued", "verdict":{"state":"not_saved"},
            "next_action":"request_fresh_review",
        })
    );

    // Read committed state directly, without triggering a provider refresh.
    let row = db
        .query_one(
            PERSISTED_STATE,
            &[
                &workspace,
                &text(&ticket, "id"),
                &a_id,
                &b_id,
                &b.original_source,
                &moved,
                &text(b_owner, "operation_id"),
                &text(&issued, "request_event_id"),
            ],
        )
        .await
        .unwrap();
    let (a_moves, b_moves, b_notices, a_verdicts, grant): (i64, i64, i64, i64, String) =
        (row.get(0), row.get(1), row.get(2), row.get(3), row.get(4));
    assert_eq!(a_moves, 0, "A had no source movement");
    assert_eq!(b_moves, 1, "B's source movement committed before rejection");
    assert_eq!(
        b_notices, 1,
        "B's movement notification source names its current owner"
    );
    assert_eq!(
        a_verdicts, 0,
        "A's rejected verdict did not change its review history"
    );
    assert_eq!(
        grant, "issued",
        "A's rejected verdict did not change its grant"
    );

    server.shutdown().unwrap();
    assert_no_sqlite(runtime.runtime_root.path());
    runtime.finish().await;
    drop(db);
    driver.abort();
    pg.stop();
    product.finish();
}

const PERSISTED_STATE: &str = "
    WITH b_movement AS (
        SELECT sequence, subject_ref, previous_subject_ref
        FROM merge_request_source_observations
        WHERE workspace_id=$1 AND merge_request_id=$4 AND previous_subject_ref IS NOT NULL
    )
    SELECT (SELECT count(*) FROM merge_request_source_observations
            WHERE workspace_id=$1 AND merge_request_id=$3 AND previous_subject_ref IS NOT NULL),
           (SELECT count(*) FROM b_movement),
           (SELECT count(*) FROM b_movement m JOIN notification_sources n
              ON n.input_event_id='mr-source:' || $4 || ':' || m.sequence
            WHERE n.workspace_id=$1 AND n.ticket_id=$2 AND n.kind='mr_source_changed'
              AND n.role='mr_worker' AND n.mr_owner_operation_id=$7
              AND m.previous_subject_ref=$5 AND m.subject_ref=$6),
           (SELECT count(*) FROM merge_request_thread_events
            WHERE workspace_id=$1 AND merge_request_id=$3
              AND kind IN ('review','review_cancelled','review_revoked')),
           (SELECT status FROM merge_request_review_grants
            WHERE workspace_id=$1 AND merge_request_id=$3 AND request_event_id=$8)";
