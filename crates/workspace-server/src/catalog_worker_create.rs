//! Isolated PostgreSQL storage adapter for ordinary account Worker creation.

use super::*;
use crate::{
    hosts::{WorkerLookupOutcome, WorkspaceWorkerRuntime},
    retention::WorkerRemovalPlanRequest,
    worker_source::PostgresCatalog,
};
use catalog_hosting_routes::WorkspaceCatalogRoutes;
use catalog_workdir_worker::{
    apply_worker_workdirs, finalize_worker_workdirs, prepare_worker_workdirs,
};
use server_api::authorization::{
    CoreWorkerExecutionGrant, CoreWorkerGrantSource, PermissionReferenceEncoding,
};
use server_api::launch_policy::WorkerCreationAuthorization;

pub(super) struct VerifiedWorkerRuntime {
    pub(super) binding: WorkspaceRuntimeBinding,
    pub(super) runtime: RemoteWorkerRuntime,
    pub(super) base_url: String,
}

pub(super) struct PostgresWorkerCreate {
    store: Arc<PostgresCatalog>,
    native: Option<VerifiedWorkerRuntime>,
    workdir_removal_locks: WorkdirRemovalLocks,
    prompt_cache: crate::prompt_settings::WorkspacePromptProjectionCache,
}

impl PostgresWorkerCreate {
    pub(super) fn router(self, routes: WorkspaceCatalogRoutes) -> Router {
        let service = Arc::new(ServerApiContractService::PostgresWorkerCreate(Arc::new(
            self,
        )));
        server_api::server_api_axum::workspace_worker_create(service.clone())
            .merge(server_api::server_api_axum::workspace_workdir_list(
                service.clone(),
            ))
            .merge(server_api::server_api_axum::workspace_workdir_create(
                service.clone(),
            ))
            .merge(server_api::server_api_axum::workspace_workdir_detail(
                service.clone(),
            ))
            .merge(server_api::server_api_axum::workspace_workdir_cleanup(
                service.clone(),
            ))
            .merge(server_api::server_api_axum::runtime_workdir_list(
                service.clone(),
            ))
            .merge(server_api::server_api_axum::runtime_workdir_create(
                service.clone(),
            ))
            .merge(server_api::server_api_axum::runtime_workdir_detail(
                service.clone(),
            ))
            .merge(server_api::server_api_axum::runtime_workdir_cleanup(
                service.clone(),
            ))
            .merge(server_api::server_api_axum::runtime_cleanup_plan(
                service.clone(),
            ))
            .merge(server_api::server_api_axum::runtime_cleanup_execute(
                service,
            ))
            .route_layer(middleware::from_fn_with_state(routes, account_context))
    }

    pub(super) fn workdirs(
        &self,
        context: server_api::ServerRequestContext,
        workspace: &str,
        runtime: Option<&str>,
    ) -> ApiResult<workdir_creation_backend::PgWorkdirs> {
        let actor = context
            .actor
            .ok_or_else(|| auth_error("auth_required", "current authentication required"))?;
        let native = self.native.as_ref().ok_or_else(|| {
            Error::WorkspacePermissionDenied(
                "Workdir management requires the selected Workspace Runtime".into(),
            )
        })?;
        let project = workdir_creation_backend::PgWorkdirs {
            store: self.store.clone(),
            binding: native.binding.clone(),
            runtime: native.runtime.clone(),
            account: actor.account_id,
            removal_locks: self.workdir_removal_locks.clone(),
        };
        project.require_scope(workspace, runtime)?;
        Ok(project)
    }

    pub(super) fn new(store: Arc<PostgresCatalog>, native: Option<VerifiedWorkerRuntime>) -> Self {
        Self {
            store,
            native,
            workdir_removal_locks: Default::default(),
            prompt_cache: Default::default(),
        }
    }

