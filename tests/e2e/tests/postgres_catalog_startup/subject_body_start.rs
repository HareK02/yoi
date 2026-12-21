//! Real catalog Subject Body Start through the Runtime Profile factory. Only
//! prerequisites are provisioned; the signed Runtime Session callback must
//! publish the native attribution and Journal writer before Start is accepted.

use super::worker_authority::{IsolatedWorkerRuntime, RUNTIME_ID};
use super::*;
use server_api::{
    SubjectBodyDisposition, SubjectBodyMutationResponse, SubjectBodyObservation, SubjectBodyRef,
    SubjectBodyResponse, SubjectBodyStartRequest,
    authorization::{PermissionReferenceEncoding, SUBJECT_CONVERSATION_PROFILE},
};
use yoi_workspace_server::{
    FeatureStorage, WorkspaceFeatureStorage,
    policy_config::{AdoptedSubjectPolicy, AssignmentSource, SubjectAssignmentSource},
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn product_subject_body_start_publishes_session_and_replays_after_server_restart() {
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
    // Policy mutation is not mounted in the isolated catalog. Seed only the
    // existing canonical execution permissions for mandatory startup reads and registration.
    let policy = AdoptedSubjectPolicy {
        source: SubjectAssignmentSource {
            subject_id: subject.clone(),
            execution: serde_json::from_value::<AssignmentSource>(json!({
                "namespaces":[
                    {"namespace":"session","keys":["session.record"]},
                    {"namespace":"journal","keys":["journal.startup.read","journal.startup.supply"]},
                    {"namespace":"memory","keys":["memory.resident.read","memory.resident.supply"]}
                ]
            }))
            .unwrap(),
            delegation: AssignmentSource::default(),
        },
        change_id: "subject-body-session-policy".into(),
        legacy_constraints: None,
        reference_encoding: PermissionReferenceEncoding::FeatureSetsV2,
    };
    let policy = serde_json::to_string(&policy).unwrap();
    assert_eq!(
        db.execute(
            "INSERT INTO yoi_catalog.workspace_configuration_policies
                (workspace_id,subject_id,policy_json) VALUES ($1,$2,$3)",
            &[&workspace, &subject, &policy],
        )
        .await
        .unwrap(),
        1
    );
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
    let url = format!("{backend}/api/w/{workspace}/subjektiv/subjects/{subject}/body");
    let get = || http.get(&url).bearer_auth(token);
    let post_start = || http.post(format!("{url}/start")).bearer_auth(token);
    let server = serve();
    assert_eq!(ready(&server, &http).await, backend);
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
        1,
        "replay cannot dispatch a second Worker"
    );
    assert_eq!(replay_workers[0].worker_ref, worker.worker_ref);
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
