//! Server removal / Browser force → real Runtime freeze → Journal/Job effects gates →
//! Workspace retention. Recording is explicitly admitted by tests, never by removal.
//! Only the external model is scripted; isolated HTTP/DB/files and real Controller
//! shutdown provide completion evidence. Owner-authenticated Browser cleanup alone
//! may approve unrecorded discard; Job effects still gate removal. Release shares
//! the fixture but not the gate. Runs in the normal workspace-server lib suite.
use super::*;
use agen::llm_client::{
    LlmClient, Request,
    error::ClientError,
    event::{Event, StopReason},
    types::Item,
};
use serde_json::{Value, json};
use session_store::{LogEntry, Store as _};
use std::{sync::Mutex, time::Duration};
use tokio::sync::watch;

#[path = "journal_release_tests.rs"]
mod release;

#[derive(Clone, Copy, PartialEq, Eq)]
enum ModelAction {
    Hold,
    Record,
    RejectWrite,
    Fail,
}

#[derive(Clone)]
struct RemovalModel {
    action: watch::Sender<ModelAction>,
    inputs: Arc<Mutex<Vec<(String, subjektiv::journal::recording::JournalInput)>>>,
    rejected: Arc<tokio::sync::Notify>,
    changed: Arc<tokio::sync::Notify>,
    source_release: watch::Sender<bool>,
    source_requests: Arc<Mutex<Vec<Request>>>,
}
impl RemovalModel {
    fn new() -> Self {
        let (action, _) = watch::channel(ModelAction::Hold);
        let (source_release, _) = watch::channel(false);
        Self {
            action,
            inputs: Arc::default(),
            rejected: Arc::default(),
            changed: Arc::default(),
            source_release,
            source_requests: Arc::default(),
        }
    }
    fn set(&self, action: ModelAction) {
        self.action.send_replace(action);
    }
    fn respond(
        request: &Request,
        input: &subjektiv::journal::recording::JournalInput,
    ) -> Vec<Event> {
        let result = |id: &str| {
            request.items.iter().find_map(|item| match item {
                Item::ToolResult {
                    call_id,
                    is_error,
                    content,
                    ..
                } if call_id == id => {
                    assert!(!is_error, "scripted {id} tool failed (payload omitted)");
                    Some(serde_json::from_str::<Value>(content.as_deref().unwrap()).unwrap())
                }
                _ => None,
            })
        };
        if result("submit").is_some() {
            return vec![
                Event::text_block_start(0),
                Event::text_delta(0, "recorded"),
                Event::text_block_stop(0, Some(StopReason::EndTurn)),
            ];
        }
        let state = result("state");
        let current = state
            .as_ref()
            .map(|state| {
                (
                    state["value"]["current_journal"]["process_order"]
                        .as_u64()
                        .unwrap(),
                    state["value"]["current_journal"]["process_byte"]
                        .as_u64()
                        .unwrap(),
                )
            })
            .unwrap_or((0, 0));
        let selected = input
            .selected_ranges
            .iter()
            .filter_map(|range| {
                if range.source.order < current.0
                    || (range.source.order == current.0 && range.bytes.end <= current.1)
                {
                    return None;
                }
                let mut range = range.clone();
                if range.source.order == current.0 {
                    range.bytes.start = range.bytes.start.max(current.1);
                }
                Some(range)
            })
            .collect::<Vec<_>>();
        let generation = state
            .as_ref()
            .and_then(|state| state["value"]["generation_id"].as_str().map(str::to_owned));
        let (tool, id, value) = if result("checkpoint").is_some() {
            ("SubmitBackendJobResult", "submit", json!({"result":{}}))
        } else if let Some(position) = result("position") {
            (
                "CheckpointJournal",
                "checkpoint",
                json!({
                    "request_id":format!("checkpoint:{}", generation.as_ref().unwrap()),
                    "expected_state":position["value"]["state_token"],
                    "action":{"action":"checkpoint","record_operation_ids":[format!("record:{}", generation.as_ref().unwrap())]},
                    "covered_ranges":selected,
                }),
            )
        } else if let Some(record) = result("record") {
            (
                "UpdateJournalPosition",
                "position",
                json!({
                    "request_id":format!("position:{}", generation.as_ref().unwrap()),
                    "expected_state":record["value"]["state_token"],
                    "action":{"action":"update_position","current_position":"Saved original history; no work outcome inferred"},
                    "covered_ranges":[],
                }),
            )
        } else if let Some(state) = state {
            (
                "ConfirmJournalUnchanged",
                "record",
                json!({
                    "request_id":format!("record:{}", generation.as_ref().unwrap()),
                    "expected_state":state["value"]["current_journal"]["state_token"],
                    "action":{"action":"confirm_unchanged"}, "covered_ranges":selected,
                }),
            )
        } else {
            ("ReadJournalState", "state", json!({}))
        };
        assert!(
            request
                .tools
                .iter()
                .any(|definition| definition.name == tool),
            "missing {tool}"
        );
        vec![
            Event::tool_use_start(0, id, tool),
            Event::tool_input_delta(0, value.to_string()),
            Event::tool_use_stop(0),
        ]
    }
}
#[async_trait::async_trait]
impl LlmClient for RemovalModel {
    fn clone_boxed(&self) -> Box<dyn LlmClient> {
        Box::new(self.clone())
    }
    async fn stream(
        &self,
        request: Request,
    ) -> std::result::Result<
        std::pin::Pin<
            Box<dyn futures::Stream<Item = std::result::Result<Event, ClientError>> + Send>,
        >,
        ClientError,
    > {
        let events = if request
            .tools
            .iter()
            .any(|tool| tool.name == "ReadJournalState")
        {
            let field = |prefix: &str| {
                request
                    .items
                    .iter()
                    .filter_map(Item::as_text)
                    .find_map(|text| text.lines().find_map(|line| line.strip_prefix(prefix)))
                    .unwrap()
                    .to_owned()
            };
            let input = subjektiv::journal::recording::JournalInput::decode(
                &serde_json::from_str(&field("input_json: ")).unwrap(),
            )
            .unwrap();
            let job = field("job_id: ");
            {
                let mut inputs = self.inputs.lock().unwrap();
                if !inputs.iter().any(|(id, _)| *id == job) {
                    inputs.push((job, input.clone()));
                }
            }
            self.changed.notify_waiters();
            let mut action = self.action.subscribe();
            while *action.borrow_and_update() == ModelAction::Hold {
                action.changed().await.unwrap();
            }
            let rejected_write = *action.borrow() == ModelAction::RejectWrite
                && request.items.iter().any(|item| {
                    if let Item::ToolResult {
                        call_id, is_error, ..
                    } = item
                    {
                        if call_id == "record" {
                            assert!(
                                *is_error,
                                "discard approval must deny the live Journal write"
                            );
                            return true;
                        }
                    }
                    false
                });
            if *action.borrow() == ModelAction::Fail || rejected_write {
                self.rejected.notify_one();
                return Err(ClientError::Api {
                    status: Some(400),
                    code: Some("removal_fixture_rejected".into()),
                    message: "scripted external model rejection".into(),
                    retry_after: None,
                });
            }
            Self::respond(&request, &input)
        } else {
            let memory = request.tools.iter().any(|tool| {
                tool.name == "SubmitBackendJobResult" || tool.name == "SubmitMemorySurface"
            });
            if !memory {
                self.source_requests.lock().unwrap().push(request.clone());
                let mut release = self.source_release.subscribe();
                while !*release.borrow_and_update() {
                    release.changed().await.unwrap();
                }
            }
            let submitted = request.items.iter().any(|item|
                matches!(item, Item::ToolResult { call_id, is_error: false, .. } if call_id == "memory"));
            if submitted || !memory {
                vec![
                    Event::text_block_start(0),
                    Event::text_delta(0, "idle"),
                    Event::text_block_stop(0, Some(StopReason::EndTurn)),
                ]
            } else {
                let (tool, value) = if request
                    .tools
                    .iter()
                    .any(|tool| tool.name == "SubmitMemorySurface")
                {
                    ("SubmitMemorySurface", json!({"points":[]}))
                } else {
                    let input: Value = request
                        .items
                        .iter()
                        .filter_map(Item::as_text)
                        .find_map(|text| {
                            text.lines()
                                .find_map(|line| line.strip_prefix("input_json: "))
                        })
                        .map(|text| serde_json::from_str(text).unwrap())
                        .unwrap();
                    (
                        "SubmitBackendJobResult",
                        json!({"result":{"subject_id":input["subject_id"],"candidate_ids":[]}}),
                    )
                };
                vec![
                    Event::tool_use_start(0, "memory", tool),
                    Event::tool_input_delta(0, value.to_string()),
                    Event::tool_use_stop(0),
                ]
            }
        };
        Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok))))
    }
}

