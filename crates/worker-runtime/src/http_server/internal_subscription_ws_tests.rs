// Runtime WS routing uses the production scoped attach and projection. Only the
// Controller outside that boundary is scripted; registry pairing is tested by worker.

fn retained_ws_child(index: usize) -> protocol::InternalWorkerSnapshot {
    protocol::InternalWorkerSnapshot {
        worker: protocol::InternalWorkerRef {
            session_id: format!("saved-child-{index}"),
            name: "same-display-name".into(),
            parent_session_id: Some("saved-parent".into()),
            kind: protocol::InternalWorkerKind::SubWorker,
        },
        session: Some(protocol::SessionSnapshot {
            pending_submissions: Default::default(),
            entries: vec![protocol::SessionSnapshotEntry {
                entry_id: format!("entry-{index}"),
                timestamp: 1,
                provenance: protocol::SessionEntryProvenance::ModelOutput,
                derived_from: vec![],
                use_policy: None,
                data: protocol::SessionSnapshotEntryData::SystemItem {
                    item_kind: "public-fixture".into(),
                    content: format!("child-{index}-{}", "x".repeat(512 * 1024)),
                    data: None,
                },
            }],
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

#[tokio::test]
async fn protocol_ws_selected_retained_session_is_isolated_readonly_and_reconnectable() {
    let (_runtime, backend, worker_ref, url) = spawn_runtime_server().await;
    let children: Vec<_> = (0..34).map(retained_ws_child).collect();
    {
        let mut executions = backend.executions.lock().unwrap();
        let execution = Arc::get_mut(executions.get_mut(&worker_ref).unwrap()).unwrap();
        let protocol::Event::Snapshot {
            internal_workers, ..
        } = &mut execution.snapshot
        else {
            panic!()
        };
        *internal_workers = children.clone();
        assert!(serde_json::to_vec(&execution.snapshot).unwrap().len() > 16 * 1024 * 1024);
    }
    let (mut parent, _) = connect_async(authed_ws_request(&url)).await.unwrap();
    let parent_snapshot = next_frame(&mut parent).await;
    let protocol::Event::Snapshot {
        ref internal_workers,
        ..
    } = parent_snapshot
    else {
        panic!()
    };
    assert_eq!(internal_workers.len(), 34);
    assert!(internal_workers.iter().all(|child| child.session.is_none()));
    assert!(serde_json::to_vec(&parent_snapshot).unwrap().len() < 64 * 1024);

    let child_url = format!("{url}?internal_session_id=saved-child-3");
    let other_url = format!("{url}?internal_session_id=saved-child-4");
    let (mut selected, _) = connect_async(authed_ws_request(&child_url)).await.unwrap();
    let (mut other, _) = connect_async(authed_ws_request(&other_url)).await.unwrap();
    for (stream, id) in [(&mut selected, 3), (&mut other, 4)] {
        let protocol::Event::InternalWorkerSnapshot { snapshot } = next_frame(stream).await else {
            panic!()
        };
        assert_eq!(snapshot.worker.session_id, format!("saved-child-{id}"));
        assert!(snapshot.session.is_some());
        assert!(snapshot.greeting.is_none());
        assert!(snapshot.state.is_none());
        assert_eq!(snapshot.status, protocol::WorkerStatus::Stopped);
    }
    // Body-bearing rotations must not escape through the parent's discovery lane.
    backend.publish(
        &worker_ref,
        protocol::Event::InternalWorker {
            worker: children[3].worker.clone(),
            event: Box::new(protocol::Event::SegmentRotated {
                session: children[3].session.clone().unwrap(),
            }),
        },
    );
    backend.publish(
        &worker_ref,
        protocol::Event::InternalWorker {
            worker: children[4].worker.clone(),
            event: Box::new(protocol::Event::TextDelta {
                text: "other-only".into(),
            }),
        },
    );
    backend.publish(
        &worker_ref,
        protocol::Event::TextDelta {
            text: "parent-only".into(),
        },
    );
    assert!(matches!(
        next_frame(&mut selected).await,
        protocol::Event::SegmentRotated { .. }
    ));
    assert!(
        matches!(next_frame(&mut other).await, protocol::Event::TextDelta { text } if text == "other-only")
    );
    assert!(
        matches!(next_frame(&mut parent).await, protocol::Event::TextDelta { text } if text == "parent-only")
    );

    // A subsequent selected marker proves unrelated queued frames were filtered.
    backend.publish(
        &worker_ref,
        protocol::Event::InternalWorker {
            worker: children[3].worker.clone(),
            event: Box::new(protocol::Event::TextDone {
                text: "selected-only".into(),
            }),
        },
    );
    assert!(
        matches!(next_frame(&mut selected).await, protocol::Event::TextDone { text } if text == "selected-only")
    );
    selected.close(None).await.unwrap();
    let (mut selected, _) = connect_async(authed_ws_request(&child_url)).await.unwrap();
    assert!(matches!(
        next_frame(&mut selected).await,
        protocol::Event::InternalWorkerSnapshot { .. }
    ));
    selected
        .send(Message::Text(
            serde_json::to_string(&protocol::Method::submit_text("forbidden", "no control"))
                .unwrap()
                .into(),
        ))
        .await
        .unwrap();
    assert!(
        matches!(next_frame(&mut selected).await, protocol::Event::Error { message, .. } if message.contains("read-only"))
    );
    assert!(
        backend.executions.lock().unwrap()[&worker_ref]
            .controller
            .lock()
            .unwrap()
            .commands
            .try_recv()
            .is_err()
    );
    let (mut missing, _) = connect_async(authed_ws_request(&format!(
        "{url}?internal_session_id=not-visible"
    )))
    .await
    .unwrap();
    assert!(matches!(
        next_frame(&mut missing).await,
        protocol::Event::Error { .. }
    ));
    backend.publish(
        &worker_ref,
        protocol::Event::TextDone {
            text: "parent-still-readable".into(),
        },
    );
    assert!(
        matches!(next_frame(&mut parent).await, protocol::Event::TextDone { text } if text == "parent-still-readable")
    );
    parent.close(None).await.unwrap();
    other.close(None).await.unwrap();
    missing.close(None).await.ok();
}

#[tokio::test]
async fn protocol_ws_grandchild_ancestor_fence_closes_only_that_selection() {
    let (_runtime, backend, worker_ref, url) = spawn_runtime_server().await;
    let mut ancestor = retained_ws_child(1);
    ancestor.internal_workers.push(retained_ws_child(2));
    {
        let mut executions = backend.executions.lock().unwrap();
        let execution = Arc::get_mut(executions.get_mut(&worker_ref).unwrap()).unwrap();
        let protocol::Event::Snapshot {
            internal_workers, ..
        } = &mut execution.snapshot
        else {
            panic!()
        };
        *internal_workers = vec![ancestor.clone(), retained_ws_child(3)];
    }
    let (mut selected, _) = connect_async(authed_ws_request(&format!(
        "{url}?internal_session_id=saved-child-2"
    )))
    .await
    .unwrap();
    let (mut sibling, _) = connect_async(authed_ws_request(&format!(
        "{url}?internal_session_id=saved-child-3"
    )))
    .await
    .unwrap();
    let protocol::Event::InternalWorkerSnapshot { snapshot } = next_frame(&mut selected).await
    else {
        panic!()
    };
    assert_eq!(
        snapshot.worker.parent_session_id.as_deref(),
        Some("saved-child-1")
    );
    assert!(matches!(
        next_frame(&mut sibling).await,
        protocol::Event::InternalWorkerSnapshot { .. }
    ));
    backend.publish(
        &worker_ref,
        protocol::Event::InternalWorkerObservationUnavailable {
            worker: ancestor.worker.clone(),
        },
    );
    backend.publish(
        &worker_ref,
        protocol::Event::InternalWorker {
            worker: ancestor.worker,
            event: Box::new(protocol::Event::InternalWorker {
                worker: retained_ws_child(2).worker,
                event: Box::new(protocol::Event::TextDone {
                    text: "queued-after-fence".into(),
                }),
            }),
        },
    );
    assert!(matches!(
        next_frame(&mut selected).await,
        protocol::Event::Shutdown
    ));
    backend.publish(
        &worker_ref,
        protocol::Event::InternalWorker {
            worker: retained_ws_child(3).worker,
            event: Box::new(protocol::Event::TextDone {
                text: "unrelated-still-readable".into(),
            }),
        },
    );
    assert!(
        matches!(next_frame(&mut sibling).await, protocol::Event::TextDone { text } if text == "unrelated-still-readable")
    );
    assert!(matches!(
        tokio::time::timeout(std::time::Duration::from_secs(2), selected.next())
            .await
            .unwrap(),
        None | Some(Ok(Message::Close(_)))
    ));
    sibling.close(None).await.unwrap();
}
