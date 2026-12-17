//! Provider-independent contracts used by Worker Features and trusted host composition.
//!
//! Service IDs identify a capability's semantics, not a Feature, backend, Rust type name, or
//! TypeId. Versions are exact compatibility epochs checked by the existing install planner;
//! they are not crate versions or semver ranges. Compatible implementation changes retain the
//! ID/epoch. Changes to required methods, request/result meaning, authorization guarantees, or
//! subject routing that break consumers increment the affected epoch and update providers and
//! requirements together. A different capability needs a different ID, not provider priority.
//! Rust downcasts only validate an in-process binding and are not a public compatibility ABI.
//!
//! Trusted composition selects the exact-one control provider, including the explicit combined
//! Workspace/SubWorker implementation. Acquiring a handle does not grant authority: providers
//! must revalidate current authority, Workspace ownership and direct-child constraints at each
//! operation. Observation tools bound public projections; providers reauthorize every capture.
//! SubWorker targets bind a parent-local name to its existing SessionID. Providers must compare
//! both against the current registry record before access or effects; name reuse must not retarget
//! an earlier observation, and restore of the same Session must preserve its identity.
//! These Rust contracts are not a Plugin/guest ABI; an external boundary needs an explicit adapter.

use async_trait::async_trait;
use protocol::Segment;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use session_store::LogEntry;
use ticket::{NewTicket, Result as TicketResult, TicketError, TicketRef, TicketState};

// Reuse the Host-neutral response/error vocabulary rather than redesigning transport DTOs.
use crate::worker::{WorkspaceClientError, WorkspaceResponse};

pub(crate) fn validate_launch_selection(
    authorization: &server_api::launch_policy::WorkerCreationAuthorization,
    profile: &str,
) -> Result<(), String> {
    if let server_api::launch_policy::WorkerCreationAuthorization::Policy {
        policy_id,
        policy_authorization_key,
    } = authorization
    {
        server_api::launch_policy::validate_policy_id(policy_id)?;
        server_api::launch_policy::validate_authorization_key(policy_authorization_key)?;
    }
    server_api::launch_policy::validate_canonical_profile(profile)
}

mod management_continuity;
pub use management_continuity::*;

