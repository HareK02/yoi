//! Connected Backend → production Runtime factory → real Controller → Journal → signed
//! Host startup reader → persisted first input. Only the external model stream is scripted.
//! Browser authentication is outside this regression: creation enters the real scoped handler.
//! Policy regressions reuse the parent's canonical source/SQLite RuntimeFixture with
//! recording Runtime execution; those cases do not claim real Controller/model execution.
//! Pending-head repair starts from never-started saved catalog/metadata fixtures, not
//! a successful create or a stopped Controller. Its repair and Host I/O are production.
use super::*;
use agen::llm_client::{
    LlmClient, Request,
    error::ClientError,
    event::{Event, StopReason},
    types::Item,
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

use super::super::restored_parent_control_tests::connected_restore_tempdir;

#[path = "session_embedded_binding_tests.rs"]
mod signed_session_binding;

fn connected_subject_permissions(
    subject: &str,
) -> Vec<server_api::authorization::ScopedPermission> {
    JOURNAL_OPERATIONS
        .iter()
        .copied()
        .chain([
            "memory.extract.read",
            "memory.extract.supply",
            "memory.resident.read",
            "memory.resident.supply",
            "memory.consolidation.request",
            "memory.consolidation.supply",
            "memory.surface.prepare",
            "memory.surface.supply",
            "memory.surface.publish",
            "memory.surface.fail",
            "memory.staging.list",
            "memory.staging.read",
            "memory.candidate.decide",
            "memory.query",
            "memory.read",
            "memory.changes.list",
        ])
        .map(|operation| server_api::authorization::ScopedPermission {
            operation: operation.into(),
            resource: server_api::authorization::PermissionResource::Subject {
                workspace_id: TEST_WORKSPACE_ID.into(),
                subject_id: subject.into(),
            },
        })
        .collect()
}

#[derive(Clone, Default)]
pub(in crate::server::tests) struct ConnectedJournalModel {
    dialogs: Arc<Mutex<Vec<Request>>>,
    journal_inputs: Arc<Mutex<Vec<String>>>,
    journal_observations: Arc<Mutex<Vec<Value>>>,
    lifecycle_storage: Arc<Mutex<Option<crate::WorkspaceFeatureStorage>>>,
    clock: Arc<Mutex<Option<std::time::Instant>>>,
    http_observations: Arc<Mutex<Vec<Value>>>,
    poll_observations: Arc<Mutex<Vec<Value>>>,
}

impl ConnectedJournalModel {
    fn elapsed_micros(&self) -> u64 {
        self.clock.lock().unwrap().as_ref().map_or(0, |clock| {
            clock.elapsed().as_micros().min(u64::MAX as u128) as u64
        })
    }

    fn observe_bounded(observations: &Mutex<Vec<Value>>, value: Value) {
        let mut observations = observations.lock().unwrap();
        if observations.len() == 64 {
            observations.remove(0);
        }
        observations.push(value);
    }

    fn journal_response(request: &Request) -> Vec<Event> {
        // Consume the actual Controller-rendered input, not a fixture generation or
        // a Source tool response. Decode also checks complete bodies/ranges/digests.
        let envelope = request
            .items
            .iter()
            .filter_map(Item::as_text)
            .find(|text| text.lines().any(|line| line.starts_with("input_json: ")))
            .expect("rendered immutable Backend Job envelope");
        let input_json = envelope
            .lines()
            .find_map(|line| line.strip_prefix("input_json: "))
            .unwrap();
        let input_value: Value = serde_json::from_str(input_json).unwrap();
        let frozen = subjektiv::journal::recording::JournalInput::decode(&input_value).unwrap();
        assert_eq!(
            serde_json::to_string(&input_value).unwrap(),
            input_json,
            "render preserves the exact persisted JSON bytes"
        );
        assert!(frozen.capture.entries().all(|entry| matches!(
            &entry.body, session_store::capture::CaptureBody::CanonicalPublic { text, .. } if !text.is_empty())));
        let ranges = serde_json::to_value(&frozen.selected_ranges).unwrap();
        // Runtime Controllers deliberately retain alias-routed core schemas for their
        // lifetime even with zero attachments. Verify invocation authority, not schema
        // absence (standalone Internal Jobs use a different composition).
        for (id, tool, input) in [
            (
                "denied-bash",
                "Bash",
                json!({"command":"printf JOURNAL_MUST_NOT_EXECUTE","cwd":"."}),
            ),
            (
                "denied-read",
                "Read",
                json!({"file_path":"journal-must-not-be-readable"}),
            ),
        ] {
            if let Some(error) = request.items.iter().find_map(|item| match item {
                Item::ToolResult {
                    call_id, is_error, ..
                } if call_id == id => Some(*is_error),
                _ => None,
            }) {
                assert!(
                    error,
                    "Journal Job unexpectedly gained {tool} Workdir authority"
                );
            } else {
                return vec![
                    Event::tool_use_start(0, id, tool),
                    Event::tool_input_delta(0, input.to_string()),
                    Event::tool_use_stop(0),
                ];
            }
        }
        let result = |id: &str| -> Option<Value> {
            request.items.iter().find_map(|item| match item {
                Item::ToolResult {
                    call_id,
                    content,
                    is_error,
                    summary,
                    ..
                } if call_id == id => {
                    assert!(!is_error, "{id}: {summary}; {content:?}");
                    Some(
                        content
                            .as_deref()
                            .map(|text| serde_json::from_str(text).unwrap())
                            .unwrap_or(Value::Null),
                    )
                }
                _ => None,
            })
        };
        if result("submit").is_some() {
            return vec![
                Event::text_block_start(0),
                Event::text_delta(0, "saved"),
                Event::text_block_stop(0, Some(StopReason::EndTurn)),
            ];
        }
        let (tool, id, input) = if result("checkpoint").is_some() {
            ("SubmitBackendJobResult", "submit", json!({"result":{}}))
        } else if let Some(position) = result("position") {
            let state = result("state").unwrap();
            (
                "CheckpointJournal",
                "checkpoint",
                json!({
                    "request_id":format!("checkpoint:{}",state["value"]["generation_id"].as_str().unwrap()),
                    "expected_state":position["value"]["state_token"],
                    "action":{"action":"checkpoint","record_operation_ids":[format!("record:{}",state["value"]["generation_id"].as_str().unwrap())]},
                    "covered_ranges":ranges,
                }),
            )
        } else if let Some(record) = result("record") {
            let state = result("state").unwrap();
            (
                "UpdateJournalPosition",
                "position",
                json!({
                    "request_id":format!("position:{}",state["value"]["generation_id"].as_str().unwrap()),
                    "expected_state":record["value"]["state_token"],
                    "action":{"action":"update_position","current_position":"CONNECTED_HANDOFF: partially implemented; outcome unconfirmed"},
                    "covered_ranges":[],
                }),
            )
        } else if let Some(state) = result("state") {
            let state = &state["value"];
            assert_eq!(
                state["selected_ranges"], ranges,
                "mutation coverage must come from the rendered frozen input"
            );
            assert_eq!(
                state["initial_journal"]["state_token"],
                input_value["initial_state_token"]
            );
            let (tool, action) = if state["current_open"].is_null() {
                (
                    "CreateJournalEntry",
                    json!({"action":"create","title":"Connected handoff","body":"CONNECTED_HANDOFF: proposed A, user chose B; only partial work performed.","ongoing":"Remaining work; do not claim success","state":"open","source_end":null,"correction_refs":[]}),
                )
            } else {
                (
                    "RewriteJournalEntry",
                    json!({"action":"rewrite","entry_id":state["current_open"]["id"],"title":"Connected handoff","body":"CONNECTED_HANDOFF: B selected; partial work remains.","ongoing":"Remaining work; result unknown"}),
                )
            };
            (
                tool,
                "record",
                json!({
                    "request_id":format!("record:{}",state["generation_id"].as_str().unwrap()),
                    "expected_state":state["current_journal"]["state_token"],
                    "action":action,"covered_ranges":ranges,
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
        for forbidden in ["MemoryApplyCandidate", "SubjektivSessionRead"] {
            assert!(
                !request
                    .tools
                    .iter()
                    .any(|definition| definition.name == forbidden),
                "Journal exposed forbidden {forbidden}: {:?}",
                request
                    .tools
                    .iter()
                    .map(|tool| &tool.name)
                    .collect::<Vec<_>>()
            );
        }
        vec![
            Event::tool_use_start(0, id, tool),
            Event::tool_input_delta(0, input.to_string()),
            Event::tool_use_stop(0),
        ]
    }
}

#[async_trait::async_trait]
impl LlmClient for ConnectedJournalModel {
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
            let envelope = request
                .items
                .iter()
                .filter_map(Item::as_text)
                .find(|text| text.lines().any(|line| line.starts_with("input_json: ")))
                .expect("actual Journal input in model render")
                .to_owned();
            let mut inputs = self.journal_inputs.lock().unwrap();
            if !inputs.contains(&envelope) {
                inputs.push(envelope);
            }
            drop(inputs);
            let mut observations = self.journal_observations.lock().unwrap();
            if observations.len() == 16 {
                observations.remove(0);
            }
            observations.push(json!({
                "observed_at": Utc::now().to_rfc3339(),
                "elapsed_micros": self.elapsed_micros(),
                "lifecycle_manager": self.lifecycle_storage.lock().unwrap().as_ref()
                    .map(|storage| { let timing = storage.lifecycle_observation(); json!({
                        "acquisitions":timing.acquisitions,"sync_attempts":timing.sync_attempts,
                        "sync_nanoseconds":timing.sync_nanoseconds,"lock_attempts":timing.lock_attempts,
                        "lock_nanoseconds":timing.lock_nanoseconds,"failed_syncs":timing.failed_syncs,
                        "failed_locks":timing.failed_locks,
                    }) }),
                "tool_results": request.items.iter().rev().filter_map(|item| match item {
                    Item::ToolResult { call_id, is_error, summary, .. } =>
                        Some(json!({"call_id":call_id,"is_error":is_error,"summary":summary.chars().take(256).collect::<String>()})),
                    _ => None,
                }).take(16).collect::<Vec<_>>(),
            }));
            drop(observations);
            Self::journal_response(&request)
        } else if request.tools.iter().any(|tool| {
            matches!(
                tool.name.as_str(),
                "SubmitBackendJobResult" | "SubmitMemorySurface"
            )
        }) {
            // The real companion also requests an empty Memory consolidation Job. Keep that
            // lifecycle real without counting its model requests as main-body dialog requests.
            if request.items.iter().any(|item| matches!(item, Item::ToolResult { call_id, is_error, .. } if call_id == "empty-memory" && !is_error)) {
                vec![Event::text_block_start(0), Event::text_delta(0, "empty Memory acknowledged"), Event::text_block_stop(0, Some(StopReason::EndTurn))]
            } else {
                let (tool, input) = if request.tools.iter().any(|tool| tool.name == "SubmitMemorySurface") {
                    ("SubmitMemorySurface", json!({"points":[]}))
                } else {
                    let input: Value = request.items.iter().filter_map(Item::as_text).find_map(|text| text.lines().find_map(|line| line.strip_prefix("input_json: "))).map(|input| serde_json::from_str(input).unwrap()).expect("Backend Memory Job envelope");
                    assert_eq!(input["candidate_ids"], json!([]));
                    ("SubmitBackendJobResult", json!({"result":{"subject_id":input["subject_id"],"candidate_ids":[]}}))
                };
                vec![Event::tool_use_start(0, "empty-memory", tool), Event::tool_input_delta(0, input.to_string()), Event::tool_use_stop(0)]
            }
        } else {
            self.dialogs.lock().unwrap().push(request);
            vec![
                Event::text_block_start(0),
                Event::text_delta(
                    0,
                    "Partial B implementation; remaining work is not confirmed.",
                ),
                Event::text_block_stop(0, Some(StopReason::EndTurn)),
            ]
        };
        Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok))))
    }
    fn clone_boxed(&self) -> Box<dyn LlmClient> {
        Box::new(self.clone())
    }
}

async fn connected_create(api: &WorkspaceApi, subject: &str, name: &str) -> RuntimeWorkerRef {
    let Json(created) = create_workspace_worker_as_owner(
        State(api.clone()),
        HeaderMap::new(),
        Json(CreateWorkspaceWorkerRequest {
            runtime_id: EMBEDDED_WORKER_RUNTIME_ID.into(), display_name: name.into(),
            singleton_key: None, profile: Some("builtin:companion".into()),
            initial_submit: vec![protocol::Segment::Text { content: "User chose B rather than A. Continue the partial work without assuming success.".into() }],
            workdir_attachments: vec![],
            feature_connections: crate::server::subjektiv_worker_initialization::subject_connection(subject.into()).unwrap(), control_operation_id: Some(uuid::Uuid::now_v7().to_string()), authorization: server_api::launch_policy::WorkerCreationAuthorization::Assignment { assignment: None },
        }),
    ).await.unwrap();
    RuntimeWorkerRef::new(created.runtime_id, created.worker_id)
}

// Keep the fixture Host reactor runnable while a synchronous Runtime Stop
// waits for Controller/Feature shutdown and its final Host callbacks.
async fn connected_stop_worker(
    api: &WorkspaceApi,
    worker: &RuntimeWorkerRef,
) -> std::result::Result<crate::hosts::WorkerLifecycleResult, RuntimeRegistryError> {
    let runtime = api.runtime.clone();
    let worker = worker.clone();
    tokio::task::spawn_blocking(move || {
        runtime.stop_worker(&worker, WorkerLifecycleRequest::default())
    })
    .await
    .unwrap()
}

