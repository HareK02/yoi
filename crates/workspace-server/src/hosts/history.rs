//! History has two disjoint failure channels: an owner's typed observation
//! and failure to obtain one. Never infer the former from an HTTP status.
use super::{EmbeddedRuntimeError, RemoteRuntimeApiError};
use runtime_api::client_support::{ClientError, ClientFailure};
use runtime_api::{
    WorkerSessionHistoryAvailability as Observation,
    WorkerSessionHistoryUnavailableReason as Reason,
};
use server_api::{HistoryReadDetail, HistoryReadError};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryFailure {
    Workspace,
    Hidden,
    Dispatch,
    Execution,
    Setup,
    Connect,
    Transport,
    Timeout,
    Interrupted,
    BodyTimeout,
    TooLarge,
    InvalidResponse,
    Rejected,
    Runtime,
}

impl HistoryFailure {
    pub(super) fn embedded(error: EmbeddedRuntimeError) -> Self {
        match error {
            EmbeddedRuntimeError::WorkerNotFound { .. }
            | EmbeddedRuntimeError::WorkspaceOwnerMismatch { .. } => Self::Hidden,
            _ => Self::Runtime,
        }
    }

    pub(super) fn remote(error: RemoteRuntimeApiError) -> Self {
        use ClientFailure as F;
        let RemoteRuntimeApiError::Client(error) = error else {
            return Self::Setup;
        };
        // Even a truncated denial must not distinguish a concealed Worker
        // from a registry miss. The peer's diagnostics are not public data.
        let failure = match error {
            ClientError::Public { status, .. } => {
                return match status.as_u16() {
                    401 | 403 | 404 => Self::Hidden,
                    500..=599 => Self::Runtime,
                    _ => Self::Rejected,
                };
            }
            ClientError::Failure(failure) => failure,
        };
        if matches!(failure.received_status(), Some(401 | 403 | 404)) {
            return Self::Hidden;
        }
        match failure {
            F::Authorization => Self::Hidden,
            F::RequestEncoding => Self::Setup,
            F::Connect => Self::Connect,
            F::Transport => Self::Transport,
            F::Timeout => Self::Timeout,
            F::BodyTimeout { .. } => Self::BodyTimeout,
            F::BodyTransport { .. } => Self::Interrupted,
            F::ResponseTooLarge { .. } => Self::TooLarge,
            F::UnexpectedStatus { .. } => Self::Rejected,
            _ => Self::InvalidResponse,
        }
    }

    pub(crate) fn public(self) -> HistoryReadError {
        let (status, code, stage) = match self {
            Self::Workspace => (404, "workspace_not_found", None),
            Self::Hidden => (404, "worker_not_found", None),
            Self::Dispatch => (503, "history_dispatch_failed", Some("server")),
            Self::Execution => (503, "history_execution_failed", Some("server")),
            Self::Setup => (503, "history_setup_failed", Some("request")),
            Self::Connect => (502, "history_connect_failed", Some("request")),
            Self::Transport => (502, "history_transport_failed", Some("request")),
            Self::Timeout => (504, "history_timeout", Some("request")),
            Self::Interrupted => (502, "history_interrupted", Some("response")),
            Self::BodyTimeout => (504, "history_timeout", Some("response")),
            Self::TooLarge => (502, "history_response_limit", Some("response")),
            Self::InvalidResponse => (502, "history_invalid_response", Some("response")),
            Self::Rejected => (502, "history_rejected", Some("response")),
            Self::Runtime => (502, "history_runtime_failed", Some("runtime")),
        };
        let message = match self {
            Self::Workspace => "Workspace was not found",
            Self::Hidden => "Worker was not found in this Workspace",
            _ => "Worker Session history request failed",
        };
        if let Some(stage) = stage {
            tracing::warn!(stage, code, "History read failed");
        }
        HistoryReadError {
            status,
            error: HistoryReadDetail {
                code: code.into(),
                message: message.into(),
                stage: stage.map(String::from),
            },
        }
    }

    pub(crate) fn sanitize(observation: Observation) -> Observation {
        let Observation::Unavailable { reason, .. } = observation else {
            return observation;
        };
        let message = match reason {
            Reason::RetentionMissing => "No retained history is available",
            Reason::ActivePointerMissing => "The active history reference is unavailable",
            Reason::CorruptLog => "The history log is corrupt",
            Reason::MigrationRequired => "History requires migration",
            Reason::RetentionExpired => "History retention has expired",
            Reason::StorageUnavailable => "History storage is unavailable",
            Reason::InvalidCursor => "Invalid history cursor",
            Reason::ResourceLimit => "History exceeds the resource limit",
            Reason::Unsupported => "History paging is not supported",
        };
        Observation::Unavailable {
            reason,
            message: message.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn console_history_transport_evidence_never_infers_retention_or_support() {
        use ClientFailure as F;
        for (failure, code, stage) in [
            (F::Connect, "history_connect_failed", "request"),
            (F::Timeout, "history_timeout", "request"),
            (
                F::BodyTimeout { status: 200 },
                "history_timeout",
                "response",
            ),
            (
                F::BodyTransport { status: 200 },
                "history_interrupted",
                "response",
            ),
            (
                F::ErrorResponseDecode { status: 405 },
                "history_invalid_response",
                "response",
            ),
            (
                F::ErrorResponseDecode { status: 502 },
                "history_invalid_response",
                "response",
            ),
        ] {
            let public = HistoryFailure::remote(RemoteRuntimeApiError::Client(
                ClientError::Failure(failure),
            ))
            .public();
            let wire = serde_json::json!({"error": {
                "code": code,
                "message": "Worker Session history request failed",
                "stage": stage,
            }});
            assert_eq!(serde_json::to_value(&public).unwrap(), wire);
            let mut legacy = wire;
            legacy["error"]["correlation_id"] = "bd166fb2-3406-418b-8410-fc250dd4a944".into();
            assert_eq!(
                serde_json::from_value::<HistoryReadError>(legacy)
                    .unwrap()
                    .error,
                public.error,
            );
        }
        for status in [401, 403, 404] {
            let denial = HistoryFailure::remote(RemoteRuntimeApiError::Client(
                ClientError::Failure(F::ErrorResponseDecode { status }),
            ));
            assert_eq!(denial.public(), HistoryFailure::Hidden.public());
        }
    }
}
