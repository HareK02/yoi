//! Signed product HTTP with the ordinary PG and SQLite selectors and the private
//! Runtime. No validation router, external Git remote, or preseeded MR records.

use super::*;
use reqwest::Method;

#[path = "merge_request_subject_scope.rs"]
mod subject_scope;

const REPOSITORY: &str = "private";
const TARGET: &str = "refs/heads/main";
const SOURCE: &str = "refs/heads/candidate";
const OPEN_SUMMARY: &str = "Synthetic MR open";
const COMMENT: &str = "Discussion with NUL:\0 and the literal sequence \\u0000";
const APPROVAL_BODY: &str =
    "Synthetic revised source approved with NUL:\0 and the literal sequence \\u0000";
const AUTOMATIC_MARKER: &str = "Content published by the synthetic Runtime";

fn advance_source(repo: &Path, message: &str) -> String {
    fixture_git(
        repo,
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
    fixture_git(repo, &["rev-parse", SOURCE])
}

async fn scenario_json(request: RequestBuilder, expected: StatusCode) -> Value {
    let name = request.try_clone().unwrap().build().unwrap();
    let url = name.url();
    let response = request.send().await.unwrap();
    let status = response.status();
    let body: Value = response.json().await.unwrap();
    assert_eq!(
        status,
        expected,
        "{} {}: {}",
        name.method(),
        url.path(),
        body.get("message")
            .or_else(|| body.get("error"))
            .unwrap_or(&Value::Null)
    );
    body
}

struct SignedWorker<'a> {
    http: &'a Client,
    backend: &'a str,
    workspace: &'a str,
    worker: &'a str,
    signer: &'a RuntimeRequestSourceSigner,
}

impl SignedWorker<'_> {
    fn request(&self, method: Method, relative: &str, body: Option<&Value>) -> RequestBuilder {
        let path = format!("/api/w/{}{relative}", self.workspace);
        let bytes = body.map_or_else(Vec::new, |value| serde_json::to_vec(value).unwrap());
        let proof = self
            .signer
            .issue(
                self.backend,
                self.workspace,
                Some(self.worker),
                WORKSPACE_REQUEST_PERMISSION,
                method.as_str(),
                &path,
                &bytes,
                chrono::Utc::now().timestamp(),
                60,
            )
            .unwrap();
        let request = self
            .http
            .request(method, format!("{}{path}", self.backend))
            .header(RUNTIME_REQUEST_SOURCE_PROOF_HEADER, proof)
            .header("x-yoi-runtime-id", RUNTIME_ID)
            .header("x-yoi-worker-id", self.worker);
        if body.is_some() {
            request
                .header("content-type", "application/json")
                .body(bytes)
        } else {
            request
        }
    }
}

// Never include a capability-bearing request or response body in diagnostics.
async fn review_response(
    request: RequestBuilder,
    expected: StatusCode,
    stage: &str,
) -> reqwest::Response {
    let response = request
        .send()
        .await
        .unwrap_or_else(|_| panic!("{stage}: HTTP transport failed"));
    assert_eq!(response.status(), expected, "{stage}");
    response
}

struct RegisteredReviewer {
    child: String,
    capability: String,
}

impl RegisteredReviewer {
    async fn register(owner: &SignedWorker<'_>) -> Self {
        // A private synthetic launch at the trusted Runtime boundary. Only the
        // registered parent Worker can register the child and issue the grant.
        let child = uuid::Uuid::now_v7().to_string();
        let capability = format!(
            "{}{}",
            uuid::Uuid::now_v7().simple(),
            uuid::Uuid::now_v7().simple()
        );
        review_response(
            owner.request(
                Method::POST,
                "/internal/reviewer-child-sessions",
                Some(&json!({"child_session_id":child})),
            ),
            StatusCode::NO_CONTENT,
            "register trusted Reviewer child",
        )
        .await;
        Self { child, capability }
    }

    fn handoff(&self, owner: &SignedWorker<'_>, ticket: &str, mr_path: &str) -> RequestBuilder {
        owner.request(
            Method::POST,
            &format!("{mr_path}/review-capabilities"),
            Some(&json!({
                "ticket_id":ticket,
                "child_session_id":self.child,
                "capability_token":self.capability,
            })),
        )
    }
}

struct ReviewAttempt {
    request_event_id: String,
    capability: String,
}

impl ReviewAttempt {
    async fn launch(owner: &SignedWorker<'_>, ticket: &str, mr_path: &str) -> Self {
        let registered = RegisteredReviewer::register(owner).await;
        let issued = review_response(
            registered.handoff(owner, ticket, mr_path),
            StatusCode::OK,
            "register review capability",
        )
        .await
        .json::<server_api::ReviewRequestReceipt>()
        .await
        .expect("invalid review-request receipt");
        assert!(!issued.request_event_id.is_empty());
        Self {
            request_event_id: issued.request_event_id,
            capability: registered.capability,
        }
    }

    fn verdict_request(
        &self,
        owner: &SignedWorker<'_>,
        mr_path: &str,
        decision: &str,
        body: &str,
    ) -> RequestBuilder {
        owner.request(
            Method::POST,
            &format!("{mr_path}/reviews"),
            Some(&json!({
                "capability_token":self.capability,
                "decision":decision,
                "body":body,
                "findings": if decision == "request_changes" {
                    json!([{"severity":"major", "body":"Provide evidence for the synthetic change"}])
                } else {
                    json!([])
                },
            })),
        )
    }

    async fn submit(
        &self,
        owner: &SignedWorker<'_>,
        mr_path: &str,
        decision: &str,
        body: &str,
    ) -> Value {
        let receipt: Value = review_response(
            self.verdict_request(owner, mr_path, decision, body),
            StatusCode::OK,
            "save Reviewer verdict",
        )
        .await
        .json()
        .await
        .expect("invalid review-submission response");
        assert_eq!(receipt["request_event_id"], self.request_event_id);
        assert_eq!(receipt["decision"], decision);
        assert_eq!(receipt["body"], body);
        assert_eq!(receipt["reviewer"]["runtime_id"], RUNTIME_ID);
        assert_ne!(receipt["reviewer"]["worker_id"], owner.worker);
        assert_eq!(receipt["review_attempt"]["grant"], "consumed");
        assert_eq!(
            receipt["review_attempt"]["verdict"],
            json!({"state":"saved", "event_id":receipt["event_id"], "decision":decision}),
        );
        receipt
    }

    async fn reject(&self, owner: &SignedWorker<'_>, mr_path: &str, stage: &str) -> Value {
        review_response(
            self.verdict_request(owner, mr_path, "approve", "Synthetic rejection probe"),
            StatusCode::CONFLICT,
            stage,
        )
        .await
        .json()
        .await
        .expect("invalid review rejection response")
    }
}

fn review_event<'a>(history: &'a Value, kind: &str, request_id: &str) -> &'a Value {
    let mut events = history.as_array().unwrap().iter().filter(|event| {
        event["kind"] == kind
            && if kind == "review_requested" {
                event["event_id"] == request_id
            } else {
                event["request_event_id"] == request_id
            }
    });
    let event = events.next().expect("expected the saved review event");
    assert!(events.next().is_none(), "duplicate review event");
    event
}

#[derive(Debug, PartialEq, Eq)]
struct MrStorageCounts {
    merge_requests: i64,
    relations: i64,
    thread_events: i64,
    review_grants: i64,
    reviewer_children: i64,
    child_active: bool,
    observations: i64,
    notifications: i64,
}

