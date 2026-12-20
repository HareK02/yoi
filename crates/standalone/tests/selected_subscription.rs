//! Real Host, Controller, SubWorkerSpawn, projection and in-process connector.
//! Only the model stream is scripted; storage and Session membership are production paths.
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use agen::llm_client::{
    client::LlmClient,
    error::ClientError,
    event::{Event as LlmEvent, StopReason},
    types::{Item, Request},
};
use async_trait::async_trait;
use client::{Client, transport::in_process::Socket};
use futures::{Stream, stream};
use protocol::{CompletionKind, Event, Method};
use standalone::{StandaloneHost, StandaloneLaunchConfig};
use tokio::sync::{Notify, Semaphore};

#[derive(Clone)]
struct SelectedSessionModel {
    spawned: Arc<AtomicBool>,
    child_started: Arc<Notify>,
    release_child: Arc<Semaphore>,
}

#[async_trait]
impl LlmClient for SelectedSessionModel {
    fn clone_boxed(&self) -> Box<dyn LlmClient> {
        Box::new(self.clone())
    }

    async fn stream(
        &self,
        request: Request,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<LlmEvent, ClientError>> + Send>>, ClientError>
    {
        let child = request
            .items
            .iter()
            .filter_map(Item::as_text)
            .any(|text| text == "child-only-input");
        let events = if child {
            self.child_started.notify_one();
            self.release_child.acquire().await.unwrap().forget();
            prose("child-only-reply")
        } else if !self.spawned.swap(true, Ordering::SeqCst) {
            vec![
                LlmEvent::tool_use_start(0, "spawn-child", "SubWorkerSpawn"),
                LlmEvent::tool_input_delta(
                    0,
                    r#"{"name":"display-child","task":"child-only-input","scope":[{"target":".","permission":"read"}]}"#,
                ),
                LlmEvent::tool_use_stop(0),
            ]
        } else {
            prose("parent-only-reply")
        };
        Ok(Box::pin(stream::iter(events.into_iter().map(Ok))))
    }
}

fn prose(text: &str) -> Vec<LlmEvent> {
    vec![
        LlmEvent::text_block_start(0),
        LlmEvent::text_delta(0, text),
        LlmEvent::text_block_stop(0, Some(StopReason::EndTurn)),
    ]
}

async fn next(client: &mut Client<Socket>) -> Event {
    tokio::time::timeout(Duration::from_secs(10), client.next_event())
        .await
        .expect("protocol event deadline")
        .expect("protocol decode")
        .expect("protocol remains open")
}

async fn root_snapshot(client: &mut Client<Socket>) -> Vec<protocol::InternalWorkerSnapshot> {
    loop {
        if let Event::Snapshot {
            internal_workers, ..
        } = next(client).await
        {
            return internal_workers;
        }
    }
}

async fn selected_snapshot(
    client: &mut Client<Socket>,
    id: &str,
) -> protocol::InternalWorkerSnapshot {
    match next(client).await {
        Event::InternalWorkerSnapshot { snapshot } => {
            assert_eq!(snapshot.worker.session_id, id);
            assert!(snapshot.session.is_some());
            snapshot
        }
        other => panic!("selected initial snapshot expected, got {other:?}"),
    }
}

async fn expect_readonly_close(client: &mut Client<Socket>, method: Method) {
    client.send(&method).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(event) = client.next_event().await.unwrap() {
            assert!(!matches!(event, Event::Completions { .. }));
        }
    })
    .await
    .expect("selected method must close its read-only transport");
}

fn assert_discovery_only(event: &Event) {
    match event {
        Event::InternalWorkerSnapshot { snapshot } => {
            assert!(snapshot.session.is_none());
            assert!(snapshot.in_flight.is_empty());
            for child in &snapshot.internal_workers {
                assert!(child.session.is_none());
            }
        }
        Event::InternalWorker { event, .. } => {
            assert!(!matches!(
                **event,
                Event::TextDelta { .. }
                    | Event::UserMessage { .. }
                    | Event::SessionEntryCommitted { .. }
            ));
            assert_discovery_only(event);
        }
        _ => {}
    }
}

