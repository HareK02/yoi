//! The Controller alone is deterministic: Browser -> Workspace admission/broker ->
//! signed HTTP Upgrade -> Runtime scoped attach/projection are production paths.
use super::*;
use protocol::subscription::*;
use std::sync::atomic::{AtomicUsize, Ordering};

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
    loop {
        match socket.next().await.unwrap().unwrap() {
            Message::Text(text) => {
                let frame: SubscriptionFrame = serde_json::from_str(&text).unwrap();
                frame.validate().unwrap();
                return frame.payload;
            }
            Message::Ping(value) => socket.send(Message::Pong(value)).await.unwrap(),
            other => panic!("unexpected frame {other:?}"),
        }
    }
}
async fn subscribe(
    socket: &mut TestWebSocket,
    worker: &str,
    selected: Option<&str>,
) -> SubscriptionId {
    send(
        socket,
        SubscriptionFramePayload::Request(SubscriptionRequest::SubscribeEvents {
            request_id: SubscriptionRequestId::new("fixture-subscribe").unwrap(),
            selector: EventSubscriptionSelector::WorkerProtocol {
                worker_id: SubscriptionWorkerId::new(worker).unwrap(),
                runtime_id: Some("runtime-a".into()),
                internal_session_id: selected.map(str::to_owned),
            },
        }),
    )
    .await;
    let received = next(socket).await;
    let SubscriptionFramePayload::Response(SubscriptionResponse::Subscribed {
        subscription_id,
        snapshot: SubscriptionSnapshot::WorkerProtocol { events, .. },
        ..
    }) = &received
    else {
        panic!("expected snapshot for {selected:?}, received {received:?}");
    };
    match (&events[0], selected) {
        (
            protocol::Event::Snapshot {
                internal_workers, ..
            },
            None,
        ) => assert!(internal_workers.iter().all(|child| child.session.is_none())),
        (protocol::Event::InternalWorkerSnapshot { snapshot }, Some(id)) => {
            assert_eq!(snapshot.worker.session_id, id);
            assert!(snapshot.session.is_some());
        }
        other => panic!("wrong conversation {other:?}"),
    }
    subscription_id.clone()
}
async fn live(socket: &mut TestWebSocket, id: &SubscriptionId, expected: &str) {
    assert!(
        matches!(next(socket).await, SubscriptionFramePayload::Event(SubscriptionEvent::Event {
        subscription_id, payload: SubscriptionEventPayload::WorkerProtocol { event: protocol::Event::TextDelta { text }, .. },
    }) if &subscription_id == id && text == expected)
    );
}
async fn unsubscribe(socket: &mut TestWebSocket, subscription_id: SubscriptionId) {
    send(
        socket,
        SubscriptionFramePayload::Request(SubscriptionRequest::UnsubscribeEvents {
            request_id: SubscriptionRequestId::new("fixture-unsubscribe").unwrap(),
            subscription_id: subscription_id.clone(),
        }),
    )
    .await;
    assert!(
        matches!(next(socket).await, SubscriptionFramePayload::Response(SubscriptionResponse::Unsubscribed { subscription_id: actual, .. }) if actual == subscription_id)
    );
}

