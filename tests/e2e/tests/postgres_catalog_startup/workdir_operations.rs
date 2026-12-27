//! Opt-in via the `postgres_catalog_startup` target's `e2e` and
//! `postgres-catalog-validation` features. Requires the existing validation
//! binary, the private PostgreSQL fixture, and Git on PATH. When selecting
//! the Worker cases, run the test process with a private `YOI_RUNTIME_DIR`
//! for the local Worker allocation table.

#[path = "workdir_operations/ack_loss.rs"]
mod ack_loss;

use super::*;
use server_api::{
    WorkingDirectoryCreateRequest, WorkingDirectoryCreateResponse, WorkingDirectoryDetailResponse,
    WorkingDirectoryListResponse, WorkingDirectoryMaterializerKind,
    WorkingDirectoryRemovalDisposition, WorkingDirectoryRemovalRequest,
    WorkingDirectoryRemovalResponse, WorkingDirectorySource, WorkingDirectoryStatusKind,
    WorkingDirectorySummary,
};
use std::{
    collections::HashMap,
    process::{Command, Stdio},
    sync::Arc,
};
use worker_runtime::{
    worker_backend::{ProfileRuntimeWorkerFactory, WorkerRuntimeExecutionBackend},
    working_directory::RuntimeGitMaterializer,
    workspace_request::RuntimeWorkspaceRequestClient,
};
use yoi_workspace_server::repository_source::{
    parse_repository_source, repository_source_fingerprint,
};

const REPOSITORY: &str = "private-workdir-fixture";
const SELECTOR: &str = "refs/heads/main";
const LABEL: &str = "Private Git checkout";
const CREATE_OP: &str = "private-workdir-create";
const REMOVE_OP: &str = "private-workdir-remove";
const MARKER: &str = "workdir-fixture.txt";
const MARKER_BYTES: &[u8] = b"materialized from the private Git fixture\n";

