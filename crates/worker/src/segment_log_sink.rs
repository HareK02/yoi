//! Worker-side session-log mirror + broadcast.
//!
//! Owns the in-memory `Vec<LogEntry>` mirror that backs `Event::Snapshot`
//! delivery to newly connected clients and the
//! `broadcast::Sender<LogEntry>` that fans out per-entry commits to
//! existing subscribers. Disk writes remain the responsibility of the
//! Worker (which still owns the `Store` handle); the sink stays focused on
//! the wire-side fan-out.
//!
//! Atomicity contract:
//!
//! 1. Worker writes the entry to disk via the `Store`.
//! 2. Worker calls [`SegmentLogSink::publish`] which acquires the mirror
//!    mutex, pushes the entry, and fires `broadcast::send` — all under
//!    the same critical section.
//!
//! [`SegmentLogSink::subscribe_with_snapshot`] takes the same mutex,
//! so the `(snapshot, receiver)` pair returned to a connecting client
//! splits the entry sequence cleanly: every entry shows up in exactly
//! one of `snapshot` or on `receiver`.
//!
//! Disk-write failures short-circuit before `publish`, so a failed
//! entry never appears in the mirror or on the broadcast.

use std::sync::{Arc, Mutex as StdMutex, OnceLock};

use protocol::{AlertPosition, Event, SessionSnapshotEntryData};
use session_store::LogEntry;
use tokio::sync::broadcast;

/// Broadcast capacity for the live receiver. Slow subscribers that
/// fall behind will see `RecvError::Lagged` and are expected to drop
/// the connection so that the next reconnect's `subscribe_with_snapshot`
/// re-seeds the prefix.
const BROADCAST_CAPACITY: usize = 256;

/// In-memory mirror + broadcast fan-out for the active session log.
///
/// Clone is cheap (`Arc` clone) — the Worker hands one to the IPC layer
/// for read-only `subscribe_with_snapshot` access and keeps one for
/// its own write path.
#[derive(Clone)]
pub struct SegmentLogSink {
    inner: Arc<SinkInner>,
}

struct SinkInner {
    /// Full session log mirror in commit order. Reset on session swap
    /// (compaction / fork) via [`SegmentLogSink::reset_with_initial`].
    mirror: StdMutex<Mirror>,
    /// Broadcast channel for live entry updates. The same `Sender`
    /// survives session swaps so existing subscribers keep their
    /// receiver — they observe the swap as a freshly broadcast
    /// `LogEntry::AnnotatedSegmentStart` and reset their view accordingly.
    session_entry_tx: broadcast::Sender<LogEntry>,
    internal_protocol_tx: OnceLock<broadcast::Sender<Event>>,
}

struct Mirror {
    entries: Vec<LogEntry>,
    alert_position: AlertPosition,
}

impl Mirror {
    fn new(entries: Vec<LogEntry>) -> Self {
        let alert_position = latest_alert_position(&entries).unwrap_or(AlertPosition::Start);
        Self {
            entries,
            alert_position,
        }
    }
}

// Use the public projection so private reasoning/response boundaries cannot become
// anchors. Results/accounting update existing rows, and non-error Run lifecycle
// transitions have no conversation row of their own.
fn latest_alert_position(entries: &[LogEntry]) -> Option<AlertPosition> {
    session_store::public_snapshot::project_current_session_snapshot(entries)
        .entries
        .into_iter()
        .rev()
        .find_map(|entry| match entry.data {
            SessionSnapshotEntryData::ToolCall { call_id, .. } => {
                Some(AlertPosition::AfterToolCall { call_id })
            }
            SessionSnapshotEntryData::ToolResult { .. }
            | SessionSnapshotEntryData::Invoke { .. }
            | SessionSnapshotEntryData::Usage { .. }
            | SessionSnapshotEntryData::RunStats { .. }
            | SessionSnapshotEntryData::RunYielded { .. }
            | SessionSnapshotEntryData::RunResumed { .. }
            | SessionSnapshotEntryData::RunCompleted { .. }
            | SessionSnapshotEntryData::RunCancelled => None,
            _ => Some(AlertPosition::AfterEntry {
                entry_id: entry.entry_id,
            }),
        })
}

