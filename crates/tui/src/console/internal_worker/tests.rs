//! Component boundary: real Console selection/routing, subscription reader,
//! Client encoding and in-process transport. Only the remote protocol producer
//! is replaced; server authorization and registry lookup remain server tests.

use std::time::Duration;

use client::Client;
use client::transport::in_process::{Peer, Socket};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use protocol::{Event, InFlightBlock, InternalWorkerSnapshot, WorkerStatus};
use tokio::time::timeout;

use super::super::{
    ConsoleConnection, ConsoleEvent, handle_console_event, handle_key, send_console_method,
};
use super::{Delivery, SelectedWorkerSubscription};
use crate::app::{App, InternalWorkerSubscriptionState};
use crate::block::Block;

fn discovery(
    id: &str,
    parent: &str,
    children: Vec<InternalWorkerSnapshot>,
) -> InternalWorkerSnapshot {
    InternalWorkerSnapshot {
        worker: protocol::InternalWorkerRef {
            session_id: id.into(),
            name: "same display name".into(),
            parent_session_id: Some(parent.into()),
            kind: protocol::InternalWorkerKind::SubWorker,
        },
        session: None,
        greeting: None,
        state: Some(WorkerStatus::Idle.into()),
        status: WorkerStatus::Idle,
        error: None,
        in_flight: Default::default(),
        internal_workers: children,
        sub_worker_restore_diagnostics: Vec::new(),
    }
}

fn snapshot(children: Vec<InternalWorkerSnapshot>, text: &str) -> Event {
    Event::Snapshot {
        session: protocol::SessionSnapshot {
            entries: Vec::new(),
            pending_submissions: Default::default(),
        },
        greeting: protocol::Greeting {
            worker_name: "selected".into(),
            cwd: String::new(),
            provider: "test".into(),
            model: "test".into(),
            reasoning: None,
            scope_summary: String::new(),
            tools: Vec::new(),
            context_window: 0,
            context_tokens: 0,
            context_usage: None,
        },
        state: WorkerStatus::Idle.into(),
        in_flight: protocol::InFlightSnapshot {
            blocks: if text.is_empty() {
                Vec::new()
            } else {
                vec![InFlightBlock::Text {
                    text: text.into(),
                    finished: false,
                }]
            },
            ..Default::default()
        },
        internal_workers: children,
        sub_worker_restore_diagnostics: Vec::new(),
    }
}

fn selected_snapshot(id: &str, text: &str) -> Event {
    let Event::Snapshot {
        session,
        greeting,
        state,
        in_flight,
        ..
    } = snapshot(Vec::new(), text)
    else {
        unreachable!()
    };
    let mut selected = discovery(id, "root", Vec::new());
    selected.session = Some(session);
    selected.greeting = Some(greeting);
    selected.state = Some(state);
    selected.in_flight = in_flight;
    Event::InternalWorkerSnapshot { snapshot: selected }
}

fn root_connection() -> (ConsoleConnection<Socket>, Peer) {
    let (socket, peer) = Socket::pair();
    (
        ConsoleConnection {
            client: Client::new(socket),
            standalone_host: None,
            backend_target: None,
            staged_uploads: Default::default(),
            typed_submissions: Default::default(),
            active_uploads: 0,
            internal_worker: None,
            poll_internal_worker_first: false,
        },
        peer,
    )
}

fn select_next(app: &mut App) {
    assert!(handle_key(app, KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)).is_none());
}

fn attach(connection: &mut ConsoleConnection<Socket>, app: &mut App) -> Peer {
    let id = app
        .selected_internal_worker_session_id()
        .unwrap()
        .to_owned();
    let (socket, peer) = Socket::pair();
    app.begin_internal_worker_subscription(&id);
    connection.internal_worker = Some(SelectedWorkerSubscription::connect(id, async move {
        Ok(Client::new(socket))
    }));
    peer
}

async fn publish(peer: &Peer, event: Event) {
    timeout(
        Duration::from_secs(2),
        peer.send(protocol::stream::encode_event(&event).unwrap()),
    )
    .await
    .unwrap()
    .unwrap();
}

