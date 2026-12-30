//! Server startup for a selected catalog. Backend selection is outside this
//! lifecycle. Workspace-dependent capabilities are mounted only when their
//! storage, authorization and recovery all have the same authority.

use super::catalog_hosting_routes::{CatalogStore, WorkspaceCatalogRoutes, catalog_router};
use super::*;

impl CatalogStore {
    pub(super) async fn workspaces(&self) -> Result<Vec<WorkspaceRecord>> {
        match self {
            Self::Current(store) => {
                let store = store.clone();
                store
                    .db_executor()
                    .run(move || store.list_workspaces())
                    .await
            }
            #[cfg(unix)]
            Self::Postgres(store) => store.list_workspaces().await,
        }
    }

    async fn runtime_sources(
        &self,
        workspaces: &[WorkspaceRecord],
        sources: &mut Vec<RemoteRuntimeConfig>,
    ) -> Result<()> {
        for workspace in workspaces {
            let id = &workspace.workspace_id;
            let bindings = match self {
                Self::Current(store) => store.list_workspace_runtime_bindings(id, false).await?,
                #[cfg(unix)]
                Self::Postgres(store) => store.list_startup_bindings(id).await?,
            };
            crate::hosts::merge_workspace_runtime_bindings(sources, bindings)
                .map_err(|error| Error::Config(error.to_string()))?;
        }
        Ok(())
    }

    async fn deletions(&self) -> Result<Vec<String>> {
        match self {
            Self::Current(store) => {
                let store = store.clone();
                store
                    .db_executor()
                    .run(move || store.resumable_workspace_deletion_operation_ids())
                    .await
            }
            #[cfg(unix)]
            Self::Postgres(store) => store.resumable_workspace_deletion_operation_ids().await,
        }
    }
}

#[cfg(unix)]
async fn recover_fenced_jobs(
    catalog: &Arc<crate::worker_source::PostgresCatalog>,
    workspaces: &[WorkspaceRecord],
    runtime: Option<&catalog_worker_create::VerifiedWorkerRuntime>,
) -> Result<()> {
    for workspace in workspaces {
        catalog
            .observe_unconfirmed_job_allocations(
                &workspace.workspace_id,
                runtime.map(|native| (&native.binding, &native.runtime)),
            )
            .await?;
        catalog
            .recover_unsent_memory_job_results(&workspace.workspace_id)
            .await?;
        catalog
            .recover_unsent_journal_job_results(&workspace.workspace_id)
            .await?;
        catalog
            .recover_settleable_backend_jobs(&workspace.workspace_id)
            .await?;
    }
    Ok(())
}

#[cfg(unix)]
async fn advance_unsent_journal_jobs(
    catalog: &Arc<crate::worker_source::PostgresCatalog>,
    native: &catalog_worker_create::VerifiedWorkerRuntime,
    owners: &super::catalog_backend_job::JobOwners,
    cache: &crate::prompt_settings::WorkspacePromptProjectionCache,
) -> Result<()> {
    use super::catalog_backend_job::{JobDispatch, dispatch_native};

    if !catalog.job_host_storage_available() {
        return Ok(());
    }
    let workspace = native.binding.workspace_id.as_str();
    let mut after = None;
    loop {
        let children = catalog
            .next_unsent_journal_children(workspace, after.as_deref())
            .await?;
        for (parent, child, attempt) in &children {
            let advanced = async {
                if let Some(reserved) = catalog
                    .read_unsent_journal_child(workspace, parent, child, attempt)
                    .await?
                {
                    let path = catalog.job_host_storage(workspace)?;
                    dispatch_native(
                        catalog,
                        native,
                        owners,
                        &path,
                        cache,
                        JobDispatch::Journal(catalog, reserved),
                    )
                    .await?;
                }
                Ok::<(), Error>(())
            }
            .await;
            if advanced.is_err() {
                tracing::debug!(
                    workspace,
                    parent,
                    child,
                    "Journal reservation could not advance"
                );
            }
        }
        if children.len() < 100 {
            return Ok(());
        }
        after = children.into_iter().last().map(|(parent, _, _)| parent);
    }
}

#[cfg(all(test, unix))]
pub(crate) async fn postgres_runtime_sources(
    catalog: Arc<crate::worker_source::PostgresCatalog>,
) -> Result<Vec<RemoteRuntimeConfig>> {
    let store = CatalogStore::Postgres(catalog);
    let workspaces = store.workspaces().await?;
    let mut sources = Vec::new();
    store.runtime_sources(&workspaces, &mut sources).await?;
    Ok(sources)
}