impl SegmentLogSink {
    /// Create a fresh sink with an empty mirror. Used before any entry
    /// has been written (deferred SegmentStart) or as a placeholder in
    /// tests.
    pub fn new() -> Self {
        let (session_entry_tx, _) = broadcast::channel(BROADCAST_CAPACITY);
        Self {
            inner: Arc::new(SinkInner {
                mirror: StdMutex::new(Mirror::new(Vec::new())),
                session_entry_tx,
                internal_protocol_tx: OnceLock::new(),
            }),
        }
    }

    /// Create a sink seeded with a prefix of entries already on disk.
    /// Used by restore / fork-at-restore code paths that materialise
    /// the existing log before the sink starts taking new commits.
    pub fn with_initial(entries: Vec<LogEntry>) -> Self {
        let (session_entry_tx, _) = broadcast::channel(BROADCAST_CAPACITY);
        Self {
            inner: Arc::new(SinkInner {
                mirror: StdMutex::new(Mirror::new(entries)),
                session_entry_tx,
                internal_protocol_tx: OnceLock::new(),
            }),
        }
    }

    /// Bind the internal Controller's ordered protocol stream before the first
    /// run. Unlike root transports, its parent's child publisher does not
    /// consume a separate log receiver. Do not replay the retained prefix.
    pub(crate) fn attach_internal_protocol(&self, tx: broadcast::Sender<Event>) {
        assert!(self.inner.internal_protocol_tx.set(tx).is_ok());
    }

    // Called with the mirror locked, after the committed entry is visible.
    fn broadcast_entry(&self, entry: LogEntry) {
        if let Some(tx) = self.inner.internal_protocol_tx.get()
            && let Some(event) = crate::ipc::protocol_session::live_log_entry_event(entry.clone())
        {
            let _ = tx.send(event);
        }
        let _ = self.inner.session_entry_tx.send(entry);
    }

    /// Push `entry` to the mirror; selectively broadcast it.
    ///
    /// MUST be called only after the Worker has successfully persisted the
    /// entry to the underlying `Store` — disk write is the gate. Failed
    /// disk writes must not call `publish`.
    ///
    /// Live broadcast fires for committed session-log entries that
    /// socket clients must see in log order:
    ///   - `LogEntry::AnnotatedSegmentStart` → `Event::SegmentRotated` on the wire.
    ///   - `LogEntry::AnnotatedUserInput`    → `Event::UserMessage`.
    ///   - `LogEntry::AnnotatedSystemItem`   → `Event::SystemItem`.
    ///   - assistant/tool commits            → `Event::SessionEntryCommitted`.
    ///   - `LogEntry::Invoke`       → `Event::InvokeStart`.
    /// Operational checkpoints remain mirror-only. Assistant/tool streaming
    /// events are still the in-flight authority; the committed-entry event adds
    /// the durable stable identity needed to reconcile retained history.
    pub fn publish(&self, entry: LogEntry) {
        let mut mirror = self
            .inner
            .mirror
            .lock()
            .expect("session log mirror mutex poisoned");
        if let Some(position) = latest_alert_position(std::slice::from_ref(&entry)) {
            mirror.alert_position = position;
        }
        mirror.entries.push(entry.clone());
        if Self::is_live_relevant(&entry) {
            // SendError means there are zero subscribers; harmless. The
            // mirror lock is held across `send` so subscribers cannot
            // observe an inconsistent (snapshot, receiver) pair.
            self.broadcast_entry(entry);
        }
    }

    /// `true` for entry kinds that the IPC layer forwards to clients
    /// as a typed live event.
    fn is_live_relevant(entry: &LogEntry) -> bool {
        if matches!(entry, LogEntry::Extension { domain, .. } if domain == crate::configuration::APPLIED_DOMAIN)
        {
            return true;
        }
        matches!(
            entry,
            LogEntry::AnnotatedSegmentStart { .. }
                | LogEntry::AnnotatedUserInput { .. }
                | LogEntry::AnnotatedAssistantItem { .. }
                | LogEntry::AnnotatedToolResult { .. }
                | LogEntry::ToolResultCorrected { .. }
                | LogEntry::AnnotatedSystemItem { .. }
                | LogEntry::Invoke { .. }
                | LogEntry::LlmUsage { .. }
                | LogEntry::RunYielded { .. }
                | LogEntry::RunResumed { .. }
                | LogEntry::RunCancelled { .. }
                | LogEntry::RunErrored { .. }
        )
    }

