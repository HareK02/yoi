//! Backend implementation of the neutral management-continuity Service.
//! The owning Feature supplies a current, Host-bound authorization boundary, not
//! an authorization result cached at construction. No Service is installed into
//! an old or not-yet-created Worker to admit a new controller.
use super::*;
use rusqlite::Connection;
use worker::feature::contracts::{WorkerManagementConnection, WorkerManagementContinuityService};

#[cfg(test)]
#[path = "worker_management_tests.rs"]
mod tests;

/// Trusted composition must supply the owner's actual operation/domain check.
/// It runs inside the same transaction as the canonical relation binding. It
/// must not reacquire this Store connection or treat request data as authority.
pub(super) trait CurrentManagementOwner: Send + Sync {
    fn authorize(
        &self,
        connection: &Connection,
        workspace: &str,
        request: &WorkerManagementConnection,
    ) -> Result<()>;
}

pub(super) struct BackendWorkerManagementService<A> {
    store: Arc<crate::SqliteWorkspaceStore>,
    workspace: String,
    authority: A,
}

impl<A: CurrentManagementOwner> BackendWorkerManagementService<A> {
    pub(super) fn new(
        store: Arc<crate::SqliteWorkspaceStore>,
        workspace: String,
        authority: A,
    ) -> Self {
        Self {
            store,
            workspace,
            authority,
        }
    }
}

impl<A: CurrentManagementOwner> WorkerManagementContinuityService
    for BackendWorkerManagementService<A>
{
    fn connect_spawned(
        &self,
        request: &WorkerManagementConnection,
    ) -> std::result::Result<(), worker::WorkspaceClientError> {
        let result = (|| {
            crate::store::validate_worker_singleton_key(&request.owner_key)?;
            for value in [&request.allocation_key, &request.spawn_grant_id] {
                if value.trim().is_empty()
                    || value.len() > 1024
                    || value.chars().any(char::is_control)
                {
                    return Err(Error::InvalidInput(
                        "Invalid management connection reference".into(),
                    ));
                }
            }
            self.store
                .connect_worker_management(&self.workspace, request, |connection| {
                    self.authority
                        .authorize(connection, &self.workspace, request)
                })
        })();
        result.map_err(|error| match error {
            Error::WorkspacePermissionDenied(_) => {
                worker::WorkspaceClientError::AuthorizationRejected { status: 403 }
            }
            error => worker::WorkspaceClientError::Request(error.to_string()),
        })
    }
}