/// The chosen persistent catalog and the capabilities ready to start on it.
/// This does not open any secondary store or substitute an empty inventory.
#[doc(hidden)]
pub struct CatalogLaunch(CatalogBackend);

enum CatalogBackend {
    Workspace {
        template: Box<ServerConfig>,
        store: Arc<dyn ControlPlaneStore>,
    },
    #[cfg(unix)]
    Postgres {
        store: Arc<crate::worker_source::PostgresCatalog>,
        signing_materials: Arc<dyn WorkspaceSigningMaterialStore>,
        runtime: PostgresRuntime,
        browser_origins: Arc<[String]>,
        job_owners: Arc<super::catalog_backend_job::JobOwners>,
    },
}

#[cfg(unix)]
enum PostgresRuntime {
    Product(Option<std::net::SocketAddr>),
    #[cfg_attr(not(feature = "postgres-catalog-validation"), allow(dead_code))]
    Validation(Option<std::net::SocketAddr>),
}

pub(super) enum CatalogServices {
    Workspace(WorkspaceServerApi),
    #[cfg(unix)]
    Postgres(Option<WorkerObservationTask>),
}

#[cfg(unix)]
pub(super) type WorkerObservationStatus =
    tokio::sync::watch::Receiver<Option<crate::runtime_subscription::ObservationFreshness>>;

#[cfg(unix)]
pub(super) struct WorkerObservationTask {
    stop: tokio::sync::oneshot::Sender<()>,
    task: tokio::task::JoinHandle<()>,
}

#[cfg(unix)]
impl WorkerObservationTask {
    pub(super) fn start(
        store: Arc<crate::worker_source::PostgresCatalog>,
        binding: WorkspaceRuntimeBinding,
        source: RemoteRuntimeConfig,
    ) -> Result<(Self, WorkerObservationStatus)> {
        use crate::runtime_subscription::RuntimeSubscriptionBroker;

        let broker = RuntimeSubscriptionBroker::new(&binding.workspace_id);
        broker.register_remote_runtime(source);
        let mut subscription = broker
            .subscribe_worker_observations(&binding.runtime_id)
            .map_err(|error| Error::Config(format!("Worker observation subscription: {error}")))?;
        let (stop, mut stopped) = tokio::sync::oneshot::channel();
        let (ready, status) = tokio::sync::watch::channel(None);
        let task = tokio::spawn(async move {
            // Only this consumer writes samples for the selected binding. Stop
            // between transactions, not by cancelling a possibly committed write.
            loop {
                let delivery = tokio::select! {
                    biased;
                    _ = &mut stopped => break,
                    delivery = subscription.recv_observation() => delivery,
                };
                let gap = delivery.is_none();
                if let Err(error) = store
                    .apply_worker_observation_delivery(&binding, delivery, &ready)
                    .await
                {
                    // Do not replay an observation after an unconfirmed commit.
                    ready.send_replace(None);
                    tracing::warn!(%error, "PostgreSQL Worker observation stopped");
                    break;
                }
                if gap && subscription.restart().is_err() {
                    break;
                }
            }
            ready.send_replace(None);
            broker.unregister_runtime(&binding.runtime_id);
        });
        Ok((Self { stop, task }, status))
    }

    async fn shutdown(self) -> Result<()> {
        let _ = self.stop.send(());
        self.task
            .await
            .map_err(|error| Error::Store(format!("Worker observation task failed: {error}")))
    }
}

impl CatalogLaunch {
    pub fn workspace(template: ServerConfig, store: Arc<dyn ControlPlaneStore>) -> Self {
        Self(CatalogBackend::Workspace {
            template: Box::new(template),
            store,
        })
    }

    #[cfg(unix)]
    pub fn postgres(
        catalog: crate::worker_source::PostgresCatalog,
        signing_material_dir: PathBuf,
        runtime_endpoint: Option<std::net::SocketAddr>,
    ) -> Self {
        Self::with_postgres(
            catalog.with_local_runtime_bindings_only(),
            signing_material_dir,
            PostgresRuntime::Product(runtime_endpoint),
        )
    }

