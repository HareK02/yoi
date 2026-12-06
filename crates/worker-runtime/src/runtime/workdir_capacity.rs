//! Persistent Workdir observations do not activate a Worker or an attachment.
//! A task owns cleanup admission through opener, measurement and close even if
//! the HTTP/client future is cancelled or reaches its observation deadline.

use super::{Runtime, RuntimeWorkspaceScope};
use crate::error::RuntimeError;
use std::time::Duration;
use workdir::{
    FilesystemCapacityRequest, FilesystemCapacityResult, WorkdirError, WorkdirFailureReason,
};

const CAPACITY_OBSERVATION_TIMEOUT: Duration = Duration::from_secs(20);

pub(crate) fn runtime_observation_error(error: RuntimeError) -> WorkdirError {
    use WorkdirError as E;
    use WorkdirFailureReason as R;
    match error {
        RuntimeError::WorkingDirectory(error) => {
            crate::working_directory::workdir_observation_error(error)
        }
        RuntimeError::WorkspaceOwnerMismatch { .. } => {
            E::NotFound(Default::default()).with_failure_reason(R::RuntimeOwnerMismatch)
        }
        RuntimeError::RuntimeStopped => {
            E::Unavailable("Runtime is stopped".into()).with_failure_reason(R::RuntimeStopped)
        }
        RuntimeError::StatePoisoned => E::Unavailable("Runtime state is unavailable".into())
            .with_failure_reason(R::RuntimeStateUnavailable),
        RuntimeError::ExecutionBackendUnavailable { .. } => {
            E::Unavailable("Runtime observation backend is unavailable".into())
                .with_failure_reason(R::RuntimeBackendUnavailable)
        }
        RuntimeError::InvalidRequest(_) => {
            E::InvalidArgument("Runtime observation request is invalid".into())
                .with_failure_reason(R::RuntimeInvalidRequest)
        }
        _ => E::Unavailable("Workdir observation is unavailable".into())
            .with_failure_reason(R::SessionOpenFailed),
    }
}

impl Runtime {
    /// Observe an existing Runtime-owned materialization without activating its
    /// Repository access, ordinary session resources, Worker or attachment.
    /// The Backend remains the authority for the Workspace's Workdir identity.
    pub async fn working_directory_filesystem_capacity_scoped(
        &self,
        scope: &RuntimeWorkspaceScope,
        working_directory_id: &str,
        request: FilesystemCapacityRequest,
    ) -> Result<FilesystemCapacityResult, WorkdirError> {
        let reference =
            workdir::diagnostic::current().unwrap_or_else(workdir::diagnostic::OperationRef::fresh);
        let result = async {
            let operation = self
                .reserve_workdir_use([working_directory_id])
                .map_err(runtime_observation_error)?;
            let backend = {
                let mut state = self.lock().map_err(runtime_observation_error)?;
                state.ensure_running().map_err(runtime_observation_error)?;
                state
                    .ensure_workspace_owner(scope, false)
                    .map_err(runtime_observation_error)?;
                state.execution_backend.clone().ok_or_else(|| {
                    runtime_observation_error(RuntimeError::ExecutionBackendUnavailable {
                        message: "Workdir observation requires an execution backend".into(),
                    })
                })?
            };
            let id = working_directory_id.to_owned();
            // Cancellation does not release a reservation while a blocking open
            // or provider operation may still be using the materialization.
            let executor = tokio::runtime::Handle::current();
            let task = tokio::task::spawn_blocking(move || {
                executor.block_on(workdir::diagnostic::scope(reference, async move {
                    let _operation = operation;
                    let expected_id = id.clone();
                    let session = backend.open_workdir_observation_session(&id)?;
                    let result = if session.workdir().id().as_str() != expected_id {
                        Err(WorkdirError::Unavailable(
                            "Workdir observation identity mismatch".into(),
                        )
                        .with_failure_reason(WorkdirFailureReason::SessionIdentityMismatch))
                    } else {
                        session.filesystem_capacity(request).await
                    };
                    let close = session.close().await;
                    match (result, close) {
                        (result, Ok(())) => result,
                        (Ok(_), Err(close)) => Err(close),
                        (Err(operation), Err(_)) => Err(operation),
                    }
                }))
            });
            match tokio::time::timeout(CAPACITY_OBSERVATION_TIMEOUT, task).await {
                Ok(Ok(result)) => result,
                Ok(Err(_)) => Err(WorkdirError::Unavailable(
                    "Workdir observation task failed".into(),
                )
                .with_failure_reason(WorkdirFailureReason::ProviderResponseLost)),
                Err(_) => Err(
                    WorkdirError::Unavailable("Workdir observation timed out".into())
                        .with_failure_reason(WorkdirFailureReason::ProviderOperationTimeout),
                ),
            }
        }
        .await;
        result.map_err(|error| error.with_operation_ref(reference))
    }
}

#[cfg(test)]
mod tests;
