//! Local, Host-bound self observation. Neither model input nor Workspace clients
//! choose the Store, Session or active Segment. Only adopted ancestry is read;
//! sibling segments and a parent's unadopted suffix are never exploration input.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::session_capture::{CaptureLimits, SessionCapture};
use session_store::{LogEntry, SegmentId, SessionId, Store};

#[derive(Clone)]
pub(crate) struct SelfSessionReader {
    read: Arc<dyn Fn() -> Result<SessionCapture, String> + Send + Sync>,
}

impl SelfSessionReader {
    pub(crate) fn new(
        read: impl Fn() -> Result<SessionCapture, String> + Send + Sync + 'static,
    ) -> Self {
        Self {
            read: Arc::new(read),
        }
    }

    pub(crate) fn capture(&self) -> Result<SessionCapture, String> {
        (self.read)()
    }
}

/// The caller holds the live append fence, including active-location selection.
/// Saved identity prefixes, not timestamps or a directory scan, select ancestry.
pub(crate) fn capture(
    store: &impl Store,
    session: SessionId,
    active: SegmentId,
) -> Result<SessionCapture, String> {
    let mut segment = active;
    let mut expected: Option<Vec<String>> = None;
    let mut visited = HashSet::new();
    let mut views = Vec::new();
    let mut corrections = HashSet::new();
    let mut total = 0usize;
    // This ceiling bounds actual replay allocation, independently of portable JSON export.
    let mut remaining_bytes = 256 * 1024 * 1024u64;
    loop {
        if visited.len() >= 256 {
            return Err(format!(
                "capture resource limit: phase=replay, dimension=segments, limit=256, used={}, lower_bound=false",
                visited.len() + 1
            ));
        }
        if !visited.insert(segment) {
            return Err("Self Session lineage is cyclic".into());
        }
        let (mut log, used) = store.read_all_bounded(session, segment, remaining_bytes).map_err(|error| {
            if matches!(error, session_store::StoreError::ReadLimitExceeded) {
                format!("capture resource limit: phase=replay, dimension=saved_bytes, limit={}, used={}, lower_bound=true", 256 * 1024 * 1024u64, 256 * 1024 * 1024u64 - remaining_bytes + remaining_bytes.saturating_add(1))
            } else { error.to_string() }
        })?;
        remaining_bytes = remaining_bytes.saturating_sub(used);
        let records = log.len();
        if records > CaptureLimits::default().max_entries {
            return Err(format!(
                "capture resource limit: phase=replay, dimension=records, limit={}, used={records}, lower_bound=false",
                CaptureLimits::default().max_entries
            ));
        }
        if let Some(ids) = expected.take() {
            log = adopted_prefix(log, &ids)?;
        }
        let Some(LogEntry::AnnotatedSegmentStart {
            session_id,
            history: seed,
            forked_from,
            compacted_from,
            ..
        }) = log.first()
        else {
            return Err("Self Session segment header is missing".into());
        };
        if *session_id != session || (forked_from.is_some() && compacted_from.is_some()) {
            return Err("Self Session lineage does not match its bound Session".into());
        }
        let parent = forked_from.as_ref().or(compacted_from.as_ref());
        let next = parent.map(|origin| origin.segment_id);
        expected = if compacted_from.is_some() {
            let summaries: Vec<_> = seed
                .iter()
                .filter(|entry| {
                    entry.metadata.input_metadata.as_ref().is_some_and(|input| {
                        input.usage().compaction
                            == session_store::InputCompactionUse::OpeningSummary
                    })
                })
                .collect();
            if summaries.len() != 1 {
                return Err("Self Session compaction source is unavailable".into());
            }
            Some(
                summaries[0]
                    .metadata
                    .derivation
                    .as_ref()
                    .ok_or("Self Session compaction source identities are missing")?
                    .sources
                    .iter()
                    .map(|id| id.0.clone())
                    .collect(),
            )
        } else if forked_from.is_some() {
            Some(
                seed.iter()
                    .map(|entry| entry.metadata.entry_id.0.clone())
                    .collect(),
            )
        } else {
            None
        };
        for record in &log {
            if let LogEntry::ToolResultCorrected { entry, .. } = record {
                corrections.insert(entry.metadata.entry_id.0.clone());
            }
        }
        let history = crate::session_history::restore_history_entries(session, segment, &log)?;
        total = total
            .checked_add(history.len())
            .ok_or("Self Session read limit exceeded")?;
        if total > CaptureLimits::default().max_entries {
            return Err(format!(
                "capture resource limit: phase=replay, dimension=entries, limit={}, used={total}, lower_bound=false",
                CaptureLimits::default().max_entries
            ));
        }
        views.push((
            segment.to_string(),
            Arc::new(agen::History::from_entries(history)),
        ));
        match next {
            Some(id) => segment = id,
            None => break,
        }
    }
    views.reverse();
    SessionCapture::from_adopted_history_views(
        session.to_string(),
        active.to_string(),
        views,
        &corrections,
    )
    .map_err(|e| e.to_string())
}