fn git(repo: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .env_clear()
        .env(
            "PATH",
            std::env::var_os("PATH").expect("Git must be on PATH"),
        )
        .env("HOME", repo)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .current_dir(repo)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

async fn configure_git_runtime(fixture: &mut WorkerProduct, runtime_root: &Path) -> PathBuf {
    configure_git_runtime_with_model(fixture, runtime_root, || Box::new(NoInitialModel)).await
}

async fn configure_git_runtime_with_model(
    fixture: &mut WorkerProduct,
    runtime_root: &Path,
    model: impl Fn() -> Box<dyn agen::llm_client::client::LlmClient> + Send + Sync + 'static,
) -> PathBuf {
    // The parent fixture starts a Runtime with no Git materializer. Replace it
    // before serving product requests, retaining its private listener address,
    // Workspace binding, Runtime identity and issuer trust.
    assert!(fixture.runtime.list_workers().unwrap().is_empty());
    fixture.stop_listener().await;
    fixture.runtime.stop_runtime().unwrap();
    fs::create_dir(runtime_root).unwrap();
    let workdirs = runtime_root.join("git-workdirs");
    let client =
        RuntimeWorkspaceRequestClient::new(&fixture.workspace, &fixture.backend, RUNTIME_ID)
            .with_runtime_request_source(&fixture.runtime_key, &fixture.backend);
    let factory = ProfileRuntimeWorkerFactory::new(runtime_root.join("profiles"))
        .with_runtime_store_dir(runtime_root)
        .with_remote_worker_mutation_identity(fixture.runtime_key.clone())
        .with_workspace_request_client(client)
        .with_spawn_model_client_factory(model);
    let backend = WorkerRuntimeExecutionBackend::new(factory)
        .unwrap()
        .with_working_directory_materializer(RuntimeGitMaterializer::new(workdirs.clone()));
    fixture.runtime = worker_runtime::Runtime::with_fs_store_and_execution_backend(
        worker_runtime::FsRuntimeStoreOptions::new(runtime_root).with_runtime_id(RUNTIME_ID),
        Arc::new(backend),
    )
    .unwrap();
    fixture.runtime.bind_runtime_identity(RUNTIME_ID).unwrap();
    fixture.restart_listener().await;
    workdirs
}

async fn seed_repository(fixture: &WorkerProduct, repo: &Path) -> String {
    fs::create_dir(repo).unwrap();
    let repo = repo.canonicalize().unwrap();
    git(&repo, &["init", "--initial-branch=main", "--template="]);
    fs::write(repo.join(MARKER), MARKER_BYTES).unwrap();
    git(&repo, &["add", "--", MARKER]);
    git(
        &repo,
        &[
            "-c",
            "user.name=Workdir Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "--no-gpg-sign",
            "-m",
            "Private Workdir fixture",
        ],
    );
    let commit = git(&repo, &["rev-parse", "HEAD"]);

    // Isolated startup has no repository registration route for the existing
    // WorkerProduct Workspace. Seed only its repository, not a Workdir or an
    // operation receipt. All Workdir mutations below use product HTTP.
    let source = parse_repository_source(repo.to_str().unwrap()).unwrap();
    let source_kind = source.kind.as_str();
    let fingerprint = repository_source_fingerprint(&source);
    let inserted = fixture
        .db
        .execute(
            "INSERT INTO yoi_catalog.repositories
             (workspace_id, repository_id, repository_key, kind, provider, uri, default_ref,
              created_at, updated_at, source_kind, source_uri, source_fingerprint)
             VALUES ($1,$2,$2,'git','git',$3,$4,'1','1',$5,$3,$6)",
            &[
                &fixture.workspace,
                &REPOSITORY,
                &source.uri,
                &SELECTOR,
                &source_kind,
                &fingerprint,
            ],
        )
        .await
        .unwrap();
    assert_eq!(inserted, 1);
    commit
}

async fn response_json(request: RequestBuilder, expected: StatusCode, case: &str) -> Value {
    let response = request
        .send()
        .await
        .unwrap_or_else(|error| panic!("{case}: {error}"));
    let status = response.status();
    let body = response.text().await.unwrap();
    assert_eq!(status, expected, "{case}: {body}");
    serde_json::from_str(&body).unwrap_or_else(|error| panic!("{case}: {error}: {body}"))
}

fn assert_item(item: &WorkingDirectorySummary, id: &str, commit: &str) {
    assert_eq!(item.working_directory_id, id);
    assert_eq!(item.display_name.as_deref(), Some(LABEL));
    assert_eq!(
        item.source,
        WorkingDirectorySource::Repository {
            repository_key: REPOSITORY.into(),
        }
    );
    assert_eq!(
        item.materializer_kind,
        WorkingDirectoryMaterializerKind::RuntimeGitClone
    );
    assert_eq!(item.status, WorkingDirectoryStatusKind::Active);
    assert_eq!(item.creation_selector.as_deref(), Some(SELECTOR));
    assert_eq!(item.creation_ref.as_deref(), Some(commit));
    assert_eq!(item.current_ref.as_deref(), Some(commit));
    assert_eq!(item.cleanliness.as_deref(), Some("clean"));
    assert!(item.occupied_by.is_none());
}

async fn assert_inventory(
    fixture: &WorkerProduct,
    list: &str,
    id: &str,
    commit: &str,
    token: &str,
) {
    let detail: WorkingDirectoryDetailResponse = serde_json::from_value(
        response_json(
            fixture.http.get(format!("{list}/{id}")).bearer_auth(token),
            StatusCode::OK,
            "read Workdir detail",
        )
        .await,
    )
    .unwrap();
    assert_eq!(detail.workspace_id, fixture.workspace);
    assert_eq!(detail.runtime_id.as_deref(), Some(RUNTIME_ID));
    assert!(detail.diagnostics.is_empty(), "{:?}", detail.diagnostics);
    assert_item(&detail.item, id, commit);

    let inventory: WorkingDirectoryListResponse = serde_json::from_value(
        response_json(
            fixture.http.get(list).bearer_auth(token),
            StatusCode::OK,
            "list Workdirs",
        )
        .await,
    )
    .unwrap();
    assert_eq!(inventory.workspace_id, fixture.workspace);
    assert!(
        inventory.diagnostics.is_empty(),
        "{:?}",
        inventory.diagnostics
    );
    let [item] = inventory.items.as_slice() else {
        panic!("expected exactly one Workdir, got {:?}", inventory.items);
    };
    assert_item(item, id, commit);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn product_postgres_workdir_materializes_and_rechecks_authority_across_restart() {
    let mut fixture = WorkerProduct::start(false).await;
    let root = fixture.product.fixture.root().to_owned();
    let commit = seed_repository(&fixture, &root.join("private-repository")).await;
    let runtime_workdirs = configure_git_runtime(&mut fixture, &root.join("workdir-runtime")).await;
    let owner = fixture.owner["access_token"].as_str().unwrap();
    let nonmember = fixture
        .product
        .hosting_admin(&fixture.config, "workdir-nonmember");
    let outside = nonmember["access_token"].as_str().unwrap();

    let server = fixture.serve();
    assert_eq!(ready(&server, &fixture.http).await, fixture.backend);
    let list = format!(
        "{}/api/w/{}/working-directories",
        fixture.backend, fixture.workspace
    );
    let http = &fixture.http;
    let create_request = WorkingDirectoryCreateRequest {
        runtime_id: Some(RUNTIME_ID.into()),
        display_name: Some(LABEL.into()),
        repository_key: REPOSITORY.into(),
        selector: Some(SELECTOR.into()),
        operation_id: Some(CREATE_OP.into()),
    };
    let empty = response_json(
        http.get(&list).bearer_auth(owner),
        StatusCode::OK,
        "list before create",
    )
    .await;
    assert_eq!(empty["items"], json!([]));
    assert_eq!(empty["diagnostics"], json!([]));
    assert!(
        fixture
            .runtime
            .list_working_directories()
            .unwrap()
            .is_empty()
    );
    // Use a distinct operation ID for the denial, not a replay under a different actor.
    let refused_create = WorkingDirectoryCreateRequest {
        operation_id: Some("nonmember-workdir-create".into()),
        ..create_request.clone()
    };
    response_json(
        http.post(&list).bearer_auth(outside).json(&refused_create),
        StatusCode::FORBIDDEN,
        "nonmember create",
    )
    .await;

    // Every mutation is sent once. A transport/unknown outcome stops the test.
    let created: WorkingDirectoryCreateResponse = serde_json::from_value(
        response_json(
            http.post(&list).bearer_auth(owner).json(&create_request),
            StatusCode::CREATED,
            "create repository Workdir",
        )
        .await,
    )
    .unwrap();
    assert_eq!(created.workspace_id, fixture.workspace);
    assert_eq!(created.runtime_id, RUNTIME_ID);
    assert!(created.diagnostics.is_empty(), "{:?}", created.diagnostics);
    let id = created.item.working_directory_id.as_str();
    assert!(!id.is_empty());
    assert_item(&created.item, id, &commit);
    let workdir_root = runtime_workdirs.join(id);
    assert_eq!(
        fs::read(workdir_root.join("checkout").join(MARKER))
            .unwrap()
            .as_slice(),
        MARKER_BYTES
    );

    let saved = fixture
        .db
        .query_one(
            "SELECT o.state, o.resolved_runtime_id, r.materialization_status, r.creation_ref
             FROM yoi_catalog.workdir_create_operations o
             JOIN yoi_catalog.workdir_registry r
               ON (r.workspace_id,r.workdir_id)=(o.workspace_id,o.working_directory_id)
             WHERE o.workspace_id=$1 AND o.operation_id=$2 AND r.workdir_id=$3",
            &[&fixture.workspace, &CREATE_OP, &id],
        )
        .await
        .unwrap();
    assert_eq!(saved.get::<_, &str>(0), "succeeded");
    assert_eq!(saved.get::<_, &str>(1), RUNTIME_ID);
    assert_eq!(saved.get::<_, &str>(2), "present");
    assert_eq!(saved.get::<_, &str>(3), commit.as_str());
    assert_inventory(&fixture, &list, id, &commit, owner).await;

    // Restart the product server over the same PG catalog and live Runtime.
    let detail = format!("{list}/{id}");
    response_json(
        http.get(&detail).bearer_auth(outside),
        StatusCode::FORBIDDEN,
        "nonmember detail before restart",
    )
    .await;
    server.shutdown().unwrap();
    let restarted = fixture.serve();
    assert_eq!(ready(&restarted, http).await, fixture.backend);
    assert_inventory(&fixture, &list, id, &commit, owner).await;
    for url in [&list, &detail] {
        response_json(
            http.get(url).bearer_auth(outside),
            StatusCode::FORBIDDEN,
            "nonmember read after restart",
        )
        .await;
    }

    // Exercise deletion of an unclaimed checkout here; attached Worker
    // lifecycle and contention are separate from inventory and restart.
    let removed: WorkingDirectoryRemovalResponse = serde_json::from_value(
        response_json(
            http.delete(&detail)
                .bearer_auth(owner)
                .json(&WorkingDirectoryRemovalRequest {
                    operation_id: REMOVE_OP.into(),
                    reason: "Clean up the unclaimed private Git checkout".into(),
                    discard_partial: false,
                }),
            StatusCode::OK,
            "remove unclaimed Workdir",
        )
        .await,
    )
    .unwrap();
    assert_eq!(removed.working_directory_id, id);
    assert_eq!(
        removed.disposition,
        WorkingDirectoryRemovalDisposition::Removed
    );
    assert!(!removed.retryable);
    assert!(removed.failure_category.is_none());
    let saved_removal = fixture
        .db
        .query_one(
            "SELECT state, disposition, NOT EXISTS (
                SELECT 1 FROM yoi_catalog.workdir_registry r
                WHERE (r.workspace_id,r.workdir_id)=(o.workspace_id,o.workdir_id)
             )
             FROM yoi_catalog.workdir_removal_operations o
             WHERE o.workspace_id=$1 AND o.workdir_id=$2",
            &[&fixture.workspace, &id],
        )
        .await
        .unwrap();
    assert_eq!(saved_removal.get::<_, &str>(0), "completed");
    assert_eq!(saved_removal.get::<_, &str>(1), "removed");
    assert!(saved_removal.get::<_, bool>(2));
    assert!(!workdir_root.exists());
    assert!(
        fixture
            .runtime
            .list_working_directories()
            .unwrap()
            .is_empty()
    );
    let empty = response_json(
        http.get(&list).bearer_auth(owner),
        StatusCode::OK,
        "list after removal",
    )
    .await;
    assert_eq!(empty["items"], json!([]));
    assert_eq!(empty["diagnostics"], json!([]));

    restarted.shutdown().unwrap();
    fixture.finish().await; // Verifies the shared SQLite barrier and absence of server.db.
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn product_postgres_worker_list_omits_unconfirmed_startup_workdir_reservation() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let mut fixture = WorkerProduct::start(false).await;
    let root = fixture.product.fixture.root().to_owned();
    seed_repository(&fixture, &root.join("private-repository")).await;
    configure_git_runtime(&mut fixture, &root.join("workdir-runtime")).await;
    let create_calls = Arc::new(AtomicUsize::new(0));
    let probe = create_calls.clone();
    fixture.stop_listener().await;
    fixture
        .restart_listener_with(move |router| {
            router.layer(axum::middleware::from_fn(
                move |request: axum::extract::Request, next: axum::middleware::Next| {
                    let probe = probe.clone();
                    async move {
                        if request.method() == axum::http::Method::POST
                            && request.uri().path() == "/v1/workers"
                            && probe.fetch_add(1, Ordering::SeqCst) > 0
                        {
                            return axum::response::IntoResponse::into_response(
                                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                            );
                        }
                        next.run(request).await
                    }
                },
            ))
        })
        .await;
    let server = fixture.serve();
    let http = &fixture.http;
    assert_eq!(ready(&server, http).await, fixture.backend);
    let base = format!("{}/api/w/{}", fixture.backend, fixture.workspace);
    let url = format!("{base}/workers");
    let owner = fixture_owner(&fixture);
    let workdir = create_tool_workdir(&fixture, &base).await;
    let created = response_json(
        http.post(&url)
            .bearer_auth(owner)
            .json(&account_create_payload("list-boundary-established")),
        StatusCode::OK,
        "create established Worker",
    )
    .await;
    let list_established = async || {
        let listed = response_json(
            http.get(&url).bearer_auth(owner),
            StatusCode::OK,
            "list established Worker even with pending startup occupancy",
        )
        .await;
        let [item] = listed["items"].as_array().unwrap().as_slice() else {
            panic!("expected exactly one listed Worker");
        };
        assert_eq!(item["worker_id"], created["worker_id"]);
        item["resource_key"].as_str().unwrap().to_owned()
    };
    let established_key = list_established().await;
    assert!(established_key.starts_with("W-"));
    let numbering = async || {
        fixture
            .db
            .query_one(
                "SELECT jsonb_build_array(
                 (SELECT jsonb_agg(to_jsonb(k)) FROM yoi_catalog.workspace_resource_keys k
                  WHERE workspace_id=$1 AND resource_kind='worker'),
                 (SELECT next_sequence FROM yoi_catalog.workspace_resource_key_counters
                  WHERE workspace_id=$1 AND resource_kind='worker'))::text",
                &[&fixture.workspace],
            )
            .await
            .unwrap()
            .get::<_, String>(0)
    };
    let numbering_before = numbering().await;
    let claim = |operation| {
        let mut payload = account_create_payload(operation);
        payload["workdir_attachments"] = json!([{"alias":"main", "working_directory_id":workdir}]);
        payload["authorization"]["assignment"]["grants"] = json!([{"kind":"namespace","value":{"namespace":"filesystem","keys":["filesystem.read"]}}]);
        http.post(&url).bearer_auth(owner).json(&payload)
    };
    assert_status(
        claim("list-boundary-unconfirmed"),
        StatusCode::BAD_GATEWAY,
        "Runtime creation outcome not confirmed",
    )
    .await;
    let retained_occupancy = async || {
        fixture
            .db
            .query_one(
                "SELECT r.worker_id,l.connection_id
             FROM yoi_catalog.worker_registry r
             JOIN yoi_catalog.worker_create_reservations s USING (workspace_id,runtime_id,worker_id)
             JOIN yoi_catalog.worker_workdir_links l USING (workspace_id,runtime_id,worker_id)
             WHERE r.workspace_id=$1 AND l.workdir_id=$2 AND l.unlinked_at IS NULL
               AND s.state='reserved' AND s.allocation_key LIKE '%:list-boundary-unconfirmed'",
                &[&fixture.workspace, &workdir],
            )
            .await
            .unwrap()
            .get::<_, String>(1)
    };
    let connection = retained_occupancy().await;
    assert!(!connection.is_empty());
    assert_eq!(numbering().await, numbering_before);
    assert_eq!(list_established().await, established_key);
    assert_eq!(create_calls.load(Ordering::SeqCst), 2);
    server.shutdown().unwrap();

    let restarted = fixture.serve();
    assert_eq!(ready(&restarted, http).await, fixture.backend);
    assert_eq!(list_established().await, established_key);
    // A different operation still cannot acquire the occupied Workdir. The
    // unconfirmed create itself is never resubmitted.
    assert_status(
        claim("list-boundary-contender"),
        StatusCode::CONFLICT,
        "unconfirmed reservation still protects the sole Workdir occupant",
    )
    .await;
    assert_eq!(retained_occupancy().await, connection);
    assert_eq!(numbering().await, numbering_before);
    restarted.shutdown().unwrap();
    assert_eq!(create_calls.load(Ordering::SeqCst), 2);
    fixture.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn product_postgres_worker_list_distinguishes_reservations_and_missing_keys_at_limit() {
    let mut fixture = WorkerProduct::start(false).await;
    let owner_id = fixture.owner["user"]["account_id"].as_str().unwrap();
    // Seed only projection inputs in this private catalog. The other test
    // exercises a real launch; this one isolates list classification at the cap.
    fixture
        .db
        .execute(
            "INSERT INTO yoi_catalog.worker_registry
            (workspace_id,runtime_id,worker_id,display_name,retention_state,created_at,updated_at)
         SELECT $1,$2,'fixture-' || n,'Synthetic','normal','1',
                CASE n WHEN 201 THEN '3' ELSE '2' END
           FROM generate_series(1,201) AS n",
            &[&fixture.workspace, &RUNTIME_ID],
        )
        .await
        .unwrap();
    fixture.db.execute(
        "INSERT INTO yoi_catalog.worker_create_reservations
            (workspace_id,allocation_key,runtime_id,worker_id,create_fingerprint,state,created_at,updated_at)
         SELECT workspace_id,worker_id,runtime_id,worker_id,'synthetic','reserved','1','1'
           FROM yoi_catalog.worker_registry WHERE workspace_id=$1 AND worker_id IN ('fixture-1','fixture-201')",
        &[&fixture.workspace],
    ).await.unwrap();
    fixture
        .db
        .execute(
            "INSERT INTO yoi_catalog.workspace_resource_keys
         SELECT $1,'worker',upper(encode(convert_to($2,'UTF8'),'hex') || ':' ||
                encode(convert_to('fixture-' || n,'UTF8'),'hex')),n,'W-' || n,'1'
           FROM generate_series(1,200) AS n",
            &[&fixture.workspace, &RUNTIME_ID],
        )
        .await
        .unwrap();
    fixture
        .db
        .execute(
            "INSERT INTO yoi_catalog.core_worker_execution_grants
            (workspace_id,grant_id,creation_operation_id,runtime_id,worker_id,grant_json,revoked)
         VALUES ($1,'synthetic-grant','fixture-201',$2,'fixture-201','{}',0)",
            &[&fixture.workspace, &RUNTIME_ID],
        )
        .await
        .unwrap();
    fixture.db.execute(
        "INSERT INTO yoi_catalog.core_worker_launch_bindings
            (workspace_id,operation_id,caller_account_id,caller_fingerprint,runtime_id,worker_id,grant_id,config_bundle_json)
         VALUES ($1,'fixture-201',$3,'synthetic',$2,'fixture-201','synthetic-grant','{}')",
        &[&fixture.workspace, &RUNTIME_ID, &owner_id],
    ).await.unwrap();
    // The deferred foreign keys require both halves of the synthetic identity.
    let tx = fixture.db.transaction().await.unwrap();
    tx.execute(
        "INSERT INTO yoi_catalog.external_workdir_grants
            (workspace_id,grant_id,workdir_id,provider_instance_id,display_name,permissions,
             created_by,created_at,generation,status,updated_at)
         VALUES ($1,'synthetic','synthetic-workdir','synthetic-provider','Synthetic Workdir',
                 'read_only',$2,'1',1,'offline','1')",
        &[&fixture.workspace, &owner_id],
    )
    .await
    .unwrap();
    tx.execute(
        "INSERT INTO yoi_catalog.workdir_registry
            (workspace_id,workdir_id,source_kind,external_grant_id,materialization_status,cleanliness,created_at,updated_at)
         VALUES ($1,'synthetic-workdir','external_grant','synthetic','unknown','unknown','1','1')",
        &[&fixture.workspace],
    ).await.unwrap();
    tx.commit().await.unwrap();
    fixture
        .db
        .execute(
            "INSERT INTO yoi_catalog.worker_workdir_links
            (workspace_id,runtime_id,worker_id,workdir_id,alias,linked_at,capabilities)
         VALUES ($1,$2,'fixture-201','synthetic-workdir','main','1','read_only')",
            &[&fixture.workspace, &RUNTIME_ID],
        )
        .await
        .unwrap();

    let server = fixture.serve();
    assert_eq!(ready(&server, &fixture.http).await, fixture.backend);
    let list = || {
        fixture
            .http
            .get(format!(
                "{}/api/w/{}/workers",
                fixture.backend, fixture.workspace
            ))
            .bearer_auth(fixture_owner(&fixture))
    };
    let response = response_json(list(), StatusCode::OK, "list at the cap").await;
    let items = response["items"].as_array().unwrap();
    assert_eq!(items.len(), 200);
    // The SQLite-style reserved row already has a W-key and is still visible.
    assert_eq!(items[0]["worker_id"], "fixture-1");
    assert_eq!(items[0]["resource_key"], "W-1");

    // Losing the only live occupancy marker makes the unnumbered row an
    // anomaly, not an omitted protective record. Only synthetic data is edited.
    fixture
        .db
        .execute(
            "UPDATE yoi_catalog.worker_workdir_links SET unlinked_at='4'
          WHERE workspace_id=$1 AND worker_id='fixture-201'",
            &[&fixture.workspace],
        )
        .await
        .unwrap();
    assert_status(
        list(),
        StatusCode::INTERNAL_SERVER_ERROR,
        "do not hide anomalous missing key",
    )
    .await;
    server.shutdown().unwrap();
    fixture.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn product_postgres_workdir_has_one_startup_occupant() {
    let mut fixture = WorkerProduct::start(false).await;
    let root = fixture.product.fixture.root().to_owned();
    seed_repository(&fixture, &root.join("private-repository")).await;
    configure_git_runtime(&mut fixture, &root.join("workdir-runtime")).await;
    let owner = fixture.owner["access_token"].as_str().unwrap();
    let server = fixture.serve();
    let http = &fixture.http;
    assert_eq!(ready(&server, http).await, fixture.backend);
    let base = format!("{}/api/w/{}", fixture.backend, fixture.workspace);
    let list = format!("{base}/working-directories");
    let created: WorkingDirectoryCreateResponse = serde_json::from_value(
        response_json(
            http.post(&list)
                .bearer_auth(owner)
                .json(&WorkingDirectoryCreateRequest {
                    runtime_id: Some(RUNTIME_ID.into()),
                    display_name: Some(LABEL.into()),
                    repository_key: REPOSITORY.into(),
                    selector: Some(SELECTOR.into()),
                    operation_id: Some(CREATE_OP.into()),
                }),
            StatusCode::CREATED,
            "create checkout for competing Workers",
        )
        .await,
    )
    .unwrap();
    let id = &created.item.working_directory_id;
    let claim = |op| {
        let mut payload = account_create_payload(op);
        payload["workdir_attachments"] = json!([{"alias":"main", "working_directory_id":id}]);
        payload["authorization"]["assignment"]["grants"] = json!([{"kind":"namespace","value":{"namespace":"filesystem","keys":["filesystem.read"]}}]);
        http.post(format!("{base}/workers"))
            .bearer_auth(owner)
            .json(&payload)
    };
    // Two distinct allocations race; neither operation is resubmitted.
    let (first, second) = tokio::join!(
        claim("workdir-claim-first").send(),
        claim("workdir-claim-second").send()
    );
    let first = first.unwrap();
    let second = second.unwrap();
    let statuses = [first.status(), second.status()];
    let bodies = [first.text().await.unwrap(), second.text().await.unwrap()];
    let winner = statuses
        .iter()
        .position(|status| *status == StatusCode::OK)
        .unwrap_or_else(|| panic!("no Worker launched: {statuses:?} {bodies:?}"));
    assert_eq!(statuses[1 - winner], StatusCode::CONFLICT, "{bodies:?}");
    let created: Value = serde_json::from_str(&bodies[winner]).unwrap();
    let worker = created["worker_id"].as_str().unwrap();
    let observed = fixture.runtime.list_workers().unwrap();
    assert_eq!(observed.len(), 1);
    assert_eq!(observed[0].worker_id.to_string(), worker);
    assert_eq!(observed[0].workdir_attachments.len(), 1);
    let inventory: WorkingDirectoryListResponse = serde_json::from_value(
        response_json(
            http.get(&list).bearer_auth(owner),
            StatusCode::OK,
            "list occupied Workdir",
        )
        .await,
    )
    .unwrap();
    let [item] = inventory.items.as_slice() else {
        panic!("expected one Workdir");
    };
    assert_eq!(item.occupied_by.as_ref().unwrap().worker_id, worker);
    server.shutdown().unwrap();
    let restarted = fixture.serve();
    assert_eq!(ready(&restarted, http).await, fixture.backend);
    use server_api::authorization::{OperationAuthorizationRequest, PermissionResource};
    let path = format!("/api/w/{}/authorization/check", fixture.workspace);
    let resource = PermissionResource::Workdir {
        working_directory_id: id.clone(),
        path: MARKER.into(),
        recursive: false,
    };
    let signed_check = |operation: &str| {
        let request = OperationAuthorizationRequest {
            operation: operation.into(),
            resource: resource.clone(),
        };
        let body = serde_json::to_vec(&request).unwrap();
        let proof = RuntimeRequestSourceSigner::from_identity(&fixture.runtime_key)
            .issue(
                &fixture.backend,
                &fixture.workspace,
                Some(worker),
                WORKSPACE_REQUEST_PERMISSION,
                "POST",
                &path,
                &body,
                chrono::Utc::now().timestamp(),
                60,
            )
            .unwrap();
        http.post(format!("{}{path}", fixture.backend))
            .header(RUNTIME_REQUEST_SOURCE_PROOF_HEADER, proof)
            .header("content-type", "application/json")
            .body(body)
    };
    let allowed = response_json(
        signed_check("filesystem.read"),
        StatusCode::OK,
        "attached Worker read scope after restart",
    )
    .await;
    assert_eq!(allowed["scope"], serde_json::to_value(&resource).unwrap());
    assert_status(
        signed_check("filesystem.write"),
        StatusCode::FORBIDDEN,
        "attachment does not grant Worker write access",
    )
    .await;

    let detail = format!("{list}/{id}");
    let blocked: WorkingDirectoryRemovalResponse = serde_json::from_value(
        response_json(
            http.delete(&detail)
                .bearer_auth(owner)
                .json(&WorkingDirectoryRemovalRequest {
                    operation_id: "remove-occupied-workdir".into(),
                    reason: "Verify that a live attachment protects this test checkout".into(),
                    discard_partial: false,
                }),
            StatusCode::OK,
            "do not delete occupied Workdir",
        )
        .await,
    )
    .unwrap();
    assert_eq!(
        blocked.disposition,
        WorkingDirectoryRemovalDisposition::Retained
    );
    assert_eq!(
        blocked.failure_category.as_deref(),
        Some("blocked_by_live_authority")
    );

    restarted.shutdown().unwrap();
    fixture.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn product_postgres_workdir_reconciles_failed_removal_commit_without_resending() {
    let mut fixture = WorkerProduct::start(false).await;
    let root = fixture.product.fixture.root().to_owned();
    seed_repository(&fixture, &root.join("private-repository")).await;
    let runtime_workdirs = configure_git_runtime(&mut fixture, &root.join("workdir-runtime")).await;
    let owner = fixture.owner["access_token"].as_str().unwrap();
    let server = fixture.serve();
    let http = &fixture.http;
    assert_eq!(ready(&server, http).await, fixture.backend);
    let list = format!(
        "{}/api/w/{}/working-directories",
        fixture.backend, fixture.workspace
    );
    let created = response_json(
        http.post(&list)
            .bearer_auth(owner)
            .json(&WorkingDirectoryCreateRequest {
                runtime_id: Some(RUNTIME_ID.into()),
                display_name: Some(LABEL.into()),
                repository_key: REPOSITORY.into(),
                selector: Some(SELECTOR.into()),
                operation_id: Some(CREATE_OP.into()),
            }),
        StatusCode::CREATED,
        "create checkout for removal checkpoint",
    )
    .await;
    let id = created["item"]["working_directory_id"].as_str().unwrap();
    fixture.db.batch_execute(
        "CREATE FUNCTION yoi_catalog.fixture_refuse_workdir_completion() RETURNS trigger
         LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'injected removal completion failure'; END; $$;
         CREATE TRIGGER fixture_refuse_workdir_completion BEFORE UPDATE
         ON yoi_catalog.workdir_removal_operations FOR EACH ROW
         WHEN (NEW.state='completed') EXECUTE FUNCTION yoi_catalog.fixture_refuse_workdir_completion();",
    ).await.unwrap();
    let response = http
        .delete(format!("{list}/{id}"))
        .bearer_auth(owner)
        .json(&WorkingDirectoryRemovalRequest {
            operation_id: REMOVE_OP.into(),
            reason: "Exercise the isolated completion fault".into(),
            discard_partial: false,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "{}",
        response.text().await.unwrap()
    );
    // Provider deletion happened but both catalog writes rolled back. Never
    // confirm by resending DELETE; recovery must observe provider absence.
    assert!(!runtime_workdirs.join(id).exists());
    let observe = async || {
        let row = fixture
            .db
            .query_one(
                "SELECT state, disposition, attempt_id IS NOT NULL, EXISTS (
                SELECT 1 FROM yoi_catalog.workdir_registry r
                WHERE (r.workspace_id,r.workdir_id)=(o.workspace_id,o.workdir_id)
             ) FROM yoi_catalog.workdir_removal_operations o
             WHERE o.workspace_id=$1 AND o.workdir_id=$2",
                &[&fixture.workspace, &id],
            )
            .await
            .unwrap();
        (
            row.get::<_, String>(0),
            row.get::<_, Option<String>>(1),
            row.get::<_, bool>(2),
            row.get::<_, bool>(3),
        )
    };
    assert_eq!(observe().await, ("pending".into(), None, true, true));
    server.shutdown().unwrap();
    fixture.db.batch_execute(
        "DROP TRIGGER fixture_refuse_workdir_completion ON yoi_catalog.workdir_removal_operations;
         DROP FUNCTION yoi_catalog.fixture_refuse_workdir_completion();",
    ).await.unwrap();
    let restarted = fixture.serve();
    assert_eq!(ready(&restarted, http).await, fixture.backend);
    assert_eq!(
        observe().await,
        ("completed".into(), Some("removed".into()), true, false)
    );
    assert!(
        fixture
            .runtime
            .list_working_directories()
            .unwrap()
            .is_empty()
    );
    restarted.shutdown().unwrap();
    fixture.finish().await;
}

// This substitute supplies only model events. Controller, tool dispatch, Runtime
// request signing, Workspace authority, provider I/O and ToolResults are real.
#[derive(Clone, Default)]
struct WorkdirToolModel(Arc<std::sync::Mutex<HashMap<String, WorkdirToolStep>>>);

struct WorkdirToolStep {
    id: &'static str,
    tool: &'static str,
    input: Value,
    issued: bool,
    rendezvous: Option<Arc<tokio::sync::Barrier>>,
    result: tokio::sync::oneshot::Sender<Result<agen::Item, String>>,
}

#[async_trait::async_trait]
impl agen::llm_client::client::LlmClient for WorkdirToolModel {
    async fn stream(
        &self,
        request: agen::llm_client::types::Request,
    ) -> Result<agen::llm_client::client::ResponseStream, agen::llm_client::error::ClientError>
    {
        use agen::llm_client::{
            event::{Event, StopReason},
            types::Role,
        };

        let tool_events = {
            let mut steps = self.0.lock().unwrap();
            let observed = request.items.iter().find_map(|item| {
                let agen::Item::ToolResult { call_id, .. } = item else {
                    return None;
                };
                steps.iter().find_map(|(trigger, step)| {
                    (call_id == step.id).then(|| (trigger.clone(), (*item).clone()))
                })
            });
            if let Some((trigger, result)) = observed {
                let step = steps.remove(&trigger).unwrap();
                let _ = step.result.send(Ok(result));
                None
            } else if let Some(message) = request.items.iter().rev().find(|item| {
                matches!(
                    item,
                    agen::Item::Message {
                        role: Role::User,
                        ..
                    }
                )
            }) {
                let message = serde_json::to_string(message).unwrap();
                let trigger = steps.iter().find_map(|(trigger, step)| {
                    (!step.issued && message.contains(trigger.as_str())).then(|| trigger.clone())
                });
                trigger.and_then(|trigger| {
                    let step = steps.get_mut(&trigger).unwrap();
                    if request.tools.iter().any(|tool| tool.name == step.tool) {
                        step.issued = true;
                        Some((
                            [
                                Event::tool_use_start(0, step.id, step.tool),
                                Event::tool_input_delta(0, step.input.to_string()),
                                Event::tool_use_stop(0),
                            ],
                            step.rendezvous.take(),
                        ))
                    } else {
                        let step = steps.remove(&trigger).unwrap();
                        let _ = step
                            .result
                            .send(Err(format!("{} not advertised", step.tool)));
                        None
                    }
                })
            } else {
                None
            }
        };
        if let Some((events, rendezvous)) = tool_events {
            if let Some(rendezvous) = rendezvous {
                // Release both tool emissions together; do not serialize the
                // two real Controller/HTTP requests in the model fixture.
                tokio::time::timeout(WAIT, rendezvous.wait())
                    .await
                    .expect("both Workers should reach the attach tool");
            }
            return Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok))));
        }
        let events = [
            Event::text_block_start(0),
            Event::text_delta(0, "fixture turn finished"),
            Event::text_block_stop(0, Some(StopReason::EndTurn)),
        ];
        Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok))))
    }

    fn clone_boxed(&self) -> Box<dyn agen::llm_client::client::LlmClient> {
        Box::new(self.clone())
    }
}