pub const WORKER_CONTROL_SERVICE_ID: &str = "worker.control";
pub const WORKER_CONTROL_SERVICE_VERSION: &str = "4";
pub const WORKER_LIFECYCLE_SERVICE_ID: &str = "worker.lifecycle";
pub const WORKER_LIFECYCLE_SERVICE_VERSION: &str = "1";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerControlSubject {
    RuntimeWorker {
        runtime_id: String,
        worker_id: String,
    },
    SubWorker {
        name: String,
        session_id: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerControlInputKind {
    User,
    Notify,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerControlStopKind {
    Stop,
}

#[async_trait]
pub trait WorkerControlService: Send + Sync {
    fn workspace_id(&self) -> &str;
    async fn list_workers(&self) -> Result<WorkspaceResponse, WorkspaceClientError>;
    async fn worker_details(
        &self,
        runtime_id: String,
        worker_id: String,
    ) -> Result<WorkspaceResponse, WorkspaceClientError>;
    async fn inspect_workdir(
        &self,
        request: server_api::worker_workdirs::ManagedWorkerWorkdirInspectRequest,
    ) -> Result<WorkspaceResponse, WorkspaceClientError> {
        let _ = request;
        Err(WorkspaceClientError::Unavailable(
            "Runtime Worker Workdir inspection is unavailable".into(),
        ))
    }
    async fn change_workdir(
        &self,
        request: server_api::worker_workdirs::ManagedWorkerWorkdirMutationRequest,
    ) -> Result<WorkspaceResponse, WorkspaceClientError> {
        let _ = request;
        Err(WorkspaceClientError::Unavailable(
            "Runtime Worker Workdir changes are unavailable".into(),
        ))
    }
    async fn workdir_evidence(
        &self,
        _request: server_api::worker_workdirs::WorkdirEvidenceRequest,
    ) -> Result<WorkspaceResponse, WorkspaceClientError> {
        Err(WorkspaceClientError::Unavailable(
            "Saved removal and Workdir evidence cannot be read; no new outcome confirmed".into(),
        ))
    }
    async fn workdir_status(
        &self,
        request: server_api::worker_workdirs::ManagedWorkerWorkdirStatusRequest,
    ) -> Result<WorkspaceResponse, WorkspaceClientError> {
        let _ = request;
        Err(WorkspaceClientError::Unavailable(
            "Runtime Worker Workdir status is unavailable".into(),
        ))
    }
    async fn send_input(
        &self,
        subject: WorkerControlSubject,
        content: String,
        kind: WorkerControlInputKind,
        segments: Option<Vec<protocol::Segment>>,
        submission_request_id: Option<String>,
    ) -> Result<WorkspaceResponse, WorkspaceClientError>;
    async fn cancel_worker(
        &self,
        runtime_id: String,
        worker_id: String,
        request: server_api::WorkerCancelRequest,
        lookup_only: bool,
    ) -> Result<WorkspaceResponse, WorkspaceClientError> {
        let _ = (runtime_id, worker_id, request, lookup_only);
        Err(WorkspaceClientError::Unavailable(
            "Runtime Worker cancellation is unavailable".into(),
        ))
    }
    async fn stop_worker(
        &self,
        subject: WorkerControlSubject,
        kind: WorkerControlStopKind,
        reason: Option<String>,
    ) -> Result<WorkspaceResponse, WorkspaceClientError>;
    async fn spawn_worker(
        &self,
        request: WorkerLifecycleSpawnRequest,
    ) -> Result<WorkspaceResponse, WorkspaceClientError>;
    async fn restore_worker(
        &self,
        runtime_id: String,
        worker_id: String,
        request: server_api::WorkerRestoreRequest,
    ) -> Result<WorkspaceResponse, WorkspaceClientError> {
        let _ = (runtime_id, worker_id, request);
        Err(WorkspaceClientError::Unavailable(
            "Runtime Worker restore is unavailable".to_string(),
        ))
    }
    fn remove_runtime_worker(
        &self,
        runtime_id: &str,
        worker_id: &str,
        reason: &str,
    ) -> Result<WorkspaceResponse, WorkspaceClientError>;
    async fn ensure_permission(
        &self,
        subject: &WorkerObservationSubjectRef,
        permission: &str,
    ) -> Result<(), WorkspaceClientError>;
}

#[async_trait]
pub trait WorkerLifecycleService: Send + Sync {
    async fn spawn(
        &self,
        request: WorkerLifecycleSpawnRequest,
    ) -> Result<WorkspaceResponse, WorkspaceClientError>;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkerLifecycleWorkdirAttachment {
    /// Stable Worker-local routing alias preserved into the canonical create request.
    pub alias: String,
    /// Workspace-authoritative Workdir id preserved into the canonical create request.
    pub working_directory_id: String,
    /// Optional normalized initial cwd relative to this Workdir.
    pub relative_cwd: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerLifecycleSpawnRequest {
    pub runtime_id: String,
    /// Ordered alias-keyed selections forwarded as canonical Workdir attachments.
    pub workdir_attachments: Vec<WorkerLifecycleWorkdirAttachment>,
    pub profile: String,
    pub singleton_key: Option<String>,
    /// Required for ordinary spawn; exact retries reuse this ID and full input.
    pub operation_id: Option<String>,
    /// Omission selects the shared Worker default; explicit selections are forwarded unchanged.
    #[serde(default)]
    pub authorization: server_api::launch_policy::WorkerCreationAuthorization,
    #[serde(default)]
    pub feature_connections: protocol::feature_initialization::FeatureInitializations,
    pub display_name: String,
    pub initial_submit: Vec<Segment>,
}

#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerObservationSubject {
    pub subject: WorkerObservationSubjectRef,
    pub display_name: String,
    pub relation: String,
    pub status: String,
}

#[derive(Debug, Clone)]
pub struct WorkerSessionCapture {
    pub segment_id: String,
    pub session: protocol::SessionSnapshot,
}

impl WorkerSessionCapture {
    pub fn from_log_entries(
        segment_id: impl Into<String>,
        log_entries: &[LogEntry],
    ) -> Result<Self, String> {
        Ok(Self {
            segment_id: segment_id.into(),
            session: session_store::public_snapshot::project_current_session_snapshot(log_entries),
        })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum WorkerObservationError {
    /// Only a disjoint subject kind may be routed to another provider. A missing
    /// or inaccessible subject of a supported kind is terminal, even in a composite.
    #[error("unsupported observation subject kind")]
    UnsupportedSubject,
    #[error("worker session was not found or is not accessible")]
    NotFound,
    #[error("worker session observation failed: {0}")]
    Unavailable(String),
}

#[async_trait]
pub trait WorkerObservationProvider: Send + Sync {
    /// Returns only subjects already authorized for the current Worker.
    async fn list_worker_sessions(
        &self,
    ) -> Result<Vec<WorkerObservationSubject>, WorkerObservationError>;

    /// Reauthorizes and captures the latest committed session for one subject.
    /// Unauthorized and missing subjects must both return `NotFound`.
    async fn capture_worker_session(
        &self,
        subject: &WorkerObservationSubjectRef,
    ) -> Result<WorkerSessionCapture, WorkerObservationError>;
}

pub const TICKET_SERVICE_ID: &str = "ticket.authority";
pub const TICKET_SERVICE_VERSION: &str = "1";

pub trait TicketService: Send + Sync {
    fn ticket_handoff(&self, ticket_ref: &str) -> Result<TicketHandoff, TicketError>;

    /// Typed creation without a synthetic Tool context. The default keeps legacy
    /// handoff-only fixture implementations fail-closed; production installs
    /// provide creation through the shared authorized backend dispatch.
    fn create(&self, _input: NewTicket) -> TicketResult<TicketRef> {
        Err(TicketError::Conflict(
            "Ticket creation service is unavailable".into(),
        ))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TicketHandoff {
    pub id: String,
    pub resource_key: String,
    pub workflow_state: TicketState,
}
#[cfg(test)]
#[path = "contracts_tests.rs"]
mod tests;
