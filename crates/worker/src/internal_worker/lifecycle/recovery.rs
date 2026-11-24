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

// Delivery and execution restoration must agree on the same journal evidence.
pub(crate) fn recovered_sources(
    session_id: &str,
    entries: &[LogEntry],
) -> std::io::Result<Vec<InternalWorkerLifecycleEvent>> {
    let mut events = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut terminal_positions = std::collections::HashMap::new();
    let mut projected_terminals = std::collections::HashSet::new();
    for (position, entry) in entries.iter().enumerate() {
        match entry {
            session_store::LogEntry::RunCompleted {
                entry_id: Some(id), ..
            }
            | session_store::LogEntry::RunCancelled {
                entry_id: Some(id), ..
            }
            | session_store::LogEntry::RunErrored {
                entry_id: Some(id), ..
            } => {
                terminal_positions.insert(id.0.clone(), position);
            }
            _ => {}
        }
        if let session_store::LogEntry::Extension {
            domain, payload, ..
        } = entry
        {
            if domain != "internal_worker_lifecycle" {
                continue;
            }
            let event: crate::internal_worker::InternalWorkerLifecycleEvent =
                serde_json::from_value(payload.clone()).map_err(std::io::Error::other)?;
            if event.session_id != session_id || !event.source_recorded {
                return Err(std::io::Error::other(
                    "saved lifecycle source does not match its Session",
                ));
            }
            if let Some(terminal) = &event.terminal_entry_id {
                projected_terminals.insert(terminal.clone());
            }
            if seen.insert(event.source_id.clone()) {
                events.push((position, event));
            }
        }
    }
    // Missing projections are reconstructed in journal order, before a later
    // Stop can advance the delivery cursor past an unaccepted completion.
    for event in terminal_sources(session_id, entries) {
        let terminal = event
            .terminal_entry_id
            .as_ref()
            .expect("terminal-backed source");
        if !projected_terminals.contains(terminal) && seen.insert(event.source_id.clone()) {
            events.push((terminal_positions[terminal], event));
        }
    }
    events.sort_by_key(|(position, _)| *position);
    Ok(events.into_iter().map(|(_, event)| event).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn terminal(result: agen::EngineResult) -> LogEntry {
        LogEntry::RunCompleted {
            entry_id: Some(session_store::LoggedSessionHistoryEntryId::new()),
            ts: 2,
            interrupted: result == agen::EngineResult::Paused,
            result,
            active_run_turn_count: None,
        }
    }

    #[test]
    fn missing_projections_keep_terminal_order_and_later_unknown_without_inventing_completion() {
        use InternalWorkerLifecycleFact as Fact;
        let session = "retained-child";
        let first = terminal(agen::EngineResult::Finished);
        let success = terminal_sources(session, &[first.clone()]).pop().unwrap();
        let projection = LogEntry::Extension {
            ts: 3,
            domain: "internal_worker_lifecycle".into(),
            payload: serde_json::to_value(&success).unwrap(),
        };
        let failed = LogEntry::RunErrored {
            entry_id: Some(session_store::LoggedSessionHistoryEntryId::new()),
            ts: 4,
            interrupted: false,
            message: "compaction continuation failed".into(),
            failure: Some(protocol::RunFailureKind::Compaction),
        };
        let stopped = InternalWorkerLifecycleEvent {
            session_id: session.into(),
            source_id: "stop".into(),
            input_id: None,
            timestamp_ms: 5,
            fact: Fact::Stopped {
                reason: "run_terminal",
            },
            terminal_entry_id: None,
            source_recorded: true,
        };
        let entries = vec![
            first,
            projection,
            failed,
            LogEntry::Extension {
                ts: 5,
                domain: "internal_worker_lifecycle".into(),
                payload: serde_json::to_value(&stopped).unwrap(),
            },
        ];
        let sources = recovered_sources(session, &entries).unwrap();
        assert_eq!(
            sources.iter().map(|event| event.fact).collect::<Vec<_>>(),
            vec![Fact::RunFinished, Fact::RunFailed, stopped.fact]
        );
        assert_eq!(
            sources[0].source_id, success.source_id,
            "saved receipt identity is preferred without duplicating its terminal"
        );
        assert!(!session_store::collect_state(&entries).last_run_interrupted);
        let mut unfinished = entries;
        unfinished.push(LogEntry::Invoke {
            ts: 6,
            trigger: protocol::InvokeKind::UserSend,
        });
        assert!(session_store::collect_state(&unfinished).last_run_interrupted);
        assert_eq!(
            recovered_sources(session, &unfinished).unwrap().len(),
            3,
            "an unfinished Invoke has no invented successful terminal"
        );
        let mut unknown = stopped;
        unknown.source_id = "unknown-new-input".into();
        unknown.fact = Fact::ExecutionUnknown;
        unfinished.push(LogEntry::Extension {
            ts: 7,
            domain: "internal_worker_lifecycle".into(),
            payload: serde_json::to_value(&unknown).unwrap(),
        });
        assert_eq!(
            recovered_sources(session, &unfinished)
                .unwrap()
                .last()
                .unwrap()
                .fact,
            Fact::ExecutionUnknown
        );
    }

    #[test]
    fn missing_projection_does_not_turn_limit_cancel_or_pause_into_finished() {
        use InternalWorkerLifecycleFact as Fact;
        assert_eq!(
            terminal_sources("child", &[terminal(agen::EngineResult::LimitReached)])[0].fact,
            Fact::RunLimitReached
        );
        assert!(terminal_sources("child", &[terminal(agen::EngineResult::Paused)]).is_empty());
        assert!(terminal_sources("child", &[terminal(agen::EngineResult::Yielded)]).is_empty());
        let cancel = LogEntry::RunCancelled {
            ts: 2,
            entry_id: Some(session_store::LoggedSessionHistoryEntryId::new()),
        };
        assert_eq!(
            terminal_sources("child", &[cancel.clone()])[0].fact,
            Fact::RunRolledBack
        );
        let input = LogEntry::AnnotatedUserInput {
            ts: 1,
            segments: vec![],
            history: vec![],
            extensions: vec![input_identity("committed-input")],
        };
        let source = terminal_sources("child", &[input, cancel]).pop().unwrap();
        assert_eq!(source.fact, Fact::RunCancelled);
        assert_eq!(source.input_id.as_deref(), Some("committed-input"));
    }
}
