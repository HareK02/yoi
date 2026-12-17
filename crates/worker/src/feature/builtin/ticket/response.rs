// Business responses are not Host preflight receipts. Keep only closed public
// evidence: neither proxy bodies, provider messages nor transport errors may
// influence WIP classification or be copied into the next model request.
use super::*;
use crate::worker::{WorkspaceClientError, WorkspaceResponse};
use ticket::{TicketOperationRef as Origin, TicketResponseCause as Cause, TicketResponseFailure};

pub(super) struct Reply {
    pub(super) body: String,
    status: u16,
    origin: Option<Origin>,
}

fn json(response: &WorkspaceResponse) -> bool {
    response
        .content_type
        .as_deref()
        .and_then(|s| s.split(';').next())
        .is_some_and(|s| s.trim().eq_ignore_ascii_case("application/json"))
}

fn classify(response: &WorkspaceResponse) -> Cause {
    if response.body.len() > 64 * 1024 {
        return Cause::Oversized;
    }
    if !json(response) {
        return Cause::InvalidEnvelope;
    }
    let Ok(error) = serde_json::from_str::<server_api::RepositoryApiError>(&response.body) else {
        return Cause::InvalidEnvelope;
    };
    if error.failure.is_some()
        || error.review_attempt.is_some()
        || error.authorization.is_some() && !matches!(response.status, 401 | 403)
    {
        return Cause::OtherPublic;
    }
    let diagnostic = match error.diagnostics.as_slice() {
        [d] if d.severity == server_api::DiagnosticSeverity::Error => Some(d.code.as_str()),
        [] => None,
        _ => return Cause::OtherPublic,
    };
    // A generic 404 can conceal a resource. Only a matching domain
    // diagnostic supports a definitive not-found or CAS rejection.
    match (response.status, error.error.as_str(), diagnostic) {
        (409, "Conflict", Some("ticket_conflict" | "ticket_ambiguous" | "ticket_locked")) => {
            Cause::Conflict
        }
        (400, "Bad Request", Some("invalid_ticket_request")) => Cause::InvalidRequest,
        (404, "Not Found", Some("ticket_not_found")) => Cause::NotFound,
        (404, "Not Found", _) => Cause::NotDisclosed,
        (403, "Forbidden", _) | (401, "Unauthorized", _) => Cause::Rejected,
        _ => Cause::OtherPublic,
    }
}

impl Reply {
    pub(super) fn receive(
        result: Result<WorkspaceResponse, WorkspaceClientError>,
        origin: Option<Origin>,
    ) -> TicketResult<Self> {
        let (status, cause) = match result {
            Ok(response) if response.is_success() => {
                return Ok(Self {
                    status: response.status,
                    body: response.body,
                    origin,
                });
            }
            Ok(response) => (Some(response.status), classify(&response)),
            Err(WorkspaceClientError::ResponseTooLarge { status }) => {
                (Some(status), Cause::Oversized)
            }
            Err(WorkspaceClientError::InvalidResponseEncoding { status }) => (
                Some(status),
                if (200..300).contains(&status) {
                    Cause::InvalidSuccess
                } else {
                    Cause::InvalidEnvelope
                },
            ),
            Err(WorkspaceClientError::ResponseInterrupted { status }) => {
                (Some(status), Cause::Unconfirmed)
            }
            Err(_) => (None, Cause::Unconfirmed),
        };
        Err(TicketError::Response(TicketResponseFailure {
            stage: if status.is_some_and(|s| (200..300).contains(&s)) {
                ticket::TicketResponseStage::SuccessResponse
            } else if status.is_some() {
                ticket::TicketResponseStage::ErrorResponse
            } else {
                ticket::TicketResponseStage::NoUsableResponse
            },
            status,
            cause,
            operation: origin,
        }))
    }

    pub(super) fn no_content(
        result: Result<WorkspaceResponse, WorkspaceClientError>,
        origin: Option<Origin>,
    ) -> TicketResult<()> {
        let reply = Self::receive(result, origin)?;
        if reply.status != 204 || !reply.body.is_empty() {
            return Err(reply.invalid());
        }
        Ok(())
    }

    pub(super) fn json_ok(
        result: Result<WorkspaceResponse, WorkspaceClientError>,
        origin: Option<Origin>,
    ) -> TicketResult<Self> {
        let media_ok = result.as_ref().is_ok_and(json);
        let reply = Self::receive(result, origin)?;
        if reply.body.len() > 8 * 1024 * 1024 {
            return Err(reply.failure(Cause::Oversized));
        }
        if !media_ok || reply.status != 200 {
            return Err(reply.invalid());
        }
        Ok(reply)
    }

    pub(super) fn tool(
        result: Result<WorkspaceResponse, WorkspaceClientError>,
        origin: Option<Origin>,
        name: &str,
        limit: usize,
    ) -> Result<Self, ToolError> {
        let reply = Self::json_ok(result, origin)
            .map_err(|error| ticket::tool::backend_error(name, error))?;
        if reply.body.len() > limit {
            return Err(ticket::tool::backend_error(
                name,
                reply.failure(Cause::Oversized),
            ));
        }
        Ok(reply)
    }

    pub(super) fn failure(&self, cause: Cause) -> TicketError {
        TicketError::Response(TicketResponseFailure {
            stage: ticket::TicketResponseStage::SuccessResponse,
            status: Some(self.status),
            cause,
            operation: self.origin.clone(),
        })
    }
    pub(super) fn invalid(&self) -> TicketError {
        self.failure(Cause::InvalidSuccess)
    }
    pub(super) fn check_count(&self, count: usize, limit: usize) -> TicketResult<()> {
        if count > limit {
            return Err(self.failure(Cause::Oversized));
        }
        Ok(())
    }
    pub(super) fn parse<T: serde::de::DeserializeOwned>(&self) -> TicketResult<T> {
        serde_json::from_str(&self.body).map_err(|_| self.invalid())
    }
    pub(super) fn decode<T: serde::de::DeserializeOwned>(
        &self,
        name: &str,
    ) -> Result<T, ToolError> {
        self.parse()
            .map_err(|error| ticket::tool::backend_error(name, error))
    }
}

// Only the authenticated, route-matching POST response attests acceptance.
// Its summary describes the current Ticket on replay, not the original state.
pub(super) fn case_summary(
    result: Result<WorkspaceResponse, WorkspaceClientError>,
    operation_key: &str,
    ticket: &str,
) -> TicketResult<ticket::TicketSummary> {
    let reply = Reply::json_ok(result, Some(Origin::OperationKey(operation_key.to_owned())))?;
    let server_api::TicketCaseResponse { summary, binding } = reply.parse()?;
    let binding = binding.ok_or_else(|| reply.invalid())?;
    // Compare the original selector, not its apparent kind: even T-<n> can
    // be a slug. A migrated O-key may not be present on the current summary.
    if binding.ticket != ticket
        || binding.operation_key != operation_key
        || binding.id.trim().is_empty()
        || binding.id != summary.id
        || binding.resource_key != summary.resource_key
        || !summary
            .resource_key
            .as_deref()
            .is_some_and(super::is_canonical_ticket_resource_key)
        || !(ticket == summary.id
            || Some(ticket) == summary.resource_key.as_deref()
            || ticket == summary.slug
            || ticket
                .strip_prefix("O-")
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())))
    {
        return Err(reply.invalid());
    }
    Ok(summary)
}
