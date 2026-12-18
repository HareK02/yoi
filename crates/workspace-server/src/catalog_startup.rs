//! Server startup for a selected catalog. Backend selection is outside this
//! lifecycle. Workspace-dependent capabilities are mounted only when their
//! storage, authorization and recovery all have the same authority.

use super::catalog_hosting_routes::{CatalogStore, catalog_router};
use super::*;

impl CatalogStore {
    async fn workspaces(&self) -> Result<Vec<WorkspaceRecord>> {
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

/// The chosen persistent catalog and the capabilities ready to start on it.
/// This does not open any secondary store or substitute an empty inventory.
#[doc(hidden)]
pub struct CatalogLaunch(CatalogBackend);

enum CatalogBackend {
    Workspace {
        template: Box<ServerConfig>,
        store: Arc<dyn ControlPlaneStore>,
    },
    // Compiled as product logic, but ordinary binaries cannot select it yet.
    #[cfg(unix)]
    #[cfg_attr(not(feature = "postgres-catalog-validation"), allow(dead_code))]
    Postgres(Arc<crate::worker_source::PostgresCatalog>),
}

impl CatalogLaunch {
    pub fn workspace(template: ServerConfig, store: Arc<dyn ControlPlaneStore>) -> Self {
        Self(CatalogBackend::Workspace {
            template: Box::new(template),
            store,
        })
    }

    #[cfg(all(unix, feature = "postgres-catalog-validation"))]
    pub fn isolated_postgres(catalog: crate::worker_source::PostgresCatalog) -> Self {
        Self(CatalogBackend::Postgres(Arc::new(catalog)))
    }

    pub(super) async fn prepare(self) -> Result<(Router, Option<WorkspaceServerApi>)> {
        let store = match &self.0 {
            CatalogBackend::Workspace { store, .. } => CatalogStore::Current(store.clone()),
            #[cfg(unix)]
            CatalogBackend::Postgres(store) => CatalogStore::Postgres(store.clone()),
        };
        let workspaces = store.workspaces().await?;
        let mut sources = match &self.0 {
            CatalogBackend::Workspace { template, .. } => template.remote_runtime_sources.clone(),
            #[cfg(unix)]
            CatalogBackend::Postgres(_) => Vec::new(),
        };
        store.runtime_sources(&workspaces, &mut sources).await?;
        let api = match self.0 {
            CatalogBackend::Workspace {
                mut template,
                store,
            } => {
                template.remote_runtime_sources = sources;
                let api = WorkspaceServerApi::new(*template, store);
                api.preload_workspaces(&workspaces).await?;
                Some(api)
            }
            #[cfg(unix)]
            CatalogBackend::Postgres(_) => None,
        };
        // Always perform a real durable scan, including on an empty catalog.
        let operations = store.deletions().await?;
        if let Some(api) = api {
            api.resume_workspace_deletions(operations).await;
            Ok((workspace_server_router(api.clone()), Some(api)))
        } else {
            if !operations.is_empty() {
                return Err(Error::Config(
                    "PostgreSQL Workspace deletion execution is not available".into(),
                ));
            }
            if !workspaces.is_empty() {
                return Err(Error::Config(
                    "PostgreSQL Workspace startup is not available".into(),
                ));
            }
            Ok((
                catalog_router(store, crate::config::DEFAULT_AUTH_COOKIE_NAME.into()),
                None,
            ))
        }
    }

    pub async fn serve<F>(self, listener: TcpListener, shutdown: F) -> Result<()>
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        let address = listener.local_addr()?;
        #[cfg(unix)]
        if matches!(&self.0, CatalogBackend::Postgres(_)) && !address.ip().is_loopback() {
            return Err(Error::Config(
                "isolated PostgreSQL catalog requires a loopback listener".into(),
            ));
        }
        let (router, api) = self.prepare().await?;
        eprintln!("yoi-server: catalog listening on http://{address}");
        let result = axum::serve(listener, router)
            .with_graceful_shutdown(shutdown)
            .await;
        let storage_result = match api {
            Some(api) => api.shutdown_feature_storage().await,
            None => Ok(()),
        };
        result?;
        storage_result
    }
}
