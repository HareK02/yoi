//! Connected Subject lifecycle delivery in the normal Server lib target. The
//! signed HTTP routers, Runtime/Controller, terminal Session facts and SQLite
//! routing ledger are real. Only the external model and a Runtime response-body
//! fault are substituted. Recovery uses the production callback explicitly;
//! periodic scheduling and process restart are not claimed by this suite.
use super::*;
use crate::store::WorkerLifecycleNotification;
use rusqlite::OptionalExtension;
use worker_runtime::worker_backend::RuntimeWorkerFactory;

// Public snapshots deliberately omit Controller extensions. Resolve the active
// identity through the factory, then read that exact canonical segment boundedly.
fn lifecycle_checkpoint(
    root: &std::path::Path,
    factory: &worker_runtime::worker_backend::ProfileRuntimeWorkerFactory,
    worker: &RuntimeWorkerRef,
) -> std::result::Result<Value, &'static str> {
    let worker_ref =
        worker_runtime::identity::WorkerRef::try_from(worker).map_err(|_| "invalid_worker")?;
    let retained = factory
        .retained_session_snapshot(&worker_ref)
        .map_err(|_| "active_identity_unavailable")?;
    let store = session_store::WorkerSessionStore::open_read_only(
        root.join("workers").join(&worker.worker_id).join("session"),
    )
    .map_err(|_| "canonical_store_unavailable")?;
    let (entries, _) = store
        .read_all_read_only_bounded(
            retained
                .identity
                .session_id
                .parse()
                .map_err(|_| "invalid_session")?,
            retained
                .identity
                .segment_id
                .parse()
                .map_err(|_| "invalid_segment")?,
            session_store::DEFAULT_RETAINED_SNAPSHOT_MAX_BYTES,
        )
        .map_err(|_| "canonical_segment_unavailable")?;
    entries
        .iter()
        .rev()
        .find_map(|entry| match entry {
            session_store::LogEntry::Extension {
                domain, payload, ..
            } if domain == "worker.pending_activations.v1" => Some(payload.clone()),
            _ => None,
        })
        .ok_or("checkpoint_unavailable")
}

// On assertion failure, record only fixture identities, counts and failure codes
// before ConnectedBody drops its TempDir. Never print private checkpoint bodies.
pub(super) struct LifecycleFailureFacts {
    store: Arc<SqliteWorkspaceStore>,
    factory: worker_runtime::worker_backend::ProfileRuntimeWorkerFactory,
    root: PathBuf,
    workers: Arc<Mutex<Vec<RuntimeWorkerRef>>>,
}
impl LifecycleFailureFacts {
    pub(super) fn new(f: &ConnectedBody) -> (Self, Arc<Mutex<Vec<RuntimeWorkerRef>>>) {
        let workers = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                store: f.connected.api.config_store.clone(),
                factory: f.connected.factory.clone(),
                root: f.connected.runtime_root.clone(),
                workers: workers.clone(),
            },
            workers,
        )
    }
}
impl Drop for LifecycleFailureFacts {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            return;
        }
        let rows = self.store.with_conn(|conn| {
            let mut statement = conn.prepare("SELECT s.input_event_id,d.delivery_id,json_extract(r.target_json,'$.worker.worker_id'),EXISTS(SELECT 1 FROM notification_acknowledgements a WHERE a.workspace_id=s.workspace_id AND a.delivery_id=d.delivery_id),(SELECT code FROM notification_failures f WHERE f.workspace_id=s.workspace_id AND f.delivery_id=d.delivery_id ORDER BY sequence DESC LIMIT 1) FROM notification_sources s JOIN notification_decisions d ON d.source_sequence=s.sequence LEFT JOIN notification_requests r ON r.workspace_id=s.workspace_id AND r.delivery_id=d.delivery_id WHERE s.workspace_id=?1 AND s.role='worker_lifecycle' ORDER BY s.sequence LIMIT 20")?;
            Ok(statement.query_map([TEST_WORKSPACE_ID], |r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,Option<String>>(2)?,r.get::<_,bool>(3)?,r.get::<_,Option<String>>(4)?)))?.collect::<rusqlite::Result<Vec<_>>>()?)
        });
        if let Ok(rows) = rows {
            eprintln!("LIFECYCLE_FAILURE_FACTS ledger={rows:?}");
        }
        let removals = self.store.with_conn(|conn| {
            let mut statement = conn.prepare("SELECT worker_id,state,failure_category FROM worker_removal_operations WHERE workspace_id=?1 ORDER BY created_at LIMIT 20")?;
            Ok(statement.query_map([TEST_WORKSPACE_ID], |r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,Option<String>>(2)?)))?.collect::<rusqlite::Result<Vec<_>>>()?)
        });
        if let Ok(rows) = removals {
            eprintln!("LIFECYCLE_FAILURE_FACTS removals={rows:?}");
        }
        if let Ok(workers) = self.workers.lock() {
            for worker in workers.iter() {
                match lifecycle_checkpoint(&self.root, &self.factory, worker) {
                    Ok(checkpoint) => eprintln!(
                        "LIFECYCLE_FAILURE_FACTS worker={} receipt_count={} pending_count={}",
                        worker.worker_id,
                        checkpoint["notification_receipts"]
                            .as_array()
                            .map_or(0, Vec::len),
                        checkpoint["pending_notifications"]
                            .as_array()
                            .map_or(0, Vec::len)
                    ),
                    Err(code) => eprintln!(
                        "LIFECYCLE_FAILURE_FACTS worker={} checkpoint={code}",
                        worker.worker_id
                    ),
                }
            }
        }
    }
}

