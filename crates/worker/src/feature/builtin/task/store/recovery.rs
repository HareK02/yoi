//! Host-only Segment extensions: never a model input or public projection.
//! The seed is a lossy display (including copies of earlier calls). A checkpoint
//! covers that seed exactly once. Rewind preserves allocation separately so a
//! second rewind can still reconstruct an earlier prefix without resurrecting tasks.
use super::super::{
    TaskFeature,
    tool_impl::{TaskCreateParams, TaskUpdateParams},
};
use super::*;
use crate::session_history::{SessionHistoryMetadata, WorkerHistoryProvenance, worker_subject};
use agen::{HistoryEntry, ToolResultDisposition, llm_client::ItemStatus};
use session_store::{LogEntry, SegmentId, SessionId, segment_log};
use std::collections::{HashMap, HashSet};

const BASE: &str = "worker.task.seed.v1";
const FLOOR: &str = "worker.task.allocation.v1";

#[derive(Serialize, Deserialize)]
struct Checkpoint {
    session: SessionId,
    segment: SegmentId,
    source: SegmentId,
    state: Inner,
}

impl TaskFeature {
    // `history` is the corrected projection from restore_history_entries, not
    // collect_state's unannotated items or an uncommitted tool-side cache.
    pub(crate) fn recover(
        session: SessionId,
        segment: SegmentId,
        log: &[LogEntry],
        history: &[HistoryEntry<SessionHistoryMetadata>],
    ) -> Result<Self, String> {
        let mut state = Inner::default();
        let mut floor = 0;
        let mut uncertain = false;
        let Some(LogEntry::AnnotatedSegmentStart {
            session_id,
            history: seed,
            compacted_from,
            forked_from,
            ..
        }) = log.first()
        else {
            return Err("missing task segment header".into());
        };
        if *session_id != session {
            return Err("task segment session mismatch".into());
        }
        let parent = compacted_from.as_ref().or(forked_from.as_ref());
        state.missing_prefix = parent.is_some();
        let mut checkpoint = false;
        for record in log {
            let LogEntry::Extension {
                domain, payload, ..
            } = record
            else {
                continue;
            };
            match domain.as_str() {
                BASE => {
                    let saved: Checkpoint = serde_json::from_value(payload.clone())
                        .map_err(|_| "invalid task checkpoint")?;
                    if checkpoint
                        || saved.session != session
                        || saved.segment != segment
                        || Some(saved.source) != parent.map(|p| p.segment_id)
                    {
                        return Err("task checkpoint lineage mismatch".into());
                    }
                    checkpoint = true;
                    state = saved.state;
                    let mut last = 0;
                    for task in &state.tasks {
                        if task.taskid <= last
                            || task.taskid > state.high_water
                            || !task.status.is_retained()
                        {
                            return Err("invalid task checkpoint IDs".into());
                        }
                        last = task.taskid;
                    }
                }
                FLOOR => {
                    let (id, unknown): (u64, bool) = serde_json::from_value(payload.clone())
                        .map_err(|_| "invalid task allocation checkpoint")?;
                    floor = floor.max(id);
                    uncertain |= unknown;
                }
                _ => {}
            }
        }
        // A correction to an already folded result invalidates the base. The
        // segment may no longer contain the prior value, so do not silently
        // restore a superseded success or guess how to reverse the mutation.
        let covered = state.covered_results.iter().collect::<HashSet<_>>();
        for record in log {
            if let LogEntry::ToolResultCorrected { entry, .. } = record
                && covered.contains(&entry.metadata.entry_id)
            {
                return Err(format!(
                    "cannot restore Task checkpoint: retained Task result {} corrected after compaction/fork",
                    entry.metadata.entry_id.0
                ));
            }
        }
        let subject = worker_subject(session);
        let mut ids = HashSet::new();
        let mut repeated = HashSet::new();
        for entry in history {
            let id = &entry.annotation.entry_id;
            if !ids.insert(id) {
                repeated.insert(id);
            }
        }
        let items = history
            .iter()
            .map(|entry| {
                let meta = &entry.annotation;
                let valid = !repeated.contains(&meta.entry_id)
                    && meta.derivation.is_none()
                    && match (&entry.item, &meta.origin) {
                        (
                            Item::ToolCall { .. },
                            WorkerHistoryProvenance::ModelOutput { worker },
                        )
                        | (
                            Item::ToolResult { .. },
                            WorkerHistoryProvenance::ToolOutput { worker },
                        ) => worker == &subject,
                        _ => false,
                    };
                (&entry.item, valid)
            })
            .collect::<Vec<_>>();
        if seed.len() > items.len() {
            return Err("inconsistent task segment seed".into());
        }
        // A pre-tool pause may leave a call in the seed and its first result
        // in the suffix. Carry only the exact unanswered entry identities from
        // the source checkpoint. In particular, a retained call whose result
        // was compacted away is NOT pending, even if its provider ID recurs.
        let mut pending = std::mem::take(&mut state.pending_calls)
            .into_iter()
            .collect::<HashSet<_>>();
        let mut occurrences = Vec::new();
        let mut replay = Vec::new();
        for (index, (item, valid)) in items.into_iter().enumerate() {
            let id = &history[index].annotation.entry_id;
            if checkpoint && index < seed.len() && !pending.remove(id) {
                continue;
            }
            occurrences.push(id);
            replay.push((item, valid));
        }
        state.unverified |= !pending.is_empty();
        state.replay(&replay, &occurrences);
        state.high_water = state.high_water.max(floor);
        state.unknown_id |= uncertain;
        Ok(Self::from_store(TaskStore::with_state(state)))
    }

