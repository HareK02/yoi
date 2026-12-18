//! Explicit Host capability for subject-scoped Memory and committed Sessions.
//!
//! A manifest is policy, not a connection. Hosts bind Subject/storage authority
//! in their implementation; the Worker supplies its own Worker/Session context.
//! Neither Subject identity nor filesystem/Workspace authority is model input.

pub use crate::feature::builtin::memory::SubjektivConsolidationToolsFeature;
pub use crate::feature::builtin::memory_surface_lifecycle::SubjektivSurfaceLifecycleFeature;

pub use crate::feature::builtin::journal::{
    JournalJobFinalizer, JournalJobHost, JournalJobToolsFeature, JournalRecordingFeature,
};
pub use subjektiv::journal::memory_links::{MemoryJournalRequest, MemoryJournalResponse};
use subjektiv::journal::startup::JournalStartupSnapshot;
pub use subjektiv::journal::transport;
use transport::{JournalRecordingReason, JournalRecordingRequest, JournalRecordingResponse};

use std::sync::Arc;
use std::time::Duration;

use agen::tool::ToolError;
use memory::subject::{
    MemoryConsolidateStagingOperation, MemoryConsolidationOutput, MemoryStageCandidateOperation,
};
use server_api::*;

use crate::{
    WorkspaceClient, WorkspaceClientError, WorkspaceRequest, WorkspaceRequestMethod,
    WorkspaceResponse, WorkspaceServerOperation,
};
use server_api::client_support::{ClientFailure, DecodeKind};

impl<C: agen::llm_client::client::LlmClient + 'static, St: session_store::Store>
    crate::Worker<C, St>
{
    /// Bind live Host capability and its context provider, not authority inherited
    /// from a previous binding. Ordinary Feature/lifecycle gates also apply to embedders.
    pub fn bind_subjektiv_host(&mut self, host: Option<Arc<dyn SubjektivHost>>) {
        self.set_subjektiv_host(host);
        if self.manifest_lifecycle_features_enabled()
            && self.backend_job().is_none()
            && crate::feature::builtin::memory::ordinary_subjektiv_features_enabled(self.manifest())
            && let Ok(Some(connection)) = self.subjektiv_host_connection()
        {
            self.install_session_context_source(Arc::new(
                crate::feature::builtin::journal::JournalContextSource::new(
                    connection,
                    self.prompts(),
                ),
            ));
        }
    }
}

/// Host-issued execution context, never deserialized from model arguments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubjektivHostContext {
    pub worker_id: String,
    pub session_id: String,
}

/// Explicit local configuration. This is not a trusted Workspace snapshot and
/// is not persisted in the reusable Worker manifest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubjektivHostSettings {
    pub language: String,
}

#[derive(Debug, thiserror::Error)]
pub enum SubjektivHostError {
    #[error("Worker removal target lookup: {} No removal outcome confirmed. Support reference: {}.", .0.cause.explanation(), .0.correlation)]
    RemovalLookup(protocol::control_failure::RemovalLookup),
    #[error("{cause}")]
    SessionRegistration {
        cause: protocol::session_failure::SessionRegistrationCause,
        #[source]
        source: Option<Box<dyn std::error::Error + Send + Sync>>,
    },
    #[error("Subjektiv authorization preflight failed ({reason}); the operation was not sent.")]
    OperationPreflight { reason: &'static str },
    #[error(
        "Subjektiv operation response: HTTP {status}, {reason}. No successful outcome confirmed."
    )]
    OperationResponse { status: u16, reason: &'static str },
    #[error("Subjektiv operation observation failed: {0}. No outcome confirmed.")]
    OperationHttp(ClientFailure),
    #[error(
        "Subjektiv HTTP 200 response did not match the original operation. No outcome confirmed."
    )]
    OperationResponseMismatch,
    #[error("{message}")]
    Conflict { code: String, message: String },
    #[error("{0}")]
    InvalidArgument(String),
    #[error("Subjektiv operation permission denied: {0}")]
    PermissionDenied(String),
    #[error("{0}")]
    Unavailable(String),
}

impl SubjektivHostError {
    pub fn session_registration(
        cause: protocol::session_failure::SessionRegistrationCause,
        source: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        Self::SessionRegistration {
            cause,
            source: Some(Box::new(source)),
        }
    }

    pub fn session_registration_cause(
        &self,
    ) -> protocol::session_failure::SessionRegistrationCause {
        use protocol::session_failure::SessionRegistrationCause;
        match self {
            Self::SessionRegistration { cause, .. } => cause.clone(),
            // Old Host implementations have not attested a domain verdict. Their prose
            // must not become a permission or binding decision at the caller.
            _ => SessionRegistrationCause::outcome_unknown(),
        }
    }
}

impl From<SubjektivHostError> for ToolError {
    fn from(error: SubjektivHostError) -> Self {
        match error {
            SubjektivHostError::Conflict { code, message } => {
                Self::StructuredConflict { code, message }
            }
            SubjektivHostError::RemovalLookup(lookup) => {
                let facts = error_contract::FailureFacts::new(lookup).expect("validated lookup");
                let failure =
                    error_contract::project_failure::<error_contract::Tool, _>(&facts, &())
                        .expect("bounded lookup");
                tools::failure::execution_failure(
                    &failure,
                    tools::failure::ToolFailureBoundary::Observation,
                    &(),
                    64 * 1024,
                )
            }
            SubjektivHostError::InvalidArgument(message) => Self::InvalidArgument(message),
            SubjektivHostError::PermissionDenied(message) => {
                Self::ExecutionFailed(format!("Subjektiv operation permission denied: {message}"))
            }
            SubjektivHostError::Unavailable(message) => Self::ExecutionFailed(message),
            SubjektivHostError::OperationPreflight { .. }
            | SubjektivHostError::OperationResponse { .. }
            | SubjektivHostError::OperationHttp(_)
            | SubjektivHostError::OperationResponseMismatch => {
                Self::ExecutionFailed(error.to_string())
            }
            SubjektivHostError::SessionRegistration { cause, .. } => {
                Self::ExecutionFailed(cause.to_string())
            }
        }
    }
}

/// Object-safe capability implemented by Backend and standalone Hosts.
/// Implementations must enforce their bound Subject, Worker/Session authority,
/// committed evidence and (for Jobs) immutable batch attenuation. Knowing an
/// identifier is not a grant. No method grants ambient filesystem access.
pub trait SubjektivHost: Send + Sync + 'static {
    fn settings(&self) -> SubjektivHostSettings;
    /// Revalidate current authority before protected access or prompt supply.
    /// Standalone Hosts must explicitly implement their local permission policy.
    fn authorize_operation(
        &self,
        _context: &SubjektivHostContext,
        operation: &str,
    ) -> Result<(), SubjektivHostError> {
        Err(SubjektivHostError::PermissionDenied(format!(
            "operation `{operation}` has no explicit Host authorization policy"
        )))
    }
    /// Startup reads are a body-only capability, independent of recording Jobs.
    fn journal_startup_granted(&self) -> bool {
        false
    }
    fn journal_startup_context(
        &self,
        _context: &SubjektivHostContext,
    ) -> Result<JournalStartupSnapshot, SubjektivHostError> {
        Err(SubjektivHostError::Unavailable(
            "Journal startup not granted".into(),
        ))
    }
    fn journal_compaction_granted(&self) -> bool {
        false
    }
    fn journal_compaction_context(
        &self,
        _context: &SubjektivHostContext,
    ) -> Result<JournalStartupSnapshot, SubjektivHostError> {
        Err(SubjektivHostError::Unavailable(
            "Journal compaction not granted".into(),
        ))
    }
    /// Recording admission is separate from both Memory and Journal Job operation grants.
    fn journal_recording_granted(&self) -> bool {
        false
    }
    fn request_journal_recording(
        &self,
        _context: &SubjektivHostContext,
        _reason: JournalRecordingReason,
    ) -> Result<JournalRecordingResponse, SubjektivHostError> {
        Err(SubjektivHostError::Unavailable(
            "Journal recording not granted".into(),
        ))
    }
    /// Additive provenance links and direct Journal reads, separate from recording/Memory mutation.
    /// Restricted Job Hosts inherit denial rather than the main Subject reader capability.
    fn memory_journal(
        &self,
        _context: &SubjektivHostContext,
        _request: MemoryJournalRequest,
    ) -> Result<MemoryJournalResponse, SubjektivHostError> {
        Err(SubjektivHostError::Unavailable(
            "Memory Journal references not granted".into(),
        ))
    }
    /// Separate explicit grant for decision/surface execution; Profile policy
    /// alone must never authorize consolidation tools.
    fn consolidation_granted(&self) -> bool {
        false
    }
    /// Optional real Backend identity, used only for prompt provenance.
    fn workspace_id(&self) -> Option<String> {
        None
    }
    /// Text-only public conversation access. Restricted Job and standalone Hosts
    /// inherit denial, not the connected Subject body's posting capability.
    fn chat(
        &self,
        _context: &SubjektivHostContext,
        _operation: ChatWorkerOperation,
    ) -> Result<ChatWorkerResponse, SubjektivHostError> {
        Err(SubjektivHostError::PermissionDenied(
            "conversation access is not granted by this Host".into(),
        ))
    }
    fn memory(
        &self,
        context: &SubjektivHostContext,
        operation: SubjektivMemoryBackendOperation,
    ) -> Result<SubjektivMemoryBackendResponse, SubjektivHostError>;
    fn session(
        &self,
        context: &SubjektivHostContext,
        operation: SubjektivSessionBackendOperation,
    ) -> Result<SubjektivSessionBackendResponse, SubjektivHostError>;
    fn stage_candidate(
        &self,
        context: &SubjektivHostContext,
        operation: MemoryStageCandidateOperation,
    ) -> Result<SubjektivStageCandidateResponse, SubjektivHostError>;
    fn record_session(
        &self,
        context: &SubjektivHostContext,
        create_if_missing: bool,
    ) -> Result<SubjektivRecordSessionResponse, SubjektivHostError>;
    fn request_consolidation(
        &self,
        context: &SubjektivHostContext,
        operation: MemoryConsolidateStagingOperation,
    ) -> Result<MemoryConsolidationOutput, SubjektivHostError>;
}

/// Backend adapter. Existing authenticated Workspace operations and snapshot
/// validation remain the authority; no local Workspace is synthesized.
pub struct BackendSubjektivHost {
    client: Arc<dyn WorkspaceClient>,
    settings: SubjektivHostSettings,
    workspace_id: String,
    consolidation_granted: bool,
}

