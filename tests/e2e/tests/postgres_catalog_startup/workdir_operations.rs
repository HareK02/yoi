//! Opt-in via the `postgres_catalog_startup` target's `e2e` and
//! `postgres-catalog-validation` features. Requires the existing validation
//! binary, the private PostgreSQL fixture, and Git on PATH. When selecting
//! the startup-occupancy case, run the test process with a private
//! `YOI_RUNTIME_DIR` for the local Worker allocation table.

use super::*;
use server_api::{
    WorkingDirectoryCreateRequest, WorkingDirectoryCreateResponse, WorkingDirectoryDetailResponse,
    WorkingDirectoryListResponse, WorkingDirectoryMaterializerKind,
    WorkingDirectoryRemovalDisposition, WorkingDirectoryRemovalRequest,
    WorkingDirectoryRemovalResponse, WorkingDirectorySource, WorkingDirectoryStatusKind,
    WorkingDirectorySummary,
};
use std::{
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
        .with_spawn_model_client_factory(|| Box::new(NoInitialModel));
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