#[tokio::test]
async fn actual_host_selects_session_without_parent_body_or_control_and_reconnects() {
    let temp = tempfile::tempdir().unwrap();
    let model = SelectedSessionModel {
        spawned: Arc::new(AtomicBool::new(false)),
        child_started: Arc::new(Notify::new()),
        release_child: Arc::new(Semaphore::new(0)),
    };
    let launch = StandaloneLaunchConfig::new(
        temp.path(),
        temp.path().join("state"),
        manifest::ProfileSelector::Default,
        format!("selected-session-{}", uuid::Uuid::now_v7()),
    )
    .resolve()
    .unwrap();
    let host = StandaloneHost::start_with_model_client(launch, model.clone())
        .await
        .unwrap();
    assert!(host.connect_internal_worker("not-visible-session").is_err());
    let mut root = host.connect();
    root.send(&Method::submit_text(
        protocol::new_submission_request_id(),
        "parent-only-input",
    ))
    .await
    .unwrap();
    loop {
        let event = next(&mut root).await;
        assert_discovery_only(&event);
        if matches!(event, Event::RunEnd { .. }) {
            break;
        }
    }
    tokio::time::timeout(Duration::from_secs(10), model.child_started.notified())
        .await
        .expect("real child must enter the model stream");

    let mut root_reconnected = host.connect();
    let discovery = root_snapshot(&mut root_reconnected).await;
    assert_eq!(discovery.len(), 1);
    let child = &discovery[0];
    assert_eq!(child.worker.name, "display-child");
    assert!(child.session.is_none());
    assert!(child.in_flight.is_empty());
    let id = &child.worker.session_id;
    assert!(
        host.connect_internal_worker("display-child").is_err(),
        "names are not selectors"
    );

    let mut selected = host.connect_internal_worker(id).unwrap();
    let snapshot = selected_snapshot(&mut selected, id).await;
    let body = serde_json::to_string(&snapshot.session).unwrap();
    assert!(!body.contains("parent-only-input"));
    assert!(!body.contains("parent-only-reply"));
    if !body.contains("child-only-input") {
        // Entering the model proves the child's local commit, not that the parent
        // publisher has applied it. Observe the matching live commit if it was
        // after the selected snapshot's publication boundary.
        loop {
            let event = next(&mut selected).await;
            let payload = serde_json::to_string(&event).unwrap();
            assert!(!payload.contains("parent-only-input"));
            assert!(!payload.contains("parent-only-reply"));
            if let Event::UserMessage {
                entry_id: Some(_), ..
            } = event
            {
                assert!(payload.contains("child-only-input"));
                break;
            }
        }
    }

    let mut other_view = host.connect_internal_worker(id).unwrap();
    let snapshot = selected_snapshot(&mut other_view, id).await;
    let body = serde_json::to_string(&snapshot.session).unwrap();
    assert!(body.contains("child-only-input"));
    assert!(!body.contains("parent-only-input"));
    assert!(!body.contains("parent-only-reply"));
    expect_readonly_close(
        &mut other_view,
        Method::Shutdown {
            command: protocol::WorkerCommandEnvelope::new(17),
        },
    )
    .await;
    model.release_child.add_permits(1);
    let mut saw_child_reply = false;
    let mut saw_child_commit = false;
    let mut saw_child_idle = false;
    while !(saw_child_reply && saw_child_commit && saw_child_idle) {
        let event = next(&mut selected).await;
        assert!(
            !serde_json::to_string(&event)
                .unwrap()
                .contains("parent-only-reply")
        );
        match event {
            Event::TextDelta { text } => {
                assert_eq!(text, "child-only-reply");
                saw_child_reply = true;
            }
            Event::SessionEntryCommitted { entry } => {
                saw_child_commit |= serde_json::to_string(&entry)
                    .unwrap()
                    .contains("child-only-reply");
            }
            Event::WorkerState { snapshot } => {
                saw_child_idle |= snapshot.catalog_status() == protocol::WorkerStatus::Idle;
            }
            _ => {}
        }
    }
    assert!(
        saw_child_reply,
        "another selected connection closing must not unsubscribe this one"
    );

    let mut selected_again = host.connect_internal_worker(id).unwrap();
    let snapshot = selected_snapshot(&mut selected_again, id).await;
    assert!(
        serde_json::to_string(&snapshot.session)
            .unwrap()
            .contains("child-only-reply")
    );
    let completion = Method::ListCompletions {
        kind: CompletionKind::File,
        prefix: String::new(),
        request_id: Some("root-only".into()),
        context: None,
    };
    expect_readonly_close(&mut selected_again, completion.clone()).await;
    root_reconnected.send(&completion).await.unwrap();
    loop {
        let event = next(&mut root_reconnected).await;
        assert_discovery_only(&event);
        assert!(!matches!(event, Event::TextDelta { ref text } if text == "child-only-reply"));
        if matches!(event, Event::Completions { request_id: Some(ref request_id), .. } if request_id == "root-only")
        {
            break;
        }
    }
    host.shutdown().await.unwrap();
}
