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
pub struct RemovalAttempt {
    pub cause: RuntimeControlCause,
    pub stage: RemovalConflictStage,
    pub operation_id: String,
    pub worker_id: Uuid,
    /// Historical conflict audit reference or a detach store-failure reference.
    pub correlation: Option<Uuid>,
}

impl RemovalAttempt {
    pub fn from_received(facts: &FailureFacts<RuntimeControlCause>) -> Option<Self> {
        let context = facts.context();
        let [removal, target] = context.operations.as_slice() else {
            return None;
        };
        if removal.operation != "worker_remove"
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
        let attempt = Self {
            cause: *facts.cause(),
            stage: RemovalConflictStage::deserialize(StrDeserializer::<ValueError>::new(
                &removal.stage,
            ))
            .ok()?,
            operation_id: removal.operation_ref.clone()?,
            worker_id: canonical_uuid(target.operation_ref.as_deref()?)?,
            correlation: match &context.correlation {
                None => None,
                Some(reference) => Some(canonical_uuid(reference.as_str())?),
            },
        };
        attempt.validate().ok()?;
        Some(attempt)
    }

    pub fn explanation(&self) -> Result<String, ContractError> {
        self.validate()?;
        let (cause, evidence) = match self.cause {
            RuntimeControlCause::RemovalStoreUnavailable => (
                "The removal plan was saved. The store failed during detach.",
                "Sessions may have closed. Attachment release and removal completion are unconfirmed.",
            ),
            _ => (self.cause.explanation(), self.stage.evidence()),
        };
        let mut explanation = format!(
            "{cause} {evidence} Check the saved plan with WorkerWorkdirStatus (target Worker {}, removal_operation_id {}). Do not resend the removal.",
            self.worker_id, self.operation_id,
        );
        if let Some(reference) = self.correlation {
            explanation.push_str(&format!(" Support reference: {reference}."));
        }
        Ok(explanation)
    }

    fn disclosure(&self) -> Result<Disclosure<RuntimeControlCause>, ContractError> {
        let mut disclosure = Disclosure::new(self.cause, self.explanation()?);
        let mut removal = OperationContext::new("worker_remove", self.stage.as_str())?;
        removal.operation_ref = Some(self.operation_id.clone());
        let mut target = OperationContext::new("worker_target", "identified")?;
        target.operation_ref = Some(self.worker_id.to_string());
        disclosure.context.operations = vec![removal, target];
        if let Some(reference) = self.correlation {
            disclosure.context.correlation = Some(CorrelationRef::new(reference.to_string())?);
        }
        Ok(disclosure)
    }
}

impl FailureCause for RemovalAttempt {
    fn identity(&self) -> FailureIdentity {
        self.cause.identity()
    }

    fn validate(&self) -> Result<(), ContractError> {
        match self.cause {
            RuntimeControlCause::RemovalManagedWorkdirConflict => (),
            RuntimeControlCause::RemovalStoreUnavailable
                if self.stage == RemovalConflictStage::Detach && self.correlation.is_some() =>
            {
                ()
            }
            _ => return Err(ContractError::InvalidDetails),
        }
        let valid_id = self.operation_id.strip_prefix("wro_").is_some_and(|id| {
            id.len() == 32 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        });
        let uuid_v7 =
            |id: Uuid| id.get_version_num() == 7 && id.get_variant() == uuid::Variant::RFC4122;
        if !valid_id || !uuid_v7(self.worker_id) || self.correlation.is_some_and(|id| !uuid_v7(id))
        {
            return Err(ContractError::InvalidDetails);
        }
        Ok(())
    }
}

macro_rules! project_attempt {
    ($($audience:ty),+ $(,)?) => {$(
        impl error_contract::ProjectFor<$audience> for RemovalAttempt {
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
project_attempt!(
    error_contract::Browser,
    error_contract::Storage,
    error_contract::Tool
);
