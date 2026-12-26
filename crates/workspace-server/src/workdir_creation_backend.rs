//! Storage and provider edges for the shared repository Workdir create flow.
use super::*;
use crate::hosts::RuntimeWorkingDirectoryResult;
#[cfg(unix)]
use crate::{hosts::WorkspaceWorkerRuntime, worker_source::PostgresCatalog};

pub(super) enum WorkdirCreation<'a> {
    Sqlite(&'a WorkspaceApi),
    #[cfg(unix)]
    Postgres(&'a PgWorkdirs),
}

type ProviderOutcome = std::result::Result<RuntimeWorkingDirectoryResult, RuntimeRegistryError>;
type Prepared = (
    WorkingDirectoryRequest,
    String,
    String,
    WorkdirCreateOperationRecord,
);

impl WorkdirCreation<'_> {
    pub(super) async fn prepare(
        &self,
        workspace: &str,
        runtime: Option<&str>,
        request: BrowserWorkingDirectoryCreateRequest,
    ) -> ApiResult<Prepared> {
        match self {
            Self::Sqlite(api) => {
                let (api, workspace, runtime) = (
                    (*api).clone(),
                    workspace.to_owned(),
                    runtime.map(str::to_owned),
                );
                api.store
                    .db_executor()
                    .run(move || {
                        prepare_workspace_workdir_create(
                            &api,
                            &workspace,
                            runtime.as_deref(),
                            request,
                        )
                    })
                    .await
            }
            #[cfg(unix)]
            Self::Postgres(pg) => pg.prepare(workspace, runtime, request).await,
        }
    }

    pub(super) async fn detail(
        &self,
        reserved: &WorkdirCreateOperationRecord,
    ) -> ApiResult<Json<BrowserWorkingDirectoryDetailResponse>> {
        match self {
            Self::Sqlite(api) => {
                let (api, reserved) = ((*api).clone(), reserved.clone());
                api.host_executors
                    .host()?
                    .run(move || {
                        working_directory_detail_for_runtime(
                            api,
                            &reserved.resolved_runtime_id,
                            &reserved.working_directory_id,
                        )
                    })
                    .await
            }
            #[cfg(unix)]
            Self::Postgres(pg) => pg
                .detail(
                    &reserved.working_directory_id,
                    Some(&reserved.resolved_runtime_id),
                )
                .await
                .map(Json),
        }
    }

    pub(super) async fn retry(
        &self,
        reserved: &WorkdirCreateOperationRecord,
        fingerprint: &str,
    ) -> ApiResult<WorkdirCreateOperationRecord> {
        match self {
            Self::Sqlite(api) => {
                let (api, reserved, fingerprint) =
                    ((*api).clone(), reserved.clone(), fingerprint.to_owned());
                Ok(api
                    .store
                    .db_executor()
                    .run(move || {
                        api.config_store.begin_failed_workdir_create_retry(
                            &reserved.workspace_id,
                            &reserved.operation_id,
                            &fingerprint,
                            &now_registry_timestamp(),
                        )
                    })
                    .await?)
            }
            #[cfg(unix)]
            Self::Postgres(pg) => Ok(pg
                .store
                .retry_workdir_create(
                    &pg.account,
                    &pg.binding,
                    reserved,
                    &now_registry_timestamp(),
                )
                .await?),
        }
    }

    pub(super) async fn connected(&self, runtime: &str) -> ApiResult<Option<bool>> {
        match self {
            Self::Sqlite(api) => {
                let (api, runtime) = ((*api).clone(), runtime.to_owned());
                api.host_executors
                    .host()?
                    .run(move || {
                        Ok(api
                            .runtime
                            .list_runtimes(usize::MAX)
                            .items
                            .into_iter()
                            .find(|entry| entry.runtime_id == runtime)
                            .map(|entry| {
                                entry.kind != "remote_http" || entry.status == "connected"
                            }))
                    })
                    .await
            }
            #[cfg(unix)]
            Self::Postgres(pg) => {
                if runtime != pg.binding.runtime_id {
                    return Ok(None);
                }
                let available = pg
                    .runtime
                    .ping_postgres()
                    .await
                    .is_ok_and(|reply| reply.runtime_id == runtime);
                Ok(Some(available))
            }
        }
    }

    pub(super) async fn materialization(
        &self,
        reserved: &WorkdirCreateOperationRecord,
        fingerprint: &str,
        mut request: WorkingDirectoryRequest,
    ) -> ApiResult<(ApiResult<()>, WorkingDirectoryRequest)> {
        match self {
            Self::Sqlite(api) => {
                let (api, reserved, fingerprint) =
                    ((*api).clone(), reserved.clone(), fingerprint.to_owned());
                api.store
                    .db_executor()
                    .run(move || {
                        let result = authorize_repository_materialization_operation(
                            &api,
                            &reserved,
                            &fingerprint,
                            &mut request,
                        );
                        Ok((result, request))
                    })
                    .await
            }
            #[cfg(unix)]
            Self::Postgres(_) => {
                if request.repository.source.kind == server_api::RepositorySourceKind::Ssh {
                    return Ok((
                        Err(settings_bad_request(
                            "working_directory_remote_repository_access_required",
                            "SSH Repository access authority is unavailable",
                        )),
                        request,
                    ));
                }
                request.materialization = Some(uncredentialed_workdir_materialization(reserved));
                Ok((Ok(()), request))
            }
        }
    }

    pub(super) async fn observe(
        &self,
        reserved: &WorkdirCreateOperationRecord,
    ) -> ApiResult<ProviderOutcome> {
        let (runtime, workdir) = (
            reserved.resolved_runtime_id.clone(),
            reserved.working_directory_id.clone(),
        );
        match self {
            Self::Sqlite(api) => {
                let api = (*api).clone();
                api.host_executors
                    .host()?
                    .run(move || Ok(api.runtime.working_directory(&runtime, &workdir)))
                    .await
            }
            #[cfg(unix)]
            Self::Postgres(pg) => Ok(Ok(pg.observe(workdir).await?)),
        }
    }

    pub(super) async fn dispatch(
        &self,
        reserved: &WorkdirCreateOperationRecord,
        request: WorkingDirectoryRequest,
    ) -> ApiResult<ProviderOutcome> {
        let runtime = reserved.resolved_runtime_id.clone();
        match self {
            Self::Sqlite(api) => {
                let api = (*api).clone();
                api.host_executors
                    .host()?
                    .run(move || Ok(api.runtime.create_working_directory(&runtime, request)))
                    .await
            }
            #[cfg(unix)]
            Self::Postgres(pg) => {
                let provider = pg.runtime.clone();
                RemoteWorkerRuntime::run_workdir_on_host(&pg.host()?, move || {
                    Ok(Ok(provider.create_working_directory(request)))
                })
                .await
            }
        }
    }

    pub(super) async fn fail(
        &self,
        reserved: &WorkdirCreateOperationRecord,
        fingerprint: &str,
        failure: &str,
        remove_registry: bool,
    ) -> Result<()> {
        match self {
            Self::Sqlite(api) => {
                fail_workdir_create_stage(api, reserved, fingerprint, failure, remove_registry)
                    .await?;
                Ok(())
            }
            #[cfg(unix)]
            Self::Postgres(pg) => {
                pg.store
                    .finish_repository_workdir_create(
                        &pg.account,
                        reserved,
                        None,
                        Some(failure),
                        remove_registry,
                        &now_registry_timestamp(),
                    )
                    .await
            }
        }
    }

    pub(super) async fn reject(
        &self,
        reserved: &WorkdirCreateOperationRecord,
        fingerprint: &str,
        diagnostics: &[RuntimeDiagnostic],
    ) -> Result<String> {
        match self {
            Self::Sqlite(api) => {
                let (api, reserved, fingerprint, diagnostics) = (
                    (*api).clone(),
                    reserved.clone(),
                    fingerprint.to_owned(),
                    diagnostics.to_vec(),
                );
                api.store
                    .db_executor()
                    .run(move || {
                        let _ = api.store.delete_workdir_registry(
                            &reserved.workspace_id,
                            &reserved.working_directory_id,
                        );
                        finish_rejected_workdir_create_operation(
                            &api.config_store,
                            &reserved.workspace_id,
                            &reserved.operation_id,
                            &fingerprint,
                            &diagnostics,
                            &now_registry_timestamp(),
                        )
                    })
                    .await
            }
            #[cfg(unix)]
            Self::Postgres(_) => {
                let (code, evidence) = project_workdir_create_rejection(diagnostics)?;
                self.fail(
                    reserved,
                    fingerprint,
                    evidence.as_deref().unwrap_or(&code),
                    true,
                )
                .await?;
                Ok(code)
            }
        }
    }

    pub(super) async fn succeed(
        &self,
        reserved: &WorkdirCreateOperationRecord,
        fingerprint: &str,
        observed: &worker_runtime::catalog::WorkingDirectorySummary,
    ) -> ApiResult<WorkingDirectorySummary> {
        let record = repository_workdir_record_from_observation(
            &reserved.workspace_id,
            &reserved.resolved_runtime_id,
            observed,
        );
        match self {
            Self::Sqlite(api) => {
                let (api, reserved, fingerprint) =
                    ((*api).clone(), reserved.clone(), fingerprint.to_owned());
                api.store
                    .db_executor()
                    .run(move || {
                        api.store.upsert_workdir_registry(&record)?;
                        api.config_store.finish_workdir_create_operation(
                            &reserved.workspace_id,
                            &reserved.operation_id,
                            &fingerprint,
                            true,
                            None,
                            &now_registry_timestamp(),
                        )?;
                        Ok(projected_workdir_summary_from_record(&api, &record)?)
                    })
                    .await
            }
            #[cfg(unix)]
            Self::Postgres(pg) => {
                pg.store
                    .finish_repository_workdir_create(
                        &pg.account,
                        reserved,
                        Some(&record),
                        None,
                        false,
                        &now_registry_timestamp(),
                    )
                    .await?;
                pg.project(&record.workdir_id).await
            }
        }
    }
}

