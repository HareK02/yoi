//! Connected Subject Body API regressions in the normal Server lib target
//! (`subject_body_connected` filter). The authenticated human router, signed
//! Backend <-> RuntimeHTTP requests, ProfileRuntimeWorkerFactory/Controller,
//! singleton reservations, SQLite and canonical FS Session storage are real.
//! Only the external model stream is scripted. Transport faults discard an
//! already-produced stop/start response, not operation execution or receipts.
//! Existing Memory is fixture input through the domain store; Journal admission
//! uses real, authorized canonical Session capture, not invented source identity.
//!
//! Restore requires the runner-owned isolation checked by
//! `tests/support/restore_environment.rs` before any fixture starts. This module
//! never sets process environment, installs tools, or contacts a live model.
//! Resource races and Workdir rebinding belong to the separate lifecycle suite.
use super::subject_body_tests::assert_failed_request;
use super::*;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

#[path = "subject_body_embedded_tests.rs"]
mod embedded;

#[path = "subject_model_inputs.rs"]
mod model_inputs;
use model_inputs::{ModelInputRecorder, ModelInputs};

const DEADLINE: Duration = Duration::from_secs(30);

#[derive(Clone)]
struct BodyModel(ModelInputRecorder);

#[async_trait::async_trait]
impl agen::llm_client::LlmClient for BodyModel {
    fn clone_boxed(&self) -> Box<dyn agen::llm_client::LlmClient> {
        Box::new(self.clone())
    }

    async fn stream(
        &self,
        request: agen::llm_client::Request,
    ) -> std::result::Result<agen::llm_client::client::ResponseStream, agen::llm_client::ClientError>
    {
        use agen::llm_client::event::{Event, StopReason};
        for name in [
            "ConversationRead",
            "ConversationSend",
            "SubjektivMemoryQuery",
        ] {
            assert!(
                request.tools.iter().any(|tool| tool.name == name),
                "the unchanged Subject conversation profile must expose {name}"
            );
        }
        self.0.record(&request);
        Ok(Box::pin(futures::stream::iter([
            Ok(Event::text_block_start(0)),
            Ok(Event::text_delta(0, "Retained internal body turn")),
            Ok(Event::text_block_stop(0, Some(StopReason::EndTurn))),
        ])))
    }
}

struct ConnectedBody {
    connected: ConnectedWorkerHarness,
    lose_stop_ack: Arc<AtomicBool>,
    lose_start_ack: Arc<AtomicBool>,
    inputs: ModelInputs,
}

impl ConnectedBody {
    async fn new() -> Self {
        Self::with_model(BodyModel).await
    }

    async fn with_model<M: agen::llm_client::LlmClient + Clone + 'static>(
        model: impl FnOnce(ModelInputRecorder) -> M,
    ) -> Self {
        Self::with_model_and_runtime_layer(model, |r| r).await
    }

    async fn with_model_and_runtime_layer<M: agen::llm_client::LlmClient + Clone + 'static>(
        model: impl FnOnce(ModelInputRecorder) -> M,
        runtime_layer: impl FnOnce(Router) -> Router,
    ) -> Self {
        Self::with_model_runtime_layer_and_limit(model, runtime_layer, None).await
    }

    async fn with_model_runtime_layer_and_limit<
        M: agen::llm_client::LlmClient + Clone + 'static,
    >(
        model: impl FnOnce(ModelInputRecorder) -> M,
        runtime_layer: impl FnOnce(Router) -> Router,
        list_limit: Option<usize>,
    ) -> Self {
        // Fail before starting either server or touching restore allocation paths.
        crate::restore_test_environment::require_restore_test_environment();
        let (tx, inputs) = ModelInputs::new();
        let lose_stop_ack = Arc::new(AtomicBool::new(false));
        let fault = lose_stop_ack.clone();
        let lose_start_ack = Arc::new(AtomicBool::new(false));
        let start_fault = lose_start_ack.clone();
        let connected = ConnectedWorkerHarness::start_prepared_layers(
            model(tx),
            None,
            move |router| {
                router.layer(axum::middleware::from_fn(
                    move |request: axum::extract::Request, next: axum::middleware::Next| {
                        let fault = fault.clone();
                        let start_fault = start_fault.clone();
                        async move {
                            let discard = request.uri().path().ends_with("/body/stop")
                                && fault.swap(false, Ordering::SeqCst);
                            let discard_start = request.uri().path().ends_with("/body/start")
                                && start_fault.swap(false, Ordering::SeqCst);
                            let result = next.run(request).await;
                            if discard || discard_start {
                                assert!(
                                    result.status().is_success(),
                                    "operation must execute before ACK loss"
                                );
                                if discard_start {
                                    let bytes = to_bytes(result.into_body(), 2 * 1024 * 1024)
                                        .await
                                        .unwrap();
                                    let receipt: Value = serde_json::from_slice(&bytes).unwrap();
                                    assert_eq!(receipt["disposition"], "accepted");
                                }
                                return Response::builder()
                                    .status(StatusCode::BAD_GATEWAY)
                                    .header(CONTENT_TYPE, "application/json")
                                    .body(Body::from(
                                        json!({"message":"injected lost operation response"})
                                            .to_string(),
                                    ))
                                    .unwrap();
                            }
                            result
                        }
                    },
                ))
            },
            |config| {
                if let Some(limit) = list_limit {
                    config.max_records = limit;
                }
            },
            runtime_layer,
        )
        .await;
        connected
            .runtime
            .bind_runtime_identity(CONNECTED_RUNTIME)
            .unwrap();
        // Body start intentionally chooses a Runtime itself and prefers embedded.
        // Remove only the unused deterministic fixture Runtime via its real idle
        // removal contract; never route around signed HTTP or replace execution.
        assert!(matches!(
            connected
                .api
                .runtime
                .unregister_if_idle(EMBEDDED_WORKER_RUNTIME_ID, 100)
                .unwrap(),
            crate::hosts::RuntimeRegistryUnregisterResult::Removed
        ));
        let available = connected.api.runtime.list_runtimes(100);
        assert_eq!(available.items.len(), 1);
        assert_eq!(available.items[0].runtime_id, CONNECTED_RUNTIME);
        assert!(available.items[0].worker_creation_available);
        Self {
            connected,
            lose_stop_ack,
            lose_start_ack,
            inputs,
        }
    }

    async fn request(&self, method: &str, path: &str, body: Value) -> (StatusCode, Value) {
        self.connected
            .human(method.parse().unwrap(), path, body)
            .await
    }

    async fn ok(&self, method: &str, path: &str, body: Value) -> Value {
        let (status, result) = self.request(method, path, body).await;
        assert_eq!(status, StatusCode::OK, "{method} {path}: {result}");
        result
    }

    async fn subject(&self, operation: &str) -> String {
        let (status, created) = self
            .request(
                "POST",
                &format!("/api/w/{TEST_WORKSPACE_ID}/subjektiv/subjects"),
                json!({"operation_id":operation,"role":"connected-body","behavior_md":""}),
            )
            .await;
        assert_eq!(
            status,
            StatusCode::CREATED,
            "normal Subject creation: {created}"
        );
        created["id"].as_str().unwrap().to_owned()
    }

    async fn read(&self, subject: &str) -> Value {
        self.ok("GET", &body_path(subject), Value::Null).await
    }

    async fn mutate(&self, subject: &str, suffix: &str, request: Value) -> Value {
        self.ok("POST", &format!("{}{suffix}", body_path(subject)), request)
            .await
    }

    async fn stop(&self, subject: &str, request_id: &str) -> Value {
        let current = self.read(subject).await;
        let request = intent(request_id, &current);
        let stopped = self.mutate(subject, "/stop", request.clone()).await;
        assert_eq!(stopped["disposition"], "accepted", "{stopped}");
        let outcome = self.mutate(subject, "/stop/outcome", request.clone()).await;
        assert_eq!(outcome["outcome"], "stopped", "{outcome}");
        request
    }

    fn start_allocations(&self, key: &str) -> (i64, Vec<(String, String, String)>) {
        self.connected.api.config_store.with_conn(|conn| {
            let count: i64 = conn.query_row(
                "SELECT COUNT(*) FROM worker_create_reservations WHERE workspace_id=?1 AND singleton_key=?2",
                rusqlite::params![TEST_WORKSPACE_ID, key],
                |row| row.get(0),
            )?;
            let mut statement = conn.prepare(
                "SELECT b.operation_id,b.caller_fingerprint,b.allocation_key FROM worker_create_operation_bindings b
                 JOIN worker_create_reservations r ON r.workspace_id=b.workspace_id AND r.allocation_key=b.allocation_key
                 WHERE r.workspace_id=?1 AND r.singleton_key=?2 ORDER BY b.operation_id",
            )?;
            let bindings = statement
                .query_map(rusqlite::params![TEST_WORKSPACE_ID, key], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok((count, bindings))
        }).unwrap()
    }

    fn worker_count(&self) -> usize {
        self.connected
            .api
            .runtime
            .list_workers_for_runtime(CONNECTED_RUNTIME, 100)
            .unwrap()
            .items
            .len()
    }
}

fn body_path(subject: &str) -> String {
    format!("/api/w/{TEST_WORKSPACE_ID}/subjektiv/subjects/{subject}/body")
}

fn absent_start(request_id: &str) -> Value {
    json!({"request_id":request_id,"expected_current":null,"expected_observation_token":null})
}

fn intent(request_id: &str, body: &Value) -> Value {
    let token = body["observation"]["worker"]["restore_observation_token"]
        .as_str()
        .unwrap_or_else(|| {
            panic!("available body must expose the Runtime observation fence: {body}")
        });
    json!({"request_id":request_id,"expected_current":body["current"],"expected_observation_token":token})
}