    #[cfg(all(unix, feature = "postgres-catalog-validation"))]
    pub fn isolated_postgres(
        catalog: crate::worker_source::PostgresCatalog,
        signing_material_dir: PathBuf,
        isolated_runtime: Option<std::net::SocketAddr>,
    ) -> Self {
        Self::with_postgres(
            catalog,
            signing_material_dir,
            PostgresRuntime::Validation(isolated_runtime),
        )
    }

    #[cfg(unix)]
    fn with_postgres(
        catalog: crate::worker_source::PostgresCatalog,
        signing_material_dir: PathBuf,
        runtime: PostgresRuntime,
    ) -> Self {
        Self(CatalogBackend::Postgres {
            store: Arc::new(catalog),
            signing_materials: Arc::new(FsWorkspaceSigningMaterialStore::new(signing_material_dir)),
            runtime,
            browser_origins: Arc::default(),
            job_owners: Default::default(),
        })
    }

    #[cfg(all(test, unix))]
    pub(crate) fn postgres_job_test_owners(
        &self,
        workspace: &str,
    ) -> Arc<super::backend_job_recovery::RecoveryOwners> {
        let CatalogBackend::Postgres { job_owners, .. } = &self.0 else {
            panic!("expected PostgreSQL catalog");
        };
        job_owners.for_producer(workspace).unwrap()
    }

    /// Explicit browser origins are independent of the selected shared database.
    #[cfg(unix)]
    pub fn with_browser_origins(mut self, public_urls: &[String]) -> Result<Self> {
        let CatalogBackend::Postgres {
            browser_origins, ..
        } = &mut self.0
        else {
            return Err(Error::Config(
                "browser origins must be configured on the Workspace host".into(),
            ));
        };
        *browser_origins = crate::config::resolve_browser_public_urls(public_urls)?.into();
        Ok(self)
    }

