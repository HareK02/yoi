//! T928 decision A: signed Subject management reaches the production Controller,
//! Runtime HTTP provider factory, Git materializer, SharedScope and resource leases.
//! Declared by the parent under server::tests. Only the expiry case expects a model turn, from automatic disconnect.
use super::*;
#[path = "tests/mr_source_tests.rs"]
mod mr_source;
use server_api::worker_workdirs::{
    CurrentConnectionObservation, ManagedWorkerWorkdirConnection as Connection,
    ManagedWorkerWorkdirDesired as Desired, ManagedWorkerWorkdirInspectRequest as Inspect,
    ManagedWorkerWorkdirInspection as Inspection, ManagedWorkerWorkdirMutationRequest as Mutation,
    ManagedWorkerWorkdirOperation as Operation,
    ManagedWorkerWorkdirOperationState as OperationState, ManagedWorkerWorkdirTarget as Target,
};
use std::time::Duration;
use workdir::WorkdirSessionCapabilities as Caps;
use worker_runtime::worker_backend::{ProfileRuntimeWorkerFactory, WorkerRuntimeExecutionBackend};
use worker_runtime::workspace_issuer::{
    InMemoryWorkspaceClaimReplayProtection, WorkspaceCapabilityVerifier,
    WorkspaceIssuerTrustRecord, WorkspaceIssuerTrustState,
};
use worker_runtime::workspace_request::RuntimeWorkspaceRequestClient;

const LIMIT: Duration = Duration::from_secs(20);
const RUNTIME: &str = "logical-provider-real-http";
const PROFILE: &str = "project:logical-provider";
const BODY_PROFILE: &str = "project:logical-provider-body";
const ALIAS: &str = "new-checkout";

#[derive(Clone, Default)]
struct ProviderModel {
    disconnect: Arc<Mutex<Option<tokio::sync::oneshot::Sender<usize>>>>,
}

#[async_trait::async_trait]
impl agen::llm_client::LlmClient for ProviderModel {
    fn clone_boxed(&self) -> Box<dyn agen::llm_client::LlmClient> {
        Box::new(self.clone())
    }

    async fn stream(
        &self,
        request: agen::llm_client::Request,
    ) -> std::result::Result<agen::llm_client::ResponseStream, agen::llm_client::ClientError> {
        use agen::llm_client::event::{Event, StopReason};
        let expected = self
            .disconnect
            .lock()
            .unwrap()
            .take()
            .expect("provider factory must not submit unsolicited model input");
        let notice = format!("Workdir share `{ALIAS}` has ended and was automatically detached");
        let count = request
            .items
            .iter()
            .filter_map(|item| item.as_text())
            .map(|text| text.matches(&notice).count())
            .sum();
        expected.send(count).expect("expiry test still waiting");
        Ok(Box::pin(futures::stream::iter([
            Ok(Event::text_block_start(0)),
            Ok(Event::text_delta(0, "Disconnect acknowledged")),
            Ok(Event::text_block_stop(0, Some(StopReason::EndTurn))),
        ])))
    }
}

struct ObservedFactory {
    inner: ProfileRuntimeWorkerFactory,
    config_observations: Arc<Mutex<Vec<String>>>,
}

#[async_trait::async_trait]
impl worker_runtime::worker_backend::RuntimeWorkerFactory for ObservedFactory {
    fn observe_workspace_prompt_projection(
        &self,
        projection: worker::WorkspacePromptProjection,
    ) -> std::result::Result<(), String> {
        self.inner.observe_workspace_prompt_projection(projection)
    }
    async fn fetch_workspace_config(
        &self,
        request: worker_runtime::execution::WorkspaceConfigFetchRequest,
    ) -> std::result::Result<worker_runtime::execution::WorkspaceConfigFetchResult, String> {
        use worker_runtime::execution::WorkspaceConfigFetchResult;
        let expected = request.expected.clone();
        let result = self.inner.fetch_workspace_config(request).await;
        let observation = match &result {
            Ok(WorkspaceConfigFetchResult::Modified(bundle)) => format!(
                "expected={expected:?} received_id={} received_digest={}",
                bundle.metadata.id, bundle.metadata.digest
            ),
            Ok(WorkspaceConfigFetchResult::NotModified) => "not_modified".into(),
            Err(error) => {
                let category = if let Some(status) =
                    error.strip_prefix("latest Workspace Config fetch failed with HTTP ")
                {
                    if status.len() <= 64
                        && status
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b' ')
                    {
                        status
                    } else {
                        "http"
                    }
                } else if error.contains("decode") {
                    "decode"
                } else if error.contains("ETag") {
                    "etag"
                } else {
                    "transport"
                };
                let terms = [
                    "timed out",
                    "timeout",
                    "connection refused",
                    "Connection refused",
                    "connection closed",
                    "connection reset",
                    "channel closed",
                    "shutting down",
                    "dispatch task is gone",
                    "sign",
                    "invalid Workspace request",
                    "error sending request",
                    "failed to fetch latest Workspace Config",
                    "certificate",
                    "builder error",
                ]
                .into_iter()
                .filter(|term| error.contains(term))
                .collect::<Vec<_>>();
                format!("fetch_failed:{category}:{terms:?}")
            }
        };
        self.config_observations.lock().unwrap().push(observation);
        result
    }
    async fn spawn_controller(
        &self,
        request: worker_runtime::execution::WorkerExecutionSpawnRequest,
    ) -> std::result::Result<
        worker_runtime::worker_backend::RuntimeWorkerController,
        worker_runtime::worker_backend::RuntimeRestoreFailure,
    > {
        self.config_observations
            .lock()
            .unwrap()
            .push("controller_entered".into());
        self.inner.spawn_controller(request).await
    }
    async fn cleanup_failed_spawn(
        &self,
        worker: &worker_runtime::identity::WorkerRef,
    ) -> std::result::Result<(), worker_runtime::worker_backend::RuntimeRestoreCleanupFailure> {
        self.inner.cleanup_failed_spawn(worker).await
    }
    async fn prepare_restore(
        &self,
        request: worker_runtime::execution::WorkerExecutionRestoreRequest,
    ) -> std::result::Result<
        Box<dyn worker_runtime::worker_backend::RuntimeRestoreCandidate>,
        worker_runtime::worker_backend::RuntimeRestoreFailure,
    > {
        self.inner.prepare_restore(request).await
    }
}

#[derive(Default)]
struct Servers(Vec<tokio::task::JoinHandle<()>>);

impl Drop for Servers {
    fn drop(&mut self) {
        for task in &self.0 {
            task.abort();
        }
    }
}

// Per-fixture, disabled by default. Faults run only on successful observation
// responses AFTER the real Runtime router has authenticated and handled them.
// This never replaces the Runtime, source resolver, or request authentication.
type RuntimeObservationFault = Box<dyn FnMut(&str, &mut Value) + Send>;
type RuntimeObservationFaultState = Arc<Mutex<Option<RuntimeObservationFault>>>;