impl WorkdirToolModel {
    async fn invoke(
        &self,
        fixture: &WorkerProduct,
        worker: &worker_runtime::identity::WorkerRef,
        id: &'static str,
        tool: &'static str,
        input: Value,
    ) -> (bool, String, Option<String>) {
        self.invoke_with_rendezvous(fixture, worker, id, tool, input, None)
            .await
    }

    async fn invoke_with_rendezvous(
        &self,
        fixture: &WorkerProduct,
        worker: &worker_runtime::identity::WorkerRef,
        id: &'static str,
        tool: &'static str,
        input: Value,
        rendezvous: Option<Arc<tokio::sync::Barrier>>,
    ) -> (bool, String, Option<String>) {
        use worker_runtime::{catalog::WorkerStatus, interaction::WorkerInput};
        let trigger = format!("isolated-workdir-e2e:{id}");
        let (result, observed) = tokio::sync::oneshot::channel();
        assert!(
            self.0
                .lock()
                .unwrap()
                .insert(
                    trigger.clone(),
                    WorkdirToolStep {
                        id,
                        tool,
                        input,
                        issued: false,
                        rendezvous,
                        result,
                    }
                )
                .is_none(),
            "duplicate fixture step: {id}"
        );
        let runtime = fixture.runtime.clone();
        let worker = worker.clone();
        let worker_for_submit = worker.clone();
        let mut input = WorkerInput::user(trigger);
        input.submission_request_id = Some(id.into());
        // Submit once to the private Runtime. This is not an HTTP request forged
        // on behalf of a Worker: the real Controller executes the model's tool.
        let accepted =
            tokio::task::spawn_blocking(move || runtime.send_input(&worker_for_submit, input))
                .await
                .unwrap()
                .unwrap();
        assert_eq!(accepted.submission.unwrap().submission_request_id, id);
        let result = tokio::time::timeout(WAIT, observed)
            .await
            .unwrap_or_else(|_| panic!("{id}: no ToolResult"))
            .unwrap()
            .unwrap_or_else(|error| panic!("{id}: {error}"));
        // A result can enter model history before the submission becomes Idle.
        // Wait for this exact submission to finish before the next mutation.
        tokio::time::timeout(WAIT, async {
            loop {
                let detail = fixture.runtime.worker_detail(&worker).unwrap();
                if detail.status == WorkerStatus::Idle
                    && detail.last_finished_submission_request_id.as_deref() == Some(id)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{id}: Worker turn did not finish"));
        let agen::Item::ToolResult {
            is_error,
            summary,
            content,
            ..
        } = result
        else {
            unreachable!("script only captures ToolResult")
        };
        (is_error, summary, content)
    }
}

// Use the same private PG + server setup as the inventory test, with only the
// model client changed. Run with a private YOI_RUNTIME_DIR (local allocation).
async fn workdir_tool_fixture() -> (WorkerProduct, WorkdirToolModel, PathBuf, String) {
    let allocation_root =
        PathBuf::from(std::env::var_os("YOI_RUNTIME_DIR").expect(
            "point YOI_RUNTIME_DIR at a private temporary directory before running this test",
        ));
    assert!(
        allocation_root.is_absolute() && allocation_root.is_dir(),
        "YOI_RUNTIME_DIR must be an existing private absolute directory"
    );
    let mut fixture = WorkerProduct::start(false).await;
    let root = fixture.product.fixture.root().to_owned();
    seed_repository(&fixture, &root.join("private-repository")).await;
    let model = WorkdirToolModel::default();
    let client = model.clone();
    let workdirs =
        configure_git_runtime_with_model(&mut fixture, &root.join("workdir-runtime"), move || {
            Box::new(client.clone())
        })
        .await;
    let base = format!("{}/api/w/{}", fixture.backend, fixture.workspace);
    (fixture, model, workdirs, base)
}

fn fixture_owner(fixture: &WorkerProduct) -> &str {
    fixture.owner["access_token"].as_str().unwrap()
}

async fn create_tool_workdir(fixture: &WorkerProduct, base: &str) -> String {
    let body = response_json(
        fixture
            .http
            .post(format!("{base}/working-directories"))
            .bearer_auth(fixture_owner(fixture))
            .json(&WorkingDirectoryCreateRequest {
                runtime_id: Some(RUNTIME_ID.into()),
                repository_key: REPOSITORY.into(),
                display_name: Some(LABEL.into()),
                selector: Some(SELECTOR.into()),
                operation_id: Some(CREATE_OP.into()),
            }),
        StatusCode::CREATED,
        "create checkout for real Worker tools",
    )
    .await;
    body["item"]["working_directory_id"]
        .as_str()
        .unwrap()
        .to_owned()
}

async fn launch_tool_worker(
    fixture: &WorkerProduct,
    base: &str,
    launch_op: &str,
    profile: &str,
    startup_workdir: Option<&str>,
    grants: Value,
) -> worker_runtime::identity::WorkerRef {
    let mut payload = account_create_payload(launch_op);
    payload["profile"] = json!(profile);
    payload["authorization"]["assignment"]["grants"] = grants;
    if let Some(id) = startup_workdir {
        payload["workdir_attachments"] = json!([{"alias":"checkout", "working_directory_id":id}]);
    }
    let result = response_json(
        fixture
            .http
            .post(format!("{base}/workers"))
            .bearer_auth(fixture_owner(fixture))
            .json(&payload),
        StatusCode::OK,
        "launch Worker through product API",
    )
    .await;
    assert_eq!(result["runtime_id"], RUNTIME_ID);
    let id = result["worker_id"].as_str().unwrap();
    fixture
        .runtime
        .list_workers()
        .unwrap()
        .into_iter()
        .find(|worker| worker.worker_id.to_string() == id)
        .expect("accepted Worker on the actual Runtime")
        .worker_ref
}

async fn assert_worker_read(
    model: &WorkdirToolModel,
    fixture: &WorkerProduct,
    worker: &worker_runtime::identity::WorkerRef,
    case: &'static str,
) {
    let (error, summary, content) = model
        .invoke(
            fixture,
            worker,
            case,
            "Read",
            json!({"file_path":MARKER, "target_workdir":"checkout"}),
        )
        .await;
    assert!(!error, "{case}: {summary}: {content:?}");
    assert!(
        content.as_deref().is_some_and(|body| {
            body.contains(std::str::from_utf8(MARKER_BYTES).unwrap().trim_end())
        }),
        "{case}: did not read the private repository marker: {content:?}"
    );
}

async fn worker_workdir_connection(fixture: &WorkerProduct, workdir: &str, worker: &str) -> String {
    let row = fixture
        .db
        .query_one(
            "SELECT worker_id, runtime_id, alias, connection_id
         FROM yoi_catalog.worker_workdir_links
         WHERE workspace_id=$1 AND workdir_id=$2 AND unlinked_at IS NULL",
            &[&fixture.workspace, &workdir],
        )
        .await
        .unwrap();
    assert_eq!(row.get::<_, &str>(0), worker);
    assert_eq!(row.get::<_, &str>(1), RUNTIME_ID);
    assert_eq!(row.get::<_, &str>(2), "checkout");
    let connection: String = row.get(3);
    assert!(!connection.is_empty());
    connection
}

async fn assert_workdir_unlinked(fixture: &WorkerProduct, workdir: &str, connection: &str) {
    let row = fixture
        .db
        .query_one(
            "SELECT unlinked_at IS NOT NULL FROM yoi_catalog.worker_workdir_links
         WHERE workspace_id=$1 AND workdir_id=$2 AND connection_id=$3",
            &[&fixture.workspace, &workdir, &connection],
        )
        .await
        .unwrap();
    assert!(
        row.get::<_, bool>(0),
        "connection {connection} is still linked"
    );
}

// WorkdirDetach itself takes only an alias and resolves the current lifetime.
// Exercise the exact expected lifetime at the existing signed HTTP boundary,
// using the same private Runtime fixture identity and real Worker registration.
async fn signed_conditional_detach(
    fixture: &WorkerProduct,
    worker_id: &str,
    connection: &str,
    status: StatusCode,
) -> Value {
    let mut url = reqwest::Url::parse(&format!(
        "{}/api/w/{}/workers/self/workdir-attachments/checkout",
        fixture.backend, fixture.workspace,
    ))
    .unwrap();
    url.query_pairs_mut()
        .append_pair("expected_connection_id", connection);
    let target = format!("{}?{}", url.path(), url.query().unwrap());
    let proof = RuntimeRequestSourceSigner::from_identity(&fixture.runtime_key)
        .issue(
            &fixture.backend,
            &fixture.workspace,
            Some(worker_id),
            WORKSPACE_REQUEST_PERMISSION,
            "DELETE",
            &target,
            &[],
            chrono::Utc::now().timestamp(),
            60,
        )
        .unwrap();
    response_json(
        fixture
            .http
            .delete(url)
            .header(RUNTIME_REQUEST_SOURCE_PROOF_HEADER, proof),
        status,
        "signed conditional detach",
    )
    .await
}

async fn request_fixture_removal(
    fixture: &WorkerProduct,
    url: &str,
    operation: &str,
    workdir: &str,
) -> WorkingDirectoryRemovalResponse {
    let response: WorkingDirectoryRemovalResponse = serde_json::from_value(
        response_json(
            fixture
                .http
                .delete(url)
                .bearer_auth(fixture_owner(fixture))
                .json(&WorkingDirectoryRemovalRequest {
                    operation_id: operation.into(),
                    reason: "Verify occupancy of the isolated Worker checkout".into(),
                    discard_partial: false,
                }),
            StatusCode::OK,
            "request removal of Worker checkout",
        )
        .await,
    )
    .unwrap();
    assert_eq!(response.working_directory_id, workdir);
    response
}

// Exercise the product's real RuntimeWorkers subscription and the ordinary
// Workspace list. Only the read is repeated while awaiting a fresh snapshot.
async fn assert_current_worker_observation(fixture: &WorkerProduct, base: &str, worker_id: &str) {
    tokio::time::timeout(WAIT, async {
        loop {
            let list = response_json(
                fixture
                    .http
                    .get(format!("{base}/workers"))
                    .bearer_auth(fixture_owner(fixture)),
                StatusCode::OK,
                "read Worker observation through the catalog",
            )
            .await;
            if list["items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["worker_id"] == worker_id && item["availability"] == "observed")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("selected Runtime did not provide a current Worker observation");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn product_postgres_worker_reads_startup_workdir_and_rechecks_grant_after_restart() {
    let (fixture, model, workdirs, base) = workdir_tool_fixture().await;
    let server = fixture.serve();
    assert_eq!(ready(&server, &fixture.http).await, fixture.backend);
    let id = create_tool_workdir(&fixture, &base).await;
    let worker = launch_tool_worker(
        &fixture,
        &base,
        "workdir-startup-reader",
        "builtin:coder",
        Some(&id),
        json!([{"kind":"namespace","value":{"namespace":"filesystem","keys":["filesystem.read"]}}]),
    )
    .await;
    let worker_id = worker.worker_id.to_string();
    let connection = worker_workdir_connection(&fixture, &id, &worker_id).await;
    assert_current_worker_observation(&fixture, &base, &worker_id).await;
    assert_worker_read(&model, &fixture, &worker, "startup-read-before-restart").await;
    let detail = format!("{base}/working-directories/{id}");
    let retained = request_fixture_removal(&fixture, &detail, "remove-startup-occupied", &id).await;
    assert_eq!(
        retained.disposition,
        WorkingDirectoryRemovalDisposition::Retained
    );
    assert_eq!(
        retained.failure_category.as_deref(),
        Some("blocked_by_live_authority")
    );

    server.shutdown().unwrap();
    let restarted = fixture.serve();
    assert_eq!(ready(&restarted, &fixture.http).await, fixture.backend);
    assert_eq!(
        worker_workdir_connection(&fixture, &id, &worker_id).await,
        connection
    );
    assert_current_worker_observation(&fixture, &base, &worker_id).await;
    assert_worker_read(&model, &fixture, &worker, "startup-read-after-restart").await;

    // This isolated catalog doesn't expose grant revocation. Change exactly
    // the fixture grant's revocation flag, not its assignments, Worker/link
    // state, Runtime proof or provider. The next real Read must fail closed.
    let changed = fixture
        .db
        .execute(
            "UPDATE yoi_catalog.core_worker_execution_grants SET revoked=1
         WHERE workspace_id=$1 AND runtime_id=$2 AND worker_id=$3 AND revoked=0",
            &[&fixture.workspace, &RUNTIME_ID, &worker_id],
        )
        .await
        .unwrap();
    assert_eq!(changed, 1);
    let (error, summary, content) = model
        .invoke(
            &fixture,
            &worker,
            "startup-read-revoked",
            "Read",
            json!({"file_path":MARKER, "target_workdir":"checkout"}),
        )
        .await;
    assert!(error, "revoked Worker still read the checkout: {summary}");
    let content = content.expect("real Read denial should retain typed Workdir evidence");
    let report: Value = serde_json::from_str(&content).unwrap();
    assert_eq!(
        report["failure"]["domain"], "workdir",
        "{summary}: {report}"
    );
    assert_eq!(
        report["failure"]["reason"], "host_authorization_denied",
        "{summary}: {report}"
    );
    assert_eq!(
        report["failure"]["details"]["host_authorization"]["verification"],
        "request_verified"
    );
    assert!(!content.contains(std::str::from_utf8(MARKER_BYTES).unwrap().trim_end()));
    assert!(workdirs.join(&id).join("checkout").join(MARKER).is_file());
    assert_eq!(
        worker_workdir_connection(&fixture, &id, &worker_id).await,
        connection
    );

    restarted.shutdown().unwrap();
    fixture.finish().await;
}

// Ordinary self-attachment uses the production provider opener and signed
// session routes. Do not substitute a fixture session if opening fails.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn product_postgres_worker_attaches_reads_and_detaches_workdir_across_restart() {
    let (fixture, model, workdirs, base) = workdir_tool_fixture().await;
    let server = fixture.serve();
    assert_eq!(ready(&server, &fixture.http).await, fixture.backend);
    let id = create_tool_workdir(&fixture, &base).await;
    let detail = format!("{base}/working-directories/{id}");
    let reader =
        json!({"kind":"namespace","value":{"namespace":"filesystem","keys":["filesystem.read"]}});
    let unauthorized = launch_tool_worker(
        &fixture,
        &base,
        "workdir-no-attach-grant",
        "builtin:orchestrator",
        None,
        json!([reader.clone()]),
    )
    .await;
    let attach = || json!({"alias":"checkout", "working_directory_id":id});
    let (error, summary, content) = model
        .invoke(
            &fixture,
            &unauthorized,
            "regular-attach-denied",
            "WorkdirAttach",
            attach(),
        )
        .await;
    assert!(
        error && summary.contains("Host denied workdir.attach"),
        "{summary}: {content:?}"
    );
    let inventory = response_json(
        fixture
            .http
            .get(&detail)
            .bearer_auth(fixture_owner(&fixture)),
        StatusCode::OK,
        "observe checkout after denied attach",
    )
    .await;
    assert!(inventory["item"]["occupied_by"].is_null());

    let grants = json!([reader, {"kind":"namespace","value":{"namespace":"workdir","keys":[
        "workdir.read", "workdir.attach", "workdir.attachment.read", "workdir.attachment.list", "workdir.detach"
    ]}}]);
    let left = launch_tool_worker(
        &fixture,
        &base,
        "workdir-race-left",
        "builtin:orchestrator",
        None,
        grants.clone(),
    )
    .await;
    let right = launch_tool_worker(
        &fixture,
        &base,
        "workdir-race-right",
        "builtin:orchestrator",
        None,
        grants,
    )
    .await;
    for worker in [&left, &right] {
        assert!(
            fixture
                .runtime
                .worker_detail(worker)
                .unwrap()
                .workdir_attachments
                .is_empty()
        );
    }
    let rendezvous = Arc::new(tokio::sync::Barrier::new(2));
    let (left_result, right_result) = tokio::join!(
        model.invoke_with_rendezvous(
            &fixture,
            &left,
            "regular-race-left",
            "WorkdirAttach",
            attach(),
            Some(rendezvous.clone()),
        ),
        model.invoke_with_rendezvous(
            &fixture,
            &right,
            "regular-race-right",
            "WorkdirAttach",
            attach(),
            Some(rendezvous),
        ),
    );
    let (worker, loser, winner_result, loser_result) = match (left_result.0, right_result.0) {
        (false, true) => (left, right, left_result, right_result),
        (true, false) => (right, left, right_result, left_result),
        _ => panic!("expected exactly one successful attach: {left_result:?}; {right_result:?}"),
    };
    let (_, summary, content) = loser_result;
    let conflict: Value = serde_json::from_str(content.as_deref().unwrap_or_default())
        .unwrap_or_else(|error| {
            panic!("untyped competing attach failure: {error}: {summary}: {content:?}")
        });
    assert_eq!(
        conflict["result"]["conflict_code"], "workdir_occupied",
        "{conflict}"
    );
    assert_eq!(
        conflict["failure"]["reason"], "workdir_occupied",
        "{conflict}"
    );
    assert!(
        fixture
            .runtime
            .worker_detail(&loser)
            .unwrap()
            .workdir_attachments
            .is_empty()
    );

    let worker_id = worker.worker_id.to_string();
    let (_, summary, content) = winner_result;
    let receipt: Value = serde_json::from_str(content.as_deref().unwrap_or_default())
        .unwrap_or_else(|error| panic!("invalid winner receipt: {error}: {summary}: {content:?}"));
    assert_eq!(receipt["working_directory_id"], id);
    assert_eq!(receipt["alias"], "checkout");
    assert_eq!(receipt["attached"], true);
    assert_eq!(receipt["already_attached"], false);
    let connection = worker_workdir_connection(&fixture, &id, &worker_id).await;
    assert_eq!(receipt["connection_id"], connection);
    let inventory = response_json(
        fixture
            .http
            .get(&detail)
            .bearer_auth(fixture_owner(&fixture)),
        StatusCode::OK,
        "observe winner of competing attach",
    )
    .await;
    assert_eq!(inventory["item"]["occupied_by"]["runtime_id"], RUNTIME_ID);
    assert_eq!(inventory["item"]["occupied_by"]["worker_id"], worker_id);
    assert_worker_read(&model, &fixture, &worker, "regular-read-before-restart").await;
    let retained = request_fixture_removal(&fixture, &detail, "remove-regular-occupied", &id).await;
    assert_eq!(
        retained.disposition,
        WorkingDirectoryRemovalDisposition::Retained
    );
    assert_eq!(
        retained.failure_category.as_deref(),
        Some("blocked_by_live_authority")
    );

    server.shutdown().unwrap();
    let restarted = fixture.serve();
    assert_eq!(ready(&restarted, &fixture.http).await, fixture.backend);
    assert_eq!(
        worker_workdir_connection(&fixture, &id, &worker_id).await,
        connection
    );
    assert_worker_read(&model, &fixture, &worker, "regular-read-after-restart").await;
    let (error, summary, content) = model
        .invoke(
            &fixture,
            &worker,
            "regular-detach",
            "WorkdirDetach",
            json!({"alias":"checkout"}),
        )
        .await;
    assert!(!error, "{summary}: {content:?}");
    let receipt: Value = serde_json::from_str(content.as_deref().unwrap()).unwrap();
    assert_eq!(receipt["working_directory_id"], id);
    assert_eq!(receipt["connection_id"], connection);
    assert_eq!(receipt["attached"], false);
    assert_workdir_unlinked(&fixture, &id, &connection).await;
    let inventory = response_json(
        fixture
            .http
            .get(&detail)
            .bearer_auth(fixture_owner(&fixture)),
        StatusCode::OK,
        "observe checkout after detach",
    )
    .await;
    assert!(inventory["item"]["occupied_by"].is_null());

    // A new explicit attachment, not a retry: the previous detach was
    // confirmed. Keep the Worker, alias and Workdir identical so that only
    // the observed lifetime distinguishes the stale and current DELETEs.
    let (error, summary, content) = model
        .invoke(
            &fixture,
            &worker,
            "regular-new-lifetime",
            "WorkdirAttach",
            attach(),
        )
        .await;
    assert!(!error, "{summary}: {content:?}");
    let receipt: Value = serde_json::from_str(content.as_deref().unwrap()).unwrap();
    assert_eq!(receipt["attached"], true);
    assert_eq!(receipt["already_attached"], false);
    let replacement = worker_workdir_connection(&fixture, &id, &worker_id).await;
    assert_eq!(receipt["connection_id"], replacement);
    assert_ne!(replacement, connection);

    let stale =
        signed_conditional_detach(&fixture, &worker_id, &connection, StatusCode::CONFLICT).await;
    assert_eq!(
        stale["yoi_failure"]["reason"], "workdir_attachment_conflict",
        "{stale}"
    );
    // The legacy ledger reuses the inactive tuple on reattach. Only the new
    // connection is retained for this exact Worker/Workdir/alias tuple.
    let obsolete: i64 = fixture
        .db
        .query_one(
            "SELECT count(*) FROM yoi_catalog.worker_workdir_links
         WHERE workspace_id=$1 AND workdir_id=$2 AND connection_id=$3",
            &[&fixture.workspace, &id, &connection],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(obsolete, 0);
    assert_eq!(
        worker_workdir_connection(&fixture, &id, &worker_id).await,
        replacement
    );
    assert_worker_read(&model, &fixture, &worker, "regular-read-after-stale-detach").await;

    // The ordinary tool was already exercised above. Finish at the HTTP
    // boundary to prove the explicit condition succeeds with the current id.
    let detached =
        signed_conditional_detach(&fixture, &worker_id, &replacement, StatusCode::OK).await;
    assert_eq!(detached["working_directory_id"], id);
    assert_eq!(detached["connection_id"], replacement);
    assert_eq!(detached["attached"], false);
    assert_workdir_unlinked(&fixture, &id, &replacement).await;
    assert!(
        fixture
            .runtime
            .worker_detail(&worker)
            .unwrap()
            .workdir_attachments
            .is_empty()
    );

    let removed =
        request_fixture_removal(&fixture, &detail, "remove-after-confirmed-detach", &id).await;
    assert_eq!(
        removed.disposition,
        WorkingDirectoryRemovalDisposition::Removed
    );
    assert!(!workdirs.join(id).exists());
    restarted.shutdown().unwrap();
    fixture.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn product_postgres_worker_compensation_releases_startup_workdir_after_confirmed_absence() {
    let (fixture, _model, workdirs, base) = workdir_tool_fixture().await;
    let server = fixture.serve();
    assert_eq!(ready(&server, &fixture.http).await, fixture.backend);
    let id = create_tool_workdir(&fixture, &base).await;
    fixture
        .db
        .batch_execute(
            "CREATE FUNCTION yoi_catalog.fixture_fail_attached_worker_finalize() RETURNS trigger
         LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'attached Worker finalize fixture'; END; $$;
         CREATE TRIGGER fixture_fail_attached_worker_finalize BEFORE UPDATE OF state
         ON yoi_catalog.worker_create_reservations FOR EACH ROW
         WHEN (OLD.state='reserved' AND NEW.state='created'
               AND NEW.allocation_key LIKE '%:fault-attached-worker')
         EXECUTE FUNCTION yoi_catalog.fixture_fail_attached_worker_finalize();",
        )
        .await
        .unwrap();
    let mut payload = account_create_payload("fault-attached-worker");
    payload["workdir_attachments"] = json!([{"alias":"checkout", "working_directory_id":id}]);
    let reply = fixture
        .http
        .post(format!("{base}/workers"))
        .bearer_auth(fixture_owner(&fixture))
        .json(&payload)
        .send()
        .await
        .unwrap();
    assert!(!reply.status().is_success());
    let problem: Value = reply.json().await.unwrap();
    assert_eq!(
        problem["yoi_startup"]["operation"]["backend_compensation"], "completed",
        "{problem}"
    );
    let row = fixture.db.query_one(
        "SELECT s.worker_id,s.state,g.revoked,
         EXISTS (SELECT 1 FROM yoi_catalog.worker_registry r WHERE r.workspace_id=s.workspace_id
            AND r.runtime_id=s.runtime_id AND r.worker_id=s.worker_id),
         EXISTS (SELECT 1 FROM yoi_catalog.worker_workdir_links WHERE workspace_id=s.workspace_id AND workdir_id=$2)
         FROM yoi_catalog.worker_create_reservations s JOIN yoi_catalog.core_worker_execution_grants g
           ON g.workspace_id=s.workspace_id AND g.creation_operation_id=s.allocation_key
         WHERE s.workspace_id=$1 AND s.allocation_key LIKE '%:fault-attached-worker'",
        &[&fixture.workspace, &id],
    ).await.unwrap();
    assert_eq!(row.get::<_, &str>(1), "removed");
    assert_eq!(row.get::<_, i32>(2), 1);
    assert!(!row.get::<_, bool>(3) && !row.get::<_, bool>(4));
    assert!(
        fixture
            .runtime
            .list_workers()
            .unwrap()
            .iter()
            .all(|worker| worker.worker_id.to_string() != row.get::<_, &str>(0))
    );
    assert_eq!(
        fs::read(workdirs.join(&id).join("checkout").join(MARKER)).unwrap(),
        MARKER_BYTES
    );
    // A new, independent Worker may acquire the same Workdir; the failed create is never resent.
    launch_tool_worker(
        &fixture,
        &base,
        "successor-attached-worker",
        "builtin:coder",
        Some(&id),
        json!([]),
    )
    .await;
    server.shutdown().unwrap();
    fixture.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn product_postgres_runtime_workdir_routes_require_current_binding() {
    let (fixture, _model, workdirs, base) = workdir_tool_fixture().await;
    let server = fixture.serve();
    assert_eq!(ready(&server, &fixture.http).await, fixture.backend);
    let id = create_tool_workdir(&fixture, &base).await;
    let route = format!("{base}/runtimes/{RUNTIME_ID}/working-directories");
    let item = format!("{route}/{id}");
    let token = fixture_owner(&fixture);
    response_json(
        fixture.http.get(&item).bearer_auth(token),
        StatusCode::OK,
        "active binding",
    )
    .await;

    // A revoked fixture binding must not serve inventory or start new operations.
    assert_eq!(
        fixture
            .db
            .execute(
                "UPDATE yoi_catalog.workspace_runtime_bindings SET revoked_at='fixture-revoked'
         WHERE workspace_id=$1 AND runtime_id=$2 AND revoked_at IS NULL",
                &[&fixture.workspace, &RUNTIME_ID],
            )
            .await
            .unwrap(),
        1
    );
    let counts = async || {
        let row = fixture
            .db
            .query_one(
                "SELECT (SELECT count(*) FROM yoi_catalog.workdir_create_operations),
                    (SELECT count(*) FROM yoi_catalog.workdir_removal_operations)",
                &[],
            )
            .await
            .unwrap();
        (row.get::<_, i64>(0), row.get::<_, i64>(1))
    };
    let before = counts().await;
    for request in [
        fixture.http.get(&route),
        fixture.http.get(&item),
        fixture
            .http
            .post(&route)
            .json(&WorkingDirectoryCreateRequest {
                runtime_id: Some(RUNTIME_ID.into()),
                repository_key: REPOSITORY.into(),
                display_name: Some(LABEL.into()),
                selector: Some(SELECTOR.into()),
                operation_id: Some("revoked-binding-create".into()),
            }),
        fixture
            .http
            .delete(&item)
            .json(&WorkingDirectoryRemovalRequest {
                operation_id: "revoked-binding-cleanup".into(),
                reason: "Verify current Runtime binding".into(),
                discard_partial: false,
            }),
    ] {
        response_json(
            request.bearer_auth(token),
            StatusCode::NOT_FOUND,
            "revoked Runtime route",
        )
        .await;
    }
    assert_eq!(counts().await, before);
    assert!(workdirs.join(&id).join("checkout").join(MARKER).is_file());
    response_json(
        fixture
            .http
            .get(format!("{base}/working-directories"))
            .bearer_auth(token),
        StatusCode::OK,
        "Workspace inventory is not scoped to the retired route",
    )
    .await;
    server.shutdown().unwrap();
    fixture.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn product_postgres_workdir_inventory_reconciles_unobserved_registration() {
    let (fixture, _model, workdirs, base) = workdir_tool_fixture().await;
    let server = fixture.serve();
    assert_eq!(ready(&server, &fixture.http).await, fixture.backend);
    let id = create_tool_workdir(&fixture, &base).await;
    // Simulate loss of the entire isolated Runtime-side materialization, not
    // an attempted Backend deletion or a replay of a lifecycle operation.
    let quarantine = fixture.product.fixture.root().join("quarantined-fixture");
    fs::rename(workdirs.join(&id), &quarantine).unwrap();
    let result = response_json(
        fixture
            .http
            .get(format!("{base}/working-directories"))
            .bearer_auth(fixture_owner(&fixture)),
        StatusCode::OK,
        "read inventory after loss of local fixture materialization",
    )
    .await;
    let item = &result["items"][0];
    assert_eq!(item["working_directory_id"], id);
    assert_eq!(item["status"], "not_found", "{item}");
    let row = fixture
        .db
        .query_one(
            "SELECT materialization_status,cleanliness FROM yoi_catalog.workdir_registry
         WHERE workspace_id=$1 AND workdir_id=$2",
            &[&fixture.workspace, &id],
        )
        .await
        .unwrap();
    assert_eq!(
        (row.get::<_, &str>(0), row.get::<_, &str>(1)),
        ("not_found", "unknown")
    );
    assert!(quarantine.join("checkout").join(MARKER).is_file());
    server.shutdown().unwrap();
    fixture.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn product_postgres_workdir_predispatch_refusal_is_terminal_without_cleanup() {
    assert_workdir_refusal_is_terminal(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn product_postgres_workdir_claim_refusal_releases_unstarted_reservation() {
    assert_workdir_refusal_is_terminal(false).await;
}

async fn assert_workdir_refusal_is_terminal(after_claim: bool) {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let (mut fixture, _model, workdirs, base) = workdir_tool_fixture().await;
    let member = fixture
        .product
        .hosting_admin(&fixture.config, "refusal-fixture-member");
    let member_id = member["user"]["account_id"].as_str().unwrap();
    fixture
        .db
        .execute(
            "INSERT INTO yoi_catalog.workspace_members (workspace_id, account_id, membership_key)
         VALUES ($1, $2, 'refusal-fixture')",
            &[&fixture.workspace, &member_id],
        )
        .await
        .unwrap();
    let cleanup_calls = Arc::new(AtomicUsize::new(0));
    let probe = cleanup_calls.clone();
    fixture.stop_listener().await;
    fixture
        .restart_listener_with(move |router| {
            router.layer(axum::middleware::from_fn(
                move |request: axum::extract::Request, next: axum::middleware::Next| {
                    let probe = probe.clone();
                    async move {
                        if request.method() == axum::http::Method::DELETE {
                            probe.fetch_add(1, Ordering::SeqCst);
                        }
                        next.run(request).await
                    }
                },
            ))
        })
        .await;
    let server = fixture.serve();
    assert_eq!(ready(&server, &fixture.http).await, fixture.backend);
    let id = create_tool_workdir(&fixture, &base).await;
    let url = format!("{base}/working-directories/{id}");

    // Synthesize membership loss at either committed boundary, not by a
    // timing-dependent race. Both refusal paths must leave the checkout alone.
    let (event, condition) = if after_claim {
        (
            "UPDATE OF attempt_id",
            "WHEN (OLD.attempt_id IS NULL AND NEW.attempt_id IS NOT NULL)",
        )
    } else {
        ("INSERT", "")
    };
    fixture.db.batch_execute(&format!(
        "CREATE FUNCTION yoi_catalog.fixture_deny_removal_attempt() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN DELETE FROM yoi_catalog.workspace_members WHERE workspace_id=NEW.workspace_id
            AND membership_key='refusal-fixture'; RETURN NEW; END $$;
         CREATE TRIGGER fixture_deny_removal_attempt AFTER {event}
         ON yoi_catalog.workdir_removal_operations FOR EACH ROW
         {condition}
         EXECUTE FUNCTION yoi_catalog.fixture_deny_removal_attempt();",
    )).await.unwrap();
    let refusal = response_json(
        fixture
            .http
            .delete(&url)
            .bearer_auth(member["access_token"].as_str().unwrap())
            .json(&WorkingDirectoryRemovalRequest {
                operation_id: "fixture-refused-cleanup".into(),
                reason: "Verify a definite pre-dispatch refusal".into(),
                discard_partial: false,
            }),
        StatusCode::FORBIDDEN,
        "preserve original refusal",
    )
    .await;
    assert!(
        refusal
            .to_string()
            .contains("Workspace membership required"),
        "{refusal}"
    );
    let saved = async || {
        let row = fixture
            .db
            .query_one(
                "SELECT state,failure_category,retryable,attempt_id IS NOT NULL,
                    attempt_owner_pid IS NULL AND attempt_owner_start_marker IS NULL
             FROM yoi_catalog.workdir_removal_operations WHERE workspace_id=$1 AND workdir_id=$2",
                &[&fixture.workspace, &id],
            )
            .await
            .unwrap();
        assert_eq!(
            (row.get::<_, &str>(0), row.get::<_, Option<&str>>(1)),
            ("failed", Some("authority_changed"))
        );
        assert!(!row.get::<_, bool>(2));
        assert_eq!(row.get::<_, bool>(3), after_claim);
        assert!(row.get::<_, bool>(4));
    };
    saved().await;
    assert_eq!(cleanup_calls.load(Ordering::SeqCst), 0);
    assert!(workdirs.join(&id).join("checkout").join(MARKER).is_file());
    let server = if after_claim {
        server.shutdown().unwrap();
        let restarted = fixture.serve();
        assert_eq!(ready(&restarted, &fixture.http).await, fixture.backend);
        saved().await;
        assert_eq!(
            cleanup_calls.load(Ordering::SeqCst),
            0,
            "a terminal refusal is not a recovery candidate"
        );
        restarted
    } else {
        // The next authorized operation must be admitted without a restart.
        server
    };

    let later = response_json(
        fixture
            .http
            .delete(&url)
            .bearer_auth(fixture_owner(&fixture))
            .json(&WorkingDirectoryRemovalRequest {
                operation_id: "fixture-owner-cleanup".into(),
                reason: "Independent authorized cleanup".into(),
                discard_partial: false,
            }),
        StatusCode::OK,
        "failed attempt does not pin a later operation",
    )
    .await;
    assert_eq!(later["disposition"], "removed", "{later}");
    assert_eq!(cleanup_calls.load(Ordering::SeqCst), 1);
    assert!(!workdirs.join(&id).exists());
    server.shutdown().unwrap();
    fixture.finish().await;
}
