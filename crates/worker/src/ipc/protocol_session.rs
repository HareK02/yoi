use protocol::{Alert, Event, Method};
use session_store::LogEntry;
use tokio::sync::broadcast;

use crate::controller::WorkerHandle;

/// Live channels and initial replay data for a Worker protocol session.
///
/// This is intentionally transport-agnostic: Unix JSONL sockets and Runtime
/// WebSocket transports should subscribe through this helper so they cannot
/// drift on which Worker/log events make up the protocol stream.
pub struct WorkerProtocolSessionStreams {
    pub snapshot_event: Event,
    pub alert_snapshot: Vec<Alert>,
    pub log_entries: broadcast::Receiver<LogEntry>,
    pub events: broadcast::Receiver<Event>,
}

fn subscribe_before_snapshot<Subscription, Snapshot>(
    subscribe: impl FnOnce() -> Subscription,
    snapshot: impl FnOnce() -> Snapshot,
) -> (Snapshot, Subscription) {
    // Subscription must exist before any snapshot field is read. A concurrent
    // state update can then appear in both lanes, but it can never be absent
    // from both the snapshot and the queued live stream.
    let subscription = subscribe();
    let snapshot = snapshot();
    (snapshot, subscription)
}

pub fn subscribe_worker_protocol_session(handle: &WorkerHandle) -> WorkerProtocolSessionStreams {
    let ((snapshot_event, log_entries), (alert_snapshot, events)) = subscribe_before_snapshot(
        || handle.alerter.subscribe_with_deferred_snapshot(),
        || handle.snapshot_event_with_entry_subscription(),
    );
    WorkerProtocolSessionStreams {
        snapshot_event,
        alert_snapshot: alert_snapshot(),
        log_entries,
        events,
    }
}

/// Strip conversation bodies recursively while retaining discovery and availability.
/// Raw registry snapshots must remain full: they attest the published stream and
/// are also used for retained-session restore, not just transport delivery.
pub fn internal_worker_discovery_snapshot(
    mut snapshot: protocol::InternalWorkerSnapshot,
) -> protocol::InternalWorkerSnapshot {
    snapshot.session = None;
    snapshot.in_flight = Default::default();
    snapshot.internal_workers =
        discovery_descendants(snapshot.internal_workers, &snapshot.worker.session_id);
    snapshot
}

fn discovery_descendants(
    descendants: Vec<protocol::InternalWorkerSnapshot>,
    parent_session_id: &str,
) -> Vec<protocol::InternalWorkerSnapshot> {
    descendants
        .into_iter()
        .map(|mut snapshot| {
            snapshot.worker.parent_session_id = Some(parent_session_id.to_owned());
            internal_worker_discovery_snapshot(snapshot)
        })
        .collect()
}

fn selected_internal_worker_snapshot(mut snapshot: protocol::InternalWorkerSnapshot) -> Event {
    snapshot.internal_workers =
        discovery_descendants(snapshot.internal_workers, &snapshot.worker.session_id);
    Event::InternalWorkerSnapshot { snapshot }
}

fn find_internal_worker_snapshot(
    snapshots: Vec<protocol::InternalWorkerSnapshot>,
    session_id: &str,
) -> Option<protocol::InternalWorkerSnapshot> {
    for snapshot in snapshots {
        if snapshot.worker.session_id == session_id {
            return Some(snapshot);
        }
        let descendants = snapshot
            .internal_workers
            .into_iter()
            .map(|mut child| {
                child.worker.parent_session_id = Some(snapshot.worker.session_id.clone());
                child
            })
            .collect();
        if let Some(found) = find_internal_worker_snapshot(descendants, session_id) {
            return Some(found);
        }
    }
    None
}