#[tokio::test]
async fn signed_shared_protocol_preserves_scope_sharing_snapshot_boundary_and_reconnect() {
    crate::restore_test_environment::require_restore_test_environment();
    tokio::time::timeout(std::time::Duration::from_secs(150), async {
        let dir = tempfile::tempdir().unwrap();
        let (api, backend) = test_api_with_recording_backend(dir.path()).await;
        let backend_url = api.config.backend_base_url.clone().unwrap();
        let runtime = worker_runtime::Runtime::with_execution_backend(worker_runtime::RuntimeOptions::default(), backend.clone()).unwrap();
        let create_request = || worker_runtime::catalog::CreateWorkerRequest {
            plugin_execution: None, worker_id: protocol::WorkerId::now_v7(), create_fingerprint: "shared-protocol-create".into(),
            profile: ProfileSelector::Builtin("builtin:companion".into()), display_name: Some("shared-protocol".into()), config_bundle: None,
            profile_source: worker_runtime::catalog::ProfileSourceArchiveSource::Embedded { archive: crate::profile_settings::builtin_profile_source_archive(&ProfileSelector::Builtin("builtin:default".into())).unwrap() },
            initial_input: None, workdir_attachment_requests: vec![], workdir_attachments: vec![], worker_observation_enabled: false, worker_observation_grants: vec![], workspace_api: None, memory_settings: None, feature_initialization: Default::default(), backend_job: None,
        };
        let worker = runtime.create_worker_scoped(&worker_runtime::RuntimeWorkspaceScope::new(TEST_WORKSPACE_ID, &backend_url), create_request()).unwrap();
        let foreign = runtime.create_worker_scoped(&worker_runtime::RuntimeWorkspaceScope::new("other-workspace", &backend_url), create_request()).unwrap();
        let worker_ref = worker.worker_ref;
        let identity = RuntimeWorkerRef::new("runtime-a", worker_ref.worker_id.to_string());
        let execution = backend.contexts.lock().unwrap()[&worker_ref].clone();
        let child = retained_child("saved/child?one&two=three");
        let sibling = retained_child("saved-sibling");
        *execution.internal_workers.lock().unwrap() = vec![child.clone(), sibling.clone()];

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        // A fixture-owned TCP relay allows a real disconnect, not a replacement
        // registry or a fake subscription response. No live service is contacted.
        let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", proxy.local_addr().unwrap());
        let (disconnect, closed) = tokio::sync::watch::channel(0_u64);
        let mut tasks = Tasks(vec![tokio::spawn(async move {
            let mut sockets = tokio::task::JoinSet::new();
            loop {
                let (mut downstream, _) = proxy.accept().await.unwrap();
                let mut signal = closed.clone();
                signal.borrow_and_update();
                sockets.spawn(async move {
                    let mut upstream = tokio::net::TcpStream::connect(address).await.unwrap();
                    tokio::select! { _ = signal.changed() => {}, _ = tokio::io::copy_bidirectional(&mut downstream, &mut upstream) => {} }
                });
            }
        })]);
        let runtime_identity = worker_runtime::auth::RuntimeIdentityMaterial::generate("runtime-a").unwrap();
        let now = now_registry_timestamp();
        api.store.upsert_workspace_runtime_binding_record(WorkspaceRuntimeBinding {
            workspace_id: TEST_WORKSPACE_ID.into(), runtime_id: "runtime-a".into(), display_name: "fixture".into(), base_url: base.clone(),
            public_key: runtime_identity.public_key, public_key_fingerprint: String::new(), binding_id: "shared-protocol-binding".into(),
            authentication_mode: StoredRuntimeAuthenticationMode::WorkspaceIdentity, created_at: now.clone(), updated_at: now, revoked_at: None,
        }, false).await.unwrap();
        let binding = api.store.get_workspace_runtime_binding(TEST_WORKSPACE_ID, "runtime-a").await.unwrap().unwrap();
        let signing = api.signing_identities.provision_existing(TEST_WORKSPACE_ID, &test_owner_actor().account_id).unwrap();
        let verifier = worker_runtime::workspace_issuer::WorkspaceCapabilityVerifier::new(vec![worker_runtime::workspace_issuer::WorkspaceIssuerTrustRecord {
            workspace_id: TEST_WORKSPACE_ID.into(), backend_url: backend_url.clone(), key_id: signing.key_id, algorithm: signing.algorithm,
            public_key: signing.public_key.unwrap(), public_key_fingerprint: signing.public_key_fingerprint.unwrap(), trust_id: "shared-protocol-trust".into(),
            state: worker_runtime::workspace_issuer::WorkspaceIssuerTrustState::Active, registered_at_unix: 1, updated_at_unix: 1,
        }], Arc::new(worker_runtime::workspace_issuer::InMemoryWorkspaceClaimReplayProtection::default())).unwrap();
        let handshakes = Arc::new(AtomicUsize::new(0));
        let counted = handshakes.clone();
        let app = worker_runtime::http_server::runtime_http_router_with_workspace_auth(runtime.clone(), None, worker_runtime::http_server::WorkspaceRuntimeHttpAuth { verifier, runtime_id: "runtime-a".into() })
            .layer(axum::middleware::from_fn(move |request: axum::extract::Request, next: axum::middleware::Next| {
                let counted = counted.clone();
                async move {
                    if request.headers().contains_key("upgrade") {
                        assert_eq!(request.uri().path(), "/v1/protocol/ws");
                        assert!(request.uri().query().is_none(), "no child query on upstream handshake");
                        let response = next.run(request).await;
                        if response.status() == StatusCode::SWITCHING_PROTOCOLS { counted.fetch_add(1, Ordering::SeqCst); }
                        response
                    } else { next.run(request).await }
                }
            }));
        tasks.0.push(tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); }));
        let authorization = crate::hosts::WorkspaceRuntimeAuthorization::new(api.store.clone(), api.signing_identities.clone(), backend_url.clone(), binding);
        // A list-only signature does not become conversation/operation authority.
        let token = authorization.issue_async("GET".into(), "/v1/protocol/ws".into(), "workers:list".into(), None, vec![]).await.unwrap();
        let mut request = format!("ws://{address}/v1/protocol/ws").into_client_request().unwrap();
        request.headers_mut().insert("authorization", format!("Bearer {token}").parse().unwrap());
        assert!(matches!(connect_async(request).await, Err(tokio_tungstenite::tungstenite::Error::Http(response)) if response.status() == StatusCode::UNAUTHORIZED));
        let token = authorization.issue_async("GET".into(), "/v1/protocol/ws?fixture=bound".into(), "workers:protocol".into(), None, vec![]).await.unwrap();
        let mut request = format!("ws://{address}/v1/protocol/ws").into_client_request().unwrap();
        request.headers_mut().insert("authorization", format!("Bearer {token}").parse().unwrap());
        assert!(matches!(connect_async(request).await, Err(tokio_tungstenite::tungstenite::Error::Http(response)) if response.status() == StatusCode::UNAUTHORIZED));
        let mut remote = RemoteRuntimeConfig::new("runtime-a", "fixture", &base, None);
        remote.workspace_id = Some(TEST_WORKSPACE_ID.into());
        remote.workspace_authorization = Some(authorization);
        api.runtime.register_or_replace(RemoteWorkerRuntime::new(remote.clone(), TEST_WORKSPACE_ID.into(), backend_url).unwrap());
        api.runtime_subscription_broker().register_remote_runtime(remote);
        seed_worker_source_member(&api, "runtime-a", &identity.worker_id);
        seed_worker_source_member(&api, "runtime-a", &foreign.worker_ref.worker_id.to_string());
        let workspace = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("ws://{}/api/w/{TEST_WORKSPACE_ID}/protocol/ws", workspace.local_addr().unwrap());
        let app = authenticated_protocol_fixture_router(api.clone());
        tasks.0.push(tokio::spawn(async move { axum::serve(workspace, app).await.unwrap(); }));
        let (mut first, _) = connect_async(&endpoint).await.unwrap();
        let (mut second, _) = connect_async(&endpoint).await.unwrap();
        let root_id = subscribe(&mut first, &identity.worker_id, None).await;
        let child_id = subscribe(&mut first, &identity.worker_id, Some(&child.worker.session_id)).await;
        let sibling_id = subscribe(&mut second, &identity.worker_id, Some(&sibling.worker.session_id)).await;
        let emit = |selected: Option<&protocol::InternalWorkerSnapshot>, text: &str| {
            let event = protocol::Event::TextDelta { text: text.into() };
            backend.emit_worker_event(&worker_ref, match selected { Some(child) => protocol::Event::InternalWorker { worker: child.worker.clone(), event: Box::new(event) }, None => event });
        };
        emit(Some(&child), "before-late-join");
        live(&mut first, &child_id, "before-late-join").await;
        let shared_id = subscribe(&mut second, &identity.worker_id, Some(&child.worker.session_id)).await;
        // Workspace emits replay deltas after its initial snapshot, with the new
        // downstream ID. This is the late-subscriber snapshot/live boundary.
        live(&mut second, &shared_id, "before-late-join").await;
        assert_eq!(handshakes.load(Ordering::SeqCst), 1);
        let status = api.runtime_subscription_broker().status("runtime-a").unwrap();
        assert_eq!(status.desired_selectors, 3);
        assert_eq!(status.upstream_subscriptions, 3);
        emit(None, "parent"); live(&mut first, &root_id, "parent").await;
        emit(Some(&sibling), "sibling"); live(&mut second, &sibling_id, "sibling").await;
        unsubscribe(&mut first, child_id.clone()).await;
        emit(Some(&child), "remaining-client"); live(&mut second, &shared_id, "remaining-client").await;
        emit(None, "parent-still-live"); live(&mut first, &root_id, "parent-still-live").await;

        send(&mut first, SubscriptionFramePayload::Request(SubscriptionRequest::SubscribeEvents { request_id: SubscriptionRequestId::new("private-child").unwrap(), selector: EventSubscriptionSelector::WorkerProtocol {
            worker_id: SubscriptionWorkerId::new(&identity.worker_id).unwrap(), runtime_id: Some("runtime-a".into()), internal_session_id: Some("not-published-private-session".into()),
        } })).await;
        assert!(matches!(next(&mut first).await, SubscriptionFramePayload::Response(SubscriptionResponse::SubscriptionRejected { .. })));
        send(&mut second, SubscriptionFramePayload::WorkerProtocol(SubscriptionWorkerProtocolMethod { subscription_id: shared_id.clone(), method: protocol_test_completion("child-denied") })).await;
        let rejection = next(&mut second).await;
        assert!(matches!(rejection, SubscriptionFramePayload::Event(SubscriptionEvent::SubscriptionClosed { subscription_id, code: SubscriptionTerminationCode::Unauthorized, message }) if subscription_id == shared_id && message.contains("read-only")));
        send(&mut first, SubscriptionFramePayload::WorkerProtocol(SubscriptionWorkerProtocolMethod { subscription_id: root_id.clone(), method: protocol_test_completion("parent-completion") })).await;
        assert!(matches!(next(&mut first).await, SubscriptionFramePayload::Event(SubscriptionEvent::Event { subscription_id, payload: SubscriptionEventPayload::WorkerProtocol { event: protocol::Event::Completions { .. }, .. } }) if subscription_id == root_id));
        assert_eq!(handshakes.load(Ordering::SeqCst), 1);
        send(&mut first, SubscriptionFramePayload::Request(SubscriptionRequest::SubscribeEvents { request_id: SubscriptionRequestId::new("foreign-worker").unwrap(), selector: EventSubscriptionSelector::WorkerProtocol {
            worker_id: SubscriptionWorkerId::new(foreign.worker_ref.worker_id.to_string()).unwrap(), runtime_id: Some("runtime-a".into()), internal_session_id: Some(child.worker.session_id.clone()),
        } })).await;
        assert!(matches!(next(&mut first).await, SubscriptionFramePayload::Response(SubscriptionResponse::SubscriptionRejected { .. })));
        // The dedicated Browser/Backend root wire is an adapter of the same
        // subscription, not another Runtime handshake per Client.
        let (mut raw_root, _) = connect_async(format!("{}/api/runtimes/runtime-a/workers/{}/protocol/ws", endpoint.split("/api/").next().unwrap(), identity.worker_id)).await.unwrap();
        assert!(matches!(next_client_frame(&mut raw_root).await, protocol::Event::Snapshot { .. }));
        assert_eq!(handshakes.load(Ordering::SeqCst), 1);
        let parent_selector = EventSubscriptionSelector::WorkerProtocol { worker_id: SubscriptionWorkerId::new(&identity.worker_id).unwrap(), runtime_id: None, internal_session_id: None };
        let mut old_parent = api.runtime_subscription_broker().subscribe("runtime-a", parent_selector).unwrap();
        loop { if matches!(old_parent.recv().await, Some(crate::runtime_subscription::BrokerSubscriptionEvent::Snapshot { .. })) { break; } }
        // Keep a read-only broker subscriber alive through network loss and require
        // a fresh snapshot from the same signed connection owner on reconnect.
        let selector = EventSubscriptionSelector::WorkerProtocol { worker_id: SubscriptionWorkerId::new(&identity.worker_id).unwrap(), runtime_id: None, internal_session_id: Some(child.worker.session_id.clone()) };
        let mut retained = api.runtime_subscription_broker().subscribe("runtime-a", selector).unwrap();
        loop { if matches!(retained.recv().await, Some(crate::runtime_subscription::BrokerSubscriptionEvent::Snapshot { .. })) { break; } }
        disconnect.send(1).unwrap();
        let mut disconnected = false;
        loop { match retained.recv().await.unwrap() {
            crate::runtime_subscription::BrokerSubscriptionEvent::Disconnected { .. } => disconnected = true,
            crate::runtime_subscription::BrokerSubscriptionEvent::Snapshot { snapshot, .. } if disconnected => { assert!(matches!(snapshot, SubscriptionSnapshot::WorkerProtocol { events, .. } if matches!(&events[0], protocol::Event::InternalWorkerSnapshot { snapshot } if snapshot.worker.session_id == child.worker.session_id))); break; }
            _ => {}
        } }
        assert_eq!(handshakes.load(Ordering::SeqCst), 2);
        let mut parent_disconnected = false;
        loop { match old_parent.recv().await.unwrap() {
            crate::runtime_subscription::BrokerSubscriptionEvent::Disconnected { .. } => parent_disconnected = true,
            crate::runtime_subscription::BrokerSubscriptionEvent::Snapshot { .. } if parent_disconnected => break,
            _ => {}
        } }
        assert!(old_parent.send_method(protocol_test_completion("stale-before-reconnect")).await.is_err(), "old method lease must not retarget a reattached execution");
        emit(Some(&child), "after-reconnect");
        assert!(matches!(retained.recv().await, Some(crate::runtime_subscription::BrokerSubscriptionEvent::Event { payload: SubscriptionEventPayload::WorkerProtocol { event: protocol::Event::TextDelta { text }, .. } }) if text == "after-reconnect"));
        first.close(None).await.unwrap();
        second.close(None).await.unwrap();
        raw_root.close(None).await.unwrap();
        drop(retained);
        drop(old_parent);
        reply_ownership_and_refresh_contract(api.runtime_subscription_broker(), "runtime-a", &backend, &worker_ref, &child).await;
        api.runtime_subscription_broker().unregister_runtime("runtime-a");
    }).await.expect("signed shared protocol fixture timed out");
}