async fn fault_runtime_observation(
    request: Request<Body>,
    next: axum::middleware::Next,
    faults: RuntimeObservationFaultState,
) -> axum::response::Response {
    let path = request.uri().path().to_owned();
    let detail = |prefix: &str| {
        path.strip_prefix(prefix)
            .is_some_and(|id| !id.is_empty() && !id.contains('/'))
    };
    let observation = (request.method() == axum::http::Method::GET
        && (detail("/v1/workers/") || detail("/v1/working-directories/")))
        || (request.method() == axum::http::Method::POST
            && (path == runtime_api::RUNTIME_ROUTE_REPOSITORY_REFS_OBSERVE
                || (path.starts_with("/v1/workers/")
                    && path.ends_with("/workdir-attachments/observe"))));
    let response = next.run(request).await;
    if !observation || !response.status().is_success() || faults.lock().unwrap().is_none() {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let bytes = to_bytes(body, 2 * 1024 * 1024).await.unwrap();
    let mut value: Value = serde_json::from_slice(&bytes).unwrap();
    if let Some(fault) = faults.lock().unwrap().as_mut() {
        fault(&path, &mut value);
    }
    parts.headers.remove(axum::http::header::CONTENT_LENGTH);
    axum::response::Response::from_parts(parts, Body::from(serde_json::to_vec(&value).unwrap()))
}

struct Fixture {
    model: ProviderModel,
    _servers: Servers,
    observation_fault: RuntimeObservationFaultState,
    source_callbacks: Arc<Mutex<Vec<(bool, StatusCode)>>>,
    _runtime_server: super::subject_authorization_tests::ConnectedRuntimeServer,
    api: WorkspaceApi,
    identity: RuntimeIdentityMaterial,
    source: RuntimeWorkerRef,
    child: RuntimeWorkerRef,
    subject: String,
    owner_token: String,
    _dir: tempfile::TempDir,
}

impl Fixture {
    async fn new() -> Self {
        Self::with_body_profile("builtin:async-chat").await
    }

    async fn with_body_profile(body_profile: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        // The ordinary shared fixture creates only the source Git repository.
        // All target Workdirs below are created by the public Backend handler.
        init_clean_git_workspace(dir.path());
        let backend_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend_url = format!("http://{}", backend_listener.local_addr().unwrap());
        let mut config = test_server_config(dir.path());
        config.backend_base_url = Some(backend_url.clone());
        // new_api_fixture owns canonical Workspace/config initialization. Only
        // this unused embedded executor is deterministic, never the managed target.
        let api = WorkspaceApi::new_api_fixture(
            config,
            Arc::new(DeterministicExecutionBackend::default()),
        )
        .await
        .unwrap();
        set_profile(&api, "\"workspace_write\"");
        let owner_token =
            seed_test_workspace_owner_token(api.store.as_ref(), "logical-provider-owner").await;
        let identity = RuntimeIdentityMaterial::generate(RUNTIME).unwrap();
        let workspace_identity = api
            .signing_identities
            .provision_existing(TEST_WORKSPACE_ID, &test_owner_actor().account_id)
            .unwrap();
        let verifier = WorkspaceCapabilityVerifier::new(
            vec![WorkspaceIssuerTrustRecord {
                workspace_id: TEST_WORKSPACE_ID.into(),
                backend_url: backend_url.clone(),
                key_id: workspace_identity.key_id.clone(),
                algorithm: workspace_identity.algorithm.clone(),
                public_key: workspace_identity.public_key.clone().unwrap(),
                public_key_fingerprint: workspace_identity.public_key_fingerprint.clone().unwrap(),
                trust_id: "trust-logical-provider".into(),
                state: WorkspaceIssuerTrustState::Active,
                registered_at_unix: 1,
                updated_at_unix: 1,
            }],
            Arc::new(InMemoryWorkspaceClaimReplayProtection::default()),
        )
        .unwrap();
        let runtime_root = dir
            .path()
            .join(".test-embedded-runtime-store/provider-runtime");
        let model = ProviderModel::default();
        let client = model.clone();
        let factory = ProfileRuntimeWorkerFactory::new(dir.path())
            .with_runtime_id(RUNTIME)
            .with_runtime_store_dir(&runtime_root)
            .with_remote_worker_mutation_identity(identity.clone())
            .with_spawn_model_client_factory(move || Box::new(client.clone()))
            .with_workspace_request_client(
                RuntimeWorkspaceRequestClient::new(TEST_WORKSPACE_ID, &backend_url, RUNTIME)
                    .with_runtime_request_source(&identity, &backend_url),
            );
        let config_observations = Arc::new(Mutex::new(Vec::new()));
        let execution = Arc::new(
            WorkerRuntimeExecutionBackend::new(ObservedFactory {
                inner: factory,
                config_observations: config_observations.clone(),
            })
            .unwrap()
            .with_working_directory_materializer(
                worker_runtime::working_directory::RuntimeGitMaterializer::new(
                    dir.path()
                        .join(".test-embedded-runtime-store/provider-workdirs"),
                ),
            ),
        );
        let runtime = worker_runtime::Runtime::with_fs_store_and_execution_backend(
            worker_runtime::fs_store::FsRuntimeStoreOptions {
                root: runtime_root,
                runtime_id: RUNTIME.into(),
                display_name: None,
            },
            execution,
        )
        .unwrap();
        runtime.bind_runtime_identity(RUNTIME).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        api.store
            .upsert_workspace_runtime_binding_record(
                WorkspaceRuntimeBinding {
                    workspace_id: TEST_WORKSPACE_ID.into(),
                    runtime_id: RUNTIME.into(),
                    display_name: "Production logical provider Runtime".into(),
                    base_url: endpoint.clone(),
                    public_key: identity.public_key.clone(),
                    public_key_fingerprint: String::new(),
                    binding_id: "binding-logical-provider".into(),
                    authentication_mode: StoredRuntimeAuthenticationMode::WorkspaceIdentity,
                    created_at: TEST_CREATED_AT.into(),
                    updated_at: TEST_CREATED_AT.into(),
                    revoked_at: None,
                },
                false,
            )
            .await
            .unwrap();
        let binding = api
            .store
            .get_workspace_runtime_binding(TEST_WORKSPACE_ID, RUNTIME)
            .await
            .unwrap()
            .unwrap();
        let observation_fault: RuntimeObservationFaultState = Arc::new(Mutex::new(None));
        let response_fault = observation_fault.clone();
        let runtime_router = worker_runtime::http_server::runtime_http_router_with_workspace_auth(
            runtime,
            None,
            worker_runtime::http_server::WorkspaceRuntimeHttpAuth {
                verifier,
                runtime_id: RUNTIME.into(),
            },
        )
        .layer(axum::middleware::from_fn(move |request, next| {
            fault_runtime_observation(request, next, response_fault.clone())
        }));
        let runtime_server = super::subject_authorization_tests::ConnectedRuntimeServer::start(
            listener,
            runtime_router,
        );
        let mut servers = Servers::default();
        api.runtime.register_or_replace(
            RemoteWorkerRuntime::new(
                RemoteRuntimeConfig {
                    runtime_id: RUNTIME.into(),
                    workspace_id: Some(TEST_WORKSPACE_ID.into()),
                    display_name: binding.display_name.clone(),
                    base_url: endpoint,
                    bearer_token: None,
                    workspace_authorization: Some(
                        crate::hosts::WorkspaceRuntimeAuthorization::new(
                            api.store.clone(),
                            api.signing_identities.clone(),
                            backend_url.clone(),
                            binding,
                        ),
                    ),
                    strict_public_egress: false,
                    cached_worker_creation_available: true,
                    cached_os: "linux".into(),
                    cached_arch: "x86_64".into(),
                    cached_status: "active".into(),
                    timeout: Duration::from_secs(10),
                },
                TEST_WORKSPACE_ID.to_string(),
                backend_url,
            )
            .unwrap(),
        );
        // A real listening Backend is essential: production Runtime clients fetch
        // bootstrap permissions, current Config and managed-source proofs here.
        let config_http = config_observations.clone();
        let source_callbacks = Arc::new(Mutex::new(Vec::new()));
        let callback_http = source_callbacks.clone();
        let router = build_router(api.clone()).layer(axum::middleware::from_fn(
            move |request: Request<Body>, next: axum::middleware::Next| {
                let observations = config_http.clone();
                let callbacks = callback_http.clone();
                async move {
                    let config = request.uri().path().ends_with("/runtime-config");
                    let managed_source = request.uri().path().ends_with("/managed-source");
                    let start = std::time::Instant::now();
                    if config {
                        observations
                            .lock()
                            .unwrap()
                            .push("config_http_entered".into());
                    }
                    let (request, prepare_source) = if managed_source {
                        let (parts, body) = request.into_parts();
                        let bytes = to_bytes(body, 64 * 1024).await.unwrap();
                        let input: server_api::worker_workdirs::ManagedWorkerWorkdirSourceRequest =
                            serde_json::from_slice(&bytes).unwrap();
                        (
                            Request::from_parts(parts, Body::from(bytes)),
                            Some(input.prepare_source),
                        )
                    } else {
                        (request, None)
                    };
                    let response = next.run(request).await;
                    if let Some(prepare_source) = prepare_source {
                        callbacks
                            .lock()
                            .unwrap()
                            .push((prepare_source, response.status()));
                    }
                    if config {
                        observations.lock().unwrap().push(format!(
                            "config_http_completed:{}:{}ms",
                            response.status(),
                            start.elapsed().as_millis()
                        ));
                    }
                    response
                }
            },
        ));
        servers.0.push(tokio::spawn(async move {
            axum::serve(backend_listener, router).await.unwrap();
        }));
        let subject = open_subjektiv_store(&api)
            .unwrap()
            .create_subject(crate::subjektiv::SubjectRole::new("provider-manager").unwrap())
            .unwrap()
            .id;
        let child_assignment = test_operation_assignment(
            &api,
            &[
                "session.record",
                "filesystem.read",
                "filesystem.write",
                "merge_request.open",
                "merge_request.read",
            ],
        );
        set_test_subject_policy_as_owner(
            &api,
            &subject,
            manager_assignment(&api),
            child_assignment.clone(),
        );
        // Production Subject Feature initialization installs the canonical body;
        // neither a forged source/control row nor ConnectionRuntime is involved.
        let context = server_request_context(
            Some(test_owner_actor()),
            None,
            None,
            None,
            &HeaderMap::new(),
        );
        let Json(body) = create_workspace_worker_authenticated(
            api.clone(),
            HeaderMap::new(),
            CreateWorkspaceWorkerRequest {
                runtime_id: RUNTIME.into(),
                display_name: "Provider manager body".into(),
                singleton_key: None,
                profile: Some(body_profile.into()),
                initial_submit: vec![],
                workdir_attachments: vec![],
                feature_connections:
                    crate::server::subjektiv_worker_initialization::subject_connection(
                        subject.clone(),
                    )
                    .unwrap(),
                control_operation_id: Some("provider-manager-body".into()),
                authorization: server_api::launch_policy::WorkerCreationAuthorization::Assignment {
                    assignment: None,
                },
            },
            None,
            Some(&context),
        )
        .await
        .unwrap_or_else(|error| {
            if let Error::WorkerCreateFailed { failure, source } = &error.error {
                panic!(
                    "production manager startup: {}; boundary source: {source:?}; diagnostics: {:?}; config refresh: {:?}",
                    serde_json::to_string(failure.startup()).unwrap(), error.diagnostics, config_observations.lock().unwrap()
                );
            }
            panic!("production manager create: {error:?}")
        });
        let source = RuntimeWorkerRef::new(body.runtime_id, body.worker_id);
        let (status, body) = public_request(&api, signed_request(
            &api, &identity, &source, "/worker-control/workers",
            json!({"runtime_id":RUNTIME,"display_name":"Real managed provider child","profile":PROFILE,
                "initial_submit":[],"workdir_attachments":[],"feature_connections":[],
                "control_operation_id":"provider-child-spawn",
                "authorization":{"kind":"assignment","assignment":child_assignment}}),
        )).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "signed Subject child creation: {body}; config refresh: {:?}",
            config_observations.lock().unwrap()
        );
        let child = RuntimeWorkerRef::new(
            body["runtime_id"].as_str().unwrap(),
            body["worker_id"].as_str().unwrap(),
        );
        assert!(
            api.store
                .get_active_worker_control_grant(TEST_WORKSPACE_ID, &source, &child)
                .unwrap()
                .unwrap()
                .permissions
                .iter()
                .any(|key| key == "workdir_connections")
        );
        assert!(
            api.store
                .list_worker_workdir_links(TEST_WORKSPACE_ID, &child)
                .unwrap()
                .is_empty()
        );
        Self {
            model,
            _servers: servers,
            observation_fault,
            source_callbacks,
            _runtime_server: runtime_server,
            api,
            identity,
            source,
            child,
            subject,
            owner_token,
            _dir: dir,
        }
    }

    async fn body_open(&self, connection: &str) -> (StatusCode, Value) {
        public_request(
            &self.api,
            signed_request(
                &self.api,
                &self.identity,
                &self.source,
                "/workers/self/workdir-session/open",
                json!({"target_workdir":ALIAS,"expected_connection_id":connection}),
            ),
        )
        .await
    }

    async fn body_read(&self, connection: &str) -> (StatusCode, Value) {
        self.body_operation(
            connection,
            WorkdirSessionOperation::Read(workdir::ReadRequest {
                path: workdir::WorkdirPath::new("README.md").unwrap(),
                offset: 0,
                limit: 10,
                max_bytes: 1024,
            }),
        )
        .await
    }

    async fn body_operation(
        &self,
        connection: &str,
        operation: WorkdirSessionOperation,
    ) -> (StatusCode, Value) {
        public_request(
            &self.api,
            signed_request(
                &self.api,
                &self.identity,
                &self.source,
                "/workers/self/workdir-session/operations",
                serde_json::to_value(server_api::CurrentWorkerWorkdirOperationRequest {
                    operation_ref: None,
                    target_workdir: ALIAS.into(),
                    expected_connection_id: connection.into(),
                    operation,
                })
                .unwrap(),
            ),
        )
        .await
    }

    async fn body_lifecycle(&self, action: &str, body: Value) -> (StatusCode, Value) {
        public_request(
            &self.api,
            Request::builder()
                .method("POST")
                .uri(format!(
                    "/api/w/{TEST_WORKSPACE_ID}/runtimes/{}/workers/{}/{action}",
                    self.source.runtime_id, self.source.worker_id
                ))
                .header("authorization", format!("Bearer {}", self.owner_token))
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        )
        .await
    }

    async fn inspect(&self) -> Inspection {
        let (status, body) = self
            .manage(
                "inspect",
                serde_json::to_value(Inspect {
                    target: self.target(),
                    alias: ALIAS.into(),
                })
                .unwrap(),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        serde_json::from_value(body).unwrap()
    }

    fn target(&self) -> Target {
        Target {
            runtime_id: self.child.runtime_id.clone(),
            worker_id: self.child.worker_id.clone(),
        }
    }

    async fn manage(&self, action: &str, body: Value) -> (StatusCode, Value) {
        public_request(
            &self.api,
            signed_request(
                &self.api,
                &self.identity,
                &self.source,
                &format!("/worker-control/workdir-connections/{action}"),
                body,
            ),
        )
        .await
    }

    async fn change(&self, operation: &str, workdir: Option<&str>) -> Option<Connection> {
        let mutation = Mutation {
            operation_id: operation.into(),
            target: self.target(),
            alias: ALIAS.into(),
            expected_connection: self.inspect().await.connection,
            desired: workdir.map(|id| Desired {
                working_directory_id: id.into(),
                capabilities: Caps::READ_WRITE,
            }),
        };
        let before_callbacks = self.source_callbacks.lock().unwrap().len();
        let (status, body) = self
            .manage("change", serde_json::to_value(&mutation).unwrap())
            .await;
        assert_eq!(status, StatusCode::OK, "{operation}: {body}");
        let result: Operation = serde_json::from_value(body).unwrap();
        let OperationState::Applied { connection } = &result.state else {
            panic!("real Runtime must finish {operation}: {result:?}")
        };
        assert!(result.failure.is_none(), "{operation}: {result:?}");
        assert_eq!(
            result.current_connection,
            Some(CurrentConnectionObservation::Confirmed {
                connection: connection.clone(),
            })
        );
        {
            let callbacks = self.source_callbacks.lock().unwrap();
            let new_callbacks = &callbacks[before_callbacks..];
            assert!(
                !new_callbacks.is_empty()
                    && new_callbacks.iter().all(|(prepare, status)| {
                        *status == StatusCode::OK && *prepare == workdir.is_some()
                    }),
                "{operation} must use the production admission callback, opening a source only for attach: {new_callbacks:?}"
            );
        }
        assert_eq!(&self.inspect().await.connection, connection);
        connection.clone()
    }

    async fn dispatch(
        &self,
        connection: &Connection,
        operation: WorkdirSessionOperation,
    ) -> (StatusCode, Value) {
        public_request(
            &self.api,
            signed_request(
                &self.api,
                &self.identity,
                &self.child,
                "/workers/self/workdir-session/operations",
                serde_json::to_value(server_api::CurrentWorkerWorkdirOperationRequest {
                    operation_ref: None,
                    target_workdir: ALIAS.into(),
                    expected_connection_id: connection.connection_id.clone(),
                    operation,
                })
                .unwrap(),
            ),
        )
        .await
    }

    async fn write(&self, connection: &Connection, content: &[u8]) -> (StatusCode, Value) {
        self.dispatch(
            connection,
            WorkdirSessionOperation::Write(workdir::WriteRequest {
                path: workdir::WorkdirPath::new("probe.txt").unwrap(),
                content: content.to_vec(),
                expected_hash: None,
            }),
        )
        .await
    }

    async fn read(&self, connection: &Connection) -> (StatusCode, Value) {
        self.dispatch(
            connection,
            WorkdirSessionOperation::Read(workdir::ReadRequest {
                path: workdir::WorkdirPath::new("probe.txt").unwrap(),
                offset: 0,
                limit: 10,
                max_bytes: 1024,
            }),
        )
        .await
    }
}

fn manager_assignment(api: &WorkspaceApi) -> feature_permissions::PermissionAssignment {
    test_operation_assignment(
        api,
        &[
            "session.record",
            "memory.resident.read",
            "memory.resident.supply",
            "journal.startup.read",
            "journal.startup.supply",
            "worker.create",
            "worker.list",
            "worker.observe",
            "worker.workdir_connections",
            "workdir.attach",
            "filesystem.read",
            "filesystem.write",
        ],
    )
}

// Change registered source Config, not the DTO/policy passed to Runtime. Both
// launch and current Profile archives are compiled by production Backend code.
fn set_profile(api: &WorkspaceApi, scope: &str) {
    let state = api
        .config_store
        .load_workspace_config(TEST_WORKSPACE_ID)
        .unwrap()
        .unwrap();
    let main = state
        .snapshot
        .get(&config_source::VirtualPath::parse("main.dcdl").unwrap())
        .unwrap();
    let profile = if scope == "empty" {
        r#"{ model = { ref = "codex-oauth/gpt-6.1-sol"; }; engine = { instruction = "role.coder"; }; }"#.to_owned()
    } else {
        format!(r#"(import "$builtin/profiles/coder.dcdl") // {{ scope = {scope}; }}"#)
    };
    let body_profile = if scope == "empty" {
        profile.clone()
    } else {
        format!(r#"(import "$builtin/profiles/async-chat.dcdl") // {{ scope = {scope}; }}"#)
    };
    let content = format!(
        r#"{{ profile = {{ default_profile = "builtin:companion"; entries = [{{
        selector = "{PROFILE}"; label = "Logical provider"; description = "Production connected test";
        profile = {profile};
    }}, {{
        selector = "{BODY_PROFILE}"; label = "Feature-owned provider"; description = "Subject body provider test";
        profile = {body_profile};
    }}]; }}; }}"#
    );
    commit_workspace_config_tree(
        api,
        TEST_WORKSPACE_ID,
        &ConfigCommitRequest {
            base_digest: state.snapshot.digest.clone(),
            entrypoints: state.contract.entrypoints.clone(),
            changes: vec![config_source::ConfigTreeChange::Update {
                path: main.path.clone(),
                expected_digest: main.content_digest.clone(),
                content,
            }],
        },
    )
    .unwrap();
}