/// Project a full, atomically paired root snapshot for one transport selector.
/// Membership is resolved from that published tree, never a display name or a
/// newer live child registry. Missing sessions do not fall back to the parent.
pub fn project_worker_protocol_snapshot(
    event: Event,
    internal_session_id: Option<&str>,
) -> Result<Event, String> {
    match event {
        Event::Snapshot {
            session,
            greeting,
            state,
            in_flight,
            internal_workers,
            sub_worker_restore_diagnostics,
        } => {
            if let Some(id) = internal_session_id {
                let selected = find_internal_worker_snapshot(internal_workers, id)
                    .ok_or_else(|| "Internal Worker Session is unavailable".to_owned())?;
                if selected.session.is_none() {
                    return Err("Internal Worker Session body is unavailable".to_owned());
                }
                Ok(selected_internal_worker_snapshot(selected))
            } else {
                Ok(Event::Snapshot {
                    session,
                    greeting,
                    state,
                    in_flight,
                    internal_workers: internal_workers
                        .into_iter()
                        .map(internal_worker_discovery_snapshot)
                        .collect(),
                    sub_worker_restore_diagnostics,
                })
            }
        }
        Event::InternalWorkerSnapshot { snapshot } => {
            if let Some(id) = internal_session_id {
                let selected = find_internal_worker_snapshot(vec![snapshot], id)
                    .ok_or_else(|| "Internal Worker Session is unavailable".to_owned())?;
                if selected.session.is_none() {
                    return Err("Internal Worker Session body is unavailable".to_owned());
                }
                Ok(selected_internal_worker_snapshot(selected))
            } else {
                Ok(Event::InternalWorkerSnapshot {
                    snapshot: internal_worker_discovery_snapshot(snapshot),
                })
            }
        }
        _ => Err("Expected a Worker protocol snapshot".to_owned()),
    }
}

fn qualify_internal_worker_event(worker: &protocol::InternalWorkerRef, event: Event) -> Event {
    match event {
        Event::InternalWorker {
            worker: mut child,
            event,
        } => {
            child.parent_session_id = Some(worker.session_id.clone());
            Event::InternalWorker {
                worker: child,
                event,
            }
        }
        Event::InternalWorkerSnapshot { mut snapshot } => {
            if snapshot.worker.session_id == worker.session_id {
                snapshot.worker = worker.clone();
            } else {
                snapshot.worker.parent_session_id = Some(worker.session_id.clone());
            }
            Event::InternalWorkerSnapshot { snapshot }
        }
        event => event,
    }
}

fn project_internal_worker_discovery_event(
    worker: protocol::InternalWorkerRef,
    event: Event,
) -> Option<Event> {
    let event = match qualify_internal_worker_event(&worker, event) {
        Event::Snapshot {
            greeting,
            state,
            internal_workers,
            sub_worker_restore_diagnostics,
            ..
        } => {
            return Some(Event::InternalWorkerSnapshot {
                snapshot: protocol::InternalWorkerSnapshot {
                    worker: worker.clone(),
                    session: None,
                    greeting: Some(greeting),
                    status: state.catalog_status(),
                    state: Some(state),
                    error: None,
                    in_flight: Default::default(),
                    internal_workers: discovery_descendants(internal_workers, &worker.session_id),
                    sub_worker_restore_diagnostics,
                },
            });
        }
        Event::InternalWorkerSnapshot { mut snapshot } => {
            if snapshot.worker.session_id == worker.session_id {
                snapshot.worker = worker.clone();
            }
            Event::InternalWorkerSnapshot {
                snapshot: internal_worker_discovery_snapshot(snapshot),
            }
        }
        Event::InternalWorker { worker, event } => {
            project_internal_worker_discovery_event(worker, *event)?
        }
        event @ (Event::WorkerState { .. }
        | Event::ContextUsage { .. }
        | Event::Error { .. }
        | Event::Shutdown
        | Event::InternalWorkerObservationUnavailable { .. }
        | Event::InternalWorkerRemoved { .. }) => event,
        _ => return None,
    };
    Some(Event::InternalWorker {
        worker,
        event: Box::new(event),
    })
}

/// Per-connection selection fence derived from the atomically paired full tree.
/// Pure event projection cannot recognize an ancestor fence by selected ID alone.
/// Transports keep this small ancestry binding, not a second conversation cache;
/// a fenced selection must reconnect rather than consume queued descendant events.
pub struct WorkerProtocolProjection {
    internal_session_id: Option<String>,
    ancestry: Vec<String>,
    terminal: bool,
}

