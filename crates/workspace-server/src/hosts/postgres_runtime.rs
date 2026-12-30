//! Live outbound Workspace authorization backed by the selected PostgreSQL catalog.

use super::*;
use crate::{
    worker_source::PostgresCatalog,
    workspace_signing_identity::{
        WorkspaceSigningMaterialStore, sign_workspace_capability, validated_signing_key,
    },
};

tokio::task_local! {
    static WORKDIR_HOST_LANE: ();
}

#[derive(Debug)]
pub(super) enum WorkdirHostBridgeFailure {
    NotAdmitted,
    ResultUnavailable,
}

#[derive(Clone)]
pub(super) struct PostgresRuntimeAuthority {
    catalog: Arc<PostgresCatalog>,
    materials: Arc<dyn WorkspaceSigningMaterialStore>,
    // Captured during async catalog startup. A pool miss spawns a connection
    // driver that must outlive the individual provider call.
    runtime: tokio::runtime::Handle,
}

impl WorkspaceRuntimeAuthorization {
    pub(crate) fn postgres(
        catalog: Arc<PostgresCatalog>,
        materials: Arc<dyn WorkspaceSigningMaterialStore>,
        backend_url: String,
        binding: WorkspaceRuntimeBinding,
    ) -> Self {
        Self {
            authority: WorkspaceRuntimeAuthority::Postgres(PostgresRuntimeAuthority {
                catalog,
                materials,
                runtime: tokio::runtime::Handle::current(),
            }),
            backend_url,
            binding,
        }
    }
}

impl PostgresRuntimeAuthority {
    /// Wait on an admitted Host worker, not on a Tokio task. The worker may
    /// have a `Handle::enter` guard for context but must not be polling a future.
    pub(super) fn run_from_workdir_blocking_lane<F, T>(
        &self,
        future: F,
    ) -> Result<T, WorkdirHostBridgeFailure>
    where
        F: Future<Output = T> + Send + 'static,
        T: Send + 'static,
    {
        run_on_catalog_from_blocking_lane(&self.runtime, future)
    }

    pub(super) fn issue_for_workdir_blocking(
        &self,
        authorizer: &WorkspaceRuntimeAuthorization,
        method: &str,
        path_and_query: &str,
        operation: &str,
        worker_id: Option<&str>,
        body: &[u8],
    ) -> Result<String, RuntimeDiagnostic> {
        let authorizer = authorizer.clone();
        let method = method.to_owned();
        let path_and_query = path_and_query.to_owned();
        let operation = operation.to_owned();
        let worker_id = worker_id.map(str::to_owned);
        let body = body.to_vec();
        self.run_from_workdir_blocking_lane(async move {
            authorizer
                .issue_async(method, path_and_query, operation, worker_id, body)
                .await
        })
        .map_err(|_| runtime_authorization_unavailable())?
    }

    async fn current_identity(
        &self,
        binding: &WorkspaceRuntimeBinding,
    ) -> Result<WorkspaceSigningIdentityRecord, RuntimeDiagnostic> {
        self.catalog
            .outbound_runtime_signing_identity(binding)
            .await
            .map_err(|_| runtime_authorization_unavailable())?
            .ok_or_else(|| {
                diagnostic(
                    "workspace_runtime_authorization_stale",
                    HostDiagnosticSeverity::Error,
                    "Workspace Runtime binding or signing identity is no longer current",
                )
            })
    }

    pub(super) async fn issue(
        &self,
        authorizer: &WorkspaceRuntimeAuthorization,
        method: &str,
        path_and_query: &str,
        operation: &str,
        worker_id: Option<&str>,
        body: &[u8],
    ) -> Result<String, RuntimeDiagnostic> {
        let identity = self.current_identity(&authorizer.binding).await?;
        let material_identity = identity.clone();
        let materials = self.materials.clone();
        let signing_key = tokio::task::spawn_blocking(move || {
            validated_signing_key(materials.as_ref(), &material_identity)
        })
        .await
        .map_err(|_| runtime_authorization_unavailable())?
        .map_err(|_| runtime_authorization_unavailable())?;
        // Material I/O can overlap revocation or rotation. Verify the same
        // binding and identity again before minting the request credential.
        if self.current_identity(&authorizer.binding).await? != identity {
            return Err(runtime_authorization_unavailable());
        }
        let claims = authorizer.claims(
            &identity,
            method,
            path_and_query,
            operation,
            worker_id,
            body,
        )?;
        sign_workspace_capability(&identity, &signing_key, &claims)
            .map_err(|_| runtime_authorization_unavailable())
    }
}

