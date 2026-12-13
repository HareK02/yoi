use std::collections::VecDeque;
use std::sync::{
    Arc, OnceLock, RwLock,
    atomic::{AtomicBool, Ordering},
};

use protocol::{
    WorkerCommandAcknowledgement, WorkerCommandDisposition, WorkerCommandEnvelope,
    WorkerCommandKind, WorkerState, WorkerStateSnapshot, WorkerStatus,
};
use serde_json::json;
use session_store::SegmentId;

use crate::fs_view::WorkerFsView;

const COMPLETED_COMMAND_RETENTION: usize = 256;

struct AcceptedWorkerCommand {
    envelope: WorkerCommandEnvelope,
    kind: WorkerCommandKind,
    acknowledgement: Option<WorkerCommandAcknowledgement>,
    replies: Vec<crate::controller::commands::CommandReply>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WorkerCommandAdmission {
    Accepted,
    Retry,
    Conflict,
    StaleCommandId,
}

/// Read-only observation of a Controller, shared with handles and IPC.
///
/// The Controller retains a separate private update capability. Cloning a
/// [`crate::WorkerHandle`] or this observation never grants snapshot mutation.
///
/// ```compile_fail,E0599
/// fn overwrite(handle: &worker::WorkerHandle) {
///     handle.shared_state.transition(protocol::WorkerState::Idle);
/// }
/// ```
///
/// `WorkerStateSnapshot` is the sole live execution-state authority. Runtime
/// catalog status remains a separate lifecycle projection because `Stopped`
/// describes the execution handle rather than a live controller state.
pub struct WorkerSharedState {
    pub worker_name: String,
    pub segment_id: SegmentId,
    pub manifest_toml: String,
    greeting: RwLock<protocol::Greeting>,
    state: RwLock<WorkerStateSnapshot>,
    accepted_commands: RwLock<VecDeque<AcceptedWorkerCommand>>,
    /// Worker-from-the-inside view of the filesystem. Set once in
    /// `WorkerController::start` after the local WorkdirSession provider is
    /// materialised, and read from the IPC server layer to answer
    /// `ListCompletions` queries without going through the controller. It is
    /// unset only in unit tests that construct `WorkerSharedState` directly.
    fs_view: OnceLock<WorkerFsView>,
    feature_invocations: RwLock<crate::feature::FeatureInvocationRegistry>,
    flow_transition_enabled: AtomicBool,
    pub(crate) subject_release: OnceLock<std::sync::Arc<crate::subject_release::ReleaseControl>>,
}

impl WorkerSharedState {
    fn new(
        worker_name: String,
        segment_id: SegmentId,
        manifest_toml: String,
        greeting: protocol::Greeting,
    ) -> Self {
        Self {
            worker_name,
            segment_id,
            manifest_toml,
            greeting: RwLock::new(greeting),
            state: RwLock::new(WorkerStateSnapshot::initial()),
            accepted_commands: RwLock::new(VecDeque::new()),
            fs_view: OnceLock::new(),
            feature_invocations: RwLock::new(crate::feature::FeatureInvocationRegistry::default()),
            flow_transition_enabled: AtomicBool::new(false),
            subject_release: OnceLock::new(),
        }
    }

    /// Borrow the attached `WorkerFsView`, if any. Returns `None` for unit
    /// tests that didn't wire one up.
    pub fn fs_view(&self) -> Option<&WorkerFsView> {
        self.fs_view.get()
    }

    pub fn feature_invocations(&self) -> crate::feature::FeatureInvocationRegistry {
        self.feature_invocations
            .read()
            .expect("feature invocation registry lock poisoned")
            .clone()
    }

    pub fn flow_transition_enabled(&self) -> bool {
        self.flow_transition_enabled.load(Ordering::Acquire)
    }

    pub fn greeting(&self) -> protocol::Greeting {
        self.greeting
            .read()
            .expect("worker greeting lock poisoned")
            .clone()
    }