    pub(crate) fn checkpoint(
        &self,
        session: SessionId,
        source: SegmentId,
        segment: SegmentId,
        seed: &[HistoryEntry<SessionHistoryMetadata>],
    ) -> LogEntry {
        let mut state = self.state.task_store.state_copy();
        let retained = seed
            .iter()
            .map(|entry| &entry.annotation.entry_id)
            .collect::<HashSet<_>>();
        state.covered_results.retain(|id| retained.contains(id));
        LogEntry::Extension {
            ts: segment_log::now_millis(),
            domain: BASE.into(),
            payload: serde_json::to_value(Checkpoint {
                session,
                segment,
                source,
                state,
            })
            .expect("serializable task checkpoint"),
        }
    }

    pub(crate) fn preserve_allocation(&self, prior: &Self) -> Option<LogEntry> {
        let old = prior.state.task_store.state_copy();
        let mut state = self
            .state
            .task_store
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if old.high_water <= state.high_water && (!old.unknown_id || state.unknown_id) {
            return None;
        }
        state.high_water = state.high_water.max(old.high_water);
        state.unknown_id |= old.unknown_id;
        Some(LogEntry::Extension {
            ts: segment_log::now_millis(),
            domain: FLOOR.into(),
            payload: serde_json::json!([state.high_water, state.unknown_id]),
        })
    }

    pub(crate) fn install_recovery(&self, recovered: Self) {
        self.state
            .task_store
            .replace(recovered.state.task_store.clone());
    }
}