    pub(super) async fn recover_workdir_removals(&self) -> Result<()> {
        let Some(native) = &self.native else {
            return Ok(());
        };
        workdir_removal_backend::recover_postgres_workdir_removals(
            self.store.clone(),
            native.binding.clone(),
            native.runtime.clone(),
            self.workdir_removal_locks.clone(),
        )
        .await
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
        let account = actor.account_id;
        let operation = core_worker_creation::account_creation_operation(&account, &request)?;
        let fingerprint = &operation.input_fingerprint;
        if let Some((record, key, singleton_key)) = self
            .store
            .read_legacy_worker_creation(
                &workspace,
                &account,
                &operation.operation_id,
                fingerprint,
                &request.runtime_id,
                request.singleton_key.as_deref(),
            )
            .await?
        {
            // Only ordinary account launches are imported. Feature-owned requests
            // may resolve their own singleton and are not ordinary create evidence.
            if !request.feature_connections.is_empty() {
                return Err(Error::InvalidInput(
                    "Feature-backed Worker creation is not connected to this catalog".into(),
                )
                .into());
            }
            validate_caller_worker_singleton_key(request.singleton_key.as_deref())?;
            // This compatibility read proves saved registration, not a Runtime lookup.
            let mut worker = worker_summary_from_registry(&record);
            worker.singleton_key = singleton_key;
            worker.state = "unavailable".to_string();
            worker.last_seen_at = None;
            worker.implementation.display_hint = "Worker observation unavailable".to_string();
            worker.diagnostics = vec![RuntimeDiagnostic {
                command: None,
                session: None,
                workdir: None,
                control: None,
                startup: None,
                code: "worker_observation_unavailable".to_string(),
                severity: HostDiagnosticSeverity::Info,
                message:
                    "This response uses the saved Backend registry; the Runtime was not queried."
                        .to_string(),
            }];
            return Ok(browser_created_worker_response(
                &workspace,
                &key,
                worker,
                Vec::new(),
            ));
        }
        let native = self.native.as_ref().ok_or_else(|| {
            Error::WorkspacePermissionDenied(
                "Worker creation requires the selected Workspace Runtime".into(),
            )
        })?;
        if workspace != native.binding.workspace_id
            || request.runtime_id != native.binding.runtime_id
        {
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
        if !request.feature_connections.is_empty() || !request.initial_submit.is_empty() {
            return Err(Error::InvalidInput("this catalog supports only Worker creation without initial input or Feature connections".into()).into());
        }
        validate_caller_worker_singleton_key(request.singleton_key.as_deref())?;
        let mut prepared_workdirs = Vec::new();
        let (launch, dispatch) = if let Some(saved) = self
            .store
            .load_account_worker_launch(&workspace, &account, &operation.operation_id, fingerprint)
            .await?
        {
            (saved, false)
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
            let (display_name, spawn) = spawn_request(&request, &operation, &grant, &bundle)?;
            prepared_workdirs = prepare_worker_workdirs(
                &self.store,
                &native.binding,
                &native.runtime,
                &account,
                &spawn,
            )
            .await?;
            self.store
                .reserve_account_worker_launch(
                    &account,
                    &native.binding.binding_id,
                    fingerprint,
                    fingerprint,
                    fingerprint,
                    &grant,
                    &bundle,
                    request.singleton_key.as_deref(),
                    &display_name,
                    &prepared_workdirs,
                )
                .await?
        };
        if launch.binding_id != native.binding.binding_id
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
            base_url: native.base_url.clone(),
        });
        let save_failure = async |encoded: &str| {
            self.store
                .save_account_worker_launch_failure(&launch, encoded)
                .await
        };
        let matches_launch = |worker: &InternalWorkerSummary| {
            worker.worker == expected
                && worker.workspace.workspace_id.as_deref() == Some(workspace.as_str())
        };
        if dispatch {
            apply_worker_workdirs(&mut spawn, &prepared_workdirs)?;
        }
        let requested_workdirs = spawn.resolved_workdir_attachments.clone();
        let (mut worker, diagnostics) = if dispatch {
            let create = WorkerCreateBinding {
                worker_id: launch.reservation.worker_id,
                create_fingerprint: launch.reservation.create_fingerprint.clone(),
                plugin_execution: None,
            };
            let result = native.runtime.spawn_remote_worker(create, spawn).await;
            match result.worker {
                Some(worker)
                    if result.state == InternalWorkerOperationState::Accepted
                        && matches_launch(&worker) =>
                {
                    (worker, result.diagnostics)
                }
                _ => {
                    let failure = result
                        .failure
                        .unwrap_or_else(worker_startup::unknown_result);
                    // Runtime cannot attest to Backend compensation or finalization.
                    let mut observation = failure.operation().clone();
                    observation.backend_compensation = None;
                    let failure = failure.with_operation(observation);
                    return Err(worker_create_not_accepted_error(
                        request.runtime_id,
                        Some(worker_startup::persist_async(&expected, failure, save_failure).await),
                        result.diagnostics,
                    ));
                }
            }
        } else {
            let failure = launch.observed_failure();
            let pending_error = || {
                worker_create_not_accepted_error(
                    request.runtime_id.clone(),
                    Some(failure.clone().unwrap_or_else(|| {
                        worker_startup::correlate(worker_startup::unknown_result(), &expected)
                    })),
                    Vec::new(),
                )
            };
            // A saved Backend finalization failure establishes prior acceptance.
            // The lookup response alone lacks create identity and cannot establish it.
            if !failure
                .as_ref()
                .is_some_and(observed_reservation_finalize_failure)
            {
                return Err(pending_error());
            }
            let runtime = native.runtime.clone();
            let worker_id = expected.worker_id.clone();
            let lookup = tokio::task::spawn_blocking(move || runtime.worker(&worker_id))
                .await
                .map_err(|_| pending_error())?;
            match lookup.outcome {
                WorkerLookupOutcome::Found { worker } if matches_launch(&worker) => {
                    (worker, lookup.diagnostics)
                }
                _ => return Err(pending_error()),
            }
        };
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
        let completion = async {
            let observed_workdirs =
                finalize_worker_workdirs(&record, &requested_workdirs, &worker)?;
            self.store
                .complete_account_worker_launch(
                    &account,
                    &operation.operation_id,
                    fingerprint,
                    &native.binding.binding_id,
                    &record,
                    &observed_workdirs,
                    |key| browser_created_worker_response(&workspace, key, worker, diagnostics),
                )
                .await
        }
        .await;
        match completion {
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

fn observed_reservation_finalize_failure(
    failure: &runtime_api::startup::WorkerCreateFailure,
) -> bool {
    use runtime_api::startup::{CompensationOutcome, CreationAcceptance, FinalizeStage};
    let facts = failure.operation();
    facts.acceptance == CreationAcceptance::Accepted
        && facts.backend_compensation == Some(CompensationOutcome::Unknown)
        && facts
            .finalize
            .as_ref()
            .is_some_and(|f| f.stage == FinalizeStage::CreateReservation)
}

// This catalog exposes the existing account cleanup routes only for completed
// account-root launches in the isolated Runtime. No signed WorkerRemove,
// Workdir cleanup, Subject handoff or force history discard is admitted here.
struct AccountCleanup<'a> {
    lifecycle: &'a PostgresWorkerCreate,
    native: &'a VerifiedWorkerRuntime,
    account: &'a str,
    headers: HeaderMap,
    source: protocol::AuthenticatedInputSource,
}

impl PostgresWorkerCreate {
    fn account_cleanup<'a>(
        &'a self,
        context: &'a server_api::ServerRequestContext,
        workspace: &str,
        runtime: &str,
    ) -> ApiResult<AccountCleanup<'a>> {
        let native = self.native.as_ref().ok_or_else(|| {
            Error::WorkspacePermissionDenied(
                "Worker cleanup requires the selected Workspace Runtime".into(),
            )
        })?;
        if workspace != native.binding.workspace_id || runtime != native.binding.runtime_id {
            return Err(Error::WorkspacePermissionDenied(
                "Worker cleanup requires the selected Workspace Runtime".into(),
            )
            .into());
        }
        let actor = context
            .actor
            .as_ref()
            .ok_or_else(|| auth_error("auth_required", "current authentication required"))?;
        let headers = contract_request_headers(context)
            .map_err(|_| Error::InvalidInput("invalid cleanup request context".into()))?;
        Ok(AccountCleanup {
            lifecycle: self,
            native,
            account: &actor.account_id,
            headers,
            source: authenticated_browser_input_source(actor),
        })
    }

    pub(super) async fn cleanup_plan(
        &self,
        context: &server_api::ServerRequestContext,
        workspace: &str,
        runtime: &str,
    ) -> ApiResult<RuntimeCleanupPlanResponse> {
        let cleanup = self.account_cleanup(context, workspace, runtime)?;
        cleanup.authorize().await?;
        let plan = cleanup.plan().await?;
        cleanup.authorize().await?;
        Ok(plan)
    }

    pub(super) async fn cleanup_execute(
        &self,
        context: &server_api::ServerRequestContext,
        workspace: &str,
        runtime: &str,
        request: ExecuteRuntimeCleanupRequest,
    ) -> ApiResult<server_api::RuntimeCleanupExecutionResponse> {
        let cleanup = self.account_cleanup(context, workspace, runtime)?;
        let origin = WorkerOperationContext::Browser {
            headers: cleanup.headers.clone(),
            source: cleanup.source.clone(),
        };
        runtime_cleanup::execute_with(
            runtime,
            &request,
            &origin,
            || cleanup.authorize(),
            || cleanup.plan(),
            &cleanup,
            |cleanup, candidate, worker, discard, item| {
                Box::pin(cleanup.remove_worker(candidate, worker, discard, item))
            },
            |_, _, _| {
                Box::pin(async {
                    Err(Error::InvalidInput(
                        "Workdir cleanup is not connected to this catalog".into(),
                    )
                    .into())
                })
            },
        )
        .await
    }
}

