//! A call-local typed receipt bridges legacy Ticket/Tool string-only errors.
//! This is not an authorization cache: every check delegates to the live client.
//! Once any protected request starts, a later denial cannot attest non-execution.

use super::*;
use crate::worker::{WorkspaceClientError, WorkspaceResponse, WorkspaceServerOperation};
use workdir::authorization::{
    HostAuthorizationClassification as C, HostAuthorizationFailure as F,
    HostAuthorizationReason as R,
};

#[derive(Debug, Default)]
struct Receipt {
    dispatched: bool,
    failure: Option<F>,
}

#[derive(Debug)]
pub(super) struct Attempt {
    inner: Arc<dyn WorkspaceClient>,
    receipt: Mutex<Receipt>,
}

impl Attempt {
    pub(super) fn new(inner: Arc<dyn WorkspaceClient>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            receipt: Mutex::new(Receipt::default()),
        })
    }

    fn checked<T>(
        &self,
        result: Result<T, WorkspaceClientError>,
    ) -> Result<T, WorkspaceClientError> {
        if let Err(error) = &result {
            let failure = match error {
                WorkspaceClientError::AuthorizationFailed(failure) => failure.clone(),
                WorkspaceClientError::AuthorizationRejected { .. } => {
                    F::local(C::Rejected, R::Rejected)
                }
                WorkspaceClientError::Unavailable(_) => {
                    F::local(C::Unavailable, R::HostUnavailable)
                }
                WorkspaceClientError::InvalidPath(_) => {
                    F::local(C::InvalidResponse, R::ResponseInvalid)
                }
                WorkspaceClientError::ResponseTooLarge { .. }
                | WorkspaceClientError::Http(_)
                | WorkspaceClientError::InvalidResponseEncoding { .. }
                | WorkspaceClientError::ResponseInterrupted { .. }
                | WorkspaceClientError::Request(_)
                | WorkspaceClientError::WorkerInput(_) => {
                    F::local(C::RequestFailed, R::RequestFailed)
                }
            };
            self.receipt
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .failure = Some(failure);
        }
        result
    }

    fn dispatched(&self) {
        self.receipt
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .dispatched = true;
    }

    pub(super) fn finish<T>(
        &self,
        result: Result<T, WipOperationError>,
    ) -> Result<T, WipOperationError> {
        if result.is_ok() {
            return result;
        }
        let receipt = self.receipt.lock().unwrap_or_else(|e| e.into_inner());
        let Some(failure) = &receipt.failure else {
            return result;
        };
        let message = failure.reason.as_str().to_owned();
        if receipt.dispatched {
            return Err(WipOperationError::OutcomeUnknown(message));
        }
        Err(protocol_failure(
            if failure.classification == C::Denied {
                ProtocolErrorCode::PermissionDenied
            } else {
                ProtocolErrorCode::Internal
            },
            message,
        ))
    }
}

impl WorkspaceClient for Attempt {
    fn workspace_id(&self) -> Option<&str> {
        self.inner.workspace_id()
    }
    fn kind(&self) -> &str {
        self.inner.kind()
    }
    fn is_available(&self) -> bool {
        self.inner.is_available()
    }

    fn authorize_operation(
        &self,
        operation: &str,
        resource: &server_api::authorization::PermissionResource,
    ) -> Result<(), WorkspaceClientError> {
        self.checked(self.inner.authorize_operation(operation, resource))
    }
    fn authorize_operation_scope(
        &self,
        operation: &str,
        resource: &server_api::authorization::PermissionResource,
    ) -> Result<Option<server_api::authorization::PermissionResource>, WorkspaceClientError> {
        self.checked(self.inner.authorize_operation_scope(operation, resource))
    }
    fn authorize_bound_operation(
        &self,
        operation: &str,
        target: server_api::authorization::BoundAuthorizationTarget,
    ) -> Result<(), WorkspaceClientError> {
        self.checked(self.inner.authorize_bound_operation(operation, target))
    }
    fn authorize_bound_operation_scope(
        &self,
        operation: &str,
        target: server_api::authorization::BoundAuthorizationTarget,
    ) -> Result<Option<server_api::authorization::PermissionResource>, WorkspaceClientError> {
        self.checked(
            self.inner
                .authorize_bound_operation_scope(operation, target),
        )
    }
    fn execute(
        &self,
        request: WorkspaceRequest,
    ) -> Result<WorkspaceResponse, WorkspaceClientError> {
        self.dispatched();
        self.inner.execute(request)
    }
    fn execute_with_timeout(
        &self,
        request: WorkspaceRequest,
        timeout: std::time::Duration,
    ) -> Result<WorkspaceResponse, WorkspaceClientError> {
        self.dispatched();
        self.inner.execute_with_timeout(request, timeout)
    }
    fn execute_server_operation(
        &self,
        operation: WorkspaceServerOperation,
    ) -> Result<WorkspaceResponse, WorkspaceClientError> {
        self.dispatched();
        self.inner.execute_server_operation(operation)
    }
}