impl WorkerProtocolProjection {
    pub fn new(
        snapshot: Event,
        internal_session_id: Option<&str>,
    ) -> Result<(Self, Event), String> {
        fn path(
            snapshots: &[protocol::InternalWorkerSnapshot],
            selected: &str,
            ancestors: &mut Vec<String>,
        ) -> bool {
            for snapshot in snapshots {
                ancestors.push(snapshot.worker.session_id.clone());
                if snapshot.worker.session_id == selected
                    || path(&snapshot.internal_workers, selected, ancestors)
                {
                    return true;
                }
                ancestors.pop();
            }
            false
        }
        let mut ancestry = Vec::new();
        if let Some(id) = internal_session_id {
            let found = match &snapshot {
                Event::Snapshot {
                    internal_workers, ..
                } => path(internal_workers, id, &mut ancestry),
                Event::InternalWorkerSnapshot { snapshot } => {
                    path(std::slice::from_ref(snapshot), id, &mut ancestry)
                }
                _ => false,
            };
            if !found {
                return Err("Internal Worker Session is unavailable".to_owned());
            }
        }
        let projected = project_worker_protocol_snapshot(snapshot, internal_session_id)?;
        Ok((
            Self {
                internal_session_id: internal_session_id.map(str::to_owned),
                ancestry,
                terminal: false,
            },
            projected,
        ))
    }

    pub fn is_terminal(&self) -> bool {
        self.terminal
    }

    pub fn project_event(&mut self, event: Event) -> Option<Event> {
        if self.terminal {
            return None;
        }
        fn fences(event: &Event, ancestry: &[String]) -> bool {
            match event {
                Event::Shutdown => true,
                Event::InternalWorkerRemoved { worker }
                | Event::InternalWorkerObservationUnavailable { worker } => {
                    ancestry.contains(&worker.session_id)
                }
                Event::InternalWorker { worker, event }
                    if ancestry.contains(&worker.session_id) =>
                {
                    fences(event, ancestry)
                }
                _ => false,
            }
        }
        if self.internal_session_id.is_some() && fences(&event, &self.ancestry) {
            self.terminal = true;
            return Some(Event::Shutdown);
        }
        let projected = project_worker_protocol_event(event, self.internal_session_id.as_deref());
        if matches!(projected, Some(Event::Shutdown)) {
            self.terminal = true;
        }
        projected
    }
}

/// Select one conversation from the ordered parent stream. Child wrappers are
/// unwrapped only at the selected Session; descendants remain discovery-only.
/// The initial selector must first be checked against a full paired snapshot.
pub fn project_worker_protocol_event(
    event: Event,
    internal_session_id: Option<&str>,
) -> Option<Event> {
    match (event, internal_session_id) {
        (Event::InternalWorker { worker, event }, Some(id)) => {
            let event = qualify_internal_worker_event(&worker, *event);
            if worker.session_id == id {
                match event {
                    Event::InternalWorkerSnapshot { snapshot }
                        if snapshot.worker.session_id == id =>
                    {
                        Some(selected_internal_worker_snapshot(snapshot))
                    }
                    event => project_worker_protocol_event(event, None),
                }
            } else {
                project_worker_protocol_event(event, Some(id))
            }
        }
        (Event::InternalWorkerSnapshot { snapshot }, Some(id)) => {
            find_internal_worker_snapshot(vec![snapshot], id).map(selected_internal_worker_snapshot)
        }
        (Event::InternalWorker { worker, event }, None) => {
            project_internal_worker_discovery_event(worker, *event)
        }
        (event @ Event::Snapshot { .. }, selector)
        | (event @ Event::InternalWorkerSnapshot { .. }, selector) => {
            project_worker_protocol_snapshot(event, selector).ok()
        }
        (Event::InternalWorkerObservationUnavailable { worker }, Some(id))
            if worker.session_id == id =>
        {
            Some(Event::InternalWorkerObservationUnavailable { worker })
        }
        (Event::InternalWorkerRemoved { worker }, Some(id)) if worker.session_id == id => {
            Some(Event::InternalWorkerRemoved { worker })
        }
        (event, None) => Some(event),
        (_, Some(_)) => None,
    }
}