    /// Atomically swap the mirror to `[initial]` and broadcast the new
    /// session-start entry. Used during compaction / fork: the new
    /// `LogEntry::AnnotatedSegmentStart` is the first entry of the replacement
    /// session, and existing subscribers transition by replaying it
    /// like any other live entry.
    ///
    /// Existing snapshot prefixes seen by old subscribers stay valid
    /// for the prior session; the new `SegmentStart` on the broadcast
    /// is the signal to reset their derived view.
    pub fn reset_with_initial(&self, initial: LogEntry) {
        let mut mirror = self
            .inner
            .mirror
            .lock()
            .expect("session log mirror mutex poisoned");
        *mirror = Mirror::new(vec![initial.clone()]);
        self.broadcast_entry(initial);
    }

    /// Atomically swap the mirror to the supplied replacement-session prefix
    /// and broadcast the first entry as the live rotation signal. Entries after
    /// the first are already reflected in reconnect snapshots but are not
    /// broadcast live; this is intended for non-live extension state that must
    /// share the new segment prefix with SegmentStart.
    pub fn reset_with_initial_entries(&self, entries: Vec<LogEntry>) {
        let first = entries.first().cloned();
        let mut mirror = self
            .inner
            .mirror
            .lock()
            .expect("session log mirror mutex poisoned");
        *mirror = Mirror::new(entries);
        if let Some(initial) = first {
            self.broadcast_entry(initial);
        }
    }

    /// Replace the mirror with the supplied prefix without broadcasting.
    ///
    /// Used by restore paths that load a session's complete log into
    /// the mirror before any subscriber is connected. Callers that need
    /// to notify existing subscribers should use [`Self::reset_with_initial`].
    pub fn replace_silent(&self, entries: Vec<LogEntry>) {
        let mut mirror = self
            .inner
            .mirror
            .lock()
            .expect("session log mirror mutex poisoned");
        *mirror = Mirror::new(entries);
    }

    /// Truncate the mirror without broadcasting.
    pub fn truncate_silent(&self, entries_len: usize) {
        let mut mirror = self
            .inner
            .mirror
            .lock()
            .expect("session log mirror mutex poisoned");
        mirror.entries.truncate(entries_len);
        mirror.alert_position =
            latest_alert_position(&mirror.entries).unwrap_or(AlertPosition::Start);
    }

    /// Atomically read the current mirror and subscribe to subsequent
    /// commits. The returned snapshot and receiver split the entry
    /// timeline into a duplicate-free, gap-free prefix/suffix pair.
    pub fn subscribe_with_snapshot(&self) -> (Vec<LogEntry>, broadcast::Receiver<LogEntry>) {
        let mirror = self
            .inner
            .mirror
            .lock()
            .expect("session log mirror mutex poisoned");
        let snapshot = mirror.entries.clone();
        let rx = self.inner.session_entry_tx.subscribe();
        (snapshot, rx)
    }

    pub(crate) fn alert_position(&self) -> AlertPosition {
        self.inner
            .mirror
            .lock()
            .expect("session log mirror mutex poisoned")
            .alert_position
            .clone()
    }

    /// Current entry count. Useful for tests / diagnostics.
    pub fn len(&self) -> usize {
        self.inner
            .mirror
            .lock()
            .expect("session log mirror mutex poisoned")
            .entries
            .len()
    }

    /// Whether the mirror is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl Default for SegmentLogSink {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agen::llm_client::RequestConfig;
    use session_store::segment_log::now_millis;

    fn session_start() -> LogEntry {
        LogEntry::AnnotatedSegmentStart {
            ts: now_millis(),
            session_id: uuid::Uuid::nil(),
            system_prompt: None,
            config: RequestConfig::default(),
            history: vec![],
            forked_from: None,
            compacted_from: None,
        }
    }

    fn turn_end(n: usize) -> LogEntry {
        LogEntry::TurnEnd {
            ts: now_millis(),
            turn_count: n,
        }
    }

    fn user_input(text: &str) -> LogEntry {
        LogEntry::AnnotatedUserInput {
            ts: now_millis(),
            extensions: vec![],
            history: vec![crate::session_history::test_logged_history_entry(
                agen::Item::user_message(text),
            )],
            segments: vec![protocol::Segment::Text {
                content: text.to_owned(),
            }],
        }
    }

