//! Pure transport-projection coverage. Registry visibility/publication and the
//! paired WorkerHandle boundary are tested with their real owners separately.
use super::*;
use protocol::{
    Greeting, InFlightBlock, InternalWorkerKind, InternalWorkerRef, InternalWorkerSnapshot,
    SessionContentPart, SessionEntryProvenance, SessionMessageRole, SessionSnapshot,
    SessionSnapshotEntry, SessionSnapshotEntryData, WorkerStatus,
};

fn session(text: String) -> SessionSnapshot {
    SessionSnapshot {
        pending_submissions: Default::default(),
        entries: vec![SessionSnapshotEntry {
            entry_id: "entry".into(),
            timestamp: 1,
            provenance: SessionEntryProvenance::ModelOutput,
            derived_from: vec![],
            use_policy: None,
            data: SessionSnapshotEntryData::Message {
                role: SessionMessageRole::Assistant,
                content: vec![SessionContentPart::Text { text }],
            },
        }],
    }
}

fn child(id: &str) -> InternalWorkerSnapshot {
    InternalWorkerSnapshot {
        worker: InternalWorkerRef {
            session_id: id.into(),
            name: "same-display-name".into(),
            parent_session_id: Some("root".into()),
            kind: InternalWorkerKind::SubWorker,
        },
        session: Some(session(format!("body:{id}"))),
        greeting: None,
        state: None,
        status: WorkerStatus::Stopped,
        error: Some(format!("error:{id}")),
        in_flight: protocol::InFlightSnapshot {
            blocks: vec![InFlightBlock::Text {
                text: format!("unfinished:{id}"),
                finished: false,
            }],
            ..Default::default()
        },
        internal_workers: vec![],
        sub_worker_restore_diagnostics: vec![],
    }
}

fn root(children: Vec<InternalWorkerSnapshot>) -> Event {
    Event::Snapshot {
        session: session("root body".into()),
        greeting: Greeting {
            worker_name: "root".into(),
            cwd: "/fixture".into(),
            provider: "fixture".into(),
            model: "none".into(),
            reasoning: None,
            scope_summary: String::new(),
            tools: vec![],
            context_window: 0,
            context_tokens: 0,
            context_usage: None,
        },
        state: WorkerStatus::Idle.into(),
        in_flight: Default::default(),
        internal_workers: children,
        sub_worker_restore_diagnostics: vec![],
    }
}

fn nested(snapshot: &InternalWorkerSnapshot, event: Event) -> Event {
    Event::InternalWorker {
        worker: snapshot.worker.clone(),
        event: Box::new(event),
    }
}

fn assert_discovery(snapshot: &InternalWorkerSnapshot) {
    assert!(snapshot.session.is_none());
    assert!(snapshot.in_flight.is_empty());
    for child in &snapshot.internal_workers {
        assert_discovery(child);
    }
}

#[test]
fn thirty_four_large_retained_sessions_are_discovery_only_until_selected() {
    let children = (0..34)
        .map(|index| {
            let mut snapshot = child(&format!("child-{index}"));
            snapshot.session = Some(session("x".repeat(512 * 1024)));
            snapshot
        })
        .collect::<Vec<_>>();
    let raw = root(children);
    assert!(serde_json::to_vec(&raw).unwrap().len() > 16 * 1024 * 1024);
    let projected = project_worker_protocol_snapshot(raw.clone(), None).unwrap();
    assert!(serde_json::to_vec(&projected).unwrap().len() < 64 * 1024);
    let Event::Snapshot {
        internal_workers, ..
    } = projected
    else {
        panic!("expected root snapshot");
    };
    assert_eq!(internal_workers.len(), 34);
    for snapshot in &internal_workers {
        assert_discovery(snapshot);
        assert_eq!(snapshot.status, WorkerStatus::Stopped);
        assert!(snapshot.state.is_none());
        assert!(snapshot.greeting.is_none());
        assert!(snapshot.error.is_some());
    }
    let Event::InternalWorkerSnapshot { snapshot } =
        project_worker_protocol_snapshot(raw, Some("child-17")).unwrap()
    else {
        panic!("expected selected snapshot");
    };
    assert_eq!(snapshot.worker.session_id, "child-17");
    assert!(snapshot.session.is_some());
    assert!(snapshot.state.is_none());
    assert!(snapshot.greeting.is_none());
    assert!(!snapshot.in_flight.is_empty());
    assert!(snapshot.internal_workers.is_empty());
}

