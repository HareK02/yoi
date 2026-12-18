//! Explicit endpoint selection shared by both internal product commands.
//! No default or environment lookup may select an incomplete catalog backend.

use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
};

use serde::Deserialize;
use tokio::net::TcpListener;
use uuid::Uuid;
use yoi_workspace_server::{
    Error, Result,
    store::HostingAdminSetup,
    worker_source::{CatalogEndpoint, OpenCatalog, PostgresCatalog},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CatalogConfig {
    socket_dir: PathBuf,
    port: u16,
    database: String,
    user: String,
    catalog_id: String,
}

async fn open(path: &Path, mode: OpenCatalog) -> Result<PostgresCatalog> {
    let raw = std::fs::read_to_string(path)
        .map_err(|_| Error::Config("cannot read catalog validation configuration".into()))?;
    let config: CatalogConfig = toml::from_str(&raw)
        .map_err(|_| Error::Config("invalid catalog validation configuration".into()))?;
    let catalog_id = Uuid::parse_str(&config.catalog_id).map_err(|_| {
        Error::Config("invalid PostgreSQL catalog identity in configuration".into())
    })?;
    PostgresCatalog::open(
        CatalogEndpoint {
            socket_dir: &config.socket_dir,
            port: config.port,
            database: &config.database,
            user: &config.user,
            catalog_id,
        },
        mode,
    )
    .await
}

pub(super) async fn setup_admin(
    path: &Path,
    handle: &str,
    create_user: bool,
) -> Result<HostingAdminSetup> {
    open(path, OpenCatalog::Existing)
        .await?
        .setup_hosting_admin(handle, create_user)
        .await
}

pub(super) async fn serve(
    path: &Path,
    listen: Option<SocketAddr>,
    initialize_empty: bool,
) -> Result<()> {
    let listen = listen
        .filter(|addr| addr.ip().is_loopback())
        .ok_or_else(|| {
            Error::Config(
                "catalog validation requires an explicit loopback --listen address".into(),
            )
        })?;
    let listener = TcpListener::bind(listen).await?;
    let mode = if initialize_empty {
        OpenCatalog::InitializeEmpty
    } else {
        OpenCatalog::Existing
    };
    let catalog = open(path, mode).await?;
    yoi_workspace_server::server::serve_postgres_catalog_validation(
        catalog,
        listener,
        super::shutdown_signal(),
    )
    .await
}