impl BackendSubjektivHost {
    pub fn from_resolved_config(
        config: &manifest::ResolvedSubjektivFeatureConfig,
        client: Arc<dyn WorkspaceClient>,
    ) -> std::io::Result<Option<Arc<dyn SubjektivHost>>> {
        config.validate_execution().map_err(std::io::Error::other)?;
        if !config.execution_enabled() {
            return Ok(None);
        }
        let settings = config
            .workspace_settings()
            .expect("execution requires trusted settings");
        if !client.is_available() || client.workspace_id() != Some(settings.workspace_id.as_str()) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "subjektiv requires available Backend authority matching trusted Workspace settings",
            ));
        }
        Ok(Some(Arc::new(Self {
            client,
            workspace_id: settings.workspace_id,
            settings: SubjektivHostSettings {
                language: settings.language,
            },
            consolidation_granted: config.profile.consolidation_tools,
        })))
    }

    fn conversation_or_memory_preflight_error(error: WorkspaceClientError) -> SubjektivHostError {
        match error {
            error if error.is_authorization_denial() => SubjektivHostError::PermissionDenied(
                "authorization preflight denied; the operation was not sent".into(),
            ),
            WorkspaceClientError::AuthorizationFailed(diagnostic) => {
                SubjektivHostError::OperationPreflight {
                    reason: diagnostic.reason.as_str(),
                }
            }
            _ => SubjektivHostError::OperationPreflight {
                reason: "authorization not established",
            },
        }
    }

    fn execute_conversation_or_memory<T: serde::de::DeserializeOwned>(
        &self,
        operation: WorkspaceServerOperation,
        matches_request: impl FnOnce(&T) -> bool,
    ) -> Result<T, SubjektivHostError> {
        let conflict_scope = OperationConflictScope::from_operation(&operation);
        let response = self
            .client
            .execute_server_operation(operation)
            .map_err(|error| {
                use ClientFailure as F;
                SubjektivHostError::OperationHttp(match error {
                    WorkspaceClientError::Http(failure) => failure,
                    WorkspaceClientError::ResponseInterrupted { status } => {
                        F::BodyTransport { status }
                    }
                    WorkspaceClientError::InvalidResponseEncoding { status } => F::Decode {
                        status,
                        kind: if status == 200 {
                            DecodeKind::Success
                        } else {
                            DecodeKind::PublicError
                        },
                    },
                    _ => F::Transport,
                })
            })?;
        let value = decode_conversation_or_memory(response, conflict_scope)?;
        if !matches_request(&value) {
            return Err(SubjektivHostError::OperationResponseMismatch);
        }
        Ok(value)
    }

    fn execute<T: serde::de::DeserializeOwned>(
        &self,
        operation: WorkspaceServerOperation,
    ) -> Result<T, SubjektivHostError> {
        let response = self
            .client
            .execute_server_operation(operation)
            .map_err(|error| SubjektivHostError::Unavailable(error.to_string()))?;
        decode(response)
    }
}

/// Session registration is an internal operation boundary, not a Browser HTTP
/// classifier. Only the domain's codec attestation can establish a denial.
/// Neither legacy bodies nor transport error prose are retained in metadata.
pub(crate) fn record_backend_session(
    client: &dyn WorkspaceClient,
    session_id: &str,
    create_if_missing: bool,
) -> Result<SubjektivRecordSessionResponse, SubjektivHostError> {
    use protocol::session_failure::SessionRegistrationCause;
    let response = client
        .execute_server_operation(WorkspaceServerOperation::SubjektivRecordSession(
            SubjektivRecordSessionRequest {
                session_id: session_id.into(),
                create_if_missing,
            },
        ))
        .map_err(|error| {
            let cause = match &error {
                crate::WorkspaceClientError::Unavailable(_) => {
                    SessionRegistrationCause::transport()
                }
                crate::WorkspaceClientError::ResponseTooLarge { .. }
                | crate::WorkspaceClientError::InvalidResponseEncoding { .. }
                | crate::WorkspaceClientError::ResponseInterrupted { .. }
                | crate::WorkspaceClientError::Request(_)
                | crate::WorkspaceClientError::Http(_)
                | crate::WorkspaceClientError::AuthorizationRejected { .. }
                | crate::WorkspaceClientError::AuthorizationFailed(_) => {
                    SessionRegistrationCause::outcome_unknown()
                }
                crate::WorkspaceClientError::WorkerInput(_)
                | crate::WorkspaceClientError::InvalidPath(_) => {
                    SessionRegistrationCause::invalid_response()
                }
            };
            SubjektivHostError::session_registration(cause, error)
        })?;
    if !response.is_success() {
        let cause = match serde_json::from_str::<RepositoryApiError>(&response.body) {
            Ok(error) => match error.failure {
                Some(failure) => match failure.decode::<SessionRegistrationCause>() {
                    error_contract::DecodeFailure::Known(received) => {
                        received.facts().cause().clone()
                    }
                    error_contract::DecodeFailure::Unsupported(_) => {
                        SessionRegistrationCause::outcome_unknown()
                    }
                    error_contract::DecodeFailure::Corrupt(_) => {
                        SessionRegistrationCause::invalid_response()
                    }
                },
                None => SessionRegistrationCause::outcome_unknown(),
            },
            Err(_) => SessionRegistrationCause::invalid_response(),
        };
        return Err(SubjektivHostError::SessionRegistration {
            cause,
            source: None,
        });
    }
    let output = serde_json::from_str(&response.body).map_err(|error| {
        SubjektivHostError::session_registration(
            SessionRegistrationCause::invalid_response(),
            error,
        )
    })?;
    validate_session_registration(output, session_id)
}

pub(crate) fn validate_session_registration(
    output: SubjektivRecordSessionResponse,
    session_id: &str,
) -> Result<SubjektivRecordSessionResponse, SubjektivHostError> {
    if output.session_id != session_id
        || output.subject_id.trim().is_empty()
        || output.subject_id.chars().any(char::is_control)
    {
        return Err(SubjektivHostError::SessionRegistration {
            cause: protocol::session_failure::SessionRegistrationCause::invalid_response(),
            source: None,
        });
    }
    Ok(output)
}

enum OperationConflictScope {
    None,
    ChatSend,
    MemoryCursor,
    MemoryChange,
    MemoryDecision { revises_memory: bool },
    MemoryOther,
}

impl OperationConflictScope {
    fn from_operation(operation: &WorkspaceServerOperation) -> Self {
        use SubjektivMemoryBackendOperation as M;
        match operation {
            WorkspaceServerOperation::ChatWorker(ChatWorkerRequest {
                operation: ChatWorkerOperation::Send { .. },
            }) => Self::ChatSend,
            WorkspaceServerOperation::SubjektivMemory(request) => match &request.operation {
                M::Query(input) if input.cursor.is_some() => Self::MemoryCursor,
                M::ValidateProposal(_) | M::PublishSurface(_) | M::FailSurface(_) => {
                    Self::MemoryChange
                }
                M::StageExplicit(input) if input.proposal.is_some() => Self::MemoryChange,
                M::DecideCandidate(input) => Self::MemoryDecision {
                    revises_memory: matches!(
                        input.decision,
                        SubjektivMemoryCandidateDecision::Apply {
                            target: SubjektivMemoryApplyTarget::Revise { .. },
                            ..
                        }
                    ),
                },
                _ => Self::MemoryOther,
            },
            _ => Self::None,
        }
    }
}

/// Validate the Conversation/Memory JSON envelope before decoding its body.
pub fn validate_operation_response_media(
    status: u16,
    media: Option<&str>,
) -> Result<(), ClientFailure> {
    use ClientFailure as F;
    // Both envelopes require a single JSON media type with optional UTF-8.
    // The HTTP transport preserves missing/duplicate/invalid header failures;
    // clients returning a WorkspaceResponse must also declare the codec.
    let media = media.ok_or(F::MissingResponseHeader {
        status,
        name: "content-type",
    })?;
    let (kind, parameter) = match media.split_once(';') {
        Some((kind, parameter)) => (kind, Some(parameter)),
        None => (media, None),
    };
    if !kind.trim().eq_ignore_ascii_case("application/json")
        || !parameter.is_none_or(|parameter| {
            parameter.split_once('=').is_some_and(|(key, value)| {
                key.trim().eq_ignore_ascii_case("charset")
                    && ["utf-8", "\"utf-8\""]
                        .iter()
                        .any(|utf8| value.trim().eq_ignore_ascii_case(utf8))
            })
        })
    {
        return Err(F::InvalidResponseHeader {
            status,
            name: "content-type",
        });
    }
    Ok(())
}

// Public reason codes are interpreted only for operations and HTTP envelopes
// that publish them. Neither error text nor status alone proves a write was
// applied (or not applied). Never redistribute the message or IDs.
fn decode_conversation_or_memory<T: serde::de::DeserializeOwned>(
    response: WorkspaceResponse,
    conflict_scope: OperationConflictScope,
) -> Result<T, SubjektivHostError> {
    use ClientFailure as F;
    let status = response.status;
    let observation = SubjektivHostError::OperationHttp;
    if status != 200 && !(400..=599).contains(&status) {
        return Err(observation(F::UnexpectedStatus {
            expected: 200,
            actual: status,
        }));
    }
    let invalid = || {
        observation(if status == 200 {
            F::Decode {
                status,
                kind: DecodeKind::Success,
            }
        } else {
            F::ErrorResponseDecode { status }
        })
    };
    validate_operation_response_media(status, response.content_type.as_deref())
        .map_err(observation)?;
    if status == 200 {
        return serde_json::from_str(&response.body).map_err(|_| invalid());
    }
    let error: RepositoryApiError = serde_json::from_str(&response.body).map_err(|_| invalid())?;
    let unsupported = || observation(F::UnsupportedErrorResponse { status });
    // Other routes use the same envelope for evidence of unrelated operations.
    if error.review_attempt.is_some() || error.failure.is_some() || error.authorization.is_some() {
        return Err(unsupported());
    }
    let reason = match (status, error.error.as_str()) {
        (400, "Bad Request") => "invalid_request",
        (401, "Unauthorized") => "authentication_required",
        (403, "Forbidden") => "permission_denied",
        (404, "Not Found") => "not_found_or_not_accessible",
        (409, "Conflict") => "conflict",
        (422, "Unprocessable Entity") => "invalid_request",
        (500, "Internal Server Error") => "server_error",
        (502, "Bad Gateway") => "bad_gateway",
        (503, "Service Unavailable") => "service_unavailable",
        (504, "Gateway Timeout") => "gateway_timeout",
        _ => return Err(unsupported()),
    };
    if !error.diagnostics.is_empty() {
        let [diagnostic] = error.diagnostics.as_slice() else {
            return Err(unsupported());
        };
        if !matches!(diagnostic.severity, DiagnosticSeverity::Error) {
            return Err(unsupported());
        }
        use OperationConflictScope as S;
        if status == 403
            && diagnostic.code == "subject_scope_mismatch"
            && !matches!(conflict_scope, S::None | S::ChatSend)
        {
            // Keep the route denial without revealing an out-of-scope target.
            return Err(SubjektivHostError::OperationResponse { status, reason });
        }
        if status != 409 {
            return Err(unsupported());
        }
        let (code, explanation) = match (conflict_scope, diagnostic.code.as_str()) {
            (S::ChatSend, "chat_operation_conflict") => (
                "chat_operation_conflict",
                "The Conversation operation reference has different input.",
            ),
            (S::ChatSend, "chat_user_input_changed") => (
                "chat_user_input_changed",
                "Conversation input changed before publication.",
            ),
            (S::MemoryCursor, "stale_cursor") => (
                "stale_cursor",
                "Memory changed since this cursor was issued.",
            ),
            (
                S::MemoryChange
                | S::MemoryDecision {
                    revises_memory: true,
                },
                "change_conflict",
            ) => (
                "change_conflict",
                "The Memory change conflicts with current state.",
            ),
            (S::MemoryDecision { .. }, "candidate_decision_conflict") => (
                "candidate_decision_conflict",
                "The Memory candidate decision conflicts with current state.",
            ),
            _ => return Err(unsupported()),
        };
        return Err(SubjektivHostError::Conflict {
            code: code.into(),
            message: explanation.into(),
        });
    }
    Err(SubjektivHostError::OperationResponse { status, reason })
}

