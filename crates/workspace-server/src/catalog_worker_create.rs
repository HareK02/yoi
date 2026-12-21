//! Isolated PostgreSQL storage adapter for ordinary account Worker creation.

use super::*;
use crate::worker_source::PostgresCatalog;
use catalog_hosting_routes::WorkspaceCatalogRoutes;
use server_api::authorization::{
    CoreWorkerExecutionGrant, CoreWorkerGrantSource, PermissionReferenceEncoding,
};
use server_api::launch_policy::WorkerCreationAuthorization;

pub(super) struct PostgresWorkerCreate {
    store: Arc<PostgresCatalog>,
    binding: WorkspaceRuntimeBinding,
    runtime: RemoteWorkerRuntime,
    base_url: String,
    prompt_cache: crate::prompt_settings::WorkspacePromptProjectionCache,
}

impl PostgresWorkerCreate {
    pub(super) fn router(self, routes: WorkspaceCatalogRoutes) -> Router {
        server_api::server_api_axum::workspace_worker_create(Arc::new(
            ServerApiContractService::PostgresWorkerCreate(Arc::new(self)),
        ))
        .route_layer(middleware::from_fn_with_state(routes, account_context))
    }

    pub(super) fn new(
        store: Arc<PostgresCatalog>,
        binding: WorkspaceRuntimeBinding,
        runtime: RemoteWorkerRuntime,
        base_url: String,
    ) -> Self {
        Self {
            store,
            binding,
            runtime,
            base_url,
            prompt_cache: Default::default(),
        }
    }

    pub(super) async fn create(
        &self,
        context: server_api::ServerRequestContext,
        workspace: String,
        request: CreateWorkspaceWorkerRequest,
    ) -> ApiResult<BrowserCreateWorkerResponse> {
        let Some(actor) = context.actor else {
            return Err(auth_error("auth_required", "current authentication required").into());
        };
        if workspace != self.binding.workspace_id || request.runtime_id != self.binding.runtime_id {
            return Err(Error::WorkspacePermissionDenied(
                "Worker creation requires the selected Workspace Runtime".into(),
            )
            .into());
        }
        let WorkerCreationAuthorization::Assignment { assignment } = &request.authorization else {
            return Err(Error::WorkspacePermissionDenied(
                "policy use requires an authenticated Worker origin".into(),
            )
            .into());
        };
        if !request.feature_connections.is_empty()
            || !request.workdir_attachments.is_empty()
            || !request.initial_submit.is_empty()
        {
            return Err(Error::InvalidInput("this catalog supports only Worker creation without initial input, Workdir attachments or Feature connections".into()).into());
        }
        validate_caller_worker_singleton_key(request.singleton_key.as_deref())?;
        let account = actor.account_id;
        let operation = core_worker_creation::account_creation_operation(&account, &request)?;
        let fingerprint = &operation.input_fingerprint;
        let launch = if let Some(saved) = self
            .store
            .load_account_worker_launch(&workspace, &account, &operation.operation_id, fingerprint)
            .await?
        {
            saved
        } else {
            let (created_at, state) = self
                .store
                .read_account_worker_launch_config(&workspace, &account)
                .await?;
            let projection_workspace = workspace.clone();
            let selected_profile = request.profile.clone();
            let explicit = assignment.clone();
            let prompt_cache = self.prompt_cache.clone();
            let (profile, bundle, assignment) =
                tokio::task::spawn_blocking(move || -> ApiResult<_> {
                    crate::config_source::validate_current_evaluation(
                        &state,
                        builtin_workspace_config_schema_registry().compose()?,
                    )?;
                    let (profile, _, bundle) = core_worker_creation::project_new_creation_profile(
                        &projection_workspace,
                        &created_at,
                        &state,
                        &prompt_cache,
                        selected_profile,
                        false,
                    )?;
                    let registry = worker::feature::permissions::builtin_permission_registry(
                        feature_permissions::WorkspaceId::parse(&projection_workspace)
                            .map_err(Error::InvalidInput)?,
                    )
                    .map_err(|error| Error::Config(error.to_string()))?;
                    let assignment = crate::config_adoption::worker_assignment_from_state(
                        &state,
                        registry.host(),
                        explicit.as_ref(),
                    )?;
                    let manifest =
                        crate::profile_settings::resolve_profile_manifest_from_config_bundle(
                            &bundle, &profile,
                        )?;
                    if !manifest.plugins.selections.is_empty() {
                        return Err(Error::InvalidInput(
                            "Plugin-backed Worker launches are not connected to this catalog"
                                .into(),
                        )
                        .into());
                    }
                    Ok((profile, bundle, assignment))
                })
                .await
                .map_err(|_| Error::DbExecutorUnavailable)??;
            let grant = CoreWorkerExecutionGrant {
                grant_id: new_id("weg"),
                workspace_id: workspace.clone(),
                creation_operation_id: operation.operation_id.clone(),
                runtime_id: request.runtime_id.clone(),
                worker_id: String::new(),
                profile,
                profile_digest: bundle.computed_digest(),
                assignment,
                reference_encoding: PermissionReferenceEncoding::FeatureSetsV2,
                issuance_ceiling: None,
                source: CoreWorkerGrantSource::Account {
                    account_id: account.clone(),
                },
            };
            // Validate the shared launch inputs before the durable reservation.
            let _ = spawn_request(&request, &operation, &grant, &bundle)?;
            self.store
                .reserve_account_worker_launch(
                    &account,
                    &self.binding.binding_id,
                    fingerprint,
                    fingerprint,
                    fingerprint,
                    &grant,
                    &bundle,
                    request.singleton_key.as_deref(),
                    None,
                )
                .await?
        };
        if launch.binding_id != self.binding.binding_id
            || launch.grant.runtime_id != request.runtime_id
        {
            return Err(Error::RepositoryConflict(
                "Worker creation belongs to a different Runtime binding".into(),
            )
            .into());
        }
        if let Some(response) = launch.completion {
            return Ok(response);
        }
        let expected = RuntimeWorkerRef::new(
            &request.runtime_id,
            launch.reservation.worker_id.to_string(),
        );
        let (display_name, mut spawn) =
            spawn_request(&request, &operation, &launch.grant, &launch.bundle)?;
        spawn.resolved_workspace_api = Some(WorkspaceApiRef {
            workspace_id: workspace.clone(),
            base_url: self.base_url.clone(),
        });
        let create = WorkerCreateBinding {
            worker_id: launch.reservation.worker_id,
            create_fingerprint: launch.reservation.create_fingerprint.clone(),
            plugin_execution: None,
        };
        let save_failure = async |encoded: &str| {
            self.store
                .save_account_worker_launch_failure(&launch, encoded)
                .await
        };
        let result = self.runtime.spawn_remote_worker(create, spawn).await;
        if result.state != InternalWorkerOperationState::Accepted
            || result
                .worker
                .as_ref()
                .is_none_or(|worker| worker.worker != expected)
        {
            // Reconciliation reuses the exact allocation. Even a typed rejection
            // cannot settle an earlier unobserved send for this operation.
            let failure = result
                .failure
                .unwrap_or_else(worker_startup::unknown_result);
            return Err(worker_create_not_accepted_error(
                request.runtime_id,
                Some(worker_startup::persist_async(&expected, failure, save_failure).await),
                result.diagnostics,
            ));
        }
        let mut worker = result.worker.expect("accepted exact Runtime response");
        worker.singleton_key = launch
            .reservation
            .singleton
            .as_ref()
            .map(|lease| lease.key.clone());
        let at = now_registry_timestamp();
        let record = WorkerRegistryRecord {
            workspace_id: workspace.clone(),
            worker: expected.clone(),
            display_name,
            profile: Some(launch.grant.profile.clone()),
            retention_state: "normal".into(),
            transcript_ref: None,
            session_ref: None,
            summary_ref: None,
            diagnostics_ref: None,
            created_at: at.clone(),
            updated_at: at,
        };
        match self
            .store
            .complete_account_worker_launch(
                &account,
                &operation.operation_id,
                fingerprint,
                &self.binding.binding_id,
                &record,
                |key| browser_created_worker_response(&workspace, key, worker, result.diagnostics),
            )
            .await
        {
            Ok(response) => Ok(response),
            Err(error) => {
                // Neither a database failure nor an ambiguous acknowledgement
                // undoes Runtime acceptance. Save observations, not compensation.
                let mut error = worker_startup::finalize_error(
                    error.into(),
                    WorkerSpawnFinalizeStage::CreateReservation,
                    runtime_api::startup::CompensationOutcome::Unknown,
                );
                if let Error::WorkerCreateFailed { failure, source } = error.error {
                    error.error = Error::WorkerCreateFailed {
                        failure: Box::new(
                            worker_startup::persist_async(&expected, *failure, save_failure).await,
                        ),
                        source,
                    };
                }
                Err(error)
            }
        }
    }
}