fn adopted_prefix(mut log: Vec<LogEntry>, expected: &[String]) -> Result<Vec<LogEntry>, String> {
    use std::borrow::Cow;
    let mut consumed = 0;
    let mut keep = 0;
    let mut truncate = None;
    let mut seen = HashMap::<String, Cow<'_, session_store::LoggedHistoryEntry>>::new();
    for (record_index, record) in log.iter().enumerate() {
        if consumed == expected.len()
            && keep > 0
            && matches!(
                record,
                LogEntry::AnnotatedSegmentStart { .. }
                    | LogEntry::AnnotatedUserInput { .. }
                    | LogEntry::AnnotatedAssistantItem { .. }
                    | LogEntry::AnnotatedToolResult { .. }
                    | LogEntry::AnnotatedSystemItem { .. }
            )
        {
            break;
        }
        let additions: Vec<Cow<'_, session_store::LoggedHistoryEntry>> = match record {
            LogEntry::AnnotatedSegmentStart { history, .. }
            | LogEntry::AnnotatedUserInput { history, .. } => {
                history.iter().map(Cow::Borrowed).collect()
            }
            LogEntry::AnnotatedAssistantItem { entry, .. }
            | LogEntry::AnnotatedToolResult { entry, .. } => vec![Cow::Borrowed(entry)],
            LogEntry::AnnotatedSystemItem { entry, .. } => {
                vec![Cow::Owned(entry.to_history_entry())]
            }
            LogEntry::ToolResultCorrected { entry, .. } => {
                if seen.contains_key(&entry.metadata.entry_id.0) {
                    seen.insert(entry.metadata.entry_id.0.clone(), Cow::Borrowed(entry));
                }
                Vec::new()
            }
            _ => Vec::new(),
        };
        for (index, entry) in additions.into_iter().enumerate() {
            let id = &entry.metadata.entry_id.0;
            if let Some(previous) = seen.get(id) {
                if previous.as_ref() != entry.as_ref() {
                    return Err(
                        "Self Session repeated history identity has conflicting content".into(),
                    );
                }
                continue;
            }
            if consumed == expected.len() {
                truncate = Some((record_index, index));
                break;
            }
            if id != &expected[consumed] {
                return Err("Self Session adopted history prefix does not match".into());
            }
            consumed += 1;
            seen.insert(id.clone(), entry);
        }
        keep = record_index + 1;
        if truncate.is_some() {
            break;
        }
    }
    if consumed != expected.len() {
        return Err("Self Session adopted history is missing".into());
    }
    drop(seen);
    log.truncate(keep);
    if let Some((record_index, index)) = truncate {
        match &mut log[record_index] {
            LogEntry::AnnotatedSegmentStart { history, .. }
            | LogEntry::AnnotatedUserInput { history, .. } => history.truncate(index),
            _ => return Err("Self Session adopted history boundary is invalid".into()),
        }
    }
    Ok(log)
}

#[cfg(test)]
#[path = "self_session_tests.rs"]
mod tests;