fn decode_consolidation(
    response: crate::WorkspaceResponse,
) -> Result<MemoryConsolidationResponse, SubjektivHostError> {
    if !response.is_success()
        && let Some(lookup) = server_api::removal_lookup::decode(
            response.body.as_bytes(),
            response.status,
            response.content_type.as_deref().unwrap_or(""),
        )
    {
        return Err(SubjektivHostError::RemovalLookup(lookup));
    }
    decode(response)
}

fn decode<T: serde::de::DeserializeOwned>(
    response: crate::WorkspaceResponse,
) -> Result<T, SubjektivHostError> {
    if !response.is_success() {
        let parsed = serde_json::from_str::<RepositoryApiError>(&response.body).ok();
        let message = parsed
            .as_ref()
            .map(|error| error.message.clone())
            .unwrap_or(response.body);
        if matches!(response.status, 401 | 403) {
            return Err(SubjektivHostError::PermissionDenied(message));
        }
        if let Some(code) = parsed.as_ref().and_then(|error| {
            error
                .diagnostics
                .iter()
                .find(|diagnostic| {
                    matches!(
                        diagnostic.code.as_str(),
                        "change_conflict"
                            | "stale_cursor"
                            | "candidate_decision_conflict"
                            | "subject_scope_mismatch"
                    )
                })
                .map(|diagnostic| diagnostic.code.clone())
        }) {
            return Err(SubjektivHostError::Conflict { code, message });
        }
        return Err(if response.status == 409 {
            SubjektivHostError::Conflict {
                code: "conflict".into(),
                message,
            }
        } else if matches!(response.status, 400 | 404 | 422) {
            SubjektivHostError::InvalidArgument(message)
        } else {
            SubjektivHostError::Unavailable(message)
        });
    }
    serde_json::from_str(&response.body).map_err(|error| {
        SubjektivHostError::Unavailable(format!("decode subjektiv response: {error}"))
    })
}

// Keep only the existing response binding fields, not a second copy of model
// input, candidate evidence, or the surface being published.
enum MemoryResponseBinding {
    ResidentSummary,
    ResidentContext,
    Query,
    Read(String, Option<String>),
    ListChanges(String),
    ValidateProposal(String, String, SubjektivMemoryChangeIntent),
    ReceiptStatus(String),
    StageExplicit(
        String,
        Option<(SubjektivMemoryProposalTarget, SubjektivMemoryChangeIntent)>,
    ),
    ListCandidates,
    ReadCandidate(String),
    DecideCandidate(CandidateDecisionBinding),
    PrepareSurface,
    PublishSurface {
        points_empty: bool,
    },
    FailSurface,
}

impl MemoryResponseBinding {
    fn from_operation(operation: &SubjektivMemoryBackendOperation) -> Self {
        use SubjektivMemoryBackendOperation as O;
        match operation {
            O::ResidentSummary(_) => Self::ResidentSummary,
            O::ResidentContext(_) => Self::ResidentContext,
            O::Query(_) => Self::Query,
            O::Read(r) => Self::Read(r.memory_id.clone(), r.change_id.clone()),
            O::ListChanges(r) => Self::ListChanges(r.memory_id.clone()),
            O::ValidateProposal(r) => {
                Self::ValidateProposal(r.memory_id.clone(), r.expected_change_id.clone(), r.intent)
            }
            O::ReceiptStatus(r) => Self::ReceiptStatus(r.receipt_id.clone()),
            O::StageExplicit(r) => Self::StageExplicit(
                r.receipt_id.trim().to_owned(),
                r.proposal.as_ref().map(|proposal| {
                    (
                        SubjektivMemoryProposalTarget {
                            memory_id: proposal.memory_id.clone(),
                            expected_change_id: proposal.expected_change_id.clone(),
                        },
                        proposal.intent,
                    )
                }),
            ),
            O::ListCandidates(_) => Self::ListCandidates,
            O::ReadCandidate(r) => Self::ReadCandidate(r.candidate_id.clone()),
            O::DecideCandidate(r) => Self::DecideCandidate(CandidateDecisionBinding::from(r)),
            O::PrepareSurface(_) => Self::PrepareSurface,
            O::PublishSurface(r) => Self::PublishSurface {
                points_empty: r.points.is_empty(),
            },
            O::FailSurface(_) => Self::FailSurface,
        }
    }

    fn matches(&self, response: &SubjektivMemoryBackendResponse) -> bool {
        use SubjektivMemoryBackendResponse as R;
        match (self, response) {
            (Self::ResidentSummary, R::ResidentSummary(_))
            | (Self::ResidentContext, R::ResidentContext(_))
            | (Self::Query, R::Query(_))
            | (Self::ListCandidates, R::Candidates(_))
            | (Self::FailSurface, R::SurfaceFailed(_)) => true,
            (Self::PrepareSurface, R::SurfacePrepared(r)) => {
                !r.generation_id.trim().is_empty()
                    && !r.memory_fingerprint.trim().is_empty()
                    && r.current_snapshot_id
                        .as_deref()
                        .is_none_or(|id| !id.trim().is_empty())
            }
            (Self::PublishSurface { points_empty }, R::SurfacePublished(r)) => {
                r.empty == *points_empty
            }
            (Self::Read(memory, change), R::Read(r)) => {
                r.memory_id == *memory && change.as_ref().is_none_or(|id| r.change_id == *id)
            }
            (Self::ListChanges(memory), R::ListChanges(r)) => r.memory_id == *memory,
            (Self::ValidateProposal(memory, change, intent), R::ProposalValidated(r)) => {
                r.memory_id == *memory && r.current_change_id == *change && r.intent == *intent
            }
            (Self::ReceiptStatus(receipt), R::ReceiptStatus(r)) => {
                use SubjektivMemoryReceiptStatus::{Missing, Staged};
                r.receipt_id == *receipt
                    && match (r.status, r.candidate_id.as_deref()) {
                        (Missing, None) => true,
                        (Staged, Some(candidate)) => candidate == receipt,
                        _ => false,
                    }
            }
            (Self::StageExplicit(receipt, proposal), R::Staged(r)) => {
                r.status == SubjektivMemoryReceiptStatus::Staged
                    && r.receipt_id == *receipt
                    && r.candidate_id == *receipt
                    && match (proposal, &r.target, r.intent) {
                        (None, None, None) => true,
                        (Some((target, intent)), Some(actual), Some(action)) => {
                            target == actual && *intent == action
                        }
                        _ => false,
                    }
            }
            (Self::ReadCandidate(candidate), R::Candidate(r)) => r.candidate_id == *candidate,
            (Self::DecideCandidate(expected), R::CandidateDecided(r)) => expected.matches(r),
            _ => false,
        }
    }
}

struct CandidateDecisionBinding {
    request_id: String,
    candidate_id: String,
    reason: String,
    expected: DecisionResultBinding,
}

enum DecisionResultBinding {
    Applied(SubjektivMemoryApplyTarget),
    Closed(
        SubjektivMemoryCandidateResolutionAction,
        Vec<SubjektivMemoryChangeRef>,
    ),
}

impl From<&SubjektivMemoryCandidateDecisionRequest> for CandidateDecisionBinding {
    fn from(request: &SubjektivMemoryCandidateDecisionRequest) -> Self {
        use SubjektivMemoryCandidateCloseAction as C;
        use SubjektivMemoryCandidateDecision as D;
        use SubjektivMemoryCandidateResolutionAction as A;
        Self {
            request_id: request.request_id.clone(),
            candidate_id: request.candidate_id.clone(),
            reason: request.reason.clone(),
            expected: match &request.decision {
                D::Apply { target, .. } => DecisionResultBinding::Applied(target.clone()),
                D::Close {
                    action,
                    affected_memory,
                } => DecisionResultBinding::Closed(
                    match action {
                        C::Discarded => A::Discarded,
                        C::Invalid => A::Invalid,
                        C::Duplicate => A::Duplicate,
                        C::AlreadyCovered => A::AlreadyCovered,
                    },
                    affected_memory.clone(),
                ),
            },
        }
    }
}

impl CandidateDecisionBinding {
    fn matches(&self, response: &SubjektivMemoryCandidateDecisionResponse) -> bool {
        use SubjektivMemoryAffectedOperation as O;
        use SubjektivMemoryApplyTarget as T;
        use SubjektivMemoryCandidateResolutionAction as A;
        if response.request_id != self.request_id
            || response.candidate_id != self.candidate_id
            || response.reason != self.reason
            || response.memory_fingerprint.trim().is_empty()
        {
            return false;
        }
        match &self.expected {
            DecisionResultBinding::Applied(target) => {
                let (Some(memory), [affected]) =
                    (&response.memory, response.affected_memory.as_slice())
                else {
                    return false;
                };
                response.action == A::Applied
                    && response.surface_dirty
                    && !memory.memory_id.trim().is_empty()
                    && !memory.change_id.trim().is_empty()
                    && affected.memory_id == memory.memory_id
                    && affected.change_id == memory.change_id
                    && match target {
                        T::Create => affected.operation == O::Create,
                        T::Revise {
                            memory_id,
                            expected_change_id,
                        } => {
                            affected.operation == O::Revise
                                && memory.memory_id == *memory_id
                                && memory.change_id != *expected_change_id
                        }
                    }
            }
            DecisionResultBinding::Closed(action, refs) => {
                response.action == *action
                    && !response.surface_dirty
                    && response.memory.is_none()
                    && response.affected_memory.len() == refs.len()
                    && response
                        .affected_memory
                        .iter()
                        .zip(refs)
                        .all(|(actual, expected)| {
                            actual.operation == O::Reference
                                && actual.memory_id == expected.memory_id
                                && actual.change_id == expected.change_id
                        })
            }
        }
    }
}

fn chat_response_conversation_matches(requested: &str, canonical: &str) -> bool {
    // The authorized Backend resolves short references in the original
    // operation, returning only the opaque canonical ID. There is no local
    // reference-to-ID mapping to independently compare or refresh.
    if requested.starts_with("C-") {
        chat_conversation_reference_number(requested).is_some()
            && !canonical.starts_with("C-")
            && valid_chat_identifier(canonical)
    } else {
        requested == canonical
    }
}

impl SubjektivHost for BackendSubjektivHost {
    fn authorize_operation(
        &self,
        _context: &SubjektivHostContext,
        operation: &str,
    ) -> Result<(), SubjektivHostError> {
        self.client
            .authorize_subject_operation(operation)
            .map_err(|error| match error {
                // WorkspaceClient preserves a distinct denial classification for
                // 401/403. Transport and other HTTP errors must remain unavailable.
                error if error.is_authorization_denial() => {
                    SubjektivHostError::PermissionDenied(error.to_string())
                }
                other => SubjektivHostError::Unavailable(other.to_string()),
            })
    }

