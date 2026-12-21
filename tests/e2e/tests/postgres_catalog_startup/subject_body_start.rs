//! Real catalog Subject Body Start and native Session publication, followed by
//! direct Drive operations from that signed Worker and an owner policy change.

#[path = "subject_delegation_helpers.rs"]
mod subject_delegation_helpers;

use self::subject_delegation_helpers::SubjectDelegation;
use super::drive_content::wait_for_pg_lock;
use super::worker_authority::{IsolatedWorkerRuntime, RUNTIME_ID};
use super::*;
use reqwest::Method;
use server_api::{
    DriveEntry, DriveMutation, DriveMutationRequest, DriveMutationResponse, DriveReadTextResponse,
    DriveRequestState, DriveRequestStatusResponse, SubjectBodyDisposition,
    SubjectBodyMutationResponse, SubjectBodyObservation, SubjectBodyRef, SubjectBodyResponse,
    SubjectBodyStartRequest,
    authorization::SUBJECT_CONVERSATION_PROFILE,
    subject_policy::{
        SubjectPermissionPolicyAction, SubjectPermissionPolicyMutation,
        SubjectPermissionPolicyMutationResponse, SubjectPermissionPolicyResponse,
    },
};
use worker_runtime::auth::{
    RUNTIME_REQUEST_SOURCE_PROOF_HEADER, RuntimeRequestSourceSigner, WORKSPACE_REQUEST_PERMISSION,
};
use yoi_workspace_server::{
    FeatureStorage, WorkspaceFeatureStorage,
    policy_config::AssignmentSource,
    subjektiv::{
        SubjectRole, SubjectSessionAttribution, SubjektivStore,
        journal::{JournalHostContext, JournalWriterBinding},
        subject_worker_singleton_key,
    },
};

fn open_subject_store(
    parked_catalog: &Path,
    workspace: &str,
) -> (WorkspaceFeatureStorage, SubjektivStore) {
    assert!(!parked_catalog.exists());
    let scope = FeatureStorage::for_server_database(parked_catalog)
        .unwrap()
        .workspace(workspace)
        .unwrap();
    let registration = SubjektivStore::register(&scope).unwrap();
    let store = SubjektivStore::open(&scope, &registration).unwrap();
    (scope, store)
}

fn native_session_evidence(
    parked_catalog: &Path,
    workspace: &str,
    subject: &str,
    current: &SubjectBodyRef,
) -> (SubjectSessionAttribution, String) {
    let (_scope, store) = open_subject_store(parked_catalog, workspace);
    let attributions = store.subject_session_attributions(subject).unwrap();
    let [attribution] = attributions.as_slice() else {
        panic!("expected one Runtime-published Session attribution, got {attributions:?}");
    };
    assert_eq!(attribution.subject_id, subject);
    assert_eq!(attribution.runtime_id, current.runtime_id);
    assert_eq!(attribution.worker_id, current.worker_id);
    assert!(uuid::Uuid::parse_str(&attribution.session_id).is_ok());
    // validated_session looks up the saved Session-to-writer binding; it does
    // not create or reclaim one. Journal publication is distinct from attribution.
    let host = JournalHostContext::validated_session(&store, attribution.clone()).unwrap();
    let binding_id = host
        .writer_binding_id()
        .expect("Session callback must bind its Journal writer")
        .to_owned();
    assert!(
        store
            .journal_writer_active(&JournalWriterBinding {
                subject_id: subject.into(),
                runtime_id: current.runtime_id.clone(),
                worker_id: current.worker_id.clone(),
                binding_id: binding_id.clone(),
            })
            .unwrap()
    );
    (attribution.clone(), binding_id)
}

