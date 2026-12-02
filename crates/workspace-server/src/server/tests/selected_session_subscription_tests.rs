//! Workspace WS -> operation authority -> remote connector -> multiplexer coverage.
//! Only the Runtime WS peer is substituted; child visibility/retention remains
//! Runtime-owned. These tests check forwarding, isolation and read-only admission.
use super::*;
use protocol::subscription::{
    EventSubscriptionSelector, SubscriptionEvent, SubscriptionEventPayload, SubscriptionFrame,
    SubscriptionFramePayload, SubscriptionId, SubscriptionRequest, SubscriptionRequestId,
    SubscriptionResponse, SubscriptionSnapshot, SubscriptionTerminationCode, SubscriptionWorkerId,
    SubscriptionWorkerProtocolMethod,
};
use tokio::sync::{mpsc, oneshot};

struct Tasks(Vec<tokio::task::JoinHandle<()>>);
impl Drop for Tasks {
    fn drop(&mut self) {
        for task in &self.0 {
            task.abort();
        }
    }
}

struct Peer {
    selected: Option<String>,
    events: mpsc::Sender<protocol::Event>,
    closed: oneshot::Receiver<()>,
}

fn retained_child(id: &str) -> protocol::InternalWorkerSnapshot {
    protocol::InternalWorkerSnapshot {
        worker: protocol::InternalWorkerRef {
            session_id: id.into(),
            parent_session_id: Some("saved-root".into()),
            name: "same-child-name".into(),
            kind: protocol::InternalWorkerKind::SubWorker,
        },
        session: Some(protocol::SessionSnapshot {
            pending_submissions: Default::default(),
            entries: vec![],
        }),
        greeting: None,
        state: None,
        status: protocol::WorkerStatus::Stopped,
        error: None,
        in_flight: Default::default(),
        internal_workers: vec![],
        sub_worker_restore_diagnostics: vec![],
    }
}

fn snapshot(selected: Option<&str>) -> protocol::Event {
    if let Some(selected) = selected {
        return protocol::Event::InternalWorkerSnapshot {
            snapshot: retained_child(selected),
        };
    }
    protocol::Event::Snapshot {
        session: protocol::SessionSnapshot {
            pending_submissions: Default::default(),
            entries: vec![],
        },
        greeting: protocol::Greeting {
            worker_name: selected.unwrap_or("root").into(),
            cwd: "/fixture".into(),
            provider: "test".into(),
            model: "test".into(),
            reasoning: None,
            scope_summary: String::new(),
            tools: vec![],
            context_window: 0,
            context_tokens: 0,
            context_usage: None,
        },
        state: protocol::WorkerStateSnapshot::initial(),
        in_flight: Default::default(),
        internal_workers: vec![
            worker::ipc::protocol_session::internal_worker_discovery_snapshot(retained_child(
                "saved-sibling",
            )),
        ],
        sub_worker_restore_diagnostics: vec![],
    }
}