#[test]
fn grandchildren_are_selected_by_saved_identity_without_parent_or_sibling_bodies() {
    let mut parent = child("parent");
    let mut grandchild = child("grandchild");
    grandchild.worker.parent_session_id = Some("parent".into());
    grandchild.internal_workers.push(child("great-grandchild"));
    parent.internal_workers.push(grandchild.clone());
    let raw = root(vec![parent.clone(), child("sibling")]);
    let Event::InternalWorkerSnapshot { snapshot } =
        project_worker_protocol_snapshot(raw.clone(), Some("grandchild")).unwrap()
    else {
        panic!("expected selected grandchild");
    };
    assert_eq!(snapshot.worker.parent_session_id.as_deref(), Some("parent"));
    assert_eq!(snapshot.session, grandchild.session);
    assert_eq!(snapshot.internal_workers.len(), 1);
    assert_discovery(&snapshot.internal_workers[0]);
    assert!(project_worker_protocol_snapshot(raw.clone(), Some("same-display-name")).is_err());
    assert!(project_worker_protocol_snapshot(raw, Some("missing")).is_err());
    let event = nested(
        &parent,
        nested(
            &grandchild,
            Event::TextDelta {
                text: "selected live".into(),
            },
        ),
    );
    assert!(
        matches!(project_worker_protocol_event(event.clone(), Some("grandchild")), Some(Event::TextDelta { text }) if text == "selected live")
    );
    assert!(project_worker_protocol_event(event.clone(), Some("sibling")).is_none());
    assert!(project_worker_protocol_event(event.clone(), None).is_none());
    assert!(project_worker_protocol_event(event, Some("parent")).is_none());
    assert!(
        project_worker_protocol_event(
            Event::TextDelta {
                text: "root live".into()
            },
            Some("grandchild")
        )
        .is_none()
    );
}

#[test]
fn root_live_discovery_never_includes_child_body_or_pending_output() {
    let mut snapshot = child("child");
    snapshot.internal_workers.push(child("grandchild"));
    let raw = root(snapshot.internal_workers.clone());
    let discovery = project_worker_protocol_event(nested(&snapshot, raw), None).unwrap();
    let Event::InternalWorkerSnapshot {
        snapshot: discovered,
    } = discovery
    else {
        panic!("expected child discovery");
    };
    assert_eq!(discovered.worker, snapshot.worker);
    assert_discovery(&discovered);
    for event in [
        Event::SegmentRotated {
            session: session("rotated body".into()),
        },
        Event::TextDelta {
            text: "delta body".into(),
        },
        Event::TextDone {
            text: "complete body".into(),
        },
        Event::PendingSubmissionsChanged {
            pending: Default::default(),
        },
    ] {
        assert!(project_worker_protocol_event(nested(&snapshot, event.clone()), None).is_none());
        assert!(
            project_worker_protocol_event(nested(&snapshot, event.clone()), Some("child"))
                .is_some()
        );
        assert!(project_worker_protocol_event(nested(&snapshot, event), Some("sibling")).is_none());
    }
    for event in [
        Event::WorkerState {
            snapshot: WorkerStatus::Idle.into(),
        },
        Event::Error {
            code: protocol::ErrorCode::Internal,
            message: "unavailable".into(),
        },
        Event::Shutdown,
    ] {
        assert!(matches!(
            project_worker_protocol_event(nested(&snapshot, event.clone()), None),
            Some(Event::InternalWorker { .. })
        ));
        assert!(project_worker_protocol_event(nested(&snapshot, event), Some("child")).is_some());
    }
}