async fn connected_wait_for_recording(
    api: &WorkspaceApi,
    store: &crate::subjektiv::SubjektivStore,
    attr: &crate::subjektiv::SubjectSessionAttribution,
    model: &ConnectedJournalModel,
    phase: &str,
) {
    let host = JournalHostContext::validated_session(store, attr.clone()).unwrap();
    // Completion includes real Controller/Host teardown after the final
    // checkpoint; allow that additional phase under concurrent suite load.
    tokio::time::timeout(std::time::Duration::from_secs(90), async {
        loop {
            let poll_started = model.elapsed_micros();
            let jobs = api
                .store
                .list_backend_journal_jobs(TEST_WORKSPACE_ID, &attr.session_id, None, 100)
                .unwrap();
            let ready = !jobs.is_empty()
                && jobs
                    .iter()
                    .all(|job| job.state == BackendJobState::Completed)
                && store
                    .journal_for_session(&host)
                    .unwrap()
                    .is_some_and(|journal| {
                        store
                            .active_journal_generation(&host, &journal)
                            .unwrap()
                            .is_none()
                    })
                && !store.journal_retention_required(&host).unwrap()
                && jobs.iter().all(|job| {
                    subjektiv_journal::require_job_effects_ended(api, job).is_ok()
                        && api.store.list_backend_job_attempts(TEST_WORKSPACE_ID, &job.request.job_id)
                            .unwrap().iter().all(|attempt| {
                                attempt.worker.is_none() || (
                                    attempt.worker_cleanup_state == Some(BackendJobWorkerCleanupState::Completed)
                                    && crate::backend_job_host_effects::JobHostEffects::try_fence_retained(
                                        &api.config.database_path, attempt,
                                    ).is_ok()
                                )
                            })
                })
                && api
                    .runtime
                    .worker(&RuntimeWorkerRef::new(&attr.runtime_id, &attr.worker_id))
                    .unwrap()
                    .worker_state
                    .is_some_and(|state| state.catalog_status() == protocol::WorkerStatus::Idle);
            ConnectedJournalModel::observe_bounded(&model.poll_observations,
                json!({"phase":phase,"start_micros":poll_started,
                    "end_micros":model.elapsed_micros()}));
            if ready {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        let jobs = api.store
            .list_backend_journal_jobs(TEST_WORKSPACE_ID, &attr.session_id, None, 100)
            .unwrap();
        let attempts = jobs.iter().map(|job| {
            let history = api.store.list_backend_job_attempts(TEST_WORKSPACE_ID, &job.request.job_id).unwrap();
            let workers = history.iter().filter_map(|attempt| attempt.worker.as_ref())
                .map(|worker| (worker.clone(), api.runtime.worker(worker)))
                .collect::<Vec<_>>();
            (job.request.job_id.clone(), history, workers)
        }).collect::<Vec<_>>();
        panic!(
            "real Controller recording did not complete: phase={phase}; jobs={jobs:?}; attempts={attempts:?}; recovery_owners={:?}; cleanup_owners={:?}; model_observations={:?}; http_observations={:?}; poll_observations={:?}",
            api.backend_job_recovery.recovery_owner_ids(),
            api.backend_job_recovery.cleanup_owner_ids(),
            model.journal_observations.lock().unwrap(),
            model.http_observations.lock().unwrap(),
            model.poll_observations.lock().unwrap(),
        )
    });
    eprintln!(
        "recording progress timing: phase={phase}; model={:?}; http={:?}; polls={:?}",
        model.journal_observations.lock().unwrap(),
        model.http_observations.lock().unwrap(),
        model.poll_observations.lock().unwrap()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn backend_real_runtime_journal_release_and_next_body_persisted_startup() {
    let dir = connected_restore_tempdir();
    init_clean_git_workspace(dir.path());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut config = test_server_config(dir.path());
    config.backend_base_url = Some(format!("http://{}", listener.local_addr().unwrap()));
    let control = Arc::new(test_control_store(&config));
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
    let model = ConnectedJournalModel::default();
    let model_factory = model.clone();
    let audience = embedded_runtime_request_audience(&config).unwrap();
    let execution = worker_runtime::worker_backend::WorkerRuntimeExecutionBackend::new(
        worker_runtime::worker_backend::ProfileRuntimeWorkerFactory::new(
            config.workspace_execution_root.clone(),
        )
        .with_embedded_worker_mutation_dispatcher(EMBEDDED_WORKER_RUNTIME_ID, dispatcher.clone())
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
        .with_spawn_model_client_factory(move || Box::new(model_factory.clone())),
    )
    .unwrap();
    let api = WorkspaceApi::new_with_execution_backend_and_broker(
        config,
        control,
        Arc::new(execution),
        broker,
        HostExecutors::default(),
        Some(dispatcher),
    )
    .await
    .unwrap();
    seed_test_delivery_binding(&api);
    *model.clock.lock().unwrap() = Some(std::time::Instant::now());
    *model.lifecycle_storage.lock().unwrap() = Some(api.feature_storage.clone());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let observed = requests.clone();
    let timing_model = model.clone();
    let app = build_router(api.clone()).layer(axum::middleware::from_fn(
        move |request: axum::extract::Request, next: axum::middleware::Next| {
            let observed = observed.clone();
            let timing_model = timing_model.clone();
            async move {
                let path = request.uri().path().to_string();
                let started = timing_model.elapsed_micros();
                ConnectedJournalModel::observe_bounded(&timing_model.http_observations,
                    json!({"event":"ingress","path":path.chars().take(256).collect::<String>(),"start_micros":started}));
                let response = next.run(request).await;
                ConnectedJournalModel::observe_bounded(&timing_model.http_observations,
                    json!({"event":"return","path":path.chars().take(256).collect::<String>(),
                        "start_micros":started,"end_micros":timing_model.elapsed_micros(),
                        "status":response.status().as_u16()}));
                observed.lock().unwrap().push((path, response.status()));
                response
            }
        },
    ));
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let store = open_subjektiv_store(&api).unwrap();
    let subject = create_journal_subject_as_owner(&api, "connected-handoff").await;
    // Exercise creation-time authority through real recording and startup callbacks,
    // without a management grant or an execution/delegation policy replacement.
    let initial_policy = store.current_subject_policy(&subject.id).unwrap().unwrap();
    assert_eq!(
        initial_policy.delegation,
        server_api::authorization::subject_default_delegation_assignment()
    );
    let old = connected_create(&api, &subject.id, "connected-old-body").await;
    let old_attr = store
        .subject_session_attributions(&subject.id)
        .unwrap()
        .into_iter()
        .find(|attr| attr.worker_id == old.worker_id)
        .unwrap();
    connected_wait_for_recording(&api, &store, &old_attr, &model, "first-body").await;
    let old_host = JournalHostContext::validated_session(&store, old_attr.clone()).unwrap();
    let old_binding = JournalWriterBinding {
        subject_id: subject.id.clone(),
        runtime_id: old.runtime_id.clone(),
        worker_id: old.worker_id.clone(),
        binding_id: old_host.writer_binding_id().unwrap().into(),
    };
    // Already reflected history must still enter a finite owning Job on release.
    // Real checkpoint/attempt completion is not an input handoff receipt.
    let recorded = api
        .store
        .list_backend_journal_jobs(TEST_WORKSPACE_ID, &old_attr.session_id, None, 100)
        .unwrap();
    // Compare actual render with the durable identity, even if completion already
    // reclaimed the input body. Reconstituting only for comparison is test-local.
    for saved in &recorded {
        let inputs = model.journal_inputs.lock().unwrap();
        let prefix = format!("job_id: {}", saved.request.job_id);
        let rendered = inputs
            .iter()
            .find(|text| text.lines().any(|line| line == prefix))
            .expect("every saved Journal Job reached the real Controller");
        let actual = rendered
            .lines()
            .find_map(|line| line.strip_prefix("input_json: "))
            .unwrap();
        let mut original = saved.request.clone();
        original.input = serde_json::from_str(actual).unwrap();
        assert_eq!(original.input_digest().unwrap(), saved.input_digest);
        let attempt = crate::backend_job::attempt_id(&saved.request.job_id, saved.current_attempt);
        assert_eq!(*rendered, original.worker_input(&attempt).unwrap());
        let input = subjektiv::journal::recording::JournalInput::decode(&original.input).unwrap();
        assert_eq!(input.capture.session_id(), old_attr.session_id);
        assert!(actual.contains("User chose B rather than A"));
        assert!(actual.contains("Partial B implementation"));
    }
    let incomplete = json!({
        "worker":old,"binding_id":old_binding.binding_id,"operation_id":"connected-incomplete-release",
    });
    let released = subjektiv_journal::release_subject(
        &api,
        serde_json::from_value(incomplete.clone()).unwrap(),
    )
    .unwrap();
    assert_eq!(
        released.state,
        runtime_api::SubjectReleaseState::Disconnected
    );
    assert!(!store.journal_writer_active(&old_binding).unwrap());
    assert!(
        !api.config_store
            .subject_release_pending(TEST_WORKSPACE_ID, &old)
            .unwrap()
    );
    let recording = api
        .config_store
        .get_subject_release_input_handoff(TEST_WORKSPACE_ID, &old)
        .unwrap()
        .unwrap();
    assert!(
        recording.released
            && recording.handoff.handoff_status == crate::store::InputHandoffStatus::Admitted
    );
    assert!(!recording.handoff.members.is_empty());
    // Replay the same release without reopening the terminal input handoff or body.
    let release =
        subjektiv_journal::release_subject(&api, serde_json::from_value(incomplete).unwrap())
            .unwrap();
    assert_eq!(
        release.state,
        runtime_api::SubjectReleaseState::Disconnected
    );
    assert!(!store.journal_writer_active(&old_binding).unwrap());
    let key = crate::subjektiv::subject_worker_singleton_key(&subject.id).unwrap();
    assert!(
        api.store
            .current_worker_singleton_owner(TEST_WORKSPACE_ID, &key)
            .unwrap()
            .is_none()
    );
    let stopped = connected_stop_worker(&api, &old).await.unwrap();
    assert_eq!(stopped.state, InternalWorkerOperationState::Accepted);
    let removed = WorkerRemovalService::new(&api)
        .execute_target_removal(
            api.runtime.as_ref(),
            &old,
            "connected regression removes prior body",
            None,
        )
        .await
        .unwrap();
    assert_eq!(removed.status, StatusCode::OK.as_u16(), "{}", removed.body);
    assert!(api.runtime.worker(&old).is_err());
    let original_root = api
        .config
        .embedded_runtime_store_root
        .join("workers")
        .join(&old.worker_id)
        .join("session");
    assert!(
        !original_root.exists(),
        "prior Worker original Session must actually be removed before startup"
    );
    // Purge retained original archive through Runtime, not fixture filesystem deletion.
    // Journal text is independent and remains readable for new-body startup.
    if let Some(archive) = api
        .config_store
        .worker_tombstone(TEST_WORKSPACE_ID, &old)
        .unwrap()
        .and_then(|t| t.archive_id)
    {
        api.runtime
            .session_material_erase(
                &old.runtime_id,
                runtime_api::SessionMaterialEraseRequest {
                    workspace_id: TEST_WORKSPACE_ID.into(),
                    source: runtime_api::SessionPublicSource::Archived {
                        archive_id: archive.clone(),
                    },
                    expected_session_id: old_attr.session_id.clone(),
                },
            )
            .unwrap();
        assert!(
            !api.config
                .embedded_runtime_store_root
                .join("archives/workers")
                .join(archive)
                .join("session")
                .exists()
        );
    }
    let next = connected_create(&api, &subject.id, "connected-next-body").await;
    assert_ne!(next, old);
    let next_attr = store
        .subject_session_attributions(&subject.id)
        .unwrap()
        .into_iter()
        .find(|attr| attr.worker_id == next.worker_id)
        .unwrap();
    assert_ne!(next_attr.session_id, old_attr.session_id);
    connected_wait_for_recording(&api, &store, &next_attr, &model, "next-body").await;

    // Read actual Session files produced by the real Controller; no fixture Session append,
    // startup-item injection, fake disconnect or store-only simulation is used in this test.
    use session_store::Store as _;
    let session = session_store::WorkerSessionStore::open_read_only(
        api.config
            .embedded_runtime_store_root
            .join("workers")
            .join(&next.worker_id)
            .join("session"),
    )
    .unwrap();
    let session_id = next_attr.session_id.parse().unwrap();
    let segments = session.list_segments(session_id).unwrap();
    assert_eq!(segments.len(), 1);
    let entries = session.read_all_read_only(session_id, segments[0]).unwrap();
    #[derive(serde::Deserialize)]
    struct SavedJournal {
        snapshot: serde_json::Value,
        snapshot_sha256: String,
        prompt_provenance: session_store::PromptRenderProvenance,
    }
    let startup: Vec<_> = entries
        .iter()
        .enumerate()
        .filter_map(|(index, log)| {
            let session_store::LogEntry::AnnotatedSystemItem { entry, .. } = log else {
                return None;
            };
            let payload = entry
                .metadata
                .input_metadata
                .as_ref()?
                .feature_payload()?
                .decode::<SavedJournal>("journal:startup", 1)
                .ok()?;
            Some((index, payload, entry.item.history_text()))
        })
        .collect();
    assert_eq!(startup.len(), 1, "startup must be durably committed once");
    let (startup_index, payload, body) = &startup[0];
    let snapshot = &payload.snapshot;
    let digest = &payload.snapshot_sha256;
    let provenance = &payload.prompt_provenance;
    let first_input = entries
        .iter()
        .position(|entry| matches!(entry, session_store::LogEntry::AnnotatedUserInput { .. }))
        .expect("new body persisted its initial human input");
    assert!(
        *startup_index < first_input,
        "startup reference must be persisted before the first human input/model request"
    );
    assert_eq!(snapshot["subject_id"], subject.id);
    assert_eq!(
        snapshot["journals"][0]["source_session_id"], old_attr.session_id,
        "Host-selected writer predecessor must lead the snapshot"
    );
    assert!(body.contains("CONNECTED_HANDOFF"));
    assert_eq!(
        provenance.logical_name,
        "internal.subjektiv_journal_startup"
    );
    assert_eq!(
        *digest,
        Sha256::digest(serde_json::to_vec(snapshot).unwrap())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    );
    let dialogs = model.dialogs.lock().unwrap();
    assert!(dialogs.len() >= 2);
    assert!(
        dialogs[1]
            .items
            .iter()
            .filter_map(Item::as_text)
            .any(|text| text.contains(body)),
        "first new-body model request must contain the same persisted startup body"
    );
    drop(dialogs);
    let requests = requests.lock().unwrap();
    assert_eq!(
        requests
            .iter()
            .filter(
                |(path, status)| path.ends_with("/subjektiv/journal/startup")
                    && *status == StatusCode::OK
            )
            .count(),
        2,
        "both bodies must use the authenticated HTTP Host startup reader"
    );
    assert!(
        requests.iter().any(
            |(path, status)| path.ends_with("/subjektiv/sessions") && *status == StatusCode::OK
        )
    );
    drop(requests);
    let connection = connected_host_reader(&api, &next, &next_attr.session_id);
    let before = store
        .journal_resume_state(
            &JournalHostContext::validated_session(&store, next_attr.clone()).unwrap(),
            &store
                .journal_for_session(
                    &JournalHostContext::validated_session(&store, next_attr.clone()).unwrap(),
                )
                .unwrap()
                .unwrap(),
        )
        .unwrap();
    let (startup, compacted) = tokio::task::spawn_blocking(move || {
        (
            connection.journal_startup_context().unwrap(),
            connection.journal_compaction_context().unwrap(),
        )
    })
    .await
    .unwrap();
    assert_eq!(startup.journals[0].source_session_id, old_attr.session_id);
    assert_eq!(
        compacted.journals[0].source_session_id,
        next_attr.session_id
    );
    assert_eq!(compacted.journals[0].state_token, before.0.state_token);
    assert_eq!(compacted.journals[0].process_order, before.0.process_order);
    assert_eq!(compacted.journals[0].process_byte, before.0.process_byte);
    assert_eq!(
        store
            .journal_resume_state(
                &JournalHostContext::validated_session(&store, next_attr.clone()).unwrap(),
                &before.0.id
            )
            .unwrap(),
        before
    );
    assert_eq!(
        store.current_subject_policy(&subject.id).unwrap(),
        Some(initial_policy),
        "recording and startup must not rewrite the initial policy"
    );
    for (worker, session) in [
        (&old, old_attr.session_id.as_str()),
        (&next, old_attr.session_id.as_str()),
        (&next, "unattributed-session"),
    ] {
        let connection = connected_host_reader(&api, worker, session);
        assert!(
            tokio::task::spawn_blocking(move || connection.journal_compaction_context())
                .await
                .unwrap()
                .is_err()
        );
    }
    server.abort();
}

#[tokio::test]
async fn signed_compaction_read_does_not_contact_runtime_or_wait_for_active_generation_and_rejects_jobs()
 {
    let dir = tempfile::tempdir().unwrap();
    let mut api = test_api(dir.path()).await;
    let identity = worker_runtime::auth::RuntimeIdentityMaterial::generate("runtime-test").unwrap();
    configure_runtime_request_auth(&mut api, &identity, "runtime-test");
    let store = open_subjektiv_store(&api).unwrap();
    let subject = store
        .create_subject(crate::subjektiv::SubjectRole::new("snapshot").unwrap())
        .unwrap();
    let reserve = |key: String, operation: &str| {
        api.config_store
            .reserve_worker_create(
                TEST_WORKSPACE_ID,
                "runtime-test",
                operation,
                &"f".repeat(64),
                Some(&key),
            )
            .unwrap()
            .worker_id
            .to_string()
    };
    let body = reserve(
        crate::subjektiv::subject_worker_singleton_key(&subject.id).unwrap(),
        "body",
    );
    let job = reserve(
        format!("{SUBJEKTIV_CONSOLIDATION_SINGLETON_PREFIX}{}", subject.id),
        "job",
    );
    let attr = store
        .record_session_attribution(
            crate::subjektiv::SubjectSessionAttribution::new(
                &subject.id,
                "runtime-test",
                &body,
                "committed-session",
            )
            .unwrap(),
        )
        .unwrap();
    let host = bind_fixture_session(&api, &store, attr);
    let range = JournalSourceRange {
        source: JournalSource {
            session_id: "committed-session".into(),
            pointer: JournalSourcePointer {
                segment_id: uuid::Uuid::now_v7(),
                entry_ref: "E0".into(),
            },
            order: 0,
            content_sha256: "f".repeat(64),
            total_bytes: 10,
        },
        bytes: JournalByteRange { start: 0, end: 10 },
    };
    let id = store
        .accept_journal_sources(&host, "pending", &[range.clone()])
        .unwrap();
    let generation = store
        .prepare_journal_generation(
            &host,
            &id,
            subjektiv::api::JobAttemptBinding {
                job_id: "active-job".into(),
                attempt_id: "attempt".into(),
            },
            vec![range],
        )
        .unwrap();
    let expected = store.journal_compaction_snapshot(&host).unwrap();
    let path = format!("/api/w/{TEST_WORKSPACE_ID}/subjektiv/journal/compaction");
    let app = build_router(api.clone());
    for (worker, session, status) in [
        (&body, "committed-session", StatusCode::OK),
        (&job, "committed-session", StatusCode::FORBIDDEN),
        (&body, "foreign-session", StatusCode::FORBIDDEN),
    ] {
        let response = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            app.clone().oneshot(runtime_source_request(
                &identity,
                Some(worker),
                "POST",
                &path,
                serde_json::to_vec(&JournalCompactionRequest {
                    session_id: session.into(),
                })
                .unwrap(),
            )),
        )
        .await
        .expect("snapshot must not wait for an unavailable Runtime or active generation")
        .unwrap();
        assert_eq!(response.status(), status);
        if status == StatusCode::OK {
            let snapshot: subjektiv::journal::startup::JournalStartupSnapshot =
                serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap())
                    .unwrap();
            assert_eq!(snapshot, expected);
        }
    }
    let response = app
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri(&path)
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&JournalCompactionRequest {
                        session_id: "committed-session".into(),
                    })
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(store.journal_compaction_snapshot(&host).unwrap(), expected);
    assert_eq!(
        store.active_journal_generation(&host, &id).unwrap(),
        Some(generation)
    );
}

fn connected_host_reader(
    api: &WorkspaceApi,
    worker: &RuntimeWorkerRef,
    session: &str,
) -> worker::subjektiv::SubjektivHostConnection {
    let audience = embedded_runtime_request_audience(&api.config).unwrap();
    let client = worker_runtime::worker_source::RuntimeOwnedWorkspaceClient::new(
        TEST_WORKSPACE_ID,
        api.config.backend_base_url.as_ref().unwrap(),
        &worker.runtime_id,
        &worker.worker_id,
    )
    .with_runtime_request_source(&EMBEDDED_RUNTIME_REQUEST_IDENTITY, audience);
    let language = api.config_store.with_conn(|conn| {
        Ok(conn.query_row(
            "SELECT subjektiv_memory_language FROM worker_create_reservations WHERE workspace_id=?1 AND runtime_id=?2 AND worker_id=?3",
            rusqlite::params![TEST_WORKSPACE_ID, worker.runtime_id, worker.worker_id],
            |row| row.get::<_, String>(0),
        )?)
    }).unwrap();
    let mut config = manifest::ResolvedSubjektivFeatureConfig::default();
    config.profile.enabled = true;
    config
        .bind_workspace_settings(manifest::SubjektivMemorySettingsSnapshot {
            workspace_id: TEST_WORKSPACE_ID.into(),
            language,
        })
        .unwrap();
    worker::subjektiv::SubjektivHostConnection::new(
        worker::subjektiv::BackendSubjektivHost::from_resolved_config(&config, Arc::new(client))
            .unwrap()
            .unwrap(),
        worker::subjektiv::SubjektivHostContext {
            worker_id: worker.worker_id.clone(),
            session_id: session.into(),
        },
    )
    .unwrap()
}

// This wrapper changes timing only. Production owns reconstruction, recovery,
// activation and cleanup; the real SQLite trust binding supplies the denial.
#[derive(Default)]
struct RestoreAuthProbe {
    prepared: tokio::sync::Notify,
    release: tokio::sync::Notify,
    prepares: std::sync::atomic::AtomicUsize,
    activations: std::sync::atomic::AtomicUsize,
    publications: std::sync::atomic::AtomicUsize,
    handles: Mutex<Vec<worker::WorkerHandle>>,
    controller_tasks: Mutex<Vec<tokio::task::AbortHandle>>,
    operations: Mutex<Vec<Value>>,
    repairs: Mutex<Vec<bool>>,
    repair_operations: Mutex<Vec<Value>>,
    stops: Mutex<
        Vec<(
            worker_runtime::execution::WorkerExecutionStopRequest,
            worker_runtime::execution::WorkerExecutionResult,
        )>,
    >,
    gate_repair: std::sync::atomic::AtomicBool,
    repairing: tokio::sync::Notify,
    release_repair: tokio::sync::Notify,
}

struct RestoreAuthFactory {
    inner: worker_runtime::worker_backend::ProfileRuntimeWorkerFactory,
    probe: Arc<RestoreAuthProbe>,
}

#[async_trait::async_trait]
impl worker_runtime::worker_backend::RuntimeWorkerFactory for RestoreAuthFactory {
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
        self.inner.fetch_workspace_config(request).await
    }

    fn retained_session_snapshot(
        &self,
        worker_ref: &worker_runtime::identity::WorkerRef,
    ) -> std::result::Result<
        session_store::RetainedSessionSnapshot,
        session_store::RetainedSnapshotReadError,
    > {
        self.inner.retained_session_snapshot(worker_ref)
    }

    fn retained_session_history_page(
        &self,
        worker_ref: &worker_runtime::identity::WorkerRef,
        cursor: Option<&str>,
        limit: Option<usize>,
    ) -> std::result::Result<protocol::SessionHistoryPage, session_store::RetainedHistoryReadError>
    {
        self.inner
            .retained_session_history_page(worker_ref, cursor, limit)
    }

    fn retained_session_attachment(
        &self,
        worker_ref: &worker_runtime::identity::WorkerRef,
        session_id: &str,
        attachment_id: &str,
    ) -> std::result::Result<
        session_store::RetainedSessionAttachment,
        session_store::RetainedAttachmentReadError,
    > {
        self.inner
            .retained_session_attachment(worker_ref, session_id, attachment_id)
    }

    async fn spawn_controller(
        &self,
        mut request: worker_runtime::execution::WorkerExecutionSpawnRequest,
    ) -> std::result::Result<
        worker_runtime::worker_backend::RuntimeWorkerController,
        worker_runtime::worker_backend::RuntimeRestoreFailure,
    > {
        if request.request.backend_job.is_some() {
            return self.inner.spawn_controller(request).await;
        }
        // Save a no-auth model too, so a restore regression cannot reach developer
        // credentials. Only the external model stream is replaced, not Host I/O.
        let archive = worker_runtime::profile_archive::ProfileSourceArchive::build(
            worker_runtime::profile_archive::ProfileSourceArchiveInput {
                id: "profile-source-archive:restore-host-auth".into(),
                entrypoints: BTreeMap::from([("builtin:companion".into(), "profiles/body.dcdl".into())]),
                imports: BTreeMap::new(),
                sources: BTreeMap::from([("profiles/body.dcdl".into(), r#"{
                    slug = "body"; description = "Connected restore Host authority"; scope = "workspace_read";
                    model = { scheme = "anthropic"; model_id = "test-model"; auth = { kind = "none"; }; };
                    engine = { max_tokens = 100; };
                    feature = { subjektiv = { enabled = true; extraction = { enabled = false; }; }; };
                }"#.into())]),
            },
        ).map_err(|error| error.to_string())?;
        request.request.profile_source =
            worker_runtime::catalog::ProfileSourceArchiveSource::Embedded { archive };
        let controller = self.inner.spawn_controller(request).await?;
        self.probe
            .controller_tasks
            .lock()
            .unwrap()
            .push(controller.controller_task.abort_handle());
        self.probe
            .handles
            .lock()
            .unwrap()
            .push(controller.handle.clone());
        Ok(controller)
    }

    async fn preflight_restore(
        &self,
        request: &worker_runtime::execution::WorkerExecutionRestoreRequest,
    ) -> std::result::Result<(), worker_runtime::worker_backend::RuntimeRestoreFailure> {
        self.inner.preflight_restore(request).await
    }

    async fn recover_restore_source(
        &self,
        request: &worker_runtime::execution::WorkerExecutionRestoreRequest,
    ) -> std::result::Result<bool, worker_runtime::worker_backend::RuntimeRestoreFailure> {
        self.probe
            .repair_operations
            .lock()
            .unwrap()
            .push(serde_json::to_value(request.operation_id).unwrap());
        if self
            .probe
            .gate_repair
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            self.probe.repairing.notify_one();
            self.probe.release_repair.notified().await;
        }
        let repaired = self.inner.recover_restore_source(request).await?;
        self.probe.repairs.lock().unwrap().push(repaired);
        Ok(repaired)
    }

    async fn prepare_restore(
        &self,
        request: worker_runtime::execution::WorkerExecutionRestoreRequest,
    ) -> std::result::Result<
        Box<dyn worker_runtime::worker_backend::RuntimeRestoreCandidate>,
        worker_runtime::worker_backend::RuntimeRestoreFailure,
    > {
        let operation = serde_json::to_value(request.operation_id).unwrap();
        let inner = self.inner.prepare_restore(request).await?;
        self.probe.operations.lock().unwrap().push(operation);
        if self
            .probe
            .prepares
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            == 0
        {
            self.probe.prepared.notify_one();
            self.probe.release.notified().await;
        }
        Ok(Box::new(RestoreAuthCandidate {
            inner,
            probe: self.probe.clone(),
        }))
    }

    async fn cleanup_failed_restore(
        &self,
        request: &worker_runtime::execution::WorkerExecutionRestoreRequest,
    ) -> std::result::Result<(), worker_runtime::worker_backend::RuntimeRestoreCleanupFailure> {
        self.inner.cleanup_failed_restore(request).await
    }

    async fn reconcile_stopped_worker(
        &self,
        worker_ref: &worker_runtime::identity::WorkerRef,
    ) -> std::result::Result<(), String> {
        self.inner.reconcile_stopped_worker(worker_ref).await
    }

    fn activate_restored_controller(
        &self,
        worker_ref: &worker_runtime::identity::WorkerRef,
        workspace_id: Option<&str>,
        handle: &worker::WorkerHandle,
    ) -> std::result::Result<(), String> {
        self.inner
            .activate_restored_controller(worker_ref, workspace_id, handle)
    }

    fn deactivate_stopped_controller(
        &self,
        worker_ref: &worker_runtime::identity::WorkerRef,
        handle: &worker::WorkerHandle,
    ) -> std::result::Result<(), String> {
        self.inner.deactivate_stopped_controller(worker_ref, handle)
    }
}

struct RestoreAuthCandidate {
    inner: Box<dyn worker_runtime::worker_backend::RuntimeRestoreCandidate>,
    probe: Arc<RestoreAuthProbe>,
}

#[async_trait::async_trait]
impl worker_runtime::worker_backend::RuntimeRestoreCandidate for RestoreAuthCandidate {
    fn initial_state(&self) -> protocol::WorkerStateSnapshot {
        self.inner.initial_state()
    }

    fn has_durable_effects(&self) -> bool {
        self.inner.has_durable_effects()
    }

    fn can_retry_publication(&self) -> bool {
        self.inner.can_retry_publication()
    }

    async fn activate(
        &mut self,
    ) -> std::result::Result<
        worker_runtime::worker_backend::RuntimeWorkerController,
        worker_runtime::worker_backend::RuntimeRestoreFailure,
    > {
        self.probe
            .activations
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let controller = self.inner.activate().await?;
        self.probe
            .publications
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.probe
            .controller_tasks
            .lock()
            .unwrap()
            .push(controller.controller_task.abort_handle());
        self.probe
            .handles
            .lock()
            .unwrap()
            .push(controller.handle.clone());
        Ok(controller)
    }

    async fn discard(
        &mut self,
    ) -> std::result::Result<(), worker_runtime::worker_backend::RuntimeRestoreCleanupFailure> {
        self.inner.discard().await
    }
}

#[derive(Clone, Default)]
struct RestoreAuthModel {
    calls: Arc<std::sync::atomic::AtomicUsize>,
    jobs: ConnectedJournalModel,
}

#[async_trait::async_trait]
impl LlmClient for RestoreAuthModel {
    fn clone_boxed(&self) -> Box<dyn LlmClient> {
        Box::new(self.clone())
    }

    async fn stream(
        &self,
        request: Request,
    ) -> std::result::Result<agen::llm_client::client::ResponseStream, ClientError> {
        use futures::StreamExt;
        if request.tools.iter().any(|tool| {
            matches!(
                tool.name.as_str(),
                "ReadJournalState" | "SubmitBackendJobResult" | "SubmitMemorySurface"
            )
        }) {
            return self.jobs.stream(request).await;
        }
        // Measure the saved body, not independent Journal jobs admitted by its
        // seed turn before Stop; those have a different execution owner.
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(Box::pin(
            futures::stream::iter([
                Ok(Event::text_block_start(0)),
                Ok(Event::text_delta(
                    0,
                    "fixture turn held for durable queue setup",
                )),
            ])
            .chain(futures::stream::pending()),
        ))
    }
}

struct ConnectedRestoreServer {
    server: tokio::task::JoinHandle<()>,
    probe: Arc<RestoreAuthProbe>,
}

impl Drop for ConnectedRestoreServer {
    fn drop(&mut self) {
        // Unblock a prepared candidate even if an assertion unwinds at the gate.
        self.probe.release.notify_one();
        self.probe.release_repair.notify_one();
        self.server.abort();
        for task in self.probe.controller_tasks.lock().unwrap().iter() {
            task.abort();
        }
    }
}

async fn restore_auth_event(
    events: &mut tokio::sync::broadcast::Receiver<protocol::Event>,
    predicate: impl Fn(&protocol::Event) -> bool,
) -> protocol::Event {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let event = events.recv().await.expect("real Controller event stream");
            assert!(
                !matches!(
                    event,
                    protocol::Event::Error { .. }
                        | protocol::Event::SubmissionRejected { .. }
                        | protocol::Event::NotificationRejected { .. }
                ),
                "{event:?}"
            );
            if predicate(&event) {
                return event;
            }
        }
    })
    .await
    .expect("real Controller acknowledgement timed out")
}

