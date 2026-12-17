use super::RuntimeControlCause;
use error_contract::{
    ContractError, CorrelationRef, Disclosure, FailureCause, FailureFacts, FailureIdentity,
    OperationContext,
};
use serde::de::value::{Error as ValueError, StrDeserializer};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemovalConflictStage {
    Prepare,
    Detach,
    MetadataCommit,
}

impl RemovalConflictStage {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Prepare => "prepare",
            Self::Detach => "detach",
            Self::MetadataCommit => "metadata_commit",
        }
    }

    fn evidence(self) -> &'static str {
        match self {
            Self::Prepare => {
                "The removal plan was saved. This attempt stopped before retention execution."
            }
            Self::Detach => "This attempt reached detach. Sessions may already have closed.",
            Self::MetadataCommit => {
                "This attempt received the Runtime result. The Backend metadata commit is not confirmed."
            }
        }
    }
}

/// Evidence for one attempt, not the current state of the removal or attachment.
/// Only project for a caller authorized to see this target and removal plan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemovalConflict {
    pub stage: RemovalConflictStage,
    pub operation_id: String,
    pub worker_id: Uuid,
    pub correlation: Uuid,
}

impl RemovalConflict {
    pub const CAUSE: RuntimeControlCause = RuntimeControlCause::RemovalManagedWorkdirConflict;

    pub fn from_received(facts: &FailureFacts<RuntimeControlCause>) -> Option<Self> {
        let context = facts.context();
        let [removal, target] = context.operations.as_slice() else {
            return None;
        };
        if *facts.cause() != Self::CAUSE
            || removal.operation != "worker_remove"
            || target.operation != "worker_target"
            || target.stage != "identified"
            || !context.causes.is_empty()
            || !context.diagnostics.is_empty()
            || context.supplementary_omitted
        {
            return None;
        }
        let canonical_uuid = |value: &str| {
            let id = Uuid::parse_str(value).ok()?;
            (id.to_string() == value).then_some(id)
        };
        let conflict = Self {
            stage: RemovalConflictStage::deserialize(StrDeserializer::<ValueError>::new(
                &removal.stage,
            ))
            .ok()?,
            operation_id: removal.operation_ref.clone()?,
            worker_id: canonical_uuid(target.operation_ref.as_deref()?)?,
            correlation: canonical_uuid(context.correlation.as_ref()?.as_str())?,
        };
        conflict.validate().ok()?;
        Some(conflict)
    }

    pub fn explanation(&self) -> Result<String, ContractError> {
        self.validate()?;
        Ok(format!(
            "{} {} Check WorkerWorkdirStatus with target Worker {} and removal_operation_id {}. Do not resend the removal. Support reference: {}.",
            Self::CAUSE.explanation(),
            self.stage.evidence(),
            self.worker_id,
            self.operation_id,
            self.correlation,
        ))
    }

    fn disclosure(&self) -> Result<Disclosure<RuntimeControlCause>, ContractError> {
        let mut disclosure = Disclosure::new(Self::CAUSE, self.explanation()?);
        let mut removal = OperationContext::new("worker_remove", self.stage.as_str())?;
        removal.operation_ref = Some(self.operation_id.clone());
        let mut target = OperationContext::new("worker_target", "identified")?;
        target.operation_ref = Some(self.worker_id.to_string());
        disclosure.context.operations = vec![removal, target];
        disclosure.context.correlation = Some(CorrelationRef::new(self.correlation.to_string())?);
        Ok(disclosure)
    }
}

impl FailureCause for RemovalConflict {
    fn identity(&self) -> FailureIdentity {
        Self::CAUSE.identity()
    }

    fn validate(&self) -> Result<(), ContractError> {
        let valid_id = self.operation_id.strip_prefix("wro_").is_some_and(|id| {
            id.len() == 32 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        });
        let uuid_v7 =
            |id: Uuid| id.get_version_num() == 7 && id.get_variant() == uuid::Variant::RFC4122;
        if !valid_id || !uuid_v7(self.worker_id) || !uuid_v7(self.correlation) {
            return Err(ContractError::InvalidDetails);
        }
        Ok(())
    }
}

macro_rules! project_conflict {
    ($($audience:ty),+ $(,)?) => {$(
        impl error_contract::ProjectFor<$audience> for RemovalConflict {
            type Authorization = ();
            type Details = RuntimeControlCause;
            fn disclose(
                &self,
                _: &FailureFacts<Self>,
                _: &(),
            ) -> Result<Disclosure<Self::Details>, ContractError> {
                self.disclosure()
            }
        }
    )+};
}
project_conflict!(
    error_contract::Browser,
    error_contract::Storage,
    error_contract::Tool
);
