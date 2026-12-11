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

/// Durable admission/input evidence, independent of delivery acknowledgement,
/// model execution, and settlement of the operation which carried this receipt.
/// Shared by Runtime success DTOs and typed control-error transport.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct WorkerSubmissionAck {
    pub submission_request_id: String,
    pub submission_id: String,
    pub disposition: crate::SubmissionDisposition,
    /// Outcome at observation time, not an immutable completion claim.
    pub outcome: SubmissionOutcome,
}

impl WorkerSubmissionAck {
    /// Bound identity metadata before disclosing it in a failure contract. Never
    /// attach input bodies, arbitrary diagnostics or provider error details.
    pub fn validate(&self) -> Result<(), error_contract::ContractError> {
        // Request identities are opaque caller metadata. Keep the original
        // bytes (including whitespace) rather than normalizing a saved receipt.
        for id in [&self.submission_request_id, &self.submission_id] {
            if id.is_empty() || id.len() > 512 {
                return Err(error_contract::ContractError::InvalidDetails);
            }
        }
        Ok(())
    }
}