// Caller replay is explicit so the test can inspect the lost-response boundary.
// No spawn/Stop success is substituted; the pending-head catalog is seeded below,
// before opening the Runtime that will own its first real restore.
struct CallerReplayBackend {
    inner: Arc<worker_runtime::worker_backend::WorkerRuntimeExecutionBackend<RestoreAuthFactory>>,
    probe: Arc<RestoreAuthProbe>,
}

impl worker_runtime::execution::WorkerExecutionBackend for CallerReplayBackend {
    fn backend_id(&self) -> &str {
        self.inner.backend_id()
    }
    fn spawn_worker(
        &self,
        request: worker_runtime::execution::WorkerExecutionSpawnRequest,
    ) -> worker_runtime::execution::WorkerExecutionSpawnResult {
        self.inner.spawn_worker(request)
    }
    fn fetch_workspace_config(
        &self,
        request: worker_runtime::execution::WorkspaceConfigFetchRequest,
    ) -> std::result::Result<worker_runtime::execution::WorkspaceConfigFetchResult, String> {
        self.inner.fetch_workspace_config(request)
    }
    fn observe_workspace_prompt_projection(
        &self,
        projection: worker::WorkspacePromptProjection,
    ) -> std::result::Result<(), String> {
        self.inner.observe_workspace_prompt_projection(projection)
    }
    fn preflight_restore(
        &self,
        request: &worker_runtime::execution::WorkerExecutionRestoreRequest,
    ) -> std::result::Result<(), worker_runtime::execution::WorkerExecutionResult> {
        self.inner.preflight_restore(request)
    }
    fn completed_restore_failure(
        &self,
        id: worker_runtime::execution::WorkerLifecycleOperationId,
        worker: &worker_runtime::identity::WorkerRef,
    ) -> Option<worker_runtime::execution::WorkerExecutionSpawnResult> {
        self.inner.completed_restore_failure(id, worker)
    }
    fn restore_worker(
        &self,
        request: worker_runtime::execution::WorkerExecutionRestoreRequest,
    ) -> worker_runtime::execution::WorkerExecutionSpawnResult {
        self.inner.restore_worker(request)
    }
    fn restore_recovery_disposition(
        &self,
        id: worker_runtime::execution::WorkerLifecycleOperationId,
        worker: &worker_runtime::identity::WorkerRef,
    ) -> Option<worker_runtime::execution::RestoreRecoveryDisposition> {
        self.inner.restore_recovery_disposition(id, worker)
    }
    // This caller-replay fixture gates repair/prepare to inspect the durable
    // lost-response state before its next explicit call. Runtime continuation
    // itself is covered with the unwrapped backend in the Runtime suite.
    fn supports_restore_continuation(&self) -> bool {
        false
    }
    fn reclaim_uncommitted_restore(
        &self,
        request: worker_runtime::execution::WorkerExecutionRestoreRequest,
    ) -> worker_runtime::execution::WorkerExecutionSpawnResult {
        self.inner.reclaim_uncommitted_restore(request)
    }
    fn discard_uncommitted_restore(
        &self,
        id: worker_runtime::execution::WorkerLifecycleOperationId,
        worker: &worker_runtime::identity::WorkerRef,
    ) -> worker_runtime::execution::WorkerExecutionSpawnResult {
        self.inner.discard_uncommitted_restore(id, worker)
    }
    fn reconcile_restore(
        &self,
        request: worker_runtime::execution::WorkerExecutionRestoreRequest,
    ) -> worker_runtime::execution::WorkerExecutionSpawnResult {
        self.inner.reconcile_restore(request)
    }
    fn activate_restored_worker(
        &self,
        id: worker_runtime::execution::WorkerLifecycleOperationId,
        worker: &worker_runtime::identity::WorkerRef,
    ) -> std::result::Result<(), String> {
        self.inner.activate_restored_worker(id, worker)
    }
    fn dispatch_input(
        &self,
        worker: &worker_runtime::identity::WorkerRef,
        input: worker_runtime::interaction::WorkerInput,
    ) -> worker_runtime::execution::WorkerExecutionResult {
        self.inner.dispatch_input(worker, input)
    }
    fn dispatch_method(
        &self,
        worker: &worker_runtime::identity::WorkerRef,
        method: protocol::Method,
    ) -> worker_runtime::execution::WorkerExecutionResult {
        self.inner.dispatch_method(worker, method)
    }
    fn stop_worker_operation(
        &self,
        request: worker_runtime::execution::WorkerExecutionStopRequest,
    ) -> worker_runtime::execution::WorkerExecutionResult {
        let result = self.inner.stop_worker_operation(request.clone());
        self.probe
            .stops
            .lock()
            .unwrap()
            .push((request, result.clone()));
        result
    }
    fn termination_receipt(
        &self,
        worker: &worker_runtime::identity::WorkerRef,
    ) -> std::result::Result<Option<worker_runtime::execution::WorkerExecutionTermination>, String>
    {
        self.inner.termination_receipt(worker)
    }
    fn reconcile_termination_receipt(
        &self,
        worker: &worker_runtime::identity::WorkerRef,
        saved: &worker_runtime::execution::WorkerExecutionTermination,
    ) -> std::result::Result<Option<worker_runtime::execution::WorkerExecutionTermination>, String>
    {
        self.inner.reconcile_termination_receipt(worker, saved)
    }
    fn worker_snapshot(
        &self,
        worker: &worker_runtime::identity::WorkerRef,
    ) -> Option<protocol::Event> {
        self.inner.worker_snapshot(worker)
    }
}

