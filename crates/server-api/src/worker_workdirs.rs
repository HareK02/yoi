//! Target-Worker connection management. These observations are not resource grants.
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use workdir::{WorkdirSessionCapabilities, WorkdirSessionEnvironment};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ManagedWorkerWorkdirTarget {
    pub runtime_id: String,
    pub worker_id: String,
}

/// The complete connection observation required by compare-and-replace. A new
/// lifetime gets a new connection ID even when alias and Workdir are unchanged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ManagedWorkerWorkdirConnection {
    pub connection_id: String,
    pub working_directory_id: String,
    pub capabilities: WorkdirSessionCapabilities,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ManagedWorkerWorkdirDesired {
    pub working_directory_id: String,
    pub capabilities: WorkdirSessionCapabilities,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ManagedWorkerWorkdirInspectRequest {
    pub target: ManagedWorkerWorkdirTarget,
    pub alias: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ManagedWorkerWorkdirInspection {
    pub workspace_id: String,
    pub target: ManagedWorkerWorkdirTarget,
    pub alias: String,
    pub connection: Option<ManagedWorkerWorkdirConnection>,
    /// Only an already-open session's observed environment. None means unknown,
    /// not unrestricted. No provider is opened merely to inspect a connection.
    pub environment: Option<WorkdirSessionEnvironment>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ManagedWorkerWorkdirMutationRequest {
    pub operation_id: String,
    pub target: ManagedWorkerWorkdirTarget,
    pub alias: String,
    /// Required on the wire, including explicit null for an absent connection.
    #[serde(deserialize_with = "required_nullable")]
    #[schemars(
        required,
        schema_with = "crate::required_nullable_schema::<ManagedWorkerWorkdirConnection>"
    )]
    pub expected_connection: Option<ManagedWorkerWorkdirConnection>,
    /// Required on the wire; null disconnects. Scope and cwd are deliberately not
    /// mutable here: provider, issued grant and inherited session ceilings remain
    /// independently enforced on use and Restore.
    #[serde(deserialize_with = "required_nullable")]
    #[schemars(
        required,
        schema_with = "crate::required_nullable_schema::<ManagedWorkerWorkdirDesired>"
    )]
    pub desired: Option<ManagedWorkerWorkdirDesired>,
}

impl ManagedWorkerWorkdirMutationRequest {
    /// Identity of the connection this exact Runtime child can publish. Pinning
    /// it before Runtime admission lets prospective handles reject every older
    /// canonical lifetime until receipt commit; it never grants access itself.
    pub fn prepared_connection(
        &self,
        runtime_child_id: &str,
    ) -> Option<ManagedWorkerWorkdirConnection> {
        self.desired.as_ref().map(|desired| {
            let unchanged = self.expected_connection.as_ref().filter(|expected| {
                expected.working_directory_id == desired.working_directory_id
                    && expected.capabilities == desired.capabilities
            });
            ManagedWorkerWorkdirConnection {
                connection_id: unchanged
                    .map(|connection| connection.connection_id.clone())
                    .unwrap_or_else(|| format!("connection:{runtime_child_id}")),
                working_directory_id: desired.working_directory_id.clone(),
                capabilities: desired.capabilities,
            }
        })
    }
}

/// Runtime-only admission repeats the exact active child. A validation-only
/// callback acquires no provider resource; it is required for disconnects too.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedWorkerWorkdirSourceRequest {
    pub child: runtime_api::WorkerWorkdirAttachmentsOperationRequest,
    pub prepare_source: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ManagedWorkerWorkdirPreparedSource {
    pub workspace_id: String,
    pub target: ManagedWorkerWorkdirTarget,
    pub runtime_child_id: String,
    pub alias: String,
    pub previous_connection: Option<ManagedWorkerWorkdirConnection>,
    pub connection: ManagedWorkerWorkdirConnection,
    /// Projection of the complete provider session retained by the Backend.
    /// Runtime never reconstructs its policy/lease from these display fields.
    pub environment: WorkdirSessionEnvironment,
}

fn required_nullable<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::deserialize(deserializer)
}

/// Read retained legacy evidence for the exact original request and caller.
/// New changes are not recorded here. Use inspection to read the current
/// connection; neither read dispatches or retries a mutation.
pub type ManagedWorkerWorkdirStatusRequest = ManagedWorkerWorkdirMutationRequest;

/// Null means no matching legacy record, not rejection or permission to resend.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(transparent)]
pub struct ManagedWorkerWorkdirStatusResponse(pub Option<ManagedWorkerWorkdirOperation>);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum ManagedWorkerWorkdirOperationState {
    /// Legacy saved intent, not proof of dispatch or application.
    Accepted,
    /// Runtime application and canonical link publication are confirmed, but
    /// release of the exact live reservation is not confirmed.
    Settling {
        connection: Option<ManagedWorkerWorkdirConnection>,
    },
    /// Runtime application, canonical link and reservation settlement are confirmed.
    Applied {
        connection: Option<ManagedWorkerWorkdirConnection>,
    },
    /// Known not applied. Transport errors and missing receipts are not failures.
    Failed { reason: String },
    /// May have taken effect. Inspect the current connection; do not resend
    /// a mutation to confirm its outcome.
    Unknown { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ManagedWorkerWorkdirOperation {
    pub workspace_id: String,
    pub request: ManagedWorkerWorkdirMutationRequest,
    pub state: ManagedWorkerWorkdirOperationState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<ChangeFailure>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_observation: Option<ChangeObservation>,
    /// Fresh read after a change response, independent of application and release.
    /// Legacy history/Status does not populate this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_connection: Option<CurrentConnectionObservation>,
}

/// Current state is not a receipt for the requested mutation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum CurrentConnectionObservation {
    Confirmed {
        connection: Option<ManagedWorkerWorkdirConnection>,
    },
    Unconfirmed {
        cause: protocol::control_failure::RuntimeControlCause,
    },
}

/// This response only; never part of a journal checkpoint. A confirmed Runtime
/// checkpoint does not certify the canonical link or release the Server fence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ChangeFailure {
    pub stage: ChangeStage,
    pub cause: ChangeCause,
    pub confirmed: Option<RuntimeCheckpoint>,
}