async fn broker_snapshot(
    subscription: &mut crate::runtime_subscription::BrokerSubscription,
) -> SubscriptionSnapshot {
    loop {
        match subscription.recv().await.unwrap() {
            crate::runtime_subscription::BrokerSubscriptionEvent::Snapshot { snapshot, .. } => {
                return snapshot;
            }
            crate::runtime_subscription::BrokerSubscriptionEvent::Disconnected { .. } => continue,
            other => panic!("expected initial snapshot: {other:?}"),
        }
    }
}
async fn broker_delta(
    subscription: &mut crate::runtime_subscription::BrokerSubscription,
    expected: &str,
) {
    assert!(
        matches!(subscription.recv().await, Some(crate::runtime_subscription::BrokerSubscriptionEvent::Event { payload: SubscriptionEventPayload::WorkerProtocol { event: protocol::Event::TextDelta { text }, .. } }) if text == expected)
    );
}
async fn broker_completion(subscription: &mut crate::runtime_subscription::BrokerSubscription) {
    assert!(matches!(
        subscription.recv().await,
        Some(
            crate::runtime_subscription::BrokerSubscriptionEvent::Event {
                payload: SubscriptionEventPayload::WorkerProtocol {
                    event: protocol::Event::Completions { .. },
                    ..
                }
            }
        )
    ));
}

