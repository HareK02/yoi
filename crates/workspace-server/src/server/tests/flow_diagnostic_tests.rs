//! Flow owner HTTP API -> temporary SQLite, and Worker Submit -> signed HTTP
//! router -> the same resolution handler -> public Controller events. Only the
//! transport scheduling, external model, and failure inputs are fixtures.
//! Run: `cargo test -p yoi-workspace-server --lib flow_diagnostic_tests`.
use super::*;
use protocol::{Event, Method as WorkerMethod, Segment, submission_outcome::SubmissionOutcome};
use server_api::flow_source_failure::FlowSourceFailureReason as Reason;
use session_store::LogEntry;
use std::time::Duration;
use worker::{
    WorkspaceClient, WorkspaceClientError, WorkspaceRequest, WorkspaceRequestMethod,
    WorkspaceResponse as WorkerWorkspaceResponse, controller::WorkerController,
};

const SOURCE: &str = r#"{
    schema_version = 1;
    name = "diagnostic-flow";
    initial = "start";
    states = { start = { terminal = true; instructions = "synthetic flow"; }; };
}"#;
const PATH: &str = "flows/diagnostic-flow.dcdl";
const SELECTOR: &str = "workspace:diagnostic-flow";
const BAD_BUILTIN: &str = "builtin:fixture-broken";
const BUILTIN_MARKER: &str = "internal-builtin-test-marker";
const STORE_MARKER: &str = "internal-store-test-marker";
const EVENT_TIMEOUT: Duration = Duration::from_secs(10);

async fn read_wire(app: &Router, request: Request<Body>) -> (StatusCode, String) {
    let response = tokio::time::timeout(EVENT_TIMEOUT, app.clone().oneshot(request))
        .await
        .expect("Flow route exceeded fixture deadline")
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 128 * 1024).await.unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

struct FlowFixture {
    root: tempfile::TempDir,
    api: WorkspaceApi,
    app: Router,
    owner: String,
    outsider: String,
    identity: Arc<RuntimeIdentityMaterial>,
}