/// A Server journal error is not a Runtime failure. When recording a
/// refusal fails, both the refusal and the parent error are known.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged, deny_unknown_fields)]
pub enum ChangeCause {
    Control(protocol::control_failure::RuntimeControlCause),
    Parent {
        parent: ParentFailure,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rejection: Option<protocol::control_failure::RuntimeControlCause>,
    },
}

/// Only the error category, not a claim about transaction outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ParentFailure {
    StoreError,
    Conflict,
    CommitUnconfirmed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ChangeStage {
    DispatchIntent,
    Reservation,
    Application,
    ResourceRecheck,
    LinkCommit,
    SessionClose,
    Settlement,
    ReleaseCommit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeCheckpoint {
    ReservationRejected,
    Reserved,
    /// Explicit pre-publication refusal after reservation. Not release proof.
    ApplicationRejected,
    AppliedReleaseUnconfirmed,
    AppliedReleaseConfirmed,
}

/// Independent exact-child observation. No missing record or read error
/// negates an earlier checkpoint or proves that a dispatch did not happen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "result", rename_all = "snake_case", deny_unknown_fields)]
pub enum ChangeObservation {
    Confirmed {
        checkpoint: RuntimeCheckpoint,
    },
    AdmissionPending,
    NoMatchingReceipt,
    RequestConflict,
    InvalidSavedChild,
    Unavailable {
        cause: protocol::control_failure::RuntimeControlCause,
    },
}

/// A reference read, not a partial mutation or an exact-retry key. A correlation
/// pins one conflict; without it a removal query returns the last recorded one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged, deny_unknown_fields)]
pub enum WorkdirEvidenceRequest {
    Removal {
        target: ManagedWorkerWorkdirTarget,
        removal_operation_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        correlation: Option<String>,
    },
    Change {
        target: ManagedWorkerWorkdirTarget,
        change_operation_id: String,
    },
}

impl WorkdirEvidenceRequest {
    pub fn target(&self) -> &ManagedWorkerWorkdirTarget {
        match self {
            Self::Removal { target, .. } | Self::Change { target, .. } => target,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeCheckpoint {
    AcceptedApplicationUnconfirmed,
    ApplicationUnknown,
    NotApplied,
    AppliedReleaseUnconfirmed,
    AppliedReleaseConfirmed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChangeEvidence {
    pub change_operation_id: String,
    pub checkpoint: ChangeCheckpoint,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_observation: Option<ChangeObservation>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConflictEvidence {
    pub correlation: String,
    pub stage: protocol::control_failure::RemovalConflictStage,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemovalCheckpoint {
    Planned,
    Blocked,
    Executing,
    Failed,
    Stale,
    Succeeded,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemovalEvidence {
    pub removal_operation_id: String,
    pub plan: RemovalCheckpoint,
    pub recorded_conflict: Option<ConflictEvidence>,
}

/// Missing evidence is deliberately indistinguishable from a different owner
/// or target. Never expose connection, child request or raw failure text here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkdirEvidence {
    pub target: ManagedWorkerWorkdirTarget,
    pub removal: Option<RemovalEvidence>,
    pub change: Option<ChangeEvidence>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn disconnect() -> serde_json::Value {
        serde_json::json!({
            "operation_id": "disconnect-1",
            "target": {"runtime_id": "runtime", "worker_id": "worker"},
            "alias": "source", "expected_connection": null, "desired": null
        })
    }

    #[test]
    fn absence_must_be_explicit_and_caller_cannot_supply_authority_or_session_paths() {
        let wire = disconnect();
        let request: ManagedWorkerWorkdirMutationRequest =
            serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(request.expected_connection, None);
        for field in ["expected_connection", "desired"] {
            let mut missing = wire.clone();
            missing.as_object_mut().unwrap().remove(field);
            assert!(
                serde_json::from_value::<ManagedWorkerWorkdirMutationRequest>(missing).is_err()
            );
        }
        for field in ["source", "scope", "cwd", "force"] {
            let mut extra = wire.clone();
            extra[field] = "untrusted".into();
            assert!(serde_json::from_value::<ManagedWorkerWorkdirMutationRequest>(extra).is_err());
        }
    }

    #[test]
    fn schema_requires_the_nullable_connection_and_desired_observations() {
        let schema =
            serde_json::to_value(schemars::schema_for!(ManagedWorkerWorkdirMutationRequest))
                .unwrap();
        let required = schema["required"].as_array().unwrap();
        assert!(required.iter().any(|field| field == "expected_connection"));
        assert!(required.iter().any(|field| field == "desired"));
    }

    #[test]
    fn unknown_is_not_failed_or_applied_on_the_wire() {
        for state in [
            ManagedWorkerWorkdirOperationState::Accepted,
            ManagedWorkerWorkdirOperationState::Unknown {
                reason: "response_lost".into(),
            },
            ManagedWorkerWorkdirOperationState::Failed {
                reason: "stale_connection".into(),
            },
            ManagedWorkerWorkdirOperationState::Settling { connection: None },
            ManagedWorkerWorkdirOperationState::Applied { connection: None },
        ] {
            let wire = serde_json::to_value(&state).unwrap();
            assert_eq!(
                serde_json::from_value::<ManagedWorkerWorkdirOperationState>(wire).unwrap(),
                state
            );
        }
    }
}
