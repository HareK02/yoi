//! Direct-child facts are owned by the actor, not by registry removal or UI status.
//! Source facts use the actor's injected Store; delivery callbacks and retry tasks
//! are process-local. A parent receipt does not retain child history or prove model
//! processing. The caller owns child restoration and notification recovery.

use super::*;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct InternalWorkerLifecycleEvent {
    pub session_id: String,
    pub source_id: String,
    pub input_id: Option<String>,
    pub timestamp_ms: u64,
    pub fact: InternalWorkerLifecycleFact,
    pub terminal_entry_id: Option<String>,
    pub source_recorded: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub(crate) enum InternalWorkerLifecycleFact {
    RunFinished,
    RunCancelled,
    RunRolledBack,
    RunLimitReached,
    RunInterrupted,
    RunFailed,
    ExecutionUnknown,
    Stopped { reason: &'static str },
    StopUnconfirmed,
}

impl<'de> serde::Deserialize<'de> for InternalWorkerLifecycleFact {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        let value = <serde_json::Value as serde::Deserialize>::deserialize(deserializer)?;
        let fact = match value.as_str() {
            Some("RunFinished") => Self::RunFinished,
            Some("RunCancelled") => Self::RunCancelled,
            Some("RunRolledBack") => Self::RunRolledBack,
            Some("RunLimitReached") => Self::RunLimitReached,
            Some("RunInterrupted") => Self::RunInterrupted,
            Some("RunFailed") => Self::RunFailed,
            Some("ExecutionUnknown") => Self::ExecutionUnknown,
            Some("StopUnconfirmed") => Self::StopUnconfirmed,
            None => {
                let reason = match value
                    .get("Stopped")
                    .and_then(|stopped| stopped.get("reason"))
                    .and_then(|reason| reason.as_str())
                {
                    Some("stop_requested") => "stop_requested",
                    Some("command_channel_closed") => "command_channel_closed",
                    Some("run_terminal") => "run_terminal",
                    Some("activation_preparation_failed") => "activation_preparation_failed",
                    _ => return Err(D::Error::custom("unknown saved Internal stop reason")),
                };
                Self::Stopped { reason }
            }
            _ => return Err(D::Error::custom("unknown saved Internal lifecycle fact")),
        };
        Ok(fact)
    }
}

impl InternalWorkerLifecycleFact {
    fn from_outcome(outcome: &InternalWorkerTurnOutcome) -> Option<Self> {
        Some(match outcome {
            InternalWorkerTurnOutcome::Completed(WorkerRunResult::Finished) => Self::RunFinished,
            InternalWorkerTurnOutcome::Completed(WorkerRunResult::Paused) => return None,
            InternalWorkerTurnOutcome::Completed(WorkerRunResult::Cancelled) => Self::RunCancelled,
            InternalWorkerTurnOutcome::Completed(WorkerRunResult::RolledBack) => {
                Self::RunRolledBack
            }
            InternalWorkerTurnOutcome::Completed(WorkerRunResult::LimitReached) => {
                Self::RunLimitReached
            }
            InternalWorkerTurnOutcome::Completed(WorkerRunResult::Interrupted { .. }) => {
                Self::RunInterrupted
            }
            InternalWorkerTurnOutcome::Failed { .. } => Self::RunFailed,
        })
    }
}

pub(crate) type InternalWorkerLifecycleCallback =
    Arc<dyn Fn(InternalWorkerLifecycleEvent) + Send + Sync>;

pub(super) struct LifecyclePublisher<St: Store + Clone> {
    pub(super) session_id: String,
    pub(super) writer: crate::worker::LogWriterHandle<St>,
    pub(super) callback: Option<InternalWorkerLifecycleCallback>,
}

impl<St: Store + Clone> LifecyclePublisher<St> {
    pub(super) fn publish(
        &self,
        input_id: Option<&str>,
        fact: InternalWorkerLifecycleFact,
        terminal_entry_id: Option<String>,
    ) {
        let stop_boundary;
        let boundary = if matches!(
            fact,
            InternalWorkerLifecycleFact::Stopped { .. }
                | InternalWorkerLifecycleFact::StopUnconfirmed
        ) {
            // A restored actor can stop again in the same Session. A prior
            // execution's stop receipt must not alias this new source fact.
            stop_boundary = format!("stop-{}", uuid::Uuid::now_v7());
            stop_boundary.as_str()
        } else {
            input_id.unwrap_or("actor")
        };
        let mut event = InternalWorkerLifecycleEvent {
            session_id: self.session_id.clone(),
            source_id: format!("internal-lifecycle:{}:{boundary}", self.session_id),
            input_id: input_id.map(str::to_owned),
            timestamp_ms: session_store::segment_log::now_millis(),
            fact,
            terminal_entry_id,
            source_recorded: true,
        };
        if let Some(callback) = &self.callback {
            // The injected Store owns source facts and terminal history.
            // Failure is visible in the delivery, never presented as saved evidence.
            if self
                .writer
                .append_entry(LogEntry::Extension {
                    ts: event.timestamp_ms,
                    domain: "internal_worker_lifecycle".into(),
                    payload: serde_json::to_value(&event).expect("lifecycle fact is serializable"),
                })
                .is_err()
            {
                event.source_recorded = false;
                tracing::warn!(source_id = %event.source_id, "Internal lifecycle source persistence failed");
            }
            callback(event);
        }
    }

    pub(super) fn run_ended(
        &self,
        input_id: &str,
        outcome: &InternalWorkerTurnOutcome,
        terminal_entry_id: Option<String>,
    ) {
        if let Some(fact) = InternalWorkerLifecycleFact::from_outcome(outcome) {
            self.publish(Some(input_id), fact, terminal_entry_id);
        }
    }
}

pub(super) fn latest_terminal_id(sink: &SegmentLogSink) -> Option<String> {
    sink.subscribe_with_snapshot()
        .0
        .iter()
        .rev()
        .find_map(|entry| match entry {
            LogEntry::RunCompleted {
                entry_id, result, ..
            } if !matches!(result, agen::EngineResult::Paused) => {
                entry_id.as_ref().map(|id| id.0.clone())
            }
            LogEntry::RunCancelled { entry_id, .. } | LogEntry::RunErrored { entry_id, .. } => {
                entry_id.as_ref().map(|id| id.0.clone())
            }
            _ => None,
        })
}