    #[test]
    fn alert_anchor_tracks_visible_rows_not_reasoning_results_or_accounting() {
        let sink = SegmentLogSink::new();
        assert_eq!(sink.alert_position(), AlertPosition::Start);
        sink.publish(session_start());
        assert_eq!(sink.alert_position(), AlertPosition::Start);
        let user = user_input("hello");
        sink.publish(user.clone());
        let expected = latest_alert_position(&[user.clone()]).unwrap();
        assert_eq!(sink.alert_position(), expected);
        sink.publish(turn_end(1));
        sink.publish(LogEntry::Invoke {
            ts: 2,
            trigger: protocol::InvokeKind::UserSend,
        });
        sink.publish(LogEntry::AnnotatedAssistantItem {
            ts: 3,
            entry: crate::session_history::test_logged_history_entry(
                session_store::LoggedItem::Reasoning {
                    text: "private".into(),
                    summary: vec![],
                    encrypted_content: None,
                    signature: None,
                },
            ),
        });
        assert_eq!(sink.alert_position(), expected);
        let tool = LogEntry::AnnotatedAssistantItem {
            ts: 4,
            entry: crate::session_history::test_logged_history_entry(agen::Item::tool_call(
                "call-1", "Read", "{}",
            )),
        };
        sink.publish(tool.clone());
        assert_eq!(
            sink.alert_position(),
            AlertPosition::AfterToolCall {
                call_id: "call-1".into()
            }
        );
        sink.publish(user_input("newer row"));
        let newer = sink.alert_position();
        sink.publish(LogEntry::AnnotatedToolResult {
            ts: 5,
            entry: crate::session_history::test_logged_history_entry(agen::Item::tool_result(
                "call-1", "done",
            )),
        });
        sink.publish(LogEntry::RunCompleted {
            ts: 6,
            entry_id: Some(session_store::LoggedSessionHistoryEntryId::new()),
            result: agen::EngineResult::Finished,
            interrupted: false,
            active_run_turn_count: Some(1),
        });
        assert_eq!(sink.alert_position(), newer);
        sink.replace_silent(vec![session_start(), user.clone(), tool]);
        assert_eq!(
            sink.alert_position(),
            AlertPosition::AfterToolCall {
                call_id: "call-1".into()
            }
        );
        sink.truncate_silent(2);
        assert_eq!(sink.alert_position(), expected);
        sink.reset_with_initial(session_start());
        assert_eq!(sink.alert_position(), AlertPosition::Start);
        sink.reset_with_initial_entries(vec![session_start(), user]);
        assert_eq!(sink.alert_position(), expected);
    }

    #[test]
    fn publish_then_subscribe_returns_history_in_snapshot() {
        let sink = SegmentLogSink::new();
        sink.publish(session_start());
        sink.publish(turn_end(1));

        let (snapshot, mut rx) = sink.subscribe_with_snapshot();
        assert_eq!(snapshot.len(), 2);
        assert!(matches!(
            snapshot[0],
            LogEntry::AnnotatedSegmentStart { .. }
        ));
        assert!(matches!(
            snapshot[1],
            LogEntry::TurnEnd { turn_count: 1, .. }
        ));
        assert!(rx.try_recv().is_err());
    }

    fn notification_entry(text: &str) -> LogEntry {
        LogEntry::AnnotatedSystemItem {
            ts: now_millis(),
            entry: crate::session_history::test_logged_system_entry(
                session_store::SystemItem::Notification {
                    message: text.to_owned(),
                    body: format!("[Notification] {text}"),
                    prompt_provenance: None,
                },
            ),
            extensions: Vec::new(),
        }
    }

    #[test]
    fn subscribe_then_publish_delivers_only_live_relevant_entries() {
        let sink = SegmentLogSink::new();
        sink.publish(session_start());

        let (snapshot, mut rx) = sink.subscribe_with_snapshot();
        assert_eq!(snapshot.len(), 1);

        // TurnEnd is mirror-only — no live broadcast.
        sink.publish(turn_end(1));
        assert!(rx.try_recv().is_err(), "TurnEnd must not be broadcast live");

        // UserInput is live-relevant because it is the persisted source
        // for Event::UserMessage.
        sink.publish(user_input("hi from log"));
        match rx.try_recv() {
            Ok(LogEntry::AnnotatedUserInput { segments, .. }) => {
                assert_eq!(segments.len(), 1);
            }
            other => panic!("expected UserInput, got {other:?}"),
        }

        // SystemItem is live-relevant.
        sink.publish(notification_entry("hi"));
        match rx.try_recv() {
            Ok(LogEntry::AnnotatedSystemItem { .. }) => {}
            other => panic!("expected SystemItem, got {other:?}"),
        }

        // Durable logical-Run transitions share the committed-entry lane.
        sink.publish(LogEntry::RunResumed {
            ts: now_millis(),
            entry_id: None,
            source: protocol::RunResumeSource::Compaction,
            active_run_turn_count: 1,
        });
        assert!(matches!(rx.try_recv(), Ok(LogEntry::RunResumed { .. })));

        // Mirror still grew with all entries (snapshot completeness).
        let (after_snapshot, _) = sink.subscribe_with_snapshot();
        assert_eq!(after_snapshot.len(), 5);
    }