    pub(crate) fn command_acknowledgement(
        &self,
        command_id: u64,
        kind: WorkerCommandKind,
    ) -> Option<WorkerCommandAcknowledgement> {
        self.accepted_commands
            .read()
            .expect("worker command ledger lock poisoned")
            .iter()
            .find(|command| command.envelope.command_id == command_id && command.kind == kind)
            .and_then(|command| command.acknowledgement.clone())
    }

    #[cfg(test)]
    pub(crate) fn command_result(
        &self,
        command_id: u64,
    ) -> Option<Option<WorkerCommandDisposition>> {
        self.accepted_commands
            .read()
            .expect("worker command ledger lock poisoned")
            .iter()
            .find(|command| command.envelope.command_id == command_id)
            .map(|command| command.acknowledgement.as_ref().map(|ack| ack.disposition))
    }

    pub fn snapshot(&self) -> WorkerStateSnapshot {
        self.state
            .read()
            .expect("worker state lock poisoned; refusing an inferred fallback state")
            .clone()
    }

    /// Runtime catalog projection. This must not be used as live command
    /// admission authority.
    pub fn catalog_status(&self) -> WorkerStatus {
        self.snapshot().catalog_status()
    }

    /// Serialize the runtime-directory lifecycle projection as JSON while
    /// retaining the full state snapshot for diagnostics and reconnects.
    pub fn status_json(&self) -> String {
        let snapshot = self.snapshot();
        json!({
            "state": snapshot.catalog_status(),
            "worker_state": snapshot,
            "segment_id": self.segment_id.to_string(),
            "worker_name": self.worker_name,
        })
        .to_string()
    }
}

// Exhaustion must fail closed before mutation rather than wrap and make a new
// snapshot appear older than an already observed value.
fn next_state_sequence(snapshot: &WorkerStateSnapshot) -> u64 {
    snapshot
        .state_sequence
        .checked_add(1)
        .expect("worker source sequence exhausted")
}

/// Controller-owned update capability; no conversion from a public read handle.
#[derive(Clone)]
pub(crate) struct WorkerStateOwner(Arc<WorkerSharedState>);

impl std::ops::Deref for WorkerStateOwner {
    type Target = WorkerSharedState;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl WorkerStateOwner {
    pub(crate) fn new(
        worker_name: String,
        segment_id: SegmentId,
        manifest_toml: String,
        greeting: protocol::Greeting,
    ) -> Self {
        Self(Arc::new(WorkerSharedState::new(
            worker_name,
            segment_id,
            manifest_toml,
            greeting,
        )))
    }

    pub(crate) fn reader(&self) -> Arc<WorkerSharedState> {
        self.0.clone()
    }

    /// Attach the Worker's filesystem view. Called once during controller
    /// startup. Subsequent calls are silently ignored (`OnceLock`).
    pub(crate) fn set_fs_view(&self, view: WorkerFsView) {
        let _ = self.fs_view.set(view);
    }

    pub(crate) fn set_feature_invocations(
        &self,
        registry: crate::feature::FeatureInvocationRegistry,
    ) {
        *self
            .feature_invocations
            .write()
            .expect("feature invocation registry lock poisoned") = registry;
    }

    pub(crate) fn enable_flow_transition(&self) {
        self.flow_transition_enabled.store(true, Ordering::Release);
    }

    pub(crate) fn update_greeting(&self, greeting: protocol::Greeting) {
        *self
            .greeting
            .write()
            .expect("worker greeting lock poisoned") = greeting;
    }

    pub(crate) fn update_context_usage(
        &self,
        tokens: Option<u64>,
        source: protocol::ContextTokenSource,
    ) {
        let mut greeting = self
            .greeting
            .write()
            .expect("worker greeting lock poisoned");
        greeting.context_tokens = tokens.unwrap_or_default();
        greeting.context_usage = tokens.map(|tokens| protocol::ContextUsage { tokens, source });
    }

    pub(crate) fn update_flow(
        &self,
        flow: protocol::WorkerFlowObservation,
    ) -> Option<WorkerStateSnapshot> {
        let mut snapshot = self.state.write().expect("worker state lock poisoned");
        if snapshot.flow == flow {
            return None;
        }
        snapshot.state_sequence = next_state_sequence(&snapshot);
        snapshot.flow = flow;
        Some(snapshot.clone())
    }

    pub(crate) fn transition(&self, state: WorkerState) -> WorkerStateSnapshot {
        let mut snapshot = self
            .state
            .write()
            .expect("worker state lock poisoned; refusing an inferred fallback state");
        if snapshot.state != state {
            snapshot.state_sequence = next_state_sequence(&snapshot);
            snapshot.state = state;
        }
        snapshot.clone()
    }

    /// Publish the post-Run state and the exact Submit request whose controller
    /// invocation has returned. Updating both in one snapshot prevents observers
    /// from treating an earlier Idle state as evidence for a later Run.
    pub(crate) fn finish_submission_run(
        &self,
        state: WorkerState,
        submission_request_id: String,
    ) -> WorkerStateSnapshot {
        let mut snapshot = self
            .state
            .write()
            .expect("worker state lock poisoned; refusing an inferred fallback state");
        if snapshot.state != state
            || snapshot.last_finished_submission_request_id.as_ref() != Some(&submission_request_id)
        {
            snapshot.state_sequence = next_state_sequence(&snapshot);
            snapshot.state = state;
            snapshot.last_finished_submission_request_id = Some(submission_request_id);
        }
        snapshot.clone()
    }

    pub(crate) fn admit_command(
        &self,
        envelope: WorkerCommandEnvelope,
        kind: WorkerCommandKind,
    ) -> WorkerCommandAdmission {
        let mut snapshot = self
            .state
            .write()
            .expect("worker state lock poisoned; refusing command admission");
        let mut accepted = self
            .accepted_commands
            .write()
            .expect("worker command ledger lock poisoned; refusing command admission");
        if let Some(existing) = accepted
            .iter()
            .find(|accepted| accepted.envelope.command_id == envelope.command_id)
        {
            return if existing.envelope == envelope && existing.kind == kind {
                WorkerCommandAdmission::Retry
            } else {
                WorkerCommandAdmission::Conflict
            };
        }
        if envelope.command_id <= snapshot.last_command_id {
            return WorkerCommandAdmission::StaleCommandId;
        }

        snapshot.state_sequence = next_state_sequence(&snapshot);
        snapshot.last_command_id = envelope.command_id;
        accepted.push_back(AcceptedWorkerCommand {
            envelope,
            kind,
            acknowledgement: None,
            replies: Vec::new(),
        });
        WorkerCommandAdmission::Accepted
    }

    pub(crate) fn admit_host_command(
        &self,
        kind: WorkerCommandKind,
    ) -> Option<WorkerCommandEnvelope> {
        let mut snapshot = self
            .state
            .write()
            .expect("worker state lock poisoned; refusing command issuance");
        let mut accepted = self
            .accepted_commands
            .write()
            .expect("worker command ledger lock poisoned");
        let command_id = snapshot.last_command_id.checked_add(1)?;
        let envelope = WorkerCommandEnvelope::new(command_id);
        snapshot.state_sequence = next_state_sequence(&snapshot);
        snapshot.last_command_id = command_id;
        accepted.push_back(AcceptedWorkerCommand {
            envelope,
            kind,
            acknowledgement: None,
            replies: Vec::new(),
        });
        Some(envelope)
    }

    pub(crate) fn register_command_reply(
        &self,
        command_id: u64,
        kind: WorkerCommandKind,
        reply: crate::controller::commands::CommandReply,
    ) {
        let mut accepted = self
            .accepted_commands
            .write()
            .expect("worker command ledger lock poisoned");
        if let Some(command) = accepted
            .iter_mut()
            .find(|command| command.envelope.command_id == command_id && command.kind == kind)
        {
            if let Some(acknowledgement) = &command.acknowledgement {
                let _ = reply.send(Ok(acknowledgement.clone()));
            } else {
                command.replies.retain(|reply| !reply.is_closed());
                command.replies.push(reply);
            }
        }
    }

    pub(crate) fn close_command_replies(&self) {
        for command in self
            .accepted_commands
            .write()
            .expect("worker command ledger lock poisoned")
            .iter_mut()
        {
            command.replies.clear();
        }
    }

    pub(crate) fn complete_command(
        &self,
        command_id: u64,
        kind: WorkerCommandKind,
        disposition: WorkerCommandDisposition,
    ) -> WorkerCommandAcknowledgement {
        // Snapshot before locking the ledger, matching admission's lock order.
        let acknowledgement = WorkerCommandAcknowledgement {
            command_id,
            command: kind,
            disposition,
            state: self.snapshot(),
        };
        if !matches!(
            disposition,
            WorkerCommandDisposition::Accepted | WorkerCommandDisposition::InvalidState
        ) {
            return acknowledgement;
        }
        let mut accepted = self
            .accepted_commands
            .write()
            .expect("worker command ledger lock poisoned");
        let acknowledgement = if let Some(command) = accepted
            .iter_mut()
            .find(|command| command.envelope.command_id == command_id && command.kind == kind)
        {
            let acknowledgement = command
                .acknowledgement
                .get_or_insert(acknowledgement)
                .clone();
            for reply in command.replies.drain(..) {
                let _ = reply.send(Ok(acknowledgement.clone()));
            }
            acknowledgement
        } else {
            acknowledgement
        };
        while accepted
            .iter()
            .filter(|command| command.acknowledgement.is_some())
            .count()
            > COMPLETED_COMMAND_RETENTION
        {
            let Some(index) = accepted
                .iter()
                .position(|command| command.acknowledgement.is_some())
            else {
                break;
            };
            accepted.remove(index);
        }
        acknowledgement
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::{WorkerBusyState, WorkerMaintenanceState, WorkerRunState};

    fn test_state() -> WorkerStateOwner {
        WorkerStateOwner::new(
            "test-worker".into(),
            session_store::new_segment_id(),
            "[engine]\nname = \"test-worker\"".into(),
            test_greeting(),
        )
    }

    fn test_greeting() -> protocol::Greeting {
        protocol::Greeting {
            worker_name: "test-worker".into(),
            cwd: "/tmp".into(),
            provider: "anthropic".into(),
            model: "claude".into(),
            scope_summary: String::new(),
            tools: Vec::new(),
            context_window: 200_000,
            context_tokens: 0,
            reasoning: None,
            context_usage: None,
        }
    }

    #[test]
    fn current_context_usage_is_reflected_in_reconnect_greeting() {
        let state = test_state();
        state.update_context_usage(Some(42_000), protocol::ContextTokenSource::Measured);

        let greeting = state.greeting();
        assert_eq!(greeting.context_tokens, 42_000);
        assert_eq!(
            greeting.context_usage,
            Some(protocol::ContextUsage {
                tokens: 42_000,
                source: protocol::ContextTokenSource::Measured,
            })
        );

        state.update_context_usage(None, protocol::ContextTokenSource::Measured);
        let greeting = state.greeting();
        assert_eq!(greeting.context_tokens, 0);
        assert_eq!(greeting.context_usage, None);
    }

    #[test]
    fn initial_snapshot_is_idle() {
        let state = test_state();
        assert_eq!(state.snapshot(), WorkerStateSnapshot::initial());
        assert_eq!(state.catalog_status(), WorkerStatus::Idle);
    }

    #[test]
    fn snapshot_state_sequence_advances_only_for_changed_content() {
        let owner = test_state();
        let reader = owner.reader();
        assert_eq!(reader.snapshot().state_sequence, 0);
        assert_eq!(owner.transition(WorkerState::Idle), reader.snapshot());
        assert_eq!(reader.snapshot().state_sequence, 0);

        let running = WorkerState::Busy(WorkerBusyState::Run(WorkerRunState::Running));
        let run = owner.transition(running.clone());
        assert_eq!(run.state_sequence, 1);
        assert_eq!(owner.transition(running), run);
        assert_eq!(run.last_command_id, 0);

        let finished = owner.finish_submission_run(WorkerState::Idle, "submit-1".into());
        assert_eq!(
            finished.state_sequence, 2,
            "state and finished identity are one mutation"
        );
        assert_eq!(finished.last_command_id, 0);
        assert_eq!(reader.snapshot(), finished);
        assert_eq!(
            owner.finish_submission_run(WorkerState::Idle, "submit-1".into()),
            finished
        );
        let next_finished = owner.finish_submission_run(WorkerState::Idle, "submit-2".into());
        assert_eq!(
            next_finished.state_sequence, 3,
            "new finished identity changes an already Idle snapshot"
        );
        assert_eq!(
            next_finished.last_finished_submission_request_id.as_deref(),
            Some("submit-2")
        );
        assert_eq!(owner.transition(WorkerState::Idle), next_finished);
    }

    #[test]
    fn command_identity_changes_state_sequence_but_retry_conflict_stale_and_ack_do_not() {
        let owner = test_state();
        assert_eq!(
            owner.admit_command(WorkerCommandEnvelope::new(50), WorkerCommandKind::Pause),
            WorkerCommandAdmission::Accepted
        );
        let admitted = owner.snapshot();
        assert_eq!(admitted.state_sequence, 1);
        assert_eq!(admitted.last_command_id, 50);
        assert_eq!(admitted.state, WorkerState::Idle);
        let acknowledgement = owner.complete_command(
            50,
            WorkerCommandKind::Pause,
            WorkerCommandDisposition::InvalidState,
        );
        assert_eq!(acknowledgement.state, admitted);
        for (id, kind, expected) in [
            (50, WorkerCommandKind::Pause, WorkerCommandAdmission::Retry),
            (
                50,
                WorkerCommandKind::Cancel,
                WorkerCommandAdmission::Conflict,
            ),
            (
                49,
                WorkerCommandKind::Pause,
                WorkerCommandAdmission::StaleCommandId,
            ),
        ] {
            assert_eq!(
                owner.admit_command(WorkerCommandEnvelope::new(id), kind),
                expected
            );
            assert_eq!(owner.snapshot(), admitted);
        }
        let host = owner.admit_host_command(WorkerCommandKind::Cancel).unwrap();
        assert_eq!(host.command_id, 51);
        assert_eq!(owner.snapshot().state_sequence, 2);
        let running = owner.transition(WorkerState::Busy(WorkerBusyState::Run(
            WorkerRunState::Running,
        )));
        assert_eq!(running.last_command_id, 51);
        assert_eq!(running.state_sequence, 3);
        assert_eq!(
            owner
                .command_acknowledgement(50, WorkerCommandKind::Pause)
                .unwrap()
                .state,
            admitted,
            "replayed command evidence must retain its original snapshot source sequence"
        );
    }

    #[test]
    fn snapshot_state_sequence_exhaustion_fails_closed_without_wrapping() {
        let owner = test_state();
        owner.state.write().unwrap().state_sequence = u64::MAX;
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            owner.transition(WorkerState::Busy(WorkerBusyState::Run(
                WorkerRunState::Running,
            )))
        }));
        assert!(outcome.is_err());
        let poisoned = owner.state.read().unwrap_err();
        let unchanged = poisoned.into_inner();
        assert_eq!(unchanged.state_sequence, u64::MAX);
        assert_eq!(unchanged.state, WorkerState::Idle);
    }