pub(super) fn uncredentialed_workdir_materialization(
    reserved: &WorkdirCreateOperationRecord,
) -> RepositoryMaterializationContext {
    RepositoryMaterializationContext {
        workspace_id: reserved.workspace_id.clone(),
        runtime_id: reserved.resolved_runtime_id.clone(),
        operation_id: reserved.operation_id.clone(),
        config_projection_digest: reserved.config_projection_digest.clone(),
        ssh: None,
    }
}

#[cfg(unix)]
#[derive(Clone)]
pub(super) struct PgWorkdirs {
    pub(super) store: Arc<PostgresCatalog>,
    pub(super) binding: WorkspaceRuntimeBinding,
    pub(super) runtime: RemoteWorkerRuntime,
    pub(super) account: String,
    pub(super) removal_locks: WorkdirRemovalLocks,
}

#[cfg(unix)]
impl PgWorkdirs {
    pub(super) fn host(&self) -> Result<crate::db_executor::DbExecutor> {
        HostExecutors::shared().host()
    }

    pub(super) fn require_scope(&self, workspace: &str, runtime: Option<&str>) -> ApiResult<()> {
        if workspace != self.binding.workspace_id {
            return Err(Error::WorkspacePermissionDenied(
                "Workdir route requires the selected Workspace Runtime".into(),
            )
            .into());
        }
        if let Some(runtime) = runtime.filter(|r| *r != self.binding.runtime_id) {
            return Err(Error::UnknownRuntime(runtime.to_owned()).into());
        }
        Ok(())
    }

