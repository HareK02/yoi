//! Real Runtime/HTTP reply, broker, SQLite projection and Workspace WebSocket.
//! Only execution is deterministic; an async gate holds an already serialized Idle
//! creation reply until Running has committed and reached the list consumer.
use super::*;
#[path = "worker_sidebar_connected_tests.rs"]
mod sidebar_web_connected;
use protocol::subscription::{
    SubscriptionEvent, SubscriptionEventPayload, SubscriptionFrame, SubscriptionFramePayload,
    SubscriptionWorkerAvailability, SubscriptionWorkerState,
};

#[derive(Default)]
pub(super) struct CreateReplyGate {
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

impl CreateReplyGate {
    pub(super) async fn hold(&self) {
        self.entered.notify_one();
        self.release.notified().await;
    }
}

struct ReleaseCreateReply(Arc<CreateReplyGate>);
impl Drop for ReleaseCreateReply {
    fn drop(&mut self) {
        self.0.release.notify_one();
    }
}

// Reuse the fixture owner credential. Seeding another User for the same owner
// account violates the durable one-User-per-account constraint.
fn owner_protocol_router(f: &LaunchFixture) -> Router {
    let token = f.owner_token.clone();
    build_router(f.api.clone()).layer(axum::middleware::from_fn(
        move |mut request: axum::extract::Request, next: Next| {
            let value = format!("Bearer {token}");
            async move {
                request
                    .headers_mut()
                    .insert(axum::http::header::AUTHORIZATION, value.parse().unwrap());
                next.run(request).await
            }
        },
    ))
}

async fn connect_projection(f: &LaunchFixture) {
    let binding = f
        .api
        .store
        .get_workspace_runtime_binding(TEST_WORKSPACE_ID, &f.runtime_id)
        .await
        .unwrap()
        .unwrap();
    let mut config = remote_runtime_config_from_binding(&binding).unwrap();
    config.strict_public_egress = false;
    config.workspace_authorization = Some(crate::hosts::WorkspaceRuntimeAuthorization::new(
        f.api.store.clone(),
        f.api.signing_identities.clone(),
        f.api.config.backend_base_url.clone().unwrap(),
        binding,
    ));
    f.api
        .runtime_subscription_broker
        .register_remote_runtime(config);
    f.api
        .worker_projection
        .attach_runtime(&f.api.runtime_subscription_broker, &f.runtime_id)
        .await
        .unwrap();
}

async fn next_worker(
    socket: &mut TestWebSocket,
    subject: &RuntimeWorkerRef,
) -> protocol::subscription::SubscriptionWorker {
    loop {
        let Message::Text(text) = socket.next().await.unwrap().unwrap() else {
            continue;
        };
        let frame: SubscriptionFrame = serde_json::from_str(&text).unwrap();
        if let SubscriptionFramePayload::Event(SubscriptionEvent::Event {
            payload: SubscriptionEventPayload::WorkerUpserted { ref worker },
            ..
        }) = frame.payload
        {
            if worker.worker_id.to_string() == subject.worker_id
                && worker.runtime_id.as_deref() == Some(subject.runtime_id.as_str())
            {
                println!(
                    "T942_WORKER_FRAME {}",
                    serde_json::to_string(&frame).unwrap()
                );
                return worker.clone();
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn creation_reply_cannot_rewind_runtime_db_publish_and_consumer() {
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        let f = LaunchFixture::new(true).await;
        connect_projection(&f).await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let router = owner_protocol_router(&f);
        let server = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap()
        }));
        let (mut socket, _) = tokio_tungstenite::connect_async(format!(
            "ws://{address}/api/w/{TEST_WORKSPACE_ID}/protocol/ws"
        ))
        .await
        .unwrap();
        assert!(
            subscribe_workspace_worker_snapshot(&mut socket, "creation-order")
                .await
                .is_empty()
        );
        let gate = Arc::new(CreateReplyGate::default());
        let _release_on_failure = ReleaseCreateReply(gate.clone());
        *f.backend.create_reply_gate.lock().unwrap() = Some(gate.clone());
        let mut create = f.payload("", "creation-order", "builtin:companion", false);
        create["initial_submit"] = json!([]);
        let verify = async {
            gate.entered.notified().await;
            let id = f.backend.creates.lock().unwrap()[0].worker_id.to_string();
            let subject = RuntimeWorkerRef::new(&f.runtime_id, &id);
            let mut running: protocol::WorkerStateSnapshot = protocol::WorkerStatus::Running.into();
            running.state_sequence = 2;
            f.backend.execution.publish_worker_state(&subject, running);
            loop {
                if next_worker(&mut socket, &subject).await.state
                    == SubscriptionWorkerState::Running
                {
                    break;
                }
            }
            let saved = f
                .api
                .store
                .worker_registry_projection_snapshot(TEST_WORKSPACE_ID, 100)
                .unwrap();
            assert_eq!(
                saved
                    .iter()
                    .find(|r| r.registry.worker == subject)
                    .unwrap()
                    .observation
                    .as_ref()
                    .unwrap()
                    .worker
                    .state,
                SubscriptionWorkerState::Running
            );
            gate.release.notify_one();
            (id, subject)
        };
        let ((status, reply), (id, subject)) =
            tokio::join!(f.post(TEST_WORKSPACE_ID, create), verify);
        assert_eq!(status, StatusCode::OK, "{reply}");
        assert_eq!(reply["worker_id"], id);
        // A catalog mutation is an ordered completion sentinel, not a timing guess.
        let mut registry = f
            .api
            .store
            .get_worker_registry(TEST_WORKSPACE_ID, &subject)
            .unwrap()
            .unwrap();
        registry.display_name = "creation-finalized".into();
        f.api
            .worker_projection
            .publish_ordered(|| {
                f.api
                    .store
                    .upsert_worker_registry(&registry)
                    .map(|commit| ((), commit))
            })
            .unwrap();
        loop {
            let worker = next_worker(&mut socket, &subject).await;
            assert_eq!(
                worker.state,
                SubscriptionWorkerState::Running,
                "late creation reply rolled back the consumer"
            );
            if worker.display_name.as_deref() == Some("creation-finalized") {
                break;
            }
        }
        let saved = f
            .api
            .store
            .worker_registry_projection_snapshot(TEST_WORKSPACE_ID, 100)
            .unwrap();
        assert_eq!(
            saved
                .iter()
                .find(|r| r.registry.worker == subject)
                .unwrap()
                .observation
                .as_ref()
                .unwrap()
                .worker
                .state,
            SubscriptionWorkerState::Running
        );
        // Duplicate delivery is harmless. A legitimate later Idle still applies.
        for (sequence, state, expected) in [
            (
                2,
                protocol::WorkerStatus::Running,
                SubscriptionWorkerState::Running,
            ),
            (
                3,
                protocol::WorkerStatus::Idle,
                SubscriptionWorkerState::Idle,
            ),
        ] {
            f.backend.execution.publish_worker_state(
                &subject,
                protocol::WorkerStateSnapshot {
                    state_sequence: sequence,
                    ..state.into()
                },
            );
            if expected == SubscriptionWorkerState::Idle {
                loop {
                    if next_worker(&mut socket, &subject).await.state == expected {
                        break;
                    }
                }
            }
        }
        // A new socket/browser lifetime takes the committed snapshot, not the POST reply.
        socket.close(None).await.unwrap();
        let (mut socket, _) = tokio_tungstenite::connect_async(format!(
            "ws://{address}/api/w/{TEST_WORKSPACE_ID}/protocol/ws"
        ))
        .await
        .unwrap();
        let snapshot = subscribe_workspace_worker_snapshot(&mut socket, "reconnect").await;
        assert_eq!(
            snapshot
                .iter()
                .find(|w| w.worker_id.to_string() == id)
                .unwrap()
                .state,
            SubscriptionWorkerState::Idle
        );
        socket.close(None).await.unwrap();
        server.abort();
        let _ = server.await;
        f.api.worker_projection.shutdown_async().await;
    })
    .await
    .expect("creation ordering test timed out");
}

