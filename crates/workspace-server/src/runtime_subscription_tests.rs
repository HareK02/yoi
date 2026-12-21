use super::*;
use protocol::subscription::{SubscriptionWorkerIds, SubscriptionWorkerState};
use worker_runtime::Runtime;
use worker_runtime::catalog::{CreateWorkerRequest, ProfileSelector, ProfileSourceArchiveSource};
use worker_runtime::execution::{
    WorkerExecutionBackend, WorkerExecutionOperation, WorkerExecutionResult,
    WorkerExecutionSpawnRequest, WorkerExecutionSpawnResult,
};
use worker_runtime::identity::{WorkerId, WorkerRef};

#[path = "worker_projection_reopen_tests.rs"]
mod projection_reopen;

#[derive(Debug)]
struct TestExecutionBackend;

impl WorkerExecutionBackend for TestExecutionBackend {
    fn backend_id(&self) -> &str {
        "runtime-subscription-test"
    }

    fn spawn_worker(&self, _request: WorkerExecutionSpawnRequest) -> WorkerExecutionSpawnResult {
        WorkerExecutionSpawnResult::connected(
            protocol::WorkerStateSnapshot {
                ..protocol::WorkerStatus::Idle.into()
            },
            Vec::new(),
        )
    }

    fn dispatch_input(
        &self,
        _worker_ref: &WorkerRef,
        input: worker_runtime::interaction::WorkerInput,
    ) -> WorkerExecutionResult {
        if let Some(submission_request_id) = input.submission_request_id {
            WorkerExecutionResult::accepted_submission(
                WorkerExecutionOperation::Input,
                submission_request_id,
                uuid::Uuid::now_v7().to_string(),
                protocol::SubmissionDisposition::Started,
            )
        } else {
            WorkerExecutionResult::accepted(WorkerExecutionOperation::Input)
        }
    }

    fn stop_worker(&self, _worker_ref: &WorkerRef) -> WorkerExecutionResult {
        WorkerExecutionResult::accepted(WorkerExecutionOperation::Stop)
    }
}

const TOKEN: &str = "runtime-subscription-test-token";

fn create_request(name: &str) -> CreateWorkerRequest {
    CreateWorkerRequest {
        plugin_execution: None,
        worker_id: WorkerId::now_v7(),
        create_fingerprint: "test-create".to_string(),
        profile: ProfileSelector::Builtin("builtin:companion".to_string()),
        display_name: Some(name.to_string()),
        config_bundle: None,
        profile_source: ProfileSourceArchiveSource::Embedded {
            archive: crate::profile_settings::builtin_profile_source_archive(
                &ProfileSelector::Builtin("builtin:default".to_string()),
            )
            .unwrap(),
        },
        initial_input: None,
        workdir_attachment_requests: Vec::new(),
        workdir_attachments: Vec::new(),
        worker_observation_enabled: false,
        worker_observation_grants: Vec::new(),
        workspace_api: None,
        memory_settings: None,
        feature_initialization: Default::default(),
        backend_job: None,
    }
}

async fn start_runtime_server(
    listener: tokio::net::TcpListener,
    runtime: Runtime,
) -> tokio::task::JoinHandle<()> {
    let router = worker_runtime::http_server::runtime_http_router(runtime, TOKEN.to_string());
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    })
}

async fn fixture() -> (Runtime, RemoteRuntimeConfig, tokio::task::JoinHandle<()>) {
    let runtime = Runtime::with_execution_backend(
        worker_runtime::RuntimeOptions::default(),
        std::sync::Arc::new(TestExecutionBackend),
    )
    .unwrap();
    runtime
        .create_worker_scoped(
            &worker_runtime::RuntimeWorkspaceScope::new("local", "local-token"),
            create_request("fixture"),
        )
        .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = start_runtime_server(listener, runtime.clone()).await;
    let config = RemoteRuntimeConfig::new(
        "runtime-test",
        "Runtime test",
        format!("http://{address}"),
        Some(TOKEN.to_string()),
    );
    (runtime, config, task)
}

#[derive(Clone)]
struct UnusedSubscriptionModel;

#[async_trait::async_trait]
impl agen::llm_client::LlmClient for UnusedSubscriptionModel {
    fn clone_boxed(&self) -> Box<dyn agen::llm_client::LlmClient> {
        Box::new(self.clone())
    }