async fn start_body(
    request: RequestBuilder,
    start: &SubjectBodyStartRequest,
    db: &tokio_postgres::Client,
    workspace: &str,
) -> SubjectBodyResponse {
    let response = request.json(start).send().await.unwrap();
    let status = response.status();
    let body = response.text().await.unwrap();
    assert_eq!(status, StatusCode::OK, "Subject Body Start: {body}");
    let result: SubjectBodyMutationResponse = serde_json::from_str(&body).unwrap();
    assert_eq!(result.request_id, start.request_id);
    if result.disposition != SubjectBodyDisposition::Accepted {
        // Observe the actual isolated reservation rather than resending an
        // outcome-unknown Start. Startup failure JSON uses the typed transfer.
        let saved: Vec<Option<String>> = db.query(
            "SELECT startup_failure_json FROM yoi_catalog.worker_create_reservations WHERE workspace_id=$1",
            &[&workspace],
        ).await.unwrap().iter().map(|row| row.get(0)).collect();
        panic!(
            "Subject Body Start did not confirm Runtime initialization: {body}; startup failure: {saved:?}"
        );
    }
    result.body.expect("expected current body observation")
}

fn observed_body<'a>(
    body: &'a SubjectBodyResponse,
    workspace: &str,
    subject: &str,
) -> (&'a SubjectBodyRef, &'a str) {
    assert_eq!(body.workspace_id, workspace);
    assert_eq!(body.subject_id, subject);
    assert!(!body.can_start, "the occupied singleton cannot start again");
    let current = body.current.as_ref().expect("current singleton lease");
    assert_eq!(current.runtime_id, RUNTIME_ID);
    assert_eq!(current.generation, "1");
    let SubjectBodyObservation::Available { worker } = &body.observation else {
        panic!(
            "current Runtime Worker was not available: {:?}",
            body.observation
        );
    };
    assert_eq!(worker.runtime_id, current.runtime_id);
    assert_eq!(worker.worker_id, current.worker_id);
    assert_eq!(worker.workspace.workspace_id.as_deref(), Some(workspace));
    assert_eq!(
        worker.profile.as_deref(),
        Some(SUBJECT_CONVERSATION_PROFILE)
    );
    assert_eq!(
        worker.singleton_key.as_deref(),
        Some(subject_worker_singleton_key(subject).unwrap().as_str())
    );
    assert!(!worker.resource_key.is_empty());
    (current, &worker.resource_key)
}

async fn checked_json<T: serde::de::DeserializeOwned>(
    request: RequestBuilder,
    expected: StatusCode,
    stage: &str,
) -> T {
    let response = request
        .send()
        .await
        .unwrap_or_else(|error| panic!("{stage}: {error}"));
    let status = response.status();
    let body = response.text().await.unwrap();
    assert_eq!(status, expected, "{stage}: {body}");
    serde_json::from_str(&body).unwrap_or_else(|error| panic!("{stage}: {error}: {body}"))
}

async fn replace_subject_policy(
    put: RequestBuilder,
    operation_id: &str,
    expected_change_id: Option<String>,
    drive_keys: &[&str],
    delegate_keys: &[&str],
) -> SubjectPermissionPolicyMutationResponse {
    // Preserve the startup read/registration keys in both policy versions.
    let execution: AssignmentSource = serde_json::from_value(json!({
        "namespaces":[
            {"namespace":"session","keys":["session.record"]},
            {"namespace":"worker","keys":["worker.create"]},
            {"namespace":"journal","keys":["journal.startup.read","journal.startup.supply"]},
            {"namespace":"memory","keys":["memory.resident.read","memory.resident.supply"]},
            {"namespace":"drive","keys":drive_keys}
        ]
    }))
    .unwrap();
    let delegation: AssignmentSource = serde_json::from_value(json!({
        "namespaces":[{"namespace":"drive","keys":delegate_keys}]
    }))
    .unwrap();
    let request = SubjectPermissionPolicyMutation {
        operation_id: operation_id.into(),
        expected_change_id,
        action: SubjectPermissionPolicyAction::Replace {
            execution: execution.assignment(),
            delegation: delegation.assignment(),
        },
    };
    let result: SubjectPermissionPolicyMutationResponse =
        checked_json(put.json(&request), StatusCode::OK, operation_id).await;
    let policy = result.policy.as_ref().expect("saved replacement policy");
    assert_eq!(result.change_id.as_deref(), Some(policy.change_id.as_str()));
    assert_ne!(result.change_id, request.expected_change_id);
    result
}