async fn receive(connection: &mut ConsoleConnection<Socket>, app: &mut App) {
    let event = timeout(Duration::from_secs(2), connection.next_console_event())
        .await
        .unwrap()
        .unwrap();
    handle_console_event(app, connection, event).await.unwrap();
}

fn contains(app: &App, text: &str) -> bool {
    app.blocks
        .iter()
        .any(|block| matches!(block, Block::AssistantText { text: value } if value == text))
}

#[tokio::test]
async fn selected_child_snapshot_live_and_commands_use_independent_channels() {
    let (mut connection, mut root_peer) = root_connection();
    let mut app = App::new("parent".into());
    app.connected = true;
    publish(
        &root_peer,
        snapshot(
            vec![
                discovery("child-a", "root", Vec::new()),
                discovery("child-b", "root", Vec::new()),
            ],
            "parent",
        ),
    )
    .await;
    receive(&mut connection, &mut app).await;
    // Parent snapshot triggers model discovery independently of child attachment.
    let discovery = timeout(Duration::from_secs(2), root_peer.next())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        protocol::stream::decode_method(&discovery).unwrap(),
        protocol::Method::ConfigList { .. }
    ));
    assert!(
        connection.internal_worker.is_none(),
        "discovery must not fetch every child"
    );
    assert!(
        app.internal_workers
            .iter()
            .all(|child| child.app.blocks.is_empty())
    );

    select_next(&mut app);
    let mut child_peer = attach(&mut connection, &mut app);
    publish(&child_peer, selected_snapshot("child-a", "in-flight")).await;
    publish(
        &child_peer,
        Event::TextDelta {
            text: " live".into(),
        },
    )
    .await;
    receive(&mut connection, &mut app).await;
    receive(&mut connection, &mut app).await;
    assert!(contains(app.selected_worker_view(), "in-flight live"));
    assert!(contains(&app, "parent"));
    assert!(app.internal_workers[1].app.blocks.is_empty());

    // A child snapshot/control status never redirects the composer's Method.
    app.input.insert_str("to parent");
    let method = handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL),
    )
    .unwrap();
    send_console_method(&mut app, &mut connection, &method)
        .await
        .unwrap();
    let message = timeout(Duration::from_secs(2), root_peer.next())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        protocol::stream::decode_method(&message).unwrap(),
        protocol::Method::Submit { .. }
    ));
    connection.internal_worker = None;
    assert!(
        timeout(Duration::from_secs(2), child_peer.next())
            .await
            .unwrap()
            .is_none(),
        "dropping selection disconnects its stream without sending a Method"
    );
}

#[tokio::test]
async fn discovery_refresh_preserves_selected_body_and_reselection_replaces_it() {
    let (mut connection, _root_peer) = root_connection();
    let mut app = App::new("parent".into());
    let metadata = vec![discovery(
        "child",
        "root",
        vec![discovery("grandchild", "child", Vec::new())],
    )];
    app.handle_worker_event(snapshot(metadata.clone(), "parent"));
    select_next(&mut app);
    select_next(&mut app);
    assert_eq!(
        app.selected_internal_worker_session_id(),
        Some("grandchild")
    );
    let mut old_peer = attach(&mut connection, &mut app);
    publish(&old_peer, selected_snapshot("grandchild", "old in-flight")).await;
    receive(&mut connection, &mut app).await;
    handle_console_event(
        &mut app,
        &mut connection,
        ConsoleEvent::Parent(Some(snapshot(metadata.clone(), "reconnected parent"))),
    )
    .await
    .unwrap();
    assert!(
        contains(app.selected_worker_view(), "old in-flight"),
        "metadata None is not an empty body"
    );
    assert_eq!(
        app.selected_internal_worker_session_id(),
        Some("grandchild")
    );

    connection.internal_worker = None;
    assert!(
        timeout(Duration::from_secs(2), old_peer.next())
            .await
            .unwrap()
            .is_none()
    );
    let peer = attach(&mut connection, &mut app);
    publish(&peer, selected_snapshot("grandchild", "fresh snapshot")).await;
    receive(&mut connection, &mut app).await;
    assert!(contains(app.selected_worker_view(), "fresh snapshot"));
    assert!(!contains(app.selected_worker_view(), "old in-flight"));
    assert_eq!(app.selected_worker_view().worker_status, WorkerStatus::Idle);
    assert!(!app.selected_worker_view().running);
    assert!(contains(&app, "reconnected parent"));
}