impl FlowFixture {
    async fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let mut api = test_api(root.path()).await;
        let owner = seed_test_owner_api_token(&api, "flow-owner");
        let outsider = seed_test_api_token(api.store.as_ref(), "flow-outsider");
        let identity = Arc::new(RuntimeIdentityMaterial::generate("flow-runtime").unwrap());
        configure_runtime_request_auth(&mut api, &identity, "flow-runtime");
        seed_worker_source_member(&api, "flow-runtime", "flow-worker");
        // Per-router substitute for only the embedded source bytes. The real
        // selector, compiler, auth, error projection, and consumer still run.
        api.flow_builtin_fixture = Some(flow::BuiltinFlowSource {
            slug: "fixture-broken",
            path: "builtin/flows/fixture-broken.dcdl",
            content: r#"{ schema_version = 1; name = "fixture-broken";
                initial = "internal-builtin-test-marker"; states = {}; }"#,
        });
        let app = build_router(api.clone());
        Self {
            root,
            api,
            app,
            owner,
            outsider,
            identity,
        }
    }

    fn base() -> String {
        format!("/api/w/{TEST_WORKSPACE_ID}/flows")
    }

    fn request(&self, method: Method, suffix: &str, token: &str, body: Body) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(format!("{}{suffix}", Self::base()))
            .header(axum::http::header::AUTHORIZATION, format!("Bearer {token}"))
            .header(CONTENT_TYPE, "application/json")
            .body(body)
            .unwrap()
    }

    fn put(&self, source: &str) -> Request<Body> {
        self.request(
            Method::PUT,
            "",
            &self.owner,
            Body::from(json!({"path": PATH, "content": source}).to_string()),
        )
    }

    async fn save(&self) -> server_api::FlowSourceRecord {
        let (status, body) = read_wire(&self.app, self.put(SOURCE)).await;
        assert_eq!(status, StatusCode::OK);
        serde_json::from_str(&body).unwrap()
    }

    async fn resolve(&self, token: &str, selector: &str) -> (StatusCode, String) {
        read_wire(
            &self.app,
            self.request(
                Method::POST,
                "/resolve",
                token,
                Body::from(json!({"selector": selector}).to_string()),
            ),
        )
        .await
    }

    fn change_snapshot(&self, saved: &server_api::FlowSourceRecord, corrupt: bool) {
        let conn = rusqlite::Connection::open(&self.api.config.database_path).unwrap();
        let (sql, markers) = if corrupt {
            (
                "UPDATE flow_source_contents SET definition_json=?4 WHERE workspace_id=?1 AND flow_id=?2 AND content_digest=?3",
                Some(json!(STORE_MARKER).to_string()),
            )
        } else {
            (
                "DELETE FROM flow_source_contents WHERE workspace_id=?1 AND flow_id=?2 AND content_digest=?3",
                None,
            )
        };
        let key = (&saved.workspace_id, &saved.flow_id, &saved.content_digest);
        let changed = match markers {
            Some(marker) => conn.execute(sql, (key.0, key.1, key.2, marker)),
            None => conn.execute(sql, key),
        };
        assert_eq!(changed.unwrap(), 1);
    }

    async fn submit(&self, label: &str, selector: &str, accepted: bool) -> SubmitObservation {
        let client = Arc::new(SignedFlowClient {
            app: self.app.clone(),
            identity: self.identity.clone(),
            runtime: tokio::runtime::Handle::current(),
            replies: std::sync::Mutex::new(Vec::new()),
        });
        let local = self.root.path().join(label);
        let store = session_store::CombinedStore::new(
            session_store::FsStore::new(local.join("sessions")).unwrap(),
            session_store::FsWorkerStore::new(local.join("workers")).unwrap(),
        );
        let manifest = worker::WorkerManifest::from_toml(
            "[worker]\nname=\"flow-diagnostics\"\n[model]\nscheme=\"anthropic\"\nmodel_id=\"unused\"\n[engine]\n[scope]\nallow=[]\n",
        ).unwrap();
        let engine =
            agen::Engine::<_, agen::state::Mutable, worker::SessionHistoryMetadata>::new_annotated(
                NoNetworkModel,
            );
        let mut worker = worker::Worker::new(
            manifest,
            engine,
            store,
            worker::WorkerWorkspaceContext::with_client(
                Some(worker::WorkspaceId::new(TEST_WORKSPACE_ID).unwrap()),
                client.clone(),
            ),
            worker::WorkerFilesystemAuthority::None,
            manifest::Scope::empty(),
        )
        .await
        .unwrap();
        worker.install_runtime_flow_transition_feature().unwrap();
        let (handle, shutdown) = WorkerController::spawn_runtime_managed(worker, &local)
            .await
            .unwrap();
        let mut events = handle.subscribe();
        // Existing Submit correlation, not an extra Flow diagnostic identity.
        let request_id = "submit-flow-fixture";
        let input = vec![
            Segment::Flow {
                selector: selector.into(),
            },
            Segment::text("fixture"),
        ];
        handle
            .send(WorkerMethod::Submit {
                submission_request_id: request_id.into(),
                input: input.clone(),
            })
            .await
            .unwrap();
        let event = tokio::time::timeout(EVENT_TIMEOUT, async {
            loop {
                match events.recv().await.unwrap() {
                    Event::Error { message, .. } if !accepted => break Some(message),
                    Event::Error { message, .. } => panic!("normal Flow Submit: {message}"),
                    Event::RunEnd { .. } => break None,
                    _ => {}
                }
            }
        })
        .await;
        let observed = handle.reconcile_submission(
            request_id,
            &input,
            &protocol::AuthenticatedInputSource::UntrustedWire,
        );
        let committed = handle.committed_entries().into_iter().any(|entry| {
            matches!(entry,
            LogEntry::AnnotatedUserInput { segments, .. } if segments == input)
        });
        handle
            .send(WorkerMethod::Shutdown {
                command: protocol::WorkerCommandEnvelope::new(1),
            })
            .await
            .unwrap();
        tokio::time::timeout(EVENT_TIMEOUT, shutdown)
            .await
            .unwrap()
            .unwrap();
        let receipt = observed.unwrap().expect("existing Submit receipt");
        let event = event.expect("Submit observation deadline");
        assert_eq!(committed, accepted);
        if accepted {
            assert_eq!(receipt.outcome, SubmissionOutcome::InputCommitted);
            assert!(event.is_none());
        } else {
            assert!(matches!(
                receipt.outcome,
                SubmissionOutcome::FailedBeforeCommit { .. }
            ));
            assert!(event.is_some());
        }
        let mut replies = client.replies.lock().unwrap();
        assert_eq!(replies.len(), 1, "exactly one resolution for this Submit");
        let (status, body) = replies.pop().unwrap();
        SubmitObservation {
            status,
            body,
            event,
        }
    }
}

