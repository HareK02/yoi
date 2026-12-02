//! Read-only projection from the pinned instance, not from mutable catalog sources.

use crate::{FlowInstanceStatus, FlowRuntimeState, FlowTransitionError};

/// Borrowed metadata with no instructions, input bodies, or verification details.
/// This projection is not persisted and owns no independent Flow lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FlowObservation<'a> {
    pub instance_id: &'a str,
    pub definition_id: &'a str,
    pub definition_digest: &'a str,
    pub definition_name: &'a str,
    pub current_state: &'a str,
    pub current_state_terminal: bool,
    pub status: FlowInstanceStatus,
}

impl FlowRuntimeState {
    /// Observe only this instance's pinned definition. Invalid/missing pinned
    /// state is an observation failure, not evidence of absence or termination.
    pub fn observation(&self) -> Result<FlowObservation<'_>, FlowTransitionError> {
        if self.instance.definition_digest != self.definition.content_digest {
            return Err(FlowTransitionError::DefinitionMismatch);
        }
        let state = self
            .definition
            .state(&self.instance.current_state)
            .ok_or_else(|| {
                FlowTransitionError::Invariant("pinned Flow current state is missing".into())
            })?;
        Ok(FlowObservation {
            instance_id: &self.instance.instance_id,
            definition_id: &self.instance.definition_id,
            definition_digest: &self.instance.definition_digest,
            definition_name: &self.definition.name,
            current_state: self.instance.current_state.as_str(),
            current_state_terminal: state.terminal,
            status: self.instance.status,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ConditionVerdict, FlowVerifierOutcome, ResolvedFlowSource, StateId,
        TransitionConditionResult, compile_flow_source,
    };

    fn source() -> ResolvedFlowSource {
        let definition = compile_flow_source(
            r#"{
                schema_version = 1;
                name = "example";
                initial = "complete";
                states = {
                    complete = {
                        instructions = "Private state instructions.";
                        transitions = {
                            finish = { target = "done"; condition = "Work has ended."; };
                        };
                    };
                    done = { instructions = ""; terminal = true; };
                };
            }"#,
        )
        .unwrap();
        ResolvedFlowSource {
            selector: "workspace:example".parse().unwrap(),
            workspace_id: "workspace-1".into(),
            flow_id: "flow-1".into(),
            content_digest: definition.content_digest.clone(),
            definition,
        }
    }

    #[test]
    fn observation_uses_pinned_definition_and_does_not_infer_complete_is_terminal() {
        let mut catalog = source();
        let (runtime, _) = FlowRuntimeState::start(&catalog, "instance-1").unwrap();
        let before = runtime.clone();
        catalog
            .definition
            .states
            .get_mut(&StateId::new("complete").unwrap())
            .unwrap()
            .terminal = true;
        catalog.definition.content_digest = "new-catalog-digest".into();
        let observed = runtime.observation().unwrap();
        assert_eq!(observed.instance_id, "instance-1");
        assert_eq!(observed.definition_id, "flow-1");
        assert_eq!(observed.definition_digest, before.definition.content_digest);
        assert_eq!(observed.definition_name, "example");
        assert_eq!(observed.current_state, "complete");
        assert!(!observed.current_state_terminal);
        assert_eq!(observed.status, FlowInstanceStatus::Active);
        assert_eq!(runtime, before);
        let restored: FlowRuntimeState =
            serde_json::from_str(&serde_json::to_string(&runtime).unwrap()).unwrap();
        assert_eq!(restored.observation().unwrap(), observed);
    }

    #[test]
    fn observation_tracks_completed_and_cancelled_instances_after_restore() {
        for (transition_id, expected_state, expected_status) in [
            ("finish", "done", FlowInstanceStatus::Completed),
            (
                crate::CANCEL_TRANSITION_ID,
                crate::CANCELLED_STATE_ID,
                FlowInstanceStatus::Cancelled,
            ),
        ] {
            let (mut runtime, _) = FlowRuntimeState::start(&source(), "instance-1").unwrap();
            let attempt = runtime
                .begin_or_recover_transition("attempt-1", "ready")
                .unwrap();
            let results = attempt
                .transitions
                .iter()
                .map(|transition| TransitionConditionResult {
                    transition_id: transition.transition_id.clone(),
                    verdict: if transition.transition_id.as_str() == transition_id {
                        ConditionVerdict::Met
                    } else {
                        ConditionVerdict::NotMet
                    },
                    rationale: "Private verification rationale.".into(),
                })
                .collect();
            runtime
                .resolve_active_transition("attempt-1", FlowVerifierOutcome::Completed { results })
                .unwrap();
            let observed = runtime.observation().unwrap();
            assert_eq!(observed.current_state, expected_state);
            assert!(observed.current_state_terminal);
            assert_eq!(observed.status, expected_status);
            let restored: FlowRuntimeState =
                serde_json::from_str(&serde_json::to_string(&runtime).unwrap()).unwrap();
            assert_eq!(restored.observation().unwrap(), observed);
        }
    }

    #[test]
    fn observation_rejects_inconsistent_pinned_definition_and_missing_current_state() {
        let (runtime, _) = FlowRuntimeState::start(&source(), "instance-1").unwrap();
        let mut mismatched = runtime.clone();
        mismatched.definition.content_digest = "different-digest".into();
        assert_eq!(
            mismatched.observation().unwrap_err(),
            FlowTransitionError::DefinitionMismatch
        );
        let mut missing = runtime;
        missing.instance.current_state = StateId::new("missing").unwrap();
        assert!(matches!(
            missing.observation(),
            Err(FlowTransitionError::Invariant(_))
        ));
    }
}