// This is initial never-started data, not successful Runtime creation or proof of
// shutdown. Runtime's typed store is private to its crate: seed only its saved wire
// boundary, then let the production reader validate it on open. No existing head,
// catalog record or termination receipt is removed, replaced or synthesized.
async fn seed_unstarted_pending_head(
    api: &WorkspaceApi,
    root: &std::path::Path,
    subject_id: &str,
    model: RestoreAuthModel,
) -> (
    RuntimeWorkerRef,
    worker_runtime::config_bundle::ConfigBundle,
) {
    use session_store::{Store as _, WorkerMetadataStore as _};

    assert!(
        !root.exists(),
        "pending fixture must own a fresh Runtime store"
    );
    let state = api
        .config_store
        .load_workspace_config(TEST_WORKSPACE_ID)
        .unwrap()
        .unwrap();
    let projection =
        crate::profile_settings::project_profiles_from_workspace_config(TEST_WORKSPACE_ID, &state)
            .unwrap();
    let bundle = crate::profile_settings::build_virtual_profile_config_bundle(
        &projection,
        &state,
        TEST_WORKSPACE_ID,
        &api.config.workspace_created_at,
        "builtin:companion",
    )
    .unwrap()
    .unwrap();
    let archive = bundle.profile_source_archive.clone().unwrap();
    let singleton = crate::subjektiv::subject_worker_singleton_key(subject_id).unwrap();
    // Reserve only: this supplies the real Host's Worker/Subject binding, but is
    // deliberately not completed as an accepted create operation.
    let initialization = subjektiv_worker_initialization::fixture_subject_initialization(
        TEST_WORKSPACE_ID,
        subject_id,
    )
    .unwrap();
    let reservation = api
        .config_store
        .reserve_worker_create_with_initialization(
            TEST_WORKSPACE_ID,
            EMBEDDED_WORKER_RUNTIME_ID,
            "pending-head-fixture-reservation",
            &"f".repeat(64),
            Some(&singleton),
            &initialization,
        )
        .unwrap();
    let worker = RuntimeWorkerRef::new(
        EMBEDDED_WORKER_RUNTIME_ID,
        reservation.worker_id.to_string(),
    );
    let worker_ref = worker_runtime::identity::WorkerRef::try_from(&worker).unwrap();
    let runtime = worker_runtime::Runtime::with_fs_store(
        worker_runtime::FsRuntimeStoreOptions::new(root)
            .with_runtime_id(EMBEDDED_WORKER_RUNTIME_ID),
    )
    .unwrap();
    let bundle_ref = runtime
        .store_config_bundle(bundle.clone())
        .unwrap()
        .reference;
    drop(runtime);
    let snapshot_path = root.join("runtime.json");
    let mut snapshot: Value =
        serde_json::from_slice(&std::fs::read(&snapshot_path).unwrap()).unwrap();
    snapshot["workspace_owners"][TEST_WORKSPACE_ID] = json!("embedded-backend");
    std::fs::write(
        &snapshot_path,
        serde_json::to_vec_pretty(&snapshot).unwrap(),
    )
    .unwrap();
    let request = worker_runtime::catalog::CreateWorkerRequest {
        plugin_execution: None,
        worker_id: reservation.worker_id,
        create_fingerprint: reservation.create_fingerprint,
        profile: worker_runtime::catalog::ProfileSelector::Builtin("builtin:companion".into()),
        display_name: Some("restore-auth-body".into()),
        profile_source: worker_runtime::catalog::ProfileSourceArchiveSource::Embedded {
            archive: archive.clone(),
        },
        config_bundle: Some(bundle_ref.clone()),
        initial_input: None,
        workdir_attachment_requests: Vec::new(),
        workdir_attachments: Vec::new(),
        worker_observation_enabled: false,
        worker_observation_grants: Vec::new(),
        workspace_api: Some(api.workspace_api_ref(EMBEDDED_WORKER_RUNTIME_ID)),
        memory_settings: reservation.subjektiv_memory_settings.clone(),
        feature_initialization: initialization,
        backend_job: None,
    };
    let aggregate = root.join("workers").join(worker.worker_id.as_str());
    std::fs::create_dir_all(&aggregate).unwrap();
    let record = json!({
        "schema_version": snapshot["schema_version"],
        "cancel_results": {},
        "workdir_attachments_guard": {
            "generation": uuid::Uuid::now_v7().to_string(),
            "owners": {},
        },
        "worker_ref": worker_ref,
        "worker_id": request.worker_id,
        "profile": request.profile,
        "display_name": request.display_name,
        "profile_source": archive.reference,
        "config_bundle": bundle_ref,
        "status": "stopped",
        "workspace_id": TEST_WORKSPACE_ID,
        "execution_state": {
            "state": "not_started",
            "execution": { "request": request, "binding": null },
        },
    });
    std::fs::write(
        aggregate.join("worker.json"),
        serde_json::to_vec_pretty(&record).unwrap(),
    )
    .unwrap();

    let name = format!("worker-runtime-{}", worker.worker_id);
    let mut manifest = manifest::WorkerManifest::from_toml(&format!(
        r#"
[worker]
name = "{name}"
pwd = "./"
[scope]
allow = []
[model]
scheme = "anthropic"
model_id = "test-model"
auth = {{ kind = "none" }}
[engine]
max_tokens = 100
[feature.subjektiv.profile]
enabled = true
[feature.subjektiv.profile.extraction]
enabled = false
"#
    ))
    .unwrap();
    manifest
        .feature
        .subjektiv
        .bind_workspace_settings(reservation.subjektiv_memory_settings.unwrap())
        .unwrap();
    let sessions = session_store::WorkerSessionStore::new(aggregate.join("session")).unwrap();
    let metadata = session_store::WorkerAggregateStore::new(&aggregate, &name).unwrap();
    let engine =
        agen::Engine::<_, agen::state::Mutable, worker::SessionHistoryMetadata>::new_annotated(
            model,
        );
    let mut head = worker::Worker::new(
        manifest.clone(),
        engine,
        session_store::CombinedStore::new(sessions.clone(), metadata.clone()),
        worker::WorkerWorkspaceContext::unavailable(
            Some(worker::WorkspaceId::new(TEST_WORKSPACE_ID).unwrap()),
            "initial creation interrupted before first head",
        ),
        worker::WorkerFilesystemAuthority::None,
        manifest::Scope::empty(),
    )
    .await
    .unwrap();
    head.enable_worker_metadata_write_through().unwrap();
    let mut saved = metadata.read_by_name(&name).unwrap().unwrap();
    let active = saved.active.as_ref().unwrap();
    assert!(active.segment_id.is_none());
    assert!(
        sessions
            .list_segments(active.session_id)
            .unwrap()
            .is_empty()
    );
    saved.resolved_manifest_snapshot =
        Some(manifest::write_persisted_worker_manifest_snapshot(&manifest).unwrap());
    metadata.write(&saved).unwrap();
    // Worker::new has not bootstrapped a Controller, submitted input, or called
    // the Host. Dropping this metadata builder is not termination evidence.
    drop(head);
    (worker, bundle)
}