#[tokio::test]
async fn creation_identity_stays_unconfirmed_until_runtime_observation() {
    let f = LaunchFixture::new(true).await;
    // No Runtime subscription is attached. Even a successful Idle creation reply
    // proves identity/acceptance only, not an independent current observation.
    let mut create = f.payload("", "unconfirmed", "builtin:companion", false);
    create["initial_submit"] = json!([]);
    let (status, reply) = f.post(TEST_WORKSPACE_ID, create).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let subject = RuntimeWorkerRef::new(&f.runtime_id, reply["worker_id"].as_str().unwrap());
    let records = f
        .api
        .store
        .worker_registry_projection_snapshot(TEST_WORKSPACE_ID, 100)
        .unwrap();
    let saved = records
        .iter()
        .find(|r| r.registry.worker == subject)
        .unwrap();
    assert!(
        saved.observation.is_none(),
        "creation reply must not fabricate Idle"
    );
    let listed = workers_response(f.api.clone()).unwrap();
    let projected = listed
        .items
        .iter()
        .find(|w| w.worker_id == subject.worker_id)
        .unwrap();
    assert_eq!(
        projected.availability,
        SubscriptionWorkerAvailability::Unavailable
    );
    connect_projection(&f).await;
    let records = f
        .api
        .store
        .worker_registry_projection_snapshot(TEST_WORKSPACE_ID, 100)
        .unwrap();
    assert_eq!(
        records
            .iter()
            .find(|r| r.registry.worker == subject)
            .unwrap()
            .observation
            .as_ref()
            .unwrap()
            .worker
            .state,
        SubscriptionWorkerState::Idle
    );
    f.api.worker_projection.shutdown_async().await;
}