fn signed_request(
    api: &WorkspaceApi,
    identity: &RuntimeIdentityMaterial,
    worker: &RuntimeWorkerRef,
    suffix: &str,
    body: Value,
) -> Request<Body> {
    use worker_runtime::auth::{
        RUNTIME_REQUEST_SOURCE_PROOF_HEADER, RuntimeRequestSourceSigner,
        WORKSPACE_REQUEST_PERMISSION,
    };
    let path = format!("/api/w/{TEST_WORKSPACE_ID}{suffix}");
    let bytes = serde_json::to_vec(&body).unwrap();
    let proof = RuntimeRequestSourceSigner::from_identity(identity)
        .issue(
            api.config.backend_base_url.as_deref().unwrap(),
            TEST_WORKSPACE_ID,
            Some(&worker.worker_id),
            WORKSPACE_REQUEST_PERMISSION,
            "POST",
            &path,
            &bytes,
            Utc::now().timestamp(),
            60,
        )
        .unwrap();
    Request::builder()
        .method("POST")
        .uri(path)
        .header(CONTENT_TYPE, "application/json")
        .header("x-yoi-runtime-id", worker.runtime_id.as_str())
        .header("x-yoi-worker-id", worker.worker_id.as_str())
        .header(RUNTIME_REQUEST_SOURCE_PROOF_HEADER, proof)
        .body(Body::from(bytes))
        .unwrap()
}

