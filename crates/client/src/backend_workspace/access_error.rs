//! Display policy for the public bearer client. Keep the generated error intact for
//! callers. In particular, neither a status nor a diagnostic settles an operation.
use reqwest::StatusCode;
use server_api::{
    RepositoryApiError, RuntimeManagementApiError, WorkerCreateApiError,
    client_support::ClientError,
};
use std::{collections::BTreeMap, fmt};
use workdir::authorization::HostAuthorizationClassification;

// The production JSON producers send UTF-8, optionally labelled as such.
// Do not discard a second media value, an ambiguous charset or trailing junk.
fn declared_media(content_type: &str, declared: &[&str]) -> bool {
    let mut parts = content_type.split(';').map(str::trim_ascii);
    let media = parts.next().unwrap_or_default();
    if !declared
        .iter()
        .any(|value| media.eq_ignore_ascii_case(value))
    {
        return false;
    }
    match (parts.next(), parts.next()) {
        (None, None) => true,
        (Some(parameter), None) => {
            parameter.eq_ignore_ascii_case("charset=utf-8")
                || parameter.eq_ignore_ascii_case("charset=\"utf-8\"")
        }
        _ => false,
    }
}

// Serde also accepts positional sequences for named structs. Verify object
// shapes without replacing the domain decoder (including its duplicate checks)
// or building a second tree containing arbitrary response text.
#[derive(serde::Deserialize)]
struct ErrorShape {
    // A unit enum also accepts a one-key object in Serde. Here all fields of
    // both DTOs are strings on the wire, including each enum and reference.
    #[serde(rename = "authorization")]
    _authorization: Option<BTreeMap<String, String>>,
    #[serde(rename = "diagnostics", default)]
    _diagnostics: Vec<BTreeMap<String, String>>,
}

// Check the wire shape of fields consumed by the DTO, including operation facts.
// The original bytes still go through the owner codec for
// duplicate keys, domain/status, identity, version and semantic validation.
fn problem_shape(bytes: &[u8]) -> bool {
    use error_contract::{Budget, MAX_FAILURE_BYTES, codec::FailureEnvelope};
    use protocol::control_failure::{RuntimeControlCause, RuntimeControlFailure};
    use runtime_api::startup::{StartupCause, StartupProblemFacts};
    use serde_json::Value;
    // Deserialize first: closed DTOs reject unknown keys, while open ones (e.g.
    // FailureContext) ignore optional metadata. Walk the known fields only.
    // An omitted optional can serialize as null; arrays still match exactly.
    fn same_shape(input: &Value, encoded: &Value) -> bool {
        match (input, encoded) {
            (Value::Object(wire), Value::Object(fields)) => fields.iter().all(|(key, value)| {
                wire.get(key)
                    .map_or_else(|| value.is_null(), |raw| same_shape(raw, value))
            }),
            (Value::Array(a), Value::Array(b)) => {
                a.len() == b.len() && a.iter().zip(b).all(|(x, y)| same_shape(x, y))
            }
            _ => input == encoded,
        }
    }
    fn canonical<T: serde::de::DeserializeOwned + serde::Serialize>(wire: &Value) -> bool {
        serde_json::from_value::<T>(wire.clone())
            .and_then(serde_json::to_value)
            .is_ok_and(|encoded| same_shape(wire, &encoded))
    }
    if error_contract::validate_json_input(bytes, Budget::new(MAX_FAILURE_BYTES, MAX_FAILURE_BYTES))
        .is_err()
    {
        return false;
    }
    let Ok(Value::Object(problem)) = serde_json::from_slice::<Value>(bytes) else {
        return false;
    };
    let Some(envelope) = problem.get("yoi_failure") else {
        return false;
    };
    if let Some(startup) = problem.get("yoi_startup") {
        canonical::<FailureEnvelope<StartupCause>>(envelope)
            && canonical::<StartupProblemFacts>(startup)
    } else {
        canonical::<FailureEnvelope<RuntimeControlCause>>(envelope)
            || canonical::<FailureEnvelope<RuntimeControlFailure>>(envelope)
    }
}