struct SubmitObservation {
    status: StatusCode,
    body: String,
    event: Option<String>,
}

#[derive(Clone)]
struct NoNetworkModel;
#[async_trait::async_trait]
impl agen::llm_client::LlmClient for NoNetworkModel {
    fn clone_boxed(&self) -> Box<dyn agen::llm_client::LlmClient> {
        Box::new(self.clone())
    }
    async fn stream(
        &self,
        _: agen::llm_client::Request,
    ) -> std::result::Result<agen::llm_client::client::ResponseStream, agen::llm_client::ClientError>
    {
        Ok(Box::pin(futures::stream::empty()))
    }
}

struct SignedFlowClient {
    app: Router,
    identity: Arc<RuntimeIdentityMaterial>,
    runtime: tokio::runtime::Handle,
    replies: std::sync::Mutex<Vec<(StatusCode, String)>>,
}

impl std::fmt::Debug for SignedFlowClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SignedFlowClient")
    }
}

impl WorkspaceClient for SignedFlowClient {
    fn workspace_id(&self) -> Option<&str> {
        Some(TEST_WORKSPACE_ID)
    }
    fn kind(&self) -> &str {
        "fixture-signed-flow-router"
    }
    fn is_available(&self) -> bool {
        true
    }

    fn execute(
        &self,
        request: WorkspaceRequest,
    ) -> std::result::Result<WorkerWorkspaceResponse, WorkspaceClientError> {
        let endpoint = format!("{}/resolve", FlowFixture::base());
        if request.path != endpoint || !matches!(request.method, WorkspaceRequestMethod::Post) {
            return Err(WorkspaceClientError::InvalidPath(request.path));
        }
        let request = runtime_source_request(
            &self.identity,
            Some("flow-worker"),
            "POST",
            &endpoint,
            request.body.unwrap().into_bytes(),
        );
        let (status, body) = std::thread::scope(|scope| {
            scope
                .spawn(|| self.runtime.block_on(read_wire(&self.app, request)))
                .join()
                .unwrap()
        });
        self.replies.lock().unwrap().push((status, body.clone()));
        Ok(WorkerWorkspaceResponse {
            status: status.as_u16(),
            content_type: Some("application/json".into()),
            body,
        })
    }
}