    async fn prepare(
        &self,
        workspace: &str,
        runtime: Option<&str>,
        mut request: BrowserWorkingDirectoryCreateRequest,
    ) -> ApiResult<Prepared> {
        self.require_scope(workspace, runtime)?;
        let requested_runtime = normalize_workdir_create_input(&mut request, runtime)?;
        server_api::validate_repository_key(&request.repository_key)
            .map_err(|e| Error::InvalidInput(format!("invalid Repository key: {e}")))?;
        let repository = configured_repository_from_record(
            self.store
                .workdir_repository_by_key(workspace, &self.account, &request.repository_key)
                .await?,
        )?;
        let mut provider_request = working_directory_request_for_browser(&repository, &request)?;
        let op = workdir_create_operation_id(&request)?;
        let existing = self
            .store
            .load_workdir_create(workspace, &self.account, &op)
            .await?;
        let fingerprint = bind_workdir_create_input(
            &request,
            requested_runtime.as_deref(),
            existing.as_ref(),
            &mut provider_request,
        )?;
        let reserved = match existing {
            Some(saved) => saved,
            None => {
                let (_, config) = self
                    .store
                    .read_account_worker_launch_config(workspace, &self.account)
                    .await?;
                let owned = workspace.to_owned();
                let projection = self
                    .host()?
                    .run(move || {
                        crate::runtime_settings::project_runtime_from_workspace_config(
                            &owned, &config,
                        )
                    })
                    .await?;
                let intent = pending_workdir_create(
                    workspace,
                    &op,
                    &fingerprint,
                    &request.repository_key,
                    requested_runtime,
                    projection,
                    &provider_request,
                )?;
                self.store
                    .reserve_workdir_create(&self.account, &self.binding, &intent)
                    .await?
            }
        };
        Ok((provider_request, op, fingerprint, reserved))
    }

