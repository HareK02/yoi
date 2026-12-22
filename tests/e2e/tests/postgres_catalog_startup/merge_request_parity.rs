//! Signed product HTTP with the ordinary PG and SQLite selectors and the private
//! Runtime. No validation router, external Git remote, or preseeded MR records.

use super::*;
use reqwest::Method;

const REPOSITORY: &str = "private";
const TARGET: &str = "refs/heads/main";
const SOURCE: &str = "refs/heads/candidate";
const OPEN_SUMMARY: &str = "Synthetic MR open";
const COMMENT: &str = "Discussion from the synthetic Runtime Worker";
const MR_SCHEMA: &str = include_str!(
    "../../../../crates/workspace-server/src/worker_source/runtime_request/postgres_mr_schema.sql"
);
const MR_NOTIFICATIONS: &str = include_str!(
    "../../../../crates/workspace-server/src/worker_source/runtime_request/postgres_mr_notifications.sql"
);

async fn install_unnumbered_mr_schema(db: &mut tokio_postgres::Client) {
    // Temporary fixture bridge until the product migrations install these exact
    // SQL files. Do not change the catalog version or create any MR records.
    let installed: bool = db
        .query_one(
            "SELECT to_regclass('yoi_catalog.merge_request_source_observations') IS NOT NULL",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    if !installed {
        let transaction = db.transaction().await.unwrap();
        transaction
            .batch_execute("SET LOCAL search_path = yoi_catalog, pg_catalog")
            .await
            .unwrap();
        transaction.batch_execute(MR_SCHEMA).await.unwrap();
        transaction.batch_execute(MR_NOTIFICATIONS).await.unwrap();
        transaction.commit().await.unwrap();
    }
}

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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_selection_signed_merge_request_parity() {
    run_scenario(Some(PgFixture::start().await)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_selection_signed_merge_request_parity() {
    run_scenario(None).await;
}

async fn run_scenario(pg: Option<PgFixture>) {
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
    let serve = |listen: &str| {
        if pg.is_some() {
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
                "--listen",
                listen,
                "--config",
                config.to_str().unwrap(),
            ])
        }
    };
    let bootstrap = if pg.is_some() {
        product.serve(&config, true)
    } else {
        serve("127.0.0.1:0")
    };
    let backend = ready(&bootstrap, &http).await;
    let owner = if pg.is_some() {
        product.hosting_admin(&config, "product-mr-owner")
    } else {
        let result = legacy_command(&[
            "hosting-admin",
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
    let runtime = if let Some((db, _)) = &pg_database {
        IsolatedWorkerRuntime::launch(
            db,
            workspace,
            &backend,
            true,
            Some(git_workdirs.clone()),
            |app| app,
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
            |app| app,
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
    let server = if let Some((db, _)) = &mut pg_database {
        bootstrap.shutdown().unwrap();
        install_unnumbered_mr_schema(db).await;
        IsolatedWorkerRuntime::configure_endpoint(&config, "runtime_endpoint", runtime.endpoint);
        let server = serve(listen);
        assert_eq!(ready(&server, &http).await, backend);
        server
    } else {
        bootstrap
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
    payload["workdir_attachments"] =
        json!([{"alias":"checkout", "working_directory_id":workdir_id}]);
    payload["authorization"]["assignment"]["grants"] = json!([
        {"kind":"namespace","value":{"namespace":"merge_request","keys":[
            "merge_request.open", "merge_request.query", "merge_request.read", "merge_request.comment", "merge_request.assign"
        ]}},
        {"kind":"namespace","value":{"namespace":"filesystem","keys":["filesystem.read"]}}
    ]);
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

        // Use the normal account read path for the Ticket. Its projection is
        // evidence of the saved relation, not a live Git observation.
        let projected =
            scenario_json(http.get(&ticket_url).bearer_auth(token), StatusCode::OK).await;
        let [link] = projected["merge_requests"].as_array().unwrap().as_slice() else {
            panic!("expected exactly one MR projected into the Ticket");
        };
        assert_eq!(link["merge_request_id"], id);
        assert_eq!(link["repository_key"], REPOSITORY);
        assert_eq!(link["selector_from"], SOURCE);
        assert_eq!(link["selector_to"], TARGET);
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
    let restarted = serve(listen);
    assert_eq!(ready(&restarted, &http).await, backend);
    assert_eq!(read_snapshot(&moved_commit).await, observed);
    restarted.shutdown().unwrap();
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