#[tokio::test]
async fn rejected_compile_returns_structured_diagnostics_without_changing_selection() {
    let fixture = FlowFixture::new().await;
    let saved = fixture.save().await;
    let (status, body) = read_wire(&fixture.app, fixture.put("{ schema_version = 1; }")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let error: server_api::RepositoryApiError = serde_json::from_str(&body).unwrap();
    let (status, body) = fixture.resolve(&fixture.owner, SELECTOR).await;
    assert_eq!(status, StatusCode::OK);
    let chosen: server_api::ResolvedFlowSource = serde_json::from_str(&body).unwrap();
    assert_eq!(chosen.content_digest, saved.content_digest);
    assert_eq!(error.error, Reason::InvalidSource.code());
    assert!(
        error
            .diagnostics
            .iter()
            .any(|item| item.code == "schema_decode")
    );
}

#[tokio::test]
async fn put_storage_failure_is_distinct_from_compile_rejection() {
    let fixture = FlowFixture::new().await;
    let saved = fixture.save().await;
    rusqlite::Connection::open(&fixture.api.config.database_path)
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER reject_flow_update BEFORE UPDATE ON flow_sources BEGIN
          SELECT RAISE(ABORT, 'internal-store-test-marker'); END;",
        )
        .unwrap();
    let replacement = SOURCE.replace("synthetic flow", "updated synthetic flow");
    let (status, body) = read_wire(&fixture.app, fixture.put(&replacement)).await;
    assert_eq!(status.as_u16(), Reason::StorageFailed.status());
    let error: server_api::RepositoryApiError = serde_json::from_str(&body).unwrap();
    assert_eq!(error.error, Reason::StorageFailed.code());
    assert!(error.diagnostics.is_empty());
    assert!(!body.contains(STORE_MARKER));
    let (status, body) = fixture.resolve(&fixture.owner, SELECTOR).await;
    assert_eq!(status, StatusCode::OK);
    let observed: server_api::ResolvedFlowSource = serde_json::from_str(&body).unwrap();
    assert_eq!(observed.content_digest, saved.content_digest);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn submit_resolution_distinguishes_missing_selection_snapshot_builtin_and_store() {
    let fixture = FlowFixture::new().await;
    let absent = fixture.submit("absent", SELECTOR, false).await;
    let saved = fixture.save().await;
    let normal = fixture.submit("normal", SELECTOR, true).await;
    assert_eq!(normal.status, StatusCode::OK);
    let snapshot: server_api::ResolvedFlowSource = serde_json::from_str(&normal.body).unwrap();
    assert_eq!(snapshot.content_digest, saved.content_digest);
    let builtin = fixture.submit("builtin", BAD_BUILTIN, false).await;
    fixture.change_snapshot(&saved, true);
    let store = fixture.submit("store", SELECTOR, false).await;
    fixture.change_snapshot(&saved, false);
    let missing = fixture.submit("missing", SELECTOR, false).await;

    assert_eq!(absent.status, StatusCode::NOT_FOUND);
    for (observation, reason) in [
        (&absent, Reason::SelectorNotFound),
        (&missing, Reason::SelectedContentMissing),
        (&builtin, Reason::BuiltinEvaluationFailed),
        (&store, Reason::StorageFailed),
    ] {
        assert_eq!(observation.status.as_u16(), reason.status());
        let error: server_api::RepositoryApiError =
            serde_json::from_str(&observation.body).unwrap();
        assert_eq!(error.error, reason.code());
        assert!(error.diagnostics.is_empty());
        let event = observation.event.as_deref().unwrap();
        assert!(event.contains(reason.explanation()));
        assert!(event.contains("No input was committed."));
        for marker in [STORE_MARKER, BUILTIN_MARKER] {
            assert!(!observation.body.contains(marker));
            assert!(!observation.event.as_deref().unwrap().contains(marker));
        }
    }
}

#[tokio::test]
async fn lost_put_reply_is_followed_only_by_authorized_current_list_and_get() {
    let fixture = FlowFixture::new().await;
    let source = flow::compile_flow_source(SOURCE).unwrap();
    // Deliver the mutation once and lose the reply at the receiving boundary.
    // Its caller only knows a reply was lost; the checks below are current facts.
    drop(
        fixture
            .app
            .clone()
            .oneshot(fixture.put(SOURCE))
            .await
            .unwrap(),
    );
    let (status, body) = read_wire(
        &fixture.app,
        fixture.request(Method::GET, "", &fixture.owner, Body::empty()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let list: server_api::FlowSourceListResponse = serde_json::from_str(&body).unwrap();
    let [item] = list.0.as_slice() else {
        panic!("expected one current source")
    };
    assert_eq!(item.name, "diagnostic-flow");
    assert_eq!(item.content_digest, source.content_digest);
    let item_path = format!("/{}", item.flow_id);
    let (status, body) = read_wire(
        &fixture.app,
        fixture.request(Method::GET, &item_path, &fixture.owner, Body::empty()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        serde_json::from_str::<server_api::FlowSourceRecord>(&body).unwrap(),
        *item
    );

    let (denied_resolve, resolution) = fixture.resolve(&fixture.outsider, SELECTOR).await;
    for (status, body) in [
        read_wire(
            &fixture.app,
            fixture.request(Method::GET, "", &fixture.outsider, Body::empty()),
        )
        .await,
        read_wire(
            &fixture.app,
            fixture.request(Method::GET, &item_path, &fixture.outsider, Body::empty()),
        )
        .await,
        (denied_resolve, resolution),
    ] {
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(!body.contains(&item.flow_id));
        assert!(!body.contains(&source.content_digest));
        assert!(!body.contains("synthetic flow"));
    }
}
