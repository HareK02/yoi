//! Read-only Flow metadata carried by the existing Worker state observation.
//!
//! Observations confer no start, transition, or replacement authority. Instance
//! status is independent of Worker lifecycle and must not be inferred from a state
//! name such as `complete`. Definitions are pinned, not resolved from the catalog
//! when a client reads this projection.

use serde::{Deserialize, Serialize};

/// Missing source observation is not evidence that a Worker has no Flow.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WorkerFlowObservation {
    #[default]
    Unavailable,
    None,
    Observed {
        flow: WorkerFlowState,
    },
}

/// Safe metadata only: no state instructions, verifier reasons, or input bodies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct WorkerFlowState {
    pub instance_id: String,
    pub definition_id: String,
    pub definition_digest: String,
    pub definition_name: String,
    pub current_state: String,
    pub current_state_terminal: bool,
    pub status: WorkerFlowStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum WorkerFlowStatus {
    Active,
    Completed,
    Cancelled,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{WorkerStateSnapshot, WorkerStatus};

    #[test]
    fn missing_flow_observation_is_unavailable_not_none() {
        let mut wire = serde_json::to_value(WorkerStateSnapshot::initial()).unwrap();
        wire.as_object_mut().unwrap().remove("flow");
        let snapshot: WorkerStateSnapshot = serde_json::from_value(wire).unwrap();
        assert_eq!(snapshot.flow, WorkerFlowObservation::Unavailable);
        assert_eq!(
            WorkerStateSnapshot::from(WorkerStatus::Stopped).flow,
            snapshot.flow
        );
    }

    #[test]
    fn no_flow_and_unavailable_have_distinct_wire_shapes() {
        for (observation, kind) in [
            (WorkerFlowObservation::None, "none"),
            (WorkerFlowObservation::Unavailable, "unavailable"),
        ] {
            let wire = serde_json::to_value(&observation).unwrap();
            assert_eq!(wire, serde_json::json!({ "kind": kind }));
            assert_eq!(
                serde_json::from_value::<WorkerFlowObservation>(wire).unwrap(),
                observation
            );
        }
    }

    #[test]
    fn observed_status_and_terminal_are_independent_of_worker_lifecycle() {
        for (status, terminal) in [
            (WorkerFlowStatus::Active, false),
            (WorkerFlowStatus::Completed, true),
            (WorkerFlowStatus::Cancelled, true),
        ] {
            let mut snapshot = WorkerStateSnapshot::initial();
            snapshot.flow = WorkerFlowObservation::Observed {
                flow: WorkerFlowState {
                    instance_id: "instance-1".into(),
                    definition_id: "builtin:example".into(),
                    definition_digest: "pinned-digest".into(),
                    definition_name: "example".into(),
                    current_state: "complete".into(),
                    current_state_terminal: terminal,
                    status,
                },
            };
            assert_eq!(snapshot.catalog_status(), WorkerStatus::Idle);
            let wire = serde_json::to_value(&snapshot).unwrap();
            assert_eq!(wire["flow"]["kind"], "observed");
            assert_eq!(wire["flow"]["flow"]["current_state_terminal"], terminal);
            assert_eq!(
                serde_json::from_value::<WorkerStateSnapshot>(wire).unwrap(),
                snapshot
            );
        }
    }
}