async fn runtime_peer(stream: tokio::net::TcpStream, attached: mpsc::Sender<Peer>) {
    let mut selected = None;
    let mut socket = tokio_tungstenite::accept_hdr_async(
        stream,
        |request: &tokio_tungstenite::tungstenite::handshake::server::Request, response| {
            assert_eq!(
                request.headers()["authorization"],
                "Bearer fixture-runtime-token"
            );
            assert!(
                request
                    .headers()
                    .contains_key(protocol::AUTHENTICATED_ACCOUNT_ID_HEADER)
            );
            let url = url::Url::parse(&format!("ws://fixture{}", request.uri())).unwrap();
            assert_eq!(
                url.query_pairs()
                    .find(|(key, _)| key == "existing")
                    .unwrap()
                    .1,
                "kept"
            );
            selected = url
                .query_pairs()
                .find(|(key, _)| key == "internal_session_id")
                .map(|(_, value)| value.into_owned());
            Ok(response)
        },
    )
    .await
    .unwrap();
    let (events, mut incoming) = mpsc::channel(16);
    let (closed, disconnected) = oneshot::channel();
    attached
        .send(Peer {
            selected: selected.clone(),
            events,
            closed: disconnected,
        })
        .await
        .unwrap();
    if selected.as_deref() == Some("unavailable") {
        socket.close(None).await.unwrap();
        let _ = closed.send(());
        return;
    }
    let mut initial = snapshot(selected.as_deref());
    if let protocol::Event::InternalWorkerSnapshot { snapshot } = &mut initial {
        if selected.as_deref() == Some("wrong-session") {
            snapshot.worker.session_id = "different-child".into();
        }
        if selected.as_deref() == Some("metadata-only") {
            snapshot.session = None;
        }
    }
    socket
        .send(Message::Text(
            protocol::stream::encode_event(&initial).unwrap().into(),
        ))
        .await
        .unwrap();
    if selected.is_some() && !matches!(selected.as_deref(), Some("wrong-session" | "metadata-only"))
    {
        // Queue a delta before the Workspace can finish admitting the snapshot.
        socket
            .send(Message::Text(
                protocol::stream::encode_event(&protocol::Event::TextDelta {
                    text: "snapshot-boundary".into(),
                })
                .unwrap()
                .into(),
            ))
            .await
            .unwrap();
    }
    loop {
        tokio::select! {
            event = incoming.recv() => {
                let Some(event) = event else { break };
                if socket.send(Message::Text(protocol::stream::encode_event(&event).unwrap().into())).await.is_err() {
                    break;
                }
            }
            inbound = socket.next() => match inbound {
                Some(Ok(Message::Ping(value))) => { let _ = socket.send(Message::Pong(value)).await; }
                Some(Ok(Message::Text(_))) => panic!("read-only subscription forwarded a method to Runtime"),
                Some(Ok(Message::Pong(_))) => {},
                _ => break,
            }
        }
    }
    let _ = closed.send(());
}

async fn send(socket: &mut TestWebSocket, payload: SubscriptionFramePayload) {
    socket
        .send(Message::Text(
            serde_json::to_string(&SubscriptionFrame::new(payload))
                .unwrap()
                .into(),
        ))
        .await
        .unwrap();
}

async fn next(socket: &mut TestWebSocket) -> SubscriptionFramePayload {
    let Message::Text(text) = socket.next().await.unwrap().unwrap() else {
        panic!("expected subscription frame");
    };
    let frame: SubscriptionFrame = serde_json::from_str(text.as_str()).unwrap();
    frame.validate().unwrap();
    frame.payload
}

async fn subscribe(socket: &mut TestWebSocket, selected: Option<&str>) -> SubscriptionId {
    let selector = EventSubscriptionSelector::WorkerProtocol {
        worker_id: SubscriptionWorkerId::new("root-worker").unwrap(),
        runtime_id: Some("runtime-a".into()),
        internal_session_id: selected.map(str::to_owned),
    };
    send(
        socket,
        SubscriptionFramePayload::Request(SubscriptionRequest::SubscribeEvents {
            request_id: SubscriptionRequestId::new("subscribe").unwrap(),
            selector: selector.clone(),
        }),
    )
    .await;
    let SubscriptionFramePayload::Response(SubscriptionResponse::Subscribed {
        subscription_id,
        selector: actual,
        snapshot: SubscriptionSnapshot::WorkerProtocol { worker_id, events },
        ..
    }) = next(socket).await
    else {
        panic!("expected subscribed snapshot")
    };
    assert_eq!(actual, selector);
    assert_eq!(worker_id.as_str(), "root-worker");
    match (selected, events.as_slice()) {
        (
            None,
            [
                protocol::Event::Snapshot {
                    internal_workers, ..
                },
            ],
        ) => {
            assert!(internal_workers.iter().all(|child| child.session.is_none()));
        }
        (Some(id), [protocol::Event::InternalWorkerSnapshot { snapshot }]) => {
            assert_eq!(snapshot.worker.session_id, id);
            assert!(snapshot.session.is_some());
            assert!(snapshot.greeting.is_none());
            assert!(snapshot.state.is_none());
            assert_eq!(snapshot.status, protocol::WorkerStatus::Stopped);
            expect_live(socket, &subscription_id, "snapshot-boundary").await;
        }
        other => panic!("wrong selected snapshot: {other:?}"),
    }
    subscription_id
}

