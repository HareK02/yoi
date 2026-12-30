//! Isolated PostgreSQL storage adapter for ordinary account Worker creation.

use super::*;
use crate::{
    hosts::{WorkerLookupOutcome, WorkspaceWorkerRuntime},
    retention::WorkerRemovalPlanRequest,
    worker_source::{
        AccountWorkerFinalization, AccountWorkerLaunch, PostgresCatalog,
        VerifiedRuntimeRequestSource,
    },
};
use catalog_hosting_routes::WorkspaceCatalogRoutes;
use catalog_workdir_worker::{
    apply_worker_workdirs, finalize_worker_workdirs, prepare_worker_workdirs,
};
use server_api::authorization::{
    CoreWorkerExecutionGrant, CoreWorkerGrantSource, PermissionReferenceEncoding,
};
use server_api::launch_policy::WorkerCreationAuthorization;

#[derive(Clone)]
pub(super) struct VerifiedWorkerRuntime {
    pub(super) binding: WorkspaceRuntimeBinding,
    pub(super) runtime: RemoteWorkerRuntime,
    pub(super) base_url: String,
}

pub(super) struct PostgresWorkerCreate {
    store: Arc<PostgresCatalog>,
    native: Option<VerifiedWorkerRuntime>,
    external: Option<Arc<external_sharing::PostgresExternalSharing>>,
    workdir_removal_locks: WorkdirRemovalLocks,
    observation_ready: Option<super::catalog_startup::WorkerObservationStatus>,
    pub(super) job_owners: Arc<super::catalog_backend_job::JobOwners>,
    prompt_cache: crate::prompt_settings::WorkspacePromptProjectionCache,
}

