//! Explicit endpoint selection shared by serve and hosting-admin.
//! No default or environment lookup may select an incomplete catalog backend.

use std::{net::SocketAddr, path::PathBuf};

use super::PostgresSelection;
use serde::Deserialize;
use tokio::net::TcpListener;
use uuid::Uuid;
use yoi_workspace_server::{
    Error, Result,
    server::CatalogLaunch,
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
    signing_material_dir: Option<PathBuf>,
    isolated_runtime: Option<SocketAddr>,
    drive_data_root: Option<PathBuf>,
}

fn read_config(selection: &PostgresSelection) -> Result<(CatalogConfig, Uuid)> {
    let path = &selection.path;
    let raw = std::fs::read_to_string(path)
        .map_err(|_| Error::Config("cannot read PostgreSQL catalog configuration".into()))?;
    let config: CatalogConfig = toml::from_str(&raw)
        .map_err(|_| Error::Config("invalid PostgreSQL catalog configuration".into()))?;
    if !selection.validation && config.isolated_runtime.is_some() {
        return Err(Error::Config(
            "isolated_runtime requires the validation selector".into(),
        ));
    }
    if !selection.validation && config.drive_data_root.is_some() {
        return Err(Error::Config(
            "drive_data_root requires the validation selector".into(),
        ));
    }
    let catalog_id = Uuid::parse_str(&config.catalog_id).map_err(|_| {
        Error::Config("invalid PostgreSQL catalog identity in configuration".into())
    })?;
    Ok((config, catalog_id))
}

async fn open(
    config: &CatalogConfig,
    catalog_id: Uuid,
    mode: OpenCatalog,
) -> Result<PostgresCatalog> {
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
    selection: &PostgresSelection,
    handle: &str,
    create_user: bool,
) -> Result<HostingAdminSetup> {
    let (config, id) = read_config(selection)?;
    open(&config, id, OpenCatalog::Existing)
        .await?
        .setup_hosting_admin(handle, create_user)
        .await
}

pub(super) async fn select_for_serve(
    selection: &PostgresSelection,
    listen: Option<SocketAddr>,
    initialize_empty: bool,
) -> Result<(CatalogLaunch, TcpListener)> {
    let listen = listen
        .filter(|addr| addr.ip().is_loopback())
        .ok_or_else(|| {
            Error::Config(
                "PostgreSQL catalog requires an explicit loopback --listen address".into(),
            )
        })?;
    let listener = TcpListener::bind(listen).await?;
    let mode = if initialize_empty {
        OpenCatalog::InitializeEmpty
    } else {
        OpenCatalog::Existing
    };
    let (config, id) = read_config(selection)?;
    let config_path = selection
        .path
        .canonicalize()
        .map_err(|_| Error::Config("cannot resolve PostgreSQL catalog configuration".into()))?;
    let base = config_path
        .parent()
        .expect("canonical file path has a parent");
    let material_dir = config.signing_material_dir.clone().unwrap_or_else(|| {
        base.join("workspace-signing-identities")
            .join(id.to_string())
    });
    if !material_dir.is_absolute()
        || !material_dir.starts_with(base)
        || material_dir == base
        || material_dir
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(Error::Config(
            "isolated catalog signing material directory must be below the configuration directory"
                .into(),
        ));
    }
    // The catalog needs the existing file-backed signing material authority,
    // not a fallback database. Refuse existing symlinks along that tree.
    for directory in material_dir.ancestors().take_while(|dir| *dir != base) {
        match std::fs::symlink_metadata(directory) {
            Ok(metadata) if metadata.is_dir() => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            _ => {
                return Err(Error::Config(
                    "invalid isolated catalog signing material directory".into(),
                ));
            }
        }
    }
    let catalog = open(&config, id, mode).await?;
    #[cfg(feature = "postgres-catalog-validation")]
    if selection.validation {
        let mut catalog = catalog;
        catalog
            .bind_drive_storage(config.drive_data_root, initialize_empty)
            .await?;
        return Ok((
            CatalogLaunch::isolated_postgres(catalog, material_dir, config.isolated_runtime),
            listener,
        ));
    }
    Ok((CatalogLaunch::postgres(catalog, material_dir), listener))
}