pub fn live_log_entry_event(entry: LogEntry) -> Option<Event> {
    match entry {
        entry @ LogEntry::AnnotatedSegmentStart { .. } => {
            let session =
                session_store::public_snapshot::project_current_session_snapshot(&[entry]);
            Some(Event::SegmentRotated { session })
        }
        LogEntry::AnnotatedUserInput {
            ts,
            segments,
            history,
            extensions,
        } => {
            let projected = session_store::public_snapshot::project_current_session_snapshot(&[
                LogEntry::AnnotatedUserInput {
                    ts,
                    segments: segments.clone(),
                    history,
                    extensions,
                },
            ]);
            let entry_id = projected
                .entries
                .iter()
                .find(|entry| {
                    matches!(
                        entry.data,
                        protocol::SessionSnapshotEntryData::UserInput { .. }
                    )
                })
                .map(|entry| entry.entry_id.clone());
            Some(Event::UserMessage { entry_id, segments })
        }
        LogEntry::Extension {
            ts,
            domain,
            payload,
        } if domain == crate::configuration::APPLIED_DOMAIN => {
            let entry = LogEntry::Extension {
                ts,
                domain,
                payload,
            };
            session_store::public_snapshot::project_current_session_snapshot(&[entry])
                .entries
                .pop()
                .map(|entry| Event::SessionEntryCommitted { entry })
        }
        entry @ (LogEntry::AnnotatedAssistantItem { .. }
        | LogEntry::AnnotatedToolResult { .. }
        | LogEntry::ToolResultCorrected { .. }
        | LogEntry::RunYielded { .. }
        | LogEntry::RunResumed { .. }
        | LogEntry::RunCancelled { .. }
        | LogEntry::RunErrored { .. }) => {
            let mut projected =
                session_store::public_snapshot::project_current_session_snapshot(&[entry]);
            projected
                .entries
                .pop()
                .map(|entry| Event::SessionEntryCommitted { entry })
        }
        LogEntry::AnnotatedSystemItem { entry, .. } => {
            let entry_id = Some(entry.metadata.entry_id.0.clone());
            let value = serde_json::to_value(entry.public_item())
                .expect("public system input is serializable");
            Some(Event::SystemItem {
                entry_id,
                item: value,
            })
        }
        LogEntry::Invoke { ts, trigger } => Some(Event::InvokeStart {
            kind: trigger,
            timestamp_ms: Some(ts),
        }),
        LogEntry::LlmUsage {
            ts,
            input_total_tokens,
            cache_read_tokens,
            output_tokens,
            ..
        } => Some(Event::Usage {
            timestamp_ms: Some(ts),
            input_tokens: Some(input_total_tokens),
            cache_read_input_tokens: Some(cache_read_tokens),
            output_tokens: Some(output_tokens),
        }),
        other => {
            // `SegmentLogSink::is_live_relevant` keeps non-live-relevant
            // variants off the broadcast lane; reaching here means the two are
            // out of sync and we silently dropped a wire event. Log so a future
            // regression surfaces instead of vanishing.
            tracing::error!(
                entry_kind = ?std::mem::discriminant(&other),
                "session-log broadcast emitted a non-live-relevant entry; sink filter and protocol dispatch are out of sync"
            );
            None
        }
    }
}