#[tokio::test]
async fn unavailable_child_does_not_disconnect_parent_and_fresh_selection_recovers() {
    let (mut connection, root_peer) = root_connection();
    let mut app = App::new("parent".into());
    app.connected = true;
    app.handle_worker_event(snapshot(
        vec![discovery("child", "root", Vec::new())],
        "parent",
    ));
    select_next(&mut app);
    let peer = attach(&mut connection, &mut app);
    publish(
        &peer,
        Event::Error {
            code: protocol::ErrorCode::Internal,
            message: "retained history unavailable".into(),
        },
    )
    .await;
    receive(&mut connection, &mut app).await;
    assert_eq!(
        app.selected_worker_view().internal_worker_subscription,
        Some(InternalWorkerSubscriptionState::Unavailable)
    );
    assert!(app.connected);
    publish(
        &root_peer,
        Event::TextDelta {
            text: " still readable".into(),
        },
    )
    .await;
    receive(&mut connection, &mut app).await;
    assert!(contains(&app, "parent still readable"));

    connection.internal_worker = None;
    let peer = attach(&mut connection, &mut app);
    publish(
        &peer,
        selected_snapshot("child", "retained stopped history"),
    )
    .await;
    receive(&mut connection, &mut app).await;
    assert_eq!(
        app.selected_worker_view().internal_worker_subscription,
        Some(InternalWorkerSubscriptionState::Ready)
    );
    assert!(contains(
        app.selected_worker_view(),
        "retained stopped history"
    ));
}

#[tokio::test]
async fn retained_body_without_live_metadata_remains_readable_and_stopped() {
    let (mut connection, _root_peer) = root_connection();
    let mut app = App::new("parent".into());
    let mut child = discovery("retained", "root", Vec::new());
    child.state = Some(protocol::WorkerStateSnapshot {
        state_sequence: 8,
        ..WorkerStatus::Running.into()
    });
    child.status = WorkerStatus::Running;
    app.handle_worker_event(snapshot(vec![child.clone()], "parent"));
    select_next(&mut app);
    let peer = attach(&mut connection, &mut app);
    child.state = None;
    child.status = WorkerStatus::Stopped;
    child.session = Some(protocol::SessionSnapshot {
        entries: vec![protocol::SessionSnapshotEntry {
            entry_id: "retained-entry".into(),
            timestamp: 1,
            provenance: protocol::SessionEntryProvenance::ModelOutput,
            derived_from: Vec::new(),
            use_policy: None,
            data: protocol::SessionSnapshotEntryData::Message {
                role: protocol::SessionMessageRole::Assistant,
                content: vec![protocol::SessionContentPart::Text {
                    text: "retained body".into(),
                }],
            },
        }],
        pending_submissions: Default::default(),
    });
    publish(&peer, Event::InternalWorkerSnapshot { snapshot: child }).await;
    receive(&mut connection, &mut app).await;
    let view = app.selected_worker_view();
    assert!(contains(view, "retained body"));
    assert!(
        !view
            .blocks
            .iter()
            .any(|block| matches!(block, Block::Greeting(_)))
    );
    assert!(view.worker_observation_unavailable);
    assert_eq!(view.worker_status, WorkerStatus::Stopped);
    assert_eq!(
        view.internal_worker_subscription,
        Some(InternalWorkerSubscriptionState::Ready)
    );
    assert!(!app.quit);
}