    pub(super) async fn prepare(
        self,
        listen: Option<std::net::SocketAddr>,
    ) -> Result<(Router, CatalogServices)> {
        #[cfg(not(unix))]
        let _ = listen;
        let store = match &self.0 {
            CatalogBackend::Workspace { store, .. } => CatalogStore::Current(store.clone()),
            #[cfg(unix)]
            CatalogBackend::Postgres { store, .. } => {
                store.validate_retained_subject_deletions().await?;
                store.validate_retained_removal_receipts().await?;
                CatalogStore::Postgres(store.clone())
            }
        };
        let workspaces = store.workspaces().await?;
        let mut sources = match &self.0 {
            CatalogBackend::Workspace { template, .. } => template.remote_runtime_sources.clone(),
            #[cfg(unix)]
            CatalogBackend::Postgres { .. } => Vec::new(),
        };
        store
            .runtime_sources(&workspaces, &mut sources)
            .await
            .map_err(|error| match store {
                #[cfg(unix)]
                CatalogStore::Postgres(_) => Error::Config(format!(
                    "PostgreSQL Workspace Runtime binding lookup failed: {error}"
                )),
                _ => error,
            })?;
        match self.0 {
            CatalogBackend::Workspace {
                mut template,
                store,
            } => {
                template.remote_runtime_sources = sources;
                let api = WorkspaceServerApi::new(*template, store);
                api.preload_workspaces(&workspaces).await?;
                let operations = CatalogStore::Current(api.store.clone()).deletions().await?;
                api.resume_workspace_deletions(operations).await;
                Ok((
                    workspace_server_router(api.clone()),
                    CatalogServices::Workspace(api),
                ))
            }
            #[cfg(unix)]
            CatalogBackend::Postgres {
                store: postgres,
                signing_materials,
                runtime,
                browser_origins,
                job_owners,
            } => {
                let operations = store.deletions().await.map_err(|error| {
                    Error::Config(format!(
                        "PostgreSQL Workspace deletion lookup failed: {error}"
                    ))
                })?;
                if !operations.is_empty() {
                    return Err(Error::Config(
                        "PostgreSQL Workspace deletion execution is not available".into(),
                    ));
                }
                let mut workspace_routes = WorkspaceCatalogRoutes::Postgres {
                    store: postgres.clone(),
                    signing_materials: signing_materials.clone(),
                    browser_origins: browser_origins.clone(),
                    notification_changes: Default::default(),
                    ticket_source_runtime: None,
                };
                let external = external_sharing::PostgresExternalSharing::new(postgres.clone());
                let router = catalog_router(store, crate::config::DEFAULT_AUTH_COOKIE_NAME.into())
                    .merge(workspace_routes.clone().router())
                    .merge(super::catalog_device_login_routes::router(
                        postgres.clone(),
                        browser_origins.clone(),
                    ))
                    .merge(workspace_routes.postgres_membership_routes())
                    .merge(
                        super::catalog_subject_body::PostgresSubjectBody::retained_deletion_router(
                            postgres.clone(),
                            workspace_routes.clone(),
                        ),
                    )
                    .merge(super::catalog_repository_access_routes::router(
                        workspace_routes.clone(),
                        postgres.clone(),
                    ))
                    .merge(super::plugin::postgres_management_router(
                        workspace_routes.clone(),
                        postgres.clone(),
                    ))
                    .merge(workspace_routes.postgres_external_workdir_inspection())
                    .merge(external.router(workspace_routes.clone()));
                let listen = listen.ok_or_else(|| {
                    Error::Config("PostgreSQL catalog requires a listening address".into())
                })?;
                let router = router.merge(
                    super::catalog_hosting_routes::postgres_runtime_config_router(
                        postgres.clone(),
                        listen,
                    ),
                );
                let router = router.merge(super::catalog_flow_routes::router(
                    workspace_routes.clone(),
                    postgres.clone(),
                    listen,
                ));
                let router = router.merge(
                    super::runtime_enrollment::PostgresRuntimeEnrollment::router(
                        workspace_routes.clone(),
                        postgres.clone(),
                        signing_materials.clone(),
                        listen,
                    ),
                );
                let (product, endpoint) = match runtime {
                    PostgresRuntime::Product(endpoint) => (true, endpoint),
                    PostgresRuntime::Validation(endpoint) => (false, endpoint),
                };
                let control_plane_endpoints = browser_origins
                    .iter()
                    .cloned()
                    .chain(std::iter::once(format!("http://{listen}")))
                    .chain(endpoint.map(|address| format!("http://{address}")))
                    .collect();
                let router = router.merge(super::plugin_host::postgres_router(
                    postgres.clone(),
                    listen,
                    control_plane_endpoints,
                ));
                // Service recovery is human-authorized and does not require an
                // outbound Runtime, including after a signed lease was released.
                let router = router.merge(super::catalog_plugin_service_routes::router(
                    workspace_routes.clone(),
                    postgres.clone(),
                ));
                if product {
                    if sources.iter().any(|source| {
                        !crate::hosts::is_local_catalog_runtime_origin(&source.base_url)
                    }) {
                        return Err(unsupported_runtime_startup());
                    }
                    // An executing Worker removal cannot be reconciled here.
                    postgres
                        .require_no_unsettled_runtime_recovery(endpoint.is_none())
                        .await?;
                    if endpoint.is_none() {
                        recover_fenced_jobs(&postgres, &workspaces, None).await?;
                        // A saved signer is not an outbound Runtime selection.
                        // Browser Drive does not require a connected Runtime.
                        let mut router = router
                            .merge(workspace_routes.postgres_ticket_routes())
                            .merge(workspace_routes.postgres_local_runtime_trust_routes())
                            .merge(super::catalog_hosting_routes::postgres_ticket_classification_router(
                                workspace_routes.clone(),
                                None,
                            ));
                        // Read-only Workspace inventory stays available
                        // without a selected Runtime. Cleanup only replays a
                        // retained SQLite receipt; no Runtime effect is mounted.
                        let detached = Arc::new(catalog_worker_create::PostgresWorkerCreate::new(
                            postgres.clone(),
                            None,
                        ));
                        router = router.merge(
                            detached
                                .clone()
                                .workspace_workdir_list_router(workspace_routes.clone()),
                        );
                        if postgres.has_drive_storage() {
                            router = router
                                .merge(workspace_routes.postgres_drive_routes(listen, detached));
                        }
                        external.recover(&workspaces).await?;
                        return Ok((
                            router.merge(super::configuration_adoption::postgres_routes(
                                workspace_routes,
                                postgres,
                                None,
                            )),
                            CatalogServices::Postgres(None),
                        ));
                    }
                }
                let (creation, observation_source) = match (sources.as_slice(), endpoint) {
                    ([], None) => (None, None),
                    ([source], Some(endpoint))
                        if endpoint.ip().is_loopback()
                            && endpoint.port() != 0
                            && source.base_url == format!("http://{endpoint}") =>
                    {
                        let (runtime, source) = verify_local_runtime(
                            &postgres,
                            &signing_materials,
                            listen,
                            source.clone(),
                        )
                        .await?;
                        (Some(runtime), Some(source))
                    }
                    _ => return Err(unsupported_runtime_startup()),
                };
                if let WorkspaceCatalogRoutes::Postgres {
                    ticket_source_runtime,
                    ..
                } = &mut workspace_routes
                {
                    *ticket_source_runtime = creation.clone();
                }
                let router = router.merge(workspace_routes.postgres_ticket_routes());
                let router = router.merge(super::configuration_adoption::postgres_routes(
                    workspace_routes.clone(),
                    postgres.clone(),
                    creation.clone(),
                ));
                let runtime_detached = creation.is_none();
                let attachments = creation.as_ref().map(|native| {
                    Arc::new(postgres_attachment::PostgresAttachmentHost::new(
                        postgres.clone(),
                        native,
                        external.clone(),
                    ))
                });
                let router = if let (Some(native), Some(attachments)) = (&creation, &attachments) {
                    router.merge(super::catalog_mr_routes::router(
                        workspace_routes.clone(),
                        postgres.clone(),
                        listen,
                        native.clone(),
                        attachments.clone(),
                    ))
                } else {
                    router
                };
                let mut create = catalog_worker_create::PostgresWorkerCreate::new(
                    postgres.clone(),
                    creation.clone(),
                )
                .with_external_sharing(external.clone());
                create.job_owners = job_owners;
                create.recover_workdir_removals().await?;
                if product {
                    // Common recovery is bounded and best-effort. Unresolved,
                    // foreign, or excess pending removals prevent readiness.
                    postgres.require_no_unsettled_runtime_recovery(true).await?;
                }
                recover_fenced_jobs(&postgres, &workspaces, creation.as_ref()).await?;
                let observation_task = observation_source
                    .map(|source| create.start_worker_observations(source))
                    .transpose()?;
                let create = Arc::new(create);
                if let Some(native) = &creation {
                    let workspace = native.binding.workspace_id.clone();
                    let producer = Arc::downgrade(&create);
                    let catalog = postgres.clone();
                    let native = native.clone();
                    let scan_workspace = workspace.clone();
                    tokio::spawn(async move {
                        let cache =
                            crate::prompt_settings::WorkspacePromptProjectionCache::default();
                        // Recheck both unsent queues for newly freed slots.
                        // A stored claim is never eligible for another dispatch.
                        loop {
                            let Some(create) = producer.upgrade() else {
                                break;
                            };
                            if create
                                .advance_unsent_memory_jobs(&scan_workspace)
                                .await
                                .is_err()
                            {
                                tracing::warn!(
                                    workspace = scan_workspace,
                                    "Memory reservation scan unavailable"
                                );
                            }
                            if advance_unsent_journal_jobs(
                                &catalog,
                                &native,
                                &create.job_owners,
                                &cache,
                            )
                            .await
                            .is_err()
                            {
                                tracing::warn!(
                                    workspace = scan_workspace,
                                    "Journal reservation scan unavailable"
                                );
                            }
                            // Expiry may strand an already accepted, childless
                            // dependent. Reconcile it without running the startup
                            // continuation (which can select new prefixes).
                            if catalog
                                .reconcile_blocked_journal_parents(&scan_workspace)
                                .await
                                .is_err()
                            {
                                tracing::warn!(
                                    workspace = scan_workspace,
                                    "Journal dependency scan unavailable"
                                );
                            }
                            drop(create);
                            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                        }
                    });
                    let recording = create.clone();
                    tokio::spawn(async move {
                        if recording.advance_journal_parents(&workspace).await.is_err() {
                            tracing::warn!(workspace, "Journal startup continuation remains held");
                        }
                    });
                }
                let mut create_router = create
                    .clone()
                    .router(workspace_routes.clone())
                    .merge(create.clone().restore_router(workspace_routes.clone()));
                if let Some(attachments) = &attachments {
                    external.bind_attachments(attachments);
                }
                external.recover(&workspaces).await?;
                if !runtime_detached {
                    create_router =
                        create_router.merge(super::backend_job_receipt::postgres_receipt_router(
                            postgres.clone(),
                            create.clone(),
                            listen,
                        ));
                }
                let workdir_enabled = attachments.is_some();
                if let Some(attachments) = attachments {
                    create_router = create_router.merge(
                        super::catalog_hosting_routes::postgres_workdir_authorization_router(
                            postgres.clone(),
                            listen,
                            attachments,
                        ),
                    );
                }
                let mut router = router
                    .merge(create_router)
                    .merge(
                        super::catalog_hosting_routes::postgres_ticket_classification_router(
                            workspace_routes.clone(),
                            Some(format!("http://{listen}")),
                        ),
                    )
                    .merge(super::catalog_hosting_routes::postgres_worker_read_router(
                        postgres.clone(),
                        listen,
                        workdir_enabled,
                        create.clone(),
                    ));
                if postgres.has_drive_storage() || !product {
                    router = router.merge(workspace_routes.postgres_drive_routes(listen, create));
                }
                // Historical reauthorization and unrelated Subject lifecycle
                // routes are not part of normal PG Runtime attachment.
                if !product {
                    router = router
                        .merge(
                            super::catalog_subject_body::PostgresSubjectBody::new(
                                postgres,
                                creation.clone(),
                            )
                            .router(workspace_routes.clone()),
                        )
                        .merge(workspace_routes.postgres_subject_policy_routes(creation));
                }
                Ok((
                    router.merge(
                        workspace_routes
                            .postgres_runtime_trust_routes(!product && runtime_detached),
                    ),
                    CatalogServices::Postgres(observation_task),
                ))
            }
        }
    }

