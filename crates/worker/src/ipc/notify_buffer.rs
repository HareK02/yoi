//! Pending-notify buffer for `Method::Notify` and `Method::WorkerEvent`.
//!
//! Entries are queued here by the Controller (on receipt of the
//! corresponding IPC method) and drained by
//! `WorkerInterceptor::pending_history_appends`, which the Engine calls
//! at the head of each turn loop iteration. The drain renders each
//! pending entry into a typed `SystemItem` (with the `notify_wrapper`
//! prompt applied), commits a `LogEntry::AnnotatedSystemItem` per entry through
//! the session-log sink, and returns the corresponding
//! `Item::system_message`s for the worker to append to its
//! persistent history.
//!
//! This is the **single lane** for "system messages produced by Worker
//! state that should land in the next LLM request": Notify,
//! agent-visible WorkerEvent variants, and any future typed system reminder
//! insertion all ride this queue.
//! Per `tickets/notify-history-persist.md` and `AGENTS.md` (LLM
//! context processing principles), there is **no** "transient, history-skipping"
//! lane — everything injected into a request is also committed to
//! history so any LLM reaction has a visible trigger across turns,
//! resume, and compaction, and so the Anthropic prompt cache prefix
//! stays stable across requests.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use crate::worker::NotificationCommitIdentity;
use protocol::WorkerEvent;
use session_store::{LoggedSessionHistoryOrigin, SystemItem};

use crate::prompt::catalog::{CatalogError, PromptCatalog};

/// One pending entry awaiting drain into the next LLM request.
///
/// The buffer keeps the raw input shape so the drain step can decide
/// the right `SystemItem` kind (and apply `notify_wrapper` to the
/// rendered body) at the moment of commit, when the prompt catalog
/// is available.
#[derive(Debug, Clone)]
pub enum PendingNotify {
    Notify {
        message: String,
        notification_commit: Option<NotificationCommitIdentity>,
        history_provenance: Option<LoggedSessionHistoryOrigin>,
    },
    WorkerEvent {
        event: WorkerEvent,
    },
}

impl PendingNotify {
    pub(crate) fn notification_commit(&self) -> Option<&NotificationCommitIdentity> {
        match self {
            PendingNotify::Notify {
                notification_commit,
                ..
            } => notification_commit.as_ref(),
            PendingNotify::WorkerEvent { .. } => None,
        }
    }

    pub(crate) fn history_provenance(&self) -> Option<LoggedSessionHistoryOrigin> {
        match self {
            PendingNotify::Notify {
                history_provenance, ..
            } => history_provenance.clone(),
            PendingNotify::WorkerEvent { .. } => None,
        }
    }
}

/// Shared, mutex-guarded buffer of pending entries.
///
/// Cloned between the Worker (producer) and WorkerInterceptor (consumer).
#[derive(Clone, Default)]
pub struct NotifyBuffer {
    inner: Arc<Mutex<VecDeque<PendingNotify>>>,
    wake: Arc<tokio::sync::Notify>,
    admission: Arc<std::sync::OnceLock<Arc<crate::subject_release::MutationAuthority>>>,
}

impl NotifyBuffer {
    pub(crate) fn bind_mutation_authority(
        &self,
        authority: Arc<crate::subject_release::MutationAuthority>,
    ) {
        let _ = self.admission.set(authority);
    }
    pub fn new() -> Self {
        Self::default()
    }

    /// Push a notify entry onto the queue. If the queue is full, the
    /// oldest entry is dropped and a `tracing::warn` is emitted — the
    /// caller should never hit this in normal operation.
    pub fn push_notify(&self, message: String) {
        self.push_entry(PendingNotify::Notify {
            message,
            notification_commit: None,
            history_provenance: None,
        });
    }

    /// Acquire release admission *before* moving pending entries to activating.
    /// A rejected push after that move would leave receipts with no runnable
    /// buffer entry. Serialize the move and enqueue across all producers so
    /// later batches cannot overtake the FIFO head. Drains release the buffer
    /// lock before committing to pending state.
    pub(crate) fn stage_notifications<St: session_store::Store + Clone>(
        &self,
        pending: &crate::worker::PendingSubmissionHandle<St>,
    ) -> usize {
        let Ok(_admission) = self.admission.get().map(|a| a.enter()).transpose() else {
            return 0;
        };
        let mut queue = self.inner.lock().expect("notify buffer poisoned");
        let batch = pending.prepare_notification_batch();
        let count = batch.len();
        queue.extend(
            batch
                .into_iter()
                .map(|(notification, identity)| PendingNotify::Notify {
                    message: notification.message,
                    notification_commit: Some(identity),
                    history_provenance: Some(notification.provenance),
                }),
        );
        drop(queue);
        if count > 0 {
            self.wake.notify_one();
        }
        count
    }

    pub fn push_durable_notify(
        &self,
        message: String,
        history_provenance: LoggedSessionHistoryOrigin,
        identity: NotificationCommitIdentity,
    ) {
        self.push_entry(PendingNotify::Notify {
            message,
            notification_commit: Some(identity),
            history_provenance: Some(history_provenance),
        });
    }

