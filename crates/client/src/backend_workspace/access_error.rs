//! Display policy for the public bearer client. Keep the generated error intact for
//! callers. In particular, neither a status nor a diagnostic settles an operation.
use reqwest::StatusCode;
use server_api::{
    RepositoryApiError, RuntimeManagementApiError, WorkerCreateApiError,
    client_support::ClientError,
};
use std::fmt;
use workdir::authorization::HostAuthorizationClassification;

// The outer Workspace dispatcher sends fixed JSON rejections, not a typed
// credential verdict. Match only complete known tuples, never substrings. A
// wording change must lose the hint rather than print received prose.
fn admission(status: u16, code: &str, message: &str) -> &'static str {
    match (status, code, message) {
        (
            401,
            "Unauthorized",
            "authentication required" | "request requires a browser session or Bearer API token",
        ) => "authentication required; check `yoi login --backend <BACKEND>`",
        (401, "Unauthorized", "invalid runtime request proof") => "invalid Runtime request proof",
        (403, "Forbidden", "Workspace membership required") => "Workspace membership required",
        (403, "Forbidden", "Workspace settings require the owner account") => {
            "Workspace owner required for settings"
        }
        (403, "Forbidden", "Workspace creation requires an authenticated owner") => {
            "Workspace owner required for creation"
        }
        (403, "Forbidden", "cross-origin browser mutation denied") => {
            "cross-origin browser mutation denied"
        }
        _ => UNKNOWN,
    }
}

const UNKNOWN: &str = "cause unverified";