fn spawn_request(
    request: &CreateWorkspaceWorkerRequest,
    operation: &WorkerControlOperation,
    grant: &CoreWorkerExecutionGrant,
    bundle: &worker_runtime::config_bundle::ConfigBundle,
) -> ApiResult<(String, WorkerSpawnRequest)> {
    let profile = if grant.profile.starts_with("builtin:") {
        ProfileSelector::Builtin(grant.profile.clone())
    } else if grant.profile.starts_with("project:") {
        ProfileSelector::Named(grant.profile.clone())
    } else {
        return Err(Error::Config("saved grant has noncanonical Profile".into()).into());
    };
    prepare_browser_worker_spawn(
        request.display_name.clone(),
        request.singleton_key.clone(),
        profile,
        request.initial_submit.clone(),
        request.workdir_attachments.clone(),
        request.feature_connections.clone(),
        request.authorization.clone(),
        Some(operation.clone()),
        Some(bundle.clone()),
        Some(grant.clone()),
        Default::default(),
    )
}

async fn account_context(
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
            "Worker-source creation is not available on this catalog",
        );
    }
    let actor = match routes.actor(headers).await {
        Ok(Some(actor)) if actor.auth_method == ActorAuthMethod::BrowserSession => {
            return repository_api_rejection(
                path,
                StatusCode::FORBIDDEN,
                "cross-origin browser mutation denied",
            );
        }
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
    let context = server_request_context(Some(actor), None, None, request_origin(headers), headers);
    request.extensions_mut().insert(context);
    next.run(request).await
}