    fn memory_journal(
        &self,
        _context: &SubjektivHostContext,
        request: MemoryJournalRequest,
    ) -> Result<MemoryJournalResponse, SubjektivHostError> {
        decode(
            self.client
                .execute(WorkspaceRequest::json(
                    WorkspaceRequestMethod::Post,
                    format!("/api/w/{}/subjektiv/journal/memory", self.workspace_id),
                    serde_json::to_string(&request)
                        .map_err(|error| SubjektivHostError::Unavailable(error.to_string()))?,
                ))
                .map_err(|error| SubjektivHostError::Unavailable(error.to_string()))?,
        )
    }
    fn journal_startup_granted(&self) -> bool {
        true
    }
    fn journal_startup_context(
        &self,
        _context: &SubjektivHostContext,
    ) -> Result<JournalStartupSnapshot, SubjektivHostError> {
        decode(
            self.client
                .execute_with_timeout(
                    WorkspaceRequest::get(format!(
                        "/api/w/{}/subjektiv/journal/startup",
                        self.workspace_id
                    )),
                    Duration::from_secs(5),
                )
                .map_err(|error| SubjektivHostError::Unavailable(error.to_string()))?,
        )
    }
    fn journal_compaction_granted(&self) -> bool {
        true
    }
    fn journal_compaction_context(
        &self,
        context: &SubjektivHostContext,
    ) -> Result<JournalStartupSnapshot, SubjektivHostError> {
        decode(
            self.client
                .execute_with_timeout(
                    WorkspaceRequest::json(
                        WorkspaceRequestMethod::Post,
                        format!("/api/w/{}/subjektiv/journal/compaction", self.workspace_id),
                        serde_json::to_string(&transport::JournalCompactionRequest {
                            session_id: context.session_id.clone(),
                        })
                        .map_err(|error| SubjektivHostError::Unavailable(error.to_string()))?,
                    ),
                    Duration::from_secs(5),
                )
                .map_err(|error| SubjektivHostError::Unavailable(error.to_string()))?,
        )
    }
    fn journal_recording_granted(&self) -> bool {
        // This adapter exists only for explicitly enabled, authenticated Host connections.
        // The Backend still verifies the main Worker/Subject binding on every request.
        true
    }
    fn request_journal_recording(
        &self,
        _context: &SubjektivHostContext,
        reason: JournalRecordingReason,
    ) -> Result<JournalRecordingResponse, SubjektivHostError> {
        if !self.journal_recording_granted() {
            return Err(SubjektivHostError::Unavailable(
                "Journal recording not granted".into(),
            ));
        }
        let request = WorkspaceRequest::json(
            WorkspaceRequestMethod::Post,
            format!("/api/w/{}/subjektiv/journal/recording", self.workspace_id),
            serde_json::to_string(&JournalRecordingRequest { reason })
                .map_err(|error| SubjektivHostError::Unavailable(error.to_string()))?,
        );
        decode(
            self.client
                .execute(request)
                .map_err(|error| SubjektivHostError::Unavailable(error.to_string()))?,
        )
    }
    fn settings(&self) -> SubjektivHostSettings {
        SubjektivHostSettings {
            language: self.settings.language.clone(),
        }
    }
    fn workspace_id(&self) -> Option<String> {
        Some(self.workspace_id.clone())
    }
    fn consolidation_granted(&self) -> bool {
        self.consolidation_granted
    }
    fn chat(
        &self,
        _context: &SubjektivHostContext,
        operation: ChatWorkerOperation,
    ) -> Result<ChatWorkerResponse, SubjektivHostError> {
        // Backend revalidates current singleton ownership and conversation access
        // at the read/write boundary; this preflight cannot replace those checks.
        let scope = self
            .client
            .authorize_bound_operation_scope(
                chat_operation_name(&operation),
                authorization::BoundAuthorizationTarget::Subject {},
            )
            .map_err(Self::conversation_or_memory_preflight_error)?;
        let Some(authorization::PermissionResource::Subject { subject_id, .. }) = scope else {
            return Err(SubjektivHostError::OperationPreflight {
                reason: "authorization scope not established",
            });
        };
        let expected = operation.clone();
        self.execute_conversation_or_memory(
            WorkspaceServerOperation::ChatWorker(ChatWorkerRequest { operation }),
            |response| match (expected, response) {
                (
                    ChatWorkerOperation::Read {
                        conversation_id, query
                    },
                    ChatWorkerResponse::Messages { page },
                ) => {
                    chat_response_conversation_matches(&conversation_id, &page.conversation.id)
                        && page.conversation.subject_id == subject_id
                        && valid_chat_page(page, query.after_sequence.unwrap_or(0))
                        && page.messages.len() <= query.limit.unwrap_or(CHAT_DEFAULT_PAGE_LIMIT) as usize
                        && query.before_sequence.is_none_or(|before| {
                            page.messages.last().is_none_or(|message| message.sequence < before)
                        })
                }
                (ChatWorkerOperation::Send { request }, ChatWorkerResponse::Sent { message }) => {
                    chat_response_conversation_matches(
                        &request.conversation_id,
                        &message.conversation_id,
                    ) && valid_chat_message(message)
                        && message.operation_id == request.operation_id
                        && matches!(&message.sender, ChatMessageSender::Subject { subject_id: sender } if sender == &subject_id)
                        && message.text == request.text
                        && message.reply_to == request.reply_to
                        && message.work_ref == request.work_ref
                        && message.last_user_message_id == request.expected_last_user_message_id
                }
                _ => false,
            },
        )
    }
    fn memory(
        &self,
        _context: &SubjektivHostContext,
        operation: SubjektivMemoryBackendOperation,
    ) -> Result<SubjektivMemoryBackendResponse, SubjektivHostError> {
        let expected = MemoryResponseBinding::from_operation(&operation);
        self.client
            .authorize_subject_operation(
                crate::feature::builtin::memory::subject_memory_operation_name(&operation),
            )
            .map_err(Self::conversation_or_memory_preflight_error)?;
        self.execute_conversation_or_memory(
            WorkspaceServerOperation::SubjektivMemory(SubjektivMemoryBackendRequest { operation }),
            |response| expected.matches(response),
        )
    }
    fn session(
        &self,
        _context: &SubjektivHostContext,
        operation: SubjektivSessionBackendOperation,
    ) -> Result<SubjektivSessionBackendResponse, SubjektivHostError> {
        let response = self
            .client
            .execute_server_operation(WorkspaceServerOperation::SubjektivSession(
                SubjektivSessionBackendRequest { operation },
            ))
            .map_err(|error| SubjektivHostError::Unavailable(error.to_string()))?;
        // Session domain diagnostics are typed even on non-2xx responses, but
        // authentication/permission rejection must never become a data response.
        if !matches!(response.status, 401 | 403)
            && let Ok(value) = serde_json::from_str(&response.body)
        {
            return Ok(value);
        }
        decode(response)
    }
    fn stage_candidate(
        &self,
        context: &SubjektivHostContext,
        operation: MemoryStageCandidateOperation,
    ) -> Result<SubjektivStageCandidateResponse, SubjektivHostError> {
        self.authorize_operation(context, "memory.staging.write")?;
        self.execute(WorkspaceServerOperation::SubjektivStageCandidate(
            SubjektivStageCandidateRequest {
                session_id: context.session_id.clone(),
                operation,
            },
        ))
    }
    fn record_session(
        &self,
        context: &SubjektivHostContext,
        create_if_missing: bool,
    ) -> Result<SubjektivRecordSessionResponse, SubjektivHostError> {
        record_backend_session(self.client.as_ref(), &context.session_id, create_if_missing)
    }
    fn request_consolidation(
        &self,
        context: &SubjektivHostContext,
        operation: MemoryConsolidateStagingOperation,
    ) -> Result<MemoryConsolidationOutput, SubjektivHostError> {
        self.authorize_operation(context, "memory.consolidation.request")?;
        let response = self
            .client
            .execute(WorkspaceRequest::json(
                WorkspaceRequestMethod::Post,
                format!("/api/w/{}/subjektiv/consolidation", self.workspace_id),
                serde_json::to_string(&MemoryConsolidateStagingRequest {
                    force: operation.force,
                })
                .map_err(|error| SubjektivHostError::Unavailable(error.to_string()))?,
            ))
            .map_err(|error| SubjektivHostError::Unavailable(error.to_string()))?;
        let response = decode_consolidation(response)?;
        Ok(MemoryConsolidationOutput {
            status: response.status,
            summary: response.summary,
            candidate_count: response.candidate_count,
            total_bytes: response.total_bytes,
        })
    }
}

/// Authenticated Backend Journal Job adapter, issued only from an explicit Host binding.
/// The Backend resolves Subject, Journal, generation and current attempt from that
/// authenticated Worker; no identity is copied into model input or request bodies.
pub struct BackendJournalJobHost {
    client: Arc<dyn WorkspaceClient>,
    workspace_id: String,
}
#[async_trait::async_trait]
impl crate::job::JobInputAuthority for BackendJournalJobHost {
    async fn authorize_supply(&self) -> Result<(), String> {
        self.client
            .authorize_subject_operation("journal.job.input.supply")
            .map_err(|error| error.to_string())
    }
}

impl BackendJournalJobHost {
    pub fn new(
        client: Arc<dyn WorkspaceClient>,
        binding: &crate::BackendJobExecutionBinding,
    ) -> std::io::Result<Self> {
        binding.validate().map_err(std::io::Error::other)?;
        if !binding.subjektiv_journal || !client.is_available() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "Journal Job requires explicit Host grant and available Backend authority",
            ));
        }
        let workspace_id = client
            .workspace_id()
            .filter(|id| !id.trim().is_empty())
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "Journal Job requires authenticated Workspace identity",
                )
            })?
            .to_string();
        Ok(Self {
            client,
            workspace_id,
        })
    }
    pub fn into_grant(self) -> crate::job::JobFeatureGrant {
        let host = Arc::new(self);
        crate::job::JobFeatureGrant {
            features: crate::feature::FeatureRegistryBuilder::new()
                .with_module(JournalJobToolsFeature::new(host.clone())),
            satisfied_requirements: vec![],
            finalizer: Some(Arc::new(JournalJobFinalizer::new(host.clone()))),
            input_authority: Some(host),
        }
    }
    fn post<T: serde::de::DeserializeOwned>(
        &self,
        suffix: &str,
        body: String,
    ) -> Result<T, SubjektivHostError> {
        decode(
            self.client
                .execute(WorkspaceRequest::json(
                    WorkspaceRequestMethod::Post,
                    format!("/api/w/{}/subjektiv/journal/job{suffix}", self.workspace_id),
                    body,
                ))
                .map_err(|error| SubjektivHostError::Unavailable(error.to_string()))?,
        )
    }
}
impl JournalJobHost for BackendJournalJobHost {
    fn execute(
        &self,
        request: transport::JournalJobRequest,
    ) -> Result<transport::JournalJobResponse, SubjektivHostError> {
        let body = serde_json::to_string(&request)
            .map_err(|error| SubjektivHostError::InvalidArgument(error.to_string()))?;
        self.post("", body)
    }
    fn finish(&self) -> Result<transport::JournalJobCompletion, SubjektivHostError> {
        self.post("/finish", "{}".into())
    }
}

fn chat_operation_name(operation: &ChatWorkerOperation) -> &'static str {
    match operation {
        ChatWorkerOperation::Read { .. } => "chat.read",
        ChatWorkerOperation::Send { .. } => "chat.send",
    }
}