// The normal branch uses a real connected seed and owned Stop. The pending-head
// branch starts from unstarted catalog/source data instead. Restore/Host/repair
// and all execution cleanup remain production operations in both branches.
struct ConnectedRestoreFixture {
    api: WorkspaceApi,
    execution:
        Arc<worker_runtime::worker_backend::WorkerRuntimeExecutionBackend<RestoreAuthFactory>>,
    probe: Arc<RestoreAuthProbe>,
    model: RestoreAuthModel,
    worker: RuntimeWorkerRef,
    subject_id: String,
    requests: Arc<Mutex<Vec<(String, StatusCode)>>>,
    callbacks: Arc<Mutex<Vec<Value>>>,
    lose_response: Arc<std::sync::atomic::AtomicBool>,
    _server: ConnectedRestoreServer,
    _dir: tempfile::TempDir,
}

#[derive(Clone, Copy)]
enum ConnectedRestoreSource {
    Stopped,
    PendingHead,
    RetiredMemoryPendingHead,
}

async fn connected_restore_fixture() -> ConnectedRestoreFixture {
    connected_restore_fixture_with_source(ConnectedRestoreSource::Stopped).await
}

async fn connected_restore_fixture_with_source(
    source: ConnectedRestoreSource,
) -> ConnectedRestoreFixture {
    use std::sync::atomic::Ordering::SeqCst;

    let pending_head = !matches!(source, ConnectedRestoreSource::Stopped);

    // Guard the resolved global paths before factory/config/allocation access.
    // No Git or Workdir attachment is needed for this connected regression.
    let dir = connected_restore_tempdir();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut config = test_server_config(dir.path());
    config.repositories.clear();
    config.backend_base_url = Some(format!("http://{}", listener.local_addr().unwrap()));
    let control = Arc::new(test_control_store(&config));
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
    let model = RestoreAuthModel::default();
    let model_factory = model.clone();
    let audience = embedded_runtime_request_audience(&config).unwrap();
    let probe = Arc::new(RestoreAuthProbe::default());
    let factory = worker_runtime::worker_backend::ProfileRuntimeWorkerFactory::new(
        config.workspace_execution_root.clone(),
    )
    .with_embedded_worker_mutation_dispatcher(EMBEDDED_WORKER_RUNTIME_ID, dispatcher.clone())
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
    .with_spawn_model_client_factory(move || Box::new(model_factory.clone()));
    let execution = Arc::new(
        worker_runtime::worker_backend::WorkerRuntimeExecutionBackend::new(RestoreAuthFactory {
            inner: factory,
            probe: probe.clone(),
        })
        .unwrap(),
    );
    let replay_execution = Arc::new(CallerReplayBackend {
        inner: execution.clone(),
        probe: probe.clone(),
    });
    // The setup API never spawns a Worker. For pending-head only, use a separate
    // empty Runtime so the final catalog can be written before its owner opens it.
    let mut setup_config = config.clone();
    if pending_head {
        setup_config.embedded_runtime_store_root = dir.path().join("pending-head-setup-runtime");
    }
    let api = WorkspaceApi::new_with_execution_backend_and_broker(
        setup_config,
        control.clone(),
        replay_execution.clone(),
        broker.clone(),
        HostExecutors::default(),
        if pending_head {
            None
        } else {
            Some(dispatcher.clone())
        },
    )
    .await
    .unwrap();
    let store = open_subjektiv_store(&api).unwrap();
    let subject = store
        .create_subject(crate::subjektiv::SubjectRole::new("restore-host-auth").unwrap())
        .unwrap();
    let owner =
        seed_test_workspace_owner_token(api.store.as_ref(), "restore-host-auth-owner").await;
    let permissions = connected_subject_permissions(&subject.id);
    let operations = permissions
        .iter()
        .map(|permission| permission.operation.as_str())
        .collect::<Vec<_>>();
    let update = server_api::subject_policy::SubjectPermissionPolicyMutation {
        operation_id: "restore-host-auth-permissions".into(),
        expected_change_id: store
            .current_subject_policy(&subject.id)
            .unwrap()
            .map(|policy| policy.change_id),
        action: server_api::subject_policy::SubjectPermissionPolicyAction::Replace {
            execution: test_operation_assignment(&api, &operations),
            delegation: Default::default(),
        },
    };
    let response = build_router(api.clone())
        .oneshot(
            axum::http::Request::builder()
                .method("PUT")
                .uri(format!(
                    "/api/w/{TEST_WORKSPACE_ID}/subjektiv/subjects/{}/permission-policy",
                    subject.id
                ))
                .header("authorization", format!("Bearer {owner}"))
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&update).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let pending_worker = if pending_head {
        Some(
            seed_unstarted_pending_head(
                &api,
                &config.embedded_runtime_store_root,
                &subject.id,
                model.clone(),
            )
            .await,
        )
    } else {
        None
    };
    let migration_expected = if matches!(source, ConnectedRestoreSource::RetiredMemoryPendingHead) {
        let (worker, _) = pending_worker.as_ref().unwrap();
        let root = &config.embedded_runtime_store_root;
        let aggregate = root.join("workers").join(&worker.worker_id);
        let read = |path: &std::path::Path| -> Value {
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
        };
        let write = |path: &std::path::Path, value: &Value| {
            std::fs::write(path, serde_json::to_vec_pretty(value).unwrap()).unwrap();
        };
        // Only never-started fixture data is changed. The final Runtime owner
        // performs its production ordered migration before connected Restore.
        let mut runtime = read(&root.join("runtime.json"));
        let mut record = read(&aggregate.join("worker.json"));
        let metadata = read(&aggregate.join("metadata.json"));
        let request = record["execution_state"]["execution"]["request"].clone();
        assert!(!request["feature_initialization"].is_null());
        assert!(!request["memory_settings"].is_null());
        let mut old_metadata = metadata.clone();
        old_metadata["resolved_manifest_snapshot"]["manifest"]["feature"]["memory"] = json!({"profile":{"enabled":false,"resident":{"inject_summary":true},
                "extraction":{"enabled":true}}});
        assert!(
            manifest::read_persisted_worker_manifest_snapshot(
                old_metadata["resolved_manifest_snapshot"].clone()
            )
            .is_err()
        );
        runtime["schema_version"] = json!(21);
        record["schema_version"] = json!(21);
        // Schema 21 predates cancellation receipts. Never discard real evidence
        // when constructing a historical fixture from this never-started Worker.
        assert_eq!(
            record.as_object_mut().unwrap().remove("cancel_results"),
            Some(json!({}))
        );
        write(&root.join("runtime.json"), &runtime);
        write(&aggregate.join("worker.json"), &record);
        write(&aggregate.join("metadata.json"), &old_metadata);
        Some((worker.clone(), request, metadata))
    } else {
        None
    };
    let api = if pending_head {
        shutdown_workspace_feature_storage(&api).await.unwrap();
        drop(store);
        drop(api);
        WorkspaceApi::new_with_execution_backend_and_broker(
            config,
            control,
            replay_execution,
            broker,
            HostExecutors::default(),
            Some(dispatcher),
        )
        .await
        .unwrap()
    } else {
        api
    };
    if let Some((worker, request, metadata)) = migration_expected {
        let root = &api.config.embedded_runtime_store_root;
        let aggregate = root.join("workers").join(&worker.worker_id);
        let read = |path: &std::path::Path| -> Value {
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
        };
        // Reopen converts supported schema 21 through the current Runtime schema.
        // This already Feature-initialized request must remain frozen.
        assert_eq!(read(&root.join("runtime.json"))["schema_version"], 23);
        let record = read(&aggregate.join("worker.json"));
        assert_eq!(record["schema_version"], 23);
        assert_eq!(record["execution_state"]["execution"]["request"], request);
        assert_eq!(
            read(&aggregate.join("metadata.json")),
            metadata,
            "migration must remove only retired policy, preserving the complete frozen Subject snapshot and pending Session"
        );
    }
    seed_test_delivery_binding(&api);
    let requests = Arc::new(Mutex::new(Vec::new()));
    let observed = requests.clone();
    let callbacks = Arc::new(Mutex::new(Vec::new()));
    let recorded = callbacks.clone();
    let lose_response = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let lose_once = lose_response.clone();
    let app = build_router(api.clone()).layer(axum::middleware::from_fn(
        move |request: axum::extract::Request, next: axum::middleware::Next| {
            let observed = observed.clone();
            let recorded = recorded.clone();
            let lose_once = lose_once.clone();
            async move {
                let path = request.uri().path().to_owned();
                let is_session = path.ends_with("/subjektiv/sessions");
                let request = if is_session {
                    let (parts, body) = request.into_parts();
                    let bytes = to_bytes(body, usize::MAX).await.unwrap();
                    recorded
                        .lock()
                        .unwrap()
                        .push(serde_json::from_slice(&bytes).unwrap());
                    axum::http::Request::from_parts(parts, Body::from(bytes))
                } else {
                    request
                };
                let response = next.run(request).await;
                observed.lock().unwrap().push((path, response.status()));
                if is_session
                    && response.status() == StatusCode::OK
                    && lose_once.swap(false, SeqCst)
                {
                    // The real handler has already persisted its immutable SQLite
                    // attribution. Lose only its acknowledgement, never fake a Host.
                    axum::http::Response::builder()
                        .status(StatusCode::BAD_GATEWAY)
                        .body(Body::from("fixture lost committed Host response"))
                        .unwrap()
                } else {
                    response
                }
            }
        },
    ));
    let server = ConnectedRestoreServer {
        server: tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        }),
        probe: probe.clone(),
    };
    let worker = if let Some((worker, bundle)) = pending_worker {
        // Runtime bundle caches are intentionally not persisted. Supply the
        // exact reserved launch snapshot, never a newly resolved Profile.
        let expected = worker_runtime::catalog::ConfigBundleRef {
            id: bundle.metadata.id.clone(),
            digest: bundle.metadata.digest.clone(),
        };
        let synced = api
            .runtime
            .sync_config_bundle(EMBEDDED_WORKER_RUNTIME_ID, bundle)
            .unwrap();
        assert_eq!(
            synced.state,
            crate::hosts::InternalWorkerOperationState::Accepted
        );
        assert_eq!(synced.availability.unwrap().reference, expected);
        let summary = api.runtime.worker(&worker).unwrap();
        assert_eq!(summary.state, "stopped");
        assert!(summary.restore_observation_token.is_some());
        let record: Value = serde_json::from_slice(
            &std::fs::read(
                api.config
                    .embedded_runtime_store_root
                    .join("workers")
                    .join(&worker.worker_id)
                    .join("worker.json"),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(record["execution_state"]["state"], "not_started");
        assert!(record["execution_state"]["execution"]["binding"].is_null());
        assert!(record["restore_guard"]["execution_termination"].is_null());
        assert!(probe.handles.lock().unwrap().is_empty());
        assert!(probe.stops.lock().unwrap().is_empty());
        worker
    } else {
        let Json(created) = create_workspace_worker_as_owner(
            State(api.clone()),
            HeaderMap::new(),
            Json(CreateWorkspaceWorkerRequest {
                runtime_id: EMBEDDED_WORKER_RUNTIME_ID.into(),
                display_name: "restore-auth-body".into(),
                singleton_key: None,
                profile: Some("builtin:companion".into()),
                initial_submit: vec![],
                workdir_attachments: vec![],
                feature_connections:
                    crate::server::subjektiv_worker_initialization::subject_connection(
                        subject.id.clone(),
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
    };
    if !pending_head {
        // These tests own attribution reconstruction/repair and live operation
        // authorization, not model execution or Journal Job completion. A real
        // zero-input Controller provides the saved head and confirmed attribution.
        // Pending-input preservation is covered by the Runtime restore suite.
        let handle = probe.handles.lock().unwrap()[0].clone();
        let stopped = connected_stop_worker(&api, &worker).await.unwrap();
        assert_eq!(stopped.state, InternalWorkerOperationState::Accepted);
        assert!(handle.protocol_is_closed());
    }

    ConnectedRestoreFixture {
        api,
        execution,
        probe,
        model,
        worker,
        subject_id: subject.id,
        requests,
        callbacks,
        lose_response,
        _server: server,
        _dir: dir,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn confirmed_restore_preserves_attribution_with_revoked_host_trust_but_protected_read_rejects()
 {
    use session_store::WorkerMetadataStore as _;
    use std::sync::atomic::Ordering::SeqCst;
    use worker_runtime::execution::WorkerExecutionBackend as _;

    let fixture = connected_restore_fixture().await;
    let api = &fixture.api;
    let execution = &fixture.execution;
    let probe = &fixture.probe;
    let model = &fixture.model;
    let worker = fixture.worker.clone();
    let requests = &fixture.requests;
    let store = open_subjektiv_store(api).unwrap();
    let subject_id = &fixture.subject_id;
    let aggregate = api
        .config
        .embedded_runtime_store_root
        .join("workers")
        .join(&worker.worker_id);
    let name = format!("worker-runtime-{}", worker.worker_id);
    let metadata = session_store::WorkerAggregateStore::open_read_only(&aggregate, &name).unwrap();
    let saved = metadata.read_by_name(&name).unwrap().unwrap();
    assert!(matches!(
        saved.subjektiv_session_attribution,
        Some(session_store::SubjektivSessionAttributionState::Confirmed { .. })
    ));
    let active = saved.active.as_ref().unwrap();
    let session =
        session_store::WorkerSessionStore::open_read_only(aggregate.join("session")).unwrap();
    let entries = || {
        session
            .read_all_read_only(active.session_id, active.segment_id.unwrap())
            .unwrap()
    };
    let before = serde_json::to_value(entries()).unwrap();
    let attributions = store.subject_session_attributions(subject_id).unwrap();
    let key = crate::subjektiv::subject_worker_singleton_key(subject_id).unwrap();
    let singleton = api
        .store
        .current_worker_singleton_owner(TEST_WORKSPACE_ID, &key)
        .unwrap();
    let model_before = model.calls.load(SeqCst);
    let request = runtime_api::WorkerRestoreRequest {
        expected_observation_token: api
            .runtime
            .worker(&worker)
            .unwrap()
            .restore_observation_token
            .unwrap(),
        request_id: "restore-revoked-after-real-prepare".into(),
        preparation: Some(runtime_api::WorkerRestorePreparation::default()),
    };
    assert!(
        requests.lock().unwrap().iter().any(
            |(path, status)| path.ends_with("/subjektiv/sessions") && *status == StatusCode::OK
        ),
        "the same production signer must be accepted before trust revocation"
    );
    let connection = connected_host_reader(api, &worker, &active.session_id.to_string());
    tokio::task::spawn_blocking(move || connection.journal_compaction_context())
        .await
        .unwrap()
        .expect("the protected read must succeed before trust revocation");
    requests.lock().unwrap().clear();
    fixture.callbacks.lock().unwrap().clear();
    let runtime = api.runtime.clone();
    let target = worker.clone();
    let intent = request.clone();
    let restoring = tokio::task::spawn_blocking(move || runtime.restore_worker(&target, intent));
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        probe.prepared.notified(),
    )
    .await
    .expect("real prepare must complete before revocation");
    assert_eq!(probe.activations.load(SeqCst), 0);
    assert_eq!(model.calls.load(SeqCst), model_before);
    assert_eq!(
        serde_json::to_value(entries()).unwrap(),
        before,
        "preparation must not consume saved input or append history"
    );
    assert_eq!(metadata.read_by_name(&name).unwrap().unwrap(), saved);
    assert!(
        fixture.callbacks.lock().unwrap().is_empty(),
        "normal prepare validates saved attribution without a Session callback"
    );
    assert_eq!(probe.publications.load(SeqCst), 0);
    assert_eq!(
        store.subject_session_attributions(subject_id).unwrap(),
        attributions
    );
    let prepared_record: Value =
        serde_json::from_slice(&std::fs::read(aggregate.join("worker.json")).unwrap()).unwrap();
    let operation = prepared_record["restore_guard"]["owners"]["restore-revoked-after-real-prepare"]["operation_id"].clone();
    assert!(
        !operation.is_null(),
        "admission must persist the operation owner before prepare"
    );
    assert!(
        api.config_store
            .revoke_workspace_runtime_binding(
                TEST_WORKSPACE_ID,
                EMBEDDED_WORKER_RUNTIME_ID,
                &now_registry_timestamp(),
            )
            .unwrap()
    );
    probe.release.notify_one();
    let first = tokio::time::timeout(std::time::Duration::from_secs(20), restoring)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        first.state,
        server_api::WorkerRestoreState::Accepted,
        "confirmed Restore must not require live Host trust: {first:?}"
    );
    assert!(
        fixture.callbacks.lock().unwrap().is_empty(),
        "normal publication must not re-register or remotely verify the Session"
    );
    assert_eq!(probe.prepares.load(SeqCst), 1);
    assert_eq!(probe.activations.load(SeqCst), 1);
    let runtime = api.runtime.clone();
    let target = worker.clone();
    let replay = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        tokio::task::spawn_blocking(move || runtime.restore_worker(&target, request)),
    )
    .await
    .unwrap()
    .unwrap()
    .unwrap();
    assert_eq!(
        replay.state,
        server_api::WorkerRestoreState::Accepted,
        "{replay:?}"
    );
    assert_eq!(probe.prepares.load(SeqCst), 1);
    assert_eq!(probe.activations.load(SeqCst), 1);
    assert!(
        fixture.callbacks.lock().unwrap().is_empty(),
        "accepted receipt replay must not contact Session registration either"
    );
    // Receipt replay retains the operation and never repairs confirmed attribution.
    assert!(
        probe
            .operations
            .lock()
            .unwrap()
            .iter()
            .all(|id| *id == operation)
    );
    assert!(
        probe
            .repairs
            .lock()
            .unwrap()
            .iter()
            .all(|repaired| !repaired)
    );
    let worker_ref = worker_runtime::identity::WorkerRef::try_from(&worker).unwrap();
    assert!(
        execution.worker_snapshot(&worker_ref).is_some(),
        "confirmed Restore publishes the real Controller despite revoked Host trust"
    );
    assert!(
        requests
            .lock()
            .unwrap()
            .iter()
            .all(|(path, _)| !path.ends_with("/authorization/check")),
        "restoring saved Features must not re-admit them"
    );
    assert_eq!(probe.publications.load(SeqCst), 1);
    assert_eq!(
        probe.handles.lock().unwrap().len(),
        2,
        "one stopped seed Controller and one restored Controller"
    );
    // Successful activation may resume saved input. It must not turn the saved
    // attribution into live authority: the next explicit protected Host read
    // uses the same signer and Session and must observe the revoked binding.
    let connection = connected_host_reader(api, &worker, &active.session_id.to_string());
    assert!(
        tokio::task::spawn_blocking(move || connection.journal_compaction_context())
            .await
            .unwrap()
            .is_err(),
        "saved Confirmed attribution must not bypass live Runtime trust"
    );
    assert!(
        requests.lock().unwrap().iter().any(|(path, status)| {
            path.ends_with("/subjektiv/journal/compaction") && *status == StatusCode::UNAUTHORIZED
        }),
        "actual signed protected read must reject the revoked persisted trust"
    );
    assert!(
        fixture.callbacks.lock().unwrap().is_empty(),
        "protected-operation denial must not retry Session registration"
    );
    assert_eq!(
        metadata
            .read_by_name(&name)
            .unwrap()
            .unwrap()
            .subjektiv_session_attribution,
        saved.subjektiv_session_attribution
    );
    assert_eq!(
        store.subject_session_attributions(subject_id).unwrap(),
        attributions
    );
    assert_eq!(
        api.store
            .current_worker_singleton_owner(TEST_WORKSPACE_ID, &key)
            .unwrap(),
        singleton
    );
    // The protected-operation denial must not undo the completed Restore or
    // replace its durable accepted receipt with a reconciliation failure.
    let record: Value =
        serde_json::from_slice(&std::fs::read(aggregate.join("worker.json")).unwrap()).unwrap();
    assert!(record["restore_guard"]["active_request_id"].is_null());
    let owner = &record["restore_guard"]["owners"]["restore-revoked-after-real-prepare"];
    assert_eq!(
        owner["operation_id"], operation,
        "the durable operation identity must survive accepted replay and read denial"
    );
    assert_eq!(record["execution_state"]["state"], "runnable");
    assert!(
        !owner["receipt"].is_null(),
        "successful Restore must retain its Accepted receipt"
    );
    // Teardown is outside the measured Restore/read window and keeps the Host
    // reactor runnable while the real restored Controller shuts down.
    let stopped = connected_stop_worker(api, &worker).await.unwrap();
    assert_eq!(stopped.state, InternalWorkerOperationState::Accepted);
    {
        let stops = probe.stops.lock().unwrap();
        let (stop, result) = stops.last().expect("real restored Controller Stop");
        assert_eq!(stop.worker_ref, worker_ref);
        assert!(result.is_accepted(), "fixture teardown: {result:?}");
        assert!(
            result.termination.as_ref().is_some_and(
                |receipt| receipt.confirms_scope_shutdown(&worker_ref, stop.operation_id)
            ),
            "fixture cleanup must join the restored owner: {result:?}"
        );
    }
    shutdown_workspace_feature_storage(api).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn confirmed_restore_rejects_changed_saved_identity_before_effects_without_implicit_repair() {
    use session_store::{Store as _, WorkerMetadataStore as _};
    use std::sync::atomic::Ordering::SeqCst;
    use worker_runtime::execution::WorkerExecutionBackend as _;

    for change in ["subject", "session", "unconfirmed"] {
        let fixture = connected_restore_fixture().await;
        let api = &fixture.api;
        let worker = &fixture.worker;
        let probe = &fixture.probe;
        let aggregate = api
            .config
            .embedded_runtime_store_root
            .join("workers")
            .join(&worker.worker_id);
        let name = format!("worker-runtime-{}", worker.worker_id);
        let metadata = session_store::WorkerAggregateStore::new(&aggregate, &name).unwrap();
        let saved = metadata.read_by_name(&name).unwrap().unwrap();
        let active = saved.active.as_ref().unwrap();
        let sessions =
            session_store::WorkerSessionStore::open_read_only(aggregate.join("session")).unwrap();
        let before = serde_json::to_value(
            sessions
                .read_all_read_only(active.session_id, active.segment_id.unwrap())
                .unwrap(),
        )
        .unwrap();
        let store = open_subjektiv_store(api).unwrap();
        let attributions = store
            .subject_session_attributions(&fixture.subject_id)
            .unwrap();
        let model_before = fixture.model.calls.load(SeqCst);
        let request = runtime_api::WorkerRestoreRequest {
            expected_observation_token: api
                .runtime
                .worker(worker)
                .unwrap()
                .restore_observation_token
                .unwrap(),
            request_id: format!("restore-changed-{change}"),
            preparation: Some(runtime_api::WorkerRestorePreparation::default()),
        };
        fixture.requests.lock().unwrap().clear();
        fixture.callbacks.lock().unwrap().clear();
        let runtime = api.runtime.clone();
        let target = worker.clone();
        let restoring =
            tokio::task::spawn_blocking(move || runtime.restore_worker(&target, request));
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            probe.prepared.notified(),
        )
        .await
        .unwrap();
        // Inject a competing saved-state change only after the real read-only
        // candidate exists. Do not alter its frozen connection or trust grants.
        metadata
            .update_by_name(&name, |metadata| {
                metadata.subjektiv_session_attribution = Some(match change {
                    "subject" => session_store::SubjektivSessionAttributionState::Confirmed {
                        session_id: active.session_id,
                        subject_id: "different-subject".into(),
                    },
                    "session" => session_store::SubjektivSessionAttributionState::Confirmed {
                        session_id: session_store::new_session_id(),
                        subject_id: fixture.subject_id.clone(),
                    },
                    _ => session_store::SubjektivSessionAttributionState::OutcomeUnknown {
                        session_id: active.session_id,
                        diagnostic: "concurrent attribution acknowledgement loss".into(),
                    },
                });
            })
            .unwrap();
        let changed = metadata.read_by_name(&name).unwrap().unwrap();
        probe.release.notify_one();
        let result = tokio::time::timeout(std::time::Duration::from_secs(20), restoring)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(
            result.state,
            server_api::WorkerRestoreState::ReconciliationRequired,
            "{change}: {result:?}"
        );
        assert_eq!(probe.prepares.load(SeqCst), 1);
        assert_eq!(probe.publications.load(SeqCst), 0);
        assert_eq!(fixture.model.calls.load(SeqCst), model_before);
        assert!(
            fixture.callbacks.lock().unwrap().is_empty(),
            "{change}: ordinary restore must not repair a changed attribution"
        );
        assert_eq!(
            metadata
                .read_by_name(&name)
                .unwrap()
                .unwrap()
                .subjektiv_session_attribution,
            changed.subjektiv_session_attribution
        );
        assert_eq!(
            serde_json::to_value(
                sessions
                    .read_all_read_only(active.session_id, active.segment_id.unwrap())
                    .unwrap()
            )
            .unwrap(),
            before
        );
        assert_eq!(
            store
                .subject_session_attributions(&fixture.subject_id)
                .unwrap(),
            attributions
        );
        let record: Value =
            serde_json::from_slice(&std::fs::read(aggregate.join("worker.json")).unwrap()).unwrap();
        assert!(
            record["restore_guard"]["owners"][format!("restore-changed-{change}")]["receipt"]
                .is_null()
        );
        let worker_ref = worker_runtime::identity::WorkerRef::try_from(worker).unwrap();
        assert!(fixture.execution.worker_snapshot(&worker_ref).is_none());
        let stop = worker_runtime::execution::WorkerExecutionStopRequest {
            worker_ref: worker_ref.clone(),
            operation_id: worker_runtime::execution::WorkerLifecycleOperationId::new(),
        };
        let cleanup = fixture.execution.stop_worker_operation(stop.clone());
        assert!(cleanup.is_accepted(), "{change}: {cleanup:?}");
        assert!(cleanup.termination.as_ref().is_some_and(|receipt| {
            receipt.confirms_scope_shutdown(&worker_ref, stop.operation_id)
        }));
        shutdown_workspace_feature_storage(api).await.unwrap();
    }
}

#[derive(Clone, Copy)]
enum ConnectedRepair {
    IncompleteAttribution,
    PendingHead,
    RetiredMemoryPendingHead,
    RevokedAttribution,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn explicit_repair_existing_attribution_replays_lost_real_host_response_once() {
    connected_explicit_repair(ConnectedRepair::IncompleteAttribution).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn explicit_repair_pending_head_creates_one_session_after_lost_real_host_response() {
    connected_explicit_repair(ConnectedRepair::PendingHead).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn retired_memory_migration_preserves_frozen_subject_through_connected_restore_and_repair() {
    connected_explicit_repair(ConnectedRepair::RetiredMemoryPendingHead).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn explicit_repair_replay_rejects_revoked_real_host_trust_without_false_accepted() {
    connected_explicit_repair(ConnectedRepair::RevokedAttribution).await;
}

async fn connected_explicit_repair(scenario: ConnectedRepair) {
    use session_store::{Store as _, WorkerMetadataStore as _};
    use std::sync::atomic::Ordering::SeqCst;
    use worker_runtime::execution::WorkerExecutionBackend as _;

    let source = match scenario {
        ConnectedRepair::PendingHead => ConnectedRestoreSource::PendingHead,
        ConnectedRepair::RetiredMemoryPendingHead => {
            ConnectedRestoreSource::RetiredMemoryPendingHead
        }
        _ => ConnectedRestoreSource::Stopped,
    };
    let pending = !matches!(source, ConnectedRestoreSource::Stopped);
    let fixture = connected_restore_fixture_with_source(source).await;
    let api = &fixture.api;
    let probe = &fixture.probe;
    let worker = &fixture.worker;
    let revoked = matches!(scenario, ConnectedRepair::RevokedAttribution);
    let aggregate = api
        .config
        .embedded_runtime_store_root
        .join("workers")
        .join(&worker.worker_id);
    let name = format!("worker-runtime-{}", worker.worker_id);
    let metadata = session_store::WorkerAggregateStore::new(&aggregate, &name).unwrap();
    let mut saved = metadata.read_by_name(&name).unwrap().unwrap();
    let original_active = saved.active.clone().unwrap();
    // The genuine pending fixture has no Session manifest yet. Open its empty
    // store before measuring repair; after publication always reread authority
    // rather than the original Store's cached empty lineage.
    let pending_store =
        pending.then(|| session_store::WorkerSessionStore::new(aggregate.join("session")).unwrap());
    let sessions =
        || match session_store::WorkerSessionStore::open_read_only(aggregate.join("session")) {
            Ok(store) => store,
            Err(session_store::StoreError::Io(error))
                if pending && error.kind() == std::io::ErrorKind::NotFound =>
            {
                pending_store.as_ref().unwrap().clone()
            }
            Err(error) => panic!("read repaired Session: {error}"),
        };
    let original_entries = match original_active.segment_id {
        Some(segment_id) => serde_json::to_value(
            sessions()
                .read_all_read_only(original_active.session_id, segment_id)
                .unwrap(),
        )
        .unwrap(),
        None => {
            assert!(pending);
            assert!(
                sessions()
                    .list_segments(original_active.session_id)
                    .unwrap()
                    .is_empty()
            );
            serde_json::json!([])
        }
    };
    let store = open_subjektiv_store(api).unwrap();
    let initial_attributions = store
        .subject_session_attributions(&fixture.subject_id)
        .unwrap();
    let singleton_key =
        crate::subjektiv::subject_worker_singleton_key(&fixture.subject_id).unwrap();
    let singleton = api
        .store
        .current_worker_singleton_owner(TEST_WORKSPACE_ID, &singleton_key)
        .unwrap();

    let session_id = saved.active.as_ref().unwrap().session_id;
    assert_eq!(
        initial_attributions
            .iter()
            .filter(|attr| attr.session_id == session_id.to_string())
            .count(),
        usize::from(!pending),
        "existing attribution repair is not first creation; pending-head repair is"
    );
    // Deliberate initial interruption fixture, before admitting any restore.
    // Subsequent transitions, including OutcomeUnknown, are production writes.
    saved.subjektiv_session_attribution = Some(
        session_store::SubjektivSessionAttributionState::OutcomeUnknown {
            session_id,
            diagnostic: "fixture interrupted Session attribution acknowledgement".into(),
        },
    );
    metadata.write(&saved).unwrap();
    let model_before = fixture.model.calls.load(SeqCst);
    fixture.requests.lock().unwrap().clear();
    fixture.callbacks.lock().unwrap().clear();
    fixture.lose_response.store(true, SeqCst);
    let request = runtime_api::WorkerRestoreRequest {
        expected_observation_token: api
            .runtime
            .worker(worker)
            .unwrap()
            .restore_observation_token
            .unwrap(),
        request_id: "connected-explicit-repair".into(),
        preparation: Some(runtime_api::WorkerRestorePreparation::default()),
    };
    let runtime = api.runtime.clone();
    let target = worker.clone();
    let intent = request.clone();
    let first = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        tokio::task::spawn_blocking(move || runtime.restore_worker(&target, intent)),
    )
    .await
    .unwrap()
    .unwrap()
    .unwrap();
    assert_eq!(
        first.state,
        server_api::WorkerRestoreState::ReconciliationRequired,
        "{first:?}"
    );
    assert!(
        !fixture.lose_response.load(SeqCst),
        "lose acknowledgement only after real Host OK"
    );
    assert_eq!(
        probe.prepares.load(SeqCst),
        0,
        "repair precedes candidate construction"
    );
    assert_eq!(probe.activations.load(SeqCst), 0);
    assert_eq!(probe.publications.load(SeqCst), 0);
    assert_eq!(fixture.model.calls.load(SeqCst), model_before);
    let failed = metadata.read_by_name(&name).unwrap().unwrap();
    assert_eq!(
        failed.active, saved.active,
        "response loss cannot publish a first head"
    );
    assert!(matches!(failed.subjektiv_session_attribution,
        Some(session_store::SubjektivSessionAttributionState::OutcomeUnknown { session_id: id, .. }) if id == session_id));
    let committed_attributions = store
        .subject_session_attributions(&fixture.subject_id)
        .unwrap();
    assert_eq!(
        committed_attributions.len(),
        initial_attributions.len() + usize::from(pending)
    );
    assert_eq!(
        committed_attributions
            .iter()
            .filter(|attr| attr.session_id == session_id.to_string()
                && attr.worker_id == worker.worker_id)
            .count(),
        1,
        "actual SQLite attribution persisted before response loss"
    );
    if !pending {
        assert_eq!(
            committed_attributions, initial_attributions,
            "reconcile the existing immutable row"
        );
    }
    assert_eq!(fixture.callbacks.lock().unwrap().len(), 1);
    {
        let callbacks = fixture.callbacks.lock().unwrap();
        assert_eq!(callbacks[0]["session_id"], session_id.to_string());
        assert_eq!(callbacks[0]["create_if_missing"], true);
    }
    let record = || -> Value {
        serde_json::from_slice(&std::fs::read(aggregate.join("worker.json")).unwrap()).unwrap()
    };
    let first_record = record();
    let operation =
        first_record["restore_guard"]["owners"]["connected-explicit-repair"]["operation_id"]
            .clone();
    assert!(!operation.is_null());
    assert!(
        first_record["restore_guard"]["owners"]["connected-explicit-repair"]["receipt"].is_null()
    );
    assert_eq!(
        first_record["restore_guard"]["active_request_id"],
        "connected-explicit-repair"
    );
    assert_eq!(
        first_record["execution_state"]["state"],
        "reconciliation_required"
    );
    assert!(
        fixture
            .requests
            .lock()
            .unwrap()
            .iter()
            .any(
                |(path, status)| path.ends_with("/subjektiv/sessions") && *status == StatusCode::OK
            )
    );
    assert!(
        !fixture
            .requests
            .lock()
            .unwrap()
            .iter()
            .any(|(path, _)| path.ends_with("/subjektiv/journal/startup")),
        "no startup before attribution acknowledgement"
    );
    if pending {
        assert!(sessions().list_segments(session_id).unwrap().is_empty());
    }

    // Re-enter the same public Runtime intent and durable operation. The repair
    // gate changes timing only; trust revocation is the real persisted binding.
    if revoked {
        probe.gate_repair.store(true, SeqCst);
    }
    let mut repaired_seed = None;
    let runtime = api.runtime.clone();
    let target = worker.clone();
    let intent = request.clone();
    let retry = tokio::task::spawn_blocking(move || runtime.restore_worker(&target, intent));
    if revoked {
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            probe.repairing.notified(),
        )
        .await
        .unwrap();
        assert!(
            api.config_store
                .revoke_workspace_runtime_binding(
                    TEST_WORKSPACE_ID,
                    EMBEDDED_WORKER_RUNTIME_ID,
                    &now_registry_timestamp(),
                )
                .unwrap()
        );
        probe.release_repair.notify_one();
    } else {
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            probe.prepared.notified(),
        )
        .await
        .unwrap();
        assert_eq!(probe.activations.load(SeqCst), 0);
        assert_eq!(fixture.model.calls.load(SeqCst), model_before);
        assert_eq!(*probe.repairs.lock().unwrap(), vec![true]);
        let repaired = metadata.read_by_name(&name).unwrap().unwrap();
        assert_eq!(repaired.active.as_ref().unwrap().session_id, session_id);
        assert!(matches!(repaired.subjektiv_session_attribution,
            Some(session_store::SubjektivSessionAttributionState::Confirmed { session_id: id, ref subject_id })
            if id == session_id && subject_id == &fixture.subject_id));
        assert_eq!(
            sessions().list_segments(session_id).unwrap().len(),
            1,
            "exactly one durable seed"
        );
        let segment_id = repaired.active.unwrap().segment_id.unwrap();
        let entries = sessions()
            .read_all_read_only(session_id, segment_id)
            .unwrap();
        let seeds = entries
            .iter()
            .filter(|entry| matches!(entry, session_store::LogEntry::AnnotatedSegmentStart { .. }))
            .collect::<Vec<_>>();
        assert_eq!(seeds.len(), 1);
        repaired_seed = Some((segment_id, serde_json::to_value(seeds[0]).unwrap()));
        if !pending {
            assert_eq!(
                serde_json::to_value(entries).unwrap(),
                original_entries,
                "attribution-only repair and normal prepare cannot reseed or consume saved input"
            );
        }
        assert_eq!(
            fixture
                .requests
                .lock()
                .unwrap()
                .iter()
                .filter(|(path, _)| path.ends_with("/subjektiv/journal/startup"))
                .count(),
            usize::from(pending)
        );
        probe.release.notify_one();
    }
    let replay = tokio::time::timeout(std::time::Duration::from_secs(20), retry)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    if revoked {
        assert_eq!(
            replay.state,
            server_api::WorkerRestoreState::ReconciliationRequired,
            "{replay:?}"
        );
        {
            let requests = fixture.requests.lock().unwrap();
            assert!(requests.iter().any(|(path, status)| {
                path.ends_with("/subjektiv/worker-connection")
                    && *status == StatusCode::UNAUTHORIZED
            }));
            assert_eq!(
                requests
                    .iter()
                    .filter(|(path, _)| path.ends_with("/subjektiv/sessions"))
                    .count(),
                1,
                "current Host verification must refuse the replay before a second Session registration"
            );
            assert!(
                requests
                    .iter()
                    .any(|(path, status)| path.ends_with("/subjektiv/sessions")
                        && *status == StatusCode::OK),
                "the first registration committed before its response was lost"
            );
        }
        assert_eq!(probe.prepares.load(SeqCst), 0);
        assert_eq!(probe.activations.load(SeqCst), 0);
        assert_eq!(probe.publications.load(SeqCst), 0);
        assert_eq!(fixture.model.calls.load(SeqCst), model_before);
        let saved_failure = metadata.read_by_name(&name).unwrap().unwrap();
        // Trust rejection occurs before the Session domain handler. An unsigned
        // legacy 401 attests neither a Session refusal nor absence of earlier effects.
        assert!(matches!(saved_failure.subjektiv_session_attribution,
            Some(session_store::SubjektivSessionAttributionState::OutcomeUnknown { session_id: id, .. }) if id == session_id));
        let session_store::worker_metadata::StartupFailureRead::Present(
            error_contract::DecodeFailure::Known(cause),
        ) = saved_failure
            .decode_startup_failure::<protocol::session_failure::SessionRegistrationCause>()
        else {
            panic!("recovery must retain its typed Session unknown cause")
        };
        assert_eq!(
            *cause.facts().cause(),
            protocol::session_failure::SessionRegistrationCause::outcome_unknown()
        );
        let denied = record();
        assert_eq!(
            denied["restore_guard"]["active_request_id"],
            "connected-explicit-repair"
        );
        assert_eq!(
            denied["restore_guard"]["owners"]["connected-explicit-repair"]["operation_id"],
            operation
        );
        assert!(
            denied["restore_guard"]["owners"]["connected-explicit-repair"]["receipt"].is_null()
        );
        assert_eq!(
            denied["execution_state"]["state"],
            "reconciliation_required"
        );
        assert_eq!(
            serde_json::to_value(
                sessions()
                    .read_all_read_only(
                        original_active.session_id,
                        original_active.segment_id.unwrap(),
                    )
                    .unwrap()
            )
            .unwrap(),
            original_entries
        );
    } else {
        assert_eq!(
            replay.state,
            server_api::WorkerRestoreState::Accepted,
            "{replay:?}"
        );
        let callbacks_after = fixture.callbacks.lock().unwrap().len();
        let repairs_after = probe.repair_operations.lock().unwrap().len();
        let runtime = api.runtime.clone();
        let target = worker.clone();
        let accepted = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            tokio::task::spawn_blocking(move || runtime.restore_worker(&target, request)),
        )
        .await
        .unwrap()
        .unwrap()
        .unwrap();
        assert_eq!(
            accepted.state,
            server_api::WorkerRestoreState::Accepted,
            "{accepted:?}"
        );
        assert_eq!(probe.prepares.load(SeqCst), 1);
        assert_eq!(probe.publications.load(SeqCst), 1);
        assert_eq!(probe.repair_operations.lock().unwrap().len(), repairs_after);
        assert_eq!(
            fixture.callbacks.lock().unwrap().len(),
            callbacks_after,
            "receipt replay performs no Host callback"
        );
        assert_eq!(sessions().list_segments(session_id).unwrap().len(), 1);
        let repaired = metadata.read_by_name(&name).unwrap().unwrap();
        let active = repaired.active.unwrap();
        let (segment_id, seed) = repaired_seed.unwrap();
        assert_eq!(active.session_id, session_id);
        assert_eq!(active.segment_id, Some(segment_id));
        let entries = sessions()
            .read_all_read_only(session_id, segment_id)
            .unwrap();
        let seeds = entries
            .iter()
            .filter(|entry| matches!(entry, session_store::LogEntry::AnnotatedSegmentStart { .. }))
            .collect::<Vec<_>>();
        assert_eq!(seeds.len(), 1);
        assert_eq!(
            serde_json::to_value(seeds[0]).unwrap(),
            seed,
            "activation and receipt replay preserve the exact repaired seed"
        );
    }
    if pending {
        assert_eq!(
            fixture.model.calls.load(SeqCst),
            model_before,
            "pending first-head repair has no body input to execute"
        );
        assert_eq!(
            session_id, original_active.session_id,
            "first head belongs to the originally pending Session"
        );
        assert!(original_active.segment_id.is_none());
    }
    assert_eq!(
        store
            .subject_session_attributions(&fixture.subject_id)
            .unwrap(),
        committed_attributions
    );
    assert_eq!(
        api.store
            .current_worker_singleton_owner(TEST_WORKSPACE_ID, &singleton_key)
            .unwrap(),
        singleton
    );
    assert!(
        probe
            .repair_operations
            .lock()
            .unwrap()
            .iter()
            .all(|id| *id == operation)
    );
    assert!(
        probe
            .operations
            .lock()
            .unwrap()
            .iter()
            .all(|id| *id == operation)
    );
    assert_eq!(
        probe.repair_operations.lock().unwrap().len(),
        2,
        "one failed repair and one same-operation replay"
    );
    assert!(
        fixture
            .requests
            .lock()
            .unwrap()
            .iter()
            .all(|(path, _)| !path.ends_with("/authorization/check")),
        "saved Features must not be re-admitted"
    );
    {
        let callbacks = fixture.callbacks.lock().unwrap();
        assert!(
            callbacks
                .iter()
                .all(|callback| callback["session_id"] == session_id.to_string())
        );
        assert_eq!(
            callbacks.len(),
            if revoked { 1 } else { 2 },
            "revoked replay must stop at connection verification; otherwise only the initial registration and same-operation retry reach Session registration"
        );
        assert!(
            callbacks
                .iter()
                .all(|callback| callback["create_if_missing"] == true),
            "confirmed prepare/publication must not add verification callbacks after repair"
        );
    }
    let worker_ref = worker_runtime::identity::WorkerRef::try_from(worker).unwrap();
    if revoked {
        assert!(fixture.execution.worker_snapshot(&worker_ref).is_none());
        let stop = worker_runtime::execution::WorkerExecutionStopRequest {
            worker_ref: worker_ref.clone(),
            operation_id: worker_runtime::execution::WorkerLifecycleOperationId::new(),
        };
        let cleanup = fixture.execution.stop_worker_operation(stop.clone());
        assert!(cleanup.is_accepted(), "fixture repair cleanup: {cleanup:?}");
        assert!(
            cleanup.termination.as_ref().is_some_and(
                |receipt| receipt.confirms_scope_shutdown(&worker_ref, stop.operation_id)
            ),
            "fixture cleanup must join its original repair owner: {cleanup:?}"
        );
    } else {
        assert!(fixture.execution.worker_snapshot(&worker_ref).is_some());
        // Teardown is outside the measured restore window: Stop may admit an
        // independent Journal job, not a second execution of the restored body.
        let before_stop = fixture.execution.worker_snapshot(&worker_ref);
        let original_stop_count = probe.stops.lock().unwrap().len();
        let mut stopped = connected_stop_worker(api, worker).await;
        let uncertain = {
            let stops = probe.stops.lock().unwrap();
            stops[original_stop_count..]
                .last()
                .and_then(|(request, result)| {
                    result
                        .message
                        .as_deref()
                        .filter(|message| {
                            message.contains("admission is unknown and waiter is retained")
                        })
                        .and_then(|message| message.strip_prefix("Shutdown command "))
                        .and_then(|message| message.split_whitespace().next()?.parse::<u64>().ok())
                        .map(|command| (request.clone(), command))
                })
        };
        if let Some((request, _)) = &uncertain {
            // A bounded admission wait is not definitive rejection. Reconcile
            // the retained operation/command once, without a readiness method,
            // replacement Controller, new Stop identity, or a new input.
            let pending = record();
            assert_eq!(
                pending["execution_state"]["state"],
                "reconciliation_required"
            );
            assert_eq!(pending["execution_state"]["execution"]["operation"], "stop");
            assert_eq!(
                pending["execution_state"]["execution"]["intent"]["operation_id"],
                serde_json::to_value(request.operation_id).unwrap()
            );
            assert!(pending["restore_guard"]["execution_termination"].is_null());
            stopped = connected_stop_worker(api, worker).await;
        }
        let task_finished = probe
            .controller_tasks
            .lock()
            .unwrap()
            .iter()
            .map(tokio::task::AbortHandle::is_finished)
            .collect::<Vec<_>>();
        let stops = probe.stops.lock().unwrap();
        let stopped = stopped.unwrap_or_else(|error| {
            panic!(
                "Runtime teardown error: {error:?}; worker={worker_ref:?}; restore_operation={operation}; \
                 before_stop={before_stop:?}; original_stop_count={original_stop_count}; \
                 callee_stops={stops:?}; controller_tasks_finished={task_finished:?}"
            )
        });
        assert_eq!(
            stopped.state,
            InternalWorkerOperationState::Accepted,
            "Runtime teardown must stop the restored owner: {stopped:?}; \
             worker={worker_ref:?}; restore_operation={operation}; before_stop={before_stop:?}; \
             original_stop_count={original_stop_count}; callee_stops={stops:?}; \
             controller_tasks_finished={task_finished:?}"
        );
        let (stop, result) = stops[original_stop_count..]
            .last()
            .expect("teardown must obtain a typed Stop from the real adapter");
        assert_eq!(stop.worker_ref, worker_ref);
        assert!(result.is_accepted(), "real adapter teardown: {result:?}");
        assert!(
            task_finished.iter().all(|finished| *finished),
            "real Controller tasks must finish: {task_finished:?}"
        );
        if let Some((original, command)) = uncertain {
            assert!(stops[original_stop_count..].iter().all(|(request, _)| {
                request.operation_id == original.operation_id
                    && request.worker_ref == original.worker_ref
            }));
            assert_eq!(
                result.termination.as_ref().unwrap().shutdown_command_id,
                Some(command)
            );
        }
        assert!(
            result.termination.as_ref().is_some_and(
                |receipt| receipt.confirms_scope_shutdown(&worker_ref, stop.operation_id)
            ),
            "restored Controller must report and join under its own Stop: {stop:?}: {result:?}"
        );
        assert_eq!(
            record()["restore_guard"]["execution_termination"],
            serde_json::to_value(result.termination.as_ref().unwrap()).unwrap(),
            "Runtime must retain the exact real adapter termination, not a predecessor receipt"
        );
    }
    shutdown_workspace_feature_storage(api).await.unwrap();
}

fn replace_recording_fixture_policy(
    f: &RuntimeFixture,
    execution: Vec<server_api::authorization::ScopedPermission>,
) {
    let subject = &f
        .request
        .grants
        .subjektiv_journal
        .as_ref()
        .unwrap()
        .subject_id;
    let operations = execution
        .iter()
        .map(|permission| permission.operation.as_str())
        .collect::<Vec<_>>();
    set_test_subject_policy_as_owner(
        &f.api,
        subject,
        test_operation_assignment(&f.api, &operations),
        Default::default(),
    );
}

#[tokio::test]
async fn journal_supply_denial_precedes_generation_claim_and_dispatch_then_exact_grant_allows_processing()
 {
    let f = RuntimeFixture::new().await;
    let grant = f.request.grants.subjektiv_journal.as_ref().unwrap();
    let execution = connected_subject_permissions(&grant.subject_id);
    assert!(
        execution
            .iter()
            .any(|permission| permission.operation == "journal.job.input.supply")
    );
    replace_recording_fixture_policy(
        &f,
        execution
            .iter()
            .filter(|permission| permission.operation != "journal.job.input.supply")
            .cloned()
            .collect(),
    );
    assert!(f.execution.take_inputs().is_empty());
    let error = f
        .api
        .dispatch_backend_job_reservation(f.reserved.clone())
        .unwrap_err();
    assert!(
        error.to_string().contains("journal.job.input.supply"),
        "{error:?}"
    );
    assert!(
        f.execution.take_inputs().is_empty(),
        "denied input must not reach Runtime/model dispatch"
    );
    assert!(
        f.store
            .active_journal_generation(&f.host, &f.id)
            .unwrap()
            .is_none()
    );
    let attempt = f
        .api
        .store
        .get_backend_job_attempt(
            TEST_WORKSPACE_ID,
            &f.request.job_id,
            &f.reserved.attempt.attempt_id,
        )
        .unwrap()
        .unwrap();
    assert_eq!(attempt.state, BackendJobAttemptState::Reserved);
    assert!(attempt.worker.is_none());
    let saved = f
        .api
        .store
        .get_backend_job(TEST_WORKSPACE_ID, &f.request.job_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        saved.request, f.request,
        "refusal preserves immutable capture and selection"
    );

    replace_recording_fixture_policy(&f, execution);
    let dispatched = f
        .api
        .dispatch_backend_job_reservation(f.reserved.clone())
        .unwrap();
    let worker = dispatched.attempt.worker.as_ref().unwrap();
    assert_eq!(f.execution.take_inputs().len(), 1);
    let JournalJobResponse::State(state) =
        subjektiv_journal::execute(&f.api, worker, JournalJobRequest::ReadState).unwrap()
    else {
        panic!("actual Journal state required")
    };
    assert_eq!(state.selected_ranges, grant.selected_ranges);
    assert_eq!(dispatched.job.request, f.request);

    // The body really holds Memory and session permissions. A Journal capability
    // cannot inherit those merely because their Subject resource is identical.
    for operation in [
        "memory.read",
        "memory.consolidation.supply",
        "session.record",
    ] {
        let needed = server_api::authorization::OperationAuthorizationRequest {
            operation: operation.into(),
            resource: server_api::authorization::PermissionResource::Subject {
                workspace_id: TEST_WORKSPACE_ID.into(),
                subject_id: grant.subject_id.clone(),
            },
        };
        assert!(subject_authorization::authorize_scope(&f.api, &f.source, &needed).is_ok());
        assert!(
            subject_authorization::authorize_scope(&f.api, worker, &needed).is_err(),
            "Journal domain ceiling must reject {operation}"
        );
    }

    // Exercise the signed bound Subject API for the Job, not only the internal
    // permission helper. Metadata resolution must not require body singleton ownership.
    let mut api = f.api.clone();
    let identity = RuntimeIdentityMaterial::generate(&worker.runtime_id).unwrap();
    configure_runtime_request_auth(&mut api, &identity, &worker.runtime_id);
    for (operation, expected) in [
        ("journal.job.input.supply", StatusCode::OK),
        ("memory.read", StatusCode::FORBIDDEN),
    ] {
        let response = build_router(api.clone())
            .oneshot(runtime_source_request(
                &identity,
                Some(&worker.worker_id),
                "POST",
                &format!("/api/w/{TEST_WORKSPACE_ID}/authorization/bound-check"),
                serde_json::to_vec(&json!({"operation":operation,"target":{"kind":"subject"}}))
                    .unwrap(),
            ))
            .await
            .unwrap();
        let status = response.status();
        let body: Value = serde_json::from_slice(
            &to_bytes(response.into_body(), 2 * 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(status, expected, "{operation}: {body}");
        if status == StatusCode::OK {
            assert_eq!(
                body,
                json!({"scope":{"kind":"subject","workspace_id":TEST_WORKSPACE_ID,"subject_id":grant.subject_id}})
            );
        } else {
            assert!(body.get("scope").is_none());
        }
    }
}