/// Dispatch a client Method that has same-connection response semantics.
///
/// Methods returning `Some(Event)` are handled by the protocol session and must
/// be written back only to the requesting transport. Other methods are sent to
/// the Worker controller and their results appear through the normal protocol
/// event/log streams.
pub async fn dispatch_worker_protocol_method(
    handle: &WorkerHandle,
    method: Method,
) -> Option<Event> {
    match method {
        Method::ListCompletions {
            request_id,
            kind,
            prefix,
            context,
        } => {
            let entries = handle
                .completion_entries(kind, &prefix, context.as_ref())
                .await;
            Some(Event::Completions {
                request_id,
                kind,
                prefix,
                context,
                entries,
            })
        }
        method => {
            let _ = handle.send(method).await;
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use session_store::Store;

    use crate::segment_log_sink::SegmentLogSink;
    use crate::worker::{LogWriterHandle, SegmentState};

    fn committed_entry(event: Event) -> protocol::SessionSnapshotEntry {
        match event {
            Event::SessionEntryCommitted { entry } => entry,
            other => panic!("expected SessionEntryCommitted, got {other:?}"),
        }
    }

    #[test]
    fn subscribe_snapshot_overlap_retains_source_sequences_and_finished_identity() {
        let owner = crate::shared_state::WorkerStateOwner::new(
            "subscribe-test".into(),
            session_store::new_segment_id(),
            String::new(),
            protocol::Greeting {
                worker_name: "subscribe-test".into(),
                cwd: String::new(),
                provider: String::new(),
                model: String::new(),
                scope_summary: String::new(),
                tools: Vec::new(),
                context_window: 0,
                context_tokens: 0,
                reasoning: None,
                context_usage: None,
            },
        );
        let (events, _) = broadcast::channel(4);
        let (snapshot, mut receiver) = subscribe_before_snapshot(
            || events.subscribe(),
            || {
                let running = owner.transition(protocol::WorkerState::Busy(
                    protocol::WorkerBusyState::Run(protocol::WorkerRunState::Running),
                ));
                events
                    .send(Event::WorkerState { snapshot: running })
                    .unwrap();
                let finished = owner.finish_submission_run(
                    protocol::WorkerState::Idle,
                    "finished-during-snapshot".into(),
                );
                events
                    .send(Event::WorkerState { snapshot: finished })
                    .unwrap();
                owner.snapshot()
            },
        );
        assert_eq!(snapshot.state_sequence, 2);
        assert_eq!(snapshot.last_command_id, 0);
        assert_eq!(
            snapshot.last_finished_submission_request_id.as_deref(),
            Some("finished-during-snapshot")
        );
        let Event::WorkerState { snapshot: older } = receiver.try_recv().unwrap() else {
            panic!("expected Running");
        };
        assert_eq!(older.state_sequence, 1);
        assert!(
            older.state_sequence < snapshot.state_sequence,
            "queued old state is identifiable without reusing command IDs"
        );
        assert_eq!(older.last_command_id, snapshot.last_command_id);
        assert_eq!(older.last_finished_submission_request_id, None);
        let Event::WorkerState {
            snapshot: duplicate,
        } = receiver.try_recv().unwrap()
        else {
            panic!("expected completed snapshot");
        };
        assert_eq!(
            duplicate, snapshot,
            "snapshot/live overlap preserves exact source sequence and content"
        );
    }

    #[test]
    fn context_publication_between_subscription_and_snapshot_cannot_be_missed() {
        let (events, _) = broadcast::channel(4);
        let context_tokens = std::cell::Cell::new(20_u64);

        let (snapshot_tokens, mut receiver) = subscribe_before_snapshot(
            || events.subscribe(),
            || {
                context_tokens.set(25);
                events
                    .send(Event::ContextUsage {
                        usage: Some(protocol::ContextUsage {
                            tokens: 25,
                            source: protocol::ContextTokenSource::Estimated,
                        }),
                    })
                    .unwrap();
                context_tokens.get()
            },
        );

        assert_eq!(snapshot_tokens, 25);
        assert!(matches!(
            receiver.try_recv(),
            Ok(Event::ContextUsage {
                usage: Some(protocol::ContextUsage { tokens: 25, .. })
            })
        ));
    }

    #[test]
    fn persisted_run_transitions_keep_identity_across_live_and_snapshot_projection() {
        let temp = tempfile::tempdir().unwrap();
        let store = session_store::FsStore::new(temp.path()).unwrap();
        let session_id = session_store::new_session_id();
        let segment_id = session_store::new_segment_id();
        let start = LogEntry::AnnotatedSegmentStart {
            ts: 1,
            session_id,
            system_prompt: None,
            config: agen::llm_client::RequestConfig::default(),
            history: Vec::new(),
            forked_from: None,
            compacted_from: None,
        };
        store
            .create_segment(session_id, segment_id, std::slice::from_ref(&start))
            .unwrap();
        let sink = SegmentLogSink::with_initial(vec![start]);
        let writer = LogWriterHandle {
            store: store.clone(),
            state: SegmentState::new(session_id, segment_id, 1),
            sink: sink.clone(),
            in_flight: None,
        };
        let (_, mut receiver) = sink.subscribe_with_snapshot();
        let transitions = [
            LogEntry::RunYielded {
                ts: 10,
                entry_id: None,
                reason: protocol::RunYieldReason::Compaction,
                active_run_turn_count: 2,
            },
            LogEntry::RunResumed {
                ts: 10,
                entry_id: None,
                source: protocol::RunResumeSource::Compaction,
                active_run_turn_count: 2,
            },
            LogEntry::RunErrored {
                ts: 10,
                entry_id: None,
                interrupted: false,
                message: "same compaction failure".into(),
                failure: Some(protocol::RunFailureKind::Compaction),
            },
            LogEntry::RunErrored {
                ts: 10,
                entry_id: None,
                interrupted: false,
                message: "same compaction failure".into(),
                failure: Some(protocol::RunFailureKind::Compaction),
            },
            LogEntry::RunCancelled {
                ts: 10,
                entry_id: None,
            },
        ];

        let mut live_ids = Vec::new();
        for transition in transitions {
            writer.append_entry(transition).unwrap();
            let committed = receiver.try_recv().expect("committed transition broadcast");
            live_ids.push(
                committed_entry(live_log_entry_event(committed).expect("live projection")).entry_id,
            );
        }
        assert_eq!(
            live_ids
                .iter()
                .collect::<std::collections::HashSet<_>>()
                .len(),
            5
        );

        let (mirror, _) = sink.subscribe_with_snapshot();
        let snapshot = session_store::public_snapshot::project_current_session_snapshot(&mirror);
        let snapshot_ids: Vec<_> = snapshot
            .entries
            .iter()
            .filter(|entry| {
                matches!(
                    entry.data,
                    protocol::SessionSnapshotEntryData::RunYielded { .. }
                        | protocol::SessionSnapshotEntryData::RunResumed { .. }
                        | protocol::SessionSnapshotEntryData::RunError { .. }
                        | protocol::SessionSnapshotEntryData::RunCancelled
                )
            })
            .map(|entry| entry.entry_id.clone())
            .collect();
        assert_eq!(snapshot_ids, live_ids);

        let persisted = store.read_all(session_id, segment_id).unwrap();
        let persisted_snapshot =
            session_store::public_snapshot::project_current_session_snapshot(&persisted);
        let persisted_ids: Vec<_> = persisted_snapshot
            .entries
            .iter()
            .filter(|entry| snapshot_ids.contains(&entry.entry_id))
            .map(|entry| entry.entry_id.clone())
            .collect();
        assert_eq!(persisted_ids, live_ids);
    }

    #[test]
    fn durable_run_transition_maps_to_session_entry_committed() {
        let event = live_log_entry_event(LogEntry::RunYielded {
            ts: 42,
            entry_id: Some(session_store::LoggedSessionHistoryEntryId::new()),
            reason: protocol::RunYieldReason::Compaction,
            active_run_turn_count: 3,
        })
        .expect("RunYielded must be live-relevant");

        match event {
            Event::SessionEntryCommitted { entry } => {
                assert_eq!(entry.timestamp, 42);
                assert!(matches!(
                    entry.data,
                    protocol::SessionSnapshotEntryData::RunYielded {
                        reason: protocol::RunYieldReason::Compaction,
                        active_run_turn_count: 3,
                    }
                ));
            }
            other => panic!("expected SessionEntryCommitted, got {other:?}"),
        }
    }

    #[test]
    fn system_item_log_entry_keeps_identity_in_live_event() {
        let entry_id = session_store::LoggedSessionHistoryEntryId::new();
        let mut input =
            crate::feature::builtin::memory::resident_summary_input("refresh".into(), None)
                .unwrap();
        input.metadata.entry_id = entry_id.clone();
        let event = live_log_entry_event(LogEntry::AnnotatedSystemItem {
            ts: session_store::segment_log::now_millis(),
            entry: input,
            extensions: Vec::new(),
        })
        .expect("SystemItem must be live-relevant");

        match event {
            Event::SystemItem {
                entry_id: live_entry_id,
                item,
            } => {
                assert_eq!(live_entry_id.as_deref(), Some(entry_id.0.as_str()));
                assert_eq!(item["kind"], "resident_summary_refresh");
            }
            other => panic!("expected SystemItem, got {other:?}"),
        }
    }

    #[test]
    fn live_and_snapshot_system_projection_exclude_private_feature_fields() {
        let provenance = session_store::PromptRenderProvenance {
            workspace_id: Some("private-workspace".into()),
            source_digest: "private-source".into(),
            projection_digest: "private-projection".into(),
            logical_name: "private-template".into(),
        };
        let items = [
            crate::feature::builtin::memory::subject_behavior_input(
                "displayed context".into(),
                "private-raw-behavior".into(),
                Some(provenance.clone()),
            )
            .unwrap(),
            crate::feature::builtin::memory::resident_summary_input(
                "displayed reference".into(),
                Some(provenance),
            )
            .unwrap(),
        ];
        for input in items {
            let entry = LogEntry::AnnotatedSystemItem {
                ts: 7,
                entry: input,
                extensions: vec![],
            };
            let persisted: LogEntry =
                serde_json::from_slice(&serde_json::to_vec(&entry).unwrap()).unwrap();
            let snapshot = session_store::public_snapshot::project_current_session_snapshot(&[
                persisted.clone(),
            ]);
            let Event::SystemItem {
                entry_id,
                item: live,
            } = live_log_entry_event(persisted).unwrap()
            else {
                panic!("expected live system input");
            };
            let snapshot_entry = &snapshot.entries[0];
            assert_eq!(entry_id.as_deref(), Some(snapshot_entry.entry_id.as_str()));
            let protocol::SessionSnapshotEntryData::SystemItem {
                data: Some(saved),
                content,
                ..
            } = &snapshot_entry.data
            else {
                panic!("expected canonical public system input");
            };
            assert_eq!(&live, saved);
            let public: session_store::PublicSystemItem =
                serde_json::from_value(live.clone()).unwrap();
            assert_eq!(&public.body, content);
            assert!(matches!(
                public.presentation,
                session_store::PublicSystemPresentation::Context
            ));
            let encoded = serde_json::to_string(&snapshot).unwrap();
            assert!(!encoded.contains("private-"));
            assert!(live.get("prompt_provenance").is_none());
            assert!(live.get("snapshot").is_none());
            assert!(live.get("behavior_md").is_none());
        }
    }

    #[test]
    fn user_input_log_entry_maps_to_user_message_event() {
        let segments = vec![protocol::Segment::text("hello from log")];
        let event = live_log_entry_event(LogEntry::AnnotatedUserInput {
            ts: session_store::segment_log::now_millis(),
            extensions: vec![],
            history: vec![crate::session_history::test_logged_history_entry(
                agen::Item::user_message("hello from log"),
            )],
            segments: segments.clone(),
        })
        .expect("UserInput must be live-relevant");

        match event {
            Event::UserMessage {
                segments: echoed, ..
            } => assert_eq!(echoed, segments),
            other => panic!("expected UserMessage, got {other:?}"),
        }
    }
}

#[cfg(test)]
#[path = "protocol_projection_tests.rs"]
mod protocol_projection_tests;
