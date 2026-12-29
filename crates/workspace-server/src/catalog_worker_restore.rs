//! Account Restore for the verified PostgreSQL product Runtime. Keep the
//! existing Runtime Controller protocol and public Restore result. This adapter
//! only replaces Workspace (account, Worker and Workdir) admission and projection.

use super::*;
use crate::{
    hosts::{InternalWorkerRestoreResult, workspace_worker_summary},
    worker_source::PostgresCatalog,
};
use catalog_hosting_routes::WorkspaceCatalogRoutes;
use catalog_worker_create::VerifiedWorkerRuntime;
use server_api::{ServerRequestContext, WorkerRestoreRequest, WorkerRestoreResponse};

pub(super) struct PostgresWorkerRestore {
    store: Arc<PostgresCatalog>,
    native: VerifiedWorkerRuntime,
    runtime: RuntimeRegistry,
}

impl PostgresWorkerRestore {
    pub(super) fn new(store: Arc<PostgresCatalog>, native: VerifiedWorkerRuntime) -> Self {
        let runtime = RuntimeRegistry::new(vec![Arc::new(native.runtime.clone())]);
        Self {
            store,
            native,
            runtime,
        }
    }

    pub(super) async fn restore(
        &self,
        context: ServerRequestContext,
        workspace: Option<&str>,
        runtime_id: &str,
        worker_id: &str,
        request: WorkerRestoreRequest,
    ) -> ApiResult<WorkerRestoreResponse> {
        if context.worker_source.is_some() || context.runtime_source.is_some() {
            return Err(Error::WorkspacePermissionDenied(
                "Account Restore does not accept a Worker source".into(),
            )
            .into());
        }
        let actor = context
            .actor
            .ok_or_else(|| auth_error("auth_required", "current authentication required"))?;
        let binding = &self.native.binding;
        if workspace.is_some_and(|workspace| workspace != binding.workspace_id) {
            return Err(Error::WorkspacePermissionDenied(
                "Restore requires the selected Workspace".into(),
            )
            .into());
        }
        if runtime_id != binding.runtime_id {
            return Err(Error::UnknownRuntime(runtime_id.to_owned()).into());
        }
        if request.request_id.trim().is_empty()
            || request.request_id.len() > 512
            || request.expected_observation_token.is_empty()
            || request.expected_observation_token.len() > 256
        {
            return Err(Error::InvalidInput(
                "Restore requires a bounded request_id and expected_observation_token".into(),
            )
            .into());
        }
        let worker = self
            .store
            .resolve_account_restore_worker(binding, &actor.account_id, worker_id)
            .await?;
        self.store
            .account_restore_projection(binding, &actor.account_id, &worker)
            .await?;

        // Even coordination without a preparation may advance a Controller
        // operation. Do not query that way to reconcile an imported tuple.
        if self
            .store
            .account_restore_requires_legacy_reconciliation(
                &binding.workspace_id,
                &worker,
                &request,
            )
            .await?
        {
            return Ok(WorkerRestoreResponse {
                workspace_id: binding.workspace_id.clone(),
                runtime_id: worker.runtime_id,
                worker_id: worker.worker_id,
                result: server_api::WorkerRestoreResult {
                    startup: None,
                    control: None,
                    control_explanation: Some(
                        "Imported Restore intent requires reconciliation with the Runtime Controller; no Restore was sent".into(),
                    ),
                    state: server_api::WorkerRestoreState::ReconciliationRequired,
                    worker: None,
                    diagnostics: Vec::new(),
                },
            });
        }

        // No new dispatch until the original request has reached its owner.
        // A saved result, including reconciliation-required, is returned as-is.
        // A transport error is never interpreted as an absent owner or retried.
        let (result, owned) = self.coordinate(&worker, &request, None).await?;
        if let Some(result) = result {
            return self.project(&actor.account_id, worker, result).await;
        }

        let expected_api = runtime_api::WorkspaceApiRef {
            workspace_id: binding.workspace_id.clone(),
            base_url: self.native.base_url.clone(),
        };
        let preparation = if let Some(owned) = owned {
            owned
        } else {
            let attachments = self
                .store
                .account_restore_workdirs(binding, &actor.account_id, &worker, None)
                .await?;
            let preparation = runtime_api::WorkerRestorePreparation {
                workspace_api: Some(expected_api.clone()),
                workdir_attachments: Some(attachments),
                repository_access: Vec::new(),
                repository_access_workdirs: Vec::new(),
            };
            let (result, owned) = self
                .coordinate(&worker, &request, Some(preparation))
                .await?;
            if let Some(result) = result {
                return self.project(&actor.account_id, worker, result).await;
            }
            owned.ok_or_else(|| {
                Error::Config("Runtime did not retain admitted Restore preparation".into())
            })?
        };
        let links = preparation
            .workdir_attachments
            .as_deref()
            .ok_or_else(stale_preparation)?;
        if preparation.workspace_api.as_ref() != Some(&expected_api)
            || !preparation.repository_access.is_empty()
            || !preparation.repository_access_workdirs.is_empty()
        {
            return Err(stale_preparation().into());
        }
        self.store
            .account_restore_workdirs(binding, &actor.account_id, &worker, Some(links))
            .await?;
        let runtime = self.runtime.clone();
        let target = worker.clone();
        let result = tokio::task::spawn_blocking(move || {
            runtime.restore_worker(
                &target,
                runtime_api::WorkerRestoreRequest {
                    expected_observation_token: request.expected_observation_token,
                    request_id: request.request_id,
                    preparation: Some(preparation),
                },
            )
        })
        .await
        .map_err(|_| Error::DbExecutorUnavailable)?
        .map_err(RuntimeRegistryError::into_error)?;
        self.project(&actor.account_id, worker, result).await
    }

