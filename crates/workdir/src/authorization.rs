//! Closed Host authorization observations carried with Workdir failures.
//!
//! These facts are diagnostics, never grants or retry instructions. A request
//! reference correlates a Host rejection with its operational log; it is not a
//! proof/JTI, an authority identity, or a Workdir operation identifier.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum HostAuthorizationClassification {
    Denied,
    Unavailable,
    Transport,
    InvalidResponse,
    OutcomeUnknown,
    Rejected,
    RequestFailed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum HostAuthorizationVerification {
    Unverified,
    SignatureVerified,
    RequestVerified,
}

impl HostAuthorizationVerification {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unverified => "unverified",
            Self::SignatureVerified => "signature_verified",
            Self::RequestVerified => "request_verified",
        }
    }
}

macro_rules! reasons {
    ($($variant:ident => $name:literal),+ $(,)?) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
        pub enum HostAuthorizationReason {
            $(#[serde(rename = $name)] $variant),+
        }
        impl HostAuthorizationReason {
            pub const fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $name),+ }
            }
        }
    };
}

reasons! {
    Invalid => "invalid",
    InvalidFormat => "invalid_format",
    InvalidEncoding => "invalid_encoding",
    MalformedClaims => "malformed_claims",
    InvalidRuntimePublicKey => "invalid_runtime_public_key",
    InvalidSignature => "invalid_signature",
    IssuerMismatch => "issuer_mismatch",
    AudienceMismatch => "audience_mismatch",
    WorkspaceMismatch => "workspace_mismatch",
    WorkerMismatch => "worker_mismatch",
    PermissionMismatch => "permission_mismatch",
    MethodMismatch => "method_mismatch",
    PathMismatch => "path_mismatch",
    BodyDigestMismatch => "body_digest_mismatch",
    IssuedInFuture => "issued_in_future",
    Expired => "expired",
    BackendAudienceUnavailable => "backend_audience_unavailable",
    RuntimeTrustAuthorityUnavailable => "runtime_trust_authority_unavailable",
    RuntimeTrustMissingOrRevoked => "runtime_trust_missing_or_revoked",
    ReplayAuthorityUnavailable => "replay_authority_unavailable",
    Replay => "replay",
    VerificationTimeOutOfRange => "verification_time_out_of_range",
    WorkerCatalogAuthorityUnavailable => "worker_catalog_authority_unavailable",
    WorkerReservationAuthorityUnavailable => "worker_reservation_authority_unavailable",
    WorkerCatalogMembership => "worker_catalog_membership",
    WorkerSingletonAuthorityUnavailable => "worker_singleton_authority_unavailable",
    WorkerSingletonAuthorityDenied => "worker_singleton_authority_denied",
    DbCapacityExceeded => "db_capacity_exceeded",
    DbExecutorUnavailable => "db_executor_unavailable",
    DbOperationOutcomeUnknown => "db_operation_outcome_unknown",
    DatabaseAuthorityUnavailable => "database_authority_unavailable",
    HostDenied => "host_authorization_denied",
    HostUnavailable => "host_authorization_unavailable",
    Transport => "host_authorization_transport",
    ResponseInvalid => "host_authorization_response_invalid",
    OutcomeUnknown => "host_authorization_outcome_unknown",
    Rejected => "host_authorization_rejected",
    RequestFailed => "host_authorization_request_failed",
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HostAuthorizationFailure {
    pub classification: HostAuthorizationClassification,
    pub reason: HostAuthorizationReason,
    pub verification: HostAuthorizationVerification,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_ref: Option<crate::diagnostic::OperationRef>,
}

impl HostAuthorizationFailure {
    pub fn is_consistent(self) -> bool {
        use HostAuthorizationClassification as C;
        use HostAuthorizationReason as R;
        let expected = match self.reason {
            R::BackendAudienceUnavailable
            | R::RuntimeTrustAuthorityUnavailable
            | R::ReplayAuthorityUnavailable
            | R::WorkerCatalogAuthorityUnavailable
            | R::WorkerReservationAuthorityUnavailable
            | R::WorkerSingletonAuthorityUnavailable
            | R::DbCapacityExceeded
            | R::DbExecutorUnavailable
            | R::DbOperationOutcomeUnknown
            | R::DatabaseAuthorityUnavailable
            | R::HostUnavailable => C::Unavailable,
            R::Transport => C::Transport,
            R::ResponseInvalid => C::InvalidResponse,
            R::OutcomeUnknown => C::OutcomeUnknown,
            R::Rejected => C::Rejected,
            R::RequestFailed => C::RequestFailed,
            _ => C::Denied,
        };
        if self.classification != expected {
            return false;
        }
        match self.reason {
            R::RuntimeTrustAuthorityUnavailable => {
                self.verification == HostAuthorizationVerification::Unverified
            }
            R::ReplayAuthorityUnavailable | R::Replay => {
                self.verification == HostAuthorizationVerification::RequestVerified
            }
            _ => true,
        }
    }

    pub fn local(
        classification: HostAuthorizationClassification,
        reason: HostAuthorizationReason,
    ) -> Self {
        Self {
            classification,
            reason,
            verification: HostAuthorizationVerification::Unverified,
            request_ref: None,
        }
    }

    pub const fn failure_reason(self) -> crate::WorkdirFailureReason {
        use crate::WorkdirFailureReason as R;
        match self.classification {
            HostAuthorizationClassification::Denied => R::HostAuthorizationDenied,
            HostAuthorizationClassification::Unavailable => R::HostAuthorizationUnavailable,
            HostAuthorizationClassification::Transport => R::HostAuthorizationTransport,
            HostAuthorizationClassification::InvalidResponse => R::HostAuthorizationResponseInvalid,
            HostAuthorizationClassification::OutcomeUnknown => R::HostAuthorizationOutcomeUnknown,
            HostAuthorizationClassification::Rejected => R::HostAuthorizationRejected,
            HostAuthorizationClassification::RequestFailed => R::HostAuthorizationRequestFailed,
        }
    }

    pub fn into_workdir_error(self) -> crate::WorkdirError {
        let source = match self.classification {
            HostAuthorizationClassification::Denied => {
                crate::WorkdirError::Denied("Host authorization refused the operation".into())
            }
            HostAuthorizationClassification::Unavailable => crate::WorkdirError::Unavailable(
                "Host authorization is unavailable; no provider dispatch occurred".into(),
            ),
            _ => crate::WorkdirError::NotDispatched,
        };
        crate::WorkdirError::HostAuthorizationContext {
            diagnostic: self,
            source: Box::new(source.with_failure_reason(self.failure_reason())),
        }
    }
}