    #[test]
    fn snapshot_and_live_never_overlap() {
        let sink = SegmentLogSink::new();
        sink.publish(session_start());
        let (snapshot, mut rx) = sink.subscribe_with_snapshot();
        sink.publish(notification_entry("post-snapshot"));

        assert_eq!(snapshot.len(), 1);
        match rx.try_recv() {
            Ok(LogEntry::AnnotatedSystemItem { .. }) => {}
            other => panic!("unexpected: {other:?}"),
        }
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn persisted_usage_is_split_once_between_snapshot_and_live_even_with_equal_timestamps() {
        let sink = SegmentLogSink::new();
        sink.publish(LogEntry::Invoke {
            ts: 100,
            trigger: protocol::InvokeKind::UserSend,
        });
        let usage = LogEntry::LlmUsage {
            ts: 200,
            history_len: 2,
            input_total_tokens: 2000,
            cache_read_tokens: 1000,
            cache_write_tokens: 0,
            output_tokens: 100,
        };
        sink.publish(usage.clone());
        let (snapshot, mut rx) = sink.subscribe_with_snapshot();
        assert_eq!(
            snapshot
                .iter()
                .filter(|e| matches!(e, LogEntry::LlmUsage { .. }))
                .count(),
            1
        );
        assert!(rx.try_recv().is_err());
        sink.publish(usage);
        let event =
            crate::ipc::protocol_session::live_log_entry_event(rx.try_recv().unwrap()).unwrap();
        assert!(matches!(
            event,
            protocol::Event::Usage {
                timestamp_ms: Some(200),
                input_tokens: Some(2000),
                ..
            }
        ));
        assert!(rx.try_recv().is_err());
        let (reconnected, mut next_rx) = sink.subscribe_with_snapshot();
        assert_eq!(
            reconnected
                .iter()
                .filter(|e| matches!(e, LogEntry::LlmUsage { .. }))
                .count(),
            2
        );
        assert!(next_rx.try_recv().is_err());
    }

    #[test]
    fn reset_with_initial_clears_and_broadcasts() {
        let sink = SegmentLogSink::new();
        sink.publish(session_start());
        sink.publish(turn_end(1));

        let (_pre_snapshot, mut rx) = sink.subscribe_with_snapshot();
        sink.reset_with_initial(session_start());

        match rx.try_recv() {
            Ok(LogEntry::AnnotatedSegmentStart { .. }) => {}
            other => panic!("expected SegmentStart broadcast, got {other:?}"),
        }

        let (post_snapshot, _) = sink.subscribe_with_snapshot();
        assert_eq!(post_snapshot.len(), 1);
        assert!(matches!(
            post_snapshot[0],
            LogEntry::AnnotatedSegmentStart { .. }
        ));
    }

    #[test]
    fn replace_silent_does_not_broadcast() {
        let sink = SegmentLogSink::new();
        sink.publish(session_start());
        let (_pre_snapshot, mut rx) = sink.subscribe_with_snapshot();

        sink.replace_silent(vec![session_start(), turn_end(1)]);

        // No broadcast fired.
        assert!(rx.try_recv().is_err());
        let (post_snapshot, _) = sink.subscribe_with_snapshot();
        assert_eq!(post_snapshot.len(), 2);
    }

    #[test]
    fn with_initial_seeds_the_mirror() {
        let sink = SegmentLogSink::with_initial(vec![session_start(), turn_end(1)]);
        let (snapshot, _) = sink.subscribe_with_snapshot();
        assert_eq!(snapshot.len(), 2);
    }
}