async fn recover_lifecycle(f: &ConnectedBody) {
    let api = f.connected.api.clone();
    api.host_executors
        .host()
        .unwrap()
        .run(move || {
            worker_lifecycle_notifications::recover(&api);
            Ok::<(), crate::Error>(())
        })
        .await
        .unwrap();
}

fn lifecycle_sources(store: &SqliteWorkspaceStore) -> Vec<WorkerLifecycleNotification> {
    store.with_conn(|conn| {
        let rows = conn.prepare("SELECT facts_json FROM notification_sources WHERE workspace_id=?1 AND role='worker_lifecycle' ORDER BY sequence")?
            .query_map([TEST_WORKSPACE_ID], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows.into_iter().map(|row| serde_json::from_str(&row).unwrap()).collect())
    }).unwrap()
}

// Read-only canonical inspection: no source, delivery, request or ACK is seeded.
fn lifecycle_request(store: &SqliteWorkspaceStore, id: &str) -> Option<(String, String)> {
    store.with_conn(|conn| {
        Ok(conn.query_row("SELECT content,target_json FROM notification_requests WHERE workspace_id=?1 AND delivery_id=?2", rusqlite::params![TEST_WORKSPACE_ID,id], |r| Ok((r.get(0)?,r.get(1)?))).optional()?)
    }).unwrap()
}