    async fn observe(&self, id: String) -> ApiResult<RuntimeWorkingDirectoryResult> {
        crate::store::validate_identifier("working_directory_id", &id)?;
        let runtime = self.runtime.clone();
        RemoteWorkerRuntime::run_workdir_on_host(&self.host()?, move || {
            Ok(runtime.working_directory(&id))
        })
        .await
    }

    async fn project(&self, id: &str) -> ApiResult<WorkingDirectorySummary> {
        let entry = self
            .store
            .repository_workdir_projection(&self.binding.workspace_id, &self.account, id)
            .await?
            .ok_or_else(|| workdir_missing(id))?;
        Ok(project_entry(&entry))
    }

    pub(super) async fn detail(
        &self,
        id: &str,
        expected_runtime: Option<&str>,
    ) -> ApiResult<BrowserWorkingDirectoryDetailResponse> {
        let workspace = self.binding.workspace_id.as_str();
        let record = self
            .store
            .get_repository_workdir(workspace, &self.account, id)
            .await?
            .ok_or_else(|| workdir_missing(id))?;
        if let crate::store::WorkdirRegistrySource::ExternalGrant { .. } = &record.source {
            // External Workdirs have no Runtime inventory entry to observe:
            // the Workspace detail is the saved grant projection with
            // runtime_id omitted (mirrors scoped_working_directory_detail).
            // Runtime-scoped detail never selects them.
            if expected_runtime.is_some() {
                return Err(Error::WorkspacePermissionDenied(
                    "Workdir does not belong to the requested Runtime".into(),
                )
                .into());
            }
            let entry = self
                .store
                .workspace_workdir_projection(workspace, &self.account, id)
                .await?
                .ok_or_else(|| workdir_missing(id))?;
            let Some(item) = project_workspace_entry(&entry) else {
                // A None summary here is exactly a legacy non-hierarchical
                // combination; reuse the canonical error for it.
                return Err(super::external_workdir_permissions("command_only")
                    .unwrap_err()
                    .into());
            };
            return Ok(BrowserWorkingDirectoryDetailResponse {
                workspace_id: workspace.to_owned(),
                runtime_id: None,
                item: item.into(),
                diagnostics: Vec::new(),
            });
        }
        let runtime = record
            .source
            .runtime_id()
            .ok_or_else(|| workdir_missing(id))?;
        if expected_runtime.is_some_and(|r| r != runtime) || runtime != self.binding.runtime_id {
            return Err(Error::WorkspacePermissionDenied(
                "Workdir does not belong to the requested Runtime".into(),
            )
            .into());
        }
        let result = self.observe(id.to_owned()).await?;
        let observed = project_runtime_workdir_lookup(record.clone(), Some(&result));
        self.store
            .refresh_repository_workdir(&self.account, &record, &observed)
            .await?;
        if expected_runtime.is_some() {
            self.store
                .require_selected_workdir_runtime(&self.account, &self.binding)
                .await?;
        }
        Ok(BrowserWorkingDirectoryDetailResponse {
            workspace_id: workspace.to_owned(),
            runtime_id: Some(runtime.to_owned()),
            item: self.project(id).await?.into(),
            diagnostics: workdir_management_diagnostics(result.diagnostics),
        })
    }