impl TaskStore {
    fn state_copy(&self) -> Inner {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
    fn with_state(state: Inner) -> Self {
        Self {
            inner: Arc::new(Mutex::new(state)),
        }
    }
    pub fn from_history(history: &[Item]) -> Self {
        let mut state = Inner::default();
        state.replay(
            &history.iter().map(|item| (item, true)).collect::<Vec<_>>(),
            &[],
        );
        Self::with_state(state)
    }
}

// Provider IDs (notably Gemini's call_0) may restart in every response.
// Bound each occurrence by its next call, accounting for other tools too.
// If calls overlap on a single ID, consume all their results without
// assigning any of them to a particular mutation.
#[derive(Clone, Copy)]
enum Pair {
    Pending,
    Matched(usize),
    Ambiguous,
}
fn pair_results(items: &[(&Item, bool)]) -> Vec<Pair> {
    let mut pairs = vec![Pair::Pending; items.len()];
    let mut active: HashMap<&str, (usize, usize)> = HashMap::new();
    for (i, (item, _)) in items.iter().enumerate() {
        match item {
            Item::ToolCall { call_id, .. } => {
                let (previous, pending) = active.entry(call_id).or_insert((i, 0));
                if *pending != 0 {
                    pairs[*previous] = Pair::Ambiguous;
                    pairs[i] = Pair::Ambiguous;
                }
                *previous = i;
                *pending += 1;
            }
            Item::ToolResult { call_id, .. } => {
                if let Some((call, pending)) = active.get_mut(call_id.as_str()) {
                    pairs[*call] = match pairs[*call] {
                        Pair::Pending => Pair::Matched(i),
                        _ => Pair::Ambiguous,
                    };
                    *pending = pending.saturating_sub(1);
                }
            }
            _ => {}
        }
    }
    pairs
}

impl Inner {
    fn replay(
        &mut self,
        items: &[(&Item, bool)],
        identities: &[&session_store::LoggedSessionHistoryEntryId],
    ) {
        let pairs = pair_results(items);
        let mut mutations = Vec::new();
        let mut legacy_ends = HashMap::new();
        let base = self.high_water;
        let mut created = HashSet::new();
        for (i, (item, valid)) in items.iter().enumerate() {
            let Item::ToolCall {
                call_id,
                name,
                arguments,
                status,
                ..
            } = item
            else {
                continue;
            };
            let create = name == "TaskCreate";
            if !create && name != "TaskUpdate" {
                continue;
            }
            let Pair::Matched(j) = pairs[i] else {
                if matches!(pairs[i], Pair::Pending)
                    && *valid
                    && !call_id.is_empty()
                    && let Some(id) = identities.get(i)
                {
                    self.pending_calls.push((**id).clone());
                    continue;
                }
                self.unverified = true;
                self.unknown_id |= create && matches!(pairs[i], Pair::Ambiguous);
                continue;
            };
            if let Some(id) = identities.get(j) {
                self.covered_results.push((**id).clone());
            }
            let (
                Item::ToolResult {
                    content,
                    is_error,
                    disposition,
                    ..
                },
                trusted,
            ) = items[j]
            else {
                unreachable!()
            };
            if *is_error || !disposition.is_success() {
                self.unverified |= matches!(
                    disposition,
                    ToolResultDisposition::Interrupted | ToolResultDisposition::OutcomeUnknown
                );
                continue;
            }
            if !valid
                || !trusted
                || call_id.is_empty()
                // Early dispatch persists InProgress even after terminal success.
                || matches!(status, Some(ItemStatus::Incomplete))
            {
                self.unverified = true;
                self.unknown_id |= create;
                continue;
            }
            let Some(result) = content
                .as_deref()
                .and_then(|text| serde_json::from_str::<TaskMutation>(text).ok())
            else {
                self.unverified = true;
                self.unknown_id |= create;
                continue;
            };
            if result.mutation_order.is_none() {
                let prev = legacy_ends.entry(result.task.taskid).or_insert(0);
                if *prev > i {
                    self.uncertain_order = true;
                }
                *prev = (*prev).max(j);
            }
            mutations.push((result.mutation_order, j, create, arguments, result.task));
        }
        // Legacy receipts precede ordered receipts. Order new successes by
        // lock acquisition, not call position or completion/persistence order.
        mutations.sort_by_key(|(order, j, ..)| (*order, *j));
        for (order, _, create, arguments, result) in mutations {
            if let Some(order) = order {
                if order <= self.mutation_order {
                    self.unverified = true;
                    self.unknown_id |= create;
                    continue;
                }
                self.mutation_order = order;
            }
            if create {
                let valid = serde_json::from_str::<TaskCreateParams>(arguments).is_ok_and(|p| {
                    p.subject == result.subject && p.description == result.description
                }) && result.status == TaskStatus::Pending
                    && result.taskid > base
                    && created.insert(result.taskid);
                if !valid {
                    self.unverified = true;
                    self.unknown_id = true;
                    continue;
                }
                self.high_water = self.high_water.max(result.taskid);
                self.tasks.push(result);
            } else if !self.apply_update(arguments, result) {
                self.unverified = true;
            }
        }
        self.tasks.sort_by_key(|task| task.taskid);
    }

