#![doc = include_str!("../README.md")]

pub mod backend_api;
mod backend_auth;
pub mod backend_configuration;
pub mod backend_runtime;
pub mod backend_workspace;
mod client;
pub mod target;
pub mod transport;
mod workspace_product;

pub use backend_api::{
    BackendApiClient, BackendApiClientError, BackendOrigin, backend_token_file_path,
    save_backend_token,
};
pub use backend_auth::{
    BackendAuthClientError, BackendAuthTarget, DeviceLoginPollResponse, DeviceLoginStartResponse,
    poll_device_login, start_device_login, wait_for_device_login,
};
pub use backend_runtime::{
    BackendCreateWorkerRequest, BackendCreateWorkerResponse, BackendDiagnostic,
    BackendDiagnosticSeverity, BackendRuntimeClientError, BackendRuntimeListResponse,
    BackendRuntimeListTarget, BackendRuntimeSummary, BackendRuntimeTarget,
    BackendWorkerImplementationSummary, BackendWorkerLaunchOptions,
    BackendWorkerLaunchProfileCandidate, BackendWorkerLaunchRuntimeOption,
    BackendWorkerLaunchTarget, BackendWorkerOperationState, BackendWorkerRestoreRequest,
    BackendWorkerRestoreResponse, BackendWorkerRestoreResult, BackendWorkerRestoreState,
    BackendWorkerSummary, BackendWorkerWorkspaceSummary, BackendWorkingDirectorySource,
    BackendWorkingDirectorySummary, connect_backend_internal_worker, connect_backend_runtime,
    create_backend_worker, get_backend_worker_launch_options, list_backend_stopped_workers,
    list_backend_workers, observe_backend_worker_session, restore_backend_worker,
};
pub use backend_workspace::{
    BackendWorkspace, BackendWorkspaceCatalogTarget, BackendWorkspaceClientError,
    CreateBackendWorkspaceRepository, CreateBackendWorkspaceRequest,
    CreateBackendWorkspaceResponse, create_backend_workspace,
    list_backend_workspace_repositories_blocking, list_backend_workspaces,
    list_backend_workspaces_blocking,
};
pub use client::{Client, ClientError};
pub use runtime_api::{
    RetainedSessionIdentity, WorkerSessionAvailability, WorkerSessionUnavailableReason,
};
pub use server_api::launch_policy::WorkerCreationAuthorization as BackendWorkerCreationAuthorization;
pub use server_api::{
    CompanionCancelRequest, CompanionLifecycleState, CompanionMessageDisposition,
    CompanionMessageRequest, CompanionMessageResponse, CompanionStatusResponse,
    CompanionTranscriptItem, CompanionTranscriptProjection, CompanionTranscriptRole,
    CompanionTransportSummary,
};
pub use server_api::{
    ServerApi, ServerApiClient, WorkspaceWorkerSessionResponse, WorkspaceWorkerSubject,
};
pub use target::{
    BackendTarget, BackendWorkerLaunch, Dashboard, ResolvedTarget, StandaloneTarget,
    StandaloneWorkerListIntent, StandaloneWorkerResumeIntent, Target, TargetError, TargetKind,
    WorkerConnection, WorkerConnectionSelector, WorkerList, WorkerListRequest, WorkerSpawn,
};
pub use workspace_product::BackendWorkspaceProductClient;