async fn body_idle(
    events: &mut tokio::sync::broadcast::Receiver<
        worker_runtime::observation::WorkerObservationEvent,
    >,
    worker: &str,
) {
    tokio::time::timeout(DEADLINE, async {
        loop {
            let event = events.recv().await.expect("real Runtime observation");
            if event.worker_ref.worker_id.to_string() != worker {
                continue;
            }
            match event.payload {
                protocol::Event::Error { code, message } => {
                    panic!("body turn failed: {code:?}: {message}")
                }
                protocol::Event::WorkerState { snapshot }
                    if snapshot.state == protocol::WorkerState::Idle =>
                {
                    break;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("Controller must publish Idle after the scripted model turn");
}

// The model's input/evaluation signal precedes EndTurn, not Runtime completion.
// Keep the real Controller and signed admission path; gate only model output.
#[derive(Clone)]
struct EarlyCompletionModel {
    inputs: ModelInputRecorder,
    evaluated: tokio::sync::mpsc::Sender<()>,
    release: Arc<tokio::sync::Semaphore>,
}

struct ReleaseBodyModel(Arc<tokio::sync::Semaphore>);

impl Drop for ReleaseBodyModel {
    fn drop(&mut self) {
        self.0.add_permits(1);
    }
}

#[async_trait::async_trait]
impl agen::llm_client::LlmClient for EarlyCompletionModel {
    fn clone_boxed(&self) -> Box<dyn agen::llm_client::LlmClient> {
        Box::new(self.clone())
    }

    async fn stream(
        &self,
        request: agen::llm_client::Request,
    ) -> std::result::Result<agen::llm_client::client::ResponseStream, agen::llm_client::ClientError>
    {
        use agen::llm_client::event::{Event, StopReason};
        use futures::StreamExt;
        self.inputs.record(&request);
        self.evaluated.try_send(()).unwrap();
        let release = self.release.clone();
        Ok(Box::pin(
            futures::stream::once(async move {
                tokio::time::timeout(DEADLINE, release.acquire())
                    .await
                    .expect("test must release the model stream")
                    .unwrap()
                    .forget();
                Ok(Event::text_block_start(0))
            })
            .chain(futures::stream::iter([
                Ok(Event::text_delta(
                    0,
                    "early evaluation is not Run completion",
                )),
                Ok(Event::text_block_stop(0, Some(StopReason::EndTurn))),
            ])),
        ))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn body_model_signal_before_run_completion_does_not_keep_stop_token_current() {
    let (evaluated, mut evaluation) = tokio::sync::mpsc::channel(1);
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    let model_release = release.clone();
    let mut f = ConnectedBody::with_model(move |inputs| EarlyCompletionModel {
        inputs,
        evaluated,
        release: model_release,
    })
    .await;
    // Drop before the harness on panic as well as on the causal release below.
    let gate = ReleaseBodyModel(release);
    let subject = f.subject("early-completion-subject").await;
    super::chat_tests::adopt_chat_defaults(&f.connected.api, &f.connected.owner).await;
    let conversation = f
        .ok(
            "POST",
            &format!("/api/w/{TEST_WORKSPACE_ID}/chat/conversations"),
            json!({"operation_id":"early-completion-conversation","subject_id":subject}),
        )
        .await;
    f.mutate(&subject, "/start", absent_start("early-completion-start"))
        .await;
    let started = f.read(&subject).await;
    let worker = started["current"]["worker_id"].as_str().unwrap().to_owned();
    let source = RuntimeWorkerRef::new(CONNECTED_RUNTIME, &worker);
    let mut events = f.connected.runtime.subscribe_worker_observation().unwrap();
    let fence = lifecycle_notification::lifecycle_input_fence(&f, &source);
    let sent = f
        .ok(
            "POST",
            &format!(
                "/api/w/{TEST_WORKSPACE_ID}/chat/conversations/{}/messages",
                conversation["id"].as_str().unwrap()
            ),
            json!({"operation_id":"early-completion-message","text":"EARLY_COMPLETION_SIGNAL"}),
        )
        .await;
    assert_eq!(sent["delivery"]["state"], "accepted");
    tokio::time::timeout(DEADLINE, evaluation.recv())
        .await
        .unwrap()
        .unwrap();
    let inputs = f.inputs.since(0);
    assert_eq!(
        inputs.len(),
        1,
        "only the controlled message activates the model"
    );
    assert!(inputs[0].text().contains("EARLY_COMPLETION_SIGNAL"));
    // This chat ingress is Notify, not Submit: correlate its canonical input and
    // completed invocation rather than waiting for an unrelated Submit identity.
    // One real authenticated GET while the Run is held before EndTurn.
    let observed = f.read(&subject).await;
    assert_eq!(observed["current"], started["current"]);
    assert_eq!(observed["observation"]["worker"]["state"], "running");
    let before_sequence = observed["observation"]["worker"]["worker_state"]["state_sequence"]
        .as_u64()
        .unwrap();
    let stop = intent("early-completion-old-token-stop", &observed);
    drop(gate);
    lifecycle_notification::lifecycle_input_completed(
        &mut f,
        &mut events,
        &source,
        "EARLY_COMPLETION_SIGNAL",
        fence,
        protocol::InvokeKind::Notify,
    )
    .await;
    let settled = f.read(&subject).await;
    assert_eq!(settled["current"], observed["current"]);
    assert_eq!(settled["observation"]["worker"]["state"], "idle");
    assert!(
        settled["observation"]["worker"]["worker_state"]["state_sequence"]
            .as_u64()
            .unwrap()
            > before_sequence
    );
    assert_ne!(
        settled["observation"]["worker"]["restore_observation_token"],
        stop["expected_observation_token"]
    );
    let sources = session_store::worker_sources::WorkerSessionSources::new(
        &f.connected.runtime_root,
        session_store::worker_sources::WorkerSessionOwner {
            workspace_id: TEST_WORKSPACE_ID.into(),
            worker_id: worker.clone(),
        },
    )
    .unwrap();
    let retained_state = || {
        let store = open_subjektiv_store(&f.connected.api).unwrap();
        let owner = f
            .connected
            .api
            .store
            .require_current_worker_singleton_owner(TEST_WORKSPACE_ID, &source)
            .unwrap()
            .unwrap();
        let attributions = store.subject_session_attributions(&subject).unwrap();
        assert_eq!(attributions.len(), 1, "one canonical Session writer");
        assert_eq!(attributions[0].runtime_id, CONNECTED_RUNTIME);
        assert_eq!(attributions[0].worker_id, worker);
        let writers: Vec<_> = attributions
            .iter()
            .map(|attr| {
                let host =
                    subjektiv::journal::JournalHostContext::validated_session(&store, attr.clone())
                        .unwrap();
                let binding = host.writer_binding_id().expect("active canonical writer");
                assert!(
                    store
                        .journal_writer_active(&subjektiv::journal::JournalWriterBinding {
                            subject_id: subject.clone(),
                            runtime_id: attr.runtime_id.clone(),
                            worker_id: attr.worker_id.clone(),
                            binding_id: binding.into(),
                        })
                        .unwrap()
                );
                binding.to_owned()
            })
            .collect();
        assert!(!sources.release_fence_path().try_exists().unwrap());
        assert!(!sources.freeze_path().try_exists().unwrap());
        json!({"owner":subject_body::reference(&owner), "attributions":attributions,
            "writers":writers, "retained":sources.retained_bindings().unwrap(),
            "links":f.connected.api.store.list_worker_workdir_links(TEST_WORKSPACE_ID, &source).unwrap()})
    };
    let before = retained_state();
    let session_name = format!("worker-runtime-{worker}");
    let root = f.connected.runtime_root.join("workers").join(&worker);
    let history =
        session_store::read_retained_session_snapshot(&root, &session_name, 2 * 1024 * 1024)
            .unwrap();
    assert_eq!(
        before["attributions"][0]["session_id"],
        history.identity.session_id
    );
    // Exactly one Stop, using the unchanged old token and request ID. Never retry to green.
    let (status, rejected) = f
        .request(
            "POST",
            &format!("{}/stop", body_path(&subject)),
            stop.clone(),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{rejected}");
    assert_failed_request(
        &rejected,
        &subject,
        "early-completion-old-token-stop",
        "not_accepted",
    );
    assert_eq!(
        rejected["message"],
        "Worker lifecycle observation is stale; this request was not accepted"
    );
    let outcome = f.mutate(&subject, "/stop/outcome", stop).await;
    assert_eq!(
        outcome["outcome"], "not_found",
        "no admitted Stop receipt: {outcome}"
    );
    let after = f.read(&subject).await;
    assert_eq!(after["current"], observed["current"]);
    assert_eq!(after["observation"]["worker"]["state"], "idle");
    assert_eq!(
        retained_state(),
        before,
        "rejection must not release ownership, writer or links"
    );
    let after_history =
        session_store::read_retained_session_snapshot(&root, &session_name, 2 * 1024 * 1024)
            .unwrap();
    assert_eq!(
        after_history.identity.session_id,
        history.identity.session_id
    );
    assert_eq!(
        serde_json::to_value(&after_history.snapshot).unwrap(),
        serde_json::to_value(&history.snapshot).unwrap()
    );
    assert_eq!(
        f.worker_count(),
        1,
        "rejection does not stop or remove the body"
    );
    assert_eq!(f.inputs.len(), 1, "no replacement activation or retry");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn body_same_request_concurrent_start_stop_outcome_and_restore_preserve_subject_data() {
    let mut f = ConnectedBody::new().await;
    let subject = f.subject("body-new-subject").await;
    let store = open_subjektiv_store(&f.connected.api).unwrap();
    let created_policy = store.current_subject_policy(&subject).unwrap().unwrap();
    assert_eq!(
        created_policy.execution,
        server_api::authorization::subject_default_permission_assignment()
    );
    assert_eq!(
        created_policy.delegation,
        server_api::authorization::subject_default_delegation_assignment()
    );
    assert!(created_policy.legacy_constraints.is_none());
    super::chat_tests::adopt_chat_defaults(&f.connected.api, &f.connected.owner).await;
    let initial = store.current_subject_policy(&subject).unwrap().unwrap();
    assert_eq!(initial.execution, created_policy.execution);
    assert!(f.read(&subject).await["current"].is_null());

    // Retention inputs are deliberately independent of Worker execution and of
    // Ticket conclusion. Direct Memory setup is not a claimed body mutation.
    let memory = store
        .create_memory(
            &subject,
            crate::subjektiv::MemoryDraft::active(
                memory::extract::CandidateKind::Decision,
                "Keep this decision",
                "Retained Memory body",
                "Survive body stop/restore",
                "retention fixture",
            ),
        )
        .unwrap();
    let tickets = browser_ticket_backend(&f.connected.api).unwrap();
    let ticket = tickets
        .create(NewTicket::new("Body stop does not conclude this case"))
        .unwrap();
    let before_case = tickets.show(ticket.id.clone().into()).unwrap();
    let conversations = format!("/api/w/{TEST_WORKSPACE_ID}/chat/conversations");
    let conversation = f
        .ok(
            "POST",
            &conversations,
            json!({"operation_id":"body-conversation","subject_id":subject}),
        )
        .await;
    let messages = format!(
        "{}/{}/messages",
        conversations,
        conversation["id"].as_str().unwrap()
    );
    let saved = f
        .ok(
            "POST",
            &messages,
            json!({"operation_id":"body-before-start","text":"BEFORE_BODY_START_RETAINED"}),
        )
        .await;
    assert_ne!(saved["delivery"]["state"], "accepted");

    let settings_store = f.connected.api.config_store.clone();
    let set_language = |language: &str| {
        let changed = settings_store
            .with_conn(|conn| {
                Ok(conn.execute(
                    "UPDATE subjektiv_memory_settings SET language=?2 WHERE workspace_id=?1",
                    rusqlite::params![TEST_WORKSPACE_ID, language],
                )?)
            })
            .unwrap();
        assert_eq!(
            changed, 1,
            "cold Workspace bootstrap must seed Subjektiv settings"
        );
    };
    set_language("日本語");
    let start = absent_start("body-concurrent-same");
    let path = format!("{}/start", body_path(&subject));
    let (left, right) = tokio::join!(
        f.request("POST", &path, start.clone()),
        f.request("POST", &path, start.clone())
    );
    for (status, result) in [&left, &right] {
        assert_eq!(*status, StatusCode::OK, "exact concurrent retry: {result}");
        assert!(
            matches!(result["disposition"].as_str(), Some("accepted" | "unknown")),
            "{result}"
        );
    }
    // An in-flight response is not assumed to settle the other call. Reconcile
    // with the same request identity, never with a second creation request.
    let replay = f.mutate(&subject, "/start", start.clone()).await;
    assert_eq!(replay["disposition"], "accepted", "{replay}");
    let running = f.read(&subject).await;
    assert_eq!(running["current"]["runtime_id"], CONNECTED_RUNTIME);
    assert_eq!(running["observation"]["kind"], "available");
    assert_eq!(
        running["observation"]["worker"]["profile"],
        server_api::authorization::SUBJECT_CONVERSATION_PROFILE
    );
    assert_eq!(f.worker_count(), 1);
    let current = running["current"].clone();
    let worker = current["worker_id"].as_str().unwrap().to_owned();
    let source = RuntimeWorkerRef::new(CONNECTED_RUNTIME, &worker);
    let singleton = f
        .connected
        .api
        .store
        .require_current_worker_singleton_owner(TEST_WORKSPACE_ID, &source)
        .unwrap()
        .expect("normal body singleton owner");
    assert_eq!(
        serde_json::to_value(subject_body::reference(&singleton)).unwrap(),
        current
    );
    let live_reuse = f
        .mutate(&subject, "/start", intent("body-live-reuse", &running))
        .await;
    assert_eq!(live_reuse["disposition"], "accepted", "{live_reuse}");
    assert_eq!(f.worker_count(), 1);

    let mut events = f.connected.runtime.subscribe_worker_observation().unwrap();
    let delivered = f
        .ok(
            "POST",
            &messages,
            json!({"operation_id":"body-live-message","text":"BODY_CANONICAL_SESSION_MARKER"}),
        )
        .await;
    assert_eq!(delivered["delivery"]["state"], "accepted");
    let input = tokio::time::timeout(DEADLINE, f.inputs.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(input.contains("BODY_CANONICAL_SESSION_MARKER"), "{input}");
    body_idle(&mut events, &worker).await;
    let root = f.connected.runtime_root.join("workers").join(&worker);
    let saved_settings = || {
        let name = format!("worker-runtime-{worker}");
        let metadata = session_store::WorkerAggregateStore::open_read_only(&root, &name)
            .unwrap()
            .read_read_only()
            .unwrap()
            .expect("real Controller must persist Worker metadata");
        manifest::read_persisted_worker_manifest_snapshot(
            metadata
                .resolved_manifest_snapshot
                .expect("resolved manifest"),
        )
        .unwrap()
        .feature
        .subjektiv
        .workspace_settings()
        .expect("Subject connection must persist its frozen language")
    };
    let initial_settings = saved_settings();
    assert_eq!(initial_settings.workspace_id, TEST_WORKSPACE_ID);
    assert_eq!(initial_settings.language, "日本語");
    let history = session_store::read_retained_session_snapshot(
        &root,
        &format!("worker-runtime-{worker}"),
        2 * 1024 * 1024,
    )
    .unwrap();
    assert!(
        serde_json::to_string(&history.snapshot)
            .unwrap()
            .contains("BODY_CANONICAL_SESSION_MARKER")
    );
    let attribution = store
        .subject_session_attributions(&subject)
        .unwrap()
        .into_iter()
        .find(|entry| entry.worker_id == worker)
        .expect("signed startup registered real Session");
    assert_eq!(attribution.session_id, history.identity.session_id);
    let host =
        subjektiv::journal::JournalHostContext::validated_session(&store, attribution.clone())
            .unwrap();
    let capture =
        subjektiv_journal::capture_input(&f.connected.api, &attribution, 0, 0, 128 * 1024).unwrap();
    let ranges = subjektiv::journal::recording::capture_ranges(&capture).unwrap();
    assert!(!ranges.is_empty(), "admit actual canonical Session bytes");
    let journal = store
        .accept_journal_sources(&host, "Retained body Journal", &ranges)
        .unwrap();
    let reader =
        subjektiv::journal::JournalHostContext::validated_reader(&store, &subject).unwrap();
    let before_journal =
        serde_json::to_value(store.read_journal(&reader, &journal).unwrap()).unwrap();
    let before_sources = serde_json::to_value(
        store
            .list_journal_sources(
                &reader,
                &journal,
                None,
                subjektiv::journal::MAX_JOURNAL_PAGE,
            )
            .unwrap(),
    )
    .unwrap();
    assert!(
        before_sources["next"].is_null(),
        "the small retention fixture must compare its complete Journal source ledger: {before_sources}"
    );
    assert_eq!(
        before_sources["items"].as_array().unwrap().len(),
        ranges.len(),
        "every admitted canonical source must be included in the retention comparison"
    );
    let before_messages = f.ok("GET", &messages, Value::Null).await;

    let observed = f.read(&subject).await;
    let stop = intent("body-stop-lost-ack", &observed);
    f.lose_stop_ack.store(true, Ordering::SeqCst);
    let (status, lost) = f
        .request(
            "POST",
            &format!("{}/stop", body_path(&subject)),
            stop.clone(),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{lost}");
    // The caller has an unknown result. A GET is only current observation: it
    // cannot prove which request stopped it, nor manufacture a receipt.
    let stopped = f.read(&subject).await;
    assert_eq!(stopped["current"], current);
    assert_eq!(stopped["observation"]["worker"]["state"], "stopped");
    let mut unrelated = stop.clone();
    unrelated["request_id"] = json!("body-stop-never-sent");
    let missing = f.mutate(&subject, "/stop/outcome", unrelated).await;
    assert_eq!(
        missing["outcome"], "not_found",
        "GET must not invent stop acceptance: {missing}"
    );
    let outcome = f.mutate(&subject, "/stop/outcome", stop.clone()).await;
    assert_eq!(
        outcome["outcome"], "stopped",
        "only exact outcome resolves the lost ACK: {outcome}"
    );
    // Change only current configuration. A stopped Subject restores its saved
    // manifest, not today's language or a newly defaulted Workspace snapshot.
    set_language("Français");
    assert_eq!(saved_settings(), initial_settings);
    let restore = intent("body-restore-same-generation", &stopped);
    let restored = f.mutate(&subject, "/start", restore.clone()).await;
    assert_eq!(
        restored["disposition"],
        "accepted",
        "{restored}; Runtime errors: {:?}",
        f.connected.runtime_errors.lock().unwrap()
    );
    assert_eq!(restored["body"]["current"], current);
    assert_eq!(saved_settings(), initial_settings);
    assert_ne!(
        restored["body"]["observation"]["worker"]["state"],
        "stopped"
    );
    assert_eq!(
        f.worker_count(),
        1,
        "restore must not create a replacement Worker/generation"
    );
    let replay_restore = f.mutate(&subject, "/start", restore).await;
    assert_eq!(
        replay_restore["disposition"], "accepted",
        "{replay_restore}"
    );
    let historical = f.mutate(&subject, "/stop/outcome", stop.clone()).await;
    assert_eq!(historical["outcome"], "stopped");
    assert_ne!(
        historical["body"]["observation"]["worker"]["state"], "stopped",
        "historical stop receipt is not the restored body's current state"
    );
    let stop_replay = f.mutate(&subject, "/stop", stop).await;
    assert_eq!(stop_replay["disposition"], "accepted");
    assert_ne!(
        f.read(&subject).await["observation"]["worker"]["state"],
        "stopped",
        "exact historical stop replay must not stop the restored lifetime"
    );
    for suffix in ["/start", "/stop"] {
        let stale = intent("body-old-observation", &observed);
        let (status, result) = f
            .request("POST", &format!("{}{suffix}", body_path(&subject)), stale)
            .await;
        assert_eq!(
            status,
            StatusCode::CONFLICT,
            "old Runtime observation: {result}"
        );
        assert_failed_request(&result, &subject, "body-old-observation", "not_accepted");
    }

    // Reopen authority rather than treating an earlier model callback as durable evidence.
    let reopened = open_subjektiv_store(&f.connected.api).unwrap();
    assert_eq!(
        reopened.current_subject_policy(&subject).unwrap(),
        Some(initial)
    );
    assert_eq!(
        serde_json::to_value(reopened.memory(&subject, &memory.id).unwrap().unwrap()).unwrap(),
        serde_json::to_value(&memory).unwrap()
    );
    assert_eq!(
        serde_json::to_value(reopened.read_journal(&reader, &journal).unwrap()).unwrap(),
        before_journal
    );
    assert_eq!(
        serde_json::to_value(
            reopened
                .list_journal_sources(
                    &reader,
                    &journal,
                    None,
                    subjektiv::journal::MAX_JOURNAL_PAGE
                )
                .unwrap()
        )
        .unwrap(),
        before_sources
    );
    assert_eq!(f.ok("GET", &messages, Value::Null).await, before_messages);
    let after_case = tickets.show(ticket.id.into()).unwrap();
    assert_eq!(
        after_case, before_case,
        "body lifecycle must not conclude or edit the case"
    );
    assert_eq!(
        reopened.subject(&subject).unwrap().unwrap().state,
        crate::subjektiv::SubjectState::Active
    );
    let after_history = session_store::read_retained_session_snapshot(
        &root,
        &format!("worker-runtime-{worker}"),
        2 * 1024 * 1024,
    )
    .unwrap();
    assert_eq!(
        after_history.identity.session_id,
        history.identity.session_id
    );
    assert!(
        serde_json::to_string(&after_history.snapshot)
            .unwrap()
            .contains("BODY_CANONICAL_SESSION_MARKER")
    );
    f.stop(&subject, "body-final-stop").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn body_distinct_absent_starts_only_bind_if_admitted_before_publication() {
    let f = ConnectedBody::new().await;
    let subject = f.subject("body-ordered-starts").await;
    let path = format!("{}/start", body_path(&subject));
    let key = crate::subjektiv::subject_worker_singleton_key(&subject).unwrap();
    let owner = || {
        f.connected
            .api
            .store
            .current_worker_singleton_owner(TEST_WORKSPACE_ID, &key)
            .unwrap()
    };

    // Only this authenticated router clone pauses after checking absence and
    // before reserving. The HTTP publisher uses the same store and Runtime.
    let mut delayed = f.connected.api.clone();
    let (reached, mut checkpoint) = tokio::sync::mpsc::channel(1);
    delayed.worker_launch_checkpoint = Some(Arc::new(move |stage| {
        if stage == WorkerLaunchCheckpoint::BeforeReservation {
            let (resume, wait) = std::sync::mpsc::channel::<()>();
            reached.try_send(resume).unwrap();
            wait.recv_timeout(DEADLINE).expect("release delayed start");
        }
    }));
    let pending = response(
        &delayed,
        human_request(
            &f.connected.owner,
            "POST",
            &path,
            Some(absent_start("early")),
        ),
    );
    tokio::pin!(pending);
    let resume = tokio::select! {
        result = &mut pending => panic!("start returned before reservation checkpoint: {result:?}"),
        signal = tokio::time::timeout(DEADLINE, checkpoint.recv()) => {
            signal.expect("start did not reach reservation").unwrap()
        }
    };
    assert_eq!(owner(), None);
    assert_eq!(f.start_allocations(&key), (0, vec![]));

    let publisher = f
        .mutate(&subject, "/start", absent_start("publisher"))
        .await;
    assert_eq!(publisher["disposition"], "accepted", "{publisher}");
    let lease = owner().expect("published singleton");
    let current = serde_json::to_value(subject_body::reference(&lease)).unwrap();
    assert_eq!(publisher["body"]["current"], current);
    let first = f.start_allocations(&key);
    assert_eq!(first.0, 1);
    assert_eq!(first.1.len(), 1);
    assert_eq!(f.worker_count(), 1);

    // The same absent target, but this new ID did not pass admission before
    // publication. Neither the request nor its retry may acquire a binding.
    for _ in 0..2 {
        let (status, rejected) = f.request("POST", &path, absent_start("late")).await;
        assert_eq!(status, StatusCode::CONFLICT, "{rejected}");
        assert_failed_request(&rejected, &subject, "late", "superseded");
        assert_eq!(f.start_allocations(&key), first);
        assert_eq!(owner().as_ref(), Some(&lease));
        assert_eq!(f.worker_count(), 1);
    }

    resume.send(()).unwrap();
    let (status, early) = tokio::time::timeout(DEADLINE, pending)
        .await
        .expect("delayed start did not finish");
    assert_eq!(status, StatusCode::OK, "{early}");
    let saved = f.start_allocations(&key);
    assert_eq!(saved.0, 1);
    let [a, b] = saved.1.as_slice() else {
        panic!("both admitted starts must bind: {saved:?}");
    };
    assert!(saved.1.contains(&first.1[0]));
    assert_ne!(a.0, b.0, "distinct operations");
    assert_ne!(a.1, b.1, "distinct caller fingerprints");
    assert_eq!(a.2, b.2, "same allocation");
    assert_eq!(owner().as_ref(), Some(&lease));
    assert_eq!(f.worker_count(), 1);
    for (id, receipt) in [("early", early), ("publisher", publisher)] {
        assert_eq!(receipt["request_id"], id, "{receipt}");
        assert_eq!(receipt["disposition"], "accepted", "{receipt}");
        assert_eq!(receipt["body"]["current"], current);
        let replay = f.mutate(&subject, "/start", absent_start(id)).await;
        for field in ["request_id", "disposition", "diagnostics"] {
            assert_eq!(replay[field], receipt[field], "{id} replay: {replay}");
        }
        assert_eq!(replay["body"]["current"], current);
        assert_eq!(f.start_allocations(&key), saved);
        assert_eq!(owner().as_ref(), Some(&lease));
        assert_eq!(f.worker_count(), 1);
    }
    f.stop(&subject, "body-ordered-stop").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn body_distinct_concurrent_starts_keep_one_owner_and_reject_foreign_targets() {
    let f = ConnectedBody::new().await;
    let subject = f.subject("body-distinct-subject").await;
    let other = f.subject("body-foreign-subject").await;
    let path = format!("{}/start", body_path(&subject));
    let (a, b) = tokio::join!(
        f.request("POST", &path, absent_start("body-click-a")),
        f.request("POST", &path, absent_start("body-click-b"))
    );
    assert!(
        [&a, &b]
            .iter()
            .any(|(status, body)| *status == StatusCode::OK && body["disposition"] == "accepted"),
        "one request must start the body: {a:?}, {b:?}"
    );
    assert_eq!(f.worker_count(), 1);
    let current = f.read(&subject).await;
    let key = crate::subjektiv::subject_worker_singleton_key(&subject).unwrap();
    let owner = f
        .connected
        .api
        .store
        .current_worker_singleton_owner(TEST_WORKSPACE_ID, &key)
        .unwrap()
        .unwrap();
    assert_eq!(
        serde_json::to_value(subject_body::reference(&owner)).unwrap(),
        current["current"]
    );
    let allocations = || f.start_allocations(&key);
    let saved = allocations();
    assert_eq!(
        saved.0, 1,
        "distinct starts must share one canonical allocation"
    );
    let mut receipts = Vec::new();
    let mut superseded = 0;
    // Both requests may bind the same semantic singleton before it is published.
    // A request that loses before reservation is superseded; retained/unknown
    // requests must instead reconcile their exact input, never a new start ID.
    for (request_id, (status, body)) in [("body-click-a", &a), ("body-click-b", &b)] {
        if *status == StatusCode::CONFLICT && body["request"]["resolution"] == "superseded" {
            assert_failed_request(body, &subject, request_id, "superseded");
            let (retry_status, retry) = f.request("POST", &path, absent_start(request_id)).await;
            assert_eq!(retry_status, StatusCode::CONFLICT, "{retry}");
            assert_failed_request(&retry, &subject, request_id, "superseded");
            superseded += 1;
        } else {
            if *status == StatusCode::CONFLICT {
                assert_failed_request(body, &subject, request_id, "unresolved");
            } else {
                assert_eq!(*status, StatusCode::OK, "{body}");
                assert_eq!(body["request_id"], request_id, "{body}");
                assert_eq!(body["body"]["current"], current["current"], "{body}");
                if body["disposition"] != "accepted" {
                    assert_eq!(body["disposition"], "unknown", "{body}");
                }
            }
            let replay = f.mutate(&subject, "/start", absent_start(request_id)).await;
            assert_eq!(
                replay["disposition"], "accepted",
                "exact reconciliation: {replay}"
            );
            assert_eq!(replay["request_id"], request_id);
            assert_eq!(replay["body"]["current"], current["current"]);
            if body["disposition"] == "accepted" {
                for field in ["request_id", "disposition", "diagnostics"] {
                    assert_eq!(replay[field], body[field], "saved receipt field {field}");
                }
            }
            receipts.push((request_id, replay));
        }
        assert_eq!(
            allocations(),
            saved,
            "exact replay must not allocate or rebind"
        );
    }
    assert_eq!(receipts.len() + superseded, 2);
    assert_eq!(
        saved.1.len(),
        receipts.len(),
        "each admitted request binds the same allocation"
    );
    assert_eq!(f.worker_count(), 1);
    assert_eq!(
        f.connected
            .api
            .store
            .current_worker_singleton_owner(TEST_WORKSPACE_ID, &key)
            .unwrap(),
        Some(owner.clone())
    );
    // Discard an accepted response so the caller really has an unknown outcome.
    // Only the same request may recover it; no terminal evidence comes from GET.
    let (request_id, receipt) = &receipts[0];
    f.lose_start_ack.store(true, Ordering::SeqCst);
    let (lost_status, lost) = f.request("POST", &path, absent_start(request_id)).await;
    assert_eq!(lost_status, StatusCode::BAD_GATEWAY, "{lost}");
    assert!(
        lost.get("request").is_none(),
        "lost ACK cannot settle an intent: {lost}"
    );
    let recovered = f.mutate(&subject, "/start", absent_start(request_id)).await;
    for field in ["request_id", "disposition", "diagnostics"] {
        assert_eq!(
            recovered[field], receipt[field],
            "recovered receipt field {field}"
        );
    }
    assert_eq!(recovered["body"]["current"], current["current"]);
    assert_eq!(allocations(), saved);
    assert_eq!(f.worker_count(), 1);
    let foreign = intent("body-foreign-intent", &current);
    for suffix in ["/start", "/stop", "/stop/outcome"] {
        let (status, result) = f
            .request(
                "POST",
                &format!("{}{suffix}", body_path(&other)),
                foreign.clone(),
            )
            .await;
        assert_eq!(
            status,
            StatusCode::CONFLICT,
            "cross-Subject {suffix}: {result}"
        );
        assert_failed_request(&result, &other, "body-foreign-intent", "superseded");
    }
    let mut old_generation = foreign.clone();
    old_generation["expected_current"]["generation"] = json!(
        (current["current"]["generation"]
            .as_str()
            .unwrap()
            .parse::<u64>()
            .unwrap()
            + 1)
        .to_string()
    );
    for suffix in ["/start", "/stop", "/stop/outcome"] {
        let (status, result) = f
            .request(
                "POST",
                &format!("{}{suffix}", body_path(&subject)),
                old_generation.clone(),
            )
            .await;
        assert_eq!(
            status,
            StatusCode::CONFLICT,
            "stale generation {suffix}: {result}"
        );
        assert_failed_request(&result, &subject, "body-foreign-intent", "superseded");
    }
    let reader = seed_test_api_token(f.connected.api.store.as_ref(), "connected-body-reader");
    // Possession of an admitted request ID is not current owner authority.
    for (request_id, _) in &receipts {
        let (status, result) = response(
            &f.connected.api,
            human_request(&reader, "POST", &path, Some(absent_start(request_id))),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "saved start replay by non-owner: {result}"
        );
        assert!(
            result["request"].is_null(),
            "authorization supplies no terminal evidence: {result}"
        );
    }
    for (method, suffix, body) in [
        ("GET", "", None),
        ("POST", "/start", Some(foreign.clone())),
        ("POST", "/stop", Some(foreign.clone())),
        ("POST", "/stop/outcome", Some(foreign.clone())),
    ] {
        let (status, result) = response(
            &f.connected.api,
            human_request(
                &reader,
                method,
                &format!("{}{suffix}", body_path(&subject)),
                body,
            ),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "non-owner {suffix}: {result}"
        );
        assert!(
            result["request"].is_null(),
            "authorization before action admission supplies no request resolution: {result}"
        );
    }
    let wrong_workspace = body_path(&subject).replace(TEST_WORKSPACE_ID, "not-this-workspace");
    let (status, result) = f
        .request("POST", &format!("{wrong_workspace}/stop"), foreign)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{result}");
    assert_eq!(f.read(&subject).await["current"], current["current"]);
    assert!(f.read(&other).await["current"].is_null());
    assert_eq!(f.worker_count(), 1);
    f.stop(&subject, "body-distinct-cleanup").await;
    let stopped = f.read(&subject).await;
    assert_eq!(stopped["current"], current["current"]);
    assert_eq!(stopped["observation"]["worker"]["state"], "stopped");
    let mut stale = intent("body-stopped-wrong-generation", &stopped);
    // Stop preserves the current generation. Change only that target fence,
    // keeping the actual stopped lifetime's observation token for the negative.
    stale["expected_current"]["generation"] =
        old_generation["expected_current"]["generation"].clone();
    for suffix in ["/start", "/stop", "/stop/outcome"] {
        let (status, result) = f
            .request(
                "POST",
                &format!("{}{suffix}", body_path(&subject)),
                stale.clone(),
            )
            .await;
        assert_eq!(
            status,
            StatusCode::CONFLICT,
            "stopped stale generation {suffix}: {result}"
        );
        assert_failed_request(
            &result,
            &subject,
            "body-stopped-wrong-generation",
            "superseded",
        );
    }
    assert_eq!(
        f.read(&subject).await["observation"]["worker"]["state"],
        "stopped"
    );
    assert_eq!(
        f.connected
            .api
            .store
            .current_worker_singleton_owner(TEST_WORKSPACE_ID, &key)
            .unwrap(),
        Some(owner)
    );
    assert_eq!(
        allocations(),
        saved,
        "foreign/stale/denied requests cannot rebind"
    );
    assert_eq!(f.worker_count(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn body_start_and_restore_do_not_repair_missing_session_record_permission() {
    let f = ConnectedBody::new().await;
    let subject = f.subject("body-revoked-subject").await;
    super::chat_tests::adopt_chat_policy(&f.connected.api, &f.connected.owner, &subject,
        r#"{ sets = ["conversation", "work-coordination"]; exclude_namespaces = [{ namespace = "session"; keys = ["session.record"]; }]; }"#).await;
    let revoked = open_subjektiv_store(&f.connected.api)
        .unwrap()
        .current_subject_policy(&subject)
        .unwrap()
        .unwrap();
    let (status, denied) = f
        .request(
            "POST",
            &format!("{}/start", body_path(&subject)),
            absent_start("body-denied-start"),
        )
        .await;
    assert!(
        status == StatusCode::FORBIDDEN
            || (status == StatusCode::OK && denied["disposition"] != "accepted"),
        "required startup authorization must refuse: {status}: {denied}"
    );
    assert!(
        denied.to_string().contains("session.record"),
        "actionable missing-operation diagnostic: {denied}"
    );
    assert_eq!(
        open_subjektiv_store(&f.connected.api)
            .unwrap()
            .current_subject_policy(&subject)
            .unwrap()
            .unwrap(),
        revoked
    );
    assert!(
        open_subjektiv_store(&f.connected.api)
            .unwrap()
            .subject_session_attributions(&subject)
            .unwrap()
            .is_empty(),
        "refused startup must not register a protected Session"
    );

    // Unlike fresh registration, restoring a confirmed Session does not require
    // session.record again. It must preserve attribution without regranting the
    // operation that the owner revoked after the successful start.
    let subject = f.subject("body-restore-revoked-subject").await;
    let started = f
        .mutate(&subject, "/start", absent_start("body-authorized-start"))
        .await;
    assert_eq!(started["disposition"], "accepted", "{started}");
    f.stop(&subject, "body-before-revoked-restore").await;
    super::chat_tests::adopt_chat_policy(&f.connected.api, &f.connected.owner, &subject,
        r#"{ sets = ["conversation", "work-coordination"]; exclude_namespaces = [{ namespace = "session"; keys = ["session.record"]; }]; }"#).await;
    let revoked = open_subjektiv_store(&f.connected.api)
        .unwrap()
        .current_subject_policy(&subject)
        .unwrap()
        .unwrap();
    let store = open_subjektiv_store(&f.connected.api).unwrap();
    let attribution = store.subject_session_attributions(&subject).unwrap();
    assert_eq!(attribution.len(), 1);
    let observed = f.read(&subject).await;
    let request = intent("body-restore-without-record", &observed);
    let restored = f.mutate(&subject, "/start", request.clone()).await;
    assert_eq!(restored["disposition"], "accepted", "{restored}");
    let replay = f.mutate(&subject, "/start", request).await;
    assert_eq!(replay["disposition"], "accepted", "{replay}");
    assert_eq!(
        store.current_subject_policy(&subject).unwrap().unwrap(),
        revoked
    );
    assert_eq!(
        f.read(&subject).await["current"],
        observed["current"],
        "restore must not replace singleton generation"
    );
    assert_eq!(
        f.read(&subject).await["observation"]["worker"]["state"],
        "idle"
    );
    let (status, denied) = connected_authorization_post(
        &f.connected.backend_url,
        &f.connected.identity,
        &RuntimeWorkerRef::new(
            CONNECTED_RUNTIME,
            observed["current"]["worker_id"].as_str().unwrap(),
        ),
        &format!("/api/w/{TEST_WORKSPACE_ID}/subjektiv/sessions"),
        &json!({"session_id":attribution[0].session_id,"create_if_missing":true}),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "restore must not regrant session.record: {denied}"
    );
    assert_eq!(
        store.subject_session_attributions(&subject).unwrap(),
        attribution
    );
    f.stop(&subject, "body-revoked-restore-cleanup").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn body_retained_stop_and_restore_input_mismatches_remain_unresolved() {
    let f = ConnectedBody::new().await;
    let subject = f.subject("body-input-mismatch-subject").await;
    f.mutate(
        &subject,
        "/start",
        absent_start("body-input-mismatch-start"),
    )
    .await;
    let original_stop = f.stop(&subject, "body-owned-stop").await;
    let mut changed_stop = original_stop.clone();
    changed_stop["expected_observation_token"] = json!("different-input-same-stop-id");
    for suffix in ["/stop", "/stop/outcome"] {
        let (status, error) = f
            .request(
                "POST",
                &format!("{}{suffix}", body_path(&subject)),
                changed_stop.clone(),
            )
            .await;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert_failed_request(&error, &subject, "body-owned-stop", "unresolved");
    }
    let stopped = f.read(&subject).await;
    let original_restore = intent("body-owned-restore", &stopped);
    let restored = f.mutate(&subject, "/start", original_restore.clone()).await;
    assert_eq!(restored["disposition"], "accepted", "{restored}");
    let mut changed_restore = original_restore.clone();
    changed_restore["expected_observation_token"] = json!("different-input-same-restore-id");
    let (status, error) = f
        .request(
            "POST",
            &format!("{}/start", body_path(&subject)),
            changed_restore,
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{error}");
    assert_failed_request(&error, &subject, "body-owned-restore", "unresolved");
    let replay = f.mutate(&subject, "/start", original_restore).await;
    assert_eq!(replay["request_id"], "body-owned-restore");
    assert_eq!(replay["disposition"], "accepted", "{replay}");
    assert_eq!(f.read(&subject).await["current"], stopped["current"]);
    assert_eq!(f.worker_count(), 1);
    f.stop(&subject, "body-input-mismatch-cleanup").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn body_pending_lifecycle_conflicts_do_not_claim_stale_request_nonacceptance() {
    let f = ConnectedBody::new().await;
    let subject = f.subject("body-busy-subject").await;
    f.mutate(&subject, "/start", absent_start("body-busy-start"))
        .await;
    let running = f.read(&subject).await;
    let pending = intent("body-pending-stop", &running);
    let source = RuntimeWorkerRef::new(
        CONNECTED_RUNTIME,
        running["current"]["worker_id"].as_str().unwrap(),
    );
    let api = f.connected.api.clone();
    let token = pending["expected_observation_token"]
        .as_str()
        .unwrap()
        .to_owned();
    let runtime_request = WorkerLifecycleRequest {
        reason: Some("Stopped from the Subject screen; Subject data is retained".into()),
        stop_intent: Some(runtime_api::WorkerStopIntent {
            expected_observation_token: token,
            request_id: "body-pending-stop".into(),
        }),
    };
    let admission_source = source.clone();
    let admission_request = runtime_request.clone();
    // Use the production signed Runtime admission, without executing cleanup yet.
    // The raw Runtime intent is not in the browser caller's hashed namespace.
    let admission = tokio::task::spawn_blocking(move || {
        api.runtime
            .coordinate_worker_stop(&admission_source, admission_request)
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(admission, runtime_api::WorkerStopOutcome::Pending);
    let occupied = f.read(&subject).await;
    let request = intent("body-busy-restore", &occupied);
    for _ in 0..2 {
        let (status, error) = f
            .request(
                "POST",
                &format!("{}/start", body_path(&subject)),
                request.clone(),
            )
            .await;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert_failed_request(&error, &subject, "body-busy-restore", "unresolved");
    }
    assert_eq!(f.read(&subject).await["current"], running["current"]);
    assert_eq!(f.worker_count(), 1);
    let api = f.connected.api.clone();
    tokio::task::spawn_blocking(move || {
        assert_eq!(
            api.runtime
                .worker_stop_outcome(&source, runtime_request.clone())
                .unwrap(),
            runtime_api::WorkerStopOutcome::Pending
        );
        let completed = api
            .runtime
            .stop_worker(&source, runtime_request.clone())
            .unwrap();
        assert_eq!(completed.state, InternalWorkerOperationState::Accepted);
        assert!(matches!(
            api.runtime
                .worker_stop_outcome(&source, runtime_request)
                .unwrap(),
            runtime_api::WorkerStopOutcome::Stopped { .. }
        ));
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn denied_session_registration_releases_failed_body_and_allows_a_new_start() {
    let f = ConnectedBody::new().await;
    let subject = f.subject("failed-session-registration").await;
    let store = open_subjektiv_store(&f.connected.api).unwrap();
    super::chat_tests::adopt_chat_policy(&f.connected.api, &f.connected.owner, &subject, "{}")
        .await;
    let denied = store.current_subject_policy(&subject).unwrap().unwrap();
    let request = absent_start("failed-body-start");
    let failed = f.mutate(&subject, "/start", request.clone()).await;
    assert_eq!(failed["disposition"], "rejected", "{failed}");
    assert_eq!(failed["body"]["observation"]["kind"], "absent", "{failed}");
    assert_eq!(f.worker_count(), 0);
    assert!(
        store
            .subject_session_attributions(&subject)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store.current_subject_policy(&subject).unwrap().unwrap(),
        denied
    );
    // A terminal allocation retry must settle, never allocate a second Worker.
    let replay = f.mutate(&subject, "/start", request).await;
    assert_eq!(replay["disposition"], "rejected", "{replay}");
    assert_eq!(f.worker_count(), 0);
    super::chat_tests::adopt_chat_policy(
        &f.connected.api,
        &f.connected.owner,
        &subject,
        r#"{ sets = ["conversation", "work-coordination"]; }"#,
    )
    .await;
    let started = f
        .mutate(&subject, "/start", absent_start("new-body-start"))
        .await;
    assert_eq!(started["disposition"], "accepted", "{started}");
    assert_eq!(f.read(&subject).await["current"]["generation"], "2");
    assert_eq!(f.worker_count(), 1);
    f.stop(&subject, "stop-new-body").await;
}

// This model supports both the Subject and its ordinary child. No model chooses
// authority or fabricates execution receipts; it only records real caller input.
#[derive(Clone)]
struct ManagementModel(ModelInputRecorder);
#[async_trait::async_trait]
impl agen::llm_client::LlmClient for ManagementModel {
    fn clone_boxed(&self) -> Box<dyn agen::llm_client::LlmClient> {
        Box::new(self.clone())
    }
    async fn stream(
        &self,
        request: agen::llm_client::Request,
    ) -> std::result::Result<agen::llm_client::client::ResponseStream, agen::llm_client::ClientError>
    {
        use agen::llm_client::event::{Event, StopReason};
        self.0.record(&request);
        Ok(Box::pin(futures::stream::iter([
            Ok(Event::text_block_start(0)),
            Ok(Event::text_delta(0, "scripted management turn")),
            Ok(Event::text_block_stop(0, Some(StopReason::EndTurn))),
        ])))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn subject_body_same_id_restore_preserves_spawned_child_control_session_and_reply() {
    exercise_subject_child_management(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn subject_body_successor_preserves_spawned_child_control_session_and_reply() {
    exercise_subject_child_management(true).await;
}

async fn stop_management_body(f: &ConnectedBody, subject: &str, mut observed: Value) -> usize {
    let mut stale = 0;
    for attempt in 0..3 {
        let request = intent(&format!("management-successor-stop-{attempt}"), &observed);
        let (status, result) = f
            .request(
                "POST",
                &format!("{}/stop", body_path(subject)),
                request.clone(),
            )
            .await;
        let fresh = f.read(subject).await;
        let (outcome_status, outcome) = f
            .request(
                "POST",
                &format!("{}/stop/outcome", body_path(subject)),
                request.clone(),
            )
            .await;
        let current = &fresh["current"];
        let worker = RuntimeWorkerRef::new(
            current["runtime_id"].as_str().unwrap(),
            current["worker_id"].as_str().unwrap(),
        );
        let lease = f
            .connected
            .api
            .store
            .require_current_worker_singleton_owner(TEST_WORKSPACE_ID, &worker)
            .unwrap()
            .unwrap();
        let store = open_subjektiv_store(&f.connected.api).unwrap();
        let writers: Vec<_> = store
            .subject_session_attributions(subject)
            .unwrap()
            .into_iter()
            .filter(|attr| attr.worker_id == worker.worker_id)
            .map(|attr| {
                let host = subjektiv::journal::JournalHostContext::validated_session(&store, attr)
                    .unwrap();
                let active = host.writer_binding_id().map(|id| {
                    store
                        .journal_writer_active(&subjektiv::journal::JournalWriterBinding {
                            subject_id: subject.into(),
                            runtime_id: worker.runtime_id.clone(),
                            worker_id: worker.worker_id.clone(),
                            binding_id: id.into(),
                        })
                        .unwrap()
                });
                active
            })
            .collect();
        let sources = session_store::worker_sources::WorkerSessionSources::new(
            &f.connected.runtime_root,
            session_store::worker_sources::WorkerSessionOwner {
                workspace_id: TEST_WORKSPACE_ID.into(),
                worker_id: worker.worker_id.clone(),
            },
        )
        .unwrap();
        let token_changed = request["expected_observation_token"]
            != fresh["observation"]["worker"]["restore_observation_token"];
        eprintln!(
            "MANAGEMENT_STOP_FACTS {}",
            json!({
                "attempt":attempt, "http":status.as_u16(),
                "resolution":result["request"]["resolution"],
                "disposition":result["disposition"], "current":current,
                "canonical_generation":lease.generation.to_string(), "writers_active":writers,
                "release_fence_exists":sources.release_fence_path().try_exists().unwrap(),
                "before_state":observed["observation"]["worker"]["state"],
                "after_state":fresh["observation"]["worker"]["state"],
                "before_sequence":observed["observation"]["worker"]["worker_state"]["state_sequence"],
                "after_sequence":fresh["observation"]["worker"]["worker_state"]["state_sequence"],
                "token_changed":token_changed, "outcome_http":outcome_status.as_u16(),
                "exact_outcome":outcome["outcome"],
            })
        );
        assert_eq!(outcome_status, StatusCode::OK, "exact outcome unavailable");
        if status == StatusCode::OK {
            assert_eq!(result["disposition"], "accepted");
            assert_eq!(outcome["outcome"], "stopped");
            return stale;
        }
        assert_eq!(
            status,
            StatusCode::CONFLICT,
            "Stop was not definitively rejected"
        );
        assert_eq!(result["request"]["resolution"], "not_accepted");
        assert_eq!(result["request"]["request_id"], request["request_id"]);
        assert_eq!(
            result["message"],
            "Worker lifecycle observation is stale; this request was not accepted"
        );
        assert_eq!(
            outcome["outcome"], "not_found",
            "never replace pending/unknown intent"
        );
        assert_eq!(
            fresh["current"], observed["current"],
            "do not follow a different body"
        );
        assert!(token_changed);
        stale += 1;
        observed = fresh;
    }
    panic!("Stop remained stale after three explicit intents");
}

async fn exercise_subject_child_management(replace: bool) {
    let mut f = ConnectedBody::with_model(ManagementModel).await;
    let subject = f.subject("management-subject").await;
    f.mutate(&subject, "/start", absent_start("management-start"))
        .await;
    let before = f.read(&subject).await;
    let parent = RuntimeWorkerRef::new(
        CONNECTED_RUNTIME,
        before["current"]["worker_id"].as_str().unwrap(),
    );
    let control = format!("/api/w/{TEST_WORKSPACE_ID}/worker-control/workers");
    let request = CreateWorkspaceWorkerRequest {
        runtime_id: CONNECTED_RUNTIME.into(),
        display_name: "Subject direct child".into(),
        singleton_key: None,
        profile: Some("builtin:companion".into()),
        initial_submit: vec![],
        workdir_attachments: vec![],
        feature_connections: Default::default(),
        control_operation_id: Some("management-child-create".into()),
        authorization: server_api::launch_policy::WorkerCreationAuthorization::Assignment {
            assignment: Some(key_assignment(&["worker.messaging"])),
        },
    };
    let (status, created) = connected_worker_request(
        &f.connected.backend_url,
        &f.connected.identity,
        &parent,
        "POST",
        &control,
        &serde_json::to_value(&request).unwrap(),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "signed normal Subject spawn: {created}"
    );
    let child = RuntimeWorkerRef::new(CONNECTED_RUNTIME, created["worker_id"].as_str().unwrap());
    assert_ne!(child, parent);
    assert_eq!(f.worker_count(), 2);
    let canonical = f
        .connected
        .api
        .store
        .get_active_worker_control_grant(TEST_WORKSPACE_ID, &parent, &child)
        .unwrap()
        .unwrap();
    let execution = f
        .connected
        .api
        .config_store
        .with_conn(|conn| {
            crate::launch_policy::core_grant(
                conn,
                TEST_WORKSPACE_ID,
                &child.runtime_id,
                &child.worker_id,
            )
        })
        .unwrap()
        .unwrap();
    let grants_before = f
        .connected
        .api
        .store
        .list_active_worker_control_grants(TEST_WORKSPACE_ID, &parent, 100)
        .unwrap();
    let reply = f
        .connected
        .api
        .store
        .get_active_worker_control_grant(TEST_WORKSPACE_ID, &child, &parent)
        .unwrap()
        .unwrap();
    assert_eq!(canonical.relation, "spawned");
    assert_eq!(reply.relation, "reply");
    assert_eq!(reply.permissions, vec!["notify"]);

    f.stop(&subject, "management-stop-parent").await;
    let stopped = f.read(&subject).await;
    assert_eq!(stopped["observation"]["worker"]["state"], "stopped");
    let restore = f
        .mutate(
            &subject,
            "/start",
            intent("management-restore-parent", &stopped),
        )
        .await;
    assert_eq!(restore["disposition"], "accepted", "{restore}");
    let restored = f.read(&subject).await;
    assert_eq!(
        restored["current"], before["current"],
        "same Worker and singleton generation"
    );
    assert_eq!(
        f.worker_count(),
        2,
        "neither parent nor child is regenerated"
    );
    let (status, list) = connected_worker_request(
        &f.connected.backend_url,
        &f.connected.identity,
        &parent,
        "GET",
        &control,
        &Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert!(
        list["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["subject"]["worker_id"] == child.worker_id)
    );
    let child_path = format!("{control}/{}/{}", child.runtime_id, child.worker_id);
    let (status, details) = connected_worker_request(
        &f.connected.backend_url,
        &f.connected.identity,
        &parent,
        "GET",
        &child_path,
        &Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{details}");
    let mut events = f.connected.runtime.subscribe_worker_observation().unwrap();
    let marker = "SUBJECT_RESTORED_CHILD_INPUT";
    let (status, sent) = connected_worker_request(
        &f.connected.backend_url,
        &f.connected.identity,
        &parent,
        "POST",
        &format!("{child_path}/input"),
        &json!({"content":marker}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{sent}");
    assert_eq!(sent["state"], "accepted");
    let input = tokio::time::timeout(DEADLINE, f.inputs.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(input.contains(marker), "{input}");
    body_idle(&mut events, &child.worker_id).await;
    let (status, capture) = connected_worker_request(
        &f.connected.backend_url,
        &f.connected.identity,
        &parent,
        "POST",
        &format!("/api/w/{TEST_WORKSPACE_ID}/worker-observation/session"),
        &json!({"kind":"runtime_worker","runtime_id":child.runtime_id,"worker_id":child.worker_id}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{capture}");
    let captured: server_api::WorkerObservationCaptureResponse =
        serde_json::from_value(capture).unwrap();
    assert_eq!(captured.session.entries.iter().filter(|entry|matches!(&entry.data,
        protocol::SessionSnapshotEntryData::UserInput { segments } if segments==&vec![protocol::Segment::text(marker)])).count(),1);

    let parent_input = format!("{control}/{}/{}/input", parent.runtime_id, parent.worker_id);
    let reply_marker = "SUBJECT_CHILD_REPLY_AFTER_RESTORE";
    let (status,notified)=connected_worker_request(&f.connected.backend_url,&f.connected.identity,&child,
        "POST",&parent_input,&json!({"kind":"notify","content":reply_marker,"submission_request_id":"management-reply-once"})).await;
    assert_eq!(status, StatusCode::OK, "{notified}");
    assert_eq!(
        notified["disposition"], "accepted",
        "acceptance is not model processing"
    );
    assert_eq!(
        f.read(&subject).await["observation"]["worker"]["state"],
        "idle",
        "Notify does not implicitly start P"
    );
    super::chat_tests::adopt_chat_defaults(&f.connected.api, &f.connected.owner).await;
    let conversation = f
        .ok(
            "POST",
            &format!("/api/w/{TEST_WORKSPACE_ID}/chat/conversations"),
            json!({"operation_id":"management-conversation","subject_id":subject}),
        )
        .await;
    let mut events = f.connected.runtime.subscribe_worker_observation().unwrap();
    let delivered=f.ok("POST",&format!("/api/w/{TEST_WORKSPACE_ID}/chat/conversations/{}/messages",conversation["id"].as_str().unwrap()),
        json!({"operation_id":"management-process-reply","text":"Process the pending child reply"})).await;
    assert_eq!(delivered["delivery"]["state"], "accepted");
    let input = tokio::time::timeout(DEADLINE, f.inputs.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(
        input.contains(reply_marker),
        "real Subject turn must receive child Notify: {input}"
    );
    body_idle(&mut events, &parent.worker_id).await;
    assert_eq!(
        f.connected
            .api
            .store
            .get_worker_control_grant(TEST_WORKSPACE_ID, &canonical.grant_id)
            .unwrap()
            .unwrap(),
        canonical
    );
    assert_eq!(
        f.connected
            .api
            .store
            .get_worker_control_grant(TEST_WORKSPACE_ID, &reply.grant_id)
            .unwrap()
            .unwrap(),
        reply
    );
    assert_eq!(
        f.connected
            .api
            .store
            .list_active_worker_control_grants(TEST_WORKSPACE_ID, &parent, 100)
            .unwrap(),
        grants_before
    );
    let after = f
        .connected
        .api
        .config_store
        .with_conn(|conn| {
            crate::launch_policy::core_grant(
                conn,
                TEST_WORKSPACE_ID,
                &child.runtime_id,
                &child.worker_id,
            )
        })
        .unwrap()
        .unwrap();
    assert_eq!(
        serde_json::to_value(after).unwrap(),
        serde_json::to_value(&execution).unwrap()
    );
    if !replace {
        f.stop(&subject, "management-final-parent-stop").await;
        return;
    }

    // Normal user Host release seals the real writer/recording scope and waits
    // for the Runtime disconnect receipt. Never mutate singleton/grant rows.
    let released = f
        .ok(
            "POST",
            &format!("/api/w/{TEST_WORKSPACE_ID}/subjektiv/journal/release"),
            json!({"worker":parent,"operation_id":"management-release-parent"}),
        )
        .await;
    assert_eq!(released["state"], "disconnected");
    assert!(released.get("binding_id").is_none());
    let absent = f.read(&subject).await;
    assert!(absent["current"].is_null(), "{absent}");
    let next = f
        .mutate(
            &subject,
            "/start",
            absent_start("management-successor-start"),
        )
        .await;
    assert_eq!(next["disposition"], "accepted", "{next}");
    let current = f.read(&subject).await;
    let successor = RuntimeWorkerRef::new(
        CONNECTED_RUNTIME,
        current["current"]["worker_id"].as_str().unwrap(),
    );
    assert_ne!(successor, parent);
    assert_ne!(current["current"], before["current"]);
    let path = format!("/api/w/{TEST_WORKSPACE_ID}/subjektiv/journal/release/observe");
    let observed = f
        .ok(
            "POST",
            &path,
            json!({"worker":parent,"operation_id":"management-release-parent"}),
        )
        .await;
    assert_eq!(observed["current_owner"], false);
    assert_eq!(observed["runtime_snapshot"], "disconnected");
    assert_eq!(observed["host_completed"], true);
    assert_eq!(observed["host_disconnect_proof"], true);
    assert!(observed.get("binding_id").is_none());
    let (status, _) = f
        .request(
            "POST",
            &path,
            json!({"worker":successor,"operation_id":"management-release-parent"}),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, list) = connected_worker_request(
        &f.connected.backend_url,
        &f.connected.identity,
        &successor,
        "GET",
        &control,
        &Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "successor list: {list}");
    assert!(
        list["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["subject"]["worker_id"] == child.worker_id)
    );
    let (status, old) = connected_worker_request(
        &f.connected.backend_url,
        &f.connected.identity,
        &parent,
        "GET",
        &control,
        &Value::Null,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "released body's request proof cannot revive authority: {old}"
    );
    assert_eq!(old["message"], "invalid runtime request proof");
    let marker = "SUBJECT_SUCCESSOR_CHILD_INPUT";
    let mut events = f.connected.runtime.subscribe_worker_observation().unwrap();
    let (status, sent) = connected_worker_request(
        &f.connected.backend_url,
        &f.connected.identity,
        &successor,
        "POST",
        &format!("{child_path}/input"),
        &json!({"content":marker}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{sent}");
    assert_eq!(sent["state"], "accepted");
    body_idle(&mut events, &child.worker_id).await;
    let (status, capture) = connected_worker_request(
        &f.connected.backend_url,
        &f.connected.identity,
        &successor,
        "POST",
        &format!("/api/w/{TEST_WORKSPACE_ID}/worker-observation/session"),
        &json!({"kind":"runtime_worker","runtime_id":child.runtime_id,"worker_id":child.worker_id}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{capture}");
    assert!(serde_json::to_string(&capture).unwrap().contains(marker));
    let (status, stopped_child) = connected_worker_request(
        &f.connected.backend_url,
        &f.connected.identity,
        &successor,
        "POST",
        &format!("{child_path}/stop"),
        &json!({"reason":"successor control"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{stopped_child}");
    assert_eq!(stopped_child["state"], "accepted");
    let (status, details) = connected_worker_request(
        &f.connected.backend_url,
        &f.connected.identity,
        &successor,
        "GET",
        &child_path,
        &Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{details}");
    assert_eq!(details["state"], "stopped");
    let (status, restored_child) = connected_worker_request(
        &f.connected.backend_url,
        &f.connected.identity,
        &successor,
        "POST",
        &format!("{child_path}/restore"),
        &json!({
            "request_id":"management-successor-child-restore",
            "expected_observation_token":details["restore_observation_token"],
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{restored_child}");
    assert_eq!(restored_child["result"]["state"], "accepted");
    eprintln!("MANAGEMENT_CONTROL_FACTS child Stop=accepted/observed=stopped Restore=accepted");
    let (status,reply_result)=connected_worker_request(&f.connected.backend_url,&f.connected.identity,&child,
        "POST",&format!("{control}/{}/{}/input",successor.runtime_id,successor.worker_id),
        &json!({"kind":"notify","content":"explicit successor reply","submission_request_id":"management-successor-reply"})).await;
    assert_eq!(status, StatusCode::OK, "{reply_result}");
    assert_eq!(reply_result["disposition"], "accepted");
    let (status,fixed)=connected_worker_request(&f.connected.backend_url,&f.connected.identity,&child,
        "POST",&parent_input,&json!({"kind":"notify","content":"fixed old target","submission_request_id":"management-fixed-old-target"})).await;
    assert!(
        status.is_client_error(),
        "fixed Notify(P) must not silently redirect to P2: {status} {fixed}"
    );
    let stale_stop_observation = f.read(&subject).await;
    let mut successor_events = f.connected.runtime.subscribe_worker_observation().unwrap();
    let delivered = f
        .ok(
            "POST",
            &format!(
                "/api/w/{TEST_WORKSPACE_ID}/chat/conversations/{}/messages",
                conversation["id"].as_str().unwrap()
            ),
            json!({
                "operation_id":"management-process-successor-reply",
                "text":"SUCCESSOR_EXPLICIT_REPLY_TURN",
            }),
        )
        .await;
    assert_eq!(delivered["delivery"]["state"], "accepted");
    let successor_input = tokio::time::timeout(DEADLINE, async {
        loop {
            let input = f.inputs.recv().await.expect("scripted model request");
            if input.contains("SUCCESSOR_EXPLICIT_REPLY_TURN") {
                break input;
            }
        }
    })
    .await
    .unwrap();
    assert!(successor_input.contains("explicit successor reply"));
    body_idle(&mut successor_events, &successor.worker_id).await;
    eprintln!("MANAGEMENT_REPLY_FACTS successor explicit chat consumed the accepted child reply");
    let other = f.subject("management-other-subject").await;
    f.mutate(&other, "/start", absent_start("management-other-start"))
        .await;
    let other_body = f.read(&other).await;
    let other_worker = RuntimeWorkerRef::new(
        CONNECTED_RUNTIME,
        other_body["current"]["worker_id"].as_str().unwrap(),
    );
    let (status, denied) = connected_worker_request(
        &f.connected.backend_url,
        &f.connected.identity,
        &other_worker,
        "GET",
        &child_path,
        &Value::Null,
    )
    .await;
    assert!(
        status.is_client_error(),
        "another Subject cannot manage C: {status} {denied}"
    );
    let (status, child_before_denials) = connected_worker_request(
        &f.connected.backend_url,
        &f.connected.identity,
        &successor,
        "GET",
        &child_path,
        &Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{child_before_denials}");
    assert_eq!(child_before_denials["state"], "idle");
    owner_subject_policy(
        &f.connected.api,
        &f.connected.owner,
        &subject,
        Default::default(),
    )
    .await;
    for (operation, input) in [
        ("stop", json!({"reason":"denied successor stop"})),
        (
            "restore",
            json!({
                "request_id":"denied-successor-child-restore",
                "expected_observation_token":child_before_denials["restore_observation_token"],
            }),
        ),
    ] {
        let (status, _) = connected_worker_request(
            &f.connected.backend_url,
            &f.connected.identity,
            &successor,
            "POST",
            &format!("{child_path}/{operation}"),
            &input,
        )
        .await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "current policy must deny {operation}"
        );
    }
    let unchanged = f.connected.api.runtime.worker(&child).unwrap();
    assert_eq!(
        serde_json::to_value(unchanged.restore_observation_token).unwrap(),
        child_before_denials["restore_observation_token"]
    );
    eprintln!(
        "MANAGEMENT_CONTROL_FACTS empty current policy Stop=403 Restore=403 child observation fence unchanged"
    );
    let (status, denied) = connected_worker_request(
        &f.connected.backend_url,
        &f.connected.identity,
        &successor,
        "GET",
        &control,
        &Value::Null,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "current policy still fences P2: {denied}"
    );
    assert_eq!(
        f.connected
            .api
            .store
            .get_worker_control_grant(TEST_WORKSPACE_ID, &canonical.grant_id)
            .unwrap()
            .unwrap(),
        canonical
    );
    assert_eq!(
        f.connected
            .api
            .store
            .get_worker_control_grant(TEST_WORKSPACE_ID, &reply.grant_id)
            .unwrap()
            .unwrap(),
        reply
    );
    let after = f
        .connected
        .api
        .config_store
        .with_conn(|conn| {
            crate::launch_policy::core_grant(
                conn,
                TEST_WORKSPACE_ID,
                &child.runtime_id,
                &child.worker_id,
            )
        })
        .unwrap()
        .unwrap();
    assert_eq!(
        serde_json::to_value(after).unwrap(),
        serde_json::to_value(&execution).unwrap()
    );
    f.stop(&other, "management-other-stop").await;
    assert!(stop_management_body(&f, &subject, stale_stop_observation).await >= 1);
}

#[path = "subject_management_revocation_tests.rs"]
mod management_revocation;

#[path = "subject_lifecycle_notification_tests.rs"]
mod lifecycle_notification;

#[path = "subject_active_control_tests.rs"]
mod active_control;

#[path = "subject_management_boundary_tests.rs"]
mod management_boundary;
