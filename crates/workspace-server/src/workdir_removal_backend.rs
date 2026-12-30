//! Workdir removal uses the same workflow for both SQL dialects.
use super::*;
use crate::workdir_removal::{WorkdirRemovalGuard, WorkdirRemovalIntent};

pub(super) enum WorkdirRemovalStorage<'a> {
    Sqlite(&'a crate::SqliteWorkspaceStore),
    #[cfg(unix)]
    Postgres {
        store: &'a crate::worker_source::PostgresCatalog,
        account: Option<&'a str>,
        binding: &'a WorkspaceRuntimeBinding,
        executor: &'a tokio::runtime::Handle,
    },
}

macro_rules! removal_op {
    ($name:ident($($arg:ident : $ty:ty),* $(,)?) -> $out:ty) => {
        pub(super) fn $name(&self, $($arg: $ty),*) -> Result<$out> {
            match self {
                Self::Sqlite(store) => store.$name($($arg),*),
                #[cfg(unix)]
                Self::Postgres { store, executor, .. } => executor.block_on(store.$name($($arg),*)),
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
    pub(super) fn reserve_workdir_removal_operation(
        &self,
        intent: &WorkdirRemovalIntent,
    ) -> Result<WorkdirRemovalReservation> {
        match self {
            Self::Sqlite(store) => store.reserve_workdir_removal_with_status(intent),
            #[cfg(unix)]
            Self::Postgres {
                store,
                account,
                binding,
                executor,
            } => executor.block_on(store.reserve_workdir_removal_operation(
                require_request_account(*account)?,
                binding,
                intent,
            )),
        }
    }

    pub(super) fn begin_workdir_removal_attempt(
        &self,
        workspace: &str,
        operation: &str,
        fingerprint: &str,
        owner: WorkdirRemovalAttemptOwner,
    ) -> Result<WorkdirRemovalOperation> {
        match self {
            Self::Sqlite(store) => {
                store.begin_workdir_removal_attempt(workspace, operation, fingerprint, owner)
            }
            #[cfg(unix)]
            Self::Postgres {
                store,
                account,
                executor,
                ..
            } => executor.block_on(store.begin_workdir_removal_attempt(
                require_request_account(*account)?,
                workspace,
                operation,
                fingerprint,
                owner,
            )),
        }
    }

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
    pub(super) fn workdir_removal_guards(
        &self,
        operation: &WorkdirRemovalOperation,
    ) -> Result<Vec<WorkdirRemovalGuard>> {
        match self {
            Self::Sqlite(store) => store.workdir_removal_guards(operation),
            #[cfg(unix)]
            Self::Postgres {
                store,
                account,
                executor,
                ..
            } => executor.block_on(
                store.workdir_removal_guards(require_request_account(*account)?, operation),
            ),
        }
    }

    /// Call only on the fresh-attempt path, immediately before provider cleanup.
    pub(super) fn authorize_workdir_removal_dispatch(
        &self,
        operation: &WorkdirRemovalOperation,
    ) -> Result<()> {
        match self {
            Self::Sqlite(_) => Ok(()),
            #[cfg(unix)]
            Self::Postgres {
                store,
                account,
                binding,
                executor,
            } => executor.block_on(store.authorize_workdir_removal_dispatch(
                require_request_account(*account)?,
                binding,
                operation,
            )),
        }
    }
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
            Self::Postgres {
                store,
                executor,
                account,
                ..
            } => match account {
                Some(account) => {
                    executor.block_on(store.get_repository_workdir(workspace, account, id))
                }
                None => executor.block_on(store.get_workdir_for_removal_recovery(workspace, id)),
            },
        }
    }
}

#[cfg(unix)]
fn require_request_account(account: Option<&str>) -> Result<&str> {
    account.ok_or_else(|| {
        Error::WorkspacePermissionDenied(
            "An authenticated account is required for Workdir removal".into(),
        )
    })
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
                store: &self.store,
                account: Some(&self.account),
                binding: &self.binding,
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
            let reservation = reserve_requested_workdir_removal_on(
                &store,
                workspace,
                &id,
                &source_actor,
                reason,
                &request.operation_id,
                request.discard_partial,
            )?;
            // A retained pending receipt is observable, not executable. Do not
            // inspect its old process owner or ask the Runtime to reconcile it.
            if let WorkdirRemovalReservation::Observed(operation) = &reservation
                && operation.state == WorkdirRemovalOperationState::Pending
                && !executor.block_on(
                    self.store
                        .workdir_removal_operation_is_native(&self.account, operation),
                )?
            {
                return Ok(workdir_removal_response(operation));
            }
            let owner = current_workdir_removal_attempt_owner()?;
            let provider = RuntimeRegistry::new(vec![Arc::new(self.runtime)]);
            run_requested_workdir_removal(
                &store,
                owner,
                reservation,
                request.discard_partial,
                &provider,
            )
            .map(|operation| workdir_removal_response(&operation))
            .map_err(ApiError::from)
        })
        .await
    }
}

/// Startup reuses the orphan/CAS checks and absence-only reconciliation. This
/// route is bound to the selected Runtime; it grants no account authority.
#[cfg(unix)]
pub(super) async fn recover_postgres_workdir_removals(
    store: Arc<crate::worker_source::PostgresCatalog>,
    binding: WorkspaceRuntimeBinding,
    runtime: RemoteWorkerRuntime,
    locks: WorkdirRemovalLocks,
) -> Result<()> {
    let operations = store
        .recoverable_workdir_removal_operations(&binding.workspace_id, &binding.runtime_id, 100)
        .await?;
    if operations.is_empty() {
        return Ok(());
    }
    let executor = tokio::runtime::Handle::current();
    let host = HostExecutors::shared().host()?;
    RemoteWorkerRuntime::run_workdir_on_host(&host, move || {
        let owner = current_workdir_removal_attempt_owner()?;
        let provider = RuntimeRegistry::new(vec![Arc::new(runtime)]);
        let storage = WorkdirRemovalStorage::Postgres {
            store: &store,
            account: None,
            binding: &binding,
            executor: &executor,
        };
        recover_workdir_removals_on(&locks, &binding.workspace_id, operations, |operation| {
            run_workdir_removal_on(
                &storage,
                owner,
                operation,
                WorkdirRemovalExecution::Recovery,
                &provider,
                |operation| storage.commit_workdir_removal_removed(operation),
            )
        });
        Ok(())
    })
    .await
}