async fn lifecycle_diagnostic(f: &ConnectedBody, id: &str) -> Value {
    let page = f
        .ok(
            "GET",
            &format!("/api/w/{TEST_WORKSPACE_ID}/notification-diagnostics?source_event_id={id}"),
            Value::Null,
        )
        .await;
    let rows = page["items"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{page}");
    assert_eq!(rows[0]["source_event_id"], id);
    assert_eq!(rows[0]["delivery_id"], id);
    assert_eq!(rows[0]["recipient_role"], "worker_lifecycle");
    assert_eq!(rows[0]["model_processing_confirmed"], false);
    rows[0].clone()
}

// Bind model observations to the exact committed input, not the next arrival on
// a fixture-wide FIFO. Replaying only through that entry excludes an older
// occurrence of the same marker and requests from other Workers/segments.
pub(super) fn lifecycle_entries(
    f: &ConnectedBody,
    worker: &RuntimeWorkerRef,
) -> (String, Vec<session_store::LogEntry>) {
    let worker_ref = worker_runtime::identity::WorkerRef::try_from(worker).unwrap();
    let retained = f
        .connected
        .factory
        .retained_session_snapshot(&worker_ref)
        .unwrap();
    let store = session_store::WorkerSessionStore::open_read_only(
        f.connected
            .runtime_root
            .join("workers")
            .join(&worker.worker_id)
            .join("session"),
    )
    .unwrap();
    let (entries, _) = store
        .read_all_read_only_bounded(
            retained.identity.session_id.parse().unwrap(),
            retained.identity.segment_id.parse().unwrap(),
            session_store::DEFAULT_RETAINED_SNAPSHOT_MAX_BYTES,
        )
        .unwrap();
    (retained.identity.segment_id, entries)
}

pub(super) struct LifecycleInputFence {
    pub(super) model_after: usize,
    segment: String,
    entries_after: usize,
}

pub(super) fn lifecycle_input_fence(
    f: &ConnectedBody,
    worker: &RuntimeWorkerRef,
) -> LifecycleInputFence {
    let (segment, entries) = lifecycle_entries(f, worker);
    LifecycleInputFence {
        model_after: f.inputs.len(),
        segment,
        entries_after: entries.len(),
    }
}

// Log commits and Controller events travel on separate broadcast lanes. Their
// arrival order is not an activation order: a TurnStart/Idle can arrive before
// its UserMessage. Use events to wake a bounded reread of the canonical range.
pub(super) async fn lifecycle_input_completed(
    f: &mut ConnectedBody,
    events: &mut tokio::sync::broadcast::Receiver<
        worker_runtime::observation::WorkerObservationEvent,
    >,
    worker: &RuntimeWorkerRef,
    marker: &str,
    fence: LifecycleInputFence,
    expected_kind: protocol::InvokeKind,
) -> String {
    tokio::time::timeout(DEADLINE, async {
        let worker_ref = worker_runtime::identity::WorkerRef::try_from(worker).unwrap();
        let mut idle = false;
        loop {
            let event = events.recv().await.expect("bounded real Runtime observation");
            if event.worker_ref != worker_ref { continue; }
            match event.payload {
                protocol::Event::Error { code, .. } => panic!("input turn failed: {code:?}"),
                protocol::Event::WorkerState { snapshot } => idle = snapshot.state == protocol::WorkerState::Idle,
                _ => {}
            }
            let (segment, entries) = lifecycle_entries(f, worker);
            assert_eq!(segment, fence.segment, "activation changed its segment");
            let position = entries.iter().enumerate().skip(fence.entries_after).find_map(|(index, entry)| {
                let matches = match entry {
                    session_store::LogEntry::AnnotatedUserInput { segments, .. } if expected_kind == protocol::InvokeKind::UserSend => segments.iter().any(|s| matches!(s, protocol::Segment::Text { content } if content.contains(marker))),
                    session_store::LogEntry::AnnotatedSystemItem { entry, .. } if expected_kind == protocol::InvokeKind::Notify => matches!(&entry.item, session_store::SystemItem::Notification { message, .. } if message.contains(marker)),
                    _ => false,
                };
                matches.then_some(index)
            });
            let Some(position) = position else { continue; };
            let trigger = entries[..position].iter().rev().find_map(|entry| match entry {
                session_store::LogEntry::Invoke { trigger, .. } => Some(*trigger),
                _ => None,
            });
            assert_eq!(trigger, Some(expected_kind));
            let completed = entries[position + 1..].iter().take_while(|entry| !matches!(entry, session_store::LogEntry::Invoke { .. }))
                .any(|entry| matches!(entry, session_store::LogEntry::RunCompleted { interrupted: false, .. }));
            if !idle || !completed { continue; }
            let mut history = session_store::collect_state(&entries[..=position]).history;
            // These scripted models emit plain assistant text, not tool calls.
            // Provider projection removes the durable assistant boundary marker.
            history.retain(|item| !matches!(item, agen::llm_client::Item::AssistantResponseBoundary { .. }));
            if let Some(input) = f.inputs.select_activation(fence.model_after, &segment, &history) {
                assert!(input.text().contains(marker));
                return input.text();
            }
        }
    }).await.expect("fresh canonical input, matching model request and completed Idle before deadline")
}

pub(super) async fn lifecycle_child_turn(
    f: &mut ConnectedBody,
    parent: &RuntimeWorkerRef,
    child: &RuntimeWorkerRef,
    marker: &str,
) {
    let mut events = f.connected.runtime.subscribe_worker_observation().unwrap();
    let fence = lifecycle_input_fence(f, child);
    let (status, result) = connected_worker_request(
        &f.connected.backend_url,
        &f.connected.identity,
        parent,
        "POST",
        &format!(
            "/api/w/{TEST_WORKSPACE_ID}/worker-control/workers/{}/{}/input",
            child.runtime_id, child.worker_id
        ),
        &json!({"content":marker}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["state"], "accepted");
    lifecycle_input_completed(
        f,
        &mut events,
        child,
        marker,
        fence,
        protocol::InvokeKind::UserSend,
    )
    .await;
    // Runtime completion is not the scanner's durable observation. Synchronize
    // the actual ordered projection, without seeding a reply or polling SQLite.
    let expected = f
        .connected
        .runtime
        .worker_detail(&worker_runtime::identity::WorkerRef::try_from(child).unwrap())
        .unwrap()
        .worker_state;
    let mut projection = f
        .connected
        .api
        .worker_projection
        .subscribe_ordered_async(100)
        .await
        .unwrap();
    let matches = |record: &crate::store::WorkerRegistryProjectionRecord| {
        record.registry.worker == *child
            && record.observation.as_ref().is_some_and(|observation| {
                observation.availability
                    == protocol::subscription::SubscriptionWorkerAvailability::Observed
                    && observation.worker.worker_state == expected
            })
    };
    if projection.take_snapshot().iter().any(&matches) {
        return;
    }
    tokio::time::timeout(DEADLINE, async {
        loop {
            if projection.recv().await.unwrap().changes.iter().any(|change|
                matches!(change, crate::store::WorkerCatalogChange::Upsert(record) if matches(record))) { break; }
        }
    }).await.expect("child completion must commit before lifecycle recovery");
}

pub(super) async fn lifecycle_body_turn(
    f: &mut ConnectedBody,
    messages: &str,
    parent: &RuntimeWorkerRef,
    marker: &str,
) -> String {
    let mut events = f.connected.runtime.subscribe_worker_observation().unwrap();
    let fence = lifecycle_input_fence(f, parent);
    let result = f
        .ok(
            "POST",
            messages,
            json!({"operation_id":marker,"text":marker}),
        )
        .await;
    assert_eq!(result["delivery"]["state"], "accepted");
    lifecycle_input_completed(
        f,
        &mut events,
        parent,
        marker,
        fence,
        protocol::InvokeKind::Notify,
    )
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn subject_successor_keeps_unknown_lifecycle_delivery_bound_to_original_recipient() {
    let lose_response = Arc::new(AtomicBool::new(true));
    let lost = lose_response.clone();
    let (attempt_tx, mut attempts) = tokio::sync::mpsc::channel(8);
    let mut f = ConnectedBody::with_model_and_runtime_layer(ManagementModel, move |router| {
        router.layer(axum::middleware::from_fn(
            move |request: axum::extract::Request, next: axum::middleware::Next| {
                let lost = lost.clone();
                let attempts = attempt_tx.clone();
                async move {
                    if !request.uri().path().ends_with("/input") {
                        return next.run(request).await;
                    }
                    let (parts, body) = request.into_parts();
                    let bytes = to_bytes(body, 2 * 1024 * 1024).await.unwrap();
                    let input: Value = serde_json::from_slice(&bytes).unwrap();
                    let notification = input["kind"] == "notify"
                        && input["content"]
                            .as_str()
                            .is_some_and(|s| s.contains("committed activity"));
                    let path = parts.uri.path().to_owned();
                    let response = next
                        .run(Request::from_parts(parts, Body::from(bytes)))
                        .await;
                    if !notification {
                        return response;
                    }
                    assert_eq!(response.status(), StatusCode::OK);
                    let (parts, body) = response.into_parts();
                    let bytes = to_bytes(body, 2 * 1024 * 1024).await.unwrap();
                    let ack: runtime_api::WorkerInputResponse =
                        serde_json::from_slice(&bytes).unwrap();
                    assert!(path.contains(&ack.ack.worker_ref.worker_id.to_string()));
                    attempts.send((path, input)).await.unwrap();
                    if lost.swap(false, Ordering::SeqCst) {
                        // The real signed handler already committed its receipt. Fail
                        // the HTTP response stream, not delivery or acknowledgement storage.
                        let broken = futures::stream::once(async {
                            Err::<axum::body::Bytes, _>(std::io::Error::new(
                                std::io::ErrorKind::ConnectionReset,
                                "injected lifecycle response loss",
                            ))
                        });
                        return Response::from_parts(parts, Body::from_stream(broken));
                    }
                    Response::from_parts(parts, Body::from(bytes))
                }
            },
        ))
    })
    .await;
    let diagnostic_workers = Arc::new(Mutex::new(Vec::new()));
    let _failure_facts = LifecycleFailureFacts {
        store: f.connected.api.config_store.clone(),
        factory: f.connected.factory.clone(),
        root: f.connected.runtime_root.clone(),
        workers: diagnostic_workers.clone(),
    };
    let subject = f.subject("unknown-lifecycle-subject").await;
    f.mutate(&subject, "/start", absent_start("unknown-parent-start"))
        .await;
    let current = f.read(&subject).await;
    let parent = RuntimeWorkerRef::new(
        CONNECTED_RUNTIME,
        current["current"]["worker_id"].as_str().unwrap(),
    );
    diagnostic_workers.lock().unwrap().push(parent.clone());
    super::super::chat_tests::adopt_chat_defaults(&f.connected.api, &f.connected.owner).await;
    let conversation = f
        .ok(
            "POST",
            &format!("/api/w/{TEST_WORKSPACE_ID}/chat/conversations"),
            json!({"operation_id":"unknown-conversation","subject_id":subject}),
        )
        .await;
    let messages = format!(
        "/api/w/{TEST_WORKSPACE_ID}/chat/conversations/{}/messages",
        conversation["id"].as_str().unwrap()
    );
    lifecycle_body_turn(&mut f, &messages, &parent, "UNKNOWN_PARENT_WARMUP").await;
    let request = CreateWorkspaceWorkerRequest {
        runtime_id: CONNECTED_RUNTIME.into(),
        display_name: "Lifecycle child".into(),
        singleton_key: None,
        profile: Some("builtin:companion".into()),
        initial_submit: vec![],
        workdir_attachments: vec![],
        feature_connections: Default::default(),
        control_operation_id: Some("unknown-lifecycle-child".into()),
        authorization: server_api::launch_policy::WorkerCreationAuthorization::Assignment {
            assignment: Some(key_assignment(&["worker.messaging"])),
        },
    };
    let (status, child) = connected_worker_request(
        &f.connected.backend_url,
        &f.connected.identity,
        &parent,
        "POST",
        &format!("/api/w/{TEST_WORKSPACE_ID}/worker-control/workers"),
        &serde_json::to_value(request).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{child}");
    let child = RuntimeWorkerRef::new(CONNECTED_RUNTIME, child["worker_id"].as_str().unwrap());
    lifecycle_child_turn(&mut f, &parent, &child, "UNKNOWN_CHILD_FIRST").await;
    recover_lifecycle(&f).await;
    assert!(
        !lose_response.load(Ordering::SeqCst),
        "transport fault reached"
    );
    let sources = lifecycle_sources(&f.connected.api.config_store);
    assert_eq!(sources.len(), 1);
    let old = sources[0].clone();
    assert_eq!(old.parent, parent);
    assert_eq!(old.child, child);
    let old_request = lifecycle_request(&f.connected.api.config_store, &old.delivery_id).unwrap();
    let target: Value = serde_json::from_str(&old_request.1).unwrap();
    assert_eq!(target["worker"]["worker_id"], parent.worker_id);
    let (path, sent) = attempts.try_recv().unwrap();
    assert!(path.contains(&parent.worker_id));
    assert_eq!(sent["submission_request_id"], old.delivery_id);
    assert_eq!(sent["content"], old_request.0);
    let diagnostic = lifecycle_diagnostic(&f, &old.delivery_id).await;
    assert_eq!(diagnostic["stage"], "acceptance_unknown");
    assert_eq!(diagnostic["acceptance_outcome_unknown"], true);
    assert_eq!(diagnostic["target_worker_id"], parent.worker_id);
    assert_eq!(diagnostic["last_failure_code"], "acceptance_unknown");
    let original_source_id = diagnostic["source_id"].clone();
    // The generated HTTP ACK omits the internal notification receipt field;
    // inspect the actual persisted Controller checkpoint, not a fixture ID set.
    let checkpoint =
        lifecycle_checkpoint(&f.connected.runtime_root, &f.connected.factory, &parent).unwrap();
    let receipts = checkpoint["notification_receipts"].as_array().unwrap();
    let receipts = receipts
        .iter()
        .filter(|r| r["notification_request_id"] == old.delivery_id)
        .collect::<Vec<_>>();
    assert_eq!(receipts.len(), 1);
    assert_eq!(
        receipts[0]["source_namespace"],
        format!("backend:{}", old.delivery_id)
    );
    let pending = checkpoint["pending_notifications"].as_array().unwrap();
    assert_eq!(
        pending
            .iter()
            .filter(|n| n["notification_request_id"] == old.delivery_id
                && n["message"] == old_request.0)
            .count(),
        1
    );
    eprintln!(
        "LIFECYCLE_UNKNOWN_FACTS actual canonical Controller receipt=1/pending=1; public diagnostics unknown with original target after real response loss"
    );
    // Notify acceptance is not a model turn: explicitly read it through chat.
    assert!(f.inputs.try_recv().is_err());
    let input = lifecycle_body_turn(&mut f, &messages, &parent, "UNKNOWN_PARENT_READ").await;
    assert!(input.contains(&old.event.event_id));
    let snapshot = f
        .connected
        .factory
        .retained_session_snapshot(&worker_runtime::identity::WorkerRef::try_from(&parent).unwrap())
        .unwrap();
    assert!(
        serde_json::to_string(&snapshot.snapshot)
            .unwrap()
            .contains(&old.event.event_id)
    );

    let released = f
        .ok(
            "POST",
            &format!("/api/w/{TEST_WORKSPACE_ID}/subjektiv/journal/release"),
            json!({"worker":parent,"operation_id":"unknown-parent-release"}),
        )
        .await;
    assert_eq!(released["state"], "disconnected");
    assert!(f.read(&subject).await["current"].is_null());
    recover_lifecycle(&f).await;
    assert_eq!(f.worker_count(), 2, "no implicit body or child start");
    assert!(attempts.try_recv().is_err());
    assert_eq!(
        lifecycle_request(&f.connected.api.config_store, &old.delivery_id).unwrap(),
        old_request
    );
    assert_eq!(
        lifecycle_diagnostic(&f, &old.delivery_id).await["acceptance_outcome_unknown"],
        true
    );

    let start = absent_start("unknown-successor-start");
    f.mutate(&subject, "/start", start.clone()).await;
    let current = f.read(&subject).await;
    let successor = RuntimeWorkerRef::new(
        CONNECTED_RUNTIME,
        current["current"]["worker_id"].as_str().unwrap(),
    );
    assert_ne!(parent, successor);
    diagnostic_workers.lock().unwrap().push(successor.clone());
    f.mutate(&subject, "/start", start).await;
    assert_eq!(f.worker_count(), 3);
    // Reopen the actual database before recovery; no fabricated delivery row.
    let reopened = SqliteWorkspaceStore::open(&f.connected.api.config.database_path).unwrap();
    assert_eq!(
        serde_json::to_value(lifecycle_sources(&reopened)).unwrap(),
        serde_json::to_value(&sources).unwrap()
    );
    assert_eq!(
        lifecycle_request(&reopened, &old.delivery_id).unwrap(),
        old_request
    );
    recover_lifecycle(&f).await;
    assert!(
        attempts.try_recv().is_err(),
        "prepared old target is not redirected"
    );
    let diagnostic = lifecycle_diagnostic(&f, &old.delivery_id).await;
    assert_eq!(diagnostic["target_worker_id"], parent.worker_id);
    assert_eq!(diagnostic["acceptance_outcome_unknown"], true);
    assert_eq!(diagnostic["last_failure_code"], "preparation_failed");
    assert_eq!(diagnostic["source_id"], original_source_id);
    assert_ne!(diagnostic["stage"], "runtime_accepted");
    assert_eq!(
        lifecycle_request(&reopened, &old.delivery_id).unwrap(),
        old_request
    );
    assert_eq!(
        serde_json::to_value(lifecycle_sources(&reopened)).unwrap(),
        serde_json::to_value(&sources).unwrap()
    );
    eprintln!(
        "LIFECYCLE_UNKNOWN_FACTS transport receipt committed then response lost; absent body did not start; P2 cannot rebind old request; original source/delivery/target and unknown retained across DB reopen"
    );

    // A genuinely new terminal keeps original spawn provenance, but an unprepared
    // delivery may resolve the currently authorized body.
    lifecycle_child_turn(&mut f, &successor, &child, "UNKNOWN_CHILD_SECOND").await;
    recover_lifecycle(&f).await;
    let next_sources = lifecycle_sources(&reopened);
    assert_eq!(next_sources.len(), 2);
    let new = &next_sources[1];
    assert_ne!(new.delivery_id, old.delivery_id);
    assert_ne!(new.event.event_id, old.event.event_id);
    assert_eq!(new.parent, parent);
    let (path, sent) = attempts.try_recv().unwrap();
    assert!(path.contains(&successor.worker_id));
    assert_eq!(sent["submission_request_id"], new.delivery_id);
    assert!(attempts.try_recv().is_err());
    let diagnostic = lifecycle_diagnostic(&f, &new.delivery_id).await;
    assert_eq!(diagnostic["stage"], "runtime_accepted");
    assert_ne!(diagnostic["source_id"], original_source_id);
    assert_eq!(diagnostic["acceptance_outcome_unknown"], false);
    assert_eq!(diagnostic["target_worker_id"], successor.worker_id);
    let input = lifecycle_body_turn(&mut f, &messages, &successor, "UNKNOWN_SUCCESSOR_READ").await;
    assert!(input.contains(&new.event.event_id));
    // Historical Subject context is not another Notify delivery. Inspect the
    // current body's actual receipts to distinguish those contracts.
    let checkpoint =
        lifecycle_checkpoint(&f.connected.runtime_root, &f.connected.factory, &successor).unwrap();
    let receipts = checkpoint["notification_receipts"].as_array().unwrap();
    assert_eq!(
        receipts
            .iter()
            .filter(|r| r["notification_request_id"] == new.delivery_id)
            .count(),
        1
    );
    assert!(
        !receipts
            .iter()
            .any(|r| r["notification_request_id"] == old.delivery_id)
    );
    let snapshot = f
        .connected
        .factory
        .retained_session_snapshot(
            &worker_runtime::identity::WorkerRef::try_from(&successor).unwrap(),
        )
        .unwrap();
    let canonical = serde_json::to_string(&snapshot.snapshot).unwrap();
    assert!(canonical.contains(&new.event.event_id));

    // Capture another real terminal while the body is stopped: retain pending
    // evidence without starting it. A later policy shrink must still block it.
    lifecycle_child_turn(&mut f, &successor, &child, "UNKNOWN_CHILD_THIRD").await;
    let current = f.read(&subject).await;
    stop_management_body(&f, &subject, current).await;
    recover_lifecycle(&f).await;
    let final_sources = lifecycle_sources(&reopened);
    assert_eq!(final_sources.len(), 3);
    let stopped = &final_sources[2];
    assert!(lifecycle_request(&reopened, &stopped.delivery_id).is_none());
    assert_eq!(
        lifecycle_diagnostic(&f, &stopped.delivery_id).await["last_failure_code"],
        "target_stopped"
    );
    assert!(attempts.try_recv().is_err());
    assert_eq!(f.worker_count(), 3);
    let runtime = f.connected.api.runtime.clone();
    let target = successor.clone();
    f.connected
        .api
        .host_executors
        .host()
        .unwrap()
        .run(move || {
            assert_eq!(runtime.worker(&target).unwrap().state, "stopped");
            Ok::<(), crate::Error>(())
        })
        .await
        .unwrap();
    super::super::chat_tests::replace_subject_policy(
        &f.connected.api,
        &f.connected.owner,
        &subject,
        key_assignment(&[]),
        key_assignment(&[]),
    )
    .await;
    recover_lifecycle(&f).await;
    assert_eq!(
        lifecycle_diagnostic(&f, &stopped.delivery_id).await["last_failure_code"],
        "binding_revoked"
    );
    assert!(lifecycle_request(&reopened, &stopped.delivery_id).is_none());
    assert!(attempts.try_recv().is_err());
    assert_eq!(
        lifecycle_request(&reopened, &old.delivery_id).unwrap(),
        old_request
    );
    let old_diagnostic = lifecycle_diagnostic(&f, &old.delivery_id).await;
    assert_eq!(old_diagnostic["acceptance_outcome_unknown"], true);
    assert_eq!(old_diagnostic["source_id"], original_source_id);
    assert_eq!(old_diagnostic["target_worker_id"], parent.worker_id);
    assert_ne!(old_diagnostic["stage"], "runtime_accepted");
    assert_eq!(
        serde_json::to_value(lifecycle_sources(&reopened)).unwrap(),
        serde_json::to_value(final_sources).unwrap()
    );
    eprintln!(
        "LIFECYCLE_UNKNOWN_FACTS new terminal accepted by P2 and read in explicit model turn; old delivery absent from P2 canonical receipts; stopped/policy-denied terminal pending without request or implicit start; old unknown never becomes ACK"
    );
}

/// Verify the positive case only: owner reauthorizes a binding which points to
/// the same live Runtime and retained Controller. This is not an attestation
/// that a newly registered endpoint owns the old filesystem or Session.
#[cfg(all(unix, feature = "postgres-catalog-validation"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn restored_pg_sender_generation_replays_once_on_same_runtime_controller() {
    use crate::worker_source::{CatalogEndpoint, OpenCatalog, PgFixture, PostgresCatalog};
    use tokio_postgres::{NoTls, config::Host};

    let mut f = ConnectedBody::with_model(ManagementModel).await;
    let subject = f.subject("lifecycle-binding-generation").await;
    f.mutate(&subject, "/start", absent_start("reauth-parent-start"))
        .await;
    let current = f.read(&subject).await;
    let parent = RuntimeWorkerRef::new(
        CONNECTED_RUNTIME,
        current["current"]["worker_id"].as_str().unwrap(),
    );
    super::super::chat_tests::adopt_chat_defaults(&f.connected.api, &f.connected.owner).await;
    let conversation = f
        .ok(
            "POST",
            &format!("/api/w/{TEST_WORKSPACE_ID}/chat/conversations"),
            json!({"operation_id":"reauth-parent-chat","subject_id":subject}),
        )
        .await;
    let messages = format!(
        "/api/w/{TEST_WORKSPACE_ID}/chat/conversations/{}/messages",
        conversation["id"].as_str().unwrap()
    );
    lifecycle_body_turn(&mut f, &messages, &parent, "REAUTH_PARENT_WARMUP").await;

    let api = &f.connected.api;
    let old = api
        .config_store
        .get_workspace_runtime_binding(TEST_WORKSPACE_ID, CONNECTED_RUNTIME)
        .unwrap()
        .unwrap();
    let material: Arc<dyn WorkspaceSigningMaterialStore> =
        Arc::new(FsWorkspaceSigningMaterialStore::new(
            workspace_signing_material_root(&api.config.database_path),
        ));
    let signer = api
        .store
        .get_workspace_signing_identity(TEST_WORKSPACE_ID)
        .unwrap()
        .unwrap();
    let actor = test_owner_actor();
    let mut pg = PgFixture::start().await;
    let config = pg.config();
    let [Host::Unix(socket)] = config.get_hosts() else {
        panic!("fixture must use a private Unix socket")
    };
    let catalog_id = Uuid::now_v7();
    let endpoint = || CatalogEndpoint {
        socket_dir: socket,
        port: config.get_ports()[0],
        database: config.get_dbname().unwrap(),
        user: config.get_user().unwrap(),
        catalog_id,
    };
    let catalog = Arc::new(
        PostgresCatalog::open(endpoint(), OpenCatalog::InitializeEmpty)
            .await
            .unwrap(),
    );
    let (db, connection) = config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    db.batch_execute("SET search_path=yoi_catalog,pg_temp")
        .await
        .unwrap();
    db.execute(
        "INSERT INTO accounts VALUES ($1,'user','lifecycle-fixture','Owner','1','1')",
        &[&actor.account_id],
    )
    .await
    .unwrap();
    db.execute(
        "INSERT INTO users VALUES ($1,$2,'lifecycle-fixture','Owner','1','1')",
        &[&actor.user_id, &actor.account_id],
    )
    .await
    .unwrap();
    db.execute(
        "INSERT INTO workspaces VALUES ($1,'Fixture','active','1','1',$2)",
        &[&old.workspace_id, &actor.account_id],
    )
    .await
    .unwrap();
    db.execute(
        "INSERT INTO workspace_signing_identities VALUES ($1,$2,$3,$4,$5,$6,'active',$7,$8,$9)",
        &[
            &signer.workspace_id,
            &signer.key_id,
            &signer.algorithm,
            &signer.public_key,
            &signer.public_key_fingerprint,
            &signer.private_material_ref,
            &signer.created_at,
            &signer.provisioned_at,
            &signer.updated_at,
        ],
    )
    .await
    .unwrap();
    db.execute("INSERT INTO workspace_runtime_bindings
        (workspace_id,runtime_id,display_name,base_url,public_key,public_key_fingerprint,binding_id,authentication_mode,created_at,updated_at)
        VALUES ($1,$2,$3,$4,$5,$6,$7,'workspace_identity',$8,$9)",
        &[&old.workspace_id,&old.runtime_id,&old.display_name,&old.base_url,&old.public_key,&old.public_key_fingerprint,
            &old.binding_id,&old.created_at,&old.updated_at]).await.unwrap();
    db.execute(
        "INSERT INTO worker_registry
        (workspace_id,runtime_id,worker_id,display_name,retention_state,created_at,updated_at)
        VALUES ($1,$2,$3,'Parent','normal','1','1')",
        &[&old.workspace_id, &old.runtime_id, &parent.worker_id],
    )
    .await
    .unwrap();
    db.execute("INSERT INTO worker_control_grants
        (workspace_id,grant_id,controller_runtime_id,controller_worker_id,subject_runtime_id,subject_worker_id,
         relation,origin,permissions_json,operation_id,created_at)
        VALUES ($1,'fixture-grant',$2,$3,$2,'fixture-child','spawned','worker_spawn','[\"observe\"]','fixture-op','1')",
        &[&old.workspace_id,&old.runtime_id,&parent.worker_id]).await.unwrap();
    let notice = catalog
        .capture_lifecycle_event(
            &old.workspace_id,
            "fixture-grant",
            &crate::store::WorkerLifecycleEvent {
                event_id: "run:fixture:terminal".into(),
                occurred_at: "2026-12-28T12:00:00Z".into(),
                outcome: crate::store::WorkerLifecycleOutcome::Completed,
                session_entry_ref: Some("fixture".into()),
                run_id: None,
            },
        )
        .await
        .unwrap();
    let target = crate::store::TicketWorkerNotificationTarget {
        worker: parent.clone(),
        authentication_binding_id: old.binding_id.clone(),
    };
    let body = catalog
        .prepare_lifecycle_delivery(&old, &notice, "REAUTH_ACCEPTANCE_TEST", &target)
        .await
        .unwrap()
        .unwrap();
    let observe =
        || lifecycle_checkpoint(&f.connected.runtime_root, &f.connected.factory, &parent).unwrap();
    let send = async |catalog: Arc<PostgresCatalog>,
                      binding: WorkspaceRuntimeBinding,
                      id: String,
                      content: String| {
        let mut remote = remote_runtime_config_from_binding(&binding).unwrap();
        remote.strict_public_egress = false;
        remote.workspace_authorization =
            Some(crate::hosts::WorkspaceRuntimeAuthorization::postgres(
                catalog,
                material.clone(),
                f.connected.backend_url.clone(),
                binding,
            ));
        RemoteWorkerRuntime::new(
            remote,
            TEST_WORKSPACE_ID.into(),
            f.connected.backend_url.clone(),
        )
        .unwrap()
        .test_notify_postgres(parent.worker_id.clone(), id, content)
        .await
    };
    let before = observe()["next_activation_sequence"].as_u64().unwrap();
    // The old sender gets an acceptance, but dies before saving its PG ACK.
    (send(
        catalog.clone(),
        old.clone(),
        notice.delivery_id.clone(),
        body.clone(),
    )
    .await)
        .unwrap();
    let accepted = observe();
    assert_eq!(
        accepted["next_activation_sequence"].as_u64(),
        Some(before + 1)
    );
    assert_eq!(
        accepted["notification_receipts"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| r["notification_request_id"] == notice.delivery_id
                && r["source_namespace"] == format!("backend:{}", notice.delivery_id))
            .count(),
        1
    );
    // Admit the legacy trust through the real PG reauthorization CAS. The
    // isolated Runtime fixture itself remains on the exact same Session root.
    db.execute(
        "INSERT INTO legacy_workspace_runtime_bindings (workspace_id,runtime_id) VALUES ($1,$2)",
        &[&old.workspace_id, &old.runtime_id],
    )
    .await
    .unwrap();
    let mut proposed = old.clone();
    proposed.public_key = RuntimeIdentityMaterial::generate(CONNECTED_RUNTIME)
        .unwrap()
        .public_key;
    proposed.public_key_fingerprint.clear();
    let replacement = catalog
        .replace_imported_runtime_key(proposed, &old.binding_id, &actor, material.as_ref())
        .await
        .unwrap();
    assert_ne!(old.binding_id, replacement.binding_id);
    drop(catalog);
    drop(db);
    driver.abort();
    pg.restart().await;
    let catalog = Arc::new(
        PostgresCatalog::open(endpoint(), OpenCatalog::Existing)
            .await
            .unwrap(),
    );
    assert_eq!(
        catalog
            .pending_lifecycle_deliveries(&replacement, 10)
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(
        send(
            catalog.clone(),
            old.clone(),
            notice.delivery_id.clone(),
            body.clone()
        )
        .await
        .is_err()
    );
    let (db, connection) = config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    let request = db.query_one(
        "SELECT r.content,r.target_json,a.delivery_id IS NOT NULL
         FROM yoi_catalog.worker_lifecycle_notification_requests r
         LEFT JOIN yoi_catalog.worker_lifecycle_notification_acknowledgements a USING(workspace_id,delivery_id)
         WHERE r.workspace_id=$1 AND r.delivery_id=$2", &[&replacement.workspace_id,&notice.delivery_id],
    ).await.unwrap();
    let saved_body: String = request.get(0);
    let saved_target: crate::store::TicketWorkerNotificationTarget =
        serde_json::from_str(request.get::<_, &str>(1)).unwrap();
    assert_eq!(saved_body, body);
    assert_eq!(saved_target, target);
    assert!(!request.get::<_, bool>(2));
    drop(db);
    driver.abort();
    // Test-only retransmit. Do NOT modify the pinned request or enable this
    // branch for production until store continuity and receipt retention are proven.
    (send(
        catalog.clone(),
        replacement.clone(),
        notice.delivery_id.clone(),
        saved_body,
    )
    .await)
        .unwrap();
    assert_eq!(
        observe()["next_activation_sequence"].as_u64(),
        Some(before + 1)
    );
    assert_eq!(
        observe()["notification_receipts"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| r["notification_request_id"] == notice.delivery_id)
            .count(),
        1
    );
    // Same route can accept a distinct delivery rather than returning a canned ACK.
    let control_id = format!("{}-control", notice.delivery_id);
    send(catalog, replacement, control_id, body).await.unwrap();
    assert_eq!(
        observe()["next_activation_sequence"].as_u64(),
        Some(before + 2)
    );
    pg.stop();
}