#[derive(Clone, Copy)]
enum CreationSource<'a> {
    Account(&'a str),
    Subject(&'a VerifiedRuntimeRequestSource),
}

impl PostgresWorkerCreate {
    pub(super) fn with_external_sharing(
        mut self,
        external: Arc<external_sharing::PostgresExternalSharing>,
    ) -> Self {
        self.external = Some(external);
        self
    }

    pub(super) fn restore_router(self: Arc<Self>, routes: WorkspaceCatalogRoutes) -> Router {
        if self.native.is_none() {
            return Router::new();
        }
        let service = Arc::new(ServerApiContractService::PostgresWorkerCreate(self));
        server_api::server_api_axum::runtime_worker_restore(service.clone())
            .merge(server_api::server_api_axum::runtime_worker_restore_alias(
                service,
            ))
            .route_layer(middleware::from_fn_with_state(
                routes,
                catalog_worker_restore::account_context,
            ))
    }

    pub(super) async fn restore(
        &self,
        context: server_api::ServerRequestContext,
        workspace: Option<&str>,
        runtime: &str,
        worker: &str,
        request: server_api::WorkerRestoreRequest,
    ) -> ApiResult<server_api::WorkerRestoreResponse> {
        let native = self
            .native
            .clone()
            .ok_or_else(|| Error::UnknownRuntime(runtime.to_owned()))?;
        catalog_worker_restore::PostgresWorkerRestore::new(self.store.clone(), native)
            .restore(context, workspace, runtime, worker, request)
            .await
    }

    pub(super) fn router(self: Arc<Self>, routes: WorkspaceCatalogRoutes) -> Router {
        let service = Arc::new(ServerApiContractService::PostgresWorkerCreate(self));
        server_api::server_api_axum::workspace_worker_create(service.clone())
            .merge(server_api::server_api_axum::workspace_worker_list(
                service.clone(),
            ))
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

    pub(super) async fn record_journal(
        self: &Arc<Self>,
        workspace: String,
        source: VerifiedRuntimeRequestSource,
    ) -> Result<subjektiv::journal::transport::JournalRecordingResponse> {
        use subjektiv::journal::transport::JournalRecordingResponse;
        let native = self
            .native
            .as_ref()
            .filter(|native| {
                native.binding.workspace_id == workspace
                    && native.binding.runtime_id == source.runtime_id
                    && native.binding.binding_id == source.authentication_binding_id
            })
            .ok_or_else(|| {
                Error::WorkspacePermissionDenied("Current Journal source Runtime required".into())
            })?;
        let parents = self
            .store
            .capture_journal_parents(workspace.clone(), source, native.runtime.clone())
            .await?;
        let accepted = !parents.is_empty();
        // Durable acceptance precedes any submission. Advancing no-source replays
        // may claim only a Reserved child, never a Dispatching/Dispatched one.
        let create = self.clone();
        tokio::spawn(async move {
            if create.advance_journal_parents(&workspace).await.is_err() {
                tracing::warn!(workspace, "Journal parent continuation remains held");
            }
        });
        Ok(if accepted {
            JournalRecordingResponse::Accepted
        } else {
            JournalRecordingResponse::NoNewSources
        })
    }

    pub(super) async fn advance_journal_parents(&self, workspace: &str) -> Result<()> {
        let Some(native) = self
            .native
            .as_ref()
            .filter(|native| native.binding.workspace_id == workspace)
        else {
            return Ok(());
        };
        if !self.store.job_host_storage_available() {
            return Ok(());
        }
        let path = self.store.job_host_storage(workspace)?;
        let mut after: Option<String> = None;
        loop {
            let parents = self
                .store
                .pending_journal_parents(workspace, after.as_deref())
                .await?;
            for parent in &parents {
                let run = async {
                    if let Some(child) = self
                        .store
                        .advance_recording_parent(workspace.into(), parent.clone())
                        .await?
                    {
                        super::catalog_backend_job::dispatch_native(
                            &self.store,
                            native,
                            &self.job_owners,
                            &path,
                            &self.prompt_cache,
                            super::catalog_backend_job::JobDispatch::Journal(&self.store, child),
                        )
                        .await?;
                    }
                    Ok::<(), Error>(())
                }
                .await;
                if run.is_err() {
                    tracing::warn!(
                        workspace,
                        parent,
                        "Journal continuation held without replay"
                    );
                }
            }
            if parents.len() < 100 {
                return Ok(());
            }
            after = parents.into_iter().last();
        }
    }

    pub(super) async fn advance_unsent_memory_jobs(&self, workspace: &str) -> Result<()> {
        use super::catalog_backend_job::{JobDispatch, dispatch_native};
        let Some(native) = self
            .native
            .as_ref()
            .filter(|native| native.binding.workspace_id == workspace)
        else {
            return Ok(());
        };
        if !self.store.job_host_storage_available() {
            return Ok(());
        }
        let path = self.store.job_host_storage(workspace)?;
        let mut after: Option<String> = None;
        loop {
            let ids = self
                .store
                .next_unsent_memory_jobs(workspace, after.as_deref())
                .await?;
            for id in &ids {
                let advanced = async {
                    let now = Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true);
                    if let Some((reserved, origin)) = self
                        .store
                        .read_unsent_memory_job(workspace, id, &now)
                        .await?
                    {
                        dispatch_native(
                            &self.store,
                            native,
                            &self.job_owners,
                            &path,
                            &self.prompt_cache,
                            JobDispatch::ReservedMemory(reserved, &origin),
                        )
                        .await?;
                    }
                    Ok::<(), Error>(())
                }
                .await;
                if advanced.is_err() {
                    tracing::debug!(
                        workspace,
                        job_id = id,
                        "Memory reservation could not advance"
                    );
                }
            }
            if ids.len() < 100 {
                return Ok(());
            }
            after = ids.into_iter().last();
        }
    }

    pub(super) async fn consolidate_memory(
        &self,
        workspace: String,
        source: VerifiedRuntimeRequestSource,
        force: bool,
    ) -> Result<server_api::MemoryConsolidationResponse> {
        use crate::backend_job::MemoryJobAction;
        let native = self
            .native
            .as_ref()
            .filter(|native| native.binding.workspace_id == workspace)
            .ok_or_else(|| {
                Error::Config("Selected Workspace Runtime required for Memory Job".into())
            })?;
        let plan = self
            .store
            .prepare_memory_job(workspace.clone(), source, force)
            .await?;
        let response = match plan.action {
            MemoryJobAction::Skip { status, summary } => MemoryConsolidationOutput {
                status: status.into(),
                summary,
                candidate_count: plan.candidate_count,
                total_bytes: plan.total_bytes,
            },
            MemoryJobAction::Dispatch { origin, request } => {
                let batch_len = request
                    .grants
                    .subjektiv_consolidation
                    .as_ref()
                    .map_or(0, |g| g.candidate_ids.len());
                let path = self.store.job_host_storage(&workspace)?;
                // Transfer ownership past cancellation of the HTTP waiter. A
                // lost response cannot grant another dispatch for this subject.
                let job_owners = self.job_owners.clone();
                let store = self.store.clone();
                let native = native.clone();
                let cache = self.prompt_cache.clone();
                let reserved = tokio::spawn(async move {
                    super::catalog_backend_job::dispatch_native(
                        &store,
                        &native,
                        &job_owners,
                        &path,
                        &cache,
                        super::catalog_backend_job::JobDispatch::NewMemory(&request, &origin),
                    )
                    .await
                })
                .await
                .map_err(|_| Error::DbOperationOutcomeUnknown)??;
                super::subjektiv_job::consolidation_started(
                    reserved,
                    batch_len,
                    plan.candidate_count,
                    plan.total_bytes,
                )
            }
        };
        Ok(server_api::MemoryConsolidationResponse {
            status: response.status,
            summary: response.summary,
            candidate_count: response.candidate_count,
            total_bytes: response.total_bytes,
        })
    }

    /// Read-only Workspace Workdir inventory for the detached (no Runtime
    /// selected) catalog. Account authentication and Workspace permission
    /// checks are the same `account_context` layer as the full router, but no
    /// Runtime operation, Worker creation or mutation route is enabled.
    pub(super) fn workspace_workdir_list_router(
        self: Arc<Self>,
        routes: WorkspaceCatalogRoutes,
    ) -> Router {
        let service = Arc::new(ServerApiContractService::PostgresWorkerCreate(self));
        server_api::server_api_axum::workspace_workdir_list(service.clone())
            .merge(server_api::server_api_axum::workspace_workdir_cleanup(
                service,
            ))
            .route_layer(middleware::from_fn_with_state(routes, account_context))
    }

    pub(super) async fn replay_detached_workdir_removal(
        &self,
        context: &server_api::ServerRequestContext,
        workspace: &str,
        id: &str,
        request: &WorkingDirectoryRemovalRequest,
    ) -> ApiResult<Option<WorkingDirectoryRemovalResponse>> {
        if self.native.is_some() {
            return Ok(None);
        }
        let actor = context
            .actor
            .as_ref()
            .ok_or_else(|| auth_error("auth_required", "current authentication required"))?;
        let reason = validate_workdir_removal_reason(&request.reason)?;
        let receipt = self
            .store
            .replay_imported_workdir_removal(
                workspace,
                &actor.account_id,
                id,
                reason,
                &request.operation_id,
                request.discard_partial,
            )
            .await?;
        Ok(Some(workdir_removal_response(&receipt)))
    }

    pub(super) async fn list_workspace_workers(
        &self,
        context: server_api::ServerRequestContext,
        workspace: &str,
    ) -> ApiResult<server_api::WorkerListResponse> {
        const LIMIT: usize = 200;
        if let Some(native) = &self.native
            && let Ok(cleanup) =
                self.account_cleanup(&context, workspace, &native.binding.runtime_id)
            && let Err(error) = cleanup.reconcile_absent_workers().await
        {
            tracing::warn!(%workspace, ?error, "Worker removal refresh unavailable");
        }
        let actor = context
            .actor
            .ok_or_else(|| auth_error("auth_required", "current authentication required"))?;
        let freshness = self
            .observation_ready
            .as_ref()
            .and_then(|ready| ready.borrow().clone());
        let current = || freshness.as_ref().is_some_and(|lease| lease.is_current());
        let selected = self
            .native
            .as_ref()
            .filter(|_| current())
            .map(|native| &native.binding);
        let projections = self
            .store
            .list_worker_observations(workspace, &actor.account_id, selected, LIMIT as i64)
            .await?;
        let items = projections
            .into_iter()
            .map(|mut projection| {
                // The transport can drop while the catalog read is in flight.
                if !current()
                    && let Some(observation) = projection.observation.as_mut()
                {
                    observation.availability =
                        protocol::subscription::SubscriptionWorkerAvailability::Unavailable;
                }
                let summary = worker_summary_from_projection(&projection)
                    .unwrap_or_else(|| worker_summary_from_registry(&projection.registry));
                let key = projection
                    .resource_key
                    .ok_or_else(|| Error::Store("Workspace Worker has no resource key".into()))?;
                // Workdir inventory and controls retain their own authorized paths.
                Ok(workspace_worker_summary(summary, key, Vec::new()))
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(server_api::WorkerListResponse {
            workspace_id: workspace.to_owned(),
            limit: LIMIT,
            items,
            source: "backend_worker_registry_projection".into(),
            diagnostics: Vec::new(),
        })
    }

    pub(super) fn start_worker_observations(
        &mut self,
        source: RemoteRuntimeConfig,
    ) -> Result<super::catalog_startup::WorkerObservationTask> {
        let native = self
            .native
            .as_ref()
            .ok_or_else(|| Error::Config("Worker observation Runtime was not verified".into()))?;
        let (task, ready) = super::catalog_startup::WorkerObservationTask::start(
            self.store.clone(),
            native.binding.clone(),
            source,
        )?;
        self.observation_ready = Some(ready);
        Ok(task)
    }

    pub(super) async fn list_workspace_workdirs(
        &self,
        context: server_api::ServerRequestContext,
        workspace: &str,
    ) -> ApiResult<BrowserWorkingDirectoryListResponse> {
        if self.native.is_some() {
            return self
                .workdirs(context, workspace, None)
                .await?
                .list(None)
                .await;
        }
        let actor = context
            .actor
            .ok_or_else(|| auth_error("auth_required", "current authentication required"))?;
        // Like SQLite's Workspace inventory, return the saved projection when
        // there is no Runtime to observe. Do not select an archived binding or
        // use this path for a Runtime-scoped read, a session or a mutation.
        let entries = self
            .store
            .list_workspace_workdirs(workspace, &actor.account_id, 200)
            .await?;
        let (items, diagnostics) =
            workdir_creation_backend::workspace_inventory_projection(&entries);
        Ok(BrowserWorkingDirectoryListResponse {
            workspace_id: workspace.to_owned(),
            items,
            diagnostics,
        })
    }

    pub(super) async fn workdirs(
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
        if runtime.is_some() {
            self.store
                .require_selected_workdir_runtime(&project.account, &project.binding)
                .await?;
        }
        Ok(project)
    }

    pub(super) fn new(store: Arc<PostgresCatalog>, native: Option<VerifiedWorkerRuntime>) -> Self {
        Self {
            store,
            native,
            external: None,
            workdir_removal_locks: Default::default(),
            observation_ready: None,
            job_owners: Default::default(),
            prompt_cache: Default::default(),
        }
    }

    /// Observe the exact signed source in the selected Runtime before a catalog
    /// effect. This is not authority: the effect must still recheck the binding,
    /// registration and grants under its publication fence.
    pub(super) async fn observe_runtime_worker(
        &self,
        workspace: &str,
        source: &VerifiedRuntimeRequestSource,
    ) -> Result<()> {
        let denied = || Error::WorkspacePermissionDenied("current Runtime Worker required".into());
        let native = self
            .native
            .as_ref()
            .filter(|native| {
                native.binding.workspace_id == workspace
                    && native.binding.runtime_id == source.runtime_id
                    && native.binding.binding_id == source.authentication_binding_id
            })
            .ok_or_else(denied)?;
        let caller = RuntimeWorkerRef::new(
            &source.runtime_id,
            source.worker_id.as_deref().ok_or_else(denied)?,
        );
        let worker_id = caller.worker_id.clone();
        let runtime = native.runtime.clone();
        let lookup = tokio::task::spawn_blocking(move || runtime.worker(&worker_id))
            .await
            .map_err(|_| Error::DbExecutorUnavailable)?;
        match lookup.outcome {
            WorkerLookupOutcome::Found { worker }
                if worker.worker == caller
                    && worker.workspace.workspace_id.as_deref() == Some(workspace) =>
            {
                Ok(())
            }
            WorkerLookupOutcome::Found { .. } | WorkerLookupOutcome::Missing => Err(denied()),
            WorkerLookupOutcome::Failed { .. } => Err(Error::DbExecutorUnavailable),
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
            .load_account_worker_launch(
                &workspace,
                &account,
                &operation.operation_id,
                fingerprint,
                &native.binding.binding_id,
            )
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
                self.external.as_deref(),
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
        self.finish_launch(
            native,
            workspace,
            CreationSource::Account(&account),
            request,
            operation,
            launch,
            dispatch,
            prepared_workdirs,
        )
        .await
    }

    pub(super) async fn create_subject_assignment(
        &self,
        workspace: String,
        source: VerifiedRuntimeRequestSource,
        request: CreateWorkspaceWorkerRequest,
    ) -> ApiResult<BrowserCreateWorkerResponse> {
        let denied = || {
            Error::WorkspacePermissionDenied(
                "Worker creation requires the selected Workspace Runtime".into(),
            )
        };
        let native = self
            .native
            .as_ref()
            .filter(|native| {
                native.binding.workspace_id == workspace
                    && native.binding.runtime_id == request.runtime_id
                    && native.binding.runtime_id == source.runtime_id
            })
            .ok_or_else(denied)?;
        let caller = RuntimeWorkerRef::new(
            &source.runtime_id,
            source.worker_id.as_deref().ok_or_else(denied)?,
        );
        let (public_operation, operation) = worker_control_creation_operation(&caller, &request)?;
        let WorkerCreationAuthorization::Assignment { assignment } = &request.authorization else {
            return Err(Error::WorkspacePermissionDenied(
                "This catalog supports only Subject assignment launches".into(),
            )
            .into());
        };
        if !request.feature_connections.is_empty()
            || !request.initial_submit.is_empty()
            || !request.workdir_attachments.is_empty()
        {
            return Err(Error::InvalidInput("this catalog supports only Subject assignment launches without initial input, Workdir or Feature connections".into()).into());
        }
        validate_caller_worker_singleton_key(request.singleton_key.as_deref())?;
        // Preserve the existing check of the live signed caller, in addition to
        // the store's write-time check of reservation, binding and lineage.
        let runtime = native.runtime.clone();
        let expected = caller.clone();
        let observed = tokio::task::spawn_blocking(move || runtime.worker(&expected.worker_id))
            .await
            .map_err(|_| Error::DbExecutorUnavailable)?;
        if !matches!(observed.outcome, WorkerLookupOutcome::Found { worker }
            if worker.worker == caller && worker.workspace.workspace_id.as_deref() == Some(&workspace))
        {
            return Err(denied().into());
        }
        let mode = CreationSource::Subject(&source);
        let fingerprint = &operation.input_fingerprint;
        let (launch, dispatch) = if let Some(saved) = self
            .load_launch(mode, &workspace, &operation, &native.binding.binding_id)
            .await?
        {
            (saved, false)
        } else {
            let (created_at, config) = self
                .store
                .read_subject_worker_launch_config(&workspace, &source)
                .await?;
            let w = workspace.clone();
            let selected = request.profile.clone();
            let prompt_cache = self.prompt_cache.clone();
            let (profile, selector, bundle) =
                tokio::task::spawn_blocking(move || -> ApiResult<_> {
                    crate::config_source::validate_current_evaluation(
                        &config,
                        builtin_workspace_config_schema_registry().compose()?,
                    )?;
                    let projection = core_worker_creation::project_new_creation_profile(
                        &w,
                        &created_at,
                        &config,
                        &prompt_cache,
                        selected,
                        false,
                    )?;
                    let manifest =
                        crate::profile_settings::resolve_profile_manifest_from_config_bundle(
                            &projection.2,
                            &projection.0,
                        )?;
                    if !manifest.plugins.selections.is_empty() {
                        return Err(Error::InvalidInput(
                            "Plugin-backed Worker launches are not connected to this catalog"
                                .into(),
                        )
                        .into());
                    }
                    Ok(projection)
                })
                .await
                .map_err(|_| Error::DbExecutorUnavailable)??;
            let (display_name, _) = prepare_browser_worker_spawn(
                request.display_name.clone(),
                request.singleton_key.clone(),
                selector,
                Vec::new(),
                Vec::new(),
                Default::default(),
                request.authorization.clone(),
                None,
                None,
                None,
                Default::default(),
            )?;
            self.store
                .reserve_subject_worker_launch(
                    &workspace,
                    &source,
                    &request.runtime_id,
                    &native.binding.binding_id,
                    &operation.operation_id,
                    fingerprint,
                    fingerprint,
                    fingerprint,
                    &profile,
                    assignment.as_ref(),
                    &bundle,
                    request.singleton_key.as_deref(),
                    &display_name,
                )
                .await?
        };
        let response = self
            .finish_launch(
                native,
                workspace.clone(),
                mode,
                request,
                operation.clone(),
                launch,
                dispatch,
                Vec::new(),
            )
            .await?;
        self.store
            .persist_subject_spawn_control(
                &workspace,
                &source,
                &operation,
                &public_operation,
                &native.binding.binding_id,
                &RuntimeWorkerRef::new(&response.runtime_id, &response.worker_id),
            )
            .await?;
        Ok(response)
    }

    async fn load_launch(
        &self,
        source: CreationSource<'_>,
        workspace: &str,
        operation: &WorkerControlOperation,
        binding: &str,
    ) -> Result<Option<AccountWorkerLaunch>> {
        let WorkerControlOperation {
            operation_id,
            input_fingerprint,
        } = operation;
        match source {
            CreationSource::Account(account) => {
                self.store
                    .load_account_worker_launch(
                        workspace,
                        account,
                        operation_id,
                        input_fingerprint,
                        binding,
                    )
                    .await
            }
            CreationSource::Subject(signed) => {
                self.store
                    .load_subject_worker_launch(
                        workspace,
                        signed,
                        operation_id,
                        input_fingerprint,
                        binding,
                    )
                    .await
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn finish_launch(
        &self,
        native: &VerifiedWorkerRuntime,
        workspace: String,
        source: CreationSource<'_>,
        request: CreateWorkspaceWorkerRequest,
        operation: WorkerControlOperation,
        launch: AccountWorkerLaunch,
        dispatch: bool,
        prepared_workdirs: Vec<catalog_workdir_worker::PreparedWorkerWorkdir>,
    ) -> ApiResult<BrowserCreateWorkerResponse> {
        let fingerprint = &operation.input_fingerprint;
        if launch.grant.runtime_id != request.runtime_id {
            return Err(Error::RepositoryConflict(
                "Worker creation belongs to a different Runtime binding".into(),
            )
            .into());
        }
        if launch.completed.is_some() {
            let worker = RuntimeWorkerRef::new(&request.runtime_id, &launch.grant.worker_id);
            return self
                .replay_completed(native, &workspace, source, &operation, &worker)
                .await;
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
        let save_failure = async |encoded: &str, terminalized| {
            self.store
                .save_account_worker_launch_failure(
                    &launch,
                    &native.binding.binding_id,
                    encoded,
                    terminalized,
                )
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
                        Some(
                            worker_startup::persist_async(&expected, failure, async |encoded| {
                                save_failure(encoded, false).await
                            })
                            .await,
                        ),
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
            if !launch.can_reconcile(&native.binding.binding_id) {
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
        let finalization = if dispatch {
            AccountWorkerFinalization::DispatchAccepted(&launch)
        } else {
            AccountWorkerFinalization::Reconcile(&launch)
        };
        let workdirs = async {
            let observations = finalize_worker_workdirs(
                &record,
                &requested_workdirs,
                &worker,
                &launch.external_startup_links,
            )?;
            if !launch.external_startup_links.is_empty() {
                let logical = requested_workdirs
                    .iter()
                    .map(|claim| {
                        let capabilities = launch
                            .external_startup_links
                            .iter()
                            .find(|link| link.alias == claim.alias.as_str())
                            .map_or(workdir::WorkdirSessionCapabilities::ALL, |link| {
                                link.capabilities
                            });
                        worker_runtime::catalog::LogicalWorkdirAttachment {
                            alias: claim.alias.clone(),
                            working_directory_id: claim.working_directory_id.clone(),
                            capabilities,
                        }
                    })
                    .collect();
                let runtime = native.runtime.clone();
                let id = expected.worker_id.clone();
                let observed = RemoteWorkerRuntime::run_workdir_on_host(
                    &HostExecutors::shared().host()?,
                    move || {
                        Ok::<_, Error>(runtime.observe_worker_workdir_attachments(&id, logical))
                    },
                )
                .await?;
                if observed.cause.is_some()
                    || observed.current_generation.is_none()
                    || observed.result != Some(runtime_api::WorkerWorkdirAttachmentsMatch::Matching)
                {
                    return Err(Error::WorkdirAttachmentConflict(
                        "Runtime has not confirmed the admitted logical startup attachments".into(),
                    ));
                }
            }
            Ok(observations)
        }
        .await;
        let completed = match source {
            CreationSource::Account(account) => {
                self.store
                    .complete_account_worker_launch(
                        account,
                        &operation.operation_id,
                        fingerprint,
                        &native.binding.binding_id,
                        &record,
                        finalization,
                        workdirs,
                    )
                    .await
            }
            CreationSource::Subject(signed) => {
                self.store
                    .complete_subject_worker_launch(
                        signed,
                        &operation.operation_id,
                        fingerprint,
                        &native.binding.binding_id,
                        &record,
                        finalization,
                        workdirs,
                    )
                    .await
            }
        };
        match completed {
            Ok(Some(key)) => Ok(browser_created_worker_response(
                &workspace,
                &key,
                worker,
                diagnostics,
            )),
            Ok(None) => {
                self.replay_completed(native, &workspace, source, &operation, &expected)
                    .await
            }
            Err(failure) => {
                // Only this in-flight dispatch has direct acceptance evidence.
                // A lost COMMIT acknowledgement is not a rollback. Never invoke
                // Runtime lifecycle controls based on it or on a later replay.
                let mut compensation_diagnostics = Vec::new();
                let mut terminalized = false;
                let mut worker_absent = false;
                if dispatch
                    && failure.write_failed_before_commit
                    && self
                        .load_launch(source, &workspace, &operation, &native.binding.binding_id)
                        .await
                        .is_ok_and(|current| {
                            current.is_some_and(|c| c.same_pending_attempt(&launch))
                        })
                {
                    // The Remote control route rechecks the exact registered
                    // endpoint for each operation, not just the Runtime name.
                    let runtime = native.runtime.clone();
                    let target = expected.clone();
                    let target_workspace = workspace.clone();
                    match tokio::task::spawn_blocking(move || {
                        compensate_pinned_worker(&runtime, &target_workspace, &target)
                    })
                    .await
                    {
                        Ok((absent, observed)) => {
                            worker_absent = absent;
                            compensation_diagnostics.extend(observed);
                        }
                        Err(_) => compensation_diagnostics.push(spawn_compensation_diagnostic(
                            "worker_spawn_compensation_runtime_delete_failed",
                            "Runtime compensation observation unavailable".into(),
                        )),
                    }
                    if worker_absent {
                        let outcome = match source {
                            CreationSource::Account(account) => {
                                self.store
                                    .terminalize_compensated_account_worker_launch(
                                        account,
                                        fingerprint,
                                        &native.binding.binding_id,
                                        &launch,
                                    )
                                    .await
                            }
                            CreationSource::Subject(signed) => {
                                self.store
                                    .terminalize_compensated_subject_worker_launch(
                                        signed,
                                        fingerprint,
                                        &native.binding.binding_id,
                                        &launch,
                                    )
                                    .await
                            }
                        };
                        match outcome {
                            Ok(()) => terminalized = true,
                            Err(_) => compensation_diagnostics.push(spawn_compensation_diagnostic(
                                "worker_spawn_compensation_create_reservation_release_failed",
                                "Could not confirm terminal Worker creation after Runtime compensation".into(),
                            )),
                        }
                    } else {
                        compensation_diagnostics.push(spawn_compensation_diagnostic(
                            "worker_spawn_compensation_create_reservation_retained",
                            "Retained Worker creation reservation because Runtime absence was not confirmed".into(),
                        ));
                    }
                }
                let stage = match failure.stage {
                    runtime_api::startup::FinalizeStage::WorkerRegistry => {
                        WorkerSpawnFinalizeStage::WorkerRegistry
                    }
                    _ => WorkerSpawnFinalizeStage::CreateReservation,
                };
                let compensation =
                    spawn_compensation_outcome(worker_absent, &compensation_diagnostics);
                let mut diagnostics = diagnostics;
                diagnostics.extend(compensation_diagnostics);
                let mut error = worker_startup::finalize_error(
                    ApiError::with_diagnostics(failure.error, diagnostics),
                    stage,
                    compensation,
                );
                if let Error::WorkerCreateFailed { failure, source } = error.error {
                    error.error = Error::WorkerCreateFailed {
                        failure: Box::new(
                            worker_startup::persist_async(&expected, *failure, async |encoded| {
                                save_failure(encoded, terminalized).await
                            })
                            .await,
                        ),
                        source,
                    };
                }
                Err(error)
            }
        }
    }
    async fn replay_completed(
        &self,
        native: &VerifiedWorkerRuntime,
        workspace: &str,
        source: CreationSource<'_>,
        operation: &WorkerControlOperation,
        worker: &RuntimeWorkerRef,
    ) -> ApiResult<BrowserCreateWorkerResponse> {
        let runtime = native.runtime.clone();
        let worker_id = worker.worker_id.clone();
        let observed = tokio::task::spawn_blocking(move || runtime.worker(&worker_id))
            .await
            .map_err(|_| Error::DbExecutorUnavailable)?;
        let observation_failed = matches!(&observed.outcome, WorkerLookupOutcome::Failed { .. });
        let observed = match observed.outcome {
            WorkerLookupOutcome::Found { worker: observed }
                if &observed.worker == worker
                    && observed.workspace.workspace_id.as_deref() == Some(workspace) =>
            {
                Some(observed)
            }
            WorkerLookupOutcome::Found { .. } => {
                return Err(Error::Store(
                    "Runtime Worker observation does not match saved allocation".into(),
                )
                .into());
            }
            _ => None,
        };
        // Runtime I/O must not run under a database transaction. Recheck current
        // membership, binding, grant and allocation (including retirement) after it.
        let completed = self
            .load_launch(source, workspace, operation, &native.binding.binding_id)
            .await?
            .and_then(|launch| launch.completed)
            .filter(|completed| &completed.record.worker == worker)
            .ok_or_else(|| {
                Error::RepositoryConflict("Completed Worker allocation changed".into())
            })?;
        let mut summary = replayed_worker_summary(&completed.record, observed);
        if observation_failed {
            // Unavailable transport is not a positive Runtime not-found observation.
            summary.diagnostics.clear();
        }
        Ok(browser_created_worker_response(
            workspace,
            &completed.resource_key,
            summary,
            Vec::new(),
        ))
    }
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
        for entry in records {
            let record = entry.record;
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
                entry.removal_operation,
                Default::default(),
            );
            if entry.legacy_removal_fence {
                candidate.blocking_reason = Some(
                    "Historical Worker removal may have had effects; a new removal is not allowed"
                        .into(),
                );
            } else if candidate.removal_operation_id.is_none()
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
        self.authorize().await?;
        let (prepared, admission) = self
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
        let dispatch = if admission.needs_freeze() {
            // The exact Runtime freeze returns a matching saved freeze or
            // freezes the same source under its Worker lifecycle lock. It does
            // not execute retention. A claimed operation never enters here.
            let runtime = self.native.runtime.clone();
            let input = prepared.runtime_request.clone();
            let expected = input.clone();
            let freeze = tokio::task::spawn_blocking(move || {
                runtime.freeze_worker_removal(input, Default::default())
            })
            .await
            .map_err(|_| Error::DbExecutorUnavailable)?;
            match freeze {
                Ok(freeze)
                    if freeze.operation_id == expected.operation_id
                        && freeze.input_fingerprint == expected.input_fingerprint
                        && freeze.workspace_id == expected.workspace_id
                        && freeze.source_runtime_id == expected.source_runtime_id
                        && freeze.worker_id == expected.worker_id
                        && freeze.recording_boundaries.is_none() => {}
                Err(ref error) if error.code == "execution_unconfirmed" => {
                    // A refusal after an earlier lost response cannot
                    // exclude a delayed freeze. Keep that exact admission.
                    if admission.is_initial_freeze() {
                        self.lifecycle
                            .store
                            .release_refused_account_worker_removal(
                                self.account,
                                &binding.binding_id,
                                &prepared,
                            )
                            .await?;
                    }
                    return Err(control_error(Cause::RemovalBlocked).into());
                }
                _ => {
                    return Err(cleanup_api_error(
                        &candidate.runtime_id,
                        runtime_cleanup::WORKER_REMOVAL_UNCONFIRMED,
                        "Runtime removal freeze outcome unconfirmed; this request did not dispatch retention.",
                    ));
                }
            }
            self.authorize().await?;
            self.lifecycle
                .store
                .claim_account_worker_retention(self.account, &binding.binding_id, &prepared)
                .await?
        } else {
            false
        };
        self.finish_removal(&prepared, dispatch).await?;
        runtime_cleanup::worker_result(item, None);
        Ok(())
    }

    async fn reconcile_absent_workers(&self) -> ApiResult<()> {
        let binding = &self.native.binding;
        let pending = self
            .lifecycle
            .store
            .unconfirmed_account_removals(
                &binding.workspace_id,
                self.account,
                &binding.runtime_id,
                &binding.binding_id,
            )
            .await?;
        if !pending.is_empty() {
            self.authorize().await?;
            for prepared in pending {
                if self.finish_removal(&prepared, false).await.is_err() {
                    tracing::warn!(operation_id=%prepared.plan.operation_id, "Worker removal remains unconfirmed");
                }
            }
        }
        Ok(())
    }

    async fn finish_removal(
        &self,
        prepared: &crate::retention::PreparedWorkerRemoval,
        dispatch: bool,
    ) -> ApiResult<()> {
        let binding = &self.native.binding;
        let worker = &prepared.plan.worker;
        let runtime = self.native.runtime.clone();
        let input = prepared.runtime_request.clone();
        let result = tokio::task::spawn_blocking(move || {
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
            cleanup_api_error(
                &worker.runtime_id,
                runtime_cleanup::WORKER_REMOVAL_UNCONFIRMED,
                "Runtime retention outcome unconfirmed. Reconcile the existing operation; do not repeat deletion.",
            )
        })?;
        let plan = &prepared.plan;
        if plan
            .check_runtime_result_binding(&binding.workspace_id, &plan.input_fingerprint, &result)
            .is_err()
            || plan.check_runtime_source_removed(&result).is_err()
            || result
                .archive
                .as_ref()
                .is_some_and(|archive| plan.check_runtime_archive_manifest(archive).is_err())
        {
            return Err(cleanup_api_error(
                &worker.runtime_id,
                runtime_cleanup::WORKER_REMOVAL_UNCONFIRMED,
                "Runtime did not return a matching terminal retention result.",
            ));
        }
        self.authorize().await?;
        if let Some(sessions) = self.native.runtime.workdir_session_recovery() {
            sessions
                .close_owned(&worker.runtime_id, &worker.worker_id, None)
                .await
                .map_err(|_| {
                    cleanup_api_error(
                        &worker.runtime_id,
                        runtime_cleanup::WORKER_COMMIT_UNCONFIRMED,
                        runtime_cleanup::WORKER_COMMIT_MESSAGE,
                    )
                })?;
        }
        self.lifecycle.store.complete_account_worker_removal(self.account, &binding.binding_id, prepared, &result)
            .await.map_err(|error| {
                tracing::warn!(operation_id=%prepared.plan.operation_id, %error, "Worker retention completion unconfirmed");
                cleanup_api_error(&worker.runtime_id, runtime_cleanup::WORKER_COMMIT_UNCONFIRMED,
                    runtime_cleanup::WORKER_COMMIT_MESSAGE)
            })?;
        Ok(())
    }
}

// Unlike the SQLite registry route, the catalog already owns the pinned
// Runtime instance. Preserve the same typed per-action lookup and reject a
// response for another Worker or Workspace rather than treating it as missing.
fn compensate_pinned_worker(
    runtime: &RemoteWorkerRuntime,
    workspace: &str,
    target: &RuntimeWorkerRef,
) -> (bool, Vec<RuntimeDiagnostic>) {
    let mismatch = || RuntimeRegistryError::RuntimeOperationFailed {
        runtime_id: target.runtime_id.clone(),
        code: "worker_compensation_identity_mismatch".into(),
        message: "Runtime compensation response did not match the Worker allocation".into(),
    };
    let check = || {
        let worker = runtime
            .worker(&target.worker_id)
            .into_worker(&target.runtime_id, &target.worker_id)?;
        if worker.worker != *target || worker.workspace.workspace_id.as_deref() != Some(workspace) {
            return Err(mismatch());
        }
        Ok(())
    };
    delete_worker_after_failed_spawn(
        target,
        |request| {
            check()?;
            Ok(runtime.cancel_worker(&target.worker_id, request))
        },
        |request| {
            check()?;
            Ok(runtime.stop_worker(&target.worker_id, request))
        },
        || {
            check()?;
            let result = runtime.delete_worker(&target.worker_id);
            if result.worker != *target {
                return Err(mismatch());
            }
            Ok(result)
        },
    )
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
    let workspace_read_or_workdir = match segments.next() {
        Some("workers") if request.method() == Method::GET => true,
        Some("working-directories") => true,
        Some("runtimes") => segments.nth(1) == Some("working-directories"),
        _ => false,
    };
    let actor = if workspace_read_or_workdir {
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

#[cfg(test)]
#[path = "worker_source/runtime_request/postgres_account_removal_tests.rs"]
mod postgres_account_removal_tests;