    /// Push a typed worker-event entry onto the queue.
    pub fn push_worker_event(&self, event: WorkerEvent) {
        self.push_entry(PendingNotify::WorkerEvent { event });
    }

    fn push_entry(&self, entry: PendingNotify) {
        let _admission = match self
            .admission
            .get()
            .map(|authority| authority.enter())
            .transpose()
        {
            Ok(lease) => lease,
            Err(error) => {
                tracing::warn!(%error, "notification rejected by Subject release fence");
                return;
            }
        };
        self.inner
            .lock()
            .expect("notify buffer poisoned")
            .push_back(entry);
        self.wake.notify_one();
    }

    /// Wait until a producer adds work outside the controller method channel.
    pub async fn notified(&self) {
        self.wake.notified().await;
    }

    /// Remove and return all pending entries in FIFO order.
    pub fn drain(&self) -> Vec<PendingNotify> {
        let mut q = self.inner.lock().expect("notify buffer poisoned");
        q.drain(..).collect()
    }

    /// Restore a failed drain ahead of entries queued concurrently while the
    /// consumer was rendering. FIFO order is preserved.
    pub(crate) fn requeue_front(&self, entries: Vec<PendingNotify>) {
        let mut q = self.inner.lock().expect("notify buffer poisoned");
        for entry in entries.into_iter().rev() {
            q.push_front(entry);
        }
        drop(q);
        self.wake.notify_one();
    }

    /// Whether an undrained notification remains.
    pub fn has_notification_pending(&self) -> bool {
        self.inner
            .lock()
            .expect("notify buffer poisoned")
            .iter()
            .any(|entry| matches!(entry, PendingNotify::Notify { .. }))
    }

    /// Number of pending entries. Primarily for tests.
    pub fn len(&self) -> usize {
        self.inner.lock().expect("notify buffer poisoned").len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Render one pending entry into a typed `SystemItem`. The
/// `notify_wrapper` prompt produces the LLM-context body for both
/// `Notify` (raw message) and `WorkerEvent` (rendered event line).
#[cfg(test)]
pub(crate) fn build_system_item(
    entry: &PendingNotify,
    prompts: &PromptCatalog,
) -> Result<SystemItem, CatalogError> {
    build_system_item_with_provenance(entry, prompts, None)
}

pub(crate) fn build_system_item_with_provenance(
    entry: &PendingNotify,
    prompts: &PromptCatalog,
    prompt_provenance: Option<session_store::PromptRenderProvenance>,
) -> Result<SystemItem, CatalogError> {
    match entry {
        PendingNotify::Notify { message, .. } => {
            let body = prompts.notify_wrapper(message)?;
            Ok(SystemItem::Notification {
                message: message.clone(),
                body,
                prompt_provenance,
            })
        }
        PendingNotify::WorkerEvent { event } => {
            let rendered = session_store::render_worker_event(event);
            let body = prompts.notify_wrapper(&rendered)?;
            Ok(SystemItem::WorkerEvent {
                event: event.clone(),
                body,
                prompt_provenance,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_then_drain_preserves_order() {
        let buf = NotifyBuffer::new();
        buf.push_notify("one".into());
        assert!(buf.has_notification_pending());
        buf.push_notify("two".into());
        assert!(buf.has_notification_pending());
        let drained = buf.drain();
        assert!(!buf.has_notification_pending());
        assert_eq!(drained.len(), 2);
        match &drained[0] {
            PendingNotify::Notify { message, .. } => assert_eq!(message, "one"),
            other => panic!("unexpected: {other:?}"),
        }
        assert!(buf.is_empty());
    }

    #[test]
    fn notification_burst_is_not_truncated() {
        let buf = NotifyBuffer::new();
        for i in 0..300 {
            buf.push_notify(format!("msg{i}"));
        }
        let drained = buf.drain();
        assert_eq!(drained.len(), 300);
        match &drained[0] {
            PendingNotify::Notify { message, .. } => assert_eq!(message, "msg0"),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn build_system_item_for_notify_carries_wrapper_body() {
        let entry = PendingNotify::Notify {
            message: "hello".into(),
            notification_commit: None,
            history_provenance: None,
        };
        let catalog = PromptCatalog::builtins_only().unwrap();
        let item = build_system_item(&entry, &catalog).unwrap();
        match item {
            SystemItem::Notification { message, body, .. } => {
                assert_eq!(message, "hello");
                assert_eq!(body.trim(), "[Notification]\nhello");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn build_system_item_for_worker_event_wraps_rendered_event_text() {
        let entry = PendingNotify::WorkerEvent {
            event: WorkerEvent::TurnEnded {
                worker_name: "child".into(),
            },
        };
        let catalog = PromptCatalog::builtins_only().unwrap();
        let item = build_system_item(&entry, &catalog).unwrap();
        match item {
            SystemItem::WorkerEvent { event, body, .. } => {
                assert!(
                    matches!(event, WorkerEvent::TurnEnded { ref worker_name } if worker_name == "child")
                );
                assert!(body.contains("[Notification]"));
                assert!(body.contains("`child`"));
            }
            other => panic!("unexpected: {other:?}"),
        }
    }
}