/// Live connection with Worker-supplied authority. Not serializable and never
/// inherited by an ordinary SubWorker.
#[derive(Clone)]
pub struct SubjektivHostConnection {
    pub host: Arc<dyn SubjektivHost>,
    pub context: SubjektivHostContext,
}

impl SubjektivHostConnection {
    pub fn authorize_operation(&self, operation: &str) -> Result<(), SubjektivHostError> {
        self.host.authorize_operation(&self.context, operation)
    }

    pub fn journal_startup_context(&self) -> Result<JournalStartupSnapshot, SubjektivHostError> {
        if !self.host.journal_startup_granted() {
            return Err(SubjektivHostError::Unavailable(
                "Journal startup not granted".into(),
            ));
        }
        self.host.journal_startup_context(&self.context)
    }

    pub fn journal_compaction_granted(&self) -> bool {
        self.host.journal_compaction_granted()
    }

    pub fn journal_compaction_context(&self) -> Result<JournalStartupSnapshot, SubjektivHostError> {
        if !self.host.journal_compaction_granted() {
            return Err(SubjektivHostError::Unavailable(
                "Journal compaction not granted".into(),
            ));
        }
        self.host.journal_compaction_context(&self.context)
    }
    pub fn new(
        host: Arc<dyn SubjektivHost>,
        context: SubjektivHostContext,
    ) -> std::io::Result<Self> {
        let language = host.settings().language;
        if context.worker_id.trim().is_empty()
            || context.session_id.trim().is_empty()
            || context.worker_id.chars().any(char::is_control)
            || context.session_id.chars().any(char::is_control)
            || !manifest::is_normalized_subjektiv_memory_language(&language)
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "invalid subjektiv Host context/settings",
            ));
        }
        Ok(Self { host, context })
    }
    pub fn memory_journal(
        &self,
        request: MemoryJournalRequest,
    ) -> Result<MemoryJournalResponse, SubjektivHostError> {
        self.host.memory_journal(&self.context, request)
    }
    pub fn chat(
        &self,
        operation: ChatWorkerOperation,
    ) -> Result<ChatWorkerResponse, SubjektivHostError> {
        self.authorize_operation(chat_operation_name(&operation))?;
        self.host.chat(&self.context, operation)
    }
    pub fn memory(
        &self,
        operation: SubjektivMemoryBackendOperation,
    ) -> Result<SubjektivMemoryBackendResponse, SubjektivHostError> {
        if let SubjektivMemoryBackendOperation::StageExplicit(input) = &operation
            && input.session_id != self.context.session_id
        {
            return Err(SubjektivHostError::InvalidArgument(
                "explicit staging targets a foreign Session".into(),
            ));
        }
        if matches!(
            operation,
            SubjektivMemoryBackendOperation::DecideCandidate(_)
                | SubjektivMemoryBackendOperation::PrepareSurface(_)
                | SubjektivMemoryBackendOperation::PublishSurface(_)
                | SubjektivMemoryBackendOperation::FailSurface(_)
        ) && !self.host.consolidation_granted()
        {
            return Err(SubjektivHostError::InvalidArgument(
                "Host did not grant consolidation".into(),
            ));
        }
        self.host.memory(&self.context, operation)
    }
    pub fn session(
        &self,
        operation: SubjektivSessionBackendOperation,
    ) -> Result<SubjektivSessionBackendResponse, SubjektivHostError> {
        self.host.session(&self.context, operation)
    }
    pub async fn prepare_subjektiv_memory_surface(
        &self,
    ) -> Result<SubjektivSurfacePrepareResponse, SubjektivHostError> {
        match self.memory(SubjektivMemoryBackendOperation::PrepareSurface(
            SubjektivSurfacePrepareRequest {},
        ))? {
            SubjektivMemoryBackendResponse::SurfacePrepared(value) => Ok(value),
            _ => Err(SubjektivHostError::Unavailable(
                "unexpected surface preparation response".into(),
            )),
        }
    }
    pub async fn publish_subjektiv_memory_surface(
        &self,
        input: SubjektivSurfacePublishRequest,
    ) -> Result<SubjektivSurfacePublishResponse, SubjektivHostError> {
        match self.memory(SubjektivMemoryBackendOperation::PublishSurface(input))? {
            SubjektivMemoryBackendResponse::SurfacePublished(value) => Ok(value),
            _ => Err(SubjektivHostError::Unavailable(
                "unexpected surface publication response".into(),
            )),
        }
    }
    pub async fn fail_subjektiv_memory_surface(
        &self,
        input: SubjektivSurfaceFailureRequest,
    ) -> Result<SubjektivSurfaceFailureResponse, SubjektivHostError> {
        match self.memory(SubjektivMemoryBackendOperation::FailSurface(input))? {
            SubjektivMemoryBackendResponse::SurfaceFailed(value) => Ok(value),
            _ => Err(SubjektivHostError::Unavailable(
                "unexpected surface failure response".into(),
            )),
        }
    }
}

#[cfg(test)]
pub(crate) fn mixed_memory_success_fixture(body: &str, extra_field: &str) -> String {
    let mut envelope: serde_json::Value = serde_json::from_str(body).unwrap();
    envelope[extra_field] = match extra_field {
        "diagnostics" => {
            serde_json::json!([{"code":"stale_cursor","severity":"error","message":"synthetic-canary"}])
        }
        "review_attempt" => serde_json::json!({"request_event_id":"synthetic-canary"}),
        "failure" => serde_json::json!("synthetic-canary"),
        _ => unreachable!(),
    };
    envelope.to_string()
}

#[cfg(test)]
pub(crate) fn test_connection(client: Arc<dyn WorkspaceClient>) -> SubjektivHostConnection {
    let mut config = manifest::ResolvedSubjektivFeatureConfig::default();
    config.profile.enabled = true;
    config.profile.consolidation_tools = true;
    config
        .bind_workspace_settings(manifest::SubjektivMemorySettingsSnapshot {
            workspace_id: client.workspace_id().unwrap().to_string(),

            language: "English".into(),
        })
        .unwrap();
    SubjektivHostConnection::new(
        BackendSubjektivHost::from_resolved_config(&config, client)
            .unwrap()
            .unwrap(),
        SubjektivHostContext {
            worker_id: "worker-test".into(),
            session_id: "session-1".into(),
        },
    )
    .unwrap()
}

#[cfg(test)]
pub(crate) fn test_subject_authorization_response(
    request: &WorkspaceRequest,
    workspace_id: &str,
    allowed: &[&str],
) -> Option<crate::worker::WorkspaceResponse> {
    use server_api::authorization::{BoundAuthorizationTarget, BoundOperationAuthorizationRequest};
    if !request.path.ends_with("/authorization/bound-check") {
        return None;
    }
    assert_eq!(request.method, WorkspaceRequestMethod::Post);
    assert_eq!(
        request.path,
        format!("/api/w/{workspace_id}/authorization/bound-check")
    );
    let input: BoundOperationAuthorizationRequest =
        serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
    assert_eq!(input.target, BoundAuthorizationTarget::Subject {});
    let granted = allowed.contains(&input.operation.as_str());
    let body = if granted {
        serde_json::json!({
            "scope": {"kind": "subject", "workspace_id": workspace_id, "subject_id": "subject-fixture"}
        })
        .to_string()
    } else {
        // A status or arbitrary message alone is not a typed Host denial.
        use workdir::authorization::{
            HostAuthorizationClassification, HostAuthorizationFailure, HostAuthorizationReason,
        };
        let mut error = server_api::RepositoryApiError::new(
            403,
            "forbidden",
            "operation not granted by Subject fixture",
            vec![],
        );
        error.authorization = Some(HostAuthorizationFailure::local(
            HostAuthorizationClassification::Denied,
            HostAuthorizationReason::HostDenied,
        ));
        serde_json::to_string(&error).unwrap()
    };
    Some(crate::worker::WorkspaceResponse {
        content_type: Some("application/json".into()),
        status: if granted { 200 } else { 403 },
        body,
    })
}

