#![doc = include_str!("../README.md")]

mod attached_workdir;
/// Open the production Runtime adapter in cross-crate signed-endpoint integration fixtures.
/// The supplied client still has to verify current inventory and authorize every operation.
#[cfg(feature = "test-support")]
pub fn open_workspace_workdir_attachment_for_test(
    client: std::sync::Arc<dyn worker::WorkspaceClient>,
    request: workdir::WorkdirAttachmentSessionRequest,
) -> Result<workdir::WorkdirSessionHandle, workdir::WorkdirError> {
    use workdir::WorkdirAttachmentSessionOpener;
    attached_workdir::WorkspaceAttachmentOpener::new(client).open(request)
}
pub mod auth;
pub mod catalog;
pub mod config_bundle;
pub mod diagnostics;
pub mod error;
pub mod execution;
#[cfg(feature = "fs-store")]
pub mod fs_store;
#[cfg(feature = "http-server")]
pub mod http_server;
pub mod identity;
pub mod interaction;
pub mod management;
pub mod observation;
pub mod plugin;
pub mod profile_archive;
pub mod resource;
#[cfg(feature = "restore-checkpoints")]
pub mod restore_checkpoints;
#[cfg(test)]
#[path = "../../../tests/support/restore_environment.rs"]
mod restore_test_environment;
#[cfg(feature = "fs-store")]
pub mod retention;
mod runtime;
#[cfg(feature = "fs-store")]
mod session_material;
#[cfg(feature = "fs-store")]
mod session_public;
mod session_retention;
pub mod ssh_host_key_probe;
mod startup_observation;
pub mod worker_backend;
pub mod worker_source;
pub mod working_directory;
pub mod workspace_issuer;
#[cfg(feature = "http-server")]
pub mod workspace_request;

#[cfg(feature = "test-support")]
pub use fs_store::test_support;
#[cfg(feature = "fs-store")]
pub use fs_store::{FsRuntimeStore, FsRuntimeStoreOptions};
pub use management::RuntimeOptions;
pub use runtime::{
    Runtime, RuntimeEventSelectorSubscription, RuntimeSubscriptionRecvError,
    RuntimeSubscriptionUpdate, RuntimeWorkspaceScope,
};
pub use session_store::UploadedFileUploadContext;