    #[test]
    fn transitions_publish_full_state() {
        let state = test_state();
        let running = WorkerState::Busy(WorkerBusyState::Run(WorkerRunState::Running));
        assert_eq!(state.transition(running.clone()).state, running);

        let paused = WorkerState::Busy(WorkerBusyState::Run(WorkerRunState::Paused));
        let snapshot = state.transition(paused.clone());
        assert_eq!(snapshot.state, paused);
        assert_eq!(snapshot.last_command_id, 0);
        assert_eq!(state.catalog_status(), WorkerStatus::Paused);

        let finished = state.finish_submission_run(WorkerState::Idle, "request-1".to_string());
        assert_eq!(finished.state, WorkerState::Idle);
        assert_eq!(
            finished.last_finished_submission_request_id.as_deref(),
            Some("request-1")
        );
        assert_eq!(finished.last_command_id, 0);
    }

    #[test]
    fn accepted_command_identity_advances_last_id_and_detects_reuse_conflicts() {
        let state = test_state();
        let envelope = WorkerCommandEnvelope { command_id: 9 };
        assert_eq!(
            state.admit_command(envelope, WorkerCommandKind::Pause),
            WorkerCommandAdmission::Accepted
        );
        assert_eq!(
            state.snapshot(),
            WorkerStateSnapshot {
                state_sequence: 1,
                last_command_id: 9,
                last_finished_submission_request_id: None,
                flow: protocol::WorkerFlowObservation::Unavailable,
                state: WorkerState::Idle,
            }
        );
        assert_eq!(state.command_result(9), Some(None));
        state.complete_command(
            9,
            WorkerCommandKind::Pause,
            WorkerCommandDisposition::Accepted,
        );
        assert_eq!(
            state.command_result(9),
            Some(Some(WorkerCommandDisposition::Accepted))
        );
        assert_eq!(
            state.admit_command(envelope, WorkerCommandKind::Pause),
            WorkerCommandAdmission::Retry
        );
        assert_eq!(
            state.admit_command(envelope, WorkerCommandKind::Cancel),
            WorkerCommandAdmission::Conflict
        );
        assert_eq!(state.snapshot().last_command_id, 9);
    }