    async fn stream(
        &self,
        _request: agen::llm_client::Request,
    ) -> Result<agen::llm_client::client::ResponseStream, agen::llm_client::ClientError> {
        panic!("subscription lifecycle must not submit model work")
    }
}

// Only the model boundary is substituted. Stop joins the production Controller,
// Features and relay tasks, and deletion consumes its canonical Runtime receipt.
fn controller_fixture() -> (Runtime, tempfile::TempDir) {
    let root = tempfile::tempdir().unwrap();
    let factory = worker_runtime::worker_backend::ProfileRuntimeWorkerFactory::new(root.path())
        .with_runtime_store_dir(root.path().join("runtime"))
        .with_spawn_model_client_factory(|| Box::new(UnusedSubscriptionModel));
    let backend =
        worker_runtime::worker_backend::WorkerRuntimeExecutionBackend::new(factory).unwrap();
    let runtime = Runtime::with_execution_backend(
        worker_runtime::RuntimeOptions::default(),
        std::sync::Arc::new(backend),
    )
    .unwrap();
    let mut request = create_request("subscription Controller");
    request.profile_source = ProfileSourceArchiveSource::Embedded {
        archive: worker_runtime::profile_archive::ProfileSourceArchive::build(
            worker_runtime::profile_archive::ProfileSourceArchiveInput {
                id: "subscription-controller".into(),
                entrypoints: std::collections::BTreeMap::from([("builtin:companion".into(), "profiles/subscription.dcdl".into())]),
                imports: std::collections::BTreeMap::new(),
                sources: std::collections::BTreeMap::from([("profiles/subscription.dcdl".into(), r#"{
                    slug = "companion";
                    description = "Subscription lifecycle Controller";
                    scope = "workspace_read";
                    model = { scheme = "anthropic"; model_id = "unused"; auth = { kind = "none"; }; };
                    engine = { max_tokens = 100; };
                }"#.into())]),
            },
        ).unwrap(),
    };
    runtime
        .create_worker_scoped(
            &worker_runtime::RuntimeWorkspaceScope::new("local", "local-token"),
            request,
        )
        .unwrap();
    (runtime, root)
}

async fn next_event(subscription: &mut BrokerSubscription) -> BrokerSubscriptionEvent {
    tokio::time::timeout(Duration::from_secs(5), subscription.recv())
        .await
        .expect("subscription event timed out")
        .expect("subscription closed")
}

async fn next_snapshot(subscription: &mut BrokerSubscription) -> BrokerSubscriptionEvent {
    loop {
        let event = next_event(subscription).await;
        if matches!(event, BrokerSubscriptionEvent::Snapshot { .. }) {
            return event;
        }
    }
}

async fn wait_for_status(
    broker: &RuntimeSubscriptionBroker,
    runtime_id: &str,
    predicate: impl Fn(&RuntimeSubscriptionBrokerStatus) -> bool,
) -> RuntimeSubscriptionBrokerStatus {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(status) = broker.status(runtime_id) {
                if predicate(&status) {
                    return status;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("broker status timed out")
}

#[tokio::test]
async fn equal_downstream_selectors_share_one_upstream_subscription() {
    let (runtime, config, server) = fixture().await;
    let worker = runtime.list_workers().unwrap().remove(0);
    let broker = RuntimeSubscriptionBroker::new("local");
    broker.register_remote_runtime(config);
    let selector = EventSubscriptionSelector::WorkerLifecycle {
        worker_ids: SubscriptionWorkerIds::new([
            protocol::subscription::SubscriptionWorkerId::new(
                worker.worker_ref.worker_id.to_string(),
            )
            .unwrap(),
        ])
        .unwrap(),
    };
    let mut first = broker.subscribe("runtime-test", selector.clone()).unwrap();
    let mut second = broker.subscribe("runtime-test", selector.clone()).unwrap();
    assert!(matches!(
        next_snapshot(&mut first).await,
        BrokerSubscriptionEvent::Snapshot { .. }
    ));
    assert!(matches!(
        next_snapshot(&mut second).await,
        BrokerSubscriptionEvent::Snapshot { .. }
    ));
    let status = wait_for_status(&broker, "runtime-test", |status| {
        status.upstream_subscriptions == 1
    })
    .await;
    assert_eq!(status.desired_selectors, 1);

    let mut running = worker
        .worker_state
        .clone()
        .expect("connected test Worker must expose its initial state");
    running.state_sequence += 1;
    running.state = protocol::WorkerState::Busy(protocol::WorkerBusyState::Run(
        protocol::WorkerRunState::Running,
    ));
    runtime
        .observe_worker_event(
            &worker.worker_ref,
            protocol::Event::WorkerState { snapshot: running },
        )
        .unwrap();
    for subscription in [&mut first, &mut second] {
        assert!(matches!(
            next_event(subscription).await,
            BrokerSubscriptionEvent::Event {
                payload: SubscriptionEventPayload::WorkerUpserted { ref worker },
                ..
            } if worker.state == SubscriptionWorkerState::Running
                && worker.lifecycle == Some(protocol::WorkerLifecycleState::Active)
                && matches!(
                    worker.worker_state,
                    Some(protocol::WorkerStateSnapshot {
                        state: protocol::WorkerState::Busy(protocol::WorkerBusyState::Run(
                            protocol::WorkerRunState::Running
                        )),
                        ..
                    })
                )
        ));
    }
    let mut late = broker.subscribe("runtime-test", selector.clone()).unwrap();
    let BrokerSubscriptionEvent::Snapshot { snapshot, .. } = next_snapshot(&mut late).await else {
        panic!("expected cached snapshot for late subscriber");
    };
    assert!(matches!(
        snapshot,
        SubscriptionSnapshot::Workers { workers }
            if workers.iter().any(|worker| {
                worker.state == SubscriptionWorkerState::Running
                    && worker.lifecycle == Some(protocol::WorkerLifecycleState::Active)
                    && matches!(
                        worker.worker_state,
                        Some(protocol::WorkerStateSnapshot {
                            state: protocol::WorkerState::Busy(
                                protocol::WorkerBusyState::Run(protocol::WorkerRunState::Running)
                            ),
                            ..
                        })
                    )
            })
    ));
    drop(late);

    drop(first);
    tokio::task::yield_now().await;
    assert_eq!(
        broker
            .status("runtime-test")
            .unwrap()
            .upstream_subscriptions,
        1
    );
    drop(second);
    wait_for_status(&broker, "runtime-test", |status| {
        status.upstream_subscriptions == 0 && status.desired_selectors == 0
    })
    .await;
    server.abort();
}

#[tokio::test]
async fn replacing_runtime_registration_fences_the_old_generation() {
    let (_runtime, config, server) = fixture().await;
    let broker = RuntimeSubscriptionBroker::new("local");
    let first_generation = broker.register_remote_runtime(config.clone());
    let mut old = broker
        .subscribe("runtime-test", EventSubscriptionSelector::RuntimeWorkers)
        .unwrap();
    assert!(matches!(
        next_snapshot(&mut old).await,
        BrokerSubscriptionEvent::Snapshot { .. }
    ));

    let second_generation = broker.register_remote_runtime(config);
    assert!(second_generation > first_generation);
    assert!(matches!(
        next_event(&mut old).await,
        BrokerSubscriptionEvent::Closed { .. }
    ));
    wait_for_status(&broker, "runtime-test", |status| status.connected).await;
    server.abort();
}

#[tokio::test]
async fn reconnect_resubscribes_and_replaces_state_from_fresh_snapshot() {
    let (runtime, config, server) = fixture().await;
    let address = config
        .base_url
        .strip_prefix("http://")
        .unwrap()
        .parse::<std::net::SocketAddr>()
        .unwrap();
    server.abort();
    tokio::task::yield_now().await;

    let broker = RuntimeSubscriptionBroker::new("local");
    broker.register_remote_runtime(config);
    let mut subscription = broker
        .subscribe("runtime-test", EventSubscriptionSelector::RuntimeWorkers)
        .unwrap();
    assert!(matches!(
        next_event(&mut subscription).await,
        BrokerSubscriptionEvent::Disconnected { .. }
    ));

    runtime
        .create_worker_scoped(
            &worker_runtime::RuntimeWorkspaceScope::new("local", "local-token"),
            create_request("after-reconnect"),
        )
        .unwrap();
    let listener = tokio::net::TcpListener::bind(address).await.unwrap();
    let restarted = start_runtime_server(listener, runtime).await;
    let event = next_snapshot(&mut subscription).await;
    let BrokerSubscriptionEvent::Snapshot { snapshot, .. } = event else {
        panic!("expected fresh snapshot after reconnect");
    };
    let SubscriptionSnapshot::Workers { workers } = snapshot else {
        panic!("expected Worker snapshot");
    };
    assert_eq!(workers.len(), 2);
    restarted.abort();
}

#[tokio::test]
async fn embedded_runtime_uses_in_process_subscription_source() {
    let (runtime, _root) = controller_fixture();
    let worker = runtime.list_workers().unwrap().remove(0);
    let broker = RuntimeSubscriptionBroker::new("local");
    broker.register_embedded_runtime("embedded-worker-runtime", runtime.clone());
    assert_eq!(broker.runtime_ids(), vec!["embedded-worker-runtime"]);
    let mut subscription = broker
        .subscribe(
            "embedded-worker-runtime",
            EventSubscriptionSelector::RuntimeWorkers,
        )
        .unwrap();
    let BrokerSubscriptionEvent::Snapshot { snapshot, .. } = next_snapshot(&mut subscription).await
    else {
        panic!("expected embedded snapshot");
    };
    let SubscriptionSnapshot::Workers { workers } = snapshot else {
        panic!("expected Worker snapshot");
    };
    assert_eq!(
        workers[0].runtime_id.as_deref(),
        Some("embedded-worker-runtime")
    );
    let mut running = worker
        .worker_state
        .clone()
        .expect("connected test Worker must expose its initial state");
    running.state_sequence += 1;
    running.state = protocol::WorkerState::Busy(protocol::WorkerBusyState::Run(
        protocol::WorkerRunState::Running,
    ));
    runtime
        .observe_worker_event(
            &worker.worker_ref,
            protocol::Event::WorkerState { snapshot: running },
        )
        .unwrap();
    assert!(matches!(next_event(&mut subscription).await,
    BrokerSubscriptionEvent::Event { payload: SubscriptionEventPayload::WorkerUpserted { worker }, .. }
    if worker.runtime_id.as_deref() == Some("embedded-worker-runtime")
        && worker.state == SubscriptionWorkerState::Running
        && worker.lifecycle == Some(protocol::WorkerLifecycleState::Active)
        && matches!(
            worker.worker_state,
            Some(protocol::WorkerStateSnapshot {
                state: protocol::WorkerState::Busy(protocol::WorkerBusyState::Run(
                    protocol::WorkerRunState::Running
                )),
                ..
            })
        )));
    let mut late = broker
        .subscribe(
            "embedded-worker-runtime",
            EventSubscriptionSelector::RuntimeWorkers,
        )
        .unwrap();
    let BrokerSubscriptionEvent::Snapshot { snapshot, .. } = next_snapshot(&mut late).await else {
        panic!("expected cached embedded snapshot for late subscriber");
    };
    assert!(matches!(
        snapshot,
        SubscriptionSnapshot::Workers { workers }
            if workers.iter().any(|worker| {
                worker.state == SubscriptionWorkerState::Running
                    && worker.lifecycle == Some(protocol::WorkerLifecycleState::Active)
                    && matches!(
                        worker.worker_state,
                        Some(protocol::WorkerStateSnapshot {
                            state: protocol::WorkerState::Busy(
                                protocol::WorkerBusyState::Run(protocol::WorkerRunState::Running)
                            ),
                            ..
                        })
                    )
            })
    ));

    runtime
        .stop_worker(&worker.worker_ref, Some("done".to_string()))
        .unwrap();
    let termination = runtime
        .execution_termination(&worker.worker_ref)
        .unwrap()
        .expect("actual Controller shutdown receipt");
    assert_eq!(
        termination.scope,
        worker_runtime::execution::WorkerExecutionTerminationScope::Controller
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if matches!(next_event(&mut subscription).await,
                BrokerSubscriptionEvent::Event { payload: SubscriptionEventPayload::WorkerUpserted { worker: ref stopped }, .. }
                if stopped.worker_id.as_str() == worker.worker_ref.worker_id.to_string()
                    && stopped.state == SubscriptionWorkerState::Stopped)
            { break; }
        }
    }).await.expect("Stopped upsert after actual teardown");
    runtime.delete_worker(&worker.worker_ref).unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if matches!(next_event(&mut subscription).await,
                BrokerSubscriptionEvent::Event { payload: SubscriptionEventPayload::WorkerRemoved { ref worker_id, .. }, .. }
                if worker_id.as_str() == worker.worker_ref.worker_id.to_string())
            { break; }
        }
    }).await.expect("Removed event for the stopped Worker");
    let mut after_remove = broker
        .subscribe(
            "embedded-worker-runtime",
            EventSubscriptionSelector::RuntimeWorkers,
        )
        .unwrap();
    let BrokerSubscriptionEvent::Snapshot { snapshot, .. } = next_snapshot(&mut after_remove).await
    else {
        panic!("expected cached embedded snapshot after remove");
    };
    assert!(matches!(
        snapshot,
        SubscriptionSnapshot::Workers { workers }
            if workers.iter().all(|candidate| candidate.worker_id.as_str() != worker.worker_ref.worker_id.to_string())
    ));
}

