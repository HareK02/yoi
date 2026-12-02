//! Submit receipt facts, separate from Worker lifecycle and model execution.
//!
//! A start disposition acknowledges admission, not input commit. Reconnect and
//! exact receipt reconciliation use the same saved outcome. Failure reasons are
//! closed metadata: input bodies, selectors, provider diagnostics and paths must
//! not be copied into them.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(tag = "stage", rename_all = "snake_case")]
pub enum SubmissionOutcome {
    /// Accepted but no input commit has been observed. Not proof of model start.
    #[default]
    Accepted,
    /// The typed user input and its receipt checkpoint committed atomically.
    /// This does not claim that the provider started or completed processing.
    InputCommitted,
    /// Terminal for this request identity. Exact retry must not activate again.
    FailedBeforeCommit { reason: SubmissionFailureReason },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum SubmissionFailureReason {
    ActiveFlow,
    FlowResolution,
    InputValidation,
    InputPreparation,
    Persistence,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct SubmissionOutcomeSummary {
    pub submission_request_id: String,
    pub submission_id: String,
    pub outcome: SubmissionOutcome,
}