#[tokio::test]
async fn selection_switch_and_removal_reject_stale_deliveries() {
    let (mut connection, _root_peer) = root_connection();
    let mut app = App::new("parent".into());
    app.handle_worker_event(snapshot(
        vec![
            discovery("a", "root", Vec::new()),
            discovery("b", "root", Vec::new()),
        ],
        "parent",
    ));
    select_next(&mut app);
    let mut peer = attach(&mut connection, &mut app);
    select_next(&mut app);
    connection.sync_internal_worker(&mut app); // no connector in this isolated fixture
    assert!(
        timeout(Duration::from_secs(2), peer.next())
            .await
            .unwrap()
            .is_none()
    );
    handle_console_event(
        &mut app,
        &mut connection,
        ConsoleEvent::InternalWorker {
            session_id: "a".into(),
            delivery: Delivery::Event(selected_snapshot("a", "wrong child")),
        },
    )
    .await
    .unwrap();
    assert!(!contains(app.selected_worker_view(), "wrong child"));
    app.handle_worker_event(snapshot(Vec::new(), "only parent"));
    connection.sync_internal_worker(&mut app);
    handle_console_event(
        &mut app,
        &mut connection,
        ConsoleEvent::InternalWorker {
            session_id: "b".into(),
            delivery: Delivery::Event(selected_snapshot("b", "removed child")),
        },
    )
    .await
    .unwrap();
    assert!(app.internal_workers.is_empty());
    assert!(contains(&app, "only parent"));
}

#[tokio::test]
async fn root_live_discovery_updates_descendants_without_erasing_selected_body() {
    let (mut connection, root_peer) = root_connection();
    let mut app = App::new("parent".into());
    app.connected = true;
    publish(&root_peer, snapshot(Vec::new(), "parent")).await;
    receive(&mut connection, &mut app).await;
    let mut child = discovery(
        "child",
        "root",
        vec![discovery("nested", "child", Vec::new())],
    );
    publish(
        &root_peer,
        Event::InternalWorkerSnapshot {
            snapshot: child.clone(),
        },
    )
    .await;
    receive(&mut connection, &mut app).await;
    assert!(connection.internal_worker.is_none());
    assert_eq!(app.worker_view_tabs().len(), 3);
    select_next(&mut app);
    select_next(&mut app);
    let peer = attach(&mut connection, &mut app);
    publish(&peer, selected_snapshot("nested", "nested body")).await;
    receive(&mut connection, &mut app).await;
    child.internal_workers[0].state = None;
    child.internal_workers[0].status = WorkerStatus::Stopped;
    publish(
        &root_peer,
        Event::InternalWorkerSnapshot { snapshot: child },
    )
    .await;
    receive(&mut connection, &mut app).await;
    assert_eq!(app.selected_internal_worker_session_id(), Some("nested"));
    assert!(contains(app.selected_worker_view(), "nested body"));
    assert_eq!(
        app.selected_worker_view().worker_status,
        WorkerStatus::Stopped
    );
    let worker = discovery("nested", "child", Vec::new()).worker;
    publish(&root_peer, Event::InternalWorkerRemoved { worker }).await;
    receive(&mut connection, &mut app).await;
    assert!(app.internal_workers[0].app.internal_workers.is_empty());
    assert!(app.selected_internal_worker_session_id().is_none());
    assert!(connection.internal_worker.is_none());
    assert!(contains(&app, "parent"));
}

#[tokio::test]
async fn selected_reader_rejects_root_snapshot_and_wrong_saved_identity() {
    for first in [
        snapshot(Vec::new(), "not a child"),
        selected_snapshot("wrong-id", "wrong body"),
    ] {
        let (mut connection, _root_peer) = root_connection();
        let mut app = App::new("parent".into());
        app.connected = true;
        app.handle_worker_event(snapshot(
            vec![discovery("child", "root", Vec::new())],
            "parent",
        ));
        select_next(&mut app);
        let peer = attach(&mut connection, &mut app);
        publish(&peer, first).await;
        receive(&mut connection, &mut app).await;
        assert_eq!(
            app.selected_worker_view().internal_worker_subscription,
            Some(InternalWorkerSubscriptionState::Unavailable)
        );
        assert!(!contains(app.selected_worker_view(), "wrong body"));
        assert!(contains(&app, "parent"));
        assert!(app.connected);
    }
}