fn run_on_catalog_from_blocking_lane<F, T>(
    runtime: &tokio::runtime::Handle,
    future: F,
) -> Result<T, WorkdirHostBridgeFailure>
where
    F: Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    if WORKDIR_HOST_LANE.try_with(|()| ()).is_err() {
        return Err(WorkdirHostBridgeFailure::NotAdmitted);
    }
    let (send, receive) = std::sync::mpsc::sync_channel(1);
    let _task = runtime.spawn(async move {
        let _ = send.send(future.await);
    });
    // One result fits without blocking the sender. Only the already-admitted
    // Host worker can wait; runtime shutdown drops the sender instead.
    receive
        .recv()
        .map_err(|_| WorkdirHostBridgeFailure::ResultUnavailable)
}

impl RemoteWorkerRuntime {
    /// Admit a synchronous Workdir provider call to the caller's existing Host
    /// executor (or cleanup executor). The closure must call the provider
    /// directly, not poll a future or enter another executor. The Host worker
    /// waits for PG work on the captured catalog runtime; HTTP retains its
    /// existing blocking helper, request deadlines and response handling.
    pub(crate) async fn run_workdir_on_host<T, E>(
        lane: &crate::db_executor::DbExecutor,
        operation: impl FnOnce() -> Result<T, E> + Send + 'static,
    ) -> Result<T, E>
    where
        T: Send + 'static,
        E: From<Error> + Send + 'static,
    {
        lane.run(move || WORKDIR_HOST_LANE.sync_scope((), operation))
            .await
    }

    #[cfg(test)]
    pub(crate) async fn test_notify_postgres(
        &self,
        worker_id: String,
        id: String,
        content: String,
    ) -> Result<(), RuntimeDiagnostic> {
        let client =
            self.runtime_api_client(self.request_timeout, MAX_REMOTE_RUNTIME_RESPONSE_BYTES)?;
        let reply = client
            .send_worker_input(
                worker_id.clone(),
                runtime_api::WorkerInput {
                    kind: runtime_api::WorkerInputKind::Notify,
                    content,
                    source: None,
                    submission_request_id: Some(id),
                    segments: None,
                },
            )
            .await
            .map_err(|error| runtime_api_diagnostic(&self.runtime_id, error))?;
        if reply.ack.worker_ref.worker_id.to_string() != worker_id {
            return Err(diagnostic(
                "worker_notify_target_mismatch",
                HostDiagnosticSeverity::Error,
                "Notify ACK returned a different Worker",
            ));
        }
        Ok(())
    }

    pub(crate) async fn ping_postgres(
        &self,
    ) -> Result<runtime_api::RuntimePingResponse, RuntimeDiagnostic> {
        let client =
            self.runtime_api_client(self.request_timeout, MAX_RUNTIME_PING_RESPONSE_BYTES)?;
        client
            .ping(self.workspace_id.clone())
            .await
            .map_err(|error| runtime_api_diagnostic(&self.runtime_id, error))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "current_thread")]
    async fn postgres_workdir_bridge_requires_host_admission() {
        let runtime = tokio::runtime::Handle::current();
        let denied = run_on_catalog_from_blocking_lane(&runtime, async {}).unwrap_err();
        assert!(matches!(denied, WorkdirHostBridgeFailure::NotAdmitted));

        let host = crate::db_executor::DbExecutor::new(Default::default()).unwrap();
        let value = RemoteWorkerRuntime::run_workdir_on_host(&host, move || {
            // DbExecutor enters the submitter's handle without polling a future.
            assert!(tokio::runtime::Handle::try_current().is_ok());
            Ok::<_, Error>(run_on_catalog_from_blocking_lane(&runtime, async {
                // Like a PG driver, this child must remain live after the
                // synchronous bridge returns.
                let (send, receive) = tokio::sync::oneshot::channel();
                let (release, wait) = tokio::sync::oneshot::channel();
                let _driver = tokio::spawn(async move {
                    let _ = wait.await;
                    let _ = send.send(42);
                });
                (release, receive)
            }))
        })
        .await
        .unwrap()
        .unwrap();
        let (release, receive) = value;
        assert!(release.send(()).is_ok());
        assert_eq!(receive.await.unwrap(), 42);
    }
}