#[test]
fn unavailable_selected_body_fails_without_falling_back_to_parent() {
    let mut unavailable = child("unavailable");
    unavailable.session = None;
    let raw = root(vec![unavailable]);
    assert!(project_worker_protocol_snapshot(raw.clone(), Some("unavailable")).is_err());
    let Event::Snapshot {
        internal_workers, ..
    } = project_worker_protocol_snapshot(raw, None).unwrap()
    else {
        panic!("expected accessible root");
    };
    assert_eq!(internal_workers[0].worker.session_id, "unavailable");
    assert_discovery(&internal_workers[0]);
}

#[test]
fn selected_refresh_preserves_body_and_live_unavailable_metadata_without_fabrication() {
    let selected = child("selected");
    let refresh = nested(
        &selected,
        Event::InternalWorkerSnapshot {
            snapshot: selected.clone(),
        },
    );
    let Some(Event::InternalWorkerSnapshot { snapshot }) =
        project_worker_protocol_event(refresh.clone(), Some("selected"))
    else {
        panic!("expected unwrapped selected refresh");
    };
    assert_eq!(snapshot.session, selected.session);
    let Some(Event::InternalWorker { event, .. }) = project_worker_protocol_event(refresh, None)
    else {
        panic!("expected nested discovery");
    };
    let Event::InternalWorkerSnapshot { snapshot } = *event else {
        panic!("expected discovery snapshot");
    };
    assert_discovery(&snapshot);
    let mut unavailable = selected.clone();
    unavailable.session = None;
    let Some(Event::InternalWorkerSnapshot { snapshot }) = project_worker_protocol_event(
        Event::InternalWorkerSnapshot {
            snapshot: unavailable,
        },
        Some("selected"),
    ) else {
        panic!("expected selected availability update");
    };
    assert!(snapshot.session.is_none());
    assert!(snapshot.state.is_none());
    assert_eq!(snapshot.error, selected.error);
    for event in [
        Event::InternalWorkerObservationUnavailable {
            worker: selected.worker.clone(),
        },
        Event::InternalWorkerRemoved {
            worker: selected.worker.clone(),
        },
    ] {
        assert!(project_worker_protocol_event(event.clone(), Some("selected")).is_some());
        assert!(project_worker_protocol_event(event, Some("sibling")).is_none());
    }
}

#[test]
fn selected_grandchild_is_terminally_fenced_by_ancestors_without_affecting_siblings() {
    let selected = child("selected");
    let mut middle = child("middle");
    middle.internal_workers.push(selected.clone());
    let mut parent = child("parent");
    parent.internal_workers.push(middle.clone());
    let sibling = child("sibling");
    let raw = root(vec![parent.clone(), sibling.clone()]);
    let live = nested(
        &parent,
        nested(
            &middle,
            nested(
                &selected,
                Event::TextDelta {
                    text: "selected live".into(),
                },
            ),
        ),
    );
    let fences = [
        Event::InternalWorkerObservationUnavailable {
            worker: parent.worker.clone(),
        },
        Event::InternalWorkerRemoved {
            worker: parent.worker.clone(),
        },
        nested(
            &parent,
            Event::InternalWorkerObservationUnavailable {
                worker: middle.worker.clone(),
            },
        ),
        nested(
            &parent,
            Event::InternalWorkerRemoved {
                worker: middle.worker.clone(),
            },
        ),
        nested(&parent, Event::Shutdown),
        nested(&parent, nested(&middle, Event::Shutdown)),
        Event::InternalWorkerObservationUnavailable {
            worker: selected.worker.clone(),
        },
        Event::InternalWorkerRemoved {
            worker: selected.worker.clone(),
        },
        Event::Shutdown,
    ];
    for fence in fences {
        let (mut projection, initial) =
            WorkerProtocolProjection::new(raw.clone(), Some("selected")).unwrap();
        assert!(
            matches!(initial, Event::InternalWorkerSnapshot { snapshot } if snapshot.worker.session_id == "selected")
        );
        assert!(
            projection
                .project_event(Event::InternalWorkerRemoved {
                    worker: sibling.worker.clone()
                })
                .is_none()
        );
        assert!(
            projection
                .project_event(nested(&sibling, Event::Shutdown))
                .is_none()
        );
        assert!(!projection.is_terminal());
        assert!(
            matches!(projection.project_event(live.clone()), Some(Event::TextDelta { text }) if text == "selected live")
        );
        assert!(matches!(
            projection.project_event(fence),
            Some(Event::Shutdown)
        ));
        assert!(projection.is_terminal());
        assert!(
            projection.project_event(live.clone()).is_none(),
            "queued events cannot revive a fenced subscription"
        );
        assert!(
            projection.project_event(raw.clone()).is_none(),
            "recovery requires a new paired attach"
        );
    }
    let (mut reconnected, _) = WorkerProtocolProjection::new(raw, Some("selected")).unwrap();
    assert!(matches!(
        reconnected.project_event(live),
        Some(Event::TextDelta { .. })
    ));
}