#[tokio::test]
async fn accepted_only_stop_does_not_publish_termination_or_allow_removal() {
    let (runtime, _config, server) = fixture().await;
    let worker = runtime.list_workers().unwrap().remove(0);
    assert!(
        runtime
            .stop_worker(&worker.worker_ref, Some("unconfirmed".into()))
            .is_err()
    );
    assert!(
        runtime
            .execution_termination(&worker.worker_ref)
            .unwrap()
            .is_none()
    );
    assert_ne!(
        runtime.worker_detail(&worker.worker_ref).unwrap().status,
        worker_runtime::catalog::WorkerStatus::Stopped
    );
    assert!(runtime.delete_worker(&worker.worker_ref).is_err());
    assert!(runtime.worker_detail(&worker.worker_ref).is_ok());
    server.abort();
}

#[tokio::test]
async fn embedded_downstream_overflow_recovers_through_a_fresh_snapshot() {
    let (runtime, _config, server) = fixture().await;
    let worker = runtime.list_workers().unwrap().remove(0);
    let broker = RuntimeSubscriptionBroker::new("local");
    broker.register_embedded_runtime("embedded-worker-runtime", runtime.clone());
    let mut subscription = broker
        .subscribe(
            "embedded-worker-runtime",
            EventSubscriptionSelector::RuntimeWorkers,
        )
        .unwrap();
    assert!(matches!(
        next_snapshot(&mut subscription).await,
        BrokerSubscriptionEvent::Snapshot { .. }
    ));

    let final_command_id = (DOWNSTREAM_QUEUE_CAPACITY as u64) * 3;
    for command_id in 1..=final_command_id {
        let mut snapshot = worker.worker_state.clone().unwrap();
        snapshot.state_sequence = command_id;
        snapshot.last_command_id = command_id;
        runtime
            .observe_worker_event(
                &worker.worker_ref,
                protocol::Event::WorkerState { snapshot },
            )
            .unwrap();
    }

    let mut saw_recovery_snapshot = false;
    let mut converged = false;
    tokio::time::timeout(Duration::from_secs(5), async {
        while !converged {
            match subscription
                .recv()
                .await
                .expect("broker subscription closed")
            {
                BrokerSubscriptionEvent::Snapshot {
                    snapshot: SubscriptionSnapshot::Workers { workers },
                    ..
                } => {
                    saw_recovery_snapshot = true;
                    converged = workers.iter().any(|candidate| {
                        candidate.worker_id.as_str() == worker.worker_id.to_string()
                            && candidate
                                .worker_state
                                .as_ref()
                                .is_some_and(|state| state.last_command_id == final_command_id)
                    });
                }
                BrokerSubscriptionEvent::Event {
                    payload: SubscriptionEventPayload::WorkerUpserted { worker: candidate },
                } if saw_recovery_snapshot => {
                    converged = candidate.worker_id.as_str() == worker.worker_id.to_string()
                        && candidate
                            .worker_state
                            .as_ref()
                            .is_some_and(|state| state.last_command_id == final_command_id);
                }
                _ => {}
            }
        }
    })
    .await
    .expect("overflow recovery did not converge");
    assert!(saw_recovery_snapshot);
    server.abort();
}