async fn emit(peer: &Peer, text: &str) {
    peer.events
        .send(protocol::Event::TextDelta { text: text.into() })
        .await
        .unwrap();
}

async fn expect_live(socket: &mut TestWebSocket, id: &SubscriptionId, text: &str) {
    assert!(matches!(next(socket).await,
        SubscriptionFramePayload::Event(SubscriptionEvent::Event {
            subscription_id,
            payload: SubscriptionEventPayload::WorkerProtocol {
                worker_id, event: protocol::Event::TextDelta { text: actual },
            },
        }) if &subscription_id == id && worker_id.as_str() == "root-worker" && actual == text));
}

#[tokio::test]
async fn selected_sessions_preserve_identity_unsubscribe_independently_and_isolate_failures() {
    tokio::time::timeout(std::time::Duration::from_secs(15), async {
        let mut tasks = Tasks(vec![]);
        let runtime = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("ws://{}/protocol/ws?existing=kept", runtime.local_addr().unwrap());
        let (attached, mut peers) = mpsc::channel(16);
        tasks.0.push(tokio::spawn(async move {
            let mut connections = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    accepted = runtime.accept() => {
                        let (stream, _) = accepted.unwrap();
                        connections.spawn(runtime_peer(stream, attached.clone()));
                    }
                    result = connections.join_next(), if !connections.is_empty() => { result.unwrap().unwrap(); }
                }
            }
        }));
        let dir = tempfile::tempdir().unwrap();
        let mut config = test_server_config(dir.path());
        config.runtime_event_sources.push(RuntimeObservationSourceConfig {
            worker: RuntimeWorkerRef::new("runtime-a", "root-worker"),
            endpoint,
            bearer_token: Some("fixture-runtime-token".into()),
        });
        let store = test_control_store(&config);
        let api = WorkspaceApi::new_with_execution_backend(config, Arc::new(store), Arc::new(DeterministicExecutionBackend::default())).await.unwrap();
        seed_worker_source_member(&api, "runtime-a", "root-worker");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("ws://{}/api/w/{TEST_WORKSPACE_ID}/protocol/ws", listener.local_addr().unwrap());
        let app = authenticated_protocol_fixture_router(api);
        tasks.0.push(tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); }));
        let (mut socket, _) = connect_async(&endpoint).await.unwrap();
        let root_id = subscribe(&mut socket, None).await;
        let root = peers.recv().await.unwrap();
        assert_eq!(root.selected, None);
        // Delimiters must be percent-encoded, never reinterpreted as another query parameter.
        let child_id = subscribe(&mut socket, Some("saved/child?one&two=three")).await;
        let child = peers.recv().await.unwrap();
        assert_eq!(child.selected.as_deref(), Some("saved/child?one&two=three"));
        let sibling_id = subscribe(&mut socket, Some("saved-sibling")).await;
        let sibling = peers.recv().await.unwrap();
        assert_ne!(child_id, sibling_id);
        for (peer, id, text) in [(&root, &root_id, "parent"), (&child, &child_id, "child"), (&sibling, &sibling_id, "sibling")] {
            emit(peer, text).await;
            expect_live(&mut socket, id, text).await;
        }
        for unavailable in ["unavailable", "wrong-session", "metadata-only"] {
        send(&mut socket, SubscriptionFramePayload::Request(SubscriptionRequest::SubscribeEvents {
            request_id: SubscriptionRequestId::new("unavailable-child").unwrap(),
            selector: EventSubscriptionSelector::WorkerProtocol {
                worker_id: SubscriptionWorkerId::new("root-worker").unwrap(), runtime_id: Some("runtime-a".into()),
                internal_session_id: Some(unavailable.into()),
            },
        })).await;
        assert!(matches!(next(&mut socket).await, SubscriptionFramePayload::Response(SubscriptionResponse::SubscriptionRejected { .. })));
        peers.recv().await.unwrap().closed.await.unwrap();
        emit(&root, "after-child-failure").await;
        expect_live(&mut socket, &root_id, "after-child-failure").await;

        }

        // Another Console selecting the same saved child owns a separate transport/identity.
        let (mut other, _) = connect_async(&endpoint).await.unwrap();
        let other_id = subscribe(&mut other, Some("saved/child?one&two=three")).await;
        let other_peer = peers.recv().await.unwrap();
        send(&mut socket, SubscriptionFramePayload::Request(SubscriptionRequest::UnsubscribeEvents {
            request_id: SubscriptionRequestId::new("unsubscribe-child").unwrap(), subscription_id: child_id.clone(),
        })).await;
        assert!(matches!(next(&mut socket).await, SubscriptionFramePayload::Response(SubscriptionResponse::Unsubscribed { subscription_id, .. }) if subscription_id == child_id));
        child.closed.await.unwrap();
        emit(&other_peer, "other-console").await;
        expect_live(&mut other, &other_id, "other-console").await;
        emit(&sibling, "sibling-still-live").await;
        expect_live(&mut socket, &sibling_id, "sibling-still-live").await;

        send(&mut socket, SubscriptionFramePayload::WorkerProtocol(SubscriptionWorkerProtocolMethod {
            subscription_id: sibling_id.clone(), method: protocol_test_completion("must-not-forward"),
        })).await;
        assert!(matches!(next(&mut socket).await, SubscriptionFramePayload::Event(SubscriptionEvent::SubscriptionClosed {
            subscription_id, code: SubscriptionTerminationCode::Unauthorized, ..
        }) if subscription_id == sibling_id));
        sibling.closed.await.unwrap();
        emit(&root, "after-method-rejection").await;
        expect_live(&mut socket, &root_id, "after-method-rejection").await;
        let fresh = subscribe(&mut socket, Some("saved/child?one&two=three")).await;
        assert_ne!(fresh, child_id);
        let fresh_peer = peers.recv().await.unwrap();
        emit(&fresh_peer, "fresh-live").await;
        expect_live(&mut socket, &fresh, "fresh-live").await;
        socket.close(None).await.unwrap();
        other.close(None).await.unwrap();
    }).await.expect("selected subscription integration timed out");
}

