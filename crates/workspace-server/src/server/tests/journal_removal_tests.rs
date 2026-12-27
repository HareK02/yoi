//! Server Remove → real Runtime freeze/archive → retained recording handoff and
//! producer release, independently of real Journal Job checkpoint/termination/cleanup.
//! Only the external model is scripted. Historical Sessions use owned Store producers
//! and the normal attribution API; no termination proof or removal receipt is fabricated.
//! Runs in the normal workspace-server lib suite with isolated loopback HTTP and DB/files.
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
    RecordFirstPrefix,
    PartialThenHold,
    Fail,
    RejectWrite,
}

#[derive(Clone)]
struct RemovalModel {
    action: watch::Sender<ModelAction>,
    inputs: Arc<Mutex<Vec<(String, subjektiv::journal::recording::JournalInput)>>>,
    attempt_inputs: Arc<Mutex<Vec<(String, subjektiv::journal::recording::JournalInput)>>>,
    partial_checkpoint: Arc<tokio::sync::Notify>,
    rejected: Arc<tokio::sync::Notify>,
    changed: Arc<tokio::sync::Notify>,
    source_release: watch::Sender<bool>,
    source_requests: Arc<Mutex<Vec<Request>>>,
    source_changed: Arc<tokio::sync::Notify>,
}
impl RemovalModel {
    fn new() -> Self {
        let (action, _) = watch::channel(ModelAction::Hold);
        let (source_release, _) = watch::channel(false);
        Self {
            action,
            inputs: Arc::default(),
            attempt_inputs: Arc::default(),
            partial_checkpoint: Arc::default(),
            rejected: Arc::default(),
            changed: Arc::default(),
            source_release,
            source_requests: Arc::default(),
            source_changed: Arc::default(),
        }
    }
    fn set(&self, action: ModelAction) {
        self.action.send_replace(action);
    }
    fn respond(
        request: &Request,
        input: &subjektiv::journal::recording::JournalInput,
        partial: bool,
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
        // Retry input is immutable, but only its still-unreflected suffix may
        // advance this attempt. Derive it from the actual saved state response.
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
        let mut selected = input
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
        if partial {
            assert!(selected.len() >= 2);
            selected.truncate(1);
        }
        let generation = result("state")
            .and_then(|state| state["value"]["generation_id"].as_str().map(str::to_owned));
        let (tool, id, value) = if result("checkpoint").is_some() {
            ("SubmitBackendJobResult", "submit", json!({"result":{}}))
        } else if let Some(position) = result("position") {
            (
                "CheckpointJournal",
                "checkpoint",
                json!({
                    "request_id":format!("checkpoint:{}", generation.as_ref().unwrap()), "expected_state":position["value"]["state_token"],
                    "action":{"action":"checkpoint","record_operation_ids":[format!("record:{}", generation.as_ref().unwrap())]},
                    "covered_ranges":selected,
                }),
            )
        } else if let Some(record) = result("record") {
            (
                "UpdateJournalPosition",
                "position",
                json!({
                    "request_id":format!("position:{}", generation.as_ref().unwrap()), "expected_state":record["value"]["state_token"],
                    "action":{"action":"update_position","current_position":"Saved original history; no work outcome inferred"},
                    "covered_ranges":[],
                }),
            )
        } else if let Some(state) = result("state") {
            (
                "ConfirmJournalUnchanged",
                "record",
                json!({
                    "request_id":format!("record:{}", generation.as_ref().unwrap()), "expected_state":state["value"]["current_journal"]["state_token"],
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
            let text = request
                .items
                .iter()
                .filter_map(Item::as_text)
                .find_map(|text| {
                    text.lines()
                        .find_map(|line| line.strip_prefix("input_json: "))
                })
                .unwrap();
            let input = subjektiv::journal::recording::JournalInput::decode(
                &serde_json::from_str(text).unwrap(),
            )
            .unwrap();
            let job = request
                .items
                .iter()
                .filter_map(Item::as_text)
                .find_map(|text| text.lines().find_map(|line| line.strip_prefix("job_id: ")))
                .unwrap()
                .to_owned();
            let first_prefix = {
                let mut inputs = self.inputs.lock().unwrap();
                if !inputs.iter().any(|(id, _)| *id == job) {
                    inputs.push((job.clone(), input.clone()));
                }
                inputs.first().is_some_and(|(id, _)| *id == job)
            };
            let attempt = request
                .items
                .iter()
                .filter_map(Item::as_text)
                .find_map(|text| {
                    text.lines()
                        .find_map(|line| line.strip_prefix("attempt_id: "))
                })
                .unwrap()
                .to_owned();
            {
                let mut inputs = self.attempt_inputs.lock().unwrap();
                if !inputs.iter().any(|(id, _)| *id == attempt) {
                    inputs.push((attempt, input.clone()));
                }
            }
            self.changed.notify_waiters();
            let mut action = self.action.subscribe();
            let checkpoint_returned = request.items.iter().any(|item|
                matches!(item, Item::ToolResult { call_id, is_error: false, .. } if call_id == "checkpoint"));
            loop {
                let current = *action.borrow_and_update();
                if current == ModelAction::PartialThenHold && checkpoint_returned {
                    self.partial_checkpoint.notify_one();
                } else if current != ModelAction::Hold
                    && (current != ModelAction::RecordFirstPrefix || first_prefix)
                {
                    break;
                }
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
            let partial = *action.borrow() == ModelAction::PartialThenHold;
            Self::respond(&request, &input, partial)
        } else {
            // Original turns are genuinely pending at the external model boundary.
            // Memory Jobs keep their production startup/completion path unchanged.
            if !request.tools.iter().any(|tool| {
                tool.name == "SubmitBackendJobResult" || tool.name == "SubmitMemorySurface"
            }) {
                self.source_requests.lock().unwrap().push(request.clone());
                self.source_changed.notify_waiters();
                let mut release = self.source_release.subscribe();
                while !*release.borrow_and_update() {
                    release.changed().await.unwrap();
                }
            }
            let submitted = request.items.iter().any(|item| {
                matches!(item,
                Item::ToolResult { call_id, is_error: false, .. } if call_id == "memory")
            });
            if submitted
                || !request.tools.iter().any(|tool| {
                    tool.name == "SubmitBackendJobResult" || tool.name == "SubmitMemorySurface"
                })
            {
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

// Join the HTTP service and its accepted connections on a normal fixture restart.
// Aborting only Serve's accept loop can leave Router/API clones in connection tasks.
struct RemovalServer {
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<()>,
}
impl RemovalServer {
    async fn shutdown(mut self) {
        let _ = self.shutdown.take().unwrap().send(());
        tokio::time::timeout(Duration::from_secs(10), &mut self.task)
            .await
            .expect("fixture HTTP connections must drain before Runtime reopen")
            .expect("fixture HTTP server joins cleanly");
    }
}
impl Drop for RemovalServer {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        // Failure-path cleanup only; never used as Journal termination evidence.
        self.task.abort();
    }
}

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
        // Reuse only the verified pristine schema for initial setup. A restart
        // must still validate the persisted database through production startup.
        let preparation = if config.database_path.exists() {
            WorkspaceDatabasePreparation::Startup
        } else {
            WorkspaceDatabasePreparation::PreparedFixture(
                crate::store::FixtureCatalog::new(&config.database_path).unwrap(),
            )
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
        session: session_store::SessionId,
        history: Vec<session_store::LoggedHistoryEntry>,
    ) -> LogEntry {
        LogEntry::AnnotatedSegmentStart {
            ts: 1,
            session_id: session,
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
    ) -> (crate::subjektiv::SubjectSessionAttribution, Uuid) {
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
        // Fork the seed prefix; a new original is appended, not forged into the
        // inherited seed (which must exactly match its parent projection).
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
        .expect("retained producer fixture has a complete committed lineage");
        drop(guard);
        let attr = crate::subjektiv::SubjectSessionAttribution::new(
            &self.attr.subject_id,
            &self.source.runtime_id,
            &self.source.worker_id,
            session.to_string(),
        )
        .unwrap();
        subjektiv_journal::bind_host_session(self.api(), attr.clone()).unwrap();
        let saved = open_subjektiv_store(self.api())
            .unwrap()
            .session_attribution(&attr.session_id)
            .unwrap()
            .unwrap();
        (saved, segment)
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
                "preserve all saved originals and hand off recording before removal",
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
        self.cleanup_http_with_token(method, endpoint, body, &token)
            .await
    }
    async fn cleanup_http_with_token(
        &self,
        method: &str,
        endpoint: &str,
        body: Option<Value>,
        token: &str,
    ) -> (StatusCode, Value) {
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
        assert!(
            self.api()
                .config_store
                .worker_session_archive(TEST_WORKSPACE_ID, &self.source, &self.attr.session_id)
                .unwrap()
                .is_none()
        );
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
        // Require physical removal and the independent catalog commit.
        tokio::time::timeout(Duration::from_secs(120), async {
            loop {
                if self.api()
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
        .unwrap_or_else(|_| {
            let progress = self.api().config_store.get_worker_input_handoff(&self.prepared()).unwrap();
            let mut sessions = vec![self.attr.session_id.clone()];
            if let Some(members) = progress.as_ref().and_then(|progress| progress.metadata.members.as_ref()) {
                sessions.extend(members.iter().map(|member| member.session_id.clone()));
            }
            sessions.sort();
            sessions.dedup();
            let jobs = sessions.iter().flat_map(|session| self.api()
                .store
                .list_backend_journal_jobs(TEST_WORKSPACE_ID, session, None, 100)
                .unwrap()).collect::<Vec<_>>();
            // Never Debug a Job record: its immutable request contains source bodies.
            let states = jobs.iter().map(|job| (
                &job.request.job_id,
                &job.state,
                job.current_attempt,
                &job.failure_category,
                &job.failure_detail,
                &job.input_disposition,
            )).collect::<Vec<_>>();
            let attempts = jobs.iter().map(|job| {
                self.api().store.get_backend_job_attempt(
                    TEST_WORKSPACE_ID,
                    &job.request.job_id,
                    &crate::backend_job::attempt_id(&job.request.job_id, job.current_attempt),
                ).unwrap().map(|attempt| (
                    attempt.attempt_id,
                    attempt.state,
                    attempt.worker,
                    attempt.failure_category,
                    attempt.worker_cleanup_state,
                    attempt.worker_cleanup_failure_category,
                ))
            }).collect::<Vec<_>>();
            panic!(
                "autonomous removal stalled: plan={:?}; progress={:?}; job_states={states:?}; attempts={attempts:?}",
                self.prepared(),
                progress.as_ref().map(|progress| (&progress.metadata.phase, &progress.metadata.cause)),
            )
        });
        assert!(self.api().runtime.worker(&self.source).is_err());
        assert!(!self.root().exists());
    }
    async fn wait_recorded(&self) {
        wait_members_recorded(self, &self.members()).await;
    }
    async fn restart(&mut self) {
        // Reopen at a persisted boundary, with no live original Controller. This is
        // logical Server/Runtime restart, not a claim of arbitrary process-crash safety.
        let config = self.api().config.clone();
        shutdown_workspace_feature_storage(self.api())
            .await
            .unwrap();
        if let Some(server) = self.server.take() {
            server.shutdown().await;
        }
        // The old API owns the Runtime's exclusive filesystem lock. Closing feature
        // storage alone does not release it; actually drop it before opening another.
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
    // Admission starts the production recovery owner. A direct step here would
    // race that owner and could authorize against a stale recording-input row.
    id
}

fn prepare_recording_owner_query(conn: &rusqlite::Connection) -> rusqlite::Statement<'_> {
    conn.prepare("SELECT job_id FROM backend_job_recording_inputs WHERE workspace_id=?1 AND json_extract(scope_json,'$.session_id')=?2").unwrap()
}

fn recording_owner_ids(statement: &mut rusqlite::Statement<'_>, session_id: &str) -> Vec<String> {
    // Collect and drop Rows before yielding; retain the query plan, not its snapshot or result.
    statement
        .query_map(rusqlite::params![TEST_WORKSPACE_ID, session_id], |row| {
            row.get(0)
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
}

#[test]
fn reused_recording_owner_query_observes_committed_insertions_and_removals() {
    // This is the real SQLite projection boundary, not Job completion/cleanup evidence.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("owners.sqlite3");
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch("CREATE TABLE backend_job_recording_inputs (workspace_id TEXT NOT NULL, scope_json TEXT NOT NULL, job_id TEXT NOT NULL)").unwrap();
    let mut writer = rusqlite::Connection::open(&path).unwrap();
    writer.busy_timeout(Duration::from_millis(100)).unwrap();
    writer
        .execute(
            "INSERT INTO backend_job_recording_inputs VALUES (?1, ?2, 'first')",
            rusqlite::params![
                TEST_WORKSPACE_ID,
                json!({"session_id":"selected"}).to_string()
            ],
        )
        .unwrap();
    let mut statement = prepare_recording_owner_query(&conn);
    assert_eq!(
        recording_owner_ids(&mut statement, "selected"),
        vec!["first"]
    );
    assert!(conn.is_autocommit());
    let tx = writer.transaction().unwrap();
    for (workspace, session, job) in [
        (TEST_WORKSPACE_ID, "selected", "later"),
        (TEST_WORKSPACE_ID, "other", "other-session"),
        ("other-workspace", "selected", "other-workspace"),
    ] {
        tx.execute(
            "INSERT INTO backend_job_recording_inputs VALUES (?1, ?2, ?3)",
            rusqlite::params![workspace, json!({"session_id":session}).to_string(), job],
        )
        .unwrap();
    }
    tx.commit()
        .expect("an idle reused query must not pin a reader lock");
    let mut ids = recording_owner_ids(&mut statement, "selected");
    ids.sort();
    assert_eq!(ids, vec!["first", "later"]);
    assert_eq!(
        recording_owner_ids(&mut statement, "other"),
        vec!["other-session"]
    );
    writer
        .execute(
            "DELETE FROM backend_job_recording_inputs WHERE job_id='first'",
            [],
        )
        .unwrap();
    assert_eq!(
        recording_owner_ids(&mut statement, "selected"),
        vec!["later"]
    );
    assert!(conn.is_autocommit());
}

fn recording_job_completed(
    state: BackendJobState,
    failure: (&Option<String>, &Option<String>),
) -> bool {
    assert_ne!(
        state,
        BackendJobState::Failed,
        "owning Job failed: {failure:?}"
    );
    state == BackendJobState::Completed
}

#[test]
#[should_panic(expected = "owning Job failed")]
fn recording_wait_rejects_failed_owner_even_after_unfinished_owner() {
    let mut complete = true;
    for (state, category, detail) in [
        (BackendJobState::Pending, None, None),
        (
            BackendJobState::Failed,
            Some("recording_failed".into()),
            Some("retained for diagnosis".into()),
        ),
    ] {
        complete &= recording_job_completed(state, (&category, &detail));
    }
    assert!(!complete);
}

#[test]
fn recording_wait_requires_all_owners_completed_not_pending_cleanup() {
    let complete = |states: &[BackendJobState]| {
        states.iter().fold(true, |complete, &state| {
            // As in the wait, inspect every owner rather than short-circuiting its failure guard.
            recording_job_completed(state, (&None, &None)) & complete
        })
    };
    assert!(complete(&[BackendJobState::Completed]));
    assert!(!complete(&[
        BackendJobState::Completed,
        BackendJobState::Pending
    ]));
    assert!(!complete(&[
        BackendJobState::Completed,
        BackendJobState::Finalizing
    ]));
    assert!(complete(&[
        BackendJobState::Completed,
        BackendJobState::Completed
    ]));
}

/// Observe the owning finite Jobs and the real checkpoint/Worker cleanup fences.
/// A terminal input handoff alone is deliberately insufficient for this wait.
async fn wait_members_recorded(
    f: &RemovalFixture,
    members: &[crate::store::WorkerInputHandoffMember],
) {
    tokio::time::timeout(Duration::from_secs(240), async {
        let conn = rusqlite::Connection::open(&f.api().config.database_path).unwrap();
        let mut statement = prepare_recording_owner_query(&conn);
        loop {
            let mut complete = true;
            for member in members
                .iter()
                .filter(|member| member.materialized && member.end.canonical_order != 0)
            {
                let ids = recording_owner_ids(&mut statement, &member.session_id);
                assert!(
                    !ids.is_empty(),
                    "each frozen member must have a finite owning Job"
                );
                for id in ids {
                    let job = f
                        .api()
                        .store
                        .get_backend_job(TEST_WORKSPACE_ID, &id)
                        .unwrap()
                        .unwrap();
                    complete &= recording_job_completed(
                        job.state,
                        (&job.failure_category, &job.failure_detail),
                    );
                }
            }
            if complete {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("finite owning Jobs complete, independently of handoff admission");
    let store = open_subjektiv_store(f.api()).unwrap();
    for member in members {
        if !member.materialized || member.end.canonical_order == 0 {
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
        let jobs = f.jobs(&member.session_id);
        for job in jobs {
            assert_eq!(job.state, BackendJobState::Completed);
            assert_job_teardown(f.api(), &job).await;
        }
    }
}

fn assert_no_active_journal_generation(api: &WorkspaceApi, journal_id: &str) {
    let identity = api
        .feature_storage
        .existing_identity(&api.subjektiv_registration)
        .unwrap();
    let database = api
        .feature_storage
        .open_existing(&api.subjektiv_registration, &identity)
        .unwrap();
    let active = database
        .try_with_connection(|conn| {
            Ok::<bool, feature_storage::FeatureStorageError>(conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM journal_generations WHERE journal_id=?1 AND active=1)",
                [journal_id],
                |row| row.get(0),
            )?)
        })
        .unwrap();
    assert!(!active, "ended Job must relinquish Journal write ownership");
}

async fn assert_job_teardown(api: &WorkspaceApi, job: &crate::backend_job::BackendJobRecord) {
    // These independent owners may finish after the immutable execution result.
    // Observe them without driving recovery or manufacturing completion evidence.
    for phase in ["execution", "receiver", "administrative removal"] {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            let attempts = api
                .store
                .list_backend_job_attempts(TEST_WORKSPACE_ID, &job.request.job_id)
                .unwrap();
            assert!(!attempts.is_empty());
            let ready = match phase {
                "execution" => {
                    subjektiv_journal::require_job_effects_ended(api, job).is_ok()
                        && attempts.iter().all(|attempt| {
                            api.require_backend_job_attempt_effects_ended(attempt)
                                .is_ok()
                        })
                }
                "receiver" => attempts.iter().all(|attempt| {
                    api.config_store
                        .job_result_handling(
                            TEST_WORKSPACE_ID,
                            &attempt.job_id,
                            &attempt.attempt_id,
                        )
                        .unwrap()
                        .is_some_and(|receipt| receipt.state == "completed")
                }),
                _ => attempts.iter().all(|attempt| {
                    attempt.worker_cleanup_state == Some(BackendJobWorkerCleanupState::Completed)
                        && !api
                            .backend_job_recovery
                            .cleanup_owner_ids()
                            .contains(&attempt.attempt_id)
                        && attempt.worker.as_ref().is_none_or(|worker| {
                            api.runtime.worker(worker).is_err()
                                && api
                                    .store
                                    .get_worker_registry(TEST_WORKSPACE_ID, worker)
                                    .unwrap()
                                    .is_none()
                        })
                }),
            };
            if ready {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                let observations = attempts
                    .iter()
                    .map(|attempt| {
                        let removal = attempt
                            .worker
                            .as_ref()
                            .and_then(|worker| {
                                api.config_store
                                    .recover_worker_removal_execution(TEST_WORKSPACE_ID, worker)
                                    .unwrap()
                            })
                            .map(|saved| (saved.plan.operation_id, saved.plan.state));
                        (
                            attempt.attempt_id.clone(),
                            attempt.state,
                            attempt.worker_cleanup_state,
                            api.config_store
                                .job_result_handling(
                                    TEST_WORKSPACE_ID,
                                    &attempt.job_id,
                                    &attempt.attempt_id,
                                )
                                .unwrap(),
                            removal,
                        )
                    })
                    .collect::<Vec<_>>();
                panic!(
                    "{phase} did not settle for Job {}; exact attempts/receipts/removal operations={observations:?}; cleanup owners={:?}",
                    job.request.job_id,
                    api.backend_job_recovery.cleanup_owner_ids()
                );
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
    let received = api
        .store
        .get_backend_job(TEST_WORKSPACE_ID, &job.request.job_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        received.result, job.result,
        "receivers and removal cannot rewrite the execution result"
    );
    assert_eq!(received.failure_detail, job.failure_detail);
    if received.state == BackendJobState::Completed {
        assert_ne!(
            received.input_disposition,
            crate::backend_job::JobInputDisposition::Available,
            "the completed Journal receiver retires its input before its receipt completes"
        );
    }
    subjektiv_journal::require_job_effects_ended(api, job).unwrap();
    let attempts = api
        .store
        .list_backend_job_attempts(TEST_WORKSPACE_ID, &job.request.job_id)
        .unwrap();
    assert!(!attempts.is_empty());
    for attempt in attempts {
        assert_eq!(
            attempt.worker_cleanup_state,
            Some(BackendJobWorkerCleanupState::Completed)
        );
        api.require_backend_job_attempt_effects_ended(&attempt)
            .unwrap();
        if let Some(worker) = attempt.worker {
            assert!(api.runtime.worker(&worker).is_err());
            assert!(
                api.store
                    .get_worker_registry(TEST_WORKSPACE_ID, &worker)
                    .unwrap()
                    .is_none()
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn recovery_holds_stale_or_ambiguous_intents_without_blocking_independent_removal() {
    for ambiguous in [false, true] {
        let f = RemovalFixture::new().await;
        f.seed_active(vec![RemovalFixture::history(
            "independent",
            "saved before notification",
        )]);
        let subjects = open_subjektiv_store(f.api()).unwrap();
        let subject_a = create_journal_subject_as_owner(f.api(), "held-independent-body").await;
        let a = RemovalFixture::create_body(f.api(), &subject_a.id, false).await;
        RemovalFixture::stop_body(f.api(), &a).await;
        let plan = |worker: &RuntimeWorkerRef| {
            let inventory = f.api().runtime.worker_retention_inventory(worker).unwrap();
            f.api()
                .config_store
                .plan_worker_removal(
                    &crate::retention::WorkerRemovalPlanRequest {
                        workspace_id: TEST_WORKSPACE_ID.into(),
                        worker: worker.clone(),
                        reason: "saved removal intent before Journal initialization".into(),
                        journal_erasure: None,
                    },
                    &inventory,
                )
                .unwrap()
        };
        let first_a = plan(&a);
        let mut registry = f
            .api()
            .store
            .get_worker_registry(TEST_WORKSPACE_ID, &a)
            .unwrap()
            .unwrap();
        registry.updated_at = "changed-after-plan".into();
        f.api().store.upsert_worker_registry(&registry).unwrap();
        if ambiguous {
            assert_ne!(plan(&a).operation_id, first_a.operation_id);
        }
        record_scope(&f, &f.attr);
        let b = plan(&f.source);
        let a_rows = || {
            f.api().config_store.with_conn(|conn| {
                conn.prepare("SELECT operation_id,state,journal_removal_json FROM worker_removal_operations WHERE worker_id=?1 ORDER BY operation_id")?
                    .query_map([&a.worker_id], |row| Ok((row.get::<_,String>(0)?, row.get::<_,String>(1)?, row.get::<_,Option<String>>(2)?)))?
                    .collect::<rusqlite::Result<Vec<_>>>().map_err(crate::Error::from)
            }).unwrap()
        };
        let held_before = a_rows();
        assert!(
            held_before
                .iter()
                .all(|(_, state, metadata)| state == "planned" && metadata.is_none())
        );
        f.model.set(ModelAction::Record);
        // Same startup/reconnect entry as production, not a second Remove request.
        subjektiv_journal::recover(f.api()).unwrap();
        f.wait_removed().await;
        f.wait_recorded().await;
        assert_eq!(f.prepared().plan.operation_id, b.operation_id);
        assert_eq!(
            a_rows(),
            held_before,
            "held intent must not execute or be rewritten"
        );
        assert!(f.api().runtime.worker(&a).is_ok());
        assert!(
            f.api()
                .store
                .get_worker_registry(TEST_WORKSPACE_ID, &a)
                .unwrap()
                .is_some()
        );
        assert!(
            !subjects
                .journal_worker_was_released(&subject_a.id, &a.runtime_id, &a.worker_id)
                .unwrap()
        );
        assert!(
            f.api()
                .config
                .embedded_runtime_store_root
                .join("workers")
                .join(&a.worker_id)
                .join("session")
                .exists()
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn removed_body_history_is_not_reauthorized_on_reconnect_with_active_successor() {
    let f = RemovalFixture::new().await;
    f.seed_active(vec![RemovalFixture::history(
        "historical",
        "retained original",
    )]);
    record_scope(&f, &f.attr);
    assert_waiting(&f.remove().await);
    f.wait_for_input().await;
    f.assert_held();
    f.model.set(ModelAction::Record);
    f.wait_recorded().await;
    f.remove().await;
    f.wait_removed().await;
    let successor = RemovalFixture::create_body(f.api(), &f.attr.subject_id, false).await;
    assert_eq!(
        f.api()
            .store
            .require_current_worker_singleton_owner(TEST_WORKSPACE_ID, &successor)
            .unwrap()
            .unwrap()
            .worker,
        successor
    );
    assert!(
        f.api()
            .store
            .require_current_worker_singleton_owner(TEST_WORKSPACE_ID, &f.source)
            .is_err()
    );
    let store = open_subjektiv_store(f.api()).unwrap();
    let host =
        subjektiv::journal::JournalHostContext::validated_session(&store, f.attr.clone()).unwrap();
    let journal = store.journal_for_session(&host).unwrap().unwrap();
    let before_state = store.read_journal(&host, &journal).unwrap();
    let before_jobs = serde_json::to_value(
        f.api()
            .store
            .list_backend_journal_jobs(TEST_WORKSPACE_ID, &f.attr.session_id, None, 100)
            .unwrap(),
    )
    .unwrap();
    let before_inputs = f.model.attempt_inputs.lock().unwrap().len();
    #[derive(Clone)]
    struct Captured(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Captured {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let captured = Arc::new(Mutex::new(Vec::new()));
    let output = captured.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .with_writer(move || Captured(output.clone()))
        .finish();
    tracing::subscriber::with_default(subscriber, || {
        for _ in 0..2 {
            subjektiv_journal::recover(f.api()).unwrap();
        }
    });
    let logs = String::from_utf8(captured.lock().unwrap().clone()).unwrap();
    assert!(
        !logs.contains("retained Journal prefix recovery blocked"),
        "historical body was treated as a live dispatch candidate"
    );
    assert_eq!(store.read_journal(&host, &journal).unwrap(), before_state);
    assert_eq!(
        serde_json::to_value(
            f.api()
                .store
                .list_backend_journal_jobs(TEST_WORKSPACE_ID, &f.attr.session_id, None, 100)
                .unwrap()
        )
        .unwrap(),
        before_jobs
    );
    assert_eq!(f.model.attempt_inputs.lock().unwrap().len(), before_inputs);
    assert!(
        store
            .journal_worker_was_released(
                &f.attr.subject_id,
                &f.source.runtime_id,
                &f.source.worker_id
            )
            .unwrap()
    );
    assert_eq!(
        store
            .session_attribution(&f.attr.session_id)
            .unwrap()
            .unwrap(),
        f.attr
    );
    assert!(f.api().runtime.worker(&f.source).is_err());
    assert!(f.api().runtime.worker(&successor).is_ok());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn stopped_removal_waits_for_recording_then_rejects_stale_restore() {
    let f = RemovalFixture::new().await;
    f.seed_active(vec![RemovalFixture::history(
        "unnotified",
        "saved without a recording notification",
    )]);
    let restore_token = f
        .api()
        .runtime
        .worker(&f.source)
        .unwrap()
        .restore_observation_token
        .unwrap();
    assert_waiting(&f.remove().await);
    f.assert_held();
    assert!(f.jobs(&f.attr.session_id).is_empty());
    let progress = f.handoff();
    let [member] = progress.metadata.members.as_deref().unwrap() else {
        panic!("expected one frozen Session");
    };
    assert!(member.descriptors.is_empty());
    assert!(member.recording_end.as_ref().unwrap().last.is_some());
    record_scope(&f, &f.attr);
    f.wait_for_input().await;
    f.model.set(ModelAction::Record);
    f.wait_recorded().await;
    f.remove().await;
    f.wait_removed().await;
    assert!(
        f.api()
            .store
            .list_pending_released_input_handoffs(TEST_WORKSPACE_ID, None, 100)
            .unwrap()
            .is_empty()
    );
    let prepared = f.prepared();
    let replay = f.remove().await;
    assert_eq!(replay.status, StatusCode::OK.as_u16(), "{}", replay.body);
    assert_eq!(f.prepared().plan.operation_id, prepared.plan.operation_id);
    let request = runtime_api::WorkerRestoreRequest {
        expected_observation_token: restore_token,
        request_id: "reject-restore-after-removal-freeze".into(),
        preparation: None,
    };
    let restored = f.api().runtime.restore_worker(&f.source, request);
    assert!(
        !matches!(&restored, Ok(result) if result.state == server_api::WorkerRestoreState::Accepted),
        "freeze rejects resurrection: {restored:?}"
    );
    let successor = RemovalFixture::create_body(f.api(), &f.attr.subject_id, false).await;
    assert!(f.api().runtime.worker(&successor).is_ok());
    let store = open_subjektiv_store(f.api()).unwrap();
    assert!(
        store
            .journal_worker_was_released(
                &f.attr.subject_id,
                &f.source.runtime_id,
                &f.source.worker_id
            )
            .unwrap()
    );
    let host = JournalHostContext::validated_session(&store, f.attr.clone()).unwrap();
    assert!(!store.journal_retention_required(&host).unwrap());
    let jobs = f
        .api()
        .store
        .list_backend_journal_jobs(TEST_WORKSPACE_ID, &f.attr.session_id, None, 100)
        .unwrap();
    assert!(!jobs.is_empty());
    for job in &jobs {
        assert_eq!(job.state, BackendJobState::Completed);
        subjektiv_journal::require_job_effects_ended(f.api(), job).unwrap();
        assert!(
            f.api()
                .store
                .list_backend_job_attempts(TEST_WORKSPACE_ID, &job.request.job_id)
                .unwrap()
                .iter()
                .all(|attempt| attempt.worker_cleanup_state
                    == Some(BackendJobWorkerCleanupState::Completed))
        );
    }
    let archive = f
        .api()
        .config_store
        .worker_session_archive(TEST_WORKSPACE_ID, &f.source, &f.attr.session_id)
        .unwrap()
        .unwrap();
    assert_eq!(archive.operation_id, prepared.plan.operation_id);
    let completed = f.prepared();
    assert_eq!(completed.plan.operation_id, prepared.plan.operation_id);
    assert_eq!(
        completed.plan.state,
        crate::retention::WorkerRemovalPlanState::Succeeded
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn multisession_multisegment_utf8_history_chains_bounded_jobs_before_removal() {
    let f = RemovalFixture::new().await;
    // Each repetition costs 9 canonical bytes and 14 bytes when that JSON body
    // is escaped again in the Job input. 10,000 repetitions therefore exceed
    // the 128KiB envelope before metadata, keeping a partial first prefix in
    // both Sessions without the redundant prefixes of the former 28,000 input.
    // Keep the >48KiB capture, >2 inputs, and complete fork/range/hash assertions
    // below: the real Job/HTTP/Controller teardown chain is still exercised.
    let long = "界\\\"\n".repeat(10_000);
    f.seed_active(vec![RemovalFixture::history("active", &long)]);
    let (retained, detached_segment) = f.seed_retained(vec![
        RemovalFixture::history("repeated-original", &long),
        RemovalFixture::history(
            &format!("metadata-{}", "m".repeat(100)),
            "earlier Segment original outside the selected active prefix",
        ),
    ]);
    let newest = open_subjektiv_store(f.api())
        .unwrap()
        .subject_session_attribution_page(
            &f.attr.subject_id,
            None,
            &Utc::now().to_rfc3339(),
            None,
            100,
        )
        .unwrap();
    assert_eq!(
        newest.items.first().unwrap().session_id,
        retained.session_id,
        "the latest attribution is intentionally not the physical primary Session"
    );
    assert_waiting(&f.remove().await);
    f.assert_held();
    assert!(f.jobs(&f.attr.session_id).is_empty());
    assert!(f.jobs(&retained.session_id).is_empty());
    record_scope(&f, &f.attr);
    f.wait_for_input().await;
    record_scope(&f, &retained);
    let prepared = f.prepared();
    let progress = f
        .api()
        .config_store
        .get_worker_input_handoff(&prepared)
        .unwrap()
        .unwrap();
    assert_eq!(progress.metadata.members.as_ref().unwrap().len(), 2);
    assert_eq!(
        progress
            .metadata
            .members
            .as_ref()
            .unwrap()
            .iter()
            .find(|member| member.session_id == retained.session_id)
            .unwrap()
            .end
            .canonical_order,
        2,
        "ordinary removal uses the inherited seed and new active entry, not the detached tail"
    );
    let (first_job_id, first_input) = f.model.inputs.lock().unwrap()[0].clone();
    let selected = first_input.selected_ranges.last().unwrap();
    assert!(
        selected.bytes.end < selected.source.total_bytes,
        "the first completed Job must still leave a frozen member suffix"
    );
    f.model.set(ModelAction::RecordFirstPrefix);
    // Whole-Job completion now includes actual Controller teardown and resource
    // release, rather than ending at the result callback.
    let first_done = tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let job = f
                .api()
                .store
                .get_backend_job(TEST_WORKSPACE_ID, &first_job_id)
                .unwrap()
                .unwrap();
            if matches!(
                job.state,
                BackendJobState::Completed | BackendJobState::Failed
            ) {
                break job;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        let job = f
            .api()
            .store
            .get_backend_job(TEST_WORKSPACE_ID, &first_job_id)
            .unwrap()
            .unwrap();
        let attempts = f
            .api()
            .store
            .list_backend_job_attempts(TEST_WORKSPACE_ID, &first_job_id)
            .unwrap();
        panic!(
            "first bounded prefix stalled: state={:?}, failure={:?}; attempts={:?}",
            job.state,
            job.failure_category,
            attempts
                .iter()
                .map(|a| (
                    &a.state,
                    &a.failure_category,
                    &a.worker_cleanup_state,
                    &a.worker_cleanup_failure_category,
                    &a.worker_cleanup_failure_detail,
                    a.worker
                        .as_ref()
                        .and_then(|w| f.api().runtime.worker(w).ok())
                        .map(|w| (w.state, w.worker_state)),
                    &a.runtime_run_id,
                    f.api()
                        .store
                        .has_backend_job_execution_fence(TEST_WORKSPACE_ID, a)
                        .unwrap(),
                    a.worker
                        .as_ref()
                        .and_then(|w| f
                            .api()
                            .config_store
                            .recover_worker_removal_execution(TEST_WORKSPACE_ID, w)
                            .ok()
                            .flatten())
                        .map(|p| (p.plan.state, p.prior_failure_category))
                ))
                .collect::<Vec<_>>()
        );
    });
    assert_eq!(
        first_done.state,
        BackendJobState::Completed,
        "first prefix failure: {:?}",
        (&first_done.failure_category, &first_done.failure_detail)
    );
    assert_job_teardown(f.api(), &first_done).await;
    assert_waiting(&f.remove().await);
    f.assert_held();
    f.model.set(ModelAction::Record);
    f.wait_recorded().await;
    f.remove().await;
    f.wait_removed().await;
    let receipt = f
        .api()
        .runtime
        .execute_worker_retention(&f.source, prepared.runtime_request.clone())
        .unwrap();
    let archive = receipt.archive.as_ref().unwrap();
    assert_eq!(archive.operation_id, prepared.plan.operation_id);
    assert_eq!(
        archive.source_session_id, f.attr.session_id,
        "physical primary identity must not follow newest attribution ordering"
    );
    let expected_members = progress
        .metadata
        .members
        .as_ref()
        .unwrap()
        .iter()
        .map(|member| (member.session_id.clone(), member.active_segment_id))
        .collect::<std::collections::BTreeMap<_, _>>();
    let mut archived_members = std::collections::BTreeMap::from([(
        archive.source_session_id.clone(),
        archive.source_active_segment_id,
    )]);
    for member in &archive.retained_sessions {
        assert_eq!(member.owner.workspace_id, TEST_WORKSPACE_ID);
        assert_eq!(member.owner.worker_id, f.source.worker_id);
        assert!(
            archived_members
                .insert(
                    member.session_id.to_string(),
                    Some(member.active_segment_id)
                )
                .is_none()
        );
    }
    assert_eq!(
        archived_members, expected_members,
        "one immutable archive must preserve every frozen member"
    );
    for member in progress.metadata.members.as_ref().unwrap() {
        let catalog = f
            .api()
            .runtime
            .session_material_catalog(
                &f.source.runtime_id,
                runtime_api::SessionMaterialCatalogRequest {
                    workspace_id: TEST_WORKSPACE_ID.into(),
                    source: runtime_api::SessionPublicSource::Archived {
                        archive_id: archive.archive_id.clone(),
                    },
                    expected_session_id: member.session_id.clone(),
                    expected_catalog_sha256: None,
                    offset: 0,
                    limit: 100,
                },
            )
            .unwrap();
        assert!(
            matches!(&catalog, runtime_api::SessionMaterialCatalogAvailability::Page { page } if !page.descriptors.is_empty()),
            "each archived primary/retained member stays scoped-readable: {catalog:?}"
        );
        if let runtime_api::SessionMaterialCatalogAvailability::Page { page } = catalog {
            for descriptor in &page.descriptors {
                assert!(
                    archive
                        .segment_ids
                        .contains(&descriptor.segment_id.to_string()),
                    "archive must retain the source Segment for each catalog entry"
                );
            }
        }
    }
    assert!(
        archive.segment_ids.contains(&detached_segment.to_string()),
        "physical retention preserves the prior Segment independently of the Journal cutoff"
    );
    let inputs = f.model.inputs.lock().unwrap();
    assert!(
        inputs.len() > 2,
        "history exceeds a real immutable Job input"
    );
    assert!(
        inputs.iter().any(|(_, input)| input
            .capture
            .entries()
            .map(|entry| match &entry.body {
                session_store::capture::CaptureBody::CanonicalPublic { text, .. } => text.len(),
                _ => 0,
            })
            .sum::<usize>()
            > 48 * 1024),
        "48KiB must not remain the capture ceiling"
    );
    for (_, input) in inputs.iter() {
        assert!(
            serde_json::to_vec(input).unwrap().len() <= crate::backend_job::MAX_JOB_INPUT_BYTES,
            "the immutable envelope, including metadata and escaped UTF-8, must fit the real Job contract"
        );
    }
    for attr in [&f.attr, &retained] {
        let store = open_subjektiv_store(f.api()).unwrap();
        let host = JournalHostContext::validated_session(&store, attr.clone()).unwrap();
        let id = store.journal_for_session(&host).unwrap().unwrap();
        let journal = store.read_journal(&host, &id).unwrap();
        let member = progress
            .metadata
            .members
            .as_ref()
            .unwrap()
            .iter()
            .find(|member| member.session_id == attr.session_id)
            .unwrap();
        assert_eq!(
            (journal.process_order, journal.process_byte),
            (member.end.canonical_order, member.end.byte_offset)
        );
        assert!(!store.journal_retention_required(&host).unwrap());
        let mut selected = inputs
            .iter()
            .filter(|(_, input)| input.capture.session_id() == attr.session_id)
            .flat_map(|(_, input)| input.selected_ranges.clone())
            .collect::<Vec<_>>();
        selected.sort_by_key(|range| (range.source.order, range.bytes.start));
        let mut next = (0, 0);
        for range in &selected {
            assert_eq!(
                (range.source.order, range.bytes.start),
                next,
                "no skipped or duplicate original bytes"
            );
            next = if range.bytes.end == range.source.total_bytes {
                (range.source.order + 1, 0)
            } else {
                (range.source.order, range.bytes.end)
            };
        }
        assert_eq!(next, (member.end.canonical_order, member.end.byte_offset));
        let mut pieces = inputs
            .iter()
            .filter(|(_, input)| input.capture.session_id() == attr.session_id)
            .flat_map(|(_, input)| {
                input
                    .selected_ranges
                    .iter()
                    .cloned()
                    .zip(input.capture.entries().cloned())
            })
            .collect::<Vec<_>>();
        pieces.sort_by_key(|(range, _)| (range.source.order, range.bytes.start));
        let mut originals = std::collections::BTreeMap::<u64, (JournalSource, String)>::new();
        for (range, entry) in pieces {
            let session_store::capture::CaptureBody::CanonicalPublic { text, .. } = entry.body
            else {
                panic!("recording must receive immutable public bodies")
            };
            let original = originals
                .entry(range.source.order)
                .or_insert_with(|| (range.source.clone(), String::new()));
            assert_eq!(original.1.len() as u64, range.bytes.start);
            original.1.push_str(&text);
        }
        for (_, (source, text)) in originals {
            assert_eq!(text.len() as u64, source.total_bytes);
            assert_eq!(
                Sha256::digest(text.as_bytes())
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect::<String>(),
                source.content_sha256,
                "reassembled real model input must match the frozen original identity"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn unavailable_original_survives_restart_and_same_removal_resumes_without_new_request() {
    let mut f = RemovalFixture::new().await;
    f.seed_active(vec![RemovalFixture::history(
        "unavailable",
        "must remain pending while source cannot be read",
    )]);
    let hidden = f.root().with_file_name("temporarily-unavailable-source");
    std::fs::rename(f.root(), &hidden).unwrap();
    let response = f.remove().await;
    assert_eq!(
        response.status,
        StatusCode::ACCEPTED.as_u16(),
        "{}",
        response.body
    );
    let unavailable: Value = serde_json::from_str(&response.body).unwrap();
    assert_eq!(unavailable["removed"], false);
    assert_eq!(unavailable["state"], "held");
    assert_eq!(unavailable["cause"], "source_unavailable");
    let original = f.prepared();
    assert!(f.model.inputs.lock().unwrap().is_empty());
    assert!(
        !open_subjektiv_store(f.api())
            .unwrap()
            .journal_worker_was_released(
                &f.attr.subject_id,
                &f.source.runtime_id,
                &f.source.worker_id
            )
            .unwrap()
    );
    std::fs::rename(hidden, f.root()).unwrap();
    f.restart().await;
    assert_eq!(f.prepared().plan.operation_id, original.plan.operation_id);
    f.assert_held();
    assert!(f.jobs(&f.attr.session_id).is_empty());
    record_scope(&f, &f.attr);
    f.model.set(ModelAction::Record);
    f.wait_recorded().await;
    // Recovery reuses the saved operation after separately admitted recording settles.
    subjektiv_journal::resume_removals(f.api()).unwrap();
    f.wait_removed().await;
    assert_eq!(f.prepared().plan.operation_id, original.plan.operation_id);
    assert_eq!(
        f.prepared().plan.input_fingerprint,
        original.plan.input_fingerprint
    );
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
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), MAX_JOURNAL_RESPONSE_BYTES)
        .await
        .unwrap();
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    println!(
        "JOURNAL_BROWSER_CONTRACT {}",
        json!({
            "workspace_id": TEST_WORKSPACE_ID,
            "subject_id": f.attr.subject_id,
            "request": {"action":"sessions", "after":null, "limit":32},
            "response": body,
        })
    );
    body["value"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["journal"]["source_session_id"] == f.attr.session_id)
        .expect("recorded Session remains browseable")["input_handoff"]
        .clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn failed_recording_holds_producer_and_retains_input_checkpoint_and_failure() {
    let f = RemovalFixture::new().await;
    f.seed_active(vec![RemovalFixture::history(
        "failed",
        "a failed Job is not recording coverage",
    )]);
    // Set a short ORIGINAL deadline at reservation, before any owner observes it.
    // Never mutate a running owner's deadline/CAS snapshot.
    let conn = rusqlite::Connection::open(&f.api().config.database_path).unwrap();
    conn.execute_batch("CREATE TRIGGER short_journal_deadline AFTER INSERT ON backend_job_attempts WHEN EXISTS(SELECT 1 FROM backend_jobs j WHERE j.workspace_id=NEW.workspace_id AND j.job_id=NEW.job_id AND j.purpose='subjektiv_journal') BEGIN UPDATE backend_job_attempts SET deadline_at=strftime('%Y-%m-%dT%H:%M:%fZ','now','+15 seconds') WHERE workspace_id=NEW.workspace_id AND attempt_id=NEW.attempt_id; END;").unwrap();
    drop(conn);
    record_scope(&f, &f.attr);
    assert_waiting(&f.remove().await);
    f.wait_for_input().await;
    f.assert_held();
    let original_job = f
        .api()
        .store
        .list_backend_journal_jobs(TEST_WORKSPACE_ID, &f.attr.session_id, None, 100)
        .unwrap()
        .pop()
        .unwrap();
    let _attempt = f
        .api()
        .store
        .get_backend_job_attempt(
            TEST_WORKSPACE_ID,
            &original_job.request.job_id,
            &crate::backend_job::attempt_id(
                &original_job.request.job_id,
                original_job.current_attempt,
            ),
        )
        .unwrap()
        .unwrap();
    f.model.set(ModelAction::Fail);
    tokio::time::timeout(Duration::from_secs(10), f.model.rejected.notified())
        .await
        .expect("scripted model boundary returned rejection, not completion or termination");
    f.assert_held();
    let store = open_subjektiv_store(f.api()).unwrap();
    let host = JournalHostContext::validated_session(&store, f.attr.clone()).unwrap();
    let journal_id = store.journal_for_session(&host).unwrap().unwrap();
    let unchanged = store.read_journal(&host, &journal_id).unwrap();
    assert_eq!((unchanged.process_order, unchanged.process_byte), (0, 0));
    assert_ne!(
        f.api()
            .store
            .get_backend_job(TEST_WORKSPACE_ID, &original_job.request.job_id)
            .unwrap()
            .unwrap()
            .state,
        BackendJobState::Completed
    );
    // The real original deadline owner must perform timeout, Stop, drain and cleanup.
    // The rejection callback is not Controller or Host termination evidence.
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let jobs = f
                .api()
                .store
                .list_backend_journal_jobs(TEST_WORKSPACE_ID, &f.attr.session_id, None, 100)
                .unwrap();
            if jobs.iter().any(|job| job.state == BackendJobState::Failed) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("the real Job deadline owner records timeout as Failed");
    f.assert_held();
    let before = f.prepared();
    let retry = f.remove().await;
    assert_waiting(&retry);
    subjektiv_journal::resume_removals(f.api()).unwrap();
    assert!(!f.handoff().metadata.discard_unrecorded);
    assert_eq!(f.prepared().plan.operation_id, before.plan.operation_id);
    f.assert_held();
    let jobs = f
        .api()
        .store
        .list_backend_journal_jobs(TEST_WORKSPACE_ID, &f.attr.session_id, None, 100)
        .unwrap();
    assert!(
        jobs.iter()
            .all(|job| job.state != BackendJobState::Completed)
    );
    assert!(jobs.iter().any(|job| job.load_executable_request().is_ok()));
    assert_eq!(jobs.len(), 1, "failure must not select a replacement Job");
    assert_eq!(jobs[0].state, BackendJobState::Failed);
    assert_eq!(
        jobs[0].failure_category.as_deref(),
        Some("timeout"),
        "retained failure: {:?}",
        jobs[0].failure_detail
    );
    assert_job_teardown(f.api(), &jobs[0]).await;
    f.assert_held();
    assert_no_active_journal_generation(f.api(), &journal_id);
    assert!(
        browser_recording(&f).await.is_null(),
        "Browser must not report a release handoff for a held removal"
    );
    assert_eq!(jobs[0].input_digest, original_job.input_digest);
    assert!(
        jobs[0].load_executable_request().unwrap().input
            == original_job.load_executable_request().unwrap().input,
        "failure preserves the complete saved input (body omitted)"
    );
    let after_timeout = store.read_journal(&host, &journal_id).unwrap();
    assert_eq!(
        (after_timeout.process_order, after_timeout.process_byte),
        (unchanged.process_order, unchanged.process_byte)
    );
    assert!(store.journal_retention_required(&host).unwrap());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn completed_checkpoint_with_failed_job_cleanup_keeps_execution_complete_not_source_occupied()
{
    let f = RemovalFixture::new().await;
    f.seed_active(vec![RemovalFixture::history(
        "cleanup-delayed",
        "checkpoint is not cleanup confirmation",
    )]);
    record_scope(&f, &f.attr);
    assert_waiting(&f.remove().await);
    f.wait_for_input().await;
    f.assert_held();
    let jobs = f
        .api()
        .store
        .list_backend_journal_jobs(TEST_WORKSPACE_ID, &f.attr.session_id, None, 100)
        .unwrap();
    assert_eq!(jobs.len(), 1);
    let job = &jobs[0];
    let attempt = f
        .api()
        .store
        .get_backend_job_attempt(
            TEST_WORKSPACE_ID,
            &job.request.job_id,
            &crate::backend_job::attempt_id(&job.request.job_id, job.current_attempt),
        )
        .unwrap()
        .unwrap();
    let worker = attempt.worker.as_ref().unwrap();
    // Fail the real catalog commit after Runtime Purge. Retry must recover that
    // exact child receipt, not replace a policy-blocked plan with a new operation.
    let conn = rusqlite::Connection::open(&f.api().config.database_path).unwrap();
    conn.execute_batch(&format!(
        "CREATE TRIGGER interrupt_job_cleanup BEFORE DELETE ON worker_registry WHEN OLD.worker_id='{}' BEGIN SELECT RAISE(ABORT,'injected cleanup catalog failure'); END;",
        worker.worker_id
    )).unwrap();
    f.model.set(ModelAction::Record);
    tokio::time::timeout(Duration::from_secs(45), async {
        loop {
            let current = f
                .api()
                .store
                .get_backend_job_attempt(
                    TEST_WORKSPACE_ID,
                    &job.request.job_id,
                    &attempt.attempt_id,
                )
                .unwrap()
                .unwrap();
            if current.worker_cleanup_state == Some(BackendJobWorkerCleanupState::Failed) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("actual cleanup reaches the injected catalog failure");
    let completed = f
        .api()
        .store
        .get_backend_job(TEST_WORKSPACE_ID, &job.request.job_id)
        .unwrap()
        .unwrap();
    assert_eq!(completed.state, BackendJobState::Completed);
    assert!(
        completed.result.is_some(),
        "accepted result survives failed teardown"
    );
    subjektiv_journal::require_job_effects_ended(f.api(), &completed).unwrap();
    let cleanup_plan = f
        .api()
        .config_store
        .recover_worker_removal_execution(TEST_WORKSPACE_ID, worker)
        .unwrap()
        .unwrap();
    assert_eq!(
        cleanup_plan.plan.state,
        crate::retention::WorkerRemovalPlanState::Failed
    );
    assert_eq!(
        cleanup_plan.prior_failure_category.as_deref(),
        Some("metadata_commit_failed")
    );
    assert!(
        f.api().runtime.worker(worker).is_err(),
        "real Runtime teardown precedes the failed catalog commit"
    );
    assert!(
        f.api()
            .store
            .get_worker_registry(TEST_WORKSPACE_ID, worker)
            .unwrap()
            .is_some()
    );
    let store = open_subjektiv_store(f.api()).unwrap();
    let host = JournalHostContext::validated_session(&store, f.attr.clone()).unwrap();
    let journal_id = store.journal_for_session(&host).unwrap().unwrap();
    let journal = store.read_journal(&host, &journal_id).unwrap();
    let progress = f
        .api()
        .config_store
        .get_worker_input_handoff(&f.prepared())
        .unwrap()
        .unwrap();
    let end = progress.metadata.members.as_ref().unwrap()[0].end;
    assert_eq!(
        (journal.process_order, journal.process_byte),
        (end.canonical_order, end.byte_offset),
        "all frozen bytes have real checkpoints, independently of generation/Job cleanup"
    );
    // Catalog cleanup is distinct from proven termination of execution and Host effects.
    f.remove().await;
    f.wait_removed().await;
    let prepared = f.prepared();
    conn.execute_batch("DROP TRIGGER interrupt_job_cleanup")
        .unwrap();
    drop(conn);
    let failed_cleanup = f
        .api()
        .store
        .get_backend_job_attempt(TEST_WORKSPACE_ID, &job.request.job_id, &attempt.attempt_id)
        .unwrap()
        .unwrap();
    // Failed is persisted before the old cleanup owner releases its lease.
    // Wait for that owner to return; a duplicate scheduling call is not a retry.
    tokio::time::timeout(Duration::from_secs(10), async {
        while f
            .api()
            .backend_job_recovery
            .cleanup_owner_ids()
            .contains(&attempt.attempt_id)
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("failed cleanup owner returns before explicit retry");
    assert!(f.api().schedule_backend_job_worker_cleanup(&failed_cleanup));
    f.wait_recorded().await;
    let finalized = f
        .api()
        .store
        .get_backend_job(TEST_WORKSPACE_ID, &job.request.job_id)
        .unwrap()
        .unwrap();
    assert_eq!(finalized.state, BackendJobState::Completed);
    assert_eq!(finalized.result, completed.result);
    assert_eq!(finalized.input_digest, completed.input_digest);
    assert_eq!(finalized.current_attempt, completed.current_attempt);
    assert_job_teardown(f.api(), &finalized).await;
    assert!(!store.journal_retention_required(&host).unwrap());
    assert!(matches!(
        store.active_journal_generation(&host, &journal_id),
        Err(subjektiv::journal::JournalError::PermissionDenied(_))
    ));
    assert_no_active_journal_generation(f.api(), &journal_id);
    let recovered_cleanup = f
        .api()
        .config_store
        .recover_worker_removal_execution(TEST_WORKSPACE_ID, worker)
        .unwrap()
        .unwrap();
    assert_eq!(
        recovered_cleanup.plan.operation_id,
        cleanup_plan.plan.operation_id
    );
    assert_eq!(
        recovered_cleanup.plan.input_fingerprint,
        cleanup_plan.plan.input_fingerprint
    );
    assert_eq!(
        recovered_cleanup.plan.state,
        crate::retention::WorkerRemovalPlanState::Succeeded
    );
    f.wait_removed().await;
    assert_eq!(f.prepared().plan.operation_id, prepared.plan.operation_id);
    assert_eq!(
        f.prepared().plan.input_fingerprint,
        prepared.plan.input_fingerprint
    );
}

#[tokio::test]
async fn erased_unrecorded_job_holds_source_without_reconstruction_or_replacement() {
    let f = SubjectRemovalFixture::new().await;
    let reserved = f.pending_journal();
    f.api
        .store
        .reclaim_backend_job_input(
            TEST_WORKSPACE_ID,
            &reserved.job.request.job_id,
            &reserved.job.input_digest,
            crate::backend_job::JobInputRetirementReason::ExplicitErasure,
        )
        .unwrap();
    let before = f
        .api
        .store
        .get_backend_job(TEST_WORKSPACE_ID, &reserved.job.request.job_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        before.input_disposition,
        crate::backend_job::JobInputDisposition::Erased
    );
    f.execution.take_inputs();
    assert_waiting(&f.remove());
    f.assert_source_held();
    let after = f
        .api
        .store
        .get_backend_job(TEST_WORKSPACE_ID, &reserved.job.request.job_id)
        .unwrap()
        .unwrap();
    assert_eq!(after.state, before.state);
    assert_eq!(after.current_attempt, before.current_attempt);
    assert_eq!(after.input_digest, before.input_digest);
    assert_eq!(after.failure_category, before.failure_category);
    assert!(after.result.is_none());
    assert!(before.load_executable_request().is_err());
    assert!(after.load_executable_request().is_err());
    assert!(
        f.execution.take_inputs().is_empty(),
        "erased input must not be reconstructed or dispatched"
    );
    assert_eq!(
        f.api
            .store
            .list_backend_journal_jobs(TEST_WORKSPACE_ID, &f.attr.session_id, None, 100)
            .unwrap()
            .len(),
        1
    );
    let journal_id = before
        .request
        .grants
        .subjektiv_journal
        .as_ref()
        .unwrap()
        .journal_id
        .clone();
    let journal = f.store.read_journal(&f.host, &journal_id).unwrap();
    assert_eq!((journal.process_order, journal.process_byte), (0, 0));
    assert!(f.store.journal_retention_required(&f.host).unwrap());
    assert!(
        !f.store.journal_session_erased(&f.host).unwrap(),
        "retiring one Job's input is not explicit erasure of its source Session"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn physical_archive_publication_failure_holds_source_then_restarts_original_retention() {
    let mut f = RemovalFixture::new().await;
    f.seed_active(vec![RemovalFixture::history(
        "archive-retry",
        "record once; resume physical retention only",
    )]);
    record_scope(&f, &f.attr);
    f.wait_for_input().await;
    assert_waiting(&f.remove().await);
    f.assert_held();
    let original = f.prepared();
    let archive_parent = f
        .api()
        .config
        .embedded_runtime_store_root
        .join("archives/workers");
    std::fs::create_dir_all(archive_parent.parent().unwrap()).unwrap();
    std::fs::write(&archive_parent, "injected archive publication failure").unwrap();
    f.model.set(ModelAction::Record);
    f.wait_recorded().await;
    let response = f.remove().await;
    assert_eq!(
        response.status,
        StatusCode::SERVICE_UNAVAILABLE.as_u16(),
        "{}",
        response.body
    );
    assert!(response.body.contains("runtime_retention_failed"));
    assert_eq!(f.prepared().plan.operation_id, original.plan.operation_id);
    assert!(f.root().exists());
    f.assert_no_archive();
    assert_eq!(f.jobs(&f.attr.session_id).len(), 1);
    let (job_id, input) = f.model.inputs.lock().unwrap()[0].clone();
    assert!(input.capture.entries().any(|entry| matches!(&entry.body,
        session_store::capture::CaptureBody::CanonicalPublic { text, .. }
            if text.contains("record once; resume physical retention only"))));
    std::fs::remove_file(archive_parent).unwrap();
    f.restart().await;
    f.wait_removed().await;
    let completed = f.prepared();
    assert_eq!(completed.plan.operation_id, original.plan.operation_id);
    assert_eq!(
        completed.plan.input_fingerprint,
        original.plan.input_fingerprint
    );
    assert_eq!(completed.plan.archive_id, original.plan.archive_id);
    assert_eq!(
        f.model
            .inputs
            .lock()
            .unwrap()
            .iter()
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>(),
        vec![job_id.clone()],
        "publication recovery records the saved original once, without restoring its producer"
    );
    let job = f
        .api()
        .store
        .get_backend_job(TEST_WORKSPACE_ID, &job_id)
        .unwrap()
        .unwrap();
    assert_eq!(job.state, BackendJobState::Completed);
    assert_job_teardown(f.api(), &job).await;
    let archive = f
        .api()
        .config_store
        .worker_session_archive(TEST_WORKSPACE_ID, &f.source, &f.attr.session_id)
        .unwrap()
        .unwrap();
    assert_eq!(archive.operation_id, original.plan.operation_id);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn archived_removal_rejects_wrong_receipts_and_restarts_original_catalog_commit() {
    let mut f = RemovalFixture::new().await;
    f.seed_active(vec![RemovalFixture::history(
        "catalog-cut",
        "real checkpoint before removal and failed catalog commit",
    )]);
    let (retained, _) = f.seed_retained(vec![RemovalFixture::history(
        "catalog-retained",
        "retained Session must survive the same receipt",
    )]);
    record_scope(&f, &f.attr);
    record_scope(&f, &retained);
    assert_waiting(&f.remove().await);
    let original = f.prepared();
    // Install the fault before recording settles, so autonomous removal cannot
    // commit the registry before the test can observe the Runtime receipt.
    let conn = rusqlite::Connection::open(&f.api().config.database_path).unwrap();
    // Block only the original catalog commit, not its Journal Workers' real cleanup.
    conn.execute_batch(&format!(
        "CREATE TRIGGER interrupt_source_catalog BEFORE DELETE ON worker_registry
        WHEN OLD.workspace_id='{TEST_WORKSPACE_ID}' AND OLD.worker_id='{}'
        BEGIN SELECT RAISE(ABORT,'injected original catalog commit failure'); END;",
        f.source.worker_id
    ))
    .unwrap();
    f.model.set(ModelAction::Record);
    f.wait_recorded().await;
    let response = f.remove().await;
    assert_eq!(
        response.status,
        StatusCode::SERVICE_UNAVAILABLE.as_u16(),
        "{}",
        response.body
    );
    assert!(removal_attempt(&response).is_none());
    assert!(response.body.contains("removal_store_unavailable"));
    let remote = worker_remove_tool_test::remote(response).await.unwrap();
    let agen::tool::ToolError::ExecutionFailure(report) =
        worker_remove_tool_test::consume(remote).await.unwrap_err()
    else {
        panic!("expected store observation failure")
    };
    let report: Value = serde_json::from_str(report.content.as_deref().unwrap()).unwrap();
    assert_eq!(report["boundary"], "observation");
    assert_eq!(report["failure"]["reason"], "removal_store_unavailable");
    let failed = f.prepared();
    assert_eq!(
        failed.plan.state,
        crate::retention::WorkerRemovalPlanState::Failed
    );
    assert_eq!(
        failed.prior_failure_category.as_deref(),
        Some("metadata_commit_failed")
    );
    assert!(
        !f.root().exists(),
        "physical retention finished before the failed catalog transaction"
    );
    assert!(f.api().runtime.worker(&f.source).is_err());
    let progress = f
        .api()
        .config_store
        .get_worker_input_handoff(&failed)
        .unwrap()
        .unwrap();
    assert_eq!(
        progress.metadata.phase,
        crate::store::WorkerInputHandoffPhase::Released
    );
    assert!(!progress.metadata.discard_unrecorded);
    let store = open_subjektiv_store(f.api()).unwrap();
    assert!(
        store
            .journal_worker_was_released(
                &f.attr.subject_id,
                &f.source.runtime_id,
                &f.source.worker_id
            )
            .unwrap()
    );
    let key = crate::subjektiv::subject_worker_singleton_key(&f.attr.subject_id).unwrap();
    assert_eq!(
        f.api()
            .store
            .current_worker_singleton_owner(TEST_WORKSPACE_ID, &key)
            .unwrap()
            .unwrap()
            .worker,
        f.source,
        "a Runtime retention receipt is not the Backend catalog commit"
    );
    let result = f
        .api()
        .runtime
        .execute_worker_retention(&f.source, failed.runtime_request.clone())
        .unwrap();
    assert!(result.source_removed);

    // The Browser still sees a cleanup candidate through the Backend registry.
    // A new force request must reject without rewinding its ordinary release.
    let (status, body) = f.cleanup(true).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body.to_string()
            .contains("workspace_cleanup_worker_removal_failed"),
        "{body}"
    );
    assert_eq!(f.handoff(), progress);
    let prepared = f.prepared();
    let mut expected = failed.clone();
    expected.plan.state = crate::retention::WorkerRemovalPlanState::Executing;
    expected.plan.updated_at = prepared.plan.updated_at.clone();
    assert_eq!(
        prepared, expected,
        "only the ordinary reprepare may persist"
    );

    let service = WorkerRemovalService::new(f.api());
    for variant in 0..8 {
        let mut wrong = result.clone();
        match variant {
            0 => wrong.source_removed = false,
            1 => wrong.operation_id.push_str("-wrong"),
            2 => wrong.input_fingerprint.push_str("-wrong"),
            3 => wrong
                .archive
                .as_mut()
                .unwrap()
                .source_session_id
                .push_str("-wrong"),
            4 => wrong.archive.as_mut().unwrap().retained_sessions.clear(),
            5 => {
                wrong.archive.as_mut().unwrap().retained_sessions[0]
                    .owner
                    .worker_id = Uuid::new_v4().to_string()
            }
            6 => {
                let archive = wrong.archive.as_mut().unwrap();
                archive.retained_sessions[0].session_id =
                    archive.source_session_id.parse().unwrap();
            }
            _ => wrong.archive = None,
        }
        let mut committed = false;
        assert!(
            subjektiv_journal::finish_worker_removal(
                &service,
                &f.source,
                &prepared,
                &wrong,
                || committed = true
            )
            .is_err()
        );
        assert!(
            !committed,
            "wrong receipt variant {variant} must not reach catalog commit"
        );
        assert_eq!(
            f.api()
                .store
                .current_worker_singleton_owner(TEST_WORKSPACE_ID, &key)
                .unwrap()
                .unwrap()
                .worker,
            f.source,
            "wrong receipt must not release source occupancy"
        );
        assert!(
            f.api()
                .config_store
                .worker_session_archive(TEST_WORKSPACE_ID, &f.source, &f.attr.session_id)
                .unwrap()
                .is_none(),
            "wrong receipt must not publish a Backend archive record"
        );
        assert!(
            f.api()
                .store
                .get_worker_registry(TEST_WORKSPACE_ID, &f.source)
                .unwrap()
                .is_some()
        );
        assert_eq!(f.prepared().plan.operation_id, original.plan.operation_id);
    }
    // Positive control: the same real receipt reaches the commit boundary. The
    // corrupt variants above must fail on their own identity/scope mismatch.
    let mut matching_receipt = false;
    subjektiv_journal::finish_worker_removal(&service, &f.source, &prepared, &result, || {
        matching_receipt = true
    })
    .unwrap();
    assert!(matching_receipt);
    conn.execute_batch("DROP TRIGGER interrupt_source_catalog;")
        .unwrap();
    drop(conn);
    drop(store);
    drop(service);
    let model_jobs = f.model.inputs.lock().unwrap().len();
    f.restart().await;
    f.wait_removed().await;
    let completed = f.prepared();
    assert_eq!(completed.plan.operation_id, original.plan.operation_id);
    assert_eq!(
        completed.plan.input_fingerprint,
        original.plan.input_fingerprint
    );
    assert_eq!(completed.plan.archive_id, original.plan.archive_id);
    assert_eq!(
        completed.plan.state,
        crate::retention::WorkerRemovalPlanState::Succeeded
    );
    assert_eq!(completed.runtime_request, failed.runtime_request);
    assert!(!f.handoff().metadata.discard_unrecorded);
    let saved = f
        .api()
        .config_store
        .worker_session_archive(TEST_WORKSPACE_ID, &f.source, &f.attr.session_id)
        .unwrap()
        .unwrap();
    assert_eq!(saved.operation_id, result.operation_id);
    let manifest = result.archive.unwrap();
    assert_eq!(saved.archive_id, manifest.archive_id);
    assert_eq!(saved.checksum_sha256, manifest.content_checksum_sha256);
    assert_eq!(saved.content_bytes, manifest.content_bytes);
    assert_eq!(
        f.model.inputs.lock().unwrap().len(),
        model_jobs,
        "resume must not record originals twice"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn pending_original_model_and_accepted_queue_are_not_stopped_or_discarded_by_remove() {
    let f = RemovalFixture::with_live_source(true).await;
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let changed = f.model.source_changed.notified();
            if f.model
                .source_requests
                .lock()
                .unwrap()
                .iter()
                .any(|request| {
                    request
                        .items
                        .iter()
                        .filter_map(Item::as_text)
                        .any(|text| text.contains("pending-original-model-turn"))
                })
            {
                break;
            }
            changed.await;
        }
    })
    .await
    .expect("the actual original Controller is held at its external model request");
    let queued_id = "accepted-queued-original-before-remove";
    let queued_text = "accepted-queued-original-must-reach-model-and-checkpoint";
    let runtime = f.api().runtime.clone();
    let source = f.source.clone();
    let input = crate::hosts::WorkerInputRequest {
        kind: crate::hosts::WorkerInputKind::User,
        content: queued_text.into(),
        source: None,
        submission_request_id: Some(queued_id.into()),
        segments: None,
    };
    let accepted = tokio::task::spawn_blocking(move || runtime.send_input(&source, input))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        accepted.disposition,
        crate::hosts::WorkerInputDisposition::Accepted,
        "{accepted:?}"
    );
    let response = f.remove().await;
    assert_eq!(
        response.status,
        StatusCode::CONFLICT.as_u16(),
        "{}",
        response.body
    );
    let error_contract::DecodeFailure::Known(problem) =
        error_contract::problem::decode_problem_details::<
            protocol::control_failure::RuntimeControlCause,
        >(
            response.body.as_bytes(),
            response.status,
            response.content_type.as_deref().unwrap_or(""),
            &server_api::control_failure::ControlBoundary,
            error_contract::Budget::new(16384, 16384),
        )
    else {
        panic!("Remove must report a typed control failure for the running Worker");
    };
    assert_eq!(
        *problem.facts().cause(),
        protocol::control_failure::RuntimeControlCause::RemovalNotStopped
    );
    assert!(
        f.api()
            .config_store
            .recover_worker_removal_execution(TEST_WORKSPACE_ID, &f.source)
            .unwrap()
            .is_none()
    );
    assert!(
        f.api().runtime.worker(&f.source).unwrap().state != "stopped",
        "Remove is not an implicit Stop"
    );
    assert!(f.root().exists());
    f.model.source_release.send_replace(true);
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let state = f.api().runtime.worker(&f.source).unwrap();
            if state.worker_state.as_ref().is_some_and(|state| {
                state.last_finished_submission_request_id.as_deref() == Some(queued_id)
            }) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("the accepted queue reaches actual original execution without another Submit");
    assert!(
        f.model
            .source_requests
            .lock()
            .unwrap()
            .iter()
            .any(|request| request
                .items
                .iter()
                .filter_map(Item::as_text)
                .any(|text| text.contains(queued_text))),
        "queue acceptance is checked against actual model supply, not a call count"
    );
    let originals = session_store::WorkerSessionStore::open_read_only(f.root()).unwrap();
    let session = f.attr.session_id.parse().unwrap();
    let persisted = originals
        .list_segments(session)
        .unwrap()
        .into_iter()
        .flat_map(|segment| originals.read_all_read_only(session, segment).unwrap())
        .collect::<Vec<_>>();
    let persisted = serde_json::to_string(&persisted).unwrap();
    assert!(persisted.contains(queued_id) && persisted.contains(queued_text));
    let runtime = f.api().runtime.clone();
    let source = f.source.clone();
    let stop_result = tokio::task::spawn_blocking(move || {
        runtime.stop_worker(&source, WorkerLifecycleRequest::default())
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        stop_result.state,
        crate::hosts::InternalWorkerOperationState::Accepted,
        "Stop must confirm actual shutdown before removal, not merely return an HTTP result: {stop_result:?}"
    );
    assert_eq!(f.api().runtime.worker(&f.source).unwrap().state, "stopped");
    record_scope(&f, &f.attr);
    assert_waiting(&f.remove().await);
    f.wait_for_input().await;
    f.assert_held();
    let rejected = f.api().runtime.send_input(
        &f.source,
        crate::hosts::WorkerInputRequest {
            kind: crate::hosts::WorkerInputKind::User,
            content: "must-not-enter-after-freeze".into(),
            source: None,
            submission_request_id: Some("after-frozen-original".into()),
            segments: None,
        },
    );
    assert!(
        !matches!(&rejected, Ok(result) if result.disposition == crate::hosts::WorkerInputDisposition::Accepted),
        "frozen original input must be rejected: {rejected:?}"
    );
    f.model.set(ModelAction::Record);
    f.wait_recorded().await;
    f.remove().await;
    f.wait_removed().await;
    let delivered = f
        .model
        .inputs
        .lock()
        .unwrap()
        .iter()
        .flat_map(|(_, input)| input.capture.entries())
        .filter_map(|entry| match &entry.body {
            session_store::capture::CaptureBody::CanonicalPublic { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("");
    assert!(delivered.contains("pending-original-model-turn") && delivered.contains(queued_text));
    assert!(!delivered.contains("must-not-enter-after-freeze"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn explicit_source_erasure_uses_permanent_purge_without_a_recording_wait_or_archive() {
    let f = RemovalFixture::new().await;
    f.seed_active(vec![RemovalFixture::history(
        "erase-original",
        "explicitly erased, not silently recorded or archived",
    )]);
    f.api()
        .erase_subjektiv_journal_session(&f.attr.session_id, "explicit-source-erase-before-remove")
        .unwrap();
    let store = open_subjektiv_store(f.api()).unwrap();
    let host = JournalHostContext::validated_session(&store, f.attr.clone()).unwrap();
    assert!(store.journal_session_erased(&host).unwrap());
    assert!(!f.root().exists());
    // Replay while the physical source owner still exists. After Remove its
    // absence is expected; permanent erasure is proved by the retained fence.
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
    let completed = f.prepared();
    assert_eq!(
        completed.plan.session_disposition,
        worker_runtime::retention::SessionDisposition::Purge
    );
    assert!(completed.plan.archive_id.is_none());
    assert!(
        f.api()
            .config_store
            .get_worker_input_handoff(&completed)
            .unwrap()
            .is_none()
    );
    assert!(
        f.api()
            .config_store
            .worker_session_archive(TEST_WORKSPACE_ID, &f.source, &f.attr.session_id)
            .unwrap()
            .is_none()
    );
    assert!(f.model.inputs.lock().unwrap().is_empty());
    assert!(
        f.api()
            .store
            .list_backend_journal_jobs(TEST_WORKSPACE_ID, &f.attr.session_id, None, 100)
            .unwrap()
            .is_empty()
    );
    assert!(
        subjektiv_journal::bind_host_session(f.api(), f.attr.clone()).is_err(),
        "permanent erase cannot regenerate the body"
    );
    assert!(store.journal_session_erased(&host).unwrap());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn nonjournal_stopped_real_worker_removes_without_journal_scope_or_recording_wait() {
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
            feature_connections: server_api::WorkspaceWorkerFeatureConnectionsRequest::default(),
            control_operation_id: Some(uuid::Uuid::now_v7().to_string()),
            authorization: server_api::launch_policy::WorkerCreationAuthorization::Assignment {
                assignment: None,
            },
        }),
    )
    .await
    .unwrap();
    let plain = RuntimeWorkerRef::new(created.runtime_id, created.worker_id);
    let runtime = f.api().runtime.clone();
    let stopped = plain.clone();
    tokio::task::spawn_blocking(move || {
        runtime.stop_worker(&stopped, WorkerLifecycleRequest::default())
    })
    .await
    .unwrap()
    .unwrap();
    let response = WorkerRemovalService::new(f.api())
        .execute_target_removal(
            f.api().runtime.as_ref(),
            &plain,
            "plain Worker does not need Journal completion",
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
    let completed = f
        .api()
        .config_store
        .recover_worker_removal_execution(TEST_WORKSPACE_ID, &plain)
        .unwrap()
        .unwrap();
    assert!(
        f.api()
            .config_store
            .get_worker_input_handoff(&completed)
            .unwrap()
            .is_none()
    );
    assert!(
        f.api()
            .store
            .get_worker_registry(TEST_WORKSPACE_ID, &plain)
            .unwrap()
            .is_none()
    );
    assert!(f.model.inputs.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn partial_checkpoint_then_real_attempt_stop_recovers_same_input_before_source_removal() {
    let f = RemovalFixture::new().await;
    f.seed_active(vec![
        RemovalFixture::history(
            "partial-first",
            "first original gets a receipt-backed partial checkpoint",
        ),
        RemovalFixture::history(
            "partial-remaining",
            "the same immutable Job still owns these remaining original bytes",
        ),
    ]);
    record_scope(&f, &f.attr);
    assert_waiting(&f.remove().await);
    f.wait_for_input().await;
    f.assert_held();
    let removal = f.prepared();
    let jobs = f
        .api()
        .store
        .list_backend_journal_jobs(TEST_WORKSPACE_ID, &f.attr.session_id, None, 100)
        .unwrap();
    assert_eq!(jobs.len(), 1);
    let original_job = jobs[0].clone();
    let first = f
        .api()
        .store
        .get_backend_job_attempt(
            TEST_WORKSPACE_ID,
            &original_job.request.job_id,
            &crate::backend_job::attempt_id(
                &original_job.request.job_id,
                original_job.current_attempt,
            ),
        )
        .unwrap()
        .unwrap();
    let old_worker = first.worker.as_ref().unwrap().clone();
    let store = open_subjektiv_store(f.api()).unwrap();
    let host = JournalHostContext::validated_session(&store, f.attr.clone()).unwrap();
    let journal_id = store.journal_for_session(&host).unwrap().unwrap();
    // Inspect only the exact saved attempt and its immutable snapshot.
    let first_generation = store
        .retained_journal_generation(
            &host,
            &journal_id,
            &subjektiv::api::JobAttemptBinding {
                job_id: original_job.request.job_id.clone(),
                attempt_id: first.attempt_id.clone(),
            },
        )
        .unwrap()
        .unwrap();
    assert_eq!(first_generation.selected_ranges.len(), 2);
    let checkpoint_returned = f.model.partial_checkpoint.notified();
    f.model.set(ModelAction::PartialThenHold);
    tokio::time::timeout(Duration::from_secs(20), checkpoint_returned)
        .await
        .expect("the real first attempt saved a receipt-backed partial checkpoint");
    f.model.set(ModelAction::Hold);
    let record_id = format!("record:{}", first_generation.id);
    let checkpoint_id = format!("checkpoint:{}", first_generation.id);
    let saved_record = store
        .query_journal_operation(&host, &journal_id, &record_id)
        .unwrap()
        .unwrap();
    let saved_checkpoint = store
        .query_journal_operation(&host, &journal_id, &checkpoint_id)
        .unwrap()
        .unwrap();
    let partial = store.read_journal(&host, &journal_id).unwrap();
    assert_eq!((partial.process_order, partial.process_byte), (1, 0));
    assert!(store.journal_retention_required(&host).unwrap());
    assert!(
        subjektiv_journal::finish(f.api(), &old_worker).is_err(),
        "partial checkpoint cannot complete this Job"
    );
    assert_waiting(&f.remove().await);
    f.assert_held();
    // Stop the exact real Journal Controller. T841 must obtain its genuine Stop,
    // Host-drain and cleanup evidence before it can fence and replace this attempt.
    // This tests supported logical cancellation, not arbitrary OS process death.
    let runtime = f.api().runtime.clone();
    let stopped = old_worker.clone();
    let stop = tokio::task::spawn_blocking(move || {
        runtime.stop_worker(&stopped, WorkerLifecycleRequest::default())
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        stop.state,
        InternalWorkerOperationState::Accepted,
        "{stop:?}"
    );
    tokio::time::timeout(Duration::from_secs(10), async {
        while f
            .api()
            .runtime
            .backend_job_termination(&old_worker)
            .unwrap()
            .is_none()
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("exact real Controller/Feature termination receipt after Stop");
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let changed = f.model.changed.notified();
            if f.model
                .attempt_inputs
                .lock()
                .unwrap()
                .iter()
                .any(|(id, _)| id != &first.attempt_id)
            {
                break;
            }
            changed.await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "same-Job recovery stalled: {:?}",
            f.api()
                .store
                .list_backend_job_attempts(TEST_WORKSPACE_ID, &original_job.request.job_id)
                .unwrap()
        )
    });
    let retry_job = f
        .api()
        .store
        .get_backend_job(TEST_WORKSPACE_ID, &original_job.request.job_id)
        .unwrap()
        .unwrap();
    assert_eq!(retry_job.request.job_id, original_job.request.job_id);
    assert_eq!(retry_job.current_attempt, original_job.current_attempt + 1);
    assert_eq!(retry_job.input_digest, original_job.input_digest);
    assert!(
        retry_job.load_executable_request().unwrap().input
            == original_job.load_executable_request().unwrap().input,
        "retry must preserve the complete saved immutable input (body omitted)"
    );
    let retry_generation = store
        .retained_journal_generation(
            &host,
            &journal_id,
            &subjektiv::api::JobAttemptBinding {
                job_id: retry_job.request.job_id.clone(),
                attempt_id: crate::backend_job::attempt_id(
                    &retry_job.request.job_id,
                    retry_job.current_attempt,
                ),
            },
        )
        .unwrap()
        .unwrap();
    assert_eq!(retry_generation.job.job_id, first_generation.job.job_id);
    assert_ne!(
        retry_generation.job.attempt_id,
        first_generation.job.attempt_id
    );
    assert_eq!(
        retry_generation.selected_ranges,
        first_generation.selected_ranges
    );
    assert_eq!(
        retry_generation.initial_journal,
        first_generation.initial_journal
    );
    let rendered_attempts = f.model.attempt_inputs.lock().unwrap().clone();
    assert_eq!(rendered_attempts.len(), 2);
    assert!(
        rendered_attempts[0].1 == rendered_attempts[1].1,
        "compare actual model-rendered immutable bodies, not dispatch counts (body omitted)"
    );
    assert_eq!(
        store
            .query_journal_operation(&host, &journal_id, &record_id)
            .unwrap(),
        Some(saved_record)
    );
    assert_eq!(
        store
            .query_journal_operation(&host, &journal_id, &checkpoint_id)
            .unwrap(),
        Some(saved_checkpoint)
    );
    assert_eq!(
        (
            store
                .read_journal(&host, &journal_id)
                .unwrap()
                .process_order,
            store.read_journal(&host, &journal_id).unwrap().process_byte
        ),
        (1, 0)
    );
    assert!(
        subjektiv_journal::execute(f.api(), &old_worker, JournalJobRequest::ReadState).is_err()
    );
    let ended_first = f
        .api()
        .store
        .get_backend_job_attempt(
            TEST_WORKSPACE_ID,
            &original_job.request.job_id,
            &first.attempt_id,
        )
        .unwrap()
        .unwrap();
    assert_eq!(
        ended_first.worker_cleanup_state,
        Some(BackendJobWorkerCleanupState::Completed)
    );
    f.api()
        .require_backend_job_attempt_effects_ended(&ended_first)
        .unwrap();
    assert!(store.journal_retention_required(&host).unwrap());
    assert_waiting(&f.remove().await);
    f.assert_held();
    assert_eq!(f.prepared().plan.operation_id, removal.plan.operation_id);
    f.model.set(ModelAction::Record);
    // The retry consumes only the unreflected suffix from its actual ReadState.
    // Ordinary removal must wait for the retry to settle.
    f.wait_recorded().await;
    f.remove().await;
    f.wait_removed().await;
    let complete = store.read_journal(&host, &journal_id).unwrap();
    assert_eq!((complete.process_order, complete.process_byte), (2, 0));
    let mut covered = store
        .read_journal_operation_coverage(&host, &journal_id, &record_id, 0, 32)
        .unwrap()
        .items;
    covered.extend(
        store
            .read_journal_operation_coverage(
                &host,
                &journal_id,
                &format!("record:{}", retry_generation.id),
                0,
                32,
            )
            .unwrap()
            .items,
    );
    covered.sort_by_key(|range| (range.source.order, range.bytes.start));
    assert_eq!(
        covered, first_generation.selected_ranges,
        "saved first/retry receipts cover every immutable byte exactly once"
    );
    let completed_jobs = f
        .api()
        .store
        .list_backend_journal_jobs(TEST_WORKSPACE_ID, &f.attr.session_id, None, 100)
        .unwrap();
    assert_eq!(completed_jobs.len(), 1);
    assert_eq!(completed_jobs[0].state, BackendJobState::Completed);
    assert_eq!(completed_jobs[0].input_digest, original_job.input_digest);
    assert_job_teardown(f.api(), &completed_jobs[0]).await;
    assert!(!store.journal_retention_required(&host).unwrap());
    assert_eq!(f.prepared().plan.operation_id, removal.plan.operation_id);
    assert_eq!(
        f.prepared().plan.input_fingerprint,
        removal.plan.input_fingerprint
    );
}

pub(super) fn assert_waiting(response: &worker::WorkspaceResponse) {
    assert_eq!(
        response.status,
        StatusCode::ACCEPTED.as_u16(),
        "{}",
        response.body
    );
    let body: server_api::WorkerRemoveResponse = serde_json::from_str(&response.body).unwrap();
    assert!(!body.removed);
    assert!(
        body.observation().is_some(),
        "held response keeps its operation identity"
    );
}

fn assert_cleanup_waiting(status: StatusCode, body: &Value) {
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["results"].as_array().unwrap().len(), 1, "{body}");
    assert!(
        body["results"][0]["removal"]["operation_id"].is_string(),
        "held cleanup item must identify the removal: {body}"
    );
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
    let (retained, _) = f.seed_retained(vec![RemovalFixture::history(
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
    let mut unauthorized = request.clone();
    unauthorized["confirm_unrecorded_discard_target_ids"] = json!([target.clone()]);
    let (status, body) = f
        .cleanup_http_with_token(
            "POST",
            "cleanup-executions",
            Some(unauthorized),
            "invalid-fixture-token",
        )
        .await;
    assert!(
        matches!(
            status,
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN | StatusCode::NOT_FOUND
        ),
        "{status}: {body}"
    );
    assert!(!body.to_string().contains(&operation));
    assert_eq!(f.handoff(), before);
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