#[tokio::test]
async fn strict_runtime_subscription_rejects_private_endpoint_before_websocket_connect() {
    let config = RemoteRuntimeConfig::new(
        "runtime-private",
        "Private Runtime",
        "https://169.254.169.254",
        None,
    )
    .with_strict_public_egress(true);
    let error = match connect_runtime(&config, "workspace-a").await {
        Err(error) => error,
        Ok(_) => panic!("private endpoint unexpectedly produced a WebSocket"),
    };
    assert!(error.contains("endpoint host is not public"), "{error}");
}

#[tokio::test]
async fn embedded_shutdown_join_releases_runtime_store_owner_but_live_owner_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("runtime");
    let options = worker_runtime::FsRuntimeStoreOptions::new(&root);
    let runtime = Runtime::with_fs_store(options.clone()).unwrap();
    let broker = RuntimeSubscriptionBroker::new("workspace-a");
    broker.register_embedded_runtime("embedded-test", runtime.clone());
    drop(runtime);
    // The broker task owns its Runtime even before its first poll on this
    // current-thread executor. This is a real lock conflict, not a status check.
    assert!(matches!(
        Runtime::with_fs_store(options.clone()).unwrap_err(),
        worker_runtime::error::RuntimeError::RuntimeStoreAlreadyOpen { path } if path == root
    ));
    tokio::time::timeout(
        Duration::from_secs(20),
        broker.unregister_embedded_runtime_and_join_for_test("embedded-test"),
    )
    .await
    .expect("embedded broker shutdown did not join");
    let _reopened = Runtime::with_fs_store(options).unwrap();
}