// This composes the public Backend connector with the real authenticated Workspace
// router and embedded Runtime. Only the Controller is deterministic. Stored client
// credentials require the runner's existing isolated restore environment.
#[tokio::test]
async fn backend_client_selected_session_uses_scoped_route_and_rejects_methods() {
    crate::restore_test_environment::require_restore_test_environment();
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        let dir = tempfile::tempdir().unwrap();
        let (api, backend) = test_api_with_recording_backend(dir.path()).await;
        let identity = spawn_ticket_check_source(&api, "backend-selected-root");
        let source = match api.runtime.observation_source(&identity).unwrap() {
            RuntimeObservationSource::Embedded(source) => source,
            _ => panic!("expected embedded Runtime"),
        };
        let execution = backend.contexts.lock().unwrap()[&source.worker_ref].clone();
        let child = retained_child("saved/child?one&two=three");
        *execution.internal_workers.lock().unwrap() = vec![child.clone()];
        let token = seed_test_api_token(api.store.as_ref(), TEST_WORKSPACE_ID);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        client::save_backend_token(&base, "Bearer", &token).unwrap();
        let app = build_router(api);
        let _tasks = Tasks(vec![tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        })]);
        let target = client::BackendRuntimeTarget::new(
            &base, TEST_WORKSPACE_ID, &identity.runtime_id, &identity.worker_id,
        );
        let mut root = client::connect_backend_runtime(target.clone()).await.unwrap();
        let Some(protocol::Event::Snapshot { internal_workers, .. }) = root.next_event().await.unwrap() else {
            panic!("expected parent discovery snapshot");
        };
        assert_eq!(internal_workers.len(), 1);
        assert!(internal_workers[0].session.is_none());
        let mut selected = client::connect_backend_internal_worker(target.clone(), &child.worker.session_id).await.unwrap();
        let Some(protocol::Event::InternalWorkerSnapshot { snapshot }) = selected.next_event().await.unwrap() else {
            panic!("Backend selected connector received parent instead of child");
        };
        assert_eq!(snapshot.worker.session_id, child.worker.session_id);
        assert!(snapshot.session.is_some());
        assert!(snapshot.greeting.is_none());
        assert!(snapshot.state.is_none());
        assert_eq!(snapshot.status, protocol::WorkerStatus::Stopped);
        // The WS handshake alone is not attach readiness; synchronize on the snapshot.
        backend.emit_worker_event(&source.worker_ref, protocol::Event::InternalWorker {
            worker: child.worker.clone(),
            event: Box::new(protocol::Event::TextDelta { text: "selected-live".into() }),
        });
        backend.emit_worker_event(&source.worker_ref, protocol::Event::TextDelta { text: "parent-only".into() });
        assert!(matches!(tokio::time::timeout(std::time::Duration::from_secs(3), selected.next_event()).await.expect("selected live after attached snapshot").unwrap(), Some(protocol::Event::TextDelta { text }) if text == "selected-live"));
        assert!(matches!(root.next_event().await.unwrap(), Some(protocol::Event::TextDelta { text }) if text == "parent-only"));
        selected.send(&protocol_test_completion("must-not-reach-controller")).await.unwrap();
        assert!(matches!(selected.next_event().await.unwrap(), Some(protocol::Event::Error { message, .. }) if message.contains("read-only")));
        assert!(selected.next_event().await.unwrap().is_none());
        backend.emit_worker_event(&source.worker_ref, protocol::Event::TextDelta { text: "parent-after-rejection".into() });
        assert!(matches!(root.next_event().await.unwrap(), Some(protocol::Event::TextDelta { text }) if text == "parent-after-rejection"));

        // The unscoped alias shares selection and the same read-only bridge.
        let url = format!("{}/api/runtimes/{}/workers/{}/protocol/ws?internal_session_id={}",
            base.replace("http://", "ws://"), identity.runtime_id, identity.worker_id,
            "saved%2Fchild%3Fone%26two%3Dthree");
        let mut request = url.into_client_request().unwrap();
        request.headers_mut().insert("authorization", format!("Bearer {token}").parse().unwrap());
        let (mut alias, _) = connect_async(request).await.unwrap();
        assert!(matches!(next_client_frame(&mut alias).await, protocol::Event::InternalWorkerSnapshot { snapshot } if snapshot.worker.session_id == child.worker.session_id));
        alias.send(Message::Text(protocol::stream::encode_method(&protocol_test_completion("alias-denied")).unwrap().into())).await.unwrap();
        assert!(matches!(next_client_frame(&mut alias).await, protocol::Event::Error { message, .. } if message.contains("read-only")));

        for missing in ["", "not-published-private-session"] {
            let mut request = format!("{}/api/runtimes/{}/workers/{}/protocol/ws?internal_session_id={missing}", base.replace("http://", "ws://"), identity.runtime_id, identity.worker_id).into_client_request().unwrap();
            request.headers_mut().insert("authorization", format!("Bearer {token}").parse().unwrap());
            let (mut unavailable, _) = connect_async(request).await.unwrap();
            assert!(matches!(next_client_frame(&mut unavailable).await, protocol::Event::Error { .. }));
        }
        let mut fresh = client::connect_backend_internal_worker(target, &child.worker.session_id).await.unwrap();
        assert!(matches!(fresh.next_event().await.unwrap(), Some(protocol::Event::InternalWorkerSnapshot { .. })));
    }).await.expect("Backend client to selected Workspace route timed out");
}