async fn public_request(api: &WorkspaceApi, request: Request<Body>) -> (StatusCode, Value) {
    tokio::time::timeout(LIMIT, async {
        let response = build_router(api.clone()).oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 2 * 1024 * 1024)
            .await
            .unwrap();
        let body = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| json!({"text":String::from_utf8_lossy(&bytes)}));
        (status, body)
    })
    .await
    .expect("finite public Backend request")
}

fn read_bytes(body: &Value) -> Vec<u8> {
    let response: workdir::http::WorkdirSessionOperationResponse =
        serde_json::from_value(body.clone()).unwrap();
    assert!(
        response.audit_failures.is_empty(),
        "healthy fixture audit store"
    );
    let WorkdirSessionOperationResult::Read(read) = response.result else {
        panic!("expected a typed provider read result: {body}")
    };
    read.bytes
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn signed_subject_new_alias_replacement_detach_all_and_reattach_use_real_profile_provider() {
    tokio::time::timeout(Duration::from_secs(120), async {
        let f = Fixture::new().await;
        let mut workdirs = Vec::new();
        for operation in ["provider-first-workdir", "provider-second-workdir"] {
            let input = BrowserWorkingDirectoryCreateRequest {
                runtime_id: Some(RUNTIME.into()),
                display_name: None,
                repository_key: "test-repository".into(),
                selector: Some("HEAD".into()),
                operation_id: Some(operation.into()),
            };
            let (status, body) = public_request(
                &f.api,
                Request::builder()
                    .method("POST")
                    .uri(format!("/api/w/{TEST_WORKSPACE_ID}/working-directories"))
                    .header("authorization", format!("Bearer {}", f.owner_token))
                    .header(CONTENT_TYPE, "application/json")
                    .body(Body::from(serde_json::to_vec(&input).unwrap()))
                    .unwrap(),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::CREATED,
                "public Git Workdir creation: {body}"
            );
            let created: BrowserWorkingDirectoryCreateResponse =
                serde_json::from_value(body).unwrap();
            assert_eq!(created.runtime_id, RUNTIME);
            workdirs.push(created.item.working_directory_id);
        }
        assert_ne!(workdirs[0], workdirs[1]);
        assert!(
            f.inspect().await.connection.is_none(),
            "alias did not exist at launch"
        );
        let first = f
            .change("attach-new-alias", Some(&workdirs[0]))
            .await
            .unwrap();
        let (status, environment) = public_request(
            &f.api,
            signed_request(
                &f.api,
                &f.identity,
                &f.child,
                "/workers/self/workdir-session/open",
                json!({"target_workdir": ALIAS, "expected_connection_id": first.connection_id}),
            ),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "actual provider metadata: {environment}"
        );
        let environment: workdir::WorkdirSessionEnvironment =
            serde_json::from_value(environment).unwrap();
        assert!(
            environment
                .scope
                .as_ref()
                .is_some_and(|scope| !scope.is_empty()),
            "the production factory exports its real scoped environment"
        );
        let (status, body) = f.write(&first, b"first checkout\n").await;
        assert_eq!(status, StatusCode::OK, "real provider write: {body}");
        let (status, first_read) = f.read(&first).await;
        assert_eq!(status, StatusCode::OK, "real provider read: {first_read}");
        assert_eq!(read_bytes(&first_read), b"first checkout\n");

        let second = f
            .change("replace-with-different-workdir", Some(&workdirs[1]))
            .await
            .unwrap();
        assert_ne!(second.connection_id, first.connection_id);
        assert_eq!(second.working_directory_id, workdirs[1]);
        assert_eq!(f.write(&first, b"stale\n").await.0, StatusCode::CONFLICT);
        let (status, body) = f.write(&second, b"second checkout\n").await;
        assert_eq!(status, StatusCode::OK, "replacement provider write: {body}");
        let (status, second_read) = f.read(&second).await;
        assert_eq!(status, StatusCode::OK, "{second_read}");
        assert_eq!(read_bytes(&second_read), b"second checkout\n");
        assert_ne!(
            first_read, second_read,
            "distinct physical Workdir contents"
        );

        assert!(f.change("detach-all", None).await.is_none());
        assert!(
            f.api
                .store
                .list_worker_workdir_links(TEST_WORKSPACE_ID, &f.child)
                .unwrap()
                .iter()
                .all(|link| link.unlinked_at.is_some())
        );
        assert_eq!(f.read(&second).await.0, StatusCode::CONFLICT);
        let reattached = f
            .change("reattach-after-empty-plan", Some(&workdirs[0]))
            .await
            .unwrap();
        assert_ne!(reattached.connection_id, first.connection_id);
        assert_eq!(reattached.working_directory_id, workdirs[0]);
        let (status, body) = f.read(&reattached).await;
        assert_eq!(status, StatusCode::OK, "reattached provider read: {body}");
        assert_eq!(
            body, first_read,
            "reattach preserves the first checkout, not the second source"
        );
        assert_eq!(f.read(&first).await.0, StatusCode::CONFLICT);

        // A previously successful normal-open session must not bypass current
        // Profile policy on its next dispatch, nor borrow the physical root grant.
        set_profile(
            &f.api,
            r#"{ intent = "workspace_write"; deny_write = ["probe.txt"]; }"#,
        );
        let (status, body) = f
            .write(&reattached, b"forbidden by current Profile\n")
            .await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "current Profile deny: {body}"
        );
        let (status, body) = f.read(&reattached).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "write deny must preserve reads: {body}"
        );
        assert_eq!(body, first_read, "denied write had no effect");
        set_profile(&f.api, "empty");
        let (status, body) = f.read(&reattached).await;
        if status == StatusCode::BAD_REQUEST {
            // An empty Profile compiles to EMPTY provider capabilities; this is
            // the typed unsupported-operation response, not a malformed request.
            let details: workdir::failure::WorkdirFailureDetails =
                serde_json::from_value(body["yoi_failure"]["details"].clone()).unwrap();
            assert_eq!(
                details.classification,
                workdir::http::WorkdirTransportErrorCode::Unsupported
            );
        } else {
            assert_eq!(
                status,
                StatusCode::FORBIDDEN,
                "empty current Profile scope is not unrestricted: {body}"
            );
        }
        set_profile(&f.api, "\"workspace_write\"");
        let (status, body) = f.read(&reattached).await;
        assert_eq!(status, StatusCode::OK, "restored current scope: {body}");
        assert_eq!(body, first_read);

        let mut revoked =
            test_operation_assignment(&f.api, &["filesystem.read", "filesystem.write"]);
        revoked.revoked = true;
        set_test_subject_policy_as_owner(&f.api, &f.subject, manager_assignment(&f.api), revoked);
        let (status, body) = f.read(&reattached).await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "revoked current child ceiling cannot reuse a source: {body}"
        );
    })
    .await
    .expect("finite full production connected regression");
}