fn conversation_snapshot(
    worker_id: protocol::subscription::SubscriptionWorkerId,
    session: &str,
) -> SubscriptionSnapshot {
    SubscriptionSnapshot::WorkerProtocol {
        worker_id,
        events: vec![protocol::Event::InternalWorkerSnapshot {
            snapshot: protocol::InternalWorkerSnapshot {
                worker: protocol::InternalWorkerRef {
                    session_id: session.into(),
                    parent_session_id: Some("root".into()),
                    name: session.into(),
                    kind: protocol::InternalWorkerKind::SubWorker,
                },
                session: Some(protocol::SessionSnapshot {
                    entries: vec![],
                    pending_submissions: Default::default(),
                }),
                greeting: None,
                state: None,
                status: protocol::WorkerStatus::Stopped,
                error: None,
                in_flight: Default::default(),
                internal_workers: vec![],
                sub_worker_restore_diagnostics: vec![],
            },
        }],
    }
}

#[test]
fn conversation_replay_retains_live_prefix_and_expires_before_serving_stale_snapshot() {
    let worker_id = protocol::subscription::SubscriptionWorkerId::new("fixture-worker").unwrap();
    let mut cache = Some(conversation_snapshot(worker_id.clone(), "child"));
    let mut bytes = 0;
    for n in 0..256 {
        let payload = SubscriptionEventPayload::WorkerProtocol {
            worker_id: worker_id.clone(),
            event: protocol::Event::TextDelta {
                text: n.to_string(),
            },
        };
        apply_event_to_cached_snapshot(&mut cache, &mut bytes, &payload);
    }
    assert!(
        matches!(&cache, Some(SubscriptionSnapshot::WorkerProtocol { events, .. }) if events.len() == 257 && matches!(&events[256], protocol::Event::TextDelta { text } if text == "255"))
    );
    apply_event_to_cached_snapshot(
        &mut cache,
        &mut bytes,
        &SubscriptionEventPayload::WorkerProtocol {
            worker_id: worker_id.clone(),
            event: protocol::Event::TextDelta {
                text: "beyond-window".into(),
            },
        },
    );
    assert!(
        cache.is_none(),
        "late joins must request a fresh paired snapshot after replay expiry"
    );
    let mut cache = Some(conversation_snapshot(worker_id.clone(), "child"));
    let mut bytes = 0;
    apply_event_to_cached_snapshot(
        &mut cache,
        &mut bytes,
        &SubscriptionEventPayload::WorkerProtocol {
            worker_id,
            event: protocol::Event::TextDelta {
                text: "x".repeat(4 * 1024 * 1024),
            },
        },
    );
    assert!(
        cache.is_none(),
        "one oversized delta must not expand the replay budget"
    );
}