    pub async fn serve<F>(self, listener: TcpListener, shutdown: F) -> Result<()>
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        let address = listener.local_addr()?;
        #[cfg(unix)]
        if matches!(&self.0, CatalogBackend::Postgres { .. }) && !address.ip().is_loopback() {
            return Err(Error::Config(
                "isolated PostgreSQL catalog requires a loopback listener".into(),
            ));
        }
        let (router, services) = self.prepare(Some(address)).await?;
        eprintln!("yoi-server: catalog listening on http://{address}");
        let result = axum::serve(listener, router)
            .with_graceful_shutdown(shutdown)
            .await;
        let storage_result = match services {
            CatalogServices::Workspace(api) => api.shutdown_feature_storage().await,
            #[cfg(unix)]
            CatalogServices::Postgres(Some(task)) => task.shutdown().await,
            #[cfg(unix)]
            CatalogServices::Postgres(None) => Ok(()),
        };
        result?;
        storage_result
    }
}

#[cfg(unix)]
fn unsupported_runtime_startup() -> Error {
    Error::Config(
        "PostgreSQL Workspace Runtime startup is not available for this binding configuration"
            .into(),
    )
}

/// An exact Host selection still needs a current Workspace binding and its
/// signing identity to authorize the ordinary Runtime probe.
#[cfg(unix)]
async fn verify_local_runtime(
    store: &Arc<crate::worker_source::PostgresCatalog>,
    materials: &Arc<dyn WorkspaceSigningMaterialStore>,
    listen: std::net::SocketAddr,
    mut source: RemoteRuntimeConfig,
) -> Result<(
    catalog_worker_create::VerifiedWorkerRuntime,
    RemoteRuntimeConfig,
)> {
    let workspace = source.workspace_id.clone().ok_or_else(|| {
        Error::Config("PostgreSQL Runtime source has no Workspace binding".into())
    })?;
    let binding = store
        .list_startup_bindings(&workspace)
        .await?
        .into_iter()
        .find(|binding| {
            binding.runtime_id == source.runtime_id && binding.base_url == source.base_url
        })
        .ok_or_else(|| Error::Config("PostgreSQL Runtime startup binding changed".into()))?;
    let backend_url = format!("http://{listen}");
    source.workspace_authorization = Some(WorkspaceRuntimeAuthorization::postgres(
        store.clone(),
        materials.clone(),
        backend_url.clone(),
        binding.clone(),
    ));
    let expected_runtime = source.runtime_id.clone();
    let runtime = RemoteWorkerRuntime::new(source.clone(), workspace, backend_url.clone())
        .map_err(|error| error.into_error())?;
    let ping = runtime.ping_postgres().await.map_err(|diagnostic| {
        Error::Config(format!(
            "PostgreSQL Runtime startup ping failed: {}",
            diagnostic.code
        ))
    })?;
    if ping.runtime_id != expected_runtime {
        return Err(Error::Config(
            "PostgreSQL Runtime startup identity mismatch".into(),
        ));
    }
    Ok((
        catalog_worker_create::VerifiedWorkerRuntime {
            binding,
            runtime,
            base_url: backend_url,
        },
        source,
    ))
}
