//! Classify shared MR command failures before projecting them to either adapter.

use super::*;
use crate::worker::WorkspaceResponse;

#[derive(Debug)]
pub(in super::super) enum Failure {
    // Local validation or the separate Review submission contract. Never parse its display text.
    Tool(ToolError),
    BeforeDispatch { denied: bool, message: &'static str },
    Response { kind: Kind, cause: Cause },
}

#[derive(Debug)]
pub(in super::super) enum Cause {
    Denied,
    NotFound,
    InvalidInput,
    Conflict,
    Transport,
    Unrecognized,
    InvalidSuccess,
}

impl Cause {
    fn public(response: &WorkspaceResponse) -> Self {
        if !is_json(response) {
            return Self::Unrecognized;
        }
        let Ok(error) = serde_json::from_str::<server_api::RepositoryApiError>(&response.body)
        else {
            return Self::Unrecognized;
        };
        // The existing public error field is matched exactly. The HTTP status only
        // corroborates it; message and diagnostics are neither evidence nor display data.
        match (response.status, error.error.as_str()) {
            (401, "Unauthorized") | (403, "Forbidden") => Self::Denied,
            (404, "Not Found") => Self::NotFound,
            (400, "Bad Request") | (422, "Unprocessable Entity") => Self::InvalidInput,
            // The Backend also projects MR storage and readiness failures as Conflict.
            // A public Conflict is observable, but does not prove a CAS miss or rollback.
            (409, "Conflict") => Self::Conflict,
            _ => Self::Unrecognized,
        }
    }

    fn code(&self) -> Option<ProtocolErrorCode> {
        match self {
            Self::Denied => Some(ProtocolErrorCode::PermissionDenied),
            Self::NotFound => Some(ProtocolErrorCode::NotFound),
            Self::InvalidInput => Some(ProtocolErrorCode::InvalidArguments),
            _ => None,
        }
    }
}

impl From<ToolError> for Failure {
    fn from(error: ToolError) -> Self {
        Self::Tool(error)
    }
}

impl Failure {
    pub(super) fn authorization(denied: bool) -> Self {
        Self::BeforeDispatch {
            denied,
            message: if denied {
                "Merge Request authorization denied before dispatch"
            } else {
                "Merge Request authorization could not be confirmed before dispatch"
            },
        }
    }

    pub(super) fn transport(kind: Kind) -> Self {
        Self::Response {
            kind,
            cause: Cause::Transport,
        }
    }

    pub(super) fn invalid_success(kind: Kind) -> Self {
        Self::Response {
            kind,
            cause: Cause::InvalidSuccess,
        }
    }

    pub(in super::super) fn into_tool(self) -> ToolError {
        if let Self::Tool(error) = self {
            error
        } else {
            ToolError::ExecutionFailed(self.message())
        }
    }

    pub(in super::super) fn into_wip(self) -> WipOperationError {
        let code = match &self {
            Self::BeforeDispatch { denied, .. } => Some(if *denied {
                ProtocolErrorCode::PermissionDenied
            } else {
                ProtocolErrorCode::Internal
            }),
            Self::Response { kind, cause } => cause
                .code()
                .or_else(|| (!kind.mutating()).then_some(ProtocolErrorCode::Internal)),
            Self::Tool(error) => {
                return match error {
                    ToolError::InvalidArgument(message) => merge_request_protocol_failure(
                        ProtocolErrorCode::InvalidArguments,
                        message.clone(),
                    ),
                    _ => WipOperationError::OutcomeUnknown(error.to_string()),
                };
            }
        };
        let message = self.message();
        match code {
            Some(code) => merge_request_protocol_failure(code, message),
            None => WipOperationError::OutcomeUnknown(message),
        }
    }

    fn message(&self) -> String {
        let Self::Response { kind, cause } = self else {
            return match self {
                Self::BeforeDispatch { message, .. } => (*message).into(),
                _ => unreachable!("Tool and Review errors are projected separately"),
            };
        };
        let detail = match cause {
            Cause::Denied => "Workspace API denied the request",
            Cause::NotFound => "Workspace API did not disclose the requested resource",
            Cause::InvalidInput => "Workspace API rejected the request as invalid",
            Cause::Conflict => "Workspace API reported a conflict without confirming the outcome",
            Cause::Transport => "Workspace API response was not received intact",
            Cause::Unrecognized => "Workspace API returned no recognized public error response",
            Cause::InvalidSuccess => "Workspace API returned an undecodable success response",
        };
        if cause.code().is_some() {
            return format!("{}: {detail}.", kind.name());
        }
        if !kind.mutating() {
            return format!(
                "{}: Merge Request read could not be confirmed: {detail}.",
                kind.name()
            );
        }
        let recovery = match kind {
            Kind::Open => {
                "Check existing Ticket or Merge Request reads under current authority if available."
            }
            Kind::Complete => {
                "Check saved completion evidence with ShowMergeRequest if authorized. A missing record is not a reason to push again."
            }
            _ => "Check the saved assignment or thread with ShowMergeRequest if authorized.",
        };
        format!(
            "{}: MR mutation outcome is unknown after dispatch was attempted: {detail}. {recovery} Do not resend to check the outcome.",
            kind.name()
        )
    }
}

fn is_json(response: &WorkspaceResponse) -> bool {
    response.content_type.as_deref().is_some_and(|media| {
        media
            .split(';')
            .next()
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("application/json"))
    })
}

/// Only a representation of the operation's existing public response can be a
/// success. Re-project the public type; never pass an arbitrary received object
/// (or the error from decoding it) on to a model-facing adapter.
pub(super) fn decode(kind: Kind, response: WorkspaceResponse) -> Result<Value, Failure> {
    if !response.is_success() {
        return Err(Failure::Response {
            kind,
            cause: Cause::public(&response),
        });
    }
    let invalid = || Failure::invalid_success(kind);
    if response.status != 200 || !is_json(&response) || !response.body.trim_start().starts_with('{')
    {
        return Err(invalid());
    }
    let body = &response.body;
    use server_api::{
        MergeEvent, MergeRequestCommentEvent, MergeRequestDetailResponse, MergeRequestListResponse,
        MergeRequestWorkerAssignedEvent, PublicMergeRequest,
    };
    match kind {
        Kind::Query => project::<MergeRequestListResponse>(body),
        Kind::Show => project::<MergeRequestDetailResponse>(body),
        Kind::Open => project::<PublicMergeRequest>(body),
        Kind::WorkerSet => project::<MergeRequestWorkerAssignedEvent>(body),
        Kind::Comment => project::<MergeRequestCommentEvent>(body),
        Kind::Complete => project::<MergeEvent>(body),
        Kind::Review => unreachable!("Reviewer receipts use the separate review contract"),
    }
    .ok_or_else(invalid)
}

fn project<T: serde::de::DeserializeOwned + serde::Serialize>(body: &str) -> Option<Value> {
    serde_json::to_value(serde_json::from_str::<T>(body).ok()?).ok()
}