impl AccountCleanup<'_> {
    async fn authorize(&self) -> ApiResult<()> {
        let bearer = crate::auth::parse_bearer(&self.headers);
        // Like account-root creation here, accept only account bearer credentials;
        // never turn a cookie or signed source into a mutation permission.
        if bearer.is_none()
            || !self
                .lifecycle
                .store
                .resolve_request_actor(bearer, None)
                .await?
                .is_some_and(|actor| actor.account_id == self.account)
        {
            return Err(Error::WorkspacePermissionDenied(
                "Worker cleanup Account credentials changed or were revoked".into(),
            )
            .into());
        }
        let binding = &self.native.binding;
        self.lifecycle
            .store
            .authorize_account_cleanup(
                &binding.workspace_id,
                self.account,
                &binding.runtime_id,
                &binding.binding_id,
            )
            .await?;
        Ok(())
    }

    async fn plan(&self) -> ApiResult<RuntimeCleanupPlanResponse> {
        let binding = &self.native.binding;
        let records = self
            .lifecycle
            .store
            .account_cleanup_workers(
                &binding.workspace_id,
                self.account,
                &binding.runtime_id,
                &binding.binding_id,
            )
            .await?;
        let runtime = self.native.runtime.clone();
        let observed = if records.is_empty() {
            None
        } else {
            Some(
                tokio::task::spawn_blocking(move || runtime.list_workers(500))
                    .await
                    .map_err(|_| Error::DbExecutorUnavailable)?,
            )
        };
        let mut workers = Vec::with_capacity(records.len());
        for (record, removal_operation_id) in records {
            let current = observed.as_ref().and_then(|view| {
                view.items.iter().find(|worker| {
                    worker.worker == record.worker
                        && worker.workspace.workspace_id.as_deref()
                            == Some(binding.workspace_id.as_str())
                })
            });
            let mut candidate = cleanup_worker_candidate(
                &record,
                current.is_some_and(|worker| worker.state == "running"),
                removal_operation_id,
                Default::default(),
            );
            if candidate.removal_operation_id.is_none()
                && current.is_none()
                && candidate.blocking_reason.is_none()
            {
                candidate.blocking_reason = Some("Worker Runtime observation unavailable".into());
            }
            workers.push(candidate);
        }
        workers.sort_by(|a, b| a.target_id.cmp(&b.target_id));
        let diagnostics = observed
            .into_iter()
            .flat_map(|view| view.diagnostics)
            .take(16)
            .map(Into::into)
            .collect();
        Ok(RuntimeCleanupPlanResponse {
            workspace_id: binding.workspace_id.clone(),
            runtime_id: binding.runtime_id.clone(),
            generated_at: now_registry_timestamp(),
            digest: cleanup_plan_digest(&workers, &[])?,
            workers,
            workdirs: Vec::new(),
            diagnostics,
        })
    }

    async fn remove_worker(
        &self,
        candidate: &CleanupWorkerCandidate,
        worker: &RuntimeWorkerRef,
        discard_unrecorded: bool,
        item: &mut server_api::RuntimeCleanupExecutionResult,
    ) -> ApiResult<()> {
        use protocol::control_failure::RuntimeControlCause as Cause;
        let control_error = |cause| Error::RuntimeControlFailed {
            runtime_id: candidate.runtime_id.clone(),
            cause,
        };
        if discard_unrecorded {
            return Err(Error::InvalidInput(
                "Unrecorded history discard is not connected to this catalog".into(),
            )
            .into());
        }
        let binding = &self.native.binding;
        let request = WorkerRemovalPlanRequest {
            workspace_id: binding.workspace_id.clone(),
            worker: worker.clone(),
            journal_erasure: None,
            reason: format!("Browser cleanup: {}", candidate.reason),
        };
        let inventory = if candidate.removal_operation_id.is_none() {
            let runtime = self.native.runtime.clone();
            let request = request.clone();
            Some(
                tokio::task::spawn_blocking(move || -> Result<_> {
                    let target = &request.worker;
                    let detail = runtime
                        .worker(&target.worker_id)
                        .into_worker(&target.runtime_id, &target.worker_id)
                        .and_then(|worker| {
                            validated_removal_worker(&request.workspace_id, target, worker)
                        })
                        .map_err(RuntimeRegistryError::into_error)?;
                    let cause = if !detail.state.eq_ignore_ascii_case("stopped") {
                        Some(Cause::RemovalNotStopped)
                    } else if detail.pinned || !detail.workdir_attachments.is_empty() {
                        Some(Cause::RemovalBlocked)
                    } else {
                        None
                    };
                    if let Some(cause) = cause {
                        return Err(Error::RuntimeControlFailed {
                            runtime_id: target.runtime_id.clone(),
                            cause,
                        });
                    }
                    runtime
                        .worker_retention_inventory(&target.worker_id)
                        .map_err(|_| Error::RuntimeControlFailed {
                            runtime_id: target.runtime_id.clone(),
                            cause: Cause::ResultUnavailable,
                        })
                })
                .await
                .map_err(|_| Error::DbExecutorUnavailable)??,
            )
        } else {
            None
        };
        if inventory.is_some() {
            if let Some(sessions) = self.native.runtime.workdir_session_recovery() {
                // This adapter cannot detach managed Workdirs. A fresh removal
                // requires no attachments (above) and no surviving owner sessions.
                sessions
                    .close_owned(&worker.runtime_id, &worker.worker_id, None)
                    .await
                    .map_err(|_| control_error(Cause::RemovalBlocked))?;
            }
        }
        self.authorize().await?;
        let (prepared, dispatch) = self
            .lifecycle
            .store
            .admit_account_worker_removal(
                self.account,
                &binding.binding_id,
                &request,
                inventory.as_ref(),
                candidate.removal_operation_id.as_deref(),
            )
            .await?;
        let runtime = self.native.runtime.clone();
        let input = prepared.runtime_request.clone();
        let receipt = tokio::task::spawn_blocking(move || {
            if dispatch {
                runtime.execute_worker_retention(input).ok()
            } else {
                runtime
                    .reconcile_completed_worker_retention(input)
                    .ok()
                    .flatten()
            }
        })
        .await
        .ok()
        .flatten()
        .ok_or_else(|| {
            // Failed transport or a missing receipt proves neither rejection nor success.
            cleanup_api_error(
                &candidate.runtime_id,
                runtime_cleanup::WORKER_REMOVAL_UNCONFIRMED,
                "Runtime retention outcome unconfirmed. Reconcile the existing operation; do not repeat deletion.",
            )
        })?;
        self.lifecycle.store.complete_account_worker_removal(self.account, &binding.binding_id, &prepared, &receipt)
            .await.map_err(|error| {
                tracing::warn!(operation_id=%prepared.plan.operation_id, %error, "Worker retention completion unconfirmed");
                cleanup_api_error(&candidate.runtime_id, runtime_cleanup::WORKER_COMMIT_UNCONFIRMED,
                    runtime_cleanup::WORKER_COMMIT_MESSAGE)
            })?;
        runtime_cleanup::worker_result(item, None);
        Ok(())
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
    let mut segments = path.split('/').skip(4);
    let workdir_route = match segments.next() {
        Some("working-directories") => true,
        Some("runtimes") => segments.nth(1) == Some("working-directories"),
        _ => false,
    };
    let actor = if workdir_route {
        match catalog_hosting_routes::catalog_actor_for_request(&routes, headers, request.method())
            .await
        {
            Ok(Some(actor)) => actor,
            Ok(None) => {
                return repository_api_rejection(
                    path,
                    StatusCode::UNAUTHORIZED,
                    "authentication required",
                );
            }
            Err(rejection) => return *rejection,
        }
    } else {
        match routes.actor(headers).await {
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
        }
    };
    let context = server_request_context(Some(actor), None, None, request_origin(headers), headers);
    request.extensions_mut().insert(context);
    next.run(request).await
}
