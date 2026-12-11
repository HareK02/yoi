//! Workspace and Backend selected-conversation routes over the shared broker.
use super::*;

#[path = "shared_protocol_subscription_tests.rs"]
mod shared_protocol;

struct Tasks(Vec<tokio::task::JoinHandle<()>>);
impl Drop for Tasks {
    fn drop(&mut self) {
        for task in &self.0 {
            task.abort();
        }
    }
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