// Drain accepted HTTP connections before reopening the exclusive Runtime owner.
struct RemovalServer {
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<()>,
}
impl RemovalServer {
    async fn shutdown(mut self) {
        let _ = self.shutdown.take().unwrap().send(());
        tokio::time::timeout(Duration::from_secs(10), &mut self.task)
            .await
            .expect("fixture HTTP connections drain")
            .expect("fixture HTTP server joins");
    }
}
impl Drop for RemovalServer {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        self.task.abort();
    }
}
// Always release the real cleanup writer, including assertion/timeout paths.
struct CleanupPause(Arc<tokio::sync::Semaphore>);
impl Drop for CleanupPause {
    fn drop(&mut self) {
        self.0.add_permits(1);
    }
}

struct RemovalFixture {
    _dir: tempfile::TempDir,
    api: Option<WorkspaceApi>,
    server: Option<RemovalServer>,
    model: RemovalModel,
    source: RuntimeWorkerRef,
    attr: crate::subjektiv::SubjectSessionAttribution,
}
impl Drop for RemovalFixture {
    fn drop(&mut self) {
        self.model.source_release.send_replace(true);
        drop(self.server.take());
    }
}
impl RemovalFixture {
    fn api(&self) -> &WorkspaceApi {
        self.api.as_ref().expect("fixture API is open")
    }
    async fn open(
        config: ServerConfig,
        listener: tokio::net::TcpListener,
        model: RemovalModel,
    ) -> (WorkspaceApi, RemovalServer) {
        let preparation = if config.database_path.exists() {
            WorkspaceDatabasePreparation::Startup
        } else {
            WorkspaceDatabasePreparation::PreparedFixture
        };
        if let Some(parent) = config.database_path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let control =
            Arc::new(SqliteWorkspaceStore::open_api_fixture(&config.database_path).unwrap());
        seed_test_registered_workspace(control.as_ref(), &config)
            .await
            .unwrap();
        let broker = BackendResourceBroker::default();
        let dispatcher = Arc::new(
            crate::worker_source::EmbeddedServerWorkerMutationDispatcher::new(
                config.clone(),
                control.clone(),
            ),
        );
        let audience = embedded_runtime_request_audience(&config).unwrap();
        let factory_model = model.clone();
        let execution = worker_runtime::worker_backend::WorkerRuntimeExecutionBackend::new(
            worker_runtime::worker_backend::ProfileRuntimeWorkerFactory::new(
                config.workspace_execution_root.clone(),
            )
            .with_embedded_worker_mutation_dispatcher(
                EMBEDDED_WORKER_RUNTIME_ID,
                dispatcher.clone(),
            )
            .with_workspace_request_client(
                worker_runtime::workspace_request::RuntimeWorkspaceRequestClient::new(
                    TEST_WORKSPACE_ID,
                    audience.clone(),
                    EMBEDDED_WORKER_RUNTIME_ID,
                )
                .with_runtime_request_source(&EMBEDDED_RUNTIME_REQUEST_IDENTITY, audience),
            )
            .with_runtime_store_dir(config.embedded_runtime_store_root.clone())
            .with_resource_client(Arc::new(broker.clone()))
            .with_spawn_model_client_factory(move || Box::new(factory_model.clone())),
        )
        .unwrap();
        let api = WorkspaceApi::new_with_database_preparation(
            config,
            control,
            Arc::new(execution),
            broker,
            HostExecutors::default(),
            Some(dispatcher),
            preparation,
        )
        .await
        .unwrap();
        seed_test_delivery_binding(&api);
        let app = build_router(api.clone());
        let (shutdown, stopped) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = stopped.await;
                })
                .await
                .unwrap()
        });
        (
            api,
            RemovalServer {
                shutdown: Some(shutdown),
                task,
            },
        )
    }
    async fn new() -> Self {
        Self::with_live_source(false).await
    }
    async fn with_live_source(live: bool) -> Self {
        let dir = super::super::restored_parent_control_tests::connected_restore_tempdir();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut config = test_server_config(dir.path());
        config.repositories.clear();
        config.backend_base_url = Some(format!("http://{}", listener.local_addr().unwrap()));
        let model = RemovalModel::new();
        let (api, server) = Self::open(config, listener, model.clone()).await;
        let store = open_subjektiv_store(&api).unwrap();
        let subject = create_journal_subject_as_owner(&api, "remove-full-history").await;
        let source = Self::create_body(&api, &subject.id, live).await;
        if !live {
            Self::stop_body(&api, &source).await;
        }
        let attr = store
            .subject_session_attributions(&subject.id)
            .unwrap()
            .into_iter()
            .find(|attr| attr.worker_id == source.worker_id)
            .unwrap();
        Self {
            _dir: dir,
            api: Some(api),
            server: Some(server),
            model,
            source,
            attr,
        }
    }
    async fn create_body(api: &WorkspaceApi, subject_id: &str, live: bool) -> RuntimeWorkerRef {
        let Json(created) = create_workspace_worker_as_owner(
            State(api.clone()),
            HeaderMap::new(),
            Json(CreateWorkspaceWorkerRequest {
                runtime_id: EMBEDDED_WORKER_RUNTIME_ID.into(),
                display_name: "saved-history-source".into(),
                singleton_key: None,
                profile: Some("builtin:companion".into()),
                initial_submit: if live {
                    vec![protocol::Segment::Text {
                        content: "pending-original-model-turn".into(),
                    }]
                } else {
                    vec![]
                },
                workdir_attachments: vec![],
                feature_connections:
                    crate::server::subjektiv_worker_initialization::subject_connection(
                        subject_id.into(),
                    )
                    .unwrap(),
                control_operation_id: Some(uuid::Uuid::now_v7().to_string()),
                authorization: server_api::launch_policy::WorkerCreationAuthorization::Assignment {
                    assignment: None,
                },
            }),
        )
        .await
        .unwrap();
        RuntimeWorkerRef::new(created.runtime_id, created.worker_id)
    }
    async fn stop_body(api: &WorkspaceApi, source: &RuntimeWorkerRef) {
        let runtime = api.runtime.clone();
        let stopped = source.clone();
        tokio::task::spawn_blocking(move || {
            runtime.stop_worker(&stopped, WorkerLifecycleRequest::default())
        })
        .await
        .unwrap()
        .unwrap();
        let summary = api.runtime.worker(source).unwrap();
        assert_eq!(summary.state, "stopped");
        sync_worker_observation(api, &summary).unwrap();
    }
    fn root(&self) -> PathBuf {
        self.api()
            .config
            .embedded_runtime_store_root
            .join("workers")
            .join(&self.source.worker_id)
            .join("session")
    }
    fn owner(&self) -> session_store::worker_sources::WorkerSessionSources {
        session_store::worker_sources::WorkerSessionSources::new(
            self.api().config.embedded_runtime_store_root.clone(),
            session_store::worker_sources::WorkerSessionOwner {
                workspace_id: TEST_WORKSPACE_ID.into(),
                worker_id: self.source.worker_id.clone(),
            },
        )
        .unwrap()
    }
    fn history(id: &str, text: &str) -> session_store::LoggedHistoryEntry {
        session_store::LoggedHistoryEntry {
            item: message(text),
            metadata: session_store::LoggedSessionHistoryMetadata {
                input_metadata: None,
                entry_id: session_store::LoggedSessionHistoryEntryId(id.into()),
                origin: session_store::LoggedSessionHistoryOrigin::LocalHumanInput,
                derivation: None,
            },
        }
    }
    fn start(
        session_id: session_store::SessionId,
        history: Vec<session_store::LoggedHistoryEntry>,
    ) -> LogEntry {
        LogEntry::AnnotatedSegmentStart {
            ts: 1,
            session_id,
            system_prompt: None,
            config: agen::llm_client::RequestConfig::default(),
            history,
            forked_from: None,
            compacted_from: None,
        }
    }
    fn seed_active(&self, history: Vec<session_store::LoggedHistoryEntry>) {
        use session_store::WorkerMetadataStore as _;
        let session = self.attr.session_id.parse().unwrap();
        let segment = Uuid::new_v4();
        let store = session_store::WorkerSessionStore::new(self.root())
            .unwrap()
            .with_runtime_owner(self.owner())
            .unwrap();
        store
            .create_segment(session, segment, &[Self::start(session, history)])
            .unwrap();
        let name = format!("worker-runtime-{}", self.source.worker_id);
        session_store::WorkerAggregateStore::new(self.root().parent().unwrap(), &name)
            .unwrap()
            .write(
                &session_store::WorkerMetadata::new(
                    &name,
                    Some(session_store::WorkerActiveSegmentRef::active_segment(
                        session, segment,
                    )),
                )
                .with_workspace_id(TEST_WORKSPACE_ID),
            )
            .unwrap();
    }
    fn seed_retained(
        &self,
        history: Vec<session_store::LoggedHistoryEntry>,
    ) -> crate::subjektiv::SubjectSessionAttribution {
        let session = session_store::new_session_id();
        let segment = Uuid::new_v4();
        let retention = session_store::retention::SessionRetentionStore::new(
            self.api()
                .config
                .embedded_runtime_store_root
                .join("retention/session-sources"),
        );
        let store = session_store::FsStore::new_runtime_owned(self.owner(), retention).unwrap();
        let mut original = vec![
            Self::start(session, vec![history[0].clone()]),
            LogEntry::TurnEnd {
                ts: 2,
                turn_count: 1,
            },
        ];
        original.extend(history.iter().skip(1).cloned().map(|entry| {
            LogEntry::AnnotatedUserInput {
                ts: 3,
                segments: vec![],
                extensions: vec![],
                history: vec![entry],
            }
        }));
        store.create_segment(session, segment, &original).unwrap();
        let second = Uuid::new_v4();
        let mut fork = Self::start(session, vec![history[0].clone()]);
        if let LogEntry::AnnotatedSegmentStart { forked_from, .. } = &mut fork {
            *forked_from = Some(session_store::SegmentOrigin {
                segment_id: segment,
                at_turn_index: 0,
            });
        }
        store
            .create_segment(
                session,
                second,
                &[
                    fork,
                    LogEntry::AnnotatedUserInput {
                        ts: 4,
                        segments: vec![],
                        extensions: vec![],
                        history: vec![Self::history(
                            "retained-second-segment",
                            "detached retained original",
                        )],
                    },
                ],
            )
            .unwrap();
        store
            .select_recording_active_segment(session, second)
            .unwrap();
        let guard = store.retention().lock_live(session).unwrap();
        session_store::capture::recording_union_catalog_fs_guarded(
            &self.owner().retained_root(),
            session,
            second,
            Default::default(),
            &guard,
        )
        .unwrap();
        drop(guard);
        let attr = crate::subjektiv::SubjectSessionAttribution::new(
            &self.attr.subject_id,
            &self.source.runtime_id,
            &self.source.worker_id,
            session.to_string(),
        )
        .unwrap();
        subjektiv_journal::bind_host_session(self.api(), attr.clone()).unwrap();
        open_subjektiv_store(self.api())
            .unwrap()
            .session_attribution(&attr.session_id)
            .unwrap()
            .unwrap()
    }
    fn set_retention(&self, disposition: worker_runtime::retention::SessionDisposition) {
        let policy = self
            .api()
            .config_store
            .worker_retention_policy(TEST_WORKSPACE_ID)
            .unwrap()
            .unwrap();
        self.api()
            .config_store
            .update_worker_retention_policy(
                TEST_WORKSPACE_ID,
                &policy.policy_digest,
                &crate::retention::WorkerRetentionPolicyUpdate {
                    policy_id: "explicit-workspace-retention".into(),
                    session_disposition: disposition,
                    metadata_disposition: policy.metadata_disposition,
                    archive_retention: policy.archive_retention,
                    diagnostics_disposition:
                        worker_runtime::retention::DiagnosticsDisposition::Purge,
                    diagnostics_retention_seconds: None,
                },
            )
            .unwrap();
    }
    async fn remove(&self) -> worker::WorkspaceResponse {
        WorkerRemovalService::new(self.api())
            .execute_target_removal(
                self.api().runtime.as_ref(),
                &self.source,
                "remove only after existing recording completes",
                None,
            )
            .await
            .unwrap()
    }
    async fn cleanup_http(
        &self,
        method: &str,
        endpoint: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let token =
            seed_test_owner_api_token(self.api(), &format!("removal-cleanup-{}", Uuid::new_v4()));
        let request = axum::http::Request::builder()
            .method(method)
            .uri(format!(
                "/api/w/{TEST_WORKSPACE_ID}/runtimes/{}/{endpoint}",
                self.source.runtime_id
            ))
            .header(CONTENT_TYPE, "application/json")
            .header("authorization", format!("Bearer {token}"))
            .body(body.map_or_else(Body::empty, |body| {
                Body::from(serde_json::to_vec(&body).unwrap())
            }))
            .unwrap();
        let response = tower::ServiceExt::oneshot(build_router(self.api().clone()), request)
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), MAX_JOURNAL_RESPONSE_BYTES)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }
    async fn cleanup_request(&self) -> Value {
        let (status, plan) = self.cleanup_http("GET", "cleanup-plan", None).await;
        assert_eq!(status, StatusCode::OK, "{plan}");
        let candidate = plan["workers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|candidate| candidate["runtime_worker_id"] == self.source.worker_id)
            .expect("source Worker remains in the current cleanup plan");
        assert_eq!(candidate["action"], "worker_delete");
        assert!(candidate["blocking_reason"].is_null(), "{candidate}");
        json!({
            "expected_plan_digest":plan["digest"],
            "worker_target_ids":[candidate["target_id"]],
            "workdir_target_ids":[],
            "confirm_dirty_discard_target_ids":[],
        })
    }
    async fn cleanup(&self, discard_unrecorded: bool) -> (StatusCode, Value) {
        let mut request = self.cleanup_request().await;
        if discard_unrecorded {
            request["confirm_unrecorded_discard_target_ids"] = request["worker_target_ids"].clone();
        }
        self.cleanup_http("POST", "cleanup-executions", Some(request))
            .await
    }
    fn handoff(&self) -> crate::store::WorkerInputHandoffProgress {
        self.api()
            .config_store
            .get_worker_input_handoff(&self.prepared())
            .unwrap()
            .unwrap()
    }
    fn prepared(&self) -> crate::retention::PreparedWorkerRemoval {
        self.api()
            .config_store
            .recover_worker_removal_execution(TEST_WORKSPACE_ID, &self.source)
            .unwrap()
            .unwrap()
    }
    fn members(&self) -> Vec<crate::store::WorkerInputHandoffMember> {
        self.api()
            .config_store
            .get_worker_input_handoff(&self.prepared())
            .unwrap()
            .unwrap()
            .metadata
            .members
            .unwrap()
    }
    fn assert_held(&self) {
        let store = open_subjektiv_store(self.api()).unwrap();
        assert!(
            !store
                .journal_worker_was_released(
                    &self.attr.subject_id,
                    &self.source.runtime_id,
                    &self.source.worker_id
                )
                .unwrap()
        );
        let key = crate::subjektiv::subject_worker_singleton_key(&self.attr.subject_id).unwrap();
        assert_eq!(
            self.api()
                .store
                .current_worker_singleton_owner(TEST_WORKSPACE_ID, &key)
                .unwrap()
                .unwrap()
                .worker,
            self.source
        );
        assert!(self.api().runtime.worker(&self.source).is_ok());
        assert!(self.root().exists());
        self.assert_no_archive();
    }
    fn assert_no_archive(&self) {
        if let Some(prepared) = self
            .api()
            .config_store
            .recover_worker_removal_execution(TEST_WORKSPACE_ID, &self.source)
            .unwrap()
            && let Some(archive) = &prepared.plan.archive_id
        {
            assert!(
                !self
                    .api()
                    .config
                    .embedded_runtime_store_root
                    .join("archives/workers")
                    .join(archive)
                    .exists(),
                "waiting removal cannot publish a physical archive"
            );
        }
        let store = open_subjektiv_store(self.api()).unwrap();
        for attr in store
            .subject_session_attributions(&self.attr.subject_id)
            .unwrap()
        {
            if attr.worker_id == self.source.worker_id {
                assert!(
                    self.api()
                        .config_store
                        .worker_session_archive(TEST_WORKSPACE_ID, &self.source, &attr.session_id)
                        .unwrap()
                        .is_none()
                );
            }
        }
    }
    fn recording_ids(&self, session: &str) -> Vec<String> {
        self.api()
            .config_store
            .list_session_backend_job_recording_ids(TEST_WORKSPACE_ID, session, None, 100)
            .unwrap()
    }
    fn jobs(&self, session: &str) -> Vec<crate::backend_job::BackendJobRecord> {
        self.api()
            .store
            .list_backend_journal_jobs(TEST_WORKSPACE_ID, session, None, 100)
            .unwrap()
    }
    async fn wait_for_input(&self) {
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let changed = self.model.changed.notified();
                if !self.model.inputs.lock().unwrap().is_empty() {
                    break;
                }
                changed.await;
            }
        })
        .await
        .expect("real Journal Controller reached external model");
    }
    async fn wait_removed(&self) {
        tokio::time::timeout(Duration::from_secs(120), async {
            loop {
                if self
                    .api()
                    .store
                    .get_worker_registry(TEST_WORKSPACE_ID, &self.source)
                    .unwrap()
                    .is_none()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("satisfied recording/effects gates permit the same removal to finish");
        assert!(self.api().runtime.worker(&self.source).is_err());
        assert!(!self.root().exists());
    }
    async fn restart(&mut self) {
        let config = self.api().config.clone();
        shutdown_workspace_feature_storage(self.api())
            .await
            .unwrap();
        if let Some(server) = self.server.take() {
            server.shutdown().await;
        }
        drop(self.api.take().unwrap());
        let listener = tokio::net::TcpListener::bind(
            config
                .backend_base_url
                .as_ref()
                .unwrap()
                .strip_prefix("http://")
                .unwrap(),
        )
        .await
        .unwrap();
        let (api, server) = Self::open(config, listener, self.model.clone()).await;
        self.api = Some(api);
        self.server = Some(server);
    }
}

// Explicitly drive normal recording admission outside the deletion path.
fn record_scope(f: &RemovalFixture, attr: &crate::subjektiv::SubjectSessionAttribution) -> String {
    record_scope_until(f, attr, None)
}

fn record_scope_until(
    f: &RemovalFixture,
    attr: &crate::subjektiv::SubjectSessionAttribution,
    fixed_end: Option<session_store::capture::RecordingPosition>,
) -> String {
    let store = open_subjektiv_store(f.api()).unwrap();
    let host = JournalHostContext::validated_session(&store, attr.clone()).unwrap();
    let mut start = session_store::capture::RecordingPosition::default();
    if let Some(id) = store.journal_for_session(&host).unwrap() {
        let journal = store.read_journal(&host, &id).unwrap();
        start = session_store::capture::RecordingPosition {
            canonical_order: journal.process_order,
            byte_offset: journal.process_byte,
        };
    }
    let (end, chunks) =
        backend_recording_job::capture_scope(start, fixed_end, |order, offset, budget| {
            if attr.session_id == f.attr.session_id {
                return subjektiv_journal::capture_input(f.api(), attr, order, offset, budget);
            }
            // The normal Runtime capture endpoint selects only its primary Session.
            // Seed an existing secondary-session Job from this fixture's real store;
            // the deletion gate, Job execution and checkpointing remain production code.
            let owner = f.owner();
            let session = attr.session_id.parse().unwrap();
            let retention = session_store::retention::SessionRetentionStore::new(
                f.api()
                    .config
                    .embedded_runtime_store_root
                    .join("retention/session-sources"),
            );
            let guard = retention.lock_live(session).unwrap();
            let active = owner
                .retained_bindings()
                .unwrap()
                .into_iter()
                .find(|binding| binding.session_id == session)
                .unwrap()
                .active_segment_id;
            let slice = session_store::capture::capture_recording_slice_fs_guarded(
                &owner.retained_root(),
                session,
                active,
                Default::default(),
                session_store::capture::RecordingPosition {
                    canonical_order: order,
                    byte_offset: offset,
                },
                MAX_JOURNAL_RANGES,
                budget,
                &guard,
            )
            .unwrap();
            Ok(slice.capture)
        })
        .unwrap();
    for chunk in &chunks {
        let ranges = subjektiv::journal::recording::capture_ranges(chunk).unwrap();
        store
            .accept_journal_sources(&host, "explicit test recording request", &ranges)
            .unwrap();
    }
    let id = backend_recording_job::admit(
        f.api(),
        crate::store::BackendJobRecordingScope {
            subject_id: attr.subject_id.clone(),
            session_id: attr.session_id.clone(),
            worker: f.source.clone(),
            binding_id: host.writer_binding_id().unwrap().into(),
            database: f
                .api()
                .feature_storage
                .existing_identity(&f.api().subjektiv_registration)
                .unwrap(),
            start,
            end,
        },
        &chunks,
    )
    .unwrap();
    backend_recording_job::step(f.api(), &id).unwrap();
    id
}

async fn wait_members_recorded(
    f: &RemovalFixture,
    members: &[crate::store::WorkerInputHandoffMember],
) {
    tokio::time::timeout(Duration::from_secs(240), async {
        loop {
            let mut complete = true;
            for member in members {
                if !member.materialized {
                    continue;
                }
                let ids = f
                    .api()
                    .config_store
                    .list_session_backend_job_recording_ids(
                        TEST_WORKSPACE_ID,
                        &member.session_id,
                        None,
                        100,
                    )
                    .unwrap();
                assert!(
                    !ids.is_empty(),
                    "materialized member has explicit recording admission"
                );
                for id in ids {
                    let job = f
                        .api()
                        .store
                        .get_backend_job(TEST_WORKSPACE_ID, &id)
                        .unwrap()
                        .unwrap();
                    assert_ne!(
                        job.state,
                        BackendJobState::Failed,
                        "owning Job failed: {:?}",
                        job.failure_category
                    );
                    complete &= job.state == BackendJobState::Completed;
                }
            }
            if complete {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("finite owning Jobs complete");
    let store = open_subjektiv_store(f.api()).unwrap();
    for member in members {
        if !member.materialized {
            continue;
        }
        let attr = store
            .session_attribution(&member.session_id)
            .unwrap()
            .unwrap();
        let host = JournalHostContext::validated_session(&store, attr).unwrap();
        let id = store.journal_for_session(&host).unwrap().unwrap();
        let journal = store.read_journal(&host, &id).unwrap();
        assert_eq!(
            (journal.process_order, journal.process_byte),
            (member.end.canonical_order, member.end.byte_offset)
        );
        assert!(!store.journal_retention_required(&host).unwrap());
        for job in f.jobs(&member.session_id) {
            assert_eq!(job.state, BackendJobState::Completed);
            assert_job_teardown(f.api(), &job).await;
        }
    }
}

async fn assert_job_teardown(api: &WorkspaceApi, job: &crate::backend_job::BackendJobRecord) {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let attempts = api
                .store
                .list_backend_job_attempts(TEST_WORKSPACE_ID, &job.request.job_id)
                .unwrap();
            if !attempts.is_empty()
                && subjektiv_journal::require_job_effects_ended(api, job).is_ok()
                && attempts.iter().all(|attempt| {
                    api.require_backend_job_attempt_effects_ended(attempt)
                        .is_ok()
                        && attempt.worker_cleanup_state
                            == Some(BackendJobWorkerCleanupState::Completed)
                        && !api
                            .backend_job_recovery
                            .cleanup_owner_ids()
                            .contains(&attempt.attempt_id)
                        && api
                            .config_store
                            .job_result_handling(
                                TEST_WORKSPACE_ID,
                                &attempt.job_id,
                                &attempt.attempt_id,
                            )
                            .unwrap()
                            .is_some_and(|receipt| receipt.state == "completed")
                        && attempt.worker.as_ref().is_none_or(|worker| {
                            api.runtime.worker(worker).is_err()
                                && api
                                    .store
                                    .get_worker_registry(TEST_WORKSPACE_ID, worker)
                                    .unwrap()
                                    .is_none()
                        })
                })
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("real execution, Host callbacks, receiver and cleanup settle");
}

fn assert_waiting(response: &worker::WorkspaceResponse) {
    assert_eq!(
        response.status,
        StatusCode::ACCEPTED.as_u16(),
        "{}",
        response.body
    );
    let body: Value = serde_json::from_str(&response.body).unwrap();
    assert_eq!(body["removed"], false);
}

fn assert_cleanup_waiting(status: StatusCode, body: &Value) {
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["results"].as_array().unwrap().len(), 1, "{body}");
    assert!(
        matches!(
            body["results"][0]["status"].as_str(),
            Some("held" | "waiting")
        ),
        "{body}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn unadmitted_session_tail_blocks_without_copy_or_new_job_and_restart_keeps_operation() {
    let mut f = RemovalFixture::new().await;
    f.set_retention(worker_runtime::retention::SessionDisposition::Purge);
    f.seed_active(vec![RemovalFixture::history(
        "recorded-prefix",
        "already recorded active Session",
    )]);
    let retained = f.seed_retained(vec![RemovalFixture::history(
        "unadmitted-tail",
        "未受付の別Session末尾",
    )]);
    record_scope(&f, &f.attr);
    let prefix = record_scope_until(
        &f,
        &retained,
        Some(session_store::capture::RecordingPosition {
            canonical_order: 1,
            byte_offset: 0,
        }),
    );
    f.wait_for_input().await;
    assert_waiting(&f.remove().await);
    let prepared = f.prepared();
    let members = f.members();
    assert_eq!(members.len(), 2);
    f.model.set(ModelAction::Record);
    let active = members
        .iter()
        .filter(|member| member.session_id == f.attr.session_id)
        .cloned()
        .collect::<Vec<_>>();
    wait_members_recorded(&f, &active).await;
    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let job = f
                .api()
                .store
                .get_backend_job(TEST_WORKSPACE_ID, &prefix)
                .unwrap()
                .unwrap();
            assert_ne!(job.state, BackendJobState::Failed);
            if job.state == BackendJobState::Completed {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("the explicitly admitted prefix completes before retry");
    for job in f.jobs(&retained.session_id) {
        assert_job_teardown(f.api(), &job).await;
    }
    {
        let store = open_subjektiv_store(f.api()).unwrap();
        let host = JournalHostContext::validated_session(&store, retained.clone()).unwrap();
        let id = store.journal_for_session(&host).unwrap().unwrap();
        let journal = store.read_journal(&host, &id).unwrap();
        assert_eq!((journal.process_order, journal.process_byte), (1, 0));
        assert!(
            !store.journal_retention_required(&host).unwrap(),
            "all admitted bytes are reflected, but the fixed Session end includes an unadmitted tail"
        );
    }
    assert_waiting(&f.remove().await);
    assert_eq!(f.jobs(&retained.session_id).len(), 1);
    assert_eq!(f.recording_ids(&retained.session_id), vec![prefix.clone()]);
    assert_eq!(f.jobs(&f.attr.session_id).len(), 1);
    f.assert_held();
    assert!(
        f.api()
            .store
            .list_pending_released_input_handoffs(TEST_WORKSPACE_ID, None, 100)
            .unwrap()
            .is_empty()
    );
    f.restart().await;
    assert_waiting(&f.remove().await);
    assert_eq!(f.prepared().plan.operation_id, prepared.plan.operation_id);
    assert_eq!(
        f.prepared().plan.input_fingerprint,
        prepared.plan.input_fingerprint
    );
    assert_eq!(f.members(), members);
    assert_eq!(f.jobs(&retained.session_id).len(), 1);
    assert_eq!(f.recording_ids(&retained.session_id), vec![prefix]);
    f.assert_held();
    record_scope(&f, &retained);
    wait_members_recorded(&f, &members).await;
    f.remove().await;
    f.wait_removed().await;
    f.assert_no_archive();
    assert_eq!(f.prepared().plan.operation_id, prepared.plan.operation_id);
    assert_eq!(
        f.prepared().plan.session_disposition,
        worker_runtime::retention::SessionDisposition::Purge
    );
    assert_eq!(f.jobs(&retained.session_id).len(), 2);
    assert_eq!(f.recording_ids(&retained.session_id).len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn failed_recording_holds_until_browser_force_and_restart_reuses_saved_approval() {
    let mut f = RemovalFixture::new().await;
    f.set_retention(worker_runtime::retention::SessionDisposition::Purge);
    f.seed_active(vec![RemovalFixture::history(
        "failed",
        "failed recording is not completion",
    )]);
    let conn = rusqlite::Connection::open(&f.api().config.database_path).unwrap();
    conn.execute_batch("CREATE TRIGGER short_journal_deadline AFTER INSERT ON backend_job_attempts WHEN EXISTS(SELECT 1 FROM backend_jobs j WHERE j.workspace_id=NEW.workspace_id AND j.job_id=NEW.job_id AND j.purpose='subjektiv_journal') BEGIN UPDATE backend_job_attempts SET deadline_at=strftime('%Y-%m-%dT%H:%M:%fZ','now','+15 seconds') WHERE workspace_id=NEW.workspace_id AND attempt_id=NEW.attempt_id; END;").unwrap();
    drop(conn);
    let owner = record_scope(&f, &f.attr);
    f.wait_for_input().await;
    assert_waiting(&f.remove().await);
    let operation = f.prepared().plan.operation_id;
    f.assert_held();
    f.model.set(ModelAction::Fail);
    tokio::time::timeout(Duration::from_secs(10), f.model.rejected.notified())
        .await
        .unwrap();
    let failed = tokio::time::timeout(Duration::from_secs(45), async {
        loop {
            let jobs = f.jobs(&f.attr.session_id);
            if let Some(job) = jobs
                .into_iter()
                .find(|job| job.state == BackendJobState::Failed)
            {
                break job;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("real deadline owner fails the original Journal Job");
    assert_job_teardown(f.api(), &failed).await;
    assert_waiting(&f.remove().await);
    subjektiv_journal::resume_removals(f.api()).unwrap();
    f.assert_held();
    assert_eq!(f.prepared().plan.operation_id, operation);
    assert_eq!(f.jobs(&f.attr.session_id).len(), 1);
    assert_eq!(f.recording_ids(&f.attr.session_id), vec![owner.clone()]);
    let host = f
        .api()
        .store
        .get_backend_job(TEST_WORKSPACE_ID, &owner)
        .unwrap()
        .unwrap();
    assert_ne!(host.state, BackendJobState::Completed);
    assert!(failed.load_executable_request().is_ok());

    // Omission is the old Browser request contract, not implicit discard approval.
    let (status, body) = f.cleanup(false).await;
    assert_cleanup_waiting(status, &body);
    let before = f.handoff();
    assert!(!before.metadata.discard_unrecorded);
    let request = f.cleanup_request().await;
    let target = request["worker_target_ids"][0].clone();
    for (case, code) in [
        ("missing", "workspace_cleanup_invalid_discard_confirmation"),
        (
            "unselected",
            "workspace_cleanup_invalid_discard_confirmation",
        ),
        ("stale", "workspace_cleanup_plan_stale"),
    ] {
        let mut invalid = request.clone();
        invalid["confirm_unrecorded_discard_target_ids"] = json!([target.clone()]);
        match case {
            "missing" => {
                invalid["confirm_unrecorded_discard_target_ids"] = json!(["absent-target"]);
            }
            "unselected" => invalid["worker_target_ids"] = json!([]),
            "stale" => invalid["expected_plan_digest"] = json!("stale-plan-digest"),
            _ => unreachable!(),
        }
        let (status, body) = f
            .cleanup_http("POST", "cleanup-executions", Some(invalid))
            .await;
        assert_eq!(
            status,
            if case == "stale" {
                StatusCode::CONFLICT
            } else {
                StatusCode::BAD_REQUEST
            },
            "{case}: {body}"
        );
        assert!(body.to_string().contains(code), "{case}: {body}");
        assert_eq!(
            f.handoff(),
            before,
            "{case} must reject before approval or progress"
        );
        f.assert_held();
    }
    let (journal, subject, memory) = {
        let store = open_subjektiv_store(f.api()).unwrap();
        let host = JournalHostContext::validated_session(&store, f.attr.clone()).unwrap();
        let id = store.journal_for_session(&host).unwrap().unwrap();
        let journal = store.read_journal(&host, &id).unwrap();
        assert_eq!((journal.process_order, journal.process_byte), (0, 0));
        (
            journal,
            store.subject(&f.attr.subject_id).unwrap().unwrap(),
            store.memory_fingerprint(&f.attr.subject_id).unwrap(),
        )
    };
    // Fail the durable release checkpoint after domain abandonment, before any
    // physical retention. Keep approval in AwaitingEffectsEnd across startup so
    // retry must actually bypass failed coverage, not just trust Released metadata.
    // No successful Runtime receipt or recording completion is fabricated.
    let conn = rusqlite::Connection::open(&f.api().config.database_path).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER reject_force_release BEFORE UPDATE ON worker_removal_operations
         WHEN json_extract(NEW.journal_removal_json,'$.discard_unrecorded')=1
          AND json_extract(NEW.journal_removal_json,'$.phase')='released'
         BEGIN SELECT RAISE(ABORT,'injected force release persistence failure'); END;",
    )
    .unwrap();
    drop(conn);
    let (status, body) = f.cleanup(true).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body.to_string()
            .contains("workspace_cleanup_worker_removal_failed"),
        "{body}"
    );
    let approved = f.handoff();
    assert!(approved.metadata.discard_unrecorded);
    assert_eq!(
        approved.metadata.phase,
        crate::store::WorkerInputHandoffPhase::AwaitingEffectsEnd
    );
    assert_eq!(approved.operation_id, operation);
    assert_eq!(approved.input_fingerprint, before.input_fingerprint);
    assert_eq!(approved.metadata.members, before.metadata.members);
    assert!(f.root().exists());
    f.assert_no_archive();
    let conn = rusqlite::Connection::open(&f.api().config.database_path).unwrap();
    conn.execute_batch("DROP TRIGGER reject_force_release; DROP TRIGGER short_journal_deadline;")
        .unwrap();
    drop(conn);
    f.restart().await;
    assert!(f.handoff().metadata.discard_unrecorded);
    assert_eq!(f.prepared().plan.operation_id, operation);
    if f.api()
        .store
        .get_worker_registry(TEST_WORKSPACE_ID, &f.source)
        .unwrap()
        .is_some()
    {
        f.remove().await;
    }
    f.wait_removed().await;
    assert_eq!(f.prepared().plan.operation_id, operation);
    assert!(f.handoff().metadata.discard_unrecorded);
    f.assert_no_archive();
    let jobs = f.jobs(&f.attr.session_id);
    assert_eq!(jobs.len(), 1);
    assert_eq!(f.recording_ids(&f.attr.session_id), vec![owner]);
    let after = &jobs[0];
    assert_eq!(after.state, BackendJobState::Failed);
    assert_eq!(after.failure_category, failed.failure_category);
    assert!(after.load_executable_request().is_ok());
    let store = open_subjektiv_store(f.api()).unwrap();
    let host = JournalHostContext::validated_session(&store, f.attr.clone()).unwrap();
    assert_eq!(store.read_journal(&host, &journal.id).unwrap(), journal);
    assert!(!store.journal_session_erased(&host).unwrap());
    assert!(
        store.journal_retention_required(&host).unwrap(),
        "discard approval must not claim that admitted bytes were recorded"
    );
    assert_eq!(store.subject(&f.attr.subject_id).unwrap().unwrap(), subject);
    assert_eq!(
        store.memory_fingerprint(&f.attr.subject_id).unwrap(),
        memory
    );
    assert!(
        store
            .journal_worker_was_released(
                &f.attr.subject_id,
                &f.source.runtime_id,
                &f.source.worker_id,
            )
            .unwrap()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn full_checkpoint_without_ended_job_effects_blocks_then_uses_workspace_retention() {
    for disposition in [
        worker_runtime::retention::SessionDisposition::Purge,
        worker_runtime::retention::SessionDisposition::Archive,
    ] {
        let f = RemovalFixture::new().await;
        f.set_retention(disposition);
        f.seed_active(vec![RemovalFixture::history(
            "checkpoint",
            "checkpoint is not execution teardown",
        )]);
        record_scope(&f, &f.attr);
        f.wait_for_input().await;
        assert_waiting(&f.remove().await);
        let prepared = f.prepared();
        let members = f.members();
        let cleanup = CleanupPause(Arc::new(tokio::sync::Semaphore::new(0)));
        *f.api()
            .backend_job_recovery
            .cleanup_after_claim
            .lock()
            .unwrap() = Some(cleanup.0.clone());
        f.model.set(ModelAction::Record);
        tokio::time::timeout(
            Duration::from_secs(30),
            f.api()
                .backend_job_recovery
                .cleanup_claimed_writer
                .notified(),
        )
        .await
        .expect("real cleanup owns its writer before execution/Host teardown");
        let store = open_subjektiv_store(f.api()).unwrap();
        let host = JournalHostContext::validated_session(&store, f.attr.clone()).unwrap();
        let id = store.journal_for_session(&host).unwrap().unwrap();
        let journal = store.read_journal(&host, &id).unwrap();
        assert_eq!(
            (journal.process_order, journal.process_byte),
            (members[0].end.canonical_order, members[0].end.byte_offset)
        );
        assert!(!store.journal_retention_required(&host).unwrap());
        assert!(
            f.jobs(&f.attr.session_id)
                .iter()
                .any(|job| subjektiv_journal::require_job_effects_ended(f.api(), job).is_err())
        );
        assert_waiting(&f.remove().await);
        f.assert_held();
        *f.api()
            .backend_job_recovery
            .cleanup_after_claim
            .lock()
            .unwrap() = None;
        drop(cleanup);
        wait_members_recorded(&f, &members).await;
        f.remove().await;
        f.wait_removed().await;
        assert_eq!(f.prepared().plan.operation_id, prepared.plan.operation_id);
        assert_eq!(f.prepared().plan.session_disposition, disposition);
        let archive = f
            .api()
            .config_store
            .worker_session_archive(TEST_WORKSPACE_ID, &f.source, &f.attr.session_id)
            .unwrap();
        assert_eq!(
            archive.is_some(),
            disposition == worker_runtime::retention::SessionDisposition::Archive
        );
        assert_eq!(
            f.jobs(&f.attr.session_id).len(),
            1,
            "Remove cannot admit a replacement"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn browser_force_rechecks_legacy_released_intent_and_waits_for_real_job_cleanup() {
    let f = RemovalFixture::new().await;
    f.set_retention(worker_runtime::retention::SessionDisposition::Purge);
    f.seed_active(vec![RemovalFixture::history(
        "force-effects",
        "force is not proof of execution or Host teardown",
    )]);
    let conn = rusqlite::Connection::open(&f.api().config.database_path).unwrap();
    conn.execute_batch("CREATE TRIGGER short_journal_deadline AFTER INSERT ON backend_job_attempts WHEN EXISTS(SELECT 1 FROM backend_jobs j WHERE j.workspace_id=NEW.workspace_id AND j.job_id=NEW.job_id AND j.purpose='subjektiv_journal') BEGIN UPDATE backend_job_attempts SET deadline_at=strftime('%Y-%m-%dT%H:%M:%fZ','now','+15 seconds') WHERE workspace_id=NEW.workspace_id AND attempt_id=NEW.attempt_id; END;").unwrap();
    drop(conn);
    let recording = record_scope(&f, &f.attr);
    f.wait_for_input().await;
    assert_waiting(&f.remove().await);
    let prepared = f.prepared();
    let members = f.members();

    // Saved legacy metadata may say Released without the new approval field.
    // Change only that old parent metadata: the real frozen Runtime scope,
    // running Job and its incomplete cleanup evidence remain untouched.
    let conn = rusqlite::Connection::open(&f.api().config.database_path).unwrap();
    assert_eq!(
        conn.execute(
            "UPDATE worker_removal_operations
             SET journal_removal_json=json_remove(
                 json_set(journal_removal_json,'$.phase','released','$.cause',NULL),
                 '$.discard_unrecorded')
             WHERE workspace_id=?1 AND operation_id=?2",
            rusqlite::params![TEST_WORKSPACE_ID, prepared.plan.operation_id],
        )
        .unwrap(),
        1
    );
    drop(conn);
    let legacy = f.handoff();
    assert_eq!(
        legacy.metadata.phase,
        crate::store::WorkerInputHandoffPhase::Released
    );
    assert!(!legacy.metadata.discard_unrecorded);
    let jobs = f.jobs(&f.attr.session_id);
    assert!(jobs.iter().any(|job| job.state == BackendJobState::Pending));
    let (status, body) = f.cleanup(true).await;
    assert_cleanup_waiting(status, &body);
    let approved = f.handoff();
    assert!(approved.metadata.discard_unrecorded);
    assert_eq!(
        approved.metadata.phase,
        crate::store::WorkerInputHandoffPhase::AwaitingEffectsEnd
    );
    assert_eq!(approved.operation_id, prepared.plan.operation_id);
    assert_eq!(approved.input_fingerprint, prepared.plan.input_fingerprint);
    assert_eq!(approved.metadata.members.as_ref().unwrap(), &members);
    f.assert_held();

    let cleanup = CleanupPause(Arc::new(tokio::sync::Semaphore::new(0)));
    *f.api()
        .backend_job_recovery
        .cleanup_after_claim
        .lock()
        .unwrap() = Some(cleanup.0.clone());
    f.model.set(ModelAction::RejectWrite);
    tokio::time::timeout(Duration::from_secs(10), f.model.rejected.notified())
        .await
        .expect("the old live Job observes its recording write denied after approval");
    tokio::time::timeout(
        Duration::from_secs(30),
        f.api()
            .backend_job_recovery
            .cleanup_claimed_writer
            .notified(),
    )
    .await
    .expect("real Job cleanup pauses before its effects are confirmed ended");
    let journal = {
        let store = open_subjektiv_store(f.api()).unwrap();
        let host = JournalHostContext::validated_session(&store, f.attr.clone()).unwrap();
        let id = store.journal_for_session(&host).unwrap().unwrap();
        store.read_journal(&host, &id).unwrap()
    };
    assert_eq!(
        (journal.process_order, journal.process_byte),
        (0, 0),
        "discard approval must fence new recording rather than completing coverage"
    );
    assert!(
        f.jobs(&f.attr.session_id)
            .iter()
            .any(|job| { subjektiv_journal::require_job_effects_ended(f.api(), job).is_err() })
    );
    assert_waiting(&f.remove().await);
    let (status, body) = f.cleanup(false).await;
    assert_cleanup_waiting(status, &body);
    assert!(f.handoff().metadata.discard_unrecorded);
    f.assert_held();
    *f.api()
        .backend_job_recovery
        .cleanup_after_claim
        .lock()
        .unwrap() = None;
    drop(cleanup);
    let job = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Some(job) = f
                .jobs(&f.attr.session_id)
                .into_iter()
                .find(|job| job.state == BackendJobState::Failed)
            {
                break job;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("failed attempt settles after real cleanup ends");
    assert_job_teardown(f.api(), &job).await;
    f.remove().await;
    f.wait_removed().await;
    assert_eq!(f.prepared().plan.operation_id, prepared.plan.operation_id);
    assert!(f.handoff().metadata.discard_unrecorded);
    assert_eq!(f.jobs(&f.attr.session_id).len(), 1);
    assert_eq!(f.recording_ids(&f.attr.session_id), vec![recording]);
    f.assert_no_archive();
    let store = open_subjektiv_store(f.api()).unwrap();
    let host = JournalHostContext::validated_session(&store, f.attr.clone()).unwrap();
    assert_eq!(store.read_journal(&host, &journal.id).unwrap(), journal);
    assert!(!store.journal_session_erased(&host).unwrap());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn explicit_source_erasure_purges_without_recording_or_archive() {
    let f = RemovalFixture::new().await;
    f.seed_active(vec![RemovalFixture::history(
        "erase",
        "explicitly erased, not recorded",
    )]);
    f.api()
        .erase_subjektiv_journal_session(&f.attr.session_id, "explicit-source-erase-before-remove")
        .unwrap();
    let response = f.remove().await;
    assert_eq!(
        response.status,
        StatusCode::OK.as_u16(),
        "{}",
        response.body
    );
    f.wait_removed().await;
    f.assert_no_archive();
    assert!(f.jobs(&f.attr.session_id).is_empty());
    assert!(f.recording_ids(&f.attr.session_id).is_empty());
    assert!(f.model.inputs.lock().unwrap().is_empty());
    assert_eq!(
        f.prepared().plan.session_disposition,
        worker_runtime::retention::SessionDisposition::Purge
    );
    assert!(subjektiv_journal::bind_host_session(f.api(), f.attr.clone()).is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn non_subject_worker_removes_without_journal_recording_gate() {
    let f = RemovalFixture::new().await;
    let Json(created) = create_workspace_worker_as_owner(
        State(f.api().clone()),
        HeaderMap::new(),
        Json(CreateWorkspaceWorkerRequest {
            runtime_id: EMBEDDED_WORKER_RUNTIME_ID.into(),
            display_name: "plain-nonjournal-source".into(),
            singleton_key: None,
            profile: Some("builtin:companion".into()),
            initial_submit: vec![],
            workdir_attachments: vec![],
            feature_connections: Default::default(),
            control_operation_id: Some(uuid::Uuid::now_v7().to_string()),
            authorization: server_api::launch_policy::WorkerCreationAuthorization::Assignment {
                assignment: None,
            },
        }),
    )
    .await
    .unwrap();
    let plain = RuntimeWorkerRef::new(created.runtime_id, created.worker_id);
    RemovalFixture::stop_body(f.api(), &plain).await;
    let response = WorkerRemovalService::new(f.api())
        .execute_target_removal(
            f.api().runtime.as_ref(),
            &plain,
            "non-Subject removal needs no Journal completion",
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        response.status,
        StatusCode::OK.as_u16(),
        "{}",
        response.body
    );
    assert!(f.api().runtime.worker(&plain).is_err());
    assert!(
        f.api()
            .store
            .get_worker_registry(TEST_WORKSPACE_ID, &plain)
            .unwrap()
            .is_none()
    );
    assert!(f.model.inputs.lock().unwrap().is_empty());
}

async fn browser_recording(f: &RemovalFixture) -> Value {
    let token = seed_test_owner_api_token(
        f.api(),
        &format!("recording-observation-{}", Uuid::new_v4()),
    );
    let request = axum::http::Request::builder()
        .method("POST")
        .uri(format!(
            "/api/w/{TEST_WORKSPACE_ID}/subjektiv/subjects/{}/journal-browser",
            f.attr.subject_id
        ))
        .header(CONTENT_TYPE, "application/json")
        .header("authorization", format!("Bearer {token}"))
        .body(Body::from(
            r#"{"action":"sessions","after":null,"limit":32}"#,
        ))
        .unwrap();
    let response = tower::ServiceExt::oneshot(build_router(f.api().clone()), request)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), MAX_JOURNAL_RESPONSE_BYTES)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    body["value"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["journal"]["source_session_id"] == f.attr.session_id)
        .expect("recorded Session remains browseable")["input_handoff"]
        .clone()
}