async fn expect_drive_denied(request: RequestBuilder, operation: &str, stage: &str) {
    let error: Value = checked_json(request, StatusCode::FORBIDDEN, stage).await;
    // A generic proof rejection is not evidence of an authorized Worker being
    // denied by the Drive operation. Require the operation's public error.
    let details = &error["yoi_failure"]["details"];
    assert_eq!(details["operation"], operation, "{stage}: {error}");
    assert_eq!(details["code"], "denied", "{stage}: {error}");
    assert!(details.get("storage").is_none(), "{stage}: {error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn product_subject_body_and_delegated_drive_use_current_policy_across_restart() {
    let mut pg = PgFixture::start().await;
    let pg_config = pg.config();
    let (db, connection) = pg_config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    db.batch_execute("SET statement_timeout = '5s'")
        .await
        .unwrap();
    let product = Product::new();
    let config = product.config("subject-body.toml", &pg_config, CATALOG_ID);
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
    let owner = product.hosting_admin(&config, "subject-body-owner");
    let token = owner["access_token"].as_str().unwrap();
    let workspace = workspace_json(
        http.post(format!("{backend}{WORKSPACES}"))
            .bearer_auth(token)
            .json(&json!({"operation_key":"subject-body-workspace","display_name":"Subject Body"})),
        StatusCode::CREATED,
    )
    .await;
    let workspace = workspace["workspace"]["workspace_id"].as_str().unwrap();
    bootstrap.shutdown().unwrap();

    let subject = {
        let (_scope, store) = open_subject_store(&parked_catalog, workspace);
        let subject = store
            .create_subject(SubjectRole::new("body-start-fixture").unwrap())
            .unwrap()
            .id;
        assert!(
            store
                .subject_session_attributions(&subject)
                .unwrap()
                .is_empty()
        );
        subject
    };
    let runtime = IsolatedWorkerRuntime::start(&db, workspace, &backend, true).await;
    runtime.configure(&config);
    assert!(runtime.runtime.list_workers().unwrap().is_empty());

    // The Runtime request client and issuer trust are bound to this exact
    // loopback origin. Both product Server processes must listen there.
    let serve = || {
        product.command(&[
            "serve",
            "--listen",
            backend.strip_prefix("http://").unwrap(),
            "--catalog-validation",
            config.to_str().unwrap(),
        ])
    };
    let subject_url = format!("{backend}/api/w/{workspace}/subjektiv/subjects/{subject}");
    let policy_url = format!("{subject_url}/permission-policy");
    let get_policy = || http.get(&policy_url).bearer_auth(token);
    let put_policy = || http.put(&policy_url).bearer_auth(token);
    let get = || http.get(format!("{subject_url}/body")).bearer_auth(token);
    let post_start = || {
        http.post(format!("{subject_url}/body/start"))
            .bearer_auth(token)
    };
    let server = serve();
    assert_eq!(ready(&server, &http).await, backend);

    let prior: SubjectPermissionPolicyResponse =
        checked_json(get_policy(), StatusCode::OK, "initial Subject policy").await;
    assert!(prior.can_manage);
    assert!(prior.policy.is_none());
    let initial_policy = replace_subject_policy(
        put_policy(),
        "allow-body-drive",
        prior.change_id,
        &[
            "drive.root",
            "drive.create_text",
            "drive.metadata",
            "drive.read_text",
            "drive.request_status",
        ],
        &["drive.metadata", "drive.read_text"],
    )
    .await;

    let before: SubjectBodyResponse =
        serde_json::from_value(workspace_json(get(), StatusCode::OK).await).unwrap();
    assert!(before.can_start, "owner and Runtime must be available");
    assert_eq!(before.current, None);
    assert_eq!(before.observation, SubjectBodyObservation::Absent);

    let request = SubjectBodyStartRequest {
        request_id: "first-subject-body-start".into(),
        expected_current: None,
        expected_observation_token: None,
    };
    let started = start_body(post_start(), &request, &db, workspace).await;
    let (current, resource_key) = observed_body(&started, workspace, &subject);
    let workers = runtime.runtime.list_workers().unwrap();
    let [worker] = workers.as_slice() else {
        panic!("Start must allocate exactly one Runtime Worker, got {workers:?}");
    };
    assert_eq!(worker.worker_id.to_string(), current.worker_id);
    assert_eq!(worker.workspace_id.as_deref(), Some(workspace));
    assert_eq!(worker.lifecycle, protocol::WorkerLifecycleState::Active);

    let drive_scope = format!("/api/w/{workspace}/drive");
    let signer = RuntimeRequestSourceSigner::from_identity(&runtime.runtime_key);
    let signed_drive = |method: Method, suffix: &str, body: Option<Vec<u8>>| {
        let target = format!("{drive_scope}/{suffix}");
        // Sign the actual method, path + query, and bytes sent. Each call
        // issues a fresh proof from the fixture's trusted Runtime identity;
        // this does not borrow the owner's bearer or a Drive audit grant.
        let proof = signer
            .issue(
                &backend,
                workspace,
                Some(&current.worker_id),
                WORKSPACE_REQUEST_PERMISSION,
                method.as_str(),
                &target,
                body.as_deref().unwrap_or_default(),
                chrono::Utc::now().timestamp(),
                60,
            )
            .unwrap();
        let request = http
            .request(method, format!("{backend}{target}"))
            .header(RUNTIME_REQUEST_SOURCE_PROOF_HEADER, proof);
        match body {
            Some(bytes) => request
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(bytes),
            None => request,
        }
    };
    let root: DriveEntry = checked_json(
        signed_drive(Method::GET, "root", None),
        StatusCode::OK,
        "Subject Body Drive root",
    )
    .await;
    assert_eq!(root.entry.workspace_id, workspace);
    let text = "Written by the isolated Subject Body.";
    let create = DriveMutationRequest {
        request_id: "subject-body-drive-create".into(),
        mutation: DriveMutation::CreateText {
            parent: root.entry.clone(),
            name: "subject-body.txt".into(),
            text: text.into(),
            content_type: "text/plain".into(),
        },
    };
    let saved: DriveMutationResponse = checked_json(
        signed_drive(
            Method::POST,
            "mutate",
            Some(serde_json::to_vec(&create).unwrap()),
        ),
        StatusCode::OK,
        "Subject Body Drive create text",
    )
    .await;
    assert_eq!(saved.request_id, create.request_id);
    let file = saved.entry.clone().expect("committed Drive file");
    assert_eq!(file.entry.workspace_id, workspace);
    assert_eq!(file.last_mutation_id, create.request_id);
    let entry_query = format!("entry_workspace_id={workspace}&id={}", file.entry.node_id);
    let read_text = format!("read-text?{entry_query}&max_bytes=4096");
    let read: DriveReadTextResponse = checked_json(
        signed_drive(Method::GET, &read_text, None),
        StatusCode::OK,
        "Subject Body Drive read text before revocation",
    )
    .await;
    assert_eq!(read.entry, file);
    assert_eq!(read.text, text);
    assert!(!read.truncated);

    let delegation = SubjectDelegation::new(&http, &backend, &runtime, &started);
    let child = delegation.spawn("initial delegation").await;
    runtime
        .assert_account_retirement_preserves_delegated_child(
            &db,
            &http,
            &backend,
            workspace,
            token,
            &child.worker_id,
        )
        .await;
    let control_history = || async {
        db.query(
            "SELECT relation,origin,operation_id,grant_id FROM yoi_catalog.worker_control_grants
             WHERE workspace_id=$1 AND controller_runtime_id=$2 AND subject_runtime_id=$2
             AND ((controller_worker_id=$3 AND subject_worker_id=$4)
                OR (controller_worker_id=$4 AND subject_worker_id=$3)) ORDER BY relation",
            &[
                &workspace,
                &current.runtime_id,
                &current.worker_id,
                &child.worker_id,
            ],
        )
        .await
        .unwrap()
        .into_iter()
        .map(|row| {
            (
                row.get::<_, String>(0),
                row.get::<_, String>(1),
                row.get::<_, String>(2),
                row.get::<_, String>(3),
            )
        })
        .collect::<Vec<_>>()
    };
    let issued_control = control_history().await;
    assert_eq!(issued_control.len(), 2);
    assert_eq!(
        (issued_control[0].0.as_str(), issued_control[0].1.as_str()),
        ("reply", "execution_grant")
    );
    assert_eq!(
        (issued_control[1].0.as_str(), issued_control[1].1.as_str()),
        ("spawned", "worker_spawn")
    );
    delegation
        .assert_drive_access(&child, &file, Some(text), "initial delegation")
        .await;

    let next_create = DriveMutationRequest {
        request_id: "subject-body-drive-create-after-revoke".into(),
        mutation: DriveMutation::CreateText {
            parent: root.entry,
            name: "subject-body-revoked.txt".into(),
            text: text.into(),
            content_type: "text/plain".into(),
        },
    };
    let receipt = |request_id: &str| {
        checked_json::<DriveRequestStatusResponse>(
            signed_drive(Method::GET, &format!("requests/{request_id}"), None),
            StatusCode::OK,
            "Subject Body Drive request status",
        )
    };
    let receipts = || async {
        (
            receipt(&create.request_id).await,
            receipt(&next_create.request_id).await,
        )
    };
    let before_revocation = receipts().await;
    assert_eq!(
        before_revocation,
        (
            DriveRequestStatusResponse {
                request_id: create.request_id.clone(),
                state: DriveRequestState::Committed,
                response: Some(saved),
            },
            DriveRequestStatusResponse {
                request_id: next_create.request_id.clone(),
                state: DriveRequestState::Uncommitted,
                response: None,
            },
        )
    );

    // Let the product policy PUT take the native Subject writer first. Pause
    // it on the per-intent PG lock (not the policy lock: Drive never takes
    // this lock). The signed write must not publish on the old policy while
    // the revocation holds native authority admission.
    const REVOKE: &str = "revoke-body-drive-read-and-create-text";
    const INTENT_LOCK: &str = "SELECT pg_advisory_xact_lock(hashtextextended(jsonb_build_array($1::text,$2::text)::text, 3678109058338411140))";
    let (mut locker, lock_driver) = pg_config.connect(NoTls).await.unwrap();
    let lock_driver = tokio::spawn(lock_driver);
    let lock = locker.transaction().await.unwrap();
    lock.query_one(INTENT_LOCK, &[&workspace, &REVOKE])
        .await
        .unwrap();
    let replacing = tokio::spawn(replace_subject_policy(
        put_policy(),
        REVOKE,
        initial_policy.change_id,
        &["drive.root", "drive.metadata", "drive.request_status"],
        &["drive.metadata"],
    ));
    wait_for_pg_lock(&db, INTENT_LOCK).await;
    let source_proof_count = || async {
        db.query_one(
            "SELECT count(*) FROM yoi_catalog.worker_mutation_source_proof_jtis WHERE workspace_id=$1 AND runtime_id=$2",
            &[&workspace, &current.runtime_id],
        ).await.unwrap().get::<_, i64>(0)
    };
    let before_write = source_proof_count().await;
    let writing = tokio::spawn(expect_drive_denied(
        signed_drive(
            Method::POST,
            "mutate",
            Some(serde_json::to_vec(&next_create).unwrap()),
        ),
        "mutate",
        "Subject Body Drive create text racing with revocation",
    ));
    tokio::time::timeout(Duration::from_secs(2), async {
        while source_proof_count().await == before_write {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("the real Drive request reached signed-source verification");
    assert!(!writing.is_finished());
    lock.commit().await.unwrap();
    let revoked = replacing.await.unwrap();
    writing.await.unwrap();
    drop(locker);
    lock_driver.abort();
    // The typed denial, not an uncommitted snapshot by itself, establishes
    // the outcome. The receipt lookup checks that nothing was published.
    assert_eq!(receipts().await, before_revocation);
    expect_drive_denied(
        signed_drive(Method::GET, &read_text, None),
        "read_text",
        "Subject Body Drive read text after revocation",
    )
    .await;

    delegation
        .assert_drive_access(&child, &file, None, "revoked delegation")
        .await;
    delegation.assert_spawn_denied("revoked delegation").await;

    server.shutdown().unwrap();
    let native = native_session_evidence(&parked_catalog, workspace, &subject, current);

    // Keep Runtime and its Worker alive across the Server restart. Observe the
    // saved lease before sending one exact replay of the original absence intent.
    let restarted = serve();
    assert_eq!(ready(&restarted, &http).await, backend);
    let after: SubjectBodyResponse =
        serde_json::from_value(workspace_json(get(), StatusCode::OK).await).unwrap();
    assert_eq!(
        observed_body(&after, workspace, &subject),
        (current, resource_key)
    );
    let replay = start_body(post_start(), &request, &db, workspace).await;
    assert_eq!(
        observed_body(&replay, workspace, &subject),
        (current, resource_key)
    );
    let replay_workers = runtime.runtime.list_workers().unwrap();
    assert_eq!(
        replay_workers.len(),
        2,
        "replay cannot dispatch a second Subject Body"
    );
    assert!(
        replay_workers
            .iter()
            .any(|w| w.worker_ref == worker.worker_ref)
    );

    let retained_policy: SubjectPermissionPolicyResponse =
        checked_json(get_policy(), StatusCode::OK, "Subject policy after restart").await;
    assert_eq!(retained_policy.change_id, revoked.change_id);
    assert_eq!(retained_policy.policy, revoked.policy);
    assert_eq!(receipts().await, before_revocation);
    expect_drive_denied(
        signed_drive(Method::GET, &read_text, None),
        "read_text",
        "Subject Body Drive read text after restart",
    )
    .await;
    let metadata: DriveEntry = checked_json(
        signed_drive(Method::GET, &format!("metadata?{entry_query}"), None),
        StatusCode::OK,
        "same Subject Body can still read the file metadata",
    )
    .await;
    assert_eq!(metadata, file);
    let owner_read: DriveReadTextResponse = checked_json(
        http.get(format!("{backend}{drive_scope}/{read_text}"))
            .bearer_auth(token),
        StatusCode::OK,
        "owner can still read the committed Drive text",
    )
    .await;
    assert_eq!(owner_read.entry, file);
    assert_eq!(owner_read.text, text);

    delegation
        .assert_drive_access(&child, &file, None, "after restart")
        .await;
    replace_subject_policy(
        put_policy(),
        "regrant-delegated-read-text",
        revoked.change_id,
        &["drive.root", "drive.metadata", "drive.request_status"],
        &["drive.metadata", "drive.read_text"],
    )
    .await;
    delegation
        .assert_drive_access(&child, &file, None, "old grant after regrant")
        .await;
    let fresh = delegation.spawn("fresh delegation after regrant").await;
    delegation
        .assert_drive_access(&fresh, &file, Some(text), "fresh delegation after regrant")
        .await;

    assert_eq!(control_history().await, issued_control);

    restarted.shutdown().unwrap();
    assert_eq!(
        native_session_evidence(&parked_catalog, workspace, &subject, current),
        native,
        "restart and exact replay must not change Session attribution or Journal authority"
    );

    runtime.finish().await;
    drop(db);
    driver.abort();
    pg.stop();
    product.finish();
}