#[tokio::test]
async fn retired_protocol_subscription_events_do_not_disconnect_or_mix_into_remaining_selector() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let mut tasks = tokio::task::JoinSet::new();
        tasks.spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let mut upstreams = Vec::new();
            for index in 0..2 {
                let Message::Text(text) = socket.next().await.unwrap().unwrap() else { panic!("subscribe frame") };
                let frame: SubscriptionFrame = serde_json::from_str(&text).unwrap();
                let SubscriptionFramePayload::Request(SubscriptionRequest::SubscribeEvents { request_id, selector }) = frame.payload else { panic!("subscribe request") };
                let EventSubscriptionSelector::WorkerProtocol { worker_id, internal_session_id: Some(session), .. } = &selector else { panic!("child selector") };
                let subscription_id = SubscriptionId::new(format!("fixture-{index}")).unwrap();
                let snapshot = conversation_snapshot(worker_id.clone(), session);
                let frame = SubscriptionFrame::new(SubscriptionFramePayload::Response(SubscriptionResponse::Subscribed { request_id, subscription_id: subscription_id.clone(), selector: selector.clone(), snapshot }));
                socket.send(Message::Text(serde_json::to_string(&frame).unwrap().into())).await.unwrap();
                upstreams.push((subscription_id, worker_id.clone()));
            }
            let Message::Text(text) = socket.next().await.unwrap().unwrap() else { panic!("unsubscribe frame") };
            let frame: SubscriptionFrame = serde_json::from_str(&text).unwrap();
            let SubscriptionFramePayload::Request(SubscriptionRequest::UnsubscribeEvents { request_id, subscription_id }) = frame.payload else { panic!("unsubscribe request") };
            assert_eq!(subscription_id, upstreams[0].0);
            let ack = SubscriptionFrame::new(SubscriptionFramePayload::Response(SubscriptionResponse::Unsubscribed { request_id, subscription_id }));
            socket.send(Message::Text(serde_json::to_string(&ack).unwrap().into())).await.unwrap();
            for ((subscription_id, worker_id), text) in upstreams.into_iter().zip(["retired-child", "remaining-child"]) {
                let frame = SubscriptionFrame::new(SubscriptionFramePayload::Event(SubscriptionEvent::Event { subscription_id, payload: SubscriptionEventPayload::WorkerProtocol { worker_id, event: protocol::Event::TextDelta { text: text.into() } } }));
                socket.send(Message::Text(serde_json::to_string(&frame).unwrap().into())).await.unwrap();
            }
            let _ = socket.next().await;
        });
        let broker = RuntimeSubscriptionBroker::new("fixture");
        broker.register_remote_runtime(RemoteRuntimeConfig::new("fixture", "fixture", base, None));
        let selector = |child: &str| EventSubscriptionSelector::WorkerProtocol { worker_id: protocol::subscription::SubscriptionWorkerId::new("fixture-worker").unwrap(), runtime_id: None, internal_session_id: Some(child.into()) };
        let mut first = broker.subscribe("fixture", selector("first")).unwrap();
        next_snapshot(&mut first).await;
        let mut second = broker.subscribe("fixture", selector("second")).unwrap();
        next_snapshot(&mut second).await;
        drop(first);
        assert!(matches!(next_event(&mut second).await, BrokerSubscriptionEvent::Event { payload: SubscriptionEventPayload::WorkerProtocol { event: protocol::Event::TextDelta { text }, .. } } if text == "remaining-child"));
        assert!(broker.status("fixture").unwrap().connected);
        broker.unregister_runtime("fixture");
        tasks.join_next().await.unwrap().unwrap();
    }).await.expect("retired subscription fixture timed out");
}

