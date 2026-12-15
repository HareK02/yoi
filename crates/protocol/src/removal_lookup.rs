use super::RuntimeControlCause;
use error_contract::{
    ContractError, CorrelationRef, Disclosure, FailureCause, FailureFacts, FailureIdentity,
    OperationContext,
};
use uuid::Uuid;

/// Request-scoped evidence. The server logs the authorized target against the
/// correlation; it is neither a retry key nor proof of an earlier operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RemovalLookup {
    pub cause: RuntimeControlCause,
    pub correlation: Uuid,
}

impl RemovalLookup {
    pub fn new(cause: RuntimeControlCause) -> Self {
        Self {
            cause,
            correlation: Uuid::now_v7(),
        }
    }

    pub fn from_received(facts: &FailureFacts<RuntimeControlCause>) -> Option<Self> {
        let [op] = facts.context().operations.as_slice() else {
            return None;
        };
        if op.operation != "worker_remove"
            || op.stage != "target_lookup"
            || op.operation_ref.is_some()
        {
            return None;
        }
        let value = facts.context().correlation.as_ref()?.as_str();
        let correlation = Uuid::parse_str(value).ok()?;
        if correlation.get_version_num() != 7 || correlation.to_string() != value {
            return None;
        }
        Some(Self {
            cause: *facts.cause(),
            correlation,
        })
    }

    fn disclosure(self) -> Result<Disclosure<RuntimeControlCause>, ContractError> {
        let mut disclosure = Disclosure::new(
            self.cause,
            format!(
                "Worker removal target lookup: {} No removal outcome is confirmed. Check the saved removal in the cleanup plan before retrying. Support reference: {}.",
                self.cause.explanation(),
                self.correlation,
            ),
        );
        disclosure
            .context
            .operations
            .push(OperationContext::new("worker_remove", "target_lookup")?);
        disclosure.context.correlation = Some(CorrelationRef::new(self.correlation.to_string())?);
        Ok(disclosure)
    }
}

impl FailureCause for RemovalLookup {
    fn identity(&self) -> FailureIdentity {
        self.cause.identity()
    }
    fn validate(&self) -> Result<(), ContractError> {
        self.cause.validate()
    }
}

impl error_contract::ProjectFor<error_contract::Browser> for RemovalLookup {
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

impl error_contract::ProjectFor<error_contract::Storage> for RemovalLookup {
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

impl error_contract::ProjectFor<error_contract::Tool> for RemovalLookup {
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