#[test]
fn discovery_and_selected_snapshots_qualify_hierarchy_from_tree_and_wrapper_membership() {
    let mut parent = child("parent");
    let mut grandchild = child("grandchild");
    grandchild.worker.parent_session_id = None;
    let mut leaf = child("leaf");
    leaf.worker.parent_session_id = Some("obsolete".into());
    grandchild.internal_workers.push(leaf);
    parent.internal_workers.push(grandchild.clone());
    let raw = root(vec![parent.clone()]);
    let Event::Snapshot {
        internal_workers, ..
    } = project_worker_protocol_snapshot(raw.clone(), None).unwrap()
    else {
        panic!("expected root discovery");
    };
    assert_eq!(
        internal_workers[0].worker.parent_session_id.as_deref(),
        Some("root")
    );
    let discovered = &internal_workers[0].internal_workers[0];
    assert_eq!(
        discovered.worker.parent_session_id.as_deref(),
        Some("parent")
    );
    assert_eq!(
        discovered.internal_workers[0]
            .worker
            .parent_session_id
            .as_deref(),
        Some("grandchild")
    );
    let (_, selected) = WorkerProtocolProjection::new(raw, Some("grandchild")).unwrap();
    let Event::InternalWorkerSnapshot { snapshot } = selected else {
        panic!("expected selected snapshot");
    };
    assert_eq!(snapshot.worker.parent_session_id.as_deref(), Some("parent"));
    assert_eq!(
        snapshot.internal_workers[0]
            .worker
            .parent_session_id
            .as_deref(),
        Some("grandchild")
    );

    let event = nested(
        &parent,
        Event::InternalWorkerSnapshot {
            snapshot: grandchild.clone(),
        },
    );
    let Some(Event::InternalWorker { event, .. }) = project_worker_protocol_event(event, None)
    else {
        panic!("expected parent-scoped discovery");
    };
    let Event::InternalWorkerSnapshot { snapshot } = *event else {
        panic!("expected grandchild discovery");
    };
    assert_eq!(snapshot.worker.parent_session_id.as_deref(), Some("parent"));
    assert_discovery(&snapshot);
    let event = nested(
        &parent,
        nested(
            &grandchild,
            Event::InternalWorkerSnapshot {
                snapshot: grandchild.clone(),
            },
        ),
    );
    let Some(Event::InternalWorkerSnapshot { snapshot }) =
        project_worker_protocol_event(event, Some("grandchild"))
    else {
        panic!("expected unwrapped selected refresh");
    };
    assert_eq!(snapshot.worker.parent_session_id.as_deref(), Some("parent"));
}