#[test]
fn method_reply_for_detached_requester_never_reaches_another_or_rejoined_client() {
    let selector = EventSubscriptionSelector::WorkerProtocol {
        worker_id: protocol::subscription::SubscriptionWorkerId::new("fixture-worker").unwrap(),
        runtime_id: None,
        internal_session_id: None,
    };
    let mut state = State::new("fixture".into(), 1);
    let upstream = SubscriptionId::new("shared-upstream").unwrap();
    let lease = SubscriptionRequestId::new("lease").unwrap();
    let request = SubscriptionRequestId::new("opaque-request").unwrap();
    let (first, mut first_rx) = downstream_channel(false);
    let (second, mut second_rx) = downstream_channel(false);
    let mut entry = SelectorState::new();
    entry.upstream_id = Some(upstream.clone());
    entry.lease = Some(lease.clone());
    entry.downstreams.insert(1, first);
    entry.downstreams.insert(2, second);
    state.selectors.insert(selector.clone(), entry);
    state.downstream_index.insert(1, selector.clone());
    state.downstream_index.insert(2, selector);
    state
        .pending_methods
        .insert(request.clone(), (1, upstream.clone(), lease));
    remove_downstream(&mut state, 1);
    route_method_result(
        &mut state,
        request,
        upstream,
        vec![protocol::Event::Error {
            message: "late direct reply".into(),
            code: protocol::ErrorCode::InvalidRequest,
        }],
    );
    assert!(first_rx.try_recv().is_err());
    assert!(second_rx.try_recv().is_err());
    assert!(state.pending_methods.is_empty());
}
