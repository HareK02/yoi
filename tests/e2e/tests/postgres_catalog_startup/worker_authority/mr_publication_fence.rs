//! Ordinary `postgres_catalog_startup` (`e2e` only), using the product Server,
//! isolated PostgreSQL, real Runtime, and local Git. Middleware pauses Runtime
//! requests or replies without substituting provider evidence. This covers the
//! Coder's connection fence through dispatch and durable source-group recording
//! when the preflight source no longer matches the saved approval.

use super::*;
use reqwest::Method;
use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use tokio::sync::Notify;

#[derive(Default)]
struct PublicationReply {
    ready: Notify,
    release: Notify,
    worker_detail: OnceLock<String>,
    parked: AtomicBool,
    detach_observed_worker: Notify,
    /// Armed only for the movement case, immediately before verdict submission.
    review_ref_reads: OnceLock<AtomicUsize>,
    dispatches: AtomicUsize,
}

impl PublicationReply {
    fn layer(self: Arc<Self>, app: axum::Router) -> axum::Router {
        app.layer(axum::middleware::from_fn(
            move |request: axum::extract::Request, next: axum::middleware::Next| {
                let gate = self.clone();
                async move {
                    let publish = request.uri().path() == "/v1/repository-publications/publish";
                    let worker_detail = *request.method() == axum::http::Method::GET
                        && gate
                            .worker_detail
                            .get()
                            .is_some_and(|path| path == request.uri().path());
                    if publish {
                        gate.dispatches.fetch_add(1, Ordering::Relaxed);
                    }
                    if request.uri().path() == "/v1/repository-refs/observe"
                        && gate
                            .review_ref_reads
                            .get()
                            .is_some_and(|reads| reads.fetch_add(1, Ordering::Relaxed) == 1)
                    {
                        // The verdict's linked snapshot contains one MR. Its
                        // source read is first; park the preflight's read before
                        // Git is consulted, after the approval has committed.
                        gate.ready.notify_one();
                        tokio::time::timeout(WAIT, gate.release.notified())
                            .await
                            .unwrap();
                    }
                    let reply = next.run(request).await;
                    if publish && gate.review_ref_reads.get().is_none() {
                        // Real authenticated Runtime action and Git update; delay only
                        // delivery of the result to the Backend's Host executor.
                        assert!(reply.status().is_success());
                        gate.parked.store(true, Ordering::Release);
                        gate.ready.notify_one();
                        tokio::time::timeout(WAIT, gate.release.notified())
                            .await
                            .unwrap();
                        gate.parked.store(false, Ordering::Release);
                    } else if worker_detail && gate.parked.load(Ordering::Acquire) {
                        assert!(reply.status().is_success());
                        gate.detach_observed_worker.notify_one();
                    }
                    reply
                }
            },
        ))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_selection_publication_fences_detach_until_runtime_reply() {
    run_publication_case(PublicationCase::DetachWhileDispatched).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_selection_publication_records_moved_source_without_dispatch() {
    run_publication_case(PublicationCase::SourceMovesAfterApproval).await;
}

#[derive(Clone, Copy)]
enum PublicationCase {
    DetachWhileDispatched,
    SourceMovesAfterApproval,
}

async fn run_publication_case(case: PublicationCase) {
    const TARGET: &str = "refs/heads/main";
    const SOURCE: &str = "refs/heads/candidate";
    let mut pg = PgFixture::start().await;
    let pg_config = pg.config();
    let (db, connection) = pg_config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    db.batch_execute("SET statement_timeout = '3s'")
        .await
        .unwrap();
    let product = Product::with_selector(CatalogSelector::Product);
    let config = product.config("catalog.toml", &pg_config, CATALOG_ID);
    let http = Client::builder()
        .no_proxy()
        .timeout(WAIT)
        .retry(reqwest::retry::never())
        .build()
        .unwrap();
    let bootstrap = product.serve(&config, true);
    let backend = ready(&bootstrap, &http).await;
    let owner = product.hosting_admin(&config, "publication-fence-owner");
    let token = owner["access_token"].as_str().unwrap();

    let root = product.fixture.root();
    let repo = private_repository(root);
    let target_before = fixture_git(&repo, &["rev-parse", TARGET]);
    fixture_git(&repo, &["switch", "-c", "candidate"]);
    fixture_git(
        &repo,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "--allow-empty",
            "--no-gpg-sign",
            "-m",
            "Publication fence candidate",
        ],
    );
    let source = fixture_git(&repo, &["rev-parse", SOURCE]);
    assert_ne!(source, target_before);
    let remote = root.join("origin.git");
    fixture_git(
        &repo,
        &["clone", "--bare", "--", ".", remote.to_str().unwrap()],
    );
    let remote = remote.canonicalize().unwrap();
    let created = workspace_json(
        http.post(format!("{backend}{WORKSPACES}"))
            .bearer_auth(token)
            .json(&json!({
                "operation_key":"publication-fence", "display_name":"Publication Fence",
                "repository":{"repository_key":"private", "uri":remote, "default_ref":TARGET},
            })),
        StatusCode::CREATED,
    )
    .await;
    let workspace = created["workspace"]["workspace_id"].as_str().unwrap();
    let prefix = format!("/api/w/{workspace}");
    let base = format!("{backend}{prefix}");
    let create_ticket = |title: &str| {
        workspace_json(
            http.post(format!("{base}/tickets")).bearer_auth(token).json(&json!({
                "title":title, "body":"Publish the isolated fixture source",
                "kind":"task", "priority":"P2", "labels":[], "risk_flags":[],
                "targets":[{"repository_key":"private", "access":"read_write", "ref_selector":TARGET}],
            })),
            StatusCode::OK,
        )
    };
    let ticket = create_ticket("Publication fence").await;
    let git_workdirs = root.join("workdirs");
    let gate = Arc::new(PublicationReply::default());
    let runtime = IsolatedWorkerRuntime::launch(
        &db,
        workspace,
        &backend,
        true,
        Some(git_workdirs.clone()),
        {
            let gate = gate.clone();
            move |app| gate.layer(app)
        },
    )
    .await;
    let registered = workspace_json(http.post(format!("{base}/runtimes")).bearer_auth(token).json(&json!({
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
    let workdir = workspace_json(
        http.post(format!("{base}/working-directories"))
            .bearer_auth(token)
            .json(&json!({
                "runtime_id":RUNTIME_ID, "repository_key":"private", "selector":SOURCE,
                "operation_id":"publication-fence-workdir",
            })),
        StatusCode::CREATED,
    )
    .await;
    let workdir_id = workdir["item"]["working_directory_id"].as_str().unwrap();
    let checkout = git_workdirs.join(workdir_id).join("checkout");
    fixture_git(
        &checkout,
        &["switch", "-C", "candidate", "origin/candidate"],
    );
    assert_eq!(fixture_git(&checkout, &["rev-parse", "HEAD"]), source);
    let mut payload = account_create_payload("publication-fence-coder");
    payload["workdir_attachments"] =
        json!([{"alias":"checkout", "working_directory_id":workdir_id}]);
    payload["authorization"]["assignment"]["grants"] = json!([
        {"kind":"namespace","value":{"namespace":"merge_request","keys":["merge_request.open","merge_request.publish"]}},
        {"kind":"namespace","value":{"namespace":"filesystem","keys":["filesystem.read","filesystem.write"]}},
        {"kind":"namespace","value":{"namespace":"bash","keys":["bash.execute"]}},
        {"kind":"namespace","value":{"namespace":"workdir","keys":["workdir.detach","workdir.attachment.list"]}},
    ]);
    let worker = workspace_json(
        http.post(format!("{base}/workers"))
            .bearer_auth(token)
            .json(&payload),
        StatusCode::OK,
    )
    .await;
    let worker_id = worker["worker_id"].as_str().unwrap();
    gate.worker_detail
        .set(format!("/v1/workers/{worker_id}"))
        .unwrap();
    let signer = RuntimeRequestSourceSigner::from_identity(&runtime.runtime_key);
    let signed = |method: Method, path: &str, payload: Option<Value>| {
        let target = format!("{prefix}{path}");
        let bytes = payload
            .as_ref()
            .map_or_else(Vec::new, |body| serde_json::to_vec(body).unwrap());
        let proof = signer
            .issue(
                &backend,
                workspace,
                Some(worker_id),
                WORKSPACE_REQUEST_PERMISSION,
                method.as_str(),
                &target,
                &bytes,
                chrono::Utc::now().timestamp(),
                60,
            )
            .unwrap();
        let req = http
            .request(method, format!("{backend}{target}"))
            .header(RUNTIME_REQUEST_SOURCE_PROOF_HEADER, proof)
            .header("x-yoi-runtime-id", RUNTIME_ID)
            .header("x-yoi-worker-id", worker_id);
        if payload.is_some() {
            req.header("content-type", "application/json").body(bytes)
        } else {
            req
        }
    };
    let attachments = "/workers/self/workdir-attachments";
    let active = workspace_json(signed(Method::GET, attachments, None), StatusCode::OK).await;
    let lifetime = active["items"][0]["connection_id"].as_str().unwrap();
    assert_eq!(active["items"][0]["alias"], "checkout");
    let open = |ticket: &Value| {
        let ticket_key = ticket["resource_key"].as_str().unwrap();
        workspace_json(
            signed(
                Method::POST,
                &format!("/tickets/{ticket_key}/merge-request"),
                Some(json!({
                    "repository_key":"private", "selector_from":SOURCE, "selector_to":TARGET, "summary":"Fence publication"
                })),
            ),
            StatusCode::OK,
        )
    };
    let mr = open(&ticket).await;
    let mr_id = mr["merge_request_id"].as_str().unwrap();
    let mr_path = format!("/merge-requests/{mr_id}");
    let sibling = match case {
        PublicationCase::DetachWhileDispatched => None,
        PublicationCase::SourceMovesAfterApproval => {
            // Separate Ticket, same selector: this MR is not part of the
            // approval snapshot but must receive its own movement notification.
            let sibling_ticket = create_ticket("Publication source sibling").await;
            let sibling_mr = open(&sibling_ticket).await;
            assert_ne!(sibling_mr["merge_request_id"], mr_id);
            Some((sibling_ticket, sibling_mr))
        }
    };
    let child = uuid::Uuid::now_v7().to_string();
    let capability = format!(
        "{}{}",
        uuid::Uuid::now_v7().simple(),
        uuid::Uuid::now_v7().simple()
    );
    assert_status(
        signed(
            Method::POST,
            "/internal/reviewer-child-sessions",
            Some(json!({"child_session_id":child})),
        ),
        StatusCode::NO_CONTENT,
        "register trusted Reviewer child",
    )
    .await;
    assert_status(
        signed(
            Method::POST,
            &format!("{mr_path}/review-capabilities"),
            Some(json!({
                "ticket_id":ticket["id"], "child_session_id":child, "capability_token":capability,
            })),
        ),
        StatusCode::OK,
        "save review request",
    )
    .await;
    assert_eq!(fixture_git(&remote, &["rev-parse", TARGET]), target_before);
    let approve = signed(
        Method::POST,
        &format!("{mr_path}/reviews"),
        Some(json!({
            "capability_token":capability, "decision":"approve", "body":"Publish the isolated fixture", "findings":[],
        })),
    );
    if sibling.is_some() {
        gate.review_ref_reads.set(AtomicUsize::new(0)).unwrap();
    }
    let reviewing = tokio::spawn(async move { approve.send().await.unwrap() });
    tokio::time::timeout(WAIT, gate.ready.notified())
        .await
        .expect("Runtime did not reach the publication gate");
    if let Some((sibling_ticket, sibling_mr)) = sibling {
        let saved_payload: String = db
            .query_one(
                "SELECT payload_json FROM yoi_catalog.merge_request_thread_events
             WHERE workspace_id=$1 AND merge_request_id=$2 AND kind='review'",
                &[&workspace, &mr_id],
            )
            .await
            .expect("approval must be committed before the preflight source read")
            .get(0);
        let saved: Value = serde_json::from_str(&saved_payload).unwrap();
        assert_eq!(saved["decision"], "approve");
        assert_eq!(saved["subject_ref"], source);

        let moved = fixture_git(
            &remote,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit-tree",
                &format!("{source}^{{tree}}"),
                "-p",
                &source,
                "-m",
                "Post-approval source advancement",
            ],
        );
        assert_ne!(moved, source);
        fixture_git(&remote, &["update-ref", SOURCE, &moved, &source]);
        gate.release.notify_one();

        let approval = reviewing.await.unwrap();
        assert_eq!(approval.status(), StatusCode::OK);
        let approval: Value = approval.json().await.unwrap();
        assert_eq!(approval["event_id"], saved["event_id"]);
        assert_eq!(approval["review_attempt"]["verdict"]["state"], "saved");
        assert_eq!(approval["publication"]["state"], "unconfirmed");
        let diagnostic = approval["publication"]["diagnostic"].as_str().unwrap();
        assert!(
            diagnostic.contains("Not dispatched: source changed"),
            "{diagnostic}"
        );
        assert_eq!(gate.dispatches.load(Ordering::Relaxed), 0);
        assert_eq!(fixture_git(&remote, &["rev-parse", TARGET]), target_before);

        // Read only committed catalog facts: a Show could independently
        // observe the moved source and hide a missing publication write.
        for (ticket, mr) in [(&ticket, &mr), (&sibling_ticket, &sibling_mr)] {
            assert_source_movement(&db, workspace, ticket, mr, &source, &moved).await;
        }
    } else {
        assert_eq!(fixture_git(&remote, &["rev-parse", TARGET]), source);

        let detach = signed(
            Method::DELETE,
            &format!("{attachments}/checkout?expected_connection_id={lifetime}"),
            None,
        );
        let mut detaching = tokio::spawn(async move { detach.send().await.unwrap() });
        tokio::time::timeout(WAIT, gate.detach_observed_worker.notified())
            .await
            .expect("detach did not enter the signed route's live Worker check");
        assert!(
            tokio::time::timeout(Duration::from_millis(350), &mut detaching)
                .await
                .is_err(),
            "detach settled before the publication reply was released"
        );
        let still_attached: bool = db.query_one(
        "SELECT unlinked_at IS NULL FROM yoi_catalog.worker_workdir_links
         WHERE workspace_id=$1 AND runtime_id=$2 AND worker_id=$3 AND alias='checkout' AND connection_id=$4",
        &[&workspace, &RUNTIME_ID, &worker_id, &lifetime],
    ).await.unwrap().get(0);
        assert!(
            still_attached,
            "detach replaced the Coder's saved connection while awaiting the Runtime reply"
        );
        gate.release.notify_one();

        let approval = reviewing.await.unwrap();
        assert_eq!(approval.status(), StatusCode::OK);
        let approval: Value = approval.json().await.unwrap();
        assert_eq!(approval["subject_ref"], source);
        assert_eq!(
            approval["publication"]["state"], "completed",
            "{}",
            approval["publication"]["diagnostic"]
        );
        let detached = detaching.await.unwrap();
        assert_eq!(detached.status(), StatusCode::OK);
        let detached: Value = detached.json().await.unwrap();
        assert_eq!(detached["attached"], false);
        assert_eq!(detached["connection_id"], lifetime);
        let remaining =
            workspace_json(signed(Method::GET, attachments, None), StatusCode::OK).await;
        assert_eq!(remaining["items"], json!([]));
    }

    server.shutdown().unwrap();
    assert_no_sqlite(runtime.runtime_root.path());
    runtime.finish().await;
    drop(db);
    driver.abort();
    pg.stop();
    product.finish();
}

async fn assert_source_movement(
    db: &tokio_postgres::Client,
    workspace: &str,
    ticket: &Value,
    mr: &Value,
    previous: &str,
    moved: &str,
) {
    let mr_id = mr["merge_request_id"].as_str().unwrap();
    let ticket_id = ticket["id"].as_str().unwrap();
    let owner = mr["thread"]
        .as_array()
        .unwrap()
        .iter()
        .find(|event| event["kind"] == "worker_assigned")
        .unwrap()["operation_id"]
        .as_str()
        .unwrap();
    let counts = db
        .query_one(
            "WITH movement AS (
             SELECT workspace_id, merge_request_id, sequence
             FROM yoi_catalog.merge_request_source_observations
             WHERE workspace_id=$1 AND merge_request_id=$2
               AND subject_ref=$3 AND previous_subject_ref=$4
         )
         SELECT (SELECT count(*) FROM movement),
                (SELECT count(*) FROM movement s JOIN yoi_catalog.notification_sources n
                 ON n.workspace_id=s.workspace_id
                   AND n.input_event_id='mr-source:' || s.merge_request_id || ':' || s.sequence
                 WHERE n.kind='mr_source_changed' AND n.ticket_id=$5
                   AND n.mr_owner_operation_id=$6)",
            &[&workspace, &mr_id, &moved, &previous, &ticket_id, &owner],
        )
        .await
        .unwrap();
    assert_eq!(counts.get::<_, i64>(0), 1, "source observation for {mr_id}");
    assert_eq!(
        counts.get::<_, i64>(1),
        1,
        "current owner notification source for {mr_id}"
    );
}
