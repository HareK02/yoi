#![doc = include_str!("../README.md")]

pub mod auth;
pub mod authority;
pub mod backend_job;
mod backend_job_host_effects;
pub mod companion;
pub mod config;
pub mod config_adoption;
mod config_publication;
pub mod config_source;
pub mod configuration_failure;
#[cfg(test)]
mod content_history_tests;
pub mod db_executor;
pub mod external_workdir_connection_observations;
pub mod feature_storage;
pub mod flow_source_failure;
pub mod grant_cleanup_operation;
pub mod hosts;
pub mod launch_policy;
pub mod observation;
pub mod plugin_binding;
pub mod plugin_catalog;
pub mod plugin_data;
pub mod plugin_delivery;
pub mod plugin_host;
pub mod plugin_https;
pub mod plugin_plan;
pub mod plugin_receipt;
pub mod plugin_service;
pub mod plugin_settings;
pub mod policy_config;
pub mod profile_settings;
pub mod prompt_settings;

pub mod records;
pub mod repositories;
pub mod repository_access;
pub mod repository_access_failure;
pub mod repository_failure;
pub mod repository_source;
pub mod resource_broker;
#[cfg(test)]
#[path = "../../../tests/support/restore_environment.rs"]
mod restore_test_environment;
pub mod retention;
pub mod runtime_settings;
pub mod runtime_subscription;
pub mod server;
pub mod skills;
#[cfg(unix)]
mod sqlite_import_files;
pub mod store;
pub mod subject_policy;
mod subject_policy_source;
#[cfg(feature = "test-support")]
pub use store::fixture_support as test_support;
pub mod subjektiv;
#[cfg(test)]
mod ticket_browse_performance_tests;
mod ticket_item_checker;
mod ticket_related_worker_source;
mod user_notifications;
pub mod workdir_cleanup_failure;
pub mod workdir_create_operations;
mod workdir_inventory_failure;
mod workdir_removal;
mod worker_create_failure_store;
mod worker_projection;
pub mod worker_source;
pub mod workspace_catalog;
mod workspace_deletion;
mod workspace_drive_host;
mod workspace_messaging;
pub mod workspace_signing_identity;
mod workspace_subscription;

pub use authority::{
    SqliteWorkspaceAuthority, TicketAuthority, TicketSourceCommitResolver, WorkspaceAuthority,
};
pub use config::{ResolvedWorkspaceBackendConfig, ServerHostConfigFile};
pub use feature_storage::{
    FeatureDatabase, FeatureMigration, FeatureRegistration, FeatureStorage, FeatureStorageError,
    RegisteredFeature, WorkspaceFeatureStorage,
};
pub use records::{TicketDetail, TicketMigrationOrigin, TicketSummary};
pub use repositories::{ConfiguredRepository, RepositoryLogRead, RepositoryRegistryReader};
pub use server::{
    AuthConfig, ServerConfig, WorkspaceApi, WorkspaceServerApi, build_router,
    build_workspace_server_router, serve, serve_workspace_catalog,
    serve_workspace_catalog_with_shutdown,
};
pub use server_api::{
    GitCommitSummary, GitRemoteSummary, GitRepositorySummary, RepositorySummary,
    WorkspaceCreateResponse,
};
pub use store::{ControlPlaneStore, SqliteWorkspaceStore, WorkspaceRecord};
pub use workspace_catalog::{
    InitialRepositoryIntent, WorkspaceCatalogService, WorkspaceCreateRequest, WorkspaceCreateResult,
};

use worker_runtime::identity::RuntimeWorkerRef;

pub type Result<T> = std::result::Result<T, Error>;