// Both the embedded and signed remote transports exercise this exact contract.
async fn reply_ownership_and_refresh_contract(
    broker: &crate::runtime_subscription::RuntimeSubscriptionBroker,
    runtime_id: &str,
    backend: &DeterministicExecutionBackend,
    worker: &worker_runtime::identity::WorkerRef,
    child: &protocol::InternalWorkerSnapshot,
) {
    let selector = |selected: Option<&str>| EventSubscriptionSelector::WorkerProtocol {
        worker_id: SubscriptionWorkerId::new(worker.worker_id.to_string()).unwrap(),
        runtime_id: None,
        internal_session_id: selected.map(str::to_owned),
    };
    let mut root_a = broker.subscribe(runtime_id, selector(None)).unwrap();
    let mut root_b = broker.subscribe(runtime_id, selector(None)).unwrap();
    broker_snapshot(&mut root_a).await;
    broker_snapshot(&mut root_b).await;
    let emit = |selected: bool, text: String| {
        let event = protocol::Event::TextDelta { text };
        backend.emit_worker_event(
            worker,
            if selected {
                protocol::Event::InternalWorker {
                    worker: child.worker.clone(),
                    event: Box::new(event),
                }
            } else {
                event
            },
        );
    };
    for request_id in [Some("same-client-id"), None] {
        for second in [false, true] {
            let (requester, other) = if second {
                (&mut root_b, &mut root_a)
            } else {
                (&mut root_a, &mut root_b)
            };
            let mut method = protocol_test_completion("client-context");
            if let protocol::Method::ListCompletions { request_id: id, .. } = &mut method {
                *id = request_id.map(str::to_owned);
            }
            requester.send_method(method).await.unwrap();
            broker_completion(requester).await;
            emit(false, "reply-owner-barrier".into());
            broker_delta(requester, "reply-owner-barrier").await;
            broker_delta(other, "reply-owner-barrier").await;
        }
    }
    let mut late = broker.subscribe(runtime_id, selector(None)).unwrap();
    let SubscriptionSnapshot::WorkerProtocol { events, .. } = broker_snapshot(&mut late).await
    else {
        panic!("root snapshot")
    };
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, protocol::Event::Completions { .. })),
        "direct replies must never enter replay"
    );
    drop(late);
    let mut child_a = broker
        .subscribe(runtime_id, selector(Some(&child.worker.session_id)))
        .unwrap();
    let mut child_b = broker
        .subscribe(runtime_id, selector(Some(&child.worker.session_id)))
        .unwrap();
    broker_snapshot(&mut child_a).await;
    broker_snapshot(&mut child_b).await;
    for selected in [false, true] {
        let (a, b) = if selected {
            (&mut child_a, &mut child_b)
        } else {
            (&mut root_a, &mut root_b)
        };
        for byte_budget in [false, true] {
            let count = if byte_budget { 1 } else { 258 };
            for n in 0..count {
                let text = if byte_budget {
                    "x".repeat(4 * 1024 * 1024)
                } else {
                    format!("prefix-{n}")
                };
                emit(selected, text.clone());
                broker_delta(a, &text).await;
                broker_delta(b, &text).await;
            }
            let mut late = broker
                .subscribe(
                    runtime_id,
                    selector(selected.then_some(child.worker.session_id.as_str())),
                )
                .unwrap();
            broker_snapshot(&mut late).await;
            // Healthy subscribers receive a same-execution state reset, not Closed
            // or Disconnected. The captured method capability remains valid.
            assert!(matches!(
                a.recv().await,
                Some(crate::runtime_subscription::BrokerSubscriptionEvent::Snapshot { .. })
            ));
            assert!(matches!(
                b.recv().await,
                Some(crate::runtime_subscription::BrokerSubscriptionEvent::Snapshot { .. })
            ));
            if !selected {
                a.send_method(protocol_test_completion("after-refresh"))
                    .await
                    .unwrap();
                broker_completion(a).await;
            }
            emit(selected, "after-fresh-boundary".into());
            broker_delta(a, "after-fresh-boundary").await;
            broker_delta(b, "after-fresh-boundary").await;
            broker_delta(&mut late, "after-fresh-boundary").await;
        }
    }
    root_a
        .send_method(protocol::Method::SubmitTracked {
            submission_request_id: "trusted-wrapper-source".into(),
            input: vec![],
            source: protocol::AuthenticatedInputSource::Account {
                account_id: "fixture-account".into(),
            },
        })
        .await
        .unwrap();
    root_a
        .send_method(protocol_test_completion("source-dispatch-barrier"))
        .await
        .unwrap();
    loop {
        if matches!(
            root_a.recv().await,
            Some(
                crate::runtime_subscription::BrokerSubscriptionEvent::Event {
                    payload: SubscriptionEventPayload::WorkerProtocol {
                        event: protocol::Event::Completions { .. },
                        ..
                    }
                }
            )
        ) {
            break;
        }
    }
    assert!(backend.protocol_methods().iter().any(|(target, method)| target == worker && matches!(method, protocol::Method::SubmitTracked { source: protocol::AuthenticatedInputSource::Account { account_id }, .. } if account_id == "fixture-account")), "trusted method source must survive the signed shared wire");
}

#[tokio::test]
async fn embedded_replies_are_private_and_late_join_preserves_healthy_root_and_child() {
    tokio::time::timeout(std::time::Duration::from_secs(90), async {
        let dir = tempfile::tempdir().unwrap();
        let (api, backend) = test_api_with_recording_backend(dir.path()).await;
        let identity = spawn_ticket_check_source(&api, "embedded-shared-contract");
        let worker = worker_runtime::identity::WorkerRef::try_from(&identity).unwrap();
        let child = retained_child("shared-child");
        *backend.contexts.lock().unwrap()[&worker]
            .internal_workers
            .lock()
            .unwrap() = vec![child.clone()];
        reply_ownership_and_refresh_contract(
            api.runtime_subscription_broker(),
            &identity.runtime_id,
            &backend,
            &worker,
            &child,
        )
        .await;
    })
    .await
    .expect("embedded shared contract timed out");
}
