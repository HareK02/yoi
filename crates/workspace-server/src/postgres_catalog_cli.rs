//! Explicit endpoint selection for the PostgreSQL catalog commands.
//! No default or environment lookup may select an incomplete catalog backend.

use std::{net::SocketAddr, path::PathBuf};

use super::{ImportSqliteOptions, PostgresSelection, SqliteImportInput};
use serde::Deserialize;
use tokio::net::TcpListener;
use uuid::Uuid;
use yoi_workspace_server::{
    Error, Result,
    server::CatalogLaunch,
    store::HostingAdminSetup,
    worker_source::{CatalogEndpoint, OpenCatalog, PostgresCatalog, SqliteImport},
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
    runtime_endpoint: Option<SocketAddr>,
    isolated_runtime: Option<SocketAddr>,
    drive_data_root: Option<PathBuf>,
    browser: Option<yoi_workspace_server::config::ServerBrowserConfig>,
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
    if selection.validation && config.runtime_endpoint.is_some() {
        return Err(Error::Config(
            "runtime_endpoint requires the product selector".into(),
        ));
    }
    if config
        .runtime_endpoint
        .is_some_and(|endpoint| !endpoint.ip().is_loopback() || matches!(endpoint.port(), 0 | 80))
    {
        return Err(Error::Config(
            "runtime_endpoint requires a loopback address with a nonzero, non-default port".into(),
        ));
    }
    let catalog_id = Uuid::parse_str(&config.catalog_id).map_err(|_| {
        Error::Config("invalid PostgreSQL catalog identity in configuration".into())
    })?;
    Ok((config, catalog_id))
}

impl CatalogConfig {
    fn endpoint(&self, catalog_id: Uuid) -> CatalogEndpoint<'_> {
        CatalogEndpoint {
            socket_dir: &self.socket_dir,
            port: self.port,
            database: &self.database,
            user: &self.user,
            catalog_id,
        }
    }
}

impl CatalogConfig {
    fn serving_settings(
        &self,
        selection: &PostgresSelection,
        id: Uuid,
    ) -> Result<(Option<Vec<String>>, PathBuf)> {
        // Reject malformed explicit origins before initializing the shared database.
        let browser_origins = self
            .browser
            .as_ref()
            .map(|browser| browser.validated_public_urls())
            .transpose()?;
        let config_path = selection
            .path
            .canonicalize()
            .map_err(|_| Error::Config("cannot resolve PostgreSQL catalog configuration".into()))?;
        let base = config_path
            .parent()
            .expect("canonical file path has a parent");
        let material_dir = self.signing_material_dir.clone().unwrap_or_else(|| {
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
        Ok((browser_origins, material_dir))
    }
}

pub(super) async fn read_workspace_config(
    selection: &PostgresSelection,
    workspace_id: &str,
) -> Result<yoi_workspace_server::config_source::WorkspaceConfigState> {
    let (config, id) = read_config(selection)?;
    PostgresCatalog::read_host_workspace_config(config.endpoint(id), workspace_id).await
}

pub(super) async fn setup_admin(
    selection: &PostgresSelection,
    handle: &str,
    create_user: bool,
) -> Result<HostingAdminSetup> {
    let (config, id) = read_config(selection)?;
    PostgresCatalog::open(config.endpoint(id), OpenCatalog::Existing)
        .await?
        .setup_hosting_admin(handle, create_user)
        .await
}

pub(super) async fn import_sqlite(options: ImportSqliteOptions) -> Result<()> {
    let (config, id) = read_config(&options.postgres)?;
    let (_, material_dir) = config.serving_settings(&options.postgres, id)?;
    let (path, sealed_archive) = match &options.input {
        SqliteImportInput::Source(path) => (path, false),
        SqliteImportInput::Archive(path) => (path, true),
    };
    PostgresCatalog::migrate_sqlite_for_serve(
        SqliteImport {
            path,
            sealed_archive,
            verify_only: options.verify_only,
            drive_root: config.drive_data_root.as_deref(),
            signing_material_dir: &material_dir,
        },
        config.endpoint(id),
    )
    .await?;
    if options.verify_only {
        println!("PostgreSQL catalog matches the SQLite input; cutover not assessed");
    } else {
        println!(
            "SQLite catalog imported and independently verified; use the same catalog TOML for serve"
        );
    }
    Ok(())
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
    let (browser_origins, material_dir) = config.serving_settings(selection, id)?;
    let catalog =
        PostgresCatalog::open_for_serve(config.endpoint(id), mode, config.drive_data_root.clone())
            .await?;
    #[cfg(feature = "postgres-catalog-validation")]
    if selection.validation {
        let launch =
            CatalogLaunch::isolated_postgres(catalog, material_dir, config.isolated_runtime);
        return Ok((configure_browser(launch, browser_origins)?, listener));
    }
    let launch = CatalogLaunch::postgres(catalog, material_dir, config.runtime_endpoint);
    Ok((configure_browser(launch, browser_origins)?, listener))
}

fn configure_browser(launch: CatalogLaunch, browser: Option<Vec<String>>) -> Result<CatalogLaunch> {
    match browser {
        Some(public_urls) => launch.with_browser_origins(&public_urls),
        None => Ok(launch),
    }
}