#[cfg(test)]
#[path = "subjektiv_session_registration_tests.rs"]
mod session_registration_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Method, WorkerBootstrap, WorkerBootstrapLayout, WorkerFilesystemAuthority, WorkerManifest,
        WorkerWorkspaceContext,
    };
    use agen::llm_client::event::{Event as LlmEvent, ResponseStatus, StatusEvent};
    use agen::llm_client::{ClientError, LlmClient, Request};
    use async_trait::async_trait;
    use futures_util::Stream;
    use session_store::{CombinedStore, FsStore, FsWorkerStore, WorkerMetadataStore};
    use std::pin::Pin;
    use std::sync::Mutex;

    #[test]
    fn staged_candidate_confirmation_requires_the_original_receipt_and_proposal() {
        let target = SubjektivMemoryProposalTarget {
            memory_id: "memory-a".into(),
            expected_change_id: "change-a".into(),
        };
        let intent = SubjektivMemoryChangeIntent::Revise;
        let pending = MemoryResponseBinding::StageExplicit(
            "receipt-a".into(),
            Some((target.clone(), intent)),
        );
        let good = SubjektivMemoryStageExplicitResponse {
            candidate_id: "receipt-a".into(),
            receipt_id: "receipt-a".into(),
            status: SubjektivMemoryReceiptStatus::Staged,
            target: Some(target),
            intent: Some(intent),
        };
        assert!(pending.matches(&SubjektivMemoryBackendResponse::Staged(good.clone())));
        for invalid in [
            SubjektivMemoryStageExplicitResponse {
                status: SubjektivMemoryReceiptStatus::PendingCommit,
                ..good.clone()
            },
            SubjektivMemoryStageExplicitResponse {
                candidate_id: "other".into(),
                ..good.clone()
            },
            SubjektivMemoryStageExplicitResponse {
                intent: None,
                ..good.clone()
            },
            SubjektivMemoryStageExplicitResponse {
                target: Some(SubjektivMemoryProposalTarget {
                    memory_id: "other".into(),
                    expected_change_id: "change-a".into(),
                }),
                ..good.clone()
            },
        ] {
            assert!(!pending.matches(&SubjektivMemoryBackendResponse::Staged(invalid)));
        }
    }

    #[test]
    fn conversation_memory_response_does_not_infer_a_reason_from_status_or_prose() {
        let response = || WorkspaceResponse {
            status: 403,
            content_type: Some("text/html".into()),
            body: "synthetic body canary".into(),
        };
        // Same legacy projection formerly used by Conversation and Memory.
        let before = decode::<serde_json::Value>(response()).unwrap_err();
        assert!(
            matches!(&before, SubjektivHostError::PermissionDenied(message) if message == "synthetic body canary")
        );
        let after = decode_conversation_or_memory::<serde_json::Value>(
            response(),
            OperationConflictScope::ChatSend,
        )
        .unwrap_err();
        assert!(matches!(
            after,
            SubjektivHostError::OperationHttp(ClientFailure::InvalidResponseHeader {
                status: 403,
                name: "content-type"
            })
        ));
        assert!(!format!("{after:?} {after}").contains("synthetic body canary"));
        let reply = || WorkspaceResponse {
            status: 409,
            content_type: Some("application/json".into()),
            body: r#"{"error":"Conflict","message":"stale_cursor: synthetic body canary"}"#.into(),
        };
        assert!(matches!(
            decode::<serde_json::Value>(reply()),
            Err(SubjektivHostError::Conflict { .. })
        ));
        assert!(matches!(
            decode_conversation_or_memory::<serde_json::Value>(
                reply(),
                OperationConflictScope::MemoryCursor
            ),
            Err(SubjektivHostError::OperationResponse {
                status: 409,
                reason: "conflict"
            })
        ));
    }

    #[test]
    fn consolidation_removal_lookup_is_an_observation_not_invalid_argument() {
        use protocol::control_failure::{RemovalLookup, RuntimeControlCause as C};
        for cause in [
            C::WorkerMissing,
            C::TimedOut,
            C::AuthorizationFailed,
            C::InvalidResponse,
        ] {
            let lookup = RemovalLookup::new(cause);
            let problem = server_api::removal_lookup::problem(lookup);
            let error = decode_consolidation(crate::WorkspaceResponse {
                status: problem.status,
                content_type: Some(problem.content_type.into()),
                body: String::from_utf8(problem.body.to_vec()).unwrap(),
            })
            .unwrap_err();
            assert!(matches!(&error,SubjektivHostError::RemovalLookup(v) if *v==lookup));
            assert!(error.to_string().contains(&lookup.correlation.to_string()));
            let ToolError::ExecutionFailure(out) = ToolError::from(error) else {
                panic!("lookup lost")
            };
            let body: serde_json::Value =
                serde_json::from_str(out.content.as_deref().unwrap()).unwrap();
            assert_eq!(body["boundary"], "observation");
            assert_eq!(
                body["failure"]["context"]["operations"][0]["stage"],
                "target_lookup"
            );
            assert_eq!(
                body["failure"]["context"]["correlation"],
                lookup.correlation.to_string()
            );
        }
    }

    #[test]
    fn non_chat_local_hosts_do_not_inherit_public_conversation_access() {
        let host = Arc::new(LocalHost::default());
        let context = SubjektivHostContext {
            worker_id: "worker".into(),
            session_id: "session".into(),
        };
        let read = ChatWorkerOperation::Read {
            conversation_id: "conversation".into(),
            query: ChatMessagePageQuery::default(),
        };
        assert!(matches!(
            host.chat(&context, read.clone()),
            Err(SubjektivHostError::PermissionDenied(_))
        ));
        let connection = SubjektivHostConnection::new(host, context).unwrap();
        assert!(matches!(
            connection.chat(read),
            Err(SubjektivHostError::PermissionDenied(_))
        ));
    }

    #[derive(Default)]
    struct LocalHost {
        startup: Option<JournalStartupSnapshot>,
        startup_error: bool,
        startup_calls: std::sync::atomic::AtomicUsize,
        contexts: Mutex<Vec<SubjektivHostContext>>,
        attributed: Mutex<Vec<(SubjektivHostContext, bool)>>,
        journal_operations: Vec<&'static str>,
        journal_observer:
            Option<Arc<dyn Fn(&SubjektivHostContext, JournalRecordingReason) + Send + Sync>>,
    }
    impl SubjektivHost for LocalHost {
        fn authorize_operation(
            &self,
            _context: &SubjektivHostContext,
            operation: &str,
        ) -> Result<(), SubjektivHostError> {
            match operation {
                "memory.resident.read" | "memory.resident.supply" => Ok(()),
                operation if self.journal_operations.contains(&operation) => Ok(()),
                _ => Err(SubjektivHostError::PermissionDenied(format!(
                    "test local Host did not grant `{operation}`"
                ))),
            }
        }

        fn journal_startup_granted(&self) -> bool {
            self.startup.is_some() || self.startup_error
        }
        fn journal_startup_context(
            &self,
            _context: &SubjektivHostContext,
        ) -> Result<JournalStartupSnapshot, SubjektivHostError> {
            self.startup_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.startup_error {
                return Err(SubjektivHostError::Unavailable(
                    "startup read failed".into(),
                ));
            }
            self.startup
                .clone()
                .ok_or_else(|| SubjektivHostError::Unavailable("startup not granted".into()))
        }
        fn journal_recording_granted(&self) -> bool {
            self.journal_observer.is_some()
        }
        fn request_journal_recording(
            &self,
            context: &SubjektivHostContext,
            reason: JournalRecordingReason,
        ) -> Result<JournalRecordingResponse, SubjektivHostError> {
            if let Some(observer) = &self.journal_observer {
                observer(context, reason);
                Ok(JournalRecordingResponse::Accepted)
            } else {
                Err(SubjektivHostError::Unavailable(
                    "test Host did not grant Journal recording".into(),
                ))
            }
        }
        fn settings(&self) -> SubjektivHostSettings {
            SubjektivHostSettings {
                language: "English".into(),
            }
        }
        fn memory(
            &self,
            context: &SubjektivHostContext,
            operation: SubjektivMemoryBackendOperation,
        ) -> Result<SubjektivMemoryBackendResponse, SubjektivHostError> {
            self.contexts.lock().unwrap().push(context.clone());
            match operation {
                SubjektivMemoryBackendOperation::ResidentContext(_) => {
                    Ok(SubjektivMemoryBackendResponse::ResidentContext(
                        SubjektivResidentContextOutput {
                            behavior_md: "Explicit local subject behavior.".into(),
                            memory_surface: memory::subject::MemoryResidentSummaryOutput {
                                availability:
                                    memory::subject::MemoryResidentSummaryAvailability::Ungenerated,
                                content: None,
                            },
                        },
                    ))
                }
                _ => Err(SubjektivHostError::Unavailable(
                    "not granted by test Host".into(),
                )),
            }
        }
        fn session(
            &self,
            _: &SubjektivHostContext,
            _: SubjektivSessionBackendOperation,
        ) -> Result<SubjektivSessionBackendResponse, SubjektivHostError> {
            Err(SubjektivHostError::Unavailable("not used".into()))
        }
        fn stage_candidate(
            &self,
            _: &SubjektivHostContext,
            _: MemoryStageCandidateOperation,
        ) -> Result<SubjektivStageCandidateResponse, SubjektivHostError> {
            Err(SubjektivHostError::Unavailable("not used".into()))
        }
        fn record_session(
            &self,
            context: &SubjektivHostContext,
            create_if_missing: bool,
        ) -> Result<SubjektivRecordSessionResponse, SubjektivHostError> {
            self.attributed
                .lock()
                .unwrap()
                .push((context.clone(), create_if_missing));
            Ok(SubjektivRecordSessionResponse {
                subject_id: "test-owned-local-subject".into(),
                session_id: context.session_id.clone(),
            })
        }
        fn request_consolidation(
            &self,
            _: &SubjektivHostContext,
            _: MemoryConsolidateStagingOperation,
        ) -> Result<MemoryConsolidationOutput, SubjektivHostError> {
            Err(SubjektivHostError::Unavailable("no candidates".into()))
        }
    }

    #[derive(Debug)]
    struct BoundAuthorizationClient {
        status: u16,
        requests: Mutex<Vec<WorkspaceRequest>>,
    }

    impl WorkspaceClient for BoundAuthorizationClient {
        fn workspace_id(&self) -> Option<&str> {
            Some("test-workspace")
        }
        fn kind(&self) -> &str {
            "test-bound-authorization"
        }
        fn is_available(&self) -> bool {
            true
        }
        fn execute(
            &self,
            request: WorkspaceRequest,
        ) -> Result<crate::WorkspaceResponse, crate::WorkspaceClientError> {
            self.requests.lock().unwrap().push(request);
            Ok(crate::worker::test_host_authorization_response(
                self.status,
                r#"{"scope":null}"#.into(),
            ))
        }
    }

    #[test]
    fn bound_subject_authorization_separates_denial_from_unavailable_without_identity_input() {
        for status in [200, 403, 503] {
            let client = Arc::new(BoundAuthorizationClient {
                status,
                requests: Mutex::new(vec![]),
            });
            let connection = SubjektivHostConnection::new(
                Arc::new(BackendSubjektivHost {
                    client: client.clone(),
                    settings: SubjektivHostSettings {
                        language: "English".into(),
                    },
                    workspace_id: "test-workspace".into(),
                    consolidation_granted: false,
                }),
                SubjektivHostContext {
                    worker_id: "host-worker".into(),
                    session_id: "host-session".into(),
                },
            )
            .unwrap();
            let result = connection.authorize_operation("memory.resident.supply");
            match status {
                200 => assert!(result.is_ok()),
                403 => assert!(matches!(
                    result,
                    Err(SubjektivHostError::PermissionDenied(_))
                )),
                503 => assert!(matches!(result, Err(SubjektivHostError::Unavailable(_)))),
                _ => unreachable!(),
            }
            let requests = client.requests.lock().unwrap();
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].method, WorkspaceRequestMethod::Post);
            assert_eq!(
                requests[0].path,
                "/api/w/test-workspace/authorization/bound-check"
            );
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(requests[0].body.as_deref().unwrap())
                    .unwrap(),
                serde_json::json!({
                    "operation": "memory.resident.supply",
                    "target": {"kind": "subject"},
                })
            );
            drop(requests);
            if status == 403 {
                assert!(matches!(
                    connection.host.memory(
                        &connection.context,
                        SubjektivMemoryBackendOperation::ResidentContext(Default::default()),
                    ),
                    Err(SubjektivHostError::PermissionDenied(_))
                ));
                assert!(matches!(
                    connection.host.request_consolidation(
                        &connection.context,
                        MemoryConsolidateStagingOperation { force: false },
                    ),
                    Err(SubjektivHostError::PermissionDenied(_))
                ));
                let requests = client.requests.lock().unwrap();
                assert_eq!(requests.len(), 3);
                assert!(
                    requests.iter().all(|request| {
                        request.path == "/api/w/test-workspace/authorization/bound-check"
                    }),
                    "denied direct Host calls must not reach protected Memory reads or Job admission"
                );
                let operations: Vec<String> = requests
                    .iter()
                    .map(|request| {
                        serde_json::from_str::<serde_json::Value>(request.body.as_deref().unwrap())
                            .unwrap()["operation"]
                            .as_str()
                            .unwrap()
                            .to_owned()
                    })
                    .collect();
                assert_eq!(
                    operations,
                    [
                        "memory.resident.supply",
                        "memory.resident.read",
                        "memory.consolidation.request"
                    ]
                );
            }
        }
    }

    #[derive(Clone)]
    struct ScriptedClient(tokio::sync::mpsc::UnboundedSender<Request>);
    #[async_trait]
    impl LlmClient for ScriptedClient {
        fn clone_boxed(&self) -> Box<dyn LlmClient> {
            Box::new(self.clone())
        }
        async fn stream(
            &self,
            request: Request,
        ) -> Result<Pin<Box<dyn Stream<Item = Result<LlmEvent, ClientError>> + Send>>, ClientError>
        {
            self.0.send(request).unwrap();
            Ok(Box::pin(futures_util::stream::iter(vec![
                Ok(LlmEvent::text_block_start(0)),
                Ok(LlmEvent::text_delta(0, "Done.")),
                Ok(LlmEvent::text_block_stop(0, None)),
                Ok(LlmEvent::Status(StatusEvent {
                    status: ResponseStatus::Completed,
                })),
            ])))
        }
    }

    #[derive(Clone, Default)]
    struct TaskScriptClient(Arc<std::sync::atomic::AtomicUsize>);
    #[async_trait]
    impl LlmClient for TaskScriptClient {
        fn clone_boxed(&self) -> Box<dyn LlmClient> {
            Box::new(self.clone())
        }
        async fn stream(
            &self,
            _: Request,
        ) -> Result<Pin<Box<dyn Stream<Item = Result<LlmEvent, ClientError>> + Send>>, ClientError>
        {
            let step = self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let call = match step {
                0 => Some((
                    "create",
                    "TaskCreate",
                    r#"{"subject":"verify boundary","description":"persist before admission"}"#,
                )),
                1 => Some((
                    "failed",
                    "TaskUpdate",
                    r#"{"taskid":999,"status":"completed"}"#,
                )),
                2 => Some((
                    "progress",
                    "TaskUpdate",
                    r#"{"taskid":1,"status":"inprogress"}"#,
                )),
                3 => Some((
                    "complete",
                    "TaskUpdate",
                    r#"{"taskid":1,"status":"completed"}"#,
                )),
                _ => None,
            };
            if step > 4 {
                return Err(ClientError::Config("scripted interruption".into()));
            }
            let mut events = if let Some((id, name, input)) = call {
                vec![
                    LlmEvent::tool_use_start(0, id, name),
                    LlmEvent::tool_input_delta(0, input),
                    LlmEvent::tool_use_stop(0),
                ]
            } else {
                vec![
                    LlmEvent::text_block_start(0),
                    LlmEvent::text_delta(0, "Done."),
                    LlmEvent::text_block_stop(0, None),
                ]
            };
            events.push(LlmEvent::Status(StatusEvent {
                status: ResponseStatus::Completed,
            }));
            Ok(Box::pin(futures_util::stream::iter(
                events.into_iter().map(Ok),
            )))
        }
    }

    // Integration boundary: real Bootstrap/controller, Task tools, Agen, annotation writer,
    // and FsStore. Only the external Journal Host and LLM transport are replaced.
    #[tokio::test]
    async fn journal_task_admission_observes_saved_success_before_run_finishes_and_each_run_requests()
     {
        use session_store::{LogEntry, LoggedItem, Store};
        let temp = tempfile::tempdir().unwrap();
        let _sandbox =
            crate::runtime::worker_allocation::test_util::RuntimeDirSandbox::new(temp.path());
        let mut manifest = WorkerManifest::from_toml(&format!(
            r#"
[worker]
name = "journal-boundary-{}"
[model]
scheme = "anthropic"
model_id = "scripted-model"
[engine]
[scope]
allow = []
[feature.task]
enabled = true
"#,
            uuid::Uuid::now_v7()
        ))
        .unwrap();
        manifest.feature.subjektiv.profile.enabled = true;
        manifest.feature.subjektiv.profile.extraction.enabled = false;
        let store = CombinedStore::new(
            FsStore::new(temp.path().join("sessions")).unwrap(),
            FsWorkerStore::new(temp.path().join("workers")).unwrap(),
        );
        let read_store = store.clone();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let host = Arc::new(LocalHost {
            journal_operations: vec!["journal.recording.request"],
            journal_observer: Some(Arc::new(move |context, reason| {
                let session_id = context.session_id.parse().unwrap();
                let logs = read_store
                    .list_segments(session_id)
                    .unwrap()
                    .into_iter()
                    .flat_map(|segment| read_store.read_all(session_id, segment).unwrap())
                    .collect::<Vec<_>>();
                let complete_saved = logs.iter().any(|entry| matches!(entry,
                    LogEntry::AnnotatedToolResult { entry, .. }
                    if matches!(&entry.item, LoggedItem::ToolResult { call_id, is_error: false, .. } if call_id == "complete")));
                tx.send((reason, complete_saved)).unwrap();
            })),
            ..LocalHost::default()
        });
        let prepared = WorkerBootstrap::new(
            manifest,
            store,
            crate::PromptCatalogSource::builtins_only(),
            WorkerWorkspaceContext::local_filesystem(None),
            WorkerFilesystemAuthority::None,
            WorkerBootstrapLayout::Direct {
                runtime_base: temp.path().join("runtime"),
            },
        )
        .with_model_client(TaskScriptClient::default())
        .with_subjektiv_host(host)
        .prepare()
        .await
        .unwrap();
        let controller = prepared.start().await.unwrap();
        controller
            .handle
            .send(Method::submit_text(
                protocol::new_submission_request_id(),
                "Use the task tools.",
            ))
            .await
            .unwrap();
        let first = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            first,
            (JournalRecordingReason::TaskCompleted, true),
            "Task failed/inprogress must not request admission; completed result must already be saved"
        );
        let second = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(second, (JournalRecordingReason::RunCommitted, true));
        controller
            .handle
            .send(Method::submit_text(
                protocol::new_submission_request_id(),
                "Short interrupted turn.",
            ))
            .await
            .unwrap();
        let third = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            third.0,
            JournalRecordingReason::RunCommitted,
            "interrupted short runs also request Host reconciliation"
        );
        controller
            .handle
            .send(Method::Shutdown {
                command: protocol::WorkerCommandEnvelope::new(1),
            })
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), controller.shutdown)
            .await
            .unwrap()
            .unwrap();
        controller.controller_task.await.unwrap();
    }

    #[tokio::test]
    async fn journal_boundaries_request_without_threshold_and_only_compact_rewrite_requests() {
        use crate::hook::*;
        let reasons = Arc::new(Mutex::new(Vec::new()));
        let observed = reasons.clone();
        let host = Arc::new(LocalHost {
            journal_operations: vec!["journal.recording.request"],
            journal_observer: Some(Arc::new(move |_, reason| {
                observed.lock().unwrap().push(reason);
            })),
            ..LocalHost::default()
        });
        let connection = SubjektivHostConnection::new(
            host,
            SubjektivHostContext {
                worker_id: "worker".into(),
                session_id: "session".into(),
            },
        )
        .unwrap();
        let feature = JournalRecordingFeature::new(connection).unwrap();
        for exit in [
            RunCommittedExit::Finished,
            RunCommittedExit::Interrupted,
            RunCommittedExit::Paused,
            RunCommittedExit::Yielded,
        ] {
            <JournalRecordingFeature as Hook<RunCommitted>>::call(
                &feature,
                &RunCommittedContext {
                    invocation: HookInvocationContext::default(),
                    exit,
                    committed_history: HookHistoryRange::default(),
                },
            )
            .await
            .unwrap();
        }
        for kind in [
            SessionRewriteKind::Rewind,
            SessionRewriteKind::Compact,
            SessionRewriteKind::Fork,
            SessionRewriteKind::Restore,
        ] {
            assert_eq!(
                <JournalRecordingFeature as Hook<BeforeSessionRewrite>>::call(
                    &feature,
                    &BeforeSessionRewriteContext {
                        invocation: HookInvocationContext::default(),
                        kind,
                        current_history: HookHistoryRange::default(),
                    }
                )
                .await
                .unwrap(),
                BeforeSessionRewriteAction::Continue
            );
        }
        <JournalRecordingFeature as Hook<WorkerRestored>>::call(
            &feature,
            &WorkerRestoredContext::new(
                HookInvocationContext::default(),
                RestoreSystemItemAppendHandle::new(Arc::default()),
            ),
        )
        .await
        .unwrap();
        assert_eq!(
            *reasons.lock().unwrap(),
            vec![
                JournalRecordingReason::RunCommitted,
                JournalRecordingReason::RunCommitted,
                JournalRecordingReason::RunCommitted,
                JournalRecordingReason::RunCommitted,
                JournalRecordingReason::BeforeCompact,
                JournalRecordingReason::WorkerRestored,
            ]
        );
    }

    // Production Direct bootstrap, Feature selection/rendering, Core, FsStore,
    // and model Request. The authenticated Host boundary and provider are fake;
    // real Backend/standalone authority and live continuation are not claimed.
    #[tokio::test]
    async fn direct_startup_journal_is_durable_before_first_user_and_provider_exactly_once() {
        use session_store::{LogEntry, LoggedSessionHistoryOrigin, Store, SystemItem};
        use std::sync::atomic::Ordering;
        for (empty, omitted) in [(false, false), (true, false), (true, true)] {
            let contributes_context = !empty || omitted;
            let temp = tempfile::tempdir().unwrap();
            let _sandbox =
                crate::runtime::worker_allocation::test_util::RuntimeDirSandbox::new(temp.path());
            let name = format!("startup-{}", uuid::Uuid::now_v7());
            let mut manifest = WorkerManifest::from_toml(&format!("[worker]\nname='{name}'\n[model]\nscheme='anthropic'\nmodel_id='scripted'\n[engine]\n[scope]\nallow=[]")).unwrap();
            manifest.feature.subjektiv.profile.enabled = true;
            manifest.feature.subjektiv.profile.extraction.enabled = false;
            let snapshot = JournalStartupSnapshot {
                subject_id: "subject".into(),
                omitted,
                journals: if empty {
                    vec![]
                } else {
                    vec![subjektiv::journal::startup::StartupJournal {
                        journal_id: "journal".into(),
                        source_session_id: "previous-session".into(),
                        state_token: "consistent-token".into(),
                        process_order: 4,
                        process_byte: 0,
                        current_position: "B adopted after correcting A; implementation unfinished"
                            .into(),
                        entries: vec![],
                        omitted: true,
                    }]
                },
            };
            let host = Arc::new(LocalHost {
                startup: Some(snapshot.clone()),
                journal_operations: vec!["journal.startup.read", "journal.startup.supply"],
                ..LocalHost::default()
            });
            let store = CombinedStore::new(
                FsStore::new(temp.path().join("sessions")).unwrap(),
                FsWorkerStore::new(temp.path().join("workers")).unwrap(),
            );
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let prepared = WorkerBootstrap::new(
                manifest,
                store.clone(),
                crate::PromptCatalogSource::builtins_only(),
                WorkerWorkspaceContext::local_filesystem(None),
                WorkerFilesystemAuthority::None,
                WorkerBootstrapLayout::Direct {
                    runtime_base: temp.path().join("runtime"),
                },
            )
            .with_model_client(ScriptedClient(tx))
            .with_subjektiv_host(host.clone())
            .prepare()
            .await
            .unwrap();
            let (session, segment) = (
                prepared.worker().session_id(),
                prepared.worker().segment_id(),
            );
            let controller = prepared.start().await.unwrap();
            let initial = store.read_all(session, segment).unwrap();
            let journal = initial.iter().find_map(|entry| match entry {
                LogEntry::AnnotatedSystemItem { entry, .. }
                    if entry
                        .metadata
                        .input_metadata
                        .as_ref()
                        .and_then(|input| input.feature_payload())
                        .is_some_and(|payload| payload.schema() == "journal:startup") =>
                {
                    Some(entry)
                }
                _ => None,
            });
            assert_eq!(journal.is_some(), contributes_context);
            let body = journal.map(|journal| {
                assert_eq!(
                    journal.metadata.origin,
                    LoggedSessionHistoryOrigin::Provided {
                        producer: "subjektiv.journal".into()
                    }
                );
                let SystemItem::Input { body } = &journal.item else {
                    unreachable!()
                };
                let payload = journal
                    .metadata
                    .input_metadata
                    .as_ref()
                    .unwrap()
                    .feature_payload()
                    .unwrap()
                    .decode::<crate::feature::builtin::journal::JournalStartupInput>(
                        "journal:startup",
                        1,
                    )
                    .unwrap();
                let saved = serde_json::to_value(&payload.snapshot).unwrap();
                let snapshot_sha256 = &payload.snapshot_sha256;
                let prompt_provenance = &payload.prompt_provenance;
                assert_eq!(saved, serde_json::to_value(&snapshot).unwrap());
                use sha2::{Digest, Sha256};
                assert_eq!(
                    *snapshot_sha256,
                    Sha256::digest(serde_json::to_vec(&saved).unwrap())
                        .iter()
                        .map(|byte| format!("{byte:02x}"))
                        .collect::<String>()
                );
                assert_eq!(
                    prompt_provenance.logical_name,
                    "internal.subjektiv_journal_startup"
                );
                let yaml = body.strip_prefix("## Prior Journal context\n\n").unwrap();
                let view: serde_yaml::Value = serde_yaml::from_str(yaml).unwrap();
                if empty {
                    assert_eq!(view["omitted"].as_bool(), Some(true));
                } else {
                    assert_eq!(
                        view["journals"][0]["current_position"].as_str(),
                        Some(snapshot.journals[0].current_position.as_str())
                    );
                }
                for hidden in [
                    "consistent-token",
                    "previous-session",
                    "state_token",
                    "subject_id",
                    "process_order",
                ] {
                    assert!(!body.contains(hidden));
                }
                body.as_str()
            });
            assert!(
                !initial
                    .iter()
                    .any(|e| matches!(e, LogEntry::AnnotatedUserInput { .. }))
            );
            let mut events = controller.handle.subscribe();
            for user in ["FIRST_USER_REQUEST", "SECOND_USER_REQUEST"] {
                controller
                    .handle
                    .send(Method::submit_text(
                        protocol::new_submission_request_id(),
                        user,
                    ))
                    .await
                    .unwrap();
                let request = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                    .await
                    .unwrap()
                    .unwrap();
                if let Some(body) = body {
                    let index = request
                        .items
                        .iter()
                        .position(|item| item.as_text() == Some(body))
                        .unwrap();
                    let user_index = request
                        .items
                        .iter()
                        .position(|item| item.as_text() == Some("FIRST_USER_REQUEST"))
                        .unwrap();
                    assert!(index < user_index);
                    assert!(matches!(
                        request.items[index],
                        agen::Item::Message {
                            role: agen::llm_client::types::Role::System,
                            ..
                        }
                    ));
                    assert_eq!(
                        request
                            .items
                            .iter()
                            .filter(|item| item.as_text() == Some(body))
                            .count(),
                        1
                    );
                } else {
                    assert!(!request.items.iter().any(|item| {
                        item.as_text()
                            .is_some_and(|text| text.contains("Prior Journal context"))
                    }));
                }
                tokio::time::timeout(Duration::from_secs(5), async {
                    loop {
                        if matches!(events.recv().await.unwrap(), protocol::Event::RunEnd { .. }) {
                            break;
                        }
                    }
                })
                .await
                .unwrap();
            }
            assert_eq!(host.startup_calls.load(Ordering::SeqCst), 1);
            let logs = store.read_all(session, segment).unwrap();
            assert_eq!(logs.iter().filter(|entry| matches!(entry, LogEntry::AnnotatedSystemItem { entry, .. } if entry.metadata.input_metadata.as_ref().and_then(|input| input.feature_payload()).is_some_and(|payload| payload.schema() == "journal:startup"))).count(), usize::from(contributes_context));
            controller
                .handle
                .send(Method::Shutdown {
                    command: protocol::WorkerCommandEnvelope::new(1),
                })
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(5), controller.shutdown)
                .await
                .unwrap()
                .unwrap();
            controller.controller_task.await.unwrap();
        }
    }

    #[tokio::test]
    async fn direct_startup_read_denial_supply_denial_and_unavailable_never_expose_a_head_or_provider()
     {
        use session_store::Store;
        for (operations, unavailable, expected_reads, diagnostic) in [
            (
                vec!["journal.startup.read", "journal.startup.supply"],
                true,
                1,
                "startup read failed",
            ),
            (vec![], false, 0, "journal.startup.read"),
            (
                vec!["journal.startup.read"],
                false,
                1,
                "journal.startup.supply",
            ),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let _sandbox =
                crate::runtime::worker_allocation::test_util::RuntimeDirSandbox::new(temp.path());
            let mut manifest = WorkerManifest::from_toml(&format!("[worker]\nname='startup-error-{}'\n[model]\nscheme='anthropic'\nmodel_id='scripted'\n[engine]\n[scope]\nallow=[]", uuid::Uuid::now_v7())).unwrap();
            manifest.feature.subjektiv.profile.enabled = true;
            manifest.feature.subjektiv.profile.extraction.enabled = false;
            let store = CombinedStore::new(
                FsStore::new(temp.path().join("sessions")).unwrap(),
                FsWorkerStore::new(temp.path().join("workers")).unwrap(),
            );
            let host = Arc::new(LocalHost {
                startup: Some(JournalStartupSnapshot {
                    subject_id: "subject".into(),
                    journals: vec![],
                    omitted: true,
                }),
                startup_error: unavailable,
                journal_operations: operations,
                ..LocalHost::default()
            });
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let prepared = WorkerBootstrap::new(
                manifest,
                store.clone(),
                crate::PromptCatalogSource::builtins_only(),
                WorkerWorkspaceContext::local_filesystem(None),
                WorkerFilesystemAuthority::None,
                WorkerBootstrapLayout::Direct {
                    runtime_base: temp.path().join("runtime"),
                },
            )
            .with_model_client(ScriptedClient(tx))
            .with_subjektiv_host(host.clone())
            .prepare()
            .await
            .unwrap();
            let (session, segment) = (
                prepared.worker().session_id(),
                prepared.worker().segment_id(),
            );
            let error = match prepared.start().await {
                Ok(_) => panic!("unauthorized or unavailable Journal startup exposed a controller"),
                Err(error) => error,
            };
            let crate::WorkerBootstrapError::Controller { source, .. } = error else {
                panic!("expected startup failure, got {error:?}");
            };
            assert!(source.to_string().contains(diagnostic), "{source}");
            assert!(!store.exists(session, segment).unwrap());
            assert!(rx.try_recv().is_err());
            assert_eq!(
                host.startup_calls.load(std::sync::atomic::Ordering::SeqCst),
                expected_reads
            );
        }
    }

    async fn launch_case(enabled: bool, attach: bool) {
        let temp = tempfile::tempdir().unwrap();
        let _runtime_sandbox =
            crate::runtime::worker_allocation::test_util::RuntimeDirSandbox::new(temp.path());
        let name = format!("subjektiv-host-{}", uuid::Uuid::now_v7());
        let mut manifest = WorkerManifest::from_toml(&format!(
            r#"
[worker]
name = "{name}"
[model]
scheme = "anthropic"
model_id = "scripted-model"
[engine]
[scope]
allow = []
[feature.task]
enabled = true
"#
        ))
        .unwrap();
        manifest.feature.subjektiv.profile.enabled = enabled;
        manifest.feature.subjektiv.profile.extraction.enabled = true;
        manifest.feature.subjektiv.profile.extraction.threshold = Some(u64::MAX);
        assert!(manifest.feature.subjektiv.workspace_settings.is_none());
        let store = CombinedStore::new(
            FsStore::new(temp.path().join("sessions")).unwrap(),
            FsWorkerStore::new(temp.path().join("workers")).unwrap(),
        );
        let host = Arc::new(LocalHost::default());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let bootstrap = WorkerBootstrap::new(
            manifest,
            store.clone(),
            crate::PromptCatalogSource::builtins_only(),
            WorkerWorkspaceContext::local_filesystem(None),
            WorkerFilesystemAuthority::None,
            WorkerBootstrapLayout::Direct {
                runtime_base: temp.path().join("runtime"),
            },
        )
        .with_model_client(ScriptedClient(tx));
        let bootstrap = if attach {
            bootstrap.with_subjektiv_host(host.clone())
        } else {
            bootstrap
        };
        let prepared = bootstrap.prepare().await.unwrap();
        let expected = SubjektivHostContext {
            worker_id: name.clone(),
            session_id: prepared.worker().session_id().to_string(),
        };
        assert!(
            prepared
                .worker()
                .manifest()
                .feature
                .subjektiv
                .workspace_settings
                .is_none()
        );
        assert!(prepared.worker().workspace_id().is_none());
        assert!(
            prepared
                .worker()
                .workspace_client()
                .workspace_id()
                .is_none()
        );
        let controller = prepared.start().await.unwrap();
        controller
            .handle
            .send(Method::submit_text(
                protocol::new_submission_request_id(),
                "Hello",
            ))
            .await
            .unwrap();
        let request = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let tools = request
            .tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>();
        assert!(
            tools.contains(&"TaskCreate"),
            "ordinary Features must survive"
        );
        for name in [
            "SubjektivMemoryQuery",
            "SubjektivMemoryRead",
            "SubjektivMemoryRemember",
            "SubjektivSessionList",
            "SubjektivSessionRead",
        ] {
            assert_eq!(tools.contains(&name), enabled && attach, "{name}");
        }
        assert!(!tools.contains(&"MemoryApplyCandidate"));
        let rendered = format!(
            "{}\n{}",
            request.system_prompt.as_deref().unwrap_or_default(),
            request
                .items
                .iter()
                .filter_map(|item| item.as_text())
                .collect::<Vec<_>>()
                .join("\n")
        );
        assert_eq!(
            rendered.contains("Explicit local subject behavior."),
            enabled && attach
        );
        if enabled && attach {
            assert_eq!(
                *host.attributed.lock().unwrap(),
                vec![(expected.clone(), true)]
            );
            assert!(
                host.contexts
                    .lock()
                    .unwrap()
                    .iter()
                    .all(|context| context == &expected)
            );
            let metadata = store.read_by_name(&name).unwrap().unwrap();
            assert!(matches!(
                metadata.subjektiv_session_attribution,
                Some(session_store::SubjektivSessionAttributionState::Confirmed { .. })
            ));
        } else {
            assert!(host.contexts.lock().unwrap().is_empty());
            assert!(host.attributed.lock().unwrap().is_empty());
        }
        controller
            .handle
            .send(Method::Shutdown {
                command: protocol::WorkerCommandEnvelope::new(1),
            })
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), controller.shutdown)
            .await
            .unwrap()
            .unwrap();
        controller.controller_task.await.unwrap();
    }

    #[tokio::test]
    async fn explicit_local_host_installs_ordinary_features_without_workspace_snapshot() {
        launch_case(true, true).await;
    }
    #[tokio::test]
    async fn enabled_policy_without_host_is_inert() {
        launch_case(true, false).await;
    }
    #[tokio::test]
    async fn disabled_policy_with_host_has_no_subjektiv_side_effects() {
        launch_case(false, true).await;
    }
    #[test]
    fn consolidation_installation_requires_separate_explicit_host_grant() {
        let connection = SubjektivHostConnection::new(
            Arc::new(LocalHost::default()),
            SubjektivHostContext {
                worker_id: "test-worker".into(),
                session_id: "test-session".into(),
            },
        )
        .unwrap();
        assert!(SubjektivConsolidationToolsFeature::new(connection).is_err());
    }
}