/// A known Runtime mutation outcome whose subsequent work could not finish.
#[derive(Debug, thiserror::Error)]
pub enum RuntimeMutationFollowUpFailure {
    #[error(
        "Runtime registration was saved, but local registration did not finish. Inspect the current Runtime before any new change."
    )]
    LocalRegistration,
    #[error(
        "Runtime registration was saved, but current Runtime details could not be confirmed. Inspect the current Runtime before any new change."
    )]
    RegistrationObservation,
    #[error(
        "Workspace Runtime trust revocation is confirmed, but current Runtime details could not be confirmed. Inspect the current Runtime before any new change."
    )]
    RevocationObservation,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("Subjektiv storage error: {0}")]
    SubjektivStorage(#[source] FeatureStorageError),
    #[error("ticket error: {0}")]
    Ticket(#[from] ticket::TicketError),
    #[error("merge request error: {0}")]
    MergeRequest(#[from] merge_request::MergeRequestError),
    #[error("yaml error: {0}")]
    Yaml(#[from] serde_yaml::Error),
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error("ticket_post_too_large: {0}")]
    TicketPostTooLarge(&'static str),
    #[error("Ticket post preimage unavailable")]
    TicketPostPreimageUnavailable,
    #[error(transparent)]
    FlowSource(#[from] flow_source_failure::FlowSourceFailure),
    #[error("invalid project record id `{0}`")]
    InvalidRecordId(String),
    #[error("{0}")]
    Configuration(#[from] configuration_failure::ConfigurationFailure),
    #[error("workspace backend config error: {0}")]
    Config(String),
    // Correlate internally by the Server reservation, never the capability
    // (even its audit ID contains the nonce). Keep public Display uniform.
    #[error("Plugin Profile archive unavailable")]
    PluginProfileArchive {
        worker_id: worker_runtime::identity::WorkerId,
        cause: resource_broker::ProfileArchiveFailure,
    },
    #[error(
        "Automatic Workspace configuration reevaluation failed after a system update; the Workspace owner must update the configuration"
    )]
    ConfigurationUpdateRequired(#[source] std::sync::Arc<Error>),
    #[error("Workspace prompt projection is unavailable")]
    PromptProjection(#[source] std::sync::Arc<Error>),
    #[error("record `{0}` is missing frontmatter")]
    MissingFrontmatter(String),
    #[error("unknown local host `{0}`")]
    UnknownHost(String),
    #[error("unknown runtime `{0}`")]
    UnknownRuntime(String),
    #[error("unknown worker `{}` in runtime `{}`", worker.worker_id, worker.runtime_id)]
    UnknownWorker { worker: RuntimeWorkerRef },
    #[error("Pin state was not changed because Worker removal blocks the update")]
    WorkerRetentionRemovalConflict,
    #[error("invalid runtime {kind} `{value}`")]
    InvalidRuntimeIdentifier { kind: String, value: String },
    #[error("worker name is reserved for a dedicated Workspace service: {0}")]
    ReservedWorkerName(String),
    #[error("Worker removal target lookup: {}", .0.cause.explanation())]
    RemovalLookup(protocol::control_failure::RemovalLookup),
    #[error("Worker removal: {}", .0.cause.explanation())]
    RemovalAttempt(protocol::control_failure::RemovalAttempt),
    #[error("{}", cause.explanation())]
    RuntimeControlFailed {
        runtime_id: String,
        cause: protocol::control_failure::RuntimeControlCause,
    },
    /// Typed startup result; HTTP and other callers project this without parsing Display.
    #[error(
        "Worker creation failed; the typed result retains its cause and operation observations"
    )]
    WorkerCreateFailed {
        failure: Box<runtime_api::startup::WorkerCreateFailure>,
        #[source]
        source: Option<Box<Error>>,
    },
    #[error("runtime `{runtime_id}` operation failed ({code}): {message}")]
    RuntimeOperationFailed {
        runtime_id: String,
        code: String,
        message: String,
    },
    #[error("Runtime Workdir attachment synchronization could not be confirmed")]
    WorkdirAttachmentSyncFailed {
        runtime_id: String,
        observation: Box<hosts::RuntimeOperationResponse>,
    },
    #[error("External Workdir connection stage source")]
    ExternalWorkdirConnectionSource(#[source] std::sync::Arc<Error>),
    #[error("External Workdir provider frame encoding failed")]
    ExternalWorkdirFrameEncoding(#[source] serde_json::Error),
    #[error("External Workdir provider frame decoding failed")]
    ExternalWorkdirFrameDecoding(#[source] serde_json::Error),
    #[error("External Workdir provider transport failed")]
    ExternalWorkdirTransport(#[source] axum::Error),
    #[error("External Workdir provider transport timed out")]
    ExternalWorkdirTransportTimeout(#[source] tokio::time::error::Elapsed),
    #[error("External Workdir connection ended ({reason})")]
    ExternalWorkdirConnectionClosed {
        reason: workdir::management_failure::WorkdirManagementReason,
    },
    #[error("External Workdir observation failed")]
    ExternalWorkdirObservationFailed {
        operation: workdir::management_failure::WorkdirManagementOperation,
        reason: workdir::management_failure::WorkdirManagementReason,
        #[source]
        source: Box<Error>,
    },
    #[error("External Workdir cleanup has additional failures; the primary result is unchanged")]
    ExternalWorkdirCleanupFailed {
        #[source]
        primary: Box<Error>,
        supplementary: Vec<Error>,
    },
    #[error("Workdir session closing could not be confirmed")]
    WorkdirSessionCloseFailed {
        runtime_id: String,
        #[source]
        failure: workdir_cleanup_failure::WorkdirCleanupFailure,
    },
    #[error("runtime `{runtime_id}` operation failed (workdir_session_open_failed): {}", transport.message)]
    WorkdirSessionOpenFailed {
        runtime_id: String,
        transport: workdir::http::WorkdirTransportError,
    },
    #[error("runtime `{runtime_id}` does not support `{capability}`")]
    RuntimeCapabilityUnsupported {
        runtime_id: String,
        capability: String,
    },
    #[error("{0}")]
    RepositoryLookup(#[from] repository_failure::RepositoryFailure),
    #[error("{0}")]
    RepositoryAccess(#[from] repository_access_failure::RepositoryAccessFailure),
    #[error("unknown local repository `{0}`")]
    UnknownRepository(String),
    #[error("subjektiv subject `{0}` was not found in this Workspace")]
    SubjektivSubjectNotFound(String),
    #[error(
        "Merge Request reopen requires an authenticated Browser session and explicit confirmation"
    )]
    BrowserReopenConfirmationRequired,
    #[error("workspace id does not match this Workspace backend")]
    WorkspaceIdMismatch,
    #[error("Workdir attachment conflict: {0}")]
    WorkdirAttachmentConflict(String),
    #[error("Workdir {workdir_id} is already attached to Worker {runtime_id}:{worker_id}")]
    WorkdirOccupied {
        workdir_id: String,
        runtime_id: String,
        worker_id: String,
    },
    #[error("Workspace permission denied: {0}")]
    WorkspacePermissionDenied(String),
    #[error("Workspace config update conflict: {0}")]
    WorkspaceConfigConflict(String),
    #[error("Runtime binding conflict: {0}")]
    RuntimeBindingConflict(String),
    #[error("Runtime binding identity conflict: expected {expected:?}, current {actual:?}")]
    RuntimeBindingIdConflict {
        expected: Option<String>,
        actual: Option<String>,
    },
    #[error("Runtime public key fingerprint is already bound in this Workspace: {fingerprint}")]
    RuntimeBindingFingerprintConflict { fingerprint: String },
    #[error(transparent)]
    RuntimeMutationFollowUp(#[from] RuntimeMutationFollowUpFailure),
    #[error("Runtime binding was not found for {runtime_id}")]
    RuntimeBindingNotFound { runtime_id: String },
    #[error(
        "restore_observation_conflict: Restore observation changed; refresh before a new intent"
    )]
    RestoreObservationConflict,
    #[error("Subject body changed; reload before a new lifecycle intent")]
    SubjectBodySuperseded,
    #[error("Worker lifecycle observation is stale; this request was not accepted")]
    WorkerLifecycleObservationStale,
    #[error("Repository key {repository_key} already exists with different registration intent")]
    RepositoryRegistrationConflict { repository_key: String },
    #[error("Active user account handle was not found")]
    WorkspaceMemberAccountNotFound,
    #[error("Repository conflict: {0}")]
    RepositoryConflict(String),
    #[error("Registry inconsistency: {0}")]
    RegistryInconsistency(String),
    #[error("Worker source identity is invalid: {0}")]
    WorkerSourceIdentity(String),
    #[error("Workspace signing identity error ({code}): {message}")]
    WorkspaceSigningIdentity { code: String, message: String },
    #[error("Plugin catalog error: {0}")]
    PluginCatalog(#[from] plugin_catalog::PluginCatalogError),
    #[error("Plugin Host operation rejected: {0}")]
    PluginHost(#[from] server_api::PluginHostError),
    #[error("Workspace Drive error: {0}")]
    Drive(#[from] workspace_drive::Error),
    #[error("DB execution capacity exceeded")]
    DbCapacityExceeded,
    #[error("DB executor unavailable")]
    DbExecutorUnavailable,
    #[error("DB operation outcome unknown; do not automatically retry")]
    DbOperationOutcomeUnknown,
    /// Observed operation failure and independent projection/save failures. Neither
    /// recording failure nor this wrapper is proof of a durable Job transition.
    /// Display is deliberately static; authenticated consumers inspect typed fields.
    #[error("Backend Job operation failed; recording evidence is separate")]
    BackendJobFailure {
        #[source]
        primary: std::sync::Arc<Error>,
        failure_cause: Option<backend_job::BackgroundFailure>,
        recording: Vec<Error>,
    },
    #[error("Backend Job cause projection failed")]
    BackendJobCauseProjection(#[source] error_contract::ContractError),
    #[error("store error: {0}")]
    Store(String),
}

impl Error {
    pub(crate) fn configuration_update_required(&self) -> Option<&Self> {
        match self {
            Self::ConfigurationUpdateRequired(_) => Some(self),
            Self::PromptProjection(source) => source.configuration_update_required(),
            _ => None,
        }
    }
}
