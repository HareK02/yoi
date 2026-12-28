#![doc = include_str!("../README.md")]

pub mod authorized_workdir;
mod backend_job;
pub use backend_job::BackendJobExecutionBinding;
pub mod bootstrap;
pub mod checkout;
pub mod compact;
mod configuration;
pub mod controller;
pub mod feature;
mod file_operation;
pub mod fs_view;
pub mod hook;
pub(crate) mod in_flight;
pub mod ipc;
pub mod job;
mod metadata_lifecycle;
pub mod model_client;
mod paste_artifact_tool;
pub mod plugin;
pub mod profile_manifest;
pub mod prompt;
pub mod runtime;
pub mod segment_log_sink;
mod session_capture;
mod session_history;
pub mod shared_state;
mod subject_release;
mod subjektiv_metadata;
#[cfg(test)]
mod test_support;
pub use subject_release::SubjectReleaseReservation;
pub mod skill;
pub mod spawn;
pub mod startup_failure;
pub mod subjektiv;
pub mod wip;

mod internal_worker;
mod interrupt_prep;
mod peer;
mod worker;

pub use bootstrap::{
    BootstrappedWorker, PreparedWorker, WorkerBootstrap, WorkerBootstrapError,
    WorkerBootstrapLayout, start_worker_controller,
};
pub use compact::token_counter::{EstimateSource, SplitPoint, TokenEstimate};
pub use controller::{
    ShutdownReceiver, WorkerCommandNotDeliveredReason, WorkerCommandSendError, WorkerController,
    WorkerHandle,
};
pub use hook::{Hook, HookEventKind, HookRegistryBuilder};
pub use ipc::alerter::Alerter;
pub use manifest::{
    AuthRef, ModelManifest, SchemeKind, Scope, WorkerManifest, WorkerManifestConfig,
    WorkerMetaConfig,
};
pub use model_client::{ProviderError, build_client};
pub use prompt::catalog::{
    CatalogError, EffectivePromptCatalog, OrchestratorQueueAttentionContext,
    OrchestratorQueueAttentionPrompt, OrchestratorQueueAttentionTicket, PromptCatalog,
    WorkerPrompt, WorkspacePromptProjection, prompt_schema_source,
};
pub use prompt::source::PromptCatalogSource;
pub use prompt::system::{SystemPromptContext, SystemPromptError, SystemPromptTemplate};
pub use protocol::{ErrorCode, Event, Method, TurnResult, WorkerStatus};
pub use runtime::dir::RuntimeDir;
pub use segment_log_sink::SegmentLogSink;
pub use session_capture::SessionEntryRef;
pub use session_history::{
    SessionHistoryDerivation, SessionHistoryEntryId, SessionHistoryMetadata,
    WorkerHistoryProvenance, WorkerSubjectSnapshot,
};
pub use shared_state::WorkerSharedState;
pub use worker::{
    LocalWorkingDirectory, PreparedConfig, PreparedImmediateConfig, ReviewDispatchError,
    ReviewTarget, ReviewerChildWorkspaceClient, ReviewerContext,
    SubjektivSessionAttributionLifecycle, TypedConfigOwner, Worker, WorkerError,
    WorkerFilesystemAuthority, WorkerRunResult, WorkerStartupFeatureCleanup,
    WorkerWorkspaceContext, WorkspaceBinaryRequest, WorkspaceBinaryResponse, WorkspaceClient,
    WorkspaceClientError, WorkspaceId, WorkspaceIdError, WorkspacePromptCatalogResolution,
    WorkspaceRequest, WorkspaceRequestMethod, WorkspaceResponse, WorkspaceServerOperation,
    WorkspaceWorkerDiscoveryRequest, apply_worker_manifest, marker_workspace_client,
    unavailable_workspace_client,
};

pub use worker::{RetainedNotificationAcceptance, retained_backend_notification_acceptance};