    pub(super) async fn list(
        &self,
        expected_runtime: Option<&str>,
    ) -> ApiResult<BrowserWorkingDirectoryListResponse> {
        let workspace = self.binding.workspace_id.as_str();
        self.store
            .require_workdir_access(workspace, &self.account)
            .await?;
        let runtime = self.runtime.clone();
        let result = RemoteWorkerRuntime::run_workdir_on_host(&self.host()?, move || {
            Ok::<_, Error>(runtime.list_working_directories())
        })
        .await?;
        let mut observed_ids = std::collections::BTreeSet::new();
        // For listed Workdirs, the refresh fence starts at the registry read
        // below, not before fetching the Runtime list. It does not establish
        // freshness relative to other observations made during that fetch.
        for status in result.items {
            let id = &status.summary.working_directory_id;
            if let Some(existing) = self
                .store
                .get_repository_workdir(workspace, &self.account, id)
                .await?
            {
                if existing.source.runtime_id() != Some(self.binding.runtime_id.as_str()) {
                    continue;
                }
                observed_ids.insert(id.clone());
                let observed = project_runtime_workdir_observation(
                    existing.clone(),
                    Some(&status.summary),
                    &[],
                );
                self.store
                    .refresh_repository_workdir(&self.account, &existing, &observed)
                    .await?;
            }
        }
        // An omitted listing entry is not evidence of absence. Match SQLite's
        // bounded detail checks and retain the distinction between absence and
        // unavailable observations for existing registrations.
        for entry in self
            .store
            .list_repository_workdirs(workspace, &self.account, WORKDIR_OBSERVATION_LIMIT as i64)
            .await?
        {
            let existing = entry.record;
            if existing.source.runtime_id() != Some(self.binding.runtime_id.as_str())
                || observed_ids.contains(&existing.workdir_id)
            {
                continue;
            }
            let detail = self.observe(existing.workdir_id.clone()).await?;
            let observed = project_runtime_workdir_lookup(existing.clone(), Some(&detail));
            self.store
                .refresh_repository_workdir(&self.account, &existing, &observed)
                .await?;
        }
        // Runtime-scoped inventory stays Repository-only: applying its
        // runtime filter after a shared LIMIT would let External rows
        // (RFC3339 updated_at sorts after epoch-millis strings) crowd out
        // every Repository entry. The Workspace inventory uses the wider
        // projection and carries legacy-grant diagnostics.
        let (entries, legacy_diagnostics) = if expected_runtime.is_some() {
            (
                self.store
                    .list_repository_workdirs(workspace, &self.account, 200)
                    .await?,
                Vec::new(),
            )
        } else {
            let entries = self
                .store
                .list_workspace_workdirs(workspace, &self.account, 200)
                .await?;
            let (_, legacy) = workspace_inventory_projection(&entries);
            (entries, legacy)
        };
        let items = entries
            .iter()
            .filter(|e| expected_runtime.is_none_or(|r| e.record.source.runtime_id() == Some(r)))
            .filter_map(|e| project_workspace_entry(e).map(Into::into))
            .collect();
        let mut diagnostics = workdir_inventory_diagnostics(
            result
                .diagnostics
                .into_iter()
                .map(WorkdirInventoryDiagnostic::Runtime)
                .collect(),
        );
        diagnostics.extend(legacy_diagnostics);
        if expected_runtime.is_some() {
            self.store
                .require_selected_workdir_runtime(&self.account, &self.binding)
                .await?;
        }
        Ok(BrowserWorkingDirectoryListResponse {
            workspace_id: workspace.to_owned(),
            items,
            diagnostics,
        })
    }
}

#[cfg(unix)]
pub(super) fn project_entry(entry: &crate::store::WorkdirCatalogEntry) -> WorkingDirectorySummary {
    let mut summary = workdir_summary_from_record(
        &entry.record,
        entry.repository_key.as_deref(),
        entry.external_grant_permissions,
    );
    summary.occupied_by = entry.occupied_by.clone();
    summary
}

/// Project one Workspace-inventory entry, or skip a legacy External grant whose
/// non-hierarchical permissions have no summary (mirrors the SQLite worker
/// catalog filter). Repository entries are always projected.
#[cfg(unix)]
pub(super) fn project_workspace_entry(
    entry: &crate::store::WorkdirCatalogEntry,
) -> Option<WorkingDirectorySummary> {
    if matches!(
        entry.record.source,
        crate::store::WorkdirRegistrySource::ExternalGrant { .. }
    ) && entry.external_grant_permissions.is_none()
    {
        return None;
    }
    Some(project_entry(entry))
}

/// Project a Workspace inventory and convert every skipped legacy External
/// grant into its `external_workdir_legacy_permissions` diagnostic, matching
/// the SQLite Workspace HTTP contract.
#[cfg(unix)]
pub(super) fn workspace_inventory_projection(
    entries: &[crate::store::WorkdirCatalogEntry],
) -> (
    Vec<server_api::WorkingDirectorySummary>,
    Vec<server_api::WorkingDirectoryManagementDiagnostic>,
) {
    let mut items = Vec::new();
    let mut legacy = Vec::new();
    for entry in entries {
        match project_workspace_entry(entry) {
            Some(summary) => items.push(summary.into()),
            None => {
                if let crate::store::WorkdirRegistrySource::ExternalGrant { grant_id } =
                    &entry.record.source
                {
                    legacy.push(WorkdirInventoryDiagnostic::LegacyExternalGrantPermissions(
                        crate::workdir_inventory_failure::LegacyExternalGrantPermissions {
                            workdir_id: entry.record.workdir_id.clone(),
                            grant_id: grant_id.clone(),
                        },
                    ));
                }
            }
        }
    }
    (items, workdir_inventory_diagnostics(legacy))
}

#[cfg(unix)]
pub(super) fn workdir_missing(id: &str) -> Error {
    Error::RuntimeOperationFailed {
        runtime_id: "workspace-backend".into(),
        code: "working_directory_not_found".into(),
        message: format!("Unknown Workdir `{id}`"),
    }
}