impl MrStorageCounts {
    fn with_source_moves(self, moves: i64) -> Self {
        Self {
            observations: self.observations + moves,
            notifications: self.notifications + moves,
            ..self
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scenario {
    Manual,
    Automatic,
    SubjectScope,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_selection_signed_merge_request_parity() {
    run_scenario(Some(PgFixture::start().await), Scenario::Manual).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_selection_signed_merge_request_parity() {
    run_scenario(None, Scenario::Manual).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_selection_signed_merge_request_parity_automatic() {
    run_scenario(Some(PgFixture::start().await), Scenario::Automatic).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_selection_signed_merge_request_parity_automatic() {
    run_scenario(None, Scenario::Automatic).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_selection_signed_merge_request_parity_subject_scope_and_revoke() {
    run_scenario(Some(PgFixture::start().await), Scenario::SubjectScope).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_selection_signed_merge_request_parity_subject_scope_and_revoke() {
    run_scenario(None, Scenario::SubjectScope).await;
}

async fn run_scenario(mut pg: Option<PgFixture>, case: Scenario) {
    let product = Product::with_selector(CatalogSelector::Product);
    let pg_config = pg.as_ref().map(PgFixture::config);
    let mut pg_database = if let Some(config) = &pg_config {
        let (db, connection) = config.connect(NoTls).await.unwrap();
        let driver = tokio::spawn(connection);
        db.batch_execute("SET search_path = yoi_catalog, pg_catalog; SET statement_timeout = '5s'")
            .await
            .unwrap();
        Some((db, driver))
    } else {
        None
    };
    let sqlite_home = product.fixture.root().join("legacy-data");
    let config = if let Some(pg_config) = &pg_config {
        product.config("catalog.toml", pg_config, CATALOG_ID)
    } else {
        let config = product.fixture.root().join("server.toml");
        fs::write(&config, "[browser]\npublic_urls = [\"http://localhost\"]\n").unwrap();
        fs::create_dir(&sqlite_home).unwrap();
        config
    };
    let subject_catalog = (case == Scenario::SubjectScope).then(|| {
        if pg_config.is_some() {
            let data = product
                .fixture
                .root()
                .canonicalize()
                .unwrap()
                .join("native-data");
            fs::create_dir_all(data.join("server/feature-storage")).unwrap();
            Product::set_drive_root(&config, &data);
            data.join("server/server.db")
        } else {
            sqlite_home.join("yoi/server/server.db")
        }
    });
    let http = Client::builder()
        .timeout(WAIT)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .build()
        .unwrap();
    let legacy_command = |args: &[&str]| {
        product
            .fixture
            .spawn_private_product(&product.binary, args, &sqlite_home)
            .unwrap()
    };
    let using_postgres = pg_config.is_some();
    let serve = |listen: &str| {
        if using_postgres {
            product.command(&[
                "serve",
                "--listen",
                listen,
                CatalogSelector::Product.flag(),
                config.to_str().unwrap(),
            ])
        } else {
            legacy_command(&[
                "serve",
                "--legacy-sqlite",
                "--listen",
                listen,
                "--config",
                config.to_str().unwrap(),
            ])
        }
    };
    let bootstrap = if using_postgres {
        product.serve(&config, true)
    } else {
        serve("127.0.0.1:0")
    };
    let backend = ready(&bootstrap, &http).await;
    let owner = if using_postgres {
        product.hosting_admin(&config, "product-mr-owner")
    } else {
        let result = legacy_command(&[
            "hosting-admin",
            "--legacy-sqlite",
            "--handle",
            "product-mr-owner",
            "--create-user",
        ])
        .collect_private_output(WAIT)
        .unwrap();
        assert!(result.status.success(), "legacy hosting-admin failed");
        serde_json::from_slice(&result.stdout).expect("expected legacy hosting-admin JSON")
    };
    let token = owner["access_token"].as_str().unwrap();

    let repo = private_repository(product.fixture.root());
    let target_commit = fixture_git(&repo, &["rev-parse", TARGET]);
    fixture_git(&repo, &["branch", "alternate"]);
    fixture_git(&repo, &["switch", "-c", "candidate"]);
    if case == Scenario::Automatic {
        fs::write(repo.join("marker.txt"), format!("{AUTOMATIC_MARKER}\n")).unwrap();
        fixture_git(&repo, &["add", "--", "marker.txt"]);
    }
    let source_commit = advance_source(&repo, "Synthetic MR source");
    assert_ne!(source_commit, target_commit);
    let remote = product.fixture.root().join("origin.git");
    fixture_git(
        &repo,
        &["clone", "--bare", "--", ".", remote.to_str().unwrap()],
    );
    let remote = remote.canonicalize().unwrap();

    let created = scenario_json(
        http.post(format!("{backend}{WORKSPACES}"))
            .bearer_auth(token)
            .json(&json!({
                "operation_key":"product-mr-workspace", "display_name":"Product MR Fixture",
                "repository":{"repository_key":REPOSITORY, "uri":remote.to_str().unwrap(),
                              "default_ref":TARGET},
            })),
        StatusCode::CREATED,
    )
    .await;
    let workspace = created["workspace"]["workspace_id"].as_str().unwrap();
    let base = format!("{backend}/api/w/{workspace}");
    let ticket = scenario_json(
        http.post(format!("{base}/tickets"))
            .bearer_auth(token)
            .json(&json!({
                "title":"Private MR Ticket", "body":"Track the synthetic Git change",
                "kind":"task", "priority":"P2", "labels":[], "risk_flags":[],
                "targets":[{"repository_key":REPOSITORY, "access":"read_write",
                            "ref_selector":TARGET}],
            })),
        StatusCode::OK,
    )
    .await;
    let ticket_key = ticket["resource_key"].as_str().unwrap();

    let git_workdirs = product.fixture.root().join("workdirs");
    let profile_capture =
        (case == Scenario::SubjectScope).then(subject_scope::ProfileCapture::default);
    let runtime_layer = |app| match &profile_capture {
        Some(capture) => capture.clone().layer(app),
        None => app,
    };
    let runtime = if let Some((db, _)) = &pg_database {
        IsolatedWorkerRuntime::launch(
            db,
            workspace,
            &backend,
            true,
            Some(git_workdirs.clone()),
            runtime_layer,
        )
        .await
    } else {
        let issuer = scenario_json(
            http.get(format!("{base}/runtime-enrollment/identity")),
            StatusCode::OK,
        )
        .await;
        assert_eq!(issuer["workspace_id"], workspace);
        assert_eq!(issuer["backend_url"], backend);
        let field = |name: &str| issuer[name].as_str().unwrap().to_owned();
        IsolatedWorkerRuntime::launch_with_issuer(
            workspace,
            &backend,
            (
                field("key_id"),
                field("public_key"),
                field("public_key_fingerprint"),
            ),
            true,
            Some(git_workdirs.clone()),
            runtime_layer,
        )
        .await
    };
    let registration = scenario_json(
        http.post(format!("{base}/runtimes"))
            .bearer_auth(token)
            .json(&json!({
                "endpoint":format!("http://{}", runtime.endpoint),
                "public_bundle":{
                    "identity_id":runtime.runtime_key.identity_id,
                    "public_key":runtime.runtime_key.public_key,
                },
            })),
        StatusCode::CREATED,
    )
    .await;
    assert_eq!(registration["runtime_id"], RUNTIME_ID);
    let listen = backend.strip_prefix("http://").unwrap();
    let (server, subject) = if using_postgres {
        bootstrap.shutdown().unwrap();
        let subject = subject_catalog
            .as_deref()
            .map(|catalog| subject_scope::create_subject(catalog, workspace));
        IsolatedWorkerRuntime::configure_endpoint(&config, "runtime_endpoint", runtime.endpoint);
        let server = serve(listen);
        assert_eq!(ready(&server, &http).await, backend);
        (server, subject)
    } else if case == Scenario::SubjectScope {
        let created = scenario_json(
            http.post(format!("{base}/subjektiv/subjects"))
                .bearer_auth(token)
                .json(&json!({
                    "operation_id":"exact-mr-scope-subject",
                    "role":"mr-scope-fixture", "behavior_md":"",
                })),
            StatusCode::CREATED,
        )
        .await;
        (bootstrap, Some(created["id"].as_str().unwrap().to_owned()))
    } else {
        (bootstrap, None)
    };

    let workdir = scenario_json(
        http.post(format!("{base}/working-directories"))
            .bearer_auth(token)
            .json(&json!({
                "runtime_id":RUNTIME_ID, "repository_key":REPOSITORY,
                "selector":SOURCE, "operation_id":"product-mr-workdir",
            })),
        StatusCode::CREATED,
    )
    .await;
    let workdir_id = workdir["item"]["working_directory_id"].as_str().unwrap();
    assert_eq!(workdir["item"]["creation_ref"], source_commit);
    // Repository materialization starts at a detached HEAD. Simulate the
    // Worker's ordinary checkout of the published branch before opening the MR.
    let checkout = product
        .fixture
        .root()
        .join("workdirs")
        .join(workdir_id)
        .join("checkout");
    fixture_git(
        &checkout,
        &["switch", "-C", "candidate", "origin/candidate"],
    );
    assert_eq!(fixture_git(&checkout, &["symbolic-ref", "HEAD"]), SOURCE);
    assert_eq!(
        fixture_git(&checkout, &["rev-parse", "HEAD"]),
        source_commit
    );
    assert!(fixture_git(&checkout, &["status", "--porcelain"]).is_empty());

    // The scenario below uses the same real Runtime identity and current Worker
    // recorded by the ordinary creation route. No authority row is seeded.
    let mut payload = account_create_payload("product-mr-worker");
    // The account create route admits full attachment capabilities for a
    // Repository Workdir; the operation grants below are still checked.
    payload["workdir_attachments"] =
        json!([{"alias":"checkout", "working_directory_id":workdir_id}]);
    let mut mr_permissions = vec![
        "merge_request.open",
        "merge_request.query",
        "merge_request.read",
    ];
    let mut filesystem_permissions = vec!["filesystem.read"];
    match case {
        Scenario::Manual => mr_permissions.extend([
            "merge_request.comment",
            "merge_request.assign",
            "merge_request.complete",
        ]),
        Scenario::SubjectScope => mr_permissions.push("merge_request.assign"),
        Scenario::Automatic => {
            // Automatic publication must not need a manual completion grant.
            mr_permissions.push("merge_request.publish");
            filesystem_permissions.push("filesystem.write");
        }
    }
    let mut grants = vec![
        json!({"kind":"namespace","value":{"namespace":"merge_request","keys":mr_permissions}}),
        json!({"kind":"namespace","value":{"namespace":"filesystem","keys":filesystem_permissions}}),
    ];
    if case == Scenario::Manual {
        grants.push(json!({"kind":"namespace","value":{"namespace":"ticket","keys":["ticket.read","ticket.relation.read"]}}));
    }
    if case == Scenario::Automatic {
        grants
            .push(json!({"kind":"namespace","value":{"namespace":"bash","keys":["bash.execute"]}}));
    }
    payload["authorization"]["assignment"]["grants"] = json!(grants);
    let worker = scenario_json(
        http.post(format!("{base}/workers"))
            .bearer_auth(token)
            .json(&payload),
        StatusCode::OK,
    )
    .await;
    let signer = RuntimeRequestSourceSigner::from_identity(&runtime.runtime_key);
    let signed = SignedWorker {
        http: &http,
        backend: &backend,
        workspace,
        worker: worker["worker_id"].as_str().unwrap(),
        signer: &signer,
    };
    let ticket_url = format!("{base}/tickets/{ticket_key}");
    let signed_ticket = || {
        scenario_json(
            signed.request(Method::GET, &format!("/tickets/{ticket_key}"), None),
            StatusCode::OK,
        )
    };
    let open_path = format!("/tickets/{ticket_key}/merge-request");
    let list =
        format!("/merge-requests?repository_key={REPOSITORY}&ticket_ref={ticket_key}&limit=1");
    let open = json!({
        "repository_key":REPOSITORY, "selector_from":SOURCE,
        "selector_to":TARGET, "summary":OPEN_SUMMARY,
    });
    let empty = scenario_json(signed.request(Method::GET, &list, None), StatusCode::OK).await;
    assert_eq!(empty["items"], json!([]));
    let before = scenario_json(http.get(&ticket_url).bearer_auth(token), StatusCode::OK).await;
    assert_eq!(before["merge_requests"], json!([]));
    assert_eq!(before["evidence"]["has_merge_request"], false);
    let mut wrong_target = open.clone();
    wrong_target["selector_to"] = json!("refs/heads/alternate");
    assert_status(
        signed.request(Method::POST, &open_path, Some(&wrong_target)),
        StatusCode::BAD_REQUEST,
        "an existing branch is not a substitute for the Ticket's writable target",
    )
    .await;
    assert_eq!(
        scenario_json(signed.request(Method::GET, &list, None), StatusCode::OK).await,
        empty,
    );
    let opened = scenario_json(
        signed.request(Method::POST, &open_path, Some(&open)),
        StatusCode::OK,
    )
    .await;
    let id = opened["merge_request_id"].as_str().unwrap();
    assert_eq!(opened["repository_key"], REPOSITORY);
    assert_eq!(opened["selector_from"], SOURCE);
    assert_eq!(opened["selector_to"], TARGET);
    assert_eq!(opened["state"], json!({"kind":"implementation"}));
    assert_eq!(opened["ticket_ids"], json!([ticket["id"]]));
    if case == Scenario::SubjectScope {
        subject_scope::Case {
            admin: token,
            subject: subject.as_deref().unwrap(),
            catalog: subject_catalog.as_deref().unwrap(),
            db: pg_database.as_ref().map(|(db, _)| db),
        }
        .run(
            &signed,
            &opened,
            &open,
            &runtime,
            profile_capture.as_ref().unwrap(),
        )
        .await;
        assert_eq!(fixture_git(&remote, &["rev-parse", TARGET]), target_commit);
        assert_eq!(fixture_git(&remote, &["rev-parse", SOURCE]), source_commit);
        server.shutdown().unwrap();
        finish_scenario(runtime, pg_database, pg, product, &sqlite_home).await;
        return;
    }
    if case == Scenario::Automatic {
        // The fixture never updates the target or calls /complete in this case.
        // An inline publication receipt alone is not proof that the ref moved.
        let mr_path = format!("/merge-requests/{id}");
        let review = ReviewAttempt::launch(&signed, ticket["id"].as_str().unwrap(), &mr_path).await;
        assert_eq!(fixture_git(&remote, &["rev-parse", TARGET]), target_commit);
        let approval = review
            .submit(
                &signed,
                &mr_path,
                "approve",
                "Publish the private synthetic source",
            )
            .await;
        assert_eq!(approval["subject_ref"], source_commit);
        assert_eq!(
            approval["publication"]["state"], "completed",
            "automatic publication diagnostic: {}",
            approval["publication"]["diagnostic"],
        );
        let merge_id = approval["publication"]["merge_event_id"].as_str().unwrap();
        assert_eq!(fixture_git(&remote, &["rev-parse", SOURCE]), source_commit);
        assert_eq!(fixture_git(&remote, &["rev-parse", TARGET]), source_commit);
        assert_eq!(
            fixture_git(&remote, &["show", &format!("{TARGET}:marker.txt")]),
            AUTOMATIC_MARKER,
        );

        let thread_path = format!("{mr_path}/thread");
        let read_thread = async || {
            scenario_json(
                signed.request(Method::GET, &thread_path, None),
                StatusCode::OK,
            )
            .await
        };
        let history = read_thread().await;
        let saved_review = review_event(&history, "review", &review.request_event_id);
        assert_eq!(saved_review["event_id"], approval["event_id"]);
        let mut merge_events = history
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["kind"] == "merge");
        let merge = merge_events
            .next()
            .expect("automatic publication must save a merge event");
        assert!(merge_events.next().is_none());
        assert_eq!(merge["event_id"], merge_id);
        assert_eq!(merge["approval_event_id"], approval["event_id"]);
        assert_eq!(merge["approved_source_ref"], source_commit);
        assert_eq!(merge["target_ref_before"], target_commit);
        assert_eq!(merge["target_ref_after"], source_commit);
        assert_eq!(merge["strategy"], "fast_forward");
        assert_eq!(merge["resolution"], "none");

        server.shutdown().unwrap();
        let restarted = serve(listen);
        assert_eq!(ready(&restarted, &http).await, backend);
        assert_eq!(read_thread().await, history);
        let shown =
            scenario_json(signed.request(Method::GET, &mr_path, None), StatusCode::OK).await;
        assert_eq!(shown["state"]["kind"], "completed");
        assert_eq!(shown["state"]["completion"]["merge_event_id"], merge_id);
        let projected =
            scenario_json(http.get(&ticket_url).bearer_auth(token), StatusCode::OK).await;
        let [link] = projected["merge_requests"].as_array().unwrap().as_slice() else {
            panic!("expected one completed MR linked to the private Ticket");
        };
        assert_eq!(link["merge_request_id"], id);
        assert_eq!(link["state"], shown["state"]);
        restarted.shutdown().unwrap();
        finish_scenario(runtime, pg_database, pg, product, &sqlite_home).await;
        return;
    }
    let [assigned, opening_note] = opened["thread"].as_array().unwrap().as_slice() else {
        panic!("expected initial assignment and opening note");
    };
    assert_eq!(assigned["kind"], "worker_assigned");
    assert_eq!(
        assigned["worker"],
        json!({"runtime_id":RUNTIME_ID, "worker_id":signed.worker})
    );
    assert_eq!(opening_note["kind"], "comment");
    assert_eq!(opening_note["body"], OPEN_SUMMARY);
    assert_status(
        signed.request(Method::POST, &open_path, Some(&open)),
        StatusCode::CONFLICT,
        "the same Ticket and repository cannot have two open MRs",
    )
    .await;
    let detail = format!("/merge-requests/{id}?view=detail");
    let summary = format!("/merge-requests/{id}?view=summary");
    let comments = format!("/merge-requests/{id}/comments");
    let thread = format!("/merge-requests/{id}/thread");

    let initial = scenario_json(signed.request(Method::GET, &detail, None), StatusCode::OK).await;
    assert_eq!(initial["merge_request_id"], id);
    assert_eq!(initial["source"]["ref"], source_commit);
    assert_eq!(initial["target"]["ref"], target_commit);
    assert_eq!(
        initial["linked_tickets"],
        json!([{"ticket_id":ticket["id"], "key":ticket_key}])
    );
    let owner_operation = initial["worker_assignment"]["operation_id"]
        .as_str()
        .unwrap();
    assert_eq!(assigned["operation_id"], owner_operation);
    let comment = json!({
        "operation_id":"product-mr-comment", "expected_owner_operation_id":owner_operation,
        "body":COMMENT,
    });
    let mut stale = comment.clone();
    stale["expected_owner_operation_id"] = json!("stale-mr-owner");
    assert_status(
        signed.request(Method::POST, &comments, Some(&stale)),
        StatusCode::CONFLICT,
        "stale owner operation cannot append discussion",
    )
    .await;
    assert_eq!(
        scenario_json(signed.request(Method::GET, &thread, None), StatusCode::OK).await,
        initial["thread"],
    );
    let write_comment = || signed.request(Method::POST, &comments, Some(&comment));
    let saved = scenario_json(write_comment(), StatusCode::OK).await;
    assert_eq!(saved["body"], COMMENT);
    assert_eq!(saved["operation_id"], "product-mr-comment");
    assert_eq!(scenario_json(write_comment(), StatusCode::OK).await, saved);

    let assign = format!("/merge-requests/{id}/worker");
    let worker_identity = json!({"runtime_id":RUNTIME_ID, "worker_id":signed.worker});
    let assignment = |operation| {
        json!({
            "operation_id":operation, "expected_operation_id":owner_operation,
            "worker":worker_identity,
        })
    };
    let first = assignment("product-mr-owner-a");
    let second = assignment("product-mr-owner-b");
    let (a, b) = tokio::join!(
        signed.request(Method::PUT, &assign, Some(&first)).send(),
        signed.request(Method::PUT, &assign, Some(&second)).send(),
    );
    let (a, b) = (a.unwrap(), b.unwrap());
    let (winner, loser) = if a.status() == StatusCode::OK {
        (a, b)
    } else {
        (b, a)
    };
    assert_eq!(winner.status(), StatusCode::OK);
    assert_eq!(loser.status(), StatusCode::CONFLICT);
    let reassigned: Value = winner.json().await.unwrap();
    assert_eq!(reassigned["previous_operation_id"], owner_operation);
    assert_eq!(reassigned["worker"], worker_identity);

    let read_snapshot = async |commit: &str| {
        let collection =
            scenario_json(signed.request(Method::GET, &list, None), StatusCode::OK).await;
        let [item] = collection["items"].as_array().unwrap().as_slice() else {
            panic!("expected exactly one matching MR");
        };
        assert!(collection["next_cursor"].is_null());
        assert_eq!(item["summary"]["merge_request_id"], id);
        assert_eq!(item["summary"]["current_subject_ref"], commit);
        let shown = scenario_json(signed.request(Method::GET, &detail, None), StatusCode::OK).await;
        assert_eq!(shown["merge_request_id"], id);
        assert_eq!(shown["source"]["ref"], commit);
        assert_eq!(shown["target"]["ref"], target_commit);
        assert_eq!(shown["worker_assignment"], reassigned);
        let compact =
            scenario_json(signed.request(Method::GET, &summary, None), StatusCode::OK).await;
        assert_eq!(compact["summary"], shown["summary"]);
        assert!(compact["thread"].as_array().unwrap().is_empty());
        let history =
            scenario_json(signed.request(Method::GET, &thread, None), StatusCode::OK).await;
        assert_eq!(history, shown["thread"]);
        let events = history.as_array().unwrap();
        assert_eq!(events.len(), 4);
        assert_eq!(
            &events[..2],
            opened["thread"].as_array().unwrap().as_slice()
        );
        let mut tagged_comment = saved.clone();
        tagged_comment["kind"] = json!("comment");
        assert_eq!(events[2], tagged_comment);
        let mut tagged_assignment = reassigned.clone();
        tagged_assignment["kind"] = json!("worker_assigned");
        assert_eq!(events[3], tagged_assignment);

        // The normal account read path projects live source evidence for
        // open MRs without adding an event to the MR discussion.
        let projected =
            scenario_json(http.get(&ticket_url).bearer_auth(token), StatusCode::OK).await;
        let [link] = projected["merge_requests"].as_array().unwrap().as_slice() else {
            panic!("expected exactly one MR projected into the Ticket");
        };
        assert_eq!(link["merge_request_id"], id);
        assert_eq!(link["repository_key"], REPOSITORY);
        assert_eq!(link["selector_from"], SOURCE);
        assert_eq!(link["selector_to"], TARGET);
        assert_eq!(link["current_subject_ref"], commit);
        assert_eq!(link["source_ref_observation"], json!({"status":"observed"}));
        assert_eq!(projected["evidence"]["has_merge_request"], true);
        history
    };
    let initial_history = read_snapshot(&source_commit).await;

    let moved_commit = advance_source(&repo, "Move synthetic MR source");
    assert_ne!(moved_commit, source_commit);
    fixture_git(&repo, &["push", "--", remote.to_str().unwrap(), SOURCE]);
    assert_eq!(fixture_git(&remote, &["rev-parse", SOURCE]), moved_commit);
    assert_eq!(fixture_git(&remote, &["rev-parse", TARGET]), target_commit);
    let observed = read_snapshot(&moved_commit).await;
    assert_eq!(observed, initial_history);

    server.shutdown().unwrap();
    if let Some(pg) = pg.as_mut() {
        let (db, driver) = pg_database.take().unwrap();
        drop(db);
        driver.abort();
        pg.restart().await;
        let (db, connection) = pg.config().connect(NoTls).await.unwrap();
        let driver = tokio::spawn(connection);
        db.batch_execute("SET search_path = yoi_catalog, pg_catalog; SET statement_timeout = '5s'")
            .await
            .unwrap();
        pg_database = Some((db, driver));
    }
    let restarted = serve(listen);
    assert_eq!(ready(&restarted, &http).await, backend);
    assert_eq!(read_snapshot(&moved_commit).await, observed);
    if let Some((db, _)) = &pg_database {
        let counts = db.query_one(
            "SELECT (SELECT count(*) FROM merge_request_source_observations WHERE merge_request_id=$1),
                    (SELECT count(*) FROM notification_sources WHERE kind='mr_source_changed' AND mr_owner_operation_id=$2)",
            &[&id, &reassigned["operation_id"].as_str().unwrap()],
        ).await.unwrap();
        assert_eq!(counts.get::<_, i64>(0), 2, "OPEN baseline and one movement");
        assert_eq!(
            counts.get::<_, i64>(1),
            1,
            "movement captured for current owner exactly once"
        );
    }
    // The existing OPEN → discussion → movement → Server/PG restart checks
    // above run before any formal review mutates the fixture.
    fixture_git(&checkout, &["fetch", "--no-tags", "origin", SOURCE]);
    fixture_git(&checkout, &["merge", "--ff-only", "FETCH_HEAD"]);
    assert_eq!(fixture_git(&checkout, &["rev-parse", "HEAD"]), moved_commit);
    assert!(fixture_git(&checkout, &["status", "--porcelain"]).is_empty());

    let other_ticket = scenario_json(
        http.post(format!("{base}/tickets"))
            .bearer_auth(token)
            .json(&json!({
                "title":"Unrelated private MR Ticket", "body":"Wrong-MR authority boundary",
                "kind":"task", "priority":"P2", "labels":[], "risk_flags":[],
                "targets":[{"repository_key":REPOSITORY, "access":"read_write",
                            "ref_selector":TARGET}],
            })),
        StatusCode::OK,
    )
    .await;
    let other_open = format!(
        "/tickets/{}/merge-request",
        other_ticket["resource_key"].as_str().unwrap(),
    );
    let other = scenario_json(
        signed.request(Method::POST, &other_open, Some(&open)),
        StatusCode::OK,
    )
    .await;
    let other_id = other["merge_request_id"].as_str().unwrap();
    assert_ne!(other_id, id);
    let other_path = format!("/merge-requests/{other_id}");
    let other_history = async || {
        scenario_json(
            signed.request(Method::GET, &format!("{other_path}/thread"), None),
            StatusCode::OK,
        )
        .await
    };
    let other_before = other_history().await;
    let history =
        async || scenario_json(signed.request(Method::GET, &thread, None), StatusCode::OK).await;
    let mr_path = format!("/merge-requests/{id}");
    let ticket_id = ticket["id"].as_str().unwrap();
    let changes = ReviewAttempt::launch(&signed, ticket_id, &mr_path).await;
    let issued = history().await;
    assert_eq!(
        review_event(&issued, "review_requested", &changes.request_event_id)["subject_ref"],
        moved_commit,
    );
    let wrong = changes
        .reject(&signed, &other_path, "wrong-MR Reviewer capability")
        .await;
    assert!(wrong.get("review_attempt").is_none());
    assert_eq!(other_history().await, other_before);
    assert_eq!(history().await, issued);
    let verdict = changes
        .submit(
            &signed,
            &mr_path,
            "request_changes",
            "Synthetic changes requested",
        )
        .await;
    assert_eq!(verdict["subject_ref"], moved_commit);
    assert_eq!(verdict["publication"]["state"], "not_requested");
    assert_eq!(
        verdict["review_attempt"]["next_action"],
        "request_fresh_review"
    );
    let after_changes = history().await;
    assert_eq!(
        review_event(&after_changes, "review", &changes.request_event_id)["event_id"],
        verdict["event_id"]
    );
    let consumed = changes
        .reject(&signed, &mr_path, "consumed Reviewer capability")
        .await;
    assert_eq!(
        consumed["review_attempt"]["request_event_id"],
        changes.request_event_id
    );
    assert_eq!(consumed["review_attempt"]["grant"], "consumed");
    assert_eq!(
        consumed["review_attempt"]["verdict"],
        verdict["review_attempt"]["verdict"]
    );
    assert_eq!(history().await, after_changes);

    // Evidence-only rereview first: no commit, push, or new MR is needed to
    // request an independent attempt after request_changes.
    let stale_review = ReviewAttempt::launch(&signed, ticket_id, &mr_path).await;
    assert_ne!(stale_review.request_event_id, changes.request_event_id);
    let pending = history().await;
    assert_eq!(
        review_event(&pending, "review_requested", &stale_review.request_event_id)["subject_ref"],
        moved_commit,
    );
    fs::write(
        checkout.join("marker.txt"),
        "Synthetic revised review subject\n",
    )
    .unwrap();
    fixture_git(&checkout, &["add", "--", "marker.txt"]);
    let revised = advance_source(&checkout, "Revise synthetic review subject");
    assert_ne!(revised, moved_commit);
    fixture_git(&checkout, &["push", "--", remote.to_str().unwrap(), SOURCE]);
    assert_eq!(fixture_git(&remote, &["rev-parse", SOURCE]), revised);
    assert_eq!(fixture_git(&remote, &["rev-parse", TARGET]), target_commit);
    let legacy_db = || {
        rusqlite::Connection::open_with_flags(
            sqlite_home.join("yoi/server/server.db"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap()
    };
    let assert_source_group_capture = async |previous: &str, current: &str| {
        for (mr, ticket, owner) in [
            (id, ticket_id, &reassigned),
            (
                other_id,
                other_ticket["id"].as_str().unwrap(),
                &other_before[0],
            ),
        ] {
            let op = owner["operation_id"].as_str().unwrap();
            let sql = "SELECT count(DISTINCT s.sequence), count(n.sequence)
                         FROM merge_request_source_observations s
                         LEFT JOIN notification_sources n
                           ON n.workspace_id=s.workspace_id
                          AND n.input_event_id='mr-source:' || s.merge_request_id || ':' || s.sequence
                          AND n.kind='mr_source_changed' AND n.ticket_id=$4
                          AND n.role='mr_worker' AND n.mr_owner_operation_id=$5
                        WHERE s.merge_request_id=$1 AND s.subject_ref=$2 AND s.previous_subject_ref=$3
                          AND s.workspace_id=$6";
            let counts: (i64, i64) = if let Some((db, _)) = &pg_database {
                let row = db
                    .query_one(sql, &[&mr, &current, &previous, &ticket, &op, &workspace])
                    .await
                    .unwrap();
                (row.get(0), row.get(1))
            } else {
                legacy_db()
                    .query_row(
                        &sql.replace('$', "?"),
                        [mr, current, previous, ticket, op, workspace],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .unwrap()
            };
            assert_eq!(
                counts,
                (1, 1),
                "source observation and notification for {mr}: {previous} -> {current}"
            );
        }
    };
    // Read committed state directly from the independent fixture connection,
    // not through a product endpoint that can save source observations itself.
    let mr_state_counts = async |child: &str| {
        let sql = "SELECT (SELECT count(*) FROM merge_requests WHERE workspace_id=$1),
                          (SELECT count(*) FROM merge_request_ticket_relations WHERE workspace_id=$1),
                          (SELECT count(*) FROM merge_request_thread_events WHERE workspace_id=$1),
                          (SELECT count(*) FROM merge_request_review_grants WHERE workspace_id=$1),
                          (SELECT count(*) FROM merge_request_reviewer_child_sessions WHERE workspace_id=$1),
                          EXISTS (SELECT 1 FROM merge_request_reviewer_child_sessions
                                  WHERE workspace_id=$1 AND child_session_id=$2 AND status='active'),
                          (SELECT count(*) FROM merge_request_source_observations WHERE workspace_id=$1),
                          (SELECT count(*) FROM notification_sources
                           WHERE workspace_id=$1 AND substr(kind, 1, 3)='mr_')";
        if let Some((db, _)) = &pg_database {
            let row = db.query_one(sql, &[&workspace, &child]).await.unwrap();
            MrStorageCounts {
                merge_requests: row.get(0),
                relations: row.get(1),
                thread_events: row.get(2),
                review_grants: row.get(3),
                reviewer_children: row.get(4),
                child_active: row.get(5),
                observations: row.get(6),
                notifications: row.get(7),
            }
        } else {
            legacy_db()
                .query_row(&sql.replace('$', "?"), [workspace, child], |row| {
                    Ok(MrStorageCounts {
                        merge_requests: row.get(0)?,
                        relations: row.get(1)?,
                        thread_events: row.get(2)?,
                        review_grants: row.get(3)?,
                        reviewer_children: row.get(4)?,
                        child_active: row.get(5)?,
                        observations: row.get(6)?,
                        notifications: row.get(7)?,
                    })
                })
                .unwrap()
        }
    };
    // The Worker GET must both observe and save this move before any MR
    // read or verdict reaches the Provider. Account GET and query reuse the
    // same policy and must not duplicate either the observation or outbox.
    let moved_ticket = signed_ticket().await;
    assert_eq!(
        moved_ticket["merge_requests"][0]["current_subject_ref"],
        revised
    );
    assert_eq!(
        moved_ticket["merge_requests"][0]["source_ref_observation"],
        json!({"status":"observed"})
    );
    assert_source_group_capture(&moved_commit, &revised).await;
    let query_before_cancel = scenario_json(
        http.post(format!("{base}/tickets/query"))
            .bearer_auth(token)
            .json(&json!({})),
        StatusCode::OK,
    )
    .await;
    let query_item = query_before_cancel["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == ticket_id)
        .unwrap();
    let account_ticket =
        scenario_json(http.get(&ticket_url).bearer_auth(token), StatusCode::OK).await;
    assert_eq!(
        query_item["merge_requests"],
        account_ticket["merge_requests"]
    );
    assert_eq!(
        account_ticket["merge_requests"],
        moved_ticket["merge_requests"]
    );
    assert_source_group_capture(&moved_commit, &revised).await;
    let cancelled = stale_review
        .reject(&signed, &mr_path, "source moved before verdict")
        .await;
    let attempt = &cancelled["review_attempt"];
    assert_eq!(attempt["request_event_id"], stale_review.request_event_id);
    assert_eq!(attempt["grant"], "revoked");
    assert_eq!(attempt["verdict"], json!({"state":"not_saved"}));
    assert_eq!(attempt["next_action"], "request_fresh_review");
    assert_source_group_capture(&moved_commit, &revised).await;
    let after_cancel = history().await;
    let cancel_event = review_event(
        &after_cancel,
        "review_cancelled",
        &stale_review.request_event_id,
    );
    assert_eq!(cancel_event["subject_ref"], moved_commit);
    assert!(
        cancel_event["reason"]
            .as_str()
            .unwrap()
            .contains(revised.as_str())
    );
    assert_eq!(
        after_cancel.as_array().unwrap().len(),
        pending.as_array().unwrap().len() + 1,
    );

    // OPEN, not a subsequent GET, must be the first observer of this push.
    // Its duplicate rejection may retain only the two group movements/outbox rows.
    let duplicate_source = advance_source(&checkout, "Observe source on duplicate MR open");
    fixture_git(&checkout, &["push", "--", remote.to_str().unwrap(), SOURCE]);
    assert_eq!(
        fixture_git(&remote, &["rev-parse", SOURCE]),
        duplicate_source
    );
    assert!(fixture_git(&checkout, &["status", "--porcelain"]).is_empty());
    let before_duplicate = mr_state_counts("").await;
    let duplicate = scenario_json(
        signed.request(Method::POST, &open_path, Some(&open)),
        StatusCode::CONFLICT,
    )
    .await;
    assert!(
        duplicate["message"]
            .as_str()
            .unwrap()
            .contains("Ticket already has an open Merge Request for this repository")
    );
    assert_source_group_capture(&revised, &duplicate_source).await;
    assert_eq!(
        mr_state_counts("").await,
        before_duplicate.with_source_moves(2),
        "the duplicate OPEN keeps only the two source observations and notifications"
    );

    // All subsequent moves originate in the author checkout. Each rejected
    // write, not a product GET or Show, must be the first observer of its move.
    fixture_git(
        &repo,
        &["fetch", "--no-tags", "--", remote.to_str().unwrap(), SOURCE],
    );
    fixture_git(&repo, &["merge", "--ff-only", "FETCH_HEAD"]);
    let publish_source = |message: &str| {
        let current = advance_source(&repo, message);
        fixture_git(&repo, &["push", "--", remote.to_str().unwrap(), SOURCE]);
        assert_eq!(fixture_git(&remote, &["rev-parse", SOURCE]), current);
        assert_eq!(fixture_git(&remote, &["rev-parse", TARGET]), target_commit);
        current
    };
    let dirty_file = checkout.join("fixture-rejected-request.txt");
    let mut previous = duplicate_source;
    for handoff in [false, true] {
        let action = if handoff { "review handoff" } else { "OPEN" };
        for (dirty, diagnostic) in [
            (false, "source_workdir_ref_mismatch"),
            (true, "source_workdir_dirty"),
        ] {
            let stage = format!("{action} / {diagnostic}");
            // Register a real child first, so handoff reaches repository
            // verification rather than failing on missing launch authority.
            let reviewer = if handoff {
                Some(RegisteredReviewer::register(&signed).await)
            } else {
                None
            };
            let child = reviewer.as_ref().map_or("", |r| r.child.as_str());
            let before = mr_state_counts(child).await;
            assert_eq!(before.child_active, reviewer.is_some(), "{stage}");

            let current = publish_source(&stage);
            assert_ne!(current, previous, "{stage}");
            assert_eq!(fixture_git(&checkout, &["symbolic-ref", "HEAD"]), SOURCE);
            if dirty {
                fixture_git(&checkout, &["fetch", "--no-tags", "origin", SOURCE]);
                fixture_git(&checkout, &["merge", "--ff-only", "FETCH_HEAD"]);
                fs::write(&dirty_file, "Synthetic untracked content\n").unwrap();
                assert_eq!(fixture_git(&checkout, &["rev-parse", "HEAD"]), current);
                assert_eq!(
                    fixture_git(&checkout, &["status", "--porcelain"]),
                    "?? fixture-rejected-request.txt"
                );
            } else {
                assert_eq!(fixture_git(&checkout, &["rev-parse", "HEAD"]), previous);
                assert!(fixture_git(&checkout, &["status", "--porcelain"]).is_empty());
            }

            let request = match &reviewer {
                Some(reviewer) => reviewer.handoff(&signed, ticket_id, &mr_path),
                None => signed.request(Method::POST, &open_path, Some(&open)),
            };
            let refusal = review_response(request, StatusCode::BAD_GATEWAY, &stage)
                .await
                .json::<Value>()
                .await
                .expect("invalid Workdir rejection response");
            assert!(
                refusal["message"]
                    .as_str()
                    .is_some_and(|message| message.contains(diagnostic)),
                "{stage}: missing Workdir rejection diagnostic"
            );
            assert_source_group_capture(&previous, &current).await;
            assert_eq!(
                mr_state_counts(child).await,
                before.with_source_moves(2),
                "{stage}: only the two source observations and notifications may be added"
            );
            if dirty {
                fs::remove_file(&dirty_file).unwrap();
            }
            previous = current;
        }
    }
    let revised = previous;
    assert_eq!(fixture_git(&checkout, &["rev-parse", "HEAD"]), revised);
    assert!(fixture_git(&checkout, &["status", "--porcelain"]).is_empty());

    if let Some((db, _)) = &pg_database {
        // Fail only source-change notification writes in this private PG DB.
        // A storage error must not be masked by the business rejection or leave
        // an observation committed without its notification.
        let before = mr_state_counts("").await;
        let fault_source = publish_source("Fail source-change notification persistence");
        db.batch_execute(
            "ALTER TABLE notification_sources ADD CONSTRAINT fixture_reject_mr_source_change
             CHECK (kind <> 'mr_source_changed') NOT VALID",
        )
        .await
        .unwrap();
        scenario_json(
            signed.request(Method::POST, &open_path, Some(&open)),
            StatusCode::SERVICE_UNAVAILABLE,
        )
        .await;
        assert_eq!(
            mr_state_counts("").await,
            before,
            "storage failure must roll back"
        );
        db.batch_execute(
            "ALTER TABLE notification_sources DROP CONSTRAINT fixture_reject_mr_source_change",
        )
        .await
        .unwrap();
        // Restore the private provider ref before any product GET can observe it.
        fixture_git(&remote, &["update-ref", SOURCE, &revised, &fault_source]);
    }

    let persisted = mr_state_counts("").await;
    assert_eq!(history().await, after_cancel);
    assert_eq!(other_history().await, other_before);
    let readback = signed_ticket().await;
    assert_eq!(
        readback["merge_requests"][0]["current_subject_ref"],
        revised
    );
    assert_eq!(
        mr_state_counts("").await,
        persisted,
        "readback must not add duplicates"
    );

    let revised = if let Some((db, _)) = &pg_database {
        let concurrent_source = advance_source(&checkout, "Observe source during MR discussion");
        fixture_git(&checkout, &["push", "--", remote.to_str().unwrap(), SOURCE]);
        assert_eq!(
            fixture_git(&remote, &["rev-parse", SOURCE]),
            concurrent_source
        );
        assert_eq!(fixture_git(&remote, &["rev-parse", TARGET]), target_commit);
        let key: i64 = db
            .query_one(
                "SELECT hashtextextended(json_build_array('mr-source',workspace_id,repository_id,selector_from)::text,0)
                 FROM merge_requests WHERE merge_request_id=$1",
                &[&id],
            )
            .await
            .unwrap()
            .get(0);
        db.query_one("SELECT pg_advisory_lock($1)", &[&key])
            .await
            .unwrap();
        let concurrent_discussion = async {
            // Waiting on the source fence proves the GET has already read the
            // provider. A normal comment changes the thread, not that source.
            tokio::time::timeout(std::time::Duration::from_secs(4), async {
                loop {
                    let blocked: bool = db
                        .query_one(
                            "SELECT EXISTS (SELECT FROM pg_locks WHERE locktype='advisory'
                             AND NOT granted AND pg_backend_pid()=ANY(pg_blocking_pids(pid)))",
                            &[],
                        )
                        .await
                        .unwrap()
                        .get(0);
                    if blocked {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("Ticket GET did not reach the source fence");
            let note = json!({
                "operation_id":"concurrent-discussion",
                "expected_owner_operation_id":reassigned["operation_id"],
                "body":"Discussion is independent of source observations",
            });
            let saved = scenario_json(
                signed.request(Method::POST, &comments, Some(&note)),
                StatusCode::OK,
            )
            .await;
            assert_eq!(saved["operation_id"], note["operation_id"]);
            assert!(
                db.query_one("SELECT pg_advisory_unlock($1)", &[&key])
                    .await
                    .unwrap()
                    .get::<_, bool>(0)
            );
        };
        let (projected, ()) = tokio::join!(
            scenario_json(http.get(&ticket_url).bearer_auth(token), StatusCode::OK),
            concurrent_discussion,
        );
        assert_eq!(
            projected["merge_requests"][0]["current_subject_ref"],
            concurrent_source
        );
        // No further product call may observe the source before the check.
        assert_source_group_capture(&revised, &concurrent_source).await;
        concurrent_source
    } else {
        revised
    };

    let fresh = ReviewAttempt::launch(&signed, ticket_id, &mr_path).await;
    assert_ne!(fresh.request_event_id, stale_review.request_event_id);
    let approval = fresh
        .submit(&signed, &mr_path, "approve", APPROVAL_BODY)
        .await;
    assert_eq!(approval["body"], APPROVAL_BODY);
    assert_eq!(approval["subject_ref"], revised);
    assert_eq!(approval["ticket_content_digest"], before["content_digest"]);
    assert_eq!(approval["review_attempt"]["next_action"], "do_not_resubmit");
    assert_eq!(
        approval["ticket_merge_request_subjects"],
        json!([{"merge_request_id":id, "subject_ref":revised}]),
    );
    // Neither backend may dispatch automatic publication: the account-created
    // Worker has manual completion authority but no merge_request.publish.
    let publication = &approval["publication"];
    assert_eq!(publication["state"], "unconfirmed");
    assert_eq!(publication["comment_confirmed"], true);
    let diagnostic = publication["diagnostic"].as_str().unwrap();
    assert!(
        diagnostic.contains("Not dispatched: authority unavailable"),
        "automatic publication was not proven to have stopped before dispatch",
    );
    assert!(diagnostic.contains(approval["event_id"].as_str().unwrap()));
    let after_non_dispatch = history().await;
    let mut diagnostic_events = after_non_dispatch
        .as_array()
        .unwrap()
        .iter()
        .filter(|event| event["kind"] == "comment" && event["body"] == diagnostic);
    let retained = diagnostic_events
        .next()
        .expect("missing publication diagnostic in MR thread");
    assert!(
        diagnostic_events.next().is_none(),
        "duplicate publication diagnostic"
    );
    assert!(retained["author"].is_null());
    assert!(retained["operation_id"].is_null());
    assert!(retained["owner_operation_id"].is_null());
    assert!(
        !after_non_dispatch
            .as_array()
            .unwrap()
            .iter()
            .any(|event| event["kind"] == "merge")
    );
    assert_eq!(fixture_git(&remote, &["rev-parse", TARGET]), target_commit);

    // Read via the Ticket's own routes after the verdict but before Complete.
    let ticket_approved =
        scenario_json(http.get(&ticket_url).bearer_auth(token), StatusCode::OK).await;
    assert_eq!(
        ticket_approved["merge_requests"][0]["current_subject_ref"],
        revised
    );
    assert_eq!(
        ticket_approved["merge_requests"][0]["review_status"],
        "approved"
    );
    assert_eq!(
        ticket_approved["evidence"]["approved_current_subject"],
        true
    );
    let worker_approved = signed_ticket().await;
    assert_eq!(
        worker_approved["merge_requests"],
        ticket_approved["merge_requests"]
    );
    assert_eq!(worker_approved["evidence"], ticket_approved["evidence"]);
    let approved_query = || {
        http.post(format!("{base}/tickets/query"))
            .bearer_auth(token)
            .json(&json!({"review_status":"approved"}))
    };
    let query_result = scenario_json(approved_query(), StatusCode::OK).await;
    assert_eq!(query_result["items"][0]["id"], ticket_id);
    assert_eq!(
        query_result["items"][0]["merge_requests"],
        ticket_approved["merge_requests"]
    );

    // Let rich query be the first observer of a second movement, this
    // time after approval. Only the private fixture ref changes.
    fixture_git(&remote, &["update-ref", SOURCE, &moved_commit, &revised]);
    assert_eq!(
        scenario_json(approved_query(), StatusCode::OK).await["items"],
        json!([])
    );
    assert_source_group_capture(&revised, &moved_commit).await;
    let worker_moved = signed_ticket().await;
    assert_eq!(
        worker_moved["merge_requests"][0]["current_subject_ref"],
        moved_commit
    );
    assert_eq!(worker_moved["evidence"]["approved_current_subject"], false);

    // A missing provider ref is neither old approval nor missing MR relation.
    // Drop and restore only the ref of this private fixture repository.
    fixture_git(&remote, &["update-ref", "-d", SOURCE, &moved_commit]);
    let unavailable = scenario_json(http.get(&ticket_url).bearer_auth(token), StatusCode::OK).await;
    assert_eq!(
        unavailable["merge_requests"][0]["source_ref_observation"]["status"],
        "unavailable"
    );
    assert!(unavailable["merge_requests"][0]["current_subject_ref"].is_null());
    assert_eq!(unavailable["evidence"]["has_merge_request"], true);
    assert_eq!(unavailable["evidence"]["approved_current_subject"], false);
    assert_eq!(
        signed_ticket().await["merge_requests"],
        unavailable["merge_requests"]
    );
    assert_eq!(
        scenario_json(approved_query(), StatusCode::OK).await["items"],
        json!([])
    );
    fixture_git(&checkout, &["push", "--", remote.to_str().unwrap(), SOURCE]);

    let refspec = format!("{SOURCE}:{TARGET}");
    fixture_git(
        &checkout,
        &["push", "--", remote.to_str().unwrap(), &refspec],
    );
    assert_eq!(fixture_git(&remote, &["rev-parse", TARGET]), revised);
    let completion = scenario_json(
        signed.request(
            Method::POST,
            &format!("{mr_path}/complete"),
            Some(&json!({
                "operation_id":"product-mr-manual-complete",
                "expected_owner_operation_id":reassigned["operation_id"],
                "approval_event_id":approval["event_id"],
                "expected_source_ref":revised,
            })),
        ),
        StatusCode::OK,
    )
    .await;
    assert_eq!(completion["operation_id"], "product-mr-manual-complete");
    assert_eq!(completion["approval_event_id"], approval["event_id"]);
    assert_eq!(completion["approved_source_ref"], revised);
    assert_eq!(completion["target_ref_before"], revised);
    assert_eq!(completion["target_ref_after"], revised);
    assert_eq!(completion["strategy"], "fast_forward");
    assert_eq!(completion["resolution"], "none");
    assert_eq!(completion["merged_by"], worker_identity);
    let signed_history = history().await;
    assert_eq!(
        review_event(&signed_history, "review_requested", &fresh.request_event_id)["subject_ref"],
        revised,
    );
    assert_eq!(
        review_event(&signed_history, "review", &fresh.request_event_id)["event_id"],
        approval["event_id"],
    );
    let mut tagged_completion = completion.clone();
    tagged_completion["kind"] = json!("merge");
    let saved = signed_history.as_array().unwrap();
    assert_eq!(saved.last(), Some(&tagged_completion));
    assert_eq!(
        &saved[..saved.len() - 1],
        after_non_dispatch.as_array().unwrap().as_slice()
    );
    assert_eq!(other_history().await, other_before);
    restarted.shutdown().unwrap();
    let reviewed_restart = serve(listen);
    assert_eq!(ready(&reviewed_restart, &http).await, backend);
    assert_eq!(history().await, signed_history);
    let readback = scenario_json(signed.request(Method::GET, &detail, None), StatusCode::OK).await;
    assert_eq!(readback["summary"]["review_status"], "approved");
    assert_eq!(readback["summary"]["latest_review_subject_ref"], revised);
    assert_eq!(readback["state"]["kind"], "completed");
    assert_eq!(
        readback["state"]["completion"]["merge_event_id"],
        completion["event_id"]
    );
    // Some products do not project attempt metadata in Show. The saved review
    // event and complete thread were checked on both backends above.
    if !using_postgres {
        assert_eq!(
            readback["review_attempt"]["request_event_id"],
            fresh.request_event_id
        );
        assert_eq!(readback["review_attempt"]["grant"], "consumed");
    }
    fixture_git(&remote, &["update-ref", "-d", SOURCE, &revised]);
    let ticket_readback =
        scenario_json(http.get(&ticket_url).bearer_auth(token), StatusCode::OK).await;
    assert_eq!(
        ticket_readback["merge_requests"][0]["current_subject_ref"],
        revised
    );
    assert_eq!(
        ticket_readback["merge_requests"][0]["source_ref_observation"],
        json!({"status":"not_required"})
    );
    assert_eq!(ticket_readback["merge_requests"][0]["merge_request_id"], id);
    assert_eq!(
        ticket_readback["merge_requests"][0]["state"],
        readback["state"]
    );
    assert_eq!(ticket_readback["evidence"]["has_merge_request"], true);
    assert_eq!(
        signed_ticket().await["merge_requests"],
        ticket_readback["merge_requests"]
    );
    reviewed_restart.shutdown().unwrap();
    finish_scenario(runtime, pg_database, pg, product, &sqlite_home).await;
}

async fn finish_scenario(
    runtime: IsolatedWorkerRuntime,
    pg_database: Option<(
        tokio_postgres::Client,
        tokio::task::JoinHandle<Result<(), tokio_postgres::Error>>,
    )>,
    pg: Option<PgFixture>,
    product: Product,
    sqlite_home: &Path,
) {
    assert_no_sqlite(runtime.runtime_root.path());
    runtime.finish().await;
    if let Some((db, driver)) = pg_database {
        drop(db);
        driver.abort();
    }
    if let Some(mut pg) = pg {
        pg.stop();
        product.finish();
    } else {
        assert!(sqlite_home.join("yoi/server/server.db").is_file());
        product.fixture.cleanup().unwrap();
    }
}