    async fn coordinate(
        &self,
        worker: &RuntimeWorkerRef,
        request: &WorkerRestoreRequest,
        preparation: Option<runtime_api::WorkerRestorePreparation>,
    ) -> ApiResult<(
        Option<InternalWorkerRestoreResult>,
        Option<runtime_api::WorkerRestorePreparation>,
    )> {
        let runtime = self.runtime.clone();
        let worker = worker.clone();
        let request = runtime_api::WorkerRestoreCoordinationRequest {
            expected_observation_token: request.expected_observation_token.clone(),
            request_id: request.request_id.clone(),
            preparation,
        };
        Ok(
            tokio::task::spawn_blocking(move || {
                runtime.coordinate_worker_restore(&worker, request)
            })
            .await
            .map_err(|_| Error::DbExecutorUnavailable)?
            .map_err(RuntimeRegistryError::into_error)?,
        )
    }

    async fn project(
        &self,
        account: &str,
        worker: RuntimeWorkerRef,
        mut result: InternalWorkerRestoreResult,
    ) -> ApiResult<WorkerRestoreResponse> {
        if result
            .diagnostics
            .iter()
            .any(|d| d.code == "restore_observation_stale")
        {
            return Err(Error::WorkerLifecycleObservationStale.into());
        }
        if result
            .diagnostics
            .iter()
            .any(|d| d.code == "restore_observation_conflict")
        {
            return Err(Error::RestoreObservationConflict.into());
        }
        let binding = &self.native.binding;
        // Historical receipt data is not a current observation and may carry an
        // obsolete restore token. Only use the receipt to decide if a summary
        // may be projected. This is a pure lookup, never a catalog upsert.
        let projected = if result.worker.take().is_some() {
            let runtime = self.runtime.clone();
            let target = worker.clone();
            let live = tokio::task::spawn_blocking(move || runtime.worker(&target).ok())
                .await
                .map_err(|_| Error::DbExecutorUnavailable)?
                .filter(|summary| {
                    summary.worker == worker
                        && summary.workspace.workspace_id.as_deref()
                            == Some(binding.workspace_id.as_str())
                });
            let (registry, key) = self
                .store
                .account_restore_projection(binding, account, &worker)
                .await?;
            live.map(|mut summary| {
                summary.singleton_key = None;
                // Workdir inventory remains on its separately authorized route.
                workspace_worker_summary(
                    merge_worker_registry_summary(Some(&summary), &registry),
                    key,
                    Vec::new(),
                )
            })
        } else {
            // In particular, don't mask ReconciliationRequired with a new
            // availability failure after an unknown Runtime outcome.
            None
        };
        let (control, control_explanation, startup) = restore_public_evidence(&result);
        Ok(WorkerRestoreResponse {
            workspace_id: binding.workspace_id.clone(),
            runtime_id: worker.runtime_id,
            worker_id: worker.worker_id,
            result: server_api::WorkerRestoreResult {
                startup,
                control,
                control_explanation,
                state: result.state,
                worker: projected,
                diagnostics: result.diagnostics.into_iter().map(Into::into).collect(),
            },
        })
    }
}

fn stale_preparation() -> Error {
    Error::RepositoryConflict(
        "Retained Restore preparation differs from the selected Workspace Runtime".into(),
    )
}

/// Attach only to the account Restore routes. A signed Worker request needs
/// its own operation-grant fence; never allow that request to fall through to
/// a possibly present browser cookie or account bearer.
pub(super) async fn account_context(
    State(routes): State<WorkspaceCatalogRoutes>,
    mut request: Request,
    next: Next,
) -> Response {
    let headers = request.headers();
    let path = request.uri().path();
    if headers.contains_key(worker_runtime::auth::RUNTIME_REQUEST_SOURCE_PROOF_HEADER)
        || headers.contains_key("x-yoi-runtime-id")
        || headers.contains_key("x-yoi-worker-id")
    {
        return repository_api_rejection(
            path,
            StatusCode::FORBIDDEN,
            "Account Restore does not accept a Worker source",
        );
    }
    let actor = match routes.actor(headers).await {
        Ok(Some(actor)) => actor,
        Ok(None) => {
            return repository_api_rejection(
                path,
                StatusCode::UNAUTHORIZED,
                "authentication required",
            );
        }
        Err(error) => return server_error_response(error),
    };
    if actor.auth_method == ActorAuthMethod::BrowserSession {
        let origin_allowed = match &routes {
            WorkspaceCatalogRoutes::Postgres {
                browser_origins, ..
            } => allowed_request_origin_from(browser_origins, headers),
            WorkspaceCatalogRoutes::Current(_) => false,
        };
        if !origin_allowed {
            return repository_api_rejection(
                path,
                StatusCode::FORBIDDEN,
                "cross-origin Worker mutation denied",
            );
        }
    }
    let context = server_request_context(Some(actor), None, None, request_origin(headers), headers);
    request.extensions_mut().insert(context);
    next.run(request).await
}