// A genuine Feature-owned body has no core grant. Exercise the ordinary self
// attachment/open/read path against the same real provider factory as management.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn feature_owned_body_self_attachment_opens_and_reads_without_core_grant() {
    tokio::time::timeout(Duration::from_secs(120), async {
        let f = Fixture::with_body_profile(BODY_PROFILE).await;
        assert!(
            f.api
                .config_store
                .bound_core_worker_profile(TEST_WORKSPACE_ID, &f.source)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            subject_authorization::current_body_subject(&f.api, &f.source)
                .unwrap()
                .as_deref(),
            Some(f.subject.as_str())
        );
        let (status, body) = public_request(
            &f.api,
            Request::builder()
                .method("POST")
                .uri(format!("/api/w/{TEST_WORKSPACE_ID}/working-directories"))
                .header("authorization", format!("Bearer {}", f.owner_token))
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&BrowserWorkingDirectoryCreateRequest {
                        runtime_id: Some(RUNTIME.into()),
                        display_name: None,
                        repository_key: "test-repository".into(),
                        selector: Some("HEAD".into()),
                        operation_id: Some("feature-body-workdir".into()),
                    })
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "real Git source: {body}");
        let created: BrowserWorkingDirectoryCreateResponse = serde_json::from_value(body).unwrap();
        let (status, body) = public_request(
            &f.api,
            signed_request(
                &f.api,
                &f.identity,
                &f.source,
                "/workers/self/workdir-attachments",
                json!({"alias":ALIAS,"working_directory_id":created.item.working_directory_id}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "Feature-owned self attach: {body}");
        let attached: server_api::CurrentWorkerWorkdirAttachmentResponse =
            serde_json::from_value(body).unwrap();
        assert!(attached.attached);
        let connection = &attached.connection_id;
        let (status, body) = f.body_open(connection).await;
        assert_eq!(status, StatusCode::OK, "Feature-owned environment open: {body}");
        let (status, body) = f.body_read(connection).await;
        assert_eq!(status, StatusCode::OK, "Feature-owned signed read: {body}");
        assert_eq!(read_bytes(&body), b"clean\n");

        let token = f.api.runtime.worker(&f.source).unwrap().restore_observation_token.unwrap();
        let (status, stopped) = f.body_lifecycle("stop", json!({"stop_intent":{
            "request_id":"feature-body-stop", "expected_observation_token":token
        }})).await;
        assert_eq!(status, StatusCode::OK, "actual Controller stop: {stopped}");
        assert_eq!(stopped["state"], "accepted", "{stopped}");
        assert_eq!(f.api.runtime.worker(&f.source).unwrap().state, "stopped");
        let token = f.api.runtime.worker(&f.source).unwrap().restore_observation_token.unwrap();
        let (status, restored) = f.body_lifecycle("restore",json!({
            "request_id":"feature-body-restore", "expected_observation_token":token
        })).await;
        assert_eq!(status, StatusCode::OK, "real Feature-owned restore: {restored}");
        assert_eq!(restored["result"]["state"], "accepted", "{restored}");
        assert_eq!(f.api.runtime.worker(&f.source).unwrap().state,"idle");
        let (status, body) = f.body_read(connection).await;
        assert_eq!(status, StatusCode::OK, "same binding after restore: {body}");
        assert_eq!(read_bytes(&body), b"clean\n");
        assert!(f.api.config_store.core_worker_execution_grant(TEST_WORKSPACE_ID, RUNTIME, &f.source.worker_id).unwrap().is_none());

        set_profile(&f.api, r#"{ intent = "workspace_write"; deny_write = ["README.md"]; }"#);
        let (status, denied) = f.body_operation(connection, WorkdirSessionOperation::Write(workdir::WriteRequest {
            path: workdir::WorkdirPath::new("README.md").unwrap(), content: b"forbidden\n".to_vec(), expected_hash: None,
        })).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "current Profile deny: {denied}");
        let (status, body) = f.body_read(connection).await;
        assert_eq!(status, StatusCode::OK, "write deny preserves reads: {body}");
        assert_eq!(read_bytes(&body), b"clean\n", "denied write had no effect");
        set_profile(&f.api, "empty");
        let (status, environment) = f.body_open(connection).await;
        assert_eq!(status, StatusCode::OK, "empty environment is metadata, not authority: {environment}");
        let environment: workdir::WorkdirSessionEnvironment = serde_json::from_value(environment).unwrap();
        assert_eq!(environment.capabilities, Caps::EMPTY);
        let (status, empty) = f.body_read(connection).await;
        if status == StatusCode::BAD_REQUEST {
            let details: workdir::failure::WorkdirFailureDetails = serde_json::from_value(empty["yoi_failure"]["details"].clone()).unwrap();
            assert_eq!(details.classification, workdir::http::WorkdirTransportErrorCode::Unsupported);
        } else {
            assert_eq!(status, StatusCode::FORBIDDEN, "empty scope: {empty}");
        }
        set_profile(&f.api, "\"workspace_write\"");
        assert_eq!(f.body_read(connection).await.0, StatusCode::OK);
        let mut revoked = manager_assignment(&f.api);
        revoked.revoked = true;
        set_test_subject_policy_as_owner(&f.api, &f.subject, revoked,
            test_operation_assignment(&f.api, &["session.record", "filesystem.read", "filesystem.write"]));
        let (status, denied) = f.body_read(connection).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "archive does not revive revoked Subject policy: {denied}");

        // Model a completed body-ownership transfer in the canonical ledger;
        // this tests old-body admission, not the release/erase workflow itself.
        set_test_subject_policy_as_owner(&f.api, &f.subject, manager_assignment(&f.api),
            test_operation_assignment(&f.api, &["session.record", "filesystem.read", "filesystem.write"]));
        f.api.config_store.with_conn(|conn| {
            conn.execute("DELETE FROM worker_singleton_owners WHERE workspace_id=?1 AND runtime_id=?2 AND worker_id=?3",
                rusqlite::params![TEST_WORKSPACE_ID, RUNTIME, f.source.worker_id])?;
            Ok(())
        }).unwrap();
        assert!(f.api.config_store.bound_feature_worker_profile(TEST_WORKSPACE_ID, &f.source).unwrap().is_some(), "retained archive still exists");
        let (status, denied) = f.body_open(connection).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "former body fails signed source admission: {denied}");
        let (status, denied) = f.body_read(connection).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "former body cannot read through its retained archive: {denied}");
        let token = f.api.runtime.worker(&f.source).unwrap().restore_observation_token.unwrap();
        let (status, denied) = f.body_lifecycle("restore",json!({
            "request_id":"feature-former-body-restore", "expected_observation_token":token
        })).await;
        assert_eq!(status, StatusCode::CONFLICT, "former body archive is not restore authority: {denied}");
        assert!(denied["message"].as_str().unwrap().contains("worker_singleton_fenced"));
    })
    .await
    .expect("finite Feature-owned production provider regression");
}

