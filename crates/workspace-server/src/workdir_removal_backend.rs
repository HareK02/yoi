//! Workdir removal uses the same workflow for both SQL dialects.
use super::*;
#[cfg(unix)]
use crate::hosts::RuntimeWorkingDirectoryResult;
use crate::workdir_removal::{WorkdirRemovalGuard, WorkdirRemovalIntent};

pub(super) enum WorkdirRemovalStorage<'a> {
    Sqlite(&'a crate::SqliteWorkspaceStore),
    #[cfg(unix)]
    Postgres {
        pg: &'a workdir_creation_backend::PgWorkdirs,
        executor: &'a tokio::runtime::Handle,
    },
}

macro_rules! removal_op {
    ($name:ident($($arg:ident : $ty:ty),* $(,)?) -> $out:ty) => {
        pub(super) fn $name(&self, $($arg: $ty),*) -> Result<$out> {
            match self {
                Self::Sqlite(store) => store.$name($($arg),*),
                #[cfg(unix)]
                Self::Postgres { pg, executor } => executor.block_on(pg.store.$name($($arg),*)),
            }
        }
    };
}

impl WorkdirRemovalStorage<'_> {
    removal_op!(
        get_workdir_removal_operation(
            workspace: &str,
            operation: &str,
        ) -> Option<WorkdirRemovalOperation>
    );
    removal_op!(
        completed_workdir_removal(
            workspace: &str,
            workdir: &str,
        ) -> Option<WorkdirRemovalOperation>
    );
    removal_op!(
        reserve_workdir_removal_operation(intent: &WorkdirRemovalIntent) -> WorkdirRemovalOperation
    );
    removal_op!(
        begin_workdir_removal_attempt(
            workspace: &str,
            operation: &str,
            fingerprint: &str,
            owner: WorkdirRemovalAttemptOwner,
        ) -> WorkdirRemovalOperation
    );
    removal_op!(
        reclaim_workdir_removal_attempt_for_recovery(
            workspace: &str,
            operation: &str,
            fingerprint: &str,
            owner: WorkdirRemovalAttemptOwner,
            prior: Option<WorkdirRemovalAttemptOwner>,
            attempt: Option<&str>,
        ) -> WorkdirRemovalOperation
    );
    removal_op!(
        workdir_removal_guards(operation: &WorkdirRemovalOperation) -> Vec<WorkdirRemovalGuard>
    );
    removal_op!(
        complete_workdir_removal_retained(
            operation: &WorkdirRemovalOperation,
            disposition: WorkdirRemovalDisposition,
            category: &str,
        ) -> WorkdirRemovalOperation
    );
    removal_op!(
        fail_workdir_removal_operation(
            operation: &WorkdirRemovalOperation,
            category: &str,
            retryable: bool,
        ) -> WorkdirRemovalOperation
    );
    removal_op!(
        record_workdir_removal_unknown(
            operation: &WorkdirRemovalOperation,
        ) -> WorkdirRemovalOperation
    );
    removal_op!(
        commit_workdir_removal_removed(
            operation: &WorkdirRemovalOperation,
        ) -> WorkdirRemovalOperation
    );

    pub(super) fn get_workdir_registry(
        &self,
        workspace: &str,
        id: &str,
    ) -> Result<Option<WorkdirRegistryRecord>> {
        match self {
            Self::Sqlite(store) => store.get_workdir_registry(workspace, id),
            #[cfg(unix)]
            Self::Postgres { pg, executor } => {
                executor.block_on(pg.store.get_repository_workdir(workspace, &pg.account, id))
            }
        }
    }
}

#[cfg(unix)]
impl workdir_creation_backend::PgWorkdirs {
    pub(super) async fn cleanup(
        self,
        id: String,
        runtime_id: Option<String>,
        source_actor: String,
        request: WorkingDirectoryRemovalRequest,
    ) -> ApiResult<WorkingDirectoryRemovalResponse> {
        let executor = tokio::runtime::Handle::current();
        RemoteWorkerRuntime::run_workdir_on_host(&self.host()?, move || {
            let workspace = &self.binding.workspace_id;
            let store = WorkdirRemovalStorage::Postgres {
                pg: &self,
                executor: &executor,
            };
            let lock = lock_workdir_removal(&self.removal_locks, &id)?;
            let _guard = lock
                .lock()
                .map_err(|_| Error::Store("Workdir removal lock was poisoned".into()))?;
            executor.block_on(self.store.require_workdir_access(workspace, &self.account))?;
            if let Some(runtime_id) = runtime_id {
                let registered = match store.get_workdir_registry(workspace, &id)? {
                    Some(row) => row.source.runtime_id().map(str::to_owned),
                    None => store
                        .completed_workdir_removal(workspace, &id)?
                        .map(|row| row.runtime_id),
                }
                .ok_or_else(|| workdir_creation_backend::workdir_missing(&id))?;
                if registered != runtime_id {
                    return Err(Error::WorkspacePermissionDenied(
                        "Workdir does not belong to the requested Runtime".into(),
                    )
                    .into());
                }
            }
            let reason = validate_workdir_removal_reason(&request.reason)?;
            let owner = current_workdir_removal_attempt_owner()?;
            let operation = reserve_requested_workdir_removal_on(
                &store,
                workspace,
                &id,
                &source_actor,
                reason,
                &request.operation_id,
            )?;
            let provider = SelectedRuntimeRemovalProvider(&self.binding.runtime_id, &self.runtime);
            run_workdir_removal_on(&store, owner, operation, false, &provider, |operation| {
                store.commit_workdir_removal_removed(operation)
            })
            .map(|operation| workdir_removal_response(&operation))
            .map_err(ApiError::from)
        })
        .await
    }
}

#[cfg(unix)]
struct SelectedRuntimeRemovalProvider<'a>(&'a str, &'a RemoteWorkerRuntime);

#[cfg(unix)]
impl WorkdirRemovalRuntimeProvider for SelectedRuntimeRemovalProvider<'_> {
    fn observe_workdir(
        &self,
        runtime: &str,
        id: &str,
    ) -> std::result::Result<RuntimeWorkingDirectoryResult, RuntimeRegistryError> {
        if runtime != self.0 {
            return Err(RuntimeRegistryError::UnknownRuntime(runtime.into()));
        }
        Ok(crate::hosts::WorkspaceWorkerRuntime::working_directory(
            self.1, id,
        ))
    }

    fn cleanup_workdir(
        &self,
        runtime: &str,
        id: &str,
    ) -> std::result::Result<RuntimeWorkingDirectoryResult, RuntimeRegistryError> {
        if runtime != self.0 {
            return Err(RuntimeRegistryError::UnknownRuntime(runtime.into()));
        }
        Ok(crate::hosts::WorkspaceWorkerRuntime::cleanup_working_directory(self.1, id))
    }
}