    fn apply_update(&mut self, arguments: &str, result: TaskEntry) -> bool {
        let Ok(p) = serde_json::from_str::<TaskUpdateParams>(arguments) else {
            return false;
        };
        if p.taskid != result.taskid
            || (p.subject.is_none() && p.description.is_none() && p.status.is_none())
        {
            return false;
        }
        let Some(i) = self.tasks.iter().position(|t| t.taskid == p.taskid) else {
            return false;
        };
        let previous = &self.tasks[i];
        if p.status.unwrap_or(previous.status) != result.status
            || p.subject.as_ref().unwrap_or(&previous.subject) != &result.subject
            || p.description.as_ref().unwrap_or(&previous.description) != &result.description
        {
            return false;
        }
        if result.status.is_retained() {
            self.tasks[i] = result;
        } else {
            self.tasks.remove(i);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn create(id: u64) -> [Item; 2] {
        let call = format!("call-{id}");
        [Item::tool_call(&call,"TaskCreate",r#"{"subject":"plan","description":"multiline\n```"}"#).with_status(ItemStatus::InProgress),Item::tool_result_with_content(call,"created",serde_json::json!({"taskid":id,"subject":"plan","description":"multiline\n```","status":"pending"}).to_string())]
    }
    fn header(session_id: SessionId, source: SegmentId) -> LogEntry {
        LogEntry::AnnotatedSegmentStart {
            ts: 1,
            session_id,
            system_prompt: None,
            config: Default::default(),
            history: vec![],
            forked_from: None,
            compacted_from: Some(session_store::SegmentOrigin {
                segment_id: source,
                at_turn_index: 0,
            }),
        }
    }
    #[test]
    fn checkpoint_keeps_allocations_even_when_the_highest_task_was_deleted() {
        let session = SessionId::now_v7();
        let source = session_store::new_segment_id();
        let segment = session_store::new_segment_id();
        for (count, delete) in [(0, false), (20, false), (21, false), (21, true), (1, true)] {
            let mut history = (1..=count).flat_map(create).collect::<Vec<_>>();
            if delete {
                history.push(Item::tool_call(
                    "delete",
                    "TaskUpdate",
                    serde_json::json!({"taskid":count,"status":"deleted"}).to_string(),
                ));
                history.push(Item::tool_result_with_content("delete","deleted",serde_json::json!({"taskid":count,"status":"deleted","subject":"plan","description":"multiline\n```"}).to_string()));
            }
            let original = TaskFeature::from_history(&history);
            let log = [
                header(session, source),
                original.checkpoint(session, source, segment, &[]),
            ];
            let recovered = TaskFeature::recover(session, segment, &log, &[])
                .unwrap()
                .task_store();
            assert_eq!(recovered.list().len(), count as usize - usize::from(delete));
            assert_eq!(recovered.list(), original.task_store().list());
            assert_eq!(
                recovered
                    .create(String::new(), String::new())
                    .unwrap()
                    .task
                    .taskid,
                count + 1
            );
            assert!(TaskFeature::recover(session, source, &log, &[]).is_err());
        }
    }
    #[test]
    fn unconfirmed_calls_and_displays_never_mutate_or_renumber_confirmed_tasks() {
        let [call, result] = create(1);
        let mut items = vec![call.clone()];
        items.push(Item::tool_result("other", "created"));
        items.push(Item::tool_call("get", "TaskGet", r#"{"taskid":1}"#));
        let mut observation = result.clone();
        if let Item::ToolResult { call_id, .. } = &mut observation {
            *call_id = "get".into()
        }
        items.push(observation);
        items.extend(create(9));
        items.push(Item::system_message(
            "[Session TaskStore snapshot]\n\n```json\n{\"tasks\":[]}\n```",
        ));
        items.push(Item::tool_call(
            "pending",
            "TaskUpdate",
            r#"{"taskid":9,"status":"deleted"}"#,
        ));
        let restored = TaskStore::from_history(&items);
        assert!(restored.get(1).is_none());
        assert_eq!(restored.get(9).unwrap().status, TaskStatus::Pending);
        assert_eq!(
            restored
                .create(String::new(), String::new())
                .unwrap()
                .task
                .taskid,
            10
        );
        for outcome in [
            ToolResultDisposition::Error,
            ToolResultDisposition::Cancelled,
            ToolResultDisposition::Interrupted,
            ToolResultDisposition::OutcomeUnknown,
        ] {
            let mut rejected = result.clone();
            if let Item::ToolResult { disposition, .. } = &mut rejected {
                *disposition = outcome;
            }
            assert!(
                TaskStore::from_history(&[call.clone(), rejected])
                    .list()
                    .is_empty()
            );
        }
        for invalid in [
            vec![call.clone(), result.clone(), result.clone()],
            vec![call.clone(), call.clone(), result.clone()],
            vec![call, Item::tool_result("call-1", "created")],
        ] {
            let store = TaskStore::from_history(&invalid);
            assert!(store.list().is_empty());
            assert!(store.overview().contains("Incomplete"));
        }
    }
    #[test]
    fn missing_legacy_checkpoint_is_explicit_and_cannot_recycle_ids() {
        let session = SessionId::now_v7();
        let source = session_store::new_segment_id();
        let segment = session_store::new_segment_id();
        let feature =
            TaskFeature::recover(session, segment, &[header(session, source)], &[]).unwrap();
        assert!(
            feature
                .snapshot_text()
                .contains("lacks a recovery checkpoint")
        );
        let next = session_store::new_segment_id();
        let recovered = TaskFeature::recover(
            session,
            next,
            &[
                header(session, segment),
                feature.checkpoint(session, segment, next, &[]),
            ],
            &[],
        )
        .unwrap();
        assert_eq!(
            recovered.task_store().create(String::new(), String::new()),
            Err(TaskStoreError::UnknownHighWater)
        );
    }
    #[test]
    fn overlapping_provider_ids_are_ambiguous_but_later_occurrences_still_match() {
        use crate::session_history::history_entry;
        let session = SessionId::now_v7();
        let segment = session_store::new_segment_id();
        let mut log = vec![header(session, session_store::new_segment_id())];
        if let LogEntry::AnnotatedSegmentStart { compacted_from, .. } = &mut log[0] {
            *compacted_from = None;
        }
        let [call, result] = create(1);
        let mut history = Vec::new();
        for item in [
            call.clone(),
            call.clone(),
            result.clone(),
            result.clone(),
            call,
            result,
        ] {
            let worker = worker_subject(session);
            let origin = if item.is_tool_result() {
                WorkerHistoryProvenance::ToolOutput { worker }
            } else {
                WorkerHistoryProvenance::ModelOutput { worker }
            };
            history.push(history_entry(item, origin));
        }
        let ambiguous = TaskFeature::recover(session, segment, &log, &history[..4]).unwrap();
        assert!(ambiguous.task_store().list().is_empty());
        let partial = TaskFeature::recover(session, segment, &log, &history).unwrap();
        assert_eq!(partial.task_store().list().len(), 1);
        assert!(partial.snapshot_overview().contains("ambiguous"));
    }

    #[test]
    fn overlapping_legacy_updates_use_saved_result_order_with_a_warning() {
        let [call, result] = create(1);
        let update = |id: &str, status: &str| {
            Item::tool_call(
                id,
                "TaskUpdate",
                serde_json::json!({"taskid":1,"status":status}).to_string(),
            )
        };
        let success = |id: &str, status: &str| {
            Item::tool_result_with_content(id,"updated",serde_json::json!({"taskid":1,"status":status,"subject":"plan","description":"multiline\n```"}).to_string())
        };
        let store = TaskStore::from_history(&[
            call,
            result,
            update("a", "completed"),
            update("b", "inprogress"),
            success("b", "inprogress"),
            success("a", "completed"),
        ]);
        assert_eq!(store.get(1).unwrap().status, TaskStatus::Completed);
        assert!(store.overview().contains("overlapping legacy"));
    }
    #[test]
    fn only_pending_seed_entry_can_receive_a_corrected_terminal_result() {
        use crate::session_history::{
            history_entry, restore_history_entries, to_logged_history_entry,
        };
        let session = SessionId::now_v7();
        let parent = session_store::new_segment_id();
        let segment = session_store::new_segment_id();
        let [call, success] = create(1);
        let caller = || {
            history_entry(
                call.clone(),
                WorkerHistoryProvenance::ModelOutput {
                    worker: worker_subject(session),
                },
            )
        };
        let output = |item| {
            history_entry(
                item,
                WorkerHistoryProvenance::ToolOutput {
                    worker: worker_subject(session),
                },
            )
        };
        let mut root = header(session, parent);
        if let LogEntry::AnnotatedSegmentStart { compacted_from, .. } = &mut root {
            *compacted_from = None;
        }
        let pending = caller();
        let completed = caller();
        let rejected = Item::tool_result_error("call-1", "denied");
        let prefix = [completed.clone(), output(rejected.clone()), pending.clone()];
        let source = TaskFeature::recover(session, parent, &[root], &prefix).unwrap();
        let mut seed = header(session, parent);
        if let LogEntry::AnnotatedSegmentStart { history, .. } = &mut seed {
            // Retain both calls, not the first result. Only the second entry
            // can be pending, despite identical call IDs and arguments.
            *history = vec![
                to_logged_history_entry(&completed),
                to_logged_history_entry(&pending),
            ];
        }
        let mut interrupted = success.clone();
        if let Item::ToolResult { disposition, .. } = &mut interrupted {
            *disposition = ToolResultDisposition::Interrupted;
        }
        for (terminal, confirmed) in [
            (success.clone(), true),
            (rejected, false),
            (interrupted, false),
        ] {
            let result = to_logged_history_entry(&output(success.clone()));
            let mut corrected = result.clone();
            corrected.item = terminal.into();
            let log = [
                seed.clone(),
                source.checkpoint(session, parent, segment, &[]),
                LogEntry::AnnotatedToolResult {
                    ts: 1,
                    entry: result,
                },
                LogEntry::ToolResultCorrected {
                    ts: 2,
                    entry: corrected,
                },
            ];
            let history = restore_history_entries(session, segment, &log).unwrap();
            let store = TaskFeature::recover(session, segment, &log, &history)
                .unwrap()
                .task_store();
            assert_eq!(store.get(1).is_some(), confirmed);
            assert_eq!(
                store
                    .create(String::new(), String::new())
                    .unwrap()
                    .task
                    .taskid,
                if confirmed { 2 } else { 1 }
            );
        }
    }
    #[test]
    fn correction_of_a_folded_task_result_invalidates_the_checkpoint() {
        use crate::session_history::{
            history_entry, restore_history_entries, to_logged_history_entry,
        };
        let session = SessionId::now_v7();
        let source = session_store::new_segment_id();
        let segment = session_store::new_segment_id();
        let [call, success] = create(1);
        let history = [
            history_entry(
                call,
                WorkerHistoryProvenance::ModelOutput {
                    worker: worker_subject(session),
                },
            ),
            history_entry(
                success,
                WorkerHistoryProvenance::ToolOutput {
                    worker: worker_subject(session),
                },
            ),
        ];
        let mut root = header(session, source);
        if let LogEntry::AnnotatedSegmentStart { compacted_from, .. } = &mut root {
            *compacted_from = None;
        }
        let original = TaskFeature::recover(session, source, &[root], &history).unwrap();
        let mut seed = header(session, source);
        if let LogEntry::AnnotatedSegmentStart {
            history: entries, ..
        } = &mut seed
        {
            *entries = history.iter().map(to_logged_history_entry).collect();
        }
        let mut log = vec![
            seed,
            original.checkpoint(session, source, segment, &history),
        ];
        assert_eq!(
            TaskFeature::recover(session, segment, &log, &history)
                .unwrap()
                .task_store()
                .list()
                .len(),
            1
        );
        let mut entry = to_logged_history_entry(&history[1]);
        entry.item = Item::tool_result_error("call-1", "denied").into();
        log.push(LogEntry::ToolResultCorrected { ts: 1, entry });
        let corrected = restore_history_entries(session, segment, &log).unwrap();
        let error = TaskFeature::recover(session, segment, &log, &corrected).unwrap_err();
        assert!(error.contains("corrected") && error.contains(&history[1].annotation.entry_id.0));
    }
}