    #[test]
    fn evicted_completed_command_stays_stale_without_readmitting_effects() {
        let state = test_state();
        for command_id in 1..=(COMPLETED_COMMAND_RETENTION as u64 + 1) {
            assert_eq!(
                state.admit_command(
                    WorkerCommandEnvelope::new(command_id),
                    WorkerCommandKind::Pause
                ),
                WorkerCommandAdmission::Accepted
            );
            state.complete_command(
                command_id,
                WorkerCommandKind::Pause,
                WorkerCommandDisposition::InvalidState,
            );
        }
        assert_eq!(state.command_result(1), None);
        assert_eq!(
            state.admit_command(WorkerCommandEnvelope::new(1), WorkerCommandKind::Pause),
            WorkerCommandAdmission::StaleCommandId
        );
        assert_eq!(
            state.command_result(2),
            Some(Some(WorkerCommandDisposition::InvalidState))
        );
    }

    #[test]
    fn status_json_contains_full_snapshot_and_catalog_projection() {
        let state = test_state();
        state.transition(WorkerState::Busy(WorkerBusyState::Maintenance(
            WorkerMaintenanceState::Compacting,
        )));
        let parsed: serde_json::Value = serde_json::from_str(&state.status_json()).unwrap();
        assert_eq!(parsed["state"], "running");
        assert_eq!(
            parsed["worker_state"],
            json!({
                "state_sequence": 1,
                "last_command_id": 0,
                "flow": { "kind": "unavailable" },
                "state": {
                    "kind": "busy",
                    "state": { "kind": "maintenance", "state": "compacting" }
                }
            })
        );
        assert_eq!(parsed["worker_name"], "test-worker");
        assert!(parsed["segment_id"].is_string());
    }
}