pub(crate) fn check_access_error(
    response: &server_api::client_support::ReceivedResponse,
    declared: &[&str],
) -> Result<(), server_api::client_support::ClientFailure> {
    use server_api::client_support::ClientFailure;
    let status = response.status().as_u16();
    if !matches!(status, 401 | 403) {
        return Ok(());
    }
    let content_type = response.content_type()?;
    if !declared_media(content_type, declared) {
        return Err(ClientFailure::UnsupportedErrorResponse { status });
    }
    let bytes = response.body();
    let valid = if content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim_ascii()
        .eq_ignore_ascii_case("application/problem+json")
    {
        problem_shape(bytes)
    } else {
        bytes.trim_ascii_start().starts_with(b"{")
            && serde_json::from_slice::<ErrorShape>(bytes).is_ok()
    };
    if !valid {
        return Err(ClientFailure::ErrorResponseDecode { status });
    }
    Ok(())
}

// RuntimeRequestProofError advances through these stages in runtime_request;
// only the subsequent operation check can emit the separate 403 Host denial.
fn public_host_denial(
    status: u16,
    code: &str,
    host: workdir::authorization::HostAuthorizationFailure,
) -> bool {
    use workdir::authorization::{
        HostAuthorizationReason as R, HostAuthorizationVerification as V,
    };
    if host.classification != HostAuthorizationClassification::Denied
        || !host.is_consistent()
        || host.request_ref.is_none()
    {
        return false;
    }
    match (status, code, host.verification) {
        (401, "Unauthorized", V::Unverified) => matches!(
            host.reason,
            R::Invalid
                | R::InvalidFormat
                | R::InvalidEncoding
                | R::MalformedClaims
                | R::InvalidRuntimePublicKey
                | R::InvalidSignature
                | R::RuntimeTrustMissingOrRevoked
        ),
        (401, "Unauthorized", V::SignatureVerified) => matches!(
            host.reason,
            R::IssuerMismatch
                | R::AudienceMismatch
                | R::WorkspaceMismatch
                | R::WorkerMismatch
                | R::PermissionMismatch
                | R::MethodMismatch
                | R::PathMismatch
                | R::BodyDigestMismatch
                | R::IssuedInFuture
                | R::Expired
        ),
        (401, "Unauthorized", V::RequestVerified) => matches!(
            host.reason,
            R::Replay
                | R::VerificationTimeOutOfRange
                | R::WorkerCatalogMembership
                | R::WorkerSingletonAuthorityDenied
        ),
        (403, "Host authorization failed", V::Unverified | V::RequestVerified) => {
            host.reason == R::HostDenied
        }
        _ => false,
    }
}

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
    if error.failure.is_some() || error.review_attempt.is_some() {
        return f.write_str(UNKNOWN);
    }
    // Ticket AuthorizationDenied is a domain classification, not a Host proof.
    if status == 403
        && error.error == "Forbidden"
        && error.authorization.is_none()
        && let [diagnostic] = error.diagnostics.as_slice()
        && diagnostic.code == "host_authorization_denied"
        && diagnostic.severity == server_api::DiagnosticSeverity::Error
    {
        return f.write_str("host_authorization_denied");
    }
    if !error.diagnostics.is_empty() {
        return f.write_str(UNKNOWN);
    }
    if let Some(host) = error.authorization {
        if !public_host_denial(status, &error.error, host) {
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
    // Unlike access errors, TUI create preflight rejection is returned as
    // BAD_REQUEST. Show only the decoded control cause, never an HTTP body's prose.
    if let ClientError::Public { status, error } = response
        && *status == StatusCode::BAD_REQUEST
        && let Some(cause @ protocol::control_failure::RuntimeControlCause::SpawnWorkdirMissing) =
            error.legacy().control_cause()
    {
        return write!(f, "Runtime control: {}", cause.reason());
    }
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