// The deterministic Controller is the substituted boundary here. Runtime attach,
// Workspace authorization, embedded pumps and the direct root WS alias are real.
#[tokio::test]
async fn embedded_root_wire_strips_children_while_selected_retained_snapshot_keeps_optional_state()
{
    tokio::time::timeout(std::time::Duration::from_secs(15), async {
        let dir = tempfile::tempdir().unwrap();
        let (api, backend) = test_api_with_recording_backend(dir.path()).await;
        let identity = spawn_ticket_check_source(&api, "selected-embedded-root");
        let source = match api.runtime.observation_source(&identity).unwrap() {
            RuntimeObservationSource::Embedded(source) => source,
            _ => panic!("expected embedded Runtime"),
        };
        let execution = backend.contexts.lock().unwrap()[&source.worker_ref].clone();
        let mut child = retained_child("saved-child");
        let mut grandchild = retained_child("saved-grandchild");
        grandchild.worker.parent_session_id = Some(child.worker.session_id.clone());
        child.internal_workers.push(grandchild);
        *execution.internal_workers.lock().unwrap() = vec![child.clone()];
        let worker = WorkspaceWorker::resolve(&api, &identity.runtime_id, &identity.worker_id).unwrap();
        let mut selected = worker.connect_event_subscription(&WorkerOperationContext::Backend, Some("saved-child")).await.unwrap();
        assert!(selected.methods.is_none());
        // This update occurs after paired attach but before the snapshot is consumed.
        backend.emit_worker_event(&source.worker_ref, protocol::Event::InternalWorker {
            worker: child.worker.clone(),
            event: Box::new(protocol::Event::TextDelta { text: "queued-at-boundary".into() }),
        });
        let Some(protocol::Event::InternalWorkerSnapshot { snapshot }) = selected.events.recv().await else {
            panic!("selected snapshot was not retained DTO");
        };
        assert!(snapshot.session.is_some());
        assert!(snapshot.greeting.is_none());
        assert!(snapshot.state.is_none());
        assert_eq!(snapshot.status, protocol::WorkerStatus::Stopped);
        assert!(snapshot.internal_workers[0].session.is_none());
        assert!(matches!(selected.events.recv().await, Some(protocol::Event::TextDelta { text }) if text == "queued-at-boundary"));
        // A session absent from the visibility-filtered published tree cannot be
        // resolved by a client hint, even though root observation is authorized.
        assert!(worker.connect_event_subscription(&WorkerOperationContext::Backend, Some("not-published-private-session")).await.is_err());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("ws://{}/api/runtimes/{}/workers/{}/protocol/ws", listener.local_addr().unwrap(), identity.runtime_id, identity.worker_id);
        let app = authenticated_protocol_fixture_router(api);
        let _tasks = Tasks(vec![tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); })]);
        let (mut root, _) = connect_async(endpoint).await.unwrap();
        let protocol::Event::Snapshot { internal_workers, .. } = next_client_frame(&mut root).await else { panic!("expected root snapshot") };
        assert_eq!(internal_workers.len(), 1);
        assert!(internal_workers[0].session.is_none());
        assert!(internal_workers[0].internal_workers[0].session.is_none());
        backend.emit_worker_event(&source.worker_ref, protocol::Event::InternalWorkerSnapshot { snapshot: child.clone() });
        let protocol::Event::InternalWorkerSnapshot { snapshot } = next_client_frame(&mut root).await else { panic!("expected root metadata upsert") };
        assert!(snapshot.session.is_none());
        assert!(snapshot.internal_workers[0].session.is_none());
        backend.emit_worker_event(&source.worker_ref, protocol::Event::InternalWorker {
            worker: child.worker.clone(), event: Box::new(protocol::Event::TextDelta { text: "child-secret-body".into() }),
        });
        backend.emit_worker_event(&source.worker_ref, protocol::Event::TextDelta { text: "root-only-marker".into() });
        assert!(matches!(next_client_frame(&mut root).await, protocol::Event::TextDelta { text } if text == "root-only-marker"));
        root.close(None).await.unwrap();
    }).await.expect("embedded projection test timed out");
}
