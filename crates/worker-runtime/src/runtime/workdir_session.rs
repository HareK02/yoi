//! Passive Runtime bindings with request-scoped admission.
//!
//! Merely retaining a handle must not inhibit Workdir removal. Each provider call
//! owns its Runtime admission guard until that call finishes, including cancellation.
//! Providers separately retain command resources through execution and cleanup;
//! polling retained output does not extend the command's filesystem lifetime.

use super::{RuntimeState, WorkdirOperationGuard};
use async_trait::async_trait;
use std::sync::{Arc, Mutex, Weak};
use tokio::sync::broadcast;
use workdir::{
    CheckedFilesystemCapacityRequest, CheckoutObservation, CheckoutRequest, CheckoutResult,
    CheckoutSearchRequest, CheckoutSearchResult, CommandEvent, CommandHandle, CommandOutput,
    CommandOutputRequest, CommandRequest, CommandSnapshot, CommandStatus, EditRequest, EditResult,
    FilesystemCapacityRequest, FilesystemCapacityResult, GlobRequest, GlobResult, GrepRequest,
    GrepResult, ListRequest, ListResult, ReadBytesRequest, ReadBytesResult, ReadRequest,
    ReadResult, StatRequest, StatResult, Workdir, WorkdirError, WorkdirPath,
    WorkdirScopeAuthorizationRequest, WorkdirScopeOverlapRequest, WorkdirSession,
    WorkdirSessionCapabilities, WorkdirSessionHandle, WriteRequest, WriteResult,
};

pub(super) fn scope_operations(
    session: WorkdirSessionHandle,
    opening: WorkdirOperationGuard,
) -> WorkdirSessionHandle {
    let binding = OperationScopedWorkdirSession {
        inner: session,
        state: opening.state.clone(),
        ids: opening.ids.clone(),
    };
    // Opening was itself an admitted operation, not a lease for the handle's lifetime.
    drop(opening);
    Arc::new(binding)
}

struct OperationScopedWorkdirSession {
    inner: WorkdirSessionHandle,
    state: Weak<Mutex<RuntimeState>>,
    ids: Vec<String>,
}

impl OperationScopedWorkdirSession {
    fn admit(&self) -> Result<WorkdirOperationGuard, WorkdirError> {
        let unavailable = || {
            WorkdirError::Unavailable("Runtime Workdir admission is unavailable".into())
                .with_failure_reason(workdir::WorkdirFailureReason::RuntimeStateUnavailable)
        };
        let state = self.state.upgrade().ok_or_else(unavailable)?;
        WorkdirOperationGuard::reserve(&state, self.ids.iter().map(String::as_str)).map_err(
            |error| match error {
                super::RuntimeError::WorkingDirectory(diagnostic)
                    if diagnostic.reason
                        == Some(workdir::management_failure::WorkdirManagementReason::CleanupResourceBusy) =>
                {
                    WorkdirError::Conflict("Workdir removal is in progress".into())
                }
                _ => unavailable(),
            },
        )
    }
}

impl std::fmt::Debug for OperationScopedWorkdirSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OperationScopedWorkdirSession")
            .field("workdir", self.inner.workdir())
            .field("capabilities", &self.inner.capabilities())
            .finish_non_exhaustive()
    }
}

macro_rules! scoped_operations {
    ($($name:ident($request:ident: $input:ty) -> $output:ty;)*) => {
        #[async_trait]
        impl WorkdirSession for OperationScopedWorkdirSession {
            fn workdir(&self) -> &Workdir { self.inner.workdir() }
            fn capabilities(&self) -> WorkdirSessionCapabilities { self.inner.capabilities() }
            fn environment(&self) -> workdir::WorkdirSessionEnvironment { self.inner.environment() }

            $(async fn $name(&self, $request: $input) -> Result<$output, WorkdirError> {
                let _operation = self.admit()?;
                self.inner.$name($request).await
            })*

            fn subscribe_command_events(&self) -> Option<broadcast::Receiver<CommandEvent>> {
                self.inner.subscribe_command_events()
            }
            fn command_snapshot(&self) -> Vec<CommandSnapshot> { self.inner.command_snapshot() }

            async fn close(&self) -> Result<(), WorkdirError> {
                self.inner.close().await
            }
        }
    };
}

scoped_operations! {
    authorize_scope_path(request: WorkdirScopeAuthorizationRequest) -> ();
    scope_rules_overlap(request: WorkdirScopeOverlapRequest) -> bool;
    checkout_search(request: CheckoutSearchRequest) -> CheckoutSearchResult;
    checkout_observe(path: WorkdirPath) -> CheckoutObservation;
    checkout_execute(request: CheckoutRequest) -> CheckoutResult;
    filesystem_capacity(request: FilesystemCapacityRequest) -> FilesystemCapacityResult;
    checked_filesystem_capacity(request: CheckedFilesystemCapacityRequest) -> FilesystemCapacityResult;
    stat(request: StatRequest) -> StatResult;
    read(request: ReadRequest) -> ReadResult;
    read_bytes(request: ReadBytesRequest) -> ReadBytesResult;
    write(request: WriteRequest) -> WriteResult;
    edit(request: EditRequest) -> EditResult;
    list(request: ListRequest) -> ListResult;
    glob(request: GlobRequest) -> GlobResult;
    grep(request: GrepRequest) -> GrepResult;
    start_command(request: CommandRequest) -> CommandHandle;
    command_status(handle: CommandHandle) -> CommandStatus;
    command_output(request: CommandOutputRequest) -> CommandOutput;
    cancel_command(handle: CommandHandle) -> ();
}
