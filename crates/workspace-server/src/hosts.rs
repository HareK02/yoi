//! Adapter delegating Workspace operations to embedded/remote Runtimes.
//!
//! RuntimeRegistry selects execution owners by Runtime/Worker identity and converts typed
//! requests and results. The Server owns Workdir links, and retention;
//! Runtime owns execution endpoints and lifecycle settlement. Display names, socket/session
//! paths, and catalog state do not grant operation authority.
//!
//! Remote requests match the selected Workspace binding against current configuration before
//! issuing short-lived capabilities with the current Workspace signing identity. A binding match
//! selects a destination, not proof of authentication. Stale clients with replaced/revoked bindings
//! are rejected. Method, path/query, body digest, permission, and target identity are request-bound;
//! verification follows Runtime's current Workspace trust. Past connection tests are not reused
//! as authentication state.

mod filesystem_capacity;
mod history;
#[cfg(unix)]
mod postgres_runtime;
pub use history::HistoryFailure;

use crate::Error;
use crate::resource_broker::BackendResourceBroker;
#[cfg(test)]
use crate::resource_broker::BackendResourceTarget;
use crate::store::{
    ControlPlaneStore, WorkspaceRuntimeAuthenticationMode, WorkspaceRuntimeBinding,
    WorkspaceSigningIdentityRecord,
};
use crate::workspace_signing_identity::WorkspaceSigningIdentityService;
use chrono::Utc;
use protocol::Segment;
use protocol::control_failure::RuntimeControlCause;
use reqwest::blocking::{Client as BlockingHttpClient, RequestBuilder};
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE};
use reqwest::{Client as AsyncHttpClient, StatusCode, Url};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    future::Future,
    io::Read as _,
    net::{IpAddr, SocketAddr, ToSocketAddrs},
    path::PathBuf,
    pin::Pin,
    sync::{Arc, Mutex, RwLock},
    time::Duration,
};
use workdir::{
    Workdir, WorkdirError, WorkdirSessionHandle,
    http::{
        OpenWorkdirSessionRequest, RemoteWorkdirSession, WorkdirHttpAuthorization,
        WorkdirHttpAuthorizationFuture,
    },
};
use worker_runtime::RuntimeWorkspaceScope;
use worker_runtime::catalog::{
    ConfigBundleRef, CreateWorkerRequest, LogicalWorkdirAttachment, ProfileSelector,
    ProfileSourceArchiveSource, RepositoryPublicationRequest, RepositoryPublicationResult,
    RepositoryRefObservation, RepositoryRefObservationRequest,
    WorkerDetail as EmbeddedWorkerDetail, WorkerStatus as EmbeddedWorkerStatus,
    WorkingDirectoryAttachmentClaim, WorkingDirectoryAttachmentRequest,
    WorkingDirectoryAttachmentStatus, WorkingDirectoryRepositoryAccessRequest,
    WorkingDirectoryRequest, WorkingDirectoryStatus, WorkspaceApiRef,
};
use worker_runtime::config_bundle::{ConfigBundle, ConfigBundleAvailability, ConfigBundleSummary};
#[cfg(test)]
use worker_runtime::config_bundle::{
    ConfigBundleMetadata, ConfigBundleProvenance, ConfigProfileDescriptor,
};
use worker_runtime::error::RuntimeError as EmbeddedRuntimeError;
use worker_runtime::fs_store::FsRuntimeStoreOptions;
use worker_runtime::http_server::{
    RUNTIME_PING_PERMISSION, RUNTIME_WORKSPACE_SCOPE_HEADER,
    RuntimeHttpConfigBundleAvailabilityResponse, RuntimeHttpConfigBundleSyncRequest,
    RuntimeHttpErrorResponse, RuntimeHttpPingResponse, RuntimeHttpRepositoryAccessResponse,
    RuntimeHttpUploadedFileDeleteResponse, RuntimeHttpUploadedFileResponse,
    RuntimeHttpWorkingDirectoriesResponse, RuntimeHttpWorkingDirectoryResponse,
    RuntimeHttpWorkspacePromptProjectionRequest, RuntimeHttpWorkspacePromptProjectionResponse,
};
use worker_runtime::identity::{
    RuntimeWorkerRef, WorkerId as EmbeddedWorkerId, WorkerRef as EmbeddedWorkerRef,
};
use worker_runtime::interaction::{
    WorkerInput as EmbeddedWorkerInput, WorkerInputKind as EmbeddedWorkerInputKind,
};
use worker_runtime::management::{RuntimeOptions as EmbeddedRuntimeOptions, RuntimeStatus};
use worker_runtime::profile_archive::ProfileSourceArchive;
use worker_runtime::retention::{
    WorkerRetentionExecutionRequest, WorkerRetentionExecutionResult, WorkerRetentionInventory,
};
use worker_runtime::ssh_host_key_probe::{
    SSH_HOST_KEY_PROBE_OPERATION, SSH_HOST_KEY_PROBE_PATH, SshHostKeyProbeRequest,
    SshHostKeyProbeResponse,
};
use worker_runtime::workspace_issuer::{WorkspaceCapabilityClaims, workspace_request_body_digest};

pub const EMBEDDED_RUNTIME_ID: &str = "embedded-worker-runtime";
const EMBEDDED_HOST_KIND: &str = "embedded-worker-runtime-host";
const REMOTE_HOST_KIND: &str = "remote-worker-runtime-host";
const MAX_DIAGNOSTICS: usize = 16;
const MAX_RUNTIME_PING_RESPONSE_BYTES: usize = 8 * 1024;
const MAX_REMOTE_RUNTIME_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

fn session_recording_capture_transport_budget() -> Result<usize, RuntimeDiagnostic> {
    // Capture budgets include slice metadata/escaping, but exclude the normal
    // endpoint's availability enum. Measure that wrapper from the actual wire
    // DTO rather than reserving an arbitrary number of bytes. The generated
    // Axum/reqwest contract serializes this DTO directly, with no other envelope.
    let encode_error = || {
        diagnostic(
            "recording_capture_transport_budget_failed",
            HostDiagnosticSeverity::Error,
            "could not measure recording capture response envelope",
        )
    };
    let slice = session_store::capture::RecordingCaptureSlice {
        capture: session_store::capture::SessionCapture::from_entries(
            "envelope".to_owned(),
            "envelope".to_owned(),
            0,
            Vec::new(),
            Default::default(),
        )
        .map_err(|_| encode_error())?,
        next: None,
    };
    let slice_bytes = serde_json::to_vec(&slice)
        .map_err(|_| encode_error())?
        .len();
    let response = runtime_api::SessionRecordingCaptureAvailability::Captured { slice };
    let response_bytes = serde_json::to_vec(&response)
        .map_err(|_| encode_error())?
        .len();
    Ok(MAX_REMOTE_RUNTIME_RESPONSE_BYTES - (response_bytes - slice_bytes))
}

// Runtime creation can spend up to 60s bootstrapping; durable Submit
// acceptance is acknowledged before the potentially long run preparation.
const REMOTE_WORKER_CREATE_TIMEOUT: Duration = Duration::from_secs(80);
// Repository materialization can spend up to 300s in Git. Keep the HTTP
// caller alive long enough for Runtime to return its bounded result.
const REMOTE_WORKING_DIRECTORY_CREATE_TIMEOUT: Duration = Duration::from_secs(330);
const REMOTE_WORKER_RETENTION_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_HOST_SCAN: usize = 256;
const MAX_IDENTIFIER_LEN: usize = 120;
const ID_DIGEST_HEX_LEN: usize = 16;

fn run_blocking_http<T, F>(operation: F) -> T
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    match tokio::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(operation)
        }
        Ok(_) => std::thread::spawn(operation)
            .join()
            .expect("blocking HTTP thread panicked"),
        Err(_) => operation(),
    }
}

fn close_abandoned_remote_sessions(
    sessions: workdir::http::RemoteWorkdirSessionRegistry,
    workdir_id: String,
    timeout: Duration,
) -> Result<(), WorkdirError> {
    run_blocking_http(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| WorkdirError::Unavailable(error.to_string()))?
            .block_on(confirm_abandoned_remote_sessions(
                sessions, workdir_id, timeout,
            ))
    })
}

async fn confirm_abandoned_remote_sessions(
    sessions: workdir::http::RemoteWorkdirSessionRegistry,
    workdir_id: String,
    timeout: Duration,
) -> Result<(), WorkdirError> {
    tokio::time::timeout(timeout, sessions.close_abandoned(&workdir_id))
        .await
        .map_err(|_| {
            WorkdirError::Unavailable("Workdir session cleanup is still unconfirmed".into())
        })?
}

fn unconfirmed_workdir_session_cleanup(error: WorkdirError) -> RuntimeWorkingDirectoryResult {
    let cause = crate::workdir_cleanup_failure::WorkdirCleanupFailure::SessionCloses(vec![error])
        .details()[0];
    let mut diagnostic = diagnostic(
        "working_directory_session_close_unconfirmed",
        HostDiagnosticSeverity::Error,
        "Workdir session closing remains unconfirmed; removal was not dispatched",
    );
    diagnostic.session = Some(cause);
    RuntimeWorkingDirectoryResult {
        state: InternalWorkerOperationState::Rejected,
        working_directory: None,
        diagnostics: vec![diagnostic],
    }
}

/// One Runtime's immediate observation of a Workspace Prompt projection notification.
/// This is not stored delivery state, retry authority, or current Workspace authorization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimePromptProjectionObservation {
    pub runtime_id: String,
    pub result: Result<(), RuntimeControlCause>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RuntimeDiagnostic {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<protocol::WorkerCommandResult>,
    /// Closed Runtime observations, not historical authorization or retry permission.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workdir: Option<workdir::management_failure::WorkdirManagementFailure>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<workdir::failure::WorkdirFailureDetails>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control: Option<RuntimeControlCause>,
    /// Internal startup observations; public consumers must separately authorize projection.
    #[serde(skip)]
    pub startup: Option<runtime_api::WorkerStartupFailure>,
    pub code: String,
    pub severity: HostDiagnosticSeverity,
    pub message: String,
}

impl RuntimeDiagnostic {
    pub fn new(code: impl Into<String>, severity: &str, message: impl Into<String>) -> Self {
        let severity = match severity {
            "error" => HostDiagnosticSeverity::Error,
            "warning" => HostDiagnosticSeverity::Warning,
            _ => HostDiagnosticSeverity::Info,
        };
        diagnostic(code, severity, message)
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HostDiagnosticSeverity {
    Info,
    Warning,
    Error,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum InternalRuntimeSourceKind {
    EmbeddedWorkerRuntime,
    RemoteHttp,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum InternalRuntimeSourceStatus {
    Active,
    Reserved,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum InternalRuntimeIdentityAuthority {
    /// Public Runtime/Host/Worker ids are registry projections, never raw
    /// socket addresses, session ids, credentials, or paths.
    RuntimeRegistryProjection,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InternalRuntimeSourceSummary {
    pub kind: InternalRuntimeSourceKind,
    pub status: InternalRuntimeSourceStatus,
    pub identity_authority: InternalRuntimeIdentityAuthority,
    pub note: String,
}

impl InternalRuntimeSourceSummary {
    pub fn embedded_worker_runtime() -> Self {
        Self {
            kind: InternalRuntimeSourceKind::EmbeddedWorkerRuntime,
            status: InternalRuntimeSourceStatus::Active,
            identity_authority: InternalRuntimeIdentityAuthority::RuntimeRegistryProjection,
            note: "backend-internal embedded worker-runtime Runtime exposed only through runtime_id plus worker_id projections".to_string(),
        }
    }

    pub fn embedded_worker_runtime_reserved() -> Self {
        Self {
            kind: InternalRuntimeSourceKind::EmbeddedWorkerRuntime,
            status: InternalRuntimeSourceStatus::Reserved,
            identity_authority: InternalRuntimeIdentityAuthority::RuntimeRegistryProjection,
            note: "reserved boundary for an embedded worker-runtime adapter; not connected by this fixture source".to_string(),
        }
    }

    pub fn remote_http() -> Self {
        Self {
            kind: InternalRuntimeSourceKind::RemoteHttp,
            status: InternalRuntimeSourceStatus::Active,
            identity_authority: InternalRuntimeIdentityAuthority::RuntimeRegistryProjection,
            note: "backend-owned remote worker-runtime REST/WS client; endpoints and credentials remain backend-private".to_string(),
        }
    }

    pub fn remote_http_reserved() -> Self {
        Self {
            kind: InternalRuntimeSourceKind::RemoteHttp,
            status: InternalRuntimeSourceStatus::Reserved,
            identity_authority: InternalRuntimeIdentityAuthority::RuntimeRegistryProjection,
            note: "reserved boundary for a future remote Runtime adapter; no HTTP client or REST server is implemented here".to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InternalRuntimeSummary {
    pub runtime_id: String,
    pub label: String,
    pub kind: String,
    pub status: String,
    pub source: InternalRuntimeSourceSummary,
    pub host_ids: Vec<String>,
    pub worker_creation_available: bool,
    pub os: String,
    pub arch: String,
    pub diagnostics: Vec<RuntimeDiagnostic>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InternalHostSummary {
    pub runtime_id: String,
    pub host_id: String,
    pub label: String,
    pub kind: String,
    pub status: String,
    pub observed_at: String,
    pub last_seen_at: Option<String>,
    pub os: String,
    pub arch: String,
    pub diagnostics: Vec<RuntimeDiagnostic>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InternalWorkerWorkspaceSummary {
    pub visibility: String,
    pub identity: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InternalWorkerImplementationSummary {
    pub kind: String,
    pub display_hint: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InternalWorkerSummary {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_finished_submission_request_id: Option<String>,
    #[serde(default)]
    pub observation: runtime_api::WorkerObservationState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restore_observation_token: Option<String>,
    #[serde(flatten)]
    pub worker: RuntimeWorkerRef,
    pub host_id: String,
    /// Human-readable display name. This is not identity and may be duplicated.
    pub display_name: String,
    /// Backward-compatible display label. New UI should prefer `display_name`.
    pub label: String,
    pub profile: Option<String>,
    pub singleton_key: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    pub workspace: InternalWorkerWorkspaceSummary,
    /// Freshness of the Runtime observation carried by `worker_state`.
    #[serde(default)]
    pub availability: protocol::subscription::SubscriptionWorkerAvailability,
    /// Runtime-owned lifecycle, absent for registry-only membership.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifecycle: Option<protocol::WorkerLifecycleState>,
    /// Last observed Runtime catalog status.
    pub state: String,
    /// Runtime-process reconstruction evidence used only for lifecycle coordination.
    #[serde(skip)]
    pub execution_reconstructed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_state: Option<protocol::WorkerStateSnapshot>,
    pub last_seen_at: Option<String>,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub retention_state: String,
    pub implementation: InternalWorkerImplementationSummary,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub workdir_attachments: Vec<WorkingDirectoryAttachmentStatus>,
    pub diagnostics: Vec<RuntimeDiagnostic>,
}

impl InternalWorkerSummary {
    /// Assignment requires a usable snapshot from the current Active execution.
    /// Catalog status and retained projection availability are not admission authority.
    pub(crate) fn is_current_idle(&self) -> bool {
        self.lifecycle == Some(protocol::WorkerLifecycleState::Active)
            && matches!(
                (&self.observation, &self.worker_state),
                (
                    runtime_api::WorkerObservationState::Current { state_sequence },
                    Some(snapshot)
                ) if *state_sequence == snapshot.state_sequence && snapshot.state == protocol::WorkerState::Idle
            )
    }
}

fn observation_availability(
    lifecycle: protocol::WorkerLifecycleState,
    observation: &runtime_api::WorkerObservationState,
) -> protocol::subscription::SubscriptionWorkerAvailability {
    use protocol::WorkerLifecycleState::{Active, NotStarted, Stopped};
    match (lifecycle, observation) {
        // A successfully read settled lifecycle has no live Controller snapshot.
        (NotStarted | Stopped, _)
        | (Active, runtime_api::WorkerObservationState::Current { .. }) => {
            protocol::subscription::SubscriptionWorkerAvailability::Observed
        }
        _ => protocol::subscription::SubscriptionWorkerAvailability::Unavailable,
    }
}

impl From<RuntimeDiagnostic> for server_api::Diagnostic {
    fn from(diagnostic: RuntimeDiagnostic) -> Self {
        let severity = match diagnostic.severity {
            HostDiagnosticSeverity::Info => server_api::DiagnosticSeverity::Info,
            HostDiagnosticSeverity::Warning => server_api::DiagnosticSeverity::Warning,
            HostDiagnosticSeverity::Error => server_api::DiagnosticSeverity::Error,
        };
        Self {
            code: diagnostic.code,
            severity,
            message: diagnostic.message,
        }
    }
}

impl From<InternalHostSummary> for server_api::HostSummary {
    fn from(host: InternalHostSummary) -> Self {
        Self {
            runtime_id: host.runtime_id,
            host_id: host.host_id,
            label: host.label,
            kind: host.kind,
            status: host.status,
            observed_at: host.observed_at,
            last_seen_at: host.last_seen_at,
            os: host.os,
            arch: host.arch,
            diagnostics: host.diagnostics.into_iter().map(Into::into).collect(),
        }
    }
}

impl From<InternalRuntimeSourceSummary> for server_api::RuntimeSourceSummary {
    fn from(source: InternalRuntimeSourceSummary) -> Self {
        let kind = match source.kind {
            InternalRuntimeSourceKind::EmbeddedWorkerRuntime => {
                server_api::RuntimeSourceKind::EmbeddedWorkerRuntime
            }
            InternalRuntimeSourceKind::RemoteHttp => server_api::RuntimeSourceKind::RemoteHttp,
        };
        let status = match source.status {
            InternalRuntimeSourceStatus::Active => server_api::RuntimeSourceStatus::Active,
            InternalRuntimeSourceStatus::Reserved => server_api::RuntimeSourceStatus::Reserved,
        };
        let identity_authority = match source.identity_authority {
            InternalRuntimeIdentityAuthority::RuntimeRegistryProjection => {
                server_api::RuntimeIdentityAuthority::RuntimeRegistryProjection
            }
        };
        Self {
            kind,
            status,
            identity_authority,
            note: source.note,
        }
    }
}

impl From<InternalRuntimeSummary> for server_api::RuntimeSummary {
    fn from(runtime: InternalRuntimeSummary) -> Self {
        Self {
            runtime_id: runtime.runtime_id,
            label: runtime.label,
            kind: runtime.kind,
            status: runtime.status,
            source: runtime.source.into(),
            host_ids: runtime.host_ids,
            worker_creation_available: runtime.worker_creation_available,
            os: runtime.os,
            arch: runtime.arch,
            diagnostics: runtime.diagnostics.into_iter().map(Into::into).collect(),
        }
    }
}

pub(crate) fn workspace_worker_summary(
    summary: InternalWorkerSummary,
    resource_key: String,
    workdir_attachments: Vec<server_api::WorkerWorkdirAttachmentSummary>,
) -> server_api::WorkerSummary {
    server_api::WorkerSummary {
        removal: None,
        restore_observation_token: summary.restore_observation_token,
        runtime_id: summary.worker.runtime_id,
        worker_id: summary.worker.worker_id,
        resource_key,
        host_id: summary.host_id,
        display_name: summary.display_name,
        label: summary.label,
        profile: summary.profile,
        singleton_key: summary.singleton_key,
        tags: summary.tags,
        workspace: server_api::WorkerWorkspaceSummary {
            visibility: summary.workspace.visibility,
            identity: summary.workspace.identity,
            workspace_id: summary.workspace.workspace_id,
        },
        availability: summary.availability,
        lifecycle: summary.lifecycle,
        state: summary.state,
        worker_state: summary.worker_state,
        last_seen_at: summary.last_seen_at,
        pinned: summary.pinned,
        retention_state: summary.retention_state,
        implementation: server_api::WorkerImplementationSummary {
            kind: summary.implementation.kind,
            display_hint: summary.implementation.display_hint,
        },
        workdir_attachments,
        diagnostics: summary.diagnostics.into_iter().map(Into::into).collect(),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct InternalWorkerRestoreResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control: Option<RuntimeControlCause>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub startup: Option<runtime_api::WorkerStartupFailure>,
    pub state: server_api::WorkerRestoreState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worker: Option<InternalWorkerSummary>,
    pub diagnostics: Vec<RuntimeDiagnostic>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkerWorkspaceApiResult {
    pub state: InternalWorkerOperationState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worker: Option<InternalWorkerSummary>,
    pub diagnostics: Vec<RuntimeDiagnostic>,
}

/// Authoritative exact-request observation; absence is not a negative result.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RuntimeAttachmentObservation {
    pub result: Option<runtime_api::WorkerWorkdirAttachmentsMatch>,
    pub current_generation: Option<String>,
    pub cause: Option<RuntimeControlCause>,
}

/// Operation receipts and current authority are separate observations. Neither
/// absence nor transport failure permits dispatching a new attachment attempt.
#[derive(Clone)]
pub struct RuntimeAttachmentOperationObservation {
    pub observation: Option<runtime_api::WorkerWorkdirAttachmentsOperationObservation>,
    pub cause: Option<RuntimeControlCause>,
}

#[derive(Clone)]
pub struct RuntimeAttachmentOperationResponse {
    pub response: RuntimeOperationResponse,
    pub receipt: Option<runtime_api::WorkerWorkdirAttachmentsOperationReceipt>,
}

/// Attachment replacement has an explicit unknown outcome, unlike legacy
/// Worker operation acknowledgements. Status is not authority to resend or undo.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeOperationStatus {
    Accepted,
    Unsupported,
    Rejected,
    Unknown,
}

/// Immediate attachment-sync observation. A missing typed cause remains missing;
/// diagnostic prose and HTTP status are never parsed to reconstruct one.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RuntimeOperationResponse {
    pub status: RuntimeOperationStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<RuntimeControlCause>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worker: Option<InternalWorkerSummary>,
    pub diagnostics: Vec<RuntimeDiagnostic>,
}

/// Exact live-route observation, not a source-opening capability.
#[derive(Clone)]
pub struct RuntimeWorkerRouteObservation {
    pub observation: Option<runtime_api::WorkerWorkdirRouteObservation>,
    pub cause: Option<RuntimeControlCause>,
}

// Admission can precede any error, even a typed public refusal. A cause is
// diagnostic only here; only the exact reservation response proves rejection.
fn uncertain_reservation(cause: RuntimeControlCause) -> RuntimeOperationResponse {
    RuntimeOperationResponse {
        status: RuntimeOperationStatus::Unknown,
        cause: Some(cause),
        worker: None,
        diagnostics: Vec::new(),
    }
}

fn route_reservation_response(
    worker_id: &str,
    expected: &runtime_api::WorkerWorkdirRouteReservationRequest,
    reserved: runtime_api::WorkerWorkdirRouteReserved,
) -> RuntimeOperationResponse {
    if reserved.worker_ref.worker_id.to_string() != worker_id || reserved.reservation != *expected {
        return RuntimeAttachmentOperationResponse::failure(Some(
            RuntimeControlCause::InvalidResponse,
        ))
        .response;
    }
    RuntimeOperationResponse {
        status: match reserved.outcome {
            runtime_api::WorkerWorkdirRouteReservationOutcome::Reserved => {
                RuntimeOperationStatus::Accepted
            }
            runtime_api::WorkerWorkdirRouteReservationOutcome::Rejected => {
                RuntimeOperationStatus::Rejected
            }
        },
        cause: None,
        worker: None,
        diagnostics: Vec::new(),
    }
}

impl RuntimeAttachmentOperationResponse {
    fn failure(cause: Option<RuntimeControlCause>) -> Self {
        let explanation = cause
            .map(|cause| cause.explanation())
            .unwrap_or("Runtime attachment operation result is unavailable");
        Self {
            response: RuntimeOperationResponse::attachment_failure(
                cause,
                diagnostic(
                    "attachment_operation_observation",
                    HostDiagnosticSeverity::Error,
                    explanation,
                ),
            ),
            receipt: None,
        }
    }

    fn received(
        worker_id: &str,
        request: &runtime_api::WorkerWorkdirAttachmentsOperationRequest,
        receipt: runtime_api::WorkerWorkdirAttachmentsOperationReceipt,
    ) -> Self {
        if receipt.worker_ref.worker_id.to_string() != worker_id
            || &receipt.request != request
            || receipt.resulting_generation.is_empty()
            || receipt.resulting_generation == request.expected_generation
        {
            return Self::failure(Some(RuntimeControlCause::InvalidResponse));
        }
        Self {
            response: RuntimeOperationResponse {
                status: RuntimeOperationStatus::Accepted,
                cause: None,
                worker: None,
                diagnostics: Vec::new(),
            },
            receipt: Some(receipt),
        }
    }
}

fn workdir_change_settled_response(
    worker_id: &str,
    request: &runtime_api::WorkerWorkdirRouteSettlementRequest,
    settled: runtime_api::WorkerWorkdirChangeSettled,
) -> RuntimeOperationResponse {
    if settled.worker_ref.worker_id.to_string() != worker_id || settled.request != *request {
        return RuntimeAttachmentOperationResponse::failure(Some(
            RuntimeControlCause::InvalidResponse,
        ))
        .response;
    }
    RuntimeOperationResponse {
        status: RuntimeOperationStatus::Accepted,
        cause: None,
        worker: None,
        diagnostics: Vec::new(),
    }
}

impl RuntimeAttachmentOperationObservation {
    fn received(
        worker_id: &str,
        request: &runtime_api::WorkerWorkdirAttachmentsOperationRequest,
        observation: runtime_api::WorkerWorkdirAttachmentsOperationObservation,
    ) -> Self {
        let receipt_valid = match &observation.result {
            runtime_api::WorkerWorkdirAttachmentsOperationOutcome::Receipt { receipt }
            | runtime_api::WorkerWorkdirAttachmentsOperationOutcome::Settled { receipt } => {
                receipt.worker_ref.worker_id.to_string() == worker_id
                    && &receipt.request == request
                    && !receipt.resulting_generation.trim().is_empty()
                    && receipt.resulting_generation != request.expected_generation
            }
            _ => true,
        };
        if observation.worker_ref.worker_id.to_string() != worker_id
            || &observation.request != request
            || !receipt_valid
        {
            Self {
                observation: None,
                cause: Some(RuntimeControlCause::InvalidResponse),
            }
        } else {
            Self {
                observation: Some(observation),
                cause: None,
            }
        }
    }
}

impl RuntimeOperationResponse {
    fn attachment_failure(
        cause: Option<RuntimeControlCause>,
        diagnostic: RuntimeDiagnostic,
    ) -> Self {
        use RuntimeControlCause as C;
        // Only explicit admission/pre-publication failures settle this replace
        // as rejected. This allowlist is attachment-specific, not a category or
        // retry-hint classifier. In particular, failed response observation and
        // post-rename uncertainty never prove that replacement did not execute.
        // PersistenceFailed and canonical aggregate validation (InvalidRequest)
        // can follow live route publication. Neither proves a pre-effect failure;
        // public request validation belongs before the parent is accepted.
        let status = match cause {
            Some(
                C::WorkerMissing
                | C::InvalidWorkerIdentifier
                | C::RuntimeStopped
                | C::WorkspaceBindingMismatch
                | C::AuthorizationFailed
                | C::UnsupportedOperation
                | C::RequestEncodingFailed
                | C::ClientSetupFailed
                | C::ConfigurationUnavailable,
            ) => RuntimeOperationStatus::Rejected,
            _ => RuntimeOperationStatus::Unknown,
        };
        Self {
            status,
            cause,
            worker: None,
            diagnostics: vec![diagnostic],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RuntimeList<T> {
    pub items: Vec<T>,
    pub diagnostics: Vec<RuntimeDiagnostic>,
}

impl<T> RuntimeList<T> {
    fn new(items: Vec<T>, diagnostics: Vec<RuntimeDiagnostic>) -> Self {
        Self { items, diagnostics }
    }
}

/// Source-owned observation. Diagnostics never select or override this outcome.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WorkerLookupOutcome {
    Found { worker: InternalWorkerSummary },
    Missing,
    Failed { cause: RuntimeControlCause },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkerLookupResult {
    pub outcome: WorkerLookupOutcome,
    pub diagnostics: Vec<RuntimeDiagnostic>,
}

impl WorkerLookupResult {
    pub fn found(worker: InternalWorkerSummary) -> Self {
        Self {
            outcome: WorkerLookupOutcome::Found { worker },
            diagnostics: Vec::new(),
        }
    }

    pub fn missing() -> Self {
        Self {
            outcome: WorkerLookupOutcome::Missing,
            diagnostics: Vec::new(),
        }
    }

    pub fn failed(cause: RuntimeControlCause, diagnostics: Vec<RuntimeDiagnostic>) -> Self {
        Self {
            outcome: WorkerLookupOutcome::Failed { cause },
            diagnostics,
        }
    }

    fn from_cause(cause: RuntimeControlCause, diagnostics: Vec<RuntimeDiagnostic>) -> Self {
        if cause == RuntimeControlCause::WorkerMissing {
            Self {
                outcome: WorkerLookupOutcome::Missing,
                diagnostics,
            }
        } else {
            Self::failed(cause, diagnostics)
        }
    }

    /// Lookup failure is not absence, operation rejection, or permission for fresh retry.
    pub fn into_worker(
        self,
        runtime_id: &str,
        worker_id: &str,
    ) -> Result<InternalWorkerSummary, RuntimeRegistryError> {
        match self.outcome {
            WorkerLookupOutcome::Found { worker } => Ok(worker),
            WorkerLookupOutcome::Missing => Err(RuntimeRegistryError::UnknownWorker {
                worker: RuntimeWorkerRef::new(runtime_id, worker_id),
            }),
            WorkerLookupOutcome::Failed { cause } => {
                Err(RuntimeRegistryError::RuntimeControlFailed {
                    runtime_id: runtime_id.to_string(),
                    cause,
                    diagnostics: self.diagnostics,
                })
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RuntimeWorkingDirectoryResult {
    pub state: InternalWorkerOperationState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub working_directory: Option<WorkingDirectoryStatus>,
    pub diagnostics: Vec<RuntimeDiagnostic>,
}

/// Browser-safe worker spawn request shape.
///
/// The request carries Browser-facing launch semantics only: workspace intent,
/// optional display identity, acceptance policy, optional profile selector,
/// optional initial input, and optional configured Repository selector for
/// working-directory materialization. Runtime execution authority is resolved by the host
/// into a synced ConfigBundle before the canonical Runtime create request is
/// built. Raw workspace roots, child cwd, executable paths, tool scope,
/// credentials, raw config stores, sockets, sessions, and storage paths are not
/// accepted from Workspace API callers.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorkerSpawnWorkingDirectoryRequest {
    /// Safe configured Repository key. The host resolves this key to internal
    /// Repository authority; browser callers cannot provide Backend UUIDs, raw
    /// source paths, or Runtime-internal storage paths.
    pub repository_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selector: Option<String>,
}

pub(crate) fn worker_spawn_create_fingerprint(
    request: &WorkerSpawnRequest,
) -> Result<String, String> {
    // WorkerSpawnRequest intentionally omits Backend-resolved fields from its wire encoding.
    // Existing Workdir claims are nevertheless caller-visible create intent and must be bound to
    // a manual singleton retry. Trusted operation identity and ephemeral Backend launch material
    // remain separate from this semantic create fingerprint.
    let encoded = serde_json::to_vec(&(request, request.resolved_workdir_attachments.as_slice()))
        .map_err(|error| format!("serialize Worker create input: {error}"))?;
    Ok(format!("sha256:{}", digest_hex(&encoded, 64)))
}

pub(crate) fn worker_spawn_idempotency(
    request: &WorkerSpawnRequest,
) -> Result<Option<(String, String)>, String> {
    if let Some(operation) = request.resolved_control_operation.as_ref() {
        return Ok(Some((
            operation.operation_id.clone(),
            operation.input_fingerprint.clone(),
        )));
    }
    Ok(None)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkerControlOperation {
    pub operation_id: String,
    pub input_fingerprint: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerCreateBinding {
    pub worker_id: EmbeddedWorkerId,
    pub create_fingerprint: String,
    pub plugin_execution: Option<runtime_api::PluginExecutionSnapshot>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorkerSpawnWorkingDirectoryAttachmentRequest {
    pub alias: workdir::WorkdirAttachmentAlias,
    pub working_directory: WorkerSpawnWorkingDirectoryRequest,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorkerSpawnRequest {
    pub intent: WorkerSpawnIntent,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requested_worker_name: Option<String>,
    /// Opaque Backend-owned singleton key. Runtime providers must not infer semantics from it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub singleton_key: Option<String>,
    pub acceptance: WorkerSpawnAcceptanceRequirement,
    pub profile: ProfileSelector,
    /// Caller-visible authority selection is part of create intent, unlike Host resolution.
    #[serde(default)]
    pub authorization: Option<server_api::launch_policy::WorkerCreationAuthorization>,
    #[serde(skip, default)]
    pub resolved_core_execution_grant: Option<server_api::authorization::CoreWorkerExecutionGrant>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub initial_submit: Vec<Segment>,
    /// Safe working-directory materialization requests, keyed by stable Worker-local aliases.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub workdir_attachment_requests: Vec<WorkerSpawnWorkingDirectoryAttachmentRequest>,
    #[serde(skip, default)]
    pub resolved_workdir_attachment_requests: Vec<WorkingDirectoryAttachmentRequest>,
    #[serde(skip, default)]
    pub resolved_workdir_attachments: Vec<WorkingDirectoryAttachmentClaim>,
    #[serde(skip, default)]
    pub resolved_config_bundle: Option<ConfigBundle>,
    #[serde(skip, default)]
    pub resolved_workspace_api: Option<WorkspaceApiRef>,
    /// Frozen Subjektiv execution settings from the Worker create reservation.
    #[serde(skip, default)]
    pub resolved_subjektiv_memory_settings: Option<manifest::SubjektivMemorySettingsSnapshot>,
    /// Caller intent is fingerprinted independently of Host-resolved connection data.
    #[serde(default)]
    pub feature_connections: protocol::feature_initialization::FeatureInitializations,
    /// Only trusted Backend adapters can resolve initialization. Never accepted from JSON.
    #[serde(skip, default)]
    pub resolved_feature_initialization: protocol::feature_initialization::FeatureInitializations,
    /// Backend-owned feature enablement; client input cannot set it.
    #[serde(skip, default)]
    pub resolved_worker_observation_enabled: bool,
    /// Backend-authored peer-session grants. Browser/model input cannot set this field.
    #[serde(skip, default)]
    pub resolved_worker_observation_grants: Vec<worker_runtime::identity::RuntimeWorkerRef>,
    /// Trusted Backend operation identity used to make Worker-owned spawns replay-safe.
    #[serde(skip, default)]
    pub resolved_control_operation: Option<WorkerControlOperation>,
    /// Host-derived child execution ceiling, persisted against the ordinary
    /// Worker reservation before Runtime activation. Not accepted from JSON.
    #[serde(skip, default)]
    pub resolved_execution_grant: Option<server_api::authorization::WorkerExecutionGrant>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WorkerSpawnIntent {
    WorkspaceCompanion,
    WorkspaceOrchestrator,
    WorkspaceCoding,
    BackendJob {
        job_id: String,
        attempt_id: String,
        purpose: String,
        input_digest: String,
        subjektiv_consolidation: bool,
        subjektiv_journal: bool,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WorkerSpawnAcceptanceRequirement {
    SocketReady,
    RunAccepted { expected_segments: usize },
}

fn initial_worker_input(segments: &[Segment]) -> Option<EmbeddedWorkerInput> {
    if segments.is_empty() {
        return None;
    }
    Some(EmbeddedWorkerInput {
        kind: EmbeddedWorkerInputKind::User,
        content: Segment::flatten_to_text(segments),
        source: None,
        submission_request_id: None,
        segments: Some(segments.to_vec()),
    })
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkerSpawnResult {
    /// Typed failure for internal consumers, independent of diagnostic prose.
    /// HTTP publication requires a fresh audience projection, not serialization here.
    #[serde(skip)]
    pub failure: Option<runtime_api::startup::WorkerCreateFailure>,
    pub state: InternalWorkerOperationState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worker: Option<InternalWorkerSummary>,
    pub acceptance_evidence: Vec<WorkerSpawnAcceptanceEvidence>,
    pub diagnostics: Vec<RuntimeDiagnostic>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConfigBundleSyncResult {
    pub state: InternalWorkerOperationState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub availability: Option<ConfigBundleAvailability>,
    pub diagnostics: Vec<RuntimeDiagnostic>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConfigBundleCheckResult {
    pub state: InternalWorkerOperationState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub availability: Option<ConfigBundleAvailability>,
    pub diagnostics: Vec<RuntimeDiagnostic>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConfigBundleListResult {
    pub bundles: Vec<ConfigBundleSummary>,
    pub diagnostics: Vec<RuntimeDiagnostic>,
}

fn required_worker_workspace_api(
    request: &WorkerSpawnRequest,
) -> Result<WorkspaceApiRef, RuntimeDiagnostic> {
    request.resolved_workspace_api.clone().ok_or_else(|| {
        diagnostic(
            "worker_workspace_api_missing",
            HostDiagnosticSeverity::Error,
            "Workspace-bound Worker spawn requires a resolved Workspace API binding",
        )
    })
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum InternalWorkerOperationState {
    /// The boundary did not observe a conclusive operation result.
    Unknown,
    Accepted,
    Unsupported,
    Rejected,
}

impl From<InternalWorkerOperationState> for server_api::WorkerOperationState {
    fn from(state: InternalWorkerOperationState) -> Self {
        match state {
            InternalWorkerOperationState::Unknown => Self::Unknown,
            InternalWorkerOperationState::Accepted => Self::Accepted,
            InternalWorkerOperationState::Unsupported => Self::Unsupported,
            InternalWorkerOperationState::Rejected => Self::Rejected,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkerSpawnAcceptanceEvidence {
    pub kind: String,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkerStopRequest {
    pub worker_id: String,
    pub mode: WorkerStopMode,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorkerStopMode {
    Graceful,
    Force,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkerStopResult {
    pub state: InternalWorkerOperationState,
    pub diagnostics: Vec<RuntimeDiagnostic>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorkerLifecycleRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_intent: Option<runtime_api::WorkerStopIntent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkerLifecycleResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<protocol::WorkerCommandResult>,
    /// Local post-operation cleanup facts, never inferred from Runtime diagnostics.
    #[serde(skip)]
    pub cleanup_failures: Vec<workdir::failure::WorkdirFailureDetails>,
    #[serde(default)]
    pub replayed: bool,
    pub state: InternalWorkerOperationState,
    #[serde(flatten)]
    pub worker: RuntimeWorkerRef,
    pub diagnostics: Vec<RuntimeDiagnostic>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorkerInputKind {
    User,
    /// Agent input that must never enter the human Submit queue.
    UserIfIdle,
    Notify,
    Compact,
    RegisterPeer,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkerDeleteResult {
    pub state: InternalWorkerOperationState,
    #[serde(flatten)]
    pub worker: RuntimeWorkerRef,
    pub deleted: bool,
    pub diagnostics: Vec<RuntimeDiagnostic>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkerInputRequest {
    #[serde(default = "default_worker_input_kind")]
    pub kind: WorkerInputKind,
    pub content: String,
    /// Provenance stamped by the authenticated Backend, never by public/model input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<protocol::AuthenticatedInputSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submission_request_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub segments: Option<Vec<protocol::Segment>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkerCompletionsRequest {
    pub kind: protocol::CompletionKind,
    #[serde(default)]
    pub prefix: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<protocol::CompletionContext>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkerCompletionsResult {
    #[serde(flatten)]
    pub worker: RuntimeWorkerRef,
    pub kind: protocol::CompletionKind,
    pub prefix: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<protocol::CompletionContext>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    pub entries: Vec<protocol::CompletionEntry>,
    pub diagnostics: Vec<RuntimeDiagnostic>,
}

pub use server_api::WorkerInputDisposition;

fn public_submission_receipt(
    ack: worker_runtime::execution::WorkerSubmissionAck,
) -> runtime_api::WorkerSubmissionAck {
    runtime_api::WorkerSubmissionAck {
        submission_request_id: ack.submission_request_id,
        submission_id: ack.submission_id,
        disposition: ack.disposition,
        outcome: ack.outcome,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkerInputResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submission: Option<runtime_api::WorkerSubmissionAck>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<protocol::WorkerCommandResult>,
    pub state: InternalWorkerOperationState,
    pub disposition: WorkerInputDisposition,
    #[serde(flatten)]
    pub worker: RuntimeWorkerRef,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_run_id: Option<String>,
    pub diagnostics: Vec<RuntimeDiagnostic>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkerProxyConnectPoint {
    pub kind: String,
    pub status: String,
    pub diagnostics: Vec<RuntimeDiagnostic>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeSessionAttachment {
    pub media_type: String,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeRegistryError {
    WorkdirSessionOpenFailed {
        runtime_id: String,
        transport: workdir::http::WorkdirTransportError,
    },
    InvalidIdentifier {
        kind: &'static str,
        value: String,
    },
    UnknownRuntime(String),
    UnknownHost(String),
    UnknownWorker {
        worker: RuntimeWorkerRef,
    },
    /// Typed cause retained to the registry boundary; diagnostics are supplementary only.
    RuntimeControlFailed {
        runtime_id: String,
        cause: RuntimeControlCause,
        diagnostics: Vec<RuntimeDiagnostic>,
    },
    RuntimeOperationFailed {
        runtime_id: String,
        code: String,
        message: String,
    },
}

impl RuntimeRegistryError {
    pub fn message(&self) -> String {
        match self {
            Self::InvalidIdentifier { kind, value } => {
                format!("invalid {kind} identifier `{value}`")
            }
            Self::UnknownRuntime(runtime_id) => format!("unknown runtime `{runtime_id}`"),
            Self::UnknownHost(host_id) => format!("unknown host `{host_id}`"),
            Self::UnknownWorker { worker } => format!(
                "unknown worker `{}` in runtime `{}`",
                worker.worker_id, worker.runtime_id
            ),
            Self::RuntimeControlFailed { cause, .. } => cause.explanation().to_string(),
            Self::RuntimeOperationFailed { message, .. } => message.clone(),
            Self::WorkdirSessionOpenFailed { transport, .. } => transport.message.clone(),
        }
    }

    pub fn into_error(self) -> Error {
        match self {
            Self::WorkdirSessionOpenFailed {
                runtime_id,
                transport,
            } => Error::WorkdirSessionOpenFailed {
                runtime_id,
                transport,
            },
            Self::InvalidIdentifier { kind, value } => Error::InvalidRuntimeIdentifier {
                kind: kind.to_string(),
                value,
            },
            Self::UnknownRuntime(runtime_id) => Error::UnknownRuntime(runtime_id),
            Self::UnknownHost(host_id) => Error::UnknownHost(host_id),
            Self::UnknownWorker { worker } => Error::UnknownWorker { worker },
            Self::RuntimeControlFailed {
                runtime_id, cause, ..
            } => Error::RuntimeControlFailed { runtime_id, cause },
            Self::RuntimeOperationFailed {
                runtime_id,
                code,
                message,
            } => {
                if matches!(
                    code.as_str(),
                    "restore_observation_stale" | "stop_observation_conflict"
                ) {
                    Error::WorkerLifecycleObservationStale
                } else if code == "restore_observation_conflict" {
                    Error::RestoreObservationConflict
                } else if matches!(
                    code.as_str(),
                    "stop_request_conflict" | "stop_admission_busy" | "restore_admission_busy"
                ) {
                    Error::RepositoryConflict(message)
                } else {
                    Error::RuntimeOperationFailed {
                        runtime_id,
                        code,
                        message,
                    }
                }
            }
        }
    }
}

fn default_worker_input_kind() -> WorkerInputKind {
    WorkerInputKind::User
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimePingFailureKind {
    Authentication,
    Authorization,
    NetworkUnreachable,
    Timeout,
    TlsOrTransport,
    MalformedResponse,
    Configuration,
    Unsupported,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimePingFailure {
    pub kind: RuntimePingFailureKind,
    pub diagnostic: RuntimeDiagnostic,
}

impl RuntimePingFailure {
    fn new(
        kind: RuntimePingFailureKind,
        code: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            kind,
            diagnostic: diagnostic(code, HostDiagnosticSeverity::Error, message.into()),
        }
    }
}

// Only local preparation can prove non-dispatch. Neither the peer's error
// codes nor a transport failure carry that authority.
#[derive(Debug, PartialEq, Eq)]
pub enum PublicationDispatchError {
    RuntimeUnavailable,
    PreparationFailed,
    AuthorizationFailed,
    ResponseUnavailable,
    BindingMismatch,
}

pub trait WorkspaceWorkerRuntime: Send + Sync {
    fn runtime_id(&self) -> &str;

    fn workdir_session_recovery(&self) -> Option<workdir::http::RemoteWorkdirSessionRegistry> {
        None
    }

    fn runtime_summary(&self, limit: usize) -> InternalRuntimeSummary;

    fn ping(&self) -> Result<RuntimeHttpPingResponse, RuntimePingFailure> {
        Err(RuntimePingFailure::new(
            RuntimePingFailureKind::Unsupported,
            "runtime_ping_unsupported",
            "Runtime connection testing is unavailable for this Runtime provider",
        ))
    }

    fn probe_ssh_host_keys(
        &self,
        _request: SshHostKeyProbeRequest,
    ) -> std::result::Result<SshHostKeyProbeResponse, Error> {
        Err(Error::RuntimeOperationFailed {
            runtime_id: self.runtime_id().to_string(),
            code: "ssh_host_key_probe_unsupported".to_string(),
            message: "Runtime does not support SSH host key probing".to_string(),
        })
    }

    fn list_hosts(&self, limit: usize) -> RuntimeList<InternalHostSummary>;

    fn list_workers(&self, limit: usize) -> RuntimeList<InternalWorkerSummary>;

    fn list_stopped_workers(&self, _limit: usize) -> RuntimeList<InternalWorkerSummary> {
        RuntimeList::new(Vec::new(), Vec::new())
    }

    fn worker(&self, worker_id: &str) -> WorkerLookupResult;

    fn coordinate_worker_restore(
        &self,
        _worker_id: &str,
        _request: runtime_api::WorkerRestoreCoordinationRequest,
    ) -> Result<
        (
            Option<InternalWorkerRestoreResult>,
            Option<runtime_api::WorkerRestorePreparation>,
        ),
        RuntimeDiagnostic,
    > {
        Err(diagnostic(
            "worker_restore_coordination_unsupported",
            HostDiagnosticSeverity::Error,
            "Runtime does not support guarded Restore coordination",
        ))
    }

    fn restore_worker(
        &self,
        worker_id: &str,
        _request: runtime_api::WorkerRestoreRequest,
    ) -> InternalWorkerRestoreResult {
        InternalWorkerRestoreResult {
            control: None,
            startup: None,
            state: server_api::WorkerRestoreState::Rejected,
            worker: None,
            diagnostics: vec![diagnostic(
                "worker_restore_unsupported",
                HostDiagnosticSeverity::Info,
                format!("runtime does not implement worker restore for `{worker_id}`"),
            )],
        }
    }

    fn replace_worker_workspace_api(
        &self,
        worker_id: &str,
        _workspace_api: WorkspaceApiRef,
    ) -> WorkerWorkspaceApiResult {
        WorkerWorkspaceApiResult {
            state: InternalWorkerOperationState::Unsupported,
            worker: None,
            diagnostics: vec![diagnostic(
                "worker_workspace_api_replace_unsupported",
                HostDiagnosticSeverity::Info,
                format!(
                    "runtime does not support replacing the Workspace API for worker `{worker_id}`"
                ),
            )],
        }
    }

    fn replace_worker_workdir_attachments(
        &self,
        worker_id: &str,
        _attachments: Vec<LogicalWorkdirAttachment>,
    ) -> RuntimeOperationResponse {
        RuntimeOperationResponse {
            status: RuntimeOperationStatus::Unsupported,
            cause: Some(RuntimeControlCause::UnsupportedOperation),
            worker: None,
            diagnostics: vec![diagnostic(
                "worker_workdir_attachments_replace_unsupported",
                HostDiagnosticSeverity::Info,
                format!(
                    "runtime does not support replacing Workdir attachments for worker `{worker_id}`"
                ),
            )],
        }
    }

    fn observe_worker_workdir_attachments(
        &self,
        _worker_id: &str,
        _attachments: Vec<LogicalWorkdirAttachment>,
    ) -> RuntimeAttachmentObservation {
        RuntimeAttachmentObservation {
            result: None,
            current_generation: None,
            cause: Some(RuntimeControlCause::UnsupportedOperation),
        }
    }

    fn observe_managed_worker_workdir_attachments(
        &self,
        _worker_id: &str,
        _attachments: Vec<LogicalWorkdirAttachment>,
    ) -> RuntimeAttachmentObservation {
        RuntimeAttachmentObservation {
            result: None,
            current_generation: None,
            cause: Some(RuntimeControlCause::UnsupportedOperation),
        }
    }

    fn observe_worker_workdir_route(
        &self,
        _worker_id: &str,
        _request: runtime_api::WorkerWorkdirRouteObservationRequest,
    ) -> RuntimeWorkerRouteObservation {
        RuntimeWorkerRouteObservation {
            observation: None,
            cause: Some(RuntimeControlCause::UnsupportedOperation),
        }
    }

    fn reserve_worker_workdir_change(
        &self,
        _worker_id: &str,
        _reservation: runtime_api::WorkerWorkdirRouteReservationRequest,
    ) -> RuntimeOperationResponse {
        RuntimeAttachmentOperationResponse::failure(Some(RuntimeControlCause::UnsupportedOperation))
            .response
    }

    fn apply_worker_workdir_attachments_operation(
        &self,
        _worker_id: &str,
        _request: runtime_api::WorkerWorkdirAttachmentsOperationRequest,
    ) -> RuntimeAttachmentOperationResponse {
        RuntimeAttachmentOperationResponse::failure(Some(RuntimeControlCause::UnsupportedOperation))
    }

    fn apply_reserved_worker_workdir_change(
        &self,
        _worker_id: &str,
        _request: runtime_api::WorkerWorkdirAttachmentsOperationRequest,
    ) -> RuntimeAttachmentOperationResponse {
        RuntimeAttachmentOperationResponse::failure(Some(RuntimeControlCause::UnsupportedOperation))
    }

    fn settle_reserved_worker_workdir_change(
        &self,
        _worker_id: &str,
        _request: runtime_api::WorkerWorkdirRouteSettlementRequest,
    ) -> RuntimeOperationResponse {
        RuntimeAttachmentOperationResponse::failure(Some(RuntimeControlCause::UnsupportedOperation))
            .response
    }

    fn observe_worker_workdir_attachments_operation(
        &self,
        _worker_id: &str,
        _request: runtime_api::WorkerWorkdirAttachmentsOperationRequest,
    ) -> RuntimeAttachmentOperationObservation {
        RuntimeAttachmentOperationObservation {
            observation: None,
            cause: Some(RuntimeControlCause::UnsupportedOperation),
        }
    }

    fn create_working_directory(
        &self,
        _request: WorkingDirectoryRequest,
    ) -> RuntimeWorkingDirectoryResult {
        RuntimeWorkingDirectoryResult {
            state: InternalWorkerOperationState::Unsupported,
            working_directory: None,
            diagnostics: vec![diagnostic(
                "runtime_working_directory_create_unsupported",
                HostDiagnosticSeverity::Info,
                "runtime does not implement working directory creation".to_string(),
            )],
        }
    }

    fn authorize_working_directory_repository_access(
        &self,
        _request: WorkingDirectoryRepositoryAccessRequest,
    ) -> std::result::Result<(), Error> {
        Err(Error::InvalidInput(
            "Runtime does not support working directory Repository access authorization"
                .to_string(),
        ))
    }

    fn observe_repository_ref(
        &self,
        _request: RepositoryRefObservationRequest,
    ) -> std::result::Result<RepositoryRefObservation, Error> {
        Err(Error::RuntimeOperationFailed {
            runtime_id: self.runtime_id().to_string(),
            code: "repository_ref_provider_unavailable".to_string(),
            message: "Runtime does not support Repository ref observation".to_string(),
        })
    }

    fn publish_repository_source(
        &self,
        _request: RepositoryPublicationRequest,
    ) -> Result<RepositoryPublicationResult, PublicationDispatchError> {
        Err(PublicationDispatchError::RuntimeUnavailable)
    }

    fn list_working_directories(&self) -> RuntimeList<WorkingDirectoryStatus> {
        RuntimeList::new(Vec::new(), Vec::new())
    }

    fn working_directory(&self, working_directory_id: &str) -> RuntimeWorkingDirectoryResult {
        RuntimeWorkingDirectoryResult {
            state: InternalWorkerOperationState::Unsupported,
            working_directory: None,
            diagnostics: vec![diagnostic(
                "runtime_working_directory_lookup_unsupported",
                HostDiagnosticSeverity::Info,
                format!(
                    "runtime does not implement working directory lookup for `{working_directory_id}`"
                ),
            )],
        }
    }

    fn filesystem_capacity<'a>(
        &'a self,
        _working_directory_id: &'a str,
        _request: workdir::FilesystemCapacityRequest,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<workdir::FilesystemCapacityResult, WorkdirError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async {
            Err(WorkdirError::UnsupportedOperation(
                "filesystem capacity".into(),
            ))
        })
    }

    fn open_workdir_session<'a>(
        &'a self,
        _working_directory_id: &'a str,
        _owner_worker_id: Option<&'a str>,
    ) -> Pin<
        Box<dyn Future<Output = Result<workdir::WorkdirSessionHandle, WorkdirError>> + Send + 'a>,
    > {
        Box::pin(async {
            Err(WorkdirError::Unavailable(
                "Runtime does not expose Workdir operation sessions".to_string(),
            ))
        })
    }

    fn open_owned_workdir_session<'a>(
        &'a self,
        workdir_id: &'a str,
        owner_worker_id: Option<&'a str>,
        _owner: workdir::http::RemoteWorkdirSessionOwner,
    ) -> Pin<Box<dyn Future<Output = Result<WorkdirSessionHandle, WorkdirError>> + Send + 'a>> {
        self.open_workdir_session(workdir_id, owner_worker_id)
    }

    fn open_profile_workdir_session<'a>(
        &'a self,
        _id: &'a str,
        _owner: workdir::http::RemoteWorkdirSessionOwner,
        _policy: workdir::http::ProviderWorkdirSourcePolicy,
    ) -> Pin<Box<dyn Future<Output = Result<WorkdirSessionHandle, WorkdirError>> + Send + 'a>> {
        Box::pin(async {
            Err(WorkdirError::Unavailable(
                "provider has no current Profile source factory".into(),
            ))
        })
    }

    fn open_prepared_workdir_session<'a>(
        &'a self,
        _binding: workdir::http::PreparedWorkdirSessionBinding,
    ) -> Pin<Box<dyn Future<Output = Result<WorkdirSessionHandle, WorkdirError>> + Send + 'a>> {
        Box::pin(async {
            Err(WorkdirError::Unavailable(
                "Runtime has no prepared source factory".into(),
            ))
        })
    }

    fn cleanup_working_directory(
        &self,
        working_directory_id: &str,
        _discard_partial: bool,
    ) -> RuntimeWorkingDirectoryResult {
        RuntimeWorkingDirectoryResult {
            state: InternalWorkerOperationState::Unsupported,
            working_directory: None,
            diagnostics: vec![diagnostic(
                "runtime_working_directory_cleanup_unsupported",
                HostDiagnosticSeverity::Info,
                format!(
                    "runtime does not implement working directory cleanup for `{working_directory_id}`"
                ),
            )],
        }
    }

    fn spawn_worker(
        &self,
        _binding: WorkerCreateBinding,
        request: WorkerSpawnRequest,
    ) -> WorkerSpawnResult {
        WorkerSpawnResult {
            failure: None,
            state: InternalWorkerOperationState::Unsupported,
            worker: None,
            acceptance_evidence: Vec::new(),
            diagnostics: vec![diagnostic(
                "worker_spawn_resolver_pending",
                HostDiagnosticSeverity::Info,
                format!(
                    "worker spawn intent '{}' was accepted as a typed request shape, but launch resolution is not implemented by this registry surface",
                    worker_spawn_intent_label(&request.intent)
                ),
            )],
        }
    }

    fn observe_workspace_prompt_projection(
        &self,
        _projection: worker::WorkspacePromptProjection,
    ) -> Result<(), RuntimeControlCause> {
        Err(RuntimeControlCause::UnsupportedOperation)
    }

    fn sync_config_bundle(&self, _bundle: ConfigBundle) -> ConfigBundleSyncResult {
        ConfigBundleSyncResult {
            state: InternalWorkerOperationState::Unsupported,
            availability: None,
            diagnostics: vec![diagnostic(
                "config_bundle_sync_unsupported",
                HostDiagnosticSeverity::Info,
                "runtime does not implement config bundle sync".to_string(),
            )],
        }
    }

    fn check_config_bundle(&self, _reference: ConfigBundleRef) -> ConfigBundleCheckResult {
        ConfigBundleCheckResult {
            state: InternalWorkerOperationState::Unsupported,
            availability: None,
            diagnostics: vec![diagnostic(
                "config_bundle_check_unsupported",
                HostDiagnosticSeverity::Info,
                "runtime does not implement config bundle availability checks".to_string(),
            )],
        }
    }

    fn list_config_bundles(&self) -> ConfigBundleListResult {
        ConfigBundleListResult {
            bundles: Vec::new(),
            diagnostics: vec![diagnostic(
                "config_bundle_list_unsupported",
                HostDiagnosticSeverity::Info,
                "runtime does not implement config bundle listing".to_string(),
            )],
        }
    }

    fn send_protocol_method(
        &self,
        _worker_id: &str,
        _method: protocol::Method,
    ) -> Result<Vec<protocol::Event>, RuntimeRegistryError> {
        Err(RuntimeRegistryError::RuntimeOperationFailed {
            runtime_id: self.runtime_id().to_string(),
            code: "worker_protocol_method_unsupported".to_string(),
            message: "runtime does not support Worker protocol command transport".to_string(),
        })
    }

    fn coordinate_worker_stop(
        &self,
        _worker_id: &str,
        _request: WorkerLifecycleRequest,
    ) -> Result<runtime_api::WorkerStopOutcome, RuntimeDiagnostic> {
        Err(diagnostic(
            "worker_stop_admission_unsupported",
            HostDiagnosticSeverity::Error,
            "Runtime does not support fenced stop admission",
        ))
    }

    fn worker_stop_outcome(
        &self,
        _worker_id: &str,
        _request: WorkerLifecycleRequest,
    ) -> Result<runtime_api::WorkerStopOutcome, RuntimeDiagnostic> {
        Err(diagnostic(
            "worker_stop_outcome_unsupported",
            HostDiagnosticSeverity::Error,
            "Runtime does not support stop outcome queries",
        ))
    }

    fn stop_worker(
        &self,
        worker_id: &str,
        _request: WorkerLifecycleRequest,
    ) -> WorkerLifecycleResult {
        WorkerLifecycleResult {
            command: None,
            cleanup_failures: Vec::new(),
            replayed: false,
            state: InternalWorkerOperationState::Unsupported,
            worker: RuntimeWorkerRef::new(self.runtime_id().to_string(), worker_id.to_string()),
            diagnostics: vec![diagnostic(
                "worker_stop_pending",
                HostDiagnosticSeverity::Info,
                format!(
                    "worker stop for '{worker_id}' is reserved for the runtime service boundary and is not implemented by this registry surface"
                ),
            )],
        }
    }

    fn cancel_worker_operation(
        &self,
        _worker_id: &str,
        _request: runtime_api::WorkerCancelRequest,
    ) -> Result<runtime_api::WorkerCancelResult, RuntimeDiagnostic> {
        let mut result = diagnostic(
            "unsupported_operation",
            HostDiagnosticSeverity::Error,
            RuntimeControlCause::UnsupportedOperation.explanation(),
        );
        result.control = Some(RuntimeControlCause::UnsupportedOperation);
        Err(result)
    }

    fn worker_cancel_outcome(
        &self,
        _worker_id: &str,
        _request: runtime_api::WorkerCancelRequest,
    ) -> Result<runtime_api::WorkerCancelResult, RuntimeDiagnostic> {
        let mut result = diagnostic(
            "unsupported_operation",
            HostDiagnosticSeverity::Error,
            RuntimeControlCause::UnsupportedOperation.explanation(),
        );
        result.control = Some(RuntimeControlCause::UnsupportedOperation);
        Err(result)
    }

    fn cancel_worker(
        &self,
        worker_id: &str,
        _request: WorkerLifecycleRequest,
    ) -> WorkerLifecycleResult {
        WorkerLifecycleResult {
            command: None,
            cleanup_failures: Vec::new(),
            replayed: false,
            state: InternalWorkerOperationState::Unsupported,
            worker: RuntimeWorkerRef::new(self.runtime_id().to_string(), worker_id.to_string()),
            diagnostics: vec![diagnostic(
                "worker_cancel_pending",
                HostDiagnosticSeverity::Info,
                format!(
                    "worker cancel for '{worker_id}' is reserved for the runtime service boundary and is not implemented by this registry surface"
                ),
            )],
        }
    }

    fn delete_worker(&self, worker_id: &str) -> WorkerDeleteResult {
        WorkerDeleteResult {
            state: InternalWorkerOperationState::Unsupported,
            worker: RuntimeWorkerRef::new(self.runtime_id().to_string(), worker_id.to_string()),
            deleted: false,
            diagnostics: vec![diagnostic(
                "worker_delete_unsupported",
                HostDiagnosticSeverity::Info,
                format!("runtime does not implement worker deletion for '{worker_id}'"),
            )],
        }
    }

    fn worker_retention_inventory(
        &self,
        worker_id: &str,
    ) -> Result<WorkerRetentionInventory, String> {
        Err(format!(
            "runtime does not implement retention inventory for '{worker_id}'"
        ))
    }

    fn execute_worker_retention(
        &self,
        request: WorkerRetentionExecutionRequest,
    ) -> Result<WorkerRetentionExecutionResult, String> {
        Err(format!(
            "runtime does not implement retention execution for '{}'",
            request.worker_id
        ))
    }

    fn reconcile_completed_worker_retention(
        &self,
        _request: WorkerRetentionExecutionRequest,
    ) -> Result<Option<WorkerRetentionExecutionResult>, RuntimeDiagnostic> {
        Err(diagnostic(
            "worker_retention_reconciliation_unsupported",
            HostDiagnosticSeverity::Error,
            "Runtime does not support completed Worker retention reconciliation",
        ))
    }

    fn freeze_worker_removal(
        &self,
        _request: WorkerRetentionExecutionRequest,
        _query: runtime_api::WorkerRemovalFreezeQuery,
    ) -> Result<runtime_api::WorkerRemovalFreezeConfirmation, RuntimeDiagnostic> {
        Err(diagnostic(
            "worker_removal_freeze_unsupported",
            HostDiagnosticSeverity::Error,
            "Runtime does not support operation-bound Worker removal freeze",
        ))
    }

    fn capture_subject_release_session(
        &self,
        _worker_id: &str,
        _request: runtime_api::SubjectReleaseSessionCaptureRequest,
    ) -> Result<session_store::capture::RecordingCaptureSlice, RuntimeDiagnostic> {
        Err(diagnostic(
            "subject_release_capture_unsupported",
            HostDiagnosticSeverity::Error,
            "Runtime does not support fixed Subject release recording capture",
        ))
    }

    fn worker_session(
        &self,
        _workspace_id: &str,
        _worker_ref: &EmbeddedWorkerRef,
    ) -> Result<runtime_api::WorkerSessionAvailability, String> {
        Ok(runtime_api::WorkerSessionAvailability::Unavailable {
            reason: runtime_api::WorkerSessionUnavailableReason::StorageUnavailable,
            message: "retained session storage is unavailable".to_string(),
        })
    }

    fn worker_session_history(
        &self,
        _workspace_id: &str,
        _worker_ref: &EmbeddedWorkerRef,
        _cursor: Option<String>,
        _limit: Option<usize>,
    ) -> Result<runtime_api::WorkerSessionHistoryAvailability, HistoryFailure> {
        Ok(runtime_api::WorkerSessionHistoryAvailability::Unavailable {
            reason: runtime_api::WorkerSessionHistoryUnavailableReason::Unsupported,
            message: "session history paging is not supported by this Runtime".to_string(),
        })
    }

    fn worker_session_attachment(
        &self,
        _workspace_id: &str,
        worker_ref: &EmbeddedWorkerRef,
        _session_id: &str,
        _attachment_id: &str,
    ) -> Result<RuntimeSessionAttachment, RuntimeRegistryError> {
        Err(RuntimeRegistryError::RuntimeOperationFailed {
            runtime_id: self.runtime_id().to_string(),
            code: "session_attachment_unsupported".to_string(),
            message: format!(
                "Session attachment reads are not supported for Worker `{}`",
                worker_ref.worker_id
            ),
        })
    }

    fn purge_subject_job_removal(
        &self,
        _request: runtime_api::SubjectJobRemovalPurgeRequest,
    ) -> Result<runtime_api::SubjectJobRemovalPurgeResponse, String> {
        Err("Subject Job removal source erasure is unavailable on this Runtime".into())
    }

    fn subject_delete_worker(
        &self,
        _request: runtime_api::SubjectDeleteWorkerRequest,
    ) -> Result<runtime_api::SubjectDeleteWorkerResponse, String> {
        Err("Subject deletion fencing is unavailable on this Runtime".into())
    }

    fn recover_subject_create(
        &self,
        _request: runtime_api::SubjectCreateRecoveryRequest,
    ) -> Result<runtime_api::SubjectCreateRecoveryResponse, String> {
        Err("Subject create recovery fencing is unavailable on this Runtime".into())
    }

    fn subject_release(
        &self,
        _request: runtime_api::SubjectReleaseRequest,
    ) -> Result<runtime_api::SubjectReleaseResponse, String> {
        Err("actual Subject Controller reservation is unavailable on this Runtime".into())
    }

    fn session_material_pin(
        &self,
        _request: runtime_api::SessionMaterialPinRequest,
    ) -> Result<runtime_api::SessionMaterialPinResponse, String> {
        Err("Session source retention pin is unavailable on this Runtime".into())
    }
    fn session_material_release(
        &self,
        _request: runtime_api::SessionMaterialPinRequest,
    ) -> Result<runtime_api::SessionMaterialPinResponse, String> {
        Err("Session source retention release is unavailable on this Runtime".into())
    }

    fn session_material_erase(
        &self,
        _request: runtime_api::SessionMaterialEraseRequest,
    ) -> Result<runtime_api::SessionMaterialEraseResponse, String> {
        Err("Session source permanent erasure is unavailable on this Runtime".into())
    }

    fn session_recording_capture(
        &self,
        _request: runtime_api::SessionRecordingCaptureRequest,
    ) -> Result<runtime_api::SessionRecordingCaptureAvailability, String> {
        Err("committed recording capture is unavailable on this Runtime".into())
    }

    fn worker_activity(
        &self,
        _request: runtime_api::WorkerActivityRequest,
    ) -> Result<runtime_api::WorkerActivityResponse, RuntimeControlCause> {
        Err(RuntimeControlCause::UnsupportedOperation)
    }
    fn session_material_catalog(
        &self,
        _request: runtime_api::SessionMaterialCatalogRequest,
    ) -> Result<runtime_api::SessionMaterialCatalogAvailability, String> {
        Err("canonical public material catalog is unavailable on this Runtime".into())
    }
    fn session_material_read(
        &self,
        _request: runtime_api::SessionMaterialReadRequest,
    ) -> Result<runtime_api::SessionMaterialReadAvailability, String> {
        Err("canonical public material read is unavailable on this Runtime".into())
    }

    fn session_public_search(
        &self,
        _request: runtime_api::SessionPublicSearchRequest,
    ) -> Result<runtime_api::SessionPublicSearchAvailability, String> {
        Ok(runtime_api::SessionPublicSearchAvailability::Unavailable {
            reason: runtime_api::SessionPublicUnavailableReason::StorageUnavailable,
            message: "Session public search is not supported by this Runtime".to_string(),
        })
    }

    fn session_public_read(
        &self,
        _request: runtime_api::SessionPublicReadRequest,
    ) -> Result<runtime_api::SessionPublicReadAvailability, String> {
        Ok(runtime_api::SessionPublicReadAvailability::Unavailable {
            reason: runtime_api::SessionPublicUnavailableReason::StorageUnavailable,
            message: "Session public read is not supported by this Runtime".to_string(),
        })
    }

    /// Absence means unsupported observation, not failed authorization. Live binding/signing
    /// and bounded admission failures propagate explicitly, never as None or bearer fallback.
    fn observation_source(
        &self,
        _worker_id: &str,
    ) -> Result<Option<crate::observation::RuntimeObservationSource>, RuntimeDiagnostic> {
        Ok(None)
    }

    /// Original allocation identity only, not execution or input acceptance.
    fn lookup_job_worker_creation(
        &self,
        _worker_id: &str,
        _create_fingerprint: &str,
        _binding: &worker_runtime::catalog::BackendJobExecutionBinding,
    ) -> Result<Option<InternalWorkerSummary>, RuntimeRegistryError> {
        Err(RuntimeRegistryError::RuntimeOperationFailed {
            runtime_id: self.runtime_id().to_owned(),
            code: "worker_creation_receipt_unsupported".into(),
            message: "Runtime does not support original Job Worker identity lookup".into(),
        })
    }

    fn backend_job_termination(
        &self,
        _worker_id: &str,
    ) -> Result<Option<worker_runtime::execution::WorkerExecutionTermination>, RuntimeRegistryError>
    {
        Err(RuntimeRegistryError::RuntimeOperationFailed {
            runtime_id: self.runtime_id().to_owned(),
            code: "worker_termination_receipt_unsupported".into(),
            message: "Runtime does not support actual scope-termination receipt lookup".into(),
        })
    }

    /// Hold the current canonical Stopped generation through the caller's durable
    /// fence. The retained termination is diagnostic, not a second stop gate.
    fn with_stopped_job_execution(
        &self,
        _worker_id: &str,
        _observation_token: &str,
        _action: &mut dyn FnMut(
            Option<worker_runtime::execution::WorkerExecutionTermination>,
        ) -> crate::Result<()>,
    ) -> Result<crate::Result<()>, RuntimeRegistryError> {
        Err(RuntimeRegistryError::RuntimeOperationFailed {
            runtime_id: self.runtime_id().to_owned(),
            code: "current_stopped_execution_unsupported".into(),
            message: "Runtime does not support fenced current Stopped execution".into(),
        })
    }

    /// Read-only exact receipt lookup. Unsupported lookup is not proof of rejection.
    fn reconcile_worker_input(
        &self,
        _worker_id: &str,
        _request: WorkerInputRequest,
    ) -> Result<WorkerInputResult, RuntimeRegistryError> {
        Err(RuntimeRegistryError::RuntimeOperationFailed {
            runtime_id: self.runtime_id().to_owned(),
            code: "worker_input_receipt_unsupported".into(),
            message: "Runtime does not support read-only submission receipt lookup".into(),
        })
    }

    fn send_input(&self, worker_id: &str, _request: WorkerInputRequest) -> WorkerInputResult {
        WorkerInputResult {
            submission: None,
            command: None,
            state: InternalWorkerOperationState::Unsupported,
            disposition: WorkerInputDisposition::Rejected,
            worker: RuntimeWorkerRef::new(self.runtime_id().to_string(), worker_id.to_string()),
            runtime_run_id: None,
            diagnostics: vec![diagnostic(
                "worker_input_pending",
                HostDiagnosticSeverity::Info,
                format!(
                    "worker input for '{worker_id}' is reserved for the runtime service boundary and is not implemented by this registry source"
                ),
            )],
        }
    }

    fn upload_worker_file(
        &self,
        worker_id: &str,
        _file_name: &str,
        _media_type: &str,
        _content: &[u8],
        _context: Option<&worker_runtime::UploadedFileUploadContext>,
    ) -> Result<protocol::UploadedFileRef, RuntimeRegistryError> {
        Err(RuntimeRegistryError::RuntimeOperationFailed {
            runtime_id: self.runtime_id().to_string(),
            code: "worker_file_upload_unsupported".to_string(),
            message: format!("runtime does not support file upload for worker `{worker_id}`"),
        })
    }

    fn delete_worker_uploaded_file(
        &self,
        worker_id: &str,
        _artifact_id: &str,
    ) -> Result<(), RuntimeRegistryError> {
        Err(RuntimeRegistryError::RuntimeOperationFailed {
            runtime_id: self.runtime_id().to_string(),
            code: "worker_file_delete_unsupported".to_string(),
            message: format!(
                "runtime does not support uploaded-file deletion for worker `{worker_id}`"
            ),
        })
    }

    fn worker_completions(
        &self,
        worker_id: &str,
        request: WorkerCompletionsRequest,
    ) -> WorkerCompletionsResult {
        WorkerCompletionsResult {
            worker: RuntimeWorkerRef::new(self.runtime_id().to_string(), worker_id.to_string()),
            kind: request.kind,
            prefix: request.prefix,
            context: request.context,
            request_id: request.request_id,
            entries: Vec::new(),
            diagnostics: vec![diagnostic(
                "worker_completions_unsupported",
                HostDiagnosticSeverity::Info,
                format!("runtime does not implement completions for worker '{worker_id}'"),
            )],
        }
    }

    fn proxy_connect_points(&self, worker_id: &str) -> Vec<WorkerProxyConnectPoint> {
        vec![WorkerProxyConnectPoint {
            kind: "stream_proxy".to_string(),
            status: "not_implemented".to_string(),
            diagnostics: vec![diagnostic(
                "worker_proxy_pending",
                HostDiagnosticSeverity::Info,
                format!(
                    "worker proxy connect points for '{}' are not implemented by this overview-only registry surface",
                    worker_id
                ),
            )],
        }]
    }
}

#[derive(Debug, Clone)]
pub enum RuntimeRegistryUnregisterResult {
    Removed,
    NotFound,
    BlockedByWorkers {
        worker_count: usize,
        diagnostics: Vec<RuntimeDiagnostic>,
    },
}

type RuntimeBindingGate = Arc<dyn Fn(&str) -> bool + Send + Sync>;

#[derive(Clone)]
pub struct RuntimeRegistry {
    #[cfg(test)]
    pub(crate) release_transport: Option<
        Arc<
            dyn Fn(
                    &str,
                    runtime_api::SubjectReleaseRequest,
                )
                    -> Result<runtime_api::SubjectReleaseResponse, RuntimeRegistryError>
                + Send
                + Sync,
        >,
    >,
    runtimes: Arc<RwLock<Vec<Arc<dyn WorkspaceWorkerRuntime>>>>,
    runtime_binding_gate: Arc<RwLock<Option<RuntimeBindingGate>>>,
    retired_workdir_session_owners:
        Arc<Mutex<Vec<(String, workdir::http::RemoteWorkdirSessionRegistry)>>>,
}

impl RuntimeRegistry {
    pub fn new(runtimes: Vec<Arc<dyn WorkspaceWorkerRuntime>>) -> Self {
        Self {
            #[cfg(test)]
            release_transport: None,
            runtimes: Arc::new(RwLock::new(runtimes)),
            runtime_binding_gate: Arc::new(RwLock::new(None)),
            retired_workdir_session_owners: Default::default(),
        }
    }

    pub fn for_workspace(embedded_runtime: EmbeddedWorkerRuntime) -> Self {
        Self::new(vec![Arc::new(embedded_runtime)])
    }

    pub fn set_runtime_binding_gate<F>(&self, gate: F)
    where
        F: Fn(&str) -> bool + Send + Sync + 'static,
    {
        *self
            .runtime_binding_gate
            .write()
            .expect("runtime binding gate lock poisoned") = Some(Arc::new(gate));
    }

    fn runtime_binding_is_active(&self, runtime_id: &str) -> bool {
        if runtime_id == EMBEDDED_RUNTIME_ID {
            return true;
        }
        self.runtime_binding_gate
            .read()
            .expect("runtime binding gate lock poisoned")
            .as_ref()
            .is_none_or(|gate| gate(runtime_id))
    }

    pub fn register<R>(&self, runtime: R)
    where
        R: WorkspaceWorkerRuntime + 'static,
    {
        self.runtimes
            .write()
            .expect("runtime registry lock poisoned")
            .push(Arc::new(runtime));
    }

    pub fn register_or_replace<R>(&self, runtime: R)
    where
        R: WorkspaceWorkerRuntime + 'static,
    {
        let runtime = Arc::new(runtime);
        let runtime_id = runtime.runtime_id().to_string();
        let mut runtimes = self
            .runtimes
            .write()
            .expect("runtime registry lock poisoned");
        let mut retired = self
            .retired_workdir_session_owners
            .lock()
            .expect("retired Workdir session owners poisoned");
        for existing in runtimes
            .iter()
            .filter(|existing| existing.runtime_id() == runtime_id)
        {
            if let Some(sessions) = existing.workdir_session_recovery() {
                if !sessions.is_empty() {
                    retired.push((runtime_id.clone(), sessions));
                }
            }
        }
        retired.retain(|(_, sessions)| !sessions.is_empty());
        runtimes.retain(|existing| existing.runtime_id() != runtime_id);
        runtimes.push(runtime);
    }

    pub fn unregister_if_idle(
        &self,
        runtime_id: &str,
        worker_scan_limit: usize,
    ) -> Result<RuntimeRegistryUnregisterResult, RuntimeRegistryError> {
        validate_backend_identifier("runtime_id", runtime_id)?;
        let runtime = self
            .runtimes_snapshot()
            .into_iter()
            .find(|runtime| runtime.runtime_id() == runtime_id);
        if let Some(runtime) = runtime {
            let worker_list = runtime.list_workers(worker_scan_limit);
            if !worker_list.items.is_empty() {
                return Ok(RuntimeRegistryUnregisterResult::BlockedByWorkers {
                    worker_count: worker_list.items.len(),
                    diagnostics: worker_list.diagnostics,
                });
            }
        } else {
            return Ok(RuntimeRegistryUnregisterResult::NotFound);
        }

        let mut runtimes = self
            .runtimes
            .write()
            .expect("runtime registry lock poisoned");
        let before = runtimes.len();
        let mut retired = self
            .retired_workdir_session_owners
            .lock()
            .expect("retired Workdir session owners poisoned");
        for existing in runtimes
            .iter()
            .filter(|existing| existing.runtime_id() == runtime_id)
        {
            if let Some(sessions) = existing.workdir_session_recovery() {
                if !sessions.is_empty() {
                    retired.push((runtime_id.to_owned(), sessions));
                }
            }
        }
        retired.retain(|(_, sessions)| !sessions.is_empty());
        runtimes.retain(|runtime| runtime.runtime_id() != runtime_id);
        if runtimes.len() == before {
            Ok(RuntimeRegistryUnregisterResult::NotFound)
        } else {
            Ok(RuntimeRegistryUnregisterResult::Removed)
        }
    }

    pub fn list_runtimes(&self, limit: usize) -> RuntimeList<InternalRuntimeSummary> {
        let mut diagnostics = Vec::new();
        let mut items = Vec::new();
        for runtime in self.runtimes_snapshot().iter().take(limit) {
            let summary = runtime.runtime_summary(limit);
            diagnostics.extend(summary.diagnostics.iter().cloned());
            items.push(summary);
        }
        diagnostics.truncate(MAX_DIAGNOSTICS);
        RuntimeList::new(items, diagnostics)
    }

    pub fn list_hosts(&self, limit: usize) -> RuntimeList<InternalHostSummary> {
        let mut items = Vec::new();
        let mut diagnostics = Vec::new();
        for runtime in self.runtimes_snapshot() {
            if items.len() >= limit {
                break;
            }
            let mut list = runtime.list_hosts(limit.saturating_sub(items.len()));
            diagnostics.append(&mut list.diagnostics);
            items.append(&mut list.items);
        }
        diagnostics.truncate(MAX_DIAGNOSTICS);
        RuntimeList::new(items, diagnostics)
    }

    pub fn list_workers(&self, limit: usize) -> RuntimeList<InternalWorkerSummary> {
        let mut items = Vec::new();
        let mut diagnostics = Vec::new();
        for runtime in self.runtimes_snapshot() {
            if items.len() >= limit {
                break;
            }
            let mut list = runtime.list_workers(limit.saturating_sub(items.len()));
            diagnostics.append(&mut list.diagnostics);
            items.extend(
                list.items
                    .into_iter()
                    .take(limit.saturating_sub(items.len())),
            );
        }
        diagnostics.truncate(MAX_DIAGNOSTICS);
        RuntimeList::new(items, diagnostics)
    }

    pub fn list_workers_for_runtime(
        &self,
        runtime_id: &str,
        limit: usize,
    ) -> Result<RuntimeList<InternalWorkerSummary>, RuntimeRegistryError> {
        validate_backend_identifier("runtime_id", runtime_id)?;
        let runtime = self.runtime(runtime_id)?;
        let worker_list = runtime.list_workers(limit);
        let mut items: Vec<_> = worker_list.items.into_iter().take(limit).collect();
        items.truncate(limit);
        let mut diagnostics = worker_list.diagnostics;
        diagnostics.truncate(MAX_DIAGNOSTICS);
        Ok(RuntimeList::new(items, diagnostics))
    }

    pub fn list_stopped_workers_for_runtime(
        &self,
        runtime_id: &str,
        limit: usize,
    ) -> Result<RuntimeList<InternalWorkerSummary>, RuntimeRegistryError> {
        validate_backend_identifier("runtime_id", runtime_id)?;
        let runtime = self.runtime(runtime_id)?;
        let worker_list = runtime.list_stopped_workers(limit);
        let mut items: Vec<_> = worker_list.items.into_iter().take(limit).collect();
        items.truncate(limit);
        let mut diagnostics = worker_list.diagnostics;
        diagnostics.truncate(MAX_DIAGNOSTICS);
        Ok(RuntimeList::new(items, diagnostics))
    }

    pub fn list_workers_for_host(
        &self,
        host_id: &str,
        limit: usize,
    ) -> Result<RuntimeList<InternalWorkerSummary>, RuntimeRegistryError> {
        validate_backend_identifier("host_id", host_id)?;

        let mut host_found = false;
        let mut diagnostics = Vec::new();
        let mut items = Vec::new();
        for runtime in self.runtimes_snapshot() {
            let host_list = runtime.list_hosts(MAX_HOST_SCAN);
            diagnostics.extend(host_list.diagnostics);
            if !host_list.items.iter().any(|host| host.host_id == host_id) {
                continue;
            }
            host_found = true;
            let worker_list = runtime.list_workers(limit);
            diagnostics.extend(worker_list.diagnostics);
            items.extend(
                worker_list
                    .items
                    .into_iter()
                    .filter(|worker| worker.host_id == host_id)
                    .take(limit.saturating_sub(items.len())),
            );
            if items.len() >= limit {
                break;
            }
        }
        diagnostics.truncate(MAX_DIAGNOSTICS);
        if host_found {
            Ok(RuntimeList::new(items, diagnostics))
        } else {
            Err(RuntimeRegistryError::UnknownHost(host_id.to_string()))
        }
    }

    pub fn worker(
        &self,
        worker: &RuntimeWorkerRef,
    ) -> Result<InternalWorkerSummary, RuntimeRegistryError> {
        let runtime_id = worker.runtime_id.as_str();
        let worker_id = worker.worker_id.as_str();
        validate_backend_identifier("runtime_id", runtime_id)?;
        validate_backend_identifier("worker_id", worker_id)?;
        let runtime = self.runtime(runtime_id)?;
        runtime.worker(worker_id).into_worker(runtime_id, worker_id)
    }

    pub fn coordinate_worker_restore(
        &self,
        worker: &RuntimeWorkerRef,
        request: runtime_api::WorkerRestoreCoordinationRequest,
    ) -> Result<
        (
            Option<InternalWorkerRestoreResult>,
            Option<runtime_api::WorkerRestorePreparation>,
        ),
        RuntimeRegistryError,
    > {
        validate_backend_identifier("runtime_id", &worker.runtime_id)?;
        validate_backend_identifier("worker_id", &worker.worker_id)?;
        self.runtime(&worker.runtime_id)?
            .coordinate_worker_restore(&worker.worker_id, request)
            .map_err(|error| RuntimeRegistryError::RuntimeOperationFailed {
                runtime_id: worker.runtime_id.clone(),
                code: error.code,
                message: error.message,
            })
    }

    pub fn restore_worker(
        &self,
        worker: &RuntimeWorkerRef,
        request: runtime_api::WorkerRestoreRequest,
    ) -> Result<InternalWorkerRestoreResult, RuntimeRegistryError> {
        let runtime_id = worker.runtime_id.as_str();
        let worker_id = worker.worker_id.as_str();
        validate_backend_identifier("runtime_id", runtime_id)?;
        validate_backend_identifier("worker_id", worker_id)?;
        let runtime = self.runtime(runtime_id)?;
        Ok(runtime.restore_worker(worker_id, request))
    }

    pub fn replace_worker_workspace_api(
        &self,
        worker: &RuntimeWorkerRef,
        workspace_api: WorkspaceApiRef,
    ) -> Result<WorkerWorkspaceApiResult, RuntimeRegistryError> {
        let runtime_id = worker.runtime_id.as_str();
        let worker_id = worker.worker_id.as_str();
        validate_backend_identifier("runtime_id", runtime_id)?;
        validate_backend_identifier("worker_id", worker_id)?;
        let runtime = self.runtime(runtime_id)?;
        Ok(runtime.replace_worker_workspace_api(worker_id, workspace_api))
    }

    pub fn replace_worker_workdir_attachments(
        &self,
        worker: &RuntimeWorkerRef,
        attachments: Vec<LogicalWorkdirAttachment>,
    ) -> Result<RuntimeOperationResponse, RuntimeRegistryError> {
        let runtime_id = worker.runtime_id.as_str();
        let worker_id = worker.worker_id.as_str();
        validate_backend_identifier("runtime_id", runtime_id)?;
        validate_backend_identifier("worker_id", worker_id)?;
        let runtime = self.runtime(runtime_id)?;
        Ok(runtime.replace_worker_workdir_attachments(worker_id, attachments))
    }

    pub fn observe_worker_workdir_attachments(
        &self,
        worker: &RuntimeWorkerRef,
        attachments: Vec<LogicalWorkdirAttachment>,
    ) -> Result<RuntimeAttachmentObservation, RuntimeRegistryError> {
        validate_backend_identifier("runtime_id", &worker.runtime_id)?;
        validate_backend_identifier("worker_id", &worker.worker_id)?;
        Ok(self
            .runtime(&worker.runtime_id)?
            .observe_worker_workdir_attachments(&worker.worker_id, attachments))
    }

    pub fn observe_managed_worker_workdir_attachments(
        &self,
        worker: &RuntimeWorkerRef,
        attachments: Vec<LogicalWorkdirAttachment>,
    ) -> Result<RuntimeAttachmentObservation, RuntimeRegistryError> {
        validate_backend_identifier("runtime_id", &worker.runtime_id)?;
        validate_backend_identifier("worker_id", &worker.worker_id)?;
        Ok(self
            .runtime(&worker.runtime_id)?
            .observe_managed_worker_workdir_attachments(&worker.worker_id, attachments))
    }

    pub fn observe_worker_workdir_route(
        &self,
        worker: &RuntimeWorkerRef,
        request: runtime_api::WorkerWorkdirRouteObservationRequest,
    ) -> Result<RuntimeWorkerRouteObservation, RuntimeRegistryError> {
        validate_backend_identifier("runtime_id", &worker.runtime_id)?;
        validate_backend_identifier("worker_id", &worker.worker_id)?;
        Ok(self
            .runtime(&worker.runtime_id)?
            .observe_worker_workdir_route(&worker.worker_id, request))
    }

    pub fn reserve_worker_workdir_change(
        &self,
        worker: &RuntimeWorkerRef,
        reservation: runtime_api::WorkerWorkdirRouteReservationRequest,
    ) -> Result<RuntimeOperationResponse, RuntimeRegistryError> {
        validate_backend_identifier("runtime_id", &worker.runtime_id)?;
        validate_backend_identifier("worker_id", &worker.worker_id)?;
        Ok(self
            .runtime(&worker.runtime_id)?
            .reserve_worker_workdir_change(&worker.worker_id, reservation))
    }

    pub fn apply_worker_workdir_attachments_operation(
        &self,
        worker: &RuntimeWorkerRef,
        request: runtime_api::WorkerWorkdirAttachmentsOperationRequest,
    ) -> Result<RuntimeAttachmentOperationResponse, RuntimeRegistryError> {
        validate_backend_identifier("runtime_id", &worker.runtime_id)?;
        validate_backend_identifier("worker_id", &worker.worker_id)?;
        Ok(self
            .runtime(&worker.runtime_id)?
            .apply_worker_workdir_attachments_operation(&worker.worker_id, request))
    }

    pub fn apply_reserved_worker_workdir_change(
        &self,
        worker: &RuntimeWorkerRef,
        request: runtime_api::WorkerWorkdirAttachmentsOperationRequest,
    ) -> Result<RuntimeAttachmentOperationResponse, RuntimeRegistryError> {
        validate_backend_identifier("runtime_id", &worker.runtime_id)?;
        validate_backend_identifier("worker_id", &worker.worker_id)?;
        Ok(self
            .runtime(&worker.runtime_id)?
            .apply_reserved_worker_workdir_change(&worker.worker_id, request))
    }

    pub fn settle_reserved_worker_workdir_change(
        &self,
        worker: &RuntimeWorkerRef,
        request: runtime_api::WorkerWorkdirRouteSettlementRequest,
    ) -> Result<RuntimeOperationResponse, RuntimeRegistryError> {
        validate_backend_identifier("runtime_id", &worker.runtime_id)?;
        validate_backend_identifier("worker_id", &worker.worker_id)?;
        Ok(self
            .runtime(&worker.runtime_id)?
            .settle_reserved_worker_workdir_change(&worker.worker_id, request))
    }

    pub fn observe_worker_workdir_attachments_operation(
        &self,
        worker: &RuntimeWorkerRef,
        request: runtime_api::WorkerWorkdirAttachmentsOperationRequest,
    ) -> Result<RuntimeAttachmentOperationObservation, RuntimeRegistryError> {
        validate_backend_identifier("runtime_id", &worker.runtime_id)?;
        validate_backend_identifier("worker_id", &worker.worker_id)?;
        Ok(self
            .runtime(&worker.runtime_id)?
            .observe_worker_workdir_attachments_operation(&worker.worker_id, request))
    }

    pub fn observe_workspace_prompt_projection(
        &self,
        projection: worker::WorkspacePromptProjection,
    ) -> Vec<RuntimePromptProjectionObservation> {
        // Canonical observations include successes and unsupported producers, not
        // just warning diagnostics. Never apply the display diagnostic limit here.
        self.runtimes_snapshot()
            .into_iter()
            .map(|runtime| RuntimePromptProjectionObservation {
                runtime_id: runtime.runtime_id().to_string(),
                result: runtime.observe_workspace_prompt_projection(projection.clone()),
            })
            .collect()
    }

    pub fn spawn_worker(
        &self,
        runtime_id: &str,
        binding: WorkerCreateBinding,
        request: WorkerSpawnRequest,
    ) -> Result<WorkerSpawnResult, RuntimeRegistryError> {
        validate_backend_identifier("runtime_id", runtime_id)?;
        match request.acceptance {
            WorkerSpawnAcceptanceRequirement::RunAccepted { expected_segments }
                if expected_segments != request.initial_submit.len() =>
            {
                return Err(RuntimeRegistryError::RuntimeOperationFailed {
                    runtime_id: runtime_id.to_string(),
                    code: "worker_initial_segment_count_mismatch".to_string(),
                    message: format!(
                        "spawn acceptance expects {expected_segments} initial segment(s), request carries {}",
                        request.initial_submit.len()
                    ),
                });
            }
            WorkerSpawnAcceptanceRequirement::SocketReady if !request.initial_submit.is_empty() => {
                return Err(RuntimeRegistryError::RuntimeOperationFailed {
                    runtime_id: runtime_id.to_string(),
                    code: "worker_initial_submit_require_run_acceptance".to_string(),
                    message:
                        "spawn requests with initial segments must require RunAccepted acceptance"
                            .to_string(),
                });
            }
            _ => {}
        }
        let runtime = self.runtime(runtime_id)?;
        if runtime_id == EMBEDDED_RUNTIME_ID
            && let Some(bundle) = request.resolved_config_bundle.clone()
        {
            let sync = runtime.sync_config_bundle(bundle);
            if sync.state != InternalWorkerOperationState::Accepted {
                let message = sync
                    .diagnostics
                    .first()
                    .map(|diagnostic| diagnostic.message.clone())
                    .unwrap_or_else(|| "Runtime rejected the resolved config bundle".to_string());
                return Err(RuntimeRegistryError::RuntimeOperationFailed {
                    runtime_id: runtime_id.to_string(),
                    code: "worker_config_bundle_sync_rejected".to_string(),
                    message,
                });
            }
        }
        Ok(runtime.spawn_worker(binding, request))
    }

    pub fn create_working_directory(
        &self,
        runtime_id: &str,
        request: WorkingDirectoryRequest,
    ) -> Result<RuntimeWorkingDirectoryResult, RuntimeRegistryError> {
        validate_backend_identifier("runtime_id", runtime_id)?;
        let runtime = self.runtime(runtime_id)?;
        Ok(runtime.create_working_directory(request))
    }

    pub fn authorize_working_directory_repository_access(
        &self,
        runtime_id: &str,
        request: WorkingDirectoryRepositoryAccessRequest,
    ) -> Result<(), RuntimeRegistryError> {
        validate_backend_identifier("runtime_id", runtime_id)?;
        validate_backend_identifier("working_directory_id", &request.working_directory_id)?;
        let runtime = self.runtime(runtime_id)?;
        runtime
            .authorize_working_directory_repository_access(request)
            .map_err(|error| RuntimeRegistryError::RuntimeOperationFailed {
                runtime_id: runtime_id.to_string(),
                code: "working_directory_repository_access_failed".to_string(),
                message: error.to_string(),
            })
    }

    pub fn probe_ssh_host_keys(
        &self,
        runtime_id: &str,
        request: SshHostKeyProbeRequest,
    ) -> Result<SshHostKeyProbeResponse, RuntimeRegistryError> {
        validate_backend_identifier("runtime_id", runtime_id)?;
        let runtime = self.runtime(runtime_id)?;
        runtime
            .probe_ssh_host_keys(request)
            .map_err(|error| match error {
                Error::RuntimeOperationFailed { code, message, .. } => {
                    RuntimeRegistryError::RuntimeOperationFailed {
                        runtime_id: runtime_id.to_string(),
                        code,
                        message,
                    }
                }
                other => RuntimeRegistryError::RuntimeOperationFailed {
                    runtime_id: runtime_id.to_string(),
                    code: "ssh_host_key_probe_failed".to_string(),
                    message: other.to_string(),
                },
            })
    }

    pub fn observe_repository_ref(
        &self,
        runtime_id: &str,
        request: RepositoryRefObservationRequest,
    ) -> Result<RepositoryRefObservation, RuntimeRegistryError> {
        validate_backend_identifier("runtime_id", runtime_id)?;
        let runtime = self.runtime(runtime_id)?;
        runtime
            .observe_repository_ref(request)
            .map_err(|error| match error {
                Error::RuntimeOperationFailed { code, message, .. } => {
                    RuntimeRegistryError::RuntimeOperationFailed {
                        runtime_id: runtime_id.to_string(),
                        code,
                        message,
                    }
                }
                other => RuntimeRegistryError::RuntimeOperationFailed {
                    runtime_id: runtime_id.to_string(),
                    code: "repository_ref_provider_unavailable".to_string(),
                    message: other.to_string(),
                },
            })
    }

    pub fn publish_repository_source(
        &self,
        runtime_id: &str,
        request: RepositoryPublicationRequest,
    ) -> Result<RepositoryPublicationResult, PublicationDispatchError> {
        validate_backend_identifier("runtime_id", runtime_id)
            .map_err(|_| PublicationDispatchError::PreparationFailed)?;
        self.runtime(runtime_id)
            .map_err(|_| PublicationDispatchError::RuntimeUnavailable)?
            .publish_repository_source(request)
    }

    pub fn list_working_directories(
        &self,
        runtime_id: &str,
    ) -> Result<RuntimeList<WorkingDirectoryStatus>, RuntimeRegistryError> {
        validate_backend_identifier("runtime_id", runtime_id)?;
        let runtime = self.runtime(runtime_id)?;
        Ok(runtime.list_working_directories())
    }

    pub fn working_directory(
        &self,
        runtime_id: &str,
        working_directory_id: &str,
    ) -> Result<RuntimeWorkingDirectoryResult, RuntimeRegistryError> {
        validate_backend_identifier("runtime_id", runtime_id)?;
        validate_backend_identifier("working_directory_id", working_directory_id)?;
        let runtime = self.runtime(runtime_id)?;
        Ok(runtime.working_directory(working_directory_id))
    }

    pub async fn filesystem_capacity(
        &self,
        runtime_id: &str,
        working_directory_id: &str,
        request: workdir::FilesystemCapacityRequest,
    ) -> Result<workdir::FilesystemCapacityResult, WorkdirError> {
        validate_backend_identifier("runtime_id", runtime_id)
            .map_err(|_| WorkdirError::InvalidArgument("invalid Runtime identity".into()))?;
        validate_backend_identifier("working_directory_id", working_directory_id)
            .map_err(|_| WorkdirError::InvalidArgument("invalid Workdir identity".into()))?;
        let runtime = self.runtime(runtime_id).map_err(|_| {
            WorkdirError::Unavailable("Runtime unavailable".into())
                .with_failure_reason(workdir::WorkdirFailureReason::ProviderUnavailable)
        })?;
        runtime
            .filesystem_capacity(working_directory_id, request)
            .await
    }

    pub async fn open_workdir_session(
        &self,
        runtime_id: &str,
        working_directory_id: &str,
        owner_worker_id: Option<&str>,
    ) -> Result<WorkdirSessionHandle, RuntimeRegistryError> {
        validate_backend_identifier("runtime_id", runtime_id)?;
        validate_backend_identifier("working_directory_id", working_directory_id)?;
        if let Some(owner_worker_id) = owner_worker_id {
            validate_backend_identifier("owner_worker_id", owner_worker_id)?;
        }
        let runtime = self.runtime(runtime_id)?;
        runtime
            .open_workdir_session(working_directory_id, owner_worker_id)
            .await
            .map_err(|error| RuntimeRegistryError::WorkdirSessionOpenFailed {
                runtime_id: runtime_id.to_string(),
                transport: workdir::http::WorkdirTransportError::from_workdir_error(&error),
            })
    }

    pub async fn open_owned_workdir_session(
        &self,
        runtime_id: &str,
        workdir_id: &str,
        owner_worker_id: Option<&str>,
        owner: workdir::http::RemoteWorkdirSessionOwner,
    ) -> Result<WorkdirSessionHandle, RuntimeRegistryError> {
        validate_backend_identifier("runtime_id", runtime_id)?;
        validate_backend_identifier("working_directory_id", workdir_id)?;
        let runtime = self.runtime(runtime_id)?;
        runtime
            .open_owned_workdir_session(workdir_id, owner_worker_id, owner)
            .await
            .map_err(|error| RuntimeRegistryError::WorkdirSessionOpenFailed {
                runtime_id: runtime_id.into(),
                transport: workdir::http::WorkdirTransportError::from_workdir_error(&error),
            })
    }

    pub async fn open_profile_workdir_session(
        &self,
        runtime_id: &str,
        id: &str,
        owner: workdir::http::RemoteWorkdirSessionOwner,
        policy: workdir::http::ProviderWorkdirSourcePolicy,
    ) -> Result<WorkdirSessionHandle, RuntimeRegistryError> {
        self.runtime(runtime_id)?
            .open_profile_workdir_session(id, owner, policy)
            .await
            .map_err(|error| RuntimeRegistryError::WorkdirSessionOpenFailed {
                runtime_id: runtime_id.to_owned(),
                transport: workdir::http::WorkdirTransportError::from_workdir_error(&error),
            })
    }

    pub async fn open_prepared_workdir_session(
        &self,
        provider_runtime_id: &str,
        binding: workdir::http::PreparedWorkdirSessionBinding,
    ) -> Result<WorkdirSessionHandle, RuntimeRegistryError> {
        validate_backend_identifier("runtime_id", provider_runtime_id)?;
        validate_backend_identifier("working_directory_id", &binding.working_directory_id)?;
        self.runtime(provider_runtime_id)?
            .open_prepared_workdir_session(binding)
            .await
            .map_err(|error| RuntimeRegistryError::WorkdirSessionOpenFailed {
                runtime_id: provider_runtime_id.into(),
                transport: workdir::http::WorkdirTransportError::from_workdir_error(&error),
            })
    }

    pub async fn close_owned_workdir_sessions(
        &self,
        worker: &RuntimeWorkerRef,
        connection_id: Option<&str>,
    ) -> Result<(), WorkdirError> {
        let mut sessions = self
            .runtimes_snapshot()
            .into_iter()
            .filter_map(|runtime| runtime.workdir_session_recovery())
            .collect::<Vec<_>>();
        sessions.extend(
            self.retired_workdir_session_owners
                .lock()
                .expect("retired Workdir session owners poisoned")
                .iter()
                .map(|(_, sessions)| sessions.clone()),
        );
        for sessions in sessions {
            sessions
                .close_owned(&worker.runtime_id, &worker.worker_id, connection_id)
                .await?;
        }
        Ok(())
    }

    pub fn cleanup_working_directory(
        &self,
        runtime_id: &str,
        working_directory_id: &str,
        discard_partial: bool,
    ) -> Result<RuntimeWorkingDirectoryResult, RuntimeRegistryError> {
        validate_backend_identifier("runtime_id", runtime_id)?;
        validate_backend_identifier("working_directory_id", working_directory_id)?;
        let runtime = self.runtime(runtime_id)?;
        let retired = self
            .retired_workdir_session_owners
            .lock()
            .expect("retired Workdir session owners poisoned")
            .iter()
            .filter(|(owner, _)| owner == runtime_id)
            .map(|(_, sessions)| sessions.clone())
            .collect::<Vec<_>>();
        for sessions in retired {
            if let Err(error) = close_abandoned_remote_sessions(
                sessions,
                working_directory_id.to_owned(),
                Duration::from_secs(30),
            ) {
                return Ok(unconfirmed_workdir_session_cleanup(error));
            }
        }
        self.retired_workdir_session_owners
            .lock()
            .expect("retired Workdir session owners poisoned")
            .retain(|(_, sessions)| !sessions.is_empty());
        Ok(runtime.cleanup_working_directory(working_directory_id, discard_partial))
    }

    pub fn sync_config_bundle(
        &self,
        runtime_id: &str,
        bundle: ConfigBundle,
    ) -> Result<ConfigBundleSyncResult, RuntimeRegistryError> {
        validate_backend_identifier("runtime_id", runtime_id)?;
        let runtime = self.runtime(runtime_id)?;
        Ok(runtime.sync_config_bundle(bundle))
    }

    pub fn check_config_bundle(
        &self,
        runtime_id: &str,
        reference: ConfigBundleRef,
    ) -> Result<ConfigBundleCheckResult, RuntimeRegistryError> {
        validate_backend_identifier("runtime_id", runtime_id)?;
        let runtime = self.runtime(runtime_id)?;
        Ok(runtime.check_config_bundle(reference))
    }

    pub fn list_config_bundles(
        &self,
        runtime_id: &str,
    ) -> Result<ConfigBundleListResult, RuntimeRegistryError> {
        validate_backend_identifier("runtime_id", runtime_id)?;
        let runtime = self.runtime(runtime_id)?;
        Ok(runtime.list_config_bundles())
    }

    pub fn send_protocol_method(
        &self,
        worker: &RuntimeWorkerRef,
        method: protocol::Method,
    ) -> Result<Vec<protocol::Event>, RuntimeRegistryError> {
        let runtime_id = worker.runtime_id.as_str();
        let worker_id = worker.worker_id.as_str();
        validate_backend_identifier("runtime_id", runtime_id)?;
        validate_backend_identifier("worker_id", worker_id)?;
        let runtime = self.runtime(runtime_id)?;
        runtime
            .worker(worker_id)
            .into_worker(runtime_id, worker_id)?;
        runtime.send_protocol_method(worker_id, method)
    }

    pub fn lookup_job_worker_creation(
        &self,
        worker: &RuntimeWorkerRef,
        create_fingerprint: &str,
        binding: &worker_runtime::catalog::BackendJobExecutionBinding,
    ) -> Result<Option<InternalWorkerSummary>, RuntimeRegistryError> {
        validate_backend_identifier("runtime_id", worker.runtime_id.as_str())?;
        validate_backend_identifier("worker_id", worker.worker_id.as_str())?;
        self.runtime(worker.runtime_id.as_str())?
            .lookup_job_worker_creation(worker.worker_id.as_str(), create_fingerprint, binding)
    }

    pub fn backend_job_termination(
        &self,
        worker: &RuntimeWorkerRef,
    ) -> Result<Option<worker_runtime::execution::WorkerExecutionTermination>, RuntimeRegistryError>
    {
        validate_backend_identifier("runtime_id", worker.runtime_id.as_str())?;
        validate_backend_identifier("worker_id", worker.worker_id.as_str())?;
        self.runtime(worker.runtime_id.as_str())?
            .backend_job_termination(worker.worker_id.as_str())
    }

    pub fn with_stopped_job_execution(
        &self,
        worker: &RuntimeWorkerRef,
        observation_token: &str,
        action: &mut dyn FnMut(
            Option<worker_runtime::execution::WorkerExecutionTermination>,
        ) -> crate::Result<()>,
    ) -> Result<crate::Result<()>, RuntimeRegistryError> {
        validate_backend_identifier("runtime_id", worker.runtime_id.as_str())?;
        validate_backend_identifier("worker_id", worker.worker_id.as_str())?;
        self.runtime(worker.runtime_id.as_str())?
            .with_stopped_job_execution(worker.worker_id.as_str(), observation_token, action)
    }

    pub fn reconcile_worker_input(
        &self,
        worker: &RuntimeWorkerRef,
        request: WorkerInputRequest,
    ) -> Result<WorkerInputResult, RuntimeRegistryError> {
        validate_backend_identifier("runtime_id", worker.runtime_id.as_str())?;
        validate_backend_identifier("worker_id", worker.worker_id.as_str())?;
        self.runtime(worker.runtime_id.as_str())?
            .reconcile_worker_input(worker.worker_id.as_str(), request)
    }

    pub fn send_input(
        &self,
        worker: &RuntimeWorkerRef,
        request: WorkerInputRequest,
    ) -> Result<WorkerInputResult, RuntimeRegistryError> {
        let runtime_id = worker.runtime_id.as_str();
        let worker_id = worker.worker_id.as_str();
        validate_backend_identifier("runtime_id", runtime_id)?;
        validate_backend_identifier("worker_id", worker_id)?;
        let runtime = self.runtime(runtime_id)?;
        runtime
            .worker(worker_id)
            .into_worker(runtime_id, worker_id)?;
        Ok(runtime.send_input(worker_id, request))
    }

    pub fn upload_worker_file(
        &self,
        worker: &RuntimeWorkerRef,
        file_name: &str,
        media_type: &str,
        content: &[u8],
        context: Option<&worker_runtime::UploadedFileUploadContext>,
    ) -> Result<protocol::UploadedFileRef, RuntimeRegistryError> {
        let runtime_id = worker.runtime_id.as_str();
        let worker_id = worker.worker_id.as_str();
        validate_backend_identifier("runtime_id", runtime_id)?;
        validate_backend_identifier("worker_id", worker_id)?;
        let runtime = self.runtime(runtime_id)?;
        runtime
            .worker(worker_id)
            .into_worker(runtime_id, worker_id)?;
        runtime.upload_worker_file(worker_id, file_name, media_type, content, context)
    }

    pub fn delete_worker_uploaded_file(
        &self,
        worker: &RuntimeWorkerRef,
        artifact_id: &str,
    ) -> Result<(), RuntimeRegistryError> {
        let runtime_id = worker.runtime_id.as_str();
        let worker_id = worker.worker_id.as_str();
        validate_backend_identifier("runtime_id", runtime_id)?;
        validate_backend_identifier("worker_id", worker_id)?;
        let runtime = self.runtime(runtime_id)?;
        runtime
            .worker(worker_id)
            .into_worker(runtime_id, worker_id)?;
        runtime.delete_worker_uploaded_file(worker_id, artifact_id)
    }

    pub fn worker_completions(
        &self,
        worker: &RuntimeWorkerRef,
        request: WorkerCompletionsRequest,
    ) -> Result<WorkerCompletionsResult, RuntimeRegistryError> {
        let runtime_id = worker.runtime_id.as_str();
        let worker_id = worker.worker_id.as_str();
        validate_backend_identifier("runtime_id", runtime_id)?;
        validate_backend_identifier("worker_id", worker_id)?;
        let runtime = self.runtime(runtime_id)?;
        runtime
            .worker(worker_id)
            .into_worker(runtime_id, worker_id)?;
        Ok(runtime.worker_completions(worker_id, request))
    }

    pub fn coordinate_worker_stop(
        &self,
        worker: &RuntimeWorkerRef,
        request: WorkerLifecycleRequest,
    ) -> Result<runtime_api::WorkerStopOutcome, RuntimeRegistryError> {
        validate_backend_identifier("runtime_id", &worker.runtime_id)?;
        validate_backend_identifier("worker_id", &worker.worker_id)?;
        let runtime = self.runtime(&worker.runtime_id)?;
        runtime
            .coordinate_worker_stop(&worker.worker_id, request)
            .map_err(|diagnostic| RuntimeRegistryError::RuntimeOperationFailed {
                runtime_id: worker.runtime_id.clone(),
                code: diagnostic.code,
                message: diagnostic.message,
            })
    }

    pub fn worker_stop_outcome(
        &self,
        worker: &RuntimeWorkerRef,
        request: WorkerLifecycleRequest,
    ) -> Result<runtime_api::WorkerStopOutcome, RuntimeRegistryError> {
        validate_backend_identifier("runtime_id", &worker.runtime_id)?;
        validate_backend_identifier("worker_id", &worker.worker_id)?;
        let runtime = self.runtime(&worker.runtime_id)?;
        runtime
            .worker_stop_outcome(&worker.worker_id, request)
            .map_err(|diagnostic| RuntimeRegistryError::RuntimeOperationFailed {
                runtime_id: worker.runtime_id.clone(),
                code: diagnostic.code,
                message: diagnostic.message,
            })
    }

    pub fn stop_worker(
        &self,
        worker: &RuntimeWorkerRef,
        request: WorkerLifecycleRequest,
    ) -> Result<WorkerLifecycleResult, RuntimeRegistryError> {
        let runtime_id = worker.runtime_id.as_str();
        let worker_id = worker.worker_id.as_str();
        validate_backend_identifier("runtime_id", runtime_id)?;
        validate_backend_identifier("worker_id", worker_id)?;
        let runtime = self.runtime(runtime_id)?;
        runtime
            .worker(worker_id)
            .into_worker(runtime_id, worker_id)?;
        Ok(runtime.stop_worker(worker_id, request))
    }

    pub fn cancel_worker(
        &self,
        worker: &RuntimeWorkerRef,
        request: WorkerLifecycleRequest,
    ) -> Result<WorkerLifecycleResult, RuntimeRegistryError> {
        let runtime_id = worker.runtime_id.as_str();
        let worker_id = worker.worker_id.as_str();
        validate_backend_identifier("runtime_id", runtime_id)?;
        validate_backend_identifier("worker_id", worker_id)?;
        let runtime = self.runtime(runtime_id)?;
        runtime
            .worker(worker_id)
            .into_worker(runtime_id, worker_id)?;
        Ok(runtime.cancel_worker(worker_id, request))
    }

    pub fn cancel_worker_operation(
        &self,
        worker: &RuntimeWorkerRef,
        request: runtime_api::WorkerCancelRequest,
        lookup_only: bool,
    ) -> Result<runtime_api::WorkerCancelResult, RuntimeRegistryError> {
        validate_backend_identifier("runtime_id", &worker.runtime_id)?;
        validate_backend_identifier("worker_id", &worker.worker_id)?;
        let runtime = self.runtime(&worker.runtime_id)?;
        let result = if lookup_only {
            runtime.worker_cancel_outcome(&worker.worker_id, request)
        } else {
            runtime.cancel_worker_operation(&worker.worker_id, request)
        };
        result.map_err(|diagnostic| RuntimeRegistryError::RuntimeControlFailed {
            runtime_id: worker.runtime_id.clone(),
            cause: diagnostic
                .control
                .unwrap_or(RuntimeControlCause::ResultUnavailable),
            diagnostics: vec![diagnostic],
        })
    }

    pub fn delete_worker(
        &self,
        worker: &RuntimeWorkerRef,
    ) -> Result<WorkerDeleteResult, RuntimeRegistryError> {
        let runtime_id = worker.runtime_id.as_str();
        let worker_id = worker.worker_id.as_str();
        validate_backend_identifier("runtime_id", runtime_id)?;
        validate_backend_identifier("worker_id", worker_id)?;
        let runtime = self.runtime(runtime_id)?;
        runtime
            .worker(worker_id)
            .into_worker(runtime_id, worker_id)?;
        Ok(runtime.delete_worker(worker_id))
    }

    pub fn worker_retention_inventory(
        &self,
        worker: &RuntimeWorkerRef,
    ) -> Result<WorkerRetentionInventory, RuntimeRegistryError> {
        validate_backend_identifier("runtime_id", &worker.runtime_id)?;
        validate_backend_identifier("worker_id", &worker.worker_id)?;
        self.runtime(&worker.runtime_id)?
            .worker_retention_inventory(&worker.worker_id)
            .map_err(|message| RuntimeRegistryError::RuntimeOperationFailed {
                runtime_id: worker.runtime_id.clone(),
                code: "worker_retention_inventory_failed".to_string(),
                message,
            })
    }

    pub fn execute_worker_retention(
        &self,
        worker: &RuntimeWorkerRef,
        request: WorkerRetentionExecutionRequest,
    ) -> Result<WorkerRetentionExecutionResult, RuntimeRegistryError> {
        validate_backend_identifier("runtime_id", &worker.runtime_id)?;
        validate_backend_identifier("worker_id", &worker.worker_id)?;
        if request.worker_id.to_string() != worker.worker_id {
            return Err(RuntimeRegistryError::RuntimeOperationFailed {
                runtime_id: worker.runtime_id.clone(),
                code: "worker_id_mismatch".to_string(),
                message: "retention request worker_id does not match target".to_string(),
            });
        }
        self.runtime(&worker.runtime_id)?
            .execute_worker_retention(request)
            .map_err(|message| RuntimeRegistryError::RuntimeOperationFailed {
                runtime_id: worker.runtime_id.clone(),
                code: "worker_retention_execution_failed".to_string(),
                message,
            })
    }

    /// Reconcile only the exact completed Runtime receipt. No physical retention
    /// is dispatched, even if the selected Runtime does not support this call.
    pub fn reconcile_completed_worker_retention(
        &self,
        worker: &RuntimeWorkerRef,
        request: WorkerRetentionExecutionRequest,
    ) -> Result<Option<WorkerRetentionExecutionResult>, RuntimeRegistryError> {
        validate_backend_identifier("runtime_id", &worker.runtime_id)?;
        validate_backend_identifier("worker_id", &worker.worker_id)?;
        if request.worker_id.to_string() != worker.worker_id
            || request.source_runtime_id != worker.runtime_id
        {
            return Err(RuntimeRegistryError::RuntimeOperationFailed {
                runtime_id: worker.runtime_id.clone(),
                code: "worker_removal_target_mismatch".into(),
                message: "removal request Runtime/Worker identity does not match target".into(),
            });
        }
        let expected = request.clone();
        let result = self
            .runtime(&worker.runtime_id)?
            .reconcile_completed_worker_retention(request)
            .map_err(|cause| RuntimeRegistryError::RuntimeOperationFailed {
                runtime_id: worker.runtime_id.clone(),
                code: cause.code,
                message: cause.message,
            })?;
        if let Some(receipt) = &result
            && (!receipt.source_removed
                || receipt.operation_id != expected.operation_id
                || receipt.input_fingerprint != expected.input_fingerprint
                || receipt.worker_id != expected.worker_id
                || receipt.session_disposition != expected.session_disposition
                || receipt.diagnostics_disposition != expected.diagnostics_disposition
                || receipt.archive.as_ref().map(|a| a.archive_id.as_str())
                    != expected.archive_id.as_deref()
                || receipt.archive.as_ref().is_some_and(|a| {
                    a.workspace_id != expected.workspace_id
                        || a.source_runtime_id != expected.source_runtime_id
                        || a.source_worker_id != expected.worker_id
                        || a.operation_id != expected.operation_id
                        || a.input_fingerprint != expected.input_fingerprint
                        || a.policy_id != expected.policy_id
                        || a.source_created_at != expected.source_created_at
                        || a.removed_at != expected.removed_at
                        || a.effective_profile != expected.effective_profile
                        || a.retention_class != expected.retention_class
                }))
        {
            return Err(RuntimeRegistryError::RuntimeOperationFailed {
                runtime_id: worker.runtime_id.clone(),
                code: "worker_retention_receipt_mismatch".into(),
                message: "Runtime did not return an exact completed retention receipt".into(),
            });
        }
        Ok(result)
    }

    pub fn freeze_worker_removal(
        &self,
        worker: &RuntimeWorkerRef,
        request: WorkerRetentionExecutionRequest,
    ) -> Result<runtime_api::WorkerRemovalFreezeConfirmation, RuntimeRegistryError> {
        self.freeze_worker_removal_with_view(worker, request, Default::default())
    }

    pub(crate) fn freeze_worker_removal_for_recording(
        &self,
        worker: &RuntimeWorkerRef,
        request: WorkerRetentionExecutionRequest,
    ) -> Result<runtime_api::WorkerRemovalFreezeConfirmation, RuntimeRegistryError> {
        self.freeze_worker_removal_with_view(
            worker,
            request,
            runtime_api::WorkerRemovalFreezeQuery {
                recording_boundaries: true,
            },
        )
    }

    fn freeze_worker_removal_with_view(
        &self,
        worker: &RuntimeWorkerRef,
        request: WorkerRetentionExecutionRequest,
        query: runtime_api::WorkerRemovalFreezeQuery,
    ) -> Result<runtime_api::WorkerRemovalFreezeConfirmation, RuntimeRegistryError> {
        validate_backend_identifier("runtime_id", &worker.runtime_id)?;
        validate_backend_identifier("worker_id", &worker.worker_id)?;
        if request.worker_id.to_string() != worker.worker_id
            || request.source_runtime_id != worker.runtime_id
        {
            return Err(RuntimeRegistryError::RuntimeOperationFailed {
                runtime_id: worker.runtime_id.clone(),
                code: "worker_removal_target_mismatch".into(),
                message: "removal request Runtime/Worker identity does not match target".into(),
            });
        }
        let expected = request.clone();
        let freeze = self
            .runtime(&worker.runtime_id)?
            .freeze_worker_removal(request, query)
            .map_err(|cause| RuntimeRegistryError::RuntimeOperationFailed {
                runtime_id: worker.runtime_id.clone(),
                code: cause.code,
                message: cause.message,
            })?;
        if freeze.operation_id != expected.operation_id
            || freeze.input_fingerprint != expected.input_fingerprint
            || freeze.workspace_id != expected.workspace_id
            || freeze.source_runtime_id != expected.source_runtime_id
            || freeze.worker_id != expected.worker_id
            || freeze.recording_boundaries.is_some() != query.recording_boundaries
            || freeze
                .recording_boundaries
                .as_ref()
                .is_some_and(|members| members.len() != freeze.session_count.get())
        {
            return Err(RuntimeRegistryError::RuntimeOperationFailed {
                runtime_id: worker.runtime_id.clone(),
                code: "worker_removal_freeze_identity_mismatch".into(),
                message: "Runtime removal freeze does not match the exact retention request".into(),
            });
        }
        Ok(freeze)
    }

    pub fn capture_subject_release_session(
        &self,
        worker: &RuntimeWorkerRef,
        request: runtime_api::SubjectReleaseSessionCaptureRequest,
    ) -> Result<session_store::capture::RecordingCaptureSlice, RuntimeRegistryError> {
        validate_backend_identifier("runtime_id", &worker.runtime_id)?;
        validate_backend_identifier("worker_id", &worker.worker_id)?;
        self.runtime(&worker.runtime_id)?
            .capture_subject_release_session(&worker.worker_id, request)
            .map_err(|cause| RuntimeRegistryError::RuntimeOperationFailed {
                runtime_id: worker.runtime_id.clone(),
                code: cause.code,
                message: cause.message,
            })
    }

    pub fn worker_session(
        &self,
        workspace_id: &str,
        worker: &RuntimeWorkerRef,
    ) -> Result<runtime_api::WorkerSessionAvailability, RuntimeRegistryError> {
        validate_backend_identifier("runtime_id", &worker.runtime_id)?;
        validate_backend_identifier("worker_id", &worker.worker_id)?;
        let runtime = self.runtime(&worker.runtime_id)?;
        let worker_ref =
            EmbeddedWorkerRef::new(EmbeddedWorkerId::parse(&worker.worker_id).ok_or_else(
                || RuntimeRegistryError::UnknownWorker {
                    worker: worker.clone(),
                },
            )?);
        runtime
            .worker_session(workspace_id, &worker_ref)
            .map_err(|message| RuntimeRegistryError::RuntimeOperationFailed {
                runtime_id: worker.runtime_id.clone(),
                code: "worker_session_observation_failed".to_string(),
                message,
            })
    }

    pub fn worker_session_history(
        &self,
        workspace_id: &str,
        worker: &RuntimeWorkerRef,
        cursor: Option<String>,
        limit: Option<usize>,
    ) -> Result<runtime_api::WorkerSessionHistoryAvailability, HistoryFailure> {
        validate_backend_identifier("runtime_id", &worker.runtime_id)
            .map_err(|_| HistoryFailure::Hidden)?;
        validate_backend_identifier("worker_id", &worker.worker_id)
            .map_err(|_| HistoryFailure::Hidden)?;
        let runtime = self
            .runtime(&worker.runtime_id)
            .map_err(|_| HistoryFailure::Hidden)?;
        let id = EmbeddedWorkerId::parse(&worker.worker_id).ok_or(HistoryFailure::Hidden)?;
        runtime.worker_session_history(workspace_id, &EmbeddedWorkerRef::new(id), cursor, limit)
    }

    pub fn worker_session_attachment(
        &self,
        workspace_id: &str,
        worker: &RuntimeWorkerRef,
        session_id: &str,
        attachment_id: &str,
    ) -> Result<RuntimeSessionAttachment, RuntimeRegistryError> {
        validate_backend_identifier("runtime_id", &worker.runtime_id)?;
        validate_backend_identifier("worker_id", &worker.worker_id)?;
        validate_backend_identifier("session_id", session_id)?;
        validate_backend_identifier("attachment_id", attachment_id)?;
        let runtime = self.runtime(&worker.runtime_id)?;
        let worker_ref =
            EmbeddedWorkerRef::new(EmbeddedWorkerId::parse(&worker.worker_id).ok_or_else(
                || RuntimeRegistryError::UnknownWorker {
                    worker: worker.clone(),
                },
            )?);
        runtime.worker_session_attachment(workspace_id, &worker_ref, session_id, attachment_id)
    }

    pub fn purge_subject_job_removal(
        &self,
        runtime_id: &str,
        deletion: runtime_api::SubjectDeleteWorkerRequest,
        removal: WorkerRetentionExecutionRequest,
    ) -> Result<runtime_api::SubjectJobRemovalPurgeResponse, RuntimeRegistryError> {
        validate_backend_identifier("runtime_id", runtime_id)?;
        let removal = runtime_contract_convert(removal).map_err(|diagnostic| {
            RuntimeRegistryError::RuntimeOperationFailed {
                runtime_id: runtime_id.into(),
                code: "subject_job_removal_request_invalid".into(),
                message: diagnostic.message,
            }
        })?;
        self.runtime(runtime_id)?
            .purge_subject_job_removal(runtime_api::SubjectJobRemovalPurgeRequest {
                deletion,
                removal,
            })
            .map_err(|message| RuntimeRegistryError::RuntimeOperationFailed {
                runtime_id: runtime_id.into(),
                code: "subject_job_removal_purge_unconfirmed".into(),
                message,
            })
    }

    pub fn subject_delete_worker(
        &self,
        runtime_id: &str,
        request: runtime_api::SubjectDeleteWorkerRequest,
    ) -> Result<runtime_api::SubjectDeleteWorkerResponse, RuntimeRegistryError> {
        validate_backend_identifier("runtime_id", runtime_id)?;
        self.runtime(runtime_id)?
            .subject_delete_worker(request)
            .map_err(|message| RuntimeRegistryError::RuntimeOperationFailed {
                runtime_id: runtime_id.into(),
                code: "subject_delete_worker_unproven".into(),
                message,
            })
    }

    pub fn recover_subject_create(
        &self,
        runtime_id: &str,
        request: runtime_api::SubjectCreateRecoveryRequest,
    ) -> Result<runtime_api::SubjectCreateRecoveryResponse, RuntimeRegistryError> {
        validate_backend_identifier("runtime_id", runtime_id)?;
        self.runtime(runtime_id)?
            .recover_subject_create(request)
            .map_err(|message| RuntimeRegistryError::RuntimeOperationFailed {
                runtime_id: runtime_id.into(),
                code: "recover_subject_create_unproven".into(),
                message,
            })
    }

    pub fn subject_release(
        &self,
        runtime_id: &str,
        request: runtime_api::SubjectReleaseRequest,
    ) -> Result<runtime_api::SubjectReleaseResponse, RuntimeRegistryError> {
        validate_backend_identifier("runtime_id", runtime_id)?;
        #[cfg(test)]
        if let Some(send) = &self.release_transport {
            return send(runtime_id, request);
        }
        self.runtime(runtime_id)?
            .subject_release(request)
            .map_err(|message| RuntimeRegistryError::RuntimeOperationFailed {
                runtime_id: runtime_id.into(),
                code: "subject_release_unproven".into(),
                message,
            })
    }

    pub fn session_material_pin(
        &self,
        runtime_id: &str,
        request: runtime_api::SessionMaterialPinRequest,
    ) -> Result<runtime_api::SessionMaterialPinResponse, RuntimeRegistryError> {
        validate_backend_identifier("runtime_id", runtime_id)?;
        self.runtime(runtime_id)?
            .session_material_pin(request)
            .map_err(|message| RuntimeRegistryError::RuntimeOperationFailed {
                runtime_id: runtime_id.into(),
                code: "session_material_pin_failed".into(),
                message,
            })
    }
    pub fn session_material_release(
        &self,
        runtime_id: &str,
        request: runtime_api::SessionMaterialPinRequest,
    ) -> Result<runtime_api::SessionMaterialPinResponse, RuntimeRegistryError> {
        validate_backend_identifier("runtime_id", runtime_id)?;
        self.runtime(runtime_id)?
            .session_material_release(request)
            .map_err(|message| RuntimeRegistryError::RuntimeOperationFailed {
                runtime_id: runtime_id.into(),
                code: "session_material_release_failed".into(),
                message,
            })
    }

    pub fn session_material_erase(
        &self,
        runtime_id: &str,
        request: runtime_api::SessionMaterialEraseRequest,
    ) -> Result<runtime_api::SessionMaterialEraseResponse, RuntimeRegistryError> {
        validate_backend_identifier("runtime_id", runtime_id)?;
        self.runtime(runtime_id)?
            .session_material_erase(request)
            .map_err(|message| RuntimeRegistryError::RuntimeOperationFailed {
                runtime_id: runtime_id.into(),
                code: "session_material_erase_failed".into(),
                message,
            })
    }

    pub fn session_recording_capture(
        &self,
        runtime_id: &str,
        request: runtime_api::SessionRecordingCaptureRequest,
    ) -> Result<runtime_api::SessionRecordingCaptureAvailability, RuntimeRegistryError> {
        validate_backend_identifier("runtime_id", runtime_id)?;
        self.runtime(runtime_id)?
            .session_recording_capture(request)
            .map_err(|message| RuntimeRegistryError::RuntimeOperationFailed {
                runtime_id: runtime_id.into(),
                code: "session_recording_capture_failed".into(),
                message,
            })
    }

    pub fn worker_activity(
        &self,
        runtime_id: &str,
        request: runtime_api::WorkerActivityRequest,
    ) -> Result<runtime_api::WorkerActivityResponse, RuntimeRegistryError> {
        validate_backend_identifier("runtime_id", runtime_id)?;
        self.runtime(runtime_id)?
            .worker_activity(request)
            .map_err(|cause| RuntimeRegistryError::RuntimeControlFailed {
                runtime_id: runtime_id.into(),
                cause,
                diagnostics: Vec::new(),
            })
    }
    pub fn session_material_catalog(
        &self,
        runtime_id: &str,
        request: runtime_api::SessionMaterialCatalogRequest,
    ) -> Result<runtime_api::SessionMaterialCatalogAvailability, RuntimeRegistryError> {
        validate_backend_identifier("runtime_id", runtime_id)?;
        self.runtime(runtime_id)?
            .session_material_catalog(request)
            .map_err(|message| RuntimeRegistryError::RuntimeOperationFailed {
                runtime_id: runtime_id.into(),
                code: "session_material_catalog_failed".into(),
                message,
            })
    }
    pub fn session_material_read(
        &self,
        runtime_id: &str,
        request: runtime_api::SessionMaterialReadRequest,
    ) -> Result<runtime_api::SessionMaterialReadAvailability, RuntimeRegistryError> {
        validate_backend_identifier("runtime_id", runtime_id)?;
        self.runtime(runtime_id)?
            .session_material_read(request)
            .map_err(|message| RuntimeRegistryError::RuntimeOperationFailed {
                runtime_id: runtime_id.into(),
                code: "session_material_read_failed".into(),
                message,
            })
    }

    pub fn session_public_search(
        &self,
        runtime_id: &str,
        request: runtime_api::SessionPublicSearchRequest,
    ) -> Result<runtime_api::SessionPublicSearchAvailability, RuntimeRegistryError> {
        validate_backend_identifier("runtime_id", runtime_id)?;
        self.runtime(runtime_id)?
            .session_public_search(request)
            .map_err(|message| RuntimeRegistryError::RuntimeOperationFailed {
                runtime_id: runtime_id.to_string(),
                code: "session_public_search_failed".to_string(),
                message,
            })
    }

    pub fn session_public_read(
        &self,
        runtime_id: &str,
        request: runtime_api::SessionPublicReadRequest,
    ) -> Result<runtime_api::SessionPublicReadAvailability, RuntimeRegistryError> {
        validate_backend_identifier("runtime_id", runtime_id)?;
        self.runtime(runtime_id)?
            .session_public_read(request)
            .map_err(|message| RuntimeRegistryError::RuntimeOperationFailed {
                runtime_id: runtime_id.to_string(),
                code: "session_public_read_failed".to_string(),
                message,
            })
    }

    pub fn observation_source(
        &self,
        worker: &RuntimeWorkerRef,
    ) -> Result<crate::observation::RuntimeObservationSource, RuntimeRegistryError> {
        let runtime_id = worker.runtime_id.as_str();
        let worker_id = worker.worker_id.as_str();
        validate_backend_identifier("runtime_id", runtime_id)?;
        validate_backend_identifier("worker_id", worker_id)?;
        let runtime = self.runtime(runtime_id)?;
        runtime
            .observation_source(worker_id)
            .map_err(|diagnostic| RuntimeRegistryError::RuntimeOperationFailed {
                runtime_id: runtime_id.to_owned(),
                code: diagnostic.code,
                message: diagnostic.message,
            })?
            .ok_or_else(|| RuntimeRegistryError::UnknownWorker {
                worker: worker.clone(),
            })
    }

    pub fn ping(&self, runtime_id: &str) -> Result<RuntimeHttpPingResponse, RuntimePingFailure> {
        let runtime = self.runtime(runtime_id).map_err(|_| {
            RuntimePingFailure::new(
                RuntimePingFailureKind::Configuration,
                "runtime_ping_registration_unavailable",
                "Registered Runtime binding is unavailable",
            )
        })?;
        runtime.ping()
    }

    fn runtimes_snapshot(&self) -> Vec<Arc<dyn WorkspaceWorkerRuntime>> {
        self.runtimes
            .read()
            .expect("runtime registry lock poisoned")
            .iter()
            .filter(|runtime| self.runtime_binding_is_active(runtime.runtime_id()))
            .cloned()
            .collect()
    }

    fn runtime(
        &self,
        runtime_id: &str,
    ) -> Result<Arc<dyn WorkspaceWorkerRuntime>, RuntimeRegistryError> {
        if !self.runtime_binding_is_active(runtime_id) {
            return Err(RuntimeRegistryError::UnknownRuntime(runtime_id.to_string()));
        }
        self.runtimes
            .read()
            .expect("runtime registry lock poisoned")
            .iter()
            .find(|runtime| runtime.runtime_id() == runtime_id)
            .cloned()
            .ok_or_else(|| RuntimeRegistryError::UnknownRuntime(runtime_id.to_string()))
    }
}

fn validate_repository_publication_workspace(
    request: &RepositoryPublicationRequest,
    workspace_id: &str,
) -> Result<(), PublicationDispatchError> {
    if request.binding.workspace_id != workspace_id
        || request.materialization.workspace_id != workspace_id
    {
        return Err(PublicationDispatchError::PreparationFailed);
    }
    Ok(())
}

#[derive(Clone)]
pub struct EmbeddedWorkerRuntime {
    workspace_id: String,
    runtime_id: String,
    host_id: String,
    runtime: worker_runtime::Runtime,
    execution_enabled: bool,
    resource_broker: BackendResourceBroker,
}

fn embedded_runtime_options() -> EmbeddedRuntimeOptions {
    EmbeddedRuntimeOptions {
        display_name: Some("embedded".to_string()),
        ..EmbeddedRuntimeOptions::default()
    }
}

impl EmbeddedWorkerRuntime {
    pub fn new_memory(workspace_id: impl AsRef<str>) -> Self {
        let runtime = worker_runtime::Runtime::with_options(embedded_runtime_options());
        Self::from_runtime(workspace_id, runtime)
    }

    pub fn new_memory_with_execution_backend(
        workspace_id: impl AsRef<str>,
        backend: std::sync::Arc<dyn worker_runtime::execution::WorkerExecutionBackend>,
    ) -> Result<Self, worker_runtime::error::RuntimeError> {
        let runtime =
            worker_runtime::Runtime::with_execution_backend(embedded_runtime_options(), backend)?;
        let mut embedded = Self::from_runtime(workspace_id, runtime);
        embedded.execution_enabled = true;
        Ok(embedded)
    }

    pub fn new_fs_store_with_execution_backend(
        workspace_id: impl AsRef<str>,
        store_root: impl Into<PathBuf>,
        backend: std::sync::Arc<dyn worker_runtime::execution::WorkerExecutionBackend>,
    ) -> Result<Self, worker_runtime::error::RuntimeError> {
        let runtime = worker_runtime::Runtime::with_fs_store_and_execution_backend(
            FsRuntimeStoreOptions {
                root: store_root.into(),
                runtime_id: EMBEDDED_RUNTIME_ID.to_string(),
                display_name: Some("embedded".to_string()),
            },
            backend,
        )?;
        let mut embedded = Self::from_runtime(workspace_id, runtime);
        embedded.execution_enabled = true;
        Ok(embedded)
    }

    pub fn with_resource_broker(mut self, resource_broker: BackendResourceBroker) -> Self {
        self.resource_broker = resource_broker;
        self
    }

    pub(crate) fn subscription_runtime(&self) -> worker_runtime::Runtime {
        self.runtime.clone()
    }

    pub fn from_runtime(workspace_id: impl AsRef<str>, runtime: worker_runtime::Runtime) -> Self {
        let workspace_id = workspace_id.as_ref().to_string();
        runtime
            .bind_runtime_identity(EMBEDDED_RUNTIME_ID)
            .expect("fresh embedded Runtime must accept its Backend-owned identity");
        Self {
            host_id: host_id_for_embedded_workspace(&workspace_id),
            workspace_id,
            runtime_id: EMBEDDED_RUNTIME_ID.to_string(),
            runtime,
            execution_enabled: false,
            resource_broker: BackendResourceBroker::default(),
        }
    }

    fn worker_ref(&self, worker_id: &str) -> Option<EmbeddedWorkerRef> {
        Some(EmbeddedWorkerRef::new(EmbeddedWorkerId::parse(worker_id)?))
    }

    fn map_worker_summary(
        &self,
        summary: worker_runtime::catalog::WorkerSummary,
    ) -> InternalWorkerSummary {
        let worker_id = summary.worker_ref.worker_id.to_string();
        let profile = embedded_profile_label(&summary.profile);
        let display = worker_display_metadata(
            &worker_id,
            profile.as_deref(),
            summary.display_name.as_deref(),
            true,
        );
        InternalWorkerSummary {
            observation: summary.observation.clone(),
            restore_observation_token: summary.restore_observation_token.clone(),
            lifecycle: Some(summary.lifecycle),
            worker: RuntimeWorkerRef::new(&self.runtime_id, worker_id.clone()),
            host_id: self.host_id.clone(),
            display_name: display.display_name.clone(),
            label: display.display_name,
            profile,
            singleton_key: display.singleton_key,
            tags: display.tags,
            workspace: InternalWorkerWorkspaceSummary {
                visibility: "backend_internal".to_string(),
                identity: "runtime_registry_worker".to_string(),
                workspace_id: summary.workspace_id.clone(),
            },
            availability: observation_availability(summary.lifecycle, &summary.observation),
            state: embedded_worker_state_label(
                summary.status,
                summary.execution_metadata_available,
            )
            .to_string(),
            execution_reconstructed: false,
            last_finished_submission_request_id: None,
            worker_state: summary.worker_state.clone(),
            last_seen_at: None,
            pinned: false,
            retention_state: "transient".to_string(),
            implementation: InternalWorkerImplementationSummary {
                kind: "embedded_worker_runtime".to_string(),
                display_hint: "backend-internal worker-runtime Worker".to_string(),
            },
            workdir_attachments: summary.workdir_attachments,
            diagnostics: embedded_worker_projection_diagnostics(
                summary.execution_metadata_available,
            ),
        }
    }

    fn map_worker_detail(&self, detail: EmbeddedWorkerDetail) -> InternalWorkerSummary {
        let worker_id = detail.worker_id.to_string();
        let profile = embedded_profile_label(&detail.profile);
        let display = worker_display_metadata(
            &worker_id,
            profile.as_deref(),
            detail.display_name.as_deref(),
            true,
        );
        InternalWorkerSummary {
            observation: detail.observation.clone(),
            restore_observation_token: detail.restore_observation_token.clone(),
            lifecycle: Some(detail.lifecycle),
            worker: RuntimeWorkerRef::new(&self.runtime_id, worker_id.clone()),
            host_id: self.host_id.clone(),
            display_name: display.display_name.clone(),
            label: display.display_name,
            profile,
            singleton_key: display.singleton_key,
            tags: display.tags,
            workspace: InternalWorkerWorkspaceSummary {
                visibility: "backend_internal".to_string(),
                identity: "runtime_registry_worker".to_string(),
                workspace_id: detail.workspace_id.clone(),
            },
            availability: observation_availability(detail.lifecycle, &detail.observation),
            state: embedded_worker_state_label(detail.status, detail.execution_metadata_available)
                .to_string(),
            execution_reconstructed: detail.execution_reconstructed,
            last_finished_submission_request_id: detail.last_finished_submission_request_id.clone(),
            worker_state: detail.worker_state.clone(),
            last_seen_at: None,
            pinned: false,
            retention_state: "transient".to_string(),
            implementation: InternalWorkerImplementationSummary {
                kind: "embedded_worker_runtime".to_string(),
                display_hint: "backend-internal worker-runtime Worker".to_string(),
            },
            workdir_attachments: detail.workdir_attachments,
            diagnostics: embedded_worker_projection_diagnostics(
                detail.execution_metadata_available,
            ),
        }
    }
}

impl WorkspaceWorkerRuntime for EmbeddedWorkerRuntime {
    fn runtime_id(&self) -> &str {
        &self.runtime_id
    }

    fn runtime_summary(&self, limit: usize) -> InternalRuntimeSummary {
        let mut diagnostics = Vec::new();
        let summary = match self.runtime.summary() {
            Ok(summary) => summary,
            Err(err) => {
                diagnostics.push(embedded_runtime_diagnostic(&err));
                return InternalRuntimeSummary {
                    runtime_id: self.runtime_id.clone(),
                    label: "Embedded backend Runtime".to_string(),
                    kind: "embedded_worker_runtime".to_string(),
                    status: "unavailable".to_string(),
                    source: InternalRuntimeSourceSummary::embedded_worker_runtime(),
                    host_ids: Vec::new(),
                    worker_creation_available: false,
                    os: std::env::consts::OS.to_string(),
                    arch: std::env::consts::ARCH.to_string(),
                    diagnostics,
                };
            }
        };

        InternalRuntimeSummary {
            runtime_id: self.runtime_id.clone(),
            label: summary
                .display_name
                .clone()
                .unwrap_or_else(|| "Embedded backend Runtime".to_string()),
            kind: "embedded_worker_runtime".to_string(),
            status: embedded_runtime_status_label(summary.status).to_string(),
            source: InternalRuntimeSourceSummary::embedded_worker_runtime(),
            host_ids: if limit == 0 {
                Vec::new()
            } else {
                vec![self.host_id.clone()]
            },
            worker_creation_available: true,
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
            diagnostics,
        }
    }

    fn list_hosts(&self, limit: usize) -> RuntimeList<InternalHostSummary> {
        if limit == 0 {
            return RuntimeList::new(Vec::new(), Vec::new());
        }
        RuntimeList::new(
            vec![InternalHostSummary {
                runtime_id: self.runtime_id.clone(),
                host_id: self.host_id.clone(),
                label: "embedded".to_string(),
                kind: EMBEDDED_HOST_KIND.to_string(),
                status: "available".to_string(),
                observed_at: Utc::now().to_rfc3339(),
                last_seen_at: None,
                os: std::env::consts::OS.to_string(),
                arch: std::env::consts::ARCH.to_string(),
                diagnostics: vec![diagnostic(
                    "embedded_runtime_host_boundary",
                    HostDiagnosticSeverity::Info,
                    "Backend-internal host exposes only bounded runtime and worker projections"
                        .to_string(),
                )],
            }],
            Vec::new(),
        )
    }

    fn list_workers(&self, limit: usize) -> RuntimeList<InternalWorkerSummary> {
        if limit == 0 {
            return RuntimeList::new(Vec::new(), Vec::new());
        }
        match self.runtime.list_workers() {
            Ok(workers) => RuntimeList::new(
                workers
                    .into_iter()
                    .take(limit)
                    .map(|worker| self.map_worker_summary(worker))
                    .collect(),
                Vec::new(),
            ),
            Err(err) => RuntimeList::new(Vec::new(), vec![embedded_runtime_diagnostic(&err)]),
        }
    }

    fn list_stopped_workers(&self, limit: usize) -> RuntimeList<InternalWorkerSummary> {
        if limit == 0 {
            return RuntimeList::new(Vec::new(), Vec::new());
        }
        match self.runtime.list_stopped_workers() {
            Ok(workers) => RuntimeList::new(
                workers
                    .into_iter()
                    .take(limit)
                    .map(|worker| self.map_worker_summary(worker))
                    .collect(),
                Vec::new(),
            ),
            Err(err) => RuntimeList::new(Vec::new(), vec![embedded_runtime_diagnostic(&err)]),
        }
    }

    fn worker(&self, worker_id: &str) -> WorkerLookupResult {
        let Some(worker_ref) = self.worker_ref(worker_id) else {
            return WorkerLookupResult::failed(
                RuntimeControlCause::InvalidWorkerIdentifier,
                vec![diagnostic(
                    "embedded_worker_id_invalid",
                    HostDiagnosticSeverity::Warning,
                    "Worker id was empty and cannot be resolved".to_string(),
                )],
            );
        };
        match self.runtime.worker_detail(&worker_ref) {
            Ok(detail)
                if detail.worker_ref != worker_ref || detail.worker_id != worker_ref.worker_id =>
            {
                WorkerLookupResult::failed(RuntimeControlCause::InvalidResponse, vec![])
            }
            Ok(detail) => WorkerLookupResult::found(self.map_worker_detail(detail)),
            Err(error) => WorkerLookupResult::from_cause(
                embedded_control_cause(&error),
                vec![embedded_runtime_diagnostic(&error)],
            ),
        }
    }

    fn coordinate_worker_restore(
        &self,
        worker_id: &str,
        request: runtime_api::WorkerRestoreCoordinationRequest,
    ) -> Result<
        (
            Option<InternalWorkerRestoreResult>,
            Option<runtime_api::WorkerRestorePreparation>,
        ),
        RuntimeDiagnostic,
    > {
        let worker_ref = self.worker_ref(worker_id).ok_or_else(|| {
            diagnostic(
                "worker_not_found",
                HostDiagnosticSeverity::Warning,
                "Unknown Worker",
            )
        })?;
        let (result, preparation) = self
            .runtime
            .coordinate_worker_restore_operation(&worker_ref, request, None)
            .map_err(|error| embedded_runtime_diagnostic(&error))?;
        Ok((
            result.map(|result| InternalWorkerRestoreResult {
                control: result.control,
                startup: result.startup.and_then(internal_startup_transfer),
                state: result.state,
                worker: result.worker.map(|detail| self.map_worker_detail(detail)),
                diagnostics: match (result.reason_code, result.message) {
                    (Some(code), Some(message)) => {
                        vec![diagnostic(code, HostDiagnosticSeverity::Warning, message)]
                    }
                    _ => Vec::new(),
                },
            }),
            preparation,
        ))
    }

    fn restore_worker(
        &self,
        worker_id: &str,
        request: runtime_api::WorkerRestoreRequest,
    ) -> InternalWorkerRestoreResult {
        let Some(worker_ref) = self.worker_ref(worker_id) else {
            return InternalWorkerRestoreResult {
                control: None,
                startup: None,
                state: server_api::WorkerRestoreState::Rejected,
                worker: None,
                diagnostics: vec![diagnostic(
                    "embedded_worker_id_invalid",
                    HostDiagnosticSeverity::Warning,
                    "Worker id was empty and cannot be restored".to_string(),
                )],
            };
        };
        match self.runtime.restore_worker_operation(&worker_ref, request) {
            Ok(result) => {
                let diagnostics = match (result.reason_code, result.message) {
                    (Some(code), Some(message)) => {
                        vec![diagnostic(code, HostDiagnosticSeverity::Warning, message)]
                    }
                    _ => Vec::new(),
                };
                InternalWorkerRestoreResult {
                    control: result.control,
                    startup: result.startup.and_then(internal_startup_transfer),
                    state: result.state,
                    worker: result.worker.map(|detail| self.map_worker_detail(detail)),
                    diagnostics,
                }
            }
            Err(worker_runtime::error::RuntimeError::RestoreObservationConflict { .. }) => {
                InternalWorkerRestoreResult {
                    control: Some(RuntimeControlCause::RestoreObservationConflict),
                    startup: None,
                    state: server_api::WorkerRestoreState::Rejected,
                    worker: None,
                    diagnostics: vec![diagnostic(
                        "restore_observation_conflict",
                        HostDiagnosticSeverity::Warning,
                        "Restore observation changed; refresh before a new intent".to_string(),
                    )],
                }
            }
            Err(err) => InternalWorkerRestoreResult {
                control: Some(err.control_cause()),
                startup: embedded_runtime_diagnostic(&err).startup,
                state: server_api::WorkerRestoreState::ReconciliationRequired,
                worker: None,
                diagnostics: vec![embedded_runtime_diagnostic(&err)],
            },
        }
    }

    fn replace_worker_workspace_api(
        &self,
        worker_id: &str,
        workspace_api: WorkspaceApiRef,
    ) -> WorkerWorkspaceApiResult {
        let Some(worker_ref) = self.worker_ref(worker_id) else {
            return WorkerWorkspaceApiResult {
                state: InternalWorkerOperationState::Rejected,
                worker: None,
                diagnostics: vec![diagnostic(
                    "embedded_worker_id_invalid",
                    HostDiagnosticSeverity::Warning,
                    "Worker id was empty and cannot receive Workspace access".to_string(),
                )],
            };
        };
        match self
            .runtime
            .replace_worker_workspace_api(&worker_ref, workspace_api)
        {
            Ok(detail) => WorkerWorkspaceApiResult {
                state: InternalWorkerOperationState::Accepted,
                worker: Some(self.map_worker_detail(detail)),
                diagnostics: Vec::new(),
            },
            Err(err) => WorkerWorkspaceApiResult {
                state: InternalWorkerOperationState::Rejected,
                worker: None,
                diagnostics: vec![embedded_runtime_diagnostic(&err)],
            },
        }
    }

    fn replace_worker_workdir_attachments(
        &self,
        worker_id: &str,
        attachments: Vec<LogicalWorkdirAttachment>,
    ) -> RuntimeOperationResponse {
        let Some(worker_ref) = self.worker_ref(worker_id) else {
            return RuntimeOperationResponse::attachment_failure(
                Some(RuntimeControlCause::InvalidWorkerIdentifier),
                diagnostic(
                    "embedded_worker_id_invalid",
                    HostDiagnosticSeverity::Warning,
                    "Worker id was empty and cannot change Workdir attachments".to_string(),
                ),
            );
        };
        match self
            .runtime
            .replace_worker_workdir_attachments(&worker_ref, attachments)
        {
            Ok(detail) => RuntimeOperationResponse {
                status: RuntimeOperationStatus::Accepted,
                cause: None,
                worker: Some(self.map_worker_detail(detail)),
                diagnostics: Vec::new(),
            },
            Err(err) => RuntimeOperationResponse::attachment_failure(
                Some(err.control_cause()),
                embedded_runtime_diagnostic(&err),
            ),
        }
    }

    fn observe_worker_workdir_attachments(
        &self,
        worker_id: &str,
        attachments: Vec<LogicalWorkdirAttachment>,
    ) -> RuntimeAttachmentObservation {
        let Some(worker_ref) = self.worker_ref(worker_id) else {
            return RuntimeAttachmentObservation {
                result: None,
                current_generation: None,
                cause: Some(RuntimeControlCause::InvalidWorkerIdentifier),
            };
        };
        match self
            .runtime
            .observe_worker_workdir_attachments_state_scoped(
                &RuntimeWorkspaceScope::new(&self.workspace_id, "embedded-backend"),
                &worker_ref,
                attachments,
            ) {
            Ok(result) => RuntimeAttachmentObservation {
                result: Some(result.result),
                current_generation: result.current_generation,
                cause: None,
            },
            Err(error) => RuntimeAttachmentObservation {
                result: None,
                current_generation: None,
                cause: Some(error.control_cause()),
            },
        }
    }

    fn observe_managed_worker_workdir_attachments(
        &self,
        worker_id: &str,
        attachments: Vec<LogicalWorkdirAttachment>,
    ) -> RuntimeAttachmentObservation {
        let Some(worker_ref) = self.worker_ref(worker_id) else {
            return RuntimeAttachmentObservation {
                result: None,
                current_generation: None,
                cause: Some(RuntimeControlCause::InvalidWorkerIdentifier),
            };
        };
        match self
            .runtime
            .observe_managed_worker_workdir_attachments_scoped(
                &RuntimeWorkspaceScope::new(&self.workspace_id, "embedded-backend"),
                &worker_ref,
                attachments,
            ) {
            Ok(result) => RuntimeAttachmentObservation {
                result: Some(result.result),
                current_generation: result.current_generation,
                cause: None,
            },
            Err(error) => RuntimeAttachmentObservation {
                result: None,
                current_generation: None,
                cause: Some(error.control_cause()),
            },
        }
    }

    fn observe_worker_workdir_route(
        &self,
        worker_id: &str,
        request: runtime_api::WorkerWorkdirRouteObservationRequest,
    ) -> RuntimeWorkerRouteObservation {
        let Some(worker_ref) = self.worker_ref(worker_id) else {
            return RuntimeWorkerRouteObservation {
                observation: None,
                cause: Some(RuntimeControlCause::InvalidWorkerIdentifier),
            };
        };
        match self.runtime.observe_worker_workdir_route_scoped(
            &RuntimeWorkspaceScope::new(&self.workspace_id, "embedded-backend"),
            &worker_ref,
            &request.alias,
        ) {
            Ok(observation) => RuntimeWorkerRouteObservation {
                observation: Some(observation),
                cause: None,
            },
            Err(error) => RuntimeWorkerRouteObservation {
                observation: None,
                cause: Some(error.control_cause()),
            },
        }
    }

    fn reserve_worker_workdir_change(
        &self,
        worker_id: &str,
        reservation: runtime_api::WorkerWorkdirRouteReservationRequest,
    ) -> RuntimeOperationResponse {
        let Some(worker_ref) = self.worker_ref(worker_id) else {
            return RuntimeAttachmentOperationResponse::failure(Some(
                RuntimeControlCause::InvalidWorkerIdentifier,
            ))
            .response;
        };
        match self.runtime.reserve_source_bound_workdir_change_scoped(
            &RuntimeWorkspaceScope::new(&self.workspace_id, "embedded-backend"),
            &worker_ref,
            reservation.clone(),
        ) {
            Ok(reserved) => route_reservation_response(worker_id, &reservation, reserved),
            Err(error) => uncertain_reservation(error.control_cause()),
        }
    }

    fn apply_worker_workdir_attachments_operation(
        &self,
        worker_id: &str,
        request: runtime_api::WorkerWorkdirAttachmentsOperationRequest,
    ) -> RuntimeAttachmentOperationResponse {
        let Some(worker_ref) = self.worker_ref(worker_id) else {
            return RuntimeAttachmentOperationResponse::failure(Some(
                RuntimeControlCause::InvalidWorkerIdentifier,
            ));
        };
        match self
            .runtime
            .apply_worker_workdir_attachments_operation_scoped(
                &RuntimeWorkspaceScope::new(&self.workspace_id, "embedded-backend"),
                &worker_ref,
                request.clone(),
            ) {
            Ok(receipt) => {
                RuntimeAttachmentOperationResponse::received(worker_id, &request, receipt)
            }
            Err(error) => RuntimeAttachmentOperationResponse::failure(Some(error.control_cause())),
        }
    }

    fn apply_reserved_worker_workdir_change(
        &self,
        worker_id: &str,
        request: runtime_api::WorkerWorkdirAttachmentsOperationRequest,
    ) -> RuntimeAttachmentOperationResponse {
        let Some(worker_ref) = self.worker_ref(worker_id) else {
            return RuntimeAttachmentOperationResponse::failure(Some(
                RuntimeControlCause::InvalidWorkerIdentifier,
            ));
        };
        match self.runtime.apply_reserved_worker_workdir_change_scoped(
            &RuntimeWorkspaceScope::new(&self.workspace_id, "embedded-backend"),
            &worker_ref,
            request.clone(),
        ) {
            Ok(receipt) => {
                RuntimeAttachmentOperationResponse::received(worker_id, &request, receipt)
            }
            Err(error) => RuntimeAttachmentOperationResponse::failure(Some(error.control_cause())),
        }
    }

    fn settle_reserved_worker_workdir_change(
        &self,
        worker_id: &str,
        request: runtime_api::WorkerWorkdirRouteSettlementRequest,
    ) -> RuntimeOperationResponse {
        let Some(worker_ref) = self.worker_ref(worker_id) else {
            return RuntimeAttachmentOperationResponse::failure(Some(
                RuntimeControlCause::InvalidWorkerIdentifier,
            ))
            .response;
        };
        match self.runtime.settle_worker_workdir_change_scoped(
            &RuntimeWorkspaceScope::new(&self.workspace_id, "embedded-backend"),
            &worker_ref,
            request.clone(),
        ) {
            Ok(()) => workdir_change_settled_response(
                worker_id,
                &request,
                runtime_api::WorkerWorkdirChangeSettled {
                    worker_ref: runtime_api::WorkerRef {
                        worker_id: worker_ref.worker_id,
                    },
                    request: request.clone(),
                },
            ),
            Err(error) => {
                RuntimeAttachmentOperationResponse::failure(Some(error.control_cause())).response
            }
        }
    }

    fn observe_worker_workdir_attachments_operation(
        &self,
        worker_id: &str,
        request: runtime_api::WorkerWorkdirAttachmentsOperationRequest,
    ) -> RuntimeAttachmentOperationObservation {
        let Some(worker_ref) = self.worker_ref(worker_id) else {
            return RuntimeAttachmentOperationObservation {
                observation: None,
                cause: Some(RuntimeControlCause::InvalidWorkerIdentifier),
            };
        };
        match self
            .runtime
            .observe_worker_workdir_attachments_operation_scoped(
                &RuntimeWorkspaceScope::new(&self.workspace_id, "embedded-backend"),
                &worker_ref,
                request.clone(),
            ) {
            Ok(observation) => {
                RuntimeAttachmentOperationObservation::received(worker_id, &request, observation)
            }
            Err(error) => RuntimeAttachmentOperationObservation {
                observation: None,
                cause: Some(error.control_cause()),
            },
        }
    }

    fn filesystem_capacity<'a>(
        &'a self,
        id: &'a str,
        request: workdir::FilesystemCapacityRequest,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<workdir::FilesystemCapacityResult, WorkdirError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            self.runtime
                .working_directory_filesystem_capacity_scoped(
                    &RuntimeWorkspaceScope::new(&self.workspace_id, "embedded-backend"),
                    id,
                    request,
                )
                .await
        })
    }

    fn create_working_directory(
        &self,
        _request: WorkingDirectoryRequest,
    ) -> RuntimeWorkingDirectoryResult {
        RuntimeWorkingDirectoryResult {
            state: InternalWorkerOperationState::Rejected,
            working_directory: None,
            diagnostics: vec![embedded_workdir_unsupported_diagnostic(Some(
                workdir::management_failure::WorkdirManagementOperation::Create,
            ))],
        }
    }

    fn observe_repository_ref(
        &self,
        request: RepositoryRefObservationRequest,
    ) -> std::result::Result<RepositoryRefObservation, Error> {
        self.runtime
            .observe_repository_ref(request)
            .map_err(|error| match error {
                worker_runtime::error::RuntimeError::WorkingDirectory(diagnostic) => {
                    Error::RuntimeOperationFailed {
                        runtime_id: self.runtime_id.clone(),
                        code: diagnostic.code,
                        message: diagnostic.message,
                    }
                }
                error => Error::RuntimeOperationFailed {
                    runtime_id: self.runtime_id.clone(),
                    code: "repository_ref_provider_unavailable".to_string(),
                    message: error.to_string(),
                },
            })
    }

    fn publish_repository_source(
        &self,
        request: RepositoryPublicationRequest,
    ) -> Result<RepositoryPublicationResult, PublicationDispatchError> {
        validate_repository_publication_workspace(&request, &self.workspace_id)?;
        self.runtime
            .publish_repository_source(request)
            .map_err(|_| PublicationDispatchError::ResponseUnavailable)
    }

    fn list_working_directories(&self) -> RuntimeList<WorkingDirectoryStatus> {
        RuntimeList::new(Vec::new(), Vec::new())
    }

    fn working_directory(&self, _working_directory_id: &str) -> RuntimeWorkingDirectoryResult {
        RuntimeWorkingDirectoryResult {
            state: InternalWorkerOperationState::Rejected,
            working_directory: None,
            diagnostics: vec![embedded_workdir_unsupported_diagnostic(Some(
                workdir::management_failure::WorkdirManagementOperation::Detail,
            ))],
        }
    }

    fn cleanup_working_directory(
        &self,
        _working_directory_id: &str,
        _discard_partial: bool,
    ) -> RuntimeWorkingDirectoryResult {
        RuntimeWorkingDirectoryResult {
            state: InternalWorkerOperationState::Rejected,
            working_directory: None,
            diagnostics: vec![embedded_workdir_unsupported_diagnostic(Some(
                workdir::management_failure::WorkdirManagementOperation::Cleanup,
            ))],
        }
    }

    fn spawn_worker(
        &self,
        binding: WorkerCreateBinding,
        request: WorkerSpawnRequest,
    ) -> WorkerSpawnResult {
        let mut diagnostics = Vec::new();
        if !request.resolved_workdir_attachment_requests.is_empty()
            || !request.resolved_workdir_attachments.is_empty()
        {
            diagnostics.push(embedded_workdir_unsupported_diagnostic(None));
            return WorkerSpawnResult {
                failure: None,
                state: InternalWorkerOperationState::Rejected,
                worker: None,
                acceptance_evidence: Vec::new(),
                diagnostics,
            };
        }
        if matches!(
            request.acceptance,
            WorkerSpawnAcceptanceRequirement::SocketReady
        ) {
            diagnostics.push(diagnostic(
                "embedded_runtime_no_socket",
                HostDiagnosticSeverity::Warning,
                "Embedded backend Runtime is transportless; use run_accepted/create acceptance for backend-internal Workers".to_string(),
            ));
            return WorkerSpawnResult {
                failure: None,
                state: InternalWorkerOperationState::Rejected,
                worker: None,
                acceptance_evidence: Vec::new(),
                diagnostics,
            };
        }
        if matches!(request.acceptance, WorkerSpawnAcceptanceRequirement::RunAccepted { expected_segments } if expected_segments > 0)
        {
            diagnostics.push(diagnostic(
                "embedded_runtime_acceptance_projection",
                HostDiagnosticSeverity::Info,
                "Embedded Runtime accepts creation through a runtime execution backend; provider segment counts are observed after execution, not faked at create time".to_string(),
            ));
        }

        let profile = request.profile.clone();
        let profile_source = match profile_source_archive_source(&request, &profile) {
            Ok(source) => source,
            Err(error) => {
                diagnostics.push(diagnostic(
                    "embedded_profile_source_archive_invalid",
                    HostDiagnosticSeverity::Error,
                    error,
                ));
                return WorkerSpawnResult {
                    failure: None,
                    state: InternalWorkerOperationState::Rejected,
                    worker: None,
                    acceptance_evidence: Vec::new(),
                    diagnostics,
                };
            }
        };
        let workspace_api = match required_worker_workspace_api(&request) {
            Ok(workspace_api) => workspace_api,
            Err(diagnostic) => {
                diagnostics.push(diagnostic);
                return WorkerSpawnResult {
                    failure: None,
                    state: InternalWorkerOperationState::Rejected,
                    worker: None,
                    acceptance_evidence: Vec::new(),
                    diagnostics,
                };
            }
        };
        let workspace_id = workspace_api.workspace_id.clone();
        let config_bundle = spawn_config_bundle_ref(&request);
        let create_request = runtime_create_worker_request(
            binding,
            &request,
            profile_source,
            workspace_api,
            config_bundle,
        );
        let workspace_scope = RuntimeWorkspaceScope::new(workspace_id, "embedded-backend");
        match self
            .runtime
            .create_worker_scoped(&workspace_scope, create_request)
        {
            Ok(detail) => WorkerSpawnResult {
                failure: None,
                state: InternalWorkerOperationState::Accepted,
                worker: Some(self.map_worker_detail(detail)),
                acceptance_evidence: vec![
                    WorkerSpawnAcceptanceEvidence {
                        kind: "embedded_runtime_worker_created".to_string(),
                        detail:
                            "worker-runtime catalog accepted a backend-internal tools-less Worker"
                                .to_string(),
                    },
                    WorkerSpawnAcceptanceEvidence {
                        kind: "embedded_runtime_backend_internal_projection".to_string(),
                        detail: "only runtime_id plus worker_id backend projections were exposed"
                            .to_string(),
                    },
                ],
                diagnostics,
            },
            Err(err) => {
                let failure = err.create_failure();
                diagnostics.push(embedded_runtime_diagnostic(&err));
                let state = failure.as_ref().map_or(
                    InternalWorkerOperationState::Rejected,
                    startup_failure_operation_state,
                );
                WorkerSpawnResult {
                    failure,
                    state,
                    worker: None,
                    acceptance_evidence: Vec::new(),
                    diagnostics,
                }
            }
        }
    }

    fn observe_workspace_prompt_projection(
        &self,
        projection: worker::WorkspacePromptProjection,
    ) -> Result<(), RuntimeControlCause> {
        self.runtime
            .observe_workspace_prompt_projection(projection)
            .map_err(|error| error.control_cause())
    }

    fn sync_config_bundle(&self, bundle: ConfigBundle) -> ConfigBundleSyncResult {
        match self.runtime.store_config_bundle(bundle) {
            Ok(availability) => ConfigBundleSyncResult {
                state: InternalWorkerOperationState::Accepted,
                availability: Some(availability),
                diagnostics: Vec::new(),
            },
            Err(error) => ConfigBundleSyncResult {
                state: InternalWorkerOperationState::Rejected,
                availability: None,
                diagnostics: vec![embedded_runtime_diagnostic(&error)],
            },
        }
    }

    fn check_config_bundle(&self, reference: ConfigBundleRef) -> ConfigBundleCheckResult {
        match self.runtime.check_config_bundle(&reference) {
            Ok(availability) => ConfigBundleCheckResult {
                state: InternalWorkerOperationState::Accepted,
                availability: Some(availability),
                diagnostics: Vec::new(),
            },
            Err(error) => ConfigBundleCheckResult {
                state: InternalWorkerOperationState::Rejected,
                availability: None,
                diagnostics: vec![embedded_runtime_diagnostic(&error)],
            },
        }
    }

    fn list_config_bundles(&self) -> ConfigBundleListResult {
        match self.runtime.list_config_bundles() {
            Ok(bundles) => ConfigBundleListResult {
                bundles,
                diagnostics: Vec::new(),
            },
            Err(error) => ConfigBundleListResult {
                bundles: Vec::new(),
                diagnostics: vec![embedded_runtime_diagnostic(&error)],
            },
        }
    }

    fn coordinate_worker_stop(
        &self,
        worker_id: &str,
        request: WorkerLifecycleRequest,
    ) -> Result<runtime_api::WorkerStopOutcome, RuntimeDiagnostic> {
        let worker_ref = self.worker_ref(worker_id).ok_or_else(|| {
            diagnostic(
                "embedded_worker_id_invalid",
                HostDiagnosticSeverity::Error,
                "Worker ID could not be resolved",
            )
        })?;
        let outcome = self
            .runtime
            .coordinate_worker_stop(
                &worker_ref,
                runtime_api::WorkerLifecycleRequest {
                    reason: request.reason,
                    stop_intent: request.stop_intent,
                },
            )
            .map_err(|error| embedded_runtime_diagnostic(&error))?;
        runtime_contract_convert(outcome)
    }

    fn worker_stop_outcome(
        &self,
        worker_id: &str,
        request: WorkerLifecycleRequest,
    ) -> Result<runtime_api::WorkerStopOutcome, RuntimeDiagnostic> {
        let worker_ref = self.worker_ref(worker_id).ok_or_else(|| {
            diagnostic(
                "embedded_worker_id_invalid",
                HostDiagnosticSeverity::Error,
                "Worker ID could not be resolved",
            )
        })?;
        let outcome = self
            .runtime
            .worker_stop_outcome(
                &worker_ref,
                runtime_api::WorkerLifecycleRequest {
                    reason: request.reason,
                    stop_intent: request.stop_intent,
                },
            )
            .map_err(|error| embedded_runtime_diagnostic(&error))?;
        runtime_contract_convert(outcome)
    }

    fn stop_worker(
        &self,
        worker_id: &str,
        request: WorkerLifecycleRequest,
    ) -> WorkerLifecycleResult {
        if !self.execution_enabled {
            return embedded_lifecycle_rejected(
                &self.runtime_id,
                worker_id,
                diagnostic(
                    "embedded_worker_execution_unavailable",
                    HostDiagnosticSeverity::Info,
                    format!("worker stop for '{worker_id}' requires an embedded execution backend"),
                ),
            );
        }
        let Some(worker_ref) = self.worker_ref(worker_id) else {
            return embedded_lifecycle_rejected(
                &self.runtime_id,
                worker_id,
                diagnostic(
                    "embedded_worker_id_invalid",
                    HostDiagnosticSeverity::Warning,
                    "Worker id was empty and cannot be resolved".to_string(),
                ),
            );
        };
        match self.runtime.stop_worker_request(
            &worker_ref,
            runtime_api::WorkerLifecycleRequest {
                reason: request.reason,
                stop_intent: request.stop_intent,
            },
        ) {
            Ok(response) => WorkerLifecycleResult {
                command: response.command,
                cleanup_failures: Vec::new(),
                replayed: response.replayed,
                state: InternalWorkerOperationState::Accepted,
                worker: RuntimeWorkerRef::new(self.runtime_id.clone(), worker_id.to_string()),
                diagnostics: Vec::new(),
            },
            Err(error) => embedded_lifecycle_rejected(
                &self.runtime_id,
                worker_id,
                embedded_runtime_diagnostic(&error),
            ),
        }
    }

    fn cancel_worker_operation(
        &self,
        worker_id: &str,
        request: runtime_api::WorkerCancelRequest,
    ) -> Result<runtime_api::WorkerCancelResult, RuntimeDiagnostic> {
        let worker_ref = self.worker_ref(worker_id).ok_or_else(|| {
            let mut result = diagnostic(
                "invalid_worker_identifier",
                HostDiagnosticSeverity::Warning,
                RuntimeControlCause::InvalidWorkerIdentifier.explanation(),
            );
            result.control = Some(RuntimeControlCause::InvalidWorkerIdentifier);
            result
        })?;
        self.runtime
            .cancel_worker_operation(&worker_ref, request)
            .map_err(|error| embedded_runtime_diagnostic(&error))
    }

    fn worker_cancel_outcome(
        &self,
        worker_id: &str,
        request: runtime_api::WorkerCancelRequest,
    ) -> Result<runtime_api::WorkerCancelResult, RuntimeDiagnostic> {
        let worker_ref = self.worker_ref(worker_id).ok_or_else(|| {
            let mut result = diagnostic(
                "invalid_worker_identifier",
                HostDiagnosticSeverity::Warning,
                RuntimeControlCause::InvalidWorkerIdentifier.explanation(),
            );
            result.control = Some(RuntimeControlCause::InvalidWorkerIdentifier);
            result
        })?;
        self.runtime
            .worker_cancel_outcome(&worker_ref, request)
            .map_err(|error| embedded_runtime_diagnostic(&error))
    }

    fn cancel_worker(
        &self,
        worker_id: &str,
        request: WorkerLifecycleRequest,
    ) -> WorkerLifecycleResult {
        if !self.execution_enabled {
            return embedded_lifecycle_rejected(
                &self.runtime_id,
                worker_id,
                diagnostic(
                    "embedded_worker_execution_unavailable",
                    HostDiagnosticSeverity::Info,
                    format!(
                        "worker cancel for '{worker_id}' requires an embedded execution backend"
                    ),
                ),
            );
        }
        let Some(worker_ref) = self.worker_ref(worker_id) else {
            return embedded_lifecycle_rejected(
                &self.runtime_id,
                worker_id,
                diagnostic(
                    "embedded_worker_id_invalid",
                    HostDiagnosticSeverity::Warning,
                    "Worker id was empty and cannot be resolved".to_string(),
                ),
            );
        };
        match self.runtime.cancel_worker(&worker_ref, request.reason) {
            Ok(response) => WorkerLifecycleResult {
                command: response.command,
                cleanup_failures: Vec::new(),
                replayed: false,
                state: InternalWorkerOperationState::Accepted,
                worker: RuntimeWorkerRef::new(self.runtime_id.clone(), worker_id.to_string()),
                diagnostics: Vec::new(),
            },
            Err(error) => embedded_lifecycle_rejected(
                &self.runtime_id,
                worker_id,
                embedded_runtime_diagnostic(&error),
            ),
        }
    }

    fn delete_worker(&self, worker_id: &str) -> WorkerDeleteResult {
        let Some(worker_ref) = self.worker_ref(worker_id) else {
            return WorkerDeleteResult {
                state: InternalWorkerOperationState::Rejected,
                worker: RuntimeWorkerRef::new(self.runtime_id.clone(), worker_id.to_string()),
                deleted: false,
                diagnostics: vec![diagnostic(
                    "embedded_worker_id_invalid",
                    HostDiagnosticSeverity::Warning,
                    "Worker id was empty and cannot be resolved".to_string(),
                )],
            };
        };
        match self.runtime.delete_worker(&worker_ref) {
            Ok(result) => WorkerDeleteResult {
                state: InternalWorkerOperationState::Accepted,
                worker: RuntimeWorkerRef::new(
                    self.runtime_id.clone(),
                    result.worker_id.to_string(),
                ),
                deleted: result.deleted,
                diagnostics: Vec::new(),
            },
            Err(error) => WorkerDeleteResult {
                state: InternalWorkerOperationState::Rejected,
                worker: RuntimeWorkerRef::new(self.runtime_id.clone(), worker_id.to_string()),
                deleted: false,
                diagnostics: vec![embedded_runtime_diagnostic(&error)],
            },
        }
    }

    fn worker_retention_inventory(
        &self,
        worker_id: &str,
    ) -> Result<WorkerRetentionInventory, String> {
        let worker_ref = self
            .worker_ref(worker_id)
            .ok_or_else(|| format!("invalid embedded Worker id '{worker_id}'"))?;
        self.runtime
            .worker_retention_inventory(&self.workspace_id, &worker_ref)
            .map_err(|error| error.to_string())
    }

    fn execute_worker_retention(
        &self,
        request: WorkerRetentionExecutionRequest,
    ) -> Result<WorkerRetentionExecutionResult, String> {
        if request.workspace_id != self.workspace_id {
            return Err("retention request Workspace does not match embedded Runtime".to_string());
        }
        self.runtime
            .execute_worker_retention(&request)
            .map_err(|error| error.to_string())
    }

    fn reconcile_completed_worker_retention(
        &self,
        request: WorkerRetentionExecutionRequest,
    ) -> Result<Option<WorkerRetentionExecutionResult>, RuntimeDiagnostic> {
        if request.workspace_id != self.workspace_id || request.source_runtime_id != self.runtime_id
        {
            return Err(diagnostic(
                "worker_removal_target_mismatch",
                HostDiagnosticSeverity::Error,
                "removal request does not match embedded Runtime/Workspace",
            ));
        }
        let scope = RuntimeWorkspaceScope::new(&self.workspace_id, "embedded-backend");
        self.runtime
            .reconcile_completed_worker_retention_scoped(&scope, &request)
            .map_err(|error| embedded_runtime_diagnostic(&error))
    }

    fn freeze_worker_removal(
        &self,
        request: WorkerRetentionExecutionRequest,
        query: runtime_api::WorkerRemovalFreezeQuery,
    ) -> Result<runtime_api::WorkerRemovalFreezeConfirmation, RuntimeDiagnostic> {
        if request.workspace_id != self.workspace_id || request.source_runtime_id != self.runtime_id
        {
            return Err(diagnostic(
                "worker_removal_target_mismatch",
                HostDiagnosticSeverity::Error,
                "removal request does not match embedded Runtime/Workspace",
            ));
        }
        let scope = RuntimeWorkspaceScope::new(&self.workspace_id, "embedded-backend");
        self.runtime
            .confirm_worker_removal_scoped(&scope, &request, query)
            .map_err(|error| embedded_runtime_diagnostic(&error))
    }

    fn capture_subject_release_session(
        &self,
        worker_id: &str,
        request: runtime_api::SubjectReleaseSessionCaptureRequest,
    ) -> Result<session_store::capture::RecordingCaptureSlice, RuntimeDiagnostic> {
        if request.workspace_id != self.workspace_id {
            return Err(diagnostic(
                "subject_release_target_mismatch",
                HostDiagnosticSeverity::Error,
                "release capture Workspace does not match embedded Runtime",
            ));
        }
        let worker_id = EmbeddedWorkerId::parse(worker_id).ok_or_else(|| {
            diagnostic(
                "embedded_worker_id_invalid",
                HostDiagnosticSeverity::Error,
                "invalid Worker identity for release capture",
            )
        })?;
        let scope = RuntimeWorkspaceScope::new(&self.workspace_id, "embedded-backend");
        self.runtime
            .capture_subject_release_session_scoped(&scope, worker_id, &request)
            .map_err(|error| embedded_runtime_diagnostic(&error))
    }

    fn worker_session(
        &self,
        workspace_id: &str,
        worker_ref: &EmbeddedWorkerRef,
    ) -> Result<runtime_api::WorkerSessionAvailability, String> {
        let scope = RuntimeWorkspaceScope::new(workspace_id, "embedded-backend");
        self.runtime
            .worker_session_scoped(&scope, worker_ref)
            .map_err(|error| error.to_string())
    }

    fn worker_session_history(
        &self,
        workspace_id: &str,
        worker_ref: &EmbeddedWorkerRef,
        cursor: Option<String>,
        limit: Option<usize>,
    ) -> Result<runtime_api::WorkerSessionHistoryAvailability, HistoryFailure> {
        let scope = RuntimeWorkspaceScope::new(workspace_id, "embedded-backend");
        self.runtime
            .worker_session_history_scoped(&scope, worker_ref, cursor, limit)
            .map_err(HistoryFailure::embedded)
    }

    fn worker_session_attachment(
        &self,
        workspace_id: &str,
        worker_ref: &EmbeddedWorkerRef,
        session_id: &str,
        attachment_id: &str,
    ) -> Result<RuntimeSessionAttachment, RuntimeRegistryError> {
        let scope = RuntimeWorkspaceScope::new(workspace_id, "embedded-backend");
        self.runtime
            .worker_session_attachment_scoped(
                &scope,
                worker_ref,
                session_id.to_string(),
                attachment_id.to_string(),
            )
            .map(|attachment| RuntimeSessionAttachment {
                media_type: attachment.media_type,
                data: attachment.data,
            })
            .map_err(|error| RuntimeRegistryError::RuntimeOperationFailed {
                runtime_id: self.runtime_id.clone(),
                code: match error {
                    session_store::RetainedAttachmentReadError::RetentionMissing
                    | session_store::RetainedAttachmentReadError::ActivePointerMissing => {
                        "session_attachment_expired"
                    }
                    session_store::RetainedAttachmentReadError::SessionMismatch
                    | session_store::RetainedAttachmentReadError::NotFound => {
                        "session_attachment_not_found"
                    }
                    session_store::RetainedAttachmentReadError::ResourceLimit => {
                        "session_attachment_too_large"
                    }
                    _ => "session_attachment_unavailable",
                }
                .to_string(),
                message: error.to_string(),
            })
    }

    fn subject_delete_worker(
        &self,
        request: runtime_api::SubjectDeleteWorkerRequest,
    ) -> Result<runtime_api::SubjectDeleteWorkerResponse, String> {
        if request.workspace_id != self.workspace_id {
            return Err("Subject deletion Workspace mismatch".into());
        }
        let scope = RuntimeWorkspaceScope::new(&request.workspace_id, "embedded-backend");
        self.runtime
            .subject_delete_worker_scoped(&scope, request)
            .map_err(|e| e.to_string())
    }

    fn purge_subject_job_removal(
        &self,
        request: runtime_api::SubjectJobRemovalPurgeRequest,
    ) -> Result<runtime_api::SubjectJobRemovalPurgeResponse, String> {
        if request.deletion.workspace_id != self.workspace_id {
            return Err("Subject Job removal erasure Workspace mismatch".into());
        }
        let scope = RuntimeWorkspaceScope::new(&request.deletion.workspace_id, "embedded-backend");
        self.runtime
            .purge_subject_job_removal_scoped(&scope, request)
            .map_err(|e| e.to_string())
    }

    fn recover_subject_create(
        &self,
        request: runtime_api::SubjectCreateRecoveryRequest,
    ) -> Result<runtime_api::SubjectCreateRecoveryResponse, String> {
        if request.workspace_id != self.workspace_id {
            return Err("Subject create recovery Workspace mismatch".into());
        }
        let scope = RuntimeWorkspaceScope::new(&request.workspace_id, "embedded-backend");
        self.runtime
            .recover_subject_create_scoped(&scope, request)
            .map_err(|e| e.to_string())
    }

    fn subject_release(
        &self,
        request: runtime_api::SubjectReleaseRequest,
    ) -> Result<runtime_api::SubjectReleaseResponse, String> {
        if request.workspace_id != self.workspace_id {
            return Err("Subject release Workspace mismatch".into());
        }
        let scope = RuntimeWorkspaceScope::new(&request.workspace_id, "embedded-backend");
        self.runtime
            .subject_release_scoped(&scope, request)
            .map_err(|e| e.to_string())
    }

    fn session_material_pin(
        &self,
        request: runtime_api::SessionMaterialPinRequest,
    ) -> Result<runtime_api::SessionMaterialPinResponse, String> {
        if request.workspace_id != self.workspace_id {
            return Err("Session pin Workspace mismatch".into());
        }
        let scope = RuntimeWorkspaceScope::new(&request.workspace_id, "embedded-backend");
        let pin = session_store::retention::SessionRetentionPin(
            uuid::Uuid::parse_str(&request.pin_id).map_err(|e| e.to_string())?,
        );
        self.runtime
            .pin_session_public_source_scoped(
                &scope,
                &request.source,
                &request.expected_session_id,
                pin,
            )
            .map_err(|e| e.to_string())?;
        Ok(runtime_api::SessionMaterialPinResponse {
            session_id: request.expected_session_id,
            pin_id: request.pin_id,
        })
    }
    fn session_material_release(
        &self,
        request: runtime_api::SessionMaterialPinRequest,
    ) -> Result<runtime_api::SessionMaterialPinResponse, String> {
        if request.workspace_id != self.workspace_id {
            return Err("Session release Workspace mismatch".into());
        }
        let scope = RuntimeWorkspaceScope::new(&request.workspace_id, "embedded-backend");
        let pin = session_store::retention::SessionRetentionPin(
            uuid::Uuid::parse_str(&request.pin_id).map_err(|e| e.to_string())?,
        );
        self.runtime
            .release_session_public_source_pin_scoped(
                &scope,
                &request.source,
                &request.expected_session_id,
                pin,
            )
            .map_err(|e| e.to_string())?;
        Ok(runtime_api::SessionMaterialPinResponse {
            session_id: request.expected_session_id,
            pin_id: request.pin_id,
        })
    }

    fn session_material_erase(
        &self,
        request: runtime_api::SessionMaterialEraseRequest,
    ) -> Result<runtime_api::SessionMaterialEraseResponse, String> {
        if request.workspace_id != self.workspace_id {
            return Err("Session erase Workspace mismatch".into());
        }
        let scope = RuntimeWorkspaceScope::new(&request.workspace_id, "embedded-backend");
        self.runtime
            .delete_session_public_source_scoped(
                &scope,
                &request.source,
                &request.expected_session_id,
                session_store::retention::SessionDeletionIntent::ErasePermanently,
            )
            .map_err(|e| e.to_string())?;
        Ok(runtime_api::SessionMaterialEraseResponse {
            session_id: request.expected_session_id,
        })
    }

    fn session_recording_capture(
        &self,
        request: runtime_api::SessionRecordingCaptureRequest,
    ) -> Result<runtime_api::SessionRecordingCaptureAvailability, String> {
        if request.workspace_id != self.workspace_id {
            return Err("recording capture Workspace mismatch".into());
        }
        let scope = RuntimeWorkspaceScope::new(&request.workspace_id, "embedded-backend");
        Ok(self
            .runtime
            .session_recording_capture_scoped(&scope, &request))
    }

    fn worker_activity(
        &self,
        request: runtime_api::WorkerActivityRequest,
    ) -> Result<runtime_api::WorkerActivityResponse, RuntimeControlCause> {
        if request.workspace_id != self.workspace_id {
            return Err(RuntimeControlCause::WorkspaceBindingMismatch);
        }
        let scope = RuntimeWorkspaceScope::new(&request.workspace_id, "embedded-backend");
        self.runtime
            .worker_activity_scoped(&scope, &request)
            .map_err(|error| embedded_control_cause(&error))
    }
    fn session_material_catalog(
        &self,
        request: runtime_api::SessionMaterialCatalogRequest,
    ) -> Result<runtime_api::SessionMaterialCatalogAvailability, String> {
        if request.workspace_id != self.workspace_id {
            return Err("canonical public material Workspace mismatch".into());
        }
        let scope = RuntimeWorkspaceScope::new(&request.workspace_id, "embedded-backend");
        Ok(self
            .runtime
            .session_material_catalog_scoped(&scope, &request))
    }
    fn session_material_read(
        &self,
        request: runtime_api::SessionMaterialReadRequest,
    ) -> Result<runtime_api::SessionMaterialReadAvailability, String> {
        if request.workspace_id != self.workspace_id {
            return Err("canonical public material Workspace mismatch".into());
        }
        let scope = RuntimeWorkspaceScope::new(&request.workspace_id, "embedded-backend");
        Ok(self.runtime.session_material_read_scoped(&scope, &request))
    }

    fn session_public_search(
        &self,
        request: runtime_api::SessionPublicSearchRequest,
    ) -> Result<runtime_api::SessionPublicSearchAvailability, String> {
        if request.workspace_id != self.workspace_id {
            return Err(
                "Session public search Workspace does not match embedded Runtime".to_string(),
            );
        }
        let scope = RuntimeWorkspaceScope::new(&request.workspace_id, "embedded-backend");
        self.runtime
            .session_public_search_scoped(&scope, &request)
            .map_err(|error| error.to_string())
    }

    fn session_public_read(
        &self,
        request: runtime_api::SessionPublicReadRequest,
    ) -> Result<runtime_api::SessionPublicReadAvailability, String> {
        if request.workspace_id != self.workspace_id {
            return Err(
                "Session public read Workspace does not match embedded Runtime".to_string(),
            );
        }
        let scope = RuntimeWorkspaceScope::new(&request.workspace_id, "embedded-backend");
        self.runtime
            .session_public_read_scoped(&scope, &request)
            .map_err(|error| error.to_string())
    }

    fn observation_source(
        &self,
        worker_id: &str,
    ) -> Result<Option<crate::observation::RuntimeObservationSource>, RuntimeDiagnostic> {
        let Some(worker_ref) = self.worker_ref(worker_id) else {
            return Ok(None);
        };
        if self.runtime.worker_detail(&worker_ref).is_err() {
            return Ok(None);
        }
        Ok(Some(
            crate::observation::RuntimeObservationSource::embedded(
                crate::observation::EmbeddedRuntimeObservationSource {
                    worker: RuntimeWorkerRef::new(&self.runtime_id, worker_id),
                    runtime: self.runtime.clone(),
                    worker_ref,
                },
            ),
        ))
    }

    fn send_protocol_method(
        &self,
        worker_id: &str,
        method: protocol::Method,
    ) -> Result<Vec<protocol::Event>, RuntimeRegistryError> {
        if !self.execution_enabled {
            return Err(RuntimeRegistryError::RuntimeOperationFailed {
                runtime_id: self.runtime_id.clone(),
                code: "embedded_worker_execution_unavailable".to_string(),
                message: format!(
                    "worker protocol command for '{worker_id}' requires an embedded execution backend"
                ),
            });
        }
        let Some(worker_ref) = self.worker_ref(worker_id) else {
            return Err(RuntimeRegistryError::UnknownWorker {
                worker: RuntimeWorkerRef::new(&self.runtime_id, worker_id),
            });
        };
        self.runtime
            .send_protocol_method(&worker_ref, method)
            .map_err(|error| RuntimeRegistryError::RuntimeOperationFailed {
                runtime_id: self.runtime_id.clone(),
                code: "embedded_worker_protocol_command_failed".to_string(),
                message: error.to_string(),
            })
    }

    fn lookup_job_worker_creation(
        &self,
        worker_id: &str,
        create_fingerprint: &str,
        binding: &worker_runtime::catalog::BackendJobExecutionBinding,
    ) -> Result<Option<InternalWorkerSummary>, RuntimeRegistryError> {
        let worker_ref =
            self.worker_ref(worker_id)
                .ok_or_else(|| RuntimeRegistryError::UnknownWorker {
                    worker: RuntimeWorkerRef::new(&self.runtime_id, worker_id),
                })?;
        self.runtime
            .lookup_job_worker_creation(
                &self.workspace_id,
                &worker_ref,
                create_fingerprint,
                binding,
            )
            .map(|worker| worker.map(|worker| self.map_worker_detail(worker)))
            .map_err(|error| RuntimeRegistryError::RuntimeOperationFailed {
                runtime_id: self.runtime_id.clone(),
                code: "embedded_job_creation_lookup_failed".into(),
                message: error.to_string(),
            })
    }

    fn backend_job_termination(
        &self,
        worker_id: &str,
    ) -> Result<Option<worker_runtime::execution::WorkerExecutionTermination>, RuntimeRegistryError>
    {
        let worker_ref =
            self.worker_ref(worker_id)
                .ok_or_else(|| RuntimeRegistryError::UnknownWorker {
                    worker: RuntimeWorkerRef::new(&self.runtime_id, worker_id),
                })?;
        self.runtime
            .execution_termination(&worker_ref)
            .map_err(|error| RuntimeRegistryError::RuntimeOperationFailed {
                runtime_id: self.runtime_id.clone(),
                code: "embedded_worker_termination_lookup_failed".into(),
                message: error.to_string(),
            })
    }

    fn with_stopped_job_execution(
        &self,
        worker_id: &str,
        observation_token: &str,
        action: &mut dyn FnMut(
            Option<worker_runtime::execution::WorkerExecutionTermination>,
        ) -> crate::Result<()>,
    ) -> Result<crate::Result<()>, RuntimeRegistryError> {
        let worker_ref =
            self.worker_ref(worker_id)
                .ok_or_else(|| RuntimeRegistryError::UnknownWorker {
                    worker: RuntimeWorkerRef::new(&self.runtime_id, worker_id),
                })?;
        self.runtime
            .with_current_stopped_execution(&worker_ref, observation_token, action)
            .map_err(|error| RuntimeRegistryError::RuntimeOperationFailed {
                runtime_id: self.runtime_id.clone(),
                code: "embedded_current_stopped_execution_failed".into(),
                message: error.to_string(),
            })
    }

    fn reconcile_worker_input(
        &self,
        worker_id: &str,
        request: WorkerInputRequest,
    ) -> Result<WorkerInputResult, RuntimeRegistryError> {
        if !self.execution_enabled {
            return Err(RuntimeRegistryError::RuntimeOperationFailed {
                runtime_id: self.runtime_id.clone(),
                code: "embedded_worker_execution_unavailable".into(),
                message: "Runtime has no execution backend for receipt lookup".into(),
            });
        }
        let worker_ref =
            self.worker_ref(worker_id)
                .ok_or_else(|| RuntimeRegistryError::UnknownWorker {
                    worker: RuntimeWorkerRef::new(&self.runtime_id, worker_id),
                })?;
        let input = EmbeddedWorkerInput {
            kind: match request.kind {
                WorkerInputKind::User => EmbeddedWorkerInputKind::User,
                WorkerInputKind::UserIfIdle => EmbeddedWorkerInputKind::UserIfIdle,
                WorkerInputKind::Notify => EmbeddedWorkerInputKind::Notify,
                WorkerInputKind::Compact => EmbeddedWorkerInputKind::Compact,
                WorkerInputKind::RegisterPeer => EmbeddedWorkerInputKind::RegisterPeer,
            },
            content: request.content,
            source: request.source,
            submission_request_id: request.submission_request_id,
            segments: request.segments,
        };
        let receipt = self
            .runtime
            .reconcile_input(&worker_ref, input)
            .map_err(|error| RuntimeRegistryError::RuntimeOperationFailed {
                runtime_id: self.runtime_id.clone(),
                code: "embedded_worker_receipt_lookup_failed".into(),
                message: error.to_string(),
            })?;
        if receipt.is_accepted() {
            Ok(WorkerInputResult {
                submission: receipt.submission.clone().map(public_submission_receipt),
                command: None,
                state: InternalWorkerOperationState::Accepted,
                disposition: WorkerInputDisposition::Accepted,
                worker: RuntimeWorkerRef::new(&self.runtime_id, worker_id),
                runtime_run_id: receipt
                    .submission
                    .as_ref()
                    .map(|ack| ack.submission_request_id.clone()),
                diagnostics: Vec::new(),
            })
        } else {
            Ok(embedded_input_rejected(
                &self.runtime_id,
                worker_id,
                WorkerInputDisposition::Unknown,
                diagnostic(
                    "embedded_worker_receipt_not_confirmed",
                    HostDiagnosticSeverity::Warning,
                    receipt.message_or_default(),
                ),
            ))
        }
    }

    fn send_input(&self, worker_id: &str, request: WorkerInputRequest) -> WorkerInputResult {
        if !self.execution_enabled {
            return embedded_input_rejected(
                &self.runtime_id,
                worker_id,
                WorkerInputDisposition::Rejected,
                diagnostic(
                    "embedded_worker_execution_unavailable",
                    HostDiagnosticSeverity::Info,
                    format!(
                        "worker input for '{worker_id}' requires an embedded execution backend"
                    ),
                ),
            );
        }
        let Some(worker_ref) = self.worker_ref(worker_id) else {
            return embedded_input_rejected(
                &self.runtime_id,
                worker_id,
                WorkerInputDisposition::Rejected,
                diagnostic(
                    "embedded_worker_id_invalid",
                    HostDiagnosticSeverity::Warning,
                    "Worker id was empty and cannot be resolved".to_string(),
                ),
            );
        };
        let input = EmbeddedWorkerInput {
            kind: match request.kind {
                WorkerInputKind::User => EmbeddedWorkerInputKind::User,
                WorkerInputKind::UserIfIdle => EmbeddedWorkerInputKind::UserIfIdle,
                WorkerInputKind::Notify => EmbeddedWorkerInputKind::Notify,
                WorkerInputKind::Compact => EmbeddedWorkerInputKind::Compact,
                WorkerInputKind::RegisterPeer => EmbeddedWorkerInputKind::RegisterPeer,
            },
            content: request.content,
            source: request.source,
            submission_request_id: request.submission_request_id,
            segments: request.segments,
        };
        match self.runtime.send_input(&worker_ref, input) {
            Ok(ack) => WorkerInputResult {
                submission: ack.submission.clone().map(public_submission_receipt),
                command: ack.command,
                state: InternalWorkerOperationState::Accepted,
                disposition: WorkerInputDisposition::Accepted,
                worker: RuntimeWorkerRef::new(self.runtime_id.clone(), worker_id.to_string()),
                runtime_run_id: ack
                    .submission
                    .map(|submission| submission.submission_request_id),
                diagnostics: Vec::new(),
            },
            Err(error) => embedded_input_error(&self.runtime_id, worker_id, &error),
        }
    }

    fn upload_worker_file(
        &self,
        worker_id: &str,
        file_name: &str,
        media_type: &str,
        content: &[u8],
        context: Option<&worker_runtime::UploadedFileUploadContext>,
    ) -> Result<protocol::UploadedFileRef, RuntimeRegistryError> {
        let worker_ref =
            self.worker_ref(worker_id)
                .ok_or_else(|| RuntimeRegistryError::UnknownWorker {
                    worker: RuntimeWorkerRef::new(&self.runtime_id, worker_id),
                })?;
        let uploaded = match context {
            Some(context) => self.runtime.upload_worker_file_with_context(
                &worker_ref,
                file_name,
                media_type,
                content,
                context,
            ),
            None => self
                .runtime
                .upload_worker_file(&worker_ref, file_name, media_type, content),
        };
        uploaded.map_err(|error| RuntimeRegistryError::RuntimeOperationFailed {
            runtime_id: self.runtime_id.clone(),
            code: "embedded_worker_file_upload_failed".to_string(),
            message: error.to_string(),
        })
    }

    fn delete_worker_uploaded_file(
        &self,
        worker_id: &str,
        artifact_id: &str,
    ) -> Result<(), RuntimeRegistryError> {
        let worker_ref =
            self.worker_ref(worker_id)
                .ok_or_else(|| RuntimeRegistryError::UnknownWorker {
                    worker: RuntimeWorkerRef::new(&self.runtime_id, worker_id),
                })?;
        self.runtime
            .delete_worker_uploaded_file(&worker_ref, artifact_id)
            .map_err(|error| RuntimeRegistryError::RuntimeOperationFailed {
                runtime_id: self.runtime_id.clone(),
                code: "embedded_worker_file_delete_failed".to_string(),
                message: error.to_string(),
            })
    }

    fn worker_completions(
        &self,
        worker_id: &str,
        request: WorkerCompletionsRequest,
    ) -> WorkerCompletionsResult {
        if !self.execution_enabled {
            return WorkerCompletionsResult {
                worker: RuntimeWorkerRef::new(self.runtime_id.clone(), worker_id.to_string()),
                kind: request.kind,
                prefix: request.prefix,
                context: request.context,
                request_id: request.request_id,
                entries: Vec::new(),
                diagnostics: vec![diagnostic(
                    "embedded_worker_execution_unavailable",
                    HostDiagnosticSeverity::Info,
                    format!(
                        "worker completions for '{worker_id}' require an embedded execution backend"
                    ),
                )],
            };
        }
        let Some(worker_ref) = self.worker_ref(worker_id) else {
            return WorkerCompletionsResult {
                worker: RuntimeWorkerRef::new(self.runtime_id.clone(), worker_id.to_string()),
                kind: request.kind,
                prefix: request.prefix,
                context: request.context,
                request_id: request.request_id,
                entries: Vec::new(),
                diagnostics: vec![diagnostic(
                    "embedded_worker_id_invalid",
                    HostDiagnosticSeverity::Warning,
                    "Worker id was empty and cannot be resolved".to_string(),
                )],
            };
        };
        match self.runtime.worker_completions(
            &worker_ref,
            request.kind,
            &request.prefix,
            request.context.as_ref(),
        ) {
            Ok(entries) => WorkerCompletionsResult {
                worker: RuntimeWorkerRef::new(self.runtime_id.clone(), worker_id.to_string()),
                kind: request.kind,
                prefix: request.prefix,
                context: request.context,
                request_id: request.request_id,
                entries,
                diagnostics: Vec::new(),
            },
            Err(error) => WorkerCompletionsResult {
                worker: RuntimeWorkerRef::new(self.runtime_id.clone(), worker_id.to_string()),
                kind: request.kind,
                prefix: request.prefix,
                context: request.context,
                request_id: request.request_id,
                entries: Vec::new(),
                diagnostics: vec![embedded_runtime_diagnostic(&error)],
            },
        }
    }
}

/// Build the startup Runtime configuration from the selected catalog's bindings.
/// Replacement is scoped to (Workspace, Runtime), never Runtime name alone.
pub fn merge_workspace_runtime_bindings(
    sources: &mut Vec<RemoteRuntimeConfig>,
    bindings: impl IntoIterator<Item = WorkspaceRuntimeBinding>,
) -> std::result::Result<(), LegacyRuntimeBinding> {
    for binding in bindings {
        if binding.revoked_at.is_some() || binding.runtime_id == EMBEDDED_RUNTIME_ID {
            continue;
        }
        if binding.authentication_mode != WorkspaceRuntimeAuthenticationMode::WorkspaceIdentity {
            return Err(LegacyRuntimeBinding {
                workspace_id: binding.workspace_id,
                runtime_id: binding.runtime_id,
            });
        }
        let strict_public_egress = !is_loopback_runtime_origin(&binding.base_url);
        let remote = RemoteRuntimeConfig::new(
            binding.runtime_id,
            binding.display_name,
            binding.base_url,
            None,
        )
        .with_workspace_id(binding.workspace_id)
        .with_strict_public_egress(strict_public_egress);
        sources.retain(|existing| {
            existing.workspace_id.as_deref() != remote.workspace_id.as_deref()
                || existing.runtime_id != remote.runtime_id
        });
        sources.push(remote);
    }
    Ok(())
}

#[derive(Debug, thiserror::Error)]
#[error(
    "Runtime binding '{workspace_id}:{runtime_id}' still uses removed legacy Server-issued authentication"
)]
pub struct LegacyRuntimeBinding {
    workspace_id: String,
    runtime_id: String,
}

#[derive(Clone)]
pub struct RemoteRuntimeConfig {
    pub runtime_id: String,
    /// Explicit Workspace assignment granted by Server authority.
    pub workspace_id: Option<String>,
    pub display_name: String,
    pub base_url: String,
    pub bearer_token: Option<String>,
    pub workspace_authorization: Option<WorkspaceRuntimeAuthorization>,
    pub strict_public_egress: bool,
    pub cached_worker_creation_available: bool,
    pub cached_os: String,
    pub cached_arch: String,
    pub cached_status: String,
    pub timeout: Duration,
}

#[derive(Clone)]
pub struct WorkspaceRuntimeAuthorization {
    authority: WorkspaceRuntimeAuthority,
    backend_url: String,
    // The connection selected for this client. Compare it with the current
    // administrative configuration before sending, never with a past auth result.
    binding: crate::store::WorkspaceRuntimeBinding,
}

#[derive(Clone)]
enum WorkspaceRuntimeAuthority {
    Current {
        store: Arc<dyn ControlPlaneStore>,
        signing_identities: WorkspaceSigningIdentityService,
    },
    #[cfg(unix)]
    Postgres(postgres_runtime::PostgresRuntimeAuthority),
}

impl std::fmt::Debug for WorkspaceRuntimeAuthorization {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WorkspaceRuntimeAuthorization")
            .field("backend_url", &"<backend-private>")
            .finish_non_exhaustive()
    }
}

impl WorkspaceRuntimeAuthorization {
    pub fn new(
        store: Arc<dyn ControlPlaneStore>,
        signing_identities: WorkspaceSigningIdentityService,
        backend_url: impl Into<String>,
        binding: crate::store::WorkspaceRuntimeBinding,
    ) -> Self {
        Self {
            authority: WorkspaceRuntimeAuthority::Current {
                store,
                signing_identities,
            },
            backend_url: backend_url.into(),
            binding,
        }
    }

    /// Offload the complete live-binding check and request signing operation.
    /// Claims are minted inside the bounded job, not cached before admission. Async subscription
    /// and Workdir callbacks await this stage before network sends; stale/unavailable authority
    /// must not fall back to a configured bearer. Synchronous adapters keep their explicit
    /// blocking boundary, not a synchronous signing callback invoked directly on Tokio.
    pub(crate) async fn issue_async(
        &self,
        method: String,
        path_and_query: String,
        operation: String,
        worker_id: Option<String>,
        body: Vec<u8>,
    ) -> Result<String, RuntimeDiagnostic> {
        let executor = match &self.authority {
            WorkspaceRuntimeAuthority::Current { store, .. } => store.db_executor(),
            #[cfg(unix)]
            WorkspaceRuntimeAuthority::Postgres(authority) => {
                return authority
                    .issue(
                        self,
                        &method,
                        &path_and_query,
                        &operation,
                        worker_id.as_deref(),
                        &body,
                    )
                    .await;
            }
        };
        let authorization = self.clone();
        executor
            .run(move || {
                Ok::<_, Error>(authorization.issue(
                    &method,
                    &path_and_query,
                    &operation,
                    worker_id.as_deref(),
                    &body,
                ))
            })
            .await
            .map_err(|error| {
                diagnostic(
                    "workspace_runtime_authorization_unavailable",
                    HostDiagnosticSeverity::Error,
                    error.to_string(),
                )
            })?
    }

    pub(crate) fn issue(
        &self,
        method: &str,
        path_and_query: &str,
        operation: &str,
        worker_id: Option<&str>,
        body: &[u8],
    ) -> Result<String, RuntimeDiagnostic> {
        let (store, signing_identities) = match &self.authority {
            WorkspaceRuntimeAuthority::Current {
                store,
                signing_identities,
            } => (store, signing_identities),
            #[cfg(unix)]
            WorkspaceRuntimeAuthority::Postgres(_) => {
                return Err(runtime_authorization_unavailable());
            }
        };
        let binding = &self.binding;
        // A removed/replaced endpoint must not be used by an old client. This
        // compares connection configuration, not cached authentication success.
        if binding.authentication_mode != WorkspaceRuntimeAuthenticationMode::WorkspaceIdentity
            || binding.revoked_at.is_some()
            || !store
                .workspace_runtime_binding_matches(binding)
                .map_err(|error| {
                    diagnostic(
                        "workspace_runtime_authorization_unavailable",
                        HostDiagnosticSeverity::Error,
                        error.to_string(),
                    )
                })?
        {
            return Err(diagnostic(
                "workspace_runtime_authorization_stale",
                HostDiagnosticSeverity::Error,
                "Workspace Runtime connection changed or was revoked".to_string(),
            ));
        }
        let identity = signing_identities
            .get_validated(&binding.workspace_id)
            .map_err(|error| {
                diagnostic(
                    "workspace_runtime_authorization_unavailable",
                    HostDiagnosticSeverity::Error,
                    error.to_string(),
                )
            })?;
        let claims = self.claims(
            &identity,
            method,
            path_and_query,
            operation,
            worker_id,
            body,
        )?;
        // The signer validates that these claims still name the selected current
        // identity; a concurrent rotation cannot silently sign mismatched claims.
        signing_identities
            .issue_workspace_capability(&binding.workspace_id, &claims)
            .map_err(|error| {
                diagnostic(
                    "workspace_runtime_authorization_sign_failed",
                    HostDiagnosticSeverity::Error,
                    error.to_string(),
                )
            })
    }

    fn claims(
        &self,
        identity: &WorkspaceSigningIdentityRecord,
        method: &str,
        path_and_query: &str,
        operation: &str,
        worker_id: Option<&str>,
        body: &[u8],
    ) -> Result<WorkspaceCapabilityClaims, RuntimeDiagnostic> {
        let binding = &self.binding;
        if identity.state != "active" {
            return Err(diagnostic(
                "workspace_signing_identity_unavailable",
                HostDiagnosticSeverity::Error,
                "Workspace signing identity is not active".to_string(),
            ));
        }
        let fingerprint = identity.public_key_fingerprint.clone().ok_or_else(|| {
            diagnostic(
                "workspace_signing_identity_unavailable",
                HostDiagnosticSeverity::Error,
                "Workspace signing identity has no public key fingerprint".to_string(),
            )
        })?;
        let now = Utc::now().timestamp();
        Ok(WorkspaceCapabilityClaims {
            issuer: self.backend_url.clone(),
            issuer_workspace_id: binding.workspace_id.clone(),
            issuer_key_id: identity.key_id.clone(),
            issuer_public_key_fingerprint: fingerprint,
            runtime_id: binding.runtime_id.clone(),
            worker_id: worker_id.map(str::to_string),
            operation: operation.to_string(),
            method: method.to_string(),
            path_and_query: path_and_query.to_string(),
            body_digest: workspace_request_body_digest(body),
            iat: now,
            exp: now.saturating_add(60),
            jti: uuid::Uuid::now_v7().to_string(),
        })
    }
}

#[cfg(unix)]
fn runtime_authorization_unavailable() -> RuntimeDiagnostic {
    diagnostic(
        "workspace_runtime_authorization_unavailable",
        HostDiagnosticSeverity::Error,
        "Workspace Runtime authorization is unavailable",
    )
}

impl std::fmt::Debug for RemoteRuntimeConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteRuntimeConfig")
            .field("runtime_id", &self.runtime_id)
            .field("display_name", &self.display_name)
            .field("base_url", &"<backend-private>")
            .field(
                "bearer_token",
                &self.bearer_token.as_ref().map(|_| "<redacted>"),
            )
            .field("strict_public_egress", &self.strict_public_egress)
            .field(
                "cached_worker_creation_available",
                &self.cached_worker_creation_available,
            )
            .field("cached_os", &self.cached_os)
            .field("cached_arch", &self.cached_arch)
            .field("cached_status", &self.cached_status)
            .field("timeout", &self.timeout)
            .finish()
    }
}

impl RemoteRuntimeConfig {
    pub fn new(
        runtime_id: impl Into<String>,
        display_name: impl Into<String>,
        base_url: impl Into<String>,
        bearer_token: Option<String>,
    ) -> Self {
        Self {
            runtime_id: runtime_id.into(),
            workspace_id: None,
            display_name: display_name.into(),
            base_url: base_url.into(),
            bearer_token,
            workspace_authorization: None,
            strict_public_egress: false,
            cached_worker_creation_available: false,
            cached_os: "unknown".to_string(),
            cached_arch: "unknown".to_string(),
            cached_status: "configured".to_string(),
            timeout: Duration::from_secs(10),
        }
    }

    pub fn with_workspace_id(mut self, workspace_id: impl Into<String>) -> Self {
        self.workspace_id = Some(workspace_id.into());
        self
    }

    pub fn with_strict_public_egress(mut self, strict: bool) -> Self {
        self.strict_public_egress = strict;
        self
    }

    pub fn with_cached_status(mut self, status: impl Into<String>) -> Self {
        self.cached_status = status.into();
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }
}

#[derive(Clone)]
struct RemoteWorkdirAuthorization {
    workspace_authorization: Option<WorkspaceRuntimeAuthorization>,
    fallback_bearer_token: Option<String>,
}

impl std::fmt::Debug for RemoteWorkdirAuthorization {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RemoteWorkdirAuthorization")
            .field(
                "fallback_bearer_token",
                &self.fallback_bearer_token.as_ref().map(|_| "configured"),
            )
            .finish()
    }
}

impl WorkdirHttpAuthorization for RemoteWorkdirAuthorization {
    fn bearer_token(
        &self,
        method: String,
        path_and_query: String,
        body: Vec<u8>,
    ) -> WorkdirHttpAuthorizationFuture {
        let authorization = self.clone();
        Box::pin(async move {
            if let Some(authorizer) = &authorization.workspace_authorization {
                let operation = workspace_runtime_operation(&method, &path_and_query).to_string();
                return authorizer
                    .issue_async(method, path_and_query, operation, None, body)
                    .await
                    .map_err(|error| {
                        use workdir::WorkdirFailureReason as Reason;
                        let reason = match error.code.as_str() {
                            "workspace_runtime_authorization_stale" => Reason::AuthorizationStale,
                            "workspace_signing_identity_unavailable" => {
                                Reason::SigningIdentityUnavailable
                            }
                            "workspace_runtime_authorization_sign_failed" => {
                                Reason::AuthorizationSignFailed
                            }
                            _ => Reason::AuthorizationUnavailable,
                        };
                        WorkdirError::Unavailable("Workdir authorization is unavailable".into())
                            .with_failure_reason(reason)
                    });
            }
            authorization.fallback_bearer_token.ok_or_else(|| {
                WorkdirError::Unavailable(
                    "remote Runtime does not have bearer authorization configured".to_string(),
                )
                .with_failure_reason(workdir::WorkdirFailureReason::AuthorizationMissing)
            })
        })
    }
}

fn resolve_remote_addresses_with_timeout<F>(
    timeout: Duration,
    resolver: F,
) -> Result<Vec<SocketAddr>, String>
where
    F: FnOnce() -> Result<Vec<SocketAddr>, String> + Send + 'static,
{
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("runtime-egress-dns".to_string())
        .spawn(move || {
            let _ = sender.send(resolver());
        })
        .map_err(|_| "endpoint DNS resolver could not start".to_string())?;
    receiver
        .recv_timeout(timeout)
        .map_err(|error| match error {
            std::sync::mpsc::RecvTimeoutError::Timeout => {
                "endpoint DNS resolution timed out".to_string()
            }
            std::sync::mpsc::RecvTimeoutError::Disconnected => {
                "endpoint DNS resolver stopped unexpectedly".to_string()
            }
        })?
}

pub(crate) fn resolve_strict_remote_runtime_endpoint(
    endpoint: &str,
) -> Result<(String, Vec<SocketAddr>), String> {
    let endpoint =
        Url::parse(endpoint).map_err(|_| "endpoint must be an absolute https URL".to_string())?;
    if endpoint.scheme() != "https"
        || endpoint.host_str().is_none()
        || !endpoint.username().is_empty()
        || endpoint.password().is_some()
        || endpoint.query().is_some()
        || endpoint.fragment().is_some()
    {
        return Err(
            "endpoint must be an https origin without credentials, query, or fragment".to_string(),
        );
    }
    let host = endpoint.host_str().expect("checked above").to_string();
    if host.eq_ignore_ascii_case("localhost")
        || host.ends_with(".localhost")
        || host
            .parse::<IpAddr>()
            .is_ok_and(is_disallowed_remote_runtime_address)
    {
        return Err("endpoint host is not public".to_string());
    }
    let port = endpoint.port_or_known_default().unwrap_or(443);
    let resolution_host = host.clone();
    let addresses = resolve_remote_addresses_with_timeout(Duration::from_secs(3), move || {
        (resolution_host.as_str(), port)
            .to_socket_addrs()
            .map(|addresses| addresses.collect::<Vec<_>>())
            .map_err(|_| "endpoint DNS resolution failed".to_string())
    })?;
    if addresses.is_empty()
        || addresses
            .iter()
            .any(|address| is_disallowed_remote_runtime_address(address.ip()))
    {
        return Err("endpoint DNS resolution included a non-public address".to_string());
    }
    Ok((host, addresses))
}

/// Returns whether `endpoint` is a credential-free HTTP(S) origin on a literal
/// IPv4 or IPv6 loopback address.
pub fn is_loopback_runtime_origin(endpoint: &str) -> bool {
    let Ok(endpoint) = reqwest::Url::parse(endpoint.trim()) else {
        return false;
    };
    if !matches!(endpoint.scheme(), "http" | "https")
        || !endpoint.username().is_empty()
        || endpoint.password().is_some()
        || endpoint.query().is_some()
        || endpoint.fragment().is_some()
        || endpoint.path() != "/"
    {
        return false;
    }
    endpoint
        .host_str()
        .map(|host| host.trim_start_matches('[').trim_end_matches(']'))
        .and_then(|host| host.parse::<IpAddr>().ok())
        .is_some_and(|address| address.is_loopback())
}

/// Origin form supported by the local PostgreSQL catalog. Neither a default
/// port nor an address that requires DNS resolution selects a Runtime.
#[cfg(unix)]
pub(crate) fn is_local_catalog_runtime_origin(endpoint: &str) -> bool {
    is_loopback_runtime_origin(endpoint)
        && Url::parse(endpoint.trim())
            .is_ok_and(|url| url.scheme() == "http" && url.port().is_some_and(|port| port != 0))
}

pub(crate) fn is_disallowed_remote_runtime_address(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => {
            let octets = address.octets();
            address.is_private()
                || address.is_loopback()
                || address.is_link_local()
                || address.is_unspecified()
                || address.is_broadcast()
                || address.is_documentation()
                || address.is_multicast()
                || octets[0] == 0
                || (octets[0] == 100 && (64..=127).contains(&octets[1]))
                || (octets[0] == 192 && octets[1] == 0 && octets[2] == 0)
                || (octets[0] == 198 && (octets[1] == 18 || octets[1] == 19))
                || octets[0] >= 240
        }
        IpAddr::V6(address) => {
            let segments = address.segments();
            address.is_loopback()
                || address.is_unspecified()
                || address.is_multicast()
                || (segments[0] & 0xfe00) == 0xfc00
                || (segments[0] & 0xffc0) == 0xfe80
                || (segments[0] == 0x2001 && segments[1] == 0x0db8)
                || address.to_ipv4_mapped().is_some_and(|address| {
                    is_disallowed_remote_runtime_address(IpAddr::V4(address))
                })
        }
    }
}

/// Remote provider adapter. With PostgreSQL Workspace authorization, run the
/// synchronous Workdir management and Worker attachment methods inside
/// `run_workdir_on_host`, passing the existing bounded Host lane (cleanup lane
/// for teardown). Do not call them directly from an async task or a future
/// polled by `run_host_workflow`. The async Workdir session methods do not use
/// this bridge.
#[derive(Clone)]
pub struct RemoteWorkerRuntime {
    runtime_id: String,
    display_name: String,
    base_url: String,
    workspace_id: String,
    bearer_token: Option<String>,
    workspace_authorization: Option<WorkspaceRuntimeAuthorization>,
    cached_worker_creation_available: bool,
    cached_os: String,
    cached_arch: String,
    cached_status: String,
    host_id: String,
    resource_broker: BackendResourceBroker,
    http: BlockingHttpClient,
    workdir_cleanup_http: BlockingHttpClient,
    async_http: AsyncHttpClient,
    request_timeout: Duration,
    workdir_sessions: workdir::http::RemoteWorkdirSessionRegistry,
}

#[cfg(unix)]
fn is_workdir_provider_request(method: &str, path: &str) -> bool {
    // Classify the Workdir route without dropping the query from the signed URI.
    let path = if method == "DELETE" {
        path.strip_suffix("?discard_partial=true").unwrap_or(path)
    } else {
        path
    };
    match (method, path) {
        ("GET" | "POST", "/v1/working-directories") => true,
        ("POST", "/v1/repository-refs/observe") => true,
        ("GET" | "DELETE", path) => path
            .strip_prefix("/v1/working-directories/")
            .is_some_and(|id| validate_backend_identifier("working_directory_id", id).is_ok()),
        _ => false,
    }
}

#[cfg(all(unix, test))]
#[test]
fn postgres_sync_workdir_authorization_is_limited_to_provider_routes() {
    for (method, path) in [
        ("POST", "/v1/working-directories"),
        ("GET", "/v1/working-directories"),
        ("GET", "/v1/working-directories/workdir-id"),
        ("DELETE", "/v1/working-directories/workdir-id"),
        (
            "DELETE",
            "/v1/working-directories/workdir-id?discard_partial=true",
        ),
    ] {
        assert!(is_workdir_provider_request(method, path));
        assert_eq!(workspace_runtime_operation(method, path), "workers:create");
        assert_eq!(worker_id_from_remote_path(path), None);
    }
    assert!(is_workdir_provider_request(
        "POST",
        "/v1/repository-refs/observe"
    ));
    assert!(!is_workdir_provider_request(
        "GET",
        "/v1/repository-refs/observe"
    ));
    assert_eq!(
        workspace_runtime_operation("POST", "/v1/repository-refs/observe"),
        SSH_HOST_KEY_PROBE_OPERATION
    );
    for (method, path) in [
        ("POST", "/v1/workers"),
        ("POST", "/v1/working-directories/repository-access"),
        (
            "GET",
            "/v1/working-directories/workdir-id/filesystem-capacity",
        ),
        ("POST", "/v1/working-directories/workdir-id/sessions"),
    ] {
        assert!(!is_workdir_provider_request(method, path));
    }
}

fn workspace_runtime_operation(method: &str, path_and_query: &str) -> &'static str {
    let path = path_and_query.split('?').next().unwrap_or(path_and_query);
    if path == "/v1/ping" && method == "GET" {
        return RUNTIME_PING_PERMISSION;
    }
    if path == "/v1/workers" && method == "GET" {
        return "workers:list";
    }
    if path == "/v1/workers" && method == "POST" {
        return "workers:create";
    }
    if path == runtime_api::RUNTIME_ROUTE_REPOSITORY_PUBLICATIONS_PUBLISH && method == "POST" {
        return "repository-publications:publish";
    }
    if (path == "/v1/working-directories/repository-access"
        || path == "/v1/repository-refs/observe"
        || path == SSH_HOST_KEY_PROBE_PATH)
        && method == "POST"
    {
        return SSH_HOST_KEY_PROBE_OPERATION;
    }
    if path.starts_with("/v1/workdir-sessions")
        || (path.starts_with("/v1/working-directories/")
            && (path.ends_with("/sessions") || path.ends_with("/filesystem-capacity")))
    {
        return "workdirs:operate";
    }
    if path.starts_with("/v1/config-bundles")
        || path.starts_with("/v1/workspace-prompt-projections")
        || path.starts_with("/v1/working-directories")
    {
        return "workers:create";
    }
    if path.ends_with("/workspace-api") {
        return "workers:create";
    }
    if path.ends_with("/input")
        || path.ends_with("/restore")
        || path.ends_with("/restore/coordinate")
        || (path.contains("/attachments") && method != "GET")
        || path.contains("/workdir-attachments")
    {
        return "workers:input";
    }
    if path.starts_with("/v1/workers/") && method == "POST" {
        if path.ends_with("/cancel/operations") {
            return "workers:stop";
        }
        if path.ends_with("/cancel/outcome")
            || path.ends_with("/creation/lookup")
            || path.ends_with("/termination/lookup")
        {
            return "workers:read";
        }
    }
    if path.ends_with("/stop")
        || path.ends_with("/stop/admit")
        || path.ends_with("/stop/outcome")
        || path.ends_with("/cancel")
        || (path == "/v1/subject-release" && method == "POST")
    {
        return "workers:stop";
    }
    if path == "/v1/protocol/ws" {
        return "workers:protocol";
    }
    if path.ends_with("/protocol") || path.ends_with("/protocol/ws") {
        return "workers:protocol";
    }
    if path.ends_with("/completions") {
        return "workers:read";
    }
    if path.contains("/retention/")
        || (path.starts_with("/v1/workers/") && method == "DELETE")
        || (matches!(
            path,
            "/v1/subject-create-recovery" | "/v1/subject-delete-worker"
        ) && method == "POST")
    {
        return "workers:delete";
    }
    if path.starts_with("/v1/session-public/") && method == "POST" {
        return "workers:read";
    }
    if path.starts_with("/v1/workers/") && method == "GET" {
        return "workers:read";
    }
    "runtime:read"
}

#[cfg(test)]
#[test]
fn release_capture_remote_authority_matches_worker_retention_route() {
    let path = "/v1/workers/released-worker/retention/release-capture";
    assert_eq!(workspace_runtime_operation("POST", path), "workers:delete");
    assert_eq!(
        worker_id_from_remote_path(path).as_deref(),
        Some("released-worker")
    );
}

fn worker_id_from_remote_path(path_and_query: &str) -> Option<String> {
    let path = path_and_query.split('?').next().unwrap_or(path_and_query);
    let rest = path.strip_prefix("/v1/workers/")?;
    let worker_id = rest.split('/').next()?;
    (!worker_id.is_empty()).then(|| worker_id.to_string())
}

#[derive(Clone)]
struct RemoteRuntimeApiAuthorizer {
    workspace_id: String,
    bearer_token: Option<String>,
    workspace_authorization: Option<WorkspaceRuntimeAuthorization>,
}

impl runtime_api::client_support::RequestAuthorizer for RemoteRuntimeApiAuthorizer {
    fn authorize(
        &self,
        request: runtime_api::client_support::AuthorizerRequest<'_>,
    ) -> Result<reqwest::header::HeaderMap, runtime_api::client_support::AuthorizationError> {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            "x-yoi-workspace-id",
            self.workspace_id
                .parse()
                .map_err(|_| runtime_api::client_support::AuthorizationError::new())?,
        );
        let authorization = if let Some(authorizer) = &self.workspace_authorization {
            let operation =
                workspace_runtime_operation(request.method.as_str(), request.path_and_query);
            let worker_id = worker_id_from_remote_path(request.path_and_query);
            let token = authorizer
                .issue(
                    request.method.as_str(),
                    request.path_and_query,
                    operation,
                    worker_id.as_deref(),
                    request.body,
                )
                .map_err(|_| runtime_api::client_support::AuthorizationError::new())?;
            format!("Bearer {token}")
        } else if let Some(token) = self.bearer_token.as_deref() {
            format!("Bearer {token}")
        } else {
            return Ok(headers);
        };
        headers.insert(
            AUTHORIZATION,
            authorization
                .parse()
                .map_err(|_| runtime_api::client_support::AuthorizationError::new())?,
        );
        Ok(headers)
    }

    async fn authorize_async<'a>(
        &'a self,
        request: runtime_api::client_support::AuthorizerRequest<'a>,
    ) -> Result<reqwest::header::HeaderMap, runtime_api::client_support::AuthorizationError> {
        #[cfg(unix)]
        if let Some(authorizer) = &self.workspace_authorization
            && matches!(authorizer.authority, WorkspaceRuntimeAuthority::Postgres(_))
        {
            use runtime_api::client_support::AuthorizationError;
            let method = request.method.as_str();
            let operation = workspace_runtime_operation(method, request.path_and_query);
            let token = authorizer
                .issue_async(
                    method.into(),
                    request.path_and_query.into(),
                    operation.into(),
                    worker_id_from_remote_path(request.path_and_query),
                    request.body.to_vec(),
                )
                .await
                .map_err(|_| AuthorizationError::new())?;
            let mut headers = reqwest::header::HeaderMap::new();
            headers.insert(
                "x-yoi-workspace-id",
                self.workspace_id
                    .parse()
                    .map_err(|_| AuthorizationError::new())?,
            );
            headers.insert(
                AUTHORIZATION,
                format!("Bearer {token}")
                    .parse()
                    .map_err(|_| AuthorizationError::new())?,
            );
            return Ok(headers);
        }
        self.authorize(request)
    }
}

enum RemoteRuntimeApiError {
    ClientSetup(RuntimeDiagnostic),
    Client(runtime_api::client_support::ClientError<runtime_api::RuntimeApiError>),
}

impl RemoteWorkerRuntime {
    pub fn new(
        config: RemoteRuntimeConfig,
        workspace_id: String,
        _backend_base_url: String,
    ) -> Result<Self, RuntimeRegistryError> {
        validate_backend_identifier("runtime_id", &config.runtime_id)?;
        let base_url = config.base_url.trim_end_matches('/').to_string();
        let pinned_endpoint = if config.strict_public_egress {
            Some(
                resolve_strict_remote_runtime_endpoint(&base_url).map_err(|message| {
                    RuntimeRegistryError::RuntimeOperationFailed {
                        runtime_id: config.runtime_id.clone(),
                        code: "remote_runtime_endpoint_not_allowed".to_string(),
                        message,
                    }
                })?,
            )
        } else {
            None
        };
        let timeout = config.timeout;
        let blocking_resolution = pinned_endpoint.clone();
        let (http, workdir_cleanup_http) = run_blocking_http(move || {
            let build_client = |timeout: Option<Duration>, cleanup| {
                let mut builder = BlockingHttpClient::builder()
                    .timeout(timeout)
                    .redirect(reqwest::redirect::Policy::none())
                    .no_proxy();
                if cleanup {
                    builder = builder.retry(reqwest::retry::never());
                }
                if let Some((host, addresses)) = &blocking_resolution {
                    builder = builder.resolve_to_addrs(host, addresses);
                }
                builder.build()
            };
            // Cleanup duration depends on the retained tree. A response deadline
            // does not cancel Runtime deletion, so it must not bound this wait.
            Ok::<_, reqwest::Error>((
                build_client(Some(timeout), false)?,
                build_client(None, true)?,
            ))
        })
        .map_err(|err| RuntimeRegistryError::RuntimeOperationFailed {
            runtime_id: config.runtime_id.clone(),
            code: "remote_runtime_client_build_failed".to_string(),
            message: err.to_string(),
        })?;
        // Workdir command-output waits are bounded to 20 seconds by Runtime;
        // leave transport margin while retaining a finite client timeout.
        let workdir_timeout = timeout.max(Duration::from_secs(30));
        let mut async_builder = AsyncHttpClient::builder()
            .timeout(workdir_timeout)
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy();
        if let Some((host, addresses)) = &pinned_endpoint {
            async_builder = async_builder.resolve_to_addrs(host, addresses);
        }
        let async_http =
            async_builder
                .build()
                .map_err(|err| RuntimeRegistryError::RuntimeOperationFailed {
                    runtime_id: config.runtime_id.clone(),
                    code: "remote_runtime_async_client_build_failed".to_string(),
                    message: err.to_string(),
                })?;
        Ok(Self {
            host_id: host_id_for_remote_runtime(&config.runtime_id),
            runtime_id: config.runtime_id,
            display_name: config.display_name,
            base_url,
            workspace_id,
            bearer_token: config.bearer_token,
            workspace_authorization: config.workspace_authorization,
            cached_worker_creation_available: config.cached_worker_creation_available,
            cached_os: config.cached_os,
            cached_arch: config.cached_arch,
            cached_status: config.cached_status,
            resource_broker: BackendResourceBroker::default(),
            http,
            workdir_cleanup_http,
            async_http,
            request_timeout: timeout,
            workdir_sessions: Default::default(),
        })
    }

    pub fn with_resource_broker(mut self, resource_broker: BackendResourceBroker) -> Self {
        self.resource_broker = resource_broker;
        self
    }

    pub async fn open_workdir_session(
        &self,
        working_directory_id: &str,
        owner_worker_id: Option<&str>,
    ) -> Result<RemoteWorkdirSession, WorkdirError> {
        self.open_owned_session(working_directory_id, owner_worker_id, None, None, None)
            .await
    }

    async fn open_owned_session(
        &self,
        working_directory_id: &str,
        owner_worker_id: Option<&str>,
        owner: Option<workdir::http::RemoteWorkdirSessionOwner>,
        prepared_binding: Option<workdir::http::PreparedWorkdirSessionBinding>,
        source_policy: Option<workdir::http::ProviderWorkdirSourcePolicy>,
    ) -> Result<RemoteWorkdirSession, WorkdirError> {
        let base_url = Url::parse(&self.base_url)
            .map_err(|error| WorkdirError::InvalidArgument(error.to_string()))?;
        let workdir_id = Workdir::new(working_directory_id).id().clone();
        let authorization: Arc<dyn WorkdirHttpAuthorization> =
            Arc::new(RemoteWorkdirAuthorization {
                workspace_authorization: self.workspace_authorization.clone(),
                fallback_bearer_token: self.bearer_token.clone(),
            });
        self.workdir_sessions
            .open_with_authorization(
                self.async_http.clone(),
                base_url,
                authorization,
                workdir_id,
                OpenWorkdirSessionRequest {
                    owner_worker_id: owner_worker_id.map(str::to_string),
                    prepared_binding,
                    source_policy,
                    ..Default::default()
                },
                self.request_timeout,
                owner,
            )
            .await
    }

    fn runtime_api_client(
        &self,
        timeout: Duration,
        response_body_limit: usize,
    ) -> Result<runtime_api::RuntimeApiClient<RemoteRuntimeApiAuthorizer>, RuntimeDiagnostic> {
        runtime_api::RuntimeApiClient::builder(&self.base_url)
            .map_err(|error| {
                diagnostic(
                    "remote_runtime_client_build_failed",
                    HostDiagnosticSeverity::Error,
                    error.to_string(),
                )
            })?
            .client(self.async_http.clone())
            .authorizer(RemoteRuntimeApiAuthorizer {
                workspace_id: self.workspace_id.clone(),
                bearer_token: self.bearer_token.clone(),
                workspace_authorization: self.workspace_authorization.clone(),
            })
            .request_timeout(timeout)
            .response_body_limit(response_body_limit)
            .build()
            .map_err(|error| {
                diagnostic(
                    "remote_runtime_client_build_failed",
                    HostDiagnosticSeverity::Error,
                    error.to_string(),
                )
            })
    }

    fn run_runtime_api<T, F, Fut>(
        &self,
        timeout: Duration,
        response_body_limit: usize,
        operation: F,
    ) -> Result<T, RuntimeDiagnostic>
    where
        T: Send + 'static,
        F: FnOnce(runtime_api::RuntimeApiClient<RemoteRuntimeApiAuthorizer>) -> Fut
            + Send
            + 'static,
        Fut: std::future::Future<
                Output = Result<
                    T,
                    runtime_api::client_support::ClientError<runtime_api::RuntimeApiError>,
                >,
            > + Send
            + 'static,
    {
        self.run_runtime_api_typed(timeout, response_body_limit, operation)
            .map_err(|error| match error {
                RemoteRuntimeApiError::ClientSetup(diagnostic) => diagnostic,
                RemoteRuntimeApiError::Client(error) => {
                    runtime_api_diagnostic(&self.runtime_id, error)
                }
            })
    }

    fn run_runtime_api_with_diagnostic<T, F, Fut>(
        &self,
        timeout: Duration,
        response_body_limit: usize,
        operation: F,
        map_error: fn(
            &str,
            runtime_api::client_support::ClientError<runtime_api::RuntimeApiError>,
        ) -> RuntimeDiagnostic,
    ) -> Result<T, RuntimeDiagnostic>
    where
        T: Send + 'static,
        F: FnOnce(runtime_api::RuntimeApiClient<RemoteRuntimeApiAuthorizer>) -> Fut
            + Send
            + 'static,
        Fut: std::future::Future<
                Output = Result<
                    T,
                    runtime_api::client_support::ClientError<runtime_api::RuntimeApiError>,
                >,
            > + Send
            + 'static,
    {
        self.run_runtime_api_typed(timeout, response_body_limit, operation)
            .map_err(|error| match error {
                RemoteRuntimeApiError::ClientSetup(diagnostic) => diagnostic,
                RemoteRuntimeApiError::Client(error) => map_error(&self.runtime_id, error),
            })
    }

    // Execute through the existing generated client and bounds, retaining its typed error
    // until the control adapter has classified it. Other operations keep the legacy helper.
    fn run_runtime_api_typed<T, F, Fut>(
        &self,
        timeout: Duration,
        response_body_limit: usize,
        operation: F,
    ) -> Result<T, RemoteRuntimeApiError>
    where
        T: Send + 'static,
        F: FnOnce(runtime_api::RuntimeApiClient<RemoteRuntimeApiAuthorizer>) -> Fut
            + Send
            + 'static,
        Fut: std::future::Future<
                Output = Result<
                    T,
                    runtime_api::client_support::ClientError<runtime_api::RuntimeApiError>,
                >,
            > + Send
            + 'static,
    {
        let client = self
            .runtime_api_client(timeout, response_body_limit)
            .map_err(RemoteRuntimeApiError::ClientSetup)?;
        run_blocking_http(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|_| {
                    runtime_api::client_support::ClientError::failure(
                        runtime_api::client_support::ClientFailure::Transport,
                    )
                })?
                .block_on(operation(client))
        })
        .map_err(RemoteRuntimeApiError::Client)
    }

    // Keep the original client error until an attachment operation owner records
    // settlement. Outer Err is local client setup (no request issued); inner Err
    // is an owner failure or failure to observe the result. No automatic retry.
    fn run_runtime_api_observed<T, F, Fut>(
        &self,
        timeout: Duration,
        response_body_limit: usize,
        operation: F,
    ) -> Result<
        Result<T, runtime_api::client_support::ClientError<runtime_api::RuntimeApiError>>,
        RuntimeDiagnostic,
    >
    where
        T: Send + 'static,
        F: FnOnce(runtime_api::RuntimeApiClient<RemoteRuntimeApiAuthorizer>) -> Fut
            + Send
            + 'static,
        Fut: std::future::Future<
                Output = Result<
                    T,
                    runtime_api::client_support::ClientError<runtime_api::RuntimeApiError>,
                >,
            > + Send
            + 'static,
    {
        #[cfg(unix)]
        if let Some(WorkspaceRuntimeAuthorization {
            authority: WorkspaceRuntimeAuthority::Postgres(authority),
            ..
        }) = &self.workspace_authorization
        {
            use postgres_runtime::WorkdirHostBridgeFailure;
            use runtime_api::client_support::{ClientError, ClientFailure};

            let client = self.runtime_api_client(timeout, response_body_limit)?;
            return match authority
                .run_from_workdir_blocking_lane(async move { operation(client).await })
            {
                Ok(result) => Ok(result),
                Err(WorkdirHostBridgeFailure::NotAdmitted) => {
                    Err(runtime_authorization_unavailable())
                }
                // Once scheduled, loss of the result does not prove that the
                // Runtime did not receive the request. Keep it a transport failure.
                Err(WorkdirHostBridgeFailure::ResultUnavailable) => {
                    Ok(Err(ClientError::failure(ClientFailure::Transport)))
                }
            };
        }

        match self.run_runtime_api_typed(timeout, response_body_limit, operation) {
            Ok(value) => Ok(Ok(value)),
            Err(RemoteRuntimeApiError::ClientSetup(diagnostic)) => Err(diagnostic),
            Err(RemoteRuntimeApiError::Client(error)) => Ok(Err(error)),
        }
    }

    fn endpoint(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }

    fn bundle_availability_path(reference: &ConfigBundleRef) -> String {
        format!(
            "/v1/config-bundles/{}/availability?digest={}",
            url_path_segment_encode(&reference.id),
            url_query_value_encode(&reference.digest)
        )
    }

    fn ws_endpoint(&self, worker_id: &str) -> String {
        let mut base = self.base_url.clone();
        if let Some(rest) = base.strip_prefix("https://") {
            base = format!("wss://{rest}");
        } else if let Some(rest) = base.strip_prefix("http://") {
            base = format!("ws://{rest}");
        }
        format!("{base}/v1/workers/{worker_id}/protocol/ws")
    }

    fn get_json<T>(&self, path: &str) -> Result<T, RuntimeDiagnostic>
    where
        T: DeserializeOwned + Send + 'static,
    {
        self.send_json(path, "GET", &[], self.http.get(self.endpoint(path)))
    }

    fn get_session_attachment(
        &self,
        path: &str,
    ) -> Result<RuntimeSessionAttachment, RuntimeDiagnostic> {
        let runtime_id = self.runtime_id.clone();
        let workspace_id = self.workspace_id.clone();
        let bearer_token = self.bearer_token.clone();
        let capability_token = match &self.workspace_authorization {
            Some(authorization) => Some(authorization.issue(
                "GET",
                path,
                workspace_runtime_operation("GET", path),
                worker_id_from_remote_path(path).as_deref(),
                &[],
            )?),
            None => None,
        };
        let request = self.http.get(self.endpoint(path));
        run_blocking_http(move || {
            let mut request = request.header(RUNTIME_WORKSPACE_SCOPE_HEADER, &workspace_id);
            if let Some(token) = capability_token.as_deref().or(bearer_token.as_deref()) {
                request = request.header(AUTHORIZATION, format!("Bearer {token}"));
            }
            let response = request
                .send()
                .map_err(|error| remote_reqwest_diagnostic(&runtime_id, error))?;
            let status = response.status();
            if !status.is_success() {
                return Err(remote_http_status_diagnostic(&runtime_id, status, response));
            }
            let media_type = response
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .unwrap_or("application/octet-stream")
                .to_string();
            let mut data = Vec::new();
            response
                .take((MAX_REMOTE_RUNTIME_RESPONSE_BYTES + 1) as u64)
                .read_to_end(&mut data)
                .map_err(|_| {
                    diagnostic(
                        "remote_runtime_response_read_failed",
                        HostDiagnosticSeverity::Error,
                        "Remote Runtime attachment response could not be read".to_string(),
                    )
                })?;
            if data.len() > MAX_REMOTE_RUNTIME_RESPONSE_BYTES {
                return Err(diagnostic(
                    "remote_runtime_response_too_large",
                    HostDiagnosticSeverity::Error,
                    "Remote Runtime attachment response exceeded the allowed size".to_string(),
                ));
            }
            Ok(RuntimeSessionAttachment { media_type, data })
        })
    }

    /// Projection has no Worker-absence or startup-error compatibility contract.
    /// Keep its typed receive path separate from domain-specific manual consumers.
    fn post_workspace_prompt_projection(
        &self,
        projection: worker::WorkspacePromptProjection,
    ) -> Result<(), RuntimeControlCause> {
        let (expected, body) = encode_workspace_prompt_projection(projection)?;
        let path = WORKSPACE_PROMPT_PROJECTIONS_PATH;
        let capability = self
            .workspace_authorization
            .as_ref()
            .map(|authorization| {
                authorization
                    .issue(
                        "POST",
                        path,
                        workspace_runtime_operation("POST", path),
                        None,
                        &body,
                    )
                    .map_err(|_| RuntimeControlCause::AuthorizationFailed)
            })
            .transpose()?;
        self.send_workspace_prompt_projection(expected, body, capability)
    }

    #[cfg(unix)]
    pub(crate) async fn post_postgres_workspace_prompt_projection(
        &self,
        projection: worker::WorkspacePromptProjection,
    ) -> Result<(), RuntimeControlCause> {
        let (expected, body) = encode_workspace_prompt_projection(projection)?;
        let path = WORKSPACE_PROMPT_PROJECTIONS_PATH;
        // PG authorization must check the current saved binding and signer.
        // Missing authority is not permission to fall back to a bearer token.
        let authorization = self
            .workspace_authorization
            .as_ref()
            .ok_or(RuntimeControlCause::AuthorizationFailed)?;
        let capability = authorization
            .issue_async(
                "POST".into(),
                path.into(),
                workspace_runtime_operation("POST", path).into(),
                None,
                body.clone(),
            )
            .await
            .map_err(|_| RuntimeControlCause::AuthorizationFailed)?;
        let remote = self.clone();
        tokio::task::spawn_blocking(move || {
            remote.send_workspace_prompt_projection(expected, body, Some(capability))
        })
        .await
        .map_err(|_| RuntimeControlCause::TransportFailed)?
    }

    fn send_workspace_prompt_projection(
        &self,
        expected: RuntimeHttpWorkspacePromptProjectionResponse,
        body: Vec<u8>,
        capability_token: Option<String>,
    ) -> Result<(), RuntimeControlCause> {
        use RuntimeControlCause as C;
        let path = WORKSPACE_PROMPT_PROJECTIONS_PATH;
        let token = capability_token.as_deref().or(self.bearer_token.as_deref());
        let mut request = self
            .http
            .post(self.endpoint(path))
            .header(CONTENT_TYPE, "application/json")
            .header(RUNTIME_WORKSPACE_SCOPE_HEADER, &self.workspace_id)
            .body(body);
        if let Some(token) = token {
            request = request.header(AUTHORIZATION, format!("Bearer {token}"));
        }
        run_blocking_http(move || {
            let response = request.send().map_err(|error| {
                if error.is_timeout() {
                    C::TimedOut
                } else if error.is_connect() {
                    C::ConnectionFailed
                } else if error.is_builder() {
                    C::RequestEncodingFailed
                } else {
                    C::TransportFailed
                }
            })?;
            receive_workspace_prompt_projection(response, &expected)
        })
    }

    fn post_repository_publication(
        &self,
        path: &str,
        request: RepositoryPublicationRequest,
    ) -> Result<RepositoryPublicationResult, PublicationDispatchError> {
        use PublicationDispatchError as Failure;
        validate_repository_publication_workspace(&request, &self.workspace_id)?;
        let body = serde_json::to_vec(&request).map_err(|_| Failure::PreparationFailed)?;
        let post = self.http.post(self.endpoint(path));
        let prepared = self
            .authorize_json(path, "POST", &body, post)
            .map_err(|_| Failure::AuthorizationFailed)?
            .body(body)
            .build()
            .map_err(|_| Failure::PreparationFailed)?;
        let receipt: RepositoryPublicationResult = self
            .execute_json(&self.http, prepared)
            .map_err(|_| Failure::ResponseUnavailable)?;
        if receipt.binding != request.binding {
            return Err(Failure::BindingMismatch);
        }
        Ok(receipt)
    }

    fn post_json<B, T>(&self, path: &str, body: &B) -> Result<T, RuntimeDiagnostic>
    where
        B: Serialize + ?Sized,
        T: DeserializeOwned + Send + 'static,
    {
        self.post_json_with_timeout(path, body, None)
    }

    fn post_json_with_timeout<B, T>(
        &self,
        path: &str,
        body: &B,
        timeout: Option<Duration>,
    ) -> Result<T, RuntimeDiagnostic>
    where
        B: Serialize + ?Sized,
        T: DeserializeOwned + Send + 'static,
    {
        let body = serde_json::to_vec(body).map_err(|error| {
            diagnostic(
                "remote_runtime_request_encode_failed",
                HostDiagnosticSeverity::Error,
                error.to_string(),
            )
        })?;
        let mut request = self
            .http
            .post(self.endpoint(path))
            .header(CONTENT_TYPE, "application/json")
            .body(body.clone());
        if let Some(timeout) = timeout {
            request = request.timeout(timeout);
        }
        self.send_json(path, "POST", &body, request)
    }

    fn post_bytes<T>(&self, path: &str, body: &[u8]) -> Result<T, RuntimeDiagnostic>
    where
        T: DeserializeOwned + Send + 'static,
    {
        self.send_json(
            path,
            "POST",
            body,
            self.http
                .post(self.endpoint(path))
                .header(CONTENT_TYPE, "application/json")
                .body(body.to_vec()),
        )
    }

    fn delete_json<T>(&self, path: &str) -> Result<T, RuntimeDiagnostic>
    where
        T: DeserializeOwned + Send + 'static,
    {
        self.send_json(path, "DELETE", &[], self.http.delete(self.endpoint(path)))
    }

    fn send_json<T>(
        &self,
        path: &str,
        method: &str,
        body: &[u8],
        request: RequestBuilder,
    ) -> Result<T, RuntimeDiagnostic>
    where
        T: DeserializeOwned + Send + 'static,
    {
        self.send_json_with_client(&self.http, path, method, body, request)
    }

    fn send_json_with_client<T>(
        &self,
        client: &BlockingHttpClient,
        path: &str,
        method: &str,
        body: &[u8],
        request: RequestBuilder,
    ) -> Result<T, RuntimeDiagnostic>
    where
        T: DeserializeOwned + Send + 'static,
    {
        let request = self
            .authorize_json(path, method, body, request)?
            .build()
            .map_err(|err| remote_reqwest_diagnostic(&self.runtime_id, err))?;
        self.execute_json(client, request)
    }

    fn authorize_json(
        &self,
        path: &str,
        method: &str,
        body: &[u8],
        request: RequestBuilder,
    ) -> Result<RequestBuilder, RuntimeDiagnostic> {
        let publication_permission =
            worker_runtime::auth::repository_publication_request_permission(method, path, body)
                .map_err(|_| {
                    diagnostic(
                        "repository_publication_invalid_request",
                        HostDiagnosticSeverity::Error,
                        "Repository publication capability requires an exact operation".to_string(),
                    )
                })?;
        let capability_token = match &self.workspace_authorization {
            Some(authorization) => {
                let operation = publication_permission
                    .as_deref()
                    .unwrap_or_else(|| workspace_runtime_operation(method, path));
                let worker_id = worker_id_from_remote_path(path);
                Some(match &authorization.authority {
                    #[cfg(unix)]
                    WorkspaceRuntimeAuthority::Postgres(authority)
                        if is_workdir_provider_request(method, path)
                            || publication_permission.is_some() =>
                    {
                        // Publication stays on the admitted provider Host lane and
                        // uses the exact operation/body capability, never a cached
                        // or general Repository write grant.
                        authority.issue_for_workdir_blocking(
                            authorization,
                            method,
                            path,
                            operation,
                            worker_id.as_deref(),
                            body,
                        )?
                    }
                    _ => {
                        authorization.issue(method, path, operation, worker_id.as_deref(), body)?
                    }
                })
            }
            None => None,
        };
        let request = request
            .header(CONTENT_TYPE, "application/json")
            .header(RUNTIME_WORKSPACE_SCOPE_HEADER, &self.workspace_id);
        Ok(
            if let Some(token) = capability_token.as_deref().or(self.bearer_token.as_deref()) {
                request.header(AUTHORIZATION, format!("Bearer {token}"))
            } else {
                request
            },
        )
    }

    fn close_abandoned_workdir_sessions(&self, workdir_id: &str) -> Result<(), WorkdirError> {
        #[cfg(unix)]
        if let Some(WorkspaceRuntimeAuthorization {
            authority: WorkspaceRuntimeAuthority::Postgres(authority),
            ..
        }) = &self.workspace_authorization
        {
            // Session-close requests may also require PG signing. Keep their
            // connection drivers off the legacy per-call runtime.
            return authority
                .run_from_workdir_blocking_lane(confirm_abandoned_remote_sessions(
                    self.workdir_sessions.clone(),
                    workdir_id.to_owned(),
                    self.request_timeout,
                ))
                .map_err(|_| {
                    WorkdirError::Unavailable(runtime_authorization_unavailable().message)
                })?;
        }
        close_abandoned_remote_sessions(
            self.workdir_sessions.clone(),
            workdir_id.to_owned(),
            self.request_timeout,
        )
    }

    fn execute_json<T>(
        &self,
        client: &BlockingHttpClient,
        request: reqwest::blocking::Request,
    ) -> Result<T, RuntimeDiagnostic>
    where
        T: DeserializeOwned + Send + 'static,
    {
        let runtime_id = self.runtime_id.clone();
        let http = client.clone();
        run_blocking_http(move || {
            let response = http
                .execute(request)
                .map_err(|err| remote_reqwest_diagnostic(&runtime_id, err))?;
            let status = response.status();
            if status.is_success() {
                let mut body = Vec::new();
                response
                    .take((MAX_REMOTE_RUNTIME_RESPONSE_BYTES + 1) as u64)
                    .read_to_end(&mut body)
                    .map_err(|_| {
                        diagnostic(
                            "remote_runtime_response_read_failed",
                            HostDiagnosticSeverity::Error,
                            format!(
                                "Remote Runtime response could not be read for '{}'",
                                runtime_id
                            ),
                        )
                    })?;
                if body.len() > MAX_REMOTE_RUNTIME_RESPONSE_BYTES {
                    return Err(diagnostic(
                        "remote_runtime_response_too_large",
                        HostDiagnosticSeverity::Error,
                        format!(
                            "Remote Runtime response exceeded the allowed size for '{}'",
                            runtime_id
                        ),
                    ));
                }
                serde_json::from_slice::<T>(&body).map_err(|_| {
                    diagnostic(
                        "remote_runtime_malformed_response",
                        HostDiagnosticSeverity::Error,
                        format!(
                            "Remote Runtime returned malformed JSON for '{}'",
                            runtime_id
                        ),
                    )
                })
            } else {
                Err(remote_http_status_diagnostic(&runtime_id, status, response))
            }
        })
    }

    fn job_receipt_registry_error(&self, error: RuntimeDiagnostic) -> RuntimeRegistryError {
        if let Some(cause) = error.control {
            RuntimeRegistryError::RuntimeControlFailed {
                runtime_id: self.runtime_id.clone(),
                cause,
                diagnostics: vec![error],
            }
        } else {
            RuntimeRegistryError::RuntimeOperationFailed {
                runtime_id: self.runtime_id.clone(),
                code: error.code,
                message: error.message,
            }
        }
    }

    fn map_worker_summary(
        &self,
        summary: worker_runtime::catalog::WorkerSummary,
    ) -> InternalWorkerSummary {
        let worker_id = summary.worker_ref.worker_id.to_string();
        let profile = embedded_profile_label(&summary.profile);
        let display = worker_display_metadata(
            &worker_id,
            profile.as_deref(),
            summary.display_name.as_deref(),
            false,
        );
        InternalWorkerSummary {
            observation: summary.observation.clone(),
            restore_observation_token: summary.restore_observation_token.clone(),
            lifecycle: Some(summary.lifecycle),
            worker: RuntimeWorkerRef::new(&self.runtime_id, worker_id.clone()),
            host_id: self.host_id.clone(),
            display_name: display.display_name.clone(),
            label: display.display_name,
            profile,
            singleton_key: display.singleton_key,
            tags: display.tags,
            workspace: InternalWorkerWorkspaceSummary {
                visibility: "remote_runtime".to_string(),
                identity: "runtime_registry_worker".to_string(),
                workspace_id: summary.workspace_id.clone(),
            },
            availability: observation_availability(summary.lifecycle, &summary.observation),
            state: embedded_worker_state_label(
                summary.status,
                summary.execution_metadata_available,
            )
            .to_string(),
            execution_reconstructed: false,
            last_finished_submission_request_id: None,
            worker_state: summary.worker_state.clone(),
            last_seen_at: None,
            pinned: false,
            retention_state: "transient".to_string(),
            implementation: InternalWorkerImplementationSummary {
                kind: "remote_worker_runtime".to_string(),
                display_hint: "Backend-proxied remote worker-runtime Worker".to_string(),
            },
            workdir_attachments: summary.workdir_attachments,
            diagnostics: remote_worker_projection_diagnostics(summary.execution_metadata_available),
        }
    }

    fn map_worker_detail(&self, detail: EmbeddedWorkerDetail) -> InternalWorkerSummary {
        let worker_id = detail.worker_id.to_string();
        let profile = embedded_profile_label(&detail.profile);
        let display = worker_display_metadata(
            &worker_id,
            profile.as_deref(),
            detail.display_name.as_deref(),
            false,
        );
        InternalWorkerSummary {
            observation: detail.observation.clone(),
            restore_observation_token: detail.restore_observation_token.clone(),
            lifecycle: Some(detail.lifecycle),
            worker: RuntimeWorkerRef::new(&self.runtime_id, worker_id.clone()),
            host_id: self.host_id.clone(),
            display_name: display.display_name.clone(),
            label: display.display_name,
            profile,
            singleton_key: display.singleton_key,
            tags: display.tags,
            workspace: InternalWorkerWorkspaceSummary {
                visibility: "remote_runtime".to_string(),
                identity: "runtime_registry_worker".to_string(),
                workspace_id: detail.workspace_id.clone(),
            },
            availability: observation_availability(detail.lifecycle, &detail.observation),
            state: embedded_worker_state_label(detail.status, detail.execution_metadata_available)
                .to_string(),
            execution_reconstructed: detail.execution_reconstructed,
            last_finished_submission_request_id: detail.last_finished_submission_request_id.clone(),
            worker_state: detail.worker_state.clone(),
            last_seen_at: None,
            pinned: false,
            retention_state: "transient".to_string(),
            implementation: InternalWorkerImplementationSummary {
                kind: "remote_worker_runtime".to_string(),
                display_hint: "Backend-proxied remote worker-runtime Worker".to_string(),
            },
            workdir_attachments: detail.workdir_attachments,
            diagnostics: remote_worker_projection_diagnostics(detail.execution_metadata_available),
        }
    }

    fn lifecycle_result_from_response(
        &self,
        worker_id: &str,
        response: worker_runtime::catalog::WorkerLifecycleAck,
    ) -> WorkerLifecycleResult {
        WorkerLifecycleResult {
            command: response.command,
            cleanup_failures: Vec::new(),
            replayed: response.replayed,
            state: InternalWorkerOperationState::Accepted,
            worker: RuntimeWorkerRef::new(self.runtime_id.clone(), worker_id.to_string()),
            diagnostics: vec![diagnostic(
                "remote_runtime_lifecycle_accepted",
                HostDiagnosticSeverity::Info,
                format!(
                    "Remote Runtime acknowledged lifecycle operation for '{worker_id}' with status {}",
                    embedded_worker_status_label(response.status)
                ),
            )],
        }
    }
}

impl RemoteWorkerRuntime {
    pub(crate) async fn spawn_remote_worker(
        &self,
        binding: WorkerCreateBinding,
        request: WorkerSpawnRequest,
    ) -> WorkerSpawnResult {
        if matches!(
            request.acceptance,
            WorkerSpawnAcceptanceRequirement::SocketReady
        ) {
            return WorkerSpawnResult {
                failure: None,
                state: InternalWorkerOperationState::Rejected,
                worker: None,
                acceptance_evidence: Vec::new(),
                diagnostics: vec![diagnostic(
                    "remote_runtime_no_socket_ready_acceptance",
                    HostDiagnosticSeverity::Warning,
                    "Remote Runtime v0 exposes backend-proxied REST/WS control, not direct socket readiness".to_string(),
                )],
            };
        }
        let profile = request.profile.clone();
        let profile_source_archive = match profile_source_archive_for_request(&request, &profile) {
            Ok(archive) => archive,
            Err(error) => {
                return WorkerSpawnResult {
                    failure: None,
                    state: InternalWorkerOperationState::Rejected,
                    worker: None,
                    acceptance_evidence: Vec::new(),
                    diagnostics: vec![diagnostic(
                        "remote_workspace_config_invalid",
                        HostDiagnosticSeverity::Error,
                        error,
                    )],
                };
            }
        };
        let profile_source = ProfileSourceArchiveSource::WorkspaceConfig {
            archive: profile_source_archive.reference,
        };
        let workspace_api = match required_worker_workspace_api(&request) {
            Ok(workspace_api) => workspace_api,
            Err(diagnostic) => {
                return WorkerSpawnResult {
                    failure: None,
                    state: InternalWorkerOperationState::Rejected,
                    worker: None,
                    acceptance_evidence: Vec::new(),
                    diagnostics: vec![diagnostic],
                };
            }
        };
        let config_bundle = spawn_config_bundle_ref(&request);
        let create = runtime_create_worker_request(
            binding,
            &request,
            profile_source,
            workspace_api,
            config_bundle,
        );
        let create = match runtime_contract_convert(create) {
            Ok(create) => create,
            Err(diagnostic) => {
                return WorkerSpawnResult {
                    failure: None,
                    state: InternalWorkerOperationState::Rejected,
                    worker: None,
                    acceptance_evidence: Vec::new(),
                    diagnostics: vec![diagnostic],
                };
            }
        };
        let client = match self.runtime_api_client(
            REMOTE_WORKER_CREATE_TIMEOUT,
            MAX_REMOTE_RUNTIME_RESPONSE_BYTES,
        ) {
            Ok(client) => client,
            Err(diagnostic) => {
                return WorkerSpawnResult {
                    failure: None,
                    state: InternalWorkerOperationState::Rejected,
                    worker: None,
                    acceptance_evidence: Vec::new(),
                    diagnostics: vec![diagnostic],
                };
            }
        };
        let received = client.create_worker(create).await;
        match received {
            Ok(response) => {
                match runtime_contract_convert::<_, worker_runtime::catalog::WorkerDetail>(
                    response.worker,
                ) {
                    Ok(worker) => WorkerSpawnResult {
                        failure: None,
                        state: InternalWorkerOperationState::Accepted,
                        worker: Some(self.map_worker_detail(worker)),
                        acceptance_evidence: vec![WorkerSpawnAcceptanceEvidence {
                            kind: "remote_runtime_worker_created".into(),
                            detail: "Runtime create returned a Worker summary".into(),
                        }],
                        diagnostics: Vec::new(),
                    },
                    Err(diagnostic) => WorkerSpawnResult {
                        failure: Some(startup_observation_failure(
                            runtime_api::startup::StartupBoundaryReason::Decode,
                        )),
                        state: InternalWorkerOperationState::Unknown,
                        worker: None,
                        acceptance_evidence: Vec::new(),
                        diagnostics: vec![diagnostic],
                    },
                }
            }
            Err(error) => {
                let failure = runtime_create_client_failure(&error);
                let state = startup_failure_operation_state(&failure);
                let diagnostic = runtime_api_diagnostic(&self.runtime_id, error);
                WorkerSpawnResult {
                    failure: Some(failure),
                    state,
                    worker: None,
                    acceptance_evidence: Vec::new(),
                    diagnostics: vec![diagnostic],
                }
            }
        }
    }
}

impl RemoteWorkerRuntime {
    fn observe_attachment_set(
        &self,
        worker_id: &str,
        attachments: Vec<LogicalWorkdirAttachment>,
        managed: bool,
    ) -> RuntimeAttachmentObservation {
        let attachments = match runtime_contract_convert(attachments) {
            Ok(attachments) => attachments,
            Err(_) => {
                return RuntimeAttachmentObservation {
                    result: None,
                    current_generation: None,
                    cause: Some(RuntimeControlCause::RequestEncodingFailed),
                };
            }
        };
        let request = runtime_api::WorkerWorkdirAttachmentsRequest {
            logical_workdir_attachments: attachments,
        };
        let expected_request = request.clone();
        let expected_worker_id = worker_id.to_string();
        let worker_id = expected_worker_id.clone();
        let observed = self.run_runtime_api_observed(
            self.request_timeout,
            MAX_REMOTE_RUNTIME_RESPONSE_BYTES,
            move |client| async move {
                if managed {
                    client
                        .observe_managed_worker_workdir_attachments(worker_id, request)
                        .await
                } else {
                    client
                        .observe_worker_workdir_attachments(worker_id, request)
                        .await
                }
            },
        );
        match observed {
            Ok(Ok(value))
                if value.worker_ref.worker_id.to_string() == expected_worker_id
                    && value.request == expected_request =>
            {
                RuntimeAttachmentObservation {
                    result: Some(value.result),
                    current_generation: value.current_generation,
                    cause: None,
                }
            }
            Ok(Ok(_)) => RuntimeAttachmentObservation {
                result: None,
                current_generation: None,
                cause: Some(RuntimeControlCause::InvalidResponse),
            },
            Ok(Err(error)) => RuntimeAttachmentObservation {
                result: None,
                current_generation: None,
                cause: match error {
                    runtime_api::client_support::ClientError::Public { error, .. } => {
                        error.control_cause()
                    }
                    _ => None,
                },
            },
            Err(_) => RuntimeAttachmentObservation {
                result: None,
                current_generation: None,
                cause: Some(RuntimeControlCause::ClientSetupFailed),
            },
        }
    }
}

impl WorkspaceWorkerRuntime for RemoteWorkerRuntime {
    fn workdir_session_recovery(&self) -> Option<workdir::http::RemoteWorkdirSessionRegistry> {
        Some(self.workdir_sessions.clone())
    }
    fn runtime_id(&self) -> &str {
        &self.runtime_id
    }

    fn runtime_summary(&self, limit: usize) -> InternalRuntimeSummary {
        match self
            .run_runtime_api(
                self.request_timeout,
                MAX_REMOTE_RUNTIME_RESPONSE_BYTES,
                |client| async move { client.runtime_summary().await },
            )
            .and_then(|value| {
                runtime_contract_convert::<_, worker_runtime::management::RuntimeSummary>(
                    value.runtime,
                )
            }) {
            Ok(response) => InternalRuntimeSummary {
                runtime_id: self.runtime_id.clone(),
                label: response
                    .display_name
                    .unwrap_or_else(|| self.display_name.clone()),
                kind: "remote_worker_runtime".to_string(),
                status: embedded_runtime_status_label(response.status).to_string(),
                source: InternalRuntimeSourceSummary::remote_http(),
                host_ids: if limit == 0 {
                    Vec::new()
                } else {
                    vec![self.host_id.clone()]
                },
                worker_creation_available: response.worker_creation_available,
                os: response.os,
                arch: response.arch,
                diagnostics: Vec::new(),
            },
            Err(diagnostic) => InternalRuntimeSummary {
                runtime_id: self.runtime_id.clone(),
                label: self.display_name.clone(),
                kind: "remote_worker_runtime".to_string(),
                status: self.cached_status.clone(),
                source: InternalRuntimeSourceSummary::remote_http(),
                host_ids: if limit == 0 {
                    Vec::new()
                } else {
                    vec![self.host_id.clone()]
                },
                worker_creation_available: self.cached_worker_creation_available,
                os: self.cached_os.clone(),
                arch: self.cached_arch.clone(),
                diagnostics: vec![diagnostic],
            },
        }
    }

    fn ping(&self) -> Result<RuntimeHttpPingResponse, RuntimePingFailure> {
        let workspace_id = self.workspace_id.clone();
        self.run_runtime_api(
            self.request_timeout,
            MAX_RUNTIME_PING_RESPONSE_BYTES,
            move |client| async move { client.ping(workspace_id).await },
        )
        .and_then(runtime_contract_convert)
        .map_err(|diagnostic| {
            let kind = if diagnostic.code.contains("auth") {
                RuntimePingFailureKind::Authentication
            } else if diagnostic.code.contains("network_unreachable") {
                RuntimePingFailureKind::NetworkUnreachable
            } else if diagnostic.code.contains("timeout") {
                RuntimePingFailureKind::Timeout
            } else if diagnostic.code.contains("invalid_response")
                || diagnostic.code.contains("response_too_large")
            {
                RuntimePingFailureKind::MalformedResponse
            } else {
                RuntimePingFailureKind::TlsOrTransport
            };
            let (code, message) = match kind {
                RuntimePingFailureKind::Authentication => (
                    "runtime_ping_authentication_failed",
                    "Runtime rejected ping authentication",
                ),
                RuntimePingFailureKind::NetworkUnreachable => (
                    "runtime_ping_network_unreachable",
                    "Runtime could not be reached",
                ),
                RuntimePingFailureKind::Timeout => {
                    ("runtime_ping_timeout", "Runtime ping timed out")
                }
                RuntimePingFailureKind::MalformedResponse => (
                    "runtime_ping_malformed_response",
                    "Runtime ping returned a malformed response",
                ),
                _ => (
                    "runtime_ping_transport_failed",
                    "Runtime ping transport failed",
                ),
            };
            RuntimePingFailure::new(kind, code, message)
        })
    }

    fn list_hosts(&self, limit: usize) -> RuntimeList<InternalHostSummary> {
        if limit == 0 {
            return RuntimeList::new(Vec::new(), Vec::new());
        }
        RuntimeList::new(
            vec![InternalHostSummary {
                runtime_id: self.runtime_id.clone(),
                host_id: self.host_id.clone(),
                label: self.display_name.clone(),
                kind: REMOTE_HOST_KIND.to_string(),
                status: "configured".to_string(),
                observed_at: Utc::now().to_rfc3339(),
                last_seen_at: None,
                os: self.cached_os.clone(),
                arch: self.cached_arch.clone(),
                diagnostics: Vec::new(),
            }],
            Vec::new(),
        )
    }

    fn list_workers(&self, limit: usize) -> RuntimeList<InternalWorkerSummary> {
        if limit == 0 {
            return RuntimeList::new(Vec::new(), Vec::new());
        }
        match self
            .run_runtime_api(
                self.request_timeout,
                MAX_REMOTE_RUNTIME_RESPONSE_BYTES,
                |client| async move {
                    client
                        .list_workers(runtime_api::WorkerListQuery::default())
                        .await
                },
            )
            .and_then(|value| {
                runtime_contract_convert::<_, Vec<worker_runtime::catalog::WorkerSummary>>(
                    value.workers,
                )
            }) {
            Ok(response) => RuntimeList::new(
                response
                    .into_iter()
                    .take(limit)
                    .map(|worker| self.map_worker_summary(worker))
                    .collect(),
                Vec::new(),
            ),
            Err(diagnostic) => RuntimeList::new(Vec::new(), vec![diagnostic]),
        }
    }

    fn list_stopped_workers(&self, limit: usize) -> RuntimeList<InternalWorkerSummary> {
        if limit == 0 {
            return RuntimeList::new(Vec::new(), Vec::new());
        }
        match self
            .run_runtime_api(
                self.request_timeout,
                MAX_REMOTE_RUNTIME_RESPONSE_BYTES,
                |client| async move {
                    client
                        .list_workers(runtime_api::WorkerListQuery {
                            status: Some(runtime_api::WorkerStatusFilter::Stopped),
                        })
                        .await
                },
            )
            .and_then(|value| {
                runtime_contract_convert::<_, Vec<worker_runtime::catalog::WorkerSummary>>(
                    value.workers,
                )
            }) {
            Ok(response) => RuntimeList::new(
                response
                    .into_iter()
                    .take(limit)
                    .map(|worker| self.map_worker_summary(worker))
                    .collect(),
                Vec::new(),
            ),
            Err(diagnostic) => RuntimeList::new(Vec::new(), vec![diagnostic]),
        }
    }

    fn worker(&self, worker_id: &str) -> WorkerLookupResult {
        let worker_id_owned = worker_id.to_string();
        match self.run_runtime_api_typed(
            self.request_timeout,
            MAX_REMOTE_RUNTIME_RESPONSE_BYTES,
            move |client| async move { client.get_worker(worker_id_owned).await },
        ) {
            Ok(value)
                if value.worker.worker_id != value.worker.worker_ref.worker_id
                    || value.worker.worker_id.to_string() != worker_id =>
            {
                WorkerLookupResult::failed(RuntimeControlCause::InvalidResponse, vec![])
            }
            Ok(value) => {
                match runtime_contract_convert::<_, worker_runtime::catalog::WorkerDetail>(
                    value.worker,
                ) {
                    Ok(detail) => WorkerLookupResult::found(self.map_worker_detail(detail)),
                    Err(diagnostic) => WorkerLookupResult::failed(
                        RuntimeControlCause::InvalidResponse,
                        vec![diagnostic],
                    ),
                }
            }
            Err(RemoteRuntimeApiError::ClientSetup(diagnostic)) => {
                WorkerLookupResult::failed(RuntimeControlCause::ClientSetupFailed, vec![diagnostic])
            }
            Err(RemoteRuntimeApiError::Client(error)) => {
                // Classify the original typed error BEFORE producing any presentation.
                let cause = remote_lookup_cause(&error);
                WorkerLookupResult::from_cause(
                    cause,
                    vec![runtime_api_diagnostic(&self.runtime_id, error)],
                )
            }
        }
    }

    fn coordinate_worker_restore(
        &self,
        worker_id: &str,
        request: runtime_api::WorkerRestoreCoordinationRequest,
    ) -> Result<
        (
            Option<InternalWorkerRestoreResult>,
            Option<runtime_api::WorkerRestorePreparation>,
        ),
        RuntimeDiagnostic,
    > {
        let worker_id = worker_id.to_string();
        let response = self.run_runtime_api(
            self.request_timeout,
            MAX_REMOTE_RUNTIME_RESPONSE_BYTES,
            move |client| async move { client.coordinate_worker_restore(worker_id, request).await },
        )?;
        let result = response
            .result
            .map(|result| -> Result<_, RuntimeDiagnostic> {
                let worker = result
                    .worker
                    .map(runtime_contract_convert::<_, worker_runtime::catalog::WorkerDetail>)
                    .transpose()?;
                let state =
                    runtime_contract_convert::<_, server_api::WorkerRestoreState>(result.state)?;
                Ok(InternalWorkerRestoreResult {
                    control: result.control,
                    startup: result.startup.and_then(internal_startup_transfer),
                    state,
                    worker: worker.map(|detail| self.map_worker_detail(detail)),
                    diagnostics: match (result.reason_code, result.message) {
                        (Some(code), Some(message)) => {
                            vec![diagnostic(code, HostDiagnosticSeverity::Warning, message)]
                        }
                        _ => Vec::new(),
                    },
                })
            })
            .transpose()?;
        Ok((result, response.preparation))
    }

    fn restore_worker(
        &self,
        worker_id: &str,
        request: runtime_api::WorkerRestoreRequest,
    ) -> InternalWorkerRestoreResult {
        let worker_id_owned = worker_id.to_string();
        match self
            .run_runtime_api(
                self.request_timeout,
                MAX_REMOTE_RUNTIME_RESPONSE_BYTES,
                move |client| async move { client.restore_worker(worker_id_owned, request).await },
            )
            .and_then(|value| {
                let worker = value
                    .worker
                    .map(runtime_contract_convert::<_, worker_runtime::catalog::WorkerDetail>)
                    .transpose()?;
                Ok((
                    value.state,
                    worker,
                    value.reason_code,
                    value.message,
                    value.control,
                    value.startup,
                ))
            }) {
            Ok((state, worker, reason_code, message, control, startup)) => {
                let diagnostics = match (reason_code, message) {
                    (Some(code), Some(message)) => {
                        vec![diagnostic(code, HostDiagnosticSeverity::Warning, message)]
                    }
                    _ => Vec::new(),
                };
                InternalWorkerRestoreResult {
                    control,
                    startup: startup.and_then(internal_startup_transfer),
                    state: match state {
                        runtime_api::WorkerRestoreState::Accepted => {
                            server_api::WorkerRestoreState::Accepted
                        }
                        runtime_api::WorkerRestoreState::Rejected => {
                            server_api::WorkerRestoreState::Rejected
                        }
                        runtime_api::WorkerRestoreState::RolledBack => {
                            server_api::WorkerRestoreState::RolledBack
                        }
                        runtime_api::WorkerRestoreState::Superseded => {
                            server_api::WorkerRestoreState::Superseded
                        }
                        runtime_api::WorkerRestoreState::ReconciliationRequired => {
                            server_api::WorkerRestoreState::ReconciliationRequired
                        }
                    },
                    worker: worker.map(|worker| self.map_worker_detail(worker)),
                    diagnostics,
                }
            }
            Err(diagnostic) => InternalWorkerRestoreResult {
                control: diagnostic.control,
                startup: diagnostic.startup.clone(),
                // A transport/protocol failure cannot prove that the Runtime
                // rejected before side effects. Preserve uncertainty.
                state: server_api::WorkerRestoreState::ReconciliationRequired,
                worker: None,
                diagnostics: vec![diagnostic],
            },
        }
    }

    fn replace_worker_workspace_api(
        &self,
        worker_id: &str,
        workspace_api: WorkspaceApiRef,
    ) -> WorkerWorkspaceApiResult {
        let request = match runtime_contract_convert(workspace_api) {
            Ok(workspace_api) => runtime_api::WorkerWorkspaceApiRequest { workspace_api },
            Err(diagnostic) => {
                return WorkerWorkspaceApiResult {
                    state: InternalWorkerOperationState::Rejected,
                    worker: None,
                    diagnostics: vec![diagnostic],
                };
            }
        };
        let worker_id = worker_id.to_string();
        match self
            .run_runtime_api(
                self.request_timeout,
                MAX_REMOTE_RUNTIME_RESPONSE_BYTES,
                move |client| async move {
                    client
                        .replace_worker_workspace_api(worker_id, request)
                        .await
                },
            )
            .and_then(|value| {
                runtime_contract_convert::<_, worker_runtime::catalog::WorkerDetail>(value.worker)
            }) {
            Ok(response) => WorkerWorkspaceApiResult {
                state: InternalWorkerOperationState::Accepted,
                worker: Some(self.map_worker_detail(response)),
                diagnostics: Vec::new(),
            },
            Err(diagnostic) => WorkerWorkspaceApiResult {
                state: InternalWorkerOperationState::Rejected,
                worker: None,
                diagnostics: vec![diagnostic],
            },
        }
    }

    fn replace_worker_workdir_attachments(
        &self,
        worker_id: &str,
        attachments: Vec<LogicalWorkdirAttachment>,
    ) -> RuntimeOperationResponse {
        let workdir_attachments = match runtime_contract_convert(attachments) {
            Ok(attachments) => attachments,
            Err(diagnostic) => {
                return RuntimeOperationResponse::attachment_failure(
                    Some(RuntimeControlCause::RequestEncodingFailed),
                    diagnostic,
                );
            }
        };
        let request = runtime_api::WorkerWorkdirAttachmentsRequest {
            logical_workdir_attachments: workdir_attachments,
        };
        let worker_id = worker_id.to_string();
        let observed = self.run_runtime_api_observed(
            self.request_timeout,
            MAX_REMOTE_RUNTIME_RESPONSE_BYTES,
            move |client| async move {
                client
                    .replace_worker_workdir_attachments(worker_id, request)
                    .await
            },
        );
        match observed {
            Ok(Ok(value)) => {
                match runtime_contract_convert::<_, worker_runtime::catalog::WorkerDetail>(
                    value.worker,
                ) {
                    Ok(response) => RuntimeOperationResponse {
                        status: RuntimeOperationStatus::Accepted,
                        cause: None,
                        worker: Some(self.map_worker_detail(response)),
                        diagnostics: Vec::new(),
                    },
                    // The mutation returned success but its result is unreadable.
                    // Do not turn conversion failure into rejection or compensate.
                    Err(diagnostic) => RuntimeOperationResponse::attachment_failure(
                        Some(RuntimeControlCause::InvalidResponse),
                        diagnostic,
                    ),
                }
            }
            Ok(Err(error)) => {
                let cause = match &error {
                    runtime_api::client_support::ClientError::Public { error, .. } => {
                        error.control_cause()
                    }
                    // Keep absence of owner cause; do not reconstruct it from
                    // legacy codes, HTTP status, diagnostic text or categories.
                    _ => None,
                };
                let diagnostic = match cause {
                    Some(cause) => diagnostic(
                        cause.reason(),
                        HostDiagnosticSeverity::Error,
                        cause.explanation(),
                    ),
                    None => runtime_api_diagnostic(&self.runtime_id, error),
                };
                RuntimeOperationResponse::attachment_failure(cause, diagnostic)
            }
            Err(diagnostic) => RuntimeOperationResponse::attachment_failure(
                Some(RuntimeControlCause::ClientSetupFailed),
                diagnostic,
            ),
        }
    }

    fn observe_worker_workdir_attachments(
        &self,
        worker_id: &str,
        attachments: Vec<LogicalWorkdirAttachment>,
    ) -> RuntimeAttachmentObservation {
        self.observe_attachment_set(worker_id, attachments, false)
    }

    fn observe_managed_worker_workdir_attachments(
        &self,
        worker_id: &str,
        attachments: Vec<LogicalWorkdirAttachment>,
    ) -> RuntimeAttachmentObservation {
        self.observe_attachment_set(worker_id, attachments, true)
    }

    fn observe_worker_workdir_route(
        &self,
        worker_id: &str,
        request: runtime_api::WorkerWorkdirRouteObservationRequest,
    ) -> RuntimeWorkerRouteObservation {
        let expected = request.clone();
        let id = worker_id.to_owned();
        match self.run_runtime_api_observed(
            self.request_timeout,
            MAX_REMOTE_RUNTIME_RESPONSE_BYTES,
            move |client| async move { client.observe_worker_workdir_route(id, request).await },
        ) {
            Ok(Ok(observation))
                if observation.worker_ref.worker_id.to_string() == worker_id
                    && observation.alias == expected.alias
                    && !observation.runtime_owner.trim().is_empty() =>
            {
                RuntimeWorkerRouteObservation {
                    observation: Some(observation),
                    cause: None,
                }
            }
            result => RuntimeWorkerRouteObservation {
                observation: None,
                cause: Some(match result {
                    Ok(Err(error)) => remote_control_cause(&error),
                    Err(_) => RuntimeControlCause::ClientSetupFailed,
                    _ => RuntimeControlCause::InvalidResponse,
                }),
            },
        }
    }

    fn reserve_worker_workdir_change(
        &self,
        worker_id: &str,
        reservation: runtime_api::WorkerWorkdirRouteReservationRequest,
    ) -> RuntimeOperationResponse {
        let expected = reservation.clone();
        let id = worker_id.to_owned();
        match self.run_runtime_api_observed(self.request_timeout, MAX_REMOTE_RUNTIME_RESPONSE_BYTES,
            move |client| async move { client.reserve_worker_workdir_change(id, reservation).await }) {
            Ok(Ok(reserved)) => route_reservation_response(worker_id, &expected, reserved),
            // A public error can follow a durable admission write. Only the
            // completed typed Rejected response above proves no pending route.
            Ok(Err(error)) => uncertain_reservation(remote_control_cause(&error)),
            Err(_) => uncertain_reservation(RuntimeControlCause::ClientSetupFailed),
        }
    }

    fn apply_worker_workdir_attachments_operation(
        &self,
        worker_id: &str,
        request: runtime_api::WorkerWorkdirAttachmentsOperationRequest,
    ) -> RuntimeAttachmentOperationResponse {
        let expected = request.clone();
        let id = worker_id.to_string();
        match self.run_runtime_api_observed(
            self.request_timeout,
            MAX_REMOTE_RUNTIME_RESPONSE_BYTES,
            move |client| async move {
                client
                    .apply_worker_workdir_attachments_operation(id, request)
                    .await
            },
        ) {
            Ok(Ok(receipt)) => {
                RuntimeAttachmentOperationResponse::received(worker_id, &expected, receipt)
            }
            Ok(Err(error)) => RuntimeAttachmentOperationResponse::failure(match error {
                runtime_api::client_support::ClientError::Public { error, .. } => {
                    error.control_cause()
                }
                _ => None,
            }),
            Err(_) => RuntimeAttachmentOperationResponse::failure(Some(
                RuntimeControlCause::ClientSetupFailed,
            )),
        }
    }

    fn apply_reserved_worker_workdir_change(
        &self,
        worker_id: &str,
        request: runtime_api::WorkerWorkdirAttachmentsOperationRequest,
    ) -> RuntimeAttachmentOperationResponse {
        let expected = request.clone();
        let id = worker_id.to_string();
        match self.run_runtime_api_observed(
            self.request_timeout,
            MAX_REMOTE_RUNTIME_RESPONSE_BYTES,
            move |client| async move {
                client
                    .apply_reserved_worker_workdir_change(id, request)
                    .await
            },
        ) {
            Ok(Ok(receipt)) => {
                RuntimeAttachmentOperationResponse::received(worker_id, &expected, receipt)
            }
            Ok(Err(error)) => {
                let mut failure =
                    RuntimeAttachmentOperationResponse::failure(Some(remote_control_cause(&error)));
                if !matches!(&error, runtime_api::client_support::ClientError::Public {error,..} if error.control_cause().is_some())
                {
                    failure.response.status = RuntimeOperationStatus::Unknown;
                }
                failure
            }
            Err(_) => RuntimeAttachmentOperationResponse::failure(Some(
                RuntimeControlCause::ClientSetupFailed,
            )),
        }
    }

    fn settle_reserved_worker_workdir_change(
        &self,
        worker_id: &str,
        request: runtime_api::WorkerWorkdirRouteSettlementRequest,
    ) -> RuntimeOperationResponse {
        let expected = request.clone();
        let id = worker_id.to_string();
        match self.run_runtime_api_observed(
            self.request_timeout,
            MAX_REMOTE_RUNTIME_RESPONSE_BYTES,
            move |client| async move {
                client
                    .settle_reserved_worker_workdir_change(id, request)
                    .await
            },
        ) {
            Ok(Ok(settled)) => workdir_change_settled_response(worker_id, &expected, settled),
            Ok(Err(error)) => {
                RuntimeAttachmentOperationResponse::failure(Some(remote_control_cause(&error)))
                    .response
            }
            Err(_) => {
                RuntimeAttachmentOperationResponse::failure(Some(
                    RuntimeControlCause::ClientSetupFailed,
                ))
                .response
            }
        }
    }

    fn observe_worker_workdir_attachments_operation(
        &self,
        worker_id: &str,
        request: runtime_api::WorkerWorkdirAttachmentsOperationRequest,
    ) -> RuntimeAttachmentOperationObservation {
        let expected = request.clone();
        let id = worker_id.to_string();
        match self.run_runtime_api_observed(
            self.request_timeout,
            MAX_REMOTE_RUNTIME_RESPONSE_BYTES,
            move |client| async move {
                client
                    .observe_worker_workdir_attachments_operation(id, request)
                    .await
            },
        ) {
            Ok(Ok(observation)) => {
                RuntimeAttachmentOperationObservation::received(worker_id, &expected, observation)
            }
            Ok(Err(error)) => RuntimeAttachmentOperationObservation {
                observation: None,
                cause: Some(remote_control_cause(&error)),
            },
            Err(_) => RuntimeAttachmentOperationObservation {
                observation: None,
                cause: Some(RuntimeControlCause::ClientSetupFailed),
            },
        }
    }

    fn create_working_directory(
        &self,
        request: WorkingDirectoryRequest,
    ) -> RuntimeWorkingDirectoryResult {
        match self.post_json_with_timeout::<_, RuntimeHttpWorkingDirectoryResponse>(
            "/v1/working-directories",
            &request,
            Some(REMOTE_WORKING_DIRECTORY_CREATE_TIMEOUT),
        ) {
            Ok(response) => RuntimeWorkingDirectoryResult {
                state: InternalWorkerOperationState::Accepted,
                working_directory: Some(response.working_directory),
                diagnostics: Vec::new(),
            },
            Err(diagnostic) => RuntimeWorkingDirectoryResult {
                state: InternalWorkerOperationState::Rejected,
                working_directory: None,
                diagnostics: vec![bind_workdir_diagnostic(
                    workdir::management_failure::WorkdirManagementOperation::Create,
                    diagnostic,
                )],
            },
        }
    }

    fn authorize_working_directory_repository_access(
        &self,
        request: WorkingDirectoryRepositoryAccessRequest,
    ) -> std::result::Result<(), Error> {
        self.post_json::<_, RuntimeHttpRepositoryAccessResponse>(
            "/v1/working-directories/repository-access",
            &request,
        )
        .map(|_| ())
        .map_err(|diagnostic| Error::RegistryInconsistency(diagnostic.message))
    }

    fn probe_ssh_host_keys(
        &self,
        request: SshHostKeyProbeRequest,
    ) -> std::result::Result<SshHostKeyProbeResponse, Error> {
        self.post_json::<_, SshHostKeyProbeResponse>(SSH_HOST_KEY_PROBE_PATH, &request)
            .map_err(|diagnostic| Error::RuntimeOperationFailed {
                runtime_id: self.runtime_id.clone(),
                code: diagnostic.code,
                message: diagnostic.message,
            })
    }

    fn observe_repository_ref(
        &self,
        request: RepositoryRefObservationRequest,
    ) -> std::result::Result<RepositoryRefObservation, Error> {
        self.post_json::<_, RepositoryRefObservation>("/v1/repository-refs/observe", &request)
            .map_err(|diagnostic| Error::RuntimeOperationFailed {
                runtime_id: self.runtime_id.clone(),
                code: diagnostic.code,
                message: diagnostic.message,
            })
    }

    fn publish_repository_source(
        &self,
        request: RepositoryPublicationRequest,
    ) -> Result<RepositoryPublicationResult, PublicationDispatchError> {
        self.post_repository_publication(
            runtime_api::RUNTIME_ROUTE_REPOSITORY_PUBLICATIONS_PUBLISH,
            request,
        )
    }

    fn list_working_directories(&self) -> RuntimeList<WorkingDirectoryStatus> {
        match self.get_json::<RuntimeHttpWorkingDirectoriesResponse>("/v1/working-directories") {
            Ok(response) => RuntimeList::new(response.working_directories, Vec::new()),
            Err(diagnostic) => RuntimeList::new(
                Vec::new(),
                vec![bind_workdir_diagnostic(
                    workdir::management_failure::WorkdirManagementOperation::List,
                    diagnostic,
                )],
            ),
        }
    }

    fn working_directory(&self, working_directory_id: &str) -> RuntimeWorkingDirectoryResult {
        match self.get_json::<RuntimeHttpWorkingDirectoryResponse>(&format!(
            "/v1/working-directories/{working_directory_id}"
        )) {
            Ok(response) => RuntimeWorkingDirectoryResult {
                state: InternalWorkerOperationState::Accepted,
                working_directory: Some(response.working_directory),
                diagnostics: Vec::new(),
            },
            Err(diagnostic) => RuntimeWorkingDirectoryResult {
                state: InternalWorkerOperationState::Rejected,
                working_directory: None,
                diagnostics: vec![bind_workdir_diagnostic(
                    workdir::management_failure::WorkdirManagementOperation::Detail,
                    diagnostic,
                )],
            },
        }
    }

    fn filesystem_capacity<'a>(
        &'a self,
        id: &'a str,
        request: workdir::FilesystemCapacityRequest,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<workdir::FilesystemCapacityResult, WorkdirError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(filesystem_capacity::remote(self, id, request))
    }

    fn open_workdir_session<'a>(
        &'a self,
        working_directory_id: &'a str,
        owner_worker_id: Option<&'a str>,
    ) -> Pin<
        Box<dyn Future<Output = Result<workdir::WorkdirSessionHandle, WorkdirError>> + Send + 'a>,
    > {
        Box::pin(async move {
            let session = RemoteWorkerRuntime::open_workdir_session(
                self,
                working_directory_id,
                owner_worker_id,
            )
            .await?;
            Ok(Arc::new(session) as workdir::WorkdirSessionHandle)
        })
    }

    fn open_owned_workdir_session<'a>(
        &'a self,
        workdir_id: &'a str,
        owner_worker_id: Option<&'a str>,
        owner: workdir::http::RemoteWorkdirSessionOwner,
    ) -> Pin<Box<dyn Future<Output = Result<WorkdirSessionHandle, WorkdirError>> + Send + 'a>> {
        Box::pin(async move {
            Ok(Arc::new(
                self.open_owned_session(workdir_id, owner_worker_id, Some(owner), None, None)
                    .await?,
            ) as WorkdirSessionHandle)
        })
    }

    fn open_profile_workdir_session<'a>(
        &'a self,
        id: &'a str,
        owner: workdir::http::RemoteWorkdirSessionOwner,
        policy: workdir::http::ProviderWorkdirSourcePolicy,
    ) -> Pin<Box<dyn Future<Output = Result<WorkdirSessionHandle, WorkdirError>> + Send + 'a>> {
        Box::pin(async move {
            let owner_worker_id =
                (owner.worker_runtime_id == self.runtime_id).then_some(owner.worker_id.as_str());
            Ok(Arc::new(
                self.open_owned_session(
                    id,
                    owner_worker_id,
                    Some(owner.clone()),
                    None,
                    Some(policy),
                )
                .await?,
            ) as WorkdirSessionHandle)
        })
    }

    fn open_prepared_workdir_session<'a>(
        &'a self,
        binding: workdir::http::PreparedWorkdirSessionBinding,
    ) -> Pin<Box<dyn Future<Output = Result<WorkdirSessionHandle, WorkdirError>> + Send + 'a>> {
        Box::pin(async move {
            let owner = workdir::http::RemoteWorkdirSessionOwner {
                worker_runtime_id: binding.worker_runtime_id.clone(),
                worker_id: binding.worker_id.clone(),
                attachment_connection_id: binding.connection_id.clone(),
            };
            Ok(Arc::new(
                self.open_owned_session(
                    &binding.working_directory_id,
                    Some(&binding.worker_id),
                    Some(owner),
                    Some(binding.clone()),
                    Some(binding.source_policy.clone()),
                )
                .await?,
            ) as WorkdirSessionHandle)
        })
    }

    fn cleanup_working_directory(
        &self,
        working_directory_id: &str,
        discard_partial: bool,
    ) -> RuntimeWorkingDirectoryResult {
        if let Err(error) = self.close_abandoned_workdir_sessions(working_directory_id) {
            return unconfirmed_workdir_session_cleanup(error);
        }
        let mut path = format!("/v1/working-directories/{working_directory_id}");
        if discard_partial {
            path.push_str("?discard_partial=true");
        }
        // Client defaults apply at execution, not at RequestBuilder creation.
        match self.send_json_with_client::<RuntimeHttpWorkingDirectoryResponse>(
            &self.workdir_cleanup_http,
            &path,
            "DELETE",
            &[],
            self.workdir_cleanup_http.delete(self.endpoint(&path)),
        ) {
            Ok(response) => RuntimeWorkingDirectoryResult {
                state: InternalWorkerOperationState::Accepted,
                working_directory: Some(response.working_directory),
                diagnostics: Vec::new(),
            },
            Err(diagnostic) => RuntimeWorkingDirectoryResult {
                state: InternalWorkerOperationState::Rejected,
                working_directory: None,
                diagnostics: vec![bind_workdir_diagnostic(
                    workdir::management_failure::WorkdirManagementOperation::Cleanup,
                    diagnostic,
                )],
            },
        }
    }

    fn spawn_worker(
        &self,
        binding: WorkerCreateBinding,
        request: WorkerSpawnRequest,
    ) -> WorkerSpawnResult {
        let remote = self.clone();
        run_blocking_http(move || {
            match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime.block_on(remote.spawn_remote_worker(binding, request)),
                Err(_) => WorkerSpawnResult {
                    failure: Some(startup_observation_failure(
                        runtime_api::startup::StartupBoundaryReason::Transport,
                    )),
                    state: InternalWorkerOperationState::Unknown,
                    worker: None,
                    acceptance_evidence: Vec::new(),
                    diagnostics: vec![diagnostic(
                        "remote_runtime_client_build_failed",
                        HostDiagnosticSeverity::Error,
                        "Runtime request executor is unavailable",
                    )],
                },
            }
        })
    }

    fn observe_workspace_prompt_projection(
        &self,
        projection: worker::WorkspacePromptProjection,
    ) -> Result<(), RuntimeControlCause> {
        self.post_workspace_prompt_projection(projection)
    }

    fn sync_config_bundle(&self, bundle: ConfigBundle) -> ConfigBundleSyncResult {
        let request = RuntimeHttpConfigBundleSyncRequest { bundle };
        match self.post_json::<_, RuntimeHttpConfigBundleAvailabilityResponse>(
            "/v1/config-bundles",
            &request,
        ) {
            Ok(response) => ConfigBundleSyncResult {
                state: InternalWorkerOperationState::Accepted,
                availability: Some(response.availability),
                diagnostics: Vec::new(),
            },
            Err(diagnostic) => ConfigBundleSyncResult {
                state: InternalWorkerOperationState::Rejected,
                availability: None,
                diagnostics: vec![diagnostic],
            },
        }
    }

    fn check_config_bundle(&self, reference: ConfigBundleRef) -> ConfigBundleCheckResult {
        let path = Self::bundle_availability_path(&reference);
        match self.get_json::<RuntimeHttpConfigBundleAvailabilityResponse>(&path) {
            Ok(response) => ConfigBundleCheckResult {
                state: InternalWorkerOperationState::Accepted,
                availability: Some(response.availability),
                diagnostics: Vec::new(),
            },
            Err(diagnostic) => ConfigBundleCheckResult {
                state: InternalWorkerOperationState::Rejected,
                availability: None,
                diagnostics: vec![diagnostic],
            },
        }
    }

    fn coordinate_worker_stop(
        &self,
        worker_id: &str,
        request: WorkerLifecycleRequest,
    ) -> Result<runtime_api::WorkerStopOutcome, RuntimeDiagnostic> {
        let worker_id = worker_id.to_string();
        let request = runtime_api::WorkerLifecycleRequest {
            reason: request.reason,
            stop_intent: request.stop_intent,
        };
        self.run_runtime_api(
            self.request_timeout,
            MAX_REMOTE_RUNTIME_RESPONSE_BYTES,
            move |client| async move { client.coordinate_worker_stop(worker_id, request).await },
        )
    }

    fn lookup_job_worker_creation(
        &self,
        worker_id: &str,
        create_fingerprint: &str,
        binding: &worker_runtime::catalog::BackendJobExecutionBinding,
    ) -> Result<Option<InternalWorkerSummary>, RuntimeRegistryError> {
        let target = worker_id.to_owned();
        let result = (|| {
            let request = runtime_api::BackendJobWorkerCreationLookupRequest {
                workspace_id: self.workspace_id.clone(),
                create_fingerprint: create_fingerprint.to_owned(),
                backend_job: runtime_contract_convert(binding)?,
            };
            let value = self.run_runtime_api(
                self.request_timeout,
                MAX_REMOTE_RUNTIME_RESPONSE_BYTES,
                move |client| async move {
                    client
                        .lookup_backend_job_worker_creation(target, request)
                        .await
                },
            )?;
            let Some(worker) = value.worker else {
                return Ok(None);
            };
            if worker.worker_id.to_string() != worker_id
                || worker.worker_ref.worker_id != worker.worker_id
                || worker.workspace_id.as_deref() != Some(self.workspace_id.as_str())
                || !worker.execution_metadata_available
            {
                return Err(diagnostic(
                    "job_creation_receipt_mismatch",
                    HostDiagnosticSeverity::Error,
                    "Runtime Job creation receipt does not match the requested Worker",
                ));
            }
            let mut worker: EmbeddedWorkerDetail = runtime_contract_convert(worker)?;
            worker.execution_reconstructed = value.execution_reconstructed;
            Ok(Some(self.map_worker_detail(worker)))
        })();
        result.map_err(|error| self.job_receipt_registry_error(error))
    }

    fn backend_job_termination(
        &self,
        worker_id: &str,
    ) -> Result<Option<worker_runtime::execution::WorkerExecutionTermination>, RuntimeRegistryError>
    {
        let target = worker_id.to_owned();
        let request = runtime_api::BackendJobWorkerTerminationLookupRequest {
            workspace_id: self.workspace_id.clone(),
        };
        let result = self
            .run_runtime_api(
                self.request_timeout,
                MAX_REMOTE_RUNTIME_RESPONSE_BYTES,
                move |client| async move {
                    client
                        .lookup_backend_job_worker_termination(target, request)
                        .await
                },
            )
            .and_then(|value| {
                if value
                    .termination
                    .as_ref()
                    .is_some_and(|receipt| receipt.worker_ref.worker_id.to_string() != worker_id)
                {
                    return Err(diagnostic(
                        "job_termination_receipt_mismatch",
                        HostDiagnosticSeverity::Error,
                        "Runtime Job termination receipt does not match the requested Worker",
                    ));
                }
                runtime_contract_convert(value.termination)
            });
        result.map_err(|error| self.job_receipt_registry_error(error))
    }

    fn worker_stop_outcome(
        &self,
        worker_id: &str,
        request: WorkerLifecycleRequest,
    ) -> Result<runtime_api::WorkerStopOutcome, RuntimeDiagnostic> {
        let worker_id = worker_id.to_string();
        let request = runtime_api::WorkerLifecycleRequest {
            reason: request.reason,
            stop_intent: request.stop_intent,
        };
        self.run_runtime_api(
            self.request_timeout,
            MAX_REMOTE_RUNTIME_RESPONSE_BYTES,
            move |client| async move { client.worker_stop_outcome(worker_id, request).await },
        )
    }

    fn stop_worker(
        &self,
        worker_id: &str,
        request: WorkerLifecycleRequest,
    ) -> WorkerLifecycleResult {
        let body = runtime_api::WorkerLifecycleRequest {
            reason: request.reason,
            stop_intent: request.stop_intent,
        };
        let worker_id_owned = worker_id.to_string();
        match self
            .run_runtime_api(
                self.request_timeout,
                MAX_REMOTE_RUNTIME_RESPONSE_BYTES,
                move |client| async move { client.stop_worker(worker_id_owned, body).await },
            )
            .and_then(|value| {
                runtime_contract_convert::<_, worker_runtime::catalog::WorkerLifecycleAck>(
                    value.ack,
                )
            }) {
            Ok(response) => self.lifecycle_result_from_response(worker_id, response),
            Err(diagnostic) => remote_lifecycle_rejected(&self.runtime_id, worker_id, diagnostic),
        }
    }

    fn cancel_worker_operation(
        &self,
        worker_id: &str,
        request: runtime_api::WorkerCancelRequest,
    ) -> Result<runtime_api::WorkerCancelResult, RuntimeDiagnostic> {
        let worker_id = worker_id.to_owned();
        self.run_runtime_api(
            self.request_timeout,
            MAX_REMOTE_RUNTIME_RESPONSE_BYTES,
            move |client| async move { client.cancel_worker_operation(worker_id, request).await },
        )
    }

    fn worker_cancel_outcome(
        &self,
        worker_id: &str,
        request: runtime_api::WorkerCancelRequest,
    ) -> Result<runtime_api::WorkerCancelResult, RuntimeDiagnostic> {
        let worker_id = worker_id.to_owned();
        self.run_runtime_api(
            self.request_timeout,
            MAX_REMOTE_RUNTIME_RESPONSE_BYTES,
            move |client| async move { client.worker_cancel_outcome(worker_id, request).await },
        )
    }

    fn cancel_worker(
        &self,
        worker_id: &str,
        request: WorkerLifecycleRequest,
    ) -> WorkerLifecycleResult {
        let body = runtime_api::WorkerLifecycleRequest {
            reason: request.reason,
            stop_intent: request.stop_intent,
        };
        let worker_id_owned = worker_id.to_string();
        match self
            .run_runtime_api(
                self.request_timeout,
                MAX_REMOTE_RUNTIME_RESPONSE_BYTES,
                move |client| async move { client.cancel_worker(worker_id_owned, body).await },
            )
            .and_then(|value| {
                runtime_contract_convert::<_, worker_runtime::catalog::WorkerLifecycleAck>(
                    value.ack,
                )
            }) {
            Ok(response) => self.lifecycle_result_from_response(worker_id, response),
            Err(diagnostic) => remote_lifecycle_rejected(&self.runtime_id, worker_id, diagnostic),
        }
    }

    fn delete_worker(&self, worker_id: &str) -> WorkerDeleteResult {
        let worker_id_owned = worker_id.to_string();
        match self
            .run_runtime_api(
                self.request_timeout,
                MAX_REMOTE_RUNTIME_RESPONSE_BYTES,
                move |client| async move { client.delete_worker(worker_id_owned).await },
            )
            .and_then(|value| {
                runtime_contract_convert::<_, worker_runtime::management::WorkerDeleteResult>(
                    value.worker,
                )
            }) {
            Ok(response) => WorkerDeleteResult {
                state: InternalWorkerOperationState::Accepted,
                worker: RuntimeWorkerRef::new(
                    self.runtime_id.clone(),
                    response.worker_id.to_string(),
                ),
                deleted: response.deleted,
                diagnostics: Vec::new(),
            },
            Err(diagnostic) => WorkerDeleteResult {
                state: InternalWorkerOperationState::Rejected,
                worker: RuntimeWorkerRef::new(self.runtime_id.clone(), worker_id.to_string()),
                deleted: false,
                diagnostics: vec![diagnostic],
            },
        }
    }

    fn worker_retention_inventory(
        &self,
        worker_id: &str,
    ) -> Result<WorkerRetentionInventory, String> {
        let worker_id = worker_id.to_string();
        self.run_runtime_api(
            REMOTE_WORKER_RETENTION_TIMEOUT,
            MAX_REMOTE_RUNTIME_RESPONSE_BYTES,
            move |client| async move { client.retention_inventory(worker_id).await },
        )
        .and_then(runtime_contract_convert)
        .map_err(|diagnostic| diagnostic.message)
    }

    fn execute_worker_retention(
        &self,
        request: WorkerRetentionExecutionRequest,
    ) -> Result<WorkerRetentionExecutionResult, String> {
        let worker_id = request.worker_id.to_string();
        let request = runtime_contract_convert(request).map_err(|diagnostic| diagnostic.message)?;
        let worker_id = worker_id.to_string();
        self.run_runtime_api(
            REMOTE_WORKER_RETENTION_TIMEOUT,
            MAX_REMOTE_RUNTIME_RESPONSE_BYTES,
            move |client| async move { client.execute_retention(worker_id, request).await },
        )
        .and_then(runtime_contract_convert)
        .map_err(|diagnostic| diagnostic.message)
    }

    fn reconcile_completed_worker_retention(
        &self,
        request: WorkerRetentionExecutionRequest,
    ) -> Result<Option<WorkerRetentionExecutionResult>, RuntimeDiagnostic> {
        if request.workspace_id != self.workspace_id || request.source_runtime_id != self.runtime_id
        {
            return Err(diagnostic(
                "worker_removal_target_mismatch",
                HostDiagnosticSeverity::Error,
                "removal request does not match remote Runtime/Workspace",
            ));
        }
        let worker_id = request.worker_id.to_string();
        let request = runtime_api::WorkerRetentionReconciliationRequest {
            expected: runtime_contract_convert(request)?,
        };
        // An older Runtime rejects this route. Never fall back to execute.
        let outcome = self.run_runtime_api_with_diagnostic(
            REMOTE_WORKER_RETENTION_TIMEOUT,
            MAX_REMOTE_RUNTIME_RESPONSE_BYTES,
            move |client| async move {
                client
                    .reconcile_completed_worker_retention(worker_id, request)
                    .await
            },
            runtime_removal_api_diagnostic,
        )?;
        use runtime_api::WorkerRetentionReconciliationResponse as Outcome;
        match outcome {
            Outcome::NotCompleted => Ok(None),
            Outcome::Completed { receipt } => runtime_contract_convert(receipt).map(Some),
        }
    }

    fn freeze_worker_removal(
        &self,
        request: WorkerRetentionExecutionRequest,
        query: runtime_api::WorkerRemovalFreezeQuery,
    ) -> Result<runtime_api::WorkerRemovalFreezeConfirmation, RuntimeDiagnostic> {
        if request.workspace_id != self.workspace_id || request.source_runtime_id != self.runtime_id
        {
            return Err(diagnostic(
                "worker_removal_target_mismatch",
                HostDiagnosticSeverity::Error,
                "removal request does not match remote Runtime/Workspace",
            ));
        }
        let worker_id = request.worker_id.to_string();
        let request = runtime_contract_convert(request)?;
        self.run_runtime_api_with_diagnostic(
            REMOTE_WORKER_RETENTION_TIMEOUT,
            MAX_REMOTE_RUNTIME_RESPONSE_BYTES,
            move |client| async move {
                client
                    .freeze_worker_removal(worker_id, query, request)
                    .await
            },
            runtime_removal_api_diagnostic,
        )
    }

    fn capture_subject_release_session(
        &self,
        worker_id: &str,
        mut request: runtime_api::SubjectReleaseSessionCaptureRequest,
    ) -> Result<session_store::capture::RecordingCaptureSlice, RuntimeDiagnostic> {
        if request.workspace_id != self.workspace_id {
            return Err(diagnostic(
                "subject_release_target_mismatch",
                HostDiagnosticSeverity::Error,
                "release capture Workspace does not match remote Runtime",
            ));
        }
        // Direct slice response: its budget includes metadata and JSON escaping.
        request.max_serialized_bytes = request
            .max_serialized_bytes
            .min(MAX_REMOTE_RUNTIME_RESPONSE_BYTES);
        let worker_id = worker_id.to_string();
        self.run_runtime_api_with_diagnostic(
            self.request_timeout,
            MAX_REMOTE_RUNTIME_RESPONSE_BYTES,
            move |client| async move {
                client
                    .capture_subject_release_session(worker_id, request)
                    .await
            },
            runtime_removal_api_diagnostic,
        )
    }

    fn worker_session(
        &self,
        workspace_id: &str,
        worker_ref: &EmbeddedWorkerRef,
    ) -> Result<runtime_api::WorkerSessionAvailability, String> {
        let worker_id = worker_ref.worker_id.to_string();
        let request = runtime_api::WorkerSessionRequest {
            workspace_id: workspace_id.to_string(),
        };
        self.run_runtime_api(
            self.request_timeout,
            MAX_REMOTE_RUNTIME_RESPONSE_BYTES,
            move |client| async move { client.worker_session(worker_id, request).await },
        )
        .map_err(|diagnostic| diagnostic.message)
    }

    fn worker_session_history(
        &self,
        workspace_id: &str,
        worker_ref: &EmbeddedWorkerRef,
        cursor: Option<String>,
        limit: Option<usize>,
    ) -> Result<runtime_api::WorkerSessionHistoryAvailability, HistoryFailure> {
        let worker_id = worker_ref.worker_id.to_string();
        let request = runtime_api::WorkerSessionHistoryRequest {
            workspace_id: workspace_id.to_string(),
            cursor,
            limit,
        };
        self.run_runtime_api_typed(
            self.request_timeout,
            MAX_REMOTE_RUNTIME_RESPONSE_BYTES,
            move |client| async move { client.worker_session_history(worker_id, request).await },
        )
        .map_err(HistoryFailure::remote)
    }

    fn worker_session_attachment(
        &self,
        workspace_id: &str,
        worker_ref: &EmbeddedWorkerRef,
        session_id: &str,
        attachment_id: &str,
    ) -> Result<RuntimeSessionAttachment, RuntimeRegistryError> {
        let path = format!(
            "/v1/workers/{}/sessions/{}/attachments/{}?workspace_id={}",
            url_path_segment_encode(&worker_ref.worker_id.to_string()),
            url_path_segment_encode(session_id),
            url_path_segment_encode(attachment_id),
            url_query_value_encode(workspace_id),
        );
        self.get_session_attachment(&path).map_err(|diagnostic| {
            RuntimeRegistryError::RuntimeOperationFailed {
                runtime_id: self.runtime_id.clone(),
                code: diagnostic.code,
                message: diagnostic.message,
            }
        })
    }

    fn purge_subject_job_removal(
        &self,
        request: runtime_api::SubjectJobRemovalPurgeRequest,
    ) -> Result<runtime_api::SubjectJobRemovalPurgeResponse, String> {
        self.run_runtime_api(
            self.request_timeout,
            MAX_REMOTE_RUNTIME_RESPONSE_BYTES,
            move |client| async move { client.purge_subject_job_removal(request).await },
        )
        .map_err(|diagnostic| diagnostic.message)
    }

    fn subject_delete_worker(
        &self,
        request: runtime_api::SubjectDeleteWorkerRequest,
    ) -> Result<runtime_api::SubjectDeleteWorkerResponse, String> {
        self.run_runtime_api(
            self.request_timeout,
            MAX_REMOTE_RUNTIME_RESPONSE_BYTES,
            move |client| async move { client.subject_delete_worker(request).await },
        )
        .map_err(|diagnostic| diagnostic.message)
    }

    fn recover_subject_create(
        &self,
        request: runtime_api::SubjectCreateRecoveryRequest,
    ) -> Result<runtime_api::SubjectCreateRecoveryResponse, String> {
        self.run_runtime_api(
            self.request_timeout,
            MAX_REMOTE_RUNTIME_RESPONSE_BYTES,
            move |client| async move { client.recover_subject_create(request).await },
        )
        .map_err(|diagnostic| diagnostic.message)
    }

    fn subject_release(
        &self,
        request: runtime_api::SubjectReleaseRequest,
    ) -> Result<runtime_api::SubjectReleaseResponse, String> {
        self.run_runtime_api(
            self.request_timeout,
            MAX_REMOTE_RUNTIME_RESPONSE_BYTES,
            move |client| async move { client.subject_release(request).await },
        )
        .map_err(|diagnostic| diagnostic.message)
    }

    fn session_material_pin(
        &self,
        request: runtime_api::SessionMaterialPinRequest,
    ) -> Result<runtime_api::SessionMaterialPinResponse, String> {
        self.run_runtime_api(
            self.request_timeout,
            MAX_REMOTE_RUNTIME_RESPONSE_BYTES,
            move |client| async move { client.session_material_pin(request).await },
        )
        .map_err(|diagnostic| diagnostic.message)
    }
    fn session_material_release(
        &self,
        request: runtime_api::SessionMaterialPinRequest,
    ) -> Result<runtime_api::SessionMaterialPinResponse, String> {
        self.run_runtime_api(
            self.request_timeout,
            MAX_REMOTE_RUNTIME_RESPONSE_BYTES,
            move |client| async move { client.session_material_release(request).await },
        )
        .map_err(|diagnostic| diagnostic.message)
    }

    fn session_material_erase(
        &self,
        request: runtime_api::SessionMaterialEraseRequest,
    ) -> Result<runtime_api::SessionMaterialEraseResponse, String> {
        self.run_runtime_api(
            self.request_timeout,
            MAX_REMOTE_RUNTIME_RESPONSE_BYTES,
            move |client| async move { client.session_material_erase(request).await },
        )
        .map_err(|diagnostic| diagnostic.message)
    }

    fn session_recording_capture(
        &self,
        mut request: runtime_api::SessionRecordingCaptureRequest,
    ) -> Result<runtime_api::SessionRecordingCaptureAvailability, String> {
        request.max_serialized_bytes = request
            .max_serialized_bytes
            .min(session_recording_capture_transport_budget().map_err(|cause| cause.message)?);
        self.run_runtime_api(
            self.request_timeout,
            MAX_REMOTE_RUNTIME_RESPONSE_BYTES,
            move |client| async move { client.session_recording_capture(request).await },
        )
        .map_err(|diagnostic| diagnostic.message)
    }

    fn worker_activity(
        &self,
        request: runtime_api::WorkerActivityRequest,
    ) -> Result<runtime_api::WorkerActivityResponse, RuntimeControlCause> {
        self.run_runtime_api_typed(
            self.request_timeout,
            MAX_REMOTE_RUNTIME_RESPONSE_BYTES,
            move |client| async move { client.worker_activity(request).await },
        )
        .map_err(|error| match error {
            RemoteRuntimeApiError::ClientSetup(_) => RuntimeControlCause::ClientSetupFailed,
            RemoteRuntimeApiError::Client(error) => remote_lookup_cause(&error),
        })
    }
    fn session_material_catalog(
        &self,
        request: runtime_api::SessionMaterialCatalogRequest,
    ) -> Result<runtime_api::SessionMaterialCatalogAvailability, String> {
        self.run_runtime_api(
            self.request_timeout,
            MAX_REMOTE_RUNTIME_RESPONSE_BYTES,
            move |client| async move { client.session_material_catalog(request).await },
        )
        .map_err(|diagnostic| diagnostic.message)
    }
    fn session_material_read(
        &self,
        request: runtime_api::SessionMaterialReadRequest,
    ) -> Result<runtime_api::SessionMaterialReadAvailability, String> {
        self.run_runtime_api(
            self.request_timeout,
            MAX_REMOTE_RUNTIME_RESPONSE_BYTES,
            move |client| async move { client.session_material_read(request).await },
        )
        .map_err(|diagnostic| diagnostic.message)
    }

    fn session_public_search(
        &self,
        request: runtime_api::SessionPublicSearchRequest,
    ) -> Result<runtime_api::SessionPublicSearchAvailability, String> {
        self.run_runtime_api(
            self.request_timeout,
            MAX_REMOTE_RUNTIME_RESPONSE_BYTES,
            move |client| async move { client.session_public_search(request).await },
        )
        .map_err(|diagnostic| diagnostic.message)
    }

    fn session_public_read(
        &self,
        request: runtime_api::SessionPublicReadRequest,
    ) -> Result<runtime_api::SessionPublicReadAvailability, String> {
        self.run_runtime_api(
            self.request_timeout,
            MAX_REMOTE_RUNTIME_RESPONSE_BYTES,
            move |client| async move { client.session_public_read(request).await },
        )
        .map_err(|diagnostic| diagnostic.message)
    }

    fn observation_source(
        &self,
        worker_id: &str,
    ) -> Result<Option<crate::observation::RuntimeObservationSource>, RuntimeDiagnostic> {
        let path = format!("/v1/workers/{worker_id}/protocol/ws");
        let bearer_token = match &self.workspace_authorization {
            Some(authorization) => {
                Some(authorization.issue("GET", &path, "workers:protocol", Some(worker_id), &[])?)
            }
            None => self.bearer_token.clone(),
        };
        Ok(Some(
            crate::observation::RuntimeObservationSource::remote_ws(
                crate::observation::RuntimeObservationSourceConfig {
                    worker: RuntimeWorkerRef::new(&self.runtime_id, worker_id),
                    endpoint: self.ws_endpoint(worker_id),
                    bearer_token,
                },
            ),
        ))
    }

    fn send_input(&self, worker_id: &str, request: WorkerInputRequest) -> WorkerInputResult {
        let input = EmbeddedWorkerInput {
            kind: match request.kind {
                WorkerInputKind::User => EmbeddedWorkerInputKind::User,
                WorkerInputKind::UserIfIdle => EmbeddedWorkerInputKind::UserIfIdle,
                WorkerInputKind::Notify => EmbeddedWorkerInputKind::Notify,
                WorkerInputKind::Compact => EmbeddedWorkerInputKind::Compact,
                WorkerInputKind::RegisterPeer => EmbeddedWorkerInputKind::RegisterPeer,
            },
            content: request.content,
            source: request.source,
            submission_request_id: request.submission_request_id,
            segments: request.segments,
        };
        let input = match runtime_contract_convert(input) {
            Ok(input) => input,
            Err(diagnostic) => {
                return WorkerInputResult {
                    submission: None,
                    command: None,
                    state: InternalWorkerOperationState::Rejected,
                    disposition: WorkerInputDisposition::Rejected,
                    worker: RuntimeWorkerRef::new(self.runtime_id.clone(), worker_id.to_string()),
                    runtime_run_id: None,
                    diagnostics: vec![diagnostic],
                };
            }
        };
        let worker_id_owned = worker_id.to_string();
        match self.run_runtime_api_typed(
            self.request_timeout,
            MAX_REMOTE_RUNTIME_RESPONSE_BYTES,
            move |client| async move { client.send_worker_input(worker_id_owned, input).await },
        ) {
            Ok(response) => WorkerInputResult {
                submission: response.ack.submission.clone(),
                command: response.ack.command,
                state: InternalWorkerOperationState::Accepted,
                disposition: WorkerInputDisposition::Accepted,
                worker: RuntimeWorkerRef::new(self.runtime_id.clone(), worker_id.to_string()),
                runtime_run_id: response
                    .ack
                    .submission
                    .map(|submission| submission.submission_request_id),
                diagnostics: Vec::new(),
            },
            Err(error) => remote_input_error(&self.runtime_id, worker_id, error),
        }
    }

    fn upload_worker_file(
        &self,
        worker_id: &str,
        file_name: &str,
        media_type: &str,
        content: &[u8],
        context: Option<&worker_runtime::UploadedFileUploadContext>,
    ) -> Result<protocol::UploadedFileRef, RuntimeRegistryError> {
        let mut path = format!(
            "/v1/workers/{}/attachments?file_name={}&media_type={}",
            url_path_segment_encode(worker_id),
            url_query_value_encode(file_name),
            url_query_value_encode(media_type),
        );
        if let Some(context) = context {
            path.push_str(&format!(
                "&upload_id={}&principal_id={}&workspace_id={}&runtime_id={}&owner_worker_id={}",
                url_query_value_encode(&context.upload_id),
                url_query_value_encode(&context.principal_id),
                url_query_value_encode(&context.workspace_id),
                url_query_value_encode(&context.runtime_id),
                url_query_value_encode(&context.worker_id),
            ));
        }
        self.post_bytes::<RuntimeHttpUploadedFileResponse>(&path, content)
            .map(|response| response.file)
            .map_err(|diagnostic| RuntimeRegistryError::RuntimeOperationFailed {
                runtime_id: self.runtime_id.clone(),
                code: diagnostic.code,
                message: diagnostic.message,
            })
    }

    fn delete_worker_uploaded_file(
        &self,
        worker_id: &str,
        artifact_id: &str,
    ) -> Result<(), RuntimeRegistryError> {
        let path = format!(
            "/v1/workers/{}/attachments/{}",
            url_path_segment_encode(worker_id),
            url_path_segment_encode(artifact_id),
        );
        self.delete_json::<RuntimeHttpUploadedFileDeleteResponse>(&path)
            .map(|_| ())
            .map_err(|diagnostic| RuntimeRegistryError::RuntimeOperationFailed {
                runtime_id: self.runtime_id.clone(),
                code: diagnostic.code,
                message: diagnostic.message,
            })
    }

    fn worker_completions(
        &self,
        worker_id: &str,
        request: WorkerCompletionsRequest,
    ) -> WorkerCompletionsResult {
        let request = runtime_api::CompletionRequest {
            kind: request.kind,
            prefix: request.prefix,
            context: request.context,
            request_id: request.request_id,
        };
        let failure_kind = request.kind;
        let failure_prefix = request.prefix.clone();
        let failure_context = request.context.clone();
        let failure_request_id = request.request_id.clone();
        let worker_id_owned = worker_id.to_string();
        match self.run_runtime_api(
            self.request_timeout,
            MAX_REMOTE_RUNTIME_RESPONSE_BYTES,
            move |client| async move {
                client
                    .complete_worker_arguments(worker_id_owned, request)
                    .await
            },
        ) {
            Ok(response) => WorkerCompletionsResult {
                worker: RuntimeWorkerRef::new(self.runtime_id.clone(), worker_id.to_string()),
                kind: response.kind,
                prefix: response.prefix,
                context: response.context,
                request_id: response.request_id,
                entries: response.entries,
                diagnostics: Vec::new(),
            },
            Err(diagnostic) => WorkerCompletionsResult {
                worker: RuntimeWorkerRef::new(self.runtime_id.clone(), worker_id.to_string()),
                kind: failure_kind,
                prefix: failure_prefix,
                context: failure_context,
                request_id: failure_request_id,
                entries: Vec::new(),
                diagnostics: vec![diagnostic],
            },
        }
    }
}

fn embedded_runtime_status_label(status: RuntimeStatus) -> &'static str {
    match status {
        RuntimeStatus::Running => "running",
        RuntimeStatus::Stopped => "stopped",
    }
}

fn embedded_worker_status_label(status: EmbeddedWorkerStatus) -> &'static str {
    match status {
        EmbeddedWorkerStatus::Idle => "idle",
        EmbeddedWorkerStatus::Running => "running",
        EmbeddedWorkerStatus::Paused => "paused",
        EmbeddedWorkerStatus::Stopped => "stopped",
    }
}

fn embedded_worker_state_label(
    status: EmbeddedWorkerStatus,
    execution_metadata_available: bool,
) -> &'static str {
    if !execution_metadata_available {
        return "execution_unavailable";
    }
    embedded_worker_status_label(status)
}

fn execution_metadata_diagnostic(execution_metadata_available: bool) -> Option<RuntimeDiagnostic> {
    (!execution_metadata_available).then(|| {
        diagnostic(
            "worker_execution_unavailable",
            HostDiagnosticSeverity::Error,
            "Persisted Worker identity is available, but execution metadata is unavailable"
                .to_string(),
        )
    })
}

fn embedded_worker_projection_diagnostics(
    execution_metadata_available: bool,
) -> Vec<RuntimeDiagnostic> {
    let mut diagnostics = vec![diagnostic(
        "embedded_runtime_projection",
        HostDiagnosticSeverity::Info,
        "Worker identity is projected only as runtime_id plus worker_id; embedded runtime internals remain backend-private".to_string(),
    )];
    diagnostics.extend(execution_metadata_diagnostic(execution_metadata_available));
    diagnostics
}

fn remote_worker_projection_diagnostics(
    execution_metadata_available: bool,
) -> Vec<RuntimeDiagnostic> {
    let mut diagnostics = vec![diagnostic(
        "remote_runtime_projection",
        HostDiagnosticSeverity::Info,
        "Remote Worker identity is projected only as runtime_id plus worker_id; endpoint and credentials remain backend-private".to_string(),
    )];
    diagnostics.extend(execution_metadata_diagnostic(execution_metadata_available));
    diagnostics
}

fn runtime_create_worker_request(
    binding: WorkerCreateBinding,
    request: &WorkerSpawnRequest,
    profile_source: ProfileSourceArchiveSource,
    workspace_api: WorkspaceApiRef,
    config_bundle: Option<ConfigBundleRef>,
) -> CreateWorkerRequest {
    CreateWorkerRequest {
        worker_id: binding.worker_id,
        create_fingerprint: binding.create_fingerprint,
        profile: request.profile.clone(),
        display_name: request.requested_worker_name.clone(),
        config_bundle,
        profile_source,
        initial_input: initial_worker_input(&request.initial_submit),
        workdir_attachment_requests: request.resolved_workdir_attachment_requests.clone(),
        workdir_attachments: request.resolved_workdir_attachments.clone(),
        worker_observation_enabled: request.resolved_worker_observation_enabled,
        worker_observation_grants: request.resolved_worker_observation_grants.clone(),
        workspace_api: Some(workspace_api),
        memory_settings: request.resolved_subjektiv_memory_settings.clone(),
        plugin_execution: binding.plugin_execution,
        feature_initialization: request.resolved_feature_initialization.clone(),
        backend_job: match &request.intent {
            WorkerSpawnIntent::BackendJob {
                job_id,
                attempt_id,
                input_digest,
                subjektiv_consolidation,
                subjektiv_journal,
                ..
            } => Some(worker_runtime::catalog::BackendJobExecutionBinding {
                job_id: job_id.clone(),
                attempt_id: attempt_id.clone(),
                input_digest: Some(input_digest.clone()),
                subjektiv_consolidation: *subjektiv_consolidation,
                subjektiv_journal: *subjektiv_journal,
            }),
            _ => None,
        },
    }
}

fn spawn_config_bundle_ref(request: &WorkerSpawnRequest) -> Option<ConfigBundleRef> {
    request
        .resolved_config_bundle
        .as_ref()
        .map(|bundle| ConfigBundleRef {
            id: bundle.metadata.id.clone(),
            digest: bundle.metadata.digest.clone(),
        })
}

fn profile_source_archive_for_request(
    request: &WorkerSpawnRequest,
    profile: &ProfileSelector,
) -> Result<ProfileSourceArchive, String> {
    if let Some(archive) = request
        .resolved_config_bundle
        .as_ref()
        .and_then(|bundle| bundle.profile_source_archive.clone())
    {
        return Ok(archive);
    }
    crate::profile_settings::builtin_profile_source_archive(profile)
}

fn profile_source_archive_source(
    request: &WorkerSpawnRequest,
    profile: &ProfileSelector,
) -> Result<ProfileSourceArchiveSource, String> {
    Ok(ProfileSourceArchiveSource::Embedded {
        archive: profile_source_archive_for_request(request, profile)?,
    })
}

#[cfg(test)]
fn profile_source_archive_workspace_config_source(
    request: &WorkerSpawnRequest,
    profile: &ProfileSelector,
) -> Result<ProfileSourceArchiveSource, String> {
    let archive = profile_source_archive_for_request(request, profile)?;
    Ok(ProfileSourceArchiveSource::WorkspaceConfig {
        archive: archive.reference,
    })
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ProfileSourceArchiveTransport {
    Inline,
    BackendResourceHandle,
}

#[cfg(test)]
fn builtin_profile_config_bundle(
    profile: &ProfileSelector,
    workspace_id: &str,
    runtime_id: Option<&str>,
    resource_broker: &BackendResourceBroker,
    archive_transport: ProfileSourceArchiveTransport,
) -> Result<ConfigBundle, String> {
    let id = format!(
        "workspace-runtime-{}",
        embedded_profile_label(profile)
            .unwrap_or_else(|| "default".to_string())
            .replace([':', '/', ' '], "-")
    );
    let archive = crate::profile_settings::builtin_profile_source_archive(profile)?;
    let (profile_source_archive, profile_source_archive_handle) = match archive_transport {
        ProfileSourceArchiveTransport::Inline => (Some(archive), None),
        ProfileSourceArchiveTransport::BackendResourceHandle => {
            let target = runtime_id
                .map(BackendResourceTarget::Runtime)
                .unwrap_or(BackendResourceTarget::Workspace);
            let handle = resource_broker.issue_profile_source_archive_handle(
                workspace_id.to_string(),
                target,
                archive,
            );
            (None, Some(handle))
        }
    };
    Ok(ConfigBundle {
        metadata: ConfigBundleMetadata {
            id,
            digest: String::new(),
            workspace_id: workspace_id.to_string(),
            created_at: "runtime-generated".to_string(),
            provenance: ConfigBundleProvenance {
                source: "workspace-server".to_string(),
                detail: Some("backend-resolved launch bundle".to_string()),
            },
        },
        profiles: vec![ConfigProfileDescriptor {
            selector: profile.clone(),
            label: embedded_profile_label(profile),
        }],
        declarations: Vec::new(),
        prompt_catalog: None,
        profile_source_archive,
        profile_source_archive_handle,
    }
    .with_computed_digest())
}

fn embedded_profile_label(profile: &ProfileSelector) -> Option<String> {
    Some(match profile {
        ProfileSelector::Builtin(name) | ProfileSelector::Named(name) => {
            let builtin_name = name.strip_prefix("builtin:").unwrap_or(name);
            if builtin_name == WORKSPACE_ORCHESTRATOR_PROFILE {
                WORKSPACE_ORCHESTRATOR_PROFILE.to_string()
            } else {
                safe_display_hint(name)
            }
        }
    })
}

pub(crate) const SUBJEKTIV_CONSOLIDATION_SINGLETON_PREFIX: &str = "subjektiv-consolidation:";
const WORKSPACE_ORCHESTRATOR_PROFILE: &str = "orchestrator";
pub(crate) const WORKSPACE_ORCHESTRATOR_SINGLETON_KEY: &str = "workspace-orchestrator";

pub(crate) fn is_reserved_internal_worker_singleton_key(key: &str) -> bool {
    matches!(key, WORKSPACE_ORCHESTRATOR_SINGLETON_KEY)
        || key.starts_with(SUBJEKTIV_CONSOLIDATION_SINGLETON_PREFIX)
}

struct WorkerDisplayMetadata {
    display_name: String,
    singleton_key: Option<String>,
    tags: Vec<String>,
}

fn worker_display_metadata(
    worker_id: &str,
    profile_label: Option<&str>,
    requested_display_name: Option<&str>,
    internal: bool,
) -> WorkerDisplayMetadata {
    if profile_label == Some(WORKSPACE_ORCHESTRATOR_PROFILE)
        && requested_display_name == Some(WORKSPACE_ORCHESTRATOR_SINGLETON_KEY)
    {
        let mut tags = vec!["orchestrator".to_string(), "singleton".to_string()];
        if internal {
            tags.insert(0, "internal".to_string());
        }
        return WorkerDisplayMetadata {
            display_name: "Workspace Orchestrator".to_string(),
            singleton_key: Some(WORKSPACE_ORCHESTRATOR_SINGLETON_KEY.to_string()),
            tags,
        };
    }
    let display_name = requested_display_name
        .filter(|value| !value.trim().is_empty())
        .map(safe_display_hint)
        .or_else(|| profile_label.map(profile_display_name))
        .unwrap_or_else(|| format!("Worker {worker_id}"));
    let mut tags = Vec::new();
    if internal {
        tags.push("internal".to_string());
    }
    if let Some(profile_label) = profile_label {
        tags.push(format!("profile:{profile_label}"));
    }
    WorkerDisplayMetadata {
        display_name,
        singleton_key: None,
        tags,
    }
}

fn profile_display_name(profile_label: &str) -> String {
    profile_label
        .split(['-', '_'])
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().chain(chars).collect::<String>(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn embedded_input_error(
    runtime_id: &str,
    worker_id: &str,
    error: &EmbeddedRuntimeError,
) -> WorkerInputResult {
    let disposition = match error {
        EmbeddedRuntimeError::WorkerExecutionRejected {
            outcome: worker_runtime::execution::WorkerExecutionOutcome::Errored,
            ..
        } => WorkerInputDisposition::Unknown,
        _ => WorkerInputDisposition::Rejected,
    };
    let mut result = embedded_input_rejected(
        runtime_id,
        worker_id,
        disposition,
        embedded_runtime_diagnostic(error),
    );
    result.submission = error.submission_receipt();
    result
}

fn remote_input_error(
    runtime_id: &str,
    worker_id: &str,
    error: RemoteRuntimeApiError,
) -> WorkerInputResult {
    let (diagnostic, submission) = match error {
        RemoteRuntimeApiError::ClientSetup(diagnostic) => (diagnostic, None),
        RemoteRuntimeApiError::Client(error) => {
            let submission = match &error {
                runtime_api::client_support::ClientError::Public { error, .. } => {
                    error.submission_receipt().cloned()
                }
                _ => None,
            };
            (runtime_api_diagnostic(runtime_id, error), submission)
        }
    };
    let mut result = remote_input_rejected(runtime_id, worker_id, diagnostic);
    result.submission = submission;
    result
}

fn embedded_input_rejected(
    runtime_id: &str,
    worker_id: &str,
    disposition: WorkerInputDisposition,
    diagnostic: RuntimeDiagnostic,
) -> WorkerInputResult {
    WorkerInputResult {
        submission: None,
        command: diagnostic.command.clone(),
        state: InternalWorkerOperationState::Rejected,
        disposition,
        worker: RuntimeWorkerRef::new(runtime_id.to_string(), worker_id.to_string()),
        runtime_run_id: None,
        diagnostics: vec![diagnostic],
    }
}

fn remote_input_rejected(
    runtime_id: &str,
    worker_id: &str,
    diagnostic: RuntimeDiagnostic,
) -> WorkerInputResult {
    WorkerInputResult {
        submission: None,
        command: diagnostic.command.clone(),
        state: InternalWorkerOperationState::Rejected,
        disposition: match diagnostic.command.as_ref() {
            Some(protocol::WorkerCommandResult::NotDelivered { .. }) => {
                WorkerInputDisposition::Rejected
            }
            Some(protocol::WorkerCommandResult::Acknowledged { acknowledgement })
                if acknowledgement.disposition != protocol::WorkerCommandDisposition::Accepted =>
            {
                WorkerInputDisposition::Rejected
            }
            _ => WorkerInputDisposition::Unknown,
        },
        worker: RuntimeWorkerRef::new(runtime_id.to_string(), worker_id.to_string()),
        runtime_run_id: None,
        diagnostics: vec![diagnostic],
    }
}

fn embedded_lifecycle_rejected(
    runtime_id: &str,
    worker_id: &str,
    diagnostic: RuntimeDiagnostic,
) -> WorkerLifecycleResult {
    WorkerLifecycleResult {
        command: diagnostic.command.clone(),
        cleanup_failures: Vec::new(),
        replayed: false,
        state: InternalWorkerOperationState::Rejected,
        worker: RuntimeWorkerRef::new(runtime_id.to_string(), worker_id.to_string()),
        diagnostics: vec![diagnostic],
    }
}

fn remote_lifecycle_rejected(
    runtime_id: &str,
    worker_id: &str,
    diagnostic: RuntimeDiagnostic,
) -> WorkerLifecycleResult {
    WorkerLifecycleResult {
        command: diagnostic.command.clone(),
        cleanup_failures: Vec::new(),
        replayed: false,
        state: InternalWorkerOperationState::Rejected,
        worker: RuntimeWorkerRef::new(runtime_id.to_string(), worker_id.to_string()),
        diagnostics: vec![diagnostic],
    }
}

fn embedded_workdir_unsupported_diagnostic(
    operation: Option<workdir::management_failure::WorkdirManagementOperation>,
) -> RuntimeDiagnostic {
    use workdir::management_failure::{WorkdirManagementFailure, WorkdirManagementReason};
    let reason = WorkdirManagementReason::EmbeddedWorkdirUnsupported;
    let mut diagnostic = diagnostic(
        reason.as_str(),
        HostDiagnosticSeverity::Error,
        reason.explanation(),
    );
    diagnostic.workdir = operation.map(|operation| WorkdirManagementFailure { operation, reason });
    diagnostic
}

fn sanitize_embedded_execution_message(
    message: &str,
    operation: &impl std::fmt::Debug,
    outcome: &impl std::fmt::Debug,
) -> String {
    let summary =
        format!("Embedded Worker execution backend rejected {operation:?} with {outcome:?}");
    sanitize_embedded_execution_detail(&summary, message)
}

fn sanitize_embedded_execution_detail(summary: &str, message: &str) -> String {
    let mut redact_next = false;
    let detail = message
        .split_whitespace()
        .map(|part| {
            if redact_next {
                redact_next = false;
                return "[redacted]";
            }
            let lowercase = part.to_ascii_lowercase();
            let label =
                lowercase.trim_matches(|character: char| !character.is_ascii_alphanumeric());
            if matches!(
                label,
                "bearer" | "credential" | "key" | "password" | "secret" | "session" | "token"
            ) {
                redact_next = true;
            }
            if part.contains('/')
                || part.contains('\\')
                || lowercase.contains("credential=")
                || lowercase.contains("key=")
                || lowercase.contains("password=")
                || lowercase.contains("secret=")
                || lowercase.contains("session=")
                || lowercase.contains("session_id=")
                || lowercase.contains("token=")
            {
                "[redacted]"
            } else {
                part
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    let detail = detail.trim();
    if detail.is_empty() {
        return summary.to_string();
    }
    let truncated = detail.chars().count() > 512;
    let mut detail = detail.chars().take(512).collect::<String>();
    if truncated {
        detail.push('…');
    }
    format!("{summary}: {detail}")
}

fn embedded_runtime_diagnostic(error: &EmbeddedRuntimeError) -> RuntimeDiagnostic {
    let mut projection = match error {
        EmbeddedRuntimeError::CancelObservationStale { .. }
        | EmbeddedRuntimeError::CancelRequestConflict { .. }
        | EmbeddedRuntimeError::CancelResultCapacity { .. } => diagnostic(
            error.control_cause().reason(),
            HostDiagnosticSeverity::Warning,
            error.control_cause().explanation(),
        ),
        EmbeddedRuntimeError::WorkdirAttachmentsRequestConflict { .. } => diagnostic(
            "attachment_request_conflict",
            HostDiagnosticSeverity::Warning,
            "Attachment operation identity conflicts with retained input; inspect the original request without resending",
        ),
        EmbeddedRuntimeError::WorkdirAttachmentsGenerationStale { .. } => diagnostic(
            "attachment_generation_stale",
            HostDiagnosticSeverity::Warning,
            "Attachment authority changed; the frozen operation cannot be attributed to the current attachment set",
        ),
        EmbeddedRuntimeError::RestoreAdmissionBusy { .. } => diagnostic(
            "restore_admission_busy",
            HostDiagnosticSeverity::Warning,
            "Worker lifecycle admission is busy; retry the same Restore intent",
        ),
        EmbeddedRuntimeError::StopAdmissionBusy { .. } => diagnostic(
            "stop_admission_busy",
            HostDiagnosticSeverity::Warning,
            "Worker lifecycle admission is busy; retry the same stop intent",
        ),
        EmbeddedRuntimeError::StopObservationConflict { .. } => diagnostic(
            "stop_observation_conflict",
            HostDiagnosticSeverity::Warning,
            "Stop observation changed; reload before a new intent",
        ),
        EmbeddedRuntimeError::StopRequestInterrupted { .. }
        | EmbeddedRuntimeError::StopRequestFailed { .. }
        | EmbeddedRuntimeError::WorkerStopPersistenceFailed { .. } => diagnostic(
            error.control_cause().reason(),
            HostDiagnosticSeverity::Warning,
            error.control_cause().explanation(),
        ),
        EmbeddedRuntimeError::StopRequestConflict { .. } => diagnostic(
            "stop_request_conflict",
            HostDiagnosticSeverity::Warning,
            "Stop request ID was already used with different input",
        ),
        EmbeddedRuntimeError::RestoreObservationStale { .. } => diagnostic(
            "restore_observation_stale",
            HostDiagnosticSeverity::Warning,
            "Restore observation changed; this request was not accepted",
        ),
        EmbeddedRuntimeError::RestoreObservationConflict { .. } => diagnostic(
            "restore_observation_conflict",
            HostDiagnosticSeverity::Warning,
            "Restore observation changed; refresh before a new intent".to_string(),
        ),
        EmbeddedRuntimeError::WorkerCreateConflict { .. } => diagnostic(
            "worker_create_conflict",
            HostDiagnosticSeverity::Error,
            "Worker create identity conflicts with existing input".to_string(),
        ),
        EmbeddedRuntimeError::RuntimeStopped => diagnostic(
            "embedded_runtime_stopped",
            HostDiagnosticSeverity::Warning,
            "Embedded Runtime is stopped".to_string(),
        ),
        EmbeddedRuntimeError::WorkerNotFound { .. } => diagnostic(
            "embedded_worker_not_found",
            HostDiagnosticSeverity::Warning,
            "Embedded Runtime worker was not found".to_string(),
        ),
        EmbeddedRuntimeError::WorkerExecutionUnavailable { message, .. } => diagnostic(
            "embedded_worker_execution_unavailable",
            HostDiagnosticSeverity::Warning,
            sanitize_embedded_execution_detail("Embedded Worker execution is unavailable", message),
        ),
        EmbeddedRuntimeError::ExecutionBackendUnavailable { message } => diagnostic(
            "embedded_worker_execution_unavailable",
            HostDiagnosticSeverity::Warning,
            sanitize_embedded_execution_detail(
                "Embedded Runtime execution backend is unavailable",
                message,
            ),
        ),
        EmbeddedRuntimeError::WorkerCreateFailed { failure, .. } => diagnostic(
            "embedded_worker_create_failed",
            HostDiagnosticSeverity::Warning,
            worker::startup_failure::internal_startup_failure_summary(&failure.startup().primary),
        ),
        EmbeddedRuntimeError::WorkerExecutionRejected {
            operation: worker_runtime::execution::WorkerExecutionOperation::Input,
            ..
        } => diagnostic(
            "embedded_worker_execution_rejected",
            HostDiagnosticSeverity::Warning,
            error.control_cause().explanation(),
        ),
        EmbeddedRuntimeError::WorkerExecutionRejected {
            operation,
            outcome,
            message,
            ..
        } => diagnostic(
            "embedded_worker_execution_rejected",
            HostDiagnosticSeverity::Warning,
            sanitize_embedded_execution_message(message, operation, outcome),
        ),
        EmbeddedRuntimeError::LimitTooLarge { requested, max } => diagnostic(
            "embedded_runtime_limit_too_large",
            HostDiagnosticSeverity::Warning,
            format!("Requested limit {requested} exceeds embedded Runtime maximum {max}"),
        ),
        EmbeddedRuntimeError::InvalidInitialInputKind { .. } => diagnostic(
            "embedded_worker_initial_input_kind_invalid",
            HostDiagnosticSeverity::Warning,
            error.to_string(),
        ),
        EmbeddedRuntimeError::WorkingDirectory(workdir_diagnostic) => diagnostic(
            workdir_diagnostic.code.clone(),
            HostDiagnosticSeverity::Warning,
            workdir_diagnostic.message.clone(),
        ),
        EmbeddedRuntimeError::RecordingSourceUnavailable { .. } => diagnostic(
            "source_unavailable",
            HostDiagnosticSeverity::Warning,
            "Complete recording sources are unavailable; original input remains retained"
                .to_string(),
        ),
        EmbeddedRuntimeError::RecordingOwnershipUnknown { .. } => diagnostic(
            "ownership_unknown",
            HostDiagnosticSeverity::Warning,
            "Complete recording source ownership is unconfirmed; original input remains retained"
                .to_string(),
        ),
        EmbeddedRuntimeError::RecordingExecutionUnconfirmed { .. } => diagnostic(
            "execution_unconfirmed",
            HostDiagnosticSeverity::Warning,
            "Original execution quiescence is unconfirmed; original input remains retained"
                .to_string(),
        ),
        EmbeddedRuntimeError::InvalidRequest(_)
        | EmbeddedRuntimeError::WorkspaceOwnerMismatch { .. }
        | EmbeddedRuntimeError::ConfigBundleMissing { .. }
        | EmbeddedRuntimeError::ConfigBundleDigestMismatch { .. }
        | EmbeddedRuntimeError::InvalidProfileSelector { .. }
        | EmbeddedRuntimeError::UnsupportedConfigDeclaration { .. } => diagnostic(
            "embedded_runtime_invalid_request",
            HostDiagnosticSeverity::Warning,
            "Embedded Runtime rejected the request".to_string(),
        ),
        EmbeddedRuntimeError::RuntimeStoreAlreadyOpen { .. } => diagnostic(
            "embedded_runtime_store_already_open",
            HostDiagnosticSeverity::Error,
            "Embedded Runtime store is already owned by another Runtime process".to_string(),
        ),
        EmbeddedRuntimeError::WorkerDeletePersistenceFailed { .. } => diagnostic(
            "worker_delete_persistence_failed",
            HostDiagnosticSeverity::Error,
            "Worker metadata deletion failed; the persisted Worker identity was retained for retry"
                .to_string(),
        ),
        EmbeddedRuntimeError::StoreCommitOutcomeUnknown { .. } => diagnostic(
            "embedded_runtime_store_commit_unknown",
            HostDiagnosticSeverity::Error,
            "Embedded Runtime storage commit is uncertain; reconcile the Worker before retrying"
                .to_string(),
        ),
        EmbeddedRuntimeError::StoreIo { .. }
        | EmbeddedRuntimeError::StoreMissing { .. }
        | EmbeddedRuntimeError::StoreCorrupt { .. } => diagnostic(
            "embedded_runtime_store_error",
            HostDiagnosticSeverity::Error,
            "Embedded Runtime storage operation failed; internal paths are not exposed".to_string(),
        ),
        EmbeddedRuntimeError::StatePoisoned => diagnostic(
            "embedded_runtime_state_unavailable",
            HostDiagnosticSeverity::Error,
            "Embedded Runtime state is unavailable".to_string(),
        ),
    };
    if let EmbeddedRuntimeError::WorkerExecutionRejected { result, .. } = error {
        if let Some(primary) = &result.startup_failure {
            projection.message = format!(
                "Embedded Runtime: {}",
                worker::startup_failure::internal_startup_failure_summary(primary)
            );
        }
        projection.startup = result.startup_failure.as_ref().and_then(|primary| {
            internal_startup_transfer(runtime_api::WorkerStartupFailure {
                primary: primary.clone(),
                secondary: result.secondary_failures.clone(),
                resources: result.startup_resources,
                persistence: result.startup_failure_persistence,
                io_kind: result.startup_io_kind,
            })
        });
    }
    projection.control = Some(error.control_cause());
    if let EmbeddedRuntimeError::WorkerCreateFailed { failure, .. } = error {
        projection.startup = internal_startup_transfer(failure.startup().clone());
    }
    projection.command = error.command_result().cloned();
    projection
}

fn host_id_for_embedded_workspace(workspace_id: &str) -> String {
    bounded_backend_identifier("embedded-", workspace_id)
}

fn host_id_for_remote_runtime(runtime_id: &str) -> String {
    bounded_backend_identifier("remote-", runtime_id)
}

fn url_path_segment_encode(input: &str) -> String {
    percent_encode(input, |byte| {
        byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~' | b':')
    })
}

fn url_query_value_encode(input: &str) -> String {
    percent_encode(input, |byte| {
        byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~')
    })
}

fn percent_encode(input: &str, keep: impl Fn(u8) -> bool) -> String {
    let mut encoded = String::with_capacity(input.len());
    for byte in input.bytes() {
        if keep(byte) {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

const WORKSPACE_PROMPT_PROJECTIONS_PATH: &str = "/v1/workspace-prompt-projections";

fn encode_workspace_prompt_projection(
    projection: worker::WorkspacePromptProjection,
) -> Result<(RuntimeHttpWorkspacePromptProjectionResponse, Vec<u8>), RuntimeControlCause> {
    let expected = RuntimeHttpWorkspacePromptProjectionResponse {
        workspace_id: projection.workspace_id.clone(),
        source_digest: projection.source_digest.clone(),
        projection_digest: projection.projection_digest.clone(),
    };
    let body = serde_json::to_vec(&RuntimeHttpWorkspacePromptProjectionRequest { projection })
        .map_err(|_| RuntimeControlCause::RequestEncodingFailed)?;
    Ok((expected, body))
}

/// Bounded, projection-specific receiver. Actual status and Content-Type participate
/// in the core codec's coherence checks. Legacy bodies never supply a control cause.
fn receive_workspace_prompt_projection(
    response: reqwest::blocking::Response,
    expected: &RuntimeHttpWorkspacePromptProjectionResponse,
) -> Result<(), RuntimeControlCause> {
    use RuntimeControlCause as C;
    use error_contract::{Budget, ContractError, DecodeFailure};
    const LIMIT: usize = 16384;
    let status = response.status();
    let content_type = {
        let values = response.headers().get_all(CONTENT_TYPE);
        let mut values = values.iter();
        match (values.next(), values.next()) {
            (Some(value), None) => value.to_str().unwrap_or("").to_string(),
            _ => String::new(),
        }
    };
    let mut body = Vec::new();
    response
        .take((LIMIT + 1) as u64)
        .read_to_end(&mut body)
        .map_err(|_| C::ResultUnavailable)?;
    if body.len() > LIMIT {
        return Err(C::ResponseTooLarge);
    }
    if status.is_success() {
        if status != StatusCode::OK
            || !content_type
                .split(";")
                .next()
                .unwrap_or("")
                .trim()
                .eq_ignore_ascii_case("application/json")
        {
            return Err(C::InvalidResponse);
        }
        let received: RuntimeHttpWorkspacePromptProjectionResponse =
            serde_json::from_slice(&body).map_err(|_| C::InvalidResponse)?;
        return if &received == expected {
            Ok(())
        } else {
            Err(C::InvalidResponse)
        };
    }
    let cause = match api_macros::http::decode_problem_response::<RuntimeControlCause>(
        &body,
        status.as_u16(),
        &content_type,
        &runtime_api::control_failure::ControlBoundary,
        Budget::new(LIMIT, LIMIT),
    ) {
        DecodeFailure::Known(failure) => *failure.facts().cause(),
        // Authentication denial is a transport boundary fact, not a Worker or
        // execution classification. A valid owner cause above takes precedence.
        _ if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) => {
            C::AuthorizationFailed
        }
        DecodeFailure::Unsupported(_) => C::ResultUnavailable,
        DecodeFailure::Corrupt(ContractError::TooLarge) => C::ResponseTooLarge,
        DecodeFailure::Corrupt(_) => C::InvalidResponse,
    };
    Err(cause)
}

fn remote_reqwest_diagnostic(runtime_id: &str, err: reqwest::Error) -> RuntimeDiagnostic {
    if err.is_timeout() {
        diagnostic(
            "remote_runtime_timeout",
            HostDiagnosticSeverity::Error,
            format!("Timed out while contacting remote Runtime '{runtime_id}'"),
        )
    } else if err.is_connect() || err.is_request() {
        diagnostic(
            "remote_runtime_network_error",
            HostDiagnosticSeverity::Error,
            format!("Failed to contact remote Runtime '{runtime_id}'"),
        )
    } else {
        diagnostic(
            "remote_runtime_client_error",
            HostDiagnosticSeverity::Error,
            format!("Remote Runtime client error for '{runtime_id}'"),
        )
    }
}

fn runtime_contract_convert<T, U>(value: T) -> Result<U, RuntimeDiagnostic>
where
    T: Serialize,
    U: DeserializeOwned,
{
    serde_json::to_value(value)
        .and_then(serde_json::from_value)
        .map_err(|error| {
            diagnostic(
                "remote_runtime_contract_conversion_failed",
                HostDiagnosticSeverity::Error,
                error.to_string(),
            )
        })
}

fn runtime_removal_api_diagnostic(
    runtime_id: &str,
    error: runtime_api::client_support::ClientError<runtime_api::RuntimeApiError>,
) -> RuntimeDiagnostic {
    // Removal holds must retain the domain cause even when its HTTP status is
    // authorization-related. Reuse sanitization/transport classification, not
    // the older display-oriented collapse of all 401/403 domain codes.
    let domain_code = match &error {
        runtime_api::client_support::ClientError::Public { error, .. } => {
            use protocol::control_failure::RuntimeControlCause as C;
            Some(match error.control_cause() {
                Some(C::RecordingSourceUnavailable) => "source_unavailable".to_owned(),
                Some(C::RecordingOwnershipUnknown) => "ownership_unknown".to_owned(),
                Some(C::RecordingExecutionUnconfirmed) => "execution_unconfirmed".to_owned(),
                // Keep the bounded legacy domain code only when no typed owner
                // cause was received. Never classify from prose or HTTP status.
                Some(cause) => cause.reason().to_owned(),
                None => error.error.code.clone(),
            })
        }
        _ => None,
    };
    let mut cause = runtime_api_diagnostic(runtime_id, error);
    if let Some(code) = domain_code {
        cause.code = code;
    }
    cause
}

fn runtime_api_diagnostic(
    runtime_id: &str,
    error: runtime_api::client_support::ClientError<runtime_api::RuntimeApiError>,
) -> RuntimeDiagnostic {
    let command = match &error {
        runtime_api::client_support::ClientError::Public { error, .. } => {
            error.command_result().cloned()
        }
        _ => None,
    };
    let cause = remote_control_cause(&error);
    let mut result = match error {
        runtime_api::client_support::ClientError::Public { status, error } => {
            if let Some(cause) = error.management_cause() {
                let facts = error_contract::FailureFacts::new(cause);
                let projected = facts.as_ref().ok().and_then(|facts| {
                    error_contract::project_failure::<error_contract::InternalTransfer, _>(
                        facts,
                        &workdir::management_failure::WorkdirManagementVisibility {
                            can_view_cause: true,
                        },
                    )
                    .ok()
                });
                return if let Some(projected) = projected {
                    let mut result = diagnostic(
                        cause.reason.as_str(),
                        HostDiagnosticSeverity::Error,
                        projected.explanation(),
                    );
                    result.workdir = Some(cause);
                    result
                } else {
                    diagnostic(
                        "remote_runtime_invalid_workdir_failure",
                        HostDiagnosticSeverity::Error,
                        "Remote Runtime returned unavailable or invalid Workdir failure evidence",
                    )
                };
            }
            if let Some(startup) = error.error.startup {
                let mut diagnostic = remote_startup_diagnostic(runtime_id, status, startup);
                diagnostic.control = Some(cause);
                return diagnostic;
            }
            let startup = None;
            let remote_code = error.error.code;
            let message = sanitize_remote_runtime_message(&remote_code, &error.error.message);
            let (code, severity) = match status {
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => (
                    "remote_runtime_auth_failed".to_string(),
                    HostDiagnosticSeverity::Error,
                ),
                _ => (
                    remote_code,
                    if status.is_server_error() {
                        HostDiagnosticSeverity::Error
                    } else {
                        HostDiagnosticSeverity::Warning
                    },
                ),
            };
            let mut projection = diagnostic(
                code,
                severity,
                format!(
                    "Remote Runtime '{runtime_id}' rejected request (HTTP {status}): {message}"
                ),
            );
            projection.startup = startup;
            projection
        }
        runtime_api::client_support::ClientError::Failure(failure) => {
            let code = match failure {
                runtime_api::client_support::ClientFailure::Timeout
                | runtime_api::client_support::ClientFailure::BodyTimeout { .. } => {
                    "remote_runtime_timeout"
                }
                runtime_api::client_support::ClientFailure::Connect => {
                    "remote_runtime_network_unreachable"
                }
                runtime_api::client_support::ClientFailure::Authorization => {
                    "remote_runtime_authorization_failed"
                }
                runtime_api::client_support::ClientFailure::ErrorResponseDecode { status }
                    if status == StatusCode::UNAUTHORIZED.as_u16()
                        || status == StatusCode::FORBIDDEN.as_u16() =>
                {
                    "remote_runtime_auth_failed"
                }
                runtime_api::client_support::ClientFailure::ResponseTooLarge { .. } => {
                    "remote_runtime_response_too_large"
                }
                runtime_api::client_support::ClientFailure::Decode { .. } => {
                    "remote_runtime_invalid_response"
                }
                _ => "remote_runtime_client_error",
            };
            diagnostic(
                code,
                HostDiagnosticSeverity::Error,
                format!("Remote Runtime client error for '{runtime_id}': {failure}"),
            )
        }
    };
    result.control = Some(cause);
    result.command = command;
    result
}

fn sanitize_remote_runtime_message(code: &str, message: &str) -> String {
    if message.contains('/') || message.contains('\\') {
        format!("remote Runtime returned {code}; backend-private details were omitted")
    } else {
        message.to_string()
    }
}

fn bind_workdir_diagnostic(
    operation: workdir::management_failure::WorkdirManagementOperation,
    mut diagnostic: RuntimeDiagnostic,
) -> RuntimeDiagnostic {
    if diagnostic
        .workdir
        .is_some_and(|failure| failure.operation != operation)
    {
        diagnostic.workdir = None;
        diagnostic.code = "remote_runtime_workdir_operation_mismatch".into();
        diagnostic.message =
            "Remote Runtime returned Workdir failure evidence for another operation".into();
    }
    diagnostic
}

fn remote_http_status_diagnostic(
    runtime_id: &str,
    status: StatusCode,
    response: reqwest::blocking::Response,
) -> RuntimeDiagnostic {
    let content_type = {
        let mut values = response.headers().get_all(CONTENT_TYPE).iter();
        match (values.next(), values.next()) {
            (Some(value), None) => value.to_str().ok().map(str::to_owned),
            _ => None,
        }
    };
    let mut body = Vec::new();
    let read = response
        .take((MAX_RUNTIME_PING_RESPONSE_BYTES + 1) as u64)
        .read_to_end(&mut body);
    if body.len() > MAX_RUNTIME_PING_RESPONSE_BYTES {
        return runtime_api_diagnostic(
            runtime_id,
            runtime_api::client_support::ClientError::Failure(
                runtime_api::client_support::ClientFailure::ResponseTooLarge {
                    status: status.as_u16(),
                    limit: MAX_RUNTIME_PING_RESPONSE_BYTES,
                },
            ),
        );
    }
    if read.is_err() {
        return runtime_api_diagnostic(
            runtime_id,
            runtime_api::client_support::ClientError::Failure(
                runtime_api::client_support::ClientFailure::BodyTransport {
                    status: status.as_u16(),
                },
            ),
        );
    }
    if content_type.as_deref().is_some_and(|value| {
        value
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .eq_ignore_ascii_case("application/problem+json")
    }) {
        // Use the Runtime-owned representation dispatch, exactly as the generated
        // client does. Startup/control Problems must not become Workdir failures.
        let decoded = runtime_api::RuntimeApiError::decode_http_error(
            status.as_u16(),
            content_type.as_deref(),
            &body,
        );
        return runtime_api_diagnostic(
            runtime_id,
            match decoded {
                Ok(error) => runtime_api::client_support::ClientError::Public { status, error },
                Err(error) => runtime_api::client_support::ClientError::Failure(error),
            },
        );
    }
    let error = serde_json::from_slice::<RuntimeHttpErrorResponse>(&body).ok();
    if let Some(startup) = error.as_ref().and_then(|error| error.error.startup.clone()) {
        return remote_startup_diagnostic(runtime_id, status, startup);
    }
    let remote_code = error
        .as_ref()
        .map(|error| error.error.code.as_str())
        .unwrap_or("remote_http_error");
    let remote_message = error
        .as_ref()
        .map(|error| sanitize_remote_runtime_message(remote_code, &error.error.message))
        .unwrap_or_else(|| "remote Runtime did not return a typed error body".to_string());
    let (code, severity) = match status {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
            ("remote_runtime_auth_failed", HostDiagnosticSeverity::Error)
        }
        _ if error.is_some() => (remote_code, HostDiagnosticSeverity::Warning),
        StatusCode::NOT_FOUND => ("remote_runtime_not_found", HostDiagnosticSeverity::Warning),
        StatusCode::METHOD_NOT_ALLOWED | StatusCode::NOT_IMPLEMENTED => (
            "remote_runtime_unsupported",
            HostDiagnosticSeverity::Warning,
        ),
        _ if status.is_server_error() => {
            ("remote_runtime_http_error", HostDiagnosticSeverity::Error)
        }
        _ => (remote_code, HostDiagnosticSeverity::Warning),
    };
    let mut projection = diagnostic(
        code,
        severity,
        format!("Remote Runtime '{runtime_id}' rejected request (HTTP {status}): {remote_message}"),
    );
    projection.startup = error
        .and_then(|error| error.error.startup)
        .and_then(internal_startup_transfer);
    projection
}

fn remote_startup_diagnostic(
    runtime_id: &str,
    status: StatusCode,
    startup: runtime_api::WorkerStartupFailure,
) -> RuntimeDiagnostic {
    let startup = internal_startup_transfer(startup);
    let message = startup.as_ref().map_or("Worker startup failed", |startup| {
        worker::startup_failure::internal_startup_failure_summary(&startup.primary)
    });
    let code = if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
        "remote_runtime_auth_failed"
    } else {
        "remote_runtime_startup_failed"
    };
    let mut projection = diagnostic(
        code,
        HostDiagnosticSeverity::Error,
        format!("Remote Runtime '{runtime_id}' rejected request (HTTP {status}): {message}"),
    );
    projection.startup = startup;
    projection
}

/// Treat transferred details as untrusted observations and reproject through the
/// same domain allowlist; HTTP status and text never supply a missing cause.
fn internal_startup_transfer(
    mut startup: runtime_api::WorkerStartupFailure,
) -> Option<runtime_api::WorkerStartupFailure> {
    startup.primary =
        worker::startup_failure::reproject_internal_startup_failure(&startup.primary).ok()?;
    Some(startup)
}

fn diagnostic(
    code: impl Into<String>,
    severity: HostDiagnosticSeverity,
    message: impl Into<String>,
) -> RuntimeDiagnostic {
    RuntimeDiagnostic {
        command: None,
        session: None,
        workdir: None,
        control: None,
        startup: None,
        code: code.into(),
        severity,
        message: message.into(),
    }
}

fn embedded_control_cause(error: &EmbeddedRuntimeError) -> RuntimeControlCause {
    error.control_cause()
}

/// GET-worker's endpoint contract assigns a decoded public 404 to absence. A raw
/// status/invalid error body is NOT evidence of absence. Never inspect error text,
/// diagnostic codes, severity, or ordering here. Rich remote control reasons need the
/// shared Runtime API contract (T812); do not invent them from legacy code strings.
fn remote_lookup_cause(
    error: &runtime_api::client_support::ClientError<runtime_api::RuntimeApiError>,
) -> RuntimeControlCause {
    if let runtime_api::client_support::ClientError::Public { status, error } = error {
        // The shared decoder also accepts Workdir Problems. They are never
        // evidence about a Worker, even when the other resource is missing.
        if error.management_cause().is_some()
            || error.command_result().is_some()
            || error.submission_receipt().is_some()
        {
            return RuntimeControlCause::InvalidResponse;
        }
        if *status == StatusCode::NOT_FOUND
            && error.control_cause().is_none()
            && error.create_failure().is_none()
            && error.error.startup.is_none()
        {
            return RuntimeControlCause::WorkerMissing;
        }
    }
    // The shared decoder recognizes Problems for mutations too. A read cannot
    // establish command or removal settlement. Scoped GET itself persists a
    // Runtime snapshot, so its storage failure or uncertain commit is evidence.
    use RuntimeControlCause as C;
    let cause = remote_control_cause(error);
    match cause {
        C::RuntimeMissing
        | C::WorkerMissing
        | C::InvalidWorkerIdentifier
        | C::RuntimeStopped
        | C::ExecutionUnavailable
        | C::InvalidRequest
        | C::WorkspaceBindingMismatch
        | C::ConfigurationUnavailable
        | C::PersistenceFailed
        | C::PersistenceOutcomeUnknown
        | C::StoreUnavailable
        | C::StateUnavailable
        | C::AuthorizationFailed
        | C::ConnectionFailed
        | C::TransportFailed
        | C::TimedOut
        | C::RequestEncodingFailed
        | C::ClientSetupFailed
        | C::ResponseTooLarge
        | C::InvalidResponse
        | C::ResultUnavailable
        | C::UnsupportedOperation
        | C::RemoteRejected => cause,
        _ => C::InvalidResponse,
    }
}

fn remote_control_cause(
    error: &runtime_api::client_support::ClientError<runtime_api::RuntimeApiError>,
) -> RuntimeControlCause {
    use RuntimeControlCause as C;
    use runtime_api::client_support::{ClientError, ClientFailure};
    match error {
        ClientError::Public { status, error } => {
            if let Some(cause) = error.control_cause() {
                cause
            } else if matches!(*status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
                C::AuthorizationFailed
            } else if let Some(failure) = error.create_failure() {
                use runtime_api::startup::{StartupBoundaryReason as R, StartupCause};
                match failure.startup().primary.decode::<StartupCause>() {
                    error_contract::DecodeFailure::Known(received) => {
                        match received.facts().cause() {
                            StartupCause::Boundary(boundary) => match boundary.reason {
                                R::Timeout => C::TimedOut,
                                R::Transport => C::TransportFailed,
                                R::Decode | R::InvalidResponse => C::InvalidResponse,
                                R::TooLarge => C::ResponseTooLarge,
                                R::UnsupportedVersion
                                | R::UnsupportedReason
                                | R::FinalizeFailed => C::ResultUnavailable,
                            },
                            _ => C::ExecutionRejected,
                        }
                    }
                    _ => C::ResultUnavailable,
                }
            } else if error.error.startup.is_some() {
                C::ExecutionRejected
            } else {
                match *status {
                    StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => C::AuthorizationFailed,
                    _ => C::RemoteRejected,
                }
            }
        }
        ClientError::Failure(failure) => match failure {
            ClientFailure::Authorization => C::AuthorizationFailed,
            ClientFailure::ErrorResponseDecode { status }
            | ClientFailure::UnsupportedErrorResponse { status }
                if matches!(status, 401 | 403) =>
            {
                C::AuthorizationFailed
            }
            ClientFailure::RequestEncoding => C::RequestEncodingFailed,
            ClientFailure::Connect => C::ConnectionFailed,
            ClientFailure::Transport | ClientFailure::BodyTransport { .. } => C::TransportFailed,
            ClientFailure::Timeout | ClientFailure::BodyTimeout { .. } => C::TimedOut,
            ClientFailure::ResponseTooLarge { .. } => C::ResponseTooLarge,
            ClientFailure::UnsupportedErrorResponse { .. } => C::ResultUnavailable,
            ClientFailure::UnexpectedStatus { .. }
            | ClientFailure::ErrorResponseDecode { .. }
            | ClientFailure::Decode { .. }
            | ClientFailure::MissingResponseHeader { .. }
            | ClientFailure::DuplicateResponseHeader { .. }
            | ClientFailure::InvalidResponseHeader { .. }
            | ClientFailure::UnexpectedBody { .. } => C::InvalidResponse,
        },
    }
}

fn bounded_backend_identifier(prefix: &str, value: &str) -> String {
    let digest = digest_hex(value.as_bytes(), ID_DIGEST_HEX_LEN);
    let mut body = sanitize_identifier_body(value);
    if body.is_empty() {
        body = "id".to_string();
    }

    let suffix_len = 1 + ID_DIGEST_HEX_LEN;
    let body_budget = MAX_IDENTIFIER_LEN
        .saturating_sub(prefix.len())
        .saturating_sub(suffix_len)
        .max(1);
    if body.len() > body_budget {
        body.truncate(body_budget);
        body = body.trim_matches('-').to_string();
        if body.is_empty() {
            body = "id".to_string();
        }
    }

    let mut id = format!("{prefix}{body}-{digest}");
    if id.len() > MAX_IDENTIFIER_LEN {
        let digest_suffix = format!("-{digest}");
        let prefix_budget = MAX_IDENTIFIER_LEN.saturating_sub(digest_suffix.len());
        id = format!(
            "{}{}",
            prefix.chars().take(prefix_budget).collect::<String>(),
            digest_suffix
        );
    }
    id
}

fn sanitize_identifier_body(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if ch == '-' || ch == '_' {
            out.push(ch);
        } else {
            out.push('-');
        }
    }
    out.trim_matches('-').to_string()
}

fn digest_hex(bytes: &[u8], hex_len: usize) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(hex_len);
    for byte in digest {
        if out.len() >= hex_len {
            break;
        }
        out.push_str(&format!("{byte:02x}"));
    }
    out.truncate(hex_len);
    out
}

fn validate_backend_identifier(
    kind: &'static str,
    value: &str,
) -> Result<(), RuntimeRegistryError> {
    if value.is_empty()
        || value.len() > MAX_IDENTIFIER_LEN
        || value
            .chars()
            .any(|ch| !(ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' || ch == ':'))
    {
        return Err(RuntimeRegistryError::InvalidIdentifier {
            kind,
            value: value.chars().take(MAX_IDENTIFIER_LEN).collect(),
        });
    }
    Ok(())
}

fn safe_display_hint(value: &str) -> String {
    value
        .chars()
        .filter(|ch| !ch.is_control() && *ch != '/' && *ch != '\\')
        .take(80)
        .collect()
}

fn worker_spawn_intent_label(intent: &WorkerSpawnIntent) -> &'static str {
    match intent {
        WorkerSpawnIntent::WorkspaceCompanion => "workspace_companion",
        WorkerSpawnIntent::WorkspaceOrchestrator => "workspace_orchestrator",
        WorkerSpawnIntent::WorkspaceCoding => "workspace_coding",
        WorkerSpawnIntent::BackendJob { .. } => "backend_job",
    }
}

pub fn placeholder_worker(host_id: impl Into<String>) -> InternalWorkerSummary {
    let host_id = host_id.into();
    InternalWorkerSummary {
        last_finished_submission_request_id: None,
        observation: runtime_api::WorkerObservationState::Unavailable,
        restore_observation_token: None,
        lifecycle: None,
        worker: RuntimeWorkerRef::new("placeholder", "worker-placeholder"),
        host_id,
        display_name: "Worker runtime actions are not implemented".to_string(),
        label: "Worker runtime actions are not implemented".to_string(),
        profile: None,
        singleton_key: None,
        tags: Vec::new(),
        workspace: InternalWorkerWorkspaceSummary {
            visibility: "none".to_string(),
            identity: "unsupported".to_string(),
            workspace_id: None,
        },
        availability: protocol::subscription::SubscriptionWorkerAvailability::Unavailable,
        state: "unsupported".to_string(),
        execution_reconstructed: false,
        worker_state: None,
        last_seen_at: None,
        pinned: false,
        retention_state: "transient".to_string(),
        implementation: InternalWorkerImplementationSummary {
            kind: "placeholder".to_string(),
            display_hint: "unsupported".to_string(),
        },
        workdir_attachments: Vec::new(),
        diagnostics: vec![diagnostic(
            "runtime_capability_unsupported",
            HostDiagnosticSeverity::Info,
            "worker control is outside this overview-only registry surface".to_string(),
        )],
    }
}

pub fn placeholder_spawn_response(host_id: impl Into<String>) -> WorkerSpawnResult {
    WorkerSpawnResult {
        failure: None,
        state: InternalWorkerOperationState::Unsupported,
        worker: Some(placeholder_worker(host_id)),
        acceptance_evidence: Vec::new(),
        diagnostics: vec![diagnostic(
            "worker_spawn_unsupported",
            HostDiagnosticSeverity::Info,
            "Workspace worker runtime control is not implemented yet".to_string(),
        )],
    }
}

#[cfg(test)]
mod tests {
    mod restore_auth_tests;
    mod workdir_cleanup_tests;
    mod workspace_auth_tests;

    use super::*;
    use serde_json::json;
    use std::collections::HashMap;
    use std::io::Write as _;
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    use std::thread;

    #[test]
    fn lookup_outcomes_ignore_diagnostic_order_severity_code_and_wording() {
        let fixture = FixtureRuntime::with_worker("runtime-a", "host-a", "worker-a", "Worker");
        let outcomes = [
            WorkerLookupOutcome::Found {
                worker: fixture.workers[0].clone(),
            },
            WorkerLookupOutcome::Missing,
            WorkerLookupOutcome::Failed {
                cause: RuntimeControlCause::RuntimeStopped,
            },
            WorkerLookupOutcome::Failed {
                cause: RuntimeControlCause::TransportFailed,
            },
        ];
        for outcome in outcomes {
            let mut lookup = WorkerLookupResult {
                outcome,
                diagnostics: Vec::new(),
            };
            let expected = lookup.clone().into_worker("runtime-a", "worker-a");
            let variants = [
                vec![diagnostic(
                    "worker_not_found",
                    HostDiagnosticSeverity::Error,
                    "missing",
                )],
                vec![diagnostic(
                    "operation_failed",
                    HostDiagnosticSeverity::Info,
                    "wording changed",
                )],
                vec![
                    diagnostic("unrelated", HostDiagnosticSeverity::Error, "first error"),
                    diagnostic(
                        "worker_not_found",
                        HostDiagnosticSeverity::Warning,
                        "second observation",
                    ),
                ],
            ];
            for mut diagnostics in variants {
                for _ in 0..2 {
                    diagnostics.reverse();
                    lookup.diagnostics = diagnostics.clone();
                    let result = lookup.clone().into_worker("runtime-a", "worker-a");
                    match (&expected, &result) {
                        (Ok(expected), Ok(actual)) => assert_eq!(expected, actual),
                        (
                            Err(RuntimeRegistryError::UnknownWorker { .. }),
                            Err(RuntimeRegistryError::UnknownWorker { .. }),
                        ) => {}
                        (
                            Err(RuntimeRegistryError::RuntimeControlFailed {
                                cause: expected, ..
                            }),
                            Err(RuntimeRegistryError::RuntimeControlFailed {
                                cause: actual,
                                diagnostics: retained,
                                ..
                            }),
                        ) => {
                            assert_eq!(expected, actual);
                            assert_eq!(retained, &diagnostics);
                            assert_eq!(
                                result.as_ref().unwrap_err().message(),
                                actual.explanation()
                            );
                        }
                        _ => panic!("diagnostics changed lookup semantics: {result:?}"),
                    }
                }
            }
        }
    }

    #[test]
    fn embedded_lookup_source_distinguishes_missing_invalid_and_stopped_error() {
        let runtime = EmbeddedWorkerRuntime::new_memory("workspace-test");
        let worker_id = EmbeddedWorkerId::now_v7().to_string();
        assert_eq!(
            runtime.worker(&worker_id).outcome,
            WorkerLookupOutcome::Missing
        );
        assert!(matches!(
            runtime.worker("").outcome,
            WorkerLookupOutcome::Failed {
                cause: RuntimeControlCause::InvalidWorkerIdentifier,
            }
        ));
        let missing = EmbeddedRuntimeError::WorkerNotFound {
            worker_id: EmbeddedWorkerId::now_v7(),
        };
        for (error, expected) in [
            (missing, WorkerLookupOutcome::Missing),
            (
                EmbeddedRuntimeError::RuntimeStopped,
                WorkerLookupOutcome::Failed {
                    cause: RuntimeControlCause::RuntimeStopped,
                },
            ),
        ] {
            let result = WorkerLookupResult::from_cause(
                embedded_control_cause(&error),
                vec![embedded_runtime_diagnostic(&error)],
            );
            assert_eq!(result.outcome, expected);
        }
        // Actual Runtime reads remain allowed after stop; do not fabricate a stopped error
        // from the Runtime status. RuntimeStopped above exercises the typed error adapter.
        runtime.runtime.stop_runtime().unwrap();
        assert_eq!(
            runtime.worker(&worker_id).outcome,
            WorkerLookupOutcome::Missing
        );
    }

    #[test]
    fn embedded_control_mapping_does_not_read_display_or_private_fields() {
        let worker_id = EmbeddedWorkerId::now_v7();
        let first = EmbeddedRuntimeError::WorkerExecutionUnavailable {
            worker_id,
            message: "worker_not_found".into(),
        };
        let second = EmbeddedRuntimeError::WorkerExecutionUnavailable {
            worker_id,
            message: "TEST_ONLY_CREDENTIAL /private/path changed wording".into(),
        };
        assert_eq!(
            embedded_control_cause(&first),
            RuntimeControlCause::ExecutionUnavailable
        );
        assert_eq!(
            embedded_control_cause(&second),
            embedded_control_cause(&first)
        );
        let unknown = EmbeddedRuntimeError::StoreCommitOutcomeUnknown {
            operation: "save",
            path: PathBuf::from("/private/path"),
            source: std::io::Error::other("TEST_ONLY_CREDENTIAL"),
        };
        assert_eq!(
            embedded_control_cause(&unknown),
            RuntimeControlCause::PersistenceOutcomeUnknown
        );
    }

    #[test]
    fn remote_lookup_classifies_typed_client_failures_not_absence() {
        use RuntimeControlCause as C;
        use runtime_api::client_support::{ClientError, ClientFailure as F, DecodeKind};
        let failures = [
            (F::Authorization, C::AuthorizationFailed),
            (F::RequestEncoding, C::RequestEncodingFailed),
            (F::Connect, C::ConnectionFailed),
            (F::Transport, C::TransportFailed),
            (F::Timeout, C::TimedOut),
            (F::BodyTransport { status: 404 }, C::TransportFailed),
            (F::BodyTimeout { status: 404 }, C::TimedOut),
            (
                F::ResponseTooLarge {
                    status: 404,
                    limit: 8,
                },
                C::ResponseTooLarge,
            ),
            (
                F::UnexpectedStatus {
                    expected: 200,
                    actual: 404,
                },
                C::InvalidResponse,
            ),
            (F::ErrorResponseDecode { status: 404 }, C::InvalidResponse),
            (
                F::Decode {
                    status: 200,
                    kind: DecodeKind::Success,
                },
                C::InvalidResponse,
            ),
            (
                F::Decode {
                    status: 404,
                    kind: DecodeKind::PublicError,
                },
                C::InvalidResponse,
            ),
            (
                F::MissingResponseHeader {
                    status: 200,
                    name: "x-test",
                },
                C::InvalidResponse,
            ),
            (
                F::DuplicateResponseHeader {
                    status: 200,
                    name: "x-test",
                },
                C::InvalidResponse,
            ),
            (
                F::InvalidResponseHeader {
                    status: 200,
                    name: "x-test",
                },
                C::InvalidResponse,
            ),
            (F::UnexpectedBody { status: 204 }, C::InvalidResponse),
        ];
        for (failure, expected) in failures {
            let error = ClientError::failure(failure);
            assert_eq!(remote_lookup_cause(&error), expected);
            assert!(matches!(
                WorkerLookupResult::from_cause(expected, Vec::new()).outcome,
                WorkerLookupOutcome::Failed { .. }
            ));
        }
        for (status, expected) in [
            (StatusCode::NOT_FOUND, C::WorkerMissing),
            (StatusCode::UNAUTHORIZED, C::AuthorizationFailed),
            (StatusCode::FORBIDDEN, C::AuthorizationFailed),
            (StatusCode::INTERNAL_SERVER_ERROR, C::RemoteRejected),
        ] {
            for code in ["worker_not_found", "changed-code"] {
                let error = ClientError::public(
                    status,
                    runtime_api::RuntimeApiError::new(
                        status.as_u16(),
                        code,
                        "TEST_ONLY_CREDENTIAL changed wording",
                    ),
                );
                assert_eq!(remote_lookup_cause(&error), expected);
            }
        }
    }

    #[test]
    fn remote_lookup_real_generated_client_to_registry_distinguishes_absence_and_failure() {
        use RuntimeControlCause as C;
        let cases = [
            (
                404,
                json!({ "error": { "code": "changed-code", "message": "wording changed" } })
                    .to_string(),
                None,
            ),
            (
                404,
                "not a typed error body".to_string(),
                Some(C::InvalidResponse),
            ),
            (
                403,
                json!({ "error": { "code": "worker_not_found", "message": "missing" } })
                    .to_string(),
                Some(C::AuthorizationFailed),
            ),
            (
                500,
                json!({ "error": { "code": "worker_not_found", "message": "missing" } })
                    .to_string(),
                Some(C::RemoteRejected),
            ),
            (200, "{}".to_string(), Some(C::InvalidResponse)),
        ];
        for (status, body, cause) in cases {
            let worker_id = EmbeddedWorkerId::now_v7().to_string();
            let (base_url, server) = serve_mock_http(vec![mock_response(
                "GET",
                format!("/v1/workers/{worker_id}"),
                true,
                status,
                body,
            )]);
            let registry = RuntimeRegistry::new(Vec::new());
            registry.register(
                RemoteWorkerRuntime::new(
                    RemoteRuntimeConfig::new(
                        "remote:test",
                        "Remote Test",
                        base_url,
                        Some("secret-token".into()),
                    ),
                    "workspace-test".into(),
                    "http://127.0.0.1:8787".into(),
                )
                .unwrap(),
            );
            let error = registry
                .worker(&RuntimeWorkerRef::new("remote:test", &worker_id))
                .unwrap_err();
            match cause {
                None => assert!(matches!(error, RuntimeRegistryError::UnknownWorker { .. })),
                Some(expected) => match error {
                    RuntimeRegistryError::RuntimeControlFailed { cause, .. } => {
                        assert_eq!(cause, expected)
                    }
                    other => panic!("remote failure was not retained: {other:?}"),
                },
            }
            server.join().expect("mock remote server finished");
        }
    }

    #[test]
    fn worker_activity_remote_failure_preserves_cause_without_private_error_text() {
        for (status, expected) in [
            (404, RuntimeControlCause::WorkerMissing),
            (403, RuntimeControlCause::AuthorizationFailed),
            (500, RuntimeControlCause::RemoteRejected),
        ] {
            let (base_url, server) = serve_mock_http(vec![mock_response(
                "POST",
                "/v1/session-public/worker-activity",
                true,
                status,
                json!({"error":{"code":"worker_not_found","message":"TEST_ONLY_PRIVATE_DETAIL"}})
                    .to_string(),
            )]);
            let registry = RuntimeRegistry::new(Vec::new());
            registry.register(
                RemoteWorkerRuntime::new(
                    RemoteRuntimeConfig::new(
                        "remote:test",
                        "Remote Test",
                        base_url,
                        Some("secret-token".into()),
                    ),
                    "workspace-test".into(),
                    "http://127.0.0.1:8787".into(),
                )
                .unwrap(),
            );
            let error = registry
                .worker_activity(
                    "remote:test",
                    runtime_api::WorkerActivityRequest {
                        workspace_id: "workspace-test".into(),
                        worker_id: EmbeddedWorkerId::now_v7().to_string(),
                        run_cursor: None,
                        stop_after: None,
                    },
                )
                .unwrap_err();
            assert!(
                matches!(&error, RuntimeRegistryError::RuntimeControlFailed { cause, .. } if *cause == expected)
            );
            assert!(!format!("{error:?}").contains("TEST_ONLY_PRIVATE_DETAIL"));
            server.join().unwrap();
        }
    }

    fn command_evidence(
        command: protocol::WorkerCommandKind,
        disposition: Option<protocol::WorkerCommandDisposition>,
    ) -> protocol::WorkerCommandResult {
        match disposition {
            Some(disposition) => protocol::WorkerCommandResult::Acknowledged {
                acknowledgement: protocol::WorkerCommandAcknowledgement {
                    command_id: 42,
                    command,
                    disposition,
                    state: protocol::WorkerStateSnapshot {
                        last_command_id: 42,
                        ..protocol::WorkerStatus::Running.into()
                    },
                },
            },
            None => protocol::WorkerCommandResult::Unconfirmed {
                command,
                command_id: Some(42),
                delivery: protocol::WorkerCommandDelivery::Enqueued,
                reason: protocol::WorkerCommandObservationFailure::TimedOut,
            },
        }
    }

    #[test]
    fn command_evidence_embedded_runtime_retains_admission_rejection_and_timeout() {
        use worker_runtime::execution::{
            WorkerExecutionBackend, WorkerExecutionOperation as O, WorkerExecutionOutcome,
            WorkerExecutionResult,
        };
        struct Backend {
            spawn: AcceptingExecutionBackend,
            evidence: Mutex<(WorkerExecutionOutcome, protocol::WorkerCommandResult)>,
        }
        impl WorkerExecutionBackend for Backend {
            fn backend_id(&self) -> &str {
                "command-evidence"
            }
            fn spawn_worker(
                &self,
                request: worker_runtime::execution::WorkerExecutionSpawnRequest,
            ) -> worker_runtime::execution::WorkerExecutionSpawnResult {
                self.spawn.spawn_worker(request)
            }
            fn dispatch_input(
                &self,
                _: &EmbeddedWorkerRef,
                _: EmbeddedWorkerInput,
            ) -> WorkerExecutionResult {
                self.result(O::Input)
            }
            fn cancel_worker(&self, _: &EmbeddedWorkerRef) -> WorkerExecutionResult {
                self.result(O::Cancel)
            }
        }
        impl Backend {
            fn result(&self, operation: O) -> WorkerExecutionResult {
                let (outcome, evidence) = self.evidence.lock().unwrap().clone();
                let mut result = WorkerExecutionResult::accepted(operation);
                result.outcome = outcome;
                result.command = Some(evidence);
                result
            }
        }
        let backend = Arc::new(Backend {
            spawn: AcceptingExecutionBackend::default(),
            evidence: Mutex::new((
                WorkerExecutionOutcome::Accepted,
                command_evidence(
                    protocol::WorkerCommandKind::Cancel,
                    Some(protocol::WorkerCommandDisposition::Accepted),
                ),
            )),
        });
        let runtime = EmbeddedWorkerRuntime::new_memory_with_execution_backend(
            "local:command",
            backend.clone(),
        )
        .unwrap();
        let worker = runtime
            .spawn_worker(test_create_binding(), embedded_spawn_request())
            .worker
            .unwrap();
        for (outcome, disposition) in [
            (
                WorkerExecutionOutcome::Accepted,
                Some(protocol::WorkerCommandDisposition::Accepted),
            ),
            (
                WorkerExecutionOutcome::Rejected,
                Some(protocol::WorkerCommandDisposition::Conflict),
            ),
            (
                WorkerExecutionOutcome::Rejected,
                Some(protocol::WorkerCommandDisposition::StaleCommandId),
            ),
            (
                WorkerExecutionOutcome::Rejected,
                Some(protocol::WorkerCommandDisposition::InvalidState),
            ),
            (WorkerExecutionOutcome::Errored, None),
        ] {
            for command in [
                protocol::WorkerCommandKind::Cancel,
                protocol::WorkerCommandKind::Compact,
            ] {
                let evidence = command_evidence(command, disposition);
                *backend.evidence.lock().unwrap() = (outcome, evidence.clone());
                let observed = if command == protocol::WorkerCommandKind::Cancel {
                    runtime
                        .cancel_worker(
                            &worker.worker.worker_id,
                            WorkerLifecycleRequest {
                                reason: None,
                                stop_intent: None,
                            },
                        )
                        .command
                } else {
                    runtime
                        .send_input(
                            &worker.worker.worker_id,
                            WorkerInputRequest {
                                kind: WorkerInputKind::Compact,
                                content: String::new(),
                                source: None,
                                submission_request_id: None,
                                segments: None,
                            },
                        )
                        .command
                };
                assert_eq!(observed, Some(evidence));
                // The correlated acknowledgement snapshot must not become a second state writer.
                assert_eq!(
                    runtime
                        .worker(&worker.worker.worker_id)
                        .into_worker(runtime.runtime_id(), &worker.worker.worker_id)
                        .unwrap()
                        .state,
                    "idle"
                );
            }
        }
    }

    #[test]
    fn command_evidence_remote_http_retains_admission_rejection_and_timeout() {
        let worker_id = EmbeddedWorkerId::now_v7().to_string();
        for disposition in [
            Some(protocol::WorkerCommandDisposition::Accepted),
            Some(protocol::WorkerCommandDisposition::Conflict),
            Some(protocol::WorkerCommandDisposition::StaleCommandId),
            Some(protocol::WorkerCommandDisposition::InvalidState),
            None,
        ] {
            for command in [
                protocol::WorkerCommandKind::Cancel,
                protocol::WorkerCommandKind::Compact,
            ] {
                let evidence = command_evidence(command, disposition);
                let accepted = disposition == Some(protocol::WorkerCommandDisposition::Accepted);
                let suffix = if command == protocol::WorkerCommandKind::Cancel {
                    "cancel"
                } else {
                    "input"
                };
                let mut response = if accepted {
                    mock_response("POST", format!("/v1/workers/{worker_id}/{suffix}"), true, 200,
                        json!({ "ack": {"worker_ref": {"worker_id":worker_id}, "status":"idle", "lifecycle":"active", "command":evidence} }).to_string())
                } else {
                    let cause = if disposition.is_none() {
                        RuntimeControlCause::ResultUnavailable
                    } else {
                        RuntimeControlCause::ExecutionRejected
                    };
                    let problem = runtime_api::control_failure::control_problem_with_command(
                        cause,
                        Some(evidence.clone()),
                    )
                    .unwrap();
                    let mut response = mock_response(
                        "POST",
                        format!("/v1/workers/{worker_id}/{suffix}"),
                        true,
                        problem.status,
                        String::from_utf8(problem.body.to_vec()).unwrap(),
                    );
                    response.content_type = problem.content_type;
                    response
                };
                response.request_body = Some(if command == protocol::WorkerCommandKind::Cancel {
                    json!({})
                } else {
                    json!({"kind":"compact","content":""})
                });
                let (base_url, server) = serve_mock_http(vec![response]);
                let runtime = RemoteWorkerRuntime::new(
                    RemoteRuntimeConfig::new(
                        "remote:command",
                        "Remote",
                        base_url,
                        Some("secret-token".into()),
                    )
                    .with_timeout(Duration::from_secs(2)),
                    "workspace-test".into(),
                    "http://backend.invalid".into(),
                )
                .unwrap();
                let observed = if command == protocol::WorkerCommandKind::Cancel {
                    runtime
                        .cancel_worker(
                            &worker_id,
                            WorkerLifecycleRequest {
                                reason: None,
                                stop_intent: None,
                            },
                        )
                        .command
                } else {
                    let result = runtime.send_input(
                        &worker_id,
                        WorkerInputRequest {
                            kind: WorkerInputKind::Compact,
                            content: String::new(),
                            source: None,
                            submission_request_id: None,
                            segments: None,
                        },
                    );
                    assert_eq!(
                        result.state,
                        if accepted {
                            InternalWorkerOperationState::Accepted
                        } else {
                            InternalWorkerOperationState::Rejected
                        }
                    );
                    assert_eq!(
                        result.disposition,
                        if accepted {
                            WorkerInputDisposition::Accepted
                        } else if disposition.is_some() {
                            WorkerInputDisposition::Rejected
                        } else {
                            WorkerInputDisposition::Unknown
                        }
                    );
                    if !accepted {
                        assert_eq!(
                            result.diagnostics[0].control,
                            Some(if disposition.is_none() {
                                RuntimeControlCause::ResultUnavailable
                            } else {
                                RuntimeControlCause::ExecutionRejected
                            })
                        );
                    }
                    result.command
                };
                assert_eq!(observed, Some(evidence));
                server.join().unwrap();
            }
        }
    }

    #[test]
    fn session_registration_embedded_and_remote_host_projection_is_internal_only() {
        use protocol::session_failure::{
            SessionPrincipal, SessionRegistrationCause, session_registration_attachment,
        };
        use worker_runtime::execution::{
            WorkerExecutionOperation, WorkerExecutionOutcome, WorkerExecutionResult,
        };
        let mut result = WorkerExecutionResult::accepted(WorkerExecutionOperation::Spawn);
        result.outcome = WorkerExecutionOutcome::Errored;
        result.startup_failure = Some(
            session_registration_attachment(SessionRegistrationCause::denied(
                SessionPrincipal::Subject,
            ))
            .unwrap(),
        );
        result.startup_failure_persistence =
            Some(protocol::startup_failure::StartupPersistenceOutcome::OutcomeUnknown);
        result.secondary_failures.push(
            protocol::startup_failure::StartupSecondaryFailure::Persistence {
                phase: protocol::startup_failure::StartupFailurePhase::MetadataSave,
                outcome: protocol::startup_failure::StartupPersistenceOutcome::OutcomeUnknown,
            },
        );
        let error = EmbeddedRuntimeError::WorkerExecutionRejected {
            worker_id: EmbeddedWorkerId::now_v7(),
            operation: result.operation,
            outcome: result.outcome,
            message: "TEST_ONLY_CREDENTIAL /private/path raw_http_body".into(),
            result,
        };
        let embedded = embedded_runtime_diagnostic(&error);
        let mut wire = runtime_api::RuntimeApiError::new(
            500,
            "worker_execution_rejected",
            "TEST_ONLY_CREDENTIAL private-subject-id raw_http_body",
        );
        wire.error.startup = embedded.startup.clone();
        let received = serde_json::from_str(&serde_json::to_string(&wire).unwrap()).unwrap();
        let remote = runtime_api_diagnostic(
            "remote",
            runtime_api::client_support::ClientError::Public {
                status: reqwest::StatusCode::INTERNAL_SERVER_ERROR,
                error: received,
            },
        );
        assert!(embedded.startup.is_some());
        assert_eq!(embedded.startup, remote.startup);
        let public = serde_json::to_value(&remote).unwrap();
        assert!(
            public.get("startup").is_none(),
            "no blind public/storage attachment forwarding"
        );
        for secret in [
            "TEST_ONLY_CREDENTIAL",
            "private-subject-id",
            "/private/path",
            "raw_http_body",
        ] {
            assert!(!serde_json::to_string(&embedded).unwrap().contains(secret));
            assert!(!serde_json::to_string(&remote).unwrap().contains(secret));
        }

        let legacy = runtime_api_diagnostic(
            "remote",
            runtime_api::client_support::ClientError::Public {
                status: reqwest::StatusCode::FORBIDDEN,
                error: runtime_api::RuntimeApiError::new(403, "forbidden", "session.record denied"),
            },
        );
        assert!(
            legacy.startup.is_none(),
            "HTTP status and prose cannot attest a Session cause"
        );
        let mut corrupt = embedded.startup.unwrap();
        corrupt.primary = serde_json::from_value(json!("not an error-contract envelope")).unwrap();
        assert!(internal_startup_transfer(corrupt).is_none());
    }

    #[test]
    fn remote_startup_receivers_discard_untrusted_prose_and_code_even_without_paths() {
        use protocol::session_failure::{
            SessionRegistrationCause, session_registration_attachment,
        };
        let valid = runtime_api::WorkerStartupFailure {
            primary: session_registration_attachment(SessionRegistrationCause::binding_mismatch())
                .unwrap(),
            secondary: vec![],
            persistence: None,
            resources: None,
            io_kind: None,
        };
        for corrupt in [false, true] {
            for status in [StatusCode::FORBIDDEN, StatusCode::INTERNAL_SERVER_ERROR] {
                let mut startup = valid.clone();
                if corrupt {
                    startup.primary = serde_json::from_value(json!("corrupt attachment")).unwrap();
                }
                let mut wire = runtime_api::RuntimeApiError::new(
                    status.as_u16(),
                    "PRIVATE_CODE_SENTINEL",
                    "TEST_ONLY_CREDENTIAL private-subject-id raw_http_body",
                );
                wire.error.startup = Some(startup);
                let body = serde_json::to_string(&wire).unwrap();
                let typed = runtime_api_diagnostic(
                    "remote",
                    runtime_api::client_support::ClientError::Public {
                        status,
                        error: serde_json::from_str(&body).unwrap(),
                    },
                );
                let (url, server) = serve_mock_http(vec![mock_response(
                    "GET",
                    "/",
                    false,
                    status.as_u16(),
                    body,
                )]);
                let response = reqwest::blocking::Client::builder()
                    .timeout(std::time::Duration::from_secs(5))
                    .build()
                    .unwrap()
                    .get(url)
                    .send()
                    .unwrap();
                let http = remote_http_status_diagnostic("remote", status, response);
                server.join().unwrap();
                for diagnostic in [typed, http] {
                    assert_eq!(diagnostic.startup.is_some(), !corrupt);
                    assert_eq!(diagnostic.message.contains("session.record"), !corrupt);
                    assert_eq!(
                        diagnostic.code,
                        if status == StatusCode::FORBIDDEN {
                            "remote_runtime_auth_failed"
                        } else {
                            "remote_runtime_startup_failed"
                        }
                    );
                    let public = serde_json::to_string(&diagnostic).unwrap();
                    for secret in [
                        "PRIVATE_CODE_SENTINEL",
                        "TEST_ONLY_CREDENTIAL",
                        "private-subject-id",
                        "raw_http_body",
                        "corrupt attachment",
                    ] {
                        assert!(
                            !public.contains(secret),
                            "received prose/code must never bypass startup projection: {public}"
                        );
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn async_workdir_authorization_uses_store_capacity_without_bearer_fallback() {
        use crate::db_executor::{DbExecutor, DbExecutorLimits};
        use crate::store::{SqliteWorkspaceStore, WorkspaceRuntimeBinding};
        use crate::workspace_signing_identity::InMemoryWorkspaceSigningMaterialStore;

        let executor = DbExecutor::new(DbExecutorLimits {
            workers: std::num::NonZeroUsize::new(1).unwrap(),
            queued: std::num::NonZeroUsize::new(1).unwrap(),
        })
        .unwrap();
        let store = Arc::new(
            SqliteWorkspaceStore::in_memory_fixture()
                .unwrap()
                .with_db_executor(executor.clone()),
        );
        let service = WorkspaceSigningIdentityService::new(
            store.clone(),
            Arc::new(InMemoryWorkspaceSigningMaterialStore::default()),
        );
        let authorization = RemoteWorkdirAuthorization {
            workspace_authorization: Some(WorkspaceRuntimeAuthorization::new(
                store,
                service,
                "https://backend.test",
                WorkspaceRuntimeBinding {
                    workspace_id: "workspace".into(),
                    runtime_id: "runtime".into(),
                    display_name: "Runtime".into(),
                    base_url: "https://runtime.test".into(),
                    public_key_fingerprint: "unused".into(),
                    public_key: "unused".into(),
                    binding_id: "binding".into(),
                    authentication_mode: WorkspaceRuntimeAuthenticationMode::WorkspaceIdentity,
                    created_at: "1".into(),
                    updated_at: "1".into(),
                    revoked_at: None,
                },
            )),
            fallback_bearer_token: Some("must-not-be-used".into()),
        };

        // Hold the running slot and fill the only queue slot. The callback must
        // reject admission, not run inline or silently switch authentication.
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let (started, running) = tokio::sync::oneshot::channel();
        executor
            .dispatch(move || {
                let _ = started.send(());
                let _ = wait.recv_timeout(Duration::from_secs(5));
            })
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), running)
            .await
            .unwrap()
            .unwrap();
        executor.dispatch(|| {}).unwrap();
        let error = authorization
            .bearer_token(
                "POST".into(),
                "/v1/workdir-sessions/s/operations".into(),
                b"{}".to_vec(),
            )
            .await
            .unwrap_err();
        assert!(matches!(
            error.classification_source(),
            WorkdirError::Unavailable(_)
        ));
        assert_eq!(
            error.failure_reason(),
            Some(workdir::WorkdirFailureReason::AuthorizationUnavailable)
        );
        let transport = workdir::http::WorkdirTransportError::from_workdir_error(&error);
        assert_eq!(transport.message, "Workdir session is unavailable");
        assert!(!format!("{error:?}").contains(&Error::DbCapacityExceeded.to_string()));
        drop(release);
        executor.drain().await.unwrap();
    }

    #[test]
    fn ordinary_spawn_intent_never_reinterprets_legacy_ticket_launches() {
        let intent = WorkerSpawnIntent::WorkspaceCoding;
        let encoded = json!({"kind":"workspace_coding"});
        assert_eq!(serde_json::to_value(&intent).unwrap(), encoded);
        assert_eq!(
            serde_json::from_value::<WorkerSpawnIntent>(encoded).unwrap(),
            intent
        );
        for role in ["intake", "orchestrator", "worker", "reviewer", "coder"] {
            assert!(
                serde_json::from_value::<WorkerSpawnIntent>(
                    json!({"kind":"ticket_role","ticket_id":"ticket","role":role})
                )
                .is_err()
            );
        }
        assert_eq!(worker_spawn_intent_label(&intent), "workspace_coding");
    }

    #[test]
    fn remote_restore_transport_failure_requires_reconciliation() {
        let provider = RemoteWorkerRuntime::new(
            RemoteRuntimeConfig {
                runtime_id: "runtime-remote".to_string(),
                workspace_id: Some("workspace-a".to_string()),
                display_name: "Remote Runtime".to_string(),
                base_url: "http://127.0.0.1:9".to_string(),
                bearer_token: None,
                workspace_authorization: None,
                strict_public_egress: false,
                cached_worker_creation_available: true,
                cached_os: "linux".to_string(),
                cached_arch: "x86_64".to_string(),
                cached_status: "ready".to_string(),
                timeout: Duration::from_millis(100),
            },
            "workspace-a".to_string(),
            "http://127.0.0.1:3000".to_string(),
        )
        .unwrap();

        let result = provider.restore_worker(
            "worker-transport-uncertain",
            runtime_api::WorkerRestoreRequest {
                expected_observation_token: "observation".into(),
                request_id: "transport-uncertain".into(),
                preparation: None,
            },
        );

        assert_eq!(
            result.state,
            server_api::WorkerRestoreState::ReconciliationRequired
        );
        assert!(result.worker.is_none());
        assert_eq!(result.diagnostics.len(), 1);
    }

    #[test]
    fn embedded_execution_unavailable_preserves_the_actual_reason() {
        for reason in [
            "worker stop reconciliation is pending",
            "worker restore reconciliation is pending",
            "stopped worker requires an explicit restore",
            "worker has no live execution handle",
            "runtime has no execution backend",
        ] {
            let diagnostic =
                embedded_runtime_diagnostic(&EmbeddedRuntimeError::WorkerExecutionUnavailable {
                    worker_id: EmbeddedWorkerId::now_v7(),
                    message: reason.to_string(),
                });
            assert_eq!(diagnostic.code, "embedded_worker_execution_unavailable");
            assert_eq!(diagnostic.severity, HostDiagnosticSeverity::Warning);
            assert_eq!(
                diagnostic.message,
                format!("Embedded Worker execution is unavailable: {reason}")
            );
        }
        let diagnostic =
            embedded_runtime_diagnostic(&EmbeddedRuntimeError::ExecutionBackendUnavailable {
                message: "Runtime has no execution backend".to_string(),
            });
        assert_eq!(
            diagnostic.message,
            "Embedded Runtime execution backend is unavailable: Runtime has no execution backend"
        );
    }

    #[test]
    fn embedded_execution_unavailable_detail_remains_bounded_and_redacted() {
        let diagnostic = embedded_runtime_diagnostic(
            &EmbeddedRuntimeError::WorkerExecutionUnavailable {
                worker_id: EmbeddedWorkerId::now_v7(),
                message: format!(
                    "worker stop reconciliation is pending /private/runtime Bearer sensitive-value {}",
                    "x".repeat(600)
                ),
            },
        );
        assert!(
            diagnostic
                .message
                .contains("stop reconciliation is pending")
        );
        assert!(!diagnostic.message.contains("/private/runtime"));
        assert!(!diagnostic.message.contains("sensitive-value"));
        assert!(diagnostic.message.chars().count() < 600);
    }

    #[test]
    fn worker_removal_embedded_causes_match_http_codes_without_source_details() {
        let cases = [
            (
                EmbeddedRuntimeError::RecordingSourceUnavailable {
                    message: "/private/source raw-body".into(),
                },
                "source_unavailable",
            ),
            (
                EmbeddedRuntimeError::RecordingOwnershipUnknown {
                    message: "/private/source raw-body".into(),
                },
                "ownership_unknown",
            ),
            (
                EmbeddedRuntimeError::RecordingExecutionUnconfirmed {
                    message: "/private/source raw-body".into(),
                },
                "execution_unconfirmed",
            ),
        ];
        for (error, code) in cases {
            let diagnostic = embedded_runtime_diagnostic(&error);
            assert_eq!(diagnostic.code, code);
            assert_eq!(diagnostic.severity, HostDiagnosticSeverity::Warning);
            assert!(!diagnostic.message.contains("/private/source"));
            assert!(!diagnostic.message.contains("raw-body"));
        }
    }

    #[test]
    fn embedded_delete_persistence_failure_diagnostic_is_bounded_and_path_free() {
        let diagnostic =
            embedded_runtime_diagnostic(&EmbeddedRuntimeError::WorkerDeletePersistenceFailed {
                worker_id: EmbeddedWorkerId::now_v7(),
                message: "/private/runtime/workers/raw-os-error".to_string(),
            });

        assert_eq!(diagnostic.code, "worker_delete_persistence_failed");
        assert_eq!(diagnostic.severity, HostDiagnosticSeverity::Error);
        assert!(diagnostic.message.len() <= 256);
        assert!(!diagnostic.message.contains("/private/runtime"));
    }

    #[test]
    fn embedded_store_commit_unknown_diagnostic_is_path_free() {
        let diagnostic =
            embedded_runtime_diagnostic(&EmbeddedRuntimeError::StoreCommitOutcomeUnknown {
                operation: "sync Worker aggregate directory",
                path: std::path::PathBuf::from("/private/runtime/workers/worker.json"),
                source: std::io::Error::other("raw fsync failure"),
            });

        assert_eq!(diagnostic.code, "embedded_runtime_store_commit_unknown");
        assert_eq!(diagnostic.severity, HostDiagnosticSeverity::Error);
        assert!(!diagnostic.message.contains("/private/runtime"));
        assert!(!diagnostic.message.contains("raw fsync failure"));
    }

    #[test]
    fn strict_remote_runtime_dns_resolution_has_a_short_timeout() {
        let error = resolve_remote_addresses_with_timeout(Duration::from_millis(1), || {
            std::thread::sleep(Duration::from_millis(50));
            Ok(Vec::new())
        })
        .unwrap_err();
        assert_eq!(error, "endpoint DNS resolution timed out");
    }

    #[test]
    fn strict_remote_runtime_egress_rejects_disallowed_endpoint_before_client_use() {
        let config = RemoteRuntimeConfig::new(
            "runtime-private",
            "Private Runtime",
            "https://169.254.169.254/latest/meta-data",
            None,
        )
        .with_strict_public_egress(true);
        let error = match RemoteWorkerRuntime::new(
            config,
            "workspace-a".to_string(),
            "http://127.0.0.1:1".to_string(),
        ) {
            Err(error) => error,
            Ok(_) => panic!("disallowed endpoint unexpectedly produced a Runtime client"),
        };
        assert!(matches!(
            error,
            RuntimeRegistryError::RuntimeOperationFailed { code, .. }
                if code == "remote_runtime_endpoint_not_allowed"
        ));
    }

    #[test]
    fn strict_remote_runtime_egress_accepts_and_pins_public_https_address() {
        let config =
            RemoteRuntimeConfig::new("runtime-public", "Public Runtime", "https://8.8.8.8", None)
                .with_strict_public_egress(true);
        RemoteWorkerRuntime::new(
            config,
            "workspace-a".to_string(),
            "http://127.0.0.1:1".to_string(),
        )
        .unwrap();
    }

    #[test]
    fn loopback_runtime_origin_accepts_only_literal_clean_http_or_https_origins() {
        assert!(is_loopback_runtime_origin("http://127.0.0.1:8788"));
        assert!(is_loopback_runtime_origin("https://127.0.0.1"));
        assert!(is_loopback_runtime_origin("http://[::1]:8788"));
        for endpoint in [
            "http://localhost:8788",
            "http://10.0.0.1:8788",
            "http://127.0.0.1:8788/path",
            "http://127.0.0.1:8788/?query=1",
            "http://user@127.0.0.1:8788",
            "ftp://127.0.0.1:8788",
        ] {
            assert!(!is_loopback_runtime_origin(endpoint), "{endpoint}");
        }
    }

    #[test]
    fn remote_worker_create_timeout_covers_runtime_phase_budgets() {
        assert!(REMOTE_WORKER_CREATE_TIMEOUT > Duration::from_secs(60 + 10 + 5));
    }

    #[test]
    fn remote_working_directory_create_timeout_covers_git_budget() {
        assert!(REMOTE_WORKING_DIRECTORY_CREATE_TIMEOUT > Duration::from_secs(300));
        assert!(
            REMOTE_WORKING_DIRECTORY_CREATE_TIMEOUT
                > worker_runtime::resource::DEFAULT_BACKEND_RESOURCE_FETCH_TIMEOUT
        );
    }

    fn test_create_binding() -> WorkerCreateBinding {
        WorkerCreateBinding {
            plugin_execution: None,
            worker_id: EmbeddedWorkerId::now_v7(),
            create_fingerprint: "sha256:test-create".to_string(),
        }
    }

    fn test_workspace_api() -> WorkspaceApiRef {
        WorkspaceApiRef {
            workspace_id: "workspace-test".to_string(),
            base_url: "http://127.0.0.1:8787".to_string(),
        }
    }

    #[test]
    fn worker_summary_keeps_flat_wire_identity_while_using_structured_internal_identity() {
        let summary = placeholder_worker("placeholder");
        assert_eq!(
            summary.worker,
            RuntimeWorkerRef::new("placeholder", "worker-placeholder")
        );
        let value = serde_json::to_value(summary).unwrap();
        assert_eq!(value["runtime_id"], "placeholder");
        assert_eq!(value["worker_id"], "worker-placeholder");
        assert!(value.get("worker").is_none());

        let lifecycle = WorkerLifecycleResult {
            command: None,
            cleanup_failures: Vec::new(),
            replayed: false,
            state: InternalWorkerOperationState::Accepted,
            worker: RuntimeWorkerRef::new("arcadia", "30"),
            diagnostics: Vec::new(),
        };
        let value = serde_json::to_value(lifecycle).unwrap();
        assert_eq!(value["runtime_id"], "arcadia");
        assert_eq!(value["worker_id"], "30");
        assert!(value.get("worker").is_none());
    }

    #[test]
    fn embedded_builtin_decodal_profiles_resolve_through_archive() {
        let root = tempfile::tempdir().unwrap();
        let broker = BackendResourceBroker::default();
        let runtime_id = "runtime-test";
        let bundle = builtin_profile_config_bundle(
            &ProfileSelector::Builtin("builtin:companion".to_string()),
            "workspace-test",
            Some(runtime_id),
            &broker,
            ProfileSourceArchiveTransport::BackendResourceHandle,
        )
        .unwrap();
        let handle = bundle.profile_source_archive_handle.as_ref().unwrap();
        assert!(bundle.profile_source_archive.is_none());
        let response = broker
            .fetch_resource(worker_runtime::resource::BackendResourceFetchRequest {
                handle: handle.clone(),
                runtime_id: runtime_id.to_string(),
                worker_id: None,
                audit_correlation_id: handle.audit_correlation_id.clone(),
            })
            .unwrap();
        let archive =
            worker_runtime::resource::profile_source_archive_from_response(handle, response)
                .unwrap()
                .verify()
                .unwrap();
        assert!(!archive.reference().source_graph.entrypoints.is_empty());
        for selector_key in archive.reference().source_graph.entrypoints.keys() {
            let manifest = archive
                .resolve_profile(selector_key, root.path(), "embedded-test-worker")
                .unwrap();
            assert_eq!(manifest.worker.name, "embedded-test-worker");
        }
        let companion = archive
            .resolve_profile("builtin:companion", root.path(), "embedded-test-companion")
            .unwrap();
        assert!(companion.feature.manage_workdir.enabled);
        assert!(companion.feature.sub_worker.enabled);
        assert!(companion.feature.worker.enabled);
        assert!(!companion.feature.worker.direct_spawn);
        assert!(companion.feature.workspace_worker_discovery.enabled);
        let default_from_archive = archive
            .resolve_profile("builtin:default", root.path(), "embedded-test-default")
            .unwrap();
        let default_from_native = manifest::ProfileResolver::new()
            .with_workspace_base(root.path())
            .resolve(
                &manifest::ProfileSelector::source_named(
                    manifest::ProfileRegistrySource::Builtin,
                    "default",
                ),
                manifest::ProfileResolveOptions::with_worker_name("embedded-test-default"),
            )
            .unwrap()
            .manifest;
        let mut archive_value = serde_json::to_value(&default_from_archive).unwrap();
        let mut native_value = serde_json::to_value(&default_from_native).unwrap();
        let archive_profile = archive_value
            .as_object_mut()
            .and_then(|value| value.remove("profile"))
            .expect("archive resolution records Profile provenance");
        let native_profile = native_value
            .as_object_mut()
            .and_then(|value| value.remove("profile"))
            .expect("native resolution records Profile provenance");
        assert_eq!(archive_value, native_value);
        assert_eq!(archive_profile["source"]["kind"], "archive");
        assert_eq!(native_profile["source"]["kind"], "registry");
        assert!(default_from_archive.feature.sub_worker.enabled);
        assert!(!default_from_archive.feature.ticket.enabled);

        let coder = archive
            .resolve_profile("builtin:coder", root.path(), "embedded-test-coder")
            .unwrap();
        assert!(coder.feature.sub_worker.enabled);
        assert!(!coder.feature.worker.enabled);
    }

    #[test]
    fn remote_default_bundle_inlines_profile_archive_for_standalone_runtime() {
        let root = tempfile::tempdir().unwrap();
        let broker = BackendResourceBroker::default();
        let runtime_id = "remote:test";
        let bundle = builtin_profile_config_bundle(
            &ProfileSelector::Builtin("builtin:coder".to_string()),
            "workspace-test",
            Some(runtime_id),
            &broker,
            ProfileSourceArchiveTransport::Inline,
        )
        .unwrap();
        assert!(bundle.profile_source_archive_handle.is_none());
        let archive = bundle
            .profile_source_archive
            .as_ref()
            .expect("remote built-in bundle carries inline profile archive")
            .verify()
            .unwrap();
        let manifest = archive
            .resolve_profile("builtin:coder", root.path(), "remote-test-worker")
            .unwrap();
        assert_eq!(manifest.worker.name, "remote-test-worker");
        assert!(manifest.feature.sub_worker.enabled);
        assert!(!manifest.feature.worker.enabled);
    }

    #[test]
    fn resolved_project_profile_archive_is_used_for_runtime_delivery() {
        let broker = BackendResourceBroker::default();
        let builtin_selector = ProfileSelector::Builtin("builtin:coder".to_string());
        let archive = crate::profile_settings::builtin_profile_source_archive(&builtin_selector)
            .expect("build stand-in project profile archive");
        let mut bundle = builtin_profile_config_bundle(
            &builtin_selector,
            "workspace-test",
            Some("runtime-test"),
            &broker,
            ProfileSourceArchiveTransport::Inline,
        )
        .expect("build project profile bundle");
        bundle.profile_source_archive = Some(archive.clone());
        let mut request = embedded_spawn_request();
        request.profile = ProfileSelector::Named("project:custom".to_string());
        request.resolved_config_bundle = Some(bundle);

        let delivered = profile_source_archive_for_request(&request, &request.profile)
            .expect("resolve project profile archive");
        assert_eq!(delivered.reference, archive.reference);
        assert_eq!(delivered.content, archive.content);
    }

    #[test]
    fn runtime_input_contract_preserves_every_input_kind() {
        for kind in [
            EmbeddedWorkerInputKind::User,
            EmbeddedWorkerInputKind::UserIfIdle,
            EmbeddedWorkerInputKind::Notify,
            EmbeddedWorkerInputKind::Compact,
            EmbeddedWorkerInputKind::RegisterPeer,
        ] {
            let input = EmbeddedWorkerInput {
                kind,
                content: "contract test".to_string(),
                source: Some(protocol::AuthenticatedInputSource::Account {
                    account_id: "contract-account".into(),
                }),
                submission_request_id: Some("contract-request".to_string()),
                segments: Some(vec![protocol::Segment::text("contract test")]),
            };
            let wire: runtime_api::WorkerInput = runtime_contract_convert(input.clone()).unwrap();
            let decoded: EmbeddedWorkerInput = runtime_contract_convert(wire).unwrap();
            assert_eq!(decoded, input);
        }
    }

    #[test]
    fn feature_invocation_and_completion_context_survive_runtime_contract() {
        let segments = vec![
            protocol::Segment::FeatureInvoke {
                invocation: protocol::FeatureInvocation {
                    invocation_id: "stable-request".into(),
                    identity: protocol::FeatureInvocationIdentity("builtin:test/prepare".into()),
                    name: "prepare".into(),
                    arguments: vec![protocol::InvocationArgumentValue {
                        name: "path".into(),
                        value: protocol::InvocationValue::String("資料/a b".into()),
                    }],
                },
            },
            protocol::Segment::text(" subsequent prose"),
        ];
        let input = EmbeddedWorkerInput {
            kind: EmbeddedWorkerInputKind::User,
            content: protocol::Segment::flatten_to_text(&segments),
            source: None,
            submission_request_id: Some("submit-request".into()),
            segments: Some(segments),
        };
        let wire: runtime_api::WorkerInput = runtime_contract_convert(input.clone()).unwrap();
        let restored: EmbeddedWorkerInput = runtime_contract_convert(wire).unwrap();
        assert_eq!(restored, input);
        let request = WorkerCompletionsRequest {
            kind: protocol::CompletionKind::FeatureArgument,
            prefix: "資料/".into(),
            context: Some(protocol::CompletionContext {
                invocation: protocol::FeatureInvocationIdentity("builtin:test/prepare".into()),
                argument: Some("path".into()),
            }),
            request_id: Some("completion-nonce".into()),
        };
        let wire: runtime_api::CompletionRequest =
            runtime_contract_convert(request.clone()).unwrap();
        let restored: WorkerCompletionsRequest = runtime_contract_convert(wire).unwrap();
        assert_eq!(restored, request);
    }

    #[test]
    fn remote_profile_source_uses_workspace_config_archive_reference() {
        let request = embedded_spawn_request();
        let profile = ProfileSelector::Builtin("builtin:coder".to_string());
        let expected = profile_source_archive_for_request(&request, &profile)
            .unwrap()
            .reference;
        let source = profile_source_archive_workspace_config_source(&request, &profile).unwrap();
        assert_eq!(
            source,
            ProfileSourceArchiveSource::WorkspaceConfig { archive: expected }
        );
    }

    #[test]
    fn embedded_archive_rejects_unknown_selectors() {
        let broker = BackendResourceBroker::default();
        let runtime_id = "runtime-test";
        assert!(
            builtin_profile_config_bundle(
                &ProfileSelector::Builtin("builtin:missing".to_string()),
                "workspace-test",
                Some(runtime_id),
                &broker,
                ProfileSourceArchiveTransport::BackendResourceHandle,
            )
            .is_err()
        );
        assert!(
            builtin_profile_config_bundle(
                &ProfileSelector::Named("custom".to_string()),
                "workspace-test",
                Some(runtime_id),
                &broker,
                ProfileSourceArchiveTransport::BackendResourceHandle,
            )
            .is_err()
        );
    }

    fn test_config_bundle() -> ConfigBundle {
        ConfigBundle {
            metadata: worker_runtime::config_bundle::ConfigBundleMetadata {
                id: "bundle-1".to_string(),
                digest: String::new(),
                workspace_id: "local:test".to_string(),
                created_at: "2026-06-26T00:00:00Z".to_string(),
                provenance: worker_runtime::config_bundle::ConfigBundleProvenance {
                    source: "workspace-server-test".to_string(),
                    detail: None,
                },
            },
            profiles: vec![worker_runtime::config_bundle::ConfigProfileDescriptor {
                selector: ProfileSelector::Builtin("builtin:coder".to_string()),
                label: Some("Coder".to_string()),
            }],
            declarations: vec![worker_runtime::config_bundle::ConfigDeclaration {
                kind: worker_runtime::config_bundle::ConfigDeclarationKind::CapabilityGrant,
                name: "read".to_string(),
                reference: "capability:read".to_string(),
            }],
            prompt_catalog: None,
            profile_source_archive: None,
            profile_source_archive_handle: None,
        }
        .with_computed_digest()
    }

    struct FailingSpawnBackend;

    impl worker_runtime::execution::WorkerExecutionBackend for FailingSpawnBackend {
        fn backend_id(&self) -> &str {
            "workspace-server-failing-spawn-backend"
        }

        fn spawn_worker(
            &self,
            _request: worker_runtime::execution::WorkerExecutionSpawnRequest,
        ) -> worker_runtime::execution::WorkerExecutionSpawnResult {
            worker_runtime::execution::WorkerExecutionSpawnResult::Errored(
                worker_runtime::execution::WorkerExecutionResult::errored(
                    worker_runtime::execution::WorkerExecutionOperation::Spawn,
                    "provider setup failed at /tmp/secret-provider-config token=secret-value session_id=session-42",
                ),
            )
        }

        fn dispatch_input(
            &self,
            _worker_ref: &EmbeddedWorkerRef,
            _input: EmbeddedWorkerInput,
        ) -> worker_runtime::execution::WorkerExecutionResult {
            worker_runtime::execution::WorkerExecutionResult::rejected(
                worker_runtime::execution::WorkerExecutionOperation::Input,
                "spawn failed before input could be dispatched",
            )
        }
    }

    struct ObservingExecutionBackend {
        response: RepositoryRefObservation,
        observed: Arc<Mutex<Vec<RepositoryRefObservationRequest>>>,
    }

    impl worker_runtime::execution::WorkerExecutionBackend for ObservingExecutionBackend {
        fn backend_id(&self) -> &str {
            "repository-observation-test-backend"
        }

        fn spawn_worker(
            &self,
            _request: worker_runtime::execution::WorkerExecutionSpawnRequest,
        ) -> worker_runtime::execution::WorkerExecutionSpawnResult {
            unreachable!("Repository observation test does not spawn Workers")
        }

        fn dispatch_input(
            &self,
            _worker_ref: &EmbeddedWorkerRef,
            _input: EmbeddedWorkerInput,
        ) -> worker_runtime::execution::WorkerExecutionResult {
            unreachable!("Repository observation test does not dispatch Worker input")
        }

        fn observe_repository_ref(
            &self,
            request: &RepositoryRefObservationRequest,
        ) -> Result<
            RepositoryRefObservation,
            worker_runtime::working_directory::WorkingDirectoryDiagnostic,
        > {
            self.observed.lock().unwrap().push(request.clone());
            Ok(self.response.clone())
        }
    }

    fn repository_publication_request_fixture() -> RepositoryPublicationRequest {
        RepositoryPublicationRequest {
            binding: worker_runtime::catalog::RepositoryPublicationBinding {
                workspace_id: "workspace-a".into(),
                merge_request_id: "mr-publication".into(),
                operation_id: "publication-operation".into(),
                repository_id: "repository-publication".into(),
                repository_source_fingerprint: "source-fingerprint".into(),
                target: "refs/heads/main".into(),
                source: "a".repeat(40),
                approval_event_id: "approval-event".into(),
                owner_operation_id: "owner-operation".into(),
                worker: worker_runtime::identity::RuntimeWorkerRef::new(
                    "runtime-test",
                    EmbeddedWorkerId::now_v7().to_string(),
                ),
                working_directory_id: "publication-workdir".into(),
                connection_id: "publication-connection".into(),
                alias: workdir::WorkdirAttachmentAlias::new("source").unwrap(),
                target_before: "b".repeat(40),
            },
            repository: worker_runtime::catalog::WorkingDirectoryRepository {
                id: "repository-publication".into(),
                provider: "git".into(),
                source: server_api::RepositorySource {
                    kind: server_api::RepositorySourceKind::LocalPath,
                    uri: "/not-accessed/publication.git".into(),
                },
                source_fingerprint: "source-fingerprint".into(),
                selector: None,
            },
            materialization: worker_runtime::catalog::RepositoryMaterializationContext {
                workspace_id: "workspace-a".into(),
                runtime_id: "runtime-test".into(),
                operation_id: "publication-operation".into(),
                config_projection_digest: "config-projection".into(),
                ssh: None,
            },
        }
    }

    #[test]
    fn embedded_runtime_forwards_repository_ref_observation_to_execution_backend() {
        let observed = Arc::new(Mutex::new(Vec::new()));
        let expected = RepositoryRefObservation {
            repository_id: "repository-1".to_string(),
            source_fingerprint: "sha256:source".to_string(),
            selector: "refs/heads/published".to_string(),
            resolved_ref: "0123456789012345678901234567890123456789".to_string(),
            contained_commit: None,
            observed_at_epoch_seconds: 42,
        };
        let runtime = EmbeddedWorkerRuntime::new_memory_with_execution_backend(
            "workspace-test",
            Arc::new(ObservingExecutionBackend {
                response: expected.clone(),
                observed: observed.clone(),
            }),
        )
        .unwrap();
        let request = RepositoryRefObservationRequest {
            required_ancestor: None,
            repository: worker_runtime::catalog::WorkingDirectoryRepository {
                id: "repository-1".to_string(),
                provider: "git".to_string(),
                source: server_api::RepositorySource {
                    kind: server_api::RepositorySourceKind::LocalPath,
                    uri: "/provider/repository.git".to_string(),
                },
                source_fingerprint: "sha256:source".to_string(),
                selector: None,
            },
            selector: "refs/heads/published".to_string(),
            materialization: None,
        };

        assert_eq!(
            runtime.observe_repository_ref(request.clone()).unwrap(),
            expected
        );
        assert_eq!(observed.lock().unwrap().as_slice(), &[request]);
    }

    #[derive(Default)]
    struct AcceptingExecutionBackend {
        contexts:
            Mutex<HashMap<EmbeddedWorkerRef, worker_runtime::execution::WorkerExecutionContext>>,
    }

    impl worker_runtime::execution::WorkerExecutionBackend for AcceptingExecutionBackend {
        fn backend_id(&self) -> &str {
            "workspace-server-test-backend"
        }

        fn spawn_worker(
            &self,
            request: worker_runtime::execution::WorkerExecutionSpawnRequest,
        ) -> worker_runtime::execution::WorkerExecutionSpawnResult {
            self.contexts
                .lock()
                .unwrap()
                .insert(request.worker_ref.clone(), request.context);
            worker_runtime::execution::WorkerExecutionSpawnResult::Connected {
                worker_state: protocol::WorkerStateSnapshot {
                    ..protocol::WorkerStatus::Idle.into()
                },
                workdir_attachments: request
                    .workdir_attachments
                    .iter()
                    .map(|(alias, binding)| {
                        worker_runtime::catalog::WorkingDirectoryAttachmentStatus {
                            alias: alias.clone(),
                            working_directory: binding.status(),
                        }
                    })
                    .collect(),
            }
        }

        fn dispatch_input(
            &self,
            worker_ref: &EmbeddedWorkerRef,
            input: EmbeddedWorkerInput,
        ) -> worker_runtime::execution::WorkerExecutionResult {
            let context = self.contexts.lock().unwrap().get(worker_ref).cloned();
            let Some(context) = context else {
                return worker_runtime::execution::WorkerExecutionResult::rejected(
                    worker_runtime::execution::WorkerExecutionOperation::Input,
                    "missing test context",
                );
            };
            let submission_request_id = input.submission_request_id.clone();
            let content = input.content;
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(10));
                let _ = context.publish_protocol_event(protocol::Event::WorkerState {
                    snapshot: protocol::WorkerStatus::Running.into(),
                });
                let _ = context.publish_protocol_event(protocol::Event::TextDone {
                    text: format!("echo: {content}"),
                });
                let _ = context.publish_protocol_event(protocol::Event::RunEnd {
                    result: protocol::RunResult::Finished,
                });
                let _ = context.publish_protocol_event(protocol::Event::WorkerState {
                    snapshot: protocol::WorkerStatus::Idle.into(),
                });
            });
            if let Some(submission_request_id) = submission_request_id {
                worker_runtime::execution::WorkerExecutionResult::accepted_submission(
                    worker_runtime::execution::WorkerExecutionOperation::Input,
                    submission_request_id,
                    uuid::Uuid::now_v7().to_string(),
                    protocol::SubmissionDisposition::Started,
                )
            } else {
                worker_runtime::execution::WorkerExecutionResult::accepted(
                    worker_runtime::execution::WorkerExecutionOperation::Input,
                )
            }
        }
    }

    #[derive(Clone)]
    struct FixtureRuntime {
        runtime_id: String,
        host_id: String,
        workers: Vec<InternalWorkerSummary>,
        observed_prompt_digests: Arc<Mutex<Vec<String>>>,
    }

    impl FixtureRuntime {
        fn with_worker(runtime_id: &str, host_id: &str, worker_id: &str, label: &str) -> Self {
            Self {
                runtime_id: runtime_id.to_string(),
                host_id: host_id.to_string(),
                workers: vec![InternalWorkerSummary {
                    last_finished_submission_request_id: None,
                    observation: runtime_api::WorkerObservationState::Unavailable,
                    restore_observation_token: None,
                    lifecycle: None,
                    worker: RuntimeWorkerRef::new(runtime_id, worker_id),
                    host_id: host_id.to_string(),
                    display_name: label.to_string(),
                    label: label.to_string(),
                    profile: None,
                    singleton_key: None,
                    tags: Vec::new(),
                    workspace: InternalWorkerWorkspaceSummary {
                        visibility: "opaque".to_string(),
                        identity: host_id.to_string(),
                        workspace_id: None,
                    },
                    availability: protocol::subscription::SubscriptionWorkerAvailability::Observed,
                    state: "available".to_string(),
                    execution_reconstructed: false,
                    worker_state: None,
                    last_seen_at: None,
                    pinned: false,
                    retention_state: "transient".to_string(),
                    implementation: InternalWorkerImplementationSummary {
                        kind: "fixture".to_string(),
                        display_hint: "test fixture".to_string(),
                    },
                    workdir_attachments: Vec::new(),
                    diagnostics: Vec::new(),
                }],
                observed_prompt_digests: Arc::new(Mutex::new(Vec::new())),
            }
        }
    }

    impl WorkspaceWorkerRuntime for FixtureRuntime {
        fn runtime_id(&self) -> &str {
            &self.runtime_id
        }

        fn observe_workspace_prompt_projection(
            &self,
            projection: worker::WorkspacePromptProjection,
        ) -> Result<(), RuntimeControlCause> {
            self.observed_prompt_digests
                .lock()
                .map_err(|_| RuntimeControlCause::StateUnavailable)?
                .push(projection.projection_digest);
            Ok(())
        }

        fn runtime_summary(&self, _limit: usize) -> InternalRuntimeSummary {
            InternalRuntimeSummary {
                runtime_id: self.runtime_id.clone(),
                label: self.runtime_id.clone(),
                kind: "fixture".to_string(),
                status: "available".to_string(),
                source: InternalRuntimeSourceSummary::embedded_worker_runtime_reserved(),
                host_ids: vec![self.host_id.clone()],
                worker_creation_available: false,
                os: "test".to_string(),
                arch: "test".to_string(),
                diagnostics: Vec::new(),
            }
        }

        fn list_hosts(&self, _limit: usize) -> RuntimeList<InternalHostSummary> {
            RuntimeList::new(
                vec![InternalHostSummary {
                    runtime_id: self.runtime_id.clone(),
                    host_id: self.host_id.clone(),
                    label: "fixture host".to_string(),
                    kind: "fixture".to_string(),
                    status: "available".to_string(),
                    observed_at: "unknown".to_string(),
                    last_seen_at: None,
                    os: "test".to_string(),
                    arch: "test".to_string(),
                    diagnostics: Vec::new(),
                }],
                Vec::new(),
            )
        }

        fn list_workers(&self, limit: usize) -> RuntimeList<InternalWorkerSummary> {
            RuntimeList::new(
                self.workers.iter().take(limit).cloned().collect(),
                Vec::new(),
            )
        }

        fn worker(&self, worker_id: &str) -> WorkerLookupResult {
            match self
                .workers
                .iter()
                .find(|worker| worker.worker.worker_id == worker_id)
            {
                Some(worker) => WorkerLookupResult::found(worker.clone()),
                None => WorkerLookupResult::missing(),
            }
        }
    }

    #[test]
    fn registry_worker_lookup_is_scoped_by_runtime_id() {
        let registry = RuntimeRegistry::new(vec![
            Arc::new(FixtureRuntime::with_worker(
                "runtime-a",
                "host-a",
                "shared-worker",
                "worker from runtime a",
            )),
            Arc::new(FixtureRuntime::with_worker(
                "runtime-b",
                "host-b",
                "shared-worker",
                "worker from runtime b",
            )),
        ]);

        let from_runtime_b = registry
            .worker(&RuntimeWorkerRef::new("runtime-b", "shared-worker"))
            .unwrap();
        assert_eq!(from_runtime_b.worker.runtime_id, "runtime-b");
        assert_eq!(from_runtime_b.host_id, "host-b");
        assert_eq!(from_runtime_b.label, "worker from runtime b");

        let from_runtime_a = registry
            .worker(&RuntimeWorkerRef::new("runtime-a", "shared-worker"))
            .unwrap();
        assert_eq!(from_runtime_a.worker.runtime_id, "runtime-a");
        assert_eq!(from_runtime_a.host_id, "host-a");
        assert_eq!(from_runtime_a.label, "worker from runtime a");
    }

    #[test]
    fn registry_gate_rejects_cached_runtime_immediately_after_binding_revocation() {
        let remote =
            FixtureRuntime::with_worker("runtime-a", "host-a", "worker-a", "worker from runtime a");
        let remote_observed = remote.observed_prompt_digests.clone();
        let embedded = FixtureRuntime::with_worker(
            EMBEDDED_RUNTIME_ID,
            "embedded-host",
            "embedded-worker",
            "embedded worker",
        );
        let embedded_observed = embedded.observed_prompt_digests.clone();
        let registry = RuntimeRegistry::new(vec![Arc::new(remote), Arc::new(embedded)]);
        let active = Arc::new(Mutex::new(true));
        let gate_state = active.clone();
        registry.set_runtime_binding_gate(move |_| {
            *gate_state.lock().expect("gate state lock poisoned")
        });
        assert_eq!(registry.list_runtimes(10).items.len(), 2);
        assert!(
            registry
                .worker(&RuntimeWorkerRef::new("runtime-a", "worker-a"))
                .is_ok()
        );

        *active.lock().expect("gate state lock poisoned") = false;
        assert_eq!(registry.list_runtimes(10).items.len(), 1);
        assert!(matches!(
            registry.worker(&RuntimeWorkerRef::new("runtime-a", "worker-a")),
            Err(RuntimeRegistryError::UnknownRuntime(runtime_id)) if runtime_id == "runtime-a"
        ));

        let catalog = worker::EffectivePromptCatalog::new(
            std::collections::BTreeMap::from([(
                "default".to_string(),
                "workspace prompt".to_string(),
            )]),
            "schema",
            "toolchain",
        )
        .unwrap();
        let expected_digest = catalog.catalog_digest.clone();
        let projection = worker::WorkspacePromptProjection::new(
            "workspace-a",
            "source-content",
            catalog.catalog_digest.clone(),
            catalog,
        )
        .unwrap();
        assert_eq!(
            registry.observe_workspace_prompt_projection(projection),
            vec![RuntimePromptProjectionObservation {
                runtime_id: EMBEDDED_RUNTIME_ID.to_string(),
                result: Ok(()),
            }]
        );
        assert!(remote_observed.lock().unwrap().is_empty());
        assert_eq!(*embedded_observed.lock().unwrap(), vec![expected_digest]);
    }

    #[test]
    fn registry_broadcasts_workspace_prompt_projection_digests() {
        let runtime =
            FixtureRuntime::with_worker("runtime-a", "host-a", "worker-a", "worker from runtime a");
        let observed = runtime.observed_prompt_digests.clone();
        let registry = RuntimeRegistry::new(vec![Arc::new(runtime)]);
        let catalog = worker::EffectivePromptCatalog::new(
            std::collections::BTreeMap::from([(
                "default".to_string(),
                "workspace prompt".to_string(),
            )]),
            "schema",
            "toolchain",
        )
        .unwrap();
        let expected_digest = catalog.catalog_digest.clone();
        let projection = worker::WorkspacePromptProjection::new(
            "workspace-a",
            "source-content",
            catalog.catalog_digest.clone(),
            catalog,
        )
        .unwrap();

        let observations = registry.observe_workspace_prompt_projection(projection);

        assert_eq!(
            observations,
            vec![RuntimePromptProjectionObservation {
                runtime_id: "runtime-a".to_string(),
                result: Ok(()),
            }]
        );
        assert_eq!(*observed.lock().unwrap(), vec![expected_digest]);
    }

    #[test]
    fn registry_worker_list_can_be_scoped_by_runtime_id() {
        let registry = RuntimeRegistry::new(vec![
            Arc::new(FixtureRuntime::with_worker(
                "runtime-a",
                "host-a",
                "shared-worker",
                "worker from runtime a",
            )),
            Arc::new(FixtureRuntime::with_worker(
                "runtime-b",
                "host-b",
                "shared-worker",
                "worker from runtime b",
            )),
        ]);

        let listed = registry.list_workers_for_runtime("runtime-b", 10).unwrap();
        assert_eq!(listed.items.len(), 1);
        assert_eq!(listed.items[0].worker.runtime_id, "runtime-b");
        assert_eq!(listed.items[0].host_id, "host-b");
        assert_eq!(listed.items[0].label, "worker from runtime b");
    }

    #[test]
    fn registry_keeps_companion_profile_workers_visible() {
        let mut runtime =
            FixtureRuntime::with_worker("runtime-a", "host-a", "worker-a", "Companion Worker");
        runtime.workers[0].profile = Some("builtin:companion".to_string());
        let registry = RuntimeRegistry::new(vec![Arc::new(runtime)]);

        let listed = registry.list_workers_for_runtime("runtime-a", 10).unwrap();
        assert_eq!(listed.items.len(), 1);
        assert_eq!(
            listed.items[0].profile.as_deref(),
            Some("builtin:companion")
        );

        let worker = registry
            .worker(&RuntimeWorkerRef::new("runtime-a", "worker-a"))
            .unwrap();
        assert_eq!(worker.profile.as_deref(), Some("builtin:companion"));
    }

    #[test]
    fn registry_worker_lookup_reports_unknown_runtime_and_worker_separately() {
        let registry = RuntimeRegistry::new(vec![Arc::new(FixtureRuntime::with_worker(
            "runtime-a",
            "host-a",
            "worker-a",
            "worker from runtime a",
        ))]);

        let unknown_runtime = registry
            .worker(&RuntimeWorkerRef::new("runtime-missing", "worker-a"))
            .unwrap_err();
        assert_eq!(
            unknown_runtime,
            RuntimeRegistryError::UnknownRuntime("runtime-missing".to_string())
        );
        assert!(matches!(
            unknown_runtime.into_error(),
            Error::UnknownRuntime(runtime_id) if runtime_id == "runtime-missing"
        ));

        let unknown_worker = registry
            .worker(&RuntimeWorkerRef::new("runtime-a", "999"))
            .unwrap_err();
        assert_eq!(
            unknown_worker,
            RuntimeRegistryError::UnknownWorker {
                worker: RuntimeWorkerRef::new("runtime-a", "999"),
            }
        );
        assert!(matches!(
            unknown_worker.into_error(),
            Error::UnknownWorker { worker }
                if worker == RuntimeWorkerRef::new("runtime-a", "999")
        ));
    }

    fn embedded_spawn_request() -> WorkerSpawnRequest {
        WorkerSpawnRequest {
            intent: WorkerSpawnIntent::WorkspaceCoding,
            requested_worker_name: None,
            singleton_key: None,
            acceptance: WorkerSpawnAcceptanceRequirement::RunAccepted {
                expected_segments: 0,
            },
            profile: ProfileSelector::Builtin("builtin:coder".to_string()),
            initial_submit: Vec::new(),
            workdir_attachment_requests: Vec::new(),
            resolved_workdir_attachment_requests: Vec::new(),
            resolved_workdir_attachments: Vec::new(),
            resolved_config_bundle: None,
            resolved_worker_observation_enabled: false,
            resolved_worker_observation_grants: Vec::new(),
            resolved_control_operation: None,
            resolved_execution_grant: None,
            authorization: None,
            resolved_core_execution_grant: None,
            resolved_workspace_api: Some(test_workspace_api()),
            resolved_subjektiv_memory_settings: None,
            feature_connections: Default::default(),
            resolved_feature_initialization: Default::default(),
        }
    }

    #[test]
    fn trusted_control_operation_is_runtime_spawn_idempotency_authority() {
        let mut request = embedded_spawn_request();
        request.resolved_control_operation = Some(WorkerControlOperation {
            operation_id: "control-op-1".to_string(),
            input_fingerprint: "sha256:control-input".to_string(),
        });

        assert_eq!(
            worker_spawn_idempotency(&request).unwrap(),
            Some((
                "control-op-1".to_string(),
                "sha256:control-input".to_string(),
            ))
        );
    }

    #[test]
    fn spawn_config_bundle_ref_preserves_bundle_identity() {
        let mut request = embedded_spawn_request();
        let bundle = test_config_bundle();
        let expected_id = bundle.metadata.id.clone();
        let expected_digest = bundle.metadata.digest.clone();
        request.resolved_config_bundle = Some(bundle);

        let bundle_ref = spawn_config_bundle_ref(&request).expect("bundle reference");
        assert_eq!(bundle_ref.id, expected_id);
        assert_eq!(bundle_ref.digest, expected_digest);
    }

    #[test]
    fn runtime_create_request_serializes_only_canonical_workdir_attachments() {
        let mut request = embedded_spawn_request();
        let original_fingerprint = worker_spawn_create_fingerprint(&request).unwrap();
        let frozen_settings = manifest::SubjektivMemorySettingsSnapshot {
            workspace_id: "workspace-test".into(),
            language: "日本語".into(),
        };
        request.resolved_subjektiv_memory_settings = Some(frozen_settings.clone());
        assert_eq!(
            worker_spawn_create_fingerprint(&request).unwrap(),
            original_fingerprint
        );
        let spawn_json = serde_json::to_value(&request).unwrap();
        assert!(
            spawn_json
                .get("resolved_subjektiv_memory_settings")
                .is_none()
        );
        let mut forged = spawn_json;
        forged["resolved_subjektiv_memory_settings"] =
            serde_json::to_value(&frozen_settings).unwrap();
        assert!(serde_json::from_value::<WorkerSpawnRequest>(forged).is_err());
        request.resolved_workdir_attachments = vec![WorkingDirectoryAttachmentClaim {
            provider: Default::default(),
            alias: workdir::WorkdirAttachmentAlias::new("workdir").unwrap(),
            working_directory_id: "workdir-1".to_string(),
            relative_cwd: Some("crates/yoi".to_string()),
            capabilities: workdir::WorkdirSessionCapabilities::ALL,
        }];
        let profile_source =
            profile_source_archive_source(&request, &request.profile).expect("profile source");
        let create = runtime_create_worker_request(
            test_create_binding(),
            &request,
            profile_source,
            test_workspace_api(),
            spawn_config_bundle_ref(&request),
        );

        let value = serde_json::to_value(create).unwrap();
        assert_eq!(
            value["memory_settings"],
            serde_json::to_value(&frozen_settings).unwrap()
        );
        assert!(value.get("working_directory").is_none());
        assert!(value.get("working_directory_request").is_none());
        assert_eq!(value["workdir_attachments"].as_array().unwrap().len(), 1);
        assert_eq!(value["workdir_attachments"][0]["alias"], "workdir");
        assert_eq!(
            value["workdir_attachments"][0]["working_directory_id"],
            "workdir-1"
        );
        assert_eq!(
            value["workdir_attachments"][0]["relative_cwd"],
            "crates/yoi"
        );
        serde_json::from_value::<runtime_api::CreateWorkerRequest>(value)
            .expect("remote Runtime create payload must satisfy the strict DTO");
    }

    #[test]
    fn registry_syncs_bundle_before_embedded_spawn() {
        let runtime = EmbeddedWorkerRuntime::new_memory_with_execution_backend(
            "local:test",
            Arc::new(AcceptingExecutionBackend::default()),
        )
        .expect("test backend should connect");
        let registry = RuntimeRegistry::for_workspace(runtime);
        let mut request = embedded_spawn_request();
        let bundle = test_config_bundle();
        let bundle_ref = ConfigBundleRef {
            id: bundle.metadata.id.clone(),
            digest: bundle.metadata.digest.clone(),
        };
        request.resolved_config_bundle = Some(bundle);
        let binding = test_create_binding();

        let result = registry
            .spawn_worker("embedded-worker-runtime", binding.clone(), request)
            .expect("spawn request");
        assert_eq!(result.state, InternalWorkerOperationState::Accepted);
        assert_eq!(
            result.worker.as_ref().unwrap().worker.worker_id,
            binding.worker_id.to_string()
        );
        let check = registry
            .check_config_bundle("embedded-worker-runtime", bundle_ref)
            .expect("bundle check");
        assert_eq!(check.state, InternalWorkerOperationState::Accepted);
        assert!(check.availability.is_some());
    }

    #[test]
    fn embedded_runtime_rejects_missing_workspace_api_binding() {
        let runtime = EmbeddedWorkerRuntime::new_memory_with_execution_backend(
            "local:test",
            Arc::new(AcceptingExecutionBackend::default()),
        )
        .expect("test backend should connect");
        let mut request = embedded_spawn_request();
        request.resolved_workspace_api = None;

        let spawned = runtime.spawn_worker(test_create_binding(), request);

        assert_eq!(spawned.state, InternalWorkerOperationState::Rejected);
        assert!(
            spawned
                .diagnostics
                .iter()
                .any(|diagnostic| { diagnostic.code == "worker_workspace_api_missing" })
        );
    }

    #[test]
    fn embedded_runtime_spawn_execution_error_preserves_unknown_acceptance_and_no_input() {
        let runtime = EmbeddedWorkerRuntime::new_memory_with_execution_backend(
            "local:test",
            Arc::new(FailingSpawnBackend),
        )
        .expect("test backend should connect");
        let mut request = embedded_spawn_request();
        request.requested_worker_name = Some("friendly-name".into());
        let spawned = runtime.spawn_worker(test_create_binding(), request);
        assert_eq!(spawned.state, InternalWorkerOperationState::Unknown);
        let operation = spawned.failure.as_ref().unwrap().operation();
        assert_eq!(
            operation.acceptance,
            runtime_api::startup::CreationAcceptance::Unknown
        );
        assert_eq!(
            operation.execution,
            runtime_api::startup::ExecutionOutcome::Errored
        );
        assert!(spawned.acceptance_evidence.is_empty());
        assert_eq!(spawned.diagnostics.len(), 1);
        assert!(spawned.diagnostics.iter().any(|diagnostic| {
            diagnostic.code == "embedded_worker_create_failed"
                && diagnostic.startup.is_some()
                && !diagnostic.message.contains("provider setup failed")
                && !diagnostic.message.contains("/tmp/secret-provider-config")
                && !diagnostic.message.contains("secret-value")
                && !diagnostic.message.contains("session-42")
        }));
        assert!(spawned.worker.is_none());
    }

    #[test]
    fn worker_spawn_idempotency_fingerprint_covers_canonical_initial_submit() {
        let mut request = embedded_spawn_request();
        request.initial_submit = vec![
            Segment::Flow {
                selector: "builtin:coder-review".to_string(),
            },
            Segment::text("Implement Ticket 00001KVZSGT0Q"),
        ];
        request.acceptance = WorkerSpawnAcceptanceRequirement::RunAccepted {
            expected_segments: request.initial_submit.len(),
        };

        let first = worker_spawn_create_fingerprint(&request).unwrap();
        let repeated = worker_spawn_create_fingerprint(&request).unwrap();
        assert_eq!(first, repeated);

        let mut changed = request.clone();
        changed.initial_submit[1] = Segment::text("Different instruction");
        let changed = worker_spawn_create_fingerprint(&changed).unwrap();
        assert_ne!(first, changed);
    }

    #[test]
    fn shared_spawn_projects_typed_initial_submit_to_runtime_user_input() {
        let segments = vec![
            Segment::Flow {
                selector: "builtin:coder-review".to_string(),
            },
            Segment::text("Implement Ticket 00001"),
        ];

        let input = initial_worker_input(&segments).expect("typed initial input");

        assert_eq!(input.kind, EmbeddedWorkerInputKind::User);
        assert_eq!(input.content, Segment::flatten_to_text(&segments));
        assert_eq!(input.segments, Some(segments));
        assert!(initial_worker_input(&[]).is_none());
    }

    #[test]
    fn registry_receipt_lookup_uses_embedded_read_boundary_without_input_dispatch() {
        use worker_runtime::execution::{
            WorkerExecutionBackend, WorkerExecutionOperation, WorkerExecutionResult,
        };
        #[derive(Default)]
        struct ReceiptBackend {
            creation: AcceptingExecutionBackend,
            receipt: Mutex<Option<WorkerExecutionResult>>,
            queries: Mutex<Vec<EmbeddedWorkerInput>>,
        }
        impl WorkerExecutionBackend for ReceiptBackend {
            fn backend_id(&self) -> &str {
                "receipt-only-test-backend"
            }
            fn spawn_worker(
                &self,
                request: worker_runtime::execution::WorkerExecutionSpawnRequest,
            ) -> worker_runtime::execution::WorkerExecutionSpawnResult {
                self.creation.spawn_worker(request)
            }
            fn dispatch_input(
                &self,
                _: &EmbeddedWorkerRef,
                _: EmbeddedWorkerInput,
            ) -> WorkerExecutionResult {
                panic!("a receipt query must not dispatch input")
            }
            fn reconcile_submission(
                &self,
                _: &EmbeddedWorkerRef,
                input: EmbeddedWorkerInput,
            ) -> WorkerExecutionResult {
                self.queries.lock().unwrap().push(input);
                self.receipt.lock().unwrap().clone().unwrap_or_else(|| {
                    WorkerExecutionResult::errored(
                        WorkerExecutionOperation::Input,
                        "no stored receipt",
                    )
                })
            }
        }
        let backend = Arc::new(ReceiptBackend::default());
        let runtime = EmbeddedWorkerRuntime::new_memory_with_execution_backend(
            "workspace-test",
            backend.clone(),
        )
        .unwrap();
        let mut spawn = embedded_spawn_request();
        spawn.intent = WorkerSpawnIntent::BackendJob {
            job_id: "job-1".into(),
            attempt_id: "attempt-1".into(),
            purpose: "receipt-only test".into(),
            input_digest: format!("sha256:{}", "a".repeat(64)),
            subjektiv_consolidation: false,
            subjektiv_journal: false,
        };
        let binding = worker_runtime::catalog::BackendJobExecutionBinding {
            job_id: "job-1".into(),
            attempt_id: "attempt-1".into(),
            input_digest: Some(format!("sha256:{}", "a".repeat(64))),
            subjektiv_consolidation: false,
            subjektiv_journal: false,
        };
        let created = runtime.spawn_worker(test_create_binding(), spawn);
        let worker = created.worker.unwrap().worker;
        let registry = RuntimeRegistry::for_workspace(runtime);
        let saved = registry
            .lookup_job_worker_creation(&worker, "sha256:test-create", &binding)
            .unwrap()
            .unwrap();
        assert_eq!(saved.worker, worker);
        let mut foreign = binding.clone();
        foreign.attempt_id = "attempt-foreign".into();
        assert!(
            registry
                .lookup_job_worker_creation(&worker, "sha256:test-create", &foreign)
                .is_err()
        );
        assert!(
            registry
                .lookup_job_worker_creation(&worker, "foreign-create", &binding)
                .is_err()
        );
        let request = || WorkerInputRequest {
            source: None,
            kind: WorkerInputKind::User,
            content: "frozen input".into(),
            submission_request_id: Some("stored-request".into()),
            segments: None,
        };
        let absent = registry.reconcile_worker_input(&worker, request()).unwrap();
        assert_eq!(absent.disposition, WorkerInputDisposition::Unknown);
        *backend.receipt.lock().unwrap() = Some(WorkerExecutionResult::accepted_submission(
            WorkerExecutionOperation::Input,
            "stored-request",
            "stored-submission",
            protocol::SubmissionDisposition::Started,
        ));
        let accepted = registry.reconcile_worker_input(&worker, request()).unwrap();
        assert_eq!(accepted.state, InternalWorkerOperationState::Accepted);
        assert_eq!(accepted.runtime_run_id.as_deref(), Some("stored-request"));
        *backend.receipt.lock().unwrap() = Some(WorkerExecutionResult::accepted_submission(
            WorkerExecutionOperation::Input,
            "foreign-request",
            "stored-submission",
            protocol::SubmissionDisposition::Started,
        ));
        let foreign = registry.reconcile_worker_input(&worker, request()).unwrap();
        assert_eq!(foreign.disposition, WorkerInputDisposition::Unknown);
        let queries = backend.queries.lock().unwrap();
        assert_eq!(queries.len(), 3);
        assert!(queries.iter().all(|input| input.content == "frozen input"
            && input.submission_request_id.as_deref() == Some("stored-request")));
    }

    #[test]
    fn input_receipt_reaches_embedded_and_remote_hosts_without_erasing_uncertainty() {
        use worker_runtime::execution::{
            WorkerExecutionBackend, WorkerExecutionOperation, WorkerExecutionOutcome,
            WorkerExecutionResult, WorkerExecutionSpawnRequest, WorkerExecutionSpawnResult,
        };
        struct InputBackend {
            creation: AcceptingExecutionBackend,
            result: Mutex<WorkerExecutionResult>,
        }
        impl WorkerExecutionBackend for InputBackend {
            fn backend_id(&self) -> &str {
                "uncertain-input-test"
            }
            fn spawn_worker(
                &self,
                request: WorkerExecutionSpawnRequest,
            ) -> WorkerExecutionSpawnResult {
                self.creation.spawn_worker(request)
            }
            fn dispatch_input(
                &self,
                _: &EmbeddedWorkerRef,
                input: EmbeddedWorkerInput,
            ) -> WorkerExecutionResult {
                assert_eq!(input.kind, EmbeddedWorkerInputKind::UserIfIdle);
                assert_eq!(
                    input.submission_request_id.as_deref(),
                    Some("original-request")
                );
                self.result.lock().unwrap().clone()
            }
        }
        let backend = Arc::new(InputBackend {
            creation: AcceptingExecutionBackend::default(),
            result: Mutex::new(WorkerExecutionResult::errored(
                WorkerExecutionOperation::Input,
                "unset",
            )),
        });
        let embedded =
            EmbeddedWorkerRuntime::new_memory_with_execution_backend("local:test", backend.clone())
                .unwrap();
        let spawned = embedded.spawn_worker(test_create_binding(), embedded_spawn_request());
        assert_eq!(spawned.state, InternalWorkerOperationState::Accepted);
        let worker_id = spawned.worker.unwrap().worker.worker_id;
        let request = || WorkerInputRequest {
            kind: WorkerInputKind::UserIfIdle,
            content: "original input".into(),
            source: None,
            submission_request_id: Some("original-request".into()),
            segments: None,
        };
        let receipt = runtime_api::WorkerSubmissionAck {
            submission_request_id: "original-request".into(),
            submission_id: "durable-submission".into(),
            disposition: protocol::SubmissionDisposition::Started,
            outcome: protocol::SubmissionOutcome::InputCommitted,
        };
        // StateUnavailable is the real backend's post-acceptance task/receipt
        // bookkeeping failure. ResultUnavailable is lost acknowledgement.
        for cause in [
            RuntimeControlCause::ResultUnavailable,
            RuntimeControlCause::StateUnavailable,
        ] {
            for accepted in [false, true] {
                let mut result = WorkerExecutionResult::errored(
                    WorkerExecutionOperation::Input,
                    "PRIVATE_PROVIDER_DIAGNOSTIC",
                );
                result.control_cause = Some(cause);
                if accepted {
                    result.submission = Some(worker_runtime::execution::WorkerSubmissionAck {
                        submission_request_id: receipt.submission_request_id.clone(),
                        submission_id: receipt.submission_id.clone(),
                        disposition: receipt.disposition,
                        outcome: receipt.outcome,
                    });
                }
                assert_eq!(result.outcome, WorkerExecutionOutcome::Errored);
                *backend.result.lock().unwrap() = result;
                // Real Runtime::send_input -> WorkerExecutionRejected -> Host.
                let local = embedded.send_input(&worker_id, request());
                let expected = accepted.then(|| receipt.clone());
                assert_eq!(local.submission, expected);
                assert_eq!(local.disposition, WorkerInputDisposition::Unknown);
                assert_eq!(local.state, InternalWorkerOperationState::Rejected);
                assert_eq!(local.diagnostics[0].control, Some(cause));
                assert!(
                    !serde_json::to_string(&local)
                        .unwrap()
                        .contains("PRIVATE_PROVIDER_DIAGNOSTIC")
                );

                // Produce the response with the actual Runtime API error DTO;
                // exercise the generated HTTP client and remote Host adapter.
                let owner = runtime_api::RuntimeApiError::new(
                    500,
                    "PRIVATE_CODE",
                    "PRIVATE_PROVIDER_DIAGNOSTIC",
                )
                .with_control(cause)
                .with_submission(expected.clone());
                let problem = api_macros::HttpError::custom_response(&owner).unwrap();
                let mut response = mock_response(
                    "POST",
                    format!("/v1/workers/{worker_id}/input"),
                    true,
                    problem.status,
                    String::from_utf8(problem.body.to_vec()).unwrap(),
                );
                response.content_type = problem.content_type;
                let (url, server) = serve_mock_http(vec![response]);
                let remote = RemoteWorkerRuntime::new(
                    RemoteRuntimeConfig::new(
                        "remote:test",
                        "Remote Test",
                        url,
                        Some("secret-token".into()),
                    ),
                    "workspace-test".into(),
                    "http://127.0.0.1:8787".into(),
                )
                .unwrap();
                let remote = remote.send_input(&worker_id, request());
                server.join().unwrap();
                assert_eq!(remote.submission, expected);
                assert_eq!(remote.disposition, local.disposition);
                assert_eq!(remote.state, local.state);
                assert_eq!(remote.diagnostics[0].control, Some(cause));
                assert!(!serde_json::to_string(&remote).unwrap().contains("PRIVATE_"));
            }
        }
    }

    #[test]
    fn embedded_runtime_with_execution_backend_routes_input_and_updates_status() {
        let runtime = EmbeddedWorkerRuntime::new_memory_with_execution_backend(
            "local:test",
            Arc::new(AcceptingExecutionBackend::default()),
        )
        .expect("test backend should connect");
        let spawned = runtime.spawn_worker(test_create_binding(), embedded_spawn_request());
        assert_eq!(spawned.state, InternalWorkerOperationState::Accepted);
        let worker = spawned.worker.expect("created embedded worker");
        assert!(
            serde_json::to_value(&worker)
                .unwrap()
                .get("capabilities")
                .is_none()
        );

        let input = runtime.send_input(
            &worker.worker.worker_id,
            WorkerInputRequest {
                kind: WorkerInputKind::User,
                content: "hello".to_string(),
                source: None,
                submission_request_id: Some("tracked-input-1".to_string()),
                segments: None,
            },
        );
        assert_eq!(input.state, InternalWorkerOperationState::Accepted);
        assert_eq!(input.disposition, WorkerInputDisposition::Accepted);
        assert_eq!(input.runtime_run_id.as_deref(), Some("tracked-input-1"));

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            let detail = runtime
                .worker(&worker.worker.worker_id)
                .into_worker(runtime.runtime_id(), &worker.worker.worker_id)
                .expect("worker detail");
            if detail.state == "idle" {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for embedded execution projection"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[test]
    fn embedded_runtime_registers_routes_input_without_internal_leaks() {
        let registry = RuntimeRegistry::for_workspace(
            EmbeddedWorkerRuntime::new_memory_with_execution_backend(
                "local:test",
                Arc::new(AcceptingExecutionBackend::default()),
            )
            .expect("test backend should connect"),
        );

        let runtimes = registry.list_runtimes(10);
        let embedded_summary = runtimes
            .items
            .iter()
            .find(|runtime| runtime.runtime_id == EMBEDDED_RUNTIME_ID)
            .expect("embedded runtime summary");
        assert_eq!(
            embedded_summary.source.kind,
            InternalRuntimeSourceKind::EmbeddedWorkerRuntime
        );
        assert_eq!(
            embedded_summary.source.status,
            InternalRuntimeSourceStatus::Active
        );
        assert!(embedded_summary.worker_creation_available);

        let spawned = registry
            .spawn_worker(
                EMBEDDED_RUNTIME_ID,
                test_create_binding(),
                WorkerSpawnRequest {
                    intent: WorkerSpawnIntent::WorkspaceCoding,
                    requested_worker_name: Some("friendly-name-is-not-authority".to_string()),
                    singleton_key: None,
                    acceptance: WorkerSpawnAcceptanceRequirement::RunAccepted {
                        expected_segments: 0,
                    },
                    profile: ProfileSelector::Builtin("builtin:coder".to_string()),
                    initial_submit: Vec::new(),
                    workdir_attachment_requests: Vec::new(),
                    resolved_workdir_attachment_requests: Vec::new(),
                    resolved_workdir_attachments: Vec::new(),
                    resolved_config_bundle: None,
                    resolved_worker_observation_enabled: false,
                    resolved_worker_observation_grants: Vec::new(),
                    resolved_control_operation: None,
                    resolved_execution_grant: None,
                    authorization: None,
                    resolved_core_execution_grant: None,
                    resolved_workspace_api: Some(test_workspace_api()),
                    resolved_subjektiv_memory_settings: None,
                    feature_connections: Default::default(),
                    resolved_feature_initialization: Default::default(),
                },
            )
            .unwrap();
        assert_eq!(spawned.state, InternalWorkerOperationState::Accepted);
        assert!(
            spawned
                .acceptance_evidence
                .iter()
                .any(|evidence| evidence.kind == "embedded_runtime_backend_internal_projection")
        );
        assert!(spawned.diagnostics.is_empty());
        let worker = spawned.worker.expect("created embedded worker");
        assert_eq!(worker.display_name, "friendly-name-is-not-authority");
        assert_eq!(worker.worker.runtime_id, EMBEDDED_RUNTIME_ID);
        assert_eq!(worker.workspace.visibility, "backend_internal");
        assert_eq!(worker.workspace.identity, "runtime_registry_worker");
        assert_eq!(worker.implementation.kind, "embedded_worker_runtime");
        assert_eq!(worker.profile.as_deref(), Some("builtin:coder"));
        let input = registry
            .send_input(
                &worker.worker,
                WorkerInputRequest {
                    kind: WorkerInputKind::User,
                    content: "hello embedded runtime".to_string(),
                    source: None,
                    submission_request_id: None,
                    segments: None,
                },
            )
            .unwrap();
        assert_eq!(input.state, InternalWorkerOperationState::Accepted);
        assert_eq!(input.worker.runtime_id, EMBEDDED_RUNTIME_ID);
        assert_eq!(input.worker.worker_id, worker.worker.worker_id);

        let detail = registry.worker(&worker.worker).unwrap();

        // The public observation generation is intentionally exposed, unlike
        // private authentication tokens. Whitelist its key, not arbitrary token
        // values or other token-bearing fields.
        for summary in [&worker, &detail] {
            let token = summary.restore_observation_token.as_ref().unwrap();
            assert_eq!(uuid::Uuid::parse_str(token).unwrap().get_version_num(), 7);
        }
        let json = serde_json::to_string(&(embedded_summary, worker, input, detail))
            .unwrap()
            .replace("\"restore_observation_token\":", "\"restore_observation\":");
        for forbidden in [
            "/workspace/project",
            "metadata.json",
            "session",
            "socket",
            "token",
            "credential",
            "provider",
            "transcript",
            "can_stream_events",
            "can_read_bounded_transcript",
        ] {
            assert!(
                !json.contains(forbidden),
                "embedded runtime projection leaked forbidden term: {forbidden}: {json}"
            );
        }
    }

    #[test]
    fn embedded_backend_syncs_config_bundle_and_spawns_with_bundle_ref() {
        let registry = RuntimeRegistry::new(vec![Arc::new(
            EmbeddedWorkerRuntime::new_memory_with_execution_backend(
                "local:test",
                Arc::new(AcceptingExecutionBackend::default()),
            )
            .unwrap(),
        )]);
        let bundle = test_config_bundle();
        let sync = registry
            .sync_config_bundle(EMBEDDED_RUNTIME_ID, bundle.clone())
            .unwrap();
        assert_eq!(sync.state, InternalWorkerOperationState::Accepted);
        let reference = sync.availability.expect("bundle availability").reference;
        assert_eq!(reference.id, bundle.metadata.id);
        assert_eq!(reference.digest, bundle.metadata.digest);

        let check = registry
            .check_config_bundle(EMBEDDED_RUNTIME_ID, reference.clone())
            .unwrap();
        assert_eq!(check.state, InternalWorkerOperationState::Accepted);

        let spawned = registry
            .spawn_worker(
                EMBEDDED_RUNTIME_ID,
                test_create_binding(),
                WorkerSpawnRequest {
                    intent: WorkerSpawnIntent::WorkspaceCoding,
                    requested_worker_name: None,
                    singleton_key: None,
                    acceptance: WorkerSpawnAcceptanceRequirement::RunAccepted {
                        expected_segments: 0,
                    },
                    profile: ProfileSelector::Builtin("builtin:coder".to_string()),
                    initial_submit: Vec::new(),
                    workdir_attachment_requests: Vec::new(),
                    resolved_workdir_attachment_requests: Vec::new(),
                    resolved_workdir_attachments: Vec::new(),
                    resolved_config_bundle: None,
                    resolved_worker_observation_enabled: false,
                    resolved_worker_observation_grants: Vec::new(),
                    resolved_control_operation: None,
                    resolved_execution_grant: None,
                    authorization: None,
                    resolved_core_execution_grant: None,
                    resolved_workspace_api: Some(test_workspace_api()),
                    resolved_subjektiv_memory_settings: None,
                    feature_connections: Default::default(),
                    resolved_feature_initialization: Default::default(),
                },
            )
            .unwrap();
        assert_eq!(spawned.state, InternalWorkerOperationState::Accepted);
        assert_eq!(
            spawned.worker.unwrap().profile.as_deref(),
            Some("builtin:coder")
        );
    }

    #[test]
    fn embedded_runtime_rejects_socket_ready_acceptance_without_socket_identity() {
        let registry = RuntimeRegistry::new(vec![Arc::new(
            EmbeddedWorkerRuntime::new_memory_with_execution_backend(
                "local:test",
                Arc::new(AcceptingExecutionBackend::default()),
            )
            .unwrap(),
        )]);
        let result = registry
            .spawn_worker(
                EMBEDDED_RUNTIME_ID,
                test_create_binding(),
                WorkerSpawnRequest {
                    intent: WorkerSpawnIntent::WorkspaceCompanion,
                    requested_worker_name: None,
                    singleton_key: None,
                    acceptance: WorkerSpawnAcceptanceRequirement::SocketReady,
                    profile: ProfileSelector::Builtin("builtin:companion".to_string()),
                    initial_submit: Vec::new(),
                    workdir_attachment_requests: Vec::new(),
                    resolved_workdir_attachment_requests: Vec::new(),
                    resolved_workdir_attachments: Vec::new(),
                    resolved_config_bundle: None,
                    resolved_worker_observation_enabled: false,
                    resolved_worker_observation_grants: Vec::new(),
                    resolved_control_operation: None,
                    resolved_execution_grant: None,
                    authorization: None,
                    resolved_core_execution_grant: None,
                    resolved_workspace_api: Some(test_workspace_api()),
                    resolved_subjektiv_memory_settings: None,
                    feature_connections: Default::default(),
                    resolved_feature_initialization: Default::default(),
                },
            )
            .unwrap();
        assert_eq!(result.state, InternalWorkerOperationState::Rejected);
        assert!(result.worker.is_none());
        assert!(
            result
                .diagnostics
                .iter()
                .any(|diag| diag.code == "embedded_runtime_no_socket")
        );
    }

    #[tokio::test]
    async fn remote_runtime_client_can_initialize_inside_tokio_context() {
        let runtime = RemoteWorkerRuntime::new(
            RemoteRuntimeConfig::new(
                "remote:async-init",
                "Remote Async Init",
                "http://127.0.0.1:9",
                None,
            ),
            "workspace-test".to_string(),
            "http://127.0.0.1:8787".to_string(),
        )
        .unwrap();

        assert_eq!(runtime.runtime_id(), "remote:async-init");
    }

    #[test]
    fn remote_runtime_ping_classifies_unreachable_without_endpoint_leak() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        let runtime = RemoteWorkerRuntime::new(
            RemoteRuntimeConfig::new(
                "remote:unreachable",
                "Remote Unreachable",
                endpoint.clone(),
                Some("secret-token".to_string()),
            ),
            "workspace-test".to_string(),
            "http://127.0.0.1:8787".to_string(),
        )
        .unwrap();

        let failure = runtime.ping().unwrap_err();
        assert_eq!(failure.kind, RuntimePingFailureKind::NetworkUnreachable);
        assert_eq!(failure.diagnostic.code, "runtime_ping_network_unreachable");
        assert!(!failure.diagnostic.message.contains(&endpoint));
        assert!(!format!("{failure:?}").contains("secret-token"));
    }

    #[test]
    fn workspace_runtime_operation_matches_runtime_permission_classifier() {
        let worker_id = EmbeddedWorkerId::from_legacy_u64(1).to_string();
        assert_eq!(
            workspace_runtime_operation("POST", &format!("/v1/workers/{worker_id}/workspace-api")),
            "workers:create"
        );
        assert_eq!(
            workspace_runtime_operation("GET", &format!("/v1/workers/{worker_id}/protocol/ws")),
            "workers:protocol"
        );
        assert_eq!(
            workspace_runtime_operation(
                "POST",
                &format!("/v1/workers/{worker_id}/workdir-attachments")
            ),
            "workers:input"
        );
        assert_eq!(
            workspace_runtime_operation(
                "GET",
                &format!("/v1/workers/{worker_id}/sessions/session-1/attachments/attachment-1")
            ),
            "workers:read"
        );
        for suffix in [
            "stop",
            "stop/admit",
            "stop/outcome",
            "cancel",
            "cancel/operations",
        ] {
            assert_eq!(
                workspace_runtime_operation("POST", &format!("/v1/workers/{worker_id}/{suffix}")),
                "workers:stop"
            );
        }
        assert_eq!(
            workspace_runtime_operation("POST", &format!("/v1/workers/{worker_id}/cancel/outcome")),
            "workers:read"
        );
        assert_eq!(
            workspace_runtime_operation("POST", "/v1/session-public/material/retention/erase"),
            "workers:delete"
        );
        assert_eq!(
            workspace_runtime_operation("POST", SSH_HOST_KEY_PROBE_PATH),
            SSH_HOST_KEY_PROBE_OPERATION
        );
    }

    #[test]
    fn remote_subject_delete_uses_generated_exact_identity_transport() {
        assert_eq!(
            workspace_runtime_operation("POST", "/v1/subject-delete-worker"),
            "workers:delete"
        );
        let request = runtime_api::SubjectDeleteWorkerRequest {
            workspace_id: "workspace-test".into(),
            worker_id: EmbeddedWorkerId::now_v7(),
            create_fingerprint: "sha256:reserved-create".into(),
            operation_id: "delete-worker-1".into(),
        };
        let response = runtime_api::SubjectDeleteWorkerResponse {
            originals_absent: true,
            completed_removal: None,
            pending_removal: None,
            workspace_id: request.workspace_id.clone(),
            worker_id: request.worker_id,
            create_fingerprint: request.create_fingerprint.clone(),
            operation_id: request.operation_id.clone(),
        };
        // Only remote transport is substituted; actual Controller shutdown and
        // signed admission are covered by worker-runtime's independent suites.
        let (base_url, server) = serve_mock_http(vec![mock_response(
            "POST",
            "/v1/subject-delete-worker",
            true,
            200,
            serde_json::to_string(&response).unwrap(),
        )]);
        let registry = RuntimeRegistry::new(Vec::new());
        registry.register(
            RemoteWorkerRuntime::new(
                RemoteRuntimeConfig::new(
                    "remote:delete",
                    "Deletion transport fixture",
                    base_url,
                    Some("secret-token".into()),
                ),
                "workspace-test".into(),
                "http://127.0.0.1:8787".into(),
            )
            .unwrap(),
        );
        assert_eq!(
            registry
                .subject_delete_worker("remote:delete", request)
                .unwrap(),
            response
        );
        server.join().unwrap();
    }

    #[test]
    fn remote_subject_create_recovery_uses_generated_management_transport() {
        assert_eq!(
            workspace_runtime_operation("POST", "/v1/subject-create-recovery"),
            "workers:delete"
        );
        let request = runtime_api::SubjectCreateRecoveryRequest {
            workspace_id: "workspace-test".into(),
            worker_id: EmbeddedWorkerId::now_v7(),
            create_fingerprint: "sha256:failed-create".into(),
            operation_id: "recover-1".into(),
        };
        // Remote adapter transport only; signed Runtime authorization is tested
        // in worker-runtime's actual HTTP router suite.
        let (base_url, server) = serve_mock_http(vec![mock_response(
            "POST",
            "/v1/subject-create-recovery",
            true,
            200,
            serde_json::to_string(&request).unwrap(),
        )]);
        let registry = RuntimeRegistry::new(Vec::new());
        registry.register(
            RemoteWorkerRuntime::new(
                RemoteRuntimeConfig::new(
                    "remote:recover",
                    "Recovery transport fixture",
                    base_url,
                    Some("secret-token".into()),
                ),
                "workspace-test".into(),
                "http://127.0.0.1:8787".into(),
            )
            .unwrap(),
        );
        let response = registry
            .recover_subject_create("remote:recover", request.clone())
            .unwrap();
        assert_eq!(response.workspace_id, request.workspace_id);
        assert_eq!(response.worker_id, request.worker_id);
        assert_eq!(response.create_fingerprint, request.create_fingerprint);
        assert_eq!(response.operation_id, request.operation_id);
        server.join().unwrap();
    }

    #[test]
    fn remote_session_erasure_uses_the_generated_management_transport() {
        // The loopback fixture substitutes only the remote Runtime. This covers
        // Registry/remote-adapter DTO and route wiring, not Runtime authorization or deletion.
        let session_id = uuid::Uuid::new_v4().to_string();
        let (base_url, server) = serve_mock_http(vec![mock_response(
            "POST",
            "/v1/session-public/material/retention/erase",
            true,
            200,
            json!({"session_id": session_id}).to_string(),
        )]);
        let registry = RuntimeRegistry::new(Vec::new());
        registry.register(
            RemoteWorkerRuntime::new(
                RemoteRuntimeConfig::new(
                    "remote:erase",
                    "Erase transport fixture",
                    base_url,
                    Some("secret-token".into()),
                ),
                "workspace-test".into(),
                "http://127.0.0.1:8787".into(),
            )
            .unwrap(),
        );
        let response = registry
            .session_material_erase(
                "remote:erase",
                runtime_api::SessionMaterialEraseRequest {
                    workspace_id: "workspace-test".into(),
                    source: runtime_api::SessionPublicSource::Retained {
                        worker_id: EmbeddedWorkerId::from_legacy_u64(1),
                    },
                    expected_session_id: session_id.clone(),
                },
            )
            .unwrap();
        assert_eq!(response.session_id, session_id);
        server.join().unwrap();
    }

    #[test]
    fn repository_publication_defaults_fail_closed_through_registry() {
        let registry = RuntimeRegistry::new(vec![Arc::new(FixtureRuntime::with_worker(
            "runtime-test",
            "host-test",
            "worker-test",
            "test Worker",
        ))]);
        let request = repository_publication_request_fixture();
        assert_eq!(
            registry.publish_repository_source("runtime-test", request),
            Err(PublicationDispatchError::RuntimeUnavailable)
        );
    }

    // Registry and remote HTTP serialization are real; only the remote peer is a
    // fixture. Capability enforcement is exercised by the Runtime router suite.
    #[test]
    fn repository_publication_remote_preserves_outcomes_and_rejects_other_binding() {
        use worker_runtime::catalog::RepositoryPublicationOutcome;
        let request = repository_publication_request_fixture();
        {
            let path = runtime_api::RUNTIME_ROUTE_REPOSITORY_PUBLICATIONS_PUBLISH;
            let receipts = [
                RepositoryPublicationResult {
                    binding: request.binding.clone(),
                    outcome: RepositoryPublicationOutcome::Unknown {},
                },
                RepositoryPublicationResult {
                    binding: request.binding.clone(),
                    outcome: RepositoryPublicationOutcome::NotPublished {
                        reason: "not_ff".into(),
                    },
                },
                RepositoryPublicationResult {
                    binding: request.binding.clone(),
                    outcome: RepositoryPublicationOutcome::Published {
                        target_after: request.binding.source.clone(),
                        observed_at_epoch_seconds: 42,
                    },
                },
            ];
            let mut mismatched = receipts[2].clone();
            mismatched.binding.operation_id = "another-publication".into();
            let responses = receipts
                .iter()
                .chain([&mismatched])
                .map(|receipt| MockResponse {
                    request_body: Some(serde_json::to_value(&request).unwrap()),
                    ..mock_response(
                        "POST",
                        path,
                        true,
                        200,
                        serde_json::to_string(receipt).unwrap(),
                    )
                })
                .collect();
            let (base_url, server) = serve_mock_http(responses);
            let registry = RuntimeRegistry::new(Vec::new());
            registry.register(
                RemoteWorkerRuntime::new(
                    RemoteRuntimeConfig::new(
                        "runtime-test",
                        "Publication Runtime",
                        base_url,
                        Some("secret-token".into()),
                    ),
                    "workspace-a".into(),
                    "http://127.0.0.1:8787".into(),
                )
                .unwrap(),
            );
            let call = || registry.publish_repository_source("runtime-test", request.clone());
            for receipt in receipts {
                assert_eq!(call().unwrap(), receipt);
            }
            assert_eq!(call(), Err(PublicationDispatchError::BindingMismatch));
            server.join().unwrap();
        }
    }

    #[test]
    fn remote_runtime_registry_routes_commands_without_browser_secret_leaks() {
        let worker_id = EmbeddedWorkerId::from_legacy_u64(1).to_string();
        let worker_json = worker_json("remote:primary", &worker_id);
        let (base_url, server) = serve_mock_http(vec![
            mock_response(
                "GET",
                "/v1/workers",
                true,
                200,
                json!({ "workers": [worker_json.clone()] }).to_string(),
            ),
            mock_response(
                "GET",
                format!("/v1/workers/{worker_id}"),
                true,
                200,
                json!({ "worker": worker_json.clone() }).to_string(),
            ),
            mock_response(
                "POST",
                format!("/v1/workers/{worker_id}/input"),
                true,
                200,
                json!({
                    "ack": {
                        "worker_ref": { "runtime_id": "remote:primary", "worker_id": worker_id.clone() },
                        "status": "running"
                    }
                })
                .to_string(),
            ),
        ]);
        let secret = "secret-token-do-not-leak".to_string();
        let registry = RuntimeRegistry::new(Vec::new());
        registry.register(
            RemoteWorkerRuntime::new(
                RemoteRuntimeConfig::new(
                    "remote:primary",
                    "Remote Primary",
                    base_url.clone(),
                    Some(secret.clone()),
                ),
                "workspace-test".to_string(),
                "http://127.0.0.1:8787".to_string(),
            )
            .unwrap(),
        );

        let observation = registry
            .observation_source(&RuntimeWorkerRef::new("remote:primary", &worker_id))
            .expect("remote runtime exposes backend-owned WS observation source");
        let crate::observation::RuntimeObservationSource::RemoteWs(observation) = observation
        else {
            panic!("remote runtime should expose a remote WS observation source");
        };
        assert!(observation.endpoint.starts_with("ws://127.0.0.1:"));
        assert!(
            observation
                .endpoint
                .ends_with(&format!("/v1/workers/{worker_id}/protocol/ws"))
        );
        assert_eq!(observation.bearer_token.as_deref(), Some(secret.as_str()));

        let workers = registry.list_workers(10);
        assert_eq!(workers.items.len(), 1);
        assert_eq!(workers.items[0].worker.runtime_id, "remote:primary");
        assert_eq!(workers.items[0].worker.worker_id, worker_id.as_str());
        assert_eq!(
            workers.items[0].implementation.kind,
            "remote_worker_runtime"
        );
        assert_eq!(
            workers.items[0].workspace.identity,
            "runtime_registry_worker"
        );
        assert!(
            serde_json::to_value(&workers.items[0])
                .unwrap()
                .get("capabilities")
                .is_none()
        );

        let input = registry
            .send_input(
                &RuntimeWorkerRef::new("remote:primary", &worker_id),
                WorkerInputRequest {
                    kind: WorkerInputKind::User,
                    content: "hello remote".to_string(),
                    source: None,
                    submission_request_id: None,
                    segments: None,
                },
            )
            .unwrap();
        assert_eq!(input.state, InternalWorkerOperationState::Accepted);

        server.join().expect("mock remote server finished");
        let browser_payload = serde_json::to_string(&(workers, input)).unwrap();
        assert!(
            !browser_payload.contains(&base_url),
            "leaked base URL: {browser_payload}"
        );
        assert!(
            !browser_payload.contains(&secret),
            "leaked token: {browser_payload}"
        );
        assert!(browser_payload.contains("runtime_id"));
        assert!(browser_payload.contains("worker_id"));
    }

    #[test]
    fn remote_runtime_projection_uses_execution_availability_and_canonical_status() {
        let worker_ids = (1..=5)
            .map(|value| EmbeddedWorkerId::from_legacy_u64(value).to_string())
            .collect::<Vec<_>>();
        let worker_id = worker_ids[0].clone();
        let mut execution_unavailable =
            worker_json_with_status("remote:primary", &worker_ids[4], "running");
        execution_unavailable["execution_metadata_available"] = serde_json::json!(false);
        execution_unavailable["lifecycle"] = serde_json::json!("awaiting_restore");
        let (base_url, server) = serve_mock_http(vec![
            mock_response(
                "GET",
                "/v1/workers",
                true,
                200,
                json!({
                    "workers": [
                        worker_json_with_status("remote:primary", &worker_ids[0], "stopped"),
                        worker_json_with_status("remote:primary", &worker_ids[1], "running"),
                        worker_json_with_status("remote:primary", &worker_ids[2], "paused"),
                        worker_json_with_status("remote:primary", &worker_ids[3], "idle"),
                        execution_unavailable
                    ]
                })
                .to_string(),
            ),
            mock_response(
                "GET",
                format!("/v1/workers/{worker_id}"),
                true,
                200,
                json!({
                    "worker": worker_json_with_status(
                        "remote:primary",
                        &worker_ids[0],
                        "stopped"
                    )
                })
                .to_string(),
            ),
        ]);
        let registry = RuntimeRegistry::new(vec![Arc::new(
            RemoteWorkerRuntime::new(
                RemoteRuntimeConfig::new(
                    "remote:primary",
                    "Remote Primary",
                    base_url,
                    Some("secret-token-do-not-leak".to_string()),
                ),
                "workspace-test".to_string(),
                "http://127.0.0.1:8787".to_string(),
            )
            .unwrap(),
        )]);

        let workers = registry.list_workers(10);
        assert_eq!(workers.items.len(), 5);
        for worker in &workers.items {
            assert!(
                serde_json::to_value(worker)
                    .unwrap()
                    .get("capabilities")
                    .is_none()
            );
        }
        assert_eq!(workers.items[0].state, "stopped");
        assert_eq!(workers.items[1].state, "running");
        assert_eq!(workers.items[2].state, "paused");
        assert_eq!(workers.items[3].state, "idle");
        assert_eq!(workers.items[4].state, "execution_unavailable");
        assert_eq!(
            workers.items[4].lifecycle,
            Some(protocol::WorkerLifecycleState::AwaitingRestore)
        );
        let public = workspace_worker_summary(workers.items[4].clone(), "W-5".into(), Vec::new());
        assert_eq!(
            serde_json::to_value(public).unwrap()["lifecycle"],
            "awaiting_restore"
        );
        assert!(
            workers.items[4]
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == "worker_execution_unavailable")
        );

        let stopped_detail = registry
            .worker(&RuntimeWorkerRef::new("remote:primary", &worker_id))
            .unwrap();
        assert!(
            serde_json::to_value(&stopped_detail)
                .unwrap()
                .get("capabilities")
                .is_none()
        );
        assert_eq!(stopped_detail.state, "stopped");
        for stopped in [&workers.items[0], &stopped_detail] {
            assert_eq!(
                stopped.availability,
                protocol::subscription::SubscriptionWorkerAvailability::Observed
            );
            assert_eq!(
                stopped.observation,
                runtime_api::WorkerObservationState::Unavailable
            );
            assert!(stopped.worker_state.is_none());
            assert!(!stopped.is_current_idle());
        }
        assert_eq!(
            workers.items[4].availability,
            protocol::subscription::SubscriptionWorkerAvailability::Unavailable
        );
        assert_eq!(
            workers.items[0].availability,
            protocol::subscription::SubscriptionWorkerAvailability::Observed
        );
        assert_eq!(
            stopped_detail.availability,
            protocol::subscription::SubscriptionWorkerAvailability::Observed
        );
        assert!(stopped_detail.worker_state.is_none());
        assert_eq!(
            stopped_detail.lifecycle,
            Some(protocol::WorkerLifecycleState::Stopped)
        );

        server.join().expect("mock remote server finished");
    }

    #[test]
    fn remote_config_bundle_sync_and_check_diagnostics_are_sanitized_and_path_safe() {
        let leaked_store_path = "/var/lib/yoi/runtime/bundles/bundle-1.json";
        let leaked_session_path = ".yoi/sessions/session.jsonl";
        let digest = "0".repeat(64);
        let (base_url, server) = serve_mock_http(vec![
            mock_response(
                "POST",
                "/v1/config-bundles",
                true,
                500,
                json!({
                    "error": {
                        "code": "store_io",
                        "message": format!("failed to write {leaked_store_path}")
                    }
                })
                .to_string(),
            ),
            mock_response(
                "GET",
                "/v1/config-bundles/bundle%2F1%3Fx/availability?digest=0000000000000000000000000000000000000000000000000000000000000000",
                true,
                400,
                json!({
                    "error": {
                        "code": "invalid_request",
                        "message": format!("invalid path {leaked_session_path}")
                    }
                })
                .to_string(),
            ),
        ]);
        let registry = RuntimeRegistry::new(Vec::new());
        registry.register(
            RemoteWorkerRuntime::new(
                RemoteRuntimeConfig::new(
                    "remote:primary",
                    "Remote Primary",
                    base_url,
                    Some("secret-token".to_string()),
                ),
                "workspace-test".to_string(),
                "http://127.0.0.1:8787".to_string(),
            )
            .unwrap(),
        );

        let sync = registry
            .sync_config_bundle("remote:primary", test_config_bundle())
            .unwrap();
        assert_eq!(sync.state, InternalWorkerOperationState::Rejected);
        let sync_payload = serde_json::to_string(&sync).unwrap();
        assert!(!sync_payload.contains(leaked_store_path), "{sync_payload}");

        let check = registry
            .check_config_bundle(
                "remote:primary",
                ConfigBundleRef {
                    id: "bundle/1?x".to_string(),
                    digest,
                },
            )
            .unwrap();
        assert_eq!(check.state, InternalWorkerOperationState::Rejected);
        let check_payload = serde_json::to_string(&check).unwrap();
        assert!(
            !check_payload.contains(leaked_session_path),
            "{check_payload}"
        );
        assert!(!check_payload.contains(".yoi/sessions"), "{check_payload}");
        server.join().expect("mock remote server finished");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn remote_workdir_session_uses_authenticated_http_operations_and_closes() {
        use workdir::{EntryKind, StatRequest, StatResult, WorkdirPath};

        let opened = workdir::http::OpenWorkdirSessionResponse {
            session_id: workdir::http::WorkdirSessionId::new("session-1").unwrap(),
            workdir_id: Workdir::new("wd-1").id().clone(),
            capabilities: workdir::WorkdirSessionCapabilities::ALL,
            environment: workdir::WorkdirSessionEnvironment::root(
                workdir::WorkdirSessionCapabilities::ALL,
            ),
        };
        let stat = workdir::http::WorkdirSessionOperationResult::Stat(StatResult {
            path: WorkdirPath::new("hello.txt").unwrap(),
            kind: EntryKind::File,
            size: 5,
        });
        let (base_url, server) = serve_mock_http(vec![
            mock_response(
                "POST",
                "/v1/working-directories/wd-1/sessions",
                true,
                200,
                serde_json::to_string(&opened).unwrap(),
            ),
            mock_response(
                "POST",
                "/v1/workdir-sessions/session-1/operations",
                true,
                200,
                serde_json::to_string(&stat).unwrap(),
            ),
            mock_response(
                "DELETE",
                "/v1/workdir-sessions/session-1",
                true,
                204,
                String::new(),
            ),
        ]);
        let runtime = RemoteWorkerRuntime::new(
            RemoteRuntimeConfig::new(
                "runtime-a",
                "Runtime A",
                base_url,
                Some("secret-token".to_string()),
            ),
            "workspace-a".to_string(),
            "http://backend.invalid".to_string(),
        )
        .unwrap();

        let runtime: Arc<dyn WorkspaceWorkerRuntime> = Arc::new(runtime);
        let session = runtime
            .open_workdir_session("wd-1", Some("1"))
            .await
            .expect("open remote Workdir session");
        let result = session
            .stat(StatRequest {
                path: WorkdirPath::new("hello.txt").unwrap(),
            })
            .await
            .expect("remote stat");
        assert_eq!(result.size, 5);
        session.close().await.expect("close remote session");
        session.close().await.expect("idempotent close");
        let error = session
            .stat(StatRequest {
                path: WorkdirPath::new("hello.txt").unwrap(),
            })
            .await
            .expect_err("closed session must reject local operation without another request");
        assert!(matches!(
            error.classification_source(),
            WorkdirError::Unavailable(_)
        ));
        assert_eq!(
            error.failure_reason(),
            Some(workdir::WorkdirFailureReason::SessionClosed)
        );
        server.join().expect("mock remote server finished");
    }

    #[test]
    fn remote_runtime_auth_errors_map_to_typed_backend_error() {
        let (base_url, server) = serve_mock_http(vec![mock_response(
            "GET",
            "/v1/workers/999",
            true,
            401,
            json!({ "error": { "code": "unauthorized", "message": "bad token" } }).to_string(),
        )]);
        let registry = RuntimeRegistry::new(Vec::new());
        registry.register(
            RemoteWorkerRuntime::new(
                RemoteRuntimeConfig::new(
                    "remote:primary",
                    "Remote Primary",
                    base_url,
                    Some("secret-token".to_string()),
                ),
                "workspace-test".to_string(),
                "http://127.0.0.1:8787".to_string(),
            )
            .unwrap(),
        );

        let error = registry
            .worker(&RuntimeWorkerRef::new("remote:primary", "999"))
            .expect_err("auth failure is a backend operation error");
        assert!(matches!(
            error,
            RuntimeRegistryError::RuntimeControlFailed { runtime_id, cause, .. }
                if runtime_id == "remote:primary" && cause == RuntimeControlCause::AuthorizationFailed
        ));
        server.join().expect("mock remote server finished");
    }

    fn removal_request(runtime_id: &str, worker_id: &str) -> WorkerRetentionExecutionRequest {
        WorkerRetentionExecutionRequest {
            operation_id: "remove-op-original".into(),
            input_fingerprint: "original-fingerprint".into(),
            archive_id: Some("original-archive".into()),
            workspace_id: "workspace-test".into(),
            source_runtime_id: runtime_id.into(),
            worker_id: EmbeddedWorkerId::parse(worker_id).unwrap(),
            source_created_at: "2026-01-01T00:00:00Z".into(),
            removed_at: "2026-01-02T00:00:00Z".into(),
            effective_profile: Some("builtin:coder".into()),
            retention_class: Some("recording".into()),
            policy_id: "original-policy".into(),
            session_disposition: worker_runtime::retention::SessionDisposition::Archive,
            diagnostics_disposition: worker_runtime::retention::DiagnosticsDisposition::Retain,
        }
    }

    #[test]
    fn worker_removal_defaults_fail_closed_and_registry_preserves_cause_codes() {
        let worker_id = EmbeddedWorkerId::now_v7().to_string();
        let registry = RuntimeRegistry::new(vec![Arc::new(FixtureRuntime::with_worker(
            "runtime-a",
            "host-a",
            &worker_id,
            "stopped",
        ))]);
        let worker = RuntimeWorkerRef::new("runtime-a", &worker_id);
        let error = registry
            .freeze_worker_removal(&worker, removal_request("runtime-a", &worker_id))
            .unwrap_err();
        assert!(
            matches!(error, RuntimeRegistryError::RuntimeOperationFailed { code, .. }
            if code == "worker_removal_freeze_unsupported")
        );
    }

    #[test]
    fn worker_removal_registry_rejects_request_target_mismatch_before_dispatch() {
        let worker_id = EmbeddedWorkerId::now_v7().to_string();
        let worker = RuntimeWorkerRef::new("runtime-a", &worker_id);
        let registry = RuntimeRegistry::new(Vec::new());
        for request in [
            removal_request("runtime-b", &worker_id),
            removal_request("runtime-a", &EmbeddedWorkerId::now_v7().to_string()),
        ] {
            let error = registry
                .freeze_worker_removal(&worker, request)
                .unwrap_err();
            assert!(
                matches!(error, RuntimeRegistryError::RuntimeOperationFailed { code, .. }
                if code == "worker_removal_target_mismatch")
            );
        }
    }

    fn removal_remote_registry(
        responses: Vec<MockResponse>,
    ) -> (RuntimeRegistry, thread::JoinHandle<()>) {
        let (base_url, server) = serve_mock_http(responses);
        let runtime = RemoteWorkerRuntime::new(
            RemoteRuntimeConfig::new(
                "remote:removal",
                "Removal transport",
                base_url,
                Some("secret-token".into()),
            ),
            "workspace-test".into(),
            "http://127.0.0.1:8787".into(),
        )
        .unwrap();
        (RuntimeRegistry::new(vec![Arc::new(runtime)]), server)
    }

    #[test]
    fn worker_removal_remote_freeze_preserves_exact_request_and_domain_cause() {
        let worker_id = EmbeddedWorkerId::now_v7().to_string();
        let worker = RuntimeWorkerRef::new("remote:removal", &worker_id);
        let request = removal_request("remote:removal", &worker_id);
        let freeze_path = format!("/v1/workers/{worker_id}/retention/freeze");
        assert_eq!(
            workspace_runtime_operation("POST", &freeze_path),
            "workers:delete"
        );
        let (registry, server) = removal_remote_registry(vec![MockResponse {
            request_body: Some(serde_json::to_value(&request).unwrap()),
            ..mock_response("POST", freeze_path, true, 409,
                json!({"error":{"code":"removal_operation_conflict","message":"different saved request"}}).to_string())
        }]);
        let error = registry
            .freeze_worker_removal(&worker, request)
            .unwrap_err();
        assert!(
            matches!(error, RuntimeRegistryError::RuntimeOperationFailed { code, .. }
            if code == "removal_operation_conflict")
        );
        server.join().unwrap();
    }

    #[test]
    fn worker_removal_remote_problem_causes_keep_the_shared_removal_classification() {
        use protocol::control_failure::RuntimeControlCause as C;
        for (cause, code) in [
            (C::RecordingSourceUnavailable, "source_unavailable"),
            (C::RecordingOwnershipUnknown, "ownership_unknown"),
            (C::RecordingExecutionUnconfirmed, "execution_unconfirmed"),
        ] {
            let worker_id = EmbeddedWorkerId::now_v7().to_string();
            let worker = RuntimeWorkerRef::new("remote:removal", &worker_id);
            let problem = runtime_api::control_failure::control_problem(cause).unwrap();
            let mut response = mock_response(
                "POST",
                format!("/v1/workers/{worker_id}/retention/freeze"),
                true,
                problem.status,
                String::from_utf8(problem.body.to_vec()).unwrap(),
            );
            response.content_type = problem.content_type;
            let (registry, server) = removal_remote_registry(vec![response]);
            let error = registry
                .freeze_worker_removal(&worker, removal_request("remote:removal", &worker_id))
                .unwrap_err();
            assert!(
                matches!(error, RuntimeRegistryError::RuntimeOperationFailed { code: actual, .. } if actual == code)
            );
            server.join().unwrap();
        }
    }

    #[test]
    fn worker_removal_remote_oversized_freeze_is_a_resource_error_not_empty_success() {
        let worker_id = EmbeddedWorkerId::now_v7().to_string();
        let worker = RuntimeWorkerRef::new("remote:removal", &worker_id);
        let request = removal_request("remote:removal", &worker_id);
        let freeze = runtime_api::WorkerRemovalFreezeConfirmation {
            operation_id: request.operation_id.clone(),
            input_fingerprint: request.input_fingerprint.clone(),
            workspace_id: request.workspace_id.clone(),
            source_runtime_id: request.source_runtime_id.clone(),
            worker_id: request.worker_id,
            session_count: std::num::NonZeroUsize::MIN,
            recording_boundaries: None,
        };
        // Inflate metadata at the wire boundary only; this test does not attest
        // a Runtime source enumeration or actual Worker quiescence.
        let mut value = serde_json::to_value(freeze).unwrap();
        value["input_fingerprint"] =
            serde_json::Value::String("x".repeat(MAX_REMOTE_RUNTIME_RESPONSE_BYTES));
        let (registry, server) = removal_remote_registry(vec![mock_response(
            "POST",
            format!("/v1/workers/{worker_id}/retention/freeze"),
            true,
            200,
            value.to_string(),
        )]);
        let error = registry
            .freeze_worker_removal(&worker, request)
            .unwrap_err();
        assert!(
            matches!(error, RuntimeRegistryError::RuntimeOperationFailed { code, .. }
            if code == "remote_runtime_response_too_large")
        );
        server.join().unwrap();
    }

    #[test]
    fn worker_removal_normal_capture_caps_slice_after_measuring_wire_wrapper() {
        let worker_id = EmbeddedWorkerId::now_v7();
        let mut request = runtime_api::SessionRecordingCaptureRequest {
            workspace_id: "workspace-test".into(),
            source: runtime_api::SessionPublicSource::Retained { worker_id },
            expected_session_id: session_store::SessionId::new_v4().to_string(),
            start: Default::default(),
            max_entries: 1,
            max_serialized_bytes: usize::MAX,
        };
        let mut capped = request.clone();
        capped.max_serialized_bytes = session_recording_capture_transport_budget().unwrap();
        let responses = [capped.clone(), {
            request.max_serialized_bytes = 128 * 1024;
            request.clone()
        }].into_iter().map(|expected| MockResponse {
            request_body: Some(serde_json::to_value(expected).unwrap()),
            ..mock_response("POST", "/v1/session-public/recording-capture", true, 200,
                json!({"availability":"unavailable","reason":"resource_limit","message":"fixture hold"}).to_string())
        }).collect();
        let (registry, server) = removal_remote_registry(responses);
        capped.max_serialized_bytes = usize::MAX;
        for input in [capped, request] {
            assert!(matches!(
                registry
                    .session_recording_capture("remote:removal", input)
                    .unwrap(),
                runtime_api::SessionRecordingCaptureAvailability::Unavailable {
                    reason: runtime_api::SessionPublicUnavailableReason::ResourceLimit,
                    ..
                }
            ));
        }
        server.join().unwrap();
    }

    #[test]
    fn recording_capture_transport_budget_measures_availability_wrapper_not_job_input() {
        let budget = session_recording_capture_transport_budget().unwrap();
        let slice = session_store::capture::RecordingCaptureSlice {
            capture: session_store::capture::SessionCapture::from_entries(
                "日本語\\\"".repeat(10000),
                "segment".to_owned(),
                u64::MAX,
                Vec::new(),
                session_store::capture::CaptureLimits {
                    max_identity_bytes: 1024 * 1024,
                    ..Default::default()
                },
            )
            .unwrap(),
            next: Some(session_store::capture::RecordingPosition {
                canonical_order: u64::MAX,
                byte_offset: u64::MAX,
            }),
        };
        let slice_bytes = serde_json::to_vec(&slice).unwrap().len();
        let response = runtime_api::SessionRecordingCaptureAvailability::Captured { slice };
        let response_bytes = serde_json::to_vec(&response).unwrap().len();
        assert_eq!(
            budget + response_bytes - slice_bytes,
            MAX_REMOTE_RUNTIME_RESPONSE_BYTES
        );
        assert!(budget > 128 * 1024);
    }

    #[derive(Clone)]
    struct MockResponse {
        method: &'static str,
        path: String,
        require_auth: bool,
        status: u16,
        content_type: &'static str,
        body: String,
        request_body: Option<serde_json::Value>,
    }

    fn mock_response(
        method: &'static str,
        path: impl Into<String>,
        require_auth: bool,
        status: u16,
        body: String,
    ) -> MockResponse {
        MockResponse {
            method,
            path: path.into(),
            require_auth,
            status,
            content_type: "application/json",
            body,
            request_body: None,
        }
    }

    fn serve_mock_http(responses: Vec<MockResponse>) -> (String, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let handle = thread::spawn(move || {
            let mut session_aliases = Vec::<(String, String)>::new();
            for mut expected in responses {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut buffer = [0_u8; 8192];
                let read = stream.read(&mut buffer).unwrap();
                let mut request = buffer[..read].to_vec();
                let body_start = loop {
                    if let Some(offset) = request.windows(4).position(|part| part == b"\r\n\r\n") {
                        break offset + 4;
                    }
                    assert!(request.len() < 65536, "oversized mock request headers");
                    let read = stream.read(&mut buffer).unwrap();
                    assert_ne!(read, 0, "incomplete mock request headers");
                    request.extend_from_slice(&buffer[..read]);
                };
                let headers = std::str::from_utf8(&request[..body_start]).unwrap();
                for (alias, actual) in &session_aliases {
                    expected.path = expected.path.replace(alias, actual);
                }
                let first_line = headers.lines().next().unwrap_or_default();
                let expected_line = format!("{} {} ", expected.method, expected.path);
                assert!(
                    first_line.starts_with(&expected_line),
                    "unexpected request line: {first_line}, expected prefix {expected_line}"
                );
                if expected.require_auth {
                    assert!(
                        headers
                            .to_ascii_lowercase()
                            .contains("authorization: bearer secret-token"),
                        "authorization header missing from request: {headers}"
                    );
                }
                let opened = serde_json::from_str::<workdir::http::OpenWorkdirSessionResponse>(
                    &expected.body,
                )
                .ok();
                if expected.request_body.is_some() || opened.is_some() {
                    let content_length = headers
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().unwrap())
                        })
                        .expect("JSON request content length");
                    let mut body = request[body_start..].to_vec();
                    while body.len() < content_length {
                        let read = stream.read(&mut buffer).unwrap();
                        assert_ne!(read, 0, "incomplete JSON request body");
                        body.extend_from_slice(&buffer[..read]);
                    }
                    if let Some(expected_body) = expected.request_body {
                        assert_eq!(
                            serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
                            expected_body
                        );
                    }
                    if let Some(mut opened) = opened {
                        let open: OpenWorkdirSessionRequest =
                            serde_json::from_slice(&body).unwrap();
                        session_aliases.push((
                            opened.session_id.as_str().to_owned(),
                            open.session_id.as_str().to_owned(),
                        ));
                        opened.session_id = open.session_id;
                        expected.body = serde_json::to_string(&opened).unwrap();
                    }
                }
                let status_text = match expected.status {
                    200 => "OK",
                    401 => "Unauthorized",
                    404 => "Not Found",
                    _ => "Mock",
                };
                let response = format!(
                    "HTTP/1.1 {} {status_text}\r\ncontent-type: {}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    expected.status,
                    expected.content_type,
                    expected.body.len(),
                    expected.body
                );
                if let Err(error) = stream.write_all(response.as_bytes()) {
                    assert!(
                        expected.body.len() > MAX_REMOTE_RUNTIME_RESPONSE_BYTES
                            && matches!(
                                error.kind(),
                                std::io::ErrorKind::BrokenPipe
                                    | std::io::ErrorKind::ConnectionReset
                            ),
                        "unexpected mock response write failure: {error}",
                    );
                }
            }
        });
        (base_url, handle)
    }

    fn worker_json(runtime_id: &str, worker_id: &str) -> serde_json::Value {
        worker_json_with_status(runtime_id, worker_id, "idle")
    }

    fn worker_json_with_status(
        runtime_id: &str,
        worker_id: &str,
        status: &str,
    ) -> serde_json::Value {
        json!({
            "worker_ref": { "runtime_id": runtime_id, "worker_id": worker_id },
            "runtime_id": runtime_id,
            "worker_id": worker_id,
            "status": status,
            "lifecycle": if status == "stopped" { "stopped" } else { "active" },
            "execution_metadata_available": true,
            "intent": { "kind": "role", "role": "coder", "purpose": "remote test" },
            "profile": { "kind": "builtin", "value": "coder" },
            "profile_source": {
                "id": "remote-profile-source",
                "digest": "remote-profile-digest",
                "size_bytes": 0,
                "source_graph": { "source_count": 0, "total_source_bytes": 0, "entrypoints": {}, "import_count": 0 }
            },
            "config_bundle": { "id": "remote-bundle", "digest": "remote-digest" }
        })
    }

    fn prompt_projection_fixture() -> worker::WorkspacePromptProjection {
        let catalog = worker::EffectivePromptCatalog::new(
            std::collections::BTreeMap::from([(
                "default".to_string(),
                "workspace prompt".to_string(),
            )]),
            "schema",
            "toolchain",
        )
        .unwrap();
        worker::WorkspacePromptProjection::new(
            "workspace-a",
            "source-content",
            catalog.catalog_digest.clone(),
            catalog,
        )
        .unwrap()
    }

    // Deliberately does not override the projection method: default/noop adapters
    // must be reported as unsupported, not silently recorded as delivered.
    struct UnsupportedPromptProjectionRuntime(FixtureRuntime);

    impl WorkspaceWorkerRuntime for UnsupportedPromptProjectionRuntime {
        fn runtime_id(&self) -> &str {
            self.0.runtime_id()
        }
        fn runtime_summary(&self, limit: usize) -> InternalRuntimeSummary {
            self.0.runtime_summary(limit)
        }
        fn list_hosts(&self, limit: usize) -> RuntimeList<InternalHostSummary> {
            self.0.list_hosts(limit)
        }
        fn list_workers(&self, limit: usize) -> RuntimeList<InternalWorkerSummary> {
            self.0.list_workers(limit)
        }
        fn worker(&self, worker_id: &str) -> WorkerLookupResult {
            self.0.worker(worker_id)
        }
    }

    #[test]
    fn embedded_prompt_projection_retains_backend_unavailable_and_stopped_causes() {
        let runtime = EmbeddedWorkerRuntime::new_memory("workspace-a");
        assert_eq!(
            runtime.observe_workspace_prompt_projection(prompt_projection_fixture()),
            Err(RuntimeControlCause::ExecutionUnavailable)
        );
        runtime.runtime.stop_runtime().unwrap();
        assert_eq!(
            runtime.observe_workspace_prompt_projection(prompt_projection_fixture()),
            Err(RuntimeControlCause::RuntimeStopped)
        );
    }

    #[test]
    fn registry_prompt_projection_preserves_all_success_rejection_and_unsupported_observations() {
        let registry = RuntimeRegistry::new(Vec::new());
        let mut successes = Vec::new();
        for index in 0..(MAX_DIAGNOSTICS + 3) {
            let runtime_id = format!("projection-runtime-{index}");
            let runtime = FixtureRuntime::with_worker(&runtime_id, "host", "worker", "Worker");
            successes.push((runtime_id, runtime.observed_prompt_digests.clone()));
            registry.register(runtime);
        }
        registry.register(EmbeddedWorkerRuntime::new_memory("workspace-a"));
        let unsupported = FixtureRuntime::with_worker("unsupported", "host", "worker", "Worker");
        let unobserved = unsupported.observed_prompt_digests.clone();
        registry.register(UnsupportedPromptProjectionRuntime(unsupported));
        let projection = prompt_projection_fixture();
        let digest = projection.projection_digest.clone();
        let observations = registry.observe_workspace_prompt_projection(projection);
        assert_eq!(observations.len(), successes.len() + 2);
        for (runtime_id, observed) in successes {
            assert_eq!(
                observations
                    .iter()
                    .find(|item| item.runtime_id == runtime_id),
                Some(&RuntimePromptProjectionObservation {
                    runtime_id,
                    result: Ok(()),
                })
            );
            // One call per Runtime; no local retry/queue is hidden in the broadcast.
            assert_eq!(*observed.lock().unwrap(), vec![digest.clone()]);
        }
        assert!(observations.contains(&RuntimePromptProjectionObservation {
            runtime_id: EMBEDDED_RUNTIME_ID.to_string(),
            result: Err(RuntimeControlCause::ExecutionUnavailable),
        }));
        assert!(observations.contains(&RuntimePromptProjectionObservation {
            runtime_id: "unsupported".to_string(),
            result: Err(RuntimeControlCause::UnsupportedOperation),
        }));
        assert!(unobserved.lock().unwrap().is_empty());
    }

    #[test]
    fn poisoned_prompt_projection_fixture_returns_state_unavailable() {
        let runtime = FixtureRuntime::with_worker("fixture", "host", "worker", "Worker");
        let observed = runtime.observed_prompt_digests.clone();
        let _ = std::panic::catch_unwind(move || {
            let _guard = observed.lock().unwrap();
            panic!("poison fixture observation lock");
        });
        assert_eq!(
            runtime.observe_workspace_prompt_projection(prompt_projection_fixture()),
            Err(RuntimeControlCause::StateUnavailable)
        );
    }

    fn remote_prompt_projection_fixture(base_url: String) -> RemoteWorkerRuntime {
        RemoteWorkerRuntime::new(
            RemoteRuntimeConfig::new(
                "remote-projection",
                "Remote",
                base_url,
                Some("secret-token".into()),
            )
            .with_timeout(Duration::from_secs(2)),
            "workspace-a".to_string(),
            "http://backend.invalid".to_string(),
        )
        .unwrap()
    }

    #[test]
    fn remote_retention_reconciliation_does_not_fall_back_on_old_runtime() {
        use worker_runtime::retention::{DiagnosticsDisposition, SessionDisposition};

        let worker_id = EmbeddedWorkerId::now_v7();
        let request = WorkerRetentionExecutionRequest {
            operation_id: "original-removal".into(),
            input_fingerprint: "original-fingerprint".into(),
            archive_id: Some("original-archive".into()),
            workspace_id: "workspace-a".into(),
            source_runtime_id: "remote-projection".into(),
            worker_id,
            source_created_at: "2026-01-01T00:00:00Z".into(),
            removed_at: "2026-01-02T00:00:00Z".into(),
            effective_profile: None,
            retention_class: None,
            policy_id: "backend-subject-removal-archive-v1".into(),
            session_disposition: SessionDisposition::Archive,
            diagnostics_disposition: DiagnosticsDisposition::Purge,
        };
        let path = format!("/v1/workers/{worker_id}/retention/reconcile-completed");
        assert_eq!(workspace_runtime_operation("POST", &path), "workers:delete");
        assert_eq!(
            worker_id_from_remote_path(&path),
            Some(worker_id.to_string())
        );
        // An old router has no reconciliation route. The fixture will only
        // answer that route, and the observed error must remain its original 404.
        let mut response = mock_response("POST", path, true, 404, String::new());
        response.request_body = Some(json!({ "expected": request }));
        let (base_url, server) = serve_mock_http(vec![response]);
        let runtime = remote_prompt_projection_fixture(base_url);
        let result = runtime.reconcile_completed_worker_retention(request);
        server.join().unwrap();
        let diagnostic = result.unwrap_err();
        assert!(diagnostic.message.contains("404"), "{diagnostic:?}");
    }

    #[test]
    fn attachment_sync_owner_persistence_cause_survives_embedded_projection_and_serde() {
        let error = EmbeddedRuntimeError::StoreCommitOutcomeUnknown {
            operation: "write Worker aggregate",
            path: PathBuf::from("/private/runtime/worker.json"),
            source: std::io::Error::other("TEST_ONLY_CREDENTIAL"),
        };
        let response = RuntimeOperationResponse::attachment_failure(
            Some(error.control_cause()),
            embedded_runtime_diagnostic(&error),
        );
        assert_eq!(response.status, RuntimeOperationStatus::Unknown);
        assert_eq!(
            response.cause,
            Some(RuntimeControlCause::PersistenceOutcomeUnknown)
        );
        assert!(response.worker.is_none());
        let encoded = serde_json::to_string(&response).unwrap();
        assert!(!encoded.contains("/private/runtime"));
        assert!(!encoded.contains("TEST_ONLY_CREDENTIAL"));
        assert_eq!(
            serde_json::from_str::<RuntimeOperationResponse>(&encoded).unwrap(),
            response
        );

        let runtime = EmbeddedWorkerRuntime::new_memory("workspace-a");
        let invalid = runtime.replace_worker_workdir_attachments("", Vec::new());
        assert_eq!(invalid.status, RuntimeOperationStatus::Rejected);
        assert_eq!(
            invalid.cause,
            Some(RuntimeControlCause::InvalidWorkerIdentifier)
        );
    }

    #[test]
    fn remote_attachment_sync_keeps_owner_cause_and_unknown_without_retry() {
        for (cause, status) in [
            (
                RuntimeControlCause::PersistenceOutcomeUnknown,
                RuntimeOperationStatus::Unknown,
            ),
            (
                RuntimeControlCause::PersistenceFailed,
                RuntimeOperationStatus::Unknown,
            ),
            (
                RuntimeControlCause::InvalidRequest,
                RuntimeOperationStatus::Unknown,
            ),
            (
                RuntimeControlCause::WorkerMissing,
                RuntimeOperationStatus::Rejected,
            ),
            (
                RuntimeControlCause::ResultUnavailable,
                RuntimeOperationStatus::Unknown,
            ),
        ] {
            let problem = runtime_api::control_failure::control_problem(cause).unwrap();
            let mut response = mock_response(
                "POST",
                "/v1/workers/attachment-worker/workdir-attachments",
                true,
                problem.status,
                String::from_utf8(problem.body.to_vec()).unwrap(),
            );
            response.content_type = problem.content_type;
            // One response only. A retry loses the original owner cause and
            // fails these assertions rather than silently succeeding.
            let (base_url, server) = serve_mock_http(vec![response]);
            let runtime = remote_prompt_projection_fixture(base_url);
            let result =
                runtime.replace_worker_workdir_attachments("attachment-worker", Vec::new());
            assert_eq!(result.status, status);
            assert_eq!(result.cause, Some(cause));
            assert_eq!(result.diagnostics[0].message, cause.explanation());
            assert!(result.worker.is_none());
            server.join().unwrap();
        }
    }

    #[test]
    fn remote_attachment_observation_requires_the_exact_worker_and_request() {
        let worker_id = "00000000-0000-7000-8000-000000000001";
        for (observed_worker, attachments, expected) in [
            (
                worker_id,
                json!([]),
                Some(runtime_api::WorkerWorkdirAttachmentsMatch::Matching),
            ),
            ("00000000-0000-7000-8000-000000000002", json!([]), None),
            (
                worker_id,
                json!([{
                    "alias": "checkout", "working_directory_id": "another-workdir",
                    "capabilities": workdir::WorkdirSessionCapabilities::READ_ONLY,
                }]),
                None,
            ),
        ] {
            let body = json!({
                "worker_ref": {"worker_id": observed_worker},
                "request": {"logical_workdir_attachments": attachments},
                "result": "matching",
            })
            .to_string();
            let (base_url, server) = serve_mock_http(vec![mock_response(
                "POST",
                "/v1/workers/00000000-0000-7000-8000-000000000001/workdir-attachments/observe",
                true,
                200,
                body,
            )]);
            let runtime = remote_prompt_projection_fixture(base_url);
            let observation = runtime.observe_worker_workdir_attachments(worker_id, Vec::new());
            assert_eq!(observation.result, expected);
            assert_eq!(
                observation.cause,
                if expected.is_some() {
                    None
                } else {
                    Some(RuntimeControlCause::InvalidResponse)
                }
            );
            server.join().unwrap();
        }
    }

    #[test]
    fn remote_attachment_operation_validates_receipt_and_keeps_current_authority_independent() {
        let worker_id = "00000000-0000-7000-8000-000000000001";
        let request = runtime_api::WorkerWorkdirAttachmentsOperationRequest {
            request_id: "frozen-cleanup-operation".into(),
            expected_generation: "before".into(),
            logical_workdir_attachments: Vec::new(),
        };
        let receipt = json!({
            "worker_ref": {"worker_id": worker_id}, "request": request,
            "resulting_generation": "after-original",
        });
        for (field, wrong) in [
            ("valid", json!(null)),
            (
                "worker_ref",
                json!({"worker_id": "00000000-0000-7000-8000-000000000002"}),
            ),
            (
                "request",
                json!({"request_id":"another-operation", "expected_generation":"before", "logical_workdir_attachments":[]}),
            ),
            ("resulting_generation", json!("before")),
        ] {
            let mut response = receipt.clone();
            if field != "valid" {
                response[field] = wrong;
            }
            let (base_url, server) = serve_mock_http(vec![mock_response(
                "POST",
                "/v1/workers/00000000-0000-7000-8000-000000000001/workdir-attachments/operations",
                true,
                200,
                response.to_string(),
            )]);
            let runtime = remote_prompt_projection_fixture(base_url);
            let result =
                runtime.apply_worker_workdir_attachments_operation(worker_id, request.clone());
            assert_eq!(result.receipt.is_some(), field == "valid");
            assert_eq!(
                result.response.status,
                if field == "valid" {
                    RuntimeOperationStatus::Accepted
                } else {
                    RuntimeOperationStatus::Unknown
                }
            );
            assert_eq!(
                result.response.cause,
                if field == "valid" {
                    None
                } else {
                    Some(RuntimeControlCause::InvalidResponse)
                }
            );
            server.join().unwrap();
        }
        // A superseded historical receipt remains a receipt, not confirmation of
        // current cleanup and not permission to resend a matching attachment set.
        for generation in [Some("after-original"), Some("after-another-same-set"), None] {
            let response = json!({"worker_ref":{"worker_id":worker_id}, "request":request,
                "result":{"state":"receipt", "receipt":receipt}, "current_generation":generation});
            let (base_url, server) = serve_mock_http(vec![mock_response(
                "POST",
                "/v1/workers/00000000-0000-7000-8000-000000000001/workdir-attachments/operations/observe",
                true,
                200,
                response.to_string(),
            )]);
            let result = remote_prompt_projection_fixture(base_url)
                .observe_worker_workdir_attachments_operation(worker_id, request.clone());
            assert_eq!(result.cause, None);
            let observed = result.observation.unwrap();
            assert_eq!(observed.current_generation.as_deref(), generation);
            assert!(matches!(
                observed.result,
                runtime_api::WorkerWorkdirAttachmentsOperationOutcome::Receipt { .. }
            ));
            server.join().unwrap();
        }
        for mismatch in ["outer_worker", "outer_request", "receipt_request"] {
            let mut response = json!({"worker_ref":{"worker_id":worker_id}, "request":request,
                "result":{"state":"receipt", "receipt":receipt}, "current_generation":"after-original"});
            match mismatch {
                "outer_worker" => {
                    response["worker_ref"]["worker_id"] =
                        json!("00000000-0000-7000-8000-000000000002")
                }
                "outer_request" => {
                    response["request"]["expected_generation"] = json!("another-incarnation")
                }
                _ => {
                    response["result"]["receipt"]["request"]["request_id"] =
                        json!("another-operation")
                }
            }
            let (base_url, server) = serve_mock_http(vec![mock_response(
                "POST",
                "/v1/workers/00000000-0000-7000-8000-000000000001/workdir-attachments/operations/observe",
                true,
                200,
                response.to_string(),
            )]);
            let result = remote_prompt_projection_fixture(base_url)
                .observe_worker_workdir_attachments_operation(worker_id, request.clone());
            assert!(result.observation.is_none());
            assert_eq!(result.cause, Some(RuntimeControlCause::InvalidResponse));
            server.join().unwrap();
        }
    }

    #[test]
    fn remote_reserved_workdir_change_uses_distinct_routes_and_checks_exact_settlement() {
        let worker_id = "00000000-0000-7000-8000-000000000001";
        let request = runtime_api::WorkerWorkdirAttachmentsOperationRequest {
            request_id: "reserved-change".into(),
            expected_generation: "before".into(),
            logical_workdir_attachments: Vec::new(),
        };
        let receipt = json!({"worker_ref":{"worker_id":worker_id}, "request":request, "resulting_generation":"after"});
        let settle = runtime_api::WorkerWorkdirRouteSettlementRequest {
            request: request.clone(),
            disposition: runtime_api::WorkerWorkdirRouteSettlementDisposition::Applied {
                resulting_generation: "after".into(),
            },
        };
        let settlement = json!({"worker_ref":{"worker_id":worker_id}, "request":settle});
        let mut foreign = settlement.clone();
        foreign["request"]["disposition"]["resulting_generation"] = json!("foreign-generation");
        let apply_path = format!("/v1/workers/{worker_id}/workdir-attachments/changes/apply");
        let settle_path = format!("/v1/workers/{worker_id}/workdir-attachments/changes/settle");
        let (base_url, server) = serve_mock_http(vec![
            mock_response("POST", &apply_path, true, 200, receipt.to_string()),
            mock_response("POST", &settle_path, true, 200, settlement.to_string()),
            mock_response("POST", &settle_path, true, 200, foreign.to_string()),
        ]);
        let runtime = remote_prompt_projection_fixture(base_url);
        assert!(
            runtime
                .apply_reserved_worker_workdir_change(worker_id, request.clone())
                .receipt
                .is_some()
        );
        assert_eq!(
            runtime
                .settle_reserved_worker_workdir_change(worker_id, settle.clone())
                .status,
            RuntimeOperationStatus::Accepted
        );
        let invalid = runtime.settle_reserved_worker_workdir_change(worker_id, settle);
        assert_eq!(invalid.status, RuntimeOperationStatus::Unknown);
        assert_eq!(invalid.cause, Some(RuntimeControlCause::InvalidResponse));
        server.join().unwrap();
        assert_eq!(
            workspace_runtime_operation("POST", &apply_path),
            "workers:input"
        );
        assert_eq!(
            workspace_runtime_operation("POST", &settle_path),
            "workers:input"
        );
    }

    #[test]
    fn remote_attachment_operation_keeps_unknown_and_query_causes_without_redispatch() {
        let request = runtime_api::WorkerWorkdirAttachmentsOperationRequest {
            request_id: "frozen-cleanup-operation".into(),
            expected_generation: "before".into(),
            logical_workdir_attachments: Vec::new(),
        };
        let problem = runtime_api::control_failure::control_problem(
            RuntimeControlCause::PersistenceOutcomeUnknown,
        )
        .unwrap();
        for query in [false, true] {
            let path = if query {
                "/v1/workers/attachment-worker/workdir-attachments/operations/observe"
            } else {
                "/v1/workers/attachment-worker/workdir-attachments/operations"
            };
            let mut response = mock_response(
                "POST",
                path,
                true,
                problem.status,
                String::from_utf8(problem.body.to_vec()).unwrap(),
            );
            response.content_type = problem.content_type;
            let (base_url, server) = serve_mock_http(vec![response]);
            let runtime = remote_prompt_projection_fixture(base_url);
            if query {
                let result = runtime.observe_worker_workdir_attachments_operation(
                    "attachment-worker",
                    request.clone(),
                );
                assert!(result.observation.is_none());
                assert_eq!(
                    result.cause,
                    Some(RuntimeControlCause::PersistenceOutcomeUnknown)
                );
            } else {
                let result = runtime.apply_worker_workdir_attachments_operation(
                    "attachment-worker",
                    request.clone(),
                );
                assert!(result.receipt.is_none());
                assert_eq!(result.response.status, RuntimeOperationStatus::Unknown);
                assert_eq!(
                    result.response.cause,
                    Some(RuntimeControlCause::PersistenceOutcomeUnknown)
                );
            }
            server.join().unwrap();
        }
    }

    #[test]
    fn remote_attachment_sync_does_not_infer_rejection_from_legacy_text_or_bad_success() {
        for (status, body) in [
            (409, json!({"error": {"code": "persistence_failed", "message": "replacement rejected before execution"}}).to_string()),
            (503, json!({"error": {"code": "persistence_outcome_unknown", "message": "must not resend"}}).to_string()),
            (200, "{}".to_string()),
        ] {
            let (base_url, server) = serve_mock_http(vec![mock_response(
                "POST", "/v1/workers/attachment-worker/workdir-attachments", true, status, body,
            )]);
            let runtime = remote_prompt_projection_fixture(base_url);
            let result = runtime.replace_worker_workdir_attachments("attachment-worker", Vec::new());
            assert_eq!(result.status, RuntimeOperationStatus::Unknown);
            assert_eq!(result.cause, None);
            assert!(result.worker.is_none());
            server.join().unwrap();
        }
    }

    fn receive_remote_status_problem(
        status: u16,
        media: &'static str,
        body: String,
    ) -> RuntimeDiagnostic {
        let mut response = mock_response("GET", "/", true, status, body);
        response.content_type = media;
        let (url, server) = serve_mock_http(vec![response]);
        let response = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap()
            .get(url)
            .bearer_auth("secret-token")
            .send()
            .unwrap();
        let actual = response.status();
        let diagnostic = remote_http_status_diagnostic("remote", actual, response);
        server.join().unwrap();
        diagnostic
    }

    fn startup_status_problem() -> runtime_api::startup::ProblemResponse {
        use runtime_api::startup::*;
        WorkerCreateFailure::from_cause(
            StartupCause::Session(
                protocol::session_failure::SessionRegistrationCause::binding_mismatch(),
            ),
            StartupOperationFacts {
                acceptance: CreationAcceptance::Unknown,
                execution: ExecutionOutcome::Unknown,
                finalize: None,
                backend_compensation: None,
                correlation: None,
            },
        )
        .unwrap()
        .problem(
            StartupBoundary::Runtime,
            &SessionFailureVisibility {
                can_view_cause: true,
            },
            "",
        )
        .unwrap()
    }

    #[test]
    fn remote_status_http_dispatches_management_control_and_startup_without_cross_domain_relabeling()
     {
        use workdir::management_failure::{
            WorkdirManagementFailure, WorkdirManagementOperation, WorkdirManagementReason,
        };
        let cause = WorkdirManagementFailure {
            operation: WorkdirManagementOperation::Create,
            reason: WorkdirManagementReason::NotFound,
        };
        let management = runtime_api::management_failure::management_problem(cause).unwrap();
        let control =
            runtime_api::control_failure::control_problem(RuntimeControlCause::RuntimeStopped)
                .unwrap();
        let startup = startup_status_problem();
        for (index, status, media, body) in [
            (
                0,
                management.status,
                management.content_type,
                management.body.to_vec(),
            ),
            (
                1,
                control.status,
                control.content_type,
                control.body.to_vec(),
            ),
            (2, startup.status, startup.content_type, startup.into_body()),
        ] {
            let mut body: serde_json::Value = serde_json::from_slice(&body).unwrap();
            body["detail"] = json!("PRIVATE_SENTINEL raw_http_body /private/path");
            body["yoi_failure"]["explanation"] =
                json!("PRIVATE_SENTINEL raw_http_body /private/path");
            let diagnostic = receive_remote_status_problem(status, media, body.to_string());
            assert_eq!(diagnostic.workdir, (index == 0).then_some(cause));
            assert_eq!(diagnostic.startup.is_some(), index == 2);
            assert_eq!(
                diagnostic.control,
                match index {
                    0 => None,
                    1 => Some(RuntimeControlCause::RuntimeStopped),
                    _ => Some(RuntimeControlCause::ExecutionRejected),
                }
            );
            let public = serde_json::to_string(&diagnostic).unwrap();
            assert!(!public.contains("PRIVATE_SENTINEL"));
            assert!(!public.contains("raw_http_body"));
            assert!(!public.contains("/private/path"));
        }
    }

    #[test]
    fn remote_status_http_keeps_unsupported_startup_and_corrupt_transport_as_receiver_observations()
    {
        let problem = startup_status_problem();
        let mut unsupported: serde_json::Value = serde_json::from_slice(problem.body()).unwrap();
        unsupported["yoi_failure"]["details_version"] = json!(65535);
        let control =
            runtime_api::control_failure::control_problem(RuntimeControlCause::RuntimeStopped)
                .unwrap();
        for (status, media, body, expected) in [
            (
                problem.status,
                problem.content_type,
                unsupported.to_string(),
                Some(RuntimeControlCause::ResultUnavailable),
            ),
            (
                409,
                control.content_type,
                String::from_utf8(control.body.to_vec()).unwrap(),
                Some(RuntimeControlCause::InvalidResponse),
            ),
            (
                503,
                "application/problem+json",
                "invalid JSON".into(),
                Some(RuntimeControlCause::InvalidResponse),
            ),
            (
                503,
                "application/json",
                String::from_utf8(control.body.to_vec()).unwrap(),
                None,
            ),
            (
                503,
                "application/problem+json",
                "x".repeat(MAX_RUNTIME_PING_RESPONSE_BYTES + 1),
                Some(RuntimeControlCause::ResponseTooLarge),
            ),
        ] {
            let diagnostic = receive_remote_status_problem(status, media, body);
            assert!(diagnostic.workdir.is_none());
            assert_eq!(diagnostic.control, expected, "{diagnostic:?}");
        }
    }

    #[test]
    fn remote_prompt_projection_roundtrips_owner_problem_causes_over_http() {
        for cause in RuntimeControlCause::ALL {
            let problem = runtime_api::control_failure::control_problem(*cause).unwrap();
            let mut response = mock_response(
                "POST",
                "/v1/workspace-prompt-projections",
                true,
                problem.status,
                String::from_utf8(problem.body.to_vec()).unwrap(),
            );
            response.content_type = problem.content_type;
            let (base_url, server) = serve_mock_http(vec![response]);
            let runtime = remote_prompt_projection_fixture(base_url);
            assert_eq!(
                runtime.observe_workspace_prompt_projection(prompt_projection_fixture()),
                Err(*cause)
            );
            server.join().unwrap();
        }
    }

    #[test]
    fn remote_prompt_projection_does_not_infer_outcomes_from_legacy_or_invalid_problems() {
        use RuntimeControlCause as C;
        let problem = runtime_api::control_failure::control_problem(C::RuntimeStopped).unwrap();
        let problem_body = String::from_utf8(problem.body.to_vec()).unwrap();
        let mut unsupported: serde_json::Value = serde_json::from_str(&problem_body).unwrap();
        unsupported["yoi_failure"]["details_version"] = json!(65535);
        let projection = prompt_projection_fixture();
        let success = serde_json::to_string(&RuntimeHttpWorkspacePromptProjectionResponse {
            workspace_id: projection.workspace_id.clone(),
            source_digest: projection.source_digest.clone(),
            projection_digest: projection.projection_digest.clone(),
        })
        .unwrap();
        for (status, media, body, expected) in [
            (200, "application/json", success, Ok(())),
            (
                200,
                "application/json",
                "{}".into(),
                Err(C::InvalidResponse),
            ),
            (
                404,
                "application/json",
                json!({"error": {
                    "code": "worker_not_found",
                    "message": "TEST_ONLY_CREDENTIAL /private/path"
                }})
                .to_string(),
                Err(C::InvalidResponse),
            ),
            (
                409,
                "application/json",
                json!({"error": {"code": "execution_rejected", "message": "rejected"}}).to_string(),
                Err(C::InvalidResponse),
            ),
            (
                503,
                "application/problem+json",
                "not JSON".into(),
                Err(C::InvalidResponse),
            ),
            (
                503,
                "application/problem+json",
                unsupported.to_string(),
                Err(C::ResultUnavailable),
            ),
            (
                503,
                "application/problem+json",
                "x".repeat(16385),
                Err(C::ResponseTooLarge),
            ),
            (
                403,
                "application/json",
                "denied".into(),
                Err(C::AuthorizationFailed),
            ),
            (
                401,
                "application/json",
                "denied".into(),
                Err(C::AuthorizationFailed),
            ),
            // A valid envelope with inconsistent actual transport metadata is invalid.
            (
                409,
                "application/problem+json",
                problem_body.clone(),
                Err(C::InvalidResponse),
            ),
            (
                503,
                "application/json",
                problem_body,
                Err(C::InvalidResponse),
            ),
        ] {
            let mut response = mock_response(
                "POST",
                "/v1/workspace-prompt-projections",
                true,
                status,
                body,
            );
            response.content_type = media;
            let (base_url, server) = serve_mock_http(vec![response]);
            let runtime = remote_prompt_projection_fixture(base_url);
            let result = runtime.observe_workspace_prompt_projection(projection.clone());
            assert_eq!(result, expected);
            let rendered = format!("{result:?}");
            assert!(!rendered.contains("TEST_ONLY_CREDENTIAL"));
            assert!(!rendered.contains("/private/path"));
            server.join().unwrap();
        }
    }

    #[test]
    fn remote_prompt_projection_connection_and_body_read_failures_remain_receiver_observations() {
        // Reserve then release an isolated endpoint; no ambient service is required.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        let runtime = remote_prompt_projection_fixture(base_url);
        assert_eq!(
            runtime.observe_workspace_prompt_projection(prompt_projection_fixture()),
            Err(RuntimeControlCause::ConnectionFailed)
        );

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            // Drain the request before closing so an unread request body cannot
            // turn the intended truncated-response observation into a TCP reset.
            let mut request = Vec::new();
            loop {
                let mut buffer = [0_u8; 8192];
                let read = stream.read(&mut buffer).unwrap();
                assert!(read > 0);
                request.extend_from_slice(&buffer[..read]);
                assert!(request.len() <= 8192);
                if let Some(end) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
                    let headers = String::from_utf8_lossy(&request[..end]);
                    let length = headers
                        .lines()
                        .filter_map(|line| line.split_once(':'))
                        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                        .map(|(_, value)| value.trim().parse::<usize>().unwrap())
                        .unwrap_or(0);
                    if request.len() >= end + 4 + length {
                        break;
                    }
                }
            }
            stream
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 1000\r\nconnection: close\r\n\r\n{")
                .unwrap();
        });
        let runtime = remote_prompt_projection_fixture(base_url);
        assert_eq!(
            runtime.observe_workspace_prompt_projection(prompt_projection_fixture()),
            Err(RuntimeControlCause::ResultUnavailable)
        );
        server.join().unwrap();
    }
}

/// A local observation failure is not a received execution failure. Its operation
/// facts remain unknown even if HTTP or compatibility diagnostics say "rejected".
fn startup_failure_operation_state(
    failure: &runtime_api::startup::WorkerCreateFailure,
) -> InternalWorkerOperationState {
    use runtime_api::startup::{CreationAcceptance, ExecutionOutcome};
    if failure.operation().acceptance == CreationAcceptance::Unknown
        || failure.operation().execution == ExecutionOutcome::Unknown
    {
        InternalWorkerOperationState::Unknown
    } else if failure.operation().execution == ExecutionOutcome::Unsupported {
        InternalWorkerOperationState::Unsupported
    } else {
        InternalWorkerOperationState::Rejected
    }
}

fn startup_observation_failure(
    reason: runtime_api::startup::StartupBoundaryReason,
) -> runtime_api::startup::WorkerCreateFailure {
    use runtime_api::startup::*;
    WorkerCreateFailure::from_cause(
        StartupCause::Boundary(StartupBoundaryCause { reason }),
        StartupOperationFacts {
            acceptance: CreationAcceptance::Unknown,
            execution: ExecutionOutcome::Unknown,
            finalize: None,
            correlation: None,
            backend_compensation: None,
        },
    )
    .expect("fixed enum-only observation fits the startup boundary")
}

fn runtime_create_client_failure(
    error: &runtime_api::client_support::ClientError<runtime_api::RuntimeApiError>,
) -> runtime_api::startup::WorkerCreateFailure {
    use runtime_api::client_support::{ClientError, ClientFailure};
    use runtime_api::startup::StartupBoundaryReason;
    match error {
        ClientError::Public { error, .. } => error
            .create_failure()
            .cloned()
            .unwrap_or_else(|| startup_observation_failure(StartupBoundaryReason::InvalidResponse)),
        ClientError::Failure(failure) => startup_observation_failure(match failure {
            ClientFailure::Timeout | ClientFailure::BodyTimeout { .. } => {
                StartupBoundaryReason::Timeout
            }
            ClientFailure::ResponseTooLarge { .. } => StartupBoundaryReason::TooLarge,
            ClientFailure::Decode { .. } | ClientFailure::ErrorResponseDecode { .. } => {
                StartupBoundaryReason::Decode
            }
            ClientFailure::UnsupportedErrorResponse { .. } => {
                StartupBoundaryReason::UnsupportedVersion
            }
            ClientFailure::UnexpectedStatus { .. }
            | ClientFailure::MissingResponseHeader { .. }
            | ClientFailure::DuplicateResponseHeader { .. }
            | ClientFailure::InvalidResponseHeader { .. }
            | ClientFailure::UnexpectedBody { .. } => StartupBoundaryReason::InvalidResponse,
            ClientFailure::Authorization
            | ClientFailure::RequestEncoding
            | ClientFailure::Connect
            | ClientFailure::Transport
            | ClientFailure::BodyTransport { .. } => StartupBoundaryReason::Transport,
        }),
    }
}