fn display_access<E>(
    response: &ClientError<E>,
    f: &mut fmt::Formatter<'_>,
    render: impl FnOnce(u16, &E, &mut fmt::Formatter<'_>) -> fmt::Result,
) -> fmt::Result {
    match response {
        ClientError::Public { status, error }
            if matches!(*status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) =>
        {
            write!(f, "HTTP {}: ", status.as_u16())?;
            render(status.as_u16(), error, f)
        }
        _ => fmt::Display::fmt(response, f),
    }
}

pub(crate) fn display_repository(
    response: &ClientError<RepositoryApiError>,
    f: &mut fmt::Formatter<'_>,
) -> fmt::Result {
    display_access(response, f, repository_reason)
}

fn repository_reason(
    status: u16,
    error: &RepositoryApiError,
    f: &mut fmt::Formatter<'_>,
) -> fmt::Result {
    // Control causes are installed only by the problem codec, never from
    // JSON strings. No command payload or InternalTransfer attachment is public here.
    if let Some(cause) = error.control_cause() {
        return write!(f, "Runtime control: {}", cause.reason());
    }
    if error.failure.is_some() || error.review_attempt.is_some() || !error.diagnostics.is_empty() {
        return f.write_str(UNKNOWN);
    }
    if let Some(host) = error.authorization {
        if !matches!(
            (status, error.error.as_str()),
            (401, "Unauthorized") | (403, "Host authorization failed")
        ) || host.classification != HostAuthorizationClassification::Denied
            || !host.is_consistent()
        {
            return f.write_str(UNKNOWN);
        }
        write!(
            f,
            "Host: {} ({})",
            host.reason.as_str(),
            host.verification.as_str()
        )?;
        if let Some(reference) = host.request_ref {
            write!(f, ", request {reference}")?;
        }
        return Ok(());
    }
    f.write_str(admission(status, &error.error, &error.message))
}

pub(crate) fn display_worker_create(
    response: &ClientError<WorkerCreateApiError>,
    f: &mut fmt::Formatter<'_>,
) -> fmt::Result {
    display_access(response, f, |status, error, f| {
        if let Some(failure) = error.failure() {
            use protocol::session_failure::{SessionPrincipal, SessionRegistrationCause};
            use runtime_api::startup::StartupCause;
            // Only the Browser startup codec can populate this field on receipt.
            // Never echo arbitrary correlation or reproject an internal attachment.
            if status == 403
                && let error_contract::DecodeFailure::Known(received) =
                    failure.startup().primary.decode::<StartupCause>()
                && let StartupCause::Session(cause) = received.facts().cause()
                && *cause == SessionRegistrationCause::denied(SessionPrincipal::Operator)
            {
                return f.write_str("Worker startup: session.record denied for operator");
            }
            return f.write_str("Worker creation returned a typed startup failure");
        }
        repository_reason(status, error.legacy(), f)
    })
}

pub(super) fn display_management(
    response: &ClientError<RuntimeManagementApiError>,
    f: &mut fmt::Formatter<'_>,
) -> fmt::Result {
    display_access(response, f, |status, error, f| {
        if !error.diagnostics.is_empty()
            || error.current_binding_id.is_some()
            || error.current_fingerprint.is_some()
        {
            return f.write_str(UNKNOWN);
        }
        f.write_str(admission(status, &error.error, &error.message))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::BackendWorkspaceClientError as Error;
    use server_api::control_failure::RuntimeControlCause;

    #[test]
    fn management_preflight_rejects_mixed_evidence_and_unrecognized_messages() {
        let render = |code, message, fingerprint| {
            let mut dto = RuntimeManagementApiError::from(RepositoryApiError::new(
                401,
                code,
                message,
                vec![],
            ));
            dto.current_fingerprint = fingerprint;
            let error =
                Error::RuntimeManagementApi(ClientError::public(StatusCode::UNAUTHORIZED, dto));
            assert!(!format!("{error:?}").contains("secret"));
            error.to_string()
        };
        assert!(render("Unauthorized", "authentication required", None).contains("yoi login"));
        for text in [
            render(
                "Unauthorized",
                "authentication required",
                Some("secret".into()),
            ),
            render("Unauthorized", "authentication required: secret", None),
            render("secret", "authentication required", None),
        ] {
            assert_eq!(text, "HTTP 401: cause unverified");
        }
    }

    #[test]
    fn control_reasons_survive_the_legacy_worker_create_wrapper() {
        for cause in [
            RuntimeControlCause::AuthorizationFailed,
            RuntimeControlCause::WorkspaceBindingMismatch,
        ] {
            let dto = RepositoryApiError::new(403, "secret", "secret", vec![]).with_control(cause);
            let error =
                Error::WorkerCreateApi(ClientError::public(StatusCode::FORBIDDEN, dto.into()));
            assert_eq!(
                error.to_string(),
                format!("HTTP 403: Runtime control: {}", cause.reason())
            );
        }
    }

    #[test]
    fn typed_startup_keeps_acceptance_without_promoting_it_to_token_failure() {
        use protocol::session_failure::{SessionPrincipal, SessionRegistrationCause};
        use runtime_api::startup::*;
        let failure = WorkerCreateFailure::from_cause(
            StartupCause::Session(SessionRegistrationCause::denied(SessionPrincipal::Operator)),
            StartupOperationFacts {
                acceptance: CreationAcceptance::Unknown,
                execution: ExecutionOutcome::Unknown,
                finalize: None,
                backend_compensation: None,
                correlation: Some(StartupCorrelation::new("secret").unwrap()),
            },
        )
        .unwrap();
        let dto = WorkerCreateApiError::startup(
            failure,
            &SessionFailureVisibility {
                can_view_cause: true,
            },
        );
        let error = Error::WorkerCreateApi(ClientError::public(StatusCode::FORBIDDEN, dto));
        assert!(
            matches!(&error,Error::WorkerCreateApi(ClientError::Public{error,..}) if error.failure().unwrap().operation().acceptance == CreationAcceptance::Unknown)
        );
        assert_eq!(
            error.to_string(),
            "HTTP 403: Worker startup: session.record denied for operator"
        );
        assert!(!format!("{error:?}").contains("secret"));
    }
}
