#![doc = include_str!("../README.md")]
mod worker_create_error;
pub use runtime_api::{
    WorkerCancelOutcome, WorkerCancelRequest, WorkerCancelResult, WorkerCancelStage,
};
pub use worker_create_error::WorkerCreateApiError;

use std::collections::BTreeMap;

use api_macros::api;
pub use api_macros::axum as server_support;
pub use api_macros::reqwest as client_support;
pub use api_macros::{ApiContract, BinaryBody, HttpMethod, TransportMetadata, WebSocketOperation};
pub mod authorization;
mod configuration_error;
pub mod configuration_failure;
pub mod launch_policy;
pub use configuration_error::ConfigurationApiError;
mod repository_error;
pub mod repository_failure;
pub use repository_error::RepositoryBoundary;
mod repository_access_error;
pub mod repository_access_failure;
pub use repository_access_error::RepositoryAccessApiError;

pub mod configuration_adoption;
pub mod configuration_publication;
pub use configuration_publication::*;
pub mod feature_permissions;
pub use configuration_adoption::*;
pub use subjektiv_api::worker_initialization::ResolvedWorkerConnection;
pub use subjektiv_api::*;
mod subject_body;
pub use subject_body::*;
pub mod subject_policy;
pub use subject_policy::*;

mod drive;
mod workdir_capacity;
mod workdir_error;
pub use workdir_capacity::WorkingDirectoryFilesystemCapacityResponse;
pub mod workdir_management_error;
pub mod worker_workdirs;
pub use workdir_error::{WorkdirHttpApiError, WorkdirHttpBoundary};
pub use workdir_management_error::WorkdirManagementApiError;
mod drive_error;
pub mod drive_failure;
pub use drive_error::{DriveHttpApiError, DriveHttpBoundary};
pub use drive_failure::{DriveHttpFailureDetails, DriveHttpFailureVisibility, DriveHttpOperation};
mod notification;
mod plugin;
pub mod plugin_data;
pub mod plugin_host;
pub mod plugin_service;
pub use plugin_data::*;
pub use plugin_service::*;
mod plugin_types;
pub use notification::*;
pub use plugin::*;
pub use plugin_host::*;
#[cfg(feature = "typescript")]
pub use plugin_types::{plugin_api_typescript, plugin_host_typescript};
mod ticket_browse;
pub use ticket_browse::*;
pub mod repository_openapi_typescript;
pub use drive::*;
mod workspace_members;
pub use workspace_members::*;
mod workspace_config;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use webauthn_rs_proto::{
    CreationChallengeResponse, PublicKeyCredential, RegisterPublicKeyCredential,
    RequestChallengeResponse,
};
pub use workspace_config::*;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct SubjectPermissionsResponse {
    pub permissions: Option<authorization::SubjectPermissions>,
    pub can_manage: bool,
    pub operations: Vec<authorization::PermissionOperationDescriptor>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct SubjectPermissionsMutationResponse {
    pub permissions: authorization::SubjectPermissions,
    /// New operations are already fenced. These are cancellation requests and
    /// Backend command cleanup evidence, not proof that a Runtime turn stopped.
    pub interruptions: Vec<SubjectPermissionInterruption>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct SubjectPermissionInterruption {
    pub runtime_id: String,
    pub worker_id: String,
    pub cancellation_accepted: bool,
    pub backend_command_sessions_closed: bool,
    pub diagnostics: Vec<String>,
}

pub use runtime_api::control_failure;

pub type ServerApiError = runtime_api::RuntimeApiError;
pub type ServerApiClientError = client_support::ClientError<ServerApiError>;

/// Error body shared by the existing repository routes and their generated adapters.
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RepositoryApiError {
    /// Closed Host proof diagnostics; no proof, raw claims or store causes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authorization: Option<workdir::authorization::HostAuthorizationFailure>,
    /// Non-secret status only for a verified bound review attempt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_attempt: Option<ReviewAttemptStatus>,
    #[serde(skip)]
    repository: Option<repository_failure::RepositoryFailureDetails>,
    #[serde(skip)]
    repository_problem: Option<Vec<u8>>,
    #[serde(skip)]
    control: Option<protocol::control_failure::RuntimeControlCause>,
    #[serde(skip)]
    command: Option<protocol::WorkerCommandResult>,
    pub error: String,
    pub message: String,
    #[serde(default)]
    pub diagnostics: Vec<Diagnostic>,
    /// An origin-projected error-contract attachment, not raw HTTP error text.
    /// Receiving it does not authorize redisclosure to a different audience.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<protocol::startup_failure::StartupFailureAttachment>,
    #[serde(skip, default = "default_repository_error_status")]
    status: u16,
}

#[allow(dead_code)]
#[derive(JsonSchema)]
#[schemars(deny_unknown_fields)]
struct RepositoryProblemPublicationSchema {
    #[schemars(rename = "type", length(max = 2048))]
    type_uri: String,
    #[schemars(length(min = 1, max = 2048))]
    title: String,
    #[schemars(range(min = 400, max = 599))]
    status: u16,
    #[schemars(length(min = 1, max = 2048))]
    detail: String,
    #[schemars(length(max = 2048))]
    instance: String,
    yoi_failure: error_contract::codec::FailureEnvelope<RepositoryProblemCauseSchema>,
}

// Each domain retains its exclusive details shape within the common envelope.
struct RepositoryProblemCauseSchema;
impl JsonSchema for RepositoryProblemCauseSchema {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "RepositoryProblemCauseSchema".into()
    }
    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({"oneOf": [
            repository_failure::RepositoryFailureDetails::json_schema(generator),
            protocol::control_failure::RuntimeControlCause::json_schema(generator),
            protocol::control_failure::RuntimeControlFailure::json_schema(generator)
        ]})
    }
}
impl api_macros::openapi::OpenApiSchema for RepositoryProblemPublicationSchema {}

impl api_macros::openapi::OpenApiSchema for RepositoryApiError {
    fn response_schema(
        builder: &mut api_macros::openapi::OpenApiBuilder,
        content_type: &str,
    ) -> Result<serde_json::Value, api_macros::openapi::OpenApiError> {
        match content_type {
            "application/json" => builder.schema_ref::<Self>(),
            "application/problem+json" => {
                builder.schema_ref::<RepositoryProblemPublicationSchema>()
            }
            _ => Err(api_macros::openapi::OpenApiError::InvalidContract(
                "unsupported control error representation".into(),
            )),
        }
    }
}

const fn default_repository_error_status() -> u16 {
    400
}

impl RepositoryApiError {
    pub fn command_result(&self) -> Option<&protocol::WorkerCommandResult> {
        self.command.as_ref()
    }
    pub fn with_command(mut self, command: Option<protocol::WorkerCommandResult>) -> Self {
        self.command = command;
        self
    }

    pub fn control_cause(&self) -> Option<protocol::control_failure::RuntimeControlCause> {
        self.control
    }

    pub fn with_control(mut self, cause: protocol::control_failure::RuntimeControlCause) -> Self {
        self.control = Some(cause);
        self
    }
    pub fn new(
        status: u16,
        error: impl Into<String>,
        message: impl Into<String>,
        diagnostics: Vec<Diagnostic>,
    ) -> Self {
        Self {
            error: error.into(),
            message: message.into(),
            diagnostics,
            authorization: None,
            review_attempt: None,
            repository: None,
            repository_problem: None,
            failure: None,
            control: None,
            command: None,
            status,
        }
    }

    pub fn with_failure(
        mut self,
        failure: protocol::startup_failure::StartupFailureAttachment,
    ) -> Self {
        self.failure = Some(failure);
        self
    }
}

impl api_macros::HttpError for RepositoryApiError {
    fn custom_response(&self) -> Option<api_macros::HttpErrorResponse> {
        if let Some(body) = &self.repository_problem {
            return Some(api_macros::HttpErrorResponse {
                status: self.status,
                content_type: error_contract::problem::PROBLEM_CONTENT_TYPE,
                body: body.clone().into(),
            });
        }
        self.control.and_then(|cause| {
            runtime_api::RuntimeApiError::new(500, cause.reason(), cause.explanation())
                .with_control(cause)
                .with_command(self.command.clone())
                .custom_response()
        })
    }
    fn status_code(&self) -> u16 {
        self.status
    }
}

impl api_macros::reqwest::HttpClientError for RepositoryApiError {
    fn decode_error(
        response: &api_macros::reqwest::ReceivedResponse,
    ) -> Result<Self, api_macros::reqwest::ClientFailure> {
        use api_macros::reqwest::ClientFailure;
        let media = response
            .content_type()?
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        if media.eq_ignore_ascii_case("application/problem+json") {
            match response.decode_problem::<repository_failure::RepositoryFailureDetails>(
                &RepositoryBoundary,
                repository_error::budget(),
            ) {
                error_contract::DecodeFailure::Known(received) => {
                    let details = *received.facts().cause();
                    let mut error = Self::new(
                        response.status().as_u16(),
                        details.reason.as_str(),
                        "Repository returned a typed failure.",
                        Vec::new(),
                    );
                    error.repository = Some(details);
                    return Ok(error);
                }
                error_contract::DecodeFailure::Corrupt(_) => {
                    return Err(ClientFailure::ErrorResponseDecode {
                        status: response.status().as_u16(),
                    });
                }
                error_contract::DecodeFailure::Unsupported(_) => {}
            }
            let source = runtime_api::RuntimeApiError::decode_error(response)?;
            let cause = source
                .control_cause()
                .ok_or(ClientFailure::UnsupportedErrorResponse {
                    status: response.status().as_u16(),
                })?;
            return Ok(Self::new(
                response.status().as_u16(),
                cause.reason(),
                cause.explanation(),
                Vec::new(),
            )
            .with_control(cause)
            .with_command(source.command_result().cloned()));
        }
        let mut error: Self = serde_json::from_slice(response.body()).map_err(|_| {
            ClientFailure::ErrorResponseDecode {
                status: response.status().as_u16(),
            }
        })?;
        error.status = response.status().as_u16();
        Ok(error)
    }
}

impl api_macros::HttpRequestError for RepositoryApiError {
    fn from_request_rejection(status: u16, message: String) -> Self {
        let reason = match status {
            413 => "Payload Too Large",
            415 => "Unsupported Media Type",
            422 => "Unprocessable Entity",
            _ => "Bad Request",
        };
        Self::new(status, reason, message, Vec::new())
    }
}

/// Error body for current-Worker Workdir operations.
///
/// Domain/service failures preserve the existing Repository-style API envelope,
/// while provider failures preserve the established typed Workdir transport
/// envelope and HTTP status classification.
#[derive(Clone, Debug, Deserialize, JsonSchema, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkdirOperationApiError {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_authorization: Option<workdir::authorization::HostAuthorizationFailure>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<workdir::http::WorkdirTransportErrorCode>,
    pub message: String,
    /// Safe diagnostic correlation only; never an authority or retry key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_ref: Option<workdir::diagnostic::OperationRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostics: Option<Vec<Diagnostic>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub audit_failures: Vec<workdir::http::WorkdirAuditFailure>,
    #[serde(skip, default = "default_repository_error_status")]
    status: u16,
    /// Server-local metadata retained by generated error response extensions, never the wire body.
    #[serde(skip)]
    pub workdir_log: Option<WorkdirOperationLogContext>,
    #[serde(skip)]
    pub denial_reason: Option<workdir::WorkdirDenialReason>,
    #[serde(skip)]
    pub failure_reason: Option<workdir::WorkdirFailureReason>,
    #[serde(skip)]
    pub failure_details: Option<workdir::failure::WorkdirFailureDetails>,
}

/// Internal operational correlation. Producers supply fixed-length ID fingerprints and
/// an allowlisted operation label, not request text, paths, commands or credentials.
#[derive(Clone, Debug, Default)]
pub struct WorkdirOperationLogContext {
    pub operation: &'static str,
    pub stage: &'static str,
    pub workspace_id_hash: String,
    pub runtime_id_hash: Option<String>,
    pub worker_id_hash: Option<String>,
    pub workdir_id_hash: Option<String>,
    pub attachment_alias_hash: String,
    pub connection_id_hash: Option<String>,
    pub operation_ref: Option<workdir::diagnostic::OperationRef>,
}

impl WorkdirOperationApiError {
    pub fn api(error: RepositoryApiError) -> Self {
        Self {
            host_authorization: error.authorization,
            error: Some(error.error),
            code: None,
            message: error.message,
            operation_ref: None,
            diagnostics: Some(error.diagnostics),
            audit_failures: Vec::new(),
            status: error.status,
            workdir_log: None,
            denial_reason: None,
            failure_reason: None,
            failure_details: None,
        }
    }

    pub fn provider(error: workdir::http::WorkdirTransportError) -> Self {
        let status = error.code.http_status();
        Self {
            host_authorization: error.host_authorization,
            error: None,
            code: Some(error.code),
            message: error.message,
            operation_ref: error.operation_ref,
            diagnostics: None,
            audit_failures: Vec::new(),
            status,
            workdir_log: None,
            denial_reason: error.denial_reason,
            failure_reason: error.failure_reason,
            failure_details: None,
        }
    }
}

impl api_macros::HttpError for WorkdirOperationApiError {
    fn status_code(&self) -> u16 {
        self.code.map_or(self.status, |code| code.http_status())
    }
}

impl api_macros::HttpRequestError for WorkdirOperationApiError {
    fn from_request_rejection(status: u16, message: String) -> Self {
        Self::api(
            <RepositoryApiError as api_macros::HttpRequestError>::from_request_rejection(
                status, message,
            ),
        )
    }
}

macro_rules! impl_openapi_schema {
    ($($ty:ty),+ $(,)?) => {
        $(impl api_macros::openapi::OpenApiSchema for $ty {})+
    };
}

impl_openapi_schema!(
    PluginHostRequest,
    PluginHostResponse,
    PluginHostError,
    PluginInstallRequest,
    PluginAddArtifactRequest,
    PluginRevokeRequest,
    PluginUninstallRequest,
    PluginDataPurgeState,
    PluginDataPurgeRequest,
    PluginDataPurgeResponse,
    PluginListRequest,
    PluginUploadResponse,
    PluginInstallation,
    PluginListResponse,
    PluginOperationResponse,
    PluginArtifactDeliveryRequest,
    PluginArtifactDeliveryMetadata,
    PluginWorkerDiagnostics,
    SubjectBodyApiError,
    SubjectBodyFailedRequest,
    SubjectBodyRequestResolution,
    SubjectBodyResponse,
    SubjectBodyStartRequest,
    SubjectBodyRecoverRequest,
    SubjectBodyStopRequest,
    SubjectBodyMutationResponse,
    SubjectBodyStopOutcomeResponse,
    SubjectPermissionsResponse,
    SubjectPermissionsMutationResponse,
    SubjectPermissionInterruption,
    SubjectPermissionPolicyMutation,
    SubjectPermissionPolicyResponse,
    SubjectPermissionPolicyMutationResponse,
    authorization::SubjectPermissions,
    authorization::SubjectPermissionsUpdate,
    AuthBootstrapUserRequest,
    AuthPublicConfig,
    HostingSettings,
    HostingAccess,
    ProvisionalAccountRequest,
    ActivationCodeResponse,
    ActivationOptionsRequest,
    AuthUserResponse,
    DeviceLoginApproveRequest,
    DeviceLoginApproveResponse,
    DeviceLoginPollRequest,
    DeviceLoginPollResponse,
    DeviceLoginStartRequest,
    DeviceLoginStartResponse,
    HealthResponse,
    PasskeyLoginOptionsRequest,
    PasskeyLoginOptionsResponse,
    PasskeyLoginCompleteRequest,
    PasskeyAdditionCodeStatusResponse,
    PasskeyAdditionCodeStatus,
    PasskeyAdditionCodeRequest,
    PasskeyAdditionCodeResponse,
    PasskeyAdditionCodeRevokeRequest,
    PasskeyAdditionCodeRevokeResponse,
    PasskeyAdditionCodeOptionsRequest,
    PasskeyAdditionOptionsRequest,
    PasskeySummary,
    PasskeyListResponse,
    PasskeyAdditionResultRequest,
    PasskeyAdditionResultResponse,
    PasskeyRegistrationOptionsRequest,
    PasskeyRegistrationOptionsResponse,
    PasskeyRegistrationCompleteRequest,
    LogoutResponse,
    SetCookieHeader,
    WorkspaceRuntimeConfigQuery,
    WorkspaceRuntimeConfigResponse,
    WhoamiResponse,
    WorkspaceCreateRequest,
    WorkspaceCreateResponse,
    WorkspaceDeletionOperationResponse,
    WorkspaceDeletionPreflightResponse,
    WorkspaceDeletionRequest,
    WorkspaceListQuery,
    WorkspaceCatalogListResponse,
    WorkspaceMemberListQuery,
    WorkspaceMember,
    WorkspaceMemberListResponse,
    WorkspaceMemberAddRequest,
    WorkspaceMemberRemoveRequest,
    WorkspaceMemberMutationResponse,
    CreateWorkspaceRepositoryRequest,
    CreateWorkspaceRepositoryResponse,
    UnregisterWorkspaceRepositoryRequest,
    UnregisterWorkspaceRepositoryResponse,
    WorkdirOperationApiError,
    RepositoryListResponse,
    RepositoryDetailResponse,
    RepositorySshConnectionProbeRequest,
    RepositorySshConnectionProbeResponse,
    ConfirmRepositorySshHostTrustRequest,
    RepositoryLogQuery,
    RepositoryLogResponse,
    HostListResponse,
    HostWorkerListResponse,
    HostSummary,
    WorkingDirectoryRemovalRequest,
    WorkingDirectoryRemovalResponse,
    WorkingDirectoryCreateRequest,
    WorkingDirectoryListResponse,
    WorkingDirectoryDetailResponse,
    WorkingDirectoryFilesystemCapacityResponse,
    WorkingDirectoryCreateResponse,
    CurrentWorkerWorkdirCatalogQuery,
    CurrentWorkerWorkdirCatalogResponse,
    CurrentWorkerWorkdirAttachRequest,
    CurrentWorkerWorkdirAttachmentResponse,
    CurrentWorkerWorkdirAttachmentItem,
    CurrentWorkerWorkdirAttachmentListQuery,
    CurrentWorkerWorkdirAttachmentListResponse,
    CurrentWorkerWorkdirDetachQuery,
    CurrentWorkerWorkdirOperationRequest,
    CurrentWorkerWorkdirOperationResponse,
    WorkspaceConfigAccess,
    WorkspaceConfigNodeKind,
    WorkspaceConfigFailureClassification,
    WorkspaceConfigAttachRequest,
    WorkspaceConfigAttachment,
    WorkspaceConfigCurrentResponse,
    WorkspaceConfigObserveRequest,
    WorkspaceConfigNode,
    WorkspaceConfigObserveResponse,
    WorkspaceConfigReadRequest,
    WorkspaceConfigReadResponse,
    WorkspaceConfigCommitRequest,
    WorkspaceConfigCommitResponse,
    WorkspaceConfigApiError,
    WorkspaceConfigGrantCreateRequest,
    WorkspaceConfigGrantResponse,
    ExternalWorkdirGrantCreateRequest,
    ExternalWorkdirGrantResponse,
    ExternalWorkdirConnectionObservation,
    ExternalWorkdirConnectionClosedReason,
    WorkspaceResponse,
    WorkspaceMetadataSettingsResponse,
    UpdateWorkspaceMetadataRequest,
    WorkspaceMetadataMutationResponse,
    WorkspaceSigningIdentityResponse,
    RepositoryAccessProjection,
    RepositorySshCredentialListResponse,
    RepositorySshCredential,
    CreateRepositorySshCredentialRequest,
    GenerateRepositorySshCredentialRequest,
    RepositorySshPublicKey,
    RotateRepositorySshCredentialRequest,
    DeleteRepositorySshCredentialRequest,
    RepositorySshHostTrustListResponse,
    RepositorySshHostTrust,
    PutRepositorySshHostTrustRequest,
    RepositorySshHostTrustMutationResponse,
    DeleteRepositorySshHostTrustRequest,
    WorkspaceConfigTreeResponse,
    WorkspacePromptProjection,
    ConfigCommitRequest,
    ConfigTreeSnapshot,
    ConfigEntry,
    ProfileSettingsResponse,
    FlowSourceListResponse,
    FlowSourceRecord,
    PutFlowRequest,
    FlowSourceResolveRequest,
    ResolvedFlowSource,
    MemoryConsolidateStagingRequest,
    MemoryConsolidationResponse,
    SubjektivSubjectCreateRequest,
    SubjektivSubjectBehaviorUpdateRequest,
    SubjektivSubjectDeleteRequest,
    SubjektivSubjectDeleteResponse,
    SubjektivSubjectListQuery,
    SubjektivSubjectListResponse,
    SubjektivSubjectResponse,
    SubjektivResidentSurfaceResponse,
    SubjektivResidentSurfaceSnapshot,
    SubjektivMemoryDetailQuery,
    SubjektivMemoryChangesQuery,
    SubjektivMemoryListQuery,
    SubjektivMemoryQueryRequest,
    SubjektivMemoryQueryResponse,
    SubjektivMemoryReadResponse,
    SubjektivMemoryListChangesResponse,
    SubjektivStageCandidateRequest,
    SubjektivStageCandidateResponse,
    SubjektivRecordSessionRequest,
    SubjektivRecordSessionResponse,
    SkillCatalogResponse,
    SkillDetailResponse,
    SkillActivationResponse,
    BrowserAppendTicketEventRequest,
    BrowserEditTicketRequest,
    BrowserQueueTicketRequest,
    CancelTicketImplementationRequest,
    ClearTicketRoleAssignmentQuery,
    CreateTicketRecordRequest,
    CreateTicketRelationRequest,
    DefaultIntakeReadyBodyRequest,
    EditTicketRecordItemRequest,
    EditTicketPostRequest,
    TicketPostSnapshots,
    MergeEvent,
    MergeRequestDetailResponse,
    MergeRequestListQuery,
    MergeRequestListResponse,
    MergeRequestReadinessResponse,
    MergeRequestThreadQuery,
    MergeRequestThreadResponse,
    MergeRequestWorkerAssignedEvent,
    SetMergeRequestWorkerRequest,
    CommentMergeRequestRequest,
    CompleteMergeRequestRequest,
    OpenMergeRequestRequest,
    PublicMergeRequest,
    RegisterMergeRequestReviewCapabilityRequest,
    RegisterReviewerChildSessionRequest,
    RepairMergeRequestSelectorRequest,
    ReviewEvent,
    ReviewSubmissionResponse,
    ReviewRequestReceipt,
    ReviewRevokedEvent,
    RevokeMergeRequestReviewRequest,
    SetTicketRoleAssignmentRequest,
    SubmitMergeRequestReviewRequest,
    TextResponse,
    TicketDependencyCheckResponse,
    TicketDetail,
    TicketMigrationOrigin,
    TicketMigrationTarget,
    TicketEventDetail,
    TicketPostEditRequest,
    TicketCaseUpdateRequest,
    TicketAssignmentTrackingUpdateRequest,
    TicketAssignmentTrackingRecord,
    TicketAssignmentTrackingList,
    TicketAssignmentTrackingQuery,
    TicketAssignmentTrackingHistoryQuery,
    TicketAssignmentTrackingHistoryPage,
    TicketSummary,
    TicketDoctorResponse,
    TicketIntakeSummaryRequest,
    TicketListHttpQuery,
    TicketListResponse,
    UserNotificationsQuery,
    UserNotificationTarget,
    UserNotification,
    UserNotificationsResponse,
    TicketMentionsQuery,
    TicketMentionEntry,
    TicketMentionsResponse,
    TicketMarkReadyRequest,
    TicketAssignmentsQuery,
    TicketAssignmentsPage,
    TicketAssignmentAnswerRequest,
    TicketAssignmentAnswerResponse,
    NotificationDiagnosticsQuery,
    NotificationDiagnosticsPage,
    TicketImplementationResultRequest,
    TicketImplementationResultReceipt,
    TicketAssignmentDiagnosticsQuery,
    TicketAssignmentDiagnosticsPage,
    TicketQueryRequest,
    TicketQueryResponse,
    TicketBrowseQueryRequest,
    TicketBrowseQueryResponse,
    TicketQueueResponse,
    TicketRecord,
    TicketRecordRef,
    TicketRecordSummaryList,
    TicketRelationRecord,
    TicketRelationRecordList,
    TicketRelationRecordView,
    TicketRelationRemoveRequest,
    TicketRelationSearchRequest,
    TicketRoleAssignmentMutationResponse,
    TicketRoleAssignmentsResponse,
    TicketShowRequest,
    TicketSummarySearchQuery,
    TicketThreadEventRequest,
    TicketConversationCommentRequest,
    TicketConversationCommentResponse,
    WorkspaceIdentityQuery,
    WorkspaceIdentityPage,
    TicketConversationDirectoryQuery,
    TicketConversationDirectory,
    WorkspaceTicketTagListRequest,
    WorkspaceTicketTagMutationRequest,
    TicketTagsSetRequest,
    TicketLinkSummaryResponse,
    TicketParentRequest,
    TicketParentResponse,
    TicketChildrenQuery,
    TicketChildrenResponse,
    TicketRelatedWorkerAddRequest,
    TicketRelatedWorkerResponse,
    TicketRelatedWorkersQuery,
    TicketRelatedWorkersResponse,
    WorkspaceTicketTagList,
    WorkspaceTicketTag,
    RuntimeManagementApiError,
    RuntimeWorkersQuery,
    RuntimeWorkerSpawnRequest,
    RuntimeWorkerSpawnResponse,
    RuntimeConfigBundleSyncRequest,
    RuntimeConfigBundleAvailabilityQuery,
    RuntimeConfigBundleResult,
    RuntimeWorkerShowResponse,
    RuntimeWorkerInputRequest,
    RuntimeWorkerInputResult,
    RuntimeWorkerLifecycleRequest,
    RuntimeWorkerLifecycleResult,
    RuntimeWorkerCompletionsRequest,
    RuntimeWorkerCompletionsResult,
    RestoreTicketAssignmentQuery,
    RuntimeCleanupPlanResponse,
    ExecuteRuntimeCleanupRequest,
    RuntimeCleanupExecutionResponse,
    WorkerRetentionResponse,
    WorkerFileUploadQuery,
    WorkerFileUploadResponse,
    AttachmentUploadGrantResponse,
    AttachmentUploadCancelResponse,
    WorkerFileDeleteResponse,
    CreateRemoteRuntimeRequest,
    WorkspacePublicIdentityBundle,
    RuntimeEnrollmentIntent,
    SignedRuntimeEnrollmentRequest,
    RuntimeEnrollmentState,
    RuntimeEnrollment,
    RuntimeEnrollmentListResponse,
    RuntimeEnrollmentDecision,
    RuntimeEnrollmentDecisionRequest,
    WorkspaceRuntimeResource,
    WorkspaceRuntimeDetail,
    UpdateRemoteRuntimeRequest,
    RemoveRuntimeRequest,
    RuntimeRemovalOperationResponse,
    RuntimeTrustKeyRevealResponse,
    RevokeRuntimeTrustKeyRequest,
    RuntimeConnectionTestResponse,
    RuntimeListResponse,
    WorkspaceRuntimeListResponse,
    RuntimeWorkerListResponse,
    WorkerRestoreResponse,
    WorkerRestoreRequest,
    WorkerControlSubject,
    WorkerControlRecord,
    WorkerListState,
    WorkerControlDetails,
    WorkerControlListResponse,
    WorkspaceWorkerDiscoveryQuery,
    WorkspaceWorkerSubject,
    WorkspaceWorkerDiscoveryItem,
    WorkspaceWorkerDiscoveryPage,
    CompanionTranscriptQuery,
    CompanionLifecycleState,
    CompanionMessageDisposition,
    CompanionTransportSummary,
    CompanionStatusResponse,
    CompanionMessageRequest,
    CompanionCancelRequest,
    CompanionMessageResponse,
    CompanionTranscriptRole,
    CompanionTranscriptItem,
    CompanionTranscriptProjection,
    WorkerRemoveRequest,
    WorkerRemoveResponse,
    WorkerRemoveApiError,
    RuntimeResourceKind,
    RuntimeResourceOperation,
    RuntimeResourceRedactionPolicy,
    RuntimeProfileSourceGraphSummary,
    RuntimeResourceHandle,
    RuntimeResourceFetchRequest,
    RuntimeResourceFetchResponse,
    RuntimeResourceFetchApiError,
    WorkerListResponse,
    WorkerSummary,
    WorkerLaunchOptionsResponse,
    CreateWorkspaceWorkerRequest,
    BrowserCreateWorkerResponse,
    BrowserWorkspaceOrchestratorResponse,
);

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceWorkerSessionResponse {
    pub subject: WorkspaceWorkerSubject,
    #[serde(flatten)]
    pub observation: runtime_api::WorkerSessionAvailability,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceWorkerSessionHistoryQuery {
    pub cursor: Option<String>,
    pub limit: Option<usize>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceWorkerSessionHistoryResponse {
    pub subject: WorkspaceWorkerSubject,
    #[serde(flatten)]
    pub observation: runtime_api::WorkerSessionHistoryAvailability,
}

/// Shared Workspace HTTP contract. Server/Runtime determine resource authorization and settlement.
///
/// # Restore intent and results
///
/// Replay keeps the [`WorkerRestoreRequest`] observation token and request ID fixed. The token
/// identifies a Runtime observation, not a controller command ID or cleanup plan digest. GET
/// comparisons do not replace admission checks under the Runtime operation lock; conflicts do
/// not trigger automatic token replacement.
/// [`WorkerRestoreState`] Accepted means Restore committed, not that the subsequent run succeeded.
/// Distinguish read-only preflight Rejected, confirmed RolledBack after side effects,
/// Superseded by a later Stop, and ReconciliationRequired needing settled-state checks.
/// Response loss does not imply rollback.
#[api(reqwest, axum, openapi)]
pub trait ServerApi {
    /// Runtime Host owner boundary; human plugin-management authority is not accepted here.
    #[post("/api/w/{workspace_id}/plugin-host", status = 200, error_status = 400, additional_error_statuses = [401,403,404,409,413,429,503], normalize_body_errors = true)]
    async fn plugin_host(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[body] request: PluginHostRequest,
    ) -> Result<PluginHostResponse, PluginHostError>;

    #[get("/health", status = 200, error_status = 400)]
    async fn health(&self) -> Result<HealthResponse, RepositoryApiError>;

    #[get("/api/auth/config", status = 200, error_status = 400)]
    async fn auth_config(
        &self,
        #[extension] context: ServerRequestContext,
    ) -> Result<AuthPublicConfig, RepositoryApiError>;

    #[get("/api/auth/registration-policy", status = 200, error_status = 400)]
    async fn auth_registration_policy(&self) -> Result<HostingSettings, RepositoryApiError>;

    #[get("/api/hosting/access", status = 200, error_status = 403, additional_error_statuses = [400, 500], bearer_auth = true, browser_auth = true)]
    async fn hosting_access(
        &self,
        #[extension] context: ServerRequestContext,
    ) -> Result<HostingAccess, RepositoryApiError>;

    #[get("/api/hosting/settings", status = 200, error_status = 403, additional_error_statuses = [400, 500], bearer_auth = true, browser_auth = true)]
    async fn hosting_settings(
        &self,
        #[extension] context: ServerRequestContext,
    ) -> Result<HostingSettings, RepositoryApiError>;

    #[put("/api/hosting/settings", status = 200, error_status = 403, additional_error_statuses = [400, 500], bearer_auth = true, browser_auth = true)]
    async fn hosting_settings_update(
        &self,
        #[extension] context: ServerRequestContext,
        #[body] request: HostingSettings,
    ) -> Result<HostingSettings, RepositoryApiError>;

    #[post("/api/hosting/accounts", status = 200, error_status = 400, additional_error_statuses = [403, 500], bearer_auth = true, browser_auth = true)]
    async fn hosting_account_create(
        &self,
        #[extension] context: ServerRequestContext,
        #[body] request: ProvisionalAccountRequest,
    ) -> Result<ActivationCodeResponse, RepositoryApiError>;

    #[post("/api/hosting/accounts/activation-code", status = 200, error_status = 400, additional_error_statuses = [403, 500], bearer_auth = true, browser_auth = true)]
    async fn hosting_activation_code_reissue(
        &self,
        #[extension] context: ServerRequestContext,
        #[body] request: ProvisionalAccountRequest,
    ) -> Result<ActivationCodeResponse, RepositoryApiError>;

    #[post("/api/auth/activation/options", status = 200, error_status = 400, additional_error_statuses = [500])]
    async fn auth_activation_options(
        &self,
        #[extension] context: ServerRequestContext,
        #[body] request: ActivationOptionsRequest,
    ) -> Result<PasskeyRegistrationOptionsResponse, RepositoryApiError>;

    #[post(
        "/api/auth/activation/complete",
        responses = [(status = 200, body = AuthUserResponse, headers = [("set-cookie", SetCookieHeader)])],
        error_status = 400,
        additional_error_statuses = [500]
    )]
    async fn auth_activation_complete(
        &self,
        #[extension] context: ServerRequestContext,
        #[body] request: PasskeyRegistrationCompleteRequest,
    ) -> Result<server_api_responses::AuthActivationComplete, RepositoryApiError>;

    #[post(
        "/api/auth/bootstrap-user",
        status = 200,
        error_status = 400,
        additional_error_statuses = [500]
    )]
    async fn auth_bootstrap_user(
        &self,
        #[body] request: AuthBootstrapUserRequest,
    ) -> Result<AuthUserResponse, RepositoryApiError>;

    #[post(
        "/api/auth/passkeys/registration/options",
        status = 200,
        error_status = 400,
        additional_error_statuses = [500, 502]
    )]
    async fn auth_passkey_registration_options(
        &self,
        #[extension] context: ServerRequestContext,
        #[body] request: PasskeyRegistrationOptionsRequest,
    ) -> Result<PasskeyRegistrationOptionsResponse, RepositoryApiError>;

    #[post(
        "/api/auth/passkeys/registration/complete",
        responses = [
            (status = 200, body = AuthUserResponse, headers = [("set-cookie", SetCookieHeader)])
        ],
        error_status = 400,
        additional_error_statuses = [500]
    )]
    async fn auth_passkey_registration_complete(
        &self,
        #[extension] context: ServerRequestContext,
        #[body] request: PasskeyRegistrationCompleteRequest,
    ) -> Result<server_api_responses::AuthPasskeyRegistrationComplete, RepositoryApiError>;

    #[get("/api/auth/passkeys/addition-code", status = 200, error_status = 400, additional_error_statuses = [403, 500], browser_auth = true)]
    async fn auth_passkey_addition_code_status(
        &self,
        #[extension] context: ServerRequestContext,
    ) -> Result<PasskeyAdditionCodeStatusResponse, RepositoryApiError>;

    #[post("/api/auth/passkeys/addition-code", status = 200, error_status = 400, additional_error_statuses = [403, 500], browser_auth = true)]
    async fn auth_passkey_addition_code_issue(
        &self,
        #[extension] context: ServerRequestContext,
        #[body] request: PasskeyAdditionCodeRequest,
    ) -> Result<PasskeyAdditionCodeResponse, RepositoryApiError>;

    #[post("/api/auth/passkeys/addition-code/revoke", status = 200, error_status = 400, additional_error_statuses = [403, 500], browser_auth = true)]
    async fn auth_passkey_addition_code_revoke(
        &self,
        #[extension] context: ServerRequestContext,
        #[body] request: PasskeyAdditionCodeRevokeRequest,
    ) -> Result<PasskeyAdditionCodeRevokeResponse, RepositoryApiError>;

    #[post("/api/auth/passkeys/addition-code/options", status = 200, error_status = 400, additional_error_statuses = [403, 500])]
    async fn auth_passkey_addition_code_options(
        &self,
        #[extension] context: ServerRequestContext,
        #[body] request: PasskeyAdditionCodeOptionsRequest,
    ) -> Result<PasskeyRegistrationOptionsResponse, RepositoryApiError>;

    #[post("/api/auth/passkeys/addition-code/complete",
        responses = [(status = 200, body = AuthUserResponse, headers = [("set-cookie", SetCookieHeader)])],
        error_status = 400, additional_error_statuses = [403, 500])]
    async fn auth_passkey_addition_code_complete(
        &self,
        #[extension] context: ServerRequestContext,
        #[body] request: PasskeyRegistrationCompleteRequest,
    ) -> Result<server_api_responses::AuthPasskeyAdditionCodeComplete, RepositoryApiError>;

    #[get(
        "/api/auth/passkeys",
        status = 200,
        error_status = 400,
        additional_error_statuses = [403, 500],
        bearer_auth = true,
        browser_auth = true
    )]
    async fn auth_passkey_list(
        &self,
        #[extension] context: ServerRequestContext,
    ) -> Result<PasskeyListResponse, RepositoryApiError>;

    #[post(
        "/api/auth/passkeys/addition/result",
        status = 200,
        error_status = 400,
        additional_error_statuses = [403, 500],
        bearer_auth = true,
        browser_auth = true
    )]
    async fn auth_passkey_addition_result(
        &self,
        #[extension] context: ServerRequestContext,
        #[body] request: PasskeyAdditionResultRequest,
    ) -> Result<PasskeyAdditionResultResponse, RepositoryApiError>;

    #[post(
        "/api/auth/passkeys/addition/options",
        status = 200,
        error_status = 400,
        additional_error_statuses = [403, 500, 502],
        bearer_auth = true,
        browser_auth = true
    )]
    async fn auth_passkey_addition_options(
        &self,
        #[extension] context: ServerRequestContext,
        #[body] request: PasskeyAdditionOptionsRequest,
    ) -> Result<PasskeyRegistrationOptionsResponse, RepositoryApiError>;

    #[post(
        "/api/auth/passkeys/addition/complete",
        responses = [
            (status = 200, body = AuthUserResponse, headers = [("set-cookie", SetCookieHeader)])
        ],
        error_status = 400,
        additional_error_statuses = [403, 500],
        bearer_auth = true,
        browser_auth = true
    )]
    async fn auth_passkey_addition_complete(
        &self,
        #[extension] context: ServerRequestContext,
        #[body] request: PasskeyRegistrationCompleteRequest,
    ) -> Result<server_api_responses::AuthPasskeyAdditionComplete, RepositoryApiError>;

    #[post(
        "/api/auth/passkeys/login/options",
        status = 200,
        error_status = 400,
        additional_error_statuses = [500, 502]
    )]
    async fn auth_passkey_login_options(
        &self,
        #[extension] context: ServerRequestContext,
        #[body] request: PasskeyLoginOptionsRequest,
    ) -> Result<PasskeyLoginOptionsResponse, RepositoryApiError>;

    #[post(
        "/api/auth/passkeys/login/complete",
        responses = [
            (status = 200, body = AuthUserResponse, headers = [("set-cookie", SetCookieHeader)])
        ],
        error_status = 400,
        additional_error_statuses = [500]
    )]
    async fn auth_passkey_login_complete(
        &self,
        #[extension] context: ServerRequestContext,
        #[body] request: PasskeyLoginCompleteRequest,
    ) -> Result<server_api_responses::AuthPasskeyLoginComplete, RepositoryApiError>;

    #[post(
        "/api/auth/device-login/start",
        status = 200,
        error_status = 400,
        additional_error_statuses = [500, 502]
    )]
    async fn auth_device_login_start(
        &self,
        #[body] request: DeviceLoginStartRequest,
    ) -> Result<DeviceLoginStartResponse, RepositoryApiError>;

    #[post(
        "/api/auth/device-login/approve",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 500, 502],
        bearer_auth = true,
        browser_auth = true
    )]
    async fn auth_device_login_approve(
        &self,
        #[extension] context: ServerRequestContext,
        #[body] request: DeviceLoginApproveRequest,
    ) -> Result<DeviceLoginApproveResponse, RepositoryApiError>;

    #[post(
        "/api/auth/device-login/poll",
        status = 200,
        error_status = 400,
        additional_error_statuses = [500, 502]
    )]
    async fn auth_device_login_poll(
        &self,
        #[body] request: DeviceLoginPollRequest,
    ) -> Result<DeviceLoginPollResponse, RepositoryApiError>;

    #[get("/api/auth/whoami", status = 200, error_status = 400)]
    async fn auth_whoami(
        &self,
        #[extension] context: ServerRequestContext,
    ) -> Result<WhoamiResponse, RepositoryApiError>;

    #[post(
        "/api/auth/logout",
        responses = [
            (status = 200, body = LogoutResponse, headers = [("set-cookie", SetCookieHeader)])
        ],
        error_status = 400,
        additional_error_statuses = [500]
    )]
    async fn auth_logout(
        &self,
        #[extension] context: ServerRequestContext,
        #[header("cookie")] cookie: Option<String>,
    ) -> Result<server_api_responses::AuthLogout, RepositoryApiError>;

    #[get(
        "/api/workspaces",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 500],
        bearer_auth = true,
        browser_auth = true
    )]
    async fn workspace_catalog_list(
        &self,
        #[extension] context: ServerRequestContext,
        #[query] query: WorkspaceListQuery,
    ) -> Result<WorkspaceCatalogListResponse, RepositoryApiError>;

    #[post(
        "/api/workspaces",
        status = 201,
        alternate_status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 409, 500],
        bearer_auth = true,
        browser_auth = true
    )]
    async fn workspace_catalog_create(
        &self,
        #[extension] context: ServerRequestContext,
        #[body] request: WorkspaceCreateRequest,
    ) -> Result<WorkspaceCreateResponse, RepositoryApiError>;

    #[get("/api/w/{workspace_id}/members", status = 200, error_status = 400, additional_error_statuses = [401,403,404,500], bearer_auth = true, browser_auth = true)]
    async fn workspace_members_list(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[query] query: WorkspaceMemberListQuery,
    ) -> Result<WorkspaceMemberListResponse, RepositoryApiError>;
    #[post("/api/w/{workspace_id}/members", status = 200, error_status = 400, additional_error_statuses = [401,403,404,409,500], bearer_auth = true, browser_auth = true)]
    async fn workspace_members_add(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[body] request: WorkspaceMemberAddRequest,
    ) -> Result<WorkspaceMemberMutationResponse, RepositoryApiError>;
    #[delete("/api/w/{workspace_id}/members/{account_id}", status = 200, error_status = 400, additional_error_statuses = [401,403,404,409,500], bearer_auth = true, browser_auth = true)]
    async fn workspace_members_remove(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] account_id: String,
        #[body] request: WorkspaceMemberRemoveRequest,
    ) -> Result<WorkspaceMemberMutationResponse, RepositoryApiError>;

    #[get(
        "/api/workspaces/{workspace_id}/deletion",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 500],
        bearer_auth = true,
        browser_auth = true
    )]
    async fn workspace_deletion_preflight(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
    ) -> Result<WorkspaceDeletionPreflightResponse, RepositoryApiError>;

    #[post(
        "/api/workspaces/{workspace_id}/deletion",
        status = 202,
        alternate_status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500],
        bearer_auth = true,
        browser_auth = true
    )]
    async fn workspace_deletion_start(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[body] request: WorkspaceDeletionRequest,
    ) -> Result<WorkspaceDeletionOperationResponse, RepositoryApiError>;

    #[get(
        "/api/workspace-deletions/{operation_id}",
        status = 200,
        error_status = 404,
        additional_error_statuses = [400, 401, 403, 500],
        bearer_auth = true,
        browser_auth = true
    )]
    async fn workspace_deletion_get(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] operation_id: String,
    ) -> Result<WorkspaceDeletionOperationResponse, RepositoryApiError>;
    #[get(
        "/api/workspace",
        status = 200,
        error_status = 400,
        bearer_auth = true,
        browser_auth = true
    )]
    async fn workspace_current(
        &self,
        #[extension] context: ServerRequestContext,
    ) -> Result<WorkspaceResponse, RepositoryApiError>;

    #[get(
        "/api/w/{workspace_id}/workspace",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 500],
        bearer_auth = true,
        browser_auth = true
    )]
    async fn workspace_scoped(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
    ) -> Result<WorkspaceResponse, RepositoryApiError>;

    #[get(
        "/api/w/{workspace_id}/runtime-config",
        responses = [
            (status = 200, body = WorkspaceRuntimeConfigResponse, headers = [("etag", String), ("cache-control", String)]),
            (status = 304, headers = [("etag", String), ("cache-control", String)])
        ],
        error_status = 400,
        additional_error_statuses = [403, 404, 500]
    )]
    async fn workspace_runtime_config(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[query] query: WorkspaceRuntimeConfigQuery,
        #[header("if-none-match")] if_none_match: Option<String>,
    ) -> Result<server_api_responses::WorkspaceRuntimeConfig, RepositoryApiError>;

    #[get(
        "/api/w/{workspace_id}/settings",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 500],
        bearer_auth = true,
        browser_auth = true
    )]
    async fn workspace_metadata_settings(
        &self,
        #[path] workspace_id: String,
    ) -> Result<WorkspaceMetadataSettingsResponse, RepositoryApiError>;

    #[put(
        "/api/w/{workspace_id}/settings",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500],
        bearer_auth = true,
        browser_auth = true
    )]
    async fn workspace_metadata_settings_update(
        &self,
        #[path] workspace_id: String,
        #[body] request: UpdateWorkspaceMetadataRequest,
    ) -> Result<WorkspaceMetadataMutationResponse, RepositoryApiError>;

    #[get(
        "/api/w/{workspace_id}/settings/signing-identity",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 500],
        bearer_auth = true,
        browser_auth = true
    )]
    async fn workspace_signing_identity(
        &self,
        #[extension] actor: RequestActor,
        #[path] workspace_id: String,
    ) -> Result<WorkspaceSigningIdentityResponse, RepositoryApiError>;

    #[post(
        "/api/w/{workspace_id}/settings/signing-identity/provision",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500],
        bearer_auth = true,
        browser_auth = true
    )]
    async fn workspace_signing_identity_provision(
        &self,
        #[extension] actor: RequestActor,
        #[path] workspace_id: String,
    ) -> Result<WorkspaceSigningIdentityResponse, RepositoryApiError>;

    #[get(
        "/api/w/{workspace_id}/settings/repository-access",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 500],
        additional_error_content_types = ["application/problem+json"],
        client_error_hook = true,
        bearer_auth = true,
        browser_auth = true
    )]
    async fn repository_access_projection(
        &self,
        #[extension] actor: RequestActor,
        #[path] workspace_id: String,
    ) -> Result<RepositoryAccessProjection, RepositoryAccessApiError>;

    #[get(
        "/api/w/{workspace_id}/settings/repository-access/credentials",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 500],
        additional_error_content_types = ["application/problem+json"],
        client_error_hook = true,
        bearer_auth = true,
        browser_auth = true
    )]
    async fn repository_ssh_credential_list(
        &self,
        #[extension] actor: RequestActor,
        #[path] workspace_id: String,
    ) -> Result<RepositorySshCredentialListResponse, RepositoryAccessApiError>;

    #[post(
        "/api/w/{workspace_id}/settings/repository-access/credentials",
        status = 201,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500],
        additional_error_content_types = ["application/problem+json"],
        client_error_hook = true,
        bearer_auth = true,
        browser_auth = true
    )]
    async fn repository_ssh_credential_create(
        &self,
        #[extension] actor: RequestActor,
        #[path] workspace_id: String,
        #[body] request: CreateRepositorySshCredentialRequest,
    ) -> Result<RepositorySshCredential, RepositoryAccessApiError>;

    #[post(
        "/api/w/{workspace_id}/settings/repository-access/credentials/generate",
        status = 201,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500],
        additional_error_content_types = ["application/problem+json"],
        client_error_hook = true,
        bearer_auth = true,
        browser_auth = true
    )]
    async fn repository_ssh_credential_generate(
        &self,
        #[extension] actor: RequestActor,
        #[path] workspace_id: String,
        #[body] request: GenerateRepositorySshCredentialRequest,
    ) -> Result<RepositorySshCredential, RepositoryAccessApiError>;

    #[get(
        "/api/w/{workspace_id}/settings/repository-access/credentials/{credential_id}",
        status = 200,
        error_status = 404,
        additional_error_statuses = [400, 401, 403, 500],
        additional_error_content_types = ["application/problem+json"],
        client_error_hook = true,
        bearer_auth = true,
        browser_auth = true
    )]
    async fn repository_ssh_credential_get(
        &self,
        #[extension] actor: RequestActor,
        #[path] workspace_id: String,
        #[path] credential_id: String,
    ) -> Result<RepositorySshCredential, RepositoryAccessApiError>;

    #[delete(
        "/api/w/{workspace_id}/settings/repository-access/credentials/{credential_id}",
        status = 204,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500],
        additional_error_content_types = ["application/problem+json"],
        client_error_hook = true,
        bearer_auth = true,
        browser_auth = true
    )]
    async fn repository_ssh_credential_delete(
        &self,
        #[extension] actor: RequestActor,
        #[path] workspace_id: String,
        #[path] credential_id: String,
        #[body] request: DeleteRepositorySshCredentialRequest,
    ) -> Result<(), RepositoryAccessApiError>;

    #[get(
        "/api/w/{workspace_id}/settings/repository-access/credentials/{credential_id}/public-key",
        status = 200,
        error_status = 404,
        additional_error_statuses = [400, 401, 403, 500],
        additional_error_content_types = ["application/problem+json"],
        client_error_hook = true,
        bearer_auth = true,
        browser_auth = true
    )]
    async fn repository_ssh_credential_public_key(
        &self,
        #[extension] actor: RequestActor,
        #[path] workspace_id: String,
        #[path] credential_id: String,
    ) -> Result<RepositorySshPublicKey, RepositoryAccessApiError>;

    #[post(
        "/api/w/{workspace_id}/settings/repository-access/credentials/{credential_id}/rotate",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500],
        additional_error_content_types = ["application/problem+json"],
        client_error_hook = true,
        bearer_auth = true,
        browser_auth = true
    )]
    async fn repository_ssh_credential_rotate(
        &self,
        #[extension] actor: RequestActor,
        #[path] workspace_id: String,
        #[path] credential_id: String,
        #[body] request: RotateRepositorySshCredentialRequest,
    ) -> Result<RepositorySshCredential, RepositoryAccessApiError>;

    #[get(
        "/api/w/{workspace_id}/settings/repository-access/host-trusts",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 500],
        additional_error_content_types = ["application/problem+json"],
        client_error_hook = true,
        bearer_auth = true,
        browser_auth = true
    )]
    async fn repository_ssh_host_trust_list(
        &self,
        #[extension] actor: RequestActor,
        #[path] workspace_id: String,
    ) -> Result<RepositorySshHostTrustListResponse, RepositoryAccessApiError>;

    #[post(
        "/api/w/{workspace_id}/settings/repository-access/host-trusts",
        status = 201,
        alternate_status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500],
        additional_error_content_types = ["application/problem+json"],
        client_error_hook = true,
        bearer_auth = true,
        browser_auth = true
    )]
    async fn repository_ssh_host_trust_put(
        &self,
        #[extension] actor: RequestActor,
        #[path] workspace_id: String,
        #[body] request: PutRepositorySshHostTrustRequest,
    ) -> Result<RepositorySshHostTrustMutationResponse, RepositoryAccessApiError>;

    #[get(
        "/api/w/{workspace_id}/settings/repository-access/host-trusts/{host_trust_id}",
        status = 200,
        error_status = 404,
        additional_error_statuses = [400, 401, 403, 500],
        additional_error_content_types = ["application/problem+json"],
        client_error_hook = true,
        bearer_auth = true,
        browser_auth = true
    )]
    async fn repository_ssh_host_trust_get(
        &self,
        #[extension] actor: RequestActor,
        #[path] workspace_id: String,
        #[path] host_trust_id: String,
    ) -> Result<RepositorySshHostTrust, RepositoryAccessApiError>;

    #[delete(
        "/api/w/{workspace_id}/settings/repository-access/host-trusts/{host_trust_id}",
        status = 204,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500],
        additional_error_content_types = ["application/problem+json"],
        client_error_hook = true,
        bearer_auth = true,
        browser_auth = true
    )]
    async fn repository_ssh_host_trust_delete(
        &self,
        #[extension] actor: RequestActor,
        #[path] workspace_id: String,
        #[path] host_trust_id: String,
        #[body] request: DeleteRepositorySshHostTrustRequest,
    ) -> Result<(), RepositoryAccessApiError>;

    #[get(
        "/api/w/{workspace_id}/config/source-tree",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 500],
        bearer_auth = true,
        browser_auth = true
    )]
    async fn workspace_config_tree(
        &self,
        #[path] workspace_id: String,
    ) -> Result<WorkspaceConfigTreeResponse, RepositoryApiError>;
    #[get(
        "/api/w/{workspace_id}/config/projections/prompts",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 500],
        bearer_auth = true,
        browser_auth = true,
    )]
    async fn workspace_prompt_projection(
        &self,
        #[path] workspace_id: String,
    ) -> Result<WorkspacePromptProjection, RepositoryApiError>;

    #[post(
        "/api/w/{workspace_id}/config/source-tree/preview",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500],
        bearer_auth = true,
        browser_auth = true
    )]
    async fn workspace_config_tree_preview(
        &self,
        #[path] workspace_id: String,
        #[body] request: ConfigCommitRequest,
    ) -> Result<WorkspaceConfigTreeResponse, RepositoryApiError>;

    #[post(
        "/api/w/{workspace_id}/config/source-tree/commit",
        status = 201,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500],
        bearer_auth = true,
        browser_auth = true
    )]
    async fn workspace_config_tree_commit(
        &self,
        #[path] workspace_id: String,
        #[body] request: ConfigCommitRequest,
    ) -> Result<WorkspaceConfigTreeResponse, RepositoryApiError>;

    #[get(
        "/api/w/{workspace_id}/config/source-tree/history/{content_digest}",
        status = 200,
        error_status = 404,
        additional_error_statuses = [400, 401, 403, 500],
        bearer_auth = true,
        browser_auth = true
    )]
    async fn workspace_config_history(
        &self,
        #[path] workspace_id: String,
        #[path] content_digest: String,
    ) -> Result<ConfigTreeSnapshot, RepositoryApiError>;

    #[get(
        "/api/w/{workspace_id}/config/source-tree/entries/{path}",
        status = 200,
        error_status = 404,
        additional_error_statuses = [400, 401, 403, 500],
        bearer_auth = true,
        browser_auth = true
    )]
    async fn workspace_config_entry(
        &self,
        #[path] workspace_id: String,
        #[path] path: String,
    ) -> Result<ConfigEntry, RepositoryApiError>;

    #[get(
        "/api/w/{workspace_id}/settings/profiles",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 500],
        bearer_auth = true,
        browser_auth = true
    )]
    async fn profile_settings(
        &self,
        #[path] workspace_id: String,
    ) -> Result<ProfileSettingsResponse, RepositoryApiError>;
    #[get(
        "/api/w/{workspace_id}/flows",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 500],
        bearer_auth = true,
        browser_auth = true,
    )]
    async fn flow_list(
        &self,
        #[path] workspace_id: String,
    ) -> Result<FlowSourceListResponse, RepositoryApiError>;
    #[put(
        "/api/w/{workspace_id}/flows",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500],
        bearer_auth = true,
        browser_auth = true,
    )]
    async fn flow_put(
        &self,
        #[path] workspace_id: String,
        #[body] request: PutFlowRequest,
    ) -> Result<FlowSourceRecord, RepositoryApiError>;
    #[post(
        "/api/w/{workspace_id}/flows/resolve",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 500],
        bearer_auth = true,
        browser_auth = true,
    )]
    async fn flow_resolve(
        &self,
        #[path] workspace_id: String,
        #[body] request: FlowSourceResolveRequest,
    ) -> Result<ResolvedFlowSource, RepositoryApiError>;
    #[get(
        "/api/w/{workspace_id}/flows/{flow_id}",
        status = 200,
        error_status = 404,
        additional_error_statuses = [400, 401, 403, 500],
        bearer_auth = true,
        browser_auth = true,
    )]
    async fn flow_get(
        &self,
        #[path] workspace_id: String,
        #[path] flow_id: String,
    ) -> Result<FlowSourceRecord, RepositoryApiError>;

    #[post(
        "/api/w/{workspace_id}/authorization/check",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500],
        openapi = false,
    )]
    async fn operation_authorize(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[body] request: authorization::OperationAuthorizationRequest,
    ) -> Result<authorization::OperationAuthorizationResponse, RepositoryApiError>;

    #[post(
        "/api/w/{workspace_id}/authorization/bound-check",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500],
        openapi = false,
    )]
    async fn bound_operation_authorize(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[body] request: authorization::BoundOperationAuthorizationRequest,
    ) -> Result<authorization::OperationAuthorizationResponse, RepositoryApiError>;

    #[get(
        "/api/w/{workspace_id}/subjektiv/subjects/{subject_id}/permissions",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 500],
        bearer_auth = true,
        browser_auth = true,
    )]
    async fn subjektiv_subject_permissions_get(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] subject_id: String,
    ) -> Result<SubjectPermissionsResponse, RepositoryApiError>;

    #[post(
        "/api/w/{workspace_id}/subjektiv/subjects/{subject_id}/permissions",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500],
        bearer_auth = true,
        browser_auth = true,
    )]
    async fn subjektiv_subject_permissions_set(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] subject_id: String,
        #[body] request: authorization::SubjectPermissionsUpdate,
    ) -> Result<SubjectPermissionsMutationResponse, RepositoryApiError>;

    #[get(
        "/api/w/{workspace_id}/subjektiv/subjects/{subject_id}/permission-policy",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 500],
        bearer_auth = true,
        browser_auth = true,
    )]
    async fn subjektiv_subject_policy_get(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] subject_id: String,
    ) -> Result<SubjectPermissionPolicyResponse, RepositoryApiError>;

    #[put(
        "/api/w/{workspace_id}/subjektiv/subjects/{subject_id}/permission-policy",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500],
        bearer_auth = true,
        browser_auth = true,
    )]
    async fn subjektiv_subject_policy_set(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] subject_id: String,
        #[body] request: SubjectPermissionPolicyMutation,
    ) -> Result<SubjectPermissionPolicyMutationResponse, RepositoryApiError>;

    #[post(
        "/api/w/{workspace_id}/subjektiv/subjects",
        status = 201,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500],
        bearer_auth = true,
        browser_auth = true,
    )]
    async fn subjektiv_subject_create(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[body] request: SubjektivSubjectCreateRequest,
    ) -> Result<SubjektivSubjectResponse, RepositoryApiError>;
    #[get(
        "/api/w/{workspace_id}/subjektiv/subjects",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 500],
        bearer_auth = true,
        browser_auth = true,
    )]
    async fn subjektiv_subject_list(
        &self,
        #[path] workspace_id: String,
        #[query] query: SubjektivSubjectListQuery,
    ) -> Result<SubjektivSubjectListResponse, RepositoryApiError>;
    #[get(
        "/api/w/{workspace_id}/subjektiv/subjects/{subject_id}",
        status = 200,
        error_status = 404,
        additional_error_statuses = [400, 401, 403, 500],
        bearer_auth = true,
        browser_auth = true,
    )]
    async fn subjektiv_subject_get(
        &self,
        #[path] workspace_id: String,
        #[path] subject_id: String,
    ) -> Result<SubjektivSubjectResponse, RepositoryApiError>;
    #[get("/api/w/{workspace_id}/subjektiv/subjects/{subject_id}/body", status = 200, error_status = 404,
        additional_error_statuses = [400, 401, 403, 409, 500], bearer_auth = true, browser_auth = true)]
    async fn subjektiv_subject_body_get(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] subject_id: String,
    ) -> Result<SubjectBodyResponse, RepositoryApiError>;

    #[post("/api/w/{workspace_id}/subjektiv/subjects/{subject_id}/body/start", status = 200, error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500], bearer_auth = true, browser_auth = true)]
    async fn subjektiv_subject_body_start(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] subject_id: String,
        #[body] request: SubjectBodyStartRequest,
    ) -> Result<SubjectBodyMutationResponse, SubjectBodyApiError>;

    #[post("/api/w/{workspace_id}/subjektiv/subjects/{subject_id}/body/recover", status = 200, error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502], bearer_auth = true, browser_auth = true)]
    async fn subjektiv_subject_body_recover(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] subject_id: String,
        #[body] request: SubjectBodyRecoverRequest,
    ) -> Result<SubjectBodyMutationResponse, SubjectBodyApiError>;

    #[post("/api/w/{workspace_id}/subjektiv/subjects/{subject_id}/body/stop", status = 200, error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500], bearer_auth = true, browser_auth = true)]
    async fn subjektiv_subject_body_stop(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] subject_id: String,
        #[body] request: SubjectBodyStopRequest,
    ) -> Result<SubjectBodyMutationResponse, SubjectBodyApiError>;

    #[post("/api/w/{workspace_id}/subjektiv/subjects/{subject_id}/body/stop/outcome", status = 200, error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502], bearer_auth = true, browser_auth = true)]
    async fn subjektiv_subject_body_stop_outcome(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] subject_id: String,
        #[body] request: SubjectBodyStopRequest,
    ) -> Result<SubjectBodyStopOutcomeResponse, SubjectBodyApiError>;

    #[patch(
        "/api/w/{workspace_id}/subjektiv/subjects/{subject_id}/behavior",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500],
        bearer_auth = true,
        browser_auth = true,
    )]
    async fn subjektiv_subject_behavior_update(
        &self,
        #[path] workspace_id: String,
        #[path] subject_id: String,
        #[body] request: SubjektivSubjectBehaviorUpdateRequest,
    ) -> Result<SubjektivSubjectResponse, RepositoryApiError>;
    #[get(
        "/api/w/{workspace_id}/subjektiv/subjects/{subject_id}/surface",
        status = 200,
        error_status = 404,
        additional_error_statuses = [400, 401, 403, 500],
        bearer_auth = true,
        browser_auth = true,
    )]
    async fn subjektiv_resident_surface(
        &self,
        #[path] workspace_id: String,
        #[path] subject_id: String,
    ) -> Result<SubjektivResidentSurfaceResponse, RepositoryApiError>;
    #[get(
        "/api/w/{workspace_id}/subjektiv/subjects/{subject_id}/memories",
        status = 200,
        error_status = 404,
        additional_error_statuses = [400, 401, 403, 409, 500],
        bearer_auth = true,
        browser_auth = true,
    )]
    async fn subjektiv_memory_list(
        &self,
        #[path] workspace_id: String,
        #[path] subject_id: String,
        #[query] query: SubjektivMemoryListQuery,
    ) -> Result<SubjektivMemoryQueryResponse, RepositoryApiError>;
    #[get(
        "/api/w/{workspace_id}/subjektiv/subjects/{subject_id}/memories/{memory_id}",
        status = 200,
        error_status = 404,
        additional_error_statuses = [400, 401, 403, 500],
        bearer_auth = true,
        browser_auth = true,
    )]
    async fn subjektiv_memory_detail(
        &self,
        #[path] workspace_id: String,
        #[path] subject_id: String,
        #[path] memory_id: String,
        #[query] query: SubjektivMemoryDetailQuery,
    ) -> Result<SubjektivMemoryReadResponse, RepositoryApiError>;
    #[get(
        "/api/w/{workspace_id}/subjektiv/subjects/{subject_id}/memories/{memory_id}/changes",
        status = 200,
        error_status = 404,
        additional_error_statuses = [400, 401, 403, 500],
        bearer_auth = true,
        browser_auth = true,
    )]
    async fn subjektiv_memory_changes(
        &self,
        #[path] workspace_id: String,
        #[path] subject_id: String,
        #[path] memory_id: String,
        #[query] query: SubjektivMemoryChangesQuery,
    ) -> Result<SubjektivMemoryListChangesResponse, RepositoryApiError>;
    #[delete(
        "/api/w/{workspace_id}/subjektiv/subjects/{subject_id}",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500],
        bearer_auth = true,
        browser_auth = true,
    )]
    async fn subjektiv_subject_delete(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] subject_id: String,
        #[body] request: SubjektivSubjectDeleteRequest,
    ) -> Result<SubjektivSubjectDeleteResponse, RepositoryApiError>;
    #[post(
        "/api/w/{workspace_id}/subjektiv/staging",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500],
        openapi = false,
    )]
    async fn subjektiv_stage_candidate(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[body] request: SubjektivStageCandidateRequest,
    ) -> Result<SubjektivStageCandidateResponse, RepositoryApiError>;
    #[post(
        "/api/w/{workspace_id}/subjektiv/sessions",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500],
        openapi = false,
    )]
    async fn subjektiv_record_session(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[body] request: SubjektivRecordSessionRequest,
    ) -> Result<SubjektivRecordSessionResponse, RepositoryApiError>;
    #[post("/api/w/{workspace_id}/chat/conversations", status = 200, error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500], bearer_auth = true, browser_auth = true)]
    async fn chat_create_conversation(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[body] request: ChatCreateConversationRequest,
    ) -> Result<ChatConversation, RepositoryApiError>;

    #[get("/api/w/{workspace_id}/chat/conversations/{conversation_id}/messages", status = 200, error_status = 400,
        additional_error_statuses = [401, 403, 404, 500], bearer_auth = true, browser_auth = true)]
    async fn chat_messages(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] conversation_id: String,
        #[query] query: ChatMessagePageQuery,
    ) -> Result<ChatMessagePage, RepositoryApiError>;

    #[post("/api/w/{workspace_id}/chat/conversations/{conversation_id}/messages", status = 200, error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500], bearer_auth = true, browser_auth = true)]
    async fn chat_receive(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] conversation_id: String,
        #[body] request: ChatUserMessageRequest,
    ) -> Result<ChatReceiveResponse, RepositoryApiError>;

    #[get("/api/w/{workspace_id}/subjektiv/worker-connection", status = 200, error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500], openapi = false)]
    async fn subjektiv_worker_connection(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
    ) -> Result<ResolvedWorkerConnection, RepositoryApiError>;

    #[post("/api/w/{workspace_id}/subjektiv/chat/worker", status = 200, error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500], openapi = false)]
    async fn chat_worker_operation(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[body] request: ChatWorkerRequest,
    ) -> Result<ChatWorkerResponse, RepositoryApiError>;

    #[post(
        "/api/w/{workspace_id}/subjektiv/memory",
        operation_id = "subjektiv_memory_backend",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500],
        openapi = false,
    )]
    async fn subjektiv_memory_backend(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[body] request: SubjektivMemoryBackendRequest,
    ) -> Result<SubjektivMemoryBackendResponse, RepositoryApiError>;
    #[post(
        "/api/w/{workspace_id}/subjektiv/session-history",
        operation_id = "subjektiv_session_backend",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500],
        openapi = false,
    )]
    async fn subjektiv_session_backend(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[body] request: SubjektivSessionBackendRequest,
    ) -> Result<SubjektivSessionBackendResponse, RepositoryApiError>;
    #[post(
        "/api/w/{workspace_id}/subjektiv/consolidation",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500],
        openapi = false,
    )]
    async fn subjektiv_memory_consolidation(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[body] request: MemoryConsolidateStagingRequest,
    ) -> Result<MemoryConsolidationResponse, RepositoryApiError>;

    #[get(
        "/api/w/{workspace_id}/skills",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 500],
        bearer_auth = true,
        browser_auth = true
    )]
    async fn skill_list(
        &self,
        #[path] workspace_id: String,
    ) -> Result<SkillCatalogResponse, RepositoryApiError>;

    #[get(
        "/api/w/{workspace_id}/skills/lint",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 500],
        bearer_auth = true,
        browser_auth = true
    )]
    async fn skill_lint(
        &self,
        #[path] workspace_id: String,
    ) -> Result<SkillCatalogResponse, RepositoryApiError>;

    #[get(
        "/api/w/{workspace_id}/skills/{name}",
        status = 200,
        error_status = 404,
        additional_error_statuses = [400, 401, 403, 500],
        bearer_auth = true,
        browser_auth = true
    )]
    async fn skill_get(
        &self,
        #[path] workspace_id: String,
        #[path] name: String,
    ) -> Result<SkillDetailResponse, RepositoryApiError>;
    #[get(
        "/api/w/{workspace_id}/skills/{name}/activate",
        status = 200,
        error_status = 404,
        additional_error_statuses = [400, 401, 403, 409, 500],
        bearer_auth = true,
        browser_auth = true,
    )]
    async fn skill_activate(
        &self,
        #[path] workspace_id: String,
        #[path] name: String,
    ) -> Result<SkillActivationResponse, RepositoryApiError>;

    #[get(
        "/api/w/{workspace_id}/runtimes/{runtime_id}/workers/{worker_id}/session",
        status = 200,
        error_status = 400,
        openapi = false
    )]
    async fn worker_session(
        &self,
        #[path] workspace_id: String,
        #[path] runtime_id: String,
        #[path] worker_id: String,
    ) -> Result<WorkspaceWorkerSessionResponse, ServerApiError>;

    #[get(
        "/api/w/{workspace_id}/runtimes/{runtime_id}/workers/{worker_id}/session/history",
        status = 200,
        error_status = 400,
        openapi = false
    )]
    async fn worker_session_history(
        &self,
        #[path] workspace_id: String,
        #[path] runtime_id: String,
        #[path] worker_id: String,
        #[query] query: WorkspaceWorkerSessionHistoryQuery,
    ) -> Result<WorkspaceWorkerSessionHistoryResponse, ServerApiError>;

    #[get(
        "/api/workers",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503, 504],
        bearer_auth = true,
        browser_auth = true, client_error_hook = true, additional_error_content_types = ["application/problem+json"])]
    async fn workspace_worker_list_alias(&self) -> Result<WorkerListResponse, RepositoryApiError>;

    #[post(
        "/api/workers",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503, 504],
        bearer_auth = true,
        browser_auth = true, client_error_hook = true, additional_error_content_types = ["application/problem+json"])]
    async fn workspace_worker_create_alias(
        &self,
        #[extension] context: ServerRequestContext,
        #[body] request: CreateWorkspaceWorkerRequest,
    ) -> Result<BrowserCreateWorkerResponse, WorkerCreateApiError>;

    #[get(
        "/api/w/{workspace_id}/orchestrator",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 500, 502, 503],
        bearer_auth = true,
        browser_auth = true
    )]
    async fn workspace_orchestrator_status(
        &self,
        #[path] workspace_id: String,
    ) -> Result<BrowserWorkspaceOrchestratorResponse, RepositoryApiError>;

    #[post(
        "/api/w/{workspace_id}/orchestrator",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503],
        bearer_auth = true,
        browser_auth = true
    )]
    async fn workspace_orchestrator_start(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
    ) -> Result<BrowserWorkspaceOrchestratorResponse, RepositoryApiError>;
    #[get(
        "/api/w/{workspace_id}/worker-control/workers",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503, 504],
        openapi = false, client_error_hook = true, additional_error_content_types = ["application/problem+json"])]
    async fn worker_control_list(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
    ) -> Result<WorkerControlListResponse, RepositoryApiError>;
    #[get(
        "/api/w/{workspace_id}/worker-control/workers/{runtime_id}/{worker_id}",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503, 504],
        openapi = false, client_error_hook = true, additional_error_content_types = ["application/problem+json"])]
    async fn worker_control_details(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] runtime_id: String,
        #[path] worker_id: String,
    ) -> Result<WorkerControlDetails, RepositoryApiError>;
    #[post(
        "/api/w/{workspace_id}/worker-control/workdir-connections/inspect",
        status = 200, error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503, 504],
        openapi = false, client_error_hook = true, additional_error_content_types = ["application/problem+json"])]
    async fn worker_workdir_inspect(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[body] request: worker_workdirs::ManagedWorkerWorkdirInspectRequest,
    ) -> Result<worker_workdirs::ManagedWorkerWorkdirInspection, RepositoryApiError>;
    #[post(
        "/api/w/{workspace_id}/worker-control/workdir-connections/change",
        status = 200, error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503, 504],
        openapi = false, client_error_hook = true, additional_error_content_types = ["application/problem+json"])]
    async fn worker_workdir_change(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[body] request: worker_workdirs::ManagedWorkerWorkdirMutationRequest,
    ) -> Result<worker_workdirs::ManagedWorkerWorkdirOperation, RepositoryApiError>;
    #[post(
        "/api/w/{workspace_id}/worker-control/workdir-connections/status",
        status = 200, error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503, 504],
        openapi = false, client_error_hook = true, additional_error_content_types = ["application/problem+json"])]
    async fn worker_workdir_status(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[body] request: worker_workdirs::ManagedWorkerWorkdirStatusRequest,
    ) -> Result<worker_workdirs::ManagedWorkerWorkdirStatusResponse, RepositoryApiError>;
    #[get(
        "/api/w/{workspace_id}/worker-control/workers/{runtime_id}/{worker_id}/permissions/{permission}",
        status = 204,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503, 504],
        openapi = false, client_error_hook = true, additional_error_content_types = ["application/problem+json"])]
    async fn worker_control_authorize(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] runtime_id: String,
        #[path] worker_id: String,
        #[path] permission: String,
    ) -> Result<(), RepositoryApiError>;
    #[post(
        "/api/w/{workspace_id}/worker-control/workers",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503, 504],
        openapi = false, client_error_hook = true, additional_error_content_types = ["application/problem+json"])]
    async fn worker_control_spawn(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[body] request: CreateWorkspaceWorkerRequest,
    ) -> Result<BrowserCreateWorkerResponse, WorkerCreateApiError>;
    #[post(
        "/api/w/{workspace_id}/worker-control/workers/{runtime_id}/{worker_id}/input",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503, 504],
        openapi = false, client_error_hook = true, additional_error_content_types = ["application/problem+json"])]
    async fn worker_control_input(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] runtime_id: String,
        #[path] worker_id: String,
        #[body] request: RuntimeWorkerInputRequest,
    ) -> Result<RuntimeWorkerInputResult, RepositoryApiError>;
    #[post(
        "/api/w/{workspace_id}/worker-control/workers/{runtime_id}/{worker_id}/cancel",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503, 504],
        openapi = false, client_error_hook = true, additional_error_content_types = ["application/problem+json"])]
    async fn worker_control_cancel(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] runtime_id: String,
        #[path] worker_id: String,
        #[body] request: WorkerCancelRequest,
    ) -> Result<WorkerCancelResult, RepositoryApiError>;
    #[post(
        "/api/w/{workspace_id}/worker-control/workers/{runtime_id}/{worker_id}/cancel/outcome",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503, 504],
        openapi = false, client_error_hook = true, additional_error_content_types = ["application/problem+json"])]
    async fn worker_control_cancel_outcome(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] runtime_id: String,
        #[path] worker_id: String,
        #[body] request: WorkerCancelRequest,
    ) -> Result<WorkerCancelResult, RepositoryApiError>;

    #[post(
        "/api/w/{workspace_id}/worker-control/workers/{runtime_id}/{worker_id}/stop",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503, 504],
        openapi = false, client_error_hook = true, additional_error_content_types = ["application/problem+json"])]
    async fn worker_control_stop(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] runtime_id: String,
        #[path] worker_id: String,
        #[body] request: RuntimeWorkerLifecycleRequest,
    ) -> Result<RuntimeWorkerLifecycleResult, RepositoryApiError>;
    #[post(
        "/api/w/{workspace_id}/worker-control/workers/{runtime_id}/{worker_id}/restore",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503, 504],
        openapi = false, client_error_hook = true, additional_error_content_types = ["application/problem+json"])]
    async fn worker_control_restore(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] runtime_id: String,
        #[path] worker_id: String,
        #[body] request: WorkerRestoreRequest,
    ) -> Result<WorkerRestoreResponse, RepositoryApiError>;
    #[get(
        "/api/w/{workspace_id}/worker-observation/sessions",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 500],
        openapi = false,
    )]
    async fn worker_observation_sessions(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
    ) -> Result<WorkerObservationSessionsResponse, RepositoryApiError>;
    #[post(
        "/api/w/{workspace_id}/worker-observation/session",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 500, 502, 504],
        openapi = false,
    )]
    async fn worker_observation_capture(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[body] request: WorkerObservationSubjectRef,
    ) -> Result<WorkerObservationCaptureResponse, RepositoryApiError>;
    #[get(
        "/api/w/{workspace_id}/worker-discovery/workers",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503, 504],
        openapi = false, client_error_hook = true, additional_error_content_types = ["application/problem+json"])]
    async fn workspace_worker_discovery(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[query] query: WorkspaceWorkerDiscoveryQuery,
    ) -> Result<WorkspaceWorkerDiscoveryPage, RepositoryApiError>;

    #[get(
        "/api/w/{workspace_id}/workers",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503, 504],
        bearer_auth = true,
        browser_auth = true, client_error_hook = true, additional_error_content_types = ["application/problem+json"])]
    async fn workspace_worker_list(
        &self,
        #[path] workspace_id: String,
    ) -> Result<WorkerListResponse, RepositoryApiError>;

    #[post(
        "/api/w/{workspace_id}/workers",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503, 504],
        bearer_auth = true,
        browser_auth = true, client_error_hook = true, additional_error_content_types = ["application/problem+json"])]
    async fn workspace_worker_create(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[body] request: CreateWorkspaceWorkerRequest,
    ) -> Result<BrowserCreateWorkerResponse, WorkerCreateApiError>;

    #[get(
        "/api/w/{workspace_id}/workers/{worker_ref}",
        status = 200,
        error_status = 404,
        additional_error_statuses = [400, 401, 403, 409, 500, 502, 503, 504],
        bearer_auth = true,
        browser_auth = true, client_error_hook = true, additional_error_content_types = ["application/problem+json"])]
    async fn workspace_worker_detail(
        &self,
        #[path] workspace_id: String,
        #[path] worker_ref: String,
    ) -> Result<WorkerSummary, RepositoryApiError>;

    #[get(
        "/api/workers/launch-options",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503, 504],
        bearer_auth = true,
        browser_auth = true, client_error_hook = true, additional_error_content_types = ["application/problem+json"])]
    async fn workspace_worker_launch_options_alias(
        &self,
    ) -> Result<WorkerLaunchOptionsResponse, RepositoryApiError>;

    #[get(
        "/api/w/{workspace_id}/workers/launch-options",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503, 504],
        bearer_auth = true,
        browser_auth = true, client_error_hook = true, additional_error_content_types = ["application/problem+json"])]
    async fn workspace_worker_launch_options(
        &self,
        #[path] workspace_id: String,
    ) -> Result<WorkerLaunchOptionsResponse, RepositoryApiError>;
    #[post(
        "/api/runtime/v1/workspaces/{workspace_id}/resources/fetch",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 404, 410, 502, 504],
        openapi = false,
    )]
    async fn runtime_resource_fetch(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[body] request: RuntimeResourceFetchRequest,
    ) -> Result<RuntimeResourceFetchResponse, RuntimeResourceFetchApiError>;

    #[get(
        "/api/companion/status",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 500],
        bearer_auth = true,
        browser_auth = true
    )]
    async fn companion_status_alias(&self) -> Result<CompanionStatusResponse, RepositoryApiError>;

    #[get(
        "/api/w/{workspace_id}/companion/status",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 500],
        bearer_auth = true,
        browser_auth = true
    )]
    async fn companion_status(
        &self,
        #[path] workspace_id: String,
    ) -> Result<CompanionStatusResponse, RepositoryApiError>;

    #[get(
        "/api/companion/transcript",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 500],
        bearer_auth = true,
        browser_auth = true
    )]
    async fn companion_transcript_alias(
        &self,
        #[query] query: CompanionTranscriptQuery,
    ) -> Result<CompanionTranscriptProjection, RepositoryApiError>;

    #[get(
        "/api/w/{workspace_id}/companion/transcript",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 500],
        bearer_auth = true,
        browser_auth = true
    )]
    async fn companion_transcript(
        &self,
        #[path] workspace_id: String,
        #[query] query: CompanionTranscriptQuery,
    ) -> Result<CompanionTranscriptProjection, RepositoryApiError>;

    #[post(
        "/api/companion/messages",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 500],
        bearer_auth = true,
        browser_auth = true
    )]
    async fn companion_message_alias(
        &self,
        #[body] request: CompanionMessageRequest,
    ) -> Result<CompanionMessageResponse, RepositoryApiError>;

    #[post(
        "/api/w/{workspace_id}/companion/messages",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 500],
        bearer_auth = true,
        browser_auth = true
    )]
    async fn companion_message(
        &self,
        #[path] workspace_id: String,
        #[body] request: CompanionMessageRequest,
    ) -> Result<CompanionMessageResponse, RepositoryApiError>;

    #[post(
        "/api/companion/cancel",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 500],
        bearer_auth = true,
        browser_auth = true
    )]
    async fn companion_cancel_alias(
        &self,
        #[body] request: CompanionCancelRequest,
    ) -> Result<CompanionMessageResponse, RepositoryApiError>;

    #[post(
        "/api/w/{workspace_id}/companion/cancel",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 500],
        bearer_auth = true,
        browser_auth = true
    )]
    async fn companion_cancel(
        &self,
        #[path] workspace_id: String,
        #[body] request: CompanionCancelRequest,
    ) -> Result<CompanionMessageResponse, RepositoryApiError>;
    #[post(
        "/api/w/{workspace_id}/workers/remove",
        status = 200,
        alternate_status = 202,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 503],
        client_error_hook = true,
        additional_error_content_types = ["application/problem+json"],
        openapi = false,
    )]
    async fn workspace_worker_remove(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[body] request: WorkerRemoveRequest,
    ) -> Result<WorkerRemoveResponse, WorkerRemoveApiError>;

    #[get(
        "/api/runtimes",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503, 504],
        bearer_auth = true,
        browser_auth = true, client_error_hook = true, additional_error_content_types = ["application/problem+json"])]
    async fn runtime_list_alias(&self) -> Result<RuntimeListResponse, RepositoryApiError>;

    /// Limited first-contact discovery, not the owner settings or provisioning API.
    #[get(
        "/api/w/{workspace_id}/runtime-enrollment/identity",
        status = 200,
        error_status = 400,
        additional_error_statuses = [404, 409, 500],
        client_error_hook = true,
        additional_error_content_types = ["application/problem+json"])]
    async fn runtime_enrollment_identity(
        &self,
        #[path] workspace_id: String,
    ) -> Result<WorkspacePublicIdentityBundle, RepositoryApiError>;

    /// Runtime key possession admits only immutable intent, never a binding or control grant.
    #[post(
        "/api/w/{workspace_id}/runtime-enrollment",
        status = 200,
        error_status = 400,
        additional_error_statuses = [404, 409, 413, 500],
        client_error_hook = true,
        additional_error_content_types = ["application/problem+json"])]
    async fn runtime_enrollment_submit(
        &self,
        #[path] workspace_id: String,
        #[body] request: SignedRuntimeEnrollmentRequest,
    ) -> Result<RuntimeEnrollment, RepositoryApiError>;

    /// Proof-scoped receipt lookup; a connection test is a separate current observation.
    #[post(
        "/api/w/{workspace_id}/runtime-enrollment/status",
        status = 200,
        error_status = 400,
        additional_error_statuses = [404, 409, 413, 500, 502, 503, 504],
        client_error_hook = true,
        additional_error_content_types = ["application/problem+json"])]
    async fn runtime_enrollment_status(
        &self,
        #[path] workspace_id: String,
        #[body] request: SignedRuntimeEnrollmentRequest,
    ) -> Result<RuntimeEnrollment, RepositoryApiError>;

    #[get(
        "/api/w/{workspace_id}/runtime-enrollments",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500],
        bearer_auth = true,
        browser_auth = true,
        client_error_hook = true,
        additional_error_content_types = ["application/problem+json"])]
    async fn runtime_enrollment_list(
        &self,
        #[extension] actor: RequestActor,
        #[path] workspace_id: String,
    ) -> Result<RuntimeEnrollmentListResponse, RepositoryApiError>;

    /// The owner decides the exact stored intent identified by enrollment_id, not a replacement payload.
    #[post(
        "/api/w/{workspace_id}/runtime-enrollments/{enrollment_id}/decision",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 413, 500, 502, 503, 504],
        bearer_auth = true,
        browser_auth = true,
        client_error_hook = true,
        additional_error_content_types = ["application/problem+json"])]
    async fn runtime_enrollment_decide(
        &self,
        #[extension] actor: RequestActor,
        #[path] workspace_id: String,
        #[path] enrollment_id: String,
        #[body] request: RuntimeEnrollmentDecisionRequest,
    ) -> Result<RuntimeEnrollment, RepositoryApiError>;

    #[get(
        "/api/w/{workspace_id}/runtimes",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503, 504],
        bearer_auth = true,
        browser_auth = true, client_error_hook = true, additional_error_content_types = ["application/problem+json"])]
    async fn runtime_list(
        &self,
        #[path] workspace_id: String,
    ) -> Result<WorkspaceRuntimeListResponse, RepositoryApiError>;

    #[post(
        "/api/w/{workspace_id}/runtimes",
        status = 201,
        alternate_status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503, 504],
        bearer_auth = true,
        browser_auth = true, client_error_hook = true, additional_error_content_types = ["application/problem+json"])]
    async fn runtime_create(
        &self,
        #[extension] actor: RequestActor,
        #[path] workspace_id: String,
        #[body] request: CreateRemoteRuntimeRequest,
    ) -> Result<WorkspaceRuntimeResource, RepositoryApiError>;

    #[get(
        "/api/w/{workspace_id}/runtimes/{runtime_id}",
        status = 200,
        error_status = 404,
        additional_error_statuses = [400, 401, 403, 409, 500, 502, 503, 504],
        bearer_auth = true,
        browser_auth = true, client_error_hook = true, additional_error_content_types = ["application/problem+json"])]
    async fn runtime_detail(
        &self,
        #[path] workspace_id: String,
        #[path] runtime_id: String,
    ) -> Result<WorkspaceRuntimeDetail, RepositoryApiError>;

    #[post(
        "/api/w/{workspace_id}/runtimes/{runtime_id}",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503, 504],
        bearer_auth = true,
        browser_auth = true, client_error_hook = true, additional_error_content_types = ["application/problem+json"])]
    async fn runtime_update(
        &self,
        #[extension] actor: RequestActor,
        #[path] workspace_id: String,
        #[path] runtime_id: String,
        #[body] request: UpdateRemoteRuntimeRequest,
    ) -> Result<WorkspaceRuntimeDetail, RepositoryApiError>;

    #[delete(
        "/api/w/{workspace_id}/runtimes/{runtime_id}",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503, 504],
        bearer_auth = true,
        browser_auth = true, client_error_hook = true, additional_error_content_types = ["application/problem+json"])]
    async fn runtime_remove(
        &self,
        #[extension] actor: RequestActor,
        #[path] workspace_id: String,
        #[path] runtime_id: String,
        #[body] request: RemoveRuntimeRequest,
    ) -> Result<RuntimeRemovalOperationResponse, RepositoryApiError>;

    #[get(
        "/api/w/{workspace_id}/runtimes/{runtime_id}/trust-key",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503, 504],
        bearer_auth = true,
        browser_auth = true, client_error_hook = true, additional_error_content_types = ["application/problem+json"])]
    async fn runtime_trust_key_reveal(
        &self,
        #[extension] actor: RequestActor,
        #[path] workspace_id: String,
        #[path] runtime_id: String,
    ) -> Result<RuntimeTrustKeyRevealResponse, RepositoryApiError>;

    #[delete(
        "/api/w/{workspace_id}/runtimes/{runtime_id}/trust-key",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500],
        bearer_auth = true,
        browser_auth = true
    )]
    async fn runtime_trust_key_revoke(
        &self,
        #[extension] actor: RequestActor,
        #[path] workspace_id: String,
        #[path] runtime_id: String,
        #[body] request: RevokeRuntimeTrustKeyRequest,
    ) -> Result<WorkspaceRuntimeDetail, RuntimeManagementApiError>;

    #[post(
        "/api/w/{workspace_id}/runtimes/{runtime_id}/connection-tests",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503, 504],
        bearer_auth = true,
        browser_auth = true, client_error_hook = true, additional_error_content_types = ["application/problem+json"])]
    async fn runtime_connection_test(
        &self,
        #[extension] actor: RequestActor,
        #[path] workspace_id: String,
        #[path] runtime_id: String,
    ) -> Result<RuntimeConnectionTestResponse, RepositoryApiError>;

    #[get(
        "/api/runtimes/{runtime_id}/workers",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503, 504],
        bearer_auth = true,
        browser_auth = true, client_error_hook = true, additional_error_content_types = ["application/problem+json"])]
    async fn runtime_worker_list_alias(
        &self,
        #[path] runtime_id: String,
        #[query] query: RuntimeWorkersQuery,
    ) -> Result<RuntimeWorkerListResponse, RepositoryApiError>;

    #[post(
        "/api/runtimes/{runtime_id}/workers",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503, 504],
        bearer_auth = true,
        browser_auth = true, client_error_hook = true, additional_error_content_types = ["application/problem+json"])]
    async fn runtime_worker_create_alias(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] runtime_id: String,
        #[body] request: RuntimeWorkerSpawnRequest,
    ) -> Result<RuntimeWorkerSpawnResponse, RepositoryApiError>;

    #[get(
        "/api/w/{workspace_id}/runtimes/{runtime_id}/workers",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503, 504],
        bearer_auth = true,
        browser_auth = true, client_error_hook = true, additional_error_content_types = ["application/problem+json"])]
    async fn runtime_worker_list(
        &self,
        #[path] workspace_id: String,
        #[path] runtime_id: String,
        #[query] query: RuntimeWorkersQuery,
    ) -> Result<RuntimeWorkerListResponse, RepositoryApiError>;

    #[post(
        "/api/w/{workspace_id}/runtimes/{runtime_id}/workers",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503, 504],
        bearer_auth = true,
        browser_auth = true, client_error_hook = true, additional_error_content_types = ["application/problem+json"])]
    async fn runtime_worker_create(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] runtime_id: String,
        #[body] request: RuntimeWorkerSpawnRequest,
    ) -> Result<RuntimeWorkerSpawnResponse, RepositoryApiError>;

    #[post(
        "/api/runtimes/{runtime_id}/config-bundles",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503, 504],
        bearer_auth = true,
        browser_auth = true, client_error_hook = true, additional_error_content_types = ["application/problem+json"])]
    async fn runtime_config_bundle_sync_alias(
        &self,
        #[path] runtime_id: String,
        #[body] request: RuntimeConfigBundleSyncRequest,
    ) -> Result<RuntimeConfigBundleResult, RepositoryApiError>;

    #[post(
        "/api/w/{workspace_id}/runtimes/{runtime_id}/config-bundles",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503, 504],
        bearer_auth = true,
        browser_auth = true, client_error_hook = true, additional_error_content_types = ["application/problem+json"])]
    async fn runtime_config_bundle_sync(
        &self,
        #[path] workspace_id: String,
        #[path] runtime_id: String,
        #[body] request: RuntimeConfigBundleSyncRequest,
    ) -> Result<RuntimeConfigBundleResult, RepositoryApiError>;

    #[get(
        "/api/runtimes/{runtime_id}/config-bundles/{bundle_id}/availability",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503, 504],
        bearer_auth = true,
        browser_auth = true, client_error_hook = true, additional_error_content_types = ["application/problem+json"])]
    async fn runtime_config_bundle_availability_alias(
        &self,
        #[path] runtime_id: String,
        #[path] bundle_id: String,
        #[query] query: RuntimeConfigBundleAvailabilityQuery,
    ) -> Result<RuntimeConfigBundleResult, RepositoryApiError>;

    #[get(
        "/api/w/{workspace_id}/runtimes/{runtime_id}/config-bundles/{bundle_id}/availability",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503, 504],
        bearer_auth = true,
        browser_auth = true, client_error_hook = true, additional_error_content_types = ["application/problem+json"])]
    async fn runtime_config_bundle_availability(
        &self,
        #[path] workspace_id: String,
        #[path] runtime_id: String,
        #[path] bundle_id: String,
        #[query] query: RuntimeConfigBundleAvailabilityQuery,
    ) -> Result<RuntimeConfigBundleResult, RepositoryApiError>;

    #[get(
        "/api/runtimes/{runtime_id}/workers/{worker_id}",
        status = 200,
        error_status = 404,
        additional_error_statuses = [400, 401, 403, 409, 500, 502, 503, 504],
        bearer_auth = true,
        browser_auth = true, client_error_hook = true, additional_error_content_types = ["application/problem+json"])]
    async fn runtime_worker_detail_alias(
        &self,
        #[path] runtime_id: String,
        #[path] worker_id: String,
    ) -> Result<RuntimeWorkerShowResponse, RepositoryApiError>;

    #[get(
        "/api/w/{workspace_id}/runtimes/{runtime_id}/workers/{worker_id}",
        status = 200,
        error_status = 404,
        additional_error_statuses = [400, 401, 403, 409, 500, 502, 503, 504],
        bearer_auth = true,
        browser_auth = true, client_error_hook = true, additional_error_content_types = ["application/problem+json"])]
    async fn runtime_worker_detail(
        &self,
        #[path] workspace_id: String,
        #[path] runtime_id: String,
        #[path] worker_id: String,
    ) -> Result<RuntimeWorkerShowResponse, RepositoryApiError>;

    #[post(
        "/api/runtimes/{runtime_id}/workers/{worker_id}/restore",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503, 504],
        bearer_auth = true,
        browser_auth = true, client_error_hook = true, additional_error_content_types = ["application/problem+json"])]
    async fn runtime_worker_restore_alias(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] runtime_id: String,
        #[path] worker_id: String,
        #[body] request: WorkerRestoreRequest,
    ) -> Result<WorkerRestoreResponse, RepositoryApiError>;

    #[post(
        "/api/w/{workspace_id}/runtimes/{runtime_id}/workers/{worker_id}/restore",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503, 504],
        bearer_auth = true,
        browser_auth = true, client_error_hook = true, additional_error_content_types = ["application/problem+json"])]
    async fn runtime_worker_restore(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] runtime_id: String,
        #[path] worker_id: String,
        #[query] query: RestoreTicketAssignmentQuery,
        #[body] request: WorkerRestoreRequest,
    ) -> Result<WorkerRestoreResponse, RepositoryApiError>;

    #[put(
        "/api/w/{workspace_id}/runtimes/{runtime_id}/workers/{worker_id}/pin",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503, 504],
        bearer_auth = true,
        browser_auth = true, client_error_hook = true, additional_error_content_types = ["application/problem+json"])]
    async fn runtime_worker_pin(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] runtime_id: String,
        #[path] worker_id: String,
    ) -> Result<WorkerRetentionResponse, RepositoryApiError>;

    #[delete(
        "/api/w/{workspace_id}/runtimes/{runtime_id}/workers/{worker_id}/pin",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503, 504],
        bearer_auth = true,
        browser_auth = true, client_error_hook = true, additional_error_content_types = ["application/problem+json"])]
    async fn runtime_worker_unpin(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] runtime_id: String,
        #[path] worker_id: String,
    ) -> Result<WorkerRetentionResponse, RepositoryApiError>;

    #[get(
        "/api/w/{workspace_id}/runtimes/{runtime_id}/cleanup-plan",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503, 504],
        bearer_auth = true,
        browser_auth = true, client_error_hook = true, additional_error_content_types = ["application/problem+json"])]
    async fn runtime_cleanup_plan(
        &self,
        #[path] workspace_id: String,
        #[path] runtime_id: String,
    ) -> Result<RuntimeCleanupPlanResponse, RepositoryApiError>;

    #[post(
        "/api/w/{workspace_id}/runtimes/{runtime_id}/cleanup-executions",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503, 504],
        bearer_auth = true,
        browser_auth = true, client_error_hook = true, additional_error_content_types = ["application/problem+json"])]
    async fn runtime_cleanup_execute(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] runtime_id: String,
        #[body] request: ExecuteRuntimeCleanupRequest,
    ) -> Result<RuntimeCleanupExecutionResponse, RepositoryApiError>;

    #[post(
        "/api/runtimes/{runtime_id}/workers/{worker_id}/input",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503, 504],
        bearer_auth = true,
        browser_auth = true, client_error_hook = true, additional_error_content_types = ["application/problem+json"])]
    async fn runtime_worker_input_alias(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] runtime_id: String,
        #[path] worker_id: String,
        #[body] request: RuntimeWorkerInputRequest,
    ) -> Result<RuntimeWorkerInputResult, RepositoryApiError>;

    #[post(
        "/api/w/{workspace_id}/runtimes/{runtime_id}/workers/{worker_id}/input",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503, 504],
        bearer_auth = true,
        browser_auth = true, client_error_hook = true, additional_error_content_types = ["application/problem+json"])]
    async fn runtime_worker_input(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] runtime_id: String,
        #[path] worker_id: String,
        #[body] request: RuntimeWorkerInputRequest,
    ) -> Result<RuntimeWorkerInputResult, RepositoryApiError>;

    #[post(
        "/api/w/{workspace_id}/runtimes/{runtime_id}/workers/{worker_id}/attachment-upload-grants",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503, 504],
        bearer_auth = true,
        browser_auth = true, client_error_hook = true, additional_error_content_types = ["application/problem+json"])]
    async fn runtime_worker_attachment_upload_grant(
        &self,
        #[extension] actor: RequestActor,
        #[path] workspace_id: String,
        #[path] runtime_id: String,
        #[path] worker_id: String,
        #[query] query: WorkerFileUploadQuery,
    ) -> Result<AttachmentUploadGrantResponse, RepositoryApiError>;

    #[put(
        "/api/w/{workspace_id}/runtimes/{runtime_id}/workers/{worker_id}/attachment-uploads/{upload_id}",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 413, 500, 502, 503, 504],
        bearer_auth = true,
        browser_auth = true,
        normalize_body_errors = true, client_error_hook = true, additional_error_content_types = ["application/problem+json"])]
    async fn runtime_worker_attachment_upload(
        &self,
        #[extension] actor: RequestActor,
        #[path] workspace_id: String,
        #[path] runtime_id: String,
        #[path] worker_id: String,
        #[path] upload_id: String,
        #[binary] body: BinaryBody,
    ) -> Result<WorkerFileUploadResponse, RepositoryApiError>;

    #[delete(
        "/api/w/{workspace_id}/runtimes/{runtime_id}/workers/{worker_id}/attachment-uploads/{upload_id}",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503, 504],
        bearer_auth = true,
        browser_auth = true, client_error_hook = true, additional_error_content_types = ["application/problem+json"])]
    async fn runtime_worker_attachment_upload_cancel(
        &self,
        #[extension] actor: RequestActor,
        #[path] workspace_id: String,
        #[path] runtime_id: String,
        #[path] worker_id: String,
        #[path] upload_id: String,
    ) -> Result<AttachmentUploadCancelResponse, RepositoryApiError>;

    #[delete(
        "/api/w/{workspace_id}/runtimes/{runtime_id}/workers/{worker_id}/attachments/{artifact_id}",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503, 504],
        bearer_auth = true,
        browser_auth = true, client_error_hook = true, additional_error_content_types = ["application/problem+json"])]
    async fn runtime_worker_attachment_delete(
        &self,
        #[path] workspace_id: String,
        #[path] runtime_id: String,
        #[path] worker_id: String,
        #[path] artifact_id: String,
    ) -> Result<WorkerFileDeleteResponse, RepositoryApiError>;

    #[post(
        "/api/runtimes/{runtime_id}/workers/{worker_id}/completions",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503, 504],
        bearer_auth = true,
        browser_auth = true, client_error_hook = true, additional_error_content_types = ["application/problem+json"])]
    async fn runtime_worker_completions_alias(
        &self,
        #[path] runtime_id: String,
        #[path] worker_id: String,
        #[body] request: RuntimeWorkerCompletionsRequest,
    ) -> Result<RuntimeWorkerCompletionsResult, RepositoryApiError>;

    #[post(
        "/api/w/{workspace_id}/runtimes/{runtime_id}/workers/{worker_id}/completions",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503, 504],
        bearer_auth = true,
        browser_auth = true, client_error_hook = true, additional_error_content_types = ["application/problem+json"])]
    async fn runtime_worker_completions(
        &self,
        #[path] workspace_id: String,
        #[path] runtime_id: String,
        #[path] worker_id: String,
        #[body] request: RuntimeWorkerCompletionsRequest,
    ) -> Result<RuntimeWorkerCompletionsResult, RepositoryApiError>;

    #[post(
        "/api/runtimes/{runtime_id}/workers/{worker_id}/stop",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503, 504],
        bearer_auth = true,
        browser_auth = true, client_error_hook = true, additional_error_content_types = ["application/problem+json"])]
    async fn runtime_worker_stop_alias(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] runtime_id: String,
        #[path] worker_id: String,
        #[body] request: RuntimeWorkerLifecycleRequest,
    ) -> Result<RuntimeWorkerLifecycleResult, RepositoryApiError>;

    #[post(
        "/api/w/{workspace_id}/runtimes/{runtime_id}/workers/{worker_id}/stop",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503, 504],
        bearer_auth = true,
        browser_auth = true, client_error_hook = true, additional_error_content_types = ["application/problem+json"])]
    async fn runtime_worker_stop(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] runtime_id: String,
        #[path] worker_id: String,
        #[body] request: RuntimeWorkerLifecycleRequest,
    ) -> Result<RuntimeWorkerLifecycleResult, RepositoryApiError>;

    #[post(
        "/api/runtimes/{runtime_id}/workers/{worker_id}/cancel",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503, 504],
        bearer_auth = true,
        browser_auth = true, client_error_hook = true, additional_error_content_types = ["application/problem+json"])]
    async fn runtime_worker_cancel_alias(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] runtime_id: String,
        #[path] worker_id: String,
        #[body] request: WorkerCancelRequest,
    ) -> Result<WorkerCancelResult, RepositoryApiError>;

    #[post(
        "/api/w/{workspace_id}/runtimes/{runtime_id}/workers/{worker_id}/cancel",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503, 504],
        bearer_auth = true,
        browser_auth = true, client_error_hook = true, additional_error_content_types = ["application/problem+json"])]
    async fn runtime_worker_cancel(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] runtime_id: String,
        #[path] worker_id: String,
        #[body] request: WorkerCancelRequest,
    ) -> Result<WorkerCancelResult, RepositoryApiError>;

    #[post(
        "/api/w/{workspace_id}/runtimes/{runtime_id}/workers/{worker_id}/cancel/outcome",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503, 504],
        bearer_auth = true,
        browser_auth = true, client_error_hook = true, additional_error_content_types = ["application/problem+json"])]
    async fn runtime_worker_cancel_outcome(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] runtime_id: String,
        #[path] worker_id: String,
        #[body] request: WorkerCancelRequest,
    ) -> Result<WorkerCancelResult, RepositoryApiError>;

    #[get(
        "/api/w/{workspace_id}/repositories",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 500],
        bearer_auth = true,
        browser_auth = true,
        client_error_hook = true,
        additional_error_content_types = ["application/problem+json"]
    )]
    async fn repository_list(
        &self,
        #[path] workspace_id: String,
    ) -> Result<RepositoryListResponse, RepositoryApiError>;

    #[get(
        "/api/repositories",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 500],
        bearer_auth = true,
        browser_auth = true,
        client_error_hook = true,
        additional_error_content_types = ["application/problem+json"]
    )]
    async fn repository_list_alias(&self) -> Result<RepositoryListResponse, RepositoryApiError>;

    #[get(
        "/api/w/{workspace_id}/repositories/{repository_key}",
        status = 200,
        error_status = 404,
        additional_error_statuses = [400, 401, 403, 500],
        bearer_auth = true,
        browser_auth = true,
        client_error_hook = true,
        additional_error_content_types = ["application/problem+json"]
    )]
    async fn repository_detail(
        &self,
        #[path] workspace_id: String,
        #[path] repository_key: String,
    ) -> Result<RepositoryDetailResponse, RepositoryApiError>;

    #[get(
        "/api/repositories/{repository_key}",
        status = 200,
        error_status = 404,
        additional_error_statuses = [400, 401, 403, 500],
        bearer_auth = true,
        browser_auth = true,
        client_error_hook = true,
        additional_error_content_types = ["application/problem+json"]
    )]
    async fn repository_detail_alias(
        &self,
        #[path] repository_key: String,
    ) -> Result<RepositoryDetailResponse, RepositoryApiError>;

    #[post(
        "/api/w/{workspace_id}/repositories",
        status = 201,
        alternate_status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 413, 415, 422, 500],
        bearer_auth = true,
        browser_auth = true,
        client_error_hook = true,
        additional_error_content_types = ["application/problem+json"],
        normalize_body_errors = true
    )]
    async fn repository_create(
        &self,
        #[extension] actor: RequestActor,
        #[path] workspace_id: String,
        #[body] request: CreateWorkspaceRepositoryRequest,
    ) -> Result<CreateWorkspaceRepositoryResponse, RepositoryApiError>;

    #[post(
        "/api/w/{workspace_id}/repositories/{repository_key}/unregister",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500],
        bearer_auth = true,
        browser_auth = true,
        client_error_hook = true,
        additional_error_content_types = ["application/problem+json"],
        normalize_body_errors = true
    )]
    async fn repository_unregister(
        &self,
        #[extension] actor: RequestActor,
        #[path] workspace_id: String,
        #[path] repository_key: String,
        #[body] request: UnregisterWorkspaceRepositoryRequest,
    ) -> Result<UnregisterWorkspaceRepositoryResponse, RepositoryApiError>;

    #[post(
        "/api/w/{workspace_id}/repositories/{repository_key}/ssh-connection-test",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503],
        bearer_auth = true,
        browser_auth = true
    )]
    async fn repository_ssh_connection_probe(
        &self,
        #[extension] actor: RequestActor,
        #[path] workspace_id: String,
        #[path] repository_key: String,
        #[body] request: RepositorySshConnectionProbeRequest,
    ) -> Result<RepositorySshConnectionProbeResponse, RepositoryApiError>;

    #[put(
        "/api/w/{workspace_id}/repositories/{repository_key}/ssh-connection-test",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503],
        bearer_auth = true,
        browser_auth = true
    )]
    async fn repository_ssh_host_trust_confirm(
        &self,
        #[extension] actor: RequestActor,
        #[path] workspace_id: String,
        #[path] repository_key: String,
        #[body] request: ConfirmRepositorySshHostTrustRequest,
    ) -> Result<RepositorySshHostTrust, RepositoryApiError>;

    #[get(
        "/api/w/{workspace_id}/repositories/{repository_key}/log",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 500, 502],
        bearer_auth = true,
        browser_auth = true,
        client_error_hook = true,
        additional_error_content_types = ["application/problem+json"]
    )]
    async fn repository_log(
        &self,
        #[path] workspace_id: String,
        #[path] repository_key: String,
        #[query] query: RepositoryLogQuery,
    ) -> Result<RepositoryLogResponse, RepositoryApiError>;

    #[get(
        "/api/repositories/{repository_key}/log",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 500, 502],
        bearer_auth = true,
        browser_auth = true,
        client_error_hook = true,
        additional_error_content_types = ["application/problem+json"]
    )]
    async fn repository_log_alias(
        &self,
        #[path] repository_key: String,
        #[query] query: RepositoryLogQuery,
    ) -> Result<RepositoryLogResponse, RepositoryApiError>;

    #[get(
        "/api/w/{workspace_id}/hosts",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 500],
        bearer_auth = true,
        browser_auth = true
    )]
    async fn host_list(
        &self,
        #[path] workspace_id: String,
    ) -> Result<HostListResponse, RepositoryApiError>;

    #[get(
        "/api/hosts",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 500],
        bearer_auth = true,
        browser_auth = true
    )]
    async fn host_list_alias(&self) -> Result<HostListResponse, RepositoryApiError>;

    #[get(
        "/api/w/{workspace_id}/hosts/{host_id}/workers",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503, 504],
        bearer_auth = true,
        browser_auth = true, client_error_hook = true, additional_error_content_types = ["application/problem+json"])]
    async fn host_worker_list(
        &self,
        #[path] workspace_id: String,
        #[path] host_id: String,
    ) -> Result<HostWorkerListResponse, RepositoryApiError>;

    #[get(
        "/api/hosts/{host_id}/workers",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503, 504],
        bearer_auth = true,
        browser_auth = true, client_error_hook = true, additional_error_content_types = ["application/problem+json"])]
    async fn host_worker_list_alias(
        &self,
        #[path] host_id: String,
    ) -> Result<HostWorkerListResponse, RepositoryApiError>;

    #[get(
        "/api/w/{workspace_id}/runtimes/{runtime_id}/working-directories",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 500, 502, 503],
        additional_error_content_types = ["application/problem+json"],
        client_error_hook = true,
        bearer_auth = true,
        browser_auth = true
    )]
    async fn runtime_workdir_list(
        &self,
        #[path] workspace_id: String,
        #[path] runtime_id: String,
    ) -> Result<WorkingDirectoryListResponse, WorkdirManagementApiError>;

    #[post(
        "/api/w/{workspace_id}/runtimes/{runtime_id}/working-directories",
        status = 201,
        alternate_status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503],
        additional_error_content_types = ["application/problem+json"],
        client_error_hook = true,
        bearer_auth = true,
        browser_auth = true
    )]
    async fn runtime_workdir_create(
        &self,
        #[path] workspace_id: String,
        #[path] runtime_id: String,
        #[body] request: WorkingDirectoryCreateRequest,
    ) -> Result<WorkingDirectoryCreateResponse, WorkdirManagementApiError>;

    #[get(
        "/api/w/{workspace_id}/runtimes/{runtime_id}/working-directories/{working_directory_id}",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 500, 502, 503],
        additional_error_content_types = ["application/problem+json"],
        client_error_hook = true,
        bearer_auth = true,
        browser_auth = true
    )]
    async fn runtime_workdir_detail(
        &self,
        #[path] workspace_id: String,
        #[path] runtime_id: String,
        #[path] working_directory_id: String,
    ) -> Result<WorkingDirectoryDetailResponse, WorkdirManagementApiError>;

    #[delete(
        "/api/w/{workspace_id}/runtimes/{runtime_id}/working-directories/{working_directory_id}",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503],
        additional_error_content_types = ["application/problem+json"],
        client_error_hook = true,
        bearer_auth = true,
        browser_auth = true
    )]
    async fn runtime_workdir_cleanup(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] runtime_id: String,
        #[path] working_directory_id: String,
        #[body] request: WorkingDirectoryRemovalRequest,
    ) -> Result<WorkingDirectoryRemovalResponse, WorkdirManagementApiError>;
    #[post("/api/w/{workspace_id}/plugin-uploads", status = 200, error_status = 400, additional_error_statuses = [401,403,404,409,413,429,503], bearer_auth = true, browser_auth = true, normalize_body_errors = true)]
    async fn plugin_upload(
        &self,
        #[extension] actor: RequestActor,
        #[path] workspace_id: String,
        #[binary] body: BinaryBody,
    ) -> Result<PluginUploadResponse, RepositoryApiError>;

    #[post("/api/w/{workspace_id}/plugins", status = 200, error_status = 400, additional_error_statuses = [401,403,404,409,413,429,503], bearer_auth = true, browser_auth = true, normalize_body_errors = true)]
    async fn plugin_install(
        &self,
        #[extension] actor: RequestActor,
        #[path] workspace_id: String,
        #[body] request: PluginInstallRequest,
    ) -> Result<PluginOperationResponse, RepositoryApiError>;

    #[get("/api/w/{workspace_id}/plugins", status = 200, error_status = 400, additional_error_statuses = [401,403,404,409,413,429,503], bearer_auth = true, browser_auth = true)]
    async fn plugin_list(
        &self,
        #[extension] actor: RequestActor,
        #[path] workspace_id: String,
        #[query] query: PluginListRequest,
    ) -> Result<PluginListResponse, RepositoryApiError>;

    #[get("/api/w/{workspace_id}/plugins/worker-diagnostics/{runtime_id}/{worker_id}", status = 200, error_status = 400, additional_error_statuses = [401,403,404,503], bearer_auth = true, browser_auth = true)]
    async fn plugin_worker_diagnostics(
        &self,
        #[extension] actor: RequestActor,
        #[path] workspace_id: String,
        #[path] runtime_id: String,
        #[path] worker_id: String,
    ) -> Result<PluginWorkerDiagnostics, RepositoryApiError>;

    #[get("/api/w/{workspace_id}/plugins/{installation_id}", status = 200, error_status = 400, additional_error_statuses = [401,403,404,409,413,429,503], bearer_auth = true, browser_auth = true)]
    async fn plugin_show(
        &self,
        #[extension] actor: RequestActor,
        #[path] workspace_id: String,
        #[path] installation_id: String,
    ) -> Result<PluginInstallation, RepositoryApiError>;

    #[post("/api/w/{workspace_id}/plugins/{installation_id}/artifacts", status = 200, error_status = 400, additional_error_statuses = [401,403,404,409,413,429,503], bearer_auth = true, browser_auth = true, normalize_body_errors = true)]
    async fn plugin_artifact_add(
        &self,
        #[extension] actor: RequestActor,
        #[path] workspace_id: String,
        #[path] installation_id: String,
        #[body] request: PluginAddArtifactRequest,
    ) -> Result<PluginOperationResponse, RepositoryApiError>;

    #[post("/api/w/{workspace_id}/plugins/{installation_id}/revoke", status = 200, error_status = 400, additional_error_statuses = [401,403,404,409,413,429,503], bearer_auth = true, browser_auth = true, normalize_body_errors = true)]
    async fn plugin_revoke(
        &self,
        #[extension] actor: RequestActor,
        #[path] workspace_id: String,
        #[path] installation_id: String,
        #[body] request: PluginRevokeRequest,
    ) -> Result<PluginOperationResponse, RepositoryApiError>;

    #[post("/api/w/{workspace_id}/plugins/{installation_id}/uninstall", status = 200, error_status = 400, additional_error_statuses = [401,403,404,409,413,429,503], bearer_auth = true, browser_auth = true, normalize_body_errors = true)]
    async fn plugin_uninstall(
        &self,
        #[extension] actor: RequestActor,
        #[path] workspace_id: String,
        #[path] installation_id: String,
        #[body] request: PluginUninstallRequest,
    ) -> Result<PluginOperationResponse, RepositoryApiError>;

    #[get("/api/w/{workspace_id}/plugins/{installation_id}/data-state", status = 200, error_status = 400, additional_error_statuses = [401,403,404,409,503], bearer_auth = true, browser_auth = true)]
    async fn plugin_data_observe(
        &self,
        #[extension] actor: RequestActor,
        #[path] workspace_id: String,
        #[path] installation_id: String,
    ) -> Result<PluginDataPurgeState, RepositoryApiError>;

    #[post("/api/w/{workspace_id}/plugins/{installation_id}/data-purge", status = 200, error_status = 400, additional_error_statuses = [401,403,404,409,503], bearer_auth = true, browser_auth = true, normalize_body_errors = true)]
    async fn plugin_data_purge(
        &self,
        #[extension] actor: RequestActor,
        #[path] workspace_id: String,
        #[path] installation_id: String,
        #[body] request: PluginDataPurgeRequest,
    ) -> Result<PluginDataPurgeResponse, RepositoryApiError>;

    #[get("/api/w/{workspace_id}/plugins/service-consumers/{consumer_id}", status = 200, error_status = 400, additional_error_statuses = [401,403,404,409,503], bearer_auth = true, browser_auth = true)]
    async fn plugin_service_diagnostics(
        &self,
        #[extension] actor: RequestActor,
        #[path] workspace_id: String,
        #[path] consumer_id: String,
    ) -> Result<PluginServiceDiagnostics, RepositoryApiError>;

    #[post("/api/w/{workspace_id}/plugins/service-consumers/recover", status = 200, error_status = 400, additional_error_statuses = [401,403,404,409,503], bearer_auth = true, browser_auth = true, normalize_body_errors = true)]
    async fn plugin_service_recover(
        &self,
        #[extension] actor: RequestActor,
        #[path] workspace_id: String,
        #[body] request: PluginServiceRecoveryRequest,
    ) -> Result<PluginServiceDiagnostics, RepositoryApiError>;

    #[get("/api/w/{workspace_id}/plugin-operations/{operation_id}", status = 200, error_status = 400, additional_error_statuses = [401,403,404,409,413,429,503], bearer_auth = true, browser_auth = true)]
    async fn plugin_operation(
        &self,
        #[extension] actor: RequestActor,
        #[path] workspace_id: String,
        #[path] operation_id: String,
    ) -> Result<PluginOperationResponse, RepositoryApiError>;

    #[post("/api/w/{workspace_id}/workers/self/plugin-artifacts/authorize", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 409, 413, 500, 502, 503, 504], openapi = false, normalize_body_errors = true, additional_error_content_types = ["application/problem+json"], client_error_hook = true)]
    async fn plugin_artifact_authorize(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[body] request: PluginArtifactDeliveryRequest,
    ) -> Result<PluginArtifactDeliveryMetadata, RepositoryApiError>;

    #[post("/api/w/{workspace_id}/workers/self/plugin-artifacts/pull", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 409, 413, 500, 502, 503, 504], openapi = false, normalize_body_errors = true, additional_error_content_types = ["application/problem+json"], client_error_hook = true)]
    async fn plugin_artifact_pull(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[body] request: PluginArtifactDeliveryRequest,
    ) -> Result<BinaryBody, RepositoryApiError>;

    // Ordinary operations accept member browser sessions or trusted Worker request
    // context. The service resolves Worker grants; no operation accepts an actor or
    // grant ID from the caller. Grant management is Workspace-owner-only.
    #[get("/api/w/{workspace_id}/drive/root", status = 200, error_status = 400, additional_error_statuses = [401,403,404,409,413,500,502,503,504], additional_error_content_types = ["application/problem+json"], client_error_hook = true, bearer_auth = true, browser_auth = true)]
    async fn drive_root(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
    ) -> Result<DriveEntry, DriveHttpApiError>;
    #[get("/api/w/{workspace_id}/drive/capabilities", status = 200, error_status = 400, additional_error_statuses = [401,403,404,409,413,503], additional_error_content_types = ["application/problem+json"], client_error_hook = true, bearer_auth = true, browser_auth = true)]
    async fn drive_capabilities(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
    ) -> Result<DriveCapabilities, DriveHttpApiError>;
    #[get("/api/w/{workspace_id}/drive/metadata", status = 200, error_status = 400, additional_error_statuses = [401,403,404,409,413,503], additional_error_content_types = ["application/problem+json"], client_error_hook = true, bearer_auth = true, browser_auth = true)]
    async fn drive_metadata(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[query] query: DriveEntryQuery,
    ) -> Result<DriveEntry, DriveHttpApiError>;
    #[get("/api/w/{workspace_id}/drive/list", status = 200, error_status = 400, additional_error_statuses = [401,403,404,409,413,503], additional_error_content_types = ["application/problem+json"], client_error_hook = true, bearer_auth = true, browser_auth = true)]
    async fn drive_list(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[query] query: DriveListQuery,
    ) -> Result<DriveListResponse, DriveHttpApiError>;
    #[get("/api/w/{workspace_id}/drive/search", status = 200, error_status = 400, additional_error_statuses = [401,403,404,409,413,503], additional_error_content_types = ["application/problem+json"], client_error_hook = true, bearer_auth = true, browser_auth = true)]
    async fn drive_search(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[query] query: DriveSearchQuery,
    ) -> Result<DriveListResponse, DriveHttpApiError>;
    #[get("/api/w/{workspace_id}/drive/read-text", status = 200, error_status = 400, additional_error_statuses = [401,403,404,409,413,503], additional_error_content_types = ["application/problem+json"], client_error_hook = true, bearer_auth = true, browser_auth = true)]
    async fn drive_read_text(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[query] query: DriveReadTextQuery,
    ) -> Result<DriveReadTextResponse, DriveHttpApiError>;
    #[get("/api/w/{workspace_id}/drive/read-chunk", status = 200, error_status = 400, additional_error_statuses = [401,403,404,409,413,503], additional_error_content_types = ["application/problem+json"], client_error_hook = true, bearer_auth = true, browser_auth = true)]
    async fn drive_read_chunk(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[query] query: DriveReadChunkQuery,
    ) -> Result<BinaryBody, DriveHttpApiError>;
    // Download safety/cache headers are service-produced typed response metadata;
    // Content-Type/Content-Length remain controlled by the binary transport.
    #[get(
        "/api/w/{workspace_id}/drive/download",
        responses = [(status = 200, body = BinaryBody, headers = [
            ("content-disposition", String),
            ("cache-control", String),
            ("etag", String),
            ("x-content-type-options", String),
            ("content-security-policy", String)
        ])],
        error_status = 400,
        additional_error_statuses = [401,403,404,409,413,503],
        additional_error_content_types = ["application/problem+json"],
        client_error_hook = true,
        bearer_auth = true,
        browser_auth = true
    )]
    async fn drive_download(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[query] query: DriveDownloadQuery,
    ) -> Result<server_api_responses::DriveDownload, DriveHttpApiError>;
    #[post("/api/w/{workspace_id}/drive/mutate", status = 200, error_status = 400, additional_error_statuses = [401,403,404,409,413,503], additional_error_content_types = ["application/problem+json"], client_error_hook = true, bearer_auth = true, browser_auth = true, normalize_body_errors = true)]
    async fn drive_mutate(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[body] request: DriveMutationRequest,
    ) -> Result<DriveMutationResponse, DriveHttpApiError>;
    #[put("/api/w/{workspace_id}/drive/upload", status = 200, error_status = 400, additional_error_statuses = [401,403,404,409,413,503], additional_error_content_types = ["application/problem+json"], client_error_hook = true, bearer_auth = true, browser_auth = true, normalize_body_errors = true)]
    async fn drive_upload(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[query] query: DriveUploadQuery,
        #[binary] body: BinaryBody,
    ) -> Result<DriveMutationResponse, DriveHttpApiError>;
    #[get("/api/w/{workspace_id}/drive/requests/{request_id}", status = 200, error_status = 400, additional_error_statuses = [401,403,404,409,413,503], additional_error_content_types = ["application/problem+json"], client_error_hook = true, bearer_auth = true, browser_auth = true)]
    async fn drive_request_status(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] request_id: String,
    ) -> Result<DriveRequestStatusResponse, DriveHttpApiError>;
    #[post("/api/w/{workspace_id}/drive/grants", status = 200, error_status = 400, additional_error_statuses = [401,403,404,409,413,503], additional_error_content_types = ["application/problem+json"], client_error_hook = true, bearer_auth = true, browser_auth = true, normalize_body_errors = true)]
    async fn drive_grant_create(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[body] request: DriveGrantCreateRequest,
    ) -> Result<DriveGrantResponse, DriveHttpApiError>;
    #[delete("/api/w/{workspace_id}/drive/grants/{grant_id}", status = 200, error_status = 400, additional_error_statuses = [401,403,404,409,413,503], additional_error_content_types = ["application/problem+json"], client_error_hook = true, bearer_auth = true, browser_auth = true)]
    async fn drive_grant_revoke(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] grant_id: String,
    ) -> Result<DriveGrantResponse, DriveHttpApiError>;
    #[get("/api/w/{workspace_id}/drive/grants", status = 200, error_status = 400, additional_error_statuses = [401,403,404,409,413,503], additional_error_content_types = ["application/problem+json"], client_error_hook = true, bearer_auth = true, browser_auth = true)]
    async fn drive_grant_list(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[query] query: DriveGrantListQuery,
    ) -> Result<DriveGrantListResponse, DriveHttpApiError>;

    #[get("/api/w/{workspace_id}/workers/self/workspace-config", status = 200, error_status = 400, additional_error_statuses = [401,403,404,409,413,500,503], openapi = false, additional_error_content_types = ["application/problem+json"])]
    async fn current_worker_workspace_config_get(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
    ) -> Result<WorkspaceConfigCurrentResponse, WorkspaceConfigApiError>;
    #[post("/api/w/{workspace_id}/workers/self/workspace-config", status = 200, error_status = 400, additional_error_statuses = [401,403,404,409,413,500,503], openapi = false, additional_error_content_types = ["application/problem+json"])]
    async fn current_worker_workspace_config_attach(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[body] request: WorkspaceConfigAttachRequest,
    ) -> Result<WorkspaceConfigAttachment, WorkspaceConfigApiError>;
    #[post("/api/w/{workspace_id}/workers/self/workspace-config/observe", status = 200, error_status = 400, additional_error_statuses = [401,403,404,409,413,500,503], openapi = false, additional_error_content_types = ["application/problem+json"])]
    async fn current_worker_workspace_config_observe(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[body] request: WorkspaceConfigObserveRequest,
    ) -> Result<WorkspaceConfigObserveResponse, WorkspaceConfigApiError>;
    #[post("/api/w/{workspace_id}/workers/self/workspace-config/read", status = 200, error_status = 400, additional_error_statuses = [401,403,404,409,413,500,503], openapi = false, additional_error_content_types = ["application/problem+json"])]
    async fn current_worker_workspace_config_read(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[body] request: WorkspaceConfigReadRequest,
    ) -> Result<WorkspaceConfigReadResponse, WorkspaceConfigApiError>;
    #[post("/api/w/{workspace_id}/workers/self/workspace-config/commit", status = 200, error_status = 400, additional_error_statuses = [401,403,404,409,413,500,503], openapi = false, additional_error_content_types = ["application/problem+json"])]
    async fn current_worker_workspace_config_commit(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[body] request: WorkspaceConfigCommitRequest,
    ) -> Result<WorkspaceConfigCommitResponse, WorkspaceConfigApiError>;
    #[post("/api/w/{workspace_id}/workspace-config-grants", status = 200, error_status = 400, additional_error_statuses = [401,403,404,409,500], bearer_auth = true, browser_auth = true)]
    async fn workspace_config_grant_create(
        &self,
        #[extension] actor: RequestActor,
        #[path] workspace_id: String,
        #[body] request: WorkspaceConfigGrantCreateRequest,
    ) -> Result<WorkspaceConfigGrantResponse, WorkspaceConfigApiError>;
    #[delete("/api/w/{workspace_id}/workspace-config-grants/{grant_id}", status = 200, error_status = 400, additional_error_statuses = [401,403,404,409,500], bearer_auth = true, browser_auth = true)]
    async fn workspace_config_grant_revoke(
        &self,
        #[extension] actor: RequestActor,
        #[path] workspace_id: String,
        #[path] grant_id: String,
    ) -> Result<WorkspaceConfigGrantResponse, WorkspaceConfigApiError>;

    #[get(
        "/api/w/{workspace_id}/workers/self/workdir-catalog",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 500],
        openapi = false,
        client_error_hook = true
    )]
    async fn current_worker_workdir_catalog(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[query] query: CurrentWorkerWorkdirCatalogQuery,
    ) -> Result<CurrentWorkerWorkdirCatalogResponse, RepositoryApiError>;
    #[get(
        "/api/w/{workspace_id}/workers/self/workdir-attachments",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 500],
        openapi = false,
    )]
    async fn current_worker_workdir_attachment_list(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[query] query: CurrentWorkerWorkdirAttachmentListQuery,
    ) -> Result<CurrentWorkerWorkdirAttachmentListResponse, RepositoryApiError>;
    #[post(
        "/api/w/{workspace_id}/workers/self/workdir-attachments",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503],
        additional_error_content_types = ["application/problem+json"],
        client_error_hook = true,
        openapi = false,
    )]
    async fn current_worker_workdir_attach(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[body] request: CurrentWorkerWorkdirAttachRequest,
    ) -> Result<CurrentWorkerWorkdirAttachmentResponse, WorkdirManagementApiError>;
    #[delete(
        "/api/w/{workspace_id}/workers/self/workdir-attachments/{alias}",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503],
        additional_error_content_types = ["application/problem+json"],
        client_error_hook = true,
        openapi = false,
    )]
    async fn current_worker_workdir_detach(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] alias: String,
        #[query] query: CurrentWorkerWorkdirDetachQuery,
    ) -> Result<CurrentWorkerWorkdirAttachmentResponse, WorkdirManagementApiError>;
    #[post(
        "/api/w/{workspace_id}/workers/self/workdir-session/operations",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503],
        additional_error_content_types = ["application/problem+json"],
        openapi = false,
    )]
    async fn current_worker_workdir_operation(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[body] request: CurrentWorkerWorkdirOperationRequest,
    ) -> Result<CurrentWorkerWorkdirOperationResponse, WorkdirHttpApiError>;

    #[post(
        "/api/w/{workspace_id}/external-workdir-grants",
        status = 201,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503],
        additional_error_content_types = ["application/problem+json"],
        client_error_hook = true,
        bearer_auth = true,
        browser_auth = true
    )]
    async fn external_workdir_grant_create(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[body] request: ExternalWorkdirGrantCreateRequest,
    ) -> Result<ExternalWorkdirGrantResponse, WorkdirManagementApiError>;

    #[get(
        "/api/w/{workspace_id}/external-workdir-grants/{grant_id}",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 500, 502, 503],
        additional_error_content_types = ["application/problem+json"],
        client_error_hook = true,
        bearer_auth = true,
        browser_auth = true
    )]
    async fn external_workdir_grant_get(
        &self,
        #[extension] actor: RequestActor,
        #[path] workspace_id: String,
        #[path] grant_id: String,
    ) -> Result<ExternalWorkdirGrantResponse, WorkdirManagementApiError>;

    #[delete(
        "/api/w/{workspace_id}/external-workdir-grants/{grant_id}",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503],
        additional_error_content_types = ["application/problem+json"],
        client_error_hook = true,
        bearer_auth = true,
        browser_auth = true
    )]
    async fn external_workdir_grant_revoke(
        &self,
        #[extension] actor: RequestActor,
        #[path] workspace_id: String,
        #[path] grant_id: String,
    ) -> Result<ExternalWorkdirGrantResponse, WorkdirManagementApiError>;

    #[get(
        "/api/w/{workspace_id}/working-directories",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 500, 502, 503],
        additional_error_content_types = ["application/problem+json"],
        client_error_hook = true,
        bearer_auth = true,
        browser_auth = true
    )]
    async fn workspace_workdir_list(
        &self,
        #[path] workspace_id: String,
    ) -> Result<WorkingDirectoryListResponse, WorkdirManagementApiError>;

    #[post(
        "/api/w/{workspace_id}/working-directories",
        status = 201,
        alternate_status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503],
        additional_error_content_types = ["application/problem+json"],
        client_error_hook = true,
        bearer_auth = true,
        browser_auth = true
    )]
    async fn workspace_workdir_create(
        &self,
        #[path] workspace_id: String,
        #[body] request: WorkingDirectoryCreateRequest,
    ) -> Result<WorkingDirectoryCreateResponse, WorkdirManagementApiError>;

    #[get(
        "/api/w/{workspace_id}/working-directories/{working_directory_id}",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 500, 502, 503],
        additional_error_content_types = ["application/problem+json"],
        client_error_hook = true,
        bearer_auth = true,
        browser_auth = true
    )]
    async fn workspace_workdir_detail(
        &self,
        #[path] workspace_id: String,
        #[path] working_directory_id: String,
    ) -> Result<WorkingDirectoryDetailResponse, WorkdirManagementApiError>;

    #[get(
        "/api/w/{workspace_id}/working-directories/{working_directory_id}/filesystem-capacity",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503],
        additional_error_content_types = ["application/problem+json"],
        client_error_hook = true,
        bearer_auth = true,
        browser_auth = true
    )]
    async fn workspace_workdir_filesystem_capacity(
        &self,
        #[extension] actor: RequestActor,
        #[path] workspace_id: String,
        #[path] working_directory_id: String,
    ) -> Result<WorkingDirectoryFilesystemCapacityResponse, WorkdirHttpApiError>;

    #[delete(
        "/api/w/{workspace_id}/working-directories/{working_directory_id}",
        status = 200,
        error_status = 400,
        additional_error_statuses = [401, 403, 404, 409, 500, 502, 503],
        additional_error_content_types = ["application/problem+json"],
        client_error_hook = true,
        bearer_auth = true,
        browser_auth = true
    )]
    async fn workspace_workdir_cleanup(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] working_directory_id: String,
        #[body] request: WorkingDirectoryRemovalRequest,
    ) -> Result<WorkingDirectoryRemovalResponse, WorkdirManagementApiError>;
    #[get("/api/w/{workspace_id}/user-notifications", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 500], bearer_auth = true, browser_auth = true)]
    async fn user_notifications(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[query] query: UserNotificationsQuery,
    ) -> Result<UserNotificationsResponse, RepositoryApiError>;

    #[post("/api/w/{workspace_id}/user-notifications/{notification_id}/read", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 500], bearer_auth = true, browser_auth = true)]
    async fn user_notification_read(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] notification_id: String,
    ) -> Result<UserNotification, RepositoryApiError>;

    #[get("/api/w/{workspace_id}/ticket-mentions", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 500], bearer_auth = true, browser_auth = true)]
    async fn ticket_mentions(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[query] query: TicketMentionsQuery,
    ) -> Result<TicketMentionsResponse, RepositoryApiError>;

    #[get("/api/tickets", status = 200, error_status = 400, additional_error_statuses = [500], bearer_auth = true, browser_auth = true)]
    async fn ticket_list_alias(
        &self,
        #[query] query: TicketListHttpQuery,
    ) -> Result<TicketListResponse, RepositoryApiError>;

    #[get("/api/w/{workspace_id}/tickets", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 500], bearer_auth = true, browser_auth = true)]
    async fn ticket_list(
        &self,
        #[path] workspace_id: String,
        #[query] query: TicketListHttpQuery,
    ) -> Result<TicketListResponse, RepositoryApiError>;

    #[post("/api/w/{workspace_id}/tickets", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 409, 500], bearer_auth = true, browser_auth = true)]
    async fn ticket_create_record(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[body] request: CreateTicketRecordRequest,
    ) -> Result<TicketRecordRef, RepositoryApiError>;

    #[get("/api/w/{workspace_id}/ticket-tags", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 500], bearer_auth = true, browser_auth = true)]
    async fn workspace_ticket_tag_list(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[query] request: WorkspaceTicketTagListRequest,
    ) -> Result<WorkspaceTicketTagList, RepositoryApiError>;

    #[post("/api/w/{workspace_id}/ticket-tags", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 409, 500], bearer_auth = true, browser_auth = true)]
    async fn workspace_ticket_tag_mutate(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[body] request: WorkspaceTicketTagMutationRequest,
    ) -> Result<WorkspaceTicketTag, RepositoryApiError>;

    #[put("/api/w/{workspace_id}/tickets/{id}/tags", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 409, 500], bearer_auth = true, browser_auth = true)]
    async fn ticket_tags_set(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] id: String,
        #[body] request: TicketTagsSetRequest,
    ) -> Result<WorkspaceTicketTagList, RepositoryApiError>;

    #[get("/api/w/{workspace_id}/tickets/{id}/link-summary", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 500], bearer_auth = true, browser_auth = true)]
    async fn ticket_link_summary_get(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] id: String,
    ) -> Result<TicketLinkSummaryResponse, RepositoryApiError>;

    #[get("/api/w/{workspace_id}/tickets/{id}/parent", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 500], bearer_auth = true, browser_auth = true)]
    async fn ticket_parent_get(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] id: String,
    ) -> Result<TicketParentResponse, RepositoryApiError>;

    #[put("/api/w/{workspace_id}/tickets/{id}/parent", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 409, 422, 500], bearer_auth = true, browser_auth = true)]
    async fn ticket_parent_set(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] id: String,
        #[body] request: TicketParentRequest,
    ) -> Result<TicketParentResponse, RepositoryApiError>;

    #[get("/api/w/{workspace_id}/tickets/{id}/children", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 409, 500], bearer_auth = true, browser_auth = true)]
    async fn ticket_children_query(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] id: String,
        #[query] request: TicketChildrenQuery,
    ) -> Result<TicketChildrenResponse, RepositoryApiError>;

    /// Lightweight browser list; deliberately excludes live MR evidence and external observations.
    #[post("/api/w/{workspace_id}/tickets/browse", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 500], bearer_auth = true, browser_auth = true)]
    async fn ticket_browse(
        &self,
        #[path] workspace_id: String,
        #[body] request: TicketBrowseQueryRequest,
    ) -> Result<TicketBrowseQueryResponse, RepositoryApiError>;

    #[post("/api/w/{workspace_id}/tickets/query", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 500], bearer_auth = true, browser_auth = true)]
    async fn ticket_query(
        &self,
        #[path] workspace_id: String,
        #[body] request: TicketQueryRequest,
    ) -> Result<TicketQueryResponse, RepositoryApiError>;
    #[get("/api/tickets/{id}", status = 200, error_status = 404, additional_error_statuses = [400, 500], bearer_auth = true, browser_auth = true)]
    async fn ticket_get_alias(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] id: String,
    ) -> Result<TicketDetail, RepositoryApiError>;
    #[post("/api/w/{workspace_id}/tickets/default-intake-ready-body", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 500], bearer_auth = true, browser_auth = true)]
    async fn ticket_default_intake_ready_body(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[body] request: DefaultIntakeReadyBodyRequest,
    ) -> Result<TextResponse, RepositoryApiError>;
    #[get("/api/w/{workspace_id}/tickets/search", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 500], bearer_auth = true, browser_auth = true)]
    async fn ticket_summary_search(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[query] query: TicketSummarySearchQuery,
    ) -> Result<TicketRecordSummaryList, RepositoryApiError>;
    #[get("/api/w/{workspace_id}/tickets/doctor", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 500], bearer_auth = true, browser_auth = true)]
    async fn ticket_doctor(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
    ) -> Result<TicketDoctorResponse, RepositoryApiError>;
    #[post("/api/w/{workspace_id}/tickets/relations/search", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 500], bearer_auth = true, browser_auth = true)]
    async fn ticket_relation_query(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[body] request: TicketRelationSearchRequest,
    ) -> Result<TicketRelationRecordList, RepositoryApiError>;
    #[get("/api/w/{workspace_id}/tickets/{id}/record", status = 200, error_status = 404, additional_error_statuses = [400, 401, 403, 500], bearer_auth = true, browser_auth = true)]
    async fn ticket_record_get(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] id: String,
    ) -> Result<TicketRecord, RepositoryApiError>;
    #[patch("/api/w/{workspace_id}/tickets/{id}/item", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 409, 500], bearer_auth = true, browser_auth = true)]
    async fn ticket_record_item_edit(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] id: String,
        #[body] request: EditTicketRecordItemRequest,
    ) -> Result<TicketRecord, RepositoryApiError>;
    #[patch("/api/w/{workspace_id}/tickets/{id}/posts", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 409, 500], bearer_auth = true, browser_auth = true)]
    async fn ticket_record_post_edit(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] id: String,
        #[body] request: EditTicketPostRequest,
    ) -> Result<TicketPostSnapshots, RepositoryApiError>;
    #[get("/api/w/{workspace_id}/tickets/{id}/dependency-check", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 500], bearer_auth = true, browser_auth = true)]
    async fn ticket_dependency_check(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] id: String,
    ) -> Result<TicketDependencyCheckResponse, RepositoryApiError>;
    #[post("/api/w/{workspace_id}/tickets/{id}/conversation-comments", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 409, 500], bearer_auth = true, browser_auth = true)]
    async fn ticket_conversation_comment(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] id: String,
        #[body] request: TicketConversationCommentRequest,
    ) -> Result<TicketConversationCommentResponse, RepositoryApiError>;
    #[post("/api/w/{workspace_id}/identities/search", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 500], bearer_auth = true)]
    async fn workspace_identity_search(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[body] request: WorkspaceIdentityQuery,
    ) -> Result<WorkspaceIdentityPage, RepositoryApiError>;
    #[get("/api/w/{workspace_id}/tickets/{id}/conversation-candidates", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 500], bearer_auth = true, browser_auth = true)]
    async fn ticket_conversation_candidates(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] id: String,
        #[query] query: TicketConversationDirectoryQuery,
    ) -> Result<TicketConversationDirectory, RepositoryApiError>;
    #[get("/api/w/{workspace_id}/tickets/{id}/conversation-members", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 500], bearer_auth = true, browser_auth = true)]
    async fn ticket_conversation_members(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] id: String,
    ) -> Result<TicketConversationDirectory, RepositoryApiError>;
    #[post("/api/w/{workspace_id}/tickets/{id}/thread-events", status = 204, error_status = 400, additional_error_statuses = [401, 403, 404, 409, 500], bearer_auth = true, browser_auth = true)]
    async fn ticket_thread_event_add(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] id: String,
        #[body] request: TicketThreadEventRequest,
    ) -> Result<(), RepositoryApiError>;
    #[post("/api/w/{workspace_id}/tickets/{id}/intake-summaries", status = 204, error_status = 400, additional_error_statuses = [401, 403, 404, 409, 500], bearer_auth = true, browser_auth = true)]
    async fn ticket_intake_summary_add(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] id: String,
        #[body] request: TicketIntakeSummaryRequest,
    ) -> Result<(), RepositoryApiError>;
    #[post("/api/w/{workspace_id}/tickets/{id}/workflow/mark-ready", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 409, 500], bearer_auth = true, browser_auth = true)]
    async fn ticket_mark_ready_record(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] id: String,
        #[body] request: TicketMarkReadyRequest,
    ) -> Result<TicketRecord, RepositoryApiError>;
    #[post("/api/w/{workspace_id}/tickets/{id}/workflow/queue", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 409, 500], bearer_auth = true, browser_auth = true)]
    async fn ticket_queue_record(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] id: String,
    ) -> Result<TicketQueueResponse, RepositoryApiError>;

    #[get("/api/w/{workspace_id}/merge-requests", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 500], bearer_auth = true, browser_auth = true)]
    async fn merge_request_list(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[query] query: MergeRequestListQuery,
    ) -> Result<MergeRequestListResponse, RepositoryApiError>;

    #[get("/api/w/{workspace_id}/merge-requests/{merge_request_id}", status = 200, error_status = 404, additional_error_statuses = [400, 401, 403, 500], bearer_auth = true, browser_auth = true)]
    async fn merge_request_show(
        &self,
        #[path] workspace_id: String,
        #[path] merge_request_id: String,
        #[query] query: MergeRequestThreadQuery,
    ) -> Result<MergeRequestDetailResponse, RepositoryApiError>;
    #[post("/api/w/{workspace_id}/tickets/{id}/merge-request", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 409, 500], openapi = false)]
    async fn merge_request_open(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] id: String,
        #[body] request: OpenMergeRequestRequest,
    ) -> Result<PublicMergeRequest, RepositoryApiError>;
    #[get("/api/w/{workspace_id}/merge-requests/{id}/thread", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 500], bearer_auth = true, browser_auth = true)]
    async fn merge_request_thread(
        &self,
        #[path] workspace_id: String,
        #[path] id: String,
        #[query] query: MergeRequestThreadQuery,
    ) -> Result<MergeRequestThreadResponse, RepositoryApiError>;
    #[post("/api/w/{workspace_id}/merge-requests/{id}/repair-source", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 409, 500], browser_auth = true)]
    async fn merge_request_selector_repair(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] id: String,
        #[body] request: RepairMergeRequestSelectorRequest,
    ) -> Result<PublicMergeRequest, RepositoryApiError>;
    #[post("/api/w/{workspace_id}/internal/reviewer-child-sessions", status = 204, error_status = 400, additional_error_statuses = [401, 403, 404, 409, 500], openapi = false)]
    async fn merge_request_reviewer_child_register(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[body] request: RegisterReviewerChildSessionRequest,
    ) -> Result<(), RepositoryApiError>;
    #[post("/api/w/{workspace_id}/merge-requests/{id}/review-capabilities", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 409, 500], openapi = false)]
    async fn merge_request_review_capability_register(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] id: String,
        #[body] request: RegisterMergeRequestReviewCapabilityRequest,
    ) -> Result<ReviewRequestReceipt, RepositoryApiError>;
    #[post("/api/w/{workspace_id}/merge-requests/{id}/reviews", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 409, 500], openapi = false)]
    async fn merge_request_review_submit(
        &self,
        #[path] workspace_id: String,
        #[path] id: String,
        #[body] request: SubmitMergeRequestReviewRequest,
    ) -> Result<ReviewSubmissionResponse, RepositoryApiError>;
    #[post("/api/w/{workspace_id}/merge-requests/{id}/reviews/revoke", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 409, 500], openapi = false)]
    async fn merge_request_review_revoke(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] id: String,
        #[body] request: RevokeMergeRequestReviewRequest,
    ) -> Result<ReviewRevokedEvent, RepositoryApiError>;
    #[put("/api/w/{workspace_id}/merge-requests/{id}/worker", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 409, 500], openapi = false)]
    async fn merge_request_worker_set(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] id: String,
        #[body] request: SetMergeRequestWorkerRequest,
    ) -> Result<MergeRequestWorkerAssignedEvent, RepositoryApiError>;
    #[post("/api/w/{workspace_id}/merge-requests/{id}/comments", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 409, 500], openapi = false)]
    async fn merge_request_comment(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] id: String,
        #[body] request: CommentMergeRequestRequest,
    ) -> Result<MergeRequestCommentEvent, RepositoryApiError>;
    #[post("/api/w/{workspace_id}/merge-requests/{id}/complete", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 409, 500], openapi = false)]
    async fn merge_request_complete(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] id: String,
        #[body] request: CompleteMergeRequestRequest,
    ) -> Result<MergeEvent, RepositoryApiError>;
    #[post("/workspaces/{workspace_id}/tickets/{ticket_id}/case", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 409, 422, 500], bearer_auth = true, browser_auth = true)]
    async fn ticket_case_update(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] ticket_id: String,
        #[body] request: TicketCaseUpdateRequest,
    ) -> Result<TicketSummary, RepositoryApiError>;
    #[get("/workspaces/{workspace_id}/tickets/{ticket_id}/assignment-tracking/assignments", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 500], bearer_auth = true, browser_auth = true)]
    async fn ticket_assignments_page(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] ticket_id: String,
        #[query] query: TicketAssignmentsQuery,
    ) -> Result<TicketAssignmentsPage, RepositoryApiError>;

    #[get("/api/w/{workspace_id}/tickets/{ticket_id}/assignment-tracking/assignments", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 500], bearer_auth = true, browser_auth = true)]
    async fn ticket_assignments_page_browser(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] ticket_id: String,
        #[query] query: TicketAssignmentsQuery,
    ) -> Result<TicketAssignmentsPage, RepositoryApiError>;

    #[get("/api/w/{workspace_id}/notification-diagnostics", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 500], bearer_auth = true, browser_auth = true)]
    async fn notification_diagnostics(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[query] query: NotificationDiagnosticsQuery,
    ) -> Result<NotificationDiagnosticsPage, RepositoryApiError>;

    #[get("/workspaces/{workspace_id}/tickets/{ticket_id}/assignment-diagnostics", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 500], bearer_auth = true, browser_auth = true)]
    async fn ticket_assignment_diagnostics(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] ticket_id: String,
        #[query] query: TicketAssignmentDiagnosticsQuery,
    ) -> Result<TicketAssignmentDiagnosticsPage, RepositoryApiError>;

    #[get("/api/w/{workspace_id}/tickets/{ticket_id}/assignment-diagnostics", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 500], bearer_auth = true, browser_auth = true)]
    async fn ticket_assignment_diagnostics_browser(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] ticket_id: String,
        #[query] query: TicketAssignmentDiagnosticsQuery,
    ) -> Result<TicketAssignmentDiagnosticsPage, RepositoryApiError>;

    #[post("/workspaces/{workspace_id}/tickets/{ticket_id}/assignment-answer", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 409, 422, 500], bearer_auth = true, browser_auth = true)]
    async fn ticket_assignment_answer(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] ticket_id: String,
        #[body] request: TicketAssignmentAnswerRequest,
    ) -> Result<TicketAssignmentAnswerResponse, RepositoryApiError>;

    #[post("/api/w/{workspace_id}/tickets/{ticket_id}/assignment-answer", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 409, 422, 500], bearer_auth = true, browser_auth = true)]
    async fn ticket_assignment_answer_browser(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] ticket_id: String,
        #[body] request: TicketAssignmentAnswerRequest,
    ) -> Result<TicketAssignmentAnswerResponse, RepositoryApiError>;

    #[post("/workspaces/{workspace_id}/tickets/{ticket_id}/implementation-results", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 409, 422, 500], bearer_auth = true, browser_auth = true)]
    async fn ticket_implementation_result(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] ticket_id: String,
        #[body] request: TicketImplementationResultRequest,
    ) -> Result<TicketImplementationResultReceipt, RepositoryApiError>;

    #[post("/api/w/{workspace_id}/tickets/{ticket_id}/implementation-results", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 409, 422, 500], bearer_auth = true, browser_auth = true)]
    async fn ticket_implementation_result_browser(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] ticket_id: String,
        #[body] request: TicketImplementationResultRequest,
    ) -> Result<TicketImplementationResultReceipt, RepositoryApiError>;

    #[get("/workspaces/{workspace_id}/tickets/{ticket_id}/implementation-results/{result_id}", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 500], bearer_auth = true, browser_auth = true)]
    async fn ticket_implementation_result_get(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] ticket_id: String,
        #[path] result_id: String,
    ) -> Result<TicketImplementationResultReceipt, RepositoryApiError>;

    #[get("/workspaces/{workspace_id}/tickets/{ticket_id}/assignment-tracking", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 500], bearer_auth = true, browser_auth = true)]
    async fn ticket_assignment_tracking_get(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] ticket_id: String,
        #[query] query: TicketAssignmentTrackingQuery,
    ) -> Result<TicketAssignmentTrackingList, RepositoryApiError>;
    #[post("/workspaces/{workspace_id}/tickets/{ticket_id}/assignment-tracking", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 409, 422, 500], bearer_auth = true, browser_auth = true)]
    async fn ticket_assignment_tracking_update(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] ticket_id: String,
        #[body] request: TicketAssignmentTrackingUpdateRequest,
    ) -> Result<TicketAssignmentTrackingRecord, RepositoryApiError>;
    #[get("/workspaces/{workspace_id}/tickets/{ticket_id}/assignment-tracking/history", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 500], bearer_auth = true, browser_auth = true)]
    async fn ticket_assignment_tracking_history(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] ticket_id: String,
        #[query] query: TicketAssignmentTrackingHistoryQuery,
    ) -> Result<TicketAssignmentTrackingHistoryPage, RepositoryApiError>;
    #[get("/api/w/{workspace_id}/tickets/{id}/relation-view", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 500], bearer_auth = true, browser_auth = true)]
    async fn ticket_relation_view(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] id: String,
    ) -> Result<TicketRelationRecordView, RepositoryApiError>;
    #[post("/api/w/{workspace_id}/tickets/{id}/relations", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 409, 500], bearer_auth = true, browser_auth = true)]
    async fn ticket_relation_record(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] id: String,
        #[body] request: CreateTicketRelationRequest,
    ) -> Result<TicketRelationRecord, RepositoryApiError>;
    #[delete("/api/w/{workspace_id}/tickets/{id}/relations", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 409, 500], bearer_auth = true, browser_auth = true)]
    async fn ticket_relation_remove(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] id: String,
        #[body] request: TicketRelationRemoveRequest,
    ) -> Result<TicketRelationRecord, RepositoryApiError>;
    #[get("/api/w/{workspace_id}/tickets/migration-origins/objective/{reference}", status = 200, error_status = 404, additional_error_statuses = [400, 401, 403, 500], bearer_auth = true, browser_auth = true)]
    async fn ticket_migrated_objective_resolve(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] reference: String,
    ) -> Result<TicketMigrationTarget, RepositoryApiError>;

    #[get("/api/w/{workspace_id}/tickets/{id}", status = 200, error_status = 404, additional_error_statuses = [400, 401, 403, 500], bearer_auth = true, browser_auth = true)]
    async fn ticket_get(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] id: String,
    ) -> Result<TicketDetail, RepositoryApiError>;

    #[patch("/api/w/{workspace_id}/tickets/{id}", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 409, 500], bearer_auth = true, browser_auth = true)]
    async fn ticket_edit(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] id: String,
        #[body] request: BrowserEditTicketRequest,
    ) -> Result<TicketDetail, RepositoryApiError>;
    #[get("/api/w/{workspace_id}/tickets/{id}/posts/{event_ref}", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 500], bearer_auth = true, browser_auth = true)]
    async fn ticket_post_get(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] id: String,
        #[path] event_ref: String,
    ) -> Result<TicketEventDetail, RepositoryApiError>;

    #[patch("/api/w/{workspace_id}/tickets/{id}/posts/{event_ref}", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 409, 500], bearer_auth = true, browser_auth = true)]
    async fn ticket_post_edit(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] id: String,
        #[path] event_ref: String,
        #[body] request: TicketPostEditRequest,
    ) -> Result<TicketDetail, RepositoryApiError>;

    #[post("/api/w/{workspace_id}/tickets/{id}/show", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 500], bearer_auth = true, browser_auth = true)]
    async fn ticket_show(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] id: String,
        #[body] request: TicketShowRequest,
    ) -> Result<TicketDetail, RepositoryApiError>;

    #[post("/api/w/{workspace_id}/tickets/{id}/related-workers/query", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 409, 500], bearer_auth = true, browser_auth = true)]
    async fn ticket_related_workers_query(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] id: String,
        #[body] request: TicketRelatedWorkersQuery,
    ) -> Result<TicketRelatedWorkersResponse, RepositoryApiError>;

    #[post("/api/w/{workspace_id}/tickets/{id}/related-workers", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 409, 500], bearer_auth = true, browser_auth = true)]
    async fn ticket_related_worker_add(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] id: String,
        #[body] request: TicketRelatedWorkerAddRequest,
    ) -> Result<TicketRelatedWorkerResponse, RepositoryApiError>;

    #[get("/api/w/{workspace_id}/tickets/{id}/assignments", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 500], bearer_auth = true, browser_auth = true)]
    async fn ticket_assignment_list(
        &self,
        #[path] workspace_id: String,
        #[path] id: String,
    ) -> Result<TicketRoleAssignmentsResponse, RepositoryApiError>;

    #[put("/api/w/{workspace_id}/tickets/{id}/assignments/{role}", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 409, 500], bearer_auth = true, browser_auth = true)]
    async fn ticket_assignment_set(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] id: String,
        #[path] role: String,
        #[body] request: SetTicketRoleAssignmentRequest,
    ) -> Result<TicketRoleAssignmentMutationResponse, RepositoryApiError>;

    #[delete("/api/w/{workspace_id}/tickets/{id}/assignments/{role}", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 409, 500], bearer_auth = true, browser_auth = true)]
    async fn ticket_assignment_clear(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] id: String,
        #[path] role: String,
        #[query] query: ClearTicketRoleAssignmentQuery,
    ) -> Result<TicketRoleAssignmentMutationResponse, RepositoryApiError>;

    #[post("/api/w/{workspace_id}/tickets/{id}/implementation-cancellations", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 409, 500], bearer_auth = true, browser_auth = true)]
    async fn ticket_implementation_cancel(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] id: String,
        #[body] request: CancelTicketImplementationRequest,
    ) -> Result<TicketDetail, RepositoryApiError>;

    #[post("/api/w/{workspace_id}/tickets/{id}/ready", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 409, 500], bearer_auth = true, browser_auth = true)]
    async fn ticket_ready(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] id: String,
        #[body] request: TicketMarkReadyRequest,
    ) -> Result<TicketDetail, RepositoryApiError>;

    #[post("/api/w/{workspace_id}/tickets/{id}/events", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 409, 500], bearer_auth = true, browser_auth = true)]
    async fn ticket_event_append(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] id: String,
        #[body] request: BrowserAppendTicketEventRequest,
    ) -> Result<TicketDetail, RepositoryApiError>;

    #[post("/api/w/{workspace_id}/tickets/{id}/queue", status = 200, error_status = 400, additional_error_statuses = [401, 403, 404, 409, 500], bearer_auth = true, browser_auth = true)]
    async fn ticket_queue(
        &self,
        #[extension] context: ServerRequestContext,
        #[path] workspace_id: String,
        #[path] id: String,
        #[body] request: BrowserQueueTicketRequest,
    ) -> Result<TicketQueueResponse, RepositoryApiError>;

    #[websocket(
        "/api/w/{workspace_id}/protocol/ws",
        operation_id = "workspace_protocol_websocket",
        method = GET,
        client_to_server = protocol::subscription::SubscriptionFrame,
        server_to_client = protocol::subscription::SubscriptionFrame,
        path_parameters = [workspace_id: String]
    )]
    type WorkspaceProtocolWebSocket;

    #[websocket(
        "/api/w/{workspace_id}/external-workdir-grants/{grant_id}/provider",
        operation_id = "external_workdir_provider_websocket",
        method = GET,
        client_to_server = workdir::external::ExternalWorkdirProviderFrame,
        server_to_client = workdir::external::ExternalWorkdirServerFrame,
        path_parameters = [workspace_id: String, grant_id: String]
    )]
    type ExternalWorkdirProviderWebSocket;

    #[websocket(
        "/api/runtimes/{runtime_id}/workers/{worker_id}/protocol/ws",
        operation_id = "worker_protocol_websocket_alias",
        method = GET,
        client_to_server = protocol::Method,
        server_to_client = protocol::Event,
        path_parameters = [runtime_id: String, worker_id: String]
    )]
    type WorkerProtocolWebSocketAlias;

    #[websocket(
        "/api/w/{workspace_id}/runtimes/{runtime_id}/workers/{worker_id}/protocol/ws",
        operation_id = "workspace_worker_protocol_websocket",
        method = GET,
        client_to_server = protocol::Method,
        server_to_client = protocol::Event,
        path_parameters = [workspace_id: String, runtime_id: String, worker_id: String]
    )]
    type WorkspaceWorkerProtocolWebSocket;
}

/// Stable fingerprint for one complete operation declaration.
///
/// The fingerprint includes transport kind, directional WebSocket frame authorities, path
/// parameter names and types, and every unary body/response shape. Length-prefixing keeps the
/// representation unambiguous without introducing a second schema format.
pub fn operation_fingerprint(operation: &api_macros::OperationMetadata) -> String {
    fn field(hasher: &mut Sha256, value: &str) {
        hasher.update((value.len() as u64).to_be_bytes());
        hasher.update(value.as_bytes());
    }

    let mut hasher = Sha256::new();
    field(&mut hasher, operation.operation_id);
    field(&mut hasher, http_method_name(operation.method));
    field(&mut hasher, operation.path);
    match operation.transport {
        api_macros::TransportMetadata::Http => field(&mut hasher, "http"),
        api_macros::TransportMetadata::WebSocket {
            client_to_server_frame,
            server_to_client_frame,
        } => {
            field(&mut hasher, "websocket");
            field(&mut hasher, client_to_server_frame);
            field(&mut hasher, server_to_client_frame);
        }
    }
    field(&mut hasher, "parameters");
    field(&mut hasher, &operation.parameters.len().to_string());
    for parameter in operation.parameters {
        field(&mut hasher, parameter.rust_name);
        field(&mut hasher, parameter.rust_type);
        field(&mut hasher, parameter.wire_name);
        field(&mut hasher, parameter_location_name(parameter.location));
    }
    field(
        &mut hasher,
        wire_kind_name(operation.request_body.wire_kind),
    );
    field(&mut hasher, "successes");
    field(&mut hasher, &operation.success_responses.len().to_string());
    for response in operation.success_responses {
        field(&mut hasher, &response.status.to_string());
        field(&mut hasher, wire_kind_name(response.body.wire_kind));
        field(&mut hasher, &response.headers.len().to_string());
        for header in response.headers {
            field(&mut hasher, header.wire_name);
            field(&mut hasher, header.rust_type);
        }
    }
    field(&mut hasher, "errors");
    field(&mut hasher, &operation.error_responses.len().to_string());
    for response in operation.error_responses {
        field(&mut hasher, &response.status.to_string());
        field(&mut hasher, wire_kind_name(response.body.wire_kind));
    }
    let digest = hasher.finalize();
    let mut encoded = String::with_capacity("sha256:".len() + digest.len() * 2);
    encoded.push_str("sha256:");
    for byte in digest {
        use std::fmt::Write as _;
        write!(&mut encoded, "{byte:02x}").expect("writing to String cannot fail");
    }
    encoded
}

fn http_method_name(method: HttpMethod) -> &'static str {
    match method {
        HttpMethod::Get => "GET",
        HttpMethod::Post => "POST",
        HttpMethod::Put => "PUT",
        HttpMethod::Patch => "PATCH",
        HttpMethod::Delete => "DELETE",
        HttpMethod::Head => "HEAD",
        HttpMethod::Options => "OPTIONS",
    }
}

fn parameter_location_name(location: api_macros::ParameterLocation) -> &'static str {
    match location {
        api_macros::ParameterLocation::Path => "path",
        api_macros::ParameterLocation::Query => "query",
        api_macros::ParameterLocation::Header => "header",
        api_macros::ParameterLocation::Body => "body",
    }
}

fn wire_kind_name(kind: api_macros::WireKind) -> &'static str {
    match kind {
        api_macros::WireKind::Empty => "empty",
        api_macros::WireKind::Json => "json",
        api_macros::WireKind::Streaming => "streaming",
        api_macros::WireKind::Multipart => "multipart",
        api_macros::WireKind::Binary => "binary",
        _ => "reserved",
    }
}

/// Digest of the complete canonical contract with the OpenAPI digest slot normalized.
pub fn canonical_contract_source_digest() -> Result<String, api_macros::openapi::OpenApiError> {
    const NORMALIZED_DIGEST: &str =
        "sha256:0000000000000000000000000000000000000000000000000000000000000000";
    let normalized = server_api_openapi(api_macros::openapi::OpenApiInfo {
        title: "Yoi Server API",
        version: env!("CARGO_PKG_VERSION"),
        source_digest: NORMALIZED_DIGEST,
    })?
    .to_json()?;
    let mut hasher = Sha256::new();
    hasher.update((normalized.len() as u64).to_be_bytes());
    hasher.update(normalized.as_bytes());
    for operation in ServerApiMetadata::OPERATIONS {
        let fingerprint = operation_fingerprint(operation);
        hasher.update((fingerprint.len() as u64).to_be_bytes());
        hasher.update(fingerprint.as_bytes());
    }
    let digest = hasher.finalize();
    let mut encoded = String::with_capacity("sha256:".len() + digest.len() * 2);
    encoded.push_str("sha256:");
    for byte in digest {
        use std::fmt::Write as _;
        write!(&mut encoded, "{byte:02x}").expect("writing to String cannot fail");
    }
    Ok(encoded)
}

/// Build the deployment-independent canonical ServerApi OpenAPI document.
pub fn canonical_openapi_document()
-> Result<api_macros::openapi::OpenApiDocument, api_macros::openapi::OpenApiError> {
    let source_digest = canonical_contract_source_digest()?;
    server_api_openapi(api_macros::openapi::OpenApiInfo {
        title: "Yoi Server API",
        version: env!("CARGO_PKG_VERSION"),
        source_digest: &source_digest,
    })
}

/// Server-local request context populated by authentication middleware.
///
/// Generated clients and OpenAPI omit extension parameters; operation implementations use this
/// value instead of re-parsing transport headers inside domain handlers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServerWorkerSource {
    pub runtime_id: String,
    pub worker_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServerRuntimeSource {
    pub runtime_id: String,
    pub worker_id: Option<String>,
    /// Binding whose public key authenticated this request. Retain the verified
    /// identity through mutation CAS/replay checks; a later lookup is not proof.
    pub authentication_binding_id: String,
}

/// Request context built by Server authentication adapters, not authority selected via public JSON.
///
/// actor and Runtime/Worker sources are middleware verification results; operation services recheck
/// current registrations, grants, and Accounts as needed. Transport headers are a Server-internal
/// extension reusing existing authentication, excluded from generated client and OpenAPI inputs.
#[derive(Clone)]
pub struct ServerRequestContext {
    pub actor: Option<RequestActor>,
    pub worker_source: Option<ServerWorkerSource>,
    pub runtime_source: Option<ServerRuntimeSource>,
    pub origin: Option<String>,
    /// Transport headers retained for Server-side authentication adapters.
    ///
    /// Generated clients and OpenAPI do not expose this extension. Values stay byte-exact so the
    /// Workspace Server can reuse the existing Runtime source-proof and browser-session authority
    /// while generated Axum routes replace only the handwritten route registration.
    pub transport_headers: Vec<(String, Vec<u8>)>,
}

impl std::fmt::Debug for ServerRequestContext {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ServerRequestContext")
            .field("actor", &self.actor)
            .field("origin", &self.origin)
            .field("transport_header_count", &self.transport_headers.len())
            .finish()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HealthResponse {
    pub status: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceListQuery {
    pub limit: Option<u32>,
}

/// Public browser-authentication configuration.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct AuthPublicConfig {
    pub rp_id: String,
    pub origin: String,
    pub public_base_url: String,
    pub cookie_name: String,
}

/// The only public registration policy. No administrator identities or host secrets are exposed.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct HostingSettings {
    pub self_registration_enabled: bool,
}

/// Hosting authority for the current authenticated human, not Workspace permissions.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct HostingAccess {
    pub is_admin: bool,
}

/// A hosting administrator reserves the same normalized ID used by passkey login.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct ProvisionalAccountRequest {
    pub handle: String,
}

/// The only response allowed to disclose an activation code. Clients must keep it
/// out of URLs, persistent browser storage and diagnostics. A lost response is
/// recovered by reissuing, which invalidates the previous code and its ceremonies.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct ActivationCodeResponse {
    pub user: AuthenticatedUser,
    pub code: String,
    pub expires_at: String,
}

impl std::fmt::Debug for ActivationCodeResponse {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ActivationCodeResponse")
            .field("user", &self.user)
            .field("code", &"[REDACTED]")
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

/// Proof for a pending account's initial passkey ceremony, never a bearer token
/// or browser session. No caller-selected account ID or enrollment purpose is accepted.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct ActivationOptionsRequest {
    pub handle: String,
    pub code: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browser_origin: Option<String>,
}

impl std::fmt::Debug for ActivationOptionsRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ActivationOptionsRequest")
            .field("handle", &self.handle)
            .field("code", &"[REDACTED]")
            .field("browser_origin", &self.browser_origin)
            .finish()
    }
}

/// Authentication method that established the current request actor.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum ActorAuthMethod {
    BrowserSession,
    ApiToken,
}

/// Public user identity returned by authentication operations.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct AuthenticatedUser {
    pub user_id: String,
    pub account_id: String,
    pub handle: String,
    pub display_name: String,
}

/// Authenticated actor returned by `GET /api/auth/whoami`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct RequestActor {
    pub user_id: String,
    pub account_id: String,
    pub handle: String,
    pub display_name: String,
    pub auth_method: ActorAuthMethod,
}

/// user_id identifies a human; account_id identifies the Workspace owner's namespace.
/// Actor authentication is separate from Workspace resource authorization, checked by resource services.
impl RequestActor {
    pub fn user(&self) -> AuthenticatedUser {
        AuthenticatedUser {
            user_id: self.user_id.clone(),
            account_id: self.account_id.clone(),
            handle: self.handle.clone(),
            display_name: self.display_name.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct WhoamiResponse {
    pub actor: Option<RequestActor>,
    pub session: BrowserSessionState,
    /// Non-secret comparison evidence, never an authentication credential.
    pub authentication_reference: Option<String>,
}

/// Browser navigation evidence, not an authorization grant or a generic 401 classification.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum BrowserSessionState {
    Anonymous {},
    Authenticated { expires_at: Option<String> },
    Expired {},
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct AuthBootstrapUserRequest {
    pub handle: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional = nullable))]
    pub display_name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct AuthUserResponse {
    pub user: AuthenticatedUser,
    /// Comparison evidence for the exact newly issued session, not a credential.
    pub authentication_reference: String,
}

/// Starts new-account registration only; an existing handle is never interpreted as key addition.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct PasskeyRegistrationOptionsRequest {
    pub handle: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional = nullable))]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional = nullable))]
    pub browser_origin: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct PasskeyAdditionCodeStatusResponse {
    pub user: AuthenticatedUser,
    pub public_urls: Vec<String>,
    pub active: Option<PasskeyAdditionCodeStatus>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct PasskeyAdditionCodeStatus {
    pub issuance_id: String,
    pub target_origin: String,
    pub expires_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct PasskeyAdditionCodeRequest {
    pub expected_user_id: String,
    pub expected_account_id: String,
    pub expected_authentication_reference: String,
    pub target_origin: String,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct PasskeyAdditionCodeResponse {
    pub user: AuthenticatedUser,
    pub issuance_id: String,
    pub code: String,
    pub target_origin: String,
    pub expires_at: String,
}

impl std::fmt::Debug for PasskeyAdditionCodeResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PasskeyAdditionCodeResponse")
            .field("code", &"[REDACTED]")
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct PasskeyAdditionCodeRevokeRequest {
    pub expected_user_id: String,
    pub expected_account_id: String,
    pub expected_authentication_reference: String,
    pub issuance_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct PasskeyAdditionCodeRevokeResponse {
    pub revoked: bool,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct PasskeyAdditionCodeOptionsRequest {
    pub handle: String,
    pub code: String,
    pub browser_origin: String,
}

impl std::fmt::Debug for PasskeyAdditionCodeOptionsRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PasskeyAdditionCodeOptionsRequest")
            .field("code", &"[REDACTED]")
            .finish_non_exhaustive()
    }
}

/// Adds to the current actor. Expected identity/binding fields only fence stale UI;
/// they never select an owner or authorize an addition.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct PasskeyAdditionOptionsRequest {
    pub expected_user_id: String,
    pub expected_account_id: String,
    pub expected_authentication_reference: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional = nullable))]
    pub browser_origin: Option<String>,
}

/// Safe account metadata. Neither the WebAuthn credential ID nor key material is exposed.
/// Normal-login verification is observed verifier success, not inferred discoverability.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct PasskeySummary {
    pub key_reference: String,
    pub created_at: String,
    pub last_used_at: Option<String>,
    pub normal_login_verified_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct PasskeyListResponse {
    pub user: AuthenticatedUser,
    pub keys: Vec<PasskeySummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct PasskeyAdditionResultRequest {
    pub challenge_id: String,
    pub expected_user_id: String,
    pub expected_account_id: String,
    /// Original options authentication reference; the current same-owner session may differ.
    pub expected_authentication_reference: String,
}

/// Unknown is not proof that registration failed: completion may still be in flight.
/// Saved proves the credential commit, not session issuance or current session health.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum PasskeyAdditionResultResponse {
    Unknown {},
    Saved {
        user: AuthenticatedUser,
        key: PasskeySummary,
    },
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct PasskeyRegistrationOptionsResponse {
    pub challenge_id: String,
    #[cfg_attr(feature = "typescript", ts(type = "unknown"))]
    #[schemars(with = "serde_json::Value")]
    pub public_key: CreationChallengeResponse,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct PasskeyRegistrationCompleteRequest {
    pub challenge_id: String,
    #[cfg_attr(feature = "typescript", ts(type = "unknown"))]
    #[schemars(with = "serde_json::Value")]
    pub credential: RegisterPublicKeyCredential,
}

/// The authenticator selects a credential without a preselected account.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct PasskeyLoginOptionsRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional = nullable))]
    pub browser_origin: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct PasskeyLoginOptionsResponse {
    pub challenge_id: String,
    #[cfg_attr(feature = "typescript", ts(type = "unknown"))]
    #[schemars(with = "serde_json::Value")]
    pub public_key: RequestChallengeResponse,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct PasskeyLoginCompleteRequest {
    pub challenge_id: String,
    #[cfg_attr(feature = "typescript", ts(type = "unknown"))]
    #[schemars(with = "serde_json::Value")]
    pub credential: PublicKeyCredential,
}

/// Sensitive `Set-Cookie` response header value.
///
/// Formatting is available only for transport encoding; `Debug` always redacts the value.
#[derive(Clone, Eq, JsonSchema, PartialEq)]
#[schemars(transparent)]
pub struct SetCookieHeader(String);

impl SetCookieHeader {
    pub fn new(value: String) -> Self {
        Self(value)
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for SetCookieHeader {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("SetCookieHeader(<redacted>)")
    }
}

impl std::fmt::Display for SetCookieHeader {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::str::FromStr for SetCookieHeader {
    type Err = std::convert::Infallible;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Ok(Self(value.to_owned()))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceRuntimeConfigQuery {
    pub profile: String,
}

/// Canonical Runtime config-bundle response projected by Workspace authority.
///
/// This is intentionally a concrete transport DTO rather than an opaque JSON value so generated
/// clients and OpenAPI consumers receive the same complete wire contract as the Runtime.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceRuntimeConfigResponse {
    pub metadata: WorkspaceRuntimeConfigMetadata,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub profiles: Vec<WorkspaceRuntimeConfigProfile>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub declarations: Vec<WorkspaceRuntimeConfigDeclaration>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_catalog: Option<WorkspaceRuntimePromptCatalog>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_source_archive: Option<WorkspaceRuntimeProfileSourceArchive>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_source_archive_handle: Option<WorkspaceRuntimeResourceHandle>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceRuntimeConfigMetadata {
    pub id: String,
    pub digest: String,
    pub workspace_id: String,
    pub created_at: String,
    pub provenance: WorkspaceRuntimeConfigProvenance,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceRuntimeConfigProvenance {
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceRuntimeConfigProfile {
    pub selector: WorkspaceRuntimeProfileSelector,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum WorkspaceRuntimeProfileSelector {
    Builtin(String),
    Named(String),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceRuntimeConfigDeclaration {
    pub kind: WorkspaceRuntimeConfigDeclarationKind,
    pub name: String,
    pub reference: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceRuntimeConfigDeclarationKind {
    SecretRef,
    MountGrant,
    NetworkPolicy,
    ShellPolicy,
    GitPolicy,
    CapabilityGrant,
    Unsupported,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceRuntimePromptCatalog {
    pub templates: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source_digest: String,
    pub schema_fingerprint: String,
    pub toolchain_fingerprint: String,
    pub catalog_digest: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceRuntimeProfileSourceArchive {
    pub reference: WorkspaceRuntimeProfileSourceArchiveRef,
    pub content: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceRuntimeProfileSourceArchiveRef {
    pub id: String,
    pub digest: String,
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_u64))]
    pub size_bytes: u64,
    pub source_graph: WorkspaceRuntimeProfileSourceGraph,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceRuntimeProfileSourceGraph {
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_usize))]
    pub source_count: usize,
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_u64))]
    pub total_source_bytes: u64,
    pub entrypoints: BTreeMap<String, String>,
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_usize))]
    pub import_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceRuntimeResourceHandle {
    pub kind: WorkspaceRuntimeResourceKind,
    pub workspace_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_id: Option<String>,
    pub resource_id: String,
    pub digest: String,
    pub operation: WorkspaceRuntimeResourceOperation,
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_i64))]
    pub expires_at_unix_seconds: i64,
    pub nonce: String,
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_u64))]
    pub max_bytes: u64,
    pub content_type: String,
    pub redaction: WorkspaceRuntimeResourceRedactionPolicy,
    pub audit_correlation_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_source_graph: Option<WorkspaceRuntimeProfileSourceGraph>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceRuntimeResourceKind {
    ProfileSourceArchive,
    RepositorySshAccess,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceRuntimeResourceOperation {
    FetchArchive,
    FetchOnce,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceRuntimeResourceRedactionPolicy {
    RuntimeInternalOnly,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct DeviceLoginStartRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional = nullable))]
    pub client_name: Option<String>,
}

const DEVICE_LOGIN_EXPIRES_IN_MAX_SECONDS: u64 = 24 * 60 * 60;
const DEVICE_LOGIN_POLL_INTERVAL_MAX_SECONDS: u64 = 60;

#[derive(Clone, Serialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct DeviceLoginStartResponse {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub verification_uri_complete: String,
    #[cfg_attr(feature = "typescript", ts(type = "number"))]
    #[schemars(range(min = 1, max = 86400))]
    pub expires_in: u64,
    #[cfg_attr(feature = "typescript", ts(type = "number"))]
    #[schemars(range(min = 1, max = 60))]
    pub interval: u64,
}

impl<'de> Deserialize<'de> for DeviceLoginStartResponse {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            device_code: String,
            user_code: String,
            verification_uri: String,
            verification_uri_complete: String,
            expires_in: u64,
            interval: u64,
        }

        let wire = Wire::deserialize(deserializer)?;
        if wire.expires_in == 0 || wire.expires_in > DEVICE_LOGIN_EXPIRES_IN_MAX_SECONDS {
            return Err(serde::de::Error::custom(format!(
                "expires_in must be between 1 and {DEVICE_LOGIN_EXPIRES_IN_MAX_SECONDS}"
            )));
        }
        if wire.interval == 0 || wire.interval > DEVICE_LOGIN_POLL_INTERVAL_MAX_SECONDS {
            return Err(serde::de::Error::custom(format!(
                "interval must be between 1 and {DEVICE_LOGIN_POLL_INTERVAL_MAX_SECONDS}"
            )));
        }
        Ok(Self {
            device_code: wire.device_code,
            user_code: wire.user_code,
            verification_uri: wire.verification_uri,
            verification_uri_complete: wire.verification_uri_complete,
            expires_in: wire.expires_in,
            interval: wire.interval,
        })
    }
}

impl std::fmt::Debug for DeviceLoginStartResponse {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DeviceLoginStartResponse")
            .field("device_code", &"[redacted]")
            .field("user_code", &self.user_code)
            .field("verification_uri", &self.verification_uri)
            .field("verification_uri_complete", &self.verification_uri_complete)
            .field("expires_in", &self.expires_in)
            .field("interval", &self.interval)
            .finish()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct DeviceLoginApproveRequest {
    pub user_code: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum DeviceLoginApprovalStatus {
    Approved,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct DeviceLoginApproveResponse {
    pub status: DeviceLoginApprovalStatus,
    pub user: AuthenticatedUser,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct DeviceLoginPollRequest {
    pub device_code: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
pub enum DeviceAccessTokenType {
    Bearer,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum DeviceLoginPollStatus {
    Pending,
    Approved,
    Expired,
    Denied,
    Consumed,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct DeviceLoginPollResponse {
    pub status: DeviceLoginPollStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional = nullable))]
    pub access_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional = nullable))]
    pub token_type: Option<DeviceAccessTokenType>,
}

impl std::fmt::Debug for DeviceLoginPollResponse {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DeviceLoginPollResponse")
            .field("status", &self.status)
            .field(
                "access_token",
                &self.access_token.as_ref().map(|_| "[redacted]"),
            )
            .field("token_type", &self.token_type)
            .finish()
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum LogoutStatus {
    LoggedOut,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct LogoutResponse {
    pub status: LogoutStatus,
}

pub const REPOSITORY_KEY_MIN_LEN: usize = 1;
pub const REPOSITORY_KEY_MAX_LEN: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepositoryKeyError {
    Length,
    Character,
    LeadingHyphen,
    TrailingHyphen,
}

impl std::fmt::Display for RepositoryKeyError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Length => "must contain between 1 and 64 ASCII bytes",
            Self::Character => "must contain only lowercase ASCII letters, digits, and hyphens",
            Self::LeadingHyphen => "must not start with a hyphen",
            Self::TrailingHyphen => "must not end with a hyphen",
        })
    }
}

impl std::error::Error for RepositoryKeyError {}

/// Validate one immutable Workspace-scoped Repository key.
///
/// Keys are deliberately not normalized: callers must submit the exact canonical
/// lowercase ASCII spelling so idempotency and route identity cannot alias.
pub fn validate_repository_key(value: &str) -> Result<(), RepositoryKeyError> {
    let bytes = value.as_bytes();
    if !(REPOSITORY_KEY_MIN_LEN..=REPOSITORY_KEY_MAX_LEN).contains(&bytes.len()) {
        return Err(RepositoryKeyError::Length);
    }
    if bytes[0] == b'-' {
        return Err(RepositoryKeyError::LeadingHyphen);
    }
    if bytes[bytes.len() - 1] == b'-' {
        return Err(RepositoryKeyError::TrailingHyphen);
    }
    if !bytes
        .iter()
        .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-')
    {
        return Err(RepositoryKeyError::Character);
    }
    Ok(())
}

/// Provider-neutral classification of an authoritative Repository source.
///
/// Local paths remain distinct from network Git transports so callers cannot
/// accidentally treat an unmaterialized remote as a server-local filesystem path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum RepositorySourceKind {
    LocalPath,
    File,
    Ssh,
    Https,
    /// A legacy value that could not be classified during migration. It remains
    /// inspectable but every provider operation must fail closed. Historical
    /// `http` wire values decode into this non-executable classification.
    Invalid,
}

impl RepositorySourceKind {
    pub const fn is_remote(self) -> bool {
        matches!(self, Self::Ssh | Self::Https)
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LocalPath => "local_path",
            Self::File => "file",
            Self::Ssh => "ssh",
            Self::Https => "https",
            Self::Invalid => "invalid",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "local_path" => Self::LocalPath,
            "file" => Self::File,
            "ssh" => Self::Ssh,
            "https" => Self::Https,
            "http" | "invalid" => Self::Invalid,
            _ => return None,
        })
    }
}

impl<'de> Deserialize<'de> for RepositorySourceKind {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::parse(&value).ok_or_else(|| {
            serde::de::Error::unknown_variant(
                &value,
                &["local_path", "file", "ssh", "https", "invalid"],
            )
        })
    }
}

/// Stable Repository source identity stored by Workspace authority.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
pub struct RepositorySource {
    pub kind: RepositorySourceKind,
    /// Canonical source representation. This is an absolute local path for
    /// `local_path`, and a normalized URI/remote specification otherwise.
    pub uri: String,
}

/// Browser/user intent for registering one Repository in a Workspace.
///
/// The Server parses and canonicalizes `source`; callers cannot assert a
/// transport classification or supply credential material through this DTO.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateWorkspaceRepositoryRequest {
    pub repository_key: String,
    pub source: String,
    #[serde(default)]
    pub default_ref: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
pub struct CreateWorkspaceRepositoryResponse {
    pub workspace_id: String,
    pub repository_key: String,
    pub replayed: bool,
}

impl api_macros::HttpSuccess for CreateWorkspaceRepositoryResponse {
    fn status_code(&self) -> u16 {
        if self.replayed { 200 } else { 201 }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum RepositoryObservedStatus {
    Unverified,
    Ready,
    Invalid,
}

impl RepositoryObservedStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unverified => "unverified",
            Self::Ready => "ready",
            Self::Invalid => "invalid",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "unverified" => Self::Unverified,
            "ready" => Self::Ready,
            "invalid" => Self::Invalid,
            _ => return None,
        })
    }
}

/// Public Workspace catalog item returned by `GET /api/workspaces`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct WorkspaceSummary {
    pub workspace_id: String,
    pub owner_account_id: String,
    pub display_name: String,
    pub state: String,
    pub created_at: String,
    pub updated_at: String,
}

/// Public response returned by `GET /api/workspaces`.
///
/// The transparent newtype keeps the established top-level JSON array while making the
/// complete list response a named cross-crate and generated-TypeScript authority.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
pub struct WorkspaceCatalogListResponse(pub Vec<WorkspaceSummary>);

/// Public Repository record embedded in Workspace creation responses.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct WorkspaceRepositoryRecord {
    pub workspace_id: String,
    pub repository_key: String,
    pub kind: String,
    pub provider: Option<String>,
    pub source: RepositorySource,
    pub default_ref: Option<String>,
    pub source_fingerprint: String,
    pub observed_status: RepositoryObservedStatus,
    pub observed_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

/// Initial Repository registration intent for Workspace creation.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct InitialRepositoryIntent {
    pub repository_key: String,
    pub uri: String,
    #[serde(default)]
    pub default_ref: Option<String>,
}

/// Request for atomically creating a Workspace with an optional initial Repository.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceCreateRequest {
    pub operation_key: String,
    pub display_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository: Option<InitialRepositoryIntent>,
}

/// Response returned after atomically creating a Workspace.
///
/// On replay, Workspace/config and the Repository at the originally requested key are
/// current authority, not historical snapshots. Repository is null when creation omitted
/// it or that key has since been removed/renamed; replay never recreates an asset.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct WorkspaceCreateResponse {
    pub workspace: WorkspaceSummary,
    pub repository: Option<WorkspaceRepositoryRecord>,
    pub request_fingerprint: String,
    pub replayed: bool,
}

impl api_macros::HttpSuccess for WorkspaceCreateResponse {
    fn status_code(&self) -> u16 {
        if self.replayed { 200 } else { 201 }
    }
}

/// Browser authentication configuration exposed by the scoped Workspace summary.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
pub enum WorkspaceAuthConfig {
    Passkey {
        public_urls: Vec<String>,
        cookie_name: String,
    },
}

/// Backend-authoritative permissions for the current Workspace actor.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct WorkspacePermissionSummary {
    pub manage_repositories: bool,
    pub manage_secrets: bool,
    pub manage_runtimes: bool,
    pub delete_workspace: bool,
    /// Explicit Subject deletion authority for the current authenticated actor.
    pub delete_subjects: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct WorkspaceExtensionPointState {
    pub status: String,
    pub note: String,
    pub diagnostics: Vec<Diagnostic>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct WorkspaceExtensionPoints {
    pub store: String,
    pub event_stream: WorkspaceExtensionPointState,
    pub host_worker_bridge: WorkspaceExtensionPointState,
    pub companion_console: WorkspaceExtensionPointState,
}

/// Scoped Workspace metadata and current-actor permission projection.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct WorkspaceResponse {
    pub workspace_id: String,
    pub display_name: String,
    pub record_authority: String,
    #[cfg_attr(feature = "typescript", ts(type = "number"))]
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_i64))]
    pub schema_version: i64,
    pub auth: WorkspaceAuthConfig,
    pub permissions: WorkspacePermissionSummary,
    pub extension_points: WorkspaceExtensionPoints,
}

/// Workspace display metadata exposed from the Server DB settings authority.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct WorkspaceMetadataSettingsResponse {
    pub workspace_id: String,
    pub display_name: String,
    pub created_at: String,
    pub updated_at: String,
    pub source: String,
    pub diagnostics: Vec<Diagnostic>,
}

/// Compare-and-swap update for Workspace identity display metadata.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct UpdateWorkspaceMetadataRequest {
    pub display_name: String,
    pub expected_updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct WorkspaceMetadataMutationResponse {
    pub workspace: WorkspaceMetadataSettingsResponse,
    pub diagnostics: Vec<Diagnostic>,
}

/// Lifecycle state for a Workspace-scoped Ed25519 signing identity.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceSigningIdentityState {
    PendingProvisioning,
    Active,
}

/// Public metadata for a Workspace signing identity. Private material and its
/// storage reference are deliberately not part of this wire authority.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct WorkspaceSigningIdentityPublic {
    pub workspace_id: String,
    pub key_id: String,
    pub algorithm: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub public_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub public_key_fingerprint: Option<String>,
    pub state: WorkspaceSigningIdentityState,
    pub created_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub provisioned_at: Option<String>,
}

/// Copyable public trust bundle consumed by future Runtime enrollment work.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct WorkspacePublicIdentityBundle {
    pub workspace_id: String,
    pub backend_url: String,
    pub key_id: String,
    pub algorithm: String,
    pub public_key: String,
    pub public_key_fingerprint: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct WorkspaceSigningIdentityResponse {
    pub identity: WorkspaceSigningIdentityPublic,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub public_bundle: Option<WorkspacePublicIdentityBundle>,
}

/// Source content kinds accepted by the Workspace configuration tree.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum ConfigContentType {
    Decodal,
    Text,
}

/// One source entry in the Workspace configuration tree.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct ConfigEntry {
    pub path: String,
    pub content_type: ConfigContentType,
    pub content: String,
    pub content_digest: String,
}

/// Immutable Workspace configuration tree snapshot.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct ConfigTreeSnapshot {
    pub digest: String,
    pub entries: BTreeMap<String, ConfigEntry>,
}

/// Base-relative change applied by a Workspace configuration commit.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ConfigTreeChange {
    Create {
        path: String,
        content_type: ConfigContentType,
        content: String,
    },
    Update {
        path: String,
        expected_digest: String,
        content: String,
    },
    Rename {
        from: String,
        to: String,
        expected_digest: String,
    },
    Delete {
        path: String,
        expected_digest: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ConfigProjectionValidator {
    StaticTemplateCatalog {
        namespace: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        key_aliases: BTreeMap<String, String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct ConfigSchemaContribution {
    pub provider_id: String,
    pub namespace: String,
    pub version: String,
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub projection_validator: Option<ConfigProjectionValidator>,
    /// Completion-only shape for partial values; never materialized as defaults.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub authoring_source: Option<String>,
    pub source_digest: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct WorkspaceConfigSchemaBundle {
    pub contributions: Vec<ConfigSchemaContribution>,
    pub source: String,
    pub fingerprint: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct ToolchainContract {
    pub contract_version: u32,
    pub decodal_version: String,
    pub schema_version: u32,
    pub entrypoints: Vec<String>,
    pub import_policy_version: u32,
    pub schema_bundle: WorkspaceConfigSchemaBundle,
    pub fingerprint: String,
}

/// Workspace configuration tree plus the exact evaluation contract that produced it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct WorkspaceConfigTreeResponse {
    pub snapshot: ConfigTreeSnapshot,
    pub contract: ToolchainContract,
    pub projection_digest: String,
}

/// Compare-and-swap request for applying a complete set of source-tree changes.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct ConfigCommitRequest {
    pub base_digest: String,
    pub changes: Vec<ConfigTreeChange>,
    pub entrypoints: Vec<String>,
}

/// Effective Prompt catalog projected from one immutable Workspace config tree.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkspacePromptProjection {
    pub workspace_id: String,
    pub source_digest: String,
    pub projection_digest: String,
    pub schema_fingerprint: String,
    pub toolchain_fingerprint: String,
    pub catalog: EffectivePromptCatalog,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EffectivePromptCatalog {
    pub templates: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source_digest: String,
    pub schema_fingerprint: String,
    pub toolchain_fingerprint: String,
    pub catalog_digest: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum FlowSourceKind {
    Builtin,
    Workspace,
}

/// Current source record for one Workspace-authored Flow.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct FlowSourceRecord {
    pub workspace_id: String,
    pub flow_id: String,
    pub source_kind: FlowSourceKind,
    pub name: String,
    pub path: String,
    pub content: String,
    pub content_digest: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(transparent)]
pub struct FlowSourceListResponse(pub Vec<FlowSourceRecord>);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct PutFlowRequest {
    pub path: String,
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct FlowSourceResolveRequest {
    pub selector: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct CompiledFlowTransition {
    pub id: String,
    pub target: String,
    pub condition: String,
    pub synthetic: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct CompiledFlowState {
    pub id: String,
    pub instructions: String,
    pub terminal: bool,
    pub transitions: Vec<CompiledFlowTransition>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct CompiledFlowDefinition {
    pub schema_version: u32,
    pub name: String,
    pub initial: String,
    pub states: BTreeMap<String, CompiledFlowState>,
    pub content_digest: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct ResolvedFlowSource {
    pub selector: String,
    pub workspace_id: String,
    pub flow_id: String,
    pub content_digest: String,
    pub definition: CompiledFlowDefinition,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MemoryConsolidateStagingRequest {
    #[serde(default)]
    pub force: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MemoryConsolidationResponse {
    pub status: String,
    pub summary: String,
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_usize))]
    pub candidate_count: usize,
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_u64))]
    pub total_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SubjektivSubjectState {
    Active,
    /// Saved compatibility only; not a current lifecycle operation.
    #[serde(rename = "retired")]
    LegacyRetired,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivSubjectDeleteRequest {
    /// Stable identity retained for every retry, including unknown outcomes.
    pub operation_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivSubjectDeleteResponse {
    pub subject_id: String,
    pub operation_id: String,
    /// False confirms the deletion fence, not external stop or erasure completion.
    pub completed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivSubjectCreateRequest {
    /// Stable across exact retries; changed input with the same ID conflicts.
    pub operation_id: String,
    pub role: String,
    #[serde(default)]
    pub behavior_md: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivSubjectBehaviorUpdateRequest {
    /// Exact previously observed user-managed behavior document.
    pub expected_behavior_md: String,
    pub behavior_md: String,
}

pub const SUBJEKTIV_BROWSER_MAX_LIST_LIMIT: usize = 100;
pub const SUBJEKTIV_MAX_BEHAVIOR_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivSubjectListQuery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 100))]
    pub limit: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivSubjectListResponse {
    #[schemars(range(min = 1, max = 100))]
    pub limit: usize,
    pub items: Vec<SubjektivSubjectResponse>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    pub has_more: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivSubjectResponse {
    pub id: String,
    pub role: String,
    pub behavior_md: String,
    pub state: SubjektivSubjectState,
    pub memory_fingerprint: String,
    pub created_at: String,
    pub updated_at: String,
    /// Current owner remains present even when its Runtime cannot be observed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_body: Option<SubjectBodyRef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub current_worker_diagnostics: Vec<Diagnostic>,
    /// Available launch metadata, not evidence of absence when observation failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_worker: Option<WorkerLaunchWorkerSummary>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SubjektivResidentSurfaceAvailability {
    Ungenerated,
    Stale,
    Failed,
    Ready,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivResidentSurfaceSnapshot {
    pub snapshot_id: String,
    pub body_md: String,
    #[serde(default)]
    pub memory_refs: Vec<SubjektivMemoryChangeRef>,
    pub built_from_memory_fingerprint: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivResidentSurfaceResponse {
    pub subject_id: String,
    pub availability: SubjektivResidentSurfaceAvailability,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<SubjektivResidentSurfaceSnapshot>,
}

fn serialize_optional_query_enum_list<T, S>(
    value: &Option<Vec<T>>,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    T: Serialize,
    S: serde::Serializer,
{
    let Some(items) = value else {
        return serializer.serialize_none();
    };
    let mut encoded = Vec::with_capacity(items.len());
    for item in items {
        match serde_json::to_value(item).map_err(serde::ser::Error::custom)? {
            serde_json::Value::String(value) => encoded.push(value),
            _ => {
                return Err(serde::ser::Error::custom(
                    "query-list values must serialize as strings",
                ));
            }
        }
    }
    serializer.serialize_some(&encoded.join(","))
}

fn deserialize_optional_query_enum_list<'de, T, D>(
    deserializer: D,
) -> Result<Option<Vec<T>>, D::Error>
where
    T: serde::de::DeserializeOwned,
    D: serde::Deserializer<'de>,
{
    let Some(encoded) = Option::<String>::deserialize(deserializer)? else {
        return Ok(None);
    };
    encoded
        .split(',')
        .map(|value| {
            serde_json::from_value(serde_json::Value::String(value.to_string()))
                .map_err(serde::de::Error::custom)
        })
        .collect::<Result<Vec<_>, _>>()
        .map(Some)
}

/// Browser GET query for committed subject Memory. Enum lists use a bounded,
/// comma-separated scalar representation so URL-form encoding stays portable.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivMemoryListQuery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_optional_query_enum_list",
        deserialize_with = "deserialize_optional_query_enum_list"
    )]
    pub kinds: Option<Vec<memory::extract::CandidateKind>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_optional_query_enum_list",
        deserialize_with = "deserialize_optional_query_enum_list"
    )]
    pub states: Option<Vec<SubjektivMemoryState>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 100))]
    pub limit: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

impl From<SubjektivMemoryListQuery> for SubjektivMemoryQueryRequest {
    fn from(value: SubjektivMemoryListQuery) -> Self {
        Self {
            query: value.query,
            kinds: value.kinds,
            states: value.states,
            limit: value.limit,
            cursor: value.cursor,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivMemoryDetailQuery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub change_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_usize))]
    pub offset: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_usize))]
    pub byte_offset: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 1000))]
    pub limit: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_cursor: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivMemoryChangesQuery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 100))]
    pub limit: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivStageCandidateRequest {
    /// Committed parent Session identity captured by the Worker host.
    pub session_id: String,
    pub operation: memory::subject::MemoryStageCandidateOperation,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivStageCandidateResponse {
    pub staging_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivRecordSessionRequest {
    pub session_id: String,
    /// Creation is allowed only while finalizing a newly generated Session or
    /// recovering that exact lifecycle's durable incomplete state. Restoring a
    /// legacy Session uses verification-only mode so current ownership cannot
    /// invent historical attribution.
    pub create_if_missing: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivRecordSessionResponse {
    pub subject_id: String,
    pub session_id: String,
}

/// Model-visible storage selector for subject-attributed Sessions. Runtime,
/// Worker, archive and filesystem identities remain Host-bound.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SubjektivSessionStorageFilter {
    All,
    Retained,
    Archived,
}

impl Default for SubjektivSessionStorageFilter {
    fn default() -> Self {
        Self::All
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SubjektivSessionStorage {
    Retained,
    Archived,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SubjektivSessionAvailability {
    Available,
    Unchecked,
    Unavailable,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivSessionListRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default)]
    pub storage: SubjektivSessionStorageFilter,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 100))]
    pub limit: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SubjektivSessionEntryKind {
    User,
    Assistant,
    Tool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SubjektivSessionToolPart {
    Input,
    Output,
    Both,
}

impl Default for SubjektivSessionToolPart {
    fn default() -> Self {
        Self::Both
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivSessionSearchRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<SubjektivSessionEntryKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    #[serde(default)]
    pub tool_part: SubjektivSessionToolPart,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 100))]
    pub limit: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SubjektivSessionReadMode {
    Compact,
    Full,
}

impl Default for SubjektivSessionReadMode {
    fn default() -> Self {
        Self::Compact
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivSessionReadRequest {
    pub session_id: String,
    pub segment_id: String,
    pub entry_ref: String,
    #[serde(default)]
    pub mode: SubjektivSessionReadMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "operation", content = "input", rename_all = "snake_case")]
pub enum SubjektivSessionBackendOperation {
    List(SubjektivSessionListRequest),
    Search(SubjektivSessionSearchRequest),
    Read(SubjektivSessionReadRequest),
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivSessionBackendRequest {
    pub operation: SubjektivSessionBackendOperation,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivSessionListItem {
    pub session_id: String,
    /// Host attribution time. This is not represented as experience time.
    pub attributed_at: String,
    pub storage: SubjektivSessionStorage,
    pub availability: SubjektivSessionAvailability,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivSessionListResponse {
    pub items: Vec<SubjektivSessionListItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    pub has_more: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SubjektivSessionLineageKind {
    Root,
    Fork,
    Compact,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivSessionLineage {
    pub kind: SubjektivSessionLineageKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_segment_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at_turn_index: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivSessionSearchItem {
    pub session_id: String,
    pub segment_id: String,
    pub entry_ref: String,
    pub kind: SubjektivSessionEntryKind,
    pub origin: protocol::SessionEntryProvenance,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_part: Option<SubjektivSessionToolPart>,
    pub snippet: String,
    pub snippet_truncated: bool,
    pub lineage: SubjektivSessionLineage,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SubjektivSessionCoverage {
    Complete,
    Partial,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SubjektivSessionDiagnosticCode {
    InvalidInput,
    SubjectUnavailable,
    StaleCursor,
    NotFoundOrNotAuthorized,
    RetentionMissing,
    RetentionExpired,
    ArchiveIncomplete,
    CorruptLog,
    RuntimeUnavailable,
    MigrationRequired,
    ResourceLimit,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivSessionIssue {
    pub session_id: String,
    pub code: SubjektivSessionDiagnosticCode,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivSessionSearchResponse {
    pub items: Vec<SubjektivSessionSearchItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    pub has_more: bool,
    pub coverage: SubjektivSessionCoverage,
    pub issues: Vec<SubjektivSessionIssue>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivSessionReadResponse {
    pub session_id: String,
    pub segment_id: String,
    pub entry_ref: String,
    pub kind: SubjektivSessionEntryKind,
    pub origin: protocol::SessionEntryProvenance,
    pub lineage: SubjektivSessionLineage,
    pub mode: SubjektivSessionReadMode,
    pub content: String,
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    pub has_more: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivSessionErrorResponse {
    pub code: SubjektivSessionDiagnosticCode,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "result", content = "data", rename_all = "snake_case")]
pub enum SubjektivSessionBackendResult {
    List(SubjektivSessionListResponse),
    Search(SubjektivSessionSearchResponse),
    Read(SubjektivSessionReadResponse),
}

/// Expected discovery/read failures remain typed model-visible data instead of
/// being collapsed into an empty success or an unstructured transport error.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum SubjektivSessionBackendResponse {
    Ok {
        result: SubjektivSessionBackendResult,
    },
    Error {
        error: SubjektivSessionErrorResponse,
    },
}

/// Maximum serialized model-facing JSON content for every subject Session tool.
pub const SUBJEKTIV_SESSION_MAX_TOOL_CONTENT_BYTES: usize = 56 * 1024;
pub const SUBJEKTIV_SESSION_MAX_READ_CONTENT_BYTES: usize = 16 * 1024;
pub const SUBJEKTIV_SESSION_MAX_SNIPPET_BYTES: usize = 512;

/// Current lifecycle state of one confirmed subject Memory change.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SubjektivMemoryState {
    Active,
    Resolved,
    Retracted,
}

/// Requested state/change semantics for a staging-only change proposal.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SubjektivMemoryChangeIntent {
    Revise,
    Resolve,
    Retract,
    Reopen,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivMemoryChangeRef {
    pub memory_id: String,
    pub change_id: String,
}

/// Typed metadata retained with a change proposal candidate for T-670.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivMemoryChangeProposal {
    pub memory_id: String,
    pub expected_change_id: String,
    pub intent: SubjektivMemoryChangeIntent,
    pub change_reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivMemoryProposalTarget {
    pub memory_id: String,
    pub expected_change_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivMemoryQueryRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kinds: Option<Vec<memory::extract::CandidateKind>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub states: Option<Vec<SubjektivMemoryState>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 100))]
    pub limit: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivMemoryReadRequest {
    pub memory_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub change_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_usize))]
    pub offset: Option<usize>,
    /// UTF-8 byte offset within `offset`'s line. Used only for continuation of
    /// one line that exceeds the response byte budget.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_usize))]
    pub byte_offset: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 1000))]
    pub limit: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_cursor: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivMemoryListChangesRequest {
    pub memory_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 100))]
    pub limit: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivMemoryValidateProposalRequest {
    pub memory_id: String,
    pub expected_change_id: String,
    pub intent: SubjektivMemoryChangeIntent,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivMemoryReceiptStatusRequest {
    pub receipt_id: String,
}

/// Host-resolved staging input. Subject scope and evidence origin are never
/// accepted from model-visible tool arguments.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivMemoryStageExplicitRequest {
    pub receipt_id: String,
    pub session_id: String,
    pub kind: memory::extract::CandidateKind,
    pub claim: String,
    pub why_useful: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub staleness: Option<String>,
    #[serde(default)]
    pub evidence: Vec<memory::extract::StagingEvidence>,
    #[serde(default)]
    pub source_refs: Vec<memory::schema::SourceEvidenceRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposal: Option<SubjektivMemoryChangeProposal>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivMemoryCandidateListRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 100))]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivMemoryCandidateReadRequest {
    pub candidate_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivMemoryChangeProposalMetadata {
    pub memory_id: String,
    pub expected_change_id: String,
    pub intent: SubjektivMemoryChangeIntent,
    pub change_reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivMemoryCandidate {
    pub candidate_id: String,
    pub kind: memory::extract::CandidateKind,
    pub claim: String,
    pub why_useful: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub staleness: Option<String>,
    pub source: memory::schema::SourceRef,
    #[serde(default)]
    pub evidence: Vec<memory::extract::StagingEvidence>,
    #[serde(default)]
    pub source_refs: Vec<memory::schema::SourceEvidenceRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub change_proposal: Option<SubjektivMemoryChangeProposalMetadata>,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivMemoryCandidateSummary {
    pub candidate_id: String,
    pub kind: memory::extract::CandidateKind,
    pub claim: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub change_proposal: Option<SubjektivMemoryChangeProposalMetadata>,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivMemoryCandidateListResponse {
    pub items: Vec<SubjektivMemoryCandidateSummary>,
    pub has_more: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SubjektivMemoryApplyTarget {
    Create,
    Revise {
        memory_id: String,
        expected_change_id: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivMemoryDraft {
    pub kind: memory::extract::CandidateKind,
    pub state: SubjektivMemoryState,
    pub claim: String,
    pub body_md: String,
    pub why_useful: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub staleness: Option<String>,
    #[serde(default)]
    pub derived_from: Vec<SubjektivMemoryChangeRef>,
    pub change_reason: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SubjektivMemoryCandidateCloseAction {
    Discarded,
    Invalid,
    Duplicate,
    AlreadyCovered,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SubjektivMemoryCandidateDecision {
    Apply {
        target: SubjektivMemoryApplyTarget,
        memory: SubjektivMemoryDraft,
    },
    Close {
        action: SubjektivMemoryCandidateCloseAction,
        #[serde(default)]
        affected_memory: Vec<SubjektivMemoryChangeRef>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivMemoryCandidateDecisionRequest {
    pub request_id: String,
    pub candidate_id: String,
    pub reason: String,
    pub decision: SubjektivMemoryCandidateDecision,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SubjektivMemoryAffectedOperation {
    Create,
    Revise,
    Reference,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivMemoryAffectedRef {
    pub memory_id: String,
    pub change_id: String,
    pub operation: SubjektivMemoryAffectedOperation,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SubjektivMemoryCandidateResolutionAction {
    Applied,
    Discarded,
    Invalid,
    Duplicate,
    AlreadyCovered,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivMemoryCandidateDecisionResponse {
    pub request_id: String,
    pub candidate_id: String,
    pub action: SubjektivMemoryCandidateResolutionAction,
    pub reason: String,
    #[serde(default)]
    pub affected_memory: Vec<SubjektivMemoryAffectedRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory: Option<SubjektivMemoryChangeRef>,
    pub memory_fingerprint: String,
    pub surface_dirty: bool,
}

/// One bounded current Memory supplied to the surface editor. The Backend
/// selects these records deterministically; callers cannot name arbitrary
/// Memory changes or broaden the generation input.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivSurfaceMaterial {
    pub memory_id: String,
    pub change_id: String,
    pub kind: memory::extract::CandidateKind,
    pub body_md: String,
    pub why_useful: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub staleness: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivSurfacePrepareRequest {}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivSurfacePrepareResponse {
    pub generation_id: String,
    /// Existing ready surface at this exact store change_id, if no rebuild is needed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_snapshot_id: Option<String>,
    pub memory_fingerprint: String,
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_usize))]
    pub active_memory_count: usize,
    pub materials: Vec<SubjektivSurfaceMaterial>,
    #[schemars(range(min = 1, max = 9_007_199_254_740_991_usize))]
    pub body_token_budget: usize,
    #[schemars(range(min = 1, max = 9_007_199_254_740_991_usize))]
    pub input_token_budget: usize,
    #[schemars(range(min = 1, max = 9_007_199_254_740_991_usize))]
    pub per_kind_limit: usize,
    #[schemars(range(min = 1, max = 9_007_199_254_740_991_usize))]
    pub total_material_limit: usize,
}

/// One model-edited Markdown point and its exact confirmed-Memory support.
/// Existence and scope are mechanically validated; semantic correctness is
/// deliberately not claimed by that validation.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivSurfacePoint {
    pub body_md: String,
    pub memory_refs: Vec<SubjektivMemoryChangeRef>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivSurfacePublishRequest {
    pub generation_id: String,
    pub points: Vec<SubjektivSurfacePoint>,
}

/// Maximum UTF-8 bytes in a restricted Resident context failure diagnostic.
pub const SUBJEKTIV_SURFACE_FAILURE_DETAIL_MAX_BYTES: usize = 8 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivSurfaceFailureRequest {
    pub generation_id: String,
    pub reason_code: String,
    /// Restricted diagnostic, not surface text. Do not include prompts, Memory
    /// materials, model output, or credentials. Bounded by
    /// SUBJEKTIV_SURFACE_FAILURE_DETAIL_MAX_BYTES UTF-8 bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivSurfacePublishResponse {
    pub snapshot_id: String,
    pub built_from_memory_fingerprint: String,
    pub empty: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivSurfaceFailureResponse {
    pub memory_fingerprint: String,
    pub status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivResidentContextOutput {
    /// Exact user-managed document. Empty means explicitly unset.
    pub behavior_md: String,
    /// Independently-fresh generated Memory projection.
    pub memory_surface: memory::subject::MemoryResidentSummaryOutput,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "operation", content = "input", rename_all = "snake_case")]
pub enum SubjektivMemoryBackendOperation {
    ResidentSummary(memory::subject::MemoryResidentSummaryOperation),
    ResidentContext(memory::subject::MemoryResidentSummaryOperation),
    Query(SubjektivMemoryQueryRequest),
    Read(SubjektivMemoryReadRequest),
    ListChanges(SubjektivMemoryListChangesRequest),
    ValidateProposal(SubjektivMemoryValidateProposalRequest),
    ReceiptStatus(SubjektivMemoryReceiptStatusRequest),
    StageExplicit(SubjektivMemoryStageExplicitRequest),
    ListCandidates(SubjektivMemoryCandidateListRequest),
    ReadCandidate(SubjektivMemoryCandidateReadRequest),
    DecideCandidate(SubjektivMemoryCandidateDecisionRequest),
    PrepareSurface(SubjektivSurfacePrepareRequest),
    PublishSurface(SubjektivSurfacePublishRequest),
    FailSurface(SubjektivSurfaceFailureRequest),
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivMemoryBackendRequest {
    pub operation: SubjektivMemoryBackendOperation,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivMemoryQueryItem {
    pub id: String,
    pub change_id: String,
    pub kind: memory::extract::CandidateKind,
    pub state: SubjektivMemoryState,
    pub claim: String,
    pub excerpt: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivMemoryQueryResponse {
    pub items: Vec<SubjektivMemoryQueryItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    pub has_more: bool,
}

/// Maximum pretty-serialized model-visible content for one subject Memory read.
/// This stays below the Worker's generic 64 KiB tool-content ceiling so the
/// result remains valid JSON with explicit continuation coordinates.
pub const SUBJEKTIV_MEMORY_READ_MAX_TOOL_CONTENT_BYTES: usize = 56 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivMemoryEvidenceCandidate {
    pub candidate_id: String,
    pub evidence: Vec<memory::extract::StagingEvidence>,
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_usize))]
    pub evidence_total: usize,
    pub evidence_truncated: bool,
    pub source_refs: Vec<memory::schema::SourceEvidenceRef>,
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_usize))]
    pub source_refs_total: usize,
    pub source_refs_truncated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivMemoryReadResponse {
    pub memory_id: String,
    pub change_id: String,
    pub current_change_id: String,
    pub kind: memory::extract::CandidateKind,
    pub state: SubjektivMemoryState,
    pub claim: String,
    /// A line-bounded slice, never an implicit full-document claim.
    pub body_md: String,
    pub why_useful: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub staleness: Option<String>,
    pub change_reason: String,
    pub created_at: String,
    pub updated_at: String,
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_usize))]
    pub body_offset: usize,
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_usize))]
    pub body_byte_offset: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_usize))]
    pub body_next_offset: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_usize))]
    pub body_next_byte_offset: Option<usize>,
    pub body_truncated: bool,
    /// Candidate ids on this evidence page. A compatible historical candidate
    /// may repeat across pages while its nested anchors advance through the same
    /// evidence cursor. Corresponding bounded anchors retain the same order in
    /// `source_candidates`.
    pub source_candidate_ids: Vec<String>,
    pub source_candidates: Vec<SubjektivMemoryEvidenceCandidate>,
    /// Derivation references on this evidence page.
    pub derived_from: Vec<SubjektivMemoryChangeRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_next_cursor: Option<String>,
    pub evidence_has_more: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivMemoryChangeItem {
    pub change_id: String,
    pub kind: memory::extract::CandidateKind,
    pub state: SubjektivMemoryState,
    pub claim: String,
    pub change_reason: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivMemoryListChangesResponse {
    pub memory_id: String,
    pub current_change_id: String,
    pub items: Vec<SubjektivMemoryChangeItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    pub has_more: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivMemoryProposalValidationResponse {
    pub memory_id: String,
    pub current_change_id: String,
    pub kind: memory::extract::CandidateKind,
    pub state: SubjektivMemoryState,
    pub intent: SubjektivMemoryChangeIntent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SubjektivMemoryReceiptStatus {
    PendingCommit,
    Staged,
    Missing,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivMemoryReceiptStatusResponse {
    pub receipt_id: String,
    pub status: SubjektivMemoryReceiptStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjektivMemoryStageExplicitResponse {
    pub candidate_id: String,
    pub receipt_id: String,
    pub status: SubjektivMemoryReceiptStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<SubjektivMemoryProposalTarget>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intent: Option<SubjektivMemoryChangeIntent>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "result", content = "data", rename_all = "snake_case")]
pub enum SubjektivMemoryBackendResponse {
    ResidentSummary(memory::subject::MemoryResidentSummaryOutput),
    ResidentContext(SubjektivResidentContextOutput),
    Query(SubjektivMemoryQueryResponse),
    Read(SubjektivMemoryReadResponse),
    ListChanges(SubjektivMemoryListChangesResponse),
    ProposalValidated(SubjektivMemoryProposalValidationResponse),
    ReceiptStatus(SubjektivMemoryReceiptStatusResponse),
    Staged(SubjektivMemoryStageExplicitResponse),
    Candidates(SubjektivMemoryCandidateListResponse),
    Candidate(SubjektivMemoryCandidate),
    CandidateDecided(SubjektivMemoryCandidateDecisionResponse),
    SurfacePrepared(SubjektivSurfacePrepareResponse),
    SurfacePublished(SubjektivSurfacePublishResponse),
    SurfaceFailed(SubjektivSurfaceFailureResponse),
}

pub const WORKSPACE_DELETION_MAX_OPERATION_ID_BYTES: usize = 128;
pub const WORKSPACE_DELETION_MAX_UPDATED_AT_BYTES: usize = 128;
pub const WORKSPACE_DELETION_MAX_CONFIRMATION_BYTES: usize = 256;
pub const WORKSPACE_DELETION_MAX_BLOCKERS: usize = 1024;
pub const WORKSPACE_DELETION_MAX_CHILD_OPERATION_IDS: usize = 4096;
pub const WORKSPACE_DELETION_MAX_RESOURCE_VALUE_BYTES: usize = 128;
pub const WORKSPACE_DELETION_MAX_BLOCKER_MESSAGE_BYTES: usize = 512;

fn deserialize_workspace_deletion_operation_id<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = String::deserialize(deserializer)?;
    if value.len() > WORKSPACE_DELETION_MAX_OPERATION_ID_BYTES {
        return Err(serde::de::Error::custom(
            "Workspace deletion operation_id is too long",
        ));
    }
    Ok(value)
}

fn deserialize_workspace_deletion_updated_at<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = String::deserialize(deserializer)?;
    if value.len() > WORKSPACE_DELETION_MAX_UPDATED_AT_BYTES {
        return Err(serde::de::Error::custom(
            "Workspace deletion update timestamp is too long",
        ));
    }
    Ok(value)
}

fn deserialize_workspace_deletion_confirmation<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = String::deserialize(deserializer)?;
    if value.len() > WORKSPACE_DELETION_MAX_CONFIRMATION_BYTES {
        return Err(serde::de::Error::custom(
            "Workspace deletion confirmation is too long",
        ));
    }
    Ok(value)
}

fn deserialize_workspace_deletion_resource_value<'de, D>(
    deserializer: D,
) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<String>::deserialize(deserializer)?;
    if value
        .as_ref()
        .is_some_and(|value| value.len() > WORKSPACE_DELETION_MAX_RESOURCE_VALUE_BYTES)
    {
        return Err(serde::de::Error::custom(
            "Workspace deletion resource value is too long",
        ));
    }
    Ok(value)
}

fn deserialize_workspace_deletion_blocker_message<'de, D>(
    deserializer: D,
) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = String::deserialize(deserializer)?;
    if value.len() > WORKSPACE_DELETION_MAX_BLOCKER_MESSAGE_BYTES {
        return Err(serde::de::Error::custom(
            "Workspace deletion blocker message is too long",
        ));
    }
    Ok(value)
}

fn deserialize_workspace_deletion_blockers<'de, D>(
    deserializer: D,
) -> Result<Vec<WorkspaceDeletionBlocker>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Vec::<WorkspaceDeletionBlocker>::deserialize(deserializer)?;
    if value.len() > WORKSPACE_DELETION_MAX_BLOCKERS {
        return Err(serde::de::Error::custom(
            "too many Workspace deletion blockers",
        ));
    }
    Ok(value)
}

fn deserialize_workspace_deletion_child_operation_ids<'de, D>(
    deserializer: D,
) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Vec::<String>::deserialize(deserializer)?;
    if value.len() > WORKSPACE_DELETION_MAX_CHILD_OPERATION_IDS {
        return Err(serde::de::Error::custom(
            "too many Workspace deletion child operations",
        ));
    }
    if value
        .iter()
        .any(|operation_id| operation_id.len() > WORKSPACE_DELETION_MAX_OPERATION_ID_BYTES)
    {
        return Err(serde::de::Error::custom(
            "Workspace deletion child operation_id is too long",
        ));
    }
    Ok(value)
}

/// Lifecycle state for one durable Workspace deletion operation.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceDeletionState {
    Queued,
    Running,
    Blocked,
    Failed,
    Succeeded,
}

/// Stable category explaining why Workspace deletion cannot currently advance.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceDeletionBlockerKind {
    LastAccessibleWorkspace,
    DirtyWorkdir,
    WorkerRemovalBlocked,
    WorkdirRemovalBlocked,
    RetentionHold,
    CleanupUnavailable,
}

/// One bounded, user-actionable blocker returned by preflight or execution.
#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct WorkspaceDeletionBlocker {
    pub kind: WorkspaceDeletionBlockerKind,
    pub resource_kind: Option<String>,
    pub resource_key: Option<String>,
    pub message: String,
}

/// Workspace-owned resources summarized before destructive confirmation.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct WorkspaceDeletionResourceCounts {
    #[cfg_attr(feature = "typescript", ts(type = "number"))]
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_u64))]
    pub workers: u64,
    #[cfg_attr(feature = "typescript", ts(type = "number"))]
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_u64))]
    pub workdirs: u64,
    #[cfg_attr(feature = "typescript", ts(type = "number"))]
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_u64))]
    pub repositories: u64,
    #[cfg_attr(feature = "typescript", ts(type = "number"))]
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_u64))]
    pub runtime_bindings: u64,
    #[cfg_attr(feature = "typescript", ts(type = "number"))]
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_u64))]
    pub secrets: u64,
    #[cfg_attr(feature = "typescript", ts(type = "number"))]
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_u64))]
    pub artifacts: u64,
}

/// Owner-only impact preview for deleting one Workspace.
#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct WorkspaceDeletionPreflightResponse {
    pub workspace_id: String,
    pub display_name: String,
    /// Observed Workspace metadata update timestamp used as a CAS fence.
    pub expected_workspace_updated_at: String,
    pub can_delete: bool,
    pub resources: WorkspaceDeletionResourceCounts,
    pub blockers: Vec<WorkspaceDeletionBlocker>,
}

/// Idempotent request to start or resume Workspace deletion.
#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct WorkspaceDeletionRequest {
    pub operation_id: String,
    pub expected_workspace_updated_at: String,
    pub confirmation: String,
}

/// Durable deletion operation projection used by request responses and polling.
#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct WorkspaceDeletionOperationResponse {
    pub operation_id: String,
    pub workspace_id: String,
    pub display_name: String,
    pub state: WorkspaceDeletionState,
    pub resources: WorkspaceDeletionResourceCounts,
    pub child_operation_ids: Vec<String>,
    pub blockers: Vec<WorkspaceDeletionBlocker>,
    pub failure_category: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub completed_at: Option<String>,
}

impl api_macros::HttpSuccess for WorkspaceDeletionOperationResponse {
    fn status_code(&self) -> u16 {
        if self.state == WorkspaceDeletionState::Succeeded {
            200
        } else {
            202
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkspaceDeletionBlockerWire {
    kind: WorkspaceDeletionBlockerKind,
    #[serde(deserialize_with = "deserialize_workspace_deletion_resource_value")]
    resource_kind: Option<String>,
    #[serde(deserialize_with = "deserialize_workspace_deletion_resource_value")]
    resource_key: Option<String>,
    #[serde(deserialize_with = "deserialize_workspace_deletion_blocker_message")]
    message: String,
}

impl<'de> Deserialize<'de> for WorkspaceDeletionBlocker {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let wire = WorkspaceDeletionBlockerWire::deserialize(deserializer)?;
        Ok(Self {
            kind: wire.kind,
            resource_kind: wire.resource_kind,
            resource_key: wire.resource_key,
            message: wire.message,
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkspaceDeletionPreflightResponseWire {
    workspace_id: String,
    display_name: String,
    #[serde(deserialize_with = "deserialize_workspace_deletion_updated_at")]
    expected_workspace_updated_at: String,
    can_delete: bool,
    resources: WorkspaceDeletionResourceCounts,
    #[serde(deserialize_with = "deserialize_workspace_deletion_blockers")]
    blockers: Vec<WorkspaceDeletionBlocker>,
}

impl<'de> Deserialize<'de> for WorkspaceDeletionPreflightResponse {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let wire = WorkspaceDeletionPreflightResponseWire::deserialize(deserializer)?;
        Ok(Self {
            workspace_id: wire.workspace_id,
            display_name: wire.display_name,
            expected_workspace_updated_at: wire.expected_workspace_updated_at,
            can_delete: wire.can_delete,
            resources: wire.resources,
            blockers: wire.blockers,
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkspaceDeletionRequestWire {
    #[serde(deserialize_with = "deserialize_workspace_deletion_operation_id")]
    operation_id: String,
    #[serde(deserialize_with = "deserialize_workspace_deletion_updated_at")]
    expected_workspace_updated_at: String,
    #[serde(deserialize_with = "deserialize_workspace_deletion_confirmation")]
    confirmation: String,
}

impl<'de> Deserialize<'de> for WorkspaceDeletionRequest {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let wire = WorkspaceDeletionRequestWire::deserialize(deserializer)?;
        Ok(Self {
            operation_id: wire.operation_id,
            expected_workspace_updated_at: wire.expected_workspace_updated_at,
            confirmation: wire.confirmation,
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkspaceDeletionOperationResponseWire {
    #[serde(deserialize_with = "deserialize_workspace_deletion_operation_id")]
    operation_id: String,
    workspace_id: String,
    display_name: String,
    state: WorkspaceDeletionState,
    resources: WorkspaceDeletionResourceCounts,
    #[serde(deserialize_with = "deserialize_workspace_deletion_child_operation_ids")]
    child_operation_ids: Vec<String>,
    #[serde(deserialize_with = "deserialize_workspace_deletion_blockers")]
    blockers: Vec<WorkspaceDeletionBlocker>,
    failure_category: Option<String>,
    created_at: String,
    updated_at: String,
    completed_at: Option<String>,
}

impl<'de> Deserialize<'de> for WorkspaceDeletionOperationResponse {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let wire = WorkspaceDeletionOperationResponseWire::deserialize(deserializer)?;
        Ok(Self {
            operation_id: wire.operation_id,
            workspace_id: wire.workspace_id,
            display_name: wire.display_name,
            state: wire.state,
            resources: wire.resources,
            child_operation_ids: wire.child_operation_ids,
            blockers: wire.blockers,
            failure_category: wire.failure_category,
            created_at: wire.created_at,
            updated_at: wire.updated_at,
            completed_at: wire.completed_at,
        })
    }
}

/// Read-only Profile catalog projected from one active Workspace config tree.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(optional_fields = nullable))]
#[serde(deny_unknown_fields)]
pub struct ProfileSettingsResponse {
    pub workspace_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub projection_digest: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_profile: Option<String>,
    pub profiles: Vec<WorkspaceProfileSummary>,
    pub sources: Vec<WorkspaceProfileSourceSummary>,
    pub diagnostics: Vec<Diagnostic>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(optional_fields = nullable))]
#[serde(deny_unknown_fields)]
pub struct WorkspaceProfileSummary {
    pub profile_id: String,
    pub selector: String,
    pub label: String,
    pub source_kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile_source_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub editable: bool,
    pub is_default: bool,
    pub diagnostics: Vec<Diagnostic>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct WorkspaceProfileSourceSummary {
    pub profile_source_id: String,
    pub display_path: String,
    pub kind: String,
    pub content_type: String,
    pub content_digest: String,
    pub provenance: WorkspaceProfileSourceProvenance,
    pub editable: bool,
    #[cfg_attr(feature = "typescript", ts(type = "number"))]
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_u64))]
    pub size_bytes: u64,
    pub diagnostics: Vec<Diagnostic>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceProfileSourceProvenance {
    ProjectProfileSourceTree,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct RepositoryDiagnostic {
    pub severity: String,
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct GitRemoteSummary {
    pub name: String,
    pub fetch_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct GitRepositorySummary {
    pub status: String,
    pub head: Option<String>,
    pub branch: Option<String>,
    pub dirty: bool,
    pub remotes: Vec<GitRemoteSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct RepositorySummary {
    pub repository_key: String,
    pub kind: String,
    pub provider: String,
    pub source: RepositorySource,
    pub source_fingerprint: String,
    pub observed_status: RepositoryObservedStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional = nullable))]
    pub observed_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional = nullable))]
    pub default_selector: Option<String>,
    pub record_authority: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional = nullable))]
    pub git: Option<GitRepositorySummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional = nullable))]
    pub diagnostics: Option<Vec<RepositoryDiagnostic>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct GitCommitSummary {
    pub hash: String,
    pub short_hash: String,
    pub summary: String,
    pub author_name: String,
    pub author_email: String,
    pub author_date: String,
    pub parents: Vec<String>,
    pub refs: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct RepositoryListResponse {
    pub workspace_id: String,
    pub items: Vec<RepositorySummary>,
    pub source: String,
    pub diagnostics: Vec<Diagnostic>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct RepositoryDetailResponse {
    pub workspace_id: String,
    pub registration_id: String,
    pub item: RepositorySummary,
    pub source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct UnregisterWorkspaceRepositoryRequest {
    pub expected_registration_id: String,
    pub operation_key: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum RepositoryUnregisterOutcome {
    Unregistered,
    Blocked,
    Conflict,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum RepositoryUnregisterBlocker {
    TicketTarget,
    MergeRequest,
    Artifact,
    Workdir,
    ConfigurationBinding,
    InProgressOperation,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct UnregisterWorkspaceRepositoryResponse {
    pub workspace_id: String,
    pub repository_key: String,
    pub registration_id: String,
    pub operation_key: String,
    pub outcome: RepositoryUnregisterOutcome,
    pub blockers: Vec<RepositoryUnregisterBlocker>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct RepositorySshConnectionProbeRequest {
    pub runtime_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct RepositorySshHostKeyCandidate {
    pub algorithm: String,
    pub host_key: String,
    pub fingerprint: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum RepositorySshConnectionTrustState {
    Untrusted,
    Verified,
    Changed,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct RepositorySshConnectionProbeResponse {
    pub workspace_id: String,
    pub repository_key: String,
    pub runtime_id: String,
    pub hostname: String,
    pub port: u16,
    pub trust_state: RepositorySshConnectionTrustState,
    pub host_trust_id: String,
    pub expected_host_key_fingerprint: Option<String>,
    pub candidates: Vec<RepositorySshHostKeyCandidate>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct ConfirmRepositorySshHostTrustRequest {
    pub operation_id: String,
    pub runtime_id: String,
    pub host_key: String,
    pub expected_host_key_fingerprint: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RepositoryLogQuery {
    #[serde(default)]
    #[schemars(range(min = 1, max = 200))]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct RepositoryLogResponse {
    pub workspace_id: String,
    pub repository_key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional = nullable))]
    pub default_selector: Option<String>,
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_usize))]
    pub limit: usize,
    pub items: Vec<GitCommitSummary>,
    pub diagnostics: Vec<Diagnostic>,
}

pub const TICKET_RELATIONS_QUERY_PATH: &str = "/tickets/relations/search";

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticSeverity {
    Info,
    Warning,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct Diagnostic {
    pub code: String,
    pub severity: DiagnosticSeverity,
    pub message: String,
}

/// A management observation alongside an unchanged inventory/lookup result.
/// Optional typed evidence is projected independently of severity and status.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct WorkingDirectoryManagementDiagnostic {
    pub code: String,
    pub severity: DiagnosticSeverity,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<protocol::startup_failure::StartupFailureAttachment>,
}

/// Public Workdir materializer classification.
///
/// The value identifies stable materialization provenance without exposing a
/// provider path, Runtime handle, or session identity.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum WorkingDirectoryMaterializerKind {
    LogicalWorkspaceConfig,
    #[default]
    RuntimeGitClone,
    ClientHostedExternal,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum WorkingDirectoryStatusKind {
    Active,
    CleanupPending,
    Corrupted,
    NotFound,
    Unknown,
}

impl WorkingDirectoryStatusKind {
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::CleanupPending => "cleanup_pending",
            Self::Corrupted => "corrupted",
            Self::NotFound => "not_found",
            Self::Unknown => "unknown",
        }
    }
}

impl std::fmt::Display for WorkingDirectoryStatusKind {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct WorkingDirectoryCleanupTarget {
    pub kind: String,
    pub working_directory_id: String,
    pub repository_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct WorkingDirectoryRemovalRequest {
    /// Stable for an exact resend; a new explicit request uses a new identity.
    pub operation_id: String,
    pub reason: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum WorkingDirectoryRemovalDisposition {
    Removed,
    Retained,
    AttentionRequired,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(optional_fields = nullable))]
#[serde(deny_unknown_fields)]
pub struct WorkingDirectoryRemovalResponse {
    pub working_directory_id: String,
    pub disposition: WorkingDirectoryRemovalDisposition,
    pub retryable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_category: Option<String>,
}

/// Durable Workspace occupancy projection for one Workdir.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct WorkingDirectoryOccupancy {
    pub runtime_id: String,
    pub worker_id: String,
    pub display_name: String,
    pub linked_at: String,
}

/// Runtime-internal Workdir cleanup authority. This transport intentionally
/// retains the Backend-generated Repository id and is never a Workspace public
/// projection.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(optional_fields = nullable))]
#[serde(deny_unknown_fields)]
pub struct RuntimeWorkingDirectoryCleanupTarget {
    pub kind: String,
    pub working_directory_id: String,
    pub repository_id: String,
}

/// Runtime-internal Workdir inventory transport. Workspace REST and model-facing
/// surfaces must project this through [`WorkingDirectorySummary`] so the UUID is
/// replaced with `repository_key`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(optional_fields = nullable))]
#[serde(deny_unknown_fields)]
pub struct RuntimeWorkingDirectorySummary {
    pub working_directory_id: String,
    /// Optional human-facing label, never a routing key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    pub repository_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub creation_selector: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub creation_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub creation_tree: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_selector: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_tree: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(type = "number | null"))]
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_u64))]
    pub observed_at_epoch_seconds: Option<u64>,
    pub materializer_kind: WorkingDirectoryMaterializerKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cleanup_target: Option<RuntimeWorkingDirectoryCleanupTarget>,
    pub status: WorkingDirectoryStatusKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cleanliness: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub occupied_by: Option<WorkingDirectoryOccupancy>,
}

/// Public Workdir source identity. Provider routing details and host paths are intentionally absent.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum WorkingDirectorySource {
    WorkspaceConfig {
        access: WorkspaceConfigAccess,
        content_path: String,
        purpose: String,
    },
    Repository {
        repository_key: String,
    },
    ExternalGrant {
        grant_id: String,
        /// Operator-approved ceiling for this External Workdir grant. Worker
        /// attachment authority is projected separately after attenuation.
        grant_permissions: ExternalWorkdirPermissions,
    },
}

/// Public, provider-neutral Workdir inventory projection.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(optional_fields = nullable))]
#[serde(deny_unknown_fields)]
pub struct WorkingDirectorySummary {
    pub working_directory_id: String,
    /// Optional human-facing label, never a routing key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    pub source: WorkingDirectorySource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub creation_selector: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub creation_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub creation_tree: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_selector: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_tree: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional, type = "number | null"))]
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_u64))]
    pub observed_at_epoch_seconds: Option<u64>,
    pub materializer_kind: WorkingDirectoryMaterializerKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cleanup_target: Option<WorkingDirectoryCleanupTarget>,
    pub status: WorkingDirectoryStatusKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cleanliness: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub occupied_by: Option<WorkingDirectoryOccupancy>,
}

impl WorkingDirectorySummary {
    /// Workspace-managed inventory rows carry explicit cleanup authority.
    pub fn is_workspace_managed(&self) -> bool {
        self.cleanup_target.is_some()
    }
}
impl From<workdir::workspace::WorkingDirectoryMaterializerKind>
    for WorkingDirectoryMaterializerKind
{
    fn from(value: workdir::workspace::WorkingDirectoryMaterializerKind) -> Self {
        match value {
            workdir::workspace::WorkingDirectoryMaterializerKind::RuntimeGitClone => {
                Self::RuntimeGitClone
            }
            workdir::workspace::WorkingDirectoryMaterializerKind::ClientHostedExternal => {
                Self::ClientHostedExternal
            }
        }
    }
}

impl From<workdir::workspace::WorkingDirectoryStatusKind> for WorkingDirectoryStatusKind {
    fn from(value: workdir::workspace::WorkingDirectoryStatusKind) -> Self {
        match value {
            workdir::workspace::WorkingDirectoryStatusKind::Active => Self::Active,
            workdir::workspace::WorkingDirectoryStatusKind::CleanupPending => Self::CleanupPending,
            workdir::workspace::WorkingDirectoryStatusKind::Corrupted => Self::Corrupted,
            workdir::workspace::WorkingDirectoryStatusKind::NotFound => Self::NotFound,
            workdir::workspace::WorkingDirectoryStatusKind::Unknown => Self::Unknown,
        }
    }
}

impl From<workdir::workspace::WorkingDirectoryCleanupTarget> for WorkingDirectoryCleanupTarget {
    fn from(value: workdir::workspace::WorkingDirectoryCleanupTarget) -> Self {
        Self {
            kind: value.kind,
            working_directory_id: value.working_directory_id,
            repository_key: value.repository_key,
        }
    }
}

impl From<workdir::workspace::WorkingDirectoryOccupancy> for WorkingDirectoryOccupancy {
    fn from(value: workdir::workspace::WorkingDirectoryOccupancy) -> Self {
        Self {
            runtime_id: value.runtime_id,
            worker_id: value.worker_id,
            display_name: value.display_name,
            linked_at: value.linked_at,
        }
    }
}

impl From<workdir::workspace::RuntimeWorkingDirectoryCleanupTarget>
    for RuntimeWorkingDirectoryCleanupTarget
{
    fn from(value: workdir::workspace::RuntimeWorkingDirectoryCleanupTarget) -> Self {
        Self {
            kind: value.kind,
            working_directory_id: value.working_directory_id,
            repository_id: value.repository_id,
        }
    }
}

impl From<workdir::workspace::RuntimeWorkingDirectorySummary> for RuntimeWorkingDirectorySummary {
    fn from(value: workdir::workspace::RuntimeWorkingDirectorySummary) -> Self {
        Self {
            working_directory_id: value.working_directory_id,
            display_name: value.display_name,
            repository_id: value.repository_id,
            creation_selector: value.creation_selector,
            creation_ref: value.creation_ref,
            creation_tree: value.creation_tree,
            current_selector: value.current_selector,
            current_ref: value.current_ref,
            current_tree: value.current_tree,
            observed_at_epoch_seconds: value.observed_at_epoch_seconds,
            materializer_kind: value.materializer_kind.into(),
            cleanup_target: value.cleanup_target.map(Into::into),
            status: value.status.into(),
            cleanliness: value.cleanliness,
            occupied_by: value.occupied_by.map(Into::into),
        }
    }
}

impl From<workdir::workspace::WorkdirPermissionSummary> for ExternalWorkdirPermissions {
    fn from(value: workdir::workspace::WorkdirPermissionSummary) -> Self {
        Self {
            read: value.read,
            write: value.write,
            command: value.command,
        }
    }
}

impl From<workdir::workspace::WorkingDirectorySummary> for WorkingDirectorySummary {
    fn from(value: workdir::workspace::WorkingDirectorySummary) -> Self {
        Self {
            working_directory_id: value.working_directory_id,
            display_name: value.display_name,
            source: match value.source {
                workdir::workspace::WorkingDirectorySource::Repository { repository_key } => {
                    WorkingDirectorySource::Repository { repository_key }
                }
                workdir::workspace::WorkingDirectorySource::ExternalGrant {
                    grant_id,
                    grant_permissions,
                } => WorkingDirectorySource::ExternalGrant {
                    grant_id,
                    grant_permissions: grant_permissions.into(),
                },
            },
            creation_selector: value.creation_selector,
            creation_ref: value.creation_ref,
            creation_tree: value.creation_tree,
            current_selector: value.current_selector,
            current_ref: value.current_ref,
            current_tree: value.current_tree,
            observed_at_epoch_seconds: value.observed_at_epoch_seconds,
            materializer_kind: value.materializer_kind.into(),
            cleanup_target: value.cleanup_target.map(Into::into),
            status: value.status.into(),
            cleanliness: value.cleanliness,
            occupied_by: value.occupied_by.map(Into::into),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExternalWorkdirPermissionLevel {
    Read,
    Write,
    Command,
}

impl ExternalWorkdirPermissionLevel {
    pub const fn permissions(self) -> ExternalWorkdirPermissions {
        match self {
            Self::Read => ExternalWorkdirPermissions::READ,
            Self::Write => ExternalWorkdirPermissions::WRITE,
            Self::Command => ExternalWorkdirPermissions::COMMAND,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct ExternalWorkdirPermissions {
    /// Read files and use read-only discovery operations such as Glob and Grep.
    /// Every supported External Workdir permission level enables this field.
    pub read: bool,
    /// Create or update files with Write and Edit. WRITE includes READ so callers
    /// can satisfy the read-before-write contract.
    pub write: bool,
    /// Execute commands as the sharing CLI user on the provider host. COMMAND
    /// includes WRITE and READ, remains explicit, and is not sandboxed.
    pub command: bool,
}

impl ExternalWorkdirPermissions {
    pub const READ: Self = Self {
        read: true,
        write: false,
        command: false,
    };
    pub const WRITE: Self = Self {
        read: true,
        write: true,
        command: false,
    };
    pub const COMMAND: Self = Self {
        read: true,
        write: true,
        command: true,
    };

    /// Returns the single hierarchical level represented by a grant permission
    /// object. Partial combinations remain valid for attachment/session
    /// projections, but are not valid authority for creating an External grant.
    pub const fn grant_level(self) -> Option<ExternalWorkdirPermissionLevel> {
        match (self.read, self.write, self.command) {
            (true, false, false) => Some(ExternalWorkdirPermissionLevel::Read),
            (true, true, false) => Some(ExternalWorkdirPermissionLevel::Write),
            (true, true, true) => Some(ExternalWorkdirPermissionLevel::Command),
            _ => None,
        }
    }
}

impl Default for ExternalWorkdirPermissions {
    fn default() -> Self {
        Self::READ
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(optional_fields = nullable))]
#[serde(deny_unknown_fields)]
pub struct ExternalWorkdirGrantCreateRequest {
    pub provider_instance_id: String,
    pub display_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional, type = "number | null"))]
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_u64))]
    pub ttl_seconds: Option<u64>,
    pub permissions: ExternalWorkdirPermissions,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(optional_fields = nullable))]
#[serde(deny_unknown_fields)]
pub struct ExternalWorkdirGrantResponse {
    pub grant_id: String,
    pub workspace_id: String,
    pub working_directory_id: String,
    pub provider_instance_id: String,
    pub display_name: String,
    pub permissions: ExternalWorkdirPermissions,
    /// `None` means the grant has no automatic expiry. It remains bounded by
    /// explicit revoke, provider disconnect, and provider shutdown cleanup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_u64))]
    pub generation: u64,
    pub status: String,
    /// Cleanup observations do not revise the grant's committed authority fence.
    pub cleanup_state: String,
    pub cleanup_failures: Vec<protocol::startup_failure::StartupFailureAttachment>,
    /// Connection evidence is independent of grant authority and cleanup completion.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub connection_observations: Vec<ExternalWorkdirConnectionObservation>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum ExternalWorkdirConnectionClosedReason {
    ActivationFailed,
    RegistrationSendFailed,
    HeartbeatTimeout,
    SendFailed,
    CommandChannelClosed,
    InvalidFrame,
    PeerClosed,
    RevokeAcknowledged,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct ExternalWorkdirConnectionObservation {
    /// Authority generation at observation time, checked again by the owner query.
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_u64))]
    pub grant_generation: u64,
    /// A rejected reconnect can propose the next connection generation.
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_u64))]
    pub connection_generation: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed_reason: Option<ExternalWorkdirConnectionClosedReason>,
    pub failures: Vec<protocol::startup_failure::StartupFailureAttachment>,
}

/// Browser/Rust-client Workdir materialization request.
///
/// `runtime_id = None` requests Workspace default Runtime resolution and
/// `operation_id = Some(_)` fences exact replay. All four fields deliberately
/// preserve the Server's existing optionality.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(optional_fields = nullable))]
#[serde(deny_unknown_fields)]
pub struct WorkingDirectoryCreateRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_id: Option<String>,
    /// Optional human-facing label, independent of every Worker attachment alias.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    pub repository_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selector: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct WorkingDirectoryListResponse {
    pub workspace_id: String,
    pub items: Vec<WorkingDirectorySummary>,
    pub diagnostics: Vec<WorkingDirectoryManagementDiagnostic>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct WorkingDirectoryDetailResponse {
    pub workspace_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_id: Option<String>,
    pub item: WorkingDirectorySummary,
    pub diagnostics: Vec<WorkingDirectoryManagementDiagnostic>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HostSummary {
    pub runtime_id: String,
    pub host_id: String,
    pub label: String,
    pub kind: String,
    pub status: String,
    pub observed_at: String,
    pub last_seen_at: Option<String>,
    pub os: String,
    pub arch: String,
    pub diagnostics: Vec<Diagnostic>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HostListResponse {
    pub workspace_id: String,
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_usize))]
    pub limit: usize,
    pub items: Vec<HostSummary>,
    pub source: String,
    pub diagnostics: Vec<Diagnostic>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HostWorkerListResponse {
    pub workspace_id: String,
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_usize))]
    pub limit: usize,
    pub items: Vec<WorkerSummary>,
    pub source: String,
    pub diagnostics: Vec<Diagnostic>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CurrentWorkerWorkdirAttachRequest {
    pub alias: String,
    pub working_directory_id: String,
}

/// Stable Workdir-ID keyset paging over the authoritative inventory, not a Runtime snapshot.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CurrentWorkerWorkdirCatalogQuery {
    /// Defaults to 50; valid range is 1..=100 scanned registry records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// Exclusive stable Workdir ID. An empty policy-filtered page can still have a next cursor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CurrentWorkerWorkdirCatalogResponse {
    pub workspace_id: String,
    pub items: Vec<WorkingDirectorySummary>,
    pub next_cursor: Option<String>,
    /// Opaque digest of the complete authoritative inventory and its occupancy.
    pub digest: String,
}

/// Bounded, alias-ordered paging over the current Worker's active attachments.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CurrentWorkerWorkdirAttachmentListQuery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<u32>,
    /// Exact caller-scoped connection lookup, applied before paging; 1..=128 bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CurrentWorkerWorkdirAttachmentItem {
    pub alias: String,
    pub working_directory_id: String,
    pub capabilities: workdir::WorkdirSessionCapabilities,
    /// Opaque durable identity of this attachment lifetime, not a Workdir ID.
    pub connection_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CurrentWorkerWorkdirAttachmentListResponse {
    pub workspace_id: String,
    pub items: Vec<CurrentWorkerWorkdirAttachmentItem>,
    pub next_offset: Option<u32>,
    /// Opaque digest of this caller's complete active connection set, independent of query paging/filtering.
    pub digest: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CurrentWorkerWorkdirDetachQuery {
    /// When omitted, retain the normal Tool's unconditional detach contract.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_connection_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CurrentWorkerWorkdirAttachmentResponse {
    pub workspace_id: String,
    pub alias: String,
    pub working_directory_id: String,
    pub connection_id: String,
    pub capabilities: workdir::WorkdirSessionCapabilities,
    /// Present for attachment responses, absent after detach.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub environment: Option<workdir::WorkdirSessionEnvironment>,
    pub attached: bool,
    /// The Workdir was already attached to this Worker; alias is its existing name.
    #[serde(default)]
    pub already_attached: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CurrentWorkerWorkdirOperationRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_ref: Option<workdir::diagnostic::OperationRef>,
    pub target_workdir: String,
    pub expected_connection_id: String,
    pub operation: workdir::http::WorkdirSessionOperation,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(transparent)]
pub struct CurrentWorkerWorkdirOperationResponse(
    pub workdir::http::WorkdirSessionOperationResponse,
);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct WorkingDirectoryCreateResponse {
    pub workspace_id: String,
    pub runtime_id: String,
    pub item: WorkingDirectorySummary,
    pub diagnostics: Vec<WorkingDirectoryManagementDiagnostic>,
    #[serde(skip, default = "default_workdir_create_status")]
    #[cfg_attr(feature = "typescript", ts(skip))]
    #[schemars(skip)]
    pub http_status: u16,
}

const fn default_workdir_create_status() -> u16 {
    201
}

impl api_macros::HttpSuccess for WorkingDirectoryCreateResponse {
    fn status_code(&self) -> u16 {
        self.http_status
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
pub struct ListResponse<T> {
    pub workspace_id: String,
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_usize))]
    pub limit: usize,
    pub items: Vec<T>,
    pub source: String,
    #[serde(default)]
    pub diagnostics: Vec<Diagnostic>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct QueryPage {
    #[cfg_attr(feature = "typescript", ts(type = "number"))]
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_usize))]
    pub limit: usize,
    #[cfg_attr(feature = "typescript", ts(type = "number"))]
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_usize))]
    pub returned: usize,
    pub has_more: bool,
    pub next_cursor: Option<String>,
    pub sort: String,
    #[cfg_attr(feature = "typescript", ts(type = "number | null"))]
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_usize))]
    pub source_limit: Option<usize>,
    pub source_truncated: bool,
}

/// One malformed project record reported by a bounded list projection.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct InvalidProjectRecord {
    pub label: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct TicketListItemSummary {
    #[serde(default)]
    #[cfg_attr(feature = "typescript", ts(type = "Array<WorkspaceTag>"))]
    pub tags: Vec<ticket::WorkspaceTag>,
    pub id: String,
    pub resource_key: String,
    pub title: String,
    pub state: BrowserTicketState,
    pub priority: String,
    pub updated_at: Option<String>,
    pub queued_by: Option<String>,
    pub queued_at: Option<String>,
    pub workspace_action_priority: String,
    pub record_source: String,
    /// Last closure/correction key, retained across reopening for ABA-safe CAS.
    pub closure_operation_key: Option<String>,
    #[cfg_attr(feature = "typescript", ts(type = "TicketClosureJudgment | null"))]
    pub current_closure: Option<ticket::TicketClosureJudgment>,
    /// Original migration handoff; not another current state authority.
    #[cfg_attr(
        feature = "typescript",
        ts(type = "TicketLegacyWorkflowSnapshot | null")
    )]
    pub legacy_handoff: Option<ticket::TicketLegacyWorkflowSnapshot>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UserNotificationsQuery {
    #[schemars(range(min = 1, max = 100))]
    pub limit: Option<usize>,
    /// Older history cursor, exclusive with `after`.
    pub cursor: Option<String>,
    /// Change cursor. Follow response next_cursor as `after` until exhausted.
    pub after: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum UserNotificationTarget {
    TicketPost {
        ticket_ref: String,
        event_ref: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct UserNotification {
    pub id: String,
    pub at: String,
    pub read_at: Option<String>,
    pub target: UserNotificationTarget,
}

/// HTTP is authoritative; WS carries invalidations only. Initial/history items
/// are newest-first; `after` pages are ascending changes, deduplicated by item id.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct UserNotificationsResponse {
    pub workspace_id: String,
    pub items: Vec<UserNotification>,
    pub removed_ids: Vec<String>,
    pub next_cursor: Option<String>,
    /// Snapshot watermark (or last scanned change for a nonterminal after page).
    pub sync_cursor: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TicketMentionsQuery {
    #[schemars(range(min = 1, max = 100))]
    pub limit: Option<usize>,
    pub cursor: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct TicketMentionEntry {
    pub ticket_ref: String,
    pub event_ref: String,
    pub at: Option<String>,
}

/// Retained mention sources, not unread state, human-read receipts or work obligations.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct TicketMentionsResponse {
    pub workspace_id: String,
    pub items: Vec<TicketMentionEntry>,
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TicketListHttpQuery {
    pub states: Option<String>,
    #[schemars(range(min = 0, max = 1000))]
    pub limit: Option<usize>,
    pub cursor: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct TicketListResponse {
    pub workspace_id: String,
    #[cfg_attr(feature = "typescript", ts(type = "number"))]
    #[schemars(range(min = 0, max = 1000))]
    pub limit: usize,
    pub items: Vec<TicketListItemSummary>,
    pub page: QueryPage,
    pub invalid_records: Vec<InvalidProjectRecord>,
    pub record_authority: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct TicketSentInputDetail {
    pub assignment_id: String,
    pub body: String,
    pub body_truncated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct TicketEventDetail {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional = nullable))]
    pub sent_input: Option<TicketSentInputDetail>,
    pub is_initial: bool,
    pub edited_at: Option<String>,
    pub edited_by: Option<String>,
    /// Display-only retained Workspace reference; not Worker access or liveness evidence.
    pub edited_by_worker_key: Option<String>,
    /// The authenticated `author` identity remains unchanged for audit and edit checks.
    pub author_worker_key: Option<String>,
    pub body_digest: String,
    pub body_truncated: bool,
    pub editable: bool,
    #[cfg_attr(feature = "typescript", ts(type = "number"))]
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_usize))]
    pub sequence: usize,
    pub event_ref: String,
    pub kind: String,
    pub author: Option<String>,
    pub at: Option<String>,
    pub status: Option<String>,
    pub from: Option<String>,
    pub to: Option<String>,
    pub reason: Option<String>,
    pub state_field: Option<String>,
    pub heading: Option<String>,
    pub body: Option<String>,
    pub attributes: BTreeMap<String, String>,
    pub references: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct TicketDetailRelation {
    pub ticket_id: String,
    pub kind: String,
    pub target: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional = nullable))]
    pub target_resource_key: Option<String>,
    pub note: Option<String>,
    pub author: String,
    pub at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct TicketDetailDerivedRelation {
    pub source_ticket: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional = nullable))]
    pub source_resource_key: Option<String>,
    pub inverse_kind: String,
    pub forward_kind: String,
    pub note: Option<String>,
    pub author: String,
    pub at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct TicketDetailRelationBlocker {
    pub blocking_ticket: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional = nullable))]
    pub blocking_resource_key: Option<String>,
    pub reason_kind: String,
    pub relation_kind: String,
    pub note: Option<String>,
    pub blocking_state: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct TicketDetailRelationNotice {
    pub related_ticket: String,
    pub kind: String,
    pub message: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct TicketDetailRelationView {
    pub outgoing: Vec<TicketDetailRelation>,
    pub incoming: Vec<TicketDetailDerivedRelation>,
    pub blockers: Vec<TicketDetailRelationBlocker>,
    pub notices: Vec<TicketDetailRelationNotice>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct TicketEvidenceEvent {
    pub event_ref: String,
    #[cfg_attr(feature = "typescript", ts(type = "number"))]
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_usize))]
    pub sequence: usize,
    pub kind: String,
    pub at: Option<String>,
    pub author: Option<String>,
    pub excerpt: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct TicketAssignmentSummary {
    pub assignment_id: String,
    pub runtime_id: String,
    pub worker_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional = nullable))]
    pub worker_resource_key: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
#[cfg_attr(feature = "typescript", ts(tag = "kind", rename_all = "snake_case"))]
pub enum TicketAssignmentPrincipal {
    Subject {
        subject_id: String,
    },
    User {
        account_id: String,
    },
    Worker {
        runtime_id: String,
        worker_id: String,
    },
    WorkspaceAgent {
        agent_key: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum TicketAssignmentRole {
    Orchestrator,
    Worker,
    Owner,
    Contributor,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct TicketRoleAssignmentRecord {
    pub workspace_id: String,
    pub ticket_id: String,
    pub assignment_id: String,
    pub role: TicketAssignmentRole,
    pub principal: TicketAssignmentPrincipal,
    pub assigned_by: String,
    pub assigned_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct TicketRoleAssignmentSummary {
    pub assignment_id: String,
    pub role: String,
    pub principal: TicketAssignmentPrincipal,
    pub assigned_by: String,
    pub assigned_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct TicketActionEligibility {
    /// Request-bound browser owner eligibility; never a grant for a later mutation.
    pub can_set_parent: bool,
    pub can_assign_orchestrator: bool,
    pub can_unassign_orchestrator: bool,
    pub can_queue: bool,
    pub can_start_manual_worker: bool,
    pub queue_tickets: Vec<String>,
    pub blockers: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum TicketSourceRefObservation {
    Observed {},
    Unavailable { code: String },
    NotRequired {},
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct TicketMergeRequestSummary {
    pub merge_request_id: String,
    pub repository_key: String,
    pub state: MergeRequestState,
    pub review_status: String,
    pub selector_from: Option<String>,
    pub selector_to: String,
    pub updated_at: String,
    pub current_subject_ref: Option<String>,
    pub source_ref_observation: TicketSourceRefObservation,
    pub integration_evidence_error: Option<String>,
    pub review_subject_ref: Option<String>,
    pub review_requested_at: Option<String>,
    pub review_submitted_at: Option<String>,
    pub review_excerpt: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct MergeRequestRefDiagnostic {
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct MergeRequestListItem {
    pub summary: TicketMergeRequestSummary,
    /// Current MR ownership, including a retained release operation with null Worker.
    pub worker_assignment: Option<MergeRequestWorkerAssignedEvent>,
    /// Canonical Workspace Worker reference when retained; never an internal-ID fallback.
    pub worker_resource_key: Option<String>,
    pub ticket_ids: Vec<String>,
    #[cfg_attr(feature = "typescript", ts(type = "number"))]
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_usize))]
    pub thread_event_count: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ref_diagnostics: Vec<MergeRequestRefDiagnostic>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct MergeRequestListResponse {
    pub items: Vec<MergeRequestListItem>,
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct TicketEvidenceSummary {
    pub has_merge_request: bool,
    pub has_current_subject_ref: bool,
    pub has_review_request: bool,
    pub has_commit: bool,
    pub review_status: Option<String>,
    pub approved_current_subject: bool,
    pub review_after_rescope: bool,
    pub unresolved_request_changes: bool,
    pub complete_for_integration: bool,
    pub missing: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum TicketAttention {
    UnresolvedReview,
    MissingCommit,
    Blocked,
    Unblocked,
    AwaitingReview,
    UnresolvedChanges,
    StaleAfterRescope,
    MissingEvidence,
}

impl TicketAttention {
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::UnresolvedReview => "unresolved_review",
            Self::MissingCommit => "missing_commit",
            Self::Blocked => "blocked",
            Self::Unblocked => "unblocked",
            Self::AwaitingReview => "awaiting_review",
            Self::UnresolvedChanges => "unresolved_changes",
            Self::StaleAfterRescope => "stale_after_rescope",
            Self::MissingEvidence => "missing_evidence",
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct TicketQueryRequest {
    /// Work-decomposition filter; absent means all Tickets, none means no direct parent.
    #[cfg_attr(feature = "typescript", ts(type = "TicketParentFilter | null"))]
    pub parent: Option<ticket::TicketParentFilter>,
    /// Exact reason of the current closed-case judgment; reopened/history-only reasons do not match.
    #[cfg_attr(feature = "typescript", ts(type = "TicketClosureReason | null"))]
    pub closure_reason: Option<ticket::TicketClosureReason>,
    /// Exact current assigned principal; retained relationships do not match.
    #[cfg_attr(
        feature = "typescript",
        ts(type = "TicketAssignmentPrincipalSnapshot | null")
    )]
    pub assigned_principal: Option<ticket::TicketAssignmentPrincipalSnapshot>,
    /// Explicit self-reported handling only; never inferred from Worker state.
    #[cfg_attr(
        feature = "typescript",
        ts(type = "TicketAssignmentTrackingStatus | null")
    )]
    pub handling_status: Option<ticket::TicketAssignmentTrackingStatus>,
    pub query: Option<String>,
    #[serde(default)]
    #[cfg_attr(feature = "typescript", ts(type = "Array<BrowserTicketState>"))]
    pub states: Vec<ticket::TicketState>,
    #[serde(default)]
    pub event_kinds: Vec<String>,
    #[serde(default)]
    pub evidence: Vec<String>,
    pub review_status: Option<String>,
    #[serde(default)]
    pub attention: Vec<TicketAttention>,
    /// Match tickets containing every supplied tag ID (AND).
    #[serde(default)]
    pub tag_ids: Vec<String>,
    /// Match tickets containing at least one supplied tag ID (OR).
    #[serde(default)]
    pub tag_ids_any: Vec<String>,
    /// Exclude tickets containing any supplied tag ID (NOT).
    #[serde(default)]
    pub tag_ids_none: Vec<String>,
    pub related_ticket_id: Option<String>,
    pub relation_kind: Option<String>,
    pub updated_after: Option<String>,
    pub updated_before: Option<String>,
    pub sort: Option<String>,
    #[schemars(range(min = 0, max = 1000))]
    pub limit: Option<usize>,
    pub cursor: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct TicketQueryItem {
    pub id: String,
    #[cfg_attr(feature = "typescript", ts(type = "Array<WorkspaceTag>"))]
    pub tags: Vec<ticket::WorkspaceTag>,
    pub resource_key: String,
    pub title: String,
    pub state: BrowserTicketState,
    pub readiness: Option<String>,
    pub priority: String,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
    pub content_digest: String,
    pub workspace_action_priority: String,
    pub matched_fields: Vec<String>,
    pub snippet: Option<String>,
    pub matching_event: Option<TicketEvidenceEvent>,
    #[cfg_attr(feature = "typescript", ts(type = "number"))]
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_usize))]
    pub relation_count: usize,
    #[cfg_attr(feature = "typescript", ts(type = "number"))]
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_usize))]
    pub blocker_count: usize,
    #[cfg_attr(feature = "typescript", ts(type = "number"))]
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_usize))]
    pub unresolved_blocker_count: usize,
    #[cfg_attr(feature = "typescript", ts(type = "number"))]
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_usize))]
    pub unresolved_review_count: usize,
    #[cfg_attr(
        feature = "typescript",
        ts(type = "Array<TicketAssignmentTrackingProjection>")
    )]
    pub assignment_tracking: Vec<ticket::TicketAssignmentTrackingProjection>,
    pub evidence: TicketEvidenceSummary,
    pub merge_requests: Vec<TicketMergeRequestSummary>,
    pub merge_request: Option<TicketMergeRequestSummary>,
    /// Last closure/correction key, retained across reopening for ABA-safe CAS.
    pub closure_operation_key: Option<String>,
    #[cfg_attr(feature = "typescript", ts(type = "TicketClosureJudgment | null"))]
    pub current_closure: Option<ticket::TicketClosureJudgment>,
    /// Original migration handoff; not another current state authority.
    #[cfg_attr(
        feature = "typescript",
        ts(type = "TicketLegacyWorkflowSnapshot | null")
    )]
    pub legacy_handoff: Option<ticket::TicketLegacyWorkflowSnapshot>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct TicketQueryResponse {
    pub items: Vec<TicketQueryItem>,
    pub page: QueryPage,
    pub record_authority: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct TicketShowRequest {
    #[schemars(range(min = 0, max = 1000))]
    pub event_limit: Option<usize>,
    pub event_cursor: Option<String>,
}

/// Body-free compatibility target, disclosed only after ordinary Ticket read
/// authorization. The legacy kind belongs to its route, never a Ticket string.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct TicketMigrationTarget {
    pub ticket_id: String,
}

/// Immutable provenance of a retired Objective moved into an ordinary Ticket.
/// This metadata is not another content or lifecycle authority.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct TicketMigrationOrigin {
    pub objective_id: String,
    pub resource_key: String,
    pub state: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct TicketDetail {
    /// Immutable source metadata; current title, body and case state remain ordinary Ticket data.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional = nullable))]
    pub migration_origin: Option<TicketMigrationOrigin>,
    #[cfg_attr(feature = "typescript", ts(type = "TicketParentLink"))]
    pub parent_link: ticket::TicketParentLink,
    pub created_by: Option<String>,
    pub initial_post: TicketEventDetail,
    pub id: String,
    #[cfg_attr(feature = "typescript", ts(type = "Array<WorkspaceTag>"))]
    pub tags: Vec<ticket::WorkspaceTag>,
    pub resource_key: String,
    pub title: String,
    pub state: BrowserTicketState,
    pub readiness: Option<String>,
    pub priority: String,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
    pub content_digest: String,
    pub queued_by: Option<String>,
    pub queued_at: Option<String>,
    #[cfg_attr(feature = "typescript", ts(type = "Array<TicketTarget>"))]
    pub targets: Vec<ticket::TicketTarget>,
    pub risk_flags: Vec<String>,
    pub body: String,
    pub body_truncated: bool,
    #[cfg_attr(feature = "typescript", ts(type = "number"))]
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_usize))]
    pub event_count: usize,
    pub events: Vec<TicketEventDetail>,
    pub event_page: QueryPage,
    #[cfg_attr(feature = "typescript", ts(type = "number"))]
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_usize))]
    pub artifact_count: usize,
    pub artifacts: Vec<String>,
    pub relations: TicketDetailRelationView,
    pub implementation_reports: Vec<TicketEvidenceEvent>,
    pub assignments: Vec<TicketRoleAssignmentSummary>,
    #[cfg_attr(
        feature = "typescript",
        ts(type = "Array<TicketAssignmentTrackingProjection>")
    )]
    pub assignment_tracking: Vec<ticket::TicketAssignmentTrackingProjection>,
    #[cfg_attr(feature = "typescript", ts(type = "TicketRelatedWorkersResponse"))]
    pub related_workers: TicketRelatedWorkersResponse,
    pub assignment_diagnostics: Vec<String>,
    pub action_eligibility: TicketActionEligibility,
    pub merge_requests: Vec<TicketMergeRequestSummary>,
    pub merge_request: Option<TicketMergeRequestSummary>,
    pub evidence: TicketEvidenceSummary,
    pub resolution: Option<String>,
    pub record_source: String,
    /// Last closure/correction key, retained across reopening for ABA-safe CAS.
    pub closure_operation_key: Option<String>,
    #[cfg_attr(feature = "typescript", ts(type = "TicketClosureJudgment | null"))]
    pub current_closure: Option<ticket::TicketClosureJudgment>,
    /// Original migration handoff; not another current state authority.
    #[cfg_attr(
        feature = "typescript",
        ts(type = "TicketLegacyWorkflowSnapshot | null")
    )]
    pub legacy_handoff: Option<ticket::TicketLegacyWorkflowSnapshot>,
    #[cfg_attr(feature = "typescript", ts(type = "Array<TicketCaseHistoryEntry>"))]
    pub closure_history: Vec<ticket::TicketCaseHistoryEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DefaultIntakeReadyBodyRequest {
    pub from: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(transparent)]
pub struct TextResponse(pub String);

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TicketSummarySearchQuery {
    pub state: Option<String>,
    #[schemars(range(min = 0, max = 1000))]
    pub limit: Option<usize>,
}

macro_rules! transparent_ticket_dto {
    ($name:ident, $inner:ty) => {
        #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
        #[serde(transparent)]
        pub struct $name(pub $inner);
    };
}

transparent_ticket_dto!(TicketRecord, ticket::Ticket);
transparent_ticket_dto!(TicketSummary, ticket::TicketSummary);

/// Authorized case judgment. Author comes from authenticated Workspace authority,
/// never from the request. All three actions share content/state/closure-key CAS.
fn deserialize_case_closure_observation<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    Option::<String>::deserialize(deserializer)
}

fn case_closure_observation_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
    generator.subschema_for::<Option<String>>()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TicketCaseUpdateRequest {
    pub expected_content_digest: String,
    pub expected_state: ticket::TicketState,
    #[serde(deserialize_with = "deserialize_case_closure_observation")]
    #[schemars(required, schema_with = "case_closure_observation_schema")]
    pub expected_closure_operation_key: Option<String>,
    pub operation_key: String,
    pub action: ticket::TicketCaseAction,
    pub explanation: String,
    #[serde(default)]
    pub references: Vec<ticket::TicketReference>,
}
transparent_ticket_dto!(
    TicketAssignmentTrackingUpdateRequest,
    ticket::TicketAssignmentTrackingUpdate
);
transparent_ticket_dto!(
    TicketAssignmentTrackingRecord,
    ticket::TicketAssignmentTrackingProjection
);
transparent_ticket_dto!(
    TicketAssignmentTrackingList,
    Vec<ticket::TicketAssignmentTrackingProjection>
);

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TicketAssignmentTrackingQuery {
    /// Omit for the current delegation; provide to inspect a retained assignment.
    pub assignment_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TicketAssignmentTrackingHistoryQuery {
    pub assignment_id: String,
    pub after_event_id: Option<String>,
    #[schemars(range(min = 1, max = 100))]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TicketAssignmentTrackingHistoryPage {
    pub items: Vec<ticket::TicketAssignmentTrackingHistoryEntry>,
    pub next_event_id: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TicketAssignmentsQuery {
    pub after_assignment_id: Option<String>,
    #[schemars(range(min = 1, max = 100))]
    pub limit: Option<usize>,
}
transparent_ticket_dto!(TicketAssignmentsPage, ticket::TicketAssignmentsPage);
transparent_ticket_dto!(
    TicketAssignmentAnswerRequest,
    ticket::TicketAssignmentAnswer
);
transparent_ticket_dto!(
    TicketAssignmentAnswerResponse,
    ticket::TicketAssignmentAnswerReceipt
);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TicketImplementationResultKind {
    Handoff,
    Result,
    Blocker,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TicketImplementationResultRequest {
    /// Host-owned replay identity; model-facing tools derive it from the Tool call.
    pub operation_key: String,
    pub kind: TicketImplementationResultKind,
    pub body: String,
    pub merge_request: Option<MergeRequestReviewSubject>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TicketImplementationResultReceipt {
    pub result_id: String,
    pub ticket_id: String,
    pub request: TicketImplementationResultRequest,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TicketAssignmentDiagnosticsQuery {
    pub assignment_id: String,
    pub after_input_event_id: Option<String>,
    pub after_start_operation_id: Option<String>,
    #[schemars(range(min = 1, max = 100))]
    pub limit: Option<usize>,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TicketAssignmentInputDeliveryState {
    NotReserved,
    Reserved,
    RequestPersisted,
    RuntimeAccepted,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
pub struct TicketAssignmentInputDiagnostic {
    pub input_event_id: String,
    pub delivery_id: Option<String>,
    pub notification: TicketAssignmentInputDeliveryState,
    /// Absence of a Runtime ack is not proof of failed external delivery.
    pub acceptance_outcome_unknown: bool,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
pub struct TicketAssignmentStartDiagnostic {
    pub operation_id: String,
    /// Durable start/assignment reservation result, not Worker liveness.
    pub claim_state: String,
    pub assignment_id: Option<String>,
    pub runtime_id: Option<String>,
    pub worker_id: Option<String>,
    /// Existing records do not attest that a model processed a particular input.
    pub actual_processing_unknown: bool,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
pub struct TicketAssignmentDiagnosticsPage {
    pub assignment_id: String,
    pub current: bool,
    pub input_origin_known: bool,
    /// Noncurrent/done/closed/released records are history, not pending work.
    pub actionable: bool,
    pub inputs: Vec<TicketAssignmentInputDiagnostic>,
    pub next_input_event_id: Option<String>,
    /// Assignment-scoped admission evidence; not attributed to individual input.
    pub starts: Vec<TicketAssignmentStartDiagnostic>,
    pub next_start_operation_id: Option<String>,
}

transparent_ticket_dto!(WorkspaceTicketTagListRequest, ticket::TagListRequest);
transparent_ticket_dto!(
    WorkspaceTicketTagMutationRequest,
    ticket::WorkspaceTagMutation
);
transparent_ticket_dto!(TicketTagsSetRequest, ticket::TicketTagSetRequest);
transparent_ticket_dto!(TicketLinkSummaryResponse, ticket::TicketLinkSummary);
transparent_ticket_dto!(TicketParentRequest, ticket::TicketParentSetRequest);
transparent_ticket_dto!(TicketParentResponse, ticket::TicketParentLink);
transparent_ticket_dto!(TicketChildrenQuery, ticket::TicketChildrenRequest);
transparent_ticket_dto!(TicketChildrenResponse, ticket::TicketChildrenPage);
transparent_ticket_dto!(
    TicketRelatedWorkerAddRequest,
    ticket::TicketRelatedWorkerAddRequest
);
/// Historical identity metadata, not a Runtime availability observation.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
pub struct TicketRelatedWorkerResponse {
    #[serde(flatten)]
    pub record: ticket::TicketRelatedWorkerRecord,
    pub worker_resource_key: Option<String>,
}
transparent_ticket_dto!(TicketRelatedWorkersQuery, ticket::TicketRelatedWorkersQuery);
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
pub struct TicketRelatedWorkersResponse {
    pub workspace_id: String,
    pub ticket_id: String,
    pub items: Vec<TicketRelatedWorkerResponse>,
    pub next_cursor: Option<String>,
}
transparent_ticket_dto!(WorkspaceTicketTagList, Vec<ticket::WorkspaceTag>);
transparent_ticket_dto!(WorkspaceTicketTag, ticket::WorkspaceTag);
transparent_ticket_dto!(TicketRecordRef, ticket::TicketRef);
transparent_ticket_dto!(TicketRecordSummaryList, Vec<ticket::TicketSummary>);
transparent_ticket_dto!(TicketDependencyCheckResponse, ticket::TicketDependencyCheck);
transparent_ticket_dto!(TicketQueueResponse, ticket::TicketQueueOutcome);
transparent_ticket_dto!(TicketDoctorResponse, ticket::TicketDoctorReport);
transparent_ticket_dto!(TicketRelationRecord, ticket::TicketRelation);
transparent_ticket_dto!(TicketRelationRecordList, Vec<ticket::TicketRelation>);
transparent_ticket_dto!(TicketRelationRecordView, ticket::TicketRelationView);
transparent_ticket_dto!(CreateTicketRecordRequest, ticket::NewTicket);
transparent_ticket_dto!(EditTicketRecordItemRequest, ticket::TicketItemEdit);
transparent_ticket_dto!(EditTicketPostRequest, ticket::TicketPostEdit);
transparent_ticket_dto!(TicketPostSnapshots, (ticket::Ticket, ticket::Ticket));
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TicketConversationCommentRequest {
    pub operation_key: String,
    pub body: String,
    #[serde(default)]
    pub mentions: Vec<ticket::TicketConversationPrincipal>,
    #[serde(default)]
    pub reply_to: Option<String>,
}

#[derive(Debug, Copy, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceIdentityKind {
    User,
    Subject,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceIdentityQuery {
    /// Literal display name or stable ID substring (ASCII case-insensitive); omit to list.
    #[schemars(length(max = 256))]
    pub query: Option<String>,
    /// Omit for both Users and Subjects.
    pub kind: Option<WorkspaceIdentityKind>,
    /// Page size, defaults to 20.
    #[schemars(range(min = 1, max = 50))]
    pub limit: Option<usize>,
    /// Opaque next_cursor from this Workspace with unchanged filters.
    #[schemars(length(max = 4096))]
    pub cursor: Option<String>,
}

impl WorkspaceIdentityQuery {
    pub fn page_size(&self) -> Result<usize, &'static str> {
        let limit = self.limit.unwrap_or(20);
        if !(1..=50).contains(&limit) {
            return Err("limit must be 1..50");
        }
        if self
            .query
            .as_ref()
            .is_some_and(|s| s.len() > 256 || s.chars().any(char::is_control))
        {
            return Err("query must be at most 256 UTF-8 bytes without controls");
        }
        if self
            .cursor
            .as_ref()
            .is_some_and(|s| s.is_empty() || s.len() > 4096)
        {
            return Err("invalid directory cursor length");
        }
        Ok(limit)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceIdentity {
    pub display_name: String,
    pub identity: ticket::TicketConversationPrincipal,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceIdentityPage {
    pub items: Vec<WorkspaceIdentity>,
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TicketConversationDirectoryQuery {
    pub cursor: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum TicketConversationCandidate {
    User {
        account_id: String,
        display_name: String,
    },
    Subject {
        subject_id: String,
        display_name: String,
    },
}

impl TicketConversationCandidate {
    pub fn new(principal: ticket::TicketConversationPrincipal, display_name: String) -> Self {
        match principal {
            ticket::TicketConversationPrincipal::User { account_id } => Self::User {
                account_id,
                display_name,
            },
            ticket::TicketConversationPrincipal::Subject { subject_id } => Self::Subject {
                subject_id,
                display_name,
            },
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TicketConversationDirectory {
    pub candidates: Vec<TicketConversationCandidate>,
    pub next_cursor: Option<String>,
}

transparent_ticket_dto!(
    TicketConversationCommentResponse,
    ticket::TicketConversationCommentReceipt
);
transparent_ticket_dto!(TicketThreadEventRequest, ticket::NewTicketEvent);
transparent_ticket_dto!(TicketIntakeSummaryRequest, ticket::TicketIntakeSummary);
transparent_ticket_dto!(CreateTicketRelationRequest, ticket::NewTicketRelation);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TicketMarkReadyRequest {
    pub operation_key: String,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub intake_summary: Option<ticket::TicketIntakeSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TicketRelationRemoveRequest {
    pub kind: ticket::TicketRelationKind,
    pub target: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TicketRelationSearchRequest {
    pub ticket: Option<ticket::TicketIdOrSlug>,
    pub kind: Option<ticket::TicketRelationKind>,
}

/// Exact attachment selection retained for replay of accepted legacy Worker claims.
/// New connection intents use the managed Worker Workdir operations, not Ticket assignment.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct TicketWorkerAttachmentBinding {
    pub alias: String,
    pub working_directory_id: String,
    pub connection_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct SetTicketRoleAssignmentRequest {
    /// Observed delegation for replay of accepted legacy Worker starts.
    /// New Subject delegations omit it; new Worker claims are retired.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orchestrator_assignment_id: Option<String>,

    pub operation_id: String,
    pub principal: TicketAssignmentPrincipal,
    pub expected_assignment_id: Option<String>,
    #[serde(default)]
    pub workdir_bindings: Vec<TicketWorkerAttachmentBinding>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct ClearTicketRoleAssignmentQuery {
    pub operation_id: Option<String>,
    pub assignment_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct CancelTicketImplementationRequest {
    pub operation_id: String,
    pub assignment_id: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct TicketRoleAssignmentsResponse {
    pub workspace_id: String,
    pub ticket_id: String,
    pub assignments: Vec<TicketRoleAssignmentRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct TicketRoleAssignmentMutationResponse {
    pub workspace_id: String,
    pub ticket_id: String,
    pub assignment: Option<TicketRoleAssignmentRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
#[cfg_attr(feature = "typescript", ts(tag = "action", rename_all = "snake_case"))]
pub enum BrowserTicketTargetEdit {
    Set {
        #[cfg_attr(feature = "typescript", ts(type = "Array<TicketTarget>"))]
        targets: Vec<ticket::TicketTarget>,
    },
    Clear,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum BrowserTicketState {
    Open,
    Closed,
}

impl BrowserTicketState {
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Closed => "closed",
        }
    }
}

impl From<ticket::TicketState> for BrowserTicketState {
    fn from(state: ticket::TicketState) -> Self {
        match state {
            ticket::TicketState::Open => Self::Open,
            ticket::TicketState::Closed => Self::Closed,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct TicketPostEditRequest {
    pub body: String,
    pub expected_body_digest: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct BrowserEditTicketRequest {
    pub title: Option<String>,
    pub body: Option<String>,
    pub old_string: Option<String>,
    pub new_string: Option<String>,
    #[serde(default)]
    pub replace_all: bool,
    pub target: Option<BrowserTicketTargetEdit>,
    pub author: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum BrowserTicketThreadRole {
    Comment,
    Plan,
    ImplementationReport,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct BrowserAppendTicketEventRequest {
    pub role: BrowserTicketThreadRole,
    pub body: String,
    pub author: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct BrowserQueueTicketRequest {}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum MergeRequestState {
    Implementation {},
    Integration {
        started_by: String,
    },
    Completed {
        completion: MergeRequestCompletion,
    },
    Canceled {
        from: MergeRequestCancellationOrigin,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum MergeRequestCompletion {
    Published {
        started_by: String,
        merge_event_id: String,
    },
    Legacy {
        merge_event_id: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum MergeRequestCancellationOrigin {
    Implementation {},
    Integration { started_by: String },
    Legacy {},
}

impl From<merge_request::MergeRequestState> for MergeRequestState {
    fn from(state: merge_request::MergeRequestState) -> Self {
        use merge_request::{
            MergeRequestCancellationOrigin as Origin, MergeRequestCompletion as Completion,
            MergeRequestState as State,
        };
        match state {
            State::Implementation {} => Self::Implementation {},
            State::Integration { started_by } => Self::Integration { started_by },
            State::Completed { completion } => Self::Completed {
                completion: match completion {
                    Completion::Published {
                        started_by,
                        merge_event_id,
                    } => MergeRequestCompletion::Published {
                        started_by,
                        merge_event_id,
                    },
                    Completion::Legacy { merge_event_id } => {
                        MergeRequestCompletion::Legacy { merge_event_id }
                    }
                },
            },
            State::Canceled { from } => Self::Canceled {
                from: match from {
                    Origin::Implementation {} => MergeRequestCancellationOrigin::Implementation {},
                    Origin::Integration { started_by } => {
                        MergeRequestCancellationOrigin::Integration { started_by }
                    }
                    Origin::Legacy {} => MergeRequestCancellationOrigin::Legacy {},
                },
            },
        }
    }
}

pub use merge_request::{
    FindingSeverity, ReviewAttemptStatus, ReviewDecision, ReviewGrantState, ReviewNextAction,
    ReviewSnapshotState, ReviewVerdictState,
};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct ReviewFinding {
    pub severity: FindingSeverity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional = nullable))]
    pub code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional = nullable))]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional = nullable))]
    pub line: Option<u32>,
    pub body: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct MergeRequestWorkerIdentity {
    pub runtime_id: String,
    pub worker_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct MergeRequestReviewSubject {
    pub merge_request_id: String,
    pub subject_ref: String,
}

macro_rules! merge_request_event {
    ($name:ident { $($field:ident : $ty:ty),* $(,)? }) => {
        #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
        #[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
        #[serde(deny_unknown_fields)]
        pub struct $name {
            pub event_id: String,
            #[cfg_attr(feature = "typescript", ts(type = "number"))]
            #[schemars(range(min = 0, max = 9_007_199_254_740_991_u64))]
            pub sequence: u64,
            $(pub $field: $ty,)*
            pub created_at: String,
        }
    };
}

merge_request_event!(ReviewRequestedEvent {
    subject_ref: String,
    ticket_content_digest: String,
    ticket_merge_request_subjects: Vec<MergeRequestReviewSubject>,
    requested_by: MergeRequestWorkerIdentity,
    reviewer: MergeRequestWorkerIdentity,
});
merge_request_event!(ReviewEvent {
    request_event_id: String,
    subject_ref: String,
    ticket_content_digest: String,
    ticket_merge_request_subjects: Vec<MergeRequestReviewSubject>,
    decision: ReviewDecision,
    body: String,
    findings: Vec<ReviewFinding>,
    reviewer: MergeRequestWorkerIdentity,
});
/// Non-secret reference from a successful Host-bound request registration.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct ReviewRequestReceipt {
    pub request_event_id: String,
}

/// A committed verdict and separate publication observation, not an exact-replay receipt.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
pub struct ReviewSubmissionResponse {
    #[serde(flatten)]
    pub review: ReviewEvent,
    pub review_attempt: ReviewAttemptStatus,
    pub publication: ReviewPublicationState,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ReviewPublicationState {
    NotRequested,
    Completed {
        merge_event_id: String,
    },
    /// No completion was confirmed here. Read the MR and its failure comments;
    /// do not infer failure, retry publication, or submit the verdict again.
    Unconfirmed,
}

merge_request_event!(ReviewRevokedEvent {
    review_event_id: String,
    subject_ref: String,
    reason: String,
    revoked_by: MergeRequestWorkerIdentity,
});
merge_request_event!(ReviewCancelledEvent {
    request_event_id: String,
    subject_ref: String,
    reason: String,
});
merge_request_event!(MergeRequestCommentEvent {
    operation_id: Option<String>,
    owner_operation_id: Option<String>,
    body: String,
    author: Option<MergeRequestWorkerIdentity>,
});
merge_request_event!(MergeRequestWorkerAssignedEvent {
    operation_id: String,
    previous_operation_id: Option<String>,
    worker: Option<MergeRequestWorkerIdentity>,
    assigned_by: MergeRequestWorkerIdentity,
});

fn required_nullable_schema<T: JsonSchema>(
    generator: &mut schemars::SchemaGenerator,
) -> schemars::Schema {
    generator.subschema_for::<Option<T>>()
}

fn deserialize_required_nullable<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct SetMergeRequestWorkerRequest {
    pub operation_id: String,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    #[schemars(required, schema_with = "required_nullable_schema::<String>")]
    pub expected_operation_id: Option<String>,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    #[schemars(
        required,
        schema_with = "required_nullable_schema::<MergeRequestWorkerIdentity>"
    )]
    pub worker: Option<MergeRequestWorkerIdentity>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum MergeStrategy {
    FastForward,
    Merge,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum ConflictResolution {
    None,
    Clean,
    ConflictsResolved,
}

merge_request_event!(MergeEvent {
    operation_id: String,
    approval_event_id: String,
    approved_source_ref: String,
    target_ref_before: String,
    target_ref_after: String,
    strategy: MergeStrategy,
    resolution: ConflictResolution,
    merged_by: MergeRequestWorkerIdentity,
});

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MergeRequestThreadEvent {
    ReviewRequested(ReviewRequestedEvent),
    Review(ReviewEvent),
    ReviewRevoked(ReviewRevokedEvent),
    ReviewCancelled(ReviewCancelledEvent),
    Comment(MergeRequestCommentEvent),
    WorkerAssigned(MergeRequestWorkerAssignedEvent),
    Merge(MergeEvent),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct PublicMergeRequest {
    pub workspace_id: String,
    pub merge_request_id: String,
    pub repository_key: String,
    pub state: MergeRequestState,
    pub selector_from: Option<String>,
    pub selector_to: String,
    pub ticket_ids: Vec<String>,
    pub created_at: String,
    pub updated_at: String,
    pub thread: Vec<MergeRequestThreadEvent>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MergeRequestListQuery {
    /// Exact saved lifecycle phase, independent of review freshness.
    pub phase: Option<MergeRequestPhaseFilter>,
    /// Match the authenticated caller's current MR Worker, not the Ticket Subject.
    /// Requires a Runtime Worker source; omitted/false does not filter assignment.
    pub assigned_to_self: Option<bool>,
    pub state: Option<String>,
    pub repository_key: Option<String>,
    pub ticket_ref: Option<String>,
    pub selector_from: Option<String>,
    pub selector_to: Option<String>,
    pub cursor: Option<String>,
    #[schemars(range(min = 1, max = 100))]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MergeRequestPhaseFilter {
    Implementation,
    Integration,
    Completed,
    Canceled,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MergeRequestThreadQuery {
    /// Show only: summary omits history; detail returns an exact bounded thread page.
    /// Omission retains the existing HTTP detail response.
    pub view: Option<MergeRequestReadView>,
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_u64))]
    pub after: Option<u64>,
    #[schemars(range(min = 0, max = 1000))]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct MergeRequestRefResponse {
    pub status: String,
    #[serde(rename = "ref")]
    pub resolved_ref: Option<String>,
    pub observed_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional = nullable))]
    pub diagnostic: Option<MergeRequestRefDiagnostic>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct MergeRequestLinkedTicketResponse {
    pub ticket_id: String,
    pub key: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum MergeRequestReadView {
    Summary,
    #[default]
    Detail,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct MergeRequestEventReference {
    pub event_id: String,
    /// Exact event: read detail with after = sequence - 1 and limit = 1.
    #[cfg_attr(feature = "typescript", ts(type = "number"))]
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_u64))]
    pub sequence: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct MergeRequestReviewSummary {
    pub event: MergeRequestEventReference,
    pub request_event_id: String,
    pub subject_ref: String,
    pub ticket_content_digest: String,
    pub decision: ReviewDecision,
    /// Findings retain their order in the exact review event; no finding body is truncated here.
    #[cfg_attr(feature = "typescript", ts(type = "number"))]
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_usize))]
    pub findings_count: usize,
}

/// Computed from complete persisted evidence, never from the returned history page.
/// This observation is not integration authority or current-requirements approval.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct MergeRequestStatusSummary {
    /// unknown, none, pending, approved, or request_changes for the observed source.
    pub review_status: String,
    pub review: Option<MergeRequestReviewSummary>,
    pub latest_review_subject_ref: Option<String>,
    pub latest_event: Option<MergeRequestEventReference>,
    #[cfg_attr(feature = "typescript", ts(type = "number"))]
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_usize))]
    pub thread_event_count: usize,
    /// Existing readiness semantics; review bodies are omitted in this compact projection.
    pub readiness: MergeRequestReadinessResponse,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct MergeRequestEventPage {
    /// Summary deliberately omits events. Read detail from the beginning to obtain history.
    pub omitted: bool,
    pub has_more: bool,
    #[cfg_attr(feature = "typescript", ts(type = "number | null"))]
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_u64))]
    pub next_after: Option<u64>,
    #[schemars(range(min = 1, max = 200))]
    pub limit: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct MergeRequestDetailResponse {
    #[serde(flatten)]
    pub merge_request: PublicMergeRequest,
    pub source: MergeRequestRefResponse,
    pub target: MergeRequestRefResponse,
    pub linked_tickets: Vec<MergeRequestLinkedTicketResponse>,
    pub view: MergeRequestReadView,
    pub summary: MergeRequestStatusSummary,
    /// Latest persisted request/grant/verdict observation, independent of publication.
    pub review_attempt: Option<ReviewAttemptStatus>,
    /// Current assignment, including its CAS operation ID, independent of the thread page.
    /// Null means never assigned; a released assignment retains its operation ID and null Worker.
    pub worker_assignment: Option<MergeRequestWorkerAssignedEvent>,
    /// Canonical Workspace Worker reference when retained; never an internal-ID fallback.
    pub worker_resource_key: Option<String>,
    pub event_page: MergeRequestEventPage,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct MergeRequestReadinessResponse {
    pub ready: bool,
    pub blockers: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional = nullable))]
    pub subject_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional = nullable))]
    pub review: Option<ReviewEvent>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(transparent)]
pub struct MergeRequestThreadResponse(pub Vec<MergeRequestThreadEvent>);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OpenMergeRequestRequest {
    pub repository_key: String,
    pub selector_from: String,
    pub selector_to: String,
    #[serde(default)]
    pub summary: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RepairMergeRequestSelectorRequest {
    pub selector_from: String,
    pub reason: String,
    pub explicit_confirmation: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RevokeMergeRequestReviewRequest {
    pub review_event_id: String,
    pub reason: String,
    pub explicit_confirmation: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RegisterReviewerChildSessionRequest {
    pub child_session_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RegisterMergeRequestReviewCapabilityRequest {
    pub ticket_id: String,
    pub child_session_id: String,
    pub capability_token: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubmitMergeRequestReviewRequest {
    pub capability_token: String,
    pub decision: ReviewDecision,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub findings: Vec<ReviewFinding>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RuntimeManagementApiError {
    pub error: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<Diagnostic>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_binding_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_fingerprint: Option<String>,
    #[serde(skip, default = "default_repository_error_status")]
    status: u16,
}

impl RuntimeManagementApiError {
    pub fn trust_conflict(conflict: RuntimeTrustConflictResponse) -> Self {
        Self {
            error: match conflict.error {
                RuntimeTrustConflictKind::StaleBinding => "stale_binding".to_string(),
                RuntimeTrustConflictKind::FingerprintInUse => "fingerprint_in_use".to_string(),
            },
            message: conflict.message,
            diagnostics: Vec::new(),
            current_binding_id: conflict.current_binding_id,
            current_fingerprint: conflict.current_fingerprint,
            status: 409,
        }
    }
}

impl api_macros::HttpError for RuntimeManagementApiError {
    fn status_code(&self) -> u16 {
        self.status
    }
}

impl api_macros::HttpRequestError for RuntimeManagementApiError {
    fn from_request_rejection(status: u16, message: String) -> Self {
        Self::from(RepositoryApiError::from_request_rejection(status, message))
    }
}

impl From<RepositoryApiError> for RuntimeManagementApiError {
    fn from(error: RepositoryApiError) -> Self {
        Self {
            error: error.error,
            message: error.message,
            diagnostics: error.diagnostics,
            current_binding_id: None,
            current_fingerprint: None,
            status: error.status,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RuntimeListResponse {
    pub workspace_id: String,
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_u64))]
    pub limit: usize,
    pub items: Vec<RuntimeSummary>,
    pub source: String,
    #[serde(default)]
    pub diagnostics: Vec<Diagnostic>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceRuntimeListResponse {
    pub workspace_id: String,
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_u64))]
    pub limit: usize,
    pub items: Vec<WorkspaceRuntimeResource>,
    pub source: String,
    #[serde(default)]
    pub diagnostics: Vec<Diagnostic>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RuntimeWorkerListResponse {
    pub workspace_id: String,
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_u64))]
    pub limit: usize,
    pub items: Vec<WorkerSummary>,
    pub source: String,
    #[serde(default)]
    pub diagnostics: Vec<Diagnostic>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RuntimeWorkersQuery {
    pub status: Option<RuntimeWorkersStatusFilter>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeWorkersStatusFilter {
    Stopped,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(
    tag = "kind",
    content = "value",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum RuntimeProfileSelector {
    Builtin(String),
    Named(String),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum RuntimeWorkerSpawnIntent {
    WorkspaceCompanion,
    WorkspaceOrchestrator,
    WorkspaceCoding,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeTicketWorkerRole {
    Intake,
    Orchestrator,
    Worker,
    Reviewer,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum RuntimeWorkerSpawnAcceptanceRequirement {
    SocketReady,
    RunAccepted {
        #[schemars(range(min = 0, max = 9_007_199_254_740_991_usize))]
        expected_segments: usize,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RuntimeWorkerTicketAssignmentRequest {
    /// Observed delegation required for Orchestrator Ticket starts; manual starts omit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orchestrator_assignment_id: Option<String>,

    pub ticket_id: String,
    pub operation_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RuntimeWorkerSpawnWorkingDirectoryRequest {
    pub repository_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selector: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RuntimeWorkerSpawnWorkingDirectoryAttachmentRequest {
    pub alias: String,
    pub working_directory: RuntimeWorkerSpawnWorkingDirectoryRequest,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RuntimeWorkerSpawnRequest {
    /// Omission selects the shared Worker default, independently of Profile.
    #[serde(default)]
    pub authorization: launch_policy::WorkerCreationAuthorization,
    pub control_operation_id: String,
    pub intent: RuntimeWorkerSpawnIntent,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_worker_name: Option<String>,
    /// Opaque Workspace-scoped singleton identity. The Backend, not the Runtime, owns this lease.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub singleton_key: Option<String>,
    pub acceptance: RuntimeWorkerSpawnAcceptanceRequirement,
    pub profile: RuntimeProfileSelector,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub initial_submit: Vec<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub workdir_attachment_requests: Vec<RuntimeWorkerSpawnWorkingDirectoryAttachmentRequest>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RuntimeWorkerSummary {
    pub runtime_id: String,
    pub worker_id: String,
    pub host_id: String,
    #[serde(default)]
    pub display_name: String,
    pub label: String,
    pub profile: Option<String>,
    pub singleton_key: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    pub workspace: WorkerWorkspaceSummary,
    /// Runtime-owned lifecycle, absent when no Runtime observation is available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifecycle: Option<protocol::WorkerLifecycleState>,
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_state: Option<serde_json::Value>,
    pub last_seen_at: Option<String>,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub retention_state: String,
    pub implementation: WorkerImplementationSummary,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub workdir_attachments: Vec<serde_json::Value>,
    #[serde(default)]
    pub diagnostics: Vec<Diagnostic>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RuntimeWorkerShowResponse {
    #[serde(flatten)]
    pub worker: WorkerSummary,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RuntimeWorkerSpawnResponse {
    pub state: WorkerOperationState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker: Option<RuntimeWorkerSummary>,
    #[serde(default)]
    pub acceptance_evidence: Vec<RuntimeWorkerSpawnAcceptanceEvidence>,
    #[serde(default)]
    pub diagnostics: Vec<Diagnostic>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RuntimeWorkerSpawnAcceptanceEvidence {
    pub kind: String,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RuntimeConfigBundleSyncRequest {
    pub bundle: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RuntimeConfigBundleAvailabilityQuery {
    pub digest: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RuntimeConfigBundleResult {
    pub state: WorkerOperationState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub availability: Option<serde_json::Value>,
    #[serde(default)]
    pub diagnostics: Vec<Diagnostic>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RuntimeWorkerInputRequest {
    #[serde(default)]
    pub kind: Option<String>,
    pub content: String,
    /// Stable caller identity for user Submit or Notify; exact retries retain the full input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submission_request_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub segments: Option<Vec<protocol::Segment>>,
}

/// Input acceptance is not model processing or completion. Missing legacy evidence is unknown.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum WorkerInputDisposition {
    Accepted,
    Rejected,
    #[default]
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RuntimeWorkerInputResult {
    /// Correlates the original Submit with later authorized Session outcome observations.
    /// An accepted outcome here is only this response's observation, not a final result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submission: Option<runtime_api::WorkerSubmissionAck>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<protocol::WorkerCommandResult>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_explanation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control: Option<protocol::control_failure::RuntimeControlCause>,
    pub state: WorkerOperationState,
    #[serde(default)]
    pub disposition: WorkerInputDisposition,
    pub runtime_id: String,
    pub worker_id: String,
    #[serde(default)]
    pub diagnostics: Vec<Diagnostic>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkerStopIntent {
    pub expected_observation_token: String,
    pub request_id: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RuntimeWorkerLifecycleRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_intent: Option<WorkerStopIntent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ticket_assignment: Option<RuntimeWorkerTicketAssignmentRequest>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RuntimeWorkerLifecycleResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<protocol::WorkerCommandResult>,
    /// Independent post-operation failures; they do not change the accepted Runtime result.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cleanup_failures: Vec<protocol::startup_failure::StartupFailureAttachment>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_explanation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control: Option<protocol::control_failure::RuntimeControlCause>,
    /// Historical receipt replay, not a new stop or evidence of current state.
    #[serde(default)]
    pub replayed: bool,
    pub state: WorkerOperationState,
    pub runtime_id: String,
    pub worker_id: String,
    #[serde(default)]
    pub diagnostics: Vec<Diagnostic>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RuntimeWorkerCompletionsRequest {
    pub kind: protocol::CompletionKind,
    #[serde(default)]
    pub prefix: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<protocol::CompletionContext>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RuntimeWorkerCompletionsResult {
    pub runtime_id: String,
    pub worker_id: String,
    pub kind: protocol::CompletionKind,
    pub prefix: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<protocol::CompletionContext>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    pub entries: Vec<protocol::CompletionEntry>,
    #[serde(default)]
    pub diagnostics: Vec<Diagnostic>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RestoreTicketAssignmentQuery {
    pub ticket_id: Option<String>,
    pub assignment_operation_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CleanupTargetKind {
    WorkerDelete,
    WorkdirCleanCleanup,
    WorkdirDirtyDiscard,
    WorkdirRecordDelete,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CleanupWorkdirFileStatus {
    Pending,
    Present,
    Active,
    CleanupPending,
    NotFound,
    Corrupted,
    Failed,
    Unknown,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CleanupWorkdirCleanliness {
    Clean,
    Dirty,
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CleanupWorkerCandidate {
    pub target_id: String,
    pub action: CleanupTargetKind,
    pub worker_id: String,
    pub runtime_worker_id: String,
    pub runtime_id: String,
    /// Canonical saved removal selected for retry, not authority to delete a live Worker.
    pub removal_operation_id: Option<String>,
    pub reason: String,
    pub blocking_reason: Option<String>,
    pub pinned: bool,
    pub retention_state: String,
    pub linked_workdir_ids: Vec<String>,
    pub running_linked: bool,
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_u64))]
    pub estimated_reclaim_bytes: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CleanupWorkdirCandidate {
    pub target_id: String,
    pub action: CleanupTargetKind,
    pub workdir_id: String,
    pub runtime_id: String,
    pub repository_key: String,
    pub reason: String,
    pub blocking_reason: Option<String>,
    pub linked_worker_ids: Vec<String>,
    pub linked_running_worker_ids: Vec<String>,
    pub running_linked: bool,
    pub pinned_linked: bool,
    pub file_status: CleanupWorkdirFileStatus,
    pub cleanliness: CleanupWorkdirCleanliness,
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_u64))]
    pub estimated_reclaim_bytes: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RuntimeCleanupPlanResponse {
    pub workspace_id: String,
    pub runtime_id: String,
    pub generated_at: String,
    pub digest: String,
    pub workers: Vec<CleanupWorkerCandidate>,
    pub workdirs: Vec<CleanupWorkdirCandidate>,
    pub diagnostics: Vec<Diagnostic>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExecuteRuntimeCleanupRequest {
    pub expected_plan_digest: String,
    #[serde(default)]
    pub worker_target_ids: Vec<String>,
    #[serde(default)]
    pub workdir_target_ids: Vec<String>,
    #[serde(default)]
    pub confirm_dirty_discard_target_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RuntimeCleanupExecutionResult {
    pub target_id: String,
    pub action: CleanupTargetKind,
    pub status: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removal: Option<WorkerRemovalObservation>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RuntimeCleanupExecutionResponse {
    pub workspace_id: String,
    pub runtime_id: String,
    pub executed_at: String,
    pub results: Vec<RuntimeCleanupExecutionResult>,
    pub plan_after: RuntimeCleanupPlanResponse,
    pub diagnostics: Vec<Diagnostic>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkerRetentionResponse {
    pub workspace_id: String,
    pub runtime_id: String,
    pub worker_id: String,
    pub pinned: bool,
    pub retention_state: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkerFileUploadQuery {
    pub file_name: String,
    pub media_type: String,
    #[serde(default)]
    pub upload_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkerFileUploadResponse {
    pub file: protocol::UploadedFileRef,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkerFileDeleteResponse {
    pub deleted: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AttachmentUploadGrantResponse {
    pub upload_id: String,
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_u64))]
    pub expires_at_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AttachmentUploadCancelResponse {
    pub cancelled: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum RuntimeSourceKind {
    EmbeddedWorkerRuntime,
    RemoteHttp,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum RuntimeSourceStatus {
    Active,
    Reserved,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum RuntimeIdentityAuthority {
    RuntimeRegistryProjection,
    ServerRuntimeConfiguration,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct RuntimeSourceSummary {
    pub kind: RuntimeSourceKind,
    pub status: RuntimeSourceStatus,
    pub identity_authority: RuntimeIdentityAuthority,
    pub note: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
pub struct RuntimeSummary {
    pub runtime_id: String,
    pub label: String,
    pub kind: String,
    pub status: String,
    pub source: RuntimeSourceSummary,
    #[serde(default)]
    pub host_ids: Vec<String>,
    pub worker_creation_available: bool,
    pub os: String,
    pub arch: String,
    #[serde(default)]
    pub diagnostics: Vec<Diagnostic>,
}

/// Binding identity and explicit revocation only. Each signed request authenticates
/// using the current Workspace signing identity, not a stored approval.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct WorkspaceRuntimeBindingSummary {
    pub binding_id: String,
    pub revoked_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct RuntimeManagementSummary {
    pub built_in: bool,
    pub config_managed: bool,
    pub removable: bool,
    pub endpoint_configured: bool,
    pub token_ref_configured: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding: Option<WorkspaceRuntimeBindingSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
pub struct WorkspaceRuntimeResource {
    #[serde(flatten)]
    pub runtime: RuntimeSummary,
    pub management: RuntimeManagementSummary,
    #[serde(skip, default = "default_runtime_mutation_status")]
    #[cfg_attr(feature = "typescript", ts(skip))]
    #[schemars(skip)]
    pub http_status: u16,
}

const fn default_runtime_mutation_status() -> u16 {
    200
}

impl api_macros::HttpSuccess for WorkspaceRuntimeResource {
    fn status_code(&self) -> u16 {
        self.http_status
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum RuntimeTrustKeyStatus {
    Unconfigured,
    Active,
    Revoked,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct RuntimeTrustKeyState {
    pub status: RuntimeTrustKeyStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoked_at: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum RuntimeTrustAuditAction {
    Created,
    Replaced,
    Reactivated,
    Revoked,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct RuntimeTrustAuditEntry {
    pub action: RuntimeTrustAuditAction,
    pub actor_account_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_fingerprint: Option<String>,
    pub binding_id: String,
    pub at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct WorkspaceRuntimeDetail {
    pub workspace_id: String,
    pub runtime: WorkspaceRuntimeResource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    pub trust_key: RuntimeTrustKeyState,
    #[serde(default)]
    pub recent_audit: Vec<RuntimeTrustAuditEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct RuntimeTrustKeyRevealResponse {
    pub public_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct RevokeRuntimeTrustKeyRequest {
    pub expected_binding_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct RemoveRuntimeRequest {
    pub operation_id: String,
    pub expected_binding_id: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum RuntimeRemovalOperationState {
    Pending,
    CleanupPending,
    Succeeded,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct RuntimeRemovalOperationResponse {
    pub operation_id: String,
    pub workspace_id: String,
    pub runtime_id: String,
    pub state: RuntimeRemovalOperationState,
    pub binding_removed: bool,
    pub runtime_registration_removed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_category: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum RuntimeTrustConflictKind {
    StaleBinding,
    FingerprintInUse,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct RuntimeTrustConflictResponse {
    pub error: RuntimeTrustConflictKind,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_binding_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_fingerprint: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct RuntimePublicIdentityBundle {
    pub identity_id: String,
    pub public_key: String,
}

/// Typed enrollment intent. Field order and explicit null display names are part of
/// the canonical signed representation.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct RuntimeEnrollmentIntent {
    /// Immutable canonical UTC request time; fresh proof timestamps do not renew it.
    pub requested_at: String,
    pub workspace_id: String,
    pub workspace_key_id: String,
    pub public_bundle: RuntimePublicIdentityBundle,
    pub endpoint: String,
    pub display_name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct SignedRuntimeEnrollmentRequest {
    pub intent: RuntimeEnrollmentIntent,
    #[serde(
        deserialize_with = "deserialize_enrollment_timestamp",
        serialize_with = "serialize_enrollment_timestamp"
    )]
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_i64))]
    pub issued_at_unix: i64,
    #[serde(
        deserialize_with = "deserialize_enrollment_timestamp",
        serialize_with = "serialize_enrollment_timestamp"
    )]
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_i64))]
    pub expires_at_unix: i64,
    pub signature: String,
}

fn deserialize_enrollment_timestamp<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<i64, D::Error> {
    let value = i64::deserialize(deserializer)?;
    if !(0..=9_007_199_254_740_991).contains(&value) {
        return Err(serde::de::Error::custom(
            "enrollment timestamp exceeds JSON safe-integer range",
        ));
    }
    Ok(value)
}

fn serialize_enrollment_timestamp<S: serde::Serializer>(
    value: &i64,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    if !(0..=9_007_199_254_740_991).contains(value) {
        return Err(serde::ser::Error::custom(
            "enrollment timestamp exceeds JSON safe-integer range",
        ));
    }
    serializer.serialize_i64(*value)
}

pub const RUNTIME_ENROLLMENT_LIFETIME_SECONDS: i64 = 3600;

const RUNTIME_ENROLLMENT_DOMAIN: &[u8] = b"yoi.runtime.enrollment.v1\0";

/// Domain-separated canonical bytes signed by the enrolling Runtime.
pub fn runtime_enrollment_signing_bytes(
    intent: &RuntimeEnrollmentIntent,
    issued: i64,
    expires: i64,
) -> Vec<u8> {
    let mut bytes = RUNTIME_ENROLLMENT_DOMAIN.to_vec();
    bytes.extend(
        serde_json::to_vec(&(intent, issued, expires))
            .expect("typed runtime enrollment signing payload must serialize"),
    );
    bytes
}

/// Stable lowercase SHA-256 hex identity of the typed intent, independent of
/// request timestamps and signature.
pub fn runtime_enrollment_id(intent: &RuntimeEnrollmentIntent) -> String {
    let mut hasher = Sha256::new();
    hasher.update(RUNTIME_ENROLLMENT_DOMAIN);
    hasher.update(
        serde_json::to_vec(intent).expect("typed runtime enrollment intent must serialize"),
    );
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum RuntimeEnrollmentState {
    Expired,
    Pending,
    Approved,
    Rejected,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct RuntimeEnrollment {
    pub enrollment_id: String,
    pub intent: RuntimeEnrollmentIntent,
    pub state: RuntimeEnrollmentState,
    pub binding_id: Option<String>,
    pub binding_current: bool,
    pub connection_test: Option<RuntimeConnectionTestResponse>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct RuntimeEnrollmentListResponse {
    pub items: Vec<RuntimeEnrollment>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum RuntimeEnrollmentDecision {
    Approve,
    Reject,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct RuntimeEnrollmentDecisionRequest {
    pub decision: RuntimeEnrollmentDecision,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct CreateRemoteRuntimeRequest {
    pub public_bundle: RuntimePublicIdentityBundle,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    pub endpoint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_binding_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct UpdateRemoteRuntimeRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    pub endpoint: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum RuntimeConnectionTestStatus {
    Compatible,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum RuntimeConnectionTestFailureKind {
    Authentication,
    Authorization,
    NetworkUnreachable,
    Timeout,
    TlsOrTransport,
    MalformedResponse,
    ProtocolVersionMismatch,
    RuntimeIdentityMismatch,
    Configuration,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
/// Observation of an actual signed ping, not a grant or cached approval.
pub struct RuntimeConnectionTestResponse {
    pub workspace_id: String,
    pub runtime_id: String,
    pub binding_id: String,
    pub checked_at: String,
    pub status: RuntimeConnectionTestStatus,
    pub failure_kind: Option<RuntimeConnectionTestFailureKind>,
    #[schemars(range(min = 0, max = 4_294_967_295_u32))]
    pub expected_protocol_version: u32,
    #[schemars(range(min = 0, max = 4_294_967_295_u32))]
    pub actual_protocol_version: Option<u32>,
    #[serde(default)]
    pub diagnostics: Vec<Diagnostic>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkerControlSubject {
    pub runtime_id: String,
    pub worker_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkerControlRecord {
    pub subject: WorkerControlSubject,
    pub worker: String,
    pub display_name: String,
    pub state: WorkerListState,
    pub relation: String,
    pub permissions: Vec<String>,
}

/// A display projection, never an admission decision or a second state owner.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WorkerListState {
    Idle,
    Running,
    Pausing,
    Paused,
    Cancelling,
    Maintenance,
    NotStarted,
    AwaitingRestore,
    Stopped,
    Creating,
    Restoring,
    Stopping,
    RecoveryRequired,
    Failed,
    Unavailable,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkerControlDetails {
    pub subject: WorkerControlSubject,
    pub worker: String,
    pub state: WorkerListState,
    /// None means no binding-read permission, not an empty attachment set.
    pub workdir_connections: Option<Vec<CurrentWorkerWorkdirAttachmentItem>>,
    pub restore_observation_token: Option<String>,
    pub summary: WorkerLaunchWorkerSummary,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkerControlListResponse {
    pub workspace_id: String,
    #[schemars(range(min = 1, max = 500_usize))]
    pub limit: usize,
    pub items: Vec<WorkerControlRecord>,
    pub truncated: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceWorkerDiscoveryQuery {
    pub cursor: Option<String>,
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_usize))]
    pub limit: Option<usize>,
    pub query: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum WorkerObservationSubjectRef {
    RuntimeWorker {
        runtime_id: String,
        worker_id: String,
    },
    SubWorker {
        name: String,
        session_id: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorkerObservationSubject {
    pub subject: WorkerObservationSubjectRef,
    pub display_name: String,
    pub relation: String,
    pub status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorkerObservationSessionsResponse {
    pub sessions: Vec<WorkerObservationSubject>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct WorkerObservationCaptureResponse {
    pub segment_id: String,
    pub session: protocol::SessionSnapshot,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CompanionTranscriptQuery {
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_usize))]
    pub start: Option<usize>,
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_usize))]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkerRemoveRequest {
    pub target_runtime_id: String,
    pub target_worker_id: String,
    pub reason: String,
}

/// A saved removal intent is not evidence of physical Worker deletion.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum WorkerRemovalState {
    Waiting,
    Held,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum WorkerRemovalPhase {
    AwaitingQuiescence,
    InputHandoff,
    AwaitingEffectsEnd,
    Released,
    Completed,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum WorkerRemovalCause {
    RecordingDisabled,
    SourceUnavailable,
    OwnershipUnknown,
    JobPending,
    JobFailed,
    ExecutionUnconfirmed,
    StorageUnavailable,
}

/// Observation of the current saved removal operation, not a retry or release grant.
/// Even a completed Journal phase does not prove physical Worker deletion.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct WorkerRemovalObservation {
    pub operation_id: String,
    pub state: WorkerRemovalState,
    pub phase: WorkerRemovalPhase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub cause: Option<WorkerRemovalCause>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkerRemoveResponse {
    pub removed: bool,
    pub runtime_id: String,
    pub worker_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<WorkerRemovalState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<WorkerRemovalPhase>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<WorkerRemovalCause>,
}

impl WorkerRemoveResponse {
    pub fn observation(&self) -> Option<WorkerRemovalObservation> {
        Some(WorkerRemovalObservation {
            operation_id: self.operation_id.clone()?,
            state: self.state?,
            phase: self.phase?,
            cause: self.cause,
        })
    }
}

impl api_macros::HttpSuccess for WorkerRemoveResponse {
    fn status_code(&self) -> u16 {
        if self.removed { 200 } else { 202 }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkerRemoveApiError {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostics: Option<Vec<Diagnostic>>,
    /// Only an owner-selected or boundary-validated cause can publish a problem.
    #[serde(skip)]
    #[schemars(skip)]
    control: Option<protocol::control_failure::RuntimeControlCause>,
    #[serde(skip, default = "default_repository_error_status")]
    #[schemars(skip)]
    status: u16,
}

impl WorkerRemoveApiError {
    pub fn new(
        status: u16,
        error: Option<String>,
        code: Option<String>,
        message: Option<String>,
        diagnostics: Option<Vec<Diagnostic>>,
    ) -> Self {
        Self {
            error,
            code,
            message,
            diagnostics,
            control: None,
            status,
        }
    }

    pub fn with_control(mut self, cause: protocol::control_failure::RuntimeControlCause) -> Self {
        self.control = Some(cause);
        self
    }

    pub fn control_cause(&self) -> Option<protocol::control_failure::RuntimeControlCause> {
        self.control
    }
}

impl std::fmt::Display for WorkerRemoveApiError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(
            self.message
                .as_deref()
                .or(self.error.as_deref())
                .or(self.code.as_deref())
                .unwrap_or("Worker removal failed"),
        )
    }
}

impl std::error::Error for WorkerRemoveApiError {}
impl api_macros::HttpError for WorkerRemoveApiError {
    fn custom_response(&self) -> Option<api_macros::HttpErrorResponse> {
        self.control
            .and_then(|cause| control_failure::control_problem(cause).ok())
    }
    fn status_code(&self) -> u16 {
        self.status
    }
}
impl api_macros::reqwest::HttpClientError for WorkerRemoveApiError {
    fn decode_error(
        response: &api_macros::reqwest::ReceivedResponse,
    ) -> Result<Self, api_macros::reqwest::ClientFailure> {
        use api_macros::reqwest::{ClientFailure, DecodeKind};
        let media = response
            .content_type()?
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        if media.eq_ignore_ascii_case(error_contract::problem::PROBLEM_CONTENT_TYPE) {
            let error = runtime_api::RuntimeApiError::decode_error(response)?;
            let cause = error
                .control_cause()
                .ok_or(ClientFailure::UnsupportedErrorResponse {
                    status: response.status().as_u16(),
                })?;
            return Ok(Self::new(
                response.status().as_u16(),
                None,
                Some(cause.reason().into()),
                Some(cause.explanation().into()),
                None,
            )
            .with_control(cause));
        }
        let mut error: Self = response.decode_json(DecodeKind::PublicError)?;
        error.status = response.status().as_u16();
        Ok(error)
    }
}
impl api_macros::HttpRequestError for WorkerRemoveApiError {
    fn from_request_rejection(status: u16, message: String) -> Self {
        Self::new(
            status,
            Some("invalid_worker_remove".to_string()),
            None,
            Some(message),
            None,
        )
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeResourceKind {
    ProfileSourceArchive,
    RepositorySshAccess,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeResourceOperation {
    FetchArchive,
    FetchOnce,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeResourceRedactionPolicy {
    RuntimeInternalOnly,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RuntimeProfileSourceGraphSummary {
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_usize))]
    pub source_count: usize,
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_u64))]
    pub total_source_bytes: u64,
    pub entrypoints: BTreeMap<String, String>,
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_usize))]
    pub import_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RuntimeResourceHandle {
    pub kind: RuntimeResourceKind,
    pub workspace_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_id: Option<String>,
    pub resource_id: String,
    pub digest: String,
    pub operation: RuntimeResourceOperation,
    #[schemars(range(min = -9_007_199_254_740_991_i64, max = 9_007_199_254_740_991_i64))]
    pub expires_at_unix_seconds: i64,
    pub nonce: String,
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_u64))]
    pub max_bytes: u64,
    pub content_type: String,
    pub redaction: RuntimeResourceRedactionPolicy,
    pub audit_correlation_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_source_graph: Option<RuntimeProfileSourceGraphSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RuntimeResourceFetchRequest {
    pub handle: RuntimeResourceHandle,
    pub runtime_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_id: Option<String>,
    pub audit_correlation_id: String,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RuntimeResourceFetchResponse {
    pub kind: RuntimeResourceKind,
    pub resource_id: String,
    pub digest: String,
    pub content_type: String,
    pub bytes: Vec<u8>,
    pub audit_correlation_id: String,
}

impl std::fmt::Debug for RuntimeResourceFetchResponse {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RuntimeResourceFetchResponse")
            .field("kind", &self.kind)
            .field("resource_id", &self.resource_id)
            .field("digest", &self.digest)
            .field("content_type", &self.content_type)
            .field(
                "bytes",
                &format_args!("[REDACTED; {} bytes]", self.bytes.len()),
            )
            .field("audit_correlation_id", &self.audit_correlation_id)
            .finish()
    }
}
impl Drop for RuntimeResourceFetchResponse {
    fn drop(&mut self) {
        self.bytes.fill(0);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum RuntimeResourceFetchApiError {
    Expired,
    Unauthorized {
        message: String,
    },
    UnsupportedKind,
    MissingResource,
    DigestMismatch {
        expected: String,
        actual: String,
    },
    Oversized {
        #[schemars(range(min = 0, max = 9_007_199_254_740_991_u64))]
        max_bytes: u64,
        #[schemars(range(min = 0, max = 9_007_199_254_740_991_u64))]
        actual_bytes: u64,
    },
    ContentTypeMismatch {
        expected: String,
        actual: String,
    },
    Timeout,
    Transport {
        message: String,
    },
    InvalidResponse {
        message: String,
    },
}

impl std::fmt::Display for RuntimeResourceFetchApiError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "Runtime resource fetch failed: {self:?}")
    }
}
impl std::error::Error for RuntimeResourceFetchApiError {}
impl api_macros::HttpError for RuntimeResourceFetchApiError {
    fn status_code(&self) -> u16 {
        match self {
            Self::Expired => 410,
            Self::Unauthorized { .. } => 401,
            Self::MissingResource => 404,
            Self::Timeout => 504,
            Self::Transport { .. } => 502,
            Self::UnsupportedKind
            | Self::DigestMismatch { .. }
            | Self::Oversized { .. }
            | Self::ContentTypeMismatch { .. }
            | Self::InvalidResponse { .. } => 400,
        }
    }
}
impl api_macros::HttpRequestError for RuntimeResourceFetchApiError {
    fn from_request_rejection(_status: u16, message: String) -> Self {
        Self::InvalidResponse { message }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct WorkerWorkspaceSummary {
    pub visibility: String,
    pub identity: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
pub struct WorkerImplementationSummary {
    pub kind: String,
    pub display_hint: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum WorkspaceWorkerSubject {
    RuntimeWorker {
        runtime_id: String,
        worker_id: String,
    },
}

/// Bounded, model-safe projection used by privileged Workspace Worker discovery.
/// Runtime placement appears only in the typed subject required by Worker
/// control operations; provider and launch internals are intentionally omitted.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct WorkspaceWorkerDiscoveryItem {
    pub subject: WorkspaceWorkerSubject,
    pub resource_key: String,
    pub display_name: String,
    pub profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
}

/// Public lifecycle projection for the Workspace Companion endpoint.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum CompanionLifecycleState {
    Idle,
    Running,
    Stopped,
}

/// Public outcome of a Companion message submission.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum CompanionMessageDisposition {
    Accepted,
    Rejected,
}

/// Public, bounded transport metadata for Companion status.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct CompanionTransportSummary {
    pub mode: String,
    pub available: bool,
}

/// Public Workspace Companion status response.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct CompanionStatusResponse {
    pub state: CompanionLifecycleState,
    pub worker: Option<WorkspaceWorkerDiscoveryItem>,
    pub transport: CompanionTransportSummary,
    #[serde(default)]
    pub diagnostics: Vec<Diagnostic>,
}

/// Public Workspace Companion message request.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct CompanionMessageRequest {
    pub content: String,
}

/// Public Workspace Companion cancellation request.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct CompanionCancelRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Public Workspace Companion message response.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct CompanionMessageResponse {
    pub state: CompanionMessageDisposition,
    pub message: String,
}

/// User-visible role accepted in the public Companion transcript.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum CompanionTranscriptRole {
    User,
    Assistant,
}

/// One allowlisted, user-visible Companion transcript item.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct CompanionTranscriptItem {
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_usize))]
    pub sequence: usize,
    pub role: CompanionTranscriptRole,
    pub content: String,
    pub created_at: String,
}

/// Bounded public Companion transcript projection.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct CompanionTranscriptProjection {
    pub state: CompanionLifecycleState,
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_usize))]
    pub start: usize,
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_usize))]
    pub limit: usize,
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_usize))]
    pub total: usize,
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_usize))]
    pub next: Option<usize>,
    pub items: Vec<CompanionTranscriptItem>,
}

#[cfg(feature = "typescript")]
pub fn companion_api_typescript() -> String {
    use ts_rs::TS;

    let config = ts_rs::Config::default();
    let declarations = [
        DiagnosticSeverity::decl(&config),
        Diagnostic::decl(&config),
        WorkspaceWorkerSubject::decl(&config),
        WorkspaceWorkerDiscoveryItem::decl(&config),
        CompanionLifecycleState::decl(&config),
        CompanionMessageDisposition::decl(&config),
        CompanionTransportSummary::decl(&config),
        CompanionStatusResponse::decl(&config),
        CompanionMessageRequest::decl(&config),
        CompanionCancelRequest::decl(&config),
        CompanionMessageResponse::decl(&config),
        CompanionTranscriptRole::decl(&config),
        CompanionTranscriptItem::decl(&config),
        CompanionTranscriptProjection::decl(&config),
    ];

    format!(
        "// Generated by `cargo run -p server-api --features typescript --example generate_companion_api_types`.\n// Do not edit manually.\n\n{}\n",
        declarations
            .into_iter()
            .map(|declaration| format!("export {declaration}"))
            .collect::<Vec<_>>()
            .join("\n\n")
    )
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
pub struct WorkspaceWorkerDiscoveryPage {
    pub workers: Vec<WorkspaceWorkerDiscoveryItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// One Workspace Worker Workdir attachment. `alias` is the stable Worker-local
/// routing key; the nested Workdir id and display name are inventory metadata.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct WorkerWorkdirAttachmentSummary {
    pub alias: String,
    /// Current effective category authority after intersecting the durable link,
    /// source grant, and Ticket target ceilings. This is independent from
    /// provider liveness and may be narrower than the grant ceiling.
    pub effective_permissions: ExternalWorkdirPermissions,
    pub working_directory: WorkingDirectorySummary,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct RuntimeWorkerWorkdirAttachmentSummary {
    pub alias: String,
    pub working_directory: RuntimeWorkingDirectorySummary,
}

/// Workspace-authoritative Worker projection.
///
/// `resource_key` is required here even though Runtime-internal Worker summaries
/// do not carry one. The Workspace Server must resolve it from Workspace
/// authority before constructing this response.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
pub struct WorkerSummary {
    /// Saved removal progress remains observable across reloads and subscriptions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub removal: Option<WorkerRemovalObservation>,
    /// Opaque Runtime-owned observation fence used by explicit Restore intent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional = nullable))]
    pub restore_observation_token: Option<String>,
    pub runtime_id: String,
    pub worker_id: String,
    pub resource_key: String,
    pub host_id: String,
    #[serde(default)]
    pub display_name: String,
    pub label: String,
    pub profile: Option<String>,
    pub singleton_key: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    pub workspace: WorkerWorkspaceSummary,
    /// Freshness of the Runtime observation used to construct `worker_state`.
    /// `Unavailable` means no current controller snapshot is being asserted.
    pub availability: protocol::subscription::SubscriptionWorkerAvailability,
    /// Runtime-owned lifecycle, absent when no Runtime observation is available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifecycle: Option<protocol::WorkerLifecycleState>,
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub worker_state: Option<protocol::WorkerStateSnapshot>,
    pub last_seen_at: Option<String>,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub retention_state: String,
    pub implementation: WorkerImplementationSummary,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub workdir_attachments: Vec<WorkerWorkdirAttachmentSummary>,
    #[serde(default)]
    pub diagnostics: Vec<Diagnostic>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct WorkerListResponse {
    pub workspace_id: String,
    #[cfg_attr(feature = "typescript", ts(type = "number"))]
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_usize))]
    pub limit: usize,
    pub items: Vec<WorkerSummary>,
    pub source: String,
    #[serde(default)]
    pub diagnostics: Vec<Diagnostic>,
}

/// Runtime-owned Worker summary embedded in Worker launch responses.
///
/// This preserves the existing launch wire shape. Workspace-owned Worker list
/// and detail responses use [`WorkerSummary`] instead.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct WorkerLaunchWorkerSummary {
    pub runtime_id: String,
    pub worker_id: String,
    pub host_id: String,
    pub display_name: String,
    pub label: String,
    pub profile: Option<String>,
    pub singleton_key: Option<String>,
    pub tags: Vec<String>,
    pub workspace: WorkerWorkspaceSummary,
    /// Runtime-owned lifecycle, absent when no Runtime observation is available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifecycle: Option<protocol::WorkerLifecycleState>,
    pub state: String,
    pub last_seen_at: Option<String>,
    pub pinned: bool,
    pub retention_state: String,
    pub implementation: WorkerImplementationSummary,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub workdir_attachments: Vec<RuntimeWorkerWorkdirAttachmentSummary>,
    #[serde(default)]
    pub diagnostics: Vec<Diagnostic>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct WorkerLaunchOptionsResponse {
    pub workspace_id: String,
    pub runtimes: Vec<WorkerLaunchRuntimeOption>,
    pub default_profile: Option<String>,
    pub profiles: Vec<WorkerLaunchProfileCandidate>,
    pub repositories: Vec<WorkingDirectoryRepositoryOption>,
    pub working_directories: Vec<WorkingDirectorySummary>,
    pub diagnostics: Vec<Diagnostic>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct WorkerLaunchRuntimeOption {
    pub runtime_id: String,
    pub display_name: String,
    pub built_in: bool,
    pub worker_creation_available: bool,
    /// Whether this Runtime supports explicitly selected Workdir attachments.
    /// Workdirs are optional for generic launches; embedded Runtime does not support them.
    pub supports_workdir_attachments: bool,
    pub status: String,
    pub diagnostics: Vec<Diagnostic>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct WorkerLaunchProfileCandidate {
    pub id: String,
    pub label: String,
    pub description: String,
    pub feature_connections: WorkerLaunchFeatureConnectionOptions,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct WorkerLaunchFeatureConnectionOptions {
    pub subjektiv: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct WorkingDirectoryRepositoryOption {
    pub repository_key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional = nullable))]
    pub default_selector: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct BrowserWorkerWorkingDirectorySelection {
    /// Stable Worker-local routing alias.
    pub alias: String,
    pub working_directory_id: String,
    #[serde(default)]
    pub relative_cwd: Option<String>,
}

/// Caller-authored Feature initialization intent. Each registered Feature owns
/// its payload codec and authorization; no resolved Host attachment is accepted here.
pub type WorkspaceWorkerFeatureConnectionsRequest =
    protocol::feature_initialization::FeatureInitializations;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct CreateWorkspaceWorkerRequest {
    pub runtime_id: String,
    pub display_name: String,
    /// Opaque Workspace-scoped singleton identity. Possession does not grant Worker access.
    #[serde(default)]
    pub singleton_key: Option<String>,
    #[serde(default)]
    pub profile: Option<String>,
    #[serde(default)]
    pub initial_submit: Vec<protocol::Segment>,
    #[serde(default)]
    pub workdir_attachments: Vec<BrowserWorkerWorkingDirectorySelection>,
    /// Explicit product Feature connections. Backend validation turns these into
    /// trusted host attachments; Runtime and Profile inputs cannot self-attest them.
    pub feature_connections: WorkspaceWorkerFeatureConnectionsRequest,
    /// Caller-chosen idempotency key for ordinary Worker creation.
    /// Account-origin creation requires it; Worker-origin creation binds it through
    /// the authenticated worker-control reservation. Exact retries retain the same
    /// key and full input.
    #[serde(default)]
    pub control_operation_id: Option<String>,
    /// Omission selects the shared Worker default; Host authenticates the issuer separately.
    #[serde(default)]
    pub authorization: launch_policy::WorkerCreationAuthorization,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct BrowserCreateWorkerResponse {
    pub workspace_id: String,
    pub runtime_id: String,
    pub worker_id: String,
    pub console_href: String,
    pub worker: WorkerLaunchWorkerSummary,
    pub diagnostics: Vec<Diagnostic>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct BrowserWorkspaceOrchestratorResponse {
    pub workspace_id: String,
    pub online: bool,
    pub disposition: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional = nullable))]
    pub worker: Option<WorkerLaunchWorkerSummary>,
    pub diagnostics: Vec<Diagnostic>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WorkerOperationState {
    Unknown,
    Accepted,
    Unsupported,
    Rejected,
}

/// Cross-layer outcome of an explicit Worker restore operation.
///
/// `Rejected` is reserved for read-only preflight failures. Once live restore
/// work starts, distinguish confirmed `RolledBack`, unresolved
/// `ReconciliationRequired`, and a later Stop's `Superseded` outcome.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum WorkerRestoreState {
    Accepted,
    Rejected,
    RolledBack,
    /// A later Stop superseded this restore; neither rollback nor prior Accepted is asserted.
    Superseded,
    ReconciliationRequired,
}

/// One explicit Restore intent. Retries retain both fields; conflicts require a
/// fresh observation and a deliberate new intent, not automatic token replacement.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct WorkerRestoreRequest {
    pub expected_observation_token: String,
    pub request_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct WorkerRestoreResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub startup: Option<protocol::startup_failure::StartupFailureObservations>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_explanation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control: Option<protocol::control_failure::RuntimeControlCause>,
    pub state: WorkerRestoreState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional = nullable))]
    pub worker: Option<WorkerSummary>,
    #[serde(default)]
    pub diagnostics: Vec<Diagnostic>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct WorkerRestoreResponse {
    pub workspace_id: String,
    pub runtime_id: String,
    pub worker_id: String,
    pub result: WorkerRestoreResult,
}

pub const MEMORY_API_MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
pub const MEMORY_API_MAX_DOCUMENT_BYTES: usize = 4 * 1024 * 1024;
pub const MEMORY_API_MAX_COLLECTION_ITEMS: usize = 500;
pub const MEMORY_API_MAX_STRING_BYTES: usize = 1024 * 1024;
pub const MEMORY_API_MAX_IDENTIFIER_BYTES: usize = 512;

/// Candidate kinds shared by Subject Memory projections.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum MemoryCandidateKind {
    Preference,
    WorkingAssumption,
    Constraint,
    Decision,
    OpenQuestion,
    Lesson,
}

/// Typed, bounded provenance classification for public Memory evidence anchors.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum MemoryEvidenceOriginKind {
    HumanInput,
    WorkerInput,
    FlowInstruction,
    BackendInstruction,
    ModelOutput,
    ToolOutput,
    DerivedSummary,
    LegacyUnknown,
}

/// Bounded origin metadata copied from one typed Memory evidence anchor.
///
/// This is provenance only. It carries no message body, prompt, reasoning,
/// secret, tool output, or authorization authority.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(optional_fields = nullable))]
#[serde(deny_unknown_fields)]
pub struct MemoryEvidenceOrigin {
    pub kind: MemoryEvidenceOriginKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flow_selector: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flow_definition_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional, type = "number | null"))]
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_u64))]
    pub flow_definition_fingerprint: Option<String>,
}

#[cfg(feature = "typescript")]
pub fn memory_api_typescript() -> String {
    use ts_rs::TS;

    let config = ts_rs::Config::default();
    let declarations = [
        DiagnosticSeverity::decl(&config),
        Diagnostic::decl(&config),
        MemoryCandidateKind::decl(&config),
        MemoryEvidenceOriginKind::decl(&config),
        MemoryEvidenceOrigin::decl(&config),
        authorization::PermissionResource::decl(&config),
        authorization::ScopedPermission::decl(&config),
        authorization::SubjectPermissions::decl(&config),
        authorization::SubjectPermissionsUpdate::decl(&config),
        authorization::PermissionResourceKind::decl(&config),
        authorization::PermissionOperationAvailability::decl(&config),
        authorization::PermissionOperationDescriptor::decl(&config),
        SubjectPermissionsResponse::decl(&config),
        SubjectPermissionsMutationResponse::decl(&config),
        SubjectPermissionInterruption::decl(&config),
        authorization::PermissionReferenceEncoding::decl(&config),
        authorization::CurrentSubjectPolicy::decl(&config),
        subject_policy::SubjectPermissionPolicyMutation::decl(&config),
        subject_policy::SubjectPermissionPolicyAction::decl(&config),
        subject_policy::SubjectPermissionPolicyResponse::decl(&config),
        subject_policy::SubjectPermissionPolicyMutationResponse::decl(&config),
    ];
    // These browser DTOs include nested types owned by `memory` and the Worker
    // launch API. Keep their exported names explicit so the generated Web
    // contract remains stable without requiring those crates to depend on
    // `ts-rs` solely for this read-only projection.
    let subjektiv_browser_declarations = r#"export type SubjektivSubjectState = "active" | "retired";

export type SubjektivSubjectCreateRequest = { operation_id: string, role: string, behavior_md?: string, };

export type SubjektivSubjectDeleteRequest = { operation_id: string, };

export type SubjektivSubjectDeleteResponse = { subject_id: string, operation_id: string, completed: boolean, };

export type SubjektivSubjectBehaviorUpdateRequest = { expected_behavior_md: string, behavior_md: string, };

export type SubjektivSubjectResponse = { id: string, role: string, behavior_md: string, state: SubjektivSubjectState, memory_fingerprint: string, created_at: string, updated_at: string, current_body?: import("./subject-body-api.ts").SubjectBodyRef | null, current_worker_diagnostics?: Array<Diagnostic>, current_worker?: | import("./worker-launch-api.ts").WorkerLaunchWorkerSummary | null, };

export type SubjektivSubjectListResponse = { limit: number, items: Array<SubjektivSubjectResponse>, next_cursor?: string | null, has_more: boolean, };

export type SubjektivMemoryState = "active" | "resolved" | "retracted";

export type SubjektivMemoryChangeRef = { memory_id: string, change_id: string, };

export type SubjektivResidentSurfaceAvailability = "ungenerated" | "stale" | "failed" | "ready";

export type SubjektivResidentSurfaceSnapshot = { snapshot_id: string, body_md: string, memory_refs: Array<SubjektivMemoryChangeRef>, built_from_memory_fingerprint: string, created_at: string, };

export type SubjektivResidentSurfaceResponse = { subject_id: string, availability: SubjektivResidentSurfaceAvailability, snapshot?: SubjektivResidentSurfaceSnapshot | null, };

export type SubjektivMemoryQueryItem = { id: string, change_id: string, kind: MemoryCandidateKind, state: SubjektivMemoryState, claim: string, excerpt: string, updated_at: string, };

export type SubjektivMemoryQueryResponse = { items: Array<SubjektivMemoryQueryItem>, next_cursor?: string | null, has_more: boolean, };

export type SubjektivMemoryEvidence = { id: string, kind: string, entry_range?: [number, number] | null, origin?: MemoryEvidenceOrigin | null, excerpt?: string | null, summary?: string | null, };

export type SubjektivMemorySourceEvidenceRef = { session_id?: string | null, segment_id?: string | null, entry_range?: [number, number] | null, evidence_id?: string | null, origin?: MemoryEvidenceOrigin | null, evidence_kind?: string | null, label?: string | null, summary?: string | null, };

export type SubjektivMemoryEvidenceCandidate = { candidate_id: string, evidence: Array<SubjektivMemoryEvidence>, evidence_total: number, evidence_truncated: boolean, source_refs: Array<SubjektivMemorySourceEvidenceRef>, source_refs_total: number, source_refs_truncated: boolean, };

export type SubjektivMemoryReadResponse = { memory_id: string, change_id: string, current_change_id: string, kind: MemoryCandidateKind, state: SubjektivMemoryState, claim: string, body_md: string, why_useful: string, staleness?: string | null, change_reason: string, created_at: string, updated_at: string, body_offset: number, body_byte_offset: number, body_next_offset?: number | null, body_next_byte_offset?: number | null, body_truncated: boolean, source_candidate_ids: Array<string>, source_candidates: Array<SubjektivMemoryEvidenceCandidate>, derived_from: Array<SubjektivMemoryChangeRef>, evidence_next_cursor?: string | null, evidence_has_more: boolean, };

export type SubjektivMemoryChangeItem = { change_id: string, kind: MemoryCandidateKind, state: SubjektivMemoryState, claim: string, change_reason: string, updated_at: string, };

export type SubjektivMemoryListChangesResponse = { memory_id: string, current_change_id: string, items: Array<SubjektivMemoryChangeItem>, next_cursor?: string | null, has_more: boolean, };"#;

    let limits = format!(
        "export const MEMORY_API_LIMITS = {{\n  maxResponseBytes: {MEMORY_API_MAX_RESPONSE_BYTES},\n  maxDocumentBytes: {MEMORY_API_MAX_DOCUMENT_BYTES},\n  maxCollectionItems: {MEMORY_API_MAX_COLLECTION_ITEMS},\n  maxStringBytes: {MEMORY_API_MAX_STRING_BYTES},\n  maxIdentifierBytes: {MEMORY_API_MAX_IDENTIFIER_BYTES},\n}} as const;"
    );
    let subjektiv_limits = format!(
        "export const SUBJEKTIV_API_LIMITS = {{\n  maxBehaviorBytes: {SUBJEKTIV_MAX_BEHAVIOR_BYTES},\n}} as const;"
    );
    format!(
        "// Generated from server-api. Do not edit by hand.\n// Regenerate: cargo run -q -p server-api --features typescript --example generate_memory_api_types > web/workspace/src/lib/generated/memory-api.ts\n\nimport type {{ PermissionAssignment, PermissionCatalog, PermissionResolution }} from \"./feature-permissions.generated.ts\";\n\n{limits}\n\n{subjektiv_limits}\n\n{}\n\n{subjektiv_browser_declarations}\n",
        declarations
            .into_iter()
            .map(|declaration| format!("export {declaration}"))
            .collect::<Vec<_>>()
            .join("\n\n")
    )
}

/// Public metadata for one Workspace-scoped Repository SSH credential.
///
/// Secret references and secret material are deliberately not part of this DTO.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct RepositorySshCredential {
    pub credential_id: String,
    pub workspace_id: String,
    pub name: String,
    pub public_key_algorithm: String,
    pub public_key_fingerprint: String,
    pub status: String,
    pub created_at: String,
    pub rotated_at: Option<String>,
    #[serde(default)]
    pub referenced_repositories: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(transparent)]
pub struct RepositorySshCredentialListResponse(pub Vec<RepositorySshCredential>);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct CreateRepositorySshCredentialRequest {
    pub operation_id: String,
    pub credential_id: String,
    pub name: String,
    pub private_key: String,
    #[serde(default)]
    pub passphrase: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct GenerateRepositorySshCredentialRequest {
    pub operation_id: String,
    pub credential_id: String,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct RepositorySshPublicKey {
    pub credential_id: String,
    pub public_key_algorithm: String,
    pub public_key_fingerprint: String,
    pub public_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct RotateRepositorySshCredentialRequest {
    pub operation_id: String,
    pub expected_public_key_fingerprint: String,
    pub private_key: String,
    #[serde(default)]
    pub passphrase: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct DeleteRepositorySshCredentialRequest {
    pub operation_id: String,
    pub expected_public_key_fingerprint: String,
}

/// Public metadata for an explicitly pinned SSH host key.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct RepositorySshHostTrust {
    pub host_trust_id: String,
    pub workspace_id: String,
    pub hostname: String,
    pub port: u16,
    pub key_algorithm: String,
    pub host_key: String,
    pub fingerprint: String,
    pub created_at: String,
    pub updated_at: String,
    #[serde(default)]
    pub referenced_repositories: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(transparent)]
pub struct RepositorySshHostTrustListResponse(pub Vec<RepositorySshHostTrust>);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct PutRepositorySshHostTrustRequest {
    pub operation_id: String,
    pub host_trust_id: String,
    pub hostname: String,
    pub port: u16,
    pub host_key: String,
    #[serde(default)]
    pub expected_fingerprint: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RepositorySshHostTrustMutationResponse {
    #[serde(flatten)]
    pub host_trust: RepositorySshHostTrust,
    #[serde(skip)]
    #[schemars(skip)]
    pub created: bool,
}

impl api_macros::HttpSuccess for RepositorySshHostTrustMutationResponse {
    fn status_code(&self) -> u16 {
        if self.created { 201 } else { 200 }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct DeleteRepositorySshHostTrustRequest {
    pub operation_id: String,
    pub expected_fingerprint: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(rename_all = "snake_case"))]
#[serde(rename_all = "snake_case")]
pub enum RepositoryAccessMode {
    ReadOnly,
    ReadWrite,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct RepositorySshAccessBinding {
    pub repository_key: String,
    pub credential_id: String,
    pub host_trust_id: String,
    pub access: RepositoryAccessMode,
}

/// Secret-free active Repository access projection consumed by later Runtime work.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct RepositoryAccessProjection {
    pub workspace_id: String,
    pub projection_digest: String,
    pub bindings: Vec<RepositorySshAccessBinding>,
}

pub const SKILL_CATALOG_AUTHORITY: &str = "workspace-config-skills-v1";
pub const SKILL_API_MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;
pub const SKILL_API_MAX_CATALOG_ENTRIES: usize = 500;
pub const SKILL_API_MAX_OVERRIDES: usize = 64;
pub const SKILL_API_MAX_DIAGNOSTICS: usize = 100;
pub const SKILL_API_MAX_RESOURCES: usize = 500;
pub const SKILL_API_MAX_ALLOWED_TOOLS: usize = 100;
pub const SKILL_API_MAX_NAME_BYTES: usize = 128;
pub const SKILL_API_MAX_LABEL_BYTES: usize = 4_096;
pub const SKILL_API_MAX_BODY_BYTES: usize = 1_048_576;
pub const SKILL_API_MAX_PATH_BYTES: usize = 1_024;
pub const SKILL_API_MAX_DIGEST_BYTES: usize = 128;
pub const SKILL_API_MAX_RESPONSE_BYTES: usize = 2_097_152;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(rename_all = "snake_case"))]
#[serde(rename_all = "snake_case")]
pub enum SkillDiagnosticSeverity {
    Error,
    Warning,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct SkillDiagnostic {
    pub severity: SkillDiagnosticSeverity,
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub source: Option<String>,
}

impl SkillDiagnostic {
    pub fn error(
        code: impl Into<String>,
        message: impl Into<String>,
        source: Option<String>,
    ) -> Self {
        Self {
            severity: SkillDiagnosticSeverity::Error,
            code: code.into(),
            message: message.into(),
            source,
        }
    }

    pub fn warning(
        code: impl Into<String>,
        message: impl Into<String>,
        source: Option<String>,
    ) -> Self {
        Self {
            severity: SkillDiagnosticSeverity::Warning,
            code: code.into(),
            message: message.into(),
            source,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(rename_all = "snake_case"))]
#[serde(rename_all = "snake_case")]
pub enum SkillSourceKind {
    Builtin,
    Workspace,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct SkillProvenance {
    pub kind: SkillSourceKind,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub virtual_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub source_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub tree_digest: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(rename_all = "snake_case"))]
#[serde(rename_all = "snake_case")]
pub enum SkillActivationStatus {
    Active,
    Inactive,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(rename_all = "snake_case"))]
#[serde(rename_all = "snake_case")]
pub enum SkillProjectionStatus {
    Valid,
    Invalid,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct SkillProjectionIdentity {
    pub tree_digest: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct SkillResourceRef {
    pub kind: String,
    pub name: String,
    pub supported: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub diagnostic: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct SkillCatalogEntry {
    pub name: String,
    pub description: String,
    pub activation_status: SkillActivationStatus,
    pub projection_status: SkillProjectionStatus,
    pub provenance: SkillProvenance,
    pub overrides: Vec<SkillProvenance>,
    pub diagnostics: Vec<SkillDiagnostic>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct SkillCatalogResponse {
    pub authority: String,
    pub projection: SkillProjectionIdentity,
    pub entries: Vec<SkillCatalogEntry>,
    pub diagnostics: Vec<SkillDiagnostic>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct SkillDetailResponse {
    pub authority: String,
    pub projection: SkillProjectionIdentity,
    pub name: String,
    pub description: String,
    pub provenance: SkillProvenance,
    pub overrides: Vec<SkillProvenance>,
    pub diagnostics: Vec<SkillDiagnostic>,
    pub activation_status: SkillActivationStatus,
    pub projection_status: SkillProjectionStatus,
    pub body: String,
    pub allowed_tools: Vec<String>,
    pub allowed_tools_status: String,
    pub resources: Vec<SkillResourceRef>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct SkillActivationResponse {
    pub name: String,
    pub provenance: SkillProvenance,
    #[serde(default)]
    pub diagnostics: Vec<SkillDiagnostic>,
    pub body: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillApiValidationError {
    CollectionTooLarge,
    StringTooLarge,
    InvalidProjectionIdentity,
    InvalidProvenance,
    InvalidVirtualPath,
    StaleProjection,
}

impl std::fmt::Display for SkillApiValidationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let message = match self {
            Self::CollectionTooLarge => "Skill API collection exceeds its limit",
            Self::StringTooLarge => "Skill API string exceeds its limit",
            Self::InvalidProjectionIdentity => "Skill API projection identity is invalid",
            Self::InvalidProvenance => "Skill API provenance is invalid",
            Self::InvalidVirtualPath => "Skill API virtual path is invalid",
            Self::StaleProjection => "Workspace Skill projection is stale",
        };
        formatter.write_str(message)
    }
}

impl std::error::Error for SkillApiValidationError {}

impl SkillProjectionIdentity {
    fn validate(&self) -> Result<(), SkillApiValidationError> {
        validate_nonempty_string(&self.tree_digest, SKILL_API_MAX_DIGEST_BYTES)
            .map_err(|_| SkillApiValidationError::InvalidProjectionIdentity)
    }
}

impl SkillProvenance {
    fn validate(
        &self,
        projection: &SkillProjectionIdentity,
    ) -> Result<(), SkillApiValidationError> {
        validate_nonempty_string(&self.id, SKILL_API_MAX_LABEL_BYTES)?;
        validate_optional_string(self.virtual_path.as_deref(), SKILL_API_MAX_PATH_BYTES)?;
        validate_optional_string(self.source_digest.as_deref(), SKILL_API_MAX_DIGEST_BYTES)?;
        validate_optional_string(self.tree_digest.as_deref(), SKILL_API_MAX_DIGEST_BYTES)?;

        let expected_prefix = match self.kind {
            SkillSourceKind::Builtin => "builtin:",
            SkillSourceKind::Workspace => "workspace:",
        };
        if !self.id.starts_with(expected_prefix)
            || self
                .virtual_path
                .as_deref()
                .is_none_or(|path| !is_virtual_path(path))
            || self.source_digest.is_none()
        {
            return Err(SkillApiValidationError::InvalidProvenance);
        }

        match self.kind {
            SkillSourceKind::Builtin => {
                if self.tree_digest.is_some() {
                    return Err(SkillApiValidationError::InvalidProvenance);
                }
            }
            SkillSourceKind::Workspace => {
                let Some(tree_digest) = self.tree_digest.as_deref() else {
                    return Err(SkillApiValidationError::InvalidProvenance);
                };
                if tree_digest != projection.tree_digest {
                    return Err(SkillApiValidationError::StaleProjection);
                }
            }
        }
        Ok(())
    }
}

impl SkillCatalogEntry {
    fn validate(
        &self,
        projection: &SkillProjectionIdentity,
    ) -> Result<(), SkillApiValidationError> {
        validate_nonempty_string(&self.name, SKILL_API_MAX_NAME_BYTES)?;
        validate_string(&self.description, SKILL_API_MAX_LABEL_BYTES)?;
        validate_collection(&self.overrides, SKILL_API_MAX_OVERRIDES)?;
        validate_diagnostics(&self.diagnostics)?;
        self.provenance.validate(projection)?;
        for provenance in &self.overrides {
            provenance.validate(projection)?;
        }
        Ok(())
    }
}

impl SkillCatalogResponse {
    pub fn validate(&self) -> Result<(), SkillApiValidationError> {
        validate_nonempty_string(&self.authority, SKILL_API_MAX_LABEL_BYTES)?;
        if self.authority != SKILL_CATALOG_AUTHORITY {
            return Err(SkillApiValidationError::InvalidProjectionIdentity);
        }
        self.projection.validate()?;
        validate_collection(&self.entries, SKILL_API_MAX_CATALOG_ENTRIES)?;
        validate_diagnostics(&self.diagnostics)?;
        for entry in &self.entries {
            entry.validate(&self.projection)?;
        }
        Ok(())
    }
}

impl SkillDetailResponse {
    pub fn validate(&self) -> Result<(), SkillApiValidationError> {
        validate_nonempty_string(&self.authority, SKILL_API_MAX_LABEL_BYTES)?;
        if self.authority != SKILL_CATALOG_AUTHORITY {
            return Err(SkillApiValidationError::InvalidProjectionIdentity);
        }
        self.projection.validate()?;
        validate_nonempty_string(&self.name, SKILL_API_MAX_NAME_BYTES)?;
        validate_string(&self.description, SKILL_API_MAX_LABEL_BYTES)?;
        validate_string(&self.body, SKILL_API_MAX_BODY_BYTES)?;
        validate_strings(
            &self.allowed_tools,
            SKILL_API_MAX_ALLOWED_TOOLS,
            SKILL_API_MAX_LABEL_BYTES,
        )?;
        validate_nonempty_string(&self.allowed_tools_status, SKILL_API_MAX_LABEL_BYTES)?;
        validate_resources(&self.resources)?;
        validate_collection(&self.overrides, SKILL_API_MAX_OVERRIDES)?;
        validate_diagnostics(&self.diagnostics)?;
        self.provenance.validate(&self.projection)?;
        for provenance in &self.overrides {
            provenance.validate(&self.projection)?;
        }
        Ok(())
    }
}

fn validate_collection<T>(values: &[T], limit: usize) -> Result<(), SkillApiValidationError> {
    if values.len() <= limit {
        Ok(())
    } else {
        Err(SkillApiValidationError::CollectionTooLarge)
    }
}

fn validate_string(value: &str, limit: usize) -> Result<(), SkillApiValidationError> {
    if value.len() <= limit {
        Ok(())
    } else {
        Err(SkillApiValidationError::StringTooLarge)
    }
}

fn validate_nonempty_string(value: &str, limit: usize) -> Result<(), SkillApiValidationError> {
    validate_string(value, limit)?;
    if value.is_empty() {
        Err(SkillApiValidationError::StringTooLarge)
    } else {
        Ok(())
    }
}

fn validate_optional_string(
    value: Option<&str>,
    limit: usize,
) -> Result<(), SkillApiValidationError> {
    if let Some(value) = value {
        validate_nonempty_string(value, limit)?;
    }
    Ok(())
}

fn validate_strings(
    values: &[String],
    collection_limit: usize,
    string_limit: usize,
) -> Result<(), SkillApiValidationError> {
    validate_collection(values, collection_limit)?;
    for value in values {
        validate_nonempty_string(value, string_limit)?;
    }
    Ok(())
}

fn validate_resources(resources: &[SkillResourceRef]) -> Result<(), SkillApiValidationError> {
    validate_collection(resources, SKILL_API_MAX_RESOURCES)?;
    for resource in resources {
        validate_nonempty_string(&resource.kind, SKILL_API_MAX_LABEL_BYTES)?;
        validate_nonempty_string(&resource.name, SKILL_API_MAX_PATH_BYTES)?;
        if !is_virtual_path(&resource.name) {
            return Err(SkillApiValidationError::InvalidVirtualPath);
        }
        validate_optional_string(resource.diagnostic.as_deref(), SKILL_API_MAX_LABEL_BYTES)?;
    }
    Ok(())
}

fn is_virtual_path(value: &str) -> bool {
    !value.starts_with('/')
        && !value.contains('\\')
        && value
            .split('/')
            .all(|component| !component.is_empty() && component != "." && component != "..")
}

fn validate_diagnostics(diagnostics: &[SkillDiagnostic]) -> Result<(), SkillApiValidationError> {
    validate_collection(diagnostics, SKILL_API_MAX_DIAGNOSTICS)?;
    for diagnostic in diagnostics {
        validate_nonempty_string(&diagnostic.code, SKILL_API_MAX_LABEL_BYTES)?;
        validate_nonempty_string(&diagnostic.message, SKILL_API_MAX_LABEL_BYTES)?;
        validate_optional_string(diagnostic.source.as_deref(), SKILL_API_MAX_PATH_BYTES)?;
    }
    Ok(())
}

#[cfg(feature = "typescript")]
pub fn normalized_typescript(generated: String) -> String {
    let mut normalized = generated
        .lines()
        .map(str::trim_end)
        .collect::<Vec<_>>()
        .join("\n");
    normalized.push('\n');
    normalized
}

#[cfg(feature = "typescript")]
pub fn legacy_catalog_typescript() -> String {
    use ts_rs::TS;

    let config = ts_rs::Config::default();
    let declarations = [
        WorkspaceSummary::decl(&config),
        WorkspaceCatalogListResponse::decl(&config),
        WorkspaceMemberListQuery::decl(&config),
        WorkspaceMember::decl(&config),
        WorkspaceMemberListResponse::decl(&config),
        WorkspaceMemberAddRequest::decl(&config),
        WorkspaceMemberRemoveRequest::decl(&config),
        WorkspaceMemberMutationResponse::decl(&config),
        WorkspaceRepositoryRecord::decl(&config),
        WorkspaceCreateResponse::decl(&config),
        WorkspaceAuthConfig::decl(&config),
        WorkspacePermissionSummary::decl(&config),
        WorkspaceDeletionState::decl(&config),
        WorkspaceDeletionBlockerKind::decl(&config),
        WorkspaceDeletionBlocker::decl(&config),
        WorkspaceDeletionResourceCounts::decl(&config),
        WorkspaceDeletionPreflightResponse::decl(&config),
        WorkspaceDeletionRequest::decl(&config),
        WorkspaceDeletionOperationResponse::decl(&config),
        DiagnosticSeverity::decl(&config),
        Diagnostic::decl(&config),
        WorkspaceExtensionPointState::decl(&config),
        WorkspaceExtensionPoints::decl(&config),
        WorkspaceResponse::decl(&config),
        WorkspaceMetadataSettingsResponse::decl(&config),
        UpdateWorkspaceMetadataRequest::decl(&config),
        WorkspaceMetadataMutationResponse::decl(&config),
        WorkspaceSigningIdentityState::decl(&config),
        WorkspaceSigningIdentityPublic::decl(&config),
        WorkspacePublicIdentityBundle::decl(&config),
        WorkspaceSigningIdentityResponse::decl(&config),
        ConfigContentType::decl(&config),
        ConfigEntry::decl(&config),
        ConfigTreeSnapshot::decl(&config),
        ConfigTreeChange::decl(&config),
        ConfigProjectionValidator::decl(&config),
        ConfigSchemaContribution::decl(&config),
        WorkspaceConfigSchemaBundle::decl(&config),
        ToolchainContract::decl(&config),
        WorkspaceConfigTreeResponse::decl(&config),
        ConfigCommitRequest::decl(&config),
        WorkspaceConfigAccess::decl(&config),
        WorkspaceConfigNodeKind::decl(&config),
        WorkspaceConfigFailureClassification::decl(&config),
        WorkspaceConfigAttachRequest::decl(&config),
        WorkspaceConfigAttachment::decl(&config),
        WorkspaceConfigCurrentResponse::decl(&config),
        WorkspaceConfigObserveRequest::decl(&config),
        WorkspaceConfigNode::decl(&config),
        WorkspaceConfigObserveResponse::decl(&config),
        WorkspaceConfigReadRequest::decl(&config),
        WorkspaceConfigReadResponse::decl(&config),
        WorkspaceConfigCommitRequest::decl(&config),
        WorkspaceConfigCommitResponse::decl(&config),
        WorkspaceConfigApiError::decl(&config),
        WorkspaceConfigGrantCreateRequest::decl(&config),
        WorkspaceConfigGrantResponse::decl(&config),
        ProfileSettingsResponse::decl(&config),
        WorkspaceProfileSummary::decl(&config),
        WorkspaceProfileSourceSummary::decl(&config),
        WorkspaceProfileSourceProvenance::decl(&config),
        GitCommitSummary::decl(&config),
        RepositorySshConnectionProbeRequest::decl(&config),
        RepositorySshHostKeyCandidate::decl(&config),
        RepositorySshConnectionTrustState::decl(&config),
        RepositorySshConnectionProbeResponse::decl(&config),
        ConfirmRepositorySshHostTrustRequest::decl(&config),
        RepositoryLogResponse::decl(&config),
    ]
    .map(|declaration| format!("export {declaration}"));

    format!(
        "// This file is generated by `cargo run -p server-api --features typescript --example generate_legacy_typescript | deno fmt -`.\n// Do not edit this file directly.\n\nimport type {{ RepositoryObservedStatus, RepositorySource }} from \"./repository-api\";\n\n{}\n",
        declarations.join("\n\n")
    )
}

#[cfg(feature = "typescript")]
pub fn repository_access_api_typescript() -> String {
    use ts_rs::TS;

    let config = ts_rs::Config::default();
    let declarations = [
        RepositorySshCredential::decl(&config),
        CreateRepositorySshCredentialRequest::decl(&config),
        GenerateRepositorySshCredentialRequest::decl(&config),
        RepositorySshPublicKey::decl(&config),
        RotateRepositorySshCredentialRequest::decl(&config),
        DeleteRepositorySshCredentialRequest::decl(&config),
        RepositorySshHostTrust::decl(&config),
        PutRepositorySshHostTrustRequest::decl(&config),
        DeleteRepositorySshHostTrustRequest::decl(&config),
        RepositoryAccessMode::decl(&config),
        RepositorySshAccessBinding::decl(&config),
        RepositoryAccessProjection::decl(&config),
    ];
    format!(
        "// Generated from server-api. Do not edit by hand.\n// Regenerate: cargo run -q -p server-api --features typescript --example generate_repository_access_types > web/workspace/src/lib/generated/repository-access-api.ts\n\n{}\n",
        declarations
            .into_iter()
            .map(|declaration| format!("export {declaration}"))
            .collect::<Vec<_>>()
            .join("\n\n")
    )
}

#[cfg(feature = "typescript")]
pub fn skill_api_typescript() -> String {
    use ts_rs::TS;

    let config = ts_rs::Config::default();
    let declarations = [
        SkillDiagnosticSeverity::decl(&config),
        SkillDiagnostic::decl(&config),
        SkillSourceKind::decl(&config),
        SkillProvenance::decl(&config),
        SkillActivationStatus::decl(&config),
        SkillProjectionStatus::decl(&config),
        SkillProjectionIdentity::decl(&config),
        SkillResourceRef::decl(&config),
        SkillCatalogEntry::decl(&config),
        SkillCatalogResponse::decl(&config),
        SkillDetailResponse::decl(&config),
        SkillActivationResponse::decl(&config),
    ];
    let limits = format!(
        "export const SKILL_API_AUTHORITY = \"{SKILL_CATALOG_AUTHORITY}\" as const;\n\nexport const SKILL_API_LIMITS = {{\n  maxSafeInteger: {SKILL_API_MAX_SAFE_INTEGER},\n  maxCatalogEntries: {SKILL_API_MAX_CATALOG_ENTRIES},\n  maxOverrides: {SKILL_API_MAX_OVERRIDES},\n  maxDiagnostics: {SKILL_API_MAX_DIAGNOSTICS},\n  maxResources: {SKILL_API_MAX_RESOURCES},\n  maxAllowedTools: {SKILL_API_MAX_ALLOWED_TOOLS},\n  maxNameBytes: {SKILL_API_MAX_NAME_BYTES},\n  maxLabelBytes: {SKILL_API_MAX_LABEL_BYTES},\n  maxBodyBytes: {SKILL_API_MAX_BODY_BYTES},\n  maxPathBytes: {SKILL_API_MAX_PATH_BYTES},\n  maxDigestBytes: {SKILL_API_MAX_DIGEST_BYTES},\n  maxResponseBytes: {SKILL_API_MAX_RESPONSE_BYTES},\n}} as const;"
    );
    format!(
        "// Generated from server-api. Do not edit by hand.\n// Regenerate: cargo run -q -p server-api --features typescript --example generate_skill_api_types > web/workspace/src/lib/generated/skill-api.ts\n\n{limits}\n\n{}\n",
        declarations
            .into_iter()
            .map(|declaration| format!("export {declaration}"))
            .collect::<Vec<_>>()
            .join("\n\n")
    )
}

#[cfg(feature = "typescript")]
pub fn auth_api_typescript() -> String {
    use ts_rs::TS;

    let config = ts_rs::Config::default();
    let declarations = [
        AuthPublicConfig::decl(&config),
        HostingSettings::decl(&config),
        HostingAccess::decl(&config),
        ProvisionalAccountRequest::decl(&config),
        ActivationCodeResponse::decl(&config),
        ActivationOptionsRequest::decl(&config),
        ActorAuthMethod::decl(&config),
        AuthenticatedUser::decl(&config),
        RequestActor::decl(&config),
        BrowserSessionState::decl(&config),
        WhoamiResponse::decl(&config),
        AuthBootstrapUserRequest::decl(&config),
        AuthUserResponse::decl(&config),
        PasskeyAdditionCodeStatusResponse::decl(&config),
        PasskeyAdditionCodeStatus::decl(&config),
        PasskeyAdditionCodeRequest::decl(&config),
        PasskeyAdditionCodeResponse::decl(&config),
        PasskeyAdditionCodeRevokeRequest::decl(&config),
        PasskeyAdditionCodeRevokeResponse::decl(&config),
        PasskeyAdditionCodeOptionsRequest::decl(&config),
        PasskeyAdditionOptionsRequest::decl(&config),
        PasskeySummary::decl(&config),
        PasskeyListResponse::decl(&config),
        PasskeyAdditionResultRequest::decl(&config),
        PasskeyAdditionResultResponse::decl(&config),
        PasskeyRegistrationOptionsRequest::decl(&config),
        PasskeyRegistrationOptionsResponse::decl(&config),
        PasskeyRegistrationCompleteRequest::decl(&config),
        PasskeyLoginOptionsRequest::decl(&config),
        PasskeyLoginOptionsResponse::decl(&config),
        PasskeyLoginCompleteRequest::decl(&config),
        DeviceLoginStartRequest::decl(&config),
        DeviceLoginStartResponse::decl(&config),
        DeviceLoginApproveRequest::decl(&config),
        DeviceLoginApprovalStatus::decl(&config),
        DeviceLoginApproveResponse::decl(&config),
        DeviceLoginPollRequest::decl(&config),
        DeviceAccessTokenType::decl(&config),
        DeviceLoginPollStatus::decl(&config),
        DeviceLoginPollResponse::decl(&config),
        LogoutStatus::decl(&config),
        LogoutResponse::decl(&config),
    ];
    format!(
        "// Generated from server-api. Do not edit by hand.\n// Regenerate: cargo run -q -p server-api --features typescript --example generate_auth_api_types > web/workspace/src/lib/generated/auth-api.ts\n\n{}\n",
        declarations
            .into_iter()
            .map(|declaration| format!("export {declaration}"))
            .collect::<Vec<_>>()
            .join("\n\n")
    )
}

#[cfg(feature = "typescript")]
pub fn worker_launch_api_typescript() -> String {
    use ts_rs::TS;

    let config = ts_rs::Config::default();
    let declarations = [
        DiagnosticSeverity::decl(&config),
        Diagnostic::decl(&config),
        WorkingDirectoryMaterializerKind::decl(&config),
        WorkingDirectoryStatusKind::decl(&config),
        WorkingDirectoryCleanupTarget::decl(&config),
        RuntimeWorkingDirectoryCleanupTarget::decl(&config),
        RuntimeWorkingDirectorySummary::decl(&config),
        WorkingDirectoryOccupancy::decl(&config),
        WorkingDirectorySource::decl(&config),
        WorkingDirectorySummary::decl(&config),
        WorkerWorkspaceSummary::decl(&config),
        WorkerImplementationSummary::decl(&config),
        RuntimeWorkerWorkdirAttachmentSummary::decl(&config),
        WorkerLaunchWorkerSummary::decl(&config),
        WorkerLaunchRuntimeOption::decl(&config),
        WorkerLaunchFeatureConnectionOptions::decl(&config),
        WorkerLaunchProfileCandidate::decl(&config),
        WorkingDirectoryRepositoryOption::decl(&config),
        WorkerLaunchOptionsResponse::decl(&config),
        BrowserWorkerWorkingDirectorySelection::decl(&config),
        protocol::feature_initialization::FeatureInitialization::decl(&config),
        protocol::feature_initialization::FeatureInitializations::decl(&config),
        CreateWorkspaceWorkerRequest::decl(&config),
        BrowserCreateWorkerResponse::decl(&config),
        BrowserWorkspaceOrchestratorResponse::decl(&config),
    ];
    format!(
        "// Generated from server-api. Do not edit by hand.\n// Regenerate: cargo run -q -p server-api --features typescript --example generate_worker_launch_api_types > web/workspace/src/lib/generated/worker-launch-api.ts\n\nimport type {{ Segment }} from \"./protocol\";\n\n{}\n",
        declarations
            .into_iter()
            .map(|declaration| format!("export {declaration}"))
            .collect::<Vec<_>>()
            .join("\n\n")
    )
}

#[cfg(test)]
mod worker_launch_typescript_tests {
    #[test]
    fn canonical_worker_flow_observation_reaches_the_required_typescript_closure() {
        let input = super::canonical_openapi_document()
            .expect("canonical OpenAPI contract must build")
            .to_json()
            .expect("canonical OpenAPI contract must serialize");
        let document: serde_json::Value = serde_json::from_str(&input).unwrap();
        let required = document["components"]["schemas"]["WorkerStateSnapshot"]["required"]
            .as_array()
            .expect("Worker snapshot required fields");
        assert!(required.iter().any(|field| field == "flow"));

        let generated = crate::repository_openapi_typescript::generate_worker_typescript(&input)
            .expect("generate Worker API TypeScript from the canonical producer");
        assert!(generated.contains("flow: WorkerFlowObservation;"));
        assert!(generated.contains("export type WorkerFlowObservation = "));
        assert!(generated.contains("export type WorkerFlowStatus = "));
        assert!(generated.contains("current_state_terminal: boolean;"));
    }

    #[test]
    fn generated_worker_launch_api_contract_is_current() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let input =
            std::fs::read_to_string(root.join(crate::repository_openapi_typescript::INPUT_PATH))
                .expect("read Server API OpenAPI artifact");
        let expected = crate::repository_openapi_typescript::generate_worker_typescript(&input)
            .expect("generate Worker API TypeScript");
        let path = root.join(crate::repository_openapi_typescript::WORKER_OUTPUT_PATH);
        let actual = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("failed to read {}: {error}", path.display()));
        assert_eq!(
            actual, expected,
            "regenerate Worker API TypeScript types with `cargo run -q -p server-api --example generate_worker_launch_api_types`",
        );
    }
}

#[cfg(all(test, feature = "typescript"))]
mod memory_typescript_tests {
    #[test]
    fn generated_memory_api_contract_is_current() {
        let expected = super::memory_api_typescript();
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../web/workspace/src/lib/generated/memory-api.ts");
        let actual = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("failed to read {}: {error}", path.display()));
        assert_eq!(
            normalize(&actual),
            normalize(&expected),
            "regenerate Memory API TypeScript types with `cargo run -q -p server-api --features typescript --example generate_memory_api_types > web/workspace/src/lib/generated/memory-api.ts` and format the generated file",
        );
    }

    fn normalize(value: &str) -> String {
        value
            .chars()
            .filter_map(|character| match character {
                character if character.is_whitespace() => None,
                ',' => Some(';'),
                character => Some(character),
            })
            .collect::<String>()
            .replace("=|", "=")
            .replace(";}", "}")
    }
}

#[cfg(all(test, feature = "typescript"))]
mod skill_typescript_tests {
    #[test]
    fn generated_skill_api_contract_is_current() {
        let expected = super::skill_api_typescript();
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../web/workspace/src/lib/generated/skill-api.ts");
        let actual = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("failed to read {}: {error}", path.display()));
        assert_eq!(
            normalize(&actual),
            normalize(&expected),
            "regenerate Skill API TypeScript types with `cargo run -q -p server-api --features typescript --example generate_skill_api_types > web/workspace/src/lib/generated/skill-api.ts` and format the generated file",
        );
    }

    fn normalize(value: &str) -> String {
        value
            .chars()
            .filter_map(|character| match character {
                character if character.is_whitespace() => None,
                ',' => Some(';'),
                character => Some(character),
            })
            .collect::<String>()
            .replace("=|", "=")
            .replace(";}", "}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn surface_failure_request_detail_is_backward_compatible_and_roundtrips() {
        let legacy = serde_json::json!({
            "generation_id": "generation-1",
            "reason_code": "editor_failed",
        });
        let mut request: SubjektivSurfaceFailureRequest =
            serde_json::from_value(legacy.clone()).unwrap();
        assert_eq!(request.detail, None);
        assert_eq!(serde_json::to_value(&request).unwrap(), legacy);

        request.detail = Some("Internal: surface editor failed: diagnostic fixture".into());
        let encoded = serde_json::to_value(&request).unwrap();
        assert_eq!(encoded["detail"], request.detail.as_deref().unwrap());
        assert_eq!(
            serde_json::from_value::<SubjektivSurfaceFailureRequest>(encoded).unwrap(),
            request
        );
    }

    #[test]
    fn subject_policy_operations_use_individual_subject_routes_and_typed_mutations() {
        for (name, method, request_kind) in [
            (
                "subjektiv_subject_policy_get",
                HttpMethod::Get,
                api_macros::WireKind::Empty,
            ),
            (
                "subjektiv_subject_policy_set",
                HttpMethod::Put,
                api_macros::WireKind::Json,
            ),
        ] {
            let operation = ServerApiMetadata::OPERATIONS
                .iter()
                .find(|operation| operation.operation_id == name)
                .unwrap();
            assert_eq!(operation.method, method);
            assert_eq!(
                operation.path,
                "/api/w/{workspace_id}/subjektiv/subjects/{subject_id}/permission-policy"
            );
            assert_eq!(operation.request_body.wire_kind, request_kind);
            let parameters: Vec<_> = operation
                .parameters
                .iter()
                .map(|parameter| (parameter.rust_name, parameter.location, parameter.rust_type))
                .collect();
            let mut expected = vec![
                (
                    "workspace_id",
                    api_macros::ParameterLocation::Path,
                    "String",
                ),
                ("subject_id", api_macros::ParameterLocation::Path, "String"),
            ];
            if method == HttpMethod::Put {
                expected.push((
                    "request",
                    api_macros::ParameterLocation::Body,
                    "SubjectPermissionPolicyMutation",
                ));
            }
            assert_eq!(parameters, expected);
        }
    }

    #[test]
    fn ticket_tag_query_filters_default_empty_and_roundtrip() {
        let request: TicketQueryRequest = serde_json::from_value(serde_json::json!({})).unwrap();
        assert!(request.tag_ids.is_empty());
        assert!(request.tag_ids_any.is_empty());
        assert!(request.tag_ids_none.is_empty());
        let request: TicketQueryRequest = serde_json::from_value(serde_json::json!({
            "states": ["open", "closed"],
            "tag_ids": ["tag-a", "tag-b"],
            "tag_ids_any": ["tag-c", "tag-d"],
            "tag_ids_none": ["tag-e"]
        }))
        .unwrap();
        let value = serde_json::to_value(request).unwrap();
        assert_eq!(value["tag_ids"], serde_json::json!(["tag-a", "tag-b"]));
        assert_eq!(value["tag_ids_any"], serde_json::json!(["tag-c", "tag-d"]));
        assert_eq!(value["tag_ids_none"], serde_json::json!(["tag-e"]));
        assert_eq!(value["states"], serde_json::json!(["open", "closed"]));
    }

    #[test]
    fn ticket_tag_mutations_require_operation_keys_and_observed_cas() {
        for action in [
            serde_json::json!({"kind": "create", "name": "bug"}),
            serde_json::json!({"kind": "rename", "tag_id": "tag-a", "expected_last_operation_key": "observed", "name": "defect"}),
            serde_json::json!({"kind": "delete", "tag_id": "tag-a", "expected_last_operation_key": "observed"}),
        ] {
            let value = serde_json::json!({"operation_key": "new-operation", "action": action});
            let parsed: WorkspaceTicketTagMutationRequest =
                serde_json::from_value(value.clone()).unwrap();
            assert_eq!(serde_json::to_value(parsed).unwrap(), value);
            let mut missing_operation = value.clone();
            missing_operation
                .as_object_mut()
                .unwrap()
                .remove("operation_key");
            assert!(
                serde_json::from_value::<WorkspaceTicketTagMutationRequest>(missing_operation)
                    .is_err()
            );
            if action["kind"] != "create" {
                let mut missing_cas = value;
                missing_cas["action"]
                    .as_object_mut()
                    .unwrap()
                    .remove("expected_last_operation_key");
                assert!(
                    serde_json::from_value::<WorkspaceTicketTagMutationRequest>(missing_cas)
                        .is_err()
                );
            }
        }
        let value = serde_json::json!({
            "operation_key": "replace-tags",
            "expected_tag_ids": ["tag-a", "tag-b"],
            "tag_ids": ["tag-b", "tag-c"]
        });
        let parsed: TicketTagsSetRequest = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(serde_json::to_value(parsed).unwrap(), value);
        for key in ["operation_key", "expected_tag_ids", "tag_ids"] {
            let mut missing = value.clone();
            missing.as_object_mut().unwrap().remove(key);
            assert!(
                serde_json::from_value::<TicketTagsSetRequest>(missing).is_err(),
                "{key}"
            );
        }
    }

    #[test]
    fn ticket_tag_list_and_responses_are_transparent() {
        let query = serde_json::json!({"after": "tag-a", "limit": 200});
        let parsed: WorkspaceTicketTagListRequest = serde_json::from_value(query.clone()).unwrap();
        assert_eq!(serde_json::to_value(parsed).unwrap(), query);
        let tag = serde_json::json!({
            "workspace_id": "workspace-a", "id": "tag-a", "name": "bug",
            "last_operation_key": "create-tag", "deleted": false
        });
        let parsed: WorkspaceTicketTag = serde_json::from_value(tag.clone()).unwrap();
        assert_eq!(serde_json::to_value(parsed).unwrap(), tag);
        let list = serde_json::json!([tag]);
        let parsed: WorkspaceTicketTagList = serde_json::from_value(list.clone()).unwrap();
        assert_eq!(serde_json::to_value(parsed).unwrap(), list);
        for schema in [
            schemars::schema_for!(TicketDetail),
            schemars::schema_for!(TicketQueryItem),
            schemars::schema_for!(TicketListItemSummary),
        ] {
            let schema = serde_json::to_value(schema).unwrap();
            assert_eq!(schema["properties"]["tags"]["type"], "array");
            assert_eq!(
                schema["properties"]["tags"]["items"]["$ref"],
                "#/$defs/WorkspaceTag"
            );
            for field in ["closure_operation_key", "current_closure", "legacy_handoff"] {
                assert!(schema["properties"].get(field).is_some(), "{field}");
            }
            assert_eq!(
                schema["$defs"]["BrowserTicketState"]["enum"],
                serde_json::json!(["open", "closed"])
            );
        }
        let detail = serde_json::to_value(schemars::schema_for!(TicketDetail)).unwrap();
        assert!(detail["properties"]["closure_history"].is_object());
    }

    #[test]
    fn ticket_classification_requests_reject_case_judgments_and_actor_claims() {
        let mutation = serde_json::json!({"operation_key":"classify", "action":{"kind":"create", "name":"closed"}});
        let set = serde_json::json!({"operation_key":"classify", "expected_tag_ids":[], "tag_ids":["tag-1"]});
        for (field, value) in [
            ("author", serde_json::json!("orchestrator")),
            ("expected_state", serde_json::json!("closed")),
            ("expected_content_digest", serde_json::json!("digest")),
            ("reason", serde_json::json!("completed")),
        ] {
            let mut invalid_mutation = mutation.clone();
            invalid_mutation[field] = value.clone();
            assert!(
                serde_json::from_value::<WorkspaceTicketTagMutationRequest>(invalid_mutation)
                    .is_err(),
                "mutation {field}"
            );
            let mut invalid_set = set.clone();
            invalid_set[field] = value;
            assert!(
                serde_json::from_value::<TicketTagsSetRequest>(invalid_set).is_err(),
                "set {field}"
            );
        }
        let query = serde_json::json!({"states":["closed"], "tag_ids":["tag-1"], "tag_ids_any":["tag-2"], "tag_ids_none":["tag-3"]});
        assert!(serde_json::from_value::<TicketQueryRequest>(query.clone()).is_ok());
        for state in [
            "planning",
            "ready",
            "queued",
            "inprogress",
            "done",
            "invalid",
        ] {
            let mut invalid = query.clone();
            invalid["states"] = serde_json::json!([state]);
            assert!(
                serde_json::from_value::<TicketQueryRequest>(invalid).is_err(),
                "{state}"
            );
        }
    }

    #[test]
    fn parent_routes_require_explicit_observation_and_use_typed_bounded_contracts() {
        for (name, method, path) in [
            (
                "ticket_parent_get",
                HttpMethod::Get,
                "/api/w/{workspace_id}/tickets/{id}/parent",
            ),
            (
                "ticket_parent_set",
                HttpMethod::Put,
                "/api/w/{workspace_id}/tickets/{id}/parent",
            ),
            (
                "ticket_children_query",
                HttpMethod::Get,
                "/api/w/{workspace_id}/tickets/{id}/children",
            ),
        ] {
            let operation = ServerApiMetadata::OPERATIONS
                .iter()
                .find(|operation| operation.operation_id == name)
                .unwrap();
            assert_eq!(operation.method, method);
            assert_eq!(operation.path, path);
        }
        let wire = serde_json::json!({"expected":{"parent_ticket_id":null,"last_operation_key":null},"parent":null,"operation_key":"unlink"});
        assert!(serde_json::from_value::<TicketParentRequest>(wire.clone()).is_ok());
        for field in ["parent_ticket_id", "last_operation_key"] {
            let mut missing = wire.clone();
            missing["expected"].as_object_mut().unwrap().remove(field);
            assert!(serde_json::from_value::<TicketParentRequest>(missing).is_err());
        }
        let mut missing = wire;
        missing.as_object_mut().unwrap().remove("parent");
        assert!(serde_json::from_value::<TicketParentRequest>(missing).is_err());
        assert!(
            serde_json::from_value::<TicketQueryRequest>(
                serde_json::json!({"parent":{"kind":"none"}})
            )
            .is_ok()
        );
        assert!(
            serde_json::from_value::<TicketQueryRequest>(
                serde_json::json!({"parent":{"kind":"none","ticket":"T-1"}})
            )
            .is_err()
        );
    }

    #[test]
    fn ticket_tag_operations_are_typed_workspace_routes() {
        for (name, method, path) in [
            (
                "workspace_ticket_tag_list",
                HttpMethod::Get,
                "/api/w/{workspace_id}/ticket-tags",
            ),
            (
                "workspace_ticket_tag_mutate",
                HttpMethod::Post,
                "/api/w/{workspace_id}/ticket-tags",
            ),
            (
                "ticket_tags_set",
                HttpMethod::Put,
                "/api/w/{workspace_id}/tickets/{id}/tags",
            ),
        ] {
            let operation = ServerApiMetadata::OPERATIONS
                .iter()
                .find(|operation| operation.operation_id == name)
                .unwrap();
            assert_eq!(operation.method, method);
            assert_eq!(operation.path, path);
        }
        let contract = canonical_openapi_document().unwrap().to_json().unwrap();
        let contract: serde_json::Value = serde_json::from_str(&contract).unwrap();
        for (path, method) in [
            ("/api/w/{workspace_id}/ticket-tags", "post"),
            ("/api/w/{workspace_id}/tickets/{id}/tags", "put"),
        ] {
            let operation = &contract["paths"][path][method];
            assert!(
                operation["responses"].get("409").is_some(),
                "CAS conflict must be documented"
            );
            assert!(operation["requestBody"]["required"].as_bool().unwrap());
        }
    }

    #[test]
    fn ticket_migration_origin_is_optional_metadata_not_current_content() {
        let schema = serde_json::to_value(schemars::schema_for!(TicketDetail)).unwrap();
        assert!(schema["properties"].get("migration_origin").is_some());
        assert!(
            !schema["required"]
                .as_array()
                .unwrap()
                .iter()
                .any(|field| field == "migration_origin")
        );
        assert!(
            schema["properties"]["migration_origin"]
                .to_string()
                .contains("null")
        );
        let wire = serde_json::json!({
            "objective_id":"legacy-origin", "resource_key":"O-17", "state":"paused",
            "created_at":"2026-01-01T00:00:00Z", "updated_at":"2026-01-02T00:00:00Z"
        });
        let origin: TicketMigrationOrigin = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(origin).unwrap(), wire);
        let schema = serde_json::to_value(schemars::schema_for!(TicketMigrationOrigin)).unwrap();
        assert_eq!(schema["properties"].as_object().unwrap().len(), 5);
        for field in ["title", "body", "body_md"] {
            assert!(schema["properties"].get(field).is_none());
            let mut duplicated = wire.clone();
            duplicated[field] = serde_json::json!("must stay ordinary Ticket content");
            assert!(serde_json::from_value::<TicketMigrationOrigin>(duplicated).is_err());
        }
    }

    #[cfg(feature = "typescript")]
    #[test]
    fn ticket_tag_typescript_references_are_registered() {
        use ts_rs::TS;
        let config = ts_rs::Config::default();
        assert!(TicketDetail::decl(&config).contains("tags: Array<WorkspaceTag>"));
        assert!(
            TicketDetail::decl(&config).contains("migration_origin?: TicketMigrationOrigin | null")
        );
        assert!(TicketMigrationOrigin::decl(&config).contains("objective_id: string"));
        assert!(TicketQueryItem::decl(&config).contains("tags: Array<WorkspaceTag>"));
        let contract = canonical_openapi_document().unwrap().to_json().unwrap();
        let generated =
            repository_openapi_typescript::generate_ticket_browser_typescript(&contract).unwrap();
        assert!(generated.contains("export type WorkspaceTag ="));
        assert!(generated.contains("tags: Array<WorkspaceTag>"));
    }

    #[test]
    fn ticket_role_assignment_request_defaults_empty_bindings_and_requires_each_selected_connection()
     {
        let base = serde_json::json!({"operation_id":"claim", "principal":{"kind":"worker","runtime_id":"r","worker_id":"w"}, "expected_assignment_id":null});
        let omitted: SetTicketRoleAssignmentRequest = serde_json::from_value(base.clone()).unwrap();
        assert!(omitted.workdir_bindings.is_empty());
        let mut selected = base;
        selected["workdir_bindings"] = serde_json::json!([{"alias":"main","working_directory_id":"checkout","connection_id":"connection"}]);
        let parsed: SetTicketRoleAssignmentRequest =
            serde_json::from_value(selected.clone()).unwrap();
        assert_eq!(serde_json::to_value(parsed).unwrap(), selected);
        for key in ["alias", "working_directory_id", "connection_id"] {
            let mut malformed = selected.clone();
            malformed["workdir_bindings"][0]
                .as_object_mut()
                .unwrap()
                .remove(key);
            assert!(
                serde_json::from_value::<SetTicketRoleAssignmentRequest>(malformed).is_err(),
                "{key}"
            );
        }
    }

    #[test]
    fn ticket_worker_roles_and_manual_start_projection_use_worker_wire_names() {
        assert_eq!(
            serde_json::to_value(TicketAssignmentRole::Worker).unwrap(),
            serde_json::json!("worker")
        );
        assert_eq!(
            serde_json::to_value(RuntimeTicketWorkerRole::Worker).unwrap(),
            serde_json::json!("worker")
        );
        assert!(
            serde_json::from_value::<TicketAssignmentRole>(serde_json::json!("coder")).is_err()
        );
        assert!(
            serde_json::from_value::<RuntimeTicketWorkerRole>(serde_json::json!("coder")).is_err()
        );
        let eligibility = serde_json::json!({
            "can_assign_orchestrator": false, "can_unassign_orchestrator": false,
            "can_queue": true, "can_start_manual_worker": true, "can_set_parent": false, "queue_tickets": [], "blockers": []
        });
        let parsed: TicketActionEligibility = serde_json::from_value(eligibility.clone()).unwrap();
        assert_eq!(serde_json::to_value(parsed).unwrap(), eligibility);
        let mut legacy = eligibility;
        legacy
            .as_object_mut()
            .unwrap()
            .remove("can_start_manual_worker");
        legacy["can_start_manual_coder"] = serde_json::json!(true);
        assert!(serde_json::from_value::<TicketActionEligibility>(legacy).is_err());
        for schema in [
            schemars::schema_for!(TicketDetail),
            schemars::schema_for!(TicketQueryItem),
        ] {
            let schema = serde_json::to_value(schema).unwrap();
            let properties = schema["properties"].as_object().unwrap();
            assert!(!properties.contains_key("current_worker"));
            assert!(!properties.contains_key("current_coder"));
        }
        let detail = serde_json::to_value(schemars::schema_for!(TicketDetail)).unwrap();
        assert!(
            detail["properties"]
                .as_object()
                .unwrap()
                .contains_key("related_workers")
        );
    }

    #[test]
    fn browser_ticket_targets_are_one_collection_authority() {
        let edit = BrowserTicketTargetEdit::Set {
            targets: vec![
                ticket::TicketTarget {
                    repository_key: "main".to_string(),
                    ref_selector: Some("develop".to_string()),
                    access: ticket::TicketTargetAccess::ReadWrite,
                },
                ticket::TicketTarget {
                    repository_key: "docs".to_string(),
                    ref_selector: None,
                    access: ticket::TicketTargetAccess::ReadOnly,
                },
            ],
        };
        assert_eq!(
            serde_json::to_value(edit).unwrap(),
            serde_json::json!({
                "action": "set",
                "targets": [
                    {
                        "repository_key": "main",
                        "ref_selector": "develop",
                        "access": "read_write"
                    },
                    {
                        "repository_key": "docs",
                        "access": "read_only"
                    }
                ]
            })
        );

        assert!(
            serde_json::from_value::<BrowserTicketTargetEdit>(serde_json::json!({
                "action": "set",
                "repository_key": "main",
                "ref_selector": "develop"
            }))
            .is_err(),
            "the removed singular target fields must not remain an accepted authority"
        );
        assert!(
            serde_json::from_value::<BrowserEditTicketRequest>(serde_json::json!({
                "target": {
                    "action": "set",
                    "targets": [{
                        "repository_key": "main",
                        "ref_selector": "develop",
                        "access": "read_write"
                    }]
                }
            }))
            .is_ok()
        );
    }

    #[test]
    fn websocket_operations_preserve_routes_and_directional_frame_authorities() {
        use api_macros::{TransportMetadata, WebSocketOperation};

        fn workspace_protocol<O>()
        where
            O: WebSocketOperation<
                    PathParameters = (String,),
                    ClientToServerFrame = protocol::subscription::SubscriptionFrame,
                    ServerToClientFrame = protocol::subscription::SubscriptionFrame,
                >,
        {
        }
        fn external_provider<O>()
        where
            O: WebSocketOperation<
                    PathParameters = (String, String),
                    ClientToServerFrame = workdir::external::ExternalWorkdirProviderFrame,
                    ServerToClientFrame = workdir::external::ExternalWorkdirServerFrame,
                >,
        {
        }
        fn direct_worker<O, P>()
        where
            O: WebSocketOperation<
                    PathParameters = P,
                    ClientToServerFrame = protocol::Method,
                    ServerToClientFrame = protocol::Event,
                >,
        {
        }

        workspace_protocol::<server_api_operations::WorkspaceProtocolWebSocket>();
        external_provider::<server_api_operations::ExternalWorkdirProviderWebSocket>();
        direct_worker::<server_api_operations::WorkerProtocolWebSocketAlias, (String, String)>();
        direct_worker::<
            server_api_operations::WorkspaceWorkerProtocolWebSocket,
            (String, String, String),
        >();

        for (operation_id, path, client, server) in [
            (
                "workspace_protocol_websocket",
                "/api/w/{workspace_id}/protocol/ws",
                "protocol :: subscription :: SubscriptionFrame",
                "protocol :: subscription :: SubscriptionFrame",
            ),
            (
                "external_workdir_provider_websocket",
                "/api/w/{workspace_id}/external-workdir-grants/{grant_id}/provider",
                "workdir :: external :: ExternalWorkdirProviderFrame",
                "workdir :: external :: ExternalWorkdirServerFrame",
            ),
            (
                "worker_protocol_websocket_alias",
                "/api/runtimes/{runtime_id}/workers/{worker_id}/protocol/ws",
                "protocol :: Method",
                "protocol :: Event",
            ),
            (
                "workspace_worker_protocol_websocket",
                "/api/w/{workspace_id}/runtimes/{runtime_id}/workers/{worker_id}/protocol/ws",
                "protocol :: Method",
                "protocol :: Event",
            ),
        ] {
            let operation = ServerApiMetadata::OPERATIONS
                .iter()
                .find(|operation| operation.operation_id == operation_id)
                .unwrap_or_else(|| panic!("missing WebSocket operation {operation_id}"));
            assert_eq!(operation.method, HttpMethod::Get);
            assert_eq!(operation.path, path);
            assert!(operation.success_responses.is_empty());
            assert!(operation.error_responses.is_empty());
            assert_eq!(
                operation.request_body.wire_kind,
                api_macros::WireKind::Empty
            );
            assert_eq!(
                operation.transport,
                TransportMetadata::WebSocket {
                    client_to_server_frame: client,
                    server_to_client_frame: server,
                }
            );
            assert!(operation_fingerprint(operation).starts_with("sha256:"));
        }

        let external = *ServerApiMetadata::OPERATIONS
            .iter()
            .find(|operation| operation.operation_id == "external_workdir_provider_websocket")
            .expect("external provider WebSocket operation");
        let swapped = api_macros::OperationMetadata {
            transport: TransportMetadata::WebSocket {
                client_to_server_frame: "workdir :: external :: ExternalWorkdirServerFrame",
                server_to_client_frame: "workdir :: external :: ExternalWorkdirProviderFrame",
            },
            ..external
        };
        assert_ne!(
            operation_fingerprint(&external),
            operation_fingerprint(&swapped),
            "directional frame authority must participate in the operation fingerprint"
        );

        let openapi = canonical_openapi_document()
            .expect("canonical OpenAPI contract must build")
            .as_value()
            .clone();
        for path in [
            "/api/w/{workspace_id}/protocol/ws",
            "/api/w/{workspace_id}/external-workdir-grants/{grant_id}/provider",
            "/api/runtimes/{runtime_id}/workers/{worker_id}/protocol/ws",
            "/api/w/{workspace_id}/runtimes/{runtime_id}/workers/{worker_id}/protocol/ws",
        ] {
            assert!(
                openapi["paths"][path].is_null(),
                "WebSocket route {path} must not be projected into OpenAPI"
            );
        }
    }

    #[test]
    fn runtime_config_response_round_trips_the_complete_config_bundle_shape() {
        let fixture = serde_json::json!({
            "metadata": {
                "id": "bundle-a",
                "digest": "0123456789abcdef",
                "workspace_id": "workspace-a",
                "created_at": "2026-01-01T00:00:00Z",
                "provenance": {
                    "source": "workspace_config",
                    "detail": "projected"
                }
            },
            "profiles": [{
                "selector": { "kind": "builtin", "value": "builtin:companion" },
                "label": "Companion"
            }],
            "declarations": [{
                "kind": "secret_ref",
                "name": "github-token",
                "reference": "secret:github-token"
            }],
            "prompt_catalog": {
                "templates": { "default": "Prompt" },
                "source_digest": "source-digest",
                "schema_fingerprint": "schema-a",
                "toolchain_fingerprint": "toolchain-a",
                "catalog_digest": "catalog-a"
            },
            "profile_source_archive": {
                "reference": {
                    "id": "archive-a",
                    "digest": "archive-digest",
                    "size_bytes": 3,
                    "source_graph": {
                        "source_count": 1,
                        "total_source_bytes": 3,
                        "entrypoints": { "builtin:companion": "companion.dcdl" },
                        "import_count": 0
                    }
                },
                "content": [1, 2, 3]
            },
            "profile_source_archive_handle": {
                "kind": "profile_source_archive",
                "workspace_id": "workspace-a",
                "scope_id": "scope-a",
                "runtime_id": "runtime-a",
                "worker_id": "worker-a",
                "resource_id": "resource-a",
                "digest": "resource-digest",
                "operation": "fetch_archive",
                "expires_at_unix_seconds": 1_800_000_000,
                "nonce": "nonce-a",
                "max_bytes": 1_048_576,
                "content_type": "application/vnd.yoi.profile-source-archive+tar",
                "redaction": "runtime_internal_only",
                "audit_correlation_id": "audit-a",
                "profile_source_graph": {
                    "source_count": 1,
                    "total_source_bytes": 3,
                    "entrypoints": { "builtin:companion": "companion.dcdl" },
                    "import_count": 0
                }
            }
        });
        let response: WorkspaceRuntimeConfigResponse =
            serde_json::from_value(fixture.clone()).unwrap();
        assert_eq!(serde_json::to_value(response).unwrap(), fixture);

        let mut unknown_nested_field = fixture;
        unknown_nested_field["metadata"]["runtime_local_path"] =
            serde_json::Value::String("/private/path".to_string());
        assert!(
            serde_json::from_value::<WorkspaceRuntimeConfigResponse>(unknown_nested_field).is_err()
        );
    }

    #[test]
    fn worker_session_contract_and_flattened_availability_are_stable() {
        let operations = ServerApiMetadata::OPERATIONS;
        let operation = operations
            .iter()
            .find(|operation| operation.operation_id == "worker_session")
            .expect("worker-session operation must remain in ServerApi metadata");
        assert_eq!(operation.method, HttpMethod::Get);
        assert_eq!(
            operation.path,
            "/api/w/{workspace_id}/runtimes/{runtime_id}/workers/{worker_id}/session"
        );

        let response = WorkspaceWorkerSessionResponse {
            subject: WorkspaceWorkerSubject::RuntimeWorker {
                runtime_id: "runtime-a".to_string(),
                worker_id: "worker-a".to_string(),
            },
            observation: runtime_api::WorkerSessionAvailability::LiveProtocol,
        };
        let value = serde_json::to_value(response).unwrap();
        assert_eq!(value["availability"], "live_protocol");
        assert_eq!(value["subject"]["kind"], "runtime_worker");
    }

    #[test]
    fn retired_workspace_memory_has_no_public_routes() {
        assert!(ServerApiMetadata::OPERATIONS.iter().all(|operation| {
            !operation.path.starts_with("/api/w/{workspace_id}/memory")
                && operation.path != "/api/w/{workspace_id}/settings/memory"
        }));
    }

    #[test]
    fn memory_permissions_only_target_subjects() {
        let catalog = authorization::subject_permission_operations();
        for operation in catalog
            .iter()
            .filter(|item| item.operation.starts_with("memory."))
        {
            assert_eq!(
                operation.resource_kinds,
                vec![authorization::PermissionResourceKind::Subject],
                "{} must only target Subject Memory",
                operation.operation,
            );
        }
        for removed in [
            "memory.document.read",
            "memory.document.update",
            "memory.audit.append",
            "memory.staging.close",
        ] {
            assert!(!catalog.iter().any(|item| item.operation == removed));
        }
        for retained in [
            "memory.query",
            "memory.staging.write",
            "memory.resident.supply",
            "memory.consolidation.request",
        ] {
            assert!(catalog.iter().any(|item| item.operation == retained));
        }
    }

    #[test]
    fn auth_and_workspace_catalog_operations_are_in_server_api_metadata() {
        let operations = ServerApiMetadata::OPERATIONS;
        for (operation_id, method, path) in [
            ("health", HttpMethod::Get, "/health"),
            ("auth_config", HttpMethod::Get, "/api/auth/config"),
            (
                "auth_passkey_registration_options",
                HttpMethod::Post,
                "/api/auth/passkeys/registration/options",
            ),
            (
                "auth_passkey_addition_options",
                HttpMethod::Post,
                "/api/auth/passkeys/addition/options",
            ),
            (
                "auth_passkey_addition_complete",
                HttpMethod::Post,
                "/api/auth/passkeys/addition/complete",
            ),
            (
                "auth_passkey_login_options",
                HttpMethod::Post,
                "/api/auth/passkeys/login/options",
            ),
            (
                "auth_device_login_start",
                HttpMethod::Post,
                "/api/auth/device-login/start",
            ),
            (
                "auth_device_login_approve",
                HttpMethod::Post,
                "/api/auth/device-login/approve",
            ),
            (
                "auth_device_login_poll",
                HttpMethod::Post,
                "/api/auth/device-login/poll",
            ),
            ("auth_whoami", HttpMethod::Get, "/api/auth/whoami"),
            ("workspace_catalog_list", HttpMethod::Get, "/api/workspaces"),
            (
                "workspace_catalog_create",
                HttpMethod::Post,
                "/api/workspaces",
            ),
            (
                "workspace_deletion_preflight",
                HttpMethod::Get,
                "/api/workspaces/{workspace_id}/deletion",
            ),
            (
                "workspace_deletion_start",
                HttpMethod::Post,
                "/api/workspaces/{workspace_id}/deletion",
            ),
            (
                "workspace_deletion_get",
                HttpMethod::Get,
                "/api/workspace-deletions/{operation_id}",
            ),
        ] {
            let operation = operations
                .iter()
                .find(|operation| operation.operation_id == operation_id)
                .unwrap_or_else(|| panic!("missing ServerApi operation {operation_id}"));
            assert_eq!(operation.method, method, "{operation_id}");
            assert_eq!(operation.path, path, "{operation_id}");
        }
    }

    #[test]
    fn mr_worker_assignment_requires_explicit_nullable_observation_and_target() {
        let input = serde_json::json!({"operation_id":"assign", "expected_operation_id":null, "worker":null});
        assert!(serde_json::from_value::<SetMergeRequestWorkerRequest>(input.clone()).is_ok());
        for field in ["expected_operation_id", "worker"] {
            let mut missing = input.clone();
            missing.as_object_mut().unwrap().remove(field);
            assert!(
                serde_json::from_value::<SetMergeRequestWorkerRequest>(missing).is_err(),
                "{field}"
            );
        }
        let schema =
            serde_json::to_value(schemars::schema_for!(SetMergeRequestWorkerRequest)).unwrap();
        for field in ["expected_operation_id", "worker"] {
            assert!(
                schema["required"]
                    .as_array()
                    .unwrap()
                    .contains(&serde_json::json!(field))
            );
            let property = &schema["properties"][field];
            assert!(property.to_string().contains("null"), "{field}: {property}");
        }
    }

    #[test]
    fn ticket_and_merge_request_operations_are_in_server_api_metadata() {
        let operations = ServerApiMetadata::OPERATIONS;
        assert!(operations.iter().all(|operation| {
            !operation.operation_id.contains("orchestration_plan")
                && !operation.path.contains("orchestration-plans")
        }));
        assert!(operations.iter().all(|operation| {
            !operation.operation_id.starts_with("objective_")
                && !operation.path.contains("/objectives")
        }));
        for removed in [
            "merge_request_worker_get",
            "merge_request_publications",
            "merge_request_publish",
            "merge_request_readiness",
        ] {
            assert!(
                !operations
                    .iter()
                    .any(|operation| operation.operation_id == removed),
                "{removed}"
            );
        }
        for (operation_id, method, path) in [
            (
                "ticket_case_update",
                HttpMethod::Post,
                "/workspaces/{workspace_id}/tickets/{ticket_id}/case",
            ),
            (
                "ticket_relation_query",
                HttpMethod::Post,
                "/api/w/{workspace_id}/tickets/relations/search",
            ),
            (
                "merge_request_complete",
                HttpMethod::Post,
                "/api/w/{workspace_id}/merge-requests/{id}/complete",
            ),
            (
                "merge_request_show",
                HttpMethod::Get,
                "/api/w/{workspace_id}/merge-requests/{merge_request_id}",
            ),
        ] {
            let operation = operations
                .iter()
                .find(|operation| operation.operation_id == operation_id)
                .unwrap_or_else(|| panic!("missing ServerApi operation {operation_id}"));
            assert_eq!(operation.method, method, "{operation_id}");
            assert_eq!(operation.path, path, "{operation_id}");
        }
    }

    #[test]
    fn workspace_configuration_domain_operations_are_in_server_api_metadata() {
        let operations = ServerApiMetadata::OPERATIONS;
        for (operation_id, method, path) in [
            ("workspace_current", HttpMethod::Get, "/api/workspace"),
            (
                "workspace_scoped",
                HttpMethod::Get,
                "/api/w/{workspace_id}/workspace",
            ),
            (
                "workspace_metadata_settings",
                HttpMethod::Get,
                "/api/w/{workspace_id}/settings",
            ),
            (
                "workspace_metadata_settings_update",
                HttpMethod::Put,
                "/api/w/{workspace_id}/settings",
            ),
            (
                "workspace_signing_identity",
                HttpMethod::Get,
                "/api/w/{workspace_id}/settings/signing-identity",
            ),
            (
                "workspace_signing_identity_provision",
                HttpMethod::Post,
                "/api/w/{workspace_id}/settings/signing-identity/provision",
            ),
            (
                "repository_access_projection",
                HttpMethod::Get,
                "/api/w/{workspace_id}/settings/repository-access",
            ),
            (
                "repository_ssh_credential_list",
                HttpMethod::Get,
                "/api/w/{workspace_id}/settings/repository-access/credentials",
            ),
            (
                "repository_ssh_credential_create",
                HttpMethod::Post,
                "/api/w/{workspace_id}/settings/repository-access/credentials",
            ),
            (
                "repository_ssh_credential_generate",
                HttpMethod::Post,
                "/api/w/{workspace_id}/settings/repository-access/credentials/generate",
            ),
            (
                "repository_ssh_credential_get",
                HttpMethod::Get,
                "/api/w/{workspace_id}/settings/repository-access/credentials/{credential_id}",
            ),
            (
                "repository_ssh_credential_delete",
                HttpMethod::Delete,
                "/api/w/{workspace_id}/settings/repository-access/credentials/{credential_id}",
            ),
            (
                "repository_ssh_credential_public_key",
                HttpMethod::Get,
                "/api/w/{workspace_id}/settings/repository-access/credentials/{credential_id}/public-key",
            ),
            (
                "repository_ssh_credential_rotate",
                HttpMethod::Post,
                "/api/w/{workspace_id}/settings/repository-access/credentials/{credential_id}/rotate",
            ),
            (
                "repository_ssh_host_trust_list",
                HttpMethod::Get,
                "/api/w/{workspace_id}/settings/repository-access/host-trusts",
            ),
            (
                "repository_ssh_host_trust_put",
                HttpMethod::Post,
                "/api/w/{workspace_id}/settings/repository-access/host-trusts",
            ),
            (
                "repository_ssh_host_trust_get",
                HttpMethod::Get,
                "/api/w/{workspace_id}/settings/repository-access/host-trusts/{host_trust_id}",
            ),
            (
                "repository_ssh_host_trust_delete",
                HttpMethod::Delete,
                "/api/w/{workspace_id}/settings/repository-access/host-trusts/{host_trust_id}",
            ),
            (
                "workspace_config_tree",
                HttpMethod::Get,
                "/api/w/{workspace_id}/config/source-tree",
            ),
            (
                "workspace_prompt_projection",
                HttpMethod::Get,
                "/api/w/{workspace_id}/config/projections/prompts",
            ),
            (
                "workspace_config_tree_preview",
                HttpMethod::Post,
                "/api/w/{workspace_id}/config/source-tree/preview",
            ),
            (
                "workspace_config_tree_commit",
                HttpMethod::Post,
                "/api/w/{workspace_id}/config/source-tree/commit",
            ),
            (
                "workspace_config_history",
                HttpMethod::Get,
                "/api/w/{workspace_id}/config/source-tree/history/{content_digest}",
            ),
            (
                "workspace_config_entry",
                HttpMethod::Get,
                "/api/w/{workspace_id}/config/source-tree/entries/{path}",
            ),
            (
                "profile_settings",
                HttpMethod::Get,
                "/api/w/{workspace_id}/settings/profiles",
            ),
            ("flow_list", HttpMethod::Get, "/api/w/{workspace_id}/flows"),
            ("flow_put", HttpMethod::Put, "/api/w/{workspace_id}/flows"),
            (
                "flow_resolve",
                HttpMethod::Post,
                "/api/w/{workspace_id}/flows/resolve",
            ),
            (
                "flow_get",
                HttpMethod::Get,
                "/api/w/{workspace_id}/flows/{flow_id}",
            ),
            (
                "skill_list",
                HttpMethod::Get,
                "/api/w/{workspace_id}/skills",
            ),
            (
                "skill_lint",
                HttpMethod::Get,
                "/api/w/{workspace_id}/skills/lint",
            ),
            (
                "skill_get",
                HttpMethod::Get,
                "/api/w/{workspace_id}/skills/{name}",
            ),
            (
                "skill_activate",
                HttpMethod::Get,
                "/api/w/{workspace_id}/skills/{name}/activate",
            ),
        ] {
            let operation = operations
                .iter()
                .find(|operation| operation.operation_id == operation_id)
                .unwrap_or_else(|| panic!("missing ServerApi operation {operation_id}"));
            assert_eq!(operation.method, method, "{operation_id}");
            assert_eq!(operation.path, path, "{operation_id}");
        }
    }

    #[test]
    fn worker_restore_state_round_trips_and_rejects_unknown_variants() {
        for (state, wire) in [
            (WorkerRestoreState::Accepted, "accepted"),
            (WorkerRestoreState::Rejected, "rejected"),
            (WorkerRestoreState::RolledBack, "rolled_back"),
            (WorkerRestoreState::Superseded, "superseded"),
            (
                WorkerRestoreState::ReconciliationRequired,
                "reconciliation_required",
            ),
        ] {
            assert_eq!(
                serde_json::to_value(state).unwrap(),
                serde_json::json!(wire)
            );
            assert_eq!(
                serde_json::from_value::<WorkerRestoreState>(serde_json::json!(wire)).unwrap(),
                state
            );
        }
        assert!(
            serde_json::from_value::<WorkerRestoreState>(serde_json::json!("unknown")).is_err()
        );
    }

    #[test]
    fn worker_restore_request_requires_observation_and_request_identity() {
        let valid = serde_json::json!({"expected_observation_token":"opaque-generation", "request_id":"restore-request"});
        let request: WorkerRestoreRequest = serde_json::from_value(valid.clone()).unwrap();
        assert_eq!(serde_json::to_value(request).unwrap(), valid);
        for invalid in [
            serde_json::json!({}),
            serde_json::json!({"request_id":"restore-request"}),
            serde_json::json!({"expected_observation_token":"opaque-generation"}),
            serde_json::json!({"expected_observation_token":"opaque-generation", "request_id":"restore-request", "command_id":701}),
        ] {
            assert!(serde_json::from_value::<WorkerRestoreRequest>(invalid).is_err());
        }
        let contract = canonical_openapi_document().unwrap().to_json().unwrap();
        let contract: serde_json::Value = serde_json::from_str(&contract).unwrap();
        let restore = &contract["paths"]["/api/w/{workspace_id}/runtimes/{runtime_id}/workers/{worker_id}/restore"]
            ["post"];
        assert_eq!(restore["requestBody"]["required"], true);
        assert!(restore["responses"]["409"].is_object());
        assert!(contract["components"]["schemas"]["WorkerRestoreRequest"].is_object());
    }

    #[test]
    fn worker_restore_result_rejects_unknown_fields() {
        let result = serde_json::from_value::<WorkerRestoreResult>(serde_json::json!({
            "state": "rejected",
            "worker": null,
            "diagnostics": [],
            "unexpected": true
        }));
        assert!(result.is_err());
    }

    #[test]
    fn historical_http_repository_source_kind_decodes_as_invalid_evidence() {
        let source: RepositorySource = serde_json::from_value(serde_json::json!({
            "kind": "http",
            "uri": "http://git.example.test/team/project.git",
        }))
        .unwrap();

        assert_eq!(source.kind, RepositorySourceKind::Invalid);
        assert_eq!(
            serde_json::to_value(source).unwrap()["kind"],
            serde_json::json!("invalid")
        );
        assert_eq!(
            RepositorySourceKind::parse("http"),
            Some(RepositorySourceKind::Invalid)
        );
        assert!(!RepositorySourceKind::Invalid.is_remote());
    }

    fn skill_projection() -> SkillProjectionIdentity {
        SkillProjectionIdentity {
            tree_digest: "tree-digest".to_string(),
        }
    }

    fn builtin_skill_provenance() -> SkillProvenance {
        SkillProvenance {
            kind: SkillSourceKind::Builtin,
            id: "builtin:errors".to_string(),
            virtual_path: Some("skills/errors/SKILL.md".to_string()),
            source_digest: Some("builtin-source-digest".to_string()),
            tree_digest: None,
        }
    }

    fn workspace_skill_provenance() -> SkillProvenance {
        SkillProvenance {
            kind: SkillSourceKind::Workspace,
            id: "workspace:skills/release/SKILL.md".to_string(),
            virtual_path: Some("skills/release/SKILL.md".to_string()),
            source_digest: Some("workspace-source-digest".to_string()),
            tree_digest: Some("tree-digest".to_string()),
        }
    }

    #[test]
    fn skill_catalog_round_trips_builtin_workspace_and_invalid_projection_entries() {
        let response = SkillCatalogResponse {
            authority: "workspace-config-skills-v1".to_string(),
            projection: skill_projection(),
            entries: vec![
                SkillCatalogEntry {
                    name: "errors".to_string(),
                    description: "Builtin guidance".to_string(),
                    activation_status: SkillActivationStatus::Active,
                    projection_status: SkillProjectionStatus::Valid,
                    provenance: builtin_skill_provenance(),
                    overrides: vec![],
                    diagnostics: vec![],
                },
                SkillCatalogEntry {
                    name: "release".to_string(),
                    description: "Workspace guidance".to_string(),
                    activation_status: SkillActivationStatus::Inactive,
                    projection_status: SkillProjectionStatus::Invalid,
                    provenance: workspace_skill_provenance(),
                    overrides: vec![builtin_skill_provenance()],
                    diagnostics: vec![SkillDiagnostic {
                        severity: SkillDiagnosticSeverity::Error,
                        code: "invalid_projection".to_string(),
                        message: "invalid projected Skill".to_string(),
                        source: Some("skills/release/SKILL.md".to_string()),
                    }],
                },
            ],
            diagnostics: vec![],
        };

        response.validate().expect("fixture should be valid");
        let json = serde_json::to_string(&response).expect("serialize Skill catalog");
        let decoded: SkillCatalogResponse =
            serde_json::from_str(&json).expect("deserialize Skill catalog");
        assert_eq!(decoded, response);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&json).unwrap()["projection"],
            serde_json::json!({"tree_digest": "tree-digest"})
        );
        assert!(!json.contains("\"tree_digest\":null"));
    }

    #[test]
    fn skill_detail_round_trips_shared_response() {
        let response = SkillDetailResponse {
            authority: "workspace-config-skills-v1".to_string(),
            projection: skill_projection(),
            name: "release".to_string(),
            description: "Workspace guidance".to_string(),
            body: "# Release\n".to_string(),
            allowed_tools: vec!["Bash".to_string()],
            allowed_tools_status: "experimental_hint_only".to_string(),
            resources: vec![],
            activation_status: SkillActivationStatus::Active,
            projection_status: SkillProjectionStatus::Valid,
            provenance: workspace_skill_provenance(),
            overrides: vec![],
            diagnostics: vec![],
        };

        response.validate().expect("fixture should be valid");
        let decoded: SkillDetailResponse = serde_json::from_value(
            serde_json::to_value(&response).expect("serialize Skill detail"),
        )
        .expect("deserialize Skill detail");
        assert_eq!(decoded, response);
    }

    #[test]
    fn skill_projection_validation_detects_stale_workspace_tree() {
        let mut provenance = workspace_skill_provenance();
        provenance.tree_digest = Some("stale-tree-digest".to_string());
        let response = SkillCatalogResponse {
            authority: "workspace-config-skills-v1".to_string(),
            projection: skill_projection(),
            entries: vec![SkillCatalogEntry {
                name: "release".to_string(),
                description: String::new(),
                activation_status: SkillActivationStatus::Active,
                projection_status: SkillProjectionStatus::Valid,
                provenance,
                overrides: vec![],
                diagnostics: vec![],
            }],
            diagnostics: vec![],
        };

        assert_eq!(
            response.validate(),
            Err(SkillApiValidationError::StaleProjection)
        );
    }

    #[test]
    fn skill_dto_rejects_unknown_fields_and_unknown_provenance_kind() {
        let unknown_field = serde_json::json!({
            "authority": "workspace-config-skills-v1",
            "projection": {"tree_digest": "tree-digest"},
            "entries": [],
            "diagnostics": [],
            "body": "must not be accepted"
        });
        assert!(serde_json::from_value::<SkillCatalogResponse>(unknown_field).is_err());

        let mut provenance =
            serde_json::to_value(workspace_skill_provenance()).expect("serialize provenance");
        provenance["kind"] = serde_json::Value::String("newer_source_kind".to_string());
        assert!(serde_json::from_value::<SkillProvenance>(provenance).is_err());
    }

    #[test]
    fn memory_evidence_origins_round_trip_as_typed_provenance() {
        let kinds = [
            MemoryEvidenceOriginKind::HumanInput,
            MemoryEvidenceOriginKind::WorkerInput,
            MemoryEvidenceOriginKind::FlowInstruction,
            MemoryEvidenceOriginKind::BackendInstruction,
            MemoryEvidenceOriginKind::ModelOutput,
            MemoryEvidenceOriginKind::ToolOutput,
            MemoryEvidenceOriginKind::DerivedSummary,
            MemoryEvidenceOriginKind::LegacyUnknown,
        ];
        for kind in kinds {
            let origin = MemoryEvidenceOrigin {
                kind,
                account_id: Some("account-1".to_string()),
                workspace_id: Some("workspace-1".to_string()),
                runtime_id: Some("runtime-1".to_string()),
                worker_id: Some("worker-1".to_string()),
                flow_selector: Some("builtin:coder-review".to_string()),
                flow_definition_id: Some("flow-1".to_string()),
                flow_definition_fingerprint: Some("sha256:flow-definition".into()),
            };
            let encoded = serde_json::to_value(&origin).unwrap();
            let decoded: MemoryEvidenceOrigin = serde_json::from_value(encoded).unwrap();
            assert_eq!(decoded, origin);
        }
    }

    #[test]
    fn memory_evidence_origin_rejects_unknown_kind_and_fields() {
        assert!(
            serde_json::from_value::<MemoryEvidenceOrigin>(
                serde_json::json!({"kind": "future_origin"})
            )
            .is_err()
        );
        assert!(
            serde_json::from_value::<MemoryEvidenceOrigin>(serde_json::json!({
                "kind": "human_input",
                "future_field": "not current schema"
            }))
            .is_err()
        );
    }

    #[test]
    fn worker_removal_wire_receipt_distinguishes_accepted_from_deleted() {
        use api_macros::HttpSuccess;
        let operation = ServerApiMetadata::OPERATIONS
            .iter()
            .find(|operation| operation.operation_id == "workspace_worker_remove")
            .unwrap();
        assert_eq!(
            operation
                .success_responses
                .iter()
                .map(|response| response.status)
                .collect::<Vec<_>>(),
            [200, 202]
        );
        for (state, cause) in [("waiting", "job_pending"), ("held", "job_failed")] {
            let wire = serde_json::json!({
                "removed": false, "runtime_id": "runtime-a", "worker_id": "worker-a",
                "operation_id": "original-operation", "state": state,
                "phase": "input_handoff", "cause": cause,
            });
            let response: WorkerRemoveResponse = serde_json::from_value(wire.clone()).unwrap();
            assert_eq!(response.status_code(), 202);
            assert_eq!(serde_json::to_value(&response).unwrap(), wire);
            assert_eq!(
                response.observation().unwrap().operation_id,
                "original-operation"
            );
        }
        let wire = serde_json::json!({"removed": true, "runtime_id": "r", "worker_id": "w"});
        let response: WorkerRemoveResponse = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(response.status_code(), 200);
        assert_eq!(serde_json::to_value(response).unwrap(), wire);
        assert!(
            serde_json::from_value::<WorkerRemoveResponse>(serde_json::json!({
                "removed": false, "runtime_id": "r", "worker_id": "w", "phase": "unknown",
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<WorkerRemoveResponse>(serde_json::json!({
                "removed": false, "runtime_id": "r", "worker_id": "w", "cause": "discard",
            }))
            .is_err()
        );
    }

    fn worker_launch_summary() -> WorkerLaunchWorkerSummary {
        WorkerLaunchWorkerSummary {
            runtime_id: "runtime-a".to_string(),
            lifecycle: Some(protocol::WorkerLifecycleState::Active),
            worker_id: "worker-a".to_string(),
            host_id: "host-a".to_string(),
            display_name: "Worker A".to_string(),
            label: "worker-a".to_string(),
            profile: None,
            singleton_key: None,
            tags: Vec::new(),
            workspace: WorkerWorkspaceSummary {
                visibility: "workspace".to_string(),
                identity: "workspace-a".to_string(),
                workspace_id: Some("workspace-a".to_string()),
            },
            state: "idle".to_string(),
            last_seen_at: None,
            pinned: false,
            retention_state: "active".to_string(),
            implementation: WorkerImplementationSummary {
                kind: "runtime".to_string(),
                display_hint: "Runtime Worker".to_string(),
            },
            workdir_attachments: Vec::new(),
            diagnostics: Vec::new(),
        }
    }

    #[test]
    fn remote_runtime_metadata_update_cannot_carry_public_key_authority() {
        let request = UpdateRemoteRuntimeRequest {
            display_name: Some("Runtime A".to_string()),
            endpoint: "https://runtime.example.test".to_string(),
        };
        assert_eq!(
            serde_json::to_value(&request).unwrap(),
            serde_json::json!({
                "display_name": "Runtime A",
                "endpoint": "https://runtime.example.test",
            })
        );
        assert!(
            serde_json::from_value::<UpdateRemoteRuntimeRequest>(serde_json::json!({
                "display_name": "Runtime A",
                "endpoint": "https://runtime.example.test",
                "public_bundle": {
                    "identity_id": "runtime-a",
                    "public_key": "yoi-ed25519-pub:v1:not-accepted",
                },
            }))
            .is_err(),
            "metadata updates must reject public key fields"
        );
    }

    #[test]
    fn worker_launch_optional_omission_and_request_shape_are_stable() {
        assert_eq!(
            serde_json::to_value(WorkingDirectoryRepositoryOption {
                repository_key: "main".to_string(),
                default_selector: None,
            })
            .unwrap(),
            serde_json::json!({ "repository_key": "main" })
        );

        let orchestrator = serde_json::to_value(BrowserWorkspaceOrchestratorResponse {
            workspace_id: "workspace-a".to_string(),
            online: false,
            disposition: "unavailable".to_string(),
            worker: None,
            diagnostics: Vec::new(),
        })
        .unwrap();
        assert_eq!(
            orchestrator,
            serde_json::json!({
                "workspace_id": "workspace-a",
                "online": false,
                "disposition": "unavailable",
                "diagnostics": [],
            })
        );

        let worker = serde_json::to_value(worker_launch_summary()).unwrap();
        assert!(
            !worker
                .as_object()
                .unwrap()
                .contains_key("working_directory")
        );
        assert_eq!(worker["profile"], serde_json::Value::Null);
        assert_eq!(worker["singleton_key"], serde_json::Value::Null);
        assert_eq!(worker["last_seen_at"], serde_json::Value::Null);

        let request = serde_json::to_value(CreateWorkspaceWorkerRequest {
            runtime_id: "runtime-a".to_string(),
            display_name: "Worker A".to_string(),
            singleton_key: Some("subjektiv:subject-a".to_string()),
            profile: None,
            initial_submit: Vec::new(),
            workdir_attachments: Vec::new(),
            feature_connections: Default::default(),
            control_operation_id: None,
            authorization: launch_policy::WorkerCreationAuthorization::Assignment {
                assignment: None,
            },
        })
        .unwrap();
        assert_eq!(
            request,
            serde_json::json!({
                "runtime_id": "runtime-a",
                "display_name": "Worker A",
                "singleton_key": "subjektiv:subject-a",
                "profile": null,
                "initial_submit": [],
                "workdir_attachments": [],
                "feature_connections": [],
                "control_operation_id": null,
                "authorization": { "kind": "assignment", "assignment": null },
            })
        );
    }

    #[test]
    fn worker_creation_requests_default_omitted_authorization_and_reject_human_alias() {
        let mut workspace = serde_json::json!({
            "runtime_id":"runtime-a", "display_name":"Worker", "feature_connections":[]
        });
        let mut runtime = serde_json::json!({
            "control_operation_id":"spawn-1", "intent":{"kind":"workspace_coding"},
            "acceptance":{"kind":"socket_ready"}, "profile":{"kind":"builtin", "value":"coder"}
        });
        assert_eq!(
            serde_json::from_value::<CreateWorkspaceWorkerRequest>(workspace.clone())
                .unwrap()
                .authorization,
            launch_policy::WorkerCreationAuthorization::default()
        );
        assert_eq!(
            serde_json::from_value::<RuntimeWorkerSpawnRequest>(runtime.clone())
                .unwrap()
                .authorization,
            launch_policy::WorkerCreationAuthorization::default()
        );
        workspace["authorization"] = serde_json::json!({"kind":"human", "assignment":null});
        runtime["authorization"] = serde_json::json!({"kind":"human", "assignment":null});
        assert!(
            serde_json::from_value::<CreateWorkspaceWorkerRequest>(workspace)
                .unwrap_err()
                .to_string()
                .contains("unknown variant")
        );
        assert!(
            serde_json::from_value::<RuntimeWorkerSpawnRequest>(runtime)
                .unwrap_err()
                .to_string()
                .contains("unknown variant")
        );
    }

    #[test]
    fn worker_launch_request_rejects_unknown_fields() {
        let error = serde_json::from_value::<CreateWorkspaceWorkerRequest>(serde_json::json!({
            "runtime_id": "runtime-a",
            "display_name": "Worker A",
            "unexpected": true,
        }))
        .unwrap_err();
        assert!(error.to_string().contains("unknown field"));
    }

    #[test]
    fn repository_key_validation_is_canonical_and_bounded() {
        let max = "a".repeat(64);
        for valid in ["a", "main", "repo-42", max.as_str()] {
            assert_eq!(validate_repository_key(valid), Ok(()), "{valid}");
        }
        let too_long = "a".repeat(65);
        for invalid in [
            "",
            "-main",
            "main-",
            "Main",
            "main_repo",
            "main.repo",
            "日本語",
            too_long.as_str(),
        ] {
            assert!(validate_repository_key(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn workspace_deletion_wire_contract_is_closed_and_typed() {
        let categories = serde_json::to_value([
            WorkspaceDeletionBlockerKind::LastAccessibleWorkspace,
            WorkspaceDeletionBlockerKind::DirtyWorkdir,
            WorkspaceDeletionBlockerKind::WorkerRemovalBlocked,
            WorkspaceDeletionBlockerKind::WorkdirRemovalBlocked,
            WorkspaceDeletionBlockerKind::RetentionHold,
            WorkspaceDeletionBlockerKind::CleanupUnavailable,
        ])
        .unwrap();
        assert_eq!(
            categories,
            serde_json::json!([
                "last_accessible_workspace",
                "dirty_workdir",
                "worker_removal_blocked",
                "workdir_removal_blocked",
                "retention_hold",
                "cleanup_unavailable"
            ])
        );
        let preflight = WorkspaceDeletionPreflightResponse {
            workspace_id: "workspace-test".to_string(),
            display_name: "Test".to_string(),
            expected_workspace_updated_at: "2026-01-02T00:00:00Z".to_string(),
            can_delete: true,
            resources: WorkspaceDeletionResourceCounts {
                workers: 2,
                workdirs: 1,
                repositories: 1,
                runtime_bindings: 1,
                secrets: 0,
                artifacts: 3,
            },
            blockers: Vec::new(),
        };
        let value = serde_json::to_value(&preflight).unwrap();
        assert_eq!(
            serde_json::from_value::<WorkspaceDeletionPreflightResponse>(value.clone()).unwrap(),
            preflight
        );
        let mut stale = value.as_object().unwrap().clone();
        stale.insert("unexpected".to_string(), serde_json::json!(7));
        assert!(
            serde_json::from_value::<WorkspaceDeletionPreflightResponse>(stale.into()).is_err()
        );

        assert!(
            serde_json::from_value::<WorkspaceDeletionRequest>(serde_json::json!({
                "operation_id": "delete-test",
                "expected_workspace_updated_at": "2026-01-02T00:00:00Z",
                "confirmation": "Test",
                "workspace_id": "caller-controlled"
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<WorkspaceDeletionRequest>(serde_json::json!({
                "operation_id": "x".repeat(WORKSPACE_DELETION_MAX_OPERATION_ID_BYTES + 1),
                "expected_workspace_updated_at": "2026-01-02T00:00:00Z",
                "confirmation": "Test"
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<WorkspaceDeletionOperationResponse>(serde_json::json!({
                "operation_id": "delete-test",
                "workspace_id": "workspace-test",
                "display_name": "Test",
                "state": "blocked",
                "resources": {
                    "workers": 0,
                    "workdirs": 0,
                    "repositories": 0,
                    "runtime_bindings": 0,
                    "secrets": 0,
                    "artifacts": 0
                },
                "child_operation_ids": [],
                "blockers": (0..=WORKSPACE_DELETION_MAX_BLOCKERS).map(|_| serde_json::json!({
                    "kind": "cleanup_unavailable",
                    "resource_kind": null,
                    "resource_key": null,
                    "message": "blocked"
                })).collect::<Vec<_>>(),
                "failure_category": null,
                "created_at": "1",
                "updated_at": "1",
                "completed_at": null
            }))
            .is_err()
        );
    }

    #[test]
    fn workspace_create_request_has_one_closed_shared_wire_shape() {
        let request = WorkspaceCreateRequest {
            operation_key: "workspace-create-1".to_string(),
            display_name: "Workspace".to_string(),
            repository: Some(InitialRepositoryIntent {
                repository_key: "main".to_string(),
                uri: "/srv/repositories/main".to_string(),
                default_ref: Some("develop".to_string()),
            }),
        };
        for repository in [None, Some(serde_json::Value::Null)] {
            let mut wire =
                serde_json::json!({"operation_key": "empty", "display_name": "Workspace"});
            if let Some(repository) = repository {
                wire["repository"] = repository;
            }
            let decoded: WorkspaceCreateRequest = serde_json::from_value(wire).unwrap();
            assert!(decoded.repository.is_none());
            assert!(
                serde_json::to_value(decoded)
                    .unwrap()
                    .get("repository")
                    .is_none()
            );
        }
        let json = serde_json::to_value(&request).unwrap();
        assert_eq!(json["operation_key"], "workspace-create-1");
        assert_eq!(json["repository"]["uri"], "/srv/repositories/main");
        assert!(json.get("operation_id").is_none());
        assert!(json["repository"].get("source").is_none());
        assert!(
            serde_json::from_value::<WorkspaceCreateRequest>(serde_json::json!({
                "operation_id": "workspace-create-1",
                "display_name": "Workspace",
                "repository": {
                    "repository_key": "main",
                    "source": "/srv/repositories/main"
                }
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<WorkspaceCreateRequest>(serde_json::json!({
                "operation_key": "workspace-create-1",
                "display_name": "Workspace",
                "repository": {
                    "uri": "/srv/repositories/platform"
                }
            }))
            .is_err(),
            "the API wire shape must not supply a default Repository key"
        );
    }

    #[test]
    fn current_worker_attachment_contract_keeps_normal_tool_response_closed() {
        let lookup = CurrentWorkerWorkdirAttachmentListQuery {
            limit: Some(1),
            offset: None,
            connection_id: Some("opaque-connection".to_string()),
        };
        let value = serde_json::json!({"limit": 1, "connection_id": "opaque-connection"});
        assert_eq!(serde_json::to_value(&lookup).unwrap(), value);
        assert_eq!(
            serde_json::from_value::<CurrentWorkerWorkdirAttachmentListQuery>(value).unwrap(),
            lookup
        );
        assert_eq!(
            serde_json::to_value(CurrentWorkerWorkdirAttachmentListQuery::default()).unwrap(),
            serde_json::json!({})
        );
        assert!(
            serde_json::from_value::<CurrentWorkerWorkdirAttachmentListQuery>(
                serde_json::json!({"connection_id": 123})
            )
            .is_err()
        );
        assert!(
            serde_json::from_value::<CurrentWorkerWorkdirAttachmentListQuery>(
                serde_json::json!({"expected_connection_id": "wrong-field"})
            )
            .is_err()
        );
        let query: CurrentWorkerWorkdirDetachQuery =
            serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(query.expected_connection_id, None);
        assert_eq!(serde_json::to_value(query).unwrap(), serde_json::json!({}));
        assert!(
            serde_json::from_value::<CurrentWorkerWorkdirDetachQuery>(
                serde_json::json!({"connection_id":"wrong-field"})
            )
            .is_err()
        );
        let response = CurrentWorkerWorkdirAttachmentResponse {
            workspace_id: "workspace".to_string(),
            alias: "checkout".to_string(),
            working_directory_id: "workdir".to_string(),
            connection_id: "detached-connection".to_string(),
            capabilities: workdir::WorkdirSessionCapabilities::EMPTY,
            environment: None,
            attached: false,
            already_attached: false,
        };
        let value = serde_json::to_value(&response).unwrap();
        assert_eq!(value["already_attached"], false);
        assert_eq!(value["connection_id"], "detached-connection");
        assert_eq!(
            serde_json::from_value::<CurrentWorkerWorkdirAttachmentResponse>(value).unwrap(),
            response
        );
        let list = CurrentWorkerWorkdirAttachmentListResponse {
            workspace_id: "workspace".to_string(),
            digest: "inventory-digest".to_string(),
            next_offset: Some(1),
            items: vec![CurrentWorkerWorkdirAttachmentItem {
                alias: "checkout".to_string(),
                working_directory_id: "workdir".to_string(),
                capabilities: workdir::WorkdirSessionCapabilities::READ_ONLY,
                connection_id: "opaque".to_string(),
            }],
        };
        assert_eq!(
            serde_json::from_value::<CurrentWorkerWorkdirAttachmentListResponse>(
                serde_json::to_value(&list).unwrap()
            )
            .unwrap(),
            list
        );
    }

    #[test]
    fn current_worker_workdir_catalog_contract_is_bounded_and_digest_is_required() {
        let query = CurrentWorkerWorkdirCatalogQuery {
            limit: Some(100),
            cursor: Some("stable-id".to_string()),
        };
        assert_eq!(
            serde_json::from_value::<CurrentWorkerWorkdirCatalogQuery>(
                serde_json::to_value(&query).unwrap()
            )
            .unwrap(),
            query
        );
        assert_eq!(
            serde_json::to_value(CurrentWorkerWorkdirCatalogQuery::default()).unwrap(),
            serde_json::json!({})
        );
        assert!(
            serde_json::from_value::<CurrentWorkerWorkdirCatalogQuery>(
                serde_json::json!({"offset": 0})
            )
            .is_err()
        );
        assert!(
            serde_json::from_value::<CurrentWorkerWorkdirCatalogQuery>(
                serde_json::json!({"limit": -1})
            )
            .is_err()
        );
        let response = CurrentWorkerWorkdirCatalogResponse {
            workspace_id: "workspace".to_string(),
            items: Vec::new(),
            next_cursor: Some("scanned-legacy-row".to_string()),
            digest: "inventory-digest".to_string(),
        };
        assert_eq!(
            serde_json::from_value::<CurrentWorkerWorkdirCatalogResponse>(
                serde_json::to_value(&response).unwrap()
            )
            .unwrap(),
            response
        );
        assert!(
            serde_json::from_value::<CurrentWorkerWorkdirCatalogResponse>(
                serde_json::json!({"workspace_id": "workspace", "items": [], "next_cursor": null})
            )
            .is_err()
        );
        assert!(
            serde_json::from_value::<CurrentWorkerWorkdirAttachmentListResponse>(
                serde_json::json!({"workspace_id": "workspace", "items": [], "next_offset": null})
            )
            .is_err()
        );
    }

    #[test]
    fn workspace_and_repository_response_shapes_round_trip() {
        let workspace = serde_json::json!({
            "workspace_id": "workspace-test",
            "display_name": "Test",
            "record_authority": "workspace-control-plane",
            "schema_version": 46,
            "auth": {"Passkey": {
                "public_urls": ["https://example.test", "http://localhost:8787"],
                "cookie_name": "yoi_session"
            }},
            "permissions": {
                "manage_repositories": true,
                "manage_secrets": true,
                "manage_runtimes": true,
                "delete_workspace": true,
                "delete_subjects": true
            },
            "extension_points": {
                "store": "sqlite",
                "event_stream": {"status": "available", "note": "ready", "diagnostics": []},
                "host_worker_bridge": {"status": "available", "note": "ready", "diagnostics": []},
                "companion_console": {"status": "available", "note": "ready", "diagnostics": []}
            }
        });
        let parsed: WorkspaceResponse = serde_json::from_value(workspace.clone()).unwrap();
        assert_eq!(serde_json::to_value(parsed).unwrap(), workspace);

        let catalog = serde_json::json!([{
            "workspace_id": "workspace-test",
            "owner_account_id": "user-test",
            "display_name": "Test",
            "state": "active",
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:00Z"
        }]);
        let parsed: WorkspaceCatalogListResponse = serde_json::from_value(catalog.clone()).unwrap();
        assert_eq!(serde_json::to_value(parsed).unwrap(), catalog);

        let repositories = serde_json::json!({
            "workspace_id": "workspace-test",
            "items": [{
                "repository_key": "main",
                "kind": "git",
                "provider": "git",
                "source": {"kind": "local_path", "uri": "/srv/project"},
                "source_fingerprint": "sha256:test",
                "observed_status": "ready",
                "record_authority": "workspace-control-plane"
            }],
            "source": "workspace-control-plane",
            "diagnostics": []
        });
        let parsed: RepositoryListResponse = serde_json::from_value(repositories.clone()).unwrap();
        assert_eq!(serde_json::to_value(parsed).unwrap(), repositories);
    }

    #[test]
    fn repository_response_rejects_unknown_item_fields() {
        let valid = serde_json::json!({
            "workspace_id": "workspace-test",
            "items": [{
                "repository_key": "main",
                "kind": "git",
                "provider": "git",
                "source": {"kind": "local_path", "uri": "/srv/project"},
                "source_fingerprint": "sha256:test",
                "observed_status": "ready",
                "record_authority": "workspace-control-plane"
            }],
            "source": "workspace-control-plane",
            "diagnostics": []
        });
        serde_json::from_value::<RepositoryListResponse>(valid.clone()).unwrap();
        let mut unknown = valid;
        unknown["items"][0]["unexpected_state_guard"] = serde_json::json!(1);
        assert!(serde_json::from_value::<RepositoryListResponse>(unknown).is_err());
    }

    #[test]
    fn runtime_detail_and_trust_mutations_are_closed_and_typed() {
        let detail = serde_json::json!({
            "workspace_id": "workspace-test",
            "runtime": {
                "runtime_id": "runtime-test",
                "label": "Runtime Test",
                "kind": "remote_http",
                "status": "active",
                "source": {
                    "kind": "remote_http",
                    "status": "active",
                    "identity_authority": "runtime_registry_projection",
                    "note": "active"
                },
                "host_ids": [],
                "worker_creation_available": true,
                "os": "linux",
                "arch": "x86_64",
                "diagnostics": [],
                "management": {
                    "built_in": false,
                    "config_managed": true,
                    "removable": true,
                    "endpoint_configured": true,
                    "token_ref_configured": false
                }
            },
            "endpoint": "https://runtime.example",
            "trust_key": {
                "status": "active",
                "fingerprint": "SHA256:test",
                "binding_id": "binding-new",
                "created_at": "2026-09-01T12:00:00Z",
                "updated_at": "2026-09-01T13:00:00Z"
            },
            "recent_audit": [{
                "action": "replaced",
                "actor_account_id": "account-owner",
                "old_fingerprint": "SHA256:old",
                "new_fingerprint": "SHA256:test",
                "binding_id": "binding-new",
                "at": "2026-09-01T13:00:00Z"
            }]
        });
        let parsed: WorkspaceRuntimeDetail = serde_json::from_value(detail.clone()).unwrap();
        assert_eq!(serde_json::to_value(parsed).unwrap(), detail);

        let mut unknown = detail;
        unknown["trust_key"]["private_key"] = serde_json::json!("forbidden");
        assert!(serde_json::from_value::<WorkspaceRuntimeDetail>(unknown).is_err());
        assert!(
            serde_json::from_value::<RuntimeTrustKeyRevealResponse>(serde_json::json!({
                "public_key": "yoi-ed25519-pub:v1:key",
                "private_key": "forbidden"
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<RevokeRuntimeTrustKeyRequest>(serde_json::json!({
                "expected_binding_id": "trust-observed",
                "delete_runtime": true
            }))
            .is_err()
        );
    }

    #[test]
    fn runtime_registration_uses_runtime_bundle_without_workspace_identity_copies() {
        let value = serde_json::json!({
            "public_bundle": {"identity_id": "runtime", "public_key": "public-key"},
            "endpoint": "https://runtime.example.test"
        });
        let request: CreateRemoteRuntimeRequest = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(serde_json::to_value(request).unwrap(), value);
        for field in [
            "workspace_trust_id",
            "workspace_key_id",
            "workspace_key_generation",
        ] {
            let mut obsolete = value.clone();
            obsolete[field] = serde_json::json!("obsolete");
            assert!(serde_json::from_value::<CreateRemoteRuntimeRequest>(obsolete).is_err());
        }
    }

    #[test]
    fn runtime_connection_test_response_is_closed_and_typed() {
        let compatible = serde_json::json!({
            "workspace_id": "workspace-test",
            "runtime_id": "runtime-test",
            "binding_id": "binding-test",
            "checked_at": "2026-09-01T12:00:00Z",
            "status": "compatible",
            "failure_kind": null,
            "expected_protocol_version": 1,
            "actual_protocol_version": 1,
            "diagnostics": []
        });
        let parsed: RuntimeConnectionTestResponse =
            serde_json::from_value(compatible.clone()).unwrap();
        assert_eq!(serde_json::to_value(parsed).unwrap(), compatible);

        let mut unknown = compatible;
        unknown["capabilities"] = serde_json::json!(["shell"]);
        assert!(serde_json::from_value::<RuntimeConnectionTestResponse>(unknown).is_err());
    }

    #[test]
    fn runtime_binding_rejects_cached_authentication_and_requires_observed_identity_for_mutation() {
        let binding = serde_json::json!({"binding_id": "binding-new", "revoked_at": null});
        let parsed: WorkspaceRuntimeBindingSummary =
            serde_json::from_value(binding.clone()).unwrap();
        assert_eq!(serde_json::to_value(parsed).unwrap(), binding);
        for field in [
            "state",
            "connection_state",
            "workspace_key_id",
            "workspace_trust_id",
            "verification",
        ] {
            let mut obsolete = binding.clone();
            obsolete[field] = serde_json::json!("obsolete");
            assert!(serde_json::from_value::<WorkspaceRuntimeBindingSummary>(obsolete).is_err());
        }
        round_trip(RevokeRuntimeTrustKeyRequest {
            expected_binding_id: "binding-observed".into(),
        });
        assert!(
            serde_json::from_value::<RevokeRuntimeTrustKeyRequest>(serde_json::json!({
                "expected_binding_id": "binding-observed",
                "unexpected_state_guard": 1
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<RemoveRuntimeRequest>(serde_json::json!({
                "operation_id": "remove-binding",
                "expected_binding_id": "binding-observed",
                "unexpected_state_guard": 1
            }))
            .is_err()
        );
        round_trip(RemoveRuntimeRequest {
            operation_id: "remove-binding".into(),
            expected_binding_id: "binding-observed".into(),
        });
    }

    #[test]
    fn repository_key_mutations_require_observed_key_fingerprints() {
        round_trip(DeleteRepositorySshCredentialRequest {
            operation_id: "delete-key".into(),
            expected_public_key_fingerprint: "sha256:observed-key".into(),
        });
        round_trip(DeleteRepositorySshHostTrustRequest {
            operation_id: "delete-trust".into(),
            expected_fingerprint: "sha256:observed-host-key".into(),
        });
        round_trip(RotateRepositorySshCredentialRequest {
            operation_id: "rotate-key".into(),
            expected_public_key_fingerprint: "sha256:observed-key".into(),
            private_key: "fixture-not-a-real-key".into(),
            passphrase: None,
        });
        round_trip(PutRepositorySshHostTrustRequest {
            operation_id: "trust-host".into(),
            host_trust_id: "host-trust".into(),
            hostname: "example.test".into(),
            port: 22,
            host_key: "fixture-host-key".into(),
            expected_fingerprint: None,
        });
        assert!(
            serde_json::from_value::<DeleteRepositorySshCredentialRequest>(serde_json::json!({
                "operation_id": "delete-key",
                "expected_public_key_fingerprint": "sha256:observed-key",
                "unexpected_state_guard": 1
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<DeleteRepositorySshHostTrustRequest>(serde_json::json!({
                "operation_id": "delete-trust",
                "expected_fingerprint": "sha256:observed-host-key",
                "unexpected_state_guard": 1
            }))
            .is_err()
        );
    }

    #[test]
    fn ticket_case_wire_requires_cas_and_judgment_without_client_author() {
        let request = serde_json::json!({
            "operation_key": "question-answered",
            "expected_content_digest": "ticket:1",
            "expected_state": "open",
            "expected_closure_operation_key": null,
            "action": {"action": "close", "reason": "completed"},
            "explanation": "Question answered in the thread"
        });
        let parsed: TicketCaseUpdateRequest = serde_json::from_value(request.clone()).unwrap();
        assert!(parsed.references.is_empty());
        assert_eq!(parsed.expected_state, ticket::TicketState::Open);
        for field in [
            "operation_key",
            "expected_content_digest",
            "expected_state",
            "expected_closure_operation_key",
            "action",
            "explanation",
        ] {
            let mut missing = request.clone();
            missing.as_object_mut().unwrap().remove(field);
            assert!(
                serde_json::from_value::<TicketCaseUpdateRequest>(missing).is_err(),
                "{field}"
            );
        }
        for (field, value) in [
            ("author", serde_json::json!("untrusted-author")),
            (
                "requirement_approval_event_id",
                serde_json::json!("not-a-judgment"),
            ),
            ("expected_state", serde_json::json!("done")),
        ] {
            let mut rejected = request.clone();
            rejected[field] = value;
            assert!(
                serde_json::from_value::<TicketCaseUpdateRequest>(rejected).is_err(),
                "{field}"
            );
        }
    }

    #[test]
    fn ticket_case_wire_preserves_actions_and_externally_tagged_other_reason() {
        for action in [
            serde_json::json!({"action": "close", "reason": "not_planned"}),
            serde_json::json!({"action": "reopen"}),
            serde_json::json!({"action": "correct_closure", "reason": {"other": "Deferred by user"}}),
        ] {
            let request = serde_json::json!({
                "operation_key": "case-decision",
                "expected_content_digest": "ticket:2",
                "expected_state": "closed",
                "expected_closure_operation_key": "previous-close",
                "action": action,
                "explanation": "Explicit user decision",
                "references": [{"kind": "ticket", "target": "T-2"}]
            });
            let parsed: TicketCaseUpdateRequest = serde_json::from_value(request.clone()).unwrap();
            assert_eq!(serde_json::to_value(parsed).unwrap(), request);
        }
    }

    #[test]
    fn ticket_assignment_tracking_wire_has_explicit_event_cas_without_actor_claims() {
        for status in ["waiting", "inprogress", "done"] {
            let input = serde_json::json!({"assignment_id":"delegation", "expected_last_event_id":"observed-event", "operation_key":"handling", "tracking":{"status":status, "waiting_reason":null, "progress":"Investigated", "next_action":null, "result":null}});
            let request: TicketAssignmentTrackingUpdateRequest =
                serde_json::from_value(input.clone()).unwrap();
            assert_eq!(serde_json::to_value(request).unwrap(), input);
            for field in [
                "assignment_id",
                "expected_last_event_id",
                "operation_key",
                "tracking",
            ] {
                let mut missing = input.clone();
                missing.as_object_mut().unwrap().remove(field);
                assert!(
                    serde_json::from_value::<TicketAssignmentTrackingUpdateRequest>(missing)
                        .is_err(),
                    "{field}"
                );
            }
            for field in [
                "author",
                "role",
                "source_context",
                "runtime_id",
                "worker_id",
            ] {
                let mut invalid = input.clone();
                invalid[field] = serde_json::json!("orchestrator");
                assert!(
                    serde_json::from_value::<TicketAssignmentTrackingUpdateRequest>(invalid)
                        .is_err(),
                    "{field}"
                );
            }
            let mut invalid = input.clone();
            invalid["tracking"]["status"] = serde_json::json!("running");
            assert!(
                serde_json::from_value::<TicketAssignmentTrackingUpdateRequest>(invalid).is_err()
            );
        }
    }

    #[test]
    fn ticket_query_accepts_only_case_states_and_current_attention_filters() {
        let parsed: TicketQueryRequest = serde_json::from_value(serde_json::json!({
            "states": ["open", "closed"], "attention": ["blocked", "missing_evidence"]
        }))
        .unwrap();
        assert_eq!(parsed.states[0], ticket::TicketState::Open);
        for state in [
            "planning",
            "ready",
            "queued",
            "inprogress",
            "in_progress",
            "done",
        ] {
            assert!(
                serde_json::from_value::<TicketQueryRequest>(
                    serde_json::json!({"states": [state]})
                )
                .is_err(),
                "{state}"
            );
        }
        for attention in ["done_not_closed", "ready"] {
            assert!(
                serde_json::from_value::<TicketQueryRequest>(
                    serde_json::json!({"attention": [attention]})
                )
                .is_err(),
                "{attention}"
            );
        }
    }

    #[test]
    fn ticket_case_route_replaces_all_legacy_case_judgment_bypasses() {
        let operations = ServerApiMetadata::OPERATIONS;
        for removed in [
            "ticket_complete",
            "ticket_close",
            "ticket_close_record",
            "ticket_state_update",
            "ticket_state_transition",
            "ticket_state_change_add",
            "ticket_state_field_set",
            "ticket_workflow_state_set",
        ] {
            assert!(
                !operations
                    .iter()
                    .any(|operation| operation.operation_id == removed),
                "{removed}"
            );
        }
        let operation = operations
            .iter()
            .find(|operation| operation.operation_id == "ticket_case_update")
            .unwrap();
        assert_eq!(operation.method, HttpMethod::Post);
        assert_eq!(
            operation.path,
            "/workspaces/{workspace_id}/tickets/{ticket_id}/case"
        );
    }

    #[cfg(feature = "typescript")]
    #[test]
    fn generated_catalog_typescript_keeps_public_wrappers_and_nullability() {
        let output = legacy_catalog_typescript();
        assert!(
            output.contains("export type WorkspaceCatalogListResponse = Array<WorkspaceSummary>")
        );
        assert!(output.contains("export type WorkspaceResponse ="));
        assert!(output.contains("permissions: WorkspacePermissionSummary"));
        assert!(output.contains(
            "import type { RepositoryObservedStatus, RepositorySource } from \"./repository-api\";"
        ));
        assert!(!output.contains("export type RepositoryListResponse ="));
        assert!(!output.contains("export type RepositoryDetailResponse ="));
        assert!(!output.contains("export type RepositorySummary ="));
        assert!(!output.contains("export type RepositorySource ="));
        assert!(!output.contains("export type RepositoryObservedStatus ="));
        assert!(output.contains("export type WorkspaceMetadataSettingsResponse ="));
        assert!(output.contains("export type WorkspaceMetadataMutationResponse ="));
        assert!(output.contains("export type WorkspaceConfigTreeResponse ="));
        assert!(output.contains("export type ConfigCommitRequest ="));
        assert!(output.contains("export type ProfileSettingsResponse ="));
        assert!(output.contains("base_digest: string"));
        assert!(output.contains("provenance: WorkspaceProfileSourceProvenance"));
        assert!(output.contains(
            "export type WorkspaceProfileSourceProvenance = \"project_profile_source_tree\""
        ));
        assert!(!output.contains("export type RuntimeConnectionTestResponse ="));
        assert!(!output.contains("export type RuntimePublicIdentityBundle ="));
        assert!(!output.contains("export type WorkspaceRuntimeResource ="));
        assert!(!output.contains("repository_key: string, display_name"));
    }

    #[cfg(feature = "typescript")]
    #[test]
    fn generated_legacy_server_api_contract_is_current() {
        fn normalize(value: &str) -> String {
            value
                .chars()
                .filter_map(|character| match character {
                    character if character.is_whitespace() => None,
                    ',' => Some(';'),
                    character => Some(character),
                })
                .collect::<String>()
                .replace("=|", "=")
                .replace(";}", "}")
        }

        let expected = legacy_catalog_typescript();
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../web/workspace/src/lib/generated/legacy-server-api.ts");
        let actual = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("failed to read {}: {error}", path.display()));
        assert_eq!(
            normalize(&actual),
            normalize(&expected),
            "regenerate legacy Server API TypeScript types and format the generated file",
        );
    }

    #[test]
    fn review_submission_wire_preserves_verdict_and_separate_publication_observation() {
        let response = serde_json::json!({
            "event_id":"verdict", "sequence":2, "created_at":"2026-12-09T00:00:00Z",
            "request_event_id":"request", "subject_ref":"source",
            "ticket_content_digest":"digest", "ticket_merge_request_subjects":[],
            "decision":"approve", "body":"independent judgment", "findings":[],
            "reviewer":{"runtime_id":"runtime","worker_id":"reviewer"},
            "review_attempt":{"request_event_id":"request", "subject_ref":"source",
                "verdict":{"state":"saved","event_id":"verdict","decision":"approve"},
                "grant":"consumed", "snapshot":"unknown", "next_action":"do_not_resubmit"},
            "publication":{"state":"unconfirmed"}
        });
        let typed: ReviewSubmissionResponse = serde_json::from_value(response.clone()).unwrap();
        assert_eq!(serde_json::to_value(&typed).unwrap(), response);
        assert_eq!(typed.review.event_id, "verdict");
        assert_eq!(typed.publication, ReviewPublicationState::Unconfirmed);
        assert!(matches!(
            typed.review_attempt.verdict,
            ReviewVerdictState::Saved { .. }
        ));
    }

    #[test]
    fn worker_resource_key_is_required() {
        let payload = serde_json::json!({
            "runtime_id": "arcadia",
            "worker_id": "worker-1",
            "host_id": "host",
            "display_name": "Coder",
            "label": "Coder",
            "workspace": {
                "visibility": "workspace",
                "identity": "workspace-test"
            },
            "state": "idle",
            "implementation": {"kind": "worker", "display_hint": "Coder"},
        });

        assert!(serde_json::from_value::<WorkerSummary>(payload).is_err());
    }

    fn round_trip<T>(value: T)
    where
        T: std::fmt::Debug + PartialEq + Serialize + for<'de> Deserialize<'de>,
    {
        let encoded = serde_json::to_vec(&value).expect("fixture should serialize");
        let decoded: T = serde_json::from_slice(&encoded).expect("fixture should deserialize");
        assert_eq!(decoded, value);
    }

    #[test]
    fn workspace_metadata_and_profile_projection_fixtures_round_trip() {
        let diagnostic = Diagnostic {
            code: "profile_projection_warning".to_string(),
            severity: DiagnosticSeverity::Warning,
            message: "projected from the active config content".to_string(),
        };
        let metadata = WorkspaceMetadataSettingsResponse {
            workspace_id: "workspace-test".to_string(),
            display_name: "Test".to_string(),
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-02T00:00:00Z".to_string(),
            source: "workspace-config".to_string(),
            diagnostics: vec![diagnostic.clone()],
        };
        round_trip(metadata.clone());
        round_trip(UpdateWorkspaceMetadataRequest {
            display_name: "Renamed".to_string(),
            expected_updated_at: metadata.updated_at.clone(),
        });
        round_trip(WorkspaceMetadataMutationResponse {
            workspace: metadata,
            diagnostics: vec![],
        });

        round_trip(ProfileSettingsResponse {
            workspace_id: "workspace-test".to_string(),
            tree_digest: Some("sha256:tree".to_string()),
            projection_digest: Some("sha256:projection".to_string()),
            default_profile: Some("workspace:coder".to_string()),
            profiles: vec![WorkspaceProfileSummary {
                profile_id: "workspace:coder".to_string(),
                selector: "workspace:coder".to_string(),
                label: "Coder".to_string(),
                source_kind: "project".to_string(),
                profile_source_id: Some("profile-source-1".to_string()),
                description: None,
                editable: true,
                is_default: true,
                diagnostics: vec![diagnostic.clone()],
            }],
            sources: vec![WorkspaceProfileSourceSummary {
                profile_source_id: "profile-source-1".to_string(),
                display_path: "profiles/coder.dcdl".to_string(),
                kind: "profile".to_string(),
                content_type: "text/x-decodal".to_string(),
                content_digest: "sha256:source".to_string(),
                provenance: WorkspaceProfileSourceProvenance::ProjectProfileSourceTree,
                editable: false,
                size_bytes: 128,
                diagnostics: vec![],
            }],
            diagnostics: vec![diagnostic],
        });

        let absent_optional_fields = serde_json::json!({
            "workspace_id": "workspace-test",
            "profiles": [],
            "sources": [],
            "diagnostics": []
        });
        let decoded: ProfileSettingsResponse =
            serde_json::from_value(absent_optional_fields.clone()).unwrap();
        assert_eq!(decoded.tree_digest, None);
        assert_eq!(decoded.projection_digest, None);
        assert_eq!(decoded.default_profile, None);
        assert_eq!(
            serde_json::to_value(decoded).unwrap(),
            absent_optional_fields
        );
    }

    #[test]
    fn workspace_signing_identity_wire_contract_omits_private_and_pending_fields() {
        let response = WorkspaceSigningIdentityResponse {
            identity: WorkspaceSigningIdentityPublic {
                workspace_id: "workspace-test".to_string(),
                key_id: "WK-test".to_string(),
                algorithm: "ed25519".to_string(),
                public_key: None,
                public_key_fingerprint: None,
                state: WorkspaceSigningIdentityState::PendingProvisioning,
                created_at: "2026-01-01T00:00:00Z".to_string(),
                provisioned_at: None,
            },
            public_bundle: None,
        };
        let encoded = serde_json::to_value(&response).unwrap();
        assert_eq!(
            encoded,
            serde_json::json!({
                "identity": {
                    "workspace_id": "workspace-test",
                    "key_id": "WK-test",
                    "algorithm": "ed25519",
                    "state": "pending_provisioning",
                    "created_at": "2026-01-01T00:00:00Z"
                }
            })
        );
        assert!(
            serde_json::from_value::<WorkspaceSigningIdentityResponse>(serde_json::json!({
                "identity": encoded["identity"].clone(),
                "private_material_ref": "must-not-cross-the-wire"
            }))
            .is_err()
        );
    }

    fn companion_worker() -> WorkspaceWorkerDiscoveryItem {
        WorkspaceWorkerDiscoveryItem {
            subject: WorkspaceWorkerSubject::RuntimeWorker {
                runtime_id: "arcadia".to_string(),
                worker_id: "worker-7".to_string(),
            },
            resource_key: "W-7".to_string(),
            display_name: "Companion".to_string(),
            profile: Some("builtin:companion".to_string()),
            status: Some("idle".to_string()),
        }
    }

    #[test]
    fn companion_status_fixtures_round_trip() {
        for state in [
            CompanionLifecycleState::Idle,
            CompanionLifecycleState::Running,
            CompanionLifecycleState::Stopped,
        ] {
            round_trip(CompanionStatusResponse {
                state,
                worker: Some(companion_worker()),
                transport: CompanionTransportSummary {
                    mode: "worker_runtime".to_string(),
                    available: state != CompanionLifecycleState::Stopped,
                },
                diagnostics: Vec::new(),
            });
        }
    }

    #[test]
    fn companion_message_fixtures_round_trip() {
        for state in [
            CompanionMessageDisposition::Accepted,
            CompanionMessageDisposition::Rejected,
        ] {
            round_trip(CompanionMessageResponse {
                state,
                message: if state == CompanionMessageDisposition::Accepted {
                    "accepted"
                } else {
                    "rejected"
                }
                .to_string(),
            });
        }
    }

    #[test]
    fn auth_server_fixtures_round_trip_through_shared_dtos() {
        let whoami = serde_json::json!({
            "actor": {
                "user_id": "user-1",
                "account_id": "account-1",
                "handle": "hare",
                "display_name": "Hare",
                "auth_method": "browser_session"
            },
            "session": { "kind": "authenticated", "expires_at": "2026-10-20T00:00:00Z" },
            "authentication_reference": "synthetic-session-reference"
        });
        let decoded = serde_json::from_value::<WhoamiResponse>(whoami.clone())
            .expect("server whoami fixture should match shared DTO");
        assert_eq!(serde_json::to_value(decoded).unwrap(), whoami);

        let auth_config = serde_json::json!({
            "rp_id": "yoi.example",
            "origin": "https://yoi.example",
            "public_base_url": "https://yoi.example",
            "cookie_name": "yoi_workspace_session"
        });
        let decoded = serde_json::from_value::<AuthPublicConfig>(auth_config.clone())
            .expect("server auth-config fixture should match shared DTO");
        assert_eq!(serde_json::to_value(decoded).unwrap(), auth_config);

        let auth_user = serde_json::json!({
            "user": {
                "user_id": "user-1",
                "account_id": "account-1",
                "handle": "hare",
                "display_name": "Hare"
            },
            "authentication_reference": "synthetic-session-reference"
        });
        let decoded = serde_json::from_value::<AuthUserResponse>(auth_user.clone())
            .expect("server auth-user fixture should match shared DTO");
        assert_eq!(serde_json::to_value(decoded).unwrap(), auth_user);

        let registration_options = serde_json::json!({
            "challenge_id": "challenge-1",
            "public_key": {
                "publicKey": {
                    "challenge": "AQID",
                    "rp": {"id": "localhost", "name": "Yoi"},
                    "user": {"id": "BAUG", "name": "hare", "displayName": "Hare"},
                    "pubKeyCredParams": [{"type": "public-key", "alg": -7}]
                }
            }
        });
        let decoded = serde_json::from_value::<PasskeyRegistrationOptionsResponse>(
            registration_options.clone(),
        )
        .expect("server registration options fixture should match shared DTO");
        assert_eq!(serde_json::to_value(decoded).unwrap(), registration_options);

        let registration_complete = serde_json::json!({
            "challenge_id": "challenge-1",
            "credential": {
                "id": "AQID",
                "rawId": "AQID",
                "response": {
                    "attestationObject": "AQID",
                    "clientDataJSON": "AQID",
                    "transports": ["internal"]
                },
                "type": "public-key",
                "clientExtensionResults": {},
                "authenticatorAttachment": "platform"
            }
        });
        let decoded =
            serde_json::from_value::<PasskeyRegistrationCompleteRequest>(registration_complete)
                .expect("server registration-complete fixture should match shared DTO");
        let encoded = serde_json::to_value(decoded).unwrap();
        serde_json::from_value::<PasskeyRegistrationCompleteRequest>(encoded)
            .expect("registration-complete DTO should round-trip");

        let login_options = serde_json::json!({
            "challenge_id": "challenge-2",
            "public_key": {
                "publicKey": {
                    "challenge": "AQID",
                    "rpId": "localhost",
                    "allowCredentials": [],
                    "userVerification": "preferred"
                }
            }
        });
        let decoded = serde_json::from_value::<PasskeyLoginOptionsResponse>(login_options.clone())
            .expect("server login-options fixture should match shared DTO");
        assert_eq!(serde_json::to_value(decoded).unwrap(), login_options);

        let login_complete = serde_json::json!({
            "challenge_id": "challenge-2",
            "credential": {
                "id": "AQID",
                "rawId": "AQID",
                "response": {
                    "authenticatorData": "AQID",
                    "clientDataJSON": "AQID",
                    "signature": "AQID",
                    "userHandle": null
                },
                "type": "public-key",
                "clientExtensionResults": {},
                "authenticatorAttachment": "platform"
            }
        });
        let decoded = serde_json::from_value::<PasskeyLoginCompleteRequest>(login_complete)
            .expect("server login-complete fixture should match shared DTO");
        let encoded = serde_json::to_value(decoded).unwrap();
        serde_json::from_value::<PasskeyLoginCompleteRequest>(encoded)
            .expect("login-complete DTO should round-trip");

        let device_start = serde_json::json!({
            "device_code": "device-secret",
            "user_code": "ABCD-EFGH",
            "verification_uri": "https://yoi.example/login/device",
            "verification_uri_complete": "https://yoi.example/login/device?user_code=ABCD-EFGH",
            "expires_in": 600,
            "interval": 2
        });
        let decoded = serde_json::from_value::<DeviceLoginStartResponse>(device_start.clone())
            .expect("server device-login fixture should match shared DTO");
        assert_eq!(serde_json::to_value(decoded).unwrap(), device_start);

        let approved_user = AuthenticatedUser {
            user_id: "user-1".to_string(),
            account_id: "account-1".to_string(),
            handle: "hare".to_string(),
            display_name: "Hare".to_string(),
        };
        round_trip(DeviceLoginApproveResponse {
            status: DeviceLoginApprovalStatus::Approved,
            user: approved_user,
        });
        for status in [
            DeviceLoginPollStatus::Pending,
            DeviceLoginPollStatus::Expired,
            DeviceLoginPollStatus::Denied,
            DeviceLoginPollStatus::Consumed,
        ] {
            round_trip(DeviceLoginPollResponse {
                status,
                access_token: None,
                token_type: None,
            });
        }
        round_trip(DeviceLoginPollResponse {
            status: DeviceLoginPollStatus::Approved,
            access_token: Some("access-secret".to_string()),
            token_type: Some(DeviceAccessTokenType::Bearer),
        });
        round_trip(LogoutResponse {
            status: LogoutStatus::LoggedOut,
        });
    }

    #[test]
    fn auth_dtos_reject_unknown_status_and_fields() {
        let unknown_status = serde_json::json!({"status": "future_status"});
        assert!(
            serde_json::from_value::<DeviceLoginPollResponse>(unknown_status).is_err(),
            "unknown device-login statuses must fail closed"
        );

        let unsafe_expiry = serde_json::json!({
            "device_code": "device-secret",
            "user_code": "ABCD-EFGH",
            "verification_uri": "https://yoi.example/login/device",
            "verification_uri_complete": "https://yoi.example/login/device?user_code=ABCD-EFGH",
            "expires_in": 0,
            "interval": 2
        });
        assert!(serde_json::from_value::<DeviceLoginStartResponse>(unsafe_expiry).is_err());

        let malformed_credential = serde_json::json!({
            "challenge_id": "challenge-1",
            "credential": {
                "id": "AQID",
                "rawId": "AQID",
                "type": "public-key",
                "response": {"clientDataJSON": 42}
            }
        });
        assert!(
            serde_json::from_value::<PasskeyLoginCompleteRequest>(malformed_credential).is_err(),
            "malformed passkey credential payloads must fail closed"
        );

        let unexpected_field = serde_json::json!({
            "actor": null,
            "session": { "kind": "anonymous" },
            "access_token": "must-not-be-accepted"
        });
        assert!(serde_json::from_value::<WhoamiResponse>(unexpected_field).is_err());
    }

    #[test]
    fn whoami_session_json_distinguishes_anonymous_expired_and_token_auth() {
        for session in [
            serde_json::json!({"kind":"anonymous"}),
            serde_json::json!({"kind":"expired"}),
            serde_json::json!({"kind":"authenticated", "expires_at":null}),
        ] {
            let value = serde_json::json!({"actor":null, "session":session, "authentication_reference": null});
            let response: WhoamiResponse = serde_json::from_value(value.clone()).unwrap();
            assert_eq!(serde_json::to_value(response).unwrap(), value);
        }
        for session in [
            serde_json::json!({"kind":"unknown"}),
            serde_json::json!({"kind":"expired", "expires_at":null}),
        ] {
            assert!(
                serde_json::from_value::<WhoamiResponse>(
                    serde_json::json!({"actor":null, "session":session})
                )
                .is_err()
            );
        }
    }

    #[test]
    fn device_login_debug_output_redacts_secret_material() {
        let start = DeviceLoginStartResponse {
            device_code: "device-secret".to_string(),
            user_code: "ABCD-EFGH".to_string(),
            verification_uri: "https://yoi.example/login/device".to_string(),
            verification_uri_complete: "https://yoi.example/login/device?user_code=ABCD-EFGH"
                .to_string(),
            expires_in: 600,
            interval: 2,
        };
        let start_debug = format!("{start:?}");
        assert!(!start_debug.contains("device-secret"));
        assert!(start_debug.contains("[redacted]"));

        let poll = DeviceLoginPollResponse {
            status: DeviceLoginPollStatus::Approved,
            access_token: Some("access-secret".to_string()),
            token_type: Some(DeviceAccessTokenType::Bearer),
        };
        let poll_debug = format!("{poll:?}");
        assert!(!poll_debug.contains("access-secret"));
        assert!(poll_debug.contains("[redacted]"));
    }

    #[cfg(feature = "typescript")]
    #[test]
    fn generated_auth_api_contract_is_current() {
        let expected = auth_api_typescript();
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../web/workspace/src/lib/generated/auth-api.ts");
        let actual = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("failed to read {}: {error}", path.display()));
        assert_eq!(
            normalized_typescript(actual),
            normalized_typescript(expected),
            "regenerate auth API TypeScript types with `cargo run -q -p server-api --features typescript --example generate_auth_api_types > web/workspace/src/lib/generated/auth-api.ts` and format the generated file",
        );
    }

    #[test]
    fn companion_transcript_fixture_round_trips() {
        round_trip(CompanionTranscriptProjection {
            state: CompanionLifecycleState::Idle,
            start: 0,
            limit: 2,
            total: 2,
            next: None,
            items: vec![
                CompanionTranscriptItem {
                    sequence: 1,
                    role: CompanionTranscriptRole::User,
                    content: "hello".to_string(),
                    created_at: "2026-08-31T00:00:00Z".to_string(),
                },
                CompanionTranscriptItem {
                    sequence: 2,
                    role: CompanionTranscriptRole::Assistant,
                    content: "hi".to_string(),
                    created_at: "2026-08-31T00:00:01Z".to_string(),
                },
            ],
        });
    }

    #[test]
    fn companion_transcript_rejects_system_and_private_fields() {
        let public_item = CompanionTranscriptItem {
            sequence: 1,
            role: CompanionTranscriptRole::Assistant,
            content: "visible".to_string(),
            created_at: "2026-08-31T00:00:00Z".to_string(),
        };
        let public_fields = serde_json::to_value(public_item)
            .expect("public transcript item should serialize")
            .as_object()
            .expect("public transcript item should be an object")
            .keys()
            .cloned()
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(
            public_fields,
            ["content", "created_at", "role", "sequence"]
                .into_iter()
                .map(str::to_string)
                .collect()
        );

        let system_item = serde_json::json!({
            "sequence": 1,
            "role": "system",
            "content": "raw system prompt",
            "created_at": "2026-08-31T00:00:00Z"
        });
        assert!(serde_json::from_value::<CompanionTranscriptItem>(system_item).is_err());

        let private_item = serde_json::json!({
            "sequence": 1,
            "role": "assistant",
            "content": "visible",
            "created_at": "2026-08-31T00:00:00Z",
            "reasoning": "hidden",
            "credential": "secret",
            "provider_session_id": "session-private"
        });
        assert!(serde_json::from_value::<CompanionTranscriptItem>(private_item).is_err());
    }

    #[test]
    fn structured_invocation_input_round_trips_through_typed_api() {
        let json = serde_json::json!({"kind":"user", "content":"", "segments":[{"kind":"feature_invoke", "invocation":{
            "invocation_id":"stable-invoke", "identity":"builtin:test/prepare", "name":"prepare",
            "arguments":[{"name":"path", "value":{"kind":"string","value":"資料/a b"}}]
        }}]});
        let request: RuntimeWorkerInputRequest = serde_json::from_value(json.clone()).unwrap();
        assert!(
            matches!(&request.segments.as_ref().unwrap()[0], protocol::Segment::FeatureInvoke { invocation }
            if invocation.identity.0 == "builtin:test/prepare" && invocation.invocation_id == "stable-invoke")
        );
        assert_eq!(serde_json::to_value(request).unwrap(), json);
        let mut invalid = json;
        invalid["segments"][0]["invocation"]["arguments"][0]["value"] =
            serde_json::json!({"kind":"integer","value":2147483648_i64});
        assert!(serde_json::from_value::<RuntimeWorkerInputRequest>(invalid).is_err());
    }

    #[test]
    fn feature_completion_contract_is_typed_and_preserves_argument_context() {
        let json = serde_json::json!({"kind":"feature_argument", "prefix":"資料/", "context":{"invocation":"builtin:test/prepare","argument":"path"}});
        let request: RuntimeWorkerCompletionsRequest =
            serde_json::from_value(json.clone()).unwrap();
        assert_eq!(request.kind, protocol::CompletionKind::FeatureArgument);
        assert_eq!(serde_json::to_value(request).unwrap(), json);
        assert!(
            serde_json::from_value::<RuntimeWorkerCompletionsRequest>(
                serde_json::json!({"kind":"unknown"})
            )
            .is_err()
        );
        assert!(
            serde_json::from_value::<RuntimeWorkerCompletionsRequest>(
                serde_json::json!({"kind":"feature_argument", "context":{"invocation":123}})
            )
            .is_err()
        );
    }

    #[test]
    fn generated_companion_api_contract_is_current() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let input =
            std::fs::read_to_string(root.join(crate::repository_openapi_typescript::INPUT_PATH))
                .expect("read Server API OpenAPI artifact");
        let expected = crate::repository_openapi_typescript::generate_companion_typescript(&input)
            .expect("generate Companion API TypeScript");
        let path = root.join(crate::repository_openapi_typescript::COMPANION_OUTPUT_PATH);
        let actual = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("failed to read {}: {error}", path.display()));
        assert_eq!(
            actual, expected,
            "regenerate Companion API TypeScript types with `cargo run -q -p server-api --example generate_companion_api_types`",
        );
    }

    #[test]
    fn workdir_create_request_preserves_optional_operation_fields() {
        let payload = serde_json::json!({"repository_key": "main"});
        let request = serde_json::from_value::<WorkingDirectoryCreateRequest>(payload)
            .expect("optional create fields may be absent");

        assert_eq!(request.runtime_id, None);
        assert_eq!(request.selector, None);
        assert_eq!(request.operation_id, None);

        let serialized = serde_json::to_value(request).expect("serialize create request");
        assert_eq!(serialized, serde_json::json!({"repository_key": "main"}));
    }

    #[test]
    fn workdir_create_request_rejects_stale_or_incomplete_json() {
        let stale = serde_json::json!({
            "repository_key": "main",
            "selector": "develop",
            "path": "/tmp/workdir"
        });
        assert!(serde_json::from_value::<WorkingDirectoryCreateRequest>(stale).is_err());

        let incomplete = serde_json::json!({
            "runtime_id": "arcadia",
            "operation_id": "operation-1"
        });
        assert!(serde_json::from_value::<WorkingDirectoryCreateRequest>(incomplete).is_err());
    }

    #[test]
    fn workdir_summary_omits_absent_optional_fields_on_the_wire() {
        let value = serde_json::to_value(WorkingDirectorySummary {
            working_directory_id: "workdir-1".into(),
            display_name: None,
            source: WorkingDirectorySource::Repository {
                repository_key: "main".into(),
            },
            creation_selector: None,
            creation_ref: None,
            creation_tree: None,
            current_selector: None,
            current_ref: None,
            current_tree: None,
            observed_at_epoch_seconds: None,
            materializer_kind: WorkingDirectoryMaterializerKind::RuntimeGitClone,
            cleanup_target: None,
            status: WorkingDirectoryStatusKind::Active,
            cleanliness: None,
            occupied_by: None,
        })
        .expect("serialize Workdir summary");
        let object = value.as_object().expect("Workdir summary object");

        for key in [
            "creation_selector",
            "creation_ref",
            "creation_tree",
            "current_selector",
            "current_ref",
            "current_tree",
            "observed_at_epoch_seconds",
            "cleanup_target",
            "cleanliness",
            "occupied_by",
        ] {
            assert!(
                !object.contains_key(key),
                "absent field {key} must be omitted"
            );
        }
    }

    #[test]
    fn external_workdir_summary_separates_grant_and_attachment_effective_permissions() {
        let summary = WorkingDirectorySummary {
            working_directory_id: "external-1".into(),
            display_name: Some("Session data".into()),
            source: WorkingDirectorySource::ExternalGrant {
                grant_id: "grant-1".into(),
                grant_permissions: ExternalWorkdirPermissions {
                    read: true,
                    write: false,
                    command: true,
                },
            },
            creation_selector: None,
            creation_ref: None,
            creation_tree: None,
            current_selector: None,
            current_ref: None,
            current_tree: None,
            observed_at_epoch_seconds: None,
            materializer_kind: WorkingDirectoryMaterializerKind::ClientHostedExternal,
            cleanup_target: None,
            status: WorkingDirectoryStatusKind::Active,
            cleanliness: Some("unknown".into()),
            occupied_by: None,
        };
        let value = serde_json::to_value(WorkerWorkdirAttachmentSummary {
            alias: "sessions".into(),
            effective_permissions: ExternalWorkdirPermissions {
                read: false,
                write: false,
                command: true,
            },
            working_directory: summary,
        })
        .unwrap();

        assert_eq!(
            value["working_directory"]["source"]["grant_permissions"],
            serde_json::json!({"read": true, "write": false, "command": true})
        );
        assert_eq!(
            value["effective_permissions"],
            serde_json::json!({"read": false, "write": false, "command": true})
        );
        let mut missing = value;
        missing["working_directory"]["source"]
            .as_object_mut()
            .unwrap()
            .remove("grant_permissions");
        assert!(serde_json::from_value::<WorkerWorkdirAttachmentSummary>(missing).is_err());
    }

    #[test]
    fn workdir_response_rejects_stale_occupancy_shape() {
        let stale = serde_json::json!({
            "workspace_id": "workspace-test",
            "items": [{
                "working_directory_id": "workdir-1",
                "repository_key": "main",
                "materializer_kind": "runtime_git_clone",
                "status": "active",
                "occupied_by": {
                    "runtime_worker_id": "worker-1",
                    "display_name": "Coder",
                    "linked_at": "2026-01-01T00:00:00Z"
                }
            }],
            "diagnostics": []
        });

        assert!(serde_json::from_value::<WorkingDirectoryListResponse>(stale).is_err());
    }
}

#[cfg(test)]
mod openapi_artifact_tests {
    use super::*;

    #[test]
    fn canonical_openapi_artifact_is_current() {
        let generated = canonical_openapi_document()
            .expect("canonical OpenAPI contract must be valid")
            .to_json()
            .expect("canonical OpenAPI contract must serialize");
        let checked_in = include_str!("../../../openapi/server-api.json");
        assert_eq!(
            generated, checked_in,
            "regenerate with `cargo run -p server-api --example export_openapi -- openapi/server-api.json`",
        );
    }

    #[test]
    fn attachment_upload_openapi_uses_required_binary_body_and_json_response() {
        let value = canonical_openapi_document()
            .expect("canonical OpenAPI contract must build")
            .as_value()
            .clone();
        let operation = &value["paths"]["/api/w/{workspace_id}/runtimes/{runtime_id}/workers/{worker_id}/attachment-uploads/{upload_id}"]
            ["put"];
        assert_eq!(operation["operationId"], "runtime_worker_attachment_upload");
        assert_eq!(
            operation["requestBody"],
            serde_json::json!({
                "required": true,
                "content": {
                    "application/octet-stream": {
                        "schema": { "type": "string", "format": "binary" }
                    }
                }
            })
        );
        assert_eq!(
            operation["responses"]["200"]["content"]["application/json"]["schema"]["$ref"],
            "#/components/schemas/WorkerFileUploadResponse"
        );
        assert!(
            value["components"]["schemas"]
                .as_object()
                .expect("schema components")
                .get("BinaryBody")
                .is_none()
        );
    }

    #[test]
    fn server_api_openapi_security_matches_workspace_server_auth_semantics() {
        const PUBLIC_UNAUTHENTICATED: &[&str] = &[
            "health",
            "auth_config",
            "auth_registration_policy",
            "auth_activation_options",
            "auth_activation_complete",
            "auth_passkey_addition_code_options",
            "auth_passkey_addition_code_complete",
            "auth_bootstrap_user",
            "auth_passkey_registration_options",
            "auth_passkey_registration_complete",
            "auth_passkey_login_options",
            "auth_passkey_login_complete",
            "auth_device_login_start",
            "auth_device_login_poll",
            "auth_logout",
            "auth_whoami",
            "runtime_enrollment_identity",
        ];
        // Enrollment uses its bounded signed body before a binding exists, not account bearer
        // authentication or the binding-dependent Runtime request-source proof.
        const RUNTIME_ENROLLMENT_PROOF: &[&str] =
            &["runtime_enrollment_submit", "runtime_enrollment_status"];
        // These operations are authenticated by Runtime request-source proof, Worker source
        // identity, or a one-use Reviewer capability. They remain generated Rust client/Axum
        // operations, but must not appear as unauthenticated operations in the public OpenAPI.
        const SIGNED_INTERNAL: &[&str] = &[
            "plugin_artifact_authorize",
            "plugin_artifact_pull",
            "operation_authorize",
            "bound_operation_authorize",
            "current_worker_workspace_config_get",
            "current_worker_workspace_config_attach",
            "current_worker_workspace_config_observe",
            "current_worker_workspace_config_read",
            "current_worker_workspace_config_commit",
            "current_worker_workdir_catalog",
            "current_worker_workdir_attachment_list",
            "current_worker_workdir_attach",
            "current_worker_workdir_detach",
            "current_worker_workdir_operation",
            "merge_request_worker_set",
            "merge_request_complete",
            "merge_request_comment",
            "merge_request_open",
            "merge_request_review_capability_register",
            "merge_request_review_revoke",
            "merge_request_review_submit",
            "merge_request_reviewer_child_register",
            "runtime_resource_fetch",
            "worker_control_authorize",
            "worker_control_details",
            "worker_control_cancel",
            "worker_control_cancel_outcome",
            "worker_control_input",
            "worker_control_list",
            "worker_control_restore",
            "worker_control_spawn",
            "worker_control_stop",
            "worker_workdir_inspect",
            "worker_workdir_change",
            "worker_workdir_status",
            "worker_observation_capture",
            "worker_observation_sessions",
            "subjektiv_stage_candidate",
            "subjektiv_record_session",
            "subjektiv_worker_connection",
            "chat_worker_operation",
            "subjektiv_memory_backend",
            "subjektiv_session_backend",
            "subjektiv_memory_consolidation",
            "workspace_worker_discovery",
            "workspace_worker_remove",
        ];
        // Session observation retains its existing explicit non-OpenAPI boundary independently of
        // the Runtime/Worker-source signed operation inventory above.
        const OTHER_OPENAPI_EXCLUDED: &[&str] = &["worker_session", "worker_session_history"];
        const DOCUMENTED_SIGNED_INTERNAL: &[&str] = &["workspace_runtime_config", "plugin_host"];
        const BROWSER_ONLY: &[&str] = &[
            "merge_request_selector_repair",
            "auth_passkey_addition_code_status",
            "auth_passkey_addition_code_issue",
            "auth_passkey_addition_code_revoke",
        ];

        let document = canonical_openapi_document().expect("canonical OpenAPI contract must build");
        let value: serde_json::Value =
            serde_json::from_str(&document.to_json().expect("document must serialize"))
                .expect("document must be JSON");
        let paths = value["paths"]
            .as_object()
            .expect("OpenAPI paths must exist");
        let mut documented = std::collections::BTreeMap::new();
        for path in paths.values() {
            for operation in path
                .as_object()
                .expect("OpenAPI path item must be an object")
                .values()
            {
                let operation_id = operation["operationId"]
                    .as_str()
                    .expect("OpenAPI operationId must be a string");
                assert!(
                    documented.insert(operation_id, operation).is_none(),
                    "duplicate OpenAPI operationId {operation_id}"
                );
            }
        }

        let operations = ServerApiMetadata::OPERATIONS
            .iter()
            .filter(|operation| matches!(operation.transport, api_macros::TransportMetadata::Http))
            .collect::<Vec<_>>();
        assert_eq!(
            documented.len() + SIGNED_INTERNAL.len() + OTHER_OPENAPI_EXCLUDED.len(),
            operations.len(),
            "every ServerApi operation must have one bounded OpenAPI auth disposition"
        );
        for operation in operations {
            let operation_id = operation.operation_id;
            if SIGNED_INTERNAL.contains(&operation_id)
                || OTHER_OPENAPI_EXCLUDED.contains(&operation_id)
            {
                assert!(
                    !documented.contains_key(operation_id),
                    "internal/excluded operation {operation_id} must not appear public in OpenAPI"
                );
                continue;
            }

            let documented_operation = documented
                .get(operation_id)
                .unwrap_or_else(|| panic!("missing public OpenAPI operation {operation_id}"));
            let expected = if PUBLIC_UNAUTHENTICATED.contains(&operation_id)
                || RUNTIME_ENROLLMENT_PROOF.contains(&operation_id)
                || DOCUMENTED_SIGNED_INTERNAL.contains(&operation_id)
            {
                &[][..]
            } else if BROWSER_ONLY.contains(&operation_id) {
                &["browserSession"][..]
            } else {
                &["bearerAuth", "browserSession"][..]
            };
            let security = documented_operation.get("security");
            if expected.is_empty() {
                assert!(
                    security.is_none(),
                    "operation {operation_id} uses no account bearer/browser security scheme"
                );
                continue;
            }
            let security = security
                .and_then(serde_json::Value::as_array)
                .unwrap_or_else(|| panic!("authenticated operation {operation_id} lacks security"));
            let mut actual = security
                .iter()
                .map(|requirement| {
                    let requirement = requirement.as_object().unwrap_or_else(|| {
                        panic!("security requirement for {operation_id} must be an object")
                    });
                    assert_eq!(
                        requirement.len(),
                        1,
                        "security alternatives for {operation_id} must remain independent OR choices"
                    );
                    requirement.keys().next().expect("one security scheme").as_str()
                })
                .collect::<Vec<_>>();
            actual.sort_unstable();
            assert_eq!(actual, expected, "security mismatch for {operation_id}");
        }
    }

    #[test]
    fn passkey_addition_rejects_caller_selected_target_fields() {
        for field in ["handle", "user_id", "account_id"] {
            let payload = serde_json::json!({ (field): "other-user" });
            assert!(
                serde_json::from_value::<PasskeyAdditionOptionsRequest>(payload).is_err(),
                "addition must reject caller-selected {field}"
            );
        }
        assert!(
            serde_json::from_value::<PasskeyAdditionOptionsRequest>(serde_json::json!({})).is_err()
        );
    }

    #[test]
    fn passkey_addition_requires_expected_owner_and_binding() {
        let expected = serde_json::json!({
            "expected_user_id": "user-a", "expected_account_id": "account-a",
            "expected_authentication_reference": "reference"
        });
        assert!(serde_json::from_value::<PasskeyAdditionOptionsRequest>(expected.clone()).is_ok());
        for field in [
            "expected_user_id",
            "expected_account_id",
            "expected_authentication_reference",
        ] {
            let mut missing = expected.clone();
            missing.as_object_mut().unwrap().remove(field);
            assert!(serde_json::from_value::<PasskeyAdditionOptionsRequest>(missing).is_err());
        }
    }

    #[test]
    fn auth_workspace_catalog_and_typed_header_contract_is_strict() {
        let document = canonical_openapi_document().expect("canonical OpenAPI contract must build");
        let value: serde_json::Value =
            serde_json::from_str(&document.to_json().expect("document must serialize"))
                .expect("document must be JSON");

        for (path, method) in [
            ("/health", "get"),
            ("/api/auth/config", "get"),
            ("/api/auth/bootstrap-user", "post"),
            ("/api/auth/passkeys/registration/options", "post"),
            ("/api/auth/passkeys/registration/complete", "post"),
            ("/api/auth/passkeys/addition/options", "post"),
            ("/api/auth/passkeys/addition/complete", "post"),
            ("/api/auth/passkeys/login/options", "post"),
            ("/api/auth/passkeys/login/complete", "post"),
            ("/api/auth/logout", "post"),
            ("/api/auth/device-login/start", "post"),
            ("/api/auth/device-login/approve", "post"),
            ("/api/auth/device-login/poll", "post"),
            ("/api/auth/whoami", "get"),
            ("/api/workspaces", "get"),
            ("/api/workspaces", "post"),
            ("/api/workspaces/{workspace_id}/deletion", "get"),
            ("/api/workspaces/{workspace_id}/deletion", "post"),
            ("/api/workspace-deletions/{operation_id}", "get"),
        ] {
            assert!(
                value["paths"][path][method].is_object(),
                "missing {method} {path}"
            );
        }
        let workspace_catalog = &value["paths"]["/api/workspaces"];
        for method in ["get", "post"] {
            assert_eq!(
                workspace_catalog[method]["security"][0]["bearerAuth"],
                serde_json::json!([])
            );
            assert_eq!(
                workspace_catalog[method]["security"][1]["browserSession"],
                serde_json::json!([])
            );
        }
        for status in ["200", "201"] {
            assert!(workspace_catalog["post"]["responses"][status].is_object());
        }
        let deletion_start = &value["paths"]["/api/workspaces/{workspace_id}/deletion"]["post"];
        for status in ["200", "202", "409"] {
            assert!(deletion_start["responses"][status].is_object());
        }
        for path in [
            "/api/auth/passkeys/registration/complete",
            "/api/auth/passkeys/addition/complete",
            "/api/auth/passkeys/login/complete",
            "/api/auth/logout",
        ] {
            let response = &value["paths"][path]["post"]["responses"]["200"];
            assert_eq!(
                response["headers"]["set-cookie"]["schema"]["$ref"],
                "#/components/schemas/SetCookieHeader",
                "cookie response route {path} must declare Set-Cookie"
            );
            assert_eq!(
                response["content"]["application/json"]["schema"]["$ref"],
                if path == "/api/auth/logout" {
                    "#/components/schemas/LogoutResponse"
                } else {
                    "#/components/schemas/AuthUserResponse"
                }
            );
        }
        let runtime_config = &value["paths"]["/api/w/{workspace_id}/runtime-config"]["get"];
        assert_eq!(
            runtime_config["responses"]["200"]["content"]["application/json"]["schema"]["$ref"],
            "#/components/schemas/WorkspaceRuntimeConfigResponse"
        );
        let runtime_config_schema =
            &value["components"]["schemas"]["WorkspaceRuntimeConfigResponse"];
        assert_eq!(runtime_config_schema["type"], "object");
        assert_eq!(runtime_config_schema["additionalProperties"], false);
        assert!(runtime_config_schema["properties"]["metadata"].is_object());
        assert!(runtime_config_schema["properties"]["profiles"].is_object());
        assert!(runtime_config_schema["properties"]["declarations"].is_object());
        assert!(
            value["components"]["schemas"]["WorkspaceRuntimeConfigMetadata"]["properties"]
                ["digest"]
                .is_object()
        );
        assert!(runtime_config["responses"]["304"].get("content").is_none());
        for status in ["200", "304"] {
            assert!(runtime_config["responses"][status]["headers"]["etag"].is_object());
            assert!(runtime_config["responses"][status]["headers"]["cache-control"].is_object());
        }
        for schema in [
            "RepositoryApiError",
            "WorkspaceCreateRequest",
            "WorkspaceDeletionRequest",
            "DeviceLoginStartResponse",
        ] {
            assert_eq!(
                value["components"]["schemas"][schema]["additionalProperties"], false,
                "{schema} must reject unknown fields"
            );
        }
    }

    #[test]
    fn repository_operations_are_in_the_canonical_contract() {
        let document = canonical_openapi_document().expect("canonical OpenAPI contract must build");
        let value: serde_json::Value =
            serde_json::from_str(&document.to_json().expect("document must serialize"))
                .expect("document must be JSON");

        assert_eq!(value["openapi"], "3.1.0");
        assert!(
            value["paths"]
                ["/api/w/{workspace_id}/runtimes/{runtime_id}/workers/{worker_id}/session"]
                .is_null()
        );
        assert!(
            value["info"]["x-yoi-source-digest"]
                .as_str()
                .is_some_and(|digest| digest.starts_with("sha256:"))
        );
        assert_eq!(
            value["paths"]["/api/w/{workspace_id}/repositories"]["get"]["responses"]["200"]["content"]
                ["application/json"]["schema"]["$ref"],
            "#/components/schemas/RepositoryListResponse"
        );
        assert!(value["paths"]["/api/repositories"]["get"].is_object());
        assert!(value["paths"]["/api/repositories/{repository_key}"]["get"].is_object());
        for (path, method) in [
            ("/api/w/{workspace_id}/repositories", "get"),
            ("/api/w/{workspace_id}/repositories", "post"),
            ("/api/w/{workspace_id}/repositories/{repository_key}", "get"),
            ("/api/repositories", "get"),
            ("/api/repositories/{repository_key}", "get"),
        ] {
            let operation = &value["paths"][path][method];
            assert_eq!(
                operation["security"][0]["bearerAuth"],
                serde_json::json!([])
            );
            assert_eq!(
                operation["security"][1]["browserSession"],
                serde_json::json!([])
            );
            for status in ["401", "403", "500"] {
                assert!(
                    operation["responses"][status].is_object(),
                    "missing {method} {path} response {status}"
                );
            }
        }
        let repository_collection = &value["paths"]["/api/w/{workspace_id}/repositories"];
        let repository_create = &repository_collection["post"];
        assert_eq!(
            repository_create["security"][0]["bearerAuth"],
            serde_json::json!([])
        );
        assert_eq!(
            repository_create["security"][1]["browserSession"],
            serde_json::json!([])
        );
        for status in [
            "200", "201", "400", "401", "403", "404", "409", "413", "415", "422", "500",
        ] {
            assert!(
                repository_create["responses"][status].is_object(),
                "missing repository-create response {status}"
            );
        }
        assert_eq!(
            repository_create["responses"]["422"]["content"]["application/json"]["schema"]["$ref"],
            "#/components/schemas/RepositoryApiError"
        );
        assert_eq!(
            value["components"]["securitySchemes"]["bearerAuth"]["scheme"],
            "bearer"
        );
        assert_eq!(
            value["components"]["securitySchemes"]["browserSession"]["in"],
            "cookie"
        );
        assert!(value["paths"]["/api/w/{workspace_id}/repositories/{repository_key}"]
            ["get"]["responses"]["404"]
            .is_object());
    }
}

#[cfg(all(test, feature = "typescript"))]
mod typescript_tests {
    #[test]
    fn generated_repository_access_contract_is_current() {
        let expected = super::repository_access_api_typescript();
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../web/workspace/src/lib/generated/repository-access-api.ts");
        let actual = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("failed to read {}: {error}", path.display()));
        assert_eq!(
            normalize(&actual),
            normalize(&expected),
            "regenerate Repository Access TypeScript types with `cargo run -q -p server-api --features typescript --example generate_repository_access_types > web/workspace/src/lib/generated/repository-access-api.ts` and format the generated file",
        );
    }

    #[test]
    fn generated_repository_access_responses_remain_secret_free() {
        use ts_rs::TS;

        let config = ts_rs::Config::default();
        for declaration in [
            super::RepositorySshCredential::decl(&config),
            super::RepositorySshHostTrust::decl(&config),
            super::RepositoryAccessProjection::decl(&config),
        ] {
            for forbidden in ["private_key", "passphrase", "secret_ref"] {
                assert!(
                    !declaration.contains(forbidden),
                    "Repository Access response declaration must not expose `{forbidden}`"
                );
            }
        }
    }

    fn normalize(value: &str) -> String {
        value
            .chars()
            .filter_map(|character| match character {
                character if character.is_whitespace() => None,
                ',' => Some(';'),
                character => Some(character),
            })
            .collect()
    }
}

#[cfg(test)]
mod workdir_error_diagnostic_tests {
    use super::*;

    #[test]
    fn workdir_internal_diagnostics_never_enter_public_error_body_or_schema() {
        let mut error = WorkdirOperationApiError::provider(workdir::http::WorkdirTransportError {
            host_authorization: None,
            operation_ref: None,
            failure_reason: None,
            code: workdir::http::WorkdirTransportErrorCode::Denied,
            message: "Workdir operation was denied".to_string(),
            denial_reason: Some(workdir::WorkdirDenialReason::OsPermissionDenied),
        });
        error.failure_reason = Some(workdir::WorkdirFailureReason::HttpTimeout);
        error.workdir_log = Some(WorkdirOperationLogContext {
            operation: "write",
            workspace_id_hash: "internal-workspace-fingerprint".to_string(),
            ..Default::default()
        });
        let wire = serde_json::to_value(&error).unwrap();
        assert_eq!(
            wire,
            serde_json::json!({"code": "denied", "message": "Workdir operation was denied"})
        );
        assert_eq!(api_macros::HttpError::status_code(&error), 403);
        let decoded: WorkdirOperationApiError = serde_json::from_value(wire).unwrap();
        assert!(decoded.denial_reason.is_none());
        assert!(decoded.failure_reason.is_none());
        assert!(decoded.workdir_log.is_none());
        let schema = serde_json::to_value(schemars::schema_for!(WorkdirOperationApiError)).unwrap();
        assert!(schema["properties"].get("workdir_log").is_none());
        assert!(schema["properties"].get("denial_reason").is_none());
        assert!(schema["properties"].get("failure_reason").is_none());
    }
}

#[cfg(test)]
mod activation_contract_tests {
    use super::*;

    #[test]
    fn activation_inputs_reject_caller_selected_authority_and_debug_redacts_codes() {
        for field in [
            "account_id",
            "user_id",
            "purpose",
            "is_admin",
            "authentication",
        ] {
            let mut body = serde_json::json!({"handle":"new-user","code":"activation-secret"});
            body[field] = serde_json::json!("caller-controlled");
            assert!(serde_json::from_value::<ActivationOptionsRequest>(body).is_err());
            let mut body = serde_json::json!({"handle":"new-user"});
            body[field] = serde_json::json!("caller-controlled");
            assert!(serde_json::from_value::<ProvisionalAccountRequest>(body).is_err());
        }
        let request = ActivationOptionsRequest {
            handle: "new-user".into(),
            code: "activation-secret".into(),
            browser_origin: None,
        };
        assert!(!format!("{request:?}").contains(&request.code));
        let response = ActivationCodeResponse {
            user: AuthenticatedUser {
                user_id: "u".into(),
                account_id: "a".into(),
                handle: "new-user".into(),
                display_name: "new-user".into(),
            },
            code: "activation-secret".into(),
            expires_at: "2030-01-01T00:00:00Z".into(),
        };
        assert!(!format!("{response:?}").contains(&response.code));
        assert_eq!(
            serde_json::to_value(&response).unwrap()["code"],
            "activation-secret"
        );
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct CommentMergeRequestRequest {
    pub operation_id: String,
    pub expected_owner_operation_id: String,
    pub body: String,
}

/// Records verified manual publication; it never sends a Git push. The source and
/// approval are expectations, not proof. Backend observes the configured provider.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct CompleteMergeRequestRequest {
    pub operation_id: String,
    pub expected_owner_operation_id: String,
    pub approval_event_id: String,
    pub expected_source_ref: String,
}

#[cfg(test)]
mod addition_code_contract_tests {
    use super::*;
    #[test]
    fn addition_code_inputs_reject_authority_injection_and_redact_secrets() {
        let input = serde_json::json!({"handle":"owner","code":"one-time-secret","browser_origin":"https://second.test"});
        let decoded: PasskeyAdditionCodeOptionsRequest =
            serde_json::from_value(input.clone()).unwrap();
        assert!(!format!("{decoded:?}").contains("one-time-secret"));
        for field in ["user_id", "account_id", "purpose", "issuance_id"] {
            let mut injected = input.clone();
            injected[field] = "forged".into();
            assert!(serde_json::from_value::<PasskeyAdditionCodeOptionsRequest>(injected).is_err());
        }
        let issued: PasskeyAdditionCodeResponse = serde_json::from_value(serde_json::json!({
            "user":{"user_id":"u","account_id":"a","handle":"owner","display_name":"Owner"},
            "issuance_id":"i","code":"one-time-secret","target_origin":"https://second.test","expires_at":"expiry",
        })).unwrap();
        assert!(!format!("{issued:?}").contains("one-time-secret"));
        let mut issue = serde_json::json!({"expected_user_id":"u","expected_account_id":"a","expected_authentication_reference":"r","target_origin":"https://second.test"});
        assert!(serde_json::from_value::<PasskeyAdditionCodeRequest>(issue.clone()).is_ok());
        issue["browser_origin"] = "https://first.test".into();
        assert!(serde_json::from_value::<PasskeyAdditionCodeRequest>(issue).is_err());
    }
}