// Keep the provider protocol pump real: a synthetic receiver would not prove
// enforcement at the pinned root. Isolate revocation from expiry: replacing the
// Subject policy cannot resurrect an already revoked launch grant.
async fn external_fixture() -> (
    Fixture,
    tempfile::TempDir,
    server_api::ExternalWorkdirGrantResponse,
    Connection,
) {
    let mut f = Fixture::new().await;
    let root = tempfile::tempdir().unwrap();
    let grant = external_share_at(&mut f, root.path()).await;
    let connection = f
        .change("external-new-alias", Some(&grant.working_directory_id))
        .await
        .unwrap();
    (f, root, grant, connection)
}

async fn external_share_at(
    f: &mut Fixture,
    root: &std::path::Path,
) -> server_api::ExternalWorkdirGrantResponse {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use workdir::external::{
        EXTERNAL_WORKDIR_SESSION_KEY_HEADER, ExternalWorkdirProviderFrame,
        ExternalWorkdirProviderMessage, ExternalWorkdirProviderRegistration,
    };
    let secret = "b".repeat(64);
    let (status, body) = public_request(
        &f.api,
        Request::builder()
            .method("POST")
            .uri(format!(
                "/api/w/{TEST_WORKSPACE_ID}/external-workdir-grants"
            ))
            .header("authorization", format!("Bearer {}", f.owner_token))
            .header(EXTERNAL_WORKDIR_SESSION_KEY_HEADER, &secret)
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from(
                serde_json::to_vec(&server_api::ExternalWorkdirGrantCreateRequest {
                    provider_instance_id: "logical-policy-provider".into(),
                    display_name: "Scoped external provider".into(),
                    ttl_seconds: None,
                    permissions: server_api::ExternalWorkdirPermissions::WRITE,
                })
                .unwrap(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "public external grant: {body}");
    let grant: server_api::ExternalWorkdirGrantResponse = serde_json::from_value(body).unwrap();
    let session = workdir::LocalWorkdirSession::external_read_write_pinned(
        workdir::Workdir::new(&grant.working_directory_id),
        workdir::ExternalWorkdirRoot::pin(root).unwrap(),
        workdir::BoundedReadLimits::EXTERNAL_DEFAULT,
    )
    .unwrap();
    let base = f.api.config.backend_base_url.as_ref().unwrap();
    let url = format!(
        "{}/api/w/{TEST_WORKSPACE_ID}/external-workdir-grants/{}/provider",
        base.replacen("http://", "ws://", 1),
        grant.grant_id
    );
    let mut request = url.into_client_request().unwrap();
    request.headers_mut().insert(
        "authorization",
        format!("Bearer {}", f.owner_token).parse().unwrap(),
    );
    request
        .headers_mut()
        .insert(EXTERNAL_WORKDIR_SESSION_KEY_HEADER, secret.parse().unwrap());
    let (socket, _) = tokio_tungstenite::connect_async(request).await.unwrap();
    let registration =
        ExternalWorkdirProviderFrame::current(ExternalWorkdirProviderMessage::Register {
            registration: ExternalWorkdirProviderRegistration {
                provider_instance_id: workdir::external::ExternalProviderInstanceId::new(
                    grant.provider_instance_id.clone(),
                )
                .unwrap(),
                grant_id: workdir::external::ExternalWorkdirGrantId::new(grant.grant_id.clone())
                    .unwrap(),
                workdir_id: session.workdir().id().clone(),
                generation: grant.generation,
                capabilities: Caps::READ_WRITE,
                read_limits: workdir::BoundedReadLimits::EXTERNAL_DEFAULT,
            },
        });
    let generation = grant.generation;
    f._servers.0.push(tokio::spawn(async move {
        let _ = yoi::workdir_share::serve_external_workdir_provider_socket(
            socket,
            registration,
            &session,
            generation,
            std::future::pending(),
        )
        .await;
    }));
    tokio::time::timeout(LIMIT, async {
        loop {
            if f.api
                .external_workdir_providers
                .lock()
                .unwrap()
                .connection(&grant.grant_id)
                .is_some()
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("provider registration readiness");
    grant
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn signed_subject_external_provider_enforces_current_profile_at_real_pinned_root() {
    tokio::time::timeout(Duration::from_secs(120), async {
        let (f, root, grant, connection) = external_fixture().await;
        let (status, body) = f.write(&connection, b"external source\n").await;
        assert_eq!(status, StatusCode::OK, "external write: {body}");
        assert_eq!(
            fs::read(root.path().join("probe.txt")).unwrap(),
            b"external source\n"
        );
        set_profile(
            &f.api,
            r#"{ intent = "workspace_write"; deny_write = ["probe.txt"]; }"#,
        );
        let (status, body) = f.write(&connection, b"forbidden\n").await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "external Profile deny: {body}"
        );
        let (status, body) = f.read(&connection).await;
        assert_eq!(status, StatusCode::OK, "deny preserves read: {body}");
        assert_eq!(read_bytes(&body), b"external source\n");
        assert_eq!(
            fs::read(root.path().join("probe.txt")).unwrap(),
            b"external source\n"
        );
        set_profile(&f.api, "empty");
        assert_ne!(
            f.read(&connection).await.0,
            StatusCode::OK,
            "empty is not root authority"
        );
        set_profile(&f.api, "\"workspace_write\"");
        let next = f.change("external-detach", None).await;
        assert!(next.is_none());
        assert_eq!(f.read(&connection).await.0, StatusCode::CONFLICT);
        let next = f
            .change("external-reattach", Some(&grant.working_directory_id))
            .await
            .unwrap();
        assert_ne!(next.connection_id, connection.connection_id);
        assert_eq!(f.read(&next).await.0, StatusCode::OK);
        let mut revoked =
            test_operation_assignment(&f.api, &["filesystem.read", "filesystem.write"]);
        revoked.revoked = true;
        set_test_subject_policy_as_owner(&f.api, &f.subject, manager_assignment(&f.api), revoked);
        assert_eq!(f.read(&next).await.0, StatusCode::FORBIDDEN);
    })
    .await
    .expect("finite production External provider policy test");
}

// The cleanup receipt alone cannot show that the original grant's audit
// history survived retirement, or that completion was not reported early.
fn assert_expiry_audit(api: &WorkspaceApi, grant_id: &str, operation_id: &str, settled: bool) {
    let events = api
        .config_store
        .with_conn(|conn| {
            let mut statement = conn.prepare(
                "SELECT action, outcome, request_id FROM audit_events
                 WHERE workspace_id = ?1 AND target_kind = 'external_workdir_grant'
                   AND target_id = ?2",
            )?;
            let rows =
                statement.query_map(rusqlite::params![TEST_WORKSPACE_ID, grant_id], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<String>>(2)?,
                    ))
                })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .unwrap();
    assert!(events.iter().any(|(action, outcome, _)| {
        action == "external_workdir_grant_expired" && outcome == "expired"
    }));
    assert!(events.iter().any(|(action, outcome, request)| {
        action == "external_workdir_cleanup_attention_required"
            && outcome == "attention_required"
            && request.as_deref() == Some(operation_id)
    }));
    let mut completed = events
        .iter()
        .filter(|(action, _, _)| action == "external_workdir_cleanup_completed");
    if settled {
        assert!(completed.any(|(_, outcome, _)| outcome == "completed"));
    } else {
        assert_eq!(completed.count(), 0, "cleanup is still pending");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn expired_external_provider_recovers_same_cleanup_after_durable_release() {
    tokio::time::timeout(Duration::from_secs(120), async {
        let (mut f, root, grant, next) = external_fixture().await;
        let creator = f.api.store.get_external_workdir_grant(TEST_WORKSPACE_ID, &grant.grant_id).unwrap().unwrap().created_by;
        let (status, body) = f.write(&next, b"expiry source\n").await;
        assert_eq!(status, StatusCode::OK, "live source before expiry: {body}");
        // Expiry enters from a signed operation, freezes the real Controller's
        // generation, then fails after durable link release. Recovery must settle
        // that same operation and revoke its live route, not recreate authority.
        f.api.config_store.with_conn(|conn| {
            conn.execute("UPDATE external_workdir_grants SET expires_at=?1 WHERE workspace_id=?2 AND grant_id=?3",
                rusqlite::params![(Utc::now()-chrono::Duration::seconds(1)).to_rfc3339(), TEST_WORKSPACE_ID, grant.grant_id])?;
            Ok(())
        }).unwrap();
        // Real revoke_absent activates a disconnect turn; failing the model
        // in that background task can kill the Controller before re-attach.
        let (observed, notice) = tokio::sync::oneshot::channel();
        *f.model.disconnect.lock().unwrap() = Some(observed);
        inject_external_workdir_cleanup_failure(&grant.working_directory_id);
        assert_ne!(f.read(&next).await.0, StatusCode::OK);
        let owner = f.api.store.external_workdir_cleanup_operation(TEST_WORKSPACE_ID, &grant.grant_id).unwrap().expect("real Runtime generation permits cleanup admission");
        assert!(owner.operation().release_confirmed);
        assert!(!owner.operation().runtime_dispatched);
        assert!(!owner.operation().failures().is_empty());
        assert!(f.api.store.get_external_workdir_grant(TEST_WORKSPACE_ID, &grant.grant_id).unwrap().is_some());
        assert!(f.api.store.get_workdir_registry(TEST_WORKSPACE_ID, &grant.working_directory_id).unwrap().is_some());
        assert!(f.api.store.completed_external_workdir_receipt(TEST_WORKSPACE_ID, &grant.grant_id).unwrap().is_none(),
            "failed cleanup must retain its recoverable live registration, not manufacture completion history");
        assert!(f.api.store.list_workdir_worker_links(TEST_WORKSPACE_ID, &grant.working_directory_id).unwrap().iter().all(|link| link.unlinked_at.is_some()));
        assert_expiry_audit(&f.api, &grant.grant_id, &owner.operation().request.operation_id, false);
        // Seed a known owner observation through its production writer. The
        // in-process provider fixture does not drive socket shutdown logging.
        let terminal = f.api.store.get_external_workdir_grant(TEST_WORKSPACE_ID, &grant.grant_id).unwrap().unwrap();
        assert!(f.api.store.record_external_workdir_connection_observation(&terminal, terminal.generation,
            server_api::ExternalWorkdirConnectionClosedReason::RevokeAcknowledged, None, &Utc::now().to_rfc3339()).unwrap());
        let connection_history = f.api.store.external_workdir_connection_observations(TEST_WORKSPACE_ID, &grant.grant_id).unwrap();
        assert!(expire_external_workdir_grant(&f.api, &grant.grant_id).await.unwrap());
        cancel_external_workdir_expiry(&f.api, &grant.grant_id);
        let settled = f.api.store.external_workdir_cleanup_operation(TEST_WORKSPACE_ID, &grant.grant_id).unwrap().unwrap();
        assert!(settled.operation().settled);
        assert_eq!(settled.operation().request, owner.operation().request);
        assert_eq!(settled.operation().failures(), owner.operation().failures());
        assert_eq!(external_workdir_cleanup_reconciliation_count(&grant.working_directory_id), 1);
        assert!(f.api.runtime.worker(&f.child).unwrap().workdir_attachments.is_empty());
        assert_ne!(f.read(&next).await.0, StatusCode::OK);

        // Read the physical rows, not the live-list projection: terminal history
        // must survive without retaining an attachable registration.
        let (saved_creator, document, response, history, retired_at) = f.api.config_store.with_conn(|conn| {
            for (table, key, id) in [
                ("external_workdir_grants", "grant_id", &grant.grant_id),
                ("workdir_registry", "workdir_id", &grant.working_directory_id),
                ("worker_workdir_links", "workdir_id", &grant.working_directory_id),
                ("external_workdir_connection_observations", "grant_id", &grant.grant_id),
                ("worker_workdir_attachment_reservations", "workdir_id", &grant.working_directory_id),
            ] {
                let count: i64 = conn.query_row(
                    &format!("SELECT count(*) FROM {table} WHERE workspace_id=?1 AND {key}=?2"),
                    rusqlite::params![TEST_WORKSPACE_ID, id], |row| row.get(0),
                )?;
                assert_eq!(count, 0, "retired registration remains in {table}");
            }
            Ok(conn.query_row(
                "SELECT created_by,cleanup_document,response_json,connection_history_json,retired_at
                 FROM external_workdir_cleanup_receipts WHERE workspace_id=?1 AND grant_id=?2 AND workdir_id=?3",
                rusqlite::params![TEST_WORKSPACE_ID, grant.grant_id, grant.working_directory_id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?, row.get::<_, String>(3)?, row.get::<_, String>(4)?)),
            )?)
        }).unwrap();
        assert_eq!(saved_creator, creator);
        assert_expiry_audit(&f.api, &grant.grant_id, &owner.operation().request.operation_id, true);
        assert!(serde_json::from_str::<Value>(&document).unwrap().is_object());
        let history: Value = serde_json::from_str(&history).unwrap();
        let history = history.as_array().unwrap();
        assert!(history.len() >= connection_history.len(), "late provider shutdown diagnostics may append but never discard history");
        for observation in &connection_history {
            assert!(history.iter().any(|saved| {
                saved["grant_generation"] == observation.grant_generation
                    && saved["connection_generation"] == observation.connection_generation
                    && saved["closed_reason"] == serde_json::to_value(observation.closed_reason).unwrap()
            }), "connection evidence must survive physical retirement");
        }
        chrono::DateTime::parse_from_rfc3339(&retired_at).unwrap();
        let response_json = response.clone();
        let response: Value = serde_json::from_str(&response).unwrap();
        let mut immutable_response = response.clone();
        immutable_response.as_object_mut().unwrap().remove("connection_observations");
        let mut observations = response["connection_observations"].as_array().unwrap().clone();
        assert_eq!(response["grant_id"], grant.grant_id);
        assert_eq!(response["working_directory_id"], grant.working_directory_id);
        assert_eq!(response["status"], "expired");
        assert_eq!(response["cleanup_state"], "completed");
        assert!(f.api.external_workdir_providers.lock().unwrap().connection(&grant.grant_id).is_none());
        assert!(f.api.workdir_sessions.lock().unwrap().observe_worker(&f.child).is_empty());
        assert_eq!(fs::read(root.path().join("probe.txt")).unwrap(), b"expiry source\n");

        let count = tokio::time::timeout(LIMIT, notice).await
            .expect("Runtime must supply the disconnect notice").unwrap();
        assert_eq!(count, 1, "one disconnect for the retired alias");

        // Re-share the identical pinned root through a new grant and the real
        // provider pump. Replaying old cleanup is history, never authority over it.
        let replacement = external_share_at(&mut f, root.path()).await;
        assert_ne!(replacement.grant_id, grant.grant_id);
        assert_ne!(replacement.working_directory_id, grant.working_directory_id);
        let replacement_connection = f.change("external-after-retirement", Some(&replacement.working_directory_id)).await.unwrap();
        let (status, body) = f.read(&replacement_connection).await;
        assert_eq!(status, StatusCode::OK, "new share of preserved source: {body}");
        assert_eq!(read_bytes(&body), b"expiry source\n");
        assert_eq!(f.read(&next).await.0, StatusCode::CONFLICT, "old connection cannot borrow the replacement share");
        let non_creator = seed_test_api_token(f.api.store.as_ref(), "cleanup-history-reader");
        seed_test_workspace_member(&f.api, "cleanup-history-reader").await;
        // Deterministically deliver an old socket's diagnostic after retirement
        // and re-share. It may supplement history, never rewrite the snapshot.
        assert!(f.api.store.record_external_workdir_connection_observation(&terminal, terminal.generation,
            server_api::ExternalWorkdirConnectionClosedReason::PeerClosed, None, &Utc::now().to_rfc3339()).unwrap());
        for method in ["GET", "DELETE", "DELETE"] {
            let path = format!("/api/w/{TEST_WORKSPACE_ID}/external-workdir-grants/{}", grant.grant_id);
            let (status, body) = public_request(&f.api, Request::builder()
                .method(method).uri(&path)
                .header("authorization", format!("Bearer {}", f.owner_token))
                .body(Body::empty()).unwrap()).await;
            assert_eq!(status, StatusCode::OK, "archived {method}: {body}");
            let mut immutable = body.clone();
            immutable.as_object_mut().unwrap().remove("connection_observations");
            assert_eq!(immutable, immutable_response, "archived authority/result fields remain frozen");
            let current = body["connection_observations"].as_array().unwrap();
            for observation in &observations {
                assert!(current.contains(observation), "late history must retain earlier observations");
            }
            assert!(current.iter().any(|item| item["closed_reason"] == "peer_closed"
                && item["grant_generation"] == terminal.generation
                && item["connection_generation"] == terminal.generation));
            observations = current.clone();
            let (status, denied) = public_request(&f.api, Request::builder()
                .method(method).uri(&path)
                .header("authorization", format!("Bearer {non_creator}"))
                .body(Body::empty()).unwrap()).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "archive remains creator-only: {denied}");
        }
        let persisted_response: String = f.api.config_store.with_conn(|conn| {
            Ok(conn.query_row("SELECT response_json FROM external_workdir_cleanup_receipts WHERE workspace_id=?1 AND grant_id=?2",
                rusqlite::params![TEST_WORKSPACE_ID, grant.grant_id], |row| row.get(0))?)
        }).unwrap();
        assert_eq!(persisted_response, response_json, "late diagnostics do not rewrite the retirement snapshot");
        assert_eq!(f.api.store.external_workdir_cleanup_operation(TEST_WORKSPACE_ID, &grant.grant_id).unwrap().unwrap().operation(), settled.operation());
        assert_eq!(external_workdir_cleanup_reconciliation_count(&grant.working_directory_id), 1);
        assert_eq!(f.inspect().await.connection, Some(replacement_connection.clone()));
        // The replacement root already contains probe.txt: use its production
        // read preimage rather than a create-only write without expected_hash.
        let (status, current) = f.read(&replacement_connection).await;
        assert_eq!(status, StatusCode::OK, "replacement preimage: {current}");
        let current: workdir::http::WorkdirSessionOperationResponse = serde_json::from_value(current).unwrap();
        let WorkdirSessionOperationResult::Read(current) = current.result else { panic!("replacement read result"); };
        let (status, body) = f.dispatch(&replacement_connection, WorkdirSessionOperation::Write(workdir::WriteRequest {
            path: workdir::WorkdirPath::new("probe.txt").unwrap(), content:b"new share remains live\n".to_vec(),
            expected_hash:Some(current.content_hash),
        })).await;
        assert_eq!(status, StatusCode::OK, "old cleanup cannot fence new share: {body}");
        assert_eq!(fs::read(root.path().join("probe.txt")).unwrap(), b"new share remains live\n");
        assert_eq!(f.api.store.get_external_workdir_grant(TEST_WORKSPACE_ID, &replacement.grant_id).unwrap().unwrap().status, "online");
        assert!(f.api.store.get_external_workdir_grant(TEST_WORKSPACE_ID, &grant.grant_id).unwrap().is_none());
        assert!(f.api.store.get_workdir_registry(TEST_WORKSPACE_ID, &grant.working_directory_id).unwrap().is_none());
    })
    .await
    .expect("finite production External expiry test");
}
