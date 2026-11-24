//! Terminal-backed lifecycle projections share their source/body across live and
//! reopened delivery. No execution, second outbox, or success inference from an
//! unfinished Invoke is involved.
use super::*;

pub(crate) const INPUT_IDENTITY_DOMAIN: &str = "internal_worker_input";

pub(crate) fn input_identity(input_id: &str) -> session_store::SessionExtension {
    session_store::SessionExtension {
        domain: INPUT_IDENTITY_DOMAIN.into(),
        payload: serde_json::Value::String(input_id.into()),
    }
}

pub(crate) fn terminal_sources(
    session_id: &str,
    entries: &[LogEntry],
) -> Vec<InternalWorkerLifecycleEvent> {
    let mut input_id = None;
    let mut sources = Vec::new();
    for entry in entries {
        match entry {
            LogEntry::Invoke { .. } => input_id = None,
            LogEntry::AnnotatedUserInput { extensions, .. } => {
                input_id = extensions.iter().find_map(|extension| {
                    (extension.domain == INPUT_IDENTITY_DOMAIN)
                        .then(|| extension.payload.as_str().map(str::to_owned))
                        .flatten()
                });
            }
            _ => {}
        }
        let terminal = match entry {
            LogEntry::RunCompleted {
                entry_id: Some(id),
                ts,
                result,
                ..
            } => {
                let fact = match result {
                    agen::EngineResult::Finished => InternalWorkerLifecycleFact::RunFinished,
                    agen::EngineResult::LimitReached => {
                        InternalWorkerLifecycleFact::RunLimitReached
                    }
                    agen::EngineResult::Paused | agen::EngineResult::Yielded => continue,
                };
                Some((id, *ts, fact))
            }
            LogEntry::RunCancelled {
                entry_id: Some(id),
                ts,
            } => Some((
                id,
                *ts,
                if input_id.is_some() {
                    InternalWorkerLifecycleFact::RunCancelled
                } else {
                    InternalWorkerLifecycleFact::RunRolledBack
                },
            )),
            LogEntry::RunErrored {
                entry_id: Some(id),
                ts,
                failure,
                ..
            } => Some((
                id,
                *ts,
                if matches!(failure, Some(protocol::RunFailureKind::Compaction)) {
                    InternalWorkerLifecycleFact::RunFailed
                } else {
                    InternalWorkerLifecycleFact::RunInterrupted
                },
            )),
            _ => None,
        };
        if let Some((id, timestamp_ms, fact)) = terminal {
            sources.push(InternalWorkerLifecycleEvent {
                session_id: session_id.into(),
                source_id: format!("internal-lifecycle:{session_id}:terminal:{}", id.0),
                input_id: input_id.clone(),
                timestamp_ms,
                fact,
                terminal_entry_id: Some(id.0.clone()),
                source_recorded: true,
            });
            input_id = None;
        }
    }
    sources
}
